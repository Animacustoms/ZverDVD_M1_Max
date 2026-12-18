//! mac, log only: what a frame of 100 ms or more was made of
//! (spec_series4_lada.md, 2). In every run, with no switch of its own: a
//! second line after `mirror_cover`'s "building slow frame N", about the same
//! frame, under the same limit of lines a window.
//!
//! A frame is from the first submission of one to the first of the next
//! (`mirror_cover::fold_exclusive`), so its first `ExecuteCommandLists` is
//! at its start, and what the title does between its last submission and
//! the next frame's first is the gap after its last execute. The parts are
//! kept as they happen, a lock and a few adds each (about twenty executes
//! and a present a frame; a list's time from Reset to Close only with
//! `VICTORY_METAL_FRAME_THREAD=1`, which is what reads the clock for it),
//! and handed over at every change of frame, so each frame has its own.

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A part's time in a frame: in all, and its longest piece.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
    sum: Duration,
    longest: Duration,
}

impl Span {
    fn add(&mut self, took: Duration) {
        self.sum += took;
        self.longest = self.longest.max(took);
    }

    fn text(&self) -> String {
        format!("{:.1} ms, the longest {:.1} ms", ms(self.sum), ms(self.longest))
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

/// A thread's lists of the frame, from Reset to Close by the clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Recorded {
    thread: u32,
    lists: u32,
    time: Span,
}

/// A frame's parts so far.
#[derive(Default, Debug)]
struct Parts {
    /// When the frame began: the change before.
    began: Option<Instant>,
    /// Executes entered, when the first and the last were (from `began`),
    /// when the last was entered, and the longest time from one's entry to
    /// the next's (or to the frame's end) with the execute it came after.
    executes: u32,
    first: Duration,
    last: Duration,
    entered: Option<Instant>,
    gap: Duration,
    gap_after: u32,
    in_execute: Span,
    heap_sync: Span,
    upload: Span,
    present: Duration,
    recorded: Vec<Recorded>,
    /// The mip handles' drain (`metal::mipcard`): operations recorded,
    /// bytes uploaded, textures Metal was asked for there.
    drain: [u64; 3],
}

/// The counters that only grow, as they stood when the frame began: the
/// waits by kind (ns, `metal::waits`), the guard lock's waits (us) and the
/// title's write faults (`watch`).
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Marks {
    pub(crate) waits: [u64; 7],
    pub(crate) guard_us: u64,
    pub(crate) faults: u64,
}

impl Parts {
    fn execute_entered(&mut self, now: Instant) {
        if let Some(before) = self.entered.replace(now) {
            self.gap_to(now, before);
        }
        self.executes += 1;
        let at = self.began.map_or(Duration::ZERO, |began| now.saturating_duration_since(began));
        if self.executes == 1 {
            self.first = at;
        }
        self.last = at;
    }

    fn gap_to(&mut self, now: Instant, before: Instant) {
        let gap = now.saturating_duration_since(before);
        if gap > self.gap {
            (self.gap, self.gap_after) = (gap, self.executes);
        }
    }

    fn recorded(&mut self, thread: u32, took: Duration) {
        match self.recorded.iter_mut().find(|r| r.thread == thread) {
            Some(r) => {
                r.lists += 1;
                r.time.add(took);
            }
            None => self.recorded.push(Recorded { thread, lists: 1, time: Span { sum: took, longest: took } }),
        }
    }

    /// `lists` lists of `thread` at once, with their time.
    fn recorded_many(&mut self, thread: u32, lists: u32, time: Span) {
        match self.recorded.iter_mut().find(|r| r.thread == thread) {
            Some(r) => {
                r.lists += lists;
                r.time.sum += time.sum;
                r.time.longest = r.time.longest.max(time.longest);
            }
            None => self.recorded.push(Recorded { thread, lists, time }),
        }
    }

    /// The frame ended at `now`: its line's text. `since`: the growing
    /// counters over the frame; `guard_longest`: the longest wait for the
    /// guard lock in it; `recording_timed`: whether lists' times were read.
    fn text(&mut self, frame: u64, lasted: Duration, now: Instant, since: Marks, guard_longest: Duration, recording_timed: bool) -> String {
        if let Some(before) = self.entered {
            self.gap_to(now, before);
        }
        let waits: Vec<String> = WAIT_NAMES.iter().zip(&since.waits[1..]).map(|(name, &ns)| format!("{name} {:.1}", ns as f64 / 1e6)).collect();
        let recording = if !recording_timed {
            "recording by the clock not timed (VICTORY_METAL_FRAME_THREAD=1 times it)".to_owned()
        } else if self.recorded.is_empty() {
            "recording by the clock: no list closed".to_owned()
        } else {
            self.recorded.sort_by_key(|r| r.thread);
            let threads: Vec<String> =
                self.recorded.iter().map(|r| format!("{} {} lists {} ({})", r.thread, r.lists, short(r.time.sum), longest(r.time.longest))).collect();
            format!("recording by the clock: {}", threads.join(" | "))
        };
        // The mip handles' drain, where the frame had one.
        let [ops, bytes, made] = self.drain;
        let drain =
            if ops == 0 { String::new() } else { format!("; mip drain {ops} operations, {:.1} MiB uploaded, {made} textures made", bytes as f64 / (1 << 20) as f64) };
        format!(
            "slow frame {frame} parts: {:.1} ms; executes {} (first at {:.1} ms, last at {:.1} ms, the longest gap {:.1} ms after execute {}); \
             in execute {}; heap sync {}; upload_viewed {}; waits ms: {}; present {:.1} ms; {recording}; guard lock waits {:.1} ms, the longest {:.1} ms, \
             write faults {}{drain}",
            ms(lasted),
            self.executes,
            ms(self.first),
            ms(self.last),
            ms(self.gap),
            self.gap_after,
            self.in_execute.text(),
            self.heap_sync.text(),
            self.upload.text(),
            waits.join(", "),
            ms(self.present),
            since.guard_us as f64 / 1e3,
            ms(guard_longest),
            since.faults
        )
    }
}

fn short(d: Duration) -> String {
    format!("{:.1} ms", ms(d))
}

fn longest(d: Duration) -> String {
    format!("the longest {:.1} ms", ms(d))
}

/// The waits the line names, in `metal::waits`' order after the heap sync
/// (which has its own part).
const WAIT_NAMES: [&str; 6] = ["pipeline_wait", "present_queue", "refit_flush", "drain", "xmem_wait", "drawable_wait"];

static FRAME: Mutex<(Option<Parts>, Marks)> = Mutex::new((None, Marks { waits: [0; 7], guard_us: 0, faults: 0 }));

fn with<T>(f: impl FnOnce(&mut Parts) -> T) -> T {
    f(FRAME.lock().unwrap_or_else(|e| e.into_inner()).0.get_or_insert_default())
}

/// An `ExecuteCommandLists` on the Metal path, from its entry (after the
/// change of frame it may be) until this is dropped.
pub(crate) struct InExecute(Instant);

pub(crate) fn execute() -> InExecute {
    let now = Instant::now();
    with(|p| p.execute_entered(now));
    InExecute(now)
}

impl Drop for InExecute {
    fn drop(&mut self) {
        let took = self.0.elapsed();
        with(|p| p.in_execute.add(took));
    }
}

pub(crate) fn heap_synced(took: Duration) {
    with(|p| p.heap_sync.add(took));
}

pub(crate) fn uploaded(took: Duration) {
    with(|p| p.upload.add(took));
}

pub(crate) fn presented(took: Duration) {
    with(|p| p.present += took);
}

/// The mip handles' drain recorded `ops` operations: `bytes` uploaded,
/// `made` textures Metal was asked for (report_eva_delivery.md, instrument 5).
pub(crate) fn drained(ops: u64, bytes: u64, made: u64) {
    if ops != 0 {
        with(|p| {
            for (sum, n) in p.drain.iter_mut().zip([ops, bytes, made]) {
                *sum += n;
            }
        });
    }
}

/// A list recorded from its Reset was closed by `thread` after `took`.
/// mac (`VICTORY_RECORDING_CHEAP=counts`): kept in the thread's own cells
/// (`crate::thread_counts`) and taken when the frame changes, where without
/// it every Close of the six recording threads takes this file's one lock.
pub(crate) fn recorded(thread: u32, took: Duration) {
    use crate::thread_counts::{self, RECORDED_SHIFT, cell};
    let ns = (took.as_nanos() as u64).min((1 << RECORDED_SHIFT) - 1);
    let mine = thread_counts::mine(|c| {
        c.add(cell::RECORDED, 1 << RECORDED_SHIFT | ns);
        c.max(cell::RECORDED_WORST_NS, ns);
    });
    if mine.is_none() {
        with(|p| p.recorded(thread, took));
    }
}

/// A frame that ended, for its line if it was slow.
pub(crate) struct Ended {
    parts: Parts,
    now: Instant,
    since: Marks,
    guard_longest: Duration,
    recording_timed: bool,
}

impl Ended {
    pub(crate) fn text(mut self, frame: u64, lasted: Duration) -> String {
        self.parts.text(frame, lasted, self.now, self.since, self.guard_longest, self.recording_timed)
    }
}

/// The frame changed: the parts of the one that ended, and the next begins.
pub(crate) fn changed() -> Ended {
    let now = Instant::now();
    let (marks, guard_longest, recording_timed) = counters();
    let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
    let mut parts = frame.0.replace(Parts { began: Some(now), ..Parts::default() }).unwrap_or_default();
    // The lists the threads kept in their own cells (`recorded`).
    {
        use crate::thread_counts::{self, RECORDED_SHIFT, cell};
        for (thread, n, longest) in thread_counts::take_by_thread(cell::RECORDED, cell::RECORDED_WORST_NS) {
            let (lists, ns) = ((n >> RECORDED_SHIFT) as u32, n & ((1 << RECORDED_SHIFT) - 1));
            parts.recorded_many(thread, lists, Span { sum: Duration::from_nanos(ns), longest: Duration::from_nanos(longest) });
        }
    }
    let before = std::mem::replace(&mut frame.1, marks);
    let since = Marks {
        waits: std::array::from_fn(|k| marks.waits[k].saturating_sub(before.waits[k])),
        guard_us: marks.guard_us.saturating_sub(before.guard_us),
        faults: marks.faults.saturating_sub(before.faults),
    };
    Ended { parts, now, since, guard_longest, recording_timed }
}

/// The growing counters now, the longest wait for the guard lock since the
/// last call, and whether lists' times are read.
#[cfg(windows)]
fn counters() -> (Marks, Duration, bool) {
    let (guard_us, faults, longest_us) = crate::watch::guard_totals();
    (
        Marks { waits: crate::metal::waits::totals(), guard_us, faults },
        Duration::from_micros(longest_us),
        crate::metal::frame_thread::on(),
    )
}

#[cfg(not(windows))]
fn counters() -> (Marks, Duration, bool) {
    (Marks::default(), Duration::ZERO, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame with a mip drain says it after the line as it was.
    #[test]
    fn a_frame_with_a_mip_drain_says_what_it_drained() {
        let now = Instant::now();
        let mut p = Parts { began: Some(now), drain: [12, 5 << 20, 3], ..Parts::default() };
        let line = p.text(5, Duration::from_millis(120), now + Duration::from_millis(120), Marks::default(), Duration::ZERO, false);
        assert!(line.ends_with("write faults 0; mip drain 12 operations, 5.0 MiB uploaded, 3 textures made"), "{line}");
        assert!(Parts::default().text(5, Duration::from_millis(120), now, Marks::default(), Duration::ZERO, false).ends_with("write faults 0"));
    }

    /// Lists a thread kept in its own cells join those counted one by one.
    #[test]
    fn a_threads_lists_taken_at_once_join_those_counted_one_by_one() {
        let took = Duration::from_millis;
        let mut p = Parts::default();
        p.recorded(468, took(6));
        p.recorded(468, took(16));
        p.recorded_many(468, 3, Span { sum: took(30), longest: took(12) });
        p.recorded_many(588, 2, Span { sum: took(71), longest: took(40) });
        assert_eq!(
            p.recorded,
            vec![
                Recorded { thread: 468, lists: 5, time: Span { sum: took(52), longest: took(16) } },
                Recorded { thread: 588, lists: 2, time: Span { sum: took(71), longest: took(40) } },
            ]
        );
    }

    #[test]
    fn a_slow_frames_line_has_its_parts() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let took = Duration::from_millis;
        let mut p = Parts { began: Some(at(0)), ..Parts::default() };
        // Three executes, at 3, 20 and 110 ms; the frame ends at 131 ms.
        for (entry, inside, sync, upload) in [(3, 6, 4, 1), (20, 10, 9, 0), (110, 8, 2, 1)] {
            p.execute_entered(at(entry));
            p.in_execute.add(took(inside));
            p.heap_sync.add(took(sync));
            p.upload.add(took(upload));
        }
        p.present += Duration::from_micros(300);
        // Two recording threads, the second said first.
        p.recorded(588, took(31));
        p.recorded(468, took(6));
        p.recorded(588, took(40));
        p.recorded(468, took(16));
        let since = Marks { waits: [15_000_000, 0, 0, 200_000, 0, 1_500_000, 0], guard_us: 31_000, faults: 140 };
        let line = p.text(77, took(131), at(131), since, Duration::from_micros(22_400), true);
        assert_eq!(
            line,
            "slow frame 77 parts: 131.0 ms; executes 3 (first at 3.0 ms, last at 110.0 ms, the longest gap 90.0 ms after execute 2); \
             in execute 24.0 ms, the longest 10.0 ms; heap sync 15.0 ms, the longest 9.0 ms; upload_viewed 2.0 ms, the longest 1.0 ms; \
             waits ms: pipeline_wait 0.0, present_queue 0.0, refit_flush 0.2, drain 0.0, xmem_wait 1.5, drawable_wait 0.0; present 0.3 ms; \
             recording by the clock: 468 2 lists 22.0 ms (the longest 16.0 ms) | 588 2 lists 71.0 ms (the longest 40.0 ms); \
             guard lock waits 31.0 ms, the longest 22.4 ms, write faults 140"
        );
    }

    #[test]
    fn without_the_switch_a_lists_time_is_not_read_and_the_last_gap_is_the_frames_end() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut p = Parts { began: Some(at(0)), ..Parts::default() };
        p.execute_entered(at(0));
        p.execute_entered(at(12));
        let line = p.text(9, Duration::from_millis(150), at(150), Marks::default(), Duration::ZERO, false);
        assert!(line.contains("executes 2 (first at 0.0 ms, last at 12.0 ms, the longest gap 138.0 ms after execute 2)"), "{line}");
        assert!(line.contains("recording by the clock not timed (VICTORY_METAL_FRAME_THREAD=1 times it)"), "{line}");
        // A frame with no execute seen (the first after the start) says so in its numbers.
        let line = Parts::default().text(1, Duration::from_millis(120), at(0), Marks::default(), Duration::ZERO, true);
        assert!(line.contains("executes 0 (first at 0.0 ms, last at 0.0 ms, the longest gap 0.0 ms after execute 0)"), "{line}");
        assert!(line.contains("recording by the clock: no list closed"), "{line}");
    }
}
