//! `VICTORY_THREAD_PRIORITY` (off by default): a probe of thread priorities
//! on the frame's path under Wine on macOS.
//!
//! Wine's server turns a Windows priority into a Mach one
//! (`server/thread.c`, `get_mach_importance`: base 31 plus
//! `-31 + (p - 1) * 63 / 14`, with `p` the class base 8 plus the thread's
//! own): below normal 27, normal 31, above normal 36, highest 40, time
//! critical 63 (fixed, not timeshare). The title runs its command-list and
//! memory threads below normal (27): under its recording workers and under
//! our own threads, all at normal (31).
//!
//! - `title`: a thread the title sets below normal runs above normal
//!   (27 -> 36); `GetThreadPriority` still answers below normal for it.
//!   mac: with `VICTORY_METAL_AB=title` (series 6; the idea of the fork of
//!   the same base, ~/larp-ref-1219 79a3a467, `LARP_OPT_RECORD_PRIORITY`'s
//!   `ab`; GPL-3.0-or-later, no code of theirs) only in every other 64
//!   frames, turned as `idle`'s are below; a lift the macbox port kept on
//!   ended in a lower frame rate (N-253), so it is measured by halves.
//! - `title_ds`: that, and the DirectStorage workers run above normal too
//!   (31 -> 36), level with those threads, so the lift takes no core from
//!   streaming.
//! - mac: `ds`: the DirectStorage workers alone run above normal (31 -> 36);
//!   the title's threads stay where it set them. Above the title's recording
//!   threads (27) and our own (31, rayon's among them), which under
//!   `VICTORY_MIRROR_PUT_OFF=1` make slots instead of sleeping on BUILDING
//!   (series pb, 12 Dec: streaming p95 64.7 -> 124.4 ms with the worker's own
//!   time unchanged).
//!
//! - mac: `log`: nothing is changed. Every priority the title sets is said,
//!   and every 5 s a line: the threads it set below normal, and which
//!   threads ordered reads, at what priority and with how much processor
//!   time (each measures its own as it orders, through the Metal bridge:
//!   under Wine the time of another thread reads as 0 and one's own as the
//!   whole process's, so that of one that orders none is not known). (It sets
//!   some to -15, next to nothing on macOS: whether those order its reads is
//!   the question.) With the time each says its priority as macOS has it,
//!   the base one and the one it runs at ("mac 27/27"): what Wine's server
//!   made of the Windows one is then read, not taken from the formula above.
//!
//! - mac: `idle` (series 5; report_lada_directions2.md, section 1): a thread
//!   the title sets to -15 (idle: 0 on macOS, the last to get a core) runs
//!   at -2 (lowest: 22 on macOS, still under the title's recording threads
//!   at 27 and ours at 31); `GetThreadPriority` still answers -15 for it.
//!   The title sets six threads so, and one of them orders half of all its
//!   reads. With it everything `log` says is said. With
//!   `VICTORY_METAL_AB=idle` those threads are at -2 only in every other 64
//!   frames (a thread of ours turns them when the halves turn), and the
//!   line has each thread's orders, submits and processor time by half.
//!
//! - mac: `record` (Timur's specification of 21 December, N-529): a thread
//!   of the title's at normal that starts a command list's recording runs
//!   above normal from then on (31 -> 36 on macOS); `GetThreadPriority`
//!   still answers normal for it. In a profile of 20 December the title's
//!   13 threads at normal were its recording workers, ready for 155 ms a
//!   frame and on a core for 97. A thread at another priority is left as
//!   it is (the main recording thread is above normal already), and once
//!   the title sets such a thread's priority itself it has what the title
//!   asks. With `VICTORY_METAL_AB=record` only in every other 64 frames.
//!   Every 5 s a line: the threads lifted, each with its priority as macOS
//!   has it. Our own threads at normal (streaming's workers, the XMA
//!   decoder, rayon's) are then under those threads.
//!
//! Nothing here runs streaming below where it was: a slower stream shows as
//! models and buildings loading late, a loss of quality.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::OnceLock;

/// What [`VICTORY_THREAD_PRIORITY`](self) changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    /// The title's below-normal threads run above normal.
    pub title: bool,
    /// The DirectStorage workers run above normal.
    pub streaming: bool,
    /// Only said, nothing changed.
    pub log: bool,
    /// The title's idle threads (-15) run at lowest (-2).
    pub idle: bool,
    /// The title's threads at normal that record command lists run above normal.
    pub record: bool,
}

pub(crate) const BELOW_NORMAL: i32 = -1;
pub(crate) const ABOVE_NORMAL: i32 = 1;
pub(crate) const NORMAL: i32 = 0;
/// `THREAD_PRIORITY_IDLE` and `THREAD_PRIORITY_LOWEST`.
pub(crate) const IDLE: i32 = -15;
pub(crate) const LOWEST: i32 = -2;

const fn mode_of(title: bool, streaming: bool) -> Mode {
    Mode { title, streaming, log: false, idle: false, record: false }
}

/// The switch's value: `title`, `title_ds`, `ds`, `log`, `idle` or
/// `record`; anything else is off.
pub(crate) fn parse(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("title") => mode_of(true, false),
        Some("title_ds") => mode_of(true, true),
        Some("ds") => mode_of(false, true),
        Some("log") => Mode { log: true, ..Mode::default() },
        // (What `log` says is said with it: its line is how it is read.)
        Some("idle") => Mode { log: true, idle: true, ..Mode::default() },
        Some("record") => Mode { record: true, ..Mode::default() },
        _ => Mode::default(),
    }
}

/// The switch, read once.
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = parse(std::env::var("VICTORY_THREAD_PRIORITY").ok().as_deref());
        if mode != Mode::default() {
            tracing::info!(
                title = mode.title,
                streaming = mode.streaming,
                log = mode.log,
                idle = mode.idle,
                record = mode.record,
                halves = halves_of(mode).is_some(),
                "VICTORY_THREAD_PRIORITY: title = the title's below-normal threads at above normal; \
                 streaming = dstorage workers at above normal; idle = the title's idle threads (-15) at lowest (-2); \
                 record = the title's threads at normal that record command lists at above normal"
            );
        }
        #[cfg(windows)]
        if mode.record {
            victory_gpu::on_title_recording(host::recording);
        }
        mode
    })
}

/// Whose lift `ab` (`VICTORY_METAL_AB`) asks for by halves with `mode`: the
/// priority the title asks that is lifted in half B alone (`idle`: -15,
/// `title`: below normal; `record`: normal, which is what its threads have
/// and no ask of the title's is lifted from); none, every lift is always.
fn halves_named(mode: Mode, ab: Option<&str>) -> Option<i32> {
    match ab.map(str::trim) {
        Some("idle") if mode.idle => Some(IDLE),
        Some("title") if mode.title => Some(BELOW_NORMAL),
        Some("record") if mode.record => Some(NORMAL),
        _ => None,
    }
}

/// [`halves_named`] with the run's `VICTORY_METAL_AB`.
fn halves_of(mode: Mode) -> Option<i32> {
    halves_named(mode, std::env::var("VICTORY_METAL_AB").ok().as_deref())
}

/// [`halves_of`] the switch, read once.
#[cfg_attr(not(windows), allow(dead_code))]
fn halves() -> Option<i32> {
    static HALVES: OnceLock<Option<i32>> = OnceLock::new();
    *HALVES.get_or_init(|| {
        let ab = std::env::var("VICTORY_METAL_AB").ok();
        match ab.as_deref().map(str::trim) {
            Some("idle") if !mode().idle => tracing::warn!("VICTORY_METAL_AB=idle does nothing: its switch (VICTORY_THREAD_PRIORITY=idle) is off"),
            Some("title") if !mode().title => {
                tracing::warn!("VICTORY_METAL_AB=title does nothing: its switch (VICTORY_THREAD_PRIORITY=title or title_ds) is off")
            }
            Some("record") if !mode().record => tracing::warn!("VICTORY_METAL_AB=record does nothing: its switch (VICTORY_THREAD_PRIORITY=record) is off"),
            _ => {}
        }
        halves_of(mode())
    })
}

/// The priority a thread is given when the title asks for `asked` (the
/// idle threads lifted).
#[cfg(test)]
pub(crate) fn given(mode: Mode, asked: i32) -> i32 {
    given_in(mode, asked, true)
}

/// [`given`]; `lifted`: whether the threads are lifted now (in half B, by
/// halves: `VICTORY_METAL_AB=idle` or `=title`; always without them).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn given_in(mode: Mode, asked: i32, lifted: bool) -> i32 {
    if mode.title && asked == BELOW_NORMAL && lifted {
        ABOVE_NORMAL
    } else if mode.idle && asked == IDLE && lifted {
        LOWEST
    } else {
        asked
    }
}

/// What the title reads back for a thread that has `now` and that we gave
/// another priority than the `asked` one: what it asked for, while the
/// thread has what we gave it for that.
#[cfg_attr(not(windows), allow(dead_code))]
fn read_back(now: i32, asked: Option<i32>) -> i32 {
    match asked {
        Some(BELOW_NORMAL) if now == ABOVE_NORMAL => BELOW_NORMAL,
        Some(IDLE) if now == LOWEST => IDLE,
        // (`record`: a thread listed with normal is one lifted from it.)
        Some(NORMAL) if now == ABOVE_NORMAL => NORMAL,
        _ => now,
    }
}

/// A thread's orders, submits, processor time (100 ns) and the time (ns)
/// that was measured over, in half A and in half B.
type Halves = [[u64; 4]; 2];

/// The line's words on a thread's halves (`VICTORY_METAL_AB=idle`; `log`'s line).
#[cfg_attr(not(windows), allow(dead_code))]
fn half_words(halves: &Halves) -> String {
    let one = |name: &str, [orders, submits, processor, over]: [u64; 4]| {
        let percent = if over == 0 { "time not known".to_owned() } else { format!("{:.1}%", processor as f64 / 1e5 / (over as f64 / 1e9)) };
        format!("half {name}: orders {orders} submits {submits} {percent}")
    };
    format!(" [{}; {}]", one("A", halves[0]), one("B", halves[1]))
}

/// Whether the title's priorities pass through us.
pub(crate) fn bound() -> bool {
    mode().title || mode().log || mode().record
}

/// Under `log`: the calling thread ordered a read, or (`submit`) sent what
/// it ordered.
pub(crate) fn ordered(submit: bool) {
    if mode().log {
        host::ordered(submit);
    }
}

/// The 5 s line's words on a thread: its number, the priority it was given
/// and has now, its priority as macOS has it (base/current) if it said it,
/// the percent of one processor it got if it is known, its orders and
/// submits.
#[cfg_attr(not(windows), allow(dead_code))]
fn words(
    thread: u32,
    asked: Option<i32>,
    now: i32,
    mac: Option<[u32; 2]>,
    percent: Option<f64>,
    [orders, submits]: [u64; 2],
) -> String {
    let asked = asked.map_or("-".to_owned(), |a| a.to_string());
    let mac = mac.map_or(String::new(), |[base, current]| format!(", mac {base}/{current}"));
    let percent = percent.map_or("time not known".to_owned(), |p| format!("{p:.1}%"));
    format!("{thread} (asked {asked}, has {now}{mac}) {percent} orders {orders} submits {submits}")
}

/// `SetThreadPriority` for the title; bound only under `title` and `log`.
pub extern "system" fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32 {
    host::set_priority(mode(), thread, priority)
}

/// `GetThreadPriority` for the title: what it asked for; bound only under
/// `title` and `log`.
pub extern "system" fn GetThreadPriority(thread: *mut c_void) -> i32 {
    host::get_priority(thread)
}

/// A DirectStorage worker starting: raised under `title_ds`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dstorage_worker() {
    if mode().streaming {
        host::raise_current();
    }
}

#[cfg(windows)]
mod host {
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, GetThreadId, GetThreadPriority as get, OpenThread,
        SetThreadPriority as set, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SET_INFORMATION, WaitForSingleObject,
    };

    /// `SYNCHRONIZE`: the right to wait for a thread's end.
    const SYNCHRONIZE: u32 = 0x0010_0000;

    use super::{ABOVE_NORMAL, Halves, LOWEST, Mode, NORMAL, given_in, half_words, halves, mode, read_back};

    /// A thread given (or, by halves, at times given) another priority than
    /// the title asked.
    struct Lifted {
        id: u32,
        /// What the title asked.
        asked: i32,
        /// By halves (`VICTORY_METAL_AB=idle` or `=title`): a handle of ours to the
        /// thread, open while it is listed; 0: none. The halves' thread sets
        /// the priority through it, never by the thread's number: while a
        /// handle is open the number is not given to another thread, so a
        /// thread that ended is never mistaken for one made after it
        /// (Timur's review of 18 December).
        handle: usize,
        /// `record`: lifted for its recording, from normal (`asked`), not
        /// at an ask of the title's.
        record: bool,
    }

    impl Lifted {
        /// What the thread has in half B (`half_b`) or A.
        fn given(&self, half_b: bool) -> i32 {
            if self.record {
                if half_b { ABOVE_NORMAL } else { NORMAL }
            } else {
                given_in(mode(), self.asked, half_b)
            }
        }
    }

    impl Drop for Lifted {
        fn drop(&mut self) {
            if self.handle != 0 {
                // SAFETY: a handle of ours, closed once.
                unsafe { CloseHandle(self.handle as *mut c_void) };
            }
        }
    }

    /// The threads lifted (few: a list).
    static LIFTED: Mutex<Vec<Lifted>> = Mutex::new(Vec::new());

    fn lifted() -> std::sync::MutexGuard<'static, Vec<Lifted>> {
        LIFTED.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether a thread the title asks `asked` for is lifted now: in half B
    /// where the halves are of that ask's lift (`VICTORY_METAL_AB=idle` or
    /// `=title`), always otherwise.
    fn lifted_now(asked: i32) -> bool {
        halves() != Some(asked) || victory_gpu::ab_half_b()
    }

    /// By halves: a thread of ours that gives the threads it turns what
    /// [`given_in`] gives them when half B begins (idle ones -2, below-normal
    /// ones +1) and what the title asked when half A does. It looks every
    /// 20 ms (a half is 64 frames, seconds). Started at the first such
    /// thread.
    fn turn_with_the_halves() {
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            let turn = || {
                let mut was = victory_gpu::ab_half_b();
                loop {
                    std::thread::sleep(Duration::from_millis(20));
                    let now = victory_gpu::ab_half_b();
                    if now != was {
                        was = now;
                        turn_listed(now);
                    }
                }
            };
            if std::thread::Builder::new().name("victory idle halves".into()).spawn(turn).is_err() {
                tracing::warn!("VICTORY_METAL_AB (idle, title): its thread did not start; the threads stay as first set");
            }
        });
    }

    /// The halves' turn to half B (`half_b`) or A: the threads listed with a
    /// handle of ours (the halves' own, `set_priority`) get what they are
    /// given in that half; one that ended goes. Under the list's lock, as
    /// the title's own asks are: a thread it has just set otherwise is in
    /// the list no more.
    pub(super) fn turn_listed(half_b: bool) {
        let mut list = lifted();
        // A thread that ended goes (its handle is closed with it).
        // SAFETY: handles of ours, open while listed; a wait of no time.
        list.retain(|t| {
            let gone = t.handle != 0 && unsafe { WaitForSingleObject(t.handle as *mut c_void, 0) } == WAIT_OBJECT_0;
            if gone {
                // (Said, so that its halves are not counted on after it.)
                tracing::info!(thread = t.id, asked = t.asked, "VICTORY_METAL_AB (idle, title): a thread of the halves' list is gone (it ended); it is turned no more");
            }
            !gone
        });
        for t in list.iter().filter(|t| t.handle != 0) {
            // SAFETY: a handle of ours to a living thread.
            unsafe { set(t.handle as *mut c_void, t.given(half_b)) };
        }
    }

    pub(super) fn set_priority(mode: Mode, thread: *mut c_void, asked: i32) -> i32 {
        // The list is held over the call, so that the halves' thread never
        // sets a thread between the title's ask and its entry's change; and
        // the half is read under it, so that a turn of the halves is either
        // before this ask or sees its entry.
        let mut list = lifted();
        let given = given_in(mode, asked, lifted_now(asked));
        // SAFETY: the title's own handle and value, passed on.
        let ok = unsafe { set(thread, given) };
        // SAFETY: as above; 0 for a handle that is not a thread's.
        let id = unsafe { GetThreadId(thread) };
        if ok != 0 && id != 0 {
            list.retain(|t| t.id != id);
            // By halves an idle (or below-normal) thread is listed in half A
            // too, with a handle of ours for the halves' thread to turn it by.
            let turned = halves() == Some(asked) && given_in(mode, asked, true) != asked;
            if given != asked || turned {
                // SAFETY: a thread's number, of a thread that lives (the title holds a handle to it); null if refused.
                let handle = if turned { (unsafe { OpenThread(THREAD_SET_INFORMATION | SYNCHRONIZE, 0, id) }) as usize } else { 0 };
                if turned && handle == 0 {
                    tracing::warn!(thread = id, asked, "VICTORY_METAL_AB (idle, title): no handle to the thread; it stays as set now");
                }
                list.push(Lifted { id, asked, handle, record: false });
            }
            if turned {
                turn_with_the_halves();
            }
        }
        drop(list);
        if ok != 0 && id != 0 {
            // (`record`: the title set it itself, so it is of the lifted no more.)
            recorders().remove(&id);
        }
        if mode.log && ok != 0 && id != 0 {
            watched(|w| w.entry(id).or_default().asked = Some(asked));
        }
        static SEEN: AtomicU32 = AtomicU32::new(0);
        let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 || n.is_power_of_two() || mode.log {
            tracing::info!(
                n,
                thread = id,
                asked,
                given,
                ok,
                "VICTORY_THREAD_PRIORITY: the title set a thread's priority"
            );
        }
        ok
    }

    /// `record`: the threads lifted for their recording, each with its
    /// priority as macOS has it (base, current) as it last read it itself.
    static RECORDERS: Mutex<Option<HashMap<u32, Option<[u32; 2]>>>> = Mutex::new(None);

    fn recorders() -> impl std::ops::DerefMut<Target = HashMap<u32, Option<[u32; 2]>>> {
        struct Held(std::sync::MutexGuard<'static, Option<HashMap<u32, Option<[u32; 2]>>>>);
        impl std::ops::Deref for Held {
            type Target = HashMap<u32, Option<[u32; 2]>>;
            fn deref(&self) -> &Self::Target {
                self.0.as_ref().expect("made below")
            }
        }
        impl std::ops::DerefMut for Held {
            fn deref_mut(&mut self) -> &mut Self::Target {
                self.0.as_mut().expect("made below")
            }
        }
        let mut held = RECORDERS.lock().unwrap_or_else(|e| e.into_inner());
        held.get_or_insert_default();
        Held(held)
    }

    /// `record` (`victory_gpu::on_title_recording`): the calling thread, one
    /// of the title's, starts a command list's recording, for the first
    /// time (`first`) or the 64th since it was last told. At the first, a
    /// thread at normal is given above normal (in half B alone by halves,
    /// `VICTORY_METAL_AB=record`) and listed; a thread at anything else is
    /// left. At the others a listed thread reads its priority as macOS has
    /// it, for the line.
    pub(super) fn recording(first: bool) {
        // SAFETY: plain calls on the calling thread.
        let (me, id) = unsafe { (GetCurrentThread(), GetCurrentThreadId()) };
        if first {
            let mut list = lifted();
            // SAFETY: as above.
            if unsafe { get(me) } != NORMAL {
                return;
            }
            let by_halves = halves() == Some(NORMAL);
            let given = if lifted_now(NORMAL) { ABOVE_NORMAL } else { NORMAL };
            // SAFETY: as above.
            if unsafe { set(me, given) } == 0 {
                tracing::warn!(thread = id, "VICTORY_THREAD_PRIORITY=record: a recording thread was not lifted");
                return;
            }
            // SAFETY: this thread's own number; null if refused.
            let handle = if by_halves { (unsafe { OpenThread(THREAD_SET_INFORMATION | SYNCHRONIZE, 0, id) }) as usize } else { 0 };
            if by_halves && handle == 0 {
                tracing::warn!(thread = id, "VICTORY_METAL_AB=record: no handle to the thread; it stays as set now");
            }
            // (A thread that ended and whose number this one has is listed no more.)
            list.retain(|t| t.id != id);
            list.push(Lifted { id, asked: NORMAL, handle, record: true });
            drop(list);
            if by_halves {
                turn_with_the_halves();
            }
            recorders().insert(id, victory_gpu::metal_thread_mac_priority());
            record_line();
            static SAID: AtomicU32 = AtomicU32::new(0);
            if SAID.fetch_add(1, Ordering::Relaxed) < 32 {
                tracing::info!(thread = id, given, "VICTORY_THREAD_PRIORITY=record: a thread of the title's at normal started recording");
            }
        } else if let Some(mac) = recorders().get_mut(&id) {
            *mac = victory_gpu::metal_thread_mac_priority();
        }
    }

    /// `record`'s words for the line: how many threads are lifted and each
    /// with its priority as macOS has it, by number.
    pub(super) fn record_words(mut threads: Vec<(u32, Option<[u32; 2]>)>) -> String {
        threads.sort_unstable();
        let each: Vec<String> = threads
            .iter()
            .map(|(id, mac)| mac.map_or(format!("{id} (mac not read)"), |[base, current]| format!("{id} (mac {base}/{current})")))
            .collect();
        format!("VICTORY_THREAD_PRIORITY=record (5 s): recording threads lifted {}: {}", each.len(), each.join(", "))
    }

    /// Starts the thread that says `record`'s line every 5 s; a thread
    /// that is gone is of the lifted no more.
    fn record_line() {
        static LINE: std::sync::Once = std::sync::Once::new();
        LINE.call_once(|| {
            let line = || {
                loop {
                    std::thread::sleep(Duration::from_secs(5));
                    let mut threads = recorders();
                    threads.retain(|&id, _| {
                        // SAFETY: a thread's number; null if there is none. The handle is closed once.
                        unsafe {
                            let handle = OpenThread(THREAD_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, id);
                            let lives = !handle.is_null() && WaitForSingleObject(handle, 0) != WAIT_OBJECT_0;
                            if !handle.is_null() {
                                CloseHandle(handle);
                            }
                            lives
                        }
                    });
                    let words = record_words(threads.iter().map(|(&id, &mac)| (id, mac)).collect());
                    drop(threads);
                    tracing::info!("{words}");
                }
            };
            if std::thread::Builder::new().name("victory record priorities".into()).spawn(line).is_err() {
                tracing::warn!("VICTORY_THREAD_PRIORITY=record: its line's thread did not start");
            }
        });
    }

    pub(super) fn get_priority(thread: *mut c_void) -> i32 {
        // SAFETY: the title's own handle, passed on.
        let now = unsafe { get(thread) };
        // SAFETY: as above.
        let id = unsafe { GetThreadId(thread) };
        if id == 0 || (now != ABOVE_NORMAL && now != LOWEST) {
            return now;
        }
        let asked = lifted().iter().find(|t| t.id == id).map(|t| t.asked);
        read_back(now, asked)
    }

    /// A thread under `log`: the last priority the title gave it, its orders
    /// and submits since the last line, and its processor time (100 ns) as it
    /// measured it itself, with when: at the last line's end, and last.
    #[derive(Default)]
    struct Watched {
        asked: Option<i32>,
        ordered: [u64; 2],
        was: Option<(Instant, u64)>,
        is: Option<(Instant, u64)>,
        /// Its priority as macOS has it, base and current, as it last read it.
        mac: Option<[u32; 2]>,
        /// By halves: its orders, submits and time by half.
        halves: Halves,
    }

    /// The calling thread's processor time (100 ns), if it can be known.
    pub(super) fn own_time() -> Option<u64> {
        victory_gpu::metal_thread_cpu_ns().map(|ns| ns / 100)
    }

    /// Looks at the threads under `log`; the first look starts the thread
    /// that says the line.
    fn watched<T>(look: impl FnOnce(&mut HashMap<u32, Watched>) -> T) -> T {
        static WATCHED: Mutex<Option<HashMap<u32, Watched>>> = Mutex::new(None);
        static LINE: std::sync::Once = std::sync::Once::new();
        LINE.call_once(|| {
            let line = || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    watched(say);
                }
            };
            if std::thread::Builder::new().name("victory priorities".into()).spawn(line).is_err() {
                tracing::warn!("VICTORY_THREAD_PRIORITY=log: its thread did not start");
            }
        });
        look(WATCHED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
    }

    pub(super) fn ordered(submit: bool) {
        // SAFETY: a plain call.
        let id = unsafe { GetCurrentThreadId() };
        watched(|w| {
            let t = w.entry(id).or_default();
            t.ordered[usize::from(submit)] += 1;
            let half = halves().is_some().then(|| usize::from(victory_gpu::ab_half_b()));
            if let Some(half) = half {
                t.halves[half][usize::from(submit)] += 1;
            }
            // (Not at each of thousands of orders.)
            if t.is.is_none_or(|(at, _)| at.elapsed() >= Duration::from_millis(50))
                && let Some(time) = own_time()
            {
                // By half: the time since its last reading goes to the half
                // it is read in (readings are 50 ms apart or more, a half
                // seconds long).
                if let (Some(half), Some((at, before))) = (half, t.is) {
                    t.halves[half][2] += time.saturating_sub(before);
                    t.halves[half][3] += at.elapsed().as_nanos() as u64;
                }
                t.is = Some((Instant::now(), time));
                t.was = t.was.or(t.is);
                t.mac = victory_gpu::metal_thread_mac_priority();
            }
        });
    }

    /// The line: threads below normal, and those that ordered reads. One that
    /// is gone is forgotten.
    fn say(threads: &mut HashMap<u32, Watched>) {
        let mut said = Vec::new();
        threads.retain(|&id, t| {
            // SAFETY: a thread's number; null if there is none.
            let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id) };
            if handle.is_null() {
                return false;
            }
            // SAFETY: an open handle, closed once.
            let now = unsafe {
                let now = get(handle);
                CloseHandle(handle);
                now
            };
            // Between its first and last order of the window.
            let percent = match (t.was, t.is) {
                (Some((from, was)), Some((to, is))) if to > from + Duration::from_millis(500) => {
                    Some(is.saturating_sub(was) as f64 / 1e5 / to.duration_since(from).as_secs_f64())
                }
                _ => None,
            };
            t.was = t.is;
            let ordered = std::mem::take(&mut t.ordered);
            let halves = std::mem::take(&mut t.halves);
            if now < 0 || t.asked.is_some_and(|a| a < 0) || ordered != [0; 2] {
                let by_half = if super::halves().is_some() { half_words(&halves) } else { String::new() };
                said.push((id, super::words(id, t.asked, now, t.mac, percent, ordered) + &by_half));
            }
            true
        });
        said.sort_unstable();
        if !said.is_empty() {
            let said: Vec<String> = said.into_iter().map(|(_, s)| s).collect();
            tracing::info!("thread priorities (5 s; of one processor; reads ordered): {}", said.join("; "));
        }
    }

    pub(super) fn raise_current() {
        // SAFETY: a plain call on our own thread.
        if unsafe { set(GetCurrentThread(), ABOVE_NORMAL) } == 0 {
            tracing::warn!("VICTORY_THREAD_PRIORITY: a dstorage worker was not raised");
        }
    }
}

#[cfg(not(windows))]
mod host {
    use std::ffi::c_void;

    use super::Mode;

    pub(super) fn set_priority(_: Mode, _: *mut c_void, _: i32) -> i32 {
        0
    }

    pub(super) fn get_priority(_: *mut c_void) -> i32 {
        0
    }

    #[allow(dead_code)]
    pub(super) fn raise_current() {}

    pub(super) fn ordered(_: bool) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_values_turn_it_on() {
        assert_eq!(parse(None), Mode::default());
        assert_eq!(parse(Some("")), Mode::default());
        assert_eq!(parse(Some("1")), Mode::default());
        assert_eq!(parse(Some("ours")), Mode::default());
        assert_eq!(parse(Some("title")), mode_of(true, false));
        assert_eq!(parse(Some(" title_ds ")), mode_of(true, true));
        assert_eq!(parse(Some("ds")), mode_of(false, true));
        assert_eq!(parse(Some("DS")), Mode::default());
    }

    /// `log` lifts nothing, and says a thread's numbers.
    #[test]
    fn log_changes_no_priority() {
        let log = parse(Some("log"));
        assert!(log.log && !log.title && !log.streaming);
        for p in [-15, BELOW_NORMAL, 0, 15] {
            assert_eq!(given(log, p), p);
        }
        assert_eq!(words(40, Some(-15), -15, None, Some(0.25), [3, 1]), "40 (asked -15, has -15) 0.2% orders 3 submits 1");
        assert_eq!(words(7, None, 0, None, None, [0, 0]), "7 (asked -, has 0) time not known orders 0 submits 0");
        assert_eq!(
            words(564, Some(-15), -15, Some([0, 4]), Some(2.25), [9, 0]),
            "564 (asked -15, has -15, mac 0/4) 2.2% orders 9 submits 0"
        );
    }

    /// Under `ds` the title's threads keep what it asks for: the workers
    /// alone are raised.
    #[test]
    fn ds_lifts_no_title_thread() {
        let ds = parse(Some("ds"));
        assert!(ds.streaming && !ds.title);
        for p in [-15, -2, BELOW_NORMAL, 0, ABOVE_NORMAL, 2, 15] {
            assert_eq!(given(ds, p), p);
        }
    }

    /// `idle`: -15 becomes -2 and nothing else changes; by halves only in
    /// half B; the title reads back what it asked.
    #[test]
    fn idle_lifts_the_idle_threads_alone() {
        let idle = parse(Some("idle"));
        assert!(idle.idle && idle.log && !idle.title && !idle.streaming);
        for p in [LOWEST, BELOW_NORMAL, 0, ABOVE_NORMAL, 2, 15] {
            assert_eq!(given(idle, p), p);
        }
        assert_eq!((given(idle, IDLE), given_in(idle, IDLE, true), given_in(idle, IDLE, false)), (LOWEST, LOWEST, IDLE));
        assert_eq!(given(parse(Some("title")), IDLE), IDLE);
        // What the title reads back: its ask while the thread has what that ask is given.
        assert_eq!((read_back(LOWEST, Some(IDLE)), read_back(IDLE, Some(IDLE))), (IDLE, IDLE));
        assert_eq!((read_back(ABOVE_NORMAL, Some(BELOW_NORMAL)), read_back(0, Some(BELOW_NORMAL))), (BELOW_NORMAL, 0));
        assert_eq!((read_back(LOWEST, None), read_back(LOWEST, Some(BELOW_NORMAL)), read_back(ABOVE_NORMAL, Some(IDLE))), (LOWEST, LOWEST, ABOVE_NORMAL));
        // A thread's halves in the line: 2 % of a processor over 2 s, 10 % over 3 s.
        let halves = [[40, 3, 400_000, 2_000_000_000], [900, 60, 3_000_000, 3_000_000_000]];
        assert_eq!(half_words(&halves), " [half A: orders 40 submits 3 2.0%; half B: orders 900 submits 60 10.0%]");
        assert_eq!(half_words(&[[0; 4]; 2]), " [half A: orders 0 submits 0 time not known; half B: orders 0 submits 0 time not known]");
    }

    /// A thread the title sets idle runs at lowest, the title reads back
    /// idle, and a later ask is kept as asked.
    #[test]
    #[cfg(windows)]
    fn an_idle_thread_runs_at_lowest_and_reads_back_idle() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority as real};
        if std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "idle") {
            println!("SKIPPED an_idle_thread_runs_at_lowest_and_reads_back_idle: by halves (VICTORY_METAL_AB=idle) the frame's half says which");
            return;
        }
        std::thread::spawn(|| {
            let idle = parse(Some("idle"));
            // SAFETY: the pseudo-handle of this thread.
            let me = unsafe { GetCurrentThread() };
            assert_ne!(host::set_priority(idle, me, IDLE), 0);
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, LOWEST);
            assert_eq!(host::get_priority(me), IDLE);
            assert_ne!(host::set_priority(idle, me, LOWEST), 0);
            assert_eq!(host::get_priority(me), LOWEST, "the title's own -2 reads back as -2");
            assert_ne!(host::set_priority(idle, me, 0), 0);
            // SAFETY: as above.
            assert_eq!((unsafe { real(me) }, host::get_priority(me)), (0, 0));
        })
        .join()
        .unwrap();
    }

    /// `title` by halves (`VICTORY_METAL_AB=title`): +1 in half B alone; the
    /// halves' names go with their own switch alone.
    #[test]
    fn title_by_halves_lifts_in_half_b_alone() {
        let (title, idle) = (parse(Some("title")), parse(Some("idle")));
        assert_eq!((given_in(title, BELOW_NORMAL, true), given_in(title, BELOW_NORMAL, false)), (ABOVE_NORMAL, BELOW_NORMAL));
        assert_eq!(given_in(parse(Some("title_ds")), BELOW_NORMAL, false), BELOW_NORMAL);
        assert_eq!((given_in(title, IDLE, true), given_in(title, 0, true)), (IDLE, 0));
        assert_eq!((halves_named(title, Some(" title ")), halves_named(parse(Some("title_ds")), Some("title"))), (Some(BELOW_NORMAL), Some(BELOW_NORMAL)));
        assert_eq!((halves_named(title, Some("idle")), halves_named(idle, Some("title")), halves_named(title, None)), (None, None, None));
        assert_eq!((halves_named(idle, Some("idle")), halves_named(Mode::default(), Some("title"))), (Some(IDLE), None));
    }

    #[test]
    fn record_is_a_value_of_its_own() {
        let record = parse(Some("record"));
        assert_eq!(record, Mode { record: true, ..Mode::default() });
        // No ask of the title's is given otherwise with it.
        for asked in [IDLE, LOWEST, BELOW_NORMAL, NORMAL, ABOVE_NORMAL, 2, 15] {
            assert_eq!((given_in(record, asked, true), given_in(record, asked, false)), (asked, asked));
        }
        assert_eq!((halves_named(record, Some("record")), halves_named(record, Some("title"))), (Some(NORMAL), None));
        assert_eq!(halves_named(parse(Some("title")), Some("record")), None);
        // A thread lifted from normal reads back normal; one the title set above normal itself is not listed.
        assert_eq!((read_back(ABOVE_NORMAL, Some(NORMAL)), read_back(ABOVE_NORMAL, None), read_back(NORMAL, Some(NORMAL))), (NORMAL, ABOVE_NORMAL, NORMAL));
    }

    /// `record`: a thread at normal that starts recording runs above normal
    /// and reads back normal; one at another priority is left; and what the
    /// title asks later is what the thread has.
    #[test]
    #[cfg(windows)]
    fn a_recording_thread_at_normal_runs_above_normal() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, GetThreadPriority as real};
        if std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "record") {
            println!("SKIPPED a_recording_thread_at_normal_runs_above_normal: by halves (VICTORY_METAL_AB=record) the frame's half says which");
            return;
        }
        let record = parse(Some("record"));
        std::thread::spawn(move || {
            // SAFETY: the pseudo-handle and number of this thread.
            let (me, id) = unsafe { (GetCurrentThread(), GetCurrentThreadId()) };
            host::recording(true);
            // SAFETY: as above.
            assert_eq!((unsafe { real(me) }, host::get_priority(me)), (ABOVE_NORMAL, NORMAL));
            host::recording(false);
            assert!(host::record_words(vec![(id, None)]).ends_with(&format!("lifted 1: {id} (mac not read)")));
            // The title's own ask undoes it.
            assert_ne!(host::set_priority(record, me, BELOW_NORMAL), 0);
            // SAFETY: as above.
            assert_eq!((unsafe { real(me) }, host::get_priority(me)), (BELOW_NORMAL, BELOW_NORMAL));
            assert_ne!(host::set_priority(record, me, ABOVE_NORMAL), 0);
            assert_eq!(host::get_priority(me), ABOVE_NORMAL, "the title's own +1 reads back as +1");
        })
        .join()
        .unwrap();
        std::thread::spawn(|| {
            // SAFETY: the pseudo-handle of this thread.
            let me = unsafe { GetCurrentThread() };
            assert_ne!(host::set_priority(Mode::default(), me, 2), 0);
            host::recording(true);
            // SAFETY: as above.
            assert_eq!((unsafe { real(me) }, host::get_priority(me)), (2, 2), "a thread not at normal is left");
        })
        .join()
        .unwrap();
        assert_eq!(
            host::record_words(vec![(9, Some([36, 36])), (4, Some([31, 36]))]),
            "VICTORY_THREAD_PRIORITY=record (5 s): recording threads lifted 2: 4 (mac 31/36), 9 (mac 36/36)"
        );
    }

    /// By halves (`VICTORY_THREAD_PRIORITY=title` with
    /// `VICTORY_METAL_AB=title`, from the shell: both are read once): a
    /// thread the title sets below normal is listed with a handle of ours;
    /// the halves' turn gives it above normal in half B and below normal in
    /// half A, the title reads back below normal in both, and once the title
    /// sets it otherwise the turn leaves it alone.
    #[test]
    #[cfg(windows)]
    fn a_below_normal_thread_turns_with_the_halves() {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetCurrentThreadId, GetThreadPriority as real, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
        let name = "a_below_normal_thread_turns_with_the_halves";
        if halves() != Some(BELOW_NORMAL) {
            println!("SKIPPED {name}: needs VICTORY_THREAD_PRIORITY=title and VICTORY_METAL_AB=title");
            return;
        }
        // The thread's priority as it has it, read from here.
        let has = |id: u32| {
            // SAFETY: a living thread's number (it waits below); the handle is closed once.
            unsafe {
                let h = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id);
                assert!(!h.is_null());
                let p = real(h);
                CloseHandle(h);
                p
            }
        };
        let (to_main, from_thread) = std::sync::mpsc::channel::<u32>();
        let (to_thread, from_main) = std::sync::mpsc::channel::<i32>();
        let thread = std::thread::spawn(move || {
            // SAFETY: the pseudo-handle of this thread; plain calls.
            let (me, id) = unsafe { (GetCurrentThread(), GetCurrentThreadId()) };
            while let Ok(ask) = from_main.recv() {
                if ask == i32::MIN {
                    to_main.send(host::get_priority(me) as u32).unwrap();
                } else {
                    assert_ne!(host::set_priority(mode(), me, ask), 0);
                    to_main.send(id).unwrap();
                }
            }
        });
        let ask = |p: i32| {
            to_thread.send(p).unwrap();
            from_thread.recv().unwrap()
        };
        let reads = || ask(i32::MIN) as i32;
        let id = ask(BELOW_NORMAL);
        for half_b in [true, false, true, false] {
            host::turn_listed(half_b);
            let want = if half_b { ABOVE_NORMAL } else { BELOW_NORMAL };
            assert_eq!((has(id), reads()), (want, BELOW_NORMAL), "{name}: half B {half_b}");
        }
        // Set otherwise by the title: no longer turned.
        ask(0);
        host::turn_listed(true);
        assert_eq!((has(id), reads()), (0, 0), "{name}: after the title's own 0");
        drop(to_thread);
        thread.join().unwrap();
    }

    #[test]
    fn only_below_normal_is_lifted() {
        for mode in [parse(Some("title")), parse(Some("title_ds"))] {
            for p in [-15, -2, 0, 1, 2, 15] {
                assert_eq!(given(mode, p), p);
            }
            assert_eq!(given(mode, BELOW_NORMAL), ABOVE_NORMAL);
        }
        assert_eq!(given(Mode::default(), BELOW_NORMAL), BELOW_NORMAL);
    }

    /// A thread the title sets below normal runs above normal, the title
    /// reads back below normal, and a later normal ask is kept as asked.
    #[test]
    #[cfg(windows)]
    fn a_lifted_thread_reads_back_as_asked() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority as real};
        if std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "title") {
            println!("SKIPPED a_lifted_thread_reads_back_as_asked: by halves (VICTORY_METAL_AB=title) the frame's half says which");
            return;
        }
        std::thread::spawn(|| {
            let title = parse(Some("title"));
            // SAFETY: the pseudo-handle of this thread.
            let me = unsafe { GetCurrentThread() };
            assert_ne!(host::set_priority(title, me, BELOW_NORMAL), 0);
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, ABOVE_NORMAL);
            assert_eq!(host::get_priority(me), BELOW_NORMAL);
            assert_ne!(host::set_priority(title, me, 0), 0);
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, 0);
            assert_eq!(host::get_priority(me), 0);
            // Off: passed on unchanged.
            assert_ne!(host::set_priority(Mode::default(), me, BELOW_NORMAL), 0);
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, BELOW_NORMAL);
            assert_eq!(host::get_priority(me), BELOW_NORMAL);
            // A raised worker runs above normal.
            host::raise_current();
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, ABOVE_NORMAL);
        })
        .join()
        .unwrap();
    }
}
