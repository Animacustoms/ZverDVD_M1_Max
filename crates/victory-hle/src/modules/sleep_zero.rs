//! mac (`VICTORY_SLEEP_ZERO=1`, off by default, log only): what the title's
//! `Sleep(0)` inside a recording task costs, apart from its other ones.
//!
//! A phase of the title's recording tasks begins by taking a flag, and the
//! worker that takes it goes on to `Sleep(0)` in the middle of the task: a
//! yield of its core while the frame waits for that task. That place, by the
//! call's return address ([`TASK_YIELD`]), is from vodka-macos d16acab
//! (`LARP_SUBRENDER_SKIP_YIELD`, GPL-3.0-or-later), whose text gives 1.5 ms
//! a frame on average on Windows and up to 14.5 in one frame. On macOS
//! Wine's `Sleep(0)` is one `sched_yield`, which with every core busy
//! depresses the thread's priority for up to 10 ms. The counting is ours;
//! nothing is skipped here (`sleep_yield` does that, by a switch of its own:
//! a call it leaves out is not in the counts).
//!
//! With the switch the title's `Sleep` is taken (`sleep_direct`, whose own
//! switch keeps its meaning: unset, every sleep is the host's), each
//! `Sleep(0)` is timed by the clock and counted to the place it returns to.
//! Every 5 s in which there was one, a line: that place's calls and time a
//! frame, the frame with the most of it, the mean, the longest and the bound
//! of 95 of 100, and the threads (by number, as the line of
//! `VICTORY_THREAD_PRIORITY` names the recording ones); then the others
//! together and the dearest of their places. The times are sums over the
//! threads, not a part of the frame: two workers may wait at once.
//!
//! That the thread is in a recording task is taken from the place alone
//! (the source also asks whether its hook of the task's start is under way,
//! which we have none of).

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// The switch.
pub(crate) const SWITCH: &str = "VICTORY_SLEEP_ZERO";

/// The return address of the recording task's `Sleep(0)`, from the title's
/// base: the call before it goes to the taking of the flag, which jumps on
/// to `Sleep`.
pub(super) const TASK_YIELD: usize = 0x0098_6b03;

pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let value = std::env::var(SWITCH).ok();
        match value.as_deref().map(str::trim) {
            Some("1") => {
                tracing::info!("{SWITCH}=1: the title's Sleep(0) are counted and timed by the place they return to, nothing is changed; a line every 5 s");
                true
            }
            None | Some("" | "0") => false,
            Some(other) => {
                tracing::warn!("{SWITCH}={other}: unknown (1): off");
                false
            }
        }
    })
}

/// The bins of a call's time: bin `k` is below 2^k us, the last one longer too.
const BINS: usize = 20;
/// The places told apart in a line's time; calls from more go together.
const PLACES: usize = 48;
/// The threads told apart at a place.
const THREADS: usize = 12;

/// The calls that return to one place, since the last line.
#[derive(Clone, Debug, Default)]
struct Place {
    calls: u32,
    ns: u64,
    longest: u64,
    bins: [u32; BINS],
    /// The frame of the last call, its time so far, and the most of a frame.
    frame: u64,
    frame_ns: u64,
    worst_frame: u64,
    /// The frames that had a call.
    frames: u32,
    threads: Vec<(u32, u32)>,
    other_threads: u32,
}

impl Place {
    fn add(&mut self, thread: u32, frame: u64, ns: u64) {
        if self.calls == 0 || self.frame != frame {
            (self.frame, self.frame_ns) = (frame, 0);
            self.frames += 1;
        }
        self.frame_ns += ns;
        self.worst_frame = self.worst_frame.max(self.frame_ns);
        self.calls += 1;
        self.ns += ns;
        self.longest = self.longest.max(ns);
        let us = ns / 1000;
        self.bins[((u64::BITS - us.leading_zeros()) as usize).min(BINS - 1)] += 1;
        if let Some(t) = self.threads.iter_mut().find(|t| t.0 == thread) {
            t.1 += 1;
        } else if self.threads.len() < THREADS {
            self.threads.push((thread, 1));
        } else {
            self.other_threads += 1;
        }
    }

    /// The time (us) below which 95 of 100 calls stayed: a bin's upper edge.
    fn most_within(&self) -> u64 {
        let rank = (u64::from(self.calls) * 95).div_ceil(100);
        let mut seen = 0;
        let bin = self.bins.iter().position(|n| {
            seen += u64::from(*n);
            seen >= rank
        });
        1 << bin.unwrap_or(BINS - 1)
    }
}

/// The counts since the last line. A return address outside the title's
/// image counts as place 0, and so do places past [`PLACES`].
#[derive(Default)]
struct Counts {
    since: Option<(Duration, u64)>,
    places: Vec<(usize, Place)>,
}

impl Counts {
    /// A `Sleep(0)` that returned to `at` (from the title's base) took `ns`,
    /// on `thread`, in frame `frame`, and was over `now` from the first one.
    /// The line, if one is due.
    fn add(&mut self, at: usize, thread: u32, frame: u64, ns: u64, now: Duration) -> Option<String> {
        let (began, first_frame) = *self.since.get_or_insert((now, frame));
        let line = (now.saturating_sub(began) >= Duration::from_secs(5)).then(|| {
            let line = self.line(now - began, frame.saturating_sub(first_frame));
            self.places.clear();
            self.since = Some((now, frame));
            line
        });
        let found = self.places.iter().position(|p| p.0 == at);
        let k = found.unwrap_or_else(|| {
            let at = if self.places.len() < PLACES { at } else { 0 };
            self.places.iter().position(|p| p.0 == at).unwrap_or_else(|| {
                self.places.push((at, Place::default()));
                self.places.len() - 1
            })
        });
        self.places[k].1.add(thread, frame, ns);
        line
    }

    fn line(&self, over: Duration, frames: u64) -> String {
        let f = frames.max(1) as f64;
        let ms = |ns: u64| ns as f64 / 1e6;
        let mut line = format!(
            "sleep zero ({SWITCH}=1, {:.1} s, {frames} frames; the title's Sleep(0) by the clock, summed over the threads): in a recording task (returns to title+{TASK_YIELD:#x}) ",
            over.as_secs_f64()
        );
        match self.places.iter().find(|p| p.0 == TASK_YIELD).map(|p| &p.1) {
            None => line += "none",
            Some(p) => {
                let mut threads = p.threads.clone();
                threads.sort_unstable();
                let threads: Vec<String> = threads.iter().map(|(id, n)| format!("{id} {n}")).collect();
                line += &format!(
                    "{:.2} a frame, {:.3} ms a frame, in {} frames, the most in one {:.2} ms; a call {:.1} us on average, 95 of 100 below {} us, the longest {:.2} ms; calls by thread: {}",
                    f64::from(p.calls) / f,
                    ms(p.ns) / f,
                    p.frames,
                    ms(p.worst_frame),
                    p.ns as f64 / 1e3 / f64::from(p.calls),
                    p.most_within(),
                    ms(p.longest),
                    threads.join(", ")
                );
                if p.other_threads > 0 {
                    line += &format!(", more threads {}", p.other_threads);
                }
            }
        }
        let mut others: Vec<&(usize, Place)> = self.places.iter().filter(|p| p.0 != TASK_YIELD).collect();
        let (calls, ns) = others.iter().fold((0, 0), |(c, n), p| (c + p.1.calls, n + p.1.ns));
        line += &format!("; all others {:.2} a frame, {:.3} ms a frame, from {} places", f64::from(calls) / f, ms(ns) / f, others.len());
        others.sort_by_key(|p| std::cmp::Reverse(p.1.ns));
        for (at, p) in others.iter().take(4) {
            let name = if *at == 0 { "outside the image or past the places".to_owned() } else { format!("title+{at:#x}") };
            line += &format!(", {name} {:.2} and {:.3} ms (the longest {:.2} ms)", f64::from(p.calls) / f, ms(p.ns) / f, ms(p.longest));
        }
        line
    }
}

/// A `Sleep(0)` of the title's that returns to `caller` took `took` and was
/// over `now` from the first sleep.
#[cfg(windows)]
pub(crate) fn note(caller: usize, took: Duration, now: Duration) {
    static COUNTS: Mutex<Counts> = Mutex::new(Counts { since: None, places: Vec::new() });
    // SAFETY: a plain query.
    let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    let at = victory_loader::title_offset(caller).unwrap_or(0);
    if at == TASK_YIELD {
        static MET: std::sync::Once = std::sync::Once::new();
        // SAFETY: the return address of a call in the title's image: the five bytes before it are its code.
        MET.call_once(|| {
            let call = unsafe { ((caller - 5) as *const u8).read() } == 0xe8;
            tracing::info!(thread, call, "sleep zero: the recording task's Sleep(0) is met at title+{TASK_YIELD:#x} (call: a near call stands before the place)");
        });
    }
    let line = COUNTS.lock().unwrap_or_else(|e| e.into_inner()).add(at, thread, victory_gpu::frame::number(), took.as_nanos() as u64, now);
    // (Said with the lock let go.)
    if let Some(line) = line {
        tracing::info!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(from: &[(usize, u32, u64, u64, u64)]) -> (Counts, Vec<String>) {
        let mut c = Counts::default();
        let lines = from.iter().filter_map(|&(at, thread, frame, us, now)| c.add(at, thread, frame, us * 1000, Duration::from_millis(now))).collect();
        (c, lines)
    }

    /// The recording task's place is told apart from the others; its time is
    /// summed by frame, the longest frame kept; a line is due after 5 s and
    /// the counts start again.
    #[test]
    fn the_recording_tasks_yield_is_counted_apart() {
        let t = TASK_YIELD;
        let (c, lines) = counts(&[
            (t, 9, 10, 100, 0),
            (t, 4, 10, 3000, 10),
            (t, 9, 12, 500, 100),
            (0x1000, 9, 12, 20, 110),
            (0x2000, 7, 12, 50, 120),
            (0x1000, 9, 13, 10, 130),
            (0, 7, 13, 1, 140),
            // Due: the line has what came before it, over the frames 10 to 20.
            (t, 9, 20, 7, 5000),
        ]);
        assert_eq!(lines, ["sleep zero (VICTORY_SLEEP_ZERO=1, 5.0 s, 10 frames; the title's Sleep(0) by the clock, summed over the threads): \
             in a recording task (returns to title+0x986b03) 0.30 a frame, 0.360 ms a frame, in 2 frames, the most in one 3.10 ms; \
             a call 1200.0 us on average, 95 of 100 below 4096 us, the longest 3.00 ms; calls by thread: 4 1, 9 2; \
             all others 0.40 a frame, 0.008 ms a frame, from 3 places, title+0x2000 0.10 and 0.005 ms (the longest 0.05 ms), \
             title+0x1000 0.20 and 0.003 ms (the longest 0.02 ms), outside the image or past the places 0.10 and 0.000 ms (the longest 0.00 ms)"]);
        assert_eq!((c.places.len(), c.places[0].1.calls, c.places[0].1.worst_frame), (1, 1, 7000), "the call that made the line due is in the next");
    }

    /// A line without the place says so; more places than are told apart go
    /// together and none is lost.
    #[test]
    fn places_past_the_limit_go_together() {
        let mut from: Vec<_> = (1..=60usize).map(|k| (k, 1, 5, 1, 0)).collect();
        from.push((1, 1, 6, 1, 6000));
        let (_, lines) = counts(&from);
        assert!(lines[0].contains("(returns to title+0x986b03) none; all others 60.00 a frame"), "{}", lines[0]);
        assert!(lines[0].contains("from 49 places, outside the image or past the places 12.00"), "{}", lines[0]);
    }

    #[test]
    fn a_calls_bin_is_a_power_of_two_of_microseconds() {
        let mut p = Place::default();
        for _ in 0..95 {
            p.add(1, 1, 900); // below 1 us
        }
        for _ in 0..5 {
            p.add(1, 1, 5_000_000_000);
        }
        assert_eq!((p.most_within(), p.bins[0], p.bins[BINS - 1]), (1, 95, 5));
        p.add(1, 1, 64_000);
        assert_eq!((p.bins[7], p.most_within()), (1, 128), "64 us is below 128");
    }
}
