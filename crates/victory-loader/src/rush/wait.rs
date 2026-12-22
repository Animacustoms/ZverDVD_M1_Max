// SPDX-License-Identifier: GPL-3.0-or-later
//! mac (`VICTORY_RUSH=1`): what the scenario waits for before it begins, said
//! every [`EVERY`], and a limit on that wait ([`LIMIT`]).
//!
//! The source's wait is silent: the tick goes out at the first thing that is
//! not there yet, and the run's first line is "rush: armed". A run of
//! 22 December stood for 2 minutes after "Rush Hour interpreter active"
//! without one line of the scenario's, and the log could not say which of the
//! conditions was not met, nor whether the readiness was asked for at all.
//!
//! Two sides:
//!
//! - The tick, on the title's threads, only while the scenario waits to
//!   begin: where a pass ends before the readiness check, a count
//!   ([`out`]: two relaxed writes); at the readiness check, once a frame,
//!   what was lacking ([`checked`]: a lock that is tried, never waited for).
//! - The input side, which is polled whether the title's scripts run or not:
//!   it asks [`report`] when its line is due, says "rush: waiting: …", and
//!   past [`LIMIT`] from the interpreter's first pass it gives the scenario
//!   up ("rush: failed did not arm: …").
//!
//! The line says one of three things: what the last readiness check lacked;
//! that nothing is lacking and the 3 s in a row are being counted (with how
//! many times they were broken off); or, when no readiness check has been
//! made for [`STALE`], that the title's scripts do not run, with where the
//! interpreter's entries ended since the last line and whether the title's
//! frame counter moved. The conditions of the outer entry are named by what
//! is compared (their meaning in the title is the source's reading, not
//! ours).

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How long the scenario may wait to begin, from the interpreter's first
/// pass ("Rush Hour interpreter active"). In the two runs of 22 December
/// that began, it took 32 s and 33 s.
pub const LIMIT: Duration = Duration::from_secs(90);
/// The period of the line.
pub const EVERY: Duration = Duration::from_secs(5);
/// Without a readiness check for this long, the title's scripts are said
/// not to run.
const STALE: Duration = Duration::from_secs(2);

/// Where a pass of the tick ends before the readiness check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Out {
    /// The pass of this frame number has been made.
    SameFrame,
    /// Another pass holds the scenario's state.
    InFlight,
    /// The thread has no block of the title's thread-local data.
    NoBlock,
    /// The interpreter's first argument (the thread) is 0.
    NoThread,
    /// The byte at block+0xf48 is 0.
    Flag,
    /// The block's script thread (block+0x1478) is another one.
    NotOurs,
    /// The word at thread+0x60 is not 1.
    NotOne,
    /// The word at thread+8 is 0.
    NoWord,
}

const OUTS: usize = 8;
const NAMES: [&str; OUTS] = [
    "the frame's pass was made already",
    "a pass was in flight",
    "the thread had no thread-local block of the title's",
    "the call had no thread (rcx 0)",
    "the byte at block+0xf48 was 0",
    "the call's thread was not the block's script thread (block+0x1478)",
    "the word at thread+0x60 was not 1",
    "the word at thread+8 was 0",
];

static COUNTS: [AtomicU32; OUTS] = [const { AtomicU32::new(0) }; OUTS];
/// The title's frame counter, as the tick last read it.
static FRAME: AtomicU32 = AtomicU32::new(0);
/// The interpreter's first pass.
static ACTIVE: OnceLock<Instant> = OnceLock::new();

/// The readiness checks, as the tick leaves them.
struct Check {
    /// When the last one was made.
    at: Option<Instant>,
    /// What it lacked; `None`: nothing.
    lacking: Option<&'static str>,
    /// Since when nothing has been lacking.
    held: Option<Instant>,
    /// How many were made.
    checks: u32,
    /// How many times a count of the 3 s in a row was broken off.
    broken: u32,
    /// The longest count broken off.
    longest: Duration,
}

static CHECK: Mutex<Check> =
    Mutex::new(Check { at: None, lacking: None, held: None, checks: 0, broken: 0, longest: Duration::ZERO });
/// What the last line was made from.
static SAID: Mutex<Option<Seen>> = Mutex::new(None);

/// The interpreter's first pass (the tick says "Rush Hour interpreter active").
pub(super) fn active() {
    let _ = ACTIVE.set(Instant::now());
}

/// A pass of the tick ends before the readiness check.
pub(super) fn out(which: Out, frame: u32) {
    COUNTS[which as usize].fetch_add(1, Ordering::Relaxed);
    FRAME.store(frame, Ordering::Relaxed);
}

/// A readiness check: what it lacked (`None`: nothing), and since when
/// nothing had been lacking before it.
pub(super) fn checked(frame: u32, lacking: Option<&'static str>, held: Option<Instant>) {
    FRAME.store(frame, Ordering::Relaxed);
    // (The title's script thread does not wait for the line's reader.)
    let Ok(mut check) = CHECK.try_lock() else { return };
    let now = Instant::now();
    check.at = Some(now);
    check.lacking = lacking;
    check.checks = check.checks.wrapping_add(1);
    match (lacking, held) {
        (Some(_), Some(since)) => {
            check.broken = check.broken.wrapping_add(1);
            check.longest = check.longest.max(now.saturating_duration_since(since));
            check.held = None;
        }
        (Some(_), None) => check.held = None,
        (None, since) => check.held = Some(since.unwrap_or(now)),
    }
}

/// What the scenario waits for, for the input side's line.
pub struct Waiting {
    /// What for (the line's text after "rush: waiting: ").
    pub what: String,
    /// For how long, from the interpreter's first pass; `None` before it.
    pub waited: Option<Duration>,
}

/// Both sides' records at one moment.
#[derive(Clone, Default)]
struct Seen {
    /// Since the interpreter's first pass.
    active: Option<Duration>,
    /// Since the last readiness check.
    check: Option<Duration>,
    lacking: Option<&'static str>,
    /// For how long nothing has been lacking.
    held: Duration,
    checks: u32,
    broken: u32,
    longest: Duration,
    outs: [u32; OUTS],
    frame: u32,
}

impl Seen {
    fn entries(&self) -> u32 {
        self.outs.iter().fold(self.checks, |sum, n| sum.wrapping_add(*n))
    }
}

fn seen(now: Instant) -> Seen {
    let check = CHECK.lock().unwrap_or_else(|e| e.into_inner());
    Seen {
        active: ACTIVE.get().map(|at| now.saturating_duration_since(*at)),
        check: check.at.map(|at| now.saturating_duration_since(at)),
        lacking: check.lacking,
        held: check.held.map_or(Duration::ZERO, |since| now.saturating_duration_since(since)),
        checks: check.checks,
        broken: check.broken,
        longest: check.longest,
        outs: std::array::from_fn(|i| COUNTS[i].load(Ordering::Relaxed)),
        frame: FRAME.load(Ordering::Relaxed),
    }
}

/// The line's text: `seen` now, `before` at the last line.
fn describe(seen: &Seen, before: Option<&Seen>) -> String {
    match seen.check {
        Some(age) if age <= STALE => {
            let mut text = match seen.lacking {
                Some(what) => format!("for {what}"),
                None => format!(
                    "for the 3 s in a row: nothing is lacking, {:.1} s so far",
                    seen.held.as_secs_f32()
                ),
            };
            if seen.broken != 0 {
                let _ = write!(
                    text,
                    " (the 3 s in a row were broken off {} times so far, the longest count {:.1} s)",
                    seen.broken,
                    seen.longest.as_secs_f32()
                );
            }
            text
        }
        _ if seen.active.is_none() => {
            "for the title's script interpreter: no pass of it has come to the scenario yet".into()
        }
        stale => {
            let mut text = String::from("the title's scripts do not run: ");
            match stale {
                Some(age) => {
                    let _ = write!(
                        text,
                        "no readiness check for {:.1} s (the last one lacked {})",
                        age.as_secs_f32(),
                        seen.lacking.unwrap_or("nothing")
                    );
                }
                None => text.push_str("no readiness check yet"),
            }
            let zero = Seen::default();
            let base = before.unwrap_or(&zero);
            let since = if before.is_some() { "since the last line" } else { "so far" };
            let _ = write!(
                text,
                "; {since}: {} entries of the interpreter, the title's frame counter ",
                seen.entries().wrapping_sub(base.entries())
            );
            let _ = match before {
                Some(before) => write!(text, "{} -> {}", before.frame, seen.frame),
                None => write!(text, "at {}", seen.frame),
            };
            let ended = NAMES
                .iter()
                .zip(seen.outs.iter().zip(&base.outs))
                .map(|(name, (now, then))| (name, now.wrapping_sub(*then)))
                .filter(|(_, n)| *n != 0)
                .map(|(name, n)| format!("{name} {n}"))
                .collect::<Vec<_>>();
            if !ended.is_empty() {
                let _ = write!(text, "; where they ended: {}", ended.join(", "));
            }
            text
        }
    }
}

/// What the scenario waits for now (the input side asks when its line is due).
pub(super) fn report() -> Waiting {
    let seen = seen(Instant::now());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    let what = describe(&seen, said.as_ref());
    let waited = seen.active;
    *said = Some(seen);
    Waiting { what, waited }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(seconds: f32) -> Duration {
        Duration::from_secs_f32(seconds)
    }

    /// A fresh readiness check: the line names what it lacked, or says that
    /// the 3 s in a row are being counted; counts broken off are told.
    #[test]
    fn a_fresh_check_names_what_it_lacked() {
        let mut seen = Seen { active: Some(s(12.)), check: Some(s(0.1)), lacking: Some("the gameplay camera"), checks: 90, ..Seen::default() };
        assert_eq!(describe(&seen, None), "for the gameplay camera");
        seen.broken = 4;
        seen.longest = s(1.3);
        assert_eq!(
            describe(&seen, None),
            "for the gameplay camera (the 3 s in a row were broken off 4 times so far, the longest count 1.3 s)"
        );
        let held = Seen { lacking: None, held: s(2.5), broken: 0, ..seen.clone() };
        assert_eq!(describe(&held, Some(&seen)), "for the 3 s in a row: nothing is lacking, 2.5 s so far");
    }

    /// Before the interpreter's first pass there is nothing to tell but that.
    #[test]
    fn before_the_first_pass_the_line_says_so() {
        assert_eq!(
            describe(&Seen::default(), None),
            "for the title's script interpreter: no pass of it has come to the scenario yet"
        );
    }

    /// No readiness check for longer than `STALE`: the title's scripts do
    /// not run, and the line tells a frame counter that stands from entries
    /// that are not the script thread's outer one, by the counts since the
    /// last line.
    #[test]
    fn a_stale_check_says_where_the_entries_ended() {
        let mut before = Seen { active: Some(s(40.)), check: Some(s(7.)), lacking: None, checks: 500, frame: 1038, ..Seen::default() };
        before.outs[Out::SameFrame as usize] = 9_000;
        before.outs[Out::NotOurs as usize] = 700;
        let mut seen = Seen { active: Some(s(45.)), check: Some(s(12.)), ..before.clone() };
        seen.outs[Out::SameFrame as usize] += 4_000;
        assert_eq!(
            describe(&seen, Some(&before)),
            "the title's scripts do not run: no readiness check for 12.0 s (the last one lacked nothing); since the last line: 4000 entries of the interpreter, the title's frame counter 1038 -> 1038; where they ended: the frame's pass was made already 4000"
        );
        // (The frame counter moves, no entry is the script thread's outer one; no line before this one.)
        let mut other = Seen { active: Some(s(9.)), check: None, frame: 1300, ..Seen::default() };
        other.outs[Out::Flag as usize] = 30;
        other.outs[Out::NotOne as usize] = 12;
        assert_eq!(
            describe(&other, None),
            "the title's scripts do not run: no readiness check yet; so far: 42 entries of the interpreter, the title's frame counter at 1300; where they ended: the byte at block+0xf48 was 0 30, the word at thread+0x60 was not 1 12"
        );
        // (Not one entry since the last line: nothing ended anywhere.)
        let silent = Seen { check: Some(s(17.)), lacking: Some("the world to load"), ..seen.clone() };
        assert_eq!(
            describe(&silent, Some(&seen)),
            "the title's scripts do not run: no readiness check for 17.0 s (the last one lacked the world to load); since the last line: 0 entries of the interpreter, the title's frame counter 1038 -> 1038"
        );
    }

    /// The tick's side to the line's: the counts, the frame, what was
    /// lacking, and a count of the 3 s broken off. (The one test that writes
    /// the records.)
    #[test]
    fn the_ticks_records_reach_the_line() {
        assert!(report().waited.is_none());
        active();
        out(Out::NotOurs, 7);
        out(Out::SameFrame, 7);
        let began = Instant::now();
        checked(8, None, None);
        checked(9, Some("the screen to fade in"), Some(began));
        let seen = seen(Instant::now());
        assert_eq!((seen.frame, seen.checks, seen.broken, seen.lacking), (9, 2, 1, Some("the screen to fade in")));
        assert_eq!((seen.outs[Out::NotOurs as usize], seen.outs[Out::SameFrame as usize], seen.entries()), (1, 1, 4));
        let now = report();
        assert!(now.waited.is_some());
        assert!(now.what.starts_with("for the screen to fade in (the 3 s in a row were broken off 1 times so far"), "{}", now.what);
    }
}
