//! mac (`VICTORY_METAL_AB=read` with `VICTORY_THREAD_PRIORITY=record_high_read`,
//! off by default): what the DirectStorage reads did in half A, the workers
//! above normal (36 on macOS), and in half B, the workers highest (40): the
//! "dstorage read halves" line, one for each pair of halves, said when the
//! pair ends.
//!
//! A read is of the half it was sent in (the title's Submit, or a half-full
//! queue submitting itself). One done after that half ended ran in both: it
//! is in no time of the line, only counted, with the longest. (Those of a
//! half B are counted in the pair after it.) The halves turn here when the
//! thread that turns them has set the workers' priorities
//! (`super::super::priority`), not when the frame's number does, up to 20 ms
//! before.
//!
//! What tells what the reads wait for:
//! - the wait for a worker, from sent to taken, apart from the worker's own
//!   time and from the time at the helper process (`VICTORY_DSTORAGE_UNPACK`),
//!   which has threads and a priority of its own;
//! - the workers busy on the average, the part of the time all of them were,
//!   and the part some worker was idle while a read waited. Much of the last:
//!   the reads wait for a wake, a core or the lock (or for staging space),
//!   not for a free worker;
//! - the wake: from reads sent while a worker was idle to the first of them
//!   taken by a worker that slept. With the workers highest it is shorter if
//!   they wait for a core;
//! - of the workers' time in reads the part they had a core, as macOS counts
//!   it, up to the lock at the read's end (the detiling of a level the read
//!   completes is in it). The rest is the wait for the file, for a core and
//!   for the lock;
//! - the workers' wait for the scheduler's lock at a read's end.
//!
//! The cost when on: a hash map entry a read, two readings of the thread's
//! processor time a read and a few of the clock, under the scheduler's lock
//! but for the processor time; a sort when a pair ends. Off: a test of an
//! `Option` where each would be.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use super::stats::{micros, quantile_ms};

/// Who ended a read: a worker, with the processor time it took for it (ns,
/// if known; `super::complete` is given its thread's as the read began and
/// makes that of it), or the collector of what the helper process unpacked.
#[derive(Clone, Copy, Debug)]
pub(super) enum By {
    Worker(Option<u64>),
    Helper,
}

/// A read sent and not done.
struct Open {
    at: Instant,
    /// The turn of the halves it was sent in.
    turn: u64,
    taken: Option<Instant>,
}

/// One half since the pair began; times in microseconds.
#[derive(Default)]
struct Half {
    over: Duration,
    /// Sent to done, all reads; sent to taken; taken to done, by a worker
    /// and by the helper.
    took: Vec<u32>,
    wait: Vec<u32>,
    run: Vec<u32>,
    helper: Vec<u32>,
    bytes: u64,
    /// The busy workers' time, summed; the time all were busy; the time one
    /// was idle while a read waited.
    busy: Duration,
    all_busy: Duration,
    idle_waited: Duration,
    /// Of the reads whose processor time is known: the workers' time in all, and that.
    ran: Duration,
    on_core: Duration,
    woken: Vec<u32>,
    /// Reads sent while a worker was idle, the first of them taken by one that had not slept.
    not_woken: u32,
    locks: Duration,
    crossed: u32,
    crossed_longest: Duration,
}

/// The reads by half (under the scheduler's lock).
#[derive(Default)]
pub(super) struct ReadHalves {
    open: HashMap<u64, Open>,
    /// Sent and not taken.
    waiting: usize,
    workers: usize,
    busy: usize,
    /// Reads were sent then, while a worker was idle, and none is taken yet.
    signal: Option<Instant>,
    /// Up to when the times are counted.
    counted: Option<Instant>,
    /// The turns so far, and whether it is half B.
    turn: u64,
    b: bool,
    /// The halves are of a pair counted from its beginning.
    whole: bool,
    halves: [Half; 2],
}

impl ReadHalves {
    fn half(&mut self) -> &mut Half {
        &mut self.halves[usize::from(self.b)]
    }

    /// Counts the time up to `now` as the workers were in it.
    fn advance(&mut self, now: Instant) {
        let since = now.saturating_duration_since(self.counted.replace(now).unwrap_or(now));
        let (busy, workers, waiting) = (self.busy, self.workers, self.waiting);
        let half = self.half();
        half.over += since;
        half.busy += since * busy as u32;
        if busy >= workers {
            half.all_busy += since;
        } else if waiting > 0 {
            half.idle_waited += since;
        }
    }

    /// A worker started.
    pub(super) fn worker(&mut self) {
        self.workers += 1;
    }

    /// The read `seq` waits for a worker from `now` on.
    pub(super) fn sent(&mut self, seq: u64, now: Instant) {
        self.advance(now);
        self.open.insert(seq, Open { at: now, turn: self.turn, taken: None });
        if self.waiting == 0 && self.busy < self.workers {
            self.signal = Some(now);
        }
        self.waiting += 1;
    }

    /// Reads a closed queue dropped before they started.
    pub(super) fn dropped(&mut self, seqs: impl Iterator<Item = u64>, now: Instant) {
        self.advance(now);
        for seq in seqs {
            if self.open.remove(&seq).is_some() {
                self.waiting = self.waiting.saturating_sub(1);
            }
        }
        if self.waiting == 0 {
            self.signal = None;
        }
    }

    /// A worker took the read `seq`; `woken`: it had slept until then.
    pub(super) fn taken(&mut self, seq: u64, woken: bool, now: Instant) {
        self.advance(now);
        self.busy += 1;
        self.waiting = self.waiting.saturating_sub(1);
        if let Some(open) = self.open.get_mut(&seq) {
            open.taken = Some(now);
        }
        if let Some(at) = self.signal.take() {
            let half = self.half();
            if woken {
                half.woken.push(micros(now.saturating_duration_since(at)));
            } else {
                half.not_woken += 1;
            }
        }
    }

    /// The worker that took a read gave it to the helper process, and is free.
    pub(super) fn handed(&mut self, now: Instant) {
        self.advance(now);
        self.busy = self.busy.saturating_sub(1);
    }

    /// The read `seq` of `bytes` is done; `lock`: what its end waited for the
    /// scheduler's lock.
    pub(super) fn done(&mut self, seq: u64, by: By, bytes: u64, lock: Duration, now: Instant) {
        self.advance(now);
        if matches!(by, By::Worker(_)) {
            self.busy = self.busy.saturating_sub(1);
        }
        let Some(open) = self.open.remove(&seq) else { return };
        let took = now.saturating_duration_since(open.at);
        if open.turn != self.turn {
            // (The half it was sent in: the other one if an odd number of turns ago.)
            let sent_in = self.b ^ ((self.turn - open.turn) % 2 == 1);
            let half = &mut self.halves[usize::from(sent_in)];
            half.crossed += 1;
            half.crossed_longest = half.crossed_longest.max(took);
            return;
        }
        let taken = open.taken.unwrap_or(open.at);
        let ran = now.saturating_duration_since(taken);
        let half = self.half();
        half.took.push(micros(took));
        half.wait.push(micros(taken.saturating_duration_since(open.at)));
        half.bytes += bytes;
        match by {
            By::Helper => half.helper.push(micros(ran)),
            By::Worker(cpu) => {
                half.run.push(micros(ran));
                half.locks += lock;
                if let Some(cpu) = cpu {
                    half.ran += ran;
                    half.on_core += Duration::from_nanos(cpu);
                }
            }
        }
    }

    /// The workers' priorities are half B's (`b`) or A's from now on. With
    /// the end of a pair that was counted whole, its line.
    pub(super) fn turned(&mut self, b: bool, now: Instant) -> Option<String> {
        self.advance(now);
        self.turn += 1;
        self.b = b;
        self.signal = None;
        if b {
            return None;
        }
        let halves = std::mem::take(&mut self.halves);
        std::mem::replace(&mut self.whole, true).then(|| line(halves, self.workers))
    }
}

/// `n p50/p95/max` in milliseconds.
fn times(mut v: Vec<u32>) -> String {
    v.sort_unstable();
    format!("{} {:.2}/{:.2}/{:.1}", v.len(), quantile_ms(&v, 0.5), quantile_ms(&v, 0.95), quantile_ms(&v, 1.0))
}

fn line(halves: [Half; 2], workers: usize) -> String {
    let [a, b] = halves.map(|h| {
        let of = |part: Duration, whole: Duration| if whole.is_zero() { 0. } else { part.as_secs_f64() / whole.as_secs_f64() };
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let on_core = if h.ran.is_zero() { "not known".to_owned() } else { format!("{:.0}%", 100. * of(h.on_core, h.ran)) };
        format!(
            "{:.2} s, out {:.1} MB/s, latency {}, wait for a worker {}, worker {}, helper {}; workers busy {:.2} of {workers}, all busy {:.1}% of the \
             time, one idle while a read waited {:.1}%; wake {} (first taken by a worker that had not slept {}); on a core {on_core} of the \
             workers' {:.0} ms in reads; wait for the lock at a read's end {:.1} ms in all; done after the half {} (the longest {:.0} ms)",
            h.over.as_secs_f64(),
            h.bytes as f64 / 1e6 / h.over.as_secs_f64().max(1e-3),
            times(h.took),
            times(h.wait),
            times(h.run),
            times(h.helper),
            of(h.busy, h.over),
            100. * of(h.all_busy, h.over),
            100. * of(h.idle_waited, h.over),
            times(h.woken),
            h.not_woken,
            ms(h.ran),
            ms(h.locks),
            h.crossed,
            ms(h.crossed_longest),
        )
    });
    format!("dstorage read halves (VICTORY_METAL_AB=read, a pair; times n p50/p95/max ms, by the half a read was sent in): A {a} | B {b}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two workers, a pair of halves by a clock of the test's own.
    #[test]
    fn a_read_is_of_the_half_it_was_sent_in() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut h = ReadHalves::default();
        h.worker();
        h.worker();
        // Before the first half A begins nothing is said.
        h.sent(1, at(0));
        h.taken(1, true, at(1));
        assert_eq!(h.turned(true, at(5)), None);
        h.done(1, By::Worker(None), 1, Duration::ZERO, at(6));
        assert_eq!(h.turned(false, at(10)), None);

        // Half A, 100 ms: a read woken for after 4 ms and run for 10, a helper's of 20, and one that crosses.
        h.sent(2, at(10));
        h.taken(2, true, at(14));
        h.done(2, By::Worker(Some(5_000_000)), 1_000_000, Duration::from_millis(2), at(24));
        h.sent(3, at(30));
        h.taken(3, true, at(30));
        h.handed(at(30));
        h.done(3, By::Helper, 1_000_000, Duration::ZERO, at(50));
        h.sent(4, at(100));
        h.taken(4, false, at(100));
        assert_eq!(h.turned(true, at(110)), None);
        // Half B, 100 ms: the crossing one ends; both workers busy for 10 ms.
        h.done(4, By::Worker(Some(0)), 5, Duration::ZERO, at(120));
        h.sent(5, at(130));
        h.sent(6, at(130));
        h.taken(5, true, at(131));
        h.taken(6, false, at(131));
        h.done(5, By::Worker(Some(10_000_000)), 1_000_000, Duration::ZERO, at(141));
        h.done(6, By::Worker(None), 1_000_000, Duration::ZERO, at(141));
        let line = h.turned(false, at(210)).expect("a whole pair");
        assert_eq!(
            line,
            "dstorage read halves (VICTORY_METAL_AB=read, a pair; times n p50/p95/max ms, by the half a read was sent in): \
             A 0.10 s, out 20.0 MB/s, latency 2 14.00/20.00/20.0, wait for a worker 2 0.00/4.00/4.0, worker 1 10.00/10.00/10.0, helper 1 20.00/20.00/20.0; \
             workers busy 0.20 of 2, all busy 0.0% of the time, one idle while a read waited 4.0%; \
             wake 2 0.00/4.00/4.0 (first taken by a worker that had not slept 1); on a core 50% of the workers' 10 ms in reads; \
             wait for the lock at a read's end 2.0 ms in all; done after the half 1 (the longest 20 ms) \
             | B 0.10 s, out 20.0 MB/s, latency 2 11.00/11.00/11.0, wait for a worker 2 1.00/1.00/1.0, worker 2 10.00/10.00/10.0, helper 0 0.00/0.00/0.0; \
             workers busy 0.30 of 2, all busy 10.0% of the time, one idle while a read waited 1.0%; \
             wake 1 1.00/1.00/1.0 (first taken by a worker that had not slept 0); on a core 100% of the workers' 10 ms in reads; \
             wait for the lock at a read's end 0.0 ms in all; done after the half 0 (the longest 0 ms)"
        );
        // The next pair starts from nothing; a dropped read waits no more.
        h.sent(7, at(210));
        h.dropped([7].into_iter(), at(220));
        assert_eq!((h.waiting, h.busy, h.open.len(), h.signal), (0, 0, 0, None));
        assert_eq!(h.turned(true, at(310)), None);
        assert!(h.turned(false, at(410)).is_some_and(|l| l.contains("A 0.10 s, out 0.0 MB/s, latency 0 ")));
    }
}
