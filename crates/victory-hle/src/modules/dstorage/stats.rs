//! `VICTORY_DSTORAGE_STATS=1` (off by default): how far DirectStorage
//! lags, one info line every 5 s.
//!
//! A read's latency runs from the moment it is ours (the title's Submit, or
//! a half-full queue submitting itself) to the moment its worker is done:
//! the wait for a worker and staging space, then the read, inflate and
//! unpack. Reads into physical pages that wait for the title's Submit are
//! counted from that Submit. The title's own wait shows as its polls of a
//! status entry still pending (it polls in a `Sleep(1)` loop), and whole as
//! the time from its queueing a status entry to our writing it: the reads
//! before the entry (a batch) and whatever went ahead of them. Batches under
//! [`SMALL`] are told apart: a piece of map, a dictionary, a model.
//!
//! A second line, "dstorage batches": how long the title took to look at a
//! status entry once it was written (it takes batches in the order it sent
//! them, so one done early waits for the older), the slowest reads of the
//! window with what they were, and how much was read before in this run.
//!
//! The cost when on: a hash map entry per read and a few integers, all
//! under the scheduler's lock it already holds, and 16 bytes for every
//! place read so far; a lock of its own at a status entry written and at
//! the title's first look at it; one sort per 5 s.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The switch, read once.
pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_DSTORAGE_STATS").is_some_and(|v| v == "1");
        if on {
            tracing::info!("VICTORY_DSTORAGE_STATS=1: a DirectStorage lag line every 5 s");
        }
        on
    })
}

/// The title's polls of a status entry that was still pending.
static PENDING_POLLS: AtomicU64 = AtomicU64::new(0);

/// Counts a poll that found the entry pending.
pub(super) fn pending_poll() {
    if on() {
        PENDING_POLLS.fetch_add(1, Ordering::Relaxed);
    }
}

/// A batch under this many bytes is a small one.
const SMALL: u64 = 1 << 20;

/// Status entries written and not looked at since: when, and the bytes of
/// their batches, by the entry's address.
static UNSEEN: Mutex<Option<HashMap<usize, (Instant, u64)>>> = Mutex::new(None);
/// How many those are: with none, a look takes no lock.
static UNSEEN_COUNT: AtomicUsize = AtomicUsize::new(0);
/// Microseconds from written to the first look, since the last line: after
/// small batches, and after others.
static SEEN: Mutex<[Vec<u32>; 2]> = Mutex::new([Vec::new(), Vec::new()]);

/// The entry at `entry`, behind a batch of `batch` bytes, is about to be
/// written.
pub(super) fn entry_written(entry: usize, batch: u64) {
    let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
    let unseen = unseen.get_or_insert_default();
    unseen.insert(entry, (Instant::now(), batch));
    UNSEEN_COUNT.store(unseen.len(), Ordering::Release);
}

/// The title found the entry at `entry` written.
pub(super) fn entry_seen(entry: usize) {
    if UNSEEN_COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let found = {
        let mut unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
        let Some(unseen) = unseen.as_mut() else { return };
        let found = unseen.remove(&entry);
        UNSEEN_COUNT.store(unseen.len(), Ordering::Release);
        found
    };
    if let Some((at, batch)) = found {
        SEEN.lock().unwrap_or_else(|e| e.into_inner())[usize::from(batch >= SMALL)].push(micros(at.elapsed()));
    }
}

/// mac (for the "dstorage order" line, `VICTORY_DSTORAGE_BATCH`): the status
/// entries with the workers and not written, by number; the entries written
/// while an older one was not (by address: when); and since the last line
/// how many of those the title has looked at, and the microseconds they
/// waited for the look. The title takes its entries oldest first: such an
/// entry was done before it could be taken.
#[derive(Default)]
struct Ahead {
    pending: std::collections::BTreeSet<u64>,
    early: HashMap<usize, Instant>,
    looked: u64,
    waited: u64,
}
static AHEAD: Mutex<Option<Ahead>> = Mutex::new(None);

fn ahead<R>(f: impl FnOnce(&mut Ahead) -> R) -> R {
    f(AHEAD.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
}

/// The status entry `seq` went to the workers.
pub(super) fn status_sent(seq: u64) {
    ahead(|a| a.pending.insert(seq));
}

/// The status entry `seq` (at `entry`) is written.
pub(super) fn status_written(seq: u64, entry: usize) {
    ahead(|a| {
        a.pending.remove(&seq);
        if a.pending.first().is_some_and(|&older| older < seq) {
            a.early.insert(entry, Instant::now());
        } else {
            a.early.remove(&entry);
        }
    });
}

/// The status entries `seqs` were dropped with their queue.
pub(super) fn statuses_dropped(seqs: impl Iterator<Item = u64>) {
    ahead(|a| {
        for seq in seqs {
            a.pending.remove(&seq);
        }
    });
}

/// The title found the entry at `entry` written.
pub(super) fn status_seen(entry: usize) {
    ahead(|a| {
        if let Some(at) = a.early.remove(&entry) {
            a.looked += 1;
            a.waited += u64::from(micros(at.elapsed()));
        }
    });
}

/// Since the last line: the entries written ahead of an older one that the
/// title has looked at, and the milliseconds they waited for that in all.
pub(super) fn ahead_taken() -> (u64, f64) {
    ahead(|a| (std::mem::take(&mut a.looked), std::mem::take(&mut a.waited) as f64 / 1e3))
}

/// A read that is done.
#[derive(Clone, Copy, Default)]
pub(super) struct Done {
    /// Bytes read and written.
    pub source: u32,
    pub written: u32,
    /// The BC format BCPack decoded (0: none), and whether zlib inflated.
    pub bcpack: u8,
    pub zlib: bool,
    /// The file and the place in it, as a hash (`None`: from memory).
    pub place: Option<u64>,
}

/// How many slow reads the second line names, and from how long on.
const SLOW_NAMED: usize = 4;
const SLOW: Duration = Duration::from_millis(100);
/// Places kept: past this many the repeats are no longer counted.
const PLACES: usize = 1 << 20;

/// Where the buckets of [`Stats::apart`] (MB) and [`Stats::later`] (seconds) end.
const FAR: [u64; 3] = [128, 256, 512];
const LONG: [u64; 3] = [30, 60, 120];
/// How many files the third line names.
const FILES_NAMED: usize = 4;

fn bucket(ends: &[u64; 3], v: u64) -> usize {
    ends.iter().take_while(|&&end| v >= end).count()
}

/// One 5-second window, kept in the scheduler's state.
#[derive(Default)]
pub(super) struct Stats {
    /// Reads that are ours and not finished: when they became ours, and
    /// their priority class (0 low, 1 normal, 2 high).
    open: HashMap<u64, (Instant, usize)>,
    /// Finished in the window, microseconds: from ours to done, by class;
    /// and the worker's own time.
    latency: [Vec<u32>; 3],
    run: Vec<u32>,
    /// Status entries written in the window, microseconds from queued to
    /// written: after small batches, and after others.
    entries: [Vec<u32>; 2],
    source_bytes: u64,
    written_bytes: u64,
    failed: u64,
    dropped: u64,
    /// The most reads waiting for a worker on one queue, seen as reads
    /// arrived.
    waiting_max: usize,
    /// Reads that took [`SLOW`] or more from ours to done: how many, and the
    /// slowest, first: from ours to done, the worker's own time, the read.
    slow: usize,
    slowest: Vec<(Duration, Duration, usize, Done)>,
    /// The places read so far in the run, and of the window's reads those of
    /// a place read before: how many, the bytes they wrote, and of those the
    /// bytes BCPack decoded; and the bytes it decoded in all.
    /// With when each was read last, and the bytes BCPack had decoded in the
    /// run by then.
    places: HashMap<u64, (Instant, u64)>,
    decoded_in_all: u64,
    /// The window's BCPack bytes of places read before, by the bytes BCPack
    /// decoded between the two reads ([`FAR`]) and by the time ([`LONG`]).
    apart: [u64; 4],
    later: [u64; 4],
    /// By file (without its folders), of the window's reads of places read
    /// before: how many, the bytes they wrote, and of those BCPack's. A name
    /// is kept once met.
    files: HashMap<String, [u64; 3]>,
    again: (usize, u64, u64),
    decoded: u64,
}

pub(super) fn micros(d: Duration) -> u32 {
    d.as_micros().min(u128::from(u32::MAX)) as u32
}

/// The nearest-rank `q` quantile of sorted `v`, in milliseconds.
pub(super) fn quantile_ms(v: &[u32], q: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let rank = ((q * v.len() as f64).ceil() as usize).clamp(1, v.len());
    f64::from(v[rank - 1]) / 1000.0
}

/// What the scheduler adds to a line: its state at the moment.
pub(super) struct Now {
    pub waiting: usize,
    pub running: usize,
    pub held: usize,
    pub staged: u64,
    pub staging: u64,
    pub staging_waits: u64,
}

impl Stats {
    /// A read became ours.
    pub(super) fn submitted(&mut self, seq: u64, class: usize, waiting: usize) {
        self.open.insert(seq, (Instant::now(), class.min(2)));
        self.waiting_max = self.waiting_max.max(waiting);
    }

    /// A read's worker is done; `run`: the worker's own time.
    /// `file`: what it read ("memory" for a source there).
    pub(super) fn finished(&mut self, seq: u64, run: Duration, done: Done, file: &str) {
        if let Some((at, class)) = self.open.remove(&seq) {
            let took = at.elapsed();
            self.latency[class].push(micros(took));
            self.note_slow(took, run, class, done);
        }
        self.run.push(micros(run));
        self.source_bytes += u64::from(done.source);
        self.written_bytes += u64::from(done.written);
        let decoded = if done.bcpack != 0 { u64::from(done.written) } else { 0 };
        self.decoded += decoded;
        let before = self.decoded_in_all;
        self.decoded_in_all += decoded;
        let Some(place) = done.place else { return };
        if self.places.len() >= PLACES && !self.places.contains_key(&place) {
            return;
        }
        let now = Instant::now();
        if let Some((at, then)) = self.places.insert(place, (now, self.decoded_in_all)) {
            self.again.0 += 1;
            self.again.1 += u64::from(done.written);
            self.again.2 += decoded;
            self.apart[bucket(&FAR, (before - then) / 1_000_000)] += decoded;
            self.later[bucket(&LONG, now.saturating_duration_since(at).as_secs())] += decoded;
            let file = file.rsplit(['/', '\\']).next().unwrap_or(file);
            if !self.files.contains_key(file) {
                self.files.insert(file.to_owned(), [0; 3]);
            }
            if let Some(f) = self.files.get_mut(file) {
                f[0] += 1;
                f[1] += u64::from(done.written);
                f[2] += decoded;
            }
        }
    }

    /// The third line, how soon textures are read again (for a cache of
    /// unpacked ones), of the window so far (before [`Stats::line`]).
    pub(super) fn again_line(&self) -> String {
        let mb = |bytes: u64| bytes as f64 / 1e6;
        let mut files: Vec<(&String, &[u64; 3])> = self.files.iter().filter(|(_, f)| f[0] > 0).collect();
        files.sort_by(|a, b| b.1[1].cmp(&a.1[1]).then(a.0.cmp(b.0)));
        let files: Vec<String> =
            files.iter().take(FILES_NAMED).map(|(name, f)| format!("{name} {} reads {:.1} MB (BCPack {:.1})", f[0], mb(f[1]), mb(f[2]))).collect();
        let [a, b, c, d] = self.apart.map(mb);
        let [e, f, g, h] = self.later.map(mb);
        format!(
            "dstorage again: BCPack {:.1} MB, of places read before {:.1}: with less than 128 MB of BCPack between the two {a:.1}, 128-256 {b:.1}, \
             256-512 {c:.1}, more {d:.1}; after less than 30 s {e:.1}, 30-60 {f:.1}, 60-120 {g:.1}, longer {h:.1}; files read again the most: {}",
            mb(self.decoded),
            mb(self.again.2),
            if files.is_empty() { "none".to_owned() } else { files.join(", ") },
        )
    }

    fn note_slow(&mut self, took: Duration, run: Duration, class: usize, done: Done) {
        if took < SLOW {
            return;
        }
        self.slow += 1;
        let at = self.slowest.partition_point(|s| s.0 >= took);
        if at < SLOW_NAMED {
            self.slowest.insert(at, (took, run, class, done));
            self.slowest.truncate(SLOW_NAMED);
        }
    }

    /// The second line, of the window so far (before [`Stats::line`], which
    /// begins the next).
    pub(super) fn batches_line(&self) -> String {
        let mut seen = std::mem::take(&mut *SEEN.lock().unwrap_or_else(|e| e.into_inner()));
        let unseen = {
            let unseen = UNSEEN.lock().unwrap_or_else(|e| e.into_inner());
            let oldest = unseen.iter().flat_map(|m| m.values()).map(|(at, _)| at.elapsed()).max().unwrap_or_default();
            (UNSEEN_COUNT.load(Ordering::Relaxed), oldest)
        };
        let [small, others] = seen.each_mut().map(|v| {
            v.sort_unstable();
            format!("{} {:.1}/{:.1}/{:.1}", v.len(), quantile_ms(v, 0.5), quantile_ms(v, 0.95), quantile_ms(v, 1.0))
        });
        let ms = |d: Duration| d.as_secs_f64() * 1000.0;
        let slowest: Vec<String> = self
            .slowest
            .iter()
            .map(|(took, run, class, d)| {
                let how = match (d.bcpack, d.zlib) {
                    (0, false) => "plain".to_owned(),
                    (0, true) => "zlib".to_owned(),
                    (bc, zlib) => format!("BC{bc}{}", if zlib { " zlib" } else { "" }),
                };
                let class = ["low", "normal", "high"][*class];
                format!("{:.0} ms (worker {:.0}) {how} {} to {} KiB {class}", ms(*took), ms(*run), d.source >> 10, d.written >> 10)
            })
            .collect();
        let mb = |bytes: u64| bytes as f64 / 1e6;
        format!(
            "dstorage batches: ms from the status entry written to the title's first look (n p50/p95/max): \
             after batches under 1 MiB {small}, after others {others}; written and not looked at {} (the oldest {:.0} ms); \
             reads of {} ms or more {}, the slowest: {}; read before in this run {} reads {:.1} MB out, \
             of them decoded by BCPack {:.1} of {:.1} MB; places read {}{}",
            unseen.0,
            ms(unseen.1),
            SLOW.as_millis(),
            self.slow,
            if slowest.is_empty() { "none".to_owned() } else { slowest.join(", ") },
            self.again.0,
            mb(self.again.1),
            mb(self.again.2),
            mb(self.decoded),
            self.places.len(),
            if self.places.len() >= PLACES { " (no more are kept)" } else { "" },
        )
    }

    /// Status entries written: microseconds since they were queued, and the
    /// bytes of their batches.
    pub(super) fn written(&mut self, entries: impl Iterator<Item = (u32, u64)>) {
        for (took, batch) in entries {
            self.entries[usize::from(batch >= SMALL)].push(took);
        }
    }

    pub(super) fn failed(&mut self) {
        self.failed += 1;
    }

    /// Reads a closed queue dropped before they started.
    pub(super) fn dropped(&mut self, seqs: impl Iterator<Item = u64>) {
        for seq in seqs {
            if self.open.remove(&seq).is_some() {
                self.dropped += 1;
            }
        }
    }

    /// The line for a window of `elapsed`, and a fresh window (reads still
    /// open stay).
    pub(super) fn line(&mut self, elapsed: Duration, now: &Now) -> String {
        let secs = elapsed.as_secs_f64().max(1e-3);
        let oldest = self
            .open
            .values()
            .map(|(at, _)| at.elapsed())
            .max()
            .unwrap_or_default();
        let mut all: Vec<u32> = self.latency.iter().flatten().copied().collect();
        all.sort_unstable();
        for v in &mut self.latency {
            v.sort_unstable();
        }
        self.run.sort_unstable();
        let entries = self.entries.each_mut().map(|v| {
            v.sort_unstable();
            format!("{} {:.1}/{:.1}/{:.1}", v.len(), quantile_ms(v, 0.5), quantile_ms(v, 0.95), quantile_ms(v, 1.0))
        });
        let by_class = |c: usize| {
            let v = &self.latency[c];
            format!(
                "{} {:.1}/{:.1}",
                v.len(),
                quantile_ms(v, 0.95),
                quantile_ms(v, 1.0)
            )
        };
        let polls = PENDING_POLLS.swap(0, Ordering::Relaxed);
        let line = format!(
            "dstorage lag ({secs:.1} s): reads {} ({:.0}/s), in {:.1} MB/s, out {:.1} MB/s; \
             latency ms p50 {:.1} p95 {:.1} max {:.1}; by class (low, normal, high: n p95/max) {} | {} | {}; \
             worker ms p50 {:.2} p95 {:.2} max {:.1}; waiting {} (most on one queue {}), running {}, held for Submit {}, \
             oldest open {:.0} ms; staging {:.1}/{:.0} MiB, waits for staging {}; failed {}, dropped {}, retried 0 \
             (no retries); title polls of a pending status {:.0}/s; status entries ms from queued to written (n p50/p95/max): \
             after batches under 1 MiB {}, after others {}",
            all.len(),
            all.len() as f64 / secs,
            self.source_bytes as f64 / secs / 1e6,
            self.written_bytes as f64 / secs / 1e6,
            quantile_ms(&all, 0.5),
            quantile_ms(&all, 0.95),
            quantile_ms(&all, 1.0),
            by_class(0),
            by_class(1),
            by_class(2),
            quantile_ms(&self.run, 0.5),
            quantile_ms(&self.run, 0.95),
            quantile_ms(&self.run, 1.0),
            now.waiting,
            self.waiting_max,
            now.running,
            now.held,
            oldest.as_secs_f64() * 1000.0,
            now.staged as f64 / f64::from(1 << 20),
            now.staging as f64 / f64::from(1 << 20),
            now.staging_waits,
            self.failed,
            self.dropped,
            polls as f64 / secs,
            entries[0],
            entries[1],
        );
        let open = std::mem::take(&mut self.open);
        let places = std::mem::take(&mut self.places);
        let mut files = std::mem::take(&mut self.files);
        files.values_mut().for_each(|f| *f = [0; 3]);
        *self = Stats {
            open,
            places,
            decoded_in_all: self.decoded_in_all,
            files,
            ..Stats::default()
        };
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_read_again_is_told_by_how_soon_and_by_file() {
        let mut s = Stats::default();
        let read = |place, mb: u32, bcpack| Done { source: 1, written: mb * 1_000_000, bcpack, zlib: false, place: Some(place) };
        let finish = |s: &mut Stats, done, file: &str| s.finished(0, Duration::ZERO, done, file);
        // Place 1 is read three times: 100 MB of BCPack between the first two
        // (zlib's do not count), 400 between the second and the third.
        finish(&mut s, read(1, 4, 7), "D:\\stream\\a.rpf");
        finish(&mut s, read(2, 100, 1), "stream/b.rpf");
        finish(&mut s, read(3, 500, 0), "stream/b.rpf");
        assert!(s.again_line().contains("BCPack 104.0 MB, of places read before 0.0:"), "a first read is none again: {}", s.again_line());
        finish(&mut s, read(1, 4, 7), "D:\\stream\\a.rpf");
        finish(&mut s, read(4, 400, 7), "stream/b.rpf");
        finish(&mut s, read(1, 4, 7), "D:\\stream\\a.rpf");
        finish(&mut s, read(3, 500, 0), "stream/b.rpf");
        let line = s.again_line();
        assert!(line.contains("BCPack 512.0 MB, of places read before 8.0: with less than 128 MB of BCPack between the two 4.0, 128-256 0.0, 256-512 4.0, more 0.0;"), "{line}");
        assert!(line.contains("after less than 30 s 8.0, 30-60 0.0,"), "{line}");
        assert!(line.ends_with("the most: b.rpf 1 reads 500.0 MB (BCPack 0.0), a.rpf 2 reads 8.0 MB (BCPack 8.0)"), "{line}");
        // A new window counts anew, the places and what lay between kept.
        let now = Now { waiting: 0, running: 0, held: 0, staged: 0, staging: 0, staging_waits: 0 };
        let _ = s.line(Duration::from_secs(5), &now);
        assert!(s.again_line().ends_with("read again the most: none"));
        finish(&mut s, read(2, 100, 1), "stream/b.rpf");
        assert!(s.again_line().contains("256-512 100.0, more 0.0"), "{}", s.again_line());
        assert_eq!([0, 127, 128, 511, 512].map(|v| bucket(&FAR, v)), [0, 0, 1, 2, 3]);
    }

    #[test]
    fn quantiles_are_nearest_rank() {
        let v: Vec<u32> = (1..=100).map(|i| i * 1000).collect();
        assert_eq!(quantile_ms(&v, 0.5), 50.0);
        assert_eq!(quantile_ms(&v, 0.95), 95.0);
        assert_eq!(quantile_ms(&v, 1.0), 100.0);
        assert_eq!(quantile_ms(&[], 0.95), 0.0);
        assert_eq!(quantile_ms(&[7000], 0.5), 7.0);
    }

    #[test]
    fn a_window_counts_finished_reads_and_keeps_open_ones() {
        let mut s = Stats::default();
        s.submitted(1, 2, 3);
        s.submitted(2, 0, 5);
        s.submitted(3, 1, 1);
        s.finished(1, Duration::from_millis(2), Done { source: 100, written: 400, ..Done::default() }, "file");
        s.dropped([2, 99].into_iter());
        s.failed();
        s.written([(3000, 100), (9000, 4096), (700_000, 2 << 20)].into_iter());
        let now = Now {
            waiting: 0,
            running: 1,
            held: 0,
            staged: 0,
            staging: 32 << 20,
            staging_waits: 0,
        };
        let line = s.line(Duration::from_secs(5), &now);
        assert!(line.contains("reads 1 "), "{line}");
        assert!(line.contains("(most on one queue 5)"), "{line}");
        assert!(line.contains("failed 1, dropped 1"), "{line}");
        assert!(line.ends_with("under 1 MiB 2 3.0/9.0/9.0, after others 1 700.0/700.0/700.0"), "{line}");
        assert!(s.entries.iter().all(Vec::is_empty));
        assert!(
            line.contains("| 1 "),
            "the high class holds the one read: {line}"
        );
        // Read 3 is still open into the next window; the rest starts over.
        assert_eq!(s.open.len(), 1);
        assert!(s.latency.iter().all(Vec::is_empty) && s.run.is_empty());
        assert_eq!((s.failed, s.dropped, s.waiting_max), (0, 0, 0));
    }

    /// The slowest reads of a window, the longest first, and the reads of a
    /// place read before, in this window or an earlier one.
    #[test]
    fn the_second_line_names_slow_reads_and_counts_repeats() {
        let mut s = Stats::default();
        let ms = Duration::from_millis;
        let bc7 = Done { source: 300 << 10, written: 4 << 20, bcpack: 7, zlib: true, place: Some(1) };
        for (took, done) in [(99, bc7), (250, bc7), (120, Done::default()), (400, bc7), (130, bc7), (110, bc7)] {
            s.note_slow(ms(took), ms(5), 1, done);
        }
        let line = s.batches_line();
        assert!(line.contains("reads of 100 ms or more 5, the slowest: 400 ms (worker 5) BC7 zlib 300 to 4096 KiB normal, 250 ms "), "{line}");
        assert!(line.contains("120 ms (worker 5) plain 0 to 0 KiB normal; "), "the fourth and last: {line}");
        s.submitted(1, 1, 1);
        s.finished(1, ms(1), bc7, "file");
        s.finished(2, ms(1), Done { place: Some(2), ..bc7 }, "file");
        s.finished(3, ms(1), Done { place: None, ..bc7 }, "file");
        let now = Now { waiting: 0, running: 0, held: 0, staged: 0, staging: 1 << 20, staging_waits: 0 };
        s.line(Duration::from_secs(5), &now);
        assert!(s.slowest.is_empty() && s.slow == 0 && s.places.len() == 2, "a new window, the places kept");
        s.finished(4, ms(1), bc7, "file");
        s.finished(5, ms(1), Done { bcpack: 0, zlib: false, ..bc7 }, "file");
        let line = s.batches_line();
        assert!(line.contains("read before in this run 2 reads 8.4 MB out, of them decoded by BCPack 4.2 of 4.2 MB; places read 2"), "{line}");
    }

    /// Only the title's first look at an entry counts, and one written again
    /// before it counts from then.
    #[test]
    fn the_first_look_at_an_entry_counts() {
        // (The statics are this test's alone: other tests' entries lie elsewhere.)
        let entry = 0x10;
        entry_seen(entry);
        entry_written(entry, 100);
        std::thread::sleep(Duration::from_millis(5));
        entry_seen(entry);
        entry_seen(entry);
        let seen = SEEN.lock().unwrap();
        assert!(seen[0].iter().any(|&us| us >= 5000), "{seen:?}");
        drop(seen);
        let unseen = UNSEEN.lock().unwrap();
        assert!(!unseen.as_ref().unwrap().contains_key(&entry));
    }
}
