//! macOS port (`VICTORY_PAUSE_WATCH=1` with `VICTORY_DSTORAGE_STATS=1`, both
//! off by default; log only): who wakes the title's thread that sends its
//! reads, inside a pause of the title's world.
//!
//! Why (a review of the image, 22 December): the title's reads are sent by
//! one thread (its function at +0x2592c50 of the image). With no request
//! to send it sleeps on an event, a wait with no time limit called from
//! +0x25933d5. It has no limit of work "a turn": its pace is set by
//! whoever puts the requests and sets that event. In the pauses on the
//! motorway the loader waits for reads for half the pause and more; this
//! says how long that thread slept on its event in a pause, how often it
//! was woken, and who set the event.
//!
//! With both switches the title's imports of `WaitForSingleObject`,
//! `SetEvent` and `ReleaseSemaphore` (kernel32, kernelbase, the synch API
//! set) are this module's (the object may be a semaphore: the image imports
//! both ways of signalling, and which wakes the thread is not known).
//! Each calls the host's function with the title's own arguments and gives
//! its result back: the events behave as they did.
//!
//! - The event is known by the wait, not by a guessed address: the first
//!   wait with no time limit whose caller in the title's image is at
//!   [`WAIT_RETURN`] names its handle and its thread. Until then every
//!   wait with no time limit looks at its caller (a stack capture of a few
//!   frames); after, a wait is one compare of the handle.
//! - That thread's sleeps on the event are kept (two readings of the clock
//!   a sleep), for a minute.
//! - A set of that event is kept only while a pause is on: the thread that
//!   set it and its callers in the title's image (eight at most). Outside
//!   a pause a set is one compare of the handle and one load.
//!
//! When a pause is over, one line "event watch in pause N": how long the
//! thread slept on the event in the pause and how long it was awake, how
//! many times it woke and in how many of the title's frames, how many sets
//! came through the title's `SetEvent` (fewer than the wakes: the event is
//! also set another way, our own runtime's or another call), and the sets
//! by thread and stack, the eight most frequent.
//!
//! Without both switches the two imports are not taken at all.
#![allow(non_snake_case)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::{HleModule, hle_export};

/// Where the wait of the thread that sends the reads returns to in that
/// thread's loop, from the image's base (a review of the image; KB N-641):
/// the loop's call at +0x25933d5 goes to a wrapper every part of the title
/// waits through (+0x2219570: no time limit, then the import), so the
/// wait's first caller in the image is the wrapper (+0x221957f) and its
/// second is the loop, here. The wait is known by the second.
const WAIT_RETURN: usize = 0x25933da;
/// The callers kept of a set, and the stacks named in a line.
const CALLERS: usize = 8;
const STACKS_NAMED: usize = 8;
/// How long sleeps are kept, and how many sets of one pause.
const KEPT: Duration = Duration::from_secs(60);
const SETS_KEPT: usize = 4096;

/// Both switches, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = victory_loader::pause_watch::wanted(std::env::var("VICTORY_PAUSE_WATCH").ok().as_deref())
            && std::env::var_os("VICTORY_DSTORAGE_STATS").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "VICTORY_PAUSE_WATCH=1 with VICTORY_DSTORAGE_STATS=1: the title's WaitForSingleObject and SetEvent pass through the event \
                 watch (log only): an \"event watch in pause\" line after every pause of kind 2"
            );
        }
        on
    })
}

/// The event's handle (0: not known yet; [`NOT_FOUND`]: looked for and
/// given up) and the thread that sleeps on it.
static EVENT: AtomicUsize = AtomicUsize::new(0);
/// No handle: the wait was not seen in [`LOOKS_MOST`] waits looked at, and
/// no more are looked at.
const NOT_FOUND: usize = usize::MAX;
const LOOKS_MOST: u32 = 20_000;
static SLEEPER: AtomicU32 = AtomicU32::new(0);
/// Waits with no time limit looked at before the event was known.
static LOOKED: AtomicU32 = AtomicU32::new(0);

/// A set of the event inside a pause: when, by which thread, its callers
/// in the title's image (offsets from the image's base; 0: none).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Stack {
    thread: u32,
    /// Through `ReleaseSemaphore`, not `SetEvent`.
    semaphore: bool,
    callers: [usize; CALLERS],
}

#[derive(Default)]
struct State {
    /// The thread's sleeps on the event that are over: from, to, the title's frame at the wake.
    sleeps: VecDeque<(Instant, Instant, u64)>,
    /// Its sleep going on, since when.
    sleeping: Option<Instant>,
    /// The sets kept (a pause was on): when and by whom.
    sets: VecDeque<(Instant, Stack)>,
    /// The last pause said.
    said: u32,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    f(STATE.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

/// The one line of the pause `number`, from `from` to `to`; `thread`: the
/// sleeper, if the event is known (`None`: it is not, after `looked` waits
/// with no time limit were looked at).
fn line(number: u32, from: Instant, to: Instant, state: &State, thread: Option<u32>, looked: u32) -> String {
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let whole = to.saturating_duration_since(from);
    let Some(thread) = thread else {
        return format!(
            "event watch in pause {number} ({:.0} ms): no wait with no time limit has returned to +{WAIT_RETURN:#x} of the title's image yet \
             ({looked} such waits looked at): the event of the thread that sends the reads is not known",
            ms(whole)
        );
    };
    // (The part of a sleep that lies in the pause.)
    let inside = |a: Instant, b: Instant| b.min(to).saturating_duration_since(a.max(from));
    let mut slept = Duration::ZERO;
    let (mut sleeps, mut wakes) = (0usize, 0usize);
    let mut frames = std::collections::BTreeSet::new();
    for &(a, b, frame) in &state.sleeps {
        let part = inside(a, b);
        if part > Duration::ZERO || (from <= b && b <= to) {
            slept += part;
            sleeps += 1;
        }
        if from <= b && b <= to {
            wakes += 1;
            frames.insert(frame);
        }
    }
    if let Some(a) = state.sleeping.filter(|&a| a < to) {
        slept += inside(a, to);
        sleeps += 1;
    }
    let mut by_stack: std::collections::BTreeMap<Stack, usize> = std::collections::BTreeMap::new();
    let mut sets = 0usize;
    for (at, stack) in &state.sets {
        if from <= *at && *at <= to {
            sets += 1;
            *by_stack.entry(*stack).or_default() += 1;
        }
    }
    let mut most: Vec<(Stack, usize)> = by_stack.into_iter().collect();
    most.sort_by_key(|&(stack, n)| (std::cmp::Reverse(n), stack));
    let named: Vec<String> = most
        .iter()
        .take(STACKS_NAMED)
        .map(|(stack, n)| {
            let callers: Vec<String> = stack.callers.iter().take_while(|&&c| c != 0).map(|c| format!("+{c:#x}")).collect();
            format!(
                "thread {}{} {n} times from {}",
                stack.thread,
                if stack.semaphore { " (ReleaseSemaphore)" } else { "" },
                if callers.is_empty() { "no caller in the title's image".to_owned() } else { callers.join(" < ") }
            )
        })
        .collect();
    let others: usize = most.iter().skip(STACKS_NAMED).map(|&(_, n)| n).sum();
    format!(
        "event watch in pause {number} ({:.0} ms): thread {thread} (its wait returns to +{WAIT_RETURN:#x}) slept {:.0} ms on its event in {sleeps} \
         sleeps and was awake {:.0} ms; it woke {wakes} times, in {} frames of the title; sets of the event through the title's SetEvent or ReleaseSemaphore: {sets}{}{}",
        ms(whole),
        ms(slept),
        ms(whole.saturating_sub(slept)),
        frames.len(),
        if named.is_empty() { String::new() } else { format!(": {}", named.join("; ")) },
        if others == 0 { String::new() } else { format!("; {others} more from other stacks") }
    )
}

/// A pause that is over and not said yet is said; old records go.
fn tick(now: Instant) {
    let Some((number, from, Some(to))) = victory_loader::pause_watch::kind2_span() else { return };
    let said = with(|state| {
        if state.said == number {
            return None;
        }
        state.said = number;
        let event = EVENT.load(Relaxed);
        let said = line(number, from, to, state, (event != 0 && event != NOT_FOUND).then(|| SLEEPER.load(Relaxed)), LOOKED.load(Relaxed));
        while state.sleeps.front().is_some_and(|&(_, b, _)| now.saturating_duration_since(b) > KEPT) {
            state.sleeps.pop_front();
        }
        // (The sets of the pause just said, and any before it.)
        while state.sets.front().is_some_and(|&(at, _)| at <= to) {
            state.sets.pop_front();
        }
        Some(said)
    });
    if let Some(said) = said {
        tracing::info!("{said}");
    }
}

/// A sleep of the thread on its event is over: kept, and a pause over is said.
fn slept(began: Instant, ended: Instant, frame: u64) {
    with(|state| {
        state.sleeping = None;
        state.sleeps.push_back((began, ended, frame));
        while state.sleeps.front().is_some_and(|&(_, b, _)| ended.saturating_duration_since(b) > KEPT) {
            state.sleeps.pop_front();
        }
    });
    tick(ended);
}

/// The event was set by `stack` while a pause was on.
fn set(at: Instant, stack: Stack) {
    with(|state| {
        if state.sets.len() < SETS_KEPT {
            state.sets.push_back((at, stack));
        }
    });
}

/// (For `super::wait_lag` too.)
#[cfg(windows)]
pub(super) use host::title_callers;

#[cfg(windows)]
mod host {
    use super::*;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::core::BOOL;
    use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
    use windows_sys::Win32::System::Threading::{GetCurrentThreadId, INFINITE};

    /// The callers of this thread that lie in the title's image, nearest
    /// first, as offsets from the image's base; 0 where there are no more.
    pub(in crate::modules) fn title_callers() -> [usize; CALLERS] {
        let mut frames = [std::ptr::null_mut::<c_void>(); 24];
        // SAFETY: a buffer of ours of the length given; no hash asked for.
        let n = unsafe { RtlCaptureStackBackTrace(0, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) } as usize;
        let mut callers = [0usize; CALLERS];
        let mut k = 0;
        for &frame in &frames[..n.min(frames.len())] {
            if k == CALLERS {
                break;
            }
            if let Some(offset) = victory_loader::title_offset(frame as usize) {
                callers[k] = offset;
                k += 1;
            }
        }
        callers
    }

    /// Tests: a pause is on, whatever the pause watch says.
    #[cfg(test)]
    pub(super) static PAUSE_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    fn pause_on() -> bool {
        #[cfg(test)]
        if PAUSE_ON.load(Relaxed) {
            return true;
        }
        victory_loader::pause_watch::kind2() != 0
    }

    pub(super) extern "system" fn WaitForSingleObject(handle: HANDLE, ms: u32) -> u32 {
        use windows_sys::Win32::System::Threading::WaitForSingleObject as host_wait;
        let mut event = EVENT.load(Relaxed);
        if event == 0 && ms == INFINITE && !handle.is_null() {
            // (Not known yet: is this the wait of the thread that sends the reads?)
            // A limit on the looks (a review's condition): the title waits with no time limit
            // thousands of times a second (its workers wait for work), and every look is a stack
            // capture. Should the wait never be seen (the capture does not pass the title's wrapper,
            // or the address is another), the looking would go on through the whole run.
            if LOOKED.fetch_add(1, Relaxed) + 1 > LOOKS_MOST {
                EVENT.store(NOT_FOUND, Relaxed);
                tracing::warn!(
                    "event watch: no wait with no time limit returned to +{WAIT_RETURN:#x} of the title's image in {LOOKS_MOST} waits looked at: \
                     the watch stops looking (its line after a pause says the event is not known)"
                );
                // SAFETY: the title's own arguments, to the host's function.
                return unsafe { host_wait(handle, ms) };
            }
            // (Its first two callers in the image: the title's wrapper of the wait, then the loop.)
            if title_callers()[..2].contains(&WAIT_RETURN) {
                // SAFETY: no arguments.
                let thread = unsafe { GetCurrentThreadId() };
                SLEEPER.store(thread, Relaxed);
                EVENT.store(handle as usize, Relaxed);
                event = handle as usize;
                tracing::info!(
                    thread,
                    handle = handle as usize,
                    "event watch: the event of the title's thread that sends the reads is known (its wait returned to +{WAIT_RETURN:#x})"
                );
            } else {
                tick(Instant::now());
            }
        }
        if event == 0 || event == NOT_FOUND || handle as usize != event {
            // SAFETY: the title's own arguments, to the host's function.
            return unsafe { host_wait(handle, ms) };
        }
        let began = Instant::now();
        with(|state| state.sleeping = Some(began));
        // SAFETY: the title's own arguments, to the host's function.
        let result = unsafe { host_wait(handle, ms) };
        slept(began, Instant::now(), victory_gpu::frame::number());
        result
    }

    /// The watched object is signalled through one of the title's imports, while a pause is on: kept.
    fn signalled(handle: HANDLE, semaphore: bool) {
        if handle as usize == EVENT.load(Relaxed) && !handle.is_null() && handle as usize != NOT_FOUND && pause_on() {
            // SAFETY: no arguments.
            let thread = unsafe { GetCurrentThreadId() };
            set(Instant::now(), Stack { thread, semaphore, callers: title_callers() });
        }
    }

    pub(super) extern "system" fn SetEvent(handle: HANDLE) -> BOOL {
        use windows_sys::Win32::System::Threading::SetEvent as host_set;
        signalled(handle, false);
        // SAFETY: the title's own argument, to the host's function.
        unsafe { host_set(handle) }
    }

    /// (The object the thread waits on may be a semaphore: the image imports
    /// this beside `SetEvent`, and which of them wakes the thread is not
    /// known from the image.)
    pub(super) extern "system" fn ReleaseSemaphore(handle: HANDLE, count: i32, previous: *mut i32) -> BOOL {
        use windows_sys::Win32::System::Threading::ReleaseSemaphore as host_release;
        signalled(handle, true);
        // SAFETY: the title's own arguments, to the host's function.
        unsafe { host_release(handle, count, previous) }
    }
}

#[cfg(windows)]
pub(crate) fn module() -> HleModule {
    use host::{ReleaseSemaphore, SetEvent, WaitForSingleObject};
    HleModule {
        name: "event_watch",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-synch-*"],
        exports: vec![hle_export!(WaitForSingleObject), hle_export!(SetEvent), hle_export!(ReleaseSemaphore)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The line: the sleeps cut at the pause's ends, the one going on at
    /// its end counted, the wakes and their frames, and the sets by thread
    /// and stack, the most frequent first; sets outside the pause are not
    /// its own.
    #[test]
    fn the_line_gives_the_sleeps_in_the_pause_and_who_set_the_event() {
        let zero = Instant::now();
        let t = |ms: u64| zero + Duration::from_millis(1000 + ms);
        let stack = |thread: u32, callers: &[usize]| {
            let mut all = [0usize; CALLERS];
            all[..callers.len()].copy_from_slice(callers);
            Stack { thread, semaphore: thread == 9, callers: all }
        };
        let mut state = State::default();
        // (A sleep that began before the pause; two inside it; one going on at its end.)
        state.sleeps.extend([(zero, t(100), 50), (t(150), t(400), 52), (t(410), t(600), 52)]);
        state.sleeping = Some(t(900));
        let (a, b) = (stack(7, &[0x111, 0x222]), stack(9, &[]));
        state.sets.extend([(zero, a), (t(100), a), (t(400), a), (t(600), b), (t(2000), b)]);
        assert_eq!(
            line(3, t(0), t(1000), &state, Some(492), 5),
            "event watch in pause 3 (1000 ms): thread 492 (its wait returns to +0x25933da) slept 640 ms on its event in 4 sleeps and was awake \
             360 ms; it woke 3 times, in 2 frames of the title; sets of the event through the title's SetEvent or ReleaseSemaphore: 3: thread \
             7 2 times from +0x111 < +0x222; thread 9 (ReleaseSemaphore) 1 times from no caller in the title's image"
        );
        // The event not known: said so, with how many waits were looked at.
        assert!(line(3, t(0), t(1000), &state, None, 5).ends_with("(5 such waits looked at): the event of the thread that sends the reads is not known"));
    }

    /// The set reaches the event and is counted: a thread sleeping on an
    /// event through our wait is woken by a set through ours, the wait
    /// gives the host's result, and the sleep and the set are kept.
    #[cfg(windows)]
    #[test]
    fn a_set_through_the_watch_wakes_the_sleeper_and_is_counted() {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentThreadId, INFINITE};
        // (It starts a thread: one at a time with the tests that need an address to stay free.)
        let _one = crate::modules::xmem::ADDRESS_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: an event of ours, auto-reset, not set.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(!event.is_null());
        let handle = event as usize;
        // (An event that is not the watched one passes through: the host's results.)
        assert_eq!(host::WaitForSingleObject(event, 0), WAIT_TIMEOUT);
        assert_ne!(host::SetEvent(event), 0);
        assert_eq!(host::WaitForSingleObject(event, 0), WAIT_OBJECT_0);
        // The watched one (named here by hand: the test's wait does not return into the title's image).
        EVENT.store(handle, Relaxed);
        host::PAUSE_ON.store(true, Relaxed);
        let before = with(|state| (state.sleeps.len(), state.sets.len()));
        let sleeper = std::thread::spawn(move || host::WaitForSingleObject(handle as *mut c_void, INFINITE));
        std::thread::sleep(Duration::from_millis(30));
        assert!(!sleeper.is_finished(), "the wait returned with no set");
        assert!(with(|state| state.sleeping.is_some()));
        assert_ne!(host::SetEvent(event), 0);
        assert_eq!(sleeper.join().expect("the sleeper"), WAIT_OBJECT_0);
        let (sleeps, sets, last) = with(|state| (state.sleeps.len(), state.sets.len(), state.sets.back().copied()));
        assert_eq!((sleeps, sets), (before.0 + 1, before.1 + 1));
        // SAFETY: no arguments.
        assert_eq!(last.expect("the set").1.thread, unsafe { GetCurrentThreadId() });
        assert!(with(|state| state.sleeps.back().is_some_and(|&(a, b, _)| b.duration_since(a) >= Duration::from_millis(25))));
        // Outside a pause a set is not kept, and still sets.
        host::PAUSE_ON.store(false, Relaxed);
        assert_ne!(host::SetEvent(event), 0);
        assert_eq!(with(|state| state.sets.len()), sets);
        assert_eq!(host::WaitForSingleObject(event, 0), WAIT_OBJECT_0);
        EVENT.store(0, Relaxed);
        // SAFETY: ours, no longer used.
        unsafe { CloseHandle(event) };
    }
}
