//! mac (`VICTORY_SLEEP_DIRECT=waits`, off by default, log only): how often
//! the title waits with a time limit, how long the limits are, at what
//! priority, and how much later than the limit the thread runs again.
//!
//! Why: Wine's server and macOS put a thread's timers into tiers by its
//! priority, and a tier may let a timer fire late. Whether other tiers would
//! gain anything depends on how many such waits a frame has and what they
//! lose now; this counts it.
//!
//! The title's image imports four calls with a time limit: `Sleep`,
//! `WaitForSingleObject`, `WaitForSingleObjectEx` and
//! `WaitForMultipleObjects`. With the value they are this module's (`Sleep`
//! through [`super::sleep_direct`], which keeps `VICTORY_SLEEP_ZERO_SKIP` as
//! it is). Each calls the host's function with the title's own arguments and
//! gives back its result and its last error. Without the value none is
//! taken. The event watch (`VICTORY_PAUSE_WATCH=1` with
//! `VICTORY_DSTORAGE_STATS=1`) takes `WaitForSingleObject` too: with it this
//! one is off, and says so.
//!
//! Every 5 s in which a wait with a limit ended, a line:
//!
//! ```text
//! wait lag: s=<seconds> frames=<n> untimed=sleep0:<n>,sleep_inf:<n>,wait0:<n>,wait_inf:<n> rows=<sleep|wait>:<limit>:<priority>:<calls>/<out>/<woken>/<apc>/<failed>/<mean>/<p95>/<longest>;... sites=<sleep|wait>:<place>:<priority>:<out>:<sum>:<longest>:<from>x<k>of<m>;...|- more_sites=<n>
//! ```
//!
//! - `untimed`: calls with no limit and with one of 0 ms, only counted, and
//!   not timed.
//! - `rows`: `Sleep` apart from the three waits (Wine's `Sleep` yields first,
//!   and what that costs goes by the priority; a wait does not), by the
//!   limit in ms (`1`, `2`, `3-5`, `6-16`, `17-33`, `34-100`, `101+`) and
//!   the thread's priority. `calls` that ended;
//!   `out`: those that ran to their limit (every `Sleep`; a wait that gave
//!   `WAIT_TIMEOUT`), `woken` before it, `apc` ended by a call
//!   queued to the thread (`WAIT_IO_COMPLETION`), `failed`. Of those that ran
//!   out, how late (ms: the time the call took less its limit; one that came
//!   back early is 0): the `mean`, the bound of 95 of 100 (to 0.1 ms up
//!   to 25 ms, to 1 ms up to 250, then `>250.0`) and the `longest`.
//! - The priority is the one Wine has for the thread, not what the title is
//!   told (`super::priority` lifts threads and answers what was asked for):
//!   `below` normal, `normal` and above normal, `highest`, `critical` (time
//!   critical), `unknown`. A recording thread that `VICTORY_THREAD_PRIORITY=record_fixed`
//!   holds at macOS's 41 through its Mach port, which Wine does not know of
//!   (it has it at highest), is `fixed`. It is asked for at a thread's first
//!   call here, then at every 256th and at one a second or more after: once
//!   it changes, up to 255 calls within a second still go to the row (and
//!   the place) of the priority before.
//! - `sites`: the eight that lost the most by waits that ran out: the
//!   call's return address in the title's image (`host` outside it), `Sleep`
//!   or a wait, and each priority by itself; how many, the ms lost in all
//!   and the longest. The title waits through
//!   functions of its own, so at every 16th the place's own caller is looked
//!   up too: the most frequent one, in `k` of `m` looked at (`-`: none).
//!   `more_sites`: how many others there were.
//!
//! What it costs: two readings of the clock and a lock a wait with a limit,
//! an atomic add for another one.
#![allow(non_snake_case)]

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

#[cfg(windows)]
use crate::{HleModule, hle_export};

/// The value that turns it on, and not together with the event watch.
pub(crate) fn on() -> bool {
    super::sleep_direct::mode() == super::sleep_direct::Mode::Waits
}

const LINE_EVERY: Duration = Duration::from_secs(5);
/// How late: by tenth of a millisecond to 25 ms, by the millisecond to 250;
/// the last bin: that and later.
const FINE: usize = 250;
const BINS: usize = FINE + 225 + 1;

fn bin(late_us: u64) -> usize {
    if late_us < 25_000 { (late_us / 100) as usize } else { ((late_us / 1000) as usize - 25 + FINE).min(BINS - 1) }
}

/// The upper edge of a bin, in ms.
fn edge(bin: usize) -> String {
    match bin {
        0..FINE => format!("{:.1}", (bin + 1) as f64 / 10.),
        _ if bin + 1 < BINS => format!("{}.0", bin - FINE + 26),
        _ => ">250.0".to_owned(),
    }
}
const LIMITS: [&str; 7] = ["1", "2", "3-5", "6-16", "17-33", "34-100", "101+"];
const PRIORITIES: [&str; 6] = ["below", "normal", "highest", "critical", "unknown", "fixed"];
const FIXED: usize = 5;
const KINDS: [&str; 2] = ["sleep", "wait"];
/// Places kept in a period, and said.
const SITES: usize = 512;
const SITES_SAID: usize = 8;
/// A thread's priority is asked for again after so many calls or so long; a
/// place's caller is looked up at one of so many waits that ran out.
const ASK_EVERY: u32 = 256;
const ASK_AFTER: Duration = Duration::from_secs(1);
const LOOK_EVERY: u32 = 16;

/// The bin of a limit (not 0 and not none).
fn limit(ms: u32) -> usize {
    match ms {
        0..=1 => 0,
        2 => 1,
        3..=5 => 2,
        6..=16 => 3,
        17..=33 => 4,
        34..=100 => 5,
        _ => 6,
    }
}

/// The bin of a priority as `GetThreadPriority` gives it.
fn priority(level: i32) -> usize {
    match level {
        i32::MAX => 4,
        ..=-1 => 0,
        0..=1 => 1,
        2..=14 => 2,
        _ => 3,
    }
}

/// How a wait with a limit ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum End {
    /// Ran to its limit.
    Out,
    Woken,
    Apc,
    Failed,
}

/// By the wait's result.
fn end(result: u32) -> End {
    match result {
        0x102 => End::Out,
        0xc0 => End::Apc,
        u32::MAX => End::Failed,
        _ => End::Woken,
    }
}

/// Calls with no limit or one of 0 ms: `Sleep(0)`, `Sleep` for good, waits
/// with 0 ms and for good.
static UNTIMED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

#[derive(Clone)]
struct Row {
    /// By [`End`].
    ends: [u64; 4],
    late_us: u64,
    longest_us: u64,
    bins: [u32; BINS],
}

impl Row {
    const NONE: Row = Row { ends: [0; 4], late_us: 0, longest_us: 0, bins: [0; BINS] };

    /// `<calls>/<out>/<woken>/<apc>/<failed>/<mean>/<p95>/<longest>`.
    fn words(&self) -> String {
        let [out, woken, apc, failed] = self.ends;
        let head = format!("{}/{out}/{woken}/{apc}/{failed}", self.ends.iter().sum::<u64>());
        if out == 0 {
            return head + "/-/-/-";
        }
        let rank = (out * 95).div_ceil(100);
        let mut seen = 0u64;
        let bin = self.bins.iter().position(|&n| {
            seen += u64::from(n);
            seen >= rank
        });
        format!("{head}/{:.2}/{}/{:.1}", self.late_us as f64 / 1e3 / out as f64, edge(bin.unwrap_or(BINS - 1)), self.longest_us as f64 / 1e3)
    }
}

/// A place: `Sleep` or a wait ([`KINDS`]), the priority's bin, the return address.
type At = (usize, usize, usize);

/// The waits that ran out at one place.
#[derive(Default)]
struct Site {
    out: u32,
    late_us: u64,
    longest_us: u64,
    /// The place's callers, as offsets in the title's image (0: none), and how often each.
    from: Vec<(usize, u32)>,
}

#[derive(Default)]
struct State {
    /// When the period began, and at which of the title's frames.
    since: Option<(Instant, u64)>,
    /// By kind, limit and priority.
    rows: Vec<Row>,
    sites: HashMap<At, Site>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

impl State {
    /// A wait of `ms` at priority `level` (its bin) that returns to `caller`
    /// ended so, after `took`. Whether the place's own caller is to be looked up.
    fn add(&mut self, sleep: bool, ms: u32, level: usize, end: End, took: Duration, caller: usize) -> bool {
        if self.rows.is_empty() {
            self.rows = vec![Row::NONE; KINDS.len() * LIMITS.len() * PRIORITIES.len()];
        }
        let kind = usize::from(!sleep);
        let row = &mut self.rows[(kind * LIMITS.len() + limit(ms)) * PRIORITIES.len() + level];
        row.ends[end as usize] += 1;
        if end != End::Out {
            return false;
        }
        let late = took.saturating_sub(Duration::from_millis(u64::from(ms))).as_micros() as u64;
        row.late_us += late;
        row.longest_us = row.longest_us.max(late);
        row.bins[bin(late)] += 1;
        let at = (kind, level, caller);
        if self.sites.len() >= SITES && !self.sites.contains_key(&at) {
            return false;
        }
        let site = self.sites.entry(at).or_default();
        site.out += 1;
        site.late_us += late;
        site.longest_us = site.longest_us.max(late);
        site.out % LOOK_EVERY == 1
    }

    /// The caller of the place `at` is `from` (0: none in the image).
    fn came_from(&mut self, at: At, from: usize) {
        // (The period may have ended between the two: then it is the next one's.)
        let Some(site) = self.sites.get_mut(&at) else { return };
        match site.from.iter_mut().find(|f| f.0 == from) {
            Some(f) => f.1 += 1,
            None => site.from.push((from, 1)),
        }
    }

    /// The period, if it is over at `now`, in `frame`; the next one begins.
    fn over(&mut self, now: Instant, frame: u64) -> Option<(State, Duration, u64)> {
        let &mut (since, first) = self.since.get_or_insert((now, frame));
        let long = now.saturating_duration_since(since);
        if long < LINE_EVERY {
            return None;
        }
        let done = std::mem::replace(self, State { since: Some((now, frame)), ..State::default() });
        Some((done, long, frame.saturating_sub(first)))
    }

    /// The line; `place` names a return address.
    fn line(&self, long: Duration, frames: u64, untimed: [u64; 4], place: impl Fn(usize) -> Option<usize>) -> String {
        let rows: Vec<String> = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.ends != [0; 4])
            .map(|(i, row)| {
                let (by, level) = (i / PRIORITIES.len(), i % PRIORITIES.len());
                format!("{}:{}:{}:{}", KINDS[by / LIMITS.len()], LIMITS[by % LIMITS.len()], PRIORITIES[level], row.words())
            })
            .collect();
        let mut sites: Vec<(&At, &Site)> = self.sites.iter().collect();
        sites.sort_unstable_by_key(|(at, s)| (std::cmp::Reverse(s.late_us), **at));
        let said: Vec<String> = sites
            .iter()
            .take(SITES_SAID)
            .map(|&(&(kind, level, caller), s)| {
                let at = place(caller).map_or("host".to_owned(), |offset| format!("+{offset:#x}"));
                let from = s.from.iter().max_by_key(|f| (f.1, std::cmp::Reverse(f.0))).map_or("-".to_owned(), |&(from, k)| {
                    let looked: u32 = s.from.iter().map(|f| f.1).sum();
                    let from = if from == 0 { "none".to_owned() } else { format!("+{from:#x}") };
                    format!("{from}x{k}of{looked}")
                });
                format!("{}:{at}:{}:{}:{:.1}:{:.1}:{from}", KINDS[kind], PRIORITIES[level], s.out, s.late_us as f64 / 1e3, s.longest_us as f64 / 1e3)
            })
            .collect();
        let or_none = |all: Vec<String>| if all.is_empty() { "-".to_owned() } else { all.join(";") };
        let [sleep0, sleep_inf, wait0, wait_inf] = untimed;
        format!(
            "wait lag: s={:.1} frames={frames} untimed=sleep0:{sleep0},sleep_inf:{sleep_inf},wait0:{wait0},wait_inf:{wait_inf} rows={} sites={} more_sites={}",
            long.as_secs_f64(),
            or_none(rows),
            or_none(said),
            sites.len().saturating_sub(SITES_SAID)
        )
    }
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

/// A call with no limit or with one of 0 ms: counted. Whether it was one.
pub(super) fn untimed(sleep: bool, ms: u32) -> bool {
    let of = match ms {
        0 => 0,
        u32::MAX => 1,
        _ => return false,
    };
    UNTIMED[usize::from(!sleep) * 2 + of].fetch_add(1, Relaxed);
    true
}

#[cfg(windows)]
pub(super) use host::{LastError, level, module, over};

#[cfg(windows)]
mod host {
    use std::cell::Cell;
    use std::ffi::c_void;

    use windows_sys::Win32::Foundation::{GetLastError, HANDLE, SetLastError};
    use windows_sys::Win32::System::Threading as threading;

    use super::*;

    /// The thread's last error as the title has it, put back when this goes:
    /// what is done between is ours, not the title's.
    pub(in crate::modules) struct LastError(u32);

    impl LastError {
        pub(in crate::modules) fn keep() -> LastError {
            // SAFETY: no arguments.
            LastError(unsafe { GetLastError() })
        }
    }

    impl Drop for LastError {
        fn drop(&mut self) {
            // SAFETY: a plain value.
            unsafe { SetLastError(self.0) }
        }
    }

    thread_local! {
        /// Calls until the priority is asked for again, when it was, and its bin.
        static LEVEL: Cell<(u32, Option<Instant>, usize)> = const { Cell::new((0, None, 0)) };
    }

    /// The bin of the calling thread's priority, as Wine has it, or [`FIXED`].
    pub(in crate::modules) fn level() -> usize {
        let now = Instant::now();
        let (left, asked, level) = match LEVEL.get() {
            (left @ 1.., Some(asked), level) if now.saturating_duration_since(asked) < ASK_AFTER => (left, asked, level),
            _ if super::super::priority::held_fixed() => (ASK_EVERY, now, FIXED),
            // SAFETY: the calling thread's own pseudo handle. (Our import, not the title's: `super::super::priority`'s answer is not in it.)
            _ => (ASK_EVERY, now, priority(unsafe { threading::GetThreadPriority(threading::GetCurrentThread()) })),
        };
        LEVEL.set((left - 1, Some(asked), level));
        level
    }

    /// A wait with a limit of `ms` that returns to `caller` ended, `took` long.
    pub(in crate::modules) fn over(sleep: bool, ms: u32, level: usize, end: End, took: Duration, caller: usize) {
        if with(|s| s.add(sleep, ms, level, end, took, caller)) {
            // (The first in the image is the place itself.)
            let from = super::super::event_watch::title_callers()[1];
            with(|s| s.came_from((usize::from(!sleep), level, caller), from));
        }
        if let Some((done, long, frames)) = with(|s| s.over(Instant::now(), victory_gpu::frame::number())) {
            let untimed = [0, 1, 2, 3].map(|k: usize| UNTIMED[k].swap(0, Relaxed));
            tracing::info!("{}", done.line(long, frames, untimed, victory_loader::title_offset));
        }
    }

    /// One wait of the title's: `wait` is the host's, with the title's arguments.
    fn waited(ms: u32, caller: usize, wait: impl FnOnce() -> u32) -> u32 {
        #[cfg(test)]
        super::tests::CALLER.with(|c| c.set(caller));
        if untimed(false, ms) {
            return wait();
        }
        let level = {
            let _kept = LastError::keep();
            level()
        };
        let before = Instant::now();
        let result = wait();
        let took = before.elapsed();
        let _kept = LastError::keep();
        over(false, ms, level, end(result), took, caller);
        result
    }

    extern "system" fn single(handle: HANDLE, ms: u32, caller: usize) -> u32 {
        // SAFETY: the title's own arguments, to the host's function.
        waited(ms, caller, || unsafe { threading::WaitForSingleObject(handle, ms) })
    }

    extern "system" fn single_ex(handle: HANDLE, ms: u32, alertable: i32, caller: usize) -> u32 {
        // SAFETY: as above.
        waited(ms, caller, || unsafe { threading::WaitForSingleObjectEx(handle, ms, alertable) })
    }

    /// `count_all`: the count below, whether all are waited for above.
    extern "system" fn multiple(count_all: u64, handles: *const *mut c_void, caller: usize, ms: u32) -> u32 {
        // SAFETY: as above.
        waited(ms, caller, || unsafe { threading::WaitForMultipleObjects(count_all as u32, handles, (count_all >> 32) as i32, ms) })
    }

    // The title's imports: the return address is on the stack only here,
    // before any frame of ours, and goes on as one argument more.

    #[unsafe(naked)]
    pub(super) extern "system" fn WaitForSingleObject(_handle: HANDLE, _ms: u32) -> u32 {
        core::arch::naked_asm!("mov r8, [rsp]", "jmp {f}", f = sym single)
    }

    #[unsafe(naked)]
    pub(super) extern "system" fn WaitForSingleObjectEx(_handle: HANDLE, _ms: u32, _alertable: i32) -> u32 {
        core::arch::naked_asm!("mov r9, [rsp]", "jmp {f}", f = sym single_ex)
    }

    /// (Its four arguments fill the registers: the count and the flag, 32
    /// bits each, go on in one, and the return address in the flag's.)
    #[unsafe(naked)]
    pub(super) extern "system" fn WaitForMultipleObjects(_count: u32, _handles: *const *mut c_void, _all: i32, _ms: u32) -> u32 {
        core::arch::naked_asm!("mov ecx, ecx", "mov eax, r8d", "shl rax, 32", "or rcx, rax", "mov r8, [rsp]", "jmp {f}", f = sym multiple)
    }

    pub(crate) fn module() -> HleModule {
        HleModule {
            name: "wait_lag",
            dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-synch-*"],
            exports: vec![hle_export!(WaitForSingleObject), hle_export!(WaitForSingleObjectEx), hle_export!(WaitForMultipleObjects)],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The return address the thread's last wait was given.
        pub(super) static CALLER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[test]
    fn limits_priorities_and_ends() {
        assert_eq!([1, 2, 3, 5, 6, 16, 17, 33, 34, 100, 101, u32::MAX - 1].map(limit), [0, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6]);
        assert_eq!([-15, -2, -1, 0, 1, 2, 15, i32::MAX].map(priority), [0, 0, 0, 1, 1, 2, 3, 4]);
        assert_eq!([0x102, 0xc0, u32::MAX, 0, 3, 0x80].map(end), [End::Out, End::Apc, End::Failed, End::Woken, End::Woken, End::Woken]);
    }

    /// The line: lateness only of what ran out, the places by what they
    /// lost, a place's most frequent caller; and a period ends after 5 s.
    #[test]
    fn the_line_says_how_late_the_waits_that_ran_out_were() {
        let us = Duration::from_micros;
        let mut s = State::default();
        let zero = Instant::now();
        assert!(s.over(zero, 100).is_none());
        // Of 20 sleeps of 1 ms 19 are 0.25 ms late, one 9 ms; the first and the 17th ask for their caller.
        let looked: Vec<usize> = (0..20).filter(|&k| s.add(true, 1, 0, End::Out, us(if k == 7 { 10_000 } else { 1_250 }), 0x1010)).collect();
        assert_eq!(looked, [0, 16]);
        [0x77, 0x77, 0].into_iter().for_each(|from| s.came_from((0, 0, 0x1010), from));
        // The same place by a wait, and by a sleep at another priority: rows and places of their own.
        assert!(s.add(false, 1, 0, End::Out, us(1_500), 0x1010));
        assert!(s.add(true, 16, FIXED, End::Out, us(73_200), 0x1010));
        // Woken, by a call queued, failed: not late, whatever they took; back before the limit: not late either.
        for end in [End::Woken, End::Apc, End::Failed] {
            assert!(!s.add(false, 10, 2, end, us(50_000), 0x2020));
        }
        assert!(s.add(false, 10, 2, End::Out, us(9_900), 0x2020));
        // Later than the bins go.
        assert!(s.add(false, 500, 3, End::Out, us(840_000), 0x9000));
        assert!(!s.add(false, 40, 1, End::Woken, us(1), 0x3030));
        assert!(s.over(zero + Duration::from_millis(4_999), 190).is_none());
        let (done, long, frames) = s.over(zero + Duration::from_secs(5), 196).expect("five seconds");
        assert_eq!(
            done.line(long, frames, [1, 2, 3, 4], |at| (at < 0x9000).then(|| at - 0x1000)),
            "wait lag: s=5.0 frames=96 untimed=sleep0:1,sleep_inf:2,wait0:3,wait_inf:4 \
             rows=sleep:1:below:20/20/0/0/0/0.69/0.3/9.0;sleep:6-16:fixed:1/1/0/0/0/57.20/58.0/57.2;wait:1:below:1/1/0/0/0/0.50/0.6/0.5;\
             wait:6-16:highest:4/1/1/1/1/0.00/0.1/0.0;wait:34-100:normal:1/0/1/0/0/-/-/-;wait:101+:critical:1/1/0/0/0/340.00/>250.0/340.0 \
             sites=wait:host:critical:1:340.0:340.0:-;sleep:+0x10:fixed:1:57.2:57.2:-;sleep:+0x10:below:20:13.8:9.0:+0x77x2of3;\
             wait:+0x10:below:1:0.5:0.5:-;wait:+0x1020:highest:1:0.0:0.0:- more_sites=0"
        );
        assert_eq!([0, 24_999, 25_000, 249_999, 250_000, u64::MAX].map(|late| edge(bin(late))), ["0.1", "25.0", "26.0", "250.0", ">250.0", ">250.0"]);
        // The next period begins with nothing.
        assert!(s.rows.is_empty() && s.sites.is_empty());
        assert!(s.over(zero + Duration::from_secs(9), 300).is_none());
    }

    /// The three waits as the title calls them: the host's results and last
    /// error, both arguments of `WaitForMultipleObjects` that share a
    /// register, and the return address.
    #[cfg(windows)]
    #[test]
    fn the_waits_give_the_hosts_results_and_know_their_place() {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_HANDLE, GetLastError, SetLastError, WAIT_FAILED, WAIT_IO_COMPLETION, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentThread, INFINITE, QueueUserAPC, SetEvent};
        /// Calls `f` with four arguments; its result. The compiler's own call:
        /// one in assembly that moved the stack pointer had no unwind data for
        /// it, and the walk to the place's caller (`event_watch::title_callers`)
        /// went by what lay on the stack: with a build by a profile it never ended.
        #[inline(never)]
        fn call(f: usize, a: usize, b: usize, c: usize, d: usize) -> u32 {
            // SAFETY: a function by the Windows convention that takes up to four plain values, each in a register of its own.
            let f: extern "system" fn(usize, usize, usize, usize) -> u32 = unsafe { std::mem::transmute(f) };
            // (Not the last thing done: a jump in place of the call would return past here.)
            std::hint::black_box(f(a, b, c, d))
        }
        /// Whether a return address is in [`call`], which is shorter than this.
        fn in_call(at: usize) -> bool {
            at.wrapping_sub(call as *const () as usize) < 256
        }
        extern "system" fn nothing(_: usize) {}
        // SAFETY: events of ours that stay set until reset: the first is not set, the second is.
        let events = [0, 1].map(|set| unsafe { CreateEventW(std::ptr::null(), 1, set, std::ptr::null()) });
        assert!(events.iter().all(|e| !e.is_null()));
        let [unset, set] = events.map(|e| e as usize);
        let (one, ex, many) = (host::WaitForSingleObject as *const () as usize, host::WaitForSingleObjectEx as *const () as usize, host::WaitForMultipleObjects as *const () as usize);
        let both = events.as_ptr() as usize;
        // (What stands above the 32 bits of an argument is not the callee's to read.)
        let dirt = 0xdead_beef_0000_0000usize;
        for (f, args, want) in [
            (one, [unset, 20, 0, 0], WAIT_TIMEOUT),
            (one, [set, 20, 0, 0], 0),
            (one, [set, INFINITE as usize, 0, 0], 0),
            (one, [unset, 0, 0, 0], WAIT_TIMEOUT),
            (ex, [unset, 20, 0, 0], WAIT_TIMEOUT),
            (many, [dirt | 2, both, dirt, 20], 1),
            (many, [dirt | 2, both, dirt | 1, 20], WAIT_TIMEOUT),
            (many, [1, both, 0, 0], WAIT_TIMEOUT),
        ] {
            // SAFETY: a plain value.
            unsafe { SetLastError(1234) };
            let began = Instant::now();
            CALLER.with(|c| c.set(0));
            let result = call(f, args[0], args[1], args[2], args[3]);
            // SAFETY: no arguments.
            let error = unsafe { GetLastError() };
            assert_eq!((result, error), (want, 1234), "{args:x?}");
            assert!(in_call(CALLER.with(std::cell::Cell::get)), "{args:x?}: returns to {:x?}", CALLER.with(std::cell::Cell::get));
            let ms = if f == many { args[3] } else { args[1] };
            assert!(want != WAIT_TIMEOUT || began.elapsed().as_millis() as usize + 1 >= ms, "{args:x?}: back after {:?}", began.elapsed());
        }
        // A call queued to the thread ends an alertable wait.
        // SAFETY: a function of ours that does nothing, to this thread.
        assert_ne!(unsafe { QueueUserAPC(Some(nothing), GetCurrentThread(), 0) }, 0);
        assert_eq!(call(ex, unset, 5000, 1, 0), WAIT_IO_COMPLETION);
        // The host's own error is the title's.
        // SAFETY: a plain value.
        unsafe { SetLastError(1234) };
        let failed = call(one, 0x7fff_fff0, 20, 0, 0);
        // SAFETY: no arguments.
        assert_eq!((failed, unsafe { GetLastError() }), (WAIT_FAILED, ERROR_INVALID_HANDLE));
        for e in events {
            // SAFETY: our own live handles.
            unsafe {
                SetEvent(e);
                CloseHandle(e);
            }
        }
    }

    /// The priority counted is the one Wine has, asked for again after 256 calls.
    #[cfg(windows)]
    #[test]
    fn the_priority_is_asked_for_again() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
        std::thread::spawn(|| {
            // SAFETY: the calling thread's own pseudo handle.
            let set = |p: i32| assert_ne!(unsafe { SetThreadPriority(GetCurrentThread(), p) }, 0);
            set(2);
            assert_eq!(level(), 2);
            set(-1);
            assert!((1..ASK_EVERY).all(|_| level() == 2));
            assert_eq!(level(), 0);
        })
        .join()
        .expect("the thread");
    }
}
