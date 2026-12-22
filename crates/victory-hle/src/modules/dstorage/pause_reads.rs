//! `VICTORY_DSTORAGE_STATS=1` with `VICTORY_PAUSE_WATCH=1` (both off by
//! default; log only): what DirectStorage did inside a pause of the title's
//! world (the pause watch's kind 2), two lines when the pause is over.
//!
//! Why (the run u9 of 22 December, the motorway): in its pauses of 0.7 to
//! 2.3 s the page mappings were a third of the time, and for half of it and
//! more the title's read lock was free: the loader waited for reads and for
//! their being taken. No read of ours is longer than 0.3 s, so a pause is
//! several rounds; the lines say how many, whether they went one after
//! another, and where each stood.
//!
//! A round is a batch: the reads the title queued up to a status entry, the
//! entry written when the last of them is done, and the title's first look
//! at the entry written (it polls the oldest it sent). The first line, for
//! the batches the title took in the pause: when each was sent, its last
//! read done, its status written and first looked at, from the pause's
//! start (a minus: before it); the last one taken and how long before the
//! pause's end; how long written entries waited for the look; and how many
//! entries were looked at out of the order of their numbers (none, if the
//! title takes strictly the oldest). The second line: the reads of 50 ms
//! and more sent or done in the pause, each in three parts: the wait for a
//! worker, the file read, and the rest (inflate, unpack, the write).
//!
//! The cost when on: a record per read and per status entry under one lock
//! of this module (taken under the scheduler's, never the other way), kept
//! for a minute; the clock is read where the lag line reads it already,
//! and once more at a status entry sent, written and first looked at.
//! Without both switches nothing is kept and no lock is taken.
use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::stats::Done;

/// Both switches, read once.
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = super::stats::on() && victory_loader::pause_watch::wanted(std::env::var("VICTORY_PAUSE_WATCH").ok().as_deref());
        if on {
            tracing::info!(
                "VICTORY_DSTORAGE_STATS=1 with VICTORY_PAUSE_WATCH=1: two \"dstorage in pause\" lines after every pause of kind 2 (log only)"
            );
        }
        on
    })
}

thread_local! {
    /// The time this worker spent in the file's reads since its last read was counted (ns).
    static DISK: Cell<u64> = const { Cell::new(0) };
}

/// A file read on this thread took `took` (the worker's own; added up for its request).
pub(super) fn disk(took: Duration) {
    if on() {
        DISK.with(|disk| disk.set(disk.get() + took.as_nanos() as u64));
    }
}

/// A read that is done.
#[derive(Clone, Copy)]
struct Read {
    lane: u64,
    seq: u64,
    class: usize,
    /// Ours (sent to the workers), taken by a worker, done; and of the
    /// worker's time what the file's reads took.
    ours: Instant,
    taken: Instant,
    done: Instant,
    disk: Duration,
    what: Done,
}

/// A status entry sent to the workers behind its batch.
#[derive(Clone, Copy)]
struct Batch {
    /// The title's frame it was sent in, and the one of its first look (0: not looked at).
    frame: u64,
    seen_frame: u64,
    lane: u64,
    sent: Instant,
    written: Option<Instant>,
    seen: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// Reads that are ours and not done: when, the queue, the class.
    open: HashMap<u64, (Instant, u64, usize)>,
    /// Reads done, oldest first; status entries by number; the newest number of an entry's address.
    reads: VecDeque<Read>,
    batches: BTreeMap<u64, Batch>,
    by_entry: HashMap<usize, u64>,
    /// The last pause said.
    said: u32,
    /// When the status entries were last gone through for old ones ([`State::forget`]).
    forgot: Option<Instant>,
}

/// How long records are kept.
const KEPT: Duration = Duration::from_secs(60);

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(state.get_or_insert_default())
}

/// The title's frame now.
fn frame() -> u64 {
    victory_gpu::frame::number()
}

/// Over all the batches of a pause (not the named ones alone): the frames
/// they were sent in, `sent`, and the frames of their first looks, `seen`
/// (each as the title's frame numbers). Says whether the batches came one
/// a frame, several in a frame, or with frames between them: from the first
/// frame of either to the last, in how many frames a batch was sent and in
/// how many none was, the most sent in one frame, and in how many frames a
/// batch was first looked at.
fn by_frames(sent: &[u64], seen: &[u64]) -> String {
    let Some((&first, &last)) = sent.iter().chain(seen).min().zip(sent.iter().chain(seen).max()) else {
        return "no batch sent or looked at".to_owned();
    };
    let mut a_frame: std::collections::BTreeMap<u64, usize> = std::collections::BTreeMap::new();
    for &frame in sent {
        *a_frame.entry(frame).or_default() += 1;
    }
    let frames = last - first + 1;
    let looked: std::collections::BTreeSet<u64> = seen.iter().copied().collect();
    format!(
        "{} batches sent and {} first looked at over the title's frames {first} to {last} ({frames} frames): a batch was sent in {} of them and \
         none in {}, the most in one frame {}; a first look in {} of them",
        sent.len(),
        seen.len(),
        a_frame.len(),
        frames - a_frame.len() as u64,
        a_frame.values().max().copied().unwrap_or(0),
        looked.len()
    )
}

/// A read became ours: its number, its queue, its class.
pub(super) fn ours(seq: u64, lane: u64, class: usize) {
    if on() {
        with(|state| state.open.insert(seq, (Instant::now(), lane, class.min(2))));
    }
}

/// A status entry (at `entry`) went to the workers behind its batch.
pub(super) fn sent(seq: u64, lane: u64, entry: usize) {
    if on() {
        with(|state| {
            state.batches.insert(seq, Batch { frame: frame(), seen_frame: 0, lane, sent: Instant::now(), written: None, seen: None });
            state.by_entry.insert(entry, seq);
        });
    }
}

/// The read `seq` is done on this thread, which took it at `taken`.
pub(super) fn done(seq: u64, taken: Instant, what: Done) {
    if !on() {
        return;
    }
    let disk = Duration::from_nanos(DISK.with(|disk| disk.replace(0)));
    let now = Instant::now();
    with(|state| {
        if let Some((ours, lane, class)) = state.open.remove(&seq) {
            state.reads.push_back(Read { lane, seq, class, ours, taken, done: now, disk, what });
        }
        state.forget(now);
    });
    tick(now);
}

impl State {
    /// Records older than [`KEPT`] go: at every read done, whether a pause
    /// comes or not (a review's finding: forgotten only when a pause was
    /// said, a run with no pause kept every read, a thousand or two a
    /// second, and its first pause went through them all under the lock).
    /// The reads from the front, as they came; the status entries and
    /// their addresses once a second.
    fn forget(&mut self, now: Instant) {
        while self.reads.front().is_some_and(|read| now.saturating_duration_since(read.done) > KEPT) {
            self.reads.pop_front();
        }
        if self.forgot.is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(1)) {
            return;
        }
        self.forgot = Some(now);
        self.batches.retain(|_, batch| now.saturating_duration_since(batch.sent) <= KEPT);
        self.open.retain(|_, (ours, ..)| now.saturating_duration_since(*ours) <= KEPT);
        let batches = &self.batches;
        self.by_entry.retain(|_, seq| batches.contains_key(seq));
    }
}

/// The status entry `seq` is written.
pub(super) fn written(seq: u64) {
    if on() {
        with(|state| {
            if let Some(batch) = state.batches.get_mut(&seq) {
                batch.written = Some(Instant::now());
            }
        });
    }
}

/// The title found the entry at `entry` written (its first look counts).
pub(super) fn seen(entry: usize) {
    if !on() {
        return;
    }
    let now = Instant::now();
    with(|state| {
        if let Some(batch) = state.by_entry.get(&entry).and_then(|seq| state.batches.get_mut(seq))
            && batch.written.is_some()
            && batch.seen.is_none()
        {
            batch.seen = Some(now);
            batch.seen_frame = frame();
        }
    });
    tick(now);
}

/// A pause that is over and not said yet is said; old records go.
fn tick(now: Instant) {
    let Some((number, from, Some(to))) = victory_loader::pause_watch::kind2_span() else { return };
    let lines = with(|state| {
        if state.said == number {
            return Vec::new();
        }
        state.said = number;
        state.forget(now);
        lines(number, from, to, state)
    });
    for line in lines {
        tracing::info!("{line}");
    }
}

/// Reads of this long and more are named in the second line; how many of them, and of the rounds.
const LONG: Duration = Duration::from_millis(50);
const LONG_NAMED: usize = 8;
const ROUNDS_NAMED: usize = 12;

fn how(what: &Done) -> String {
    match (what.bcpack, what.zlib) {
        (0, false) => "plain".to_owned(),
        (0, true) => "zlib".to_owned(),
        (bc, zlib) => format!("BC{bc}{}", if zlib { " zlib" } else { "" }),
    }
}

/// The two lines of the pause `number`, from `from` to `to`.
fn lines(number: u32, from: Instant, to: Instant, state: &State) -> Vec<String> {
    // (Milliseconds from the pause's start; before it, a minus.)
    let at = |when: Instant| {
        if when >= from { when.duration_since(from).as_secs_f64() * 1e3 } else { -(from.duration_since(when).as_secs_f64() * 1e3) }
    };
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    let inside = |when: Instant| from <= when && when <= to;
    // Each batch's reads: those of its queue numbered after the entry before it there and before its own.
    let mut before: HashMap<u64, u64> = HashMap::new();
    let mut bounds: HashMap<u64, (u64, u64)> = HashMap::new();
    for (&seq, batch) in &state.batches {
        let prev = before.insert(batch.lane, seq);
        bounds.insert(seq, (batch.lane, prev.map_or(0, |p| p + 1)));
    }
    let reads_of = |seq: u64| {
        let (lane, first) = bounds[&seq];
        state.reads.iter().filter(move |read| read.lane == lane && (first..seq).contains(&read.seq))
    };
    let batch_of = |read: &Read| state.batches.range(read.seq..).find(|(_, batch)| batch.lane == read.lane).map(|(&seq, _)| seq);

    let sent = state.batches.values().filter(|batch| inside(batch.sent)).count();
    let written = state.batches.values().filter(|batch| batch.written.is_some_and(inside)).count();
    let mut taken: Vec<(Instant, u64, &Batch)> =
        state.batches.iter().filter_map(|(&seq, batch)| batch.seen.filter(|&seen| inside(seen)).map(|seen| (seen, seq, batch))).collect();
    taken.sort_by_key(|&(seen, seq, _)| (seen, seq));
    // (Looked at out of the order of the numbers: after an entry with a greater number.)
    let mut newest = 0u64;
    let mut out_of_order = 0usize;
    for &(_, seq, _) in &taken {
        if seq < newest {
            out_of_order += 1;
        }
        newest = newest.max(seq);
    }
    let rounds: Vec<String> = taken
        .iter()
        .take(ROUNDS_NAMED)
        .map(|&(seen, seq, batch)| {
            let (mut n, mut bytes, mut last) = (0usize, 0u64, None::<Instant>);
            for read in reads_of(seq) {
                n += 1;
                bytes += u64::from(read.what.written);
                last = Some(last.map_or(read.done, |l| l.max(read.done)));
            }
            format!(
                "#{seq} (frame {}): sent {:+.0}, last read done {}, status written {}, first look {:+.0} ms; {n} reads, {} KiB",
                batch.frame,
                at(batch.sent),
                last.map_or("(no read kept)".to_owned(), |l| format!("{:+.0}", at(l))),
                batch.written.map_or("?".to_owned(), |w| format!("{:+.0}", at(w))),
                at(seen),
                bytes >> 10
            )
        })
        .collect();
    let last = taken.last().map_or("none".to_owned(), |&(seen, seq, _)| {
        let longest = reads_of(seq).max_by_key(|read| read.done.saturating_duration_since(read.ours));
        format!(
            "#{seq} ({} reads{}), its first look {:.0} ms before the pause's end",
            reads_of(seq).count(),
            longest.map_or(String::new(), |read| format!(
                ", the longest {:.0} ms: {} {} to {} KiB",
                ms(read.done.saturating_duration_since(read.ours)),
                how(&read.what),
                read.what.source >> 10,
                read.what.written >> 10
            )),
            ms(to.saturating_duration_since(seen))
        )
    });
    let mut waits: Vec<Duration> =
        taken.iter().filter_map(|&(seen, _, batch)| batch.written.map(|written| seen.saturating_duration_since(written))).collect();
    waits.sort_unstable();
    let unlooked =
        state.batches.values().filter(|batch| batch.written.is_some_and(|w| w <= to) && batch.seen.is_none_or(|seen| seen > to)).count();
    // (All the batches of the pause by the title's frames, not the named rounds alone.)
    let sent_in: Vec<u64> = state.batches.values().filter(|batch| inside(batch.sent)).map(|batch| batch.frame).collect();
    let seen_in: Vec<u64> = taken.iter().map(|&(_, _, batch)| batch.seen_frame).collect();
    let first = format!(
        "dstorage in pause {number} ({:.0} ms): batches sent {sent}, status entries written {written}, first looked at {} (out of the order of \
         their numbers {out_of_order}); by frames: {}; the rounds taken, ms from the pause's start: {}{}; the last taken: {last}; from written \
         to the first look: {} entries, median {:.1} ms, the most {:.1} ms; written and not looked at when the pause ended: {unlooked}",
        ms(to.saturating_duration_since(from)),
        taken.len(),
        by_frames(&sent_in, &seen_in),
        if rounds.is_empty() { "none".to_owned() } else { rounds.join("; ") },
        if taken.len() > ROUNDS_NAMED { format!("; and {} more", taken.len() - ROUNDS_NAMED) } else { String::new() },
        waits.len(),
        waits.get(waits.len() / 2).map_or(0.0, |&d| ms(d)),
        waits.last().map_or(0.0, |&d| ms(d)),
    );

    let mut long: Vec<&Read> = state
        .reads
        .iter()
        .filter(|read| (inside(read.ours) || inside(read.done)) && read.done.saturating_duration_since(read.ours) >= LONG)
        .collect();
    long.sort_by_key(|read| std::cmp::Reverse(read.done.saturating_duration_since(read.ours)));
    let parts = |read: &Read| {
        let queue = read.taken.saturating_duration_since(read.ours);
        let worker = read.done.saturating_duration_since(read.taken);
        (queue, read.disk.min(worker), worker.saturating_sub(read.disk))
    };
    let named: Vec<String> = long
        .iter()
        .take(LONG_NAMED)
        .map(|read| {
            let (queue, disk, rest) = parts(read);
            format!(
                "{:.0} ms = {:.0} waiting for a worker + {:.0} file + {:.0} the rest; {} {} to {} KiB, {}, batch {}",
                ms(read.done.saturating_duration_since(read.ours)),
                ms(queue),
                ms(disk),
                ms(rest),
                how(&read.what),
                read.what.source >> 10,
                read.what.written >> 10,
                ["low", "normal", "high"][read.class],
                batch_of(read).map_or("?".to_owned(), |seq| format!("#{seq}"))
            )
        })
        .collect();
    let others = long.iter().skip(LONG_NAMED).fold((0usize, [Duration::ZERO; 3]), |(n, sum), read| {
        let (queue, disk, rest) = parts(read);
        (n + 1, [sum[0] + queue, sum[1] + disk, sum[2] + rest])
    });
    let second = format!(
        "dstorage in pause {number}: reads of {} ms and more, sent or done in the pause: {}; the longest: {}{}",
        LONG.as_millis(),
        long.len(),
        if named.is_empty() { "none".to_owned() } else { named.join("; ") },
        if others.0 == 0 {
            String::new()
        } else {
            format!(
                "; {} more: {:.0} ms waiting for a worker, {:.0} file, {:.0} the rest in all",
                others.0,
                ms(others.1[0]),
                ms(others.1[1]),
                ms(others.1[2])
            )
        }
    );
    vec![first, second]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pause of 1 s with two rounds one after the other, the second of
    /// them with a long read; a third batch written and not looked at; and
    /// an entry looked at after one with a greater number.
    #[test]
    fn the_pauses_lines_give_the_rounds_and_the_long_reads_in_parts() {
        let zero = Instant::now();
        let t = |ms: u64| zero + Duration::from_millis(1000 + ms);
        let what = |source: u32, written: u32| Done { source, written, bcpack: 0, zlib: true, place: None };
        let read = |lane: u64, seq: u64, ours: u64, taken: u64, done: u64, disk: u64, what: Done| Read {
            lane,
            seq,
            class: 1,
            ours: t(ours),
            taken: t(taken),
            done: t(done),
            disk: Duration::from_millis(disk),
            what,
        };
        let mut state = State::default();
        // (Before the pause, on another queue: batch 3, looked at inside the pause after batch 12.)
        state.batches.insert(3, Batch { frame: 90, seen_frame: 108, lane: 2, sent: zero, written: Some(zero), seen: Some(t(700)) });
        state.reads.extend([
            read(1, 10, 100, 110, 150, 10, what(64 << 10, 256 << 10)),
            read(1, 11, 100, 105, 190, 20, what(64 << 10, 256 << 10)),
            read(1, 13, 300, 420, 640, 60, what(512 << 10, 4096 << 10)),
        ]);
        // (Two batches sent in one frame, 100; a third four frames later; first looks in three frames up to 110.)
        state.batches.insert(12, Batch { frame: 100, seen_frame: 101, lane: 1, sent: t(100), written: Some(t(190)), seen: Some(t(250)) });
        state.batches.insert(14, Batch { frame: 100, seen_frame: 110, lane: 1, sent: t(300), written: Some(t(640)), seen: Some(t(900)) });
        state.batches.insert(15, Batch { frame: 104, seen_frame: 0, lane: 1, sent: t(700), written: Some(t(950)), seen: None });
        let said = lines(7, t(0), t(1000), &state);
        assert_eq!(said.len(), 2);
        let first = &said[0];
        assert!(first.starts_with("dstorage in pause 7 (1000 ms): batches sent 3, status entries written 3, first looked at 3 (out of the order of their numbers 1)"), "{first}");
        assert!(first.contains("#12 (frame 100): sent +100, last read done +190, status written +190, first look +250 ms; 2 reads, 512 KiB"), "{first}");
        assert!(first.contains("#3 (frame 90): sent -1000, last read done (no read kept), status written -1000, first look +700 ms; 0 reads, 0 KiB"), "{first}");
        assert!(
            first.contains(
                "by frames: 3 batches sent and 3 first looked at over the title's frames 100 to 110 (11 frames): a batch was sent in 2 of them \
                 and none in 9, the most in one frame 2; a first look in 3 of them; the rounds taken"
            ),
            "{first}"
        );
        assert_eq!(by_frames(&[], &[]), "no batch sent or looked at");
        assert!(first.contains("the last taken: #14 (1 reads, the longest 340 ms: zlib 512 to 4096 KiB), its first look 100 ms before the pause's end"), "{first}");
        assert!(first.contains("from written to the first look: 3 entries, median 260.0 ms, the most 1700.0 ms"), "{first}");
        assert!(first.ends_with("written and not looked at when the pause ended: 1"), "{first}");
        let second = &said[1];
        assert_eq!(
            second,
            "dstorage in pause 7: reads of 50 ms and more, sent or done in the pause: 3; the longest: 340 ms = 120 waiting for a worker + 60 \
             file + 160 the rest; zlib 512 to 4096 KiB, normal, batch #14; 90 ms = 5 waiting for a worker + 20 file + 65 the rest; zlib 64 to \
             256 KiB, normal, batch #12; 50 ms = 10 waiting for a worker + 10 file + 30 the rest; zlib 64 to 256 KiB, normal, batch #12"
        );
    }

    /// Old records go at a read done, with no pause said: the reads older
    /// than a minute, and with them the status entries and their addresses.
    #[test]
    fn old_records_go_without_a_pause() {
        let zero = Instant::now();
        let what = Done { source: 1, written: 1, bcpack: 0, zlib: false, place: None };
        let read = |seq: u64, at: Instant| Read { lane: 1, seq, class: 1, ours: at, taken: at, done: at, disk: Duration::ZERO, what };
        let mut state = State::default();
        let late = zero + KEPT + Duration::from_secs(5);
        state.reads.extend([read(1, zero), read(2, zero + Duration::from_secs(10)), read(4, late)]);
        state.batches.insert(3, Batch { frame: 1, seen_frame: 0, lane: 1, sent: zero, written: None, seen: None });
        state.batches.insert(5, Batch { frame: 2, seen_frame: 0, lane: 1, sent: late, written: None, seen: None });
        state.by_entry.extend([(0x10, 3), (0x20, 5)]);
        state.open.insert(9, (zero, 1, 1));
        state.forget(late + Duration::from_secs(6));
        assert_eq!(state.reads.iter().map(|read| read.seq).collect::<Vec<_>>(), [4]);
        assert_eq!(state.batches.keys().copied().collect::<Vec<_>>(), [5]);
        assert_eq!(state.by_entry.len(), 1);
        assert!(state.open.is_empty());
    }

    /// A pause with nothing in it says so in both lines.
    #[test]
    fn a_pause_with_no_reads_says_none() {
        let from = Instant::now();
        let said = lines(1, from, from + Duration::from_millis(700), &State::default());
        assert!(said[0].contains("batches sent 0, status entries written 0, first looked at 0") && said[0].contains("the rounds taken, ms from the pause's start: none; the last taken: none"));
        assert!(said[1].ends_with("sent or done in the pause: 0; the longest: none"));
    }
}
