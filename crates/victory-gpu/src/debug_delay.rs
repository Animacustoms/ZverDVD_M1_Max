//! mac: a probe of the frame's path (`VICTORY_DEBUG_DELAY_US=<place>:<us>`,
//! off by default; experiment 2 of the 11 December review).
//!
//! With the switch, every call that passes the named place spins for the
//! given microseconds on the calling thread (a busy wait: the thread keeps
//! its core, as the work it stands for would). Where the place lies on the
//! frame's path, the frame grows by what the spins add up to on that path;
//! where it does not, the frame stays as it was. The places:
//!
//! - `execute`: the entry of `ExecuteCommandLists` on the Metal path
//!   (`metal::queue::execute`, on the title's submitting thread), before
//!   the heap sync;
//! - `close`: the entry of a command list's `Close` on the Metal path
//!   (`list::metal`, on the title's recording threads);
//! - `close_main`, `close_rest`: the same place, on the main recording
//!   thread alone and on every other one (the probe of 17 December: which
//!   of them the frame waits for). The main one is the thread that closed
//!   the first list of the process: before the world one thread closes them
//!   all, and it is the one that then closes 77 to 85 a frame (nine logs of
//!   series 2). Should another thread have closed that first list, the main
//!   one becomes, at each line, the thread that closed the most lists since
//!   the line before; the line says its number;
//! - `fault`: our handler of writes to guarded blocks (`watch`), once the
//!   exception is known to be a write, before any lock is taken.
//!
//! The calls and the time spun are said every 5 s (from `execute`, which
//! runs every frame: never from the fault handler, which must not
//! allocate), so a run says what it added per frame: the main recording
//! thread's and the others' apart.
//!
//! `VICTORY_METAL_AB=delay`: the spins only in every other 64 frames (half
//! B, as `put_off::skip_ready`), and the line says each half's frames and
//! time by the clock, so one run holds both.

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Where the probe spins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Place {
    Execute,
    Close,
    Fault,
}

/// Which of the threads that pass the place spin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Who {
    All,
    /// The main recording thread ([`main_thread`]).
    Main,
    /// Every thread but it.
    Rest,
}

/// The probe as set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Setting {
    place: Place,
    who: Who,
    us: u64,
    /// Only in half B (`VICTORY_METAL_AB=delay`).
    halves: bool,
}

impl Setting {
    fn name(self) -> &'static str {
        match self.who {
            Who::All => self.place.name(),
            Who::Main => "close_main",
            Who::Rest => "close_rest",
        }
    }
}

impl Place {
    fn name(self) -> &'static str {
        match self {
            Place::Execute => "execute",
            Place::Close => "close",
            Place::Fault => "fault",
        }
    }
}

/// `<place>:<us>` with a known place and 1 to 1,000,000 microseconds; else
/// none (the probe is off).
fn parse(value: Option<&str>) -> Option<(Place, Who, u64)> {
    let (place, us) = value?.trim().split_once(':')?;
    let (place, who) = match place.trim() {
        "execute" => (Place::Execute, Who::All),
        "close" => (Place::Close, Who::All),
        "close_main" => (Place::Close, Who::Main),
        "close_rest" => (Place::Close, Who::Rest),
        "fault" => (Place::Fault, Who::All),
        _ => return None,
    };
    let us: u64 = us.trim().parse().ok()?;
    (1..=1_000_000).contains(&us).then_some((place, who, us))
}

/// The setting (read once; said once). Read it before the fault handler
/// can run: the first read logs.
pub(crate) fn setting() -> Option<Setting> {
    static ON: OnceLock<Option<Setting>> = OnceLock::new();
    *ON.get_or_init(|| {
        let value = std::env::var("VICTORY_DEBUG_DELAY_US").ok();
        let halves = std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "delay");
        let on = parse(value.as_deref()).map(|(place, who, us)| Setting { place, who, us, halves });
        match (on, value) {
            (Some(on), _) => tracing::info!(
                place = on.name(),
                us = on.us,
                halves = on.halves,
                "VICTORY_DEBUG_DELAY_US: every call at this place spins this long (a probe of the frame's path; with VICTORY_METAL_AB=delay only in every other 64 frames)"
            ),
            (None, Some(value)) => {
                tracing::warn!(value, "VICTORY_DEBUG_DELAY_US: not <execute|close|close_main|close_rest|fault>:<1-1000000>; the probe is off")
            }
            (None, None) if halves => tracing::warn!("VICTORY_METAL_AB=delay does nothing: VICTORY_DEBUG_DELAY_US is not set"),
            (None, None) => {}
        }
        on
    })
}

/// The calls that spun and the time spun: the main recording thread's, the
/// others'.
static CALLS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static SPUN_NS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The main recording thread's number, 0 until a list is closed.
static MAIN: AtomicU32 = AtomicU32::new(0);

/// The threads that closed lists since the last line and how many each:
/// a thread takes the first free row (number 0) and keeps it; past the rows
/// a thread is not counted.
struct Closers {
    threads: [AtomicU32; 16],
    lists: [AtomicU64; 16],
}

static CLOSERS: Closers = Closers::new();

impl Closers {
    const fn new() -> Closers {
        Closers { threads: [const { AtomicU32::new(0) }; 16], lists: [const { AtomicU64::new(0) }; 16] }
    }

    /// `thread` closed a list. No allocation, no lock.
    fn closed(&self, thread: u32) {
        for (row, lists) in self.threads.iter().zip(&self.lists) {
            let at = match row.compare_exchange(0, thread, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => thread,
                Err(at) => at,
            };
            if at == thread {
                lists.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    }

    /// The thread that closed the most lists since the last call, if any
    /// closed one; the counts start again.
    fn most(&self) -> Option<u32> {
        let counts = self.threads.iter().zip(&self.lists);
        let (lists, thread) = counts.map(|(t, n)| (n.swap(0, Ordering::Relaxed), t.load(Ordering::Relaxed))).max()?;
        (lists != 0).then_some(thread)
    }
}

/// Whether `thread` is the main recording thread by `main`: the first to
/// ask is, from then on.
fn main_thread(main: &AtomicU32, thread: u32) -> bool {
    match main.compare_exchange(0, thread, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => true,
        Err(first) => first == thread,
    }
}

fn thread() -> u32 {
    #[cfg(windows)]
    // SAFETY: a plain query.
    return unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    #[cfg(not(windows))]
    1
}

#[cfg(windows)]
use crate::list::metal::{frames_by_half, half_b};
#[cfg(not(windows))]
fn half_b(_frame: u64) -> bool {
    false
}
#[cfg(not(windows))]
fn frames_by_half(from: u64, to: u64) -> [u64; 2] {
    [to - from, 0]
}

/// Spins here if the probe names `place`, for this thread, in this half. No
/// allocation, no lock.
pub(crate) fn here(place: Place) {
    let Some(on) = setting() else { return };
    if on.place != place {
        return;
    }
    // (The main recording thread is known from the first list closed,
    // whichever threads the probe is for, and in either half.)
    let main = place == Place::Close && {
        let thread = thread();
        CLOSERS.closed(thread);
        main_thread(&MAIN, thread)
    };
    if (on.who == Who::Main && !main) || (on.who == Who::Rest && main) {
        return;
    }
    if on.halves && !half_b(crate::frame::current()) {
        return;
    }
    let start = Instant::now();
    let wait = Duration::from_micros(on.us);
    while start.elapsed() < wait {
        std::hint::spin_loop();
    }
    let by = usize::from(!main);
    CALLS[by].fetch_add(1, Ordering::Relaxed);
    SPUN_NS[by].fetch_add(start.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

/// What [`report`] keeps between its calls.
struct Said {
    last: Instant,
    /// The call before this one, and the frame it was in.
    seen: Instant,
    frame: u64,
    /// The window's time by the clock and frames begun, by half (A, B).
    ns: [u64; 2],
    frames: [u64; 2],
}

/// Every 5 s, with the probe on: the calls that spun and the time spun
/// since the last line, the main recording thread's and the others' (at
/// `execute` and `fault` no thread is the main one: `main` is 0 until a
/// list is closed, and every call is of the rest); with
/// `VICTORY_METAL_AB=delay`, each half's frames and time by the clock (the
/// time since the call before goes to the half of the frame this call is
/// in).
pub(crate) fn report() {
    let Some(on) = setting() else { return };
    static SAID: OnceLock<std::sync::Mutex<Said>> = OnceLock::new();
    let frame = crate::frame::current();
    let said = SAID.get_or_init(|| {
        let now = Instant::now();
        std::sync::Mutex::new(Said { last: now, seen: now, frame, ns: [0; 2], frames: [0; 2] })
    });
    let Ok(mut said) = said.try_lock() else {
        return;
    };
    let now = Instant::now();
    if on.halves {
        said.ns[usize::from(half_b(frame))] += now.duration_since(said.seen).as_nanos() as u64;
        let by = frames_by_half(said.frame, frame);
        said.frames[0] += by[0];
        said.frames[1] += by[1];
    }
    said.seen = now;
    said.frame = frame;
    if now.duration_since(said.last) < Duration::from_secs(5) {
        return;
    }
    let secs = now.duration_since(said.last).as_secs_f64();
    said.last = now;
    // The main recording thread from here on: the one that closed the most
    // lists in this window (the same one, where the first to close was it).
    if let Some(most) = CLOSERS.most() {
        let was = MAIN.swap(most, Ordering::Relaxed);
        if was != most {
            tracing::warn!(was, now = most, "VICTORY_DEBUG_DELAY_US: the main recording thread is another: the one that closed the most lists since the last line");
        }
    }
    let calls = [0, 1].map(|by| CALLS[by].swap(0, Ordering::Relaxed));
    let ms = [0, 1].map(|by| format!("{:.1}", SPUN_NS[by].swap(0, Ordering::Relaxed) as f64 / 1e6));
    let (ns, frames) = (std::mem::take(&mut said.ns), std::mem::take(&mut said.frames));
    let (place, us, main) = (on.name(), on.us, MAIN.load(Ordering::Relaxed));
    let (main_calls, rest_calls, main_spun_ms, rest_spun_ms) = (calls[0], calls[1], &ms[0], &ms[1]);
    let secs = format!("{secs:.2}");
    if on.halves {
        let [a_ms, b_ms] = ns.map(|ns| format!("{:.1}", ns as f64 / 1e6));
        tracing::info!(
            place,
            us,
            main,
            main_calls,
            main_spun_ms,
            rest_calls,
            rest_spun_ms,
            secs,
            a_frames = frames[0],
            a_ms,
            b_frames = frames[1],
            b_ms,
            "VICTORY_DEBUG_DELAY_US: spun since the last line"
        );
    } else {
        tracing::info!(
            place,
            us,
            main,
            main_calls,
            main_spun_ms,
            rest_calls,
            rest_spun_ms,
            secs,
            "VICTORY_DEBUG_DELAY_US: spun since the last line"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_and_microseconds_turn_the_probe_on() {
        assert_eq!(parse(Some("execute:10000")), Some((Place::Execute, Who::All, 10_000)));
        assert_eq!(parse(Some(" close : 250 ")), Some((Place::Close, Who::All, 250)));
        assert_eq!(parse(Some("fault:1")), Some((Place::Fault, Who::All, 1)));
    }

    #[test]
    fn the_close_of_the_main_thread_and_of_the_rest_are_places_of_their_own() {
        assert_eq!(parse(Some("close_main:430")), Some((Place::Close, Who::Main, 430)));
        assert_eq!(parse(Some("close_rest:430")), Some((Place::Close, Who::Rest, 430)));
        let named = |who| Setting { place: Place::Close, who, us: 430, halves: false }.name();
        assert_eq!([named(Who::All), named(Who::Main), named(Who::Rest)], ["close", "close_main", "close_rest"]);
    }

    #[test]
    fn the_thread_that_closed_the_most_lists_is_found_and_the_counts_start_again() {
        let closers = Closers::new();
        assert_eq!(closers.most(), None);
        for thread in [472, 468, 468, 560, 468, 560] {
            closers.closed(thread);
        }
        assert_eq!(closers.most(), Some(468));
        assert_eq!(closers.most(), None, "counted anew");
        closers.closed(560);
        assert_eq!(closers.most(), Some(560));
        // Past the rows a thread is not counted, and those in them still are.
        for thread in 1..=40 {
            closers.closed(thread);
        }
        closers.closed(468);
        closers.closed(468);
        assert_eq!(closers.most(), Some(468));
    }

    #[test]
    fn the_first_thread_to_close_a_list_is_the_main_one() {
        let main = AtomicU32::new(0);
        assert!(main_thread(&main, 468));
        assert!(!main_thread(&main, 560));
        assert!(main_thread(&main, 468));
        assert!(!main_thread(&main, 564));
        assert_eq!(main.load(Ordering::Relaxed), 468);
    }

    #[test]
    fn anything_else_leaves_it_off() {
        for value in [
            None,
            Some(""),
            Some("execute"),
            Some("execute:0"),
            Some("execute:x"),
            Some("present:100"),
            Some("close:1000001"),
            Some("close_main"),
            Some("close_all:430"),
        ] {
            assert_eq!(parse(value), None, "{value:?}");
        }
    }
}
