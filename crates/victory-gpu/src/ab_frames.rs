//! mac: the frames' times by half of a run whose `VICTORY_METAL_AB` names a
//! switch of the runtime's (`skip_ready`, `delay`, `view_nolock`,
//! `close_slots`, `w_cheap`, `buf_nowatch`, `tex_early`, `mips_outside`, `typed`, `steps`, `first_piece`, `sync_ahead`, and `victory_hle`'s `idle`, `title`, `record`, `yield` and `read`): a line
//! every 5 s with each half's frames, their time from one present to the
//! next, the frames of over 100 ms and the longest. A mean alone does not
//! say what a switch does to the slow frames.
//!
//! Those switches' halves go by the frame's number (`list::metal::half_b`
//! of [`crate::frame::current`]), not by the bridge's presents as the
//! bridge's own do (its "ab frames" line has the same three numbers for
//! them), so they are counted here: a frame is of the half its present
//! falls in.

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The names whose halves are the runtime's.
const NAMES: [&str; 17] = [
    "skip_ready", "delay", "view_nolock", "close_slots", "w_cheap", "buf_nowatch", "tex_early", "mips_outside", "typed", "idle", "title", "record", "yield",
    "read",
    "steps", "first_piece", "sync_ahead",
];

/// A frame longer than this is a slow one.
const SLOW: Duration = Duration::from_millis(100);

fn named(ab: Option<&str>) -> Option<&'static str> {
    let ab = ab?.trim();
    NAMES.into_iter().find(|&name| name == ab)
}

/// The run's name of them, if it has one (read once).
pub(crate) fn name() -> Option<&'static str> {
    static NAME: OnceLock<Option<&'static str>> = OnceLock::new();
    *NAME.get_or_init(|| named(std::env::var("VICTORY_METAL_AB").ok().as_deref()))
}

/// What the bridge counts a pause of this frame to (`metal::hole_lists`):
/// 0 without halves, 1 in the first frames after a turn (counted to none),
/// else 2 and the place in [`crate::frame::PAIRS`]; without
/// `VICTORY_METAL_AB2` 2 is half A and 4 half B.
pub(crate) fn half() -> u32 {
    half_of(name().is_some(), crate::frame::second_halves().is_some(), crate::frame::current())
}

fn half_of(first: bool, second: bool, frame: u64) -> u32 {
    use crate::frame::{HALF_FRAMES, SECOND_HALF_FRAMES, TURN_FRAMES, half_b, second_half_b};
    if !first && !second {
        return 0;
    }
    if frame % if second { SECOND_HALF_FRAMES } else { HALF_FRAMES } < TURN_FRAMES {
        return 1;
    }
    2 + (u32::from(first && half_b(frame)) << 1 | u32::from(second && second_half_b(frame)))
}

/// A half's frames since the last line.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
struct Half {
    frames: u64,
    time: Duration,
    slow: u64,
    longest: Duration,
}

impl Half {
    const NONE: Half = Half { frames: 0, time: Duration::ZERO, slow: 0, longest: Duration::ZERO };

    fn add(&mut self, took: Duration) {
        self.frames += 1;
        self.time += took;
        self.slow += u64::from(took > SLOW);
        self.longest = self.longest.max(took);
    }

    fn text(&self) -> String {
        format!(
            "frames {}, frame time {:.1} ms, frames over 100 ms {}, the longest {:.1} ms",
            self.frames,
            self.time.as_secs_f64() * 1e3,
            self.slow,
            self.longest.as_secs_f64() * 1e3
        )
    }
}

/// The frames of `N` parts of a run: its halves, or the pairs of halves of
/// two switches.
struct Window<const N: usize> {
    /// The present before, and the line before.
    last: Option<Instant>,
    said: Option<Instant>,
    halves: [Half; N],
}

impl<const N: usize> Window<N> {
    const NEW: Window<N> = Window { last: None, said: None, halves: [Half::NONE; N] };

    /// A present at `now`, in a frame of part `at` (`None`: counted to none):
    /// the parts' text if a line is due (5 s from the last, or from the
    /// first present).
    fn presented_in(&mut self, now: Instant, at: Option<usize>) -> Option<[String; N]> {
        if let Some(last) = self.last.replace(now)
            && let Some(at) = at
        {
            self.halves[at].add(now.duration_since(last));
        }
        if now.duration_since(*self.said.get_or_insert(now)) < Duration::from_secs(5) {
            return None;
        }
        self.said = Some(now);
        Some(std::mem::replace(&mut self.halves, [Half::NONE; N]).map(|h| h.text()))
    }
}

impl Window<2> {
    /// A present at `now`, in half B or not.
    fn presented(&mut self, now: Instant, b: bool) -> Option<[String; 2]> {
        self.presented_in(now, Some(usize::from(b)))
    }
}

#[cfg(windows)]
use crate::list::metal::half_b;
#[cfg(not(windows))]
fn half_b(_frame: u64) -> bool {
    false
}

/// A frame was presented.
pub(crate) fn presented() {
    if let Some(second) = crate::frame::second_halves() {
        presented_in_pair(second);
    }
    let Some(name) = name() else { return };
    static WINDOW: Mutex<Window<2>> = Mutex::new(Window::NEW);
    let b = half_b(crate::frame::current());
    let due = WINDOW.lock().unwrap_or_else(|e| e.into_inner()).presented(Instant::now(), b);
    if let Some([a, b]) = due {
        tracing::info!("ab frames {name} (5 s; halves by the frame's number): A {a}; B {b}");
    }
}

/// With `VICTORY_METAL_AB2`: a line of its own, by the pairs of both
/// switches' halves ([`crate::frame::pair`]), without the frames after a turn.
fn presented_in_pair(second: &str) {
    static PAIRS: Mutex<Window<4>> = Mutex::new(Window::NEW);
    let at = crate::frame::pair(crate::frame::current());
    let due = PAIRS.lock().unwrap_or_else(|e| e.into_inner()).presented_in(Instant::now(), at);
    if let Some(parts) = due {
        tracing::info!("{}", pairs_line(name().unwrap_or("none"), second, &parts));
    }
}

fn pairs_line(first: &str, second: &str, parts: &[String; 4]) -> String {
    let parts: Vec<String> = crate::frame::PAIRS.iter().zip(parts).map(|(pair, text)| format!("{pair} {text}")).collect();
    format!(
        "frames by both halves (5 s; first letter VICTORY_METAL_AB={first}, second VICTORY_METAL_AB2={second}; \
         the first {} frames after a turn left out): {}",
        crate::frame::TURN_FRAMES,
        parts.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_runtimes_own_names_are_counted_here() {
        assert_eq!(named(Some(" delay ")), Some("delay"));
        assert_eq!(named(Some("view_nolock")), Some("view_nolock"));
        assert_eq!(named(Some("skip_ready")), Some("skip_ready"));
        assert_eq!(named(Some("close_slots")), Some("close_slots"));
        assert_eq!(named(Some("w_cheap")), Some("w_cheap"));
        assert_eq!(named(Some("typed")), Some("typed"));
        assert_eq!(named(Some("record")), Some("record"));
        assert_eq!(named(Some("yield")), Some("yield"));
        assert_eq!(named(Some("read")), Some("read"));
        assert_eq!(named(Some("steps")), Some("steps"));
        assert_eq!(named(Some("first_piece")), Some("first_piece"));
        assert_eq!(named(Some("sync_ahead")), Some("sync_ahead"));
        for other in [None, Some(""), Some("pad"), Some("sort"), Some("delays")] {
            assert_eq!(named(other), None, "{other:?}");
        }
    }

    /// The bridge's number of a pair is 2 and its place in `PAIRS`; the first
    /// three frames after any turn are 1.
    #[test]
    fn a_pause_is_of_a_half_or_of_a_pair_of_halves() {
        assert_eq!([0, 70].map(|frame| half_of(false, false, frame)), [0, 0]);
        assert_eq!([2, 3, 34, 63, 64, 66, 67, 127, 128].map(|frame| half_of(true, false, frame)), [1, 2, 2, 2, 1, 1, 4, 4, 1]);
        assert_eq!([2, 3, 34, 35, 66, 67, 98, 99, 128].map(|frame| half_of(true, true, frame)), [1, 2, 1, 3, 1, 4, 1, 5, 1]);
        for frame in 256..512 {
            assert_eq!(half_of(true, true, frame), crate::frame::pair(frame).map_or(1, |at| 2 + at as u32), "{frame}");
        }
    }

    #[test]
    fn a_frame_is_of_the_half_its_present_falls_in() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut w = Window::<2>::NEW;
        assert_eq!(w.presented(at(0), false), None, "the first present starts the count");
        assert_eq!(w.presented(at(40), false), None);
        assert_eq!(w.presented(at(160), false), None);
        assert_eq!(w.presented(at(260), true), None, "100 ms is not over 100 ms");
        assert_eq!(w.presented(at(510), true), None);
        assert_eq!(w.presented(at(4990), false), None);
        let [a, b] = w.presented(at(5000), true).expect("5 s from the first present");
        assert_eq!(a, "frames 3, frame time 4640.0 ms, frames over 100 ms 2, the longest 4480.0 ms");
        assert_eq!(b, "frames 3, frame time 360.0 ms, frames over 100 ms 1, the longest 250.0 ms");
        assert_eq!(w.presented(at(5030), true), None, "the next line is 5 s from the last");
        let [a, b] = w.presented(at(10_000), true).expect("the second line");
        assert_eq!(a, "frames 0, frame time 0.0 ms, frames over 100 ms 0, the longest 0.0 ms");
        assert_eq!(b, "frames 2, frame time 5000.0 ms, frames over 100 ms 1, the longest 4970.0 ms");
    }

    /// A frame of no pair is not counted, and the next is timed from it.
    #[test]
    fn a_frame_after_a_turn_is_counted_to_no_pair() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut w = Window::<4>::NEW;
        assert_eq!(w.presented_in(at(0), Some(0)), None);
        assert_eq!(w.presented_in(at(50), Some(0)), None);
        assert_eq!(w.presented_in(at(350), None), None);
        assert_eq!(w.presented_in(at(390), Some(3)), None);
        let parts = w.presented_in(at(5000), None).expect("5 s from the first present");
        let none = "frames 0, frame time 0.0 ms, frames over 100 ms 0, the longest 0.0 ms";
        assert_eq!(parts, [
            "frames 1, frame time 50.0 ms, frames over 100 ms 0, the longest 50.0 ms",
            none,
            none,
            "frames 1, frame time 40.0 ms, frames over 100 ms 0, the longest 40.0 ms",
        ]);
        let line = pairs_line("record", "once", &["w", "x", "y", "z"].map(String::from));
        assert_eq!(
            line,
            "frames by both halves (5 s; first letter VICTORY_METAL_AB=record, second VICTORY_METAL_AB2=once; \
             the first 3 frames after a turn left out): AA w; AB x; BA y; BB z"
        );
    }
}
