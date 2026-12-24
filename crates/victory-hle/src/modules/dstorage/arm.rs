//! mac (`VICTORY_DSTORAGE_UNPACK`, off by default): large zlib streams are
//! unpacked by a helper process of the Mac's own architecture
//! (`victory-unpack`), where libdeflate is about 1.3 times as fast as here
//! under Rosetta.
//!
//! - `arm`: a plain zlib request from a file, unpacking to
//!   `VICTORY_DSTORAGE_UNPACK_FROM` bytes (default 256 KiB) or more, is
//!   posted to the helper by the worker that took it, which goes on to its
//!   next read; one thread here (the collector) takes what the helper has
//!   ended, copies it into the title's memory and ends the read as a worker
//!   would (`complete`). The read stays among its queue's running ones
//!   until then, so no status entry is written sooner than it would be.
//! - `check`: as `arm`, and every such stream is unpacked here too; what is
//!   written is ours; bytes that differ are said loudly and end the use of
//!   the helper for the run.
//! - `log`: nothing goes to the helper; the line counts zlib streams by
//!   size.
//!
//! The helper writes nowhere but the shared memory; the title's memory is
//! written here. A read the helper has not ended after
//! `VICTORY_DSTORAGE_UNPACK_WAIT_MS` (default 250; half of that from when
//! it began the read, if that is later) is given up and unpacked here, by
//! the next worker that is free: one the helper has not begun is taken back
//! from it; one it is at keeps its place in the shared memory until the
//! helper ends it, and what it makes of it is not read.
//!
//! The helper stays in use for the whole run (`victory_unpack::keeper`):
//!
//! - late: nothing new is posted to it until it has caught up. It is not
//!   ended, and the reads after that go to it again;
//! - gone, silent (it has reads and ends none for [`SILENCE`]), or without
//!   a result for [`LOST_RUN`] reads in a row: it is ended, and a new one
//!   is started, half a second later at first, a minute at most. Reads and
//!   files' numbers belong to the helper they were given to; the new one has
//!   shared memory of its own. Until it is there, reads are unpacked here;
//! - `check` found other bytes, or the collector panicked: the helper is
//!   not used again in the run.
//!
//! It ends when its input ends: with this process, however this process ends.
//!
//! `VICTORY_DSTORAGE_UNPACK_HOST`: the helper's file as Wine names it
//! (default: `victory-unpack-host` beside this program);
//! `VICTORY_DSTORAGE_UNPACK_THREADS`: its threads (default 10).
//!
//! `VICTORY_DSTORAGE_UNPACK_WAKE=each` (off by default): the collector is
//! woken for every read the helper ends. Without it, only when its oldest
//! read is ended or half of those it has are: one that is ended sooner lies
//! there until then. The line `dstorage unpack times` says, with the switch
//! and without it, how long reads waited for the helper, were with it, lay
//! ended until the collector saw them, and took to be written.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use victory_unpack::KIND_ZLIB;
use victory_unpack::batch::{Client, Clocks, Moments, Taken, ZLIB_NO_ADLER, host_name_of, host_name_wide};
use victory_unpack::keeper::{Keeper, LOST_RUN, Late, Lent, Link, Patience, SILENCE, Said, Turn, Watch};

use super::{BCPACK, File, HRESULT, Instance, Job, MEMORY_SOURCE, PAGE_DESTINATION, Request, Scheduler, ZLIB};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Log,
    Arm,
    Check,
}

struct Settings {
    mode: Mode,
    /// Bytes a stream unpacks to from which it goes to the helper.
    from: usize,
    threads: usize,
    /// The longest a read is left with the helper.
    wait: Duration,
    /// The collector is woken for every read ended (`VICTORY_DSTORAGE_UNPACK_WAKE=each`).
    each: bool,
    /// The collector and the thread that hears the helper run at highest
    /// (`VICTORY_DSTORAGE_UNPACK_PRIORITY=high`).
    high: bool,
}

/// `VICTORY_DSTORAGE_UNPACK_PRIORITY`: whether our two threads of the helper's are raised; `Err`: not a value of its.
fn priority_from(value: &str) -> Result<bool, ()> {
    match value.trim() {
        "" | "0" => Ok(false),
        "high" | "1" => Ok(true),
        _ => Err(()),
    }
}

/// `VICTORY_DSTORAGE_UNPACK_WAKE`: whether the collector is woken for every read; `Err`: not a value of its.
fn wake_from(value: &str) -> Result<bool, ()> {
    match value.trim() {
        "" | "0" => Ok(false),
        "each" | "1" => Ok(true),
        _ => Err(()),
    }
}

/// Reads with the helper at most (a worker that finds as many unpacks its read here).
// (64: with 32, in the game's first run with the helper, a quarter of the
// large reads found as many there; that run was `check`, whose collector
// unpacks every stream again by itself, so `arm` should meet it less.)
const MOST: usize = 64;

fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(|| {
        let number = |name: &str, default: usize, most: usize| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n >= 1 && n <= most).unwrap_or(default);
        let asked = std::env::var("VICTORY_DSTORAGE_UNPACK").unwrap_or_default();
        let mode = match asked.trim() {
            "arm" => Mode::Arm,
            "check" => Mode::Check,
            "log" => Mode::Log,
            "" | "0" => Mode::Off,
            other => {
                tracing::warn!("VICTORY_DSTORAGE_UNPACK={other}: not arm, check or log; off");
                Mode::Off
            }
        };
        let wake = std::env::var("VICTORY_DSTORAGE_UNPACK_WAKE").unwrap_or_default();
        let each = wake_from(&wake).unwrap_or_else(|()| {
            tracing::warn!("VICTORY_DSTORAGE_UNPACK_WAKE={wake}: not each; off");
            false
        });
        let level = std::env::var("VICTORY_DSTORAGE_UNPACK_PRIORITY").unwrap_or_default();
        let high = priority_from(&level).unwrap_or_else(|()| {
            tracing::warn!("VICTORY_DSTORAGE_UNPACK_PRIORITY={level}: not high; off");
            false
        });
        let settings = Settings {
            mode,
            each,
            high,
            from: number("VICTORY_DSTORAGE_UNPACK_FROM", 256 << 10, victory_unpack::batch::AREA),
            // (Ten: of 4, 6 and 10 measured outside the game with the cores
            // taken, the only number with which the reads were faster and
            // the other threads lost less than without the helper.)
            threads: number("VICTORY_DSTORAGE_UNPACK_THREADS", 10, 64),
            wait: Duration::from_millis(number("VICTORY_DSTORAGE_UNPACK_WAIT_MS", 250, 60_000) as u64),
        };
        if mode != Mode::Off {
            tracing::info!(
                from = settings.from,
                threads = settings.threads,
                wait_ms = settings.wait.as_millis() as u64,
                wake_each = settings.each,
                high = settings.high,
                "VICTORY_DSTORAGE_UNPACK={}: zlib streams of `from` bytes and more are unpacked by the helper process (log: only counted)",
                asked.trim()
            );
        }
        settings
    })
}

/// The helper in use, and those after it. (Ended: none is used any more in this run.)
static KEEPER: Keeper = Keeper::new();
/// Reads with the helper now.
static FLYING: AtomicUsize = AtomicUsize::new(0);
/// Reads posted and not yet the collector's.
static POSTED: Mutex<VecDeque<Flying>> = Mutex::new(VecDeque::new());
static COME: Condvar = Condvar::new();

/// `at` as our side's moments are counted ([`Moments`]).
fn nanos(at: Instant) -> u64 {
    static BEGAN: OnceLock<Instant> = OnceLock::new();
    // (The first is asked for before anything is posted: `start`.)
    at.saturating_duration_since(*BEGAN.get_or_init(Instant::now)).as_nanos() as u64
}

/// A read with the helper.
struct Flying {
    job: Job,
    /// Its part with the helper it was posted to, and with no other.
    lent: Lent,
    patience: Patience,
    /// When its worker took it, and when it was posted.
    started: Instant,
    at: Instant,
    /// Just before it was posted: the helper cannot have taken it sooner.
    before: Instant,
}

/// Why a zlib read was unpacked here (the line's counts).
#[derive(Clone, Copy)]
enum Ours {
    Small,
    NotPlain,
    Cache,
    NotReady,
    Busy,
    NoFile,
    NoRoom,
    Lost,
    Late,
    Paused,
}

const OURS: [(Ours, &str); 10] = [
    (Ours::Late, "the helper late"),
    (Ours::Lost, "lost by the helper"),
    (Ours::Busy, "too many with the helper"),
    (Ours::Paused, "the helper paused to catch up"),
    (Ours::NoRoom, "no room in the shared memory"),
    (Ours::NotReady, "the helper not ready or stopped"),
    (Ours::NoFile, "file not named to the helper"),
    (Ours::Cache, "the inflate cache's"),
    (Ours::NotPlain, "not plain zlib from a file"),
    (Ours::Small, "smaller"),
];

#[derive(Default)]
struct Counts {
    handed: AtomicU64,
    bytes: AtomicU64,
    ours: [AtomicU64; 10],
    /// What the workers spent unpacking the reads given back to them.
    back_ns: AtomicU64,
    /// Streams the helper unpacked that ended short of their buffer.
    short: AtomicU64,
    /// zlib streams by what they unpack to: under 64 KiB, 64 to 256 KiB, more; their number and bytes.
    sizes: [[AtomicU64; 2]; 3],
    /// ms from posted to written into the title's memory.
    waits: Mutex<Vec<f32>>,
    /// The moments of the reads the helper unpacked, and when each was
    /// written; how far the two clocks are apart (kept for the run).
    times: Mutex<Times>,
    /// Over the whole run.
    run: Run,
}

/// The moments of one helper's reads. (Each helper has a clock of its own.)
#[derive(Default)]
struct Times {
    generation: u32,
    clocks: Clocks,
    passed: Vec<(Moments, u64)>,
}

impl Times {
    fn add(&mut self, generation: u32, moments: Moments, written: u64) {
        if generation != self.generation {
            // (A read of an older helper's, taken after the next one's first: not counted.)
            if generation < self.generation {
                return;
            }
            *self = Times { generation, ..Times::default() };
        }
        self.clocks.add(&moments);
        if self.passed.len() < 1 << 16 {
            self.passed.push((moments, written));
        }
    }
}

/// What became of the helper in the whole run.
#[derive(Default)]
struct Run {
    /// Reads given up before the helper had begun them, and while it was at them.
    queued: AtomicU64,
    at_work: AtomicU64,
    pauses: AtomicU64,
    paused_ms: AtomicU64,
    /// Reads unpacked here in a pause, and while there was no helper.
    in_pauses: AtomicU64,
    without: AtomicU64,
    lost: AtomicU64,
    /// Helpers started, gone or ended by us, and starts that failed.
    started: AtomicU64,
    gone: AtomicU64,
    failed: AtomicU64,
}

impl Run {
    /// The line of it, if anything went another way than it should.
    fn line(&self) -> Option<String> {
        let n = |of: &AtomicU64| of.load(Ordering::Relaxed);
        let bad = [&self.queued, &self.at_work, &self.pauses, &self.lost, &self.gone, &self.failed];
        if bad.iter().all(|of| n(of) == 0) {
            return None;
        }
        Some(format!(
            "dstorage unpack, the run so far: reads late {} (not begun by the helper {}, at work {}), pauses {}, {} ms in all, reads unpacked here in them {}; \
             helpers started {}, gone or ended {}, starts that failed {}, reads lost {}, reads unpacked here for want of a helper {}",
            n(&self.queued) + n(&self.at_work),
            n(&self.queued),
            n(&self.at_work),
            n(&self.pauses),
            n(&self.paused_ms),
            n(&self.in_pauses),
            n(&self.started),
            n(&self.gone),
            n(&self.failed),
            n(&self.lost),
            n(&self.without)
        ))
    }
}

fn counts() -> &'static Counts {
    static COUNTS: OnceLock<Counts> = OnceLock::new();
    COUNTS.get_or_init(Counts::default)
}

fn add(to: &AtomicU64, n: u64) {
    to.fetch_add(n, Ordering::Relaxed);
}

fn ours(why: Ours) {
    let counts = counts();
    add(&counts.ours[why as usize], 1);
    match why {
        Ours::Paused => add(&counts.run.in_pauses, 1),
        Ours::NotReady => add(&counts.run.without, 1),
        Ours::Lost => add(&counts.run.lost, 1),
        _ => {}
    }
}

/// Starts the collector and the helper's keeper, off the caller's thread
/// (the scheduler's start): reads are not posted until there is a helper.
pub(super) fn start(scheduler: &'static Scheduler) {
    if !matches!(settings().mode, Mode::Arm | Mode::Check) {
        return;
    }
    nanos(Instant::now());
    let named = |name: &str| std::thread::Builder::new().name(name.into());
    let started = named("dstorage unpack")
        .spawn(move || {
            raise("dstorage unpack");
            collect(scheduler)
        })
        .and_then(|_| named("unpack keeper").spawn(|| KEEPER.run(begin, say)));
    if let Err(error) = started {
        KEEPER.end();
        tracing::warn!(%error, "dstorage unpack: no thread for the collector or the helper's keeper; zlib streams are unpacked here");
    }
}

/// What became of the helper, into the log.
fn say(said: Said) {
    let run = &counts().run;
    let ms = |of: Duration| of.as_millis() as u64;
    match said {
        Said::Started { generation: 1, .. } => {
            add(&run.started, 1);
            tracing::info!("dstorage unpack: the helper is started and has the shared memory");
        }
        Said::Started { generation, without } => {
            add(&run.started, 1);
            tracing::info!("dstorage unpack: helper {generation} is started, after {} ms without one; reads go to it, with files' numbers and shared memory of its own", ms(without));
        }
        Said::NotStarted { why, again } => {
            add(&run.failed, 1);
            tracing::warn!("dstorage unpack: the helper did not start ({why}); zlib streams are unpacked here, and it is tried again in {} ms", ms(again));
        }
        Said::Gone { generation, lived, again } => {
            add(&run.gone, 1);
            tracing::warn!("dstorage unpack: helper {generation} is gone after {} ms; zlib streams are unpacked here, and the next one is started in {} ms", ms(lived), ms(again));
        }
    }
}

/// `VICTORY_DSTORAGE_UNPACK_PRIORITY=high`: the calling thread, `part`, runs
/// at highest from here on (a read the helper ends is heard by one of these
/// two threads and taken back by the other).
fn raise(part: &'static str) {
    if settings().high {
        crate::modules::priority::unpack_thread(part);
    }
}

/// Starts the run's helper `generation`, with a shared file of its own.
fn begin(generation: u32) -> Result<Link, String> {
    let program = match std::env::var_os("VICTORY_DSTORAGE_UNPACK_HOST") {
        Some(named) => PathBuf::from(named),
        None => std::env::current_exe().map_err(|e| e.to_string())?.parent().ok_or("this program has no folder")?.join("victory-unpack-host"),
    };
    let shared = std::env::temp_dir().join(format!("victory-unpack-{}-{generation}.shared", std::process::id()));
    // (Left by a run that ended before its helper had it.)
    let _ = std::fs::remove_file(&shared);
    let named = host_name_of(&shared).ok_or("the shared file has no name on the host")?;
    let client = Client::start_with(&program, settings().threads, Duration::from_secs(5), &shared, &named, || raise("unpack replies")).map_err(|e| format!("{}: {e}", program.display()))?;
    if !client.native() {
        // (Dropped here: its connection closes, and it ends.)
        return Err(format!("{}: not built for Apple silicon, it would unpack no faster than we do", program.display()));
    }
    Link::new(client, generation).ok_or_else(|| "no caller's number".into())
}

/// Counts a zlib read by its size; posts it to the helper if it is one for
/// it and the helper can take it: then the read is the collector's to end,
/// and the worker goes on. Otherwise the read comes back, the worker's to
/// run as ever.
pub(super) fn offer(job: Job, started: Instant) -> Result<(), Job> {
    let settings = settings();
    let request = &job.request;
    if settings.mode == Mode::Off || request.options & ZLIB == 0 {
        return Err(job);
    }
    let plain = request.options & BCPACK == 0;
    let size = if plain { request.destination_size } else { request.intermediate_size } as usize;
    let sized = &counts().sizes[if size < 64 << 10 { 0 } else if size < 256 << 10 { 1 } else { 2 }];
    sized[0].fetch_add(1, Ordering::Relaxed);
    sized[1].fetch_add(size as u64, Ordering::Relaxed);
    if settings.mode == Mode::Log {
        return Err(job);
    }
    let why = 'ours: {
        if !plain || request.options & !(ZLIB | PAGE_DESTINATION) != 0 || request.options & MEMORY_SOURCE != 0 || request.source.is_null() || request.destination.is_null() {
            break 'ours Ours::NotPlain;
        }
        if size < settings.from {
            break 'ours Ours::Small;
        }
        // (As `execute_as` asks: such a read is the inflate cache's.)
        if request.options == ZLIB && super::inflate_cache::Key::fits(size) && super::inflate_cache::shard_budget() > 0 {
            break 'ours Ours::Cache;
        }
        // (This one helper from here on: another that takes its place meanwhile has no part in this read.)
        let Some(link) = KEEPER.link().filter(|_| !KEEPER.ended()) else {
            break 'ours Ours::NotReady;
        };
        if link.paused() {
            break 'ours Ours::Paused;
        }
        if FLYING.load(Ordering::Acquire) >= MOST {
            break 'ours Ours::Busy;
        }
        // SAFETY: a file object we created; the title keeps it open until the request completes.
        let file = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
        let Some(number) = file.helper.with(&link, || host_name(&file.file)) else {
            break 'ours if link.gone() { Ours::NotReady } else { Ours::NoFile };
        };
        // (`VICTORY_DSTORAGE_SKIP_ADLER`: the helper checks what we would.)
        let adler = if super::inflate_options().check_adler { 0 } else { ZLIB_NO_ADLER };
        let before = Instant::now();
        let Some(lent) = link.post(KIND_ZLIB, adler, number, request.offset, request.source_size as usize, size) else {
            break 'ours if link.gone() { Ours::NotReady } else { Ours::NoRoom };
        };
        // Under the lock the collector's end takes (`Hands::drop`): a read
        // is the collector's only if there is one to end it.
        let mut queue = POSTED.lock().unwrap_or_else(|e| e.into_inner());
        if KEEPER.ended() {
            drop(queue);
            lent.abandon();
            break 'ours Ours::NotReady;
        }
        FLYING.fetch_add(1, Ordering::AcqRel);
        add(&counts().handed, 1);
        add(&counts().bytes, size as u64);
        let at = Instant::now();
        queue.push_back(Flying { job, lent, patience: Patience::new(at), started, at, before });
        drop(queue);
        COME.notify_one();
        return Ok(());
    };
    ours(why);
    Err(job)
}

/// The collector: ends the reads the helper has ended, and gives those it
/// is late with, or lost, back to the workers. It unpacks none by itself:
/// while it did, the reads the helper ended lay there, and were late too.
fn collect(scheduler: &'static Scheduler) -> ! {
    /// How soon a pause is looked at again.
    const SOON: Duration = Duration::from_millis(5);
    let settings = settings();
    let mut input = Vec::new();
    let mut hands = Hands { mine: VecDeque::new(), now: None, loose: None, scheduler };
    // The helper of the newest read.
    let mut watch: Option<Watch> = None;
    // Whether the last wait ended because the helper had ended something.
    let mut woken = false;
    loop {
        let had = hands.mine.len();
        {
            let mut posted = POSTED.lock().unwrap_or_else(|e| e.into_inner());
            while hands.mine.is_empty() && posted.is_empty() {
                // (In a pause nothing comes: its end is looked for.)
                if watch.as_ref().is_some_and(Watch::busy) {
                    posted = COME.wait_timeout(posted, SOON).unwrap_or_else(|e| e.into_inner()).0;
                    break;
                }
                posted = COME.wait(posted).unwrap_or_else(|e| e.into_inner());
            }
            hands.mine.extend(posted.drain(..));
        }
        let came = hands.mine.len() > had;
        for flying in hands.mine.iter().skip(had) {
            let link = flying.lent.link();
            if watch.as_ref().is_none_or(|w| w.link().generation() < link.generation()) {
                watch = Some(Watch::new(link.clone()));
            }
        }
        let of_watch = |lent: &Lent, watch: &Option<Watch>| watch.as_ref().is_some_and(|w| w.link().generation() == lent.link().generation());
        let mut ended = false;
        // The least time a read may still be left with the helper; whether one waits there, not begun.
        let (mut least, mut queued) = (settings.wait, false);
        for _ in 0..hands.mine.len() {
            let Some(flying) = hands.mine.pop_front() else { break };
            // (In `hands` while it is worked on: see `Hands::drop`.)
            let flying = hands.now.insert(flying);
            let request = &flying.job.request;
            let result = match flying.lent.look() {
                Taken::Running => {
                    let taken = flying.lent.taken();
                    let left = flying.patience.left(taken, settings.wait, Instant::now());
                    let Some(flying) = hands.now.take() else { continue };
                    match left {
                        Ok(left) => {
                            least = least.min(left);
                            queued |= !taken;
                            hands.mine.push_back(flying);
                        }
                        // Late: whatever the helper makes of it is not read.
                        Err(how) => {
                            let Flying { job, lent, patience, started, at, before } = flying;
                            // (In `hands` until it is decided whose it is: see `Hands::drop`.)
                            hands.loose = Some((job, started));
                            let given_up = match &mut watch {
                                Some(watch) if watch.link().generation() == lent.link().generation() => watch.give_up(lent, how),
                                _ => {
                                    lent.abandon();
                                    Ok(false)
                                }
                            };
                            let Some((job, _)) = hands.loose.take() else { continue };
                            match given_up {
                                // (Begun just now: it has its time from here.)
                                Err(lent) => {
                                    queued = true;
                                    hands.mine.push_back(Flying { job, lent, patience, started, at, before });
                                }
                                Ok(begins) => {
                                    give_back(scheduler, job, started);
                                    late(how, at, begins);
                                    ended = true;
                                }
                            }
                        }
                    }
                    continue;
                }
                Taken::Done(bytes) => {
                    let seen = Instant::now();
                    let moments = flying.lent.times().map(|[taken, ended]| Moments { posted: nanos(flying.before), taken, ended, seen: nanos(seen) });
                    let result = land(request, bytes, settings.mode == Mode::Check, &mut input);
                    if let Some(watch) = watch.as_mut().filter(|w| w.link().generation() == flying.lent.link().generation()) {
                        watch.came(true);
                    }
                    if let Ok(mut waits) = counts().waits.lock()
                        && waits.len() < 1 << 16
                    {
                        waits.push(flying.at.elapsed().as_secs_f32() * 1e3);
                    }
                    if let Some(moments) = moments
                        && let Ok(mut times) = counts().times.lock()
                    {
                        times.add(flying.lent.link().generation(), moments, nanos(Instant::now()));
                    }
                    result
                }
                // Lost: the helper is gone, or could not unpack it (a file
                // it cannot open, a stream it takes for bad).
                Taken::Lost => {
                    let Some(Flying { job, lent, started, .. }) = hands.now.take() else { continue };
                    give_back(scheduler, job, started);
                    ours(Ours::Lost);
                    let link = lent.link().clone();
                    let own = of_watch(&lent, &watch);
                    lent.done();
                    if !link.gone() && own && watch.as_mut().is_some_and(|w| w.came(false)) {
                        tracing::warn!("dstorage unpack: {LOST_RUN} reads in a row came back from the helper without a result: it is ended, and the next one is started");
                        KEEPER.retire(&link);
                    }
                    ended = true;
                    continue;
                }
            };
            let Some(flying) = hands.now.take() else { continue };
            flying.lent.done();
            FLYING.fetch_sub(1, Ordering::AcqRel);
            drop(super::complete(scheduler, &flying.job, result, flying.started, super::read_halves::By::Helper));
            ended = true;
        }
        if let Some(watch) = &mut watch {
            let out = hands.mine.iter().any(|f| f.lent.link().generation() == watch.link().generation());
            match watch.turn(queued, out) {
                Turn::Nothing => {}
                Turn::Resumed(pause) => {
                    let (run, ms) = (&counts().run, pause.since.elapsed().as_millis() as u64);
                    add(&run.paused_ms, ms);
                    tracing::info!(
                        "dstorage unpack: the helper has caught up after {ms} ms, and reads go to it again; late in this pause {} (not begun by it {}, at work {})",
                        pause.queued + pause.at_work,
                        pause.queued,
                        pause.at_work
                    );
                }
                // (The keeper's line says that it is gone.)
                Turn::Cut(pause) => add(&counts().run.paused_ms, pause.since.elapsed().as_millis() as u64),
                Turn::Silent(long) => {
                    tracing::warn!("dstorage unpack: the helper has reads and has ended none for {} ms (at most {}): it is ended, and the next one is started", long.as_millis(), SILENCE.as_millis());
                    KEEPER.retire(watch.link());
                }
            }
            if watch.busy() {
                least = least.min(SOON);
            }
        }
        // Nothing ended: until the oldest is, or half of them are (`each`:
        // or any one is, one posted since too), or one has been there as
        // long as a read may (the next turn takes it for late).
        if ended {
            woken = false;
        } else if let Some(oldest) = hands.mine.front() {
            let out = if settings.each { 1 } else { hands.mine.len() };
            rest(&mut woken, came, &POSTED, &COME, || oldest.lent.wait(least, out));
        }
    }
}

/// Counts a read given up as late; the first of a pause has a line.
fn late(how: Late, at: Instant, begins: bool) {
    ours(Ours::Late);
    let run = &counts().run;
    let doing = match how {
        Late::Queued => {
            add(&run.queued, 1);
            "had not begun it"
        }
        Late::AtWork => {
            add(&run.at_work, 1);
            "was still at it"
        }
    };
    if begins {
        add(&run.pauses, 1);
        tracing::warn!(
            "dstorage unpack: a read is late: posted {} ms ago, the helper {doing}; {} reads are with it; no new ones until it has caught up",
            at.elapsed().as_millis(),
            FLYING.load(Ordering::Acquire)
        );
    }
}

/// A read that was with the helper, for the next worker that is free: it
/// runs it as its own ([`ran_back`]) before any that waits in a queue.
fn give_back(scheduler: &'static Scheduler, job: Job, started: Instant) {
    scheduler.lock().returned.push_back((job, started));
    FLYING.fetch_sub(1, Ordering::AcqRel);
    scheduler.work.notify_one();
}

/// A worker ran a read given back, in `took`.
pub(super) fn ran_back(took: Duration) {
    add(&counts().back_ns, took.as_nanos() as u64);
}

/// The collector's rest after a turn in which nothing of its was ended:
/// `wait` (`true`: the helper has ended something). `offer` posts a read
/// and only then puts it in `posted`: if the helper ends it between the
/// two, `wait` is over at once and finds the collector nothing, turn after
/// turn, for as long as the thread that posted it has no core. So a turn
/// that was woken and in which no read `came` either rests until one is put
/// there, 1 ms at most; the turn after it waits as ever.
fn rest<T>(woken: &mut bool, came: bool, posted: &Mutex<VecDeque<T>>, come: &Condvar, wait: impl FnOnce() -> bool) {
    if !*woken || came {
        *woken = wait();
        return;
    }
    *woken = false;
    let queue = posted.lock().unwrap_or_else(|e| e.into_inner());
    if queue.is_empty() {
        drop(come.wait_timeout(queue, Duration::from_millis(1)));
    }
}

/// The reads the collector has. If the collector panics, every read it
/// had, and every read posted and not yet its, is unpacked here and ended,
/// and no more are posted: none is left running for ever.
struct Hands {
    mine: VecDeque<Flying>,
    /// The one being worked on.
    now: Option<Flying>,
    /// A late one's job while its part with the helper is given up, and when its worker took it.
    loose: Option<(Job, Instant)>,
    scheduler: &'static Scheduler,
}

impl Drop for Hands {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        // (`offer` looks at this under the lock taken below.)
        KEEPER.end();
        tracing::error!("dstorage unpack: THE COLLECTOR PANICKED; its reads are unpacked here, and the helper is not used again in this run");
        let mut input = Vec::new();
        loop {
            let next = self.now.take().or_else(|| self.mine.pop_front()).or_else(|| POSTED.lock().unwrap_or_else(|e| e.into_inner()).pop_front());
            let Some((job, started)) = next.map(|flying| (flying.job, flying.started)).or_else(|| self.loose.take()) else { break };
            let result = super::execute(&job.request, &mut input);
            FLYING.fetch_sub(1, Ordering::AcqRel);
            drop(super::complete(self.scheduler, &job, result, started, super::read_halves::By::Helper));
        }
    }
}

/// What the helper unpacked, into the title's memory. `check`: unpacked
/// here too, and ours is what is written.
fn land(request: &Request, bytes: &[u8], check: bool, input: &mut Vec<u8>) -> Result<(), HRESULT> {
    let size = request.destination_size as usize;
    if check {
        let mut own = vec![0; size];
        let source = super::read_source(request, input)?;
        let n = super::inflate(&source, &mut own)?;
        if (n != bytes.len() || own[..n] != *bytes) && !KEEPER.ended() {
            // (Wrong bytes are no lateness: no helper is used after this one.)
            KEEPER.end();
            let at = own[..n].iter().zip(bytes).position(|(a, b)| a != b);
            tracing::error!(
                offset = request.offset,
                source_size = request.source_size,
                ours = n,
                helpers = bytes.len(),
                first_difference = ?at,
                "dstorage unpack (check): THE HELPER'S BYTES DIFFER FROM OURS; ours are written, and the helper is not used again in this run"
            );
        }
        return super::into_destination(request, size, |out| {
            out[..n].copy_from_slice(&own[..n]);
            Ok(n)
        });
    }
    // (As `inflate` counts them: a stream that ends short of its buffer.
    // Here the title's bytes past its end are left as they were.)
    if bytes.len() < size {
        counts().short.fetch_add(1, Ordering::Relaxed);
    }
    super::into_destination(request, size, |out| {
        let n = bytes.len().min(out.len());
        out[..n].copy_from_slice(&bytes[..n]);
        Ok(n)
    })
}

/// The run's totals so far, if anything went another way than it should.
#[cfg(test)]
pub(super) fn run_line() -> Option<String> {
    counts().run.line()
}

/// Every 5 s, the line (called as reads end).
pub(super) fn tick() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let settings = settings();
    if settings.mode == Mode::Off {
        return;
    }
    let Ok(mut last) = LAST.try_lock() else { return };
    let since = *last.get_or_insert_with(Instant::now);
    let secs = since.elapsed().as_secs_f64();
    if secs < 5.0 {
        return;
    }
    *last = Some(Instant::now());
    drop(last);
    static WAKES: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
    let counts = counts();
    let take = |n: &AtomicU64| n.swap(0, Ordering::Relaxed);
    let (handed, bytes) = (take(&counts.handed), take(&counts.bytes));
    let mut waits = counts.waits.lock().map(|mut w| std::mem::take(&mut *w)).unwrap_or_default();
    waits.sort_by(f32::total_cmp);
    let at = |hundredth: usize| waits.get((waits.len() * hundredth / 100).min(waits.len().saturating_sub(1))).copied().unwrap_or(0.0);
    let by_ourselves: Vec<String> = OURS.iter().map(|&(why, name)| format!("{name} {}", take(&counts.ours[why as usize]))).collect();
    let link = KEEPER.link();
    let wakes = link.as_ref().map(|l| l.wakes()).unwrap_or_default();
    let woken = [wakes[0] - WAKES[0].swap(wakes[0], Ordering::Relaxed).min(wakes[0]), wakes[1] - WAKES[1].swap(wakes[1], Ordering::Relaxed).min(wakes[1])];
    let sizes: Vec<String> = counts.sizes.iter().map(|s| format!("{}, {:.1} MB", take(&s[0]), take(&s[1]) as f64 / 1e6)).collect();
    tracing::info!(
        "dstorage unpack ({secs:.1} s{}): to the helper {handed} streams, {:.1} MB ({:.1} MB/s), ended short of their buffer {}; from posted to written ms p50 {:.1} p95 {:.1}; \
         unpacked here: {} than {} KiB; the workers' time on reads given back {:.1} ms; wakes to the helper {}, back {}; \
         zlib streams by size: under 64 KiB {} | 64 to 256 KiB {} | 256 KiB and more {}",
        match &link {
            _ if KEEPER.ended() => ", the helper stopped",
            None if settings.mode != Mode::Log => ", no helper now",
            Some(link) if link.paused() => ", the helper paused",
            _ => "",
        },
        bytes as f64 / 1e6,
        bytes as f64 / 1e6 / secs,
        take(&counts.short),
        at(50),
        at(95),
        by_ourselves.join(", "),
        settings.from >> 10,
        take(&counts.back_ns) as f64 / 1e6,
        woken[0],
        woken[1],
        sizes[0],
        sizes[1],
        sizes[2]
    );
    let (clocks, passed) = counts.times.lock().map(|mut t| (t.clocks, std::mem::take(&mut t.passed))).unwrap_or_default();
    if let Some(line) = times_line(&clocks, &passed, secs, settings.each) {
        tracing::info!("{line}");
    }
    // (The run's totals so far, whenever they have changed: the last of these lines is the run's.)
    static SAID: Mutex<Option<String>> = Mutex::new(None);
    if let (Some(line), Ok(mut said)) = (counts.run.line(), SAID.lock())
        && said.as_ref() != Some(&line)
    {
        tracing::info!("{line}");
        *said = Some(line);
    }
}

/// The line of what the helper's reads spent their time on; none without any.
fn times_line(clocks: &Clocks, passed: &[(Moments, u64)], secs: f64, each: bool) -> Option<String> {
    let (apart, off) = clocks.apart().filter(|_| !passed.is_empty())?;
    let mut parts: [Vec<u64>; 4] = Default::default();
    for (moments, written) in passed {
        let [before, with, lay] = moments.parts(apart);
        for (part, ns) in parts.iter_mut().zip([before, with, lay, written.saturating_sub(moments.seen)]) {
            part.push(ns);
        }
    }
    // (The collector is one thread: near 1000 ms a second, reads lie ended because it is busy, not because it sleeps.)
    let busy = parts[3].iter().sum::<u64>() as f64 / 1e6 / secs.max(1e-3);
    let [before, with, lay, written] = parts.map(|mut part| {
        part.sort_unstable();
        let at = |hundredth: usize| part[(part.len() * hundredth / 100).min(part.len() - 1)] as f64 / 1e6;
        format!("{:.2}/{:.2}/{:.2}", at(50), at(95), at(100))
    });
    Some(format!(
        "dstorage unpack times ({secs:.1} s, the collector woken {}): {} streams; ms p50/p95/max: posted to taken {before}, with the helper {with}, ended to seen {lay}, seen to written {written} ({busy:.1} ms a second in all); \
         the two clocks matched to {:.2} ms",
        if each { "for each" } else { "for the oldest or half" },
        passed.len(),
        off as f64 / 1e6
    ))
}

/// An open file's name on the host (Wine's own export gives it); none
/// where there is no such thing.
fn host_name(file: &std::fs::File) -> Option<OsString> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut wide = vec![0u16; 2048];
    // SAFETY: the file's own handle, and a buffer of the length said.
    let n = unsafe { GetFinalPathNameByHandleW(file.as_raw_handle() as _, wide.as_mut_ptr(), wide.len() as u32, 0) } as usize;
    if n == 0 || n >= wide.len() {
        return None;
    }
    wide.truncate(n);
    wide.push(0);
    host_name_wide(&wide)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wake_switch_is_off_unless_asked_for() {
        assert_eq!(["", "0", "each", " 1 "].map(wake_from), [Ok(false), Ok(false), Ok(true), Ok(true)]);
        assert_eq!(wake_from("half"), Err(()));
        assert_eq!((priority_from(""), priority_from(" 0 "), priority_from(" high"), priority_from("1")), (Ok(false), Ok(false), Ok(true), Ok(true)));
        assert_eq!(priority_from("40"), Err(()));
    }

    /// A read the helper has ended is put in the queue 40 ms late: until
    /// then every wait is over at once, and the collector's turns are few
    /// all the same (without the rest, hundreds of thousands).
    #[test]
    fn a_read_ended_before_it_is_queued_does_not_keep_the_collector_turning() {
        let (posted, come) = (Mutex::new(VecDeque::new()), Condvar::new());
        let (mut woken, mut turns) = (false, 0u32);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(40));
                posted.lock().unwrap().push_back(());
                come.notify_one();
            });
            while posted.lock().unwrap().is_empty() {
                turns += 1;
                rest(&mut woken, false, &posted, &come, || true);
            }
        });
        // (Two turns a millisecond at most; the sleep above may be longer.)
        assert!((2..2000).contains(&turns), "{turns} turns");
        // A read that came is waited for as ever, and so is one after a wait that ran out.
        let mut waits = 0;
        for (before, came) in [(true, true), (false, false)] {
            woken = before;
            rest(&mut woken, came, &posted, &come, || {
                waits += 1;
                false
            });
            assert!(!woken);
        }
        assert_eq!(waits, 2);
    }

    /// The helper's clock is 7 s ahead; the first read is seen at once, the
    /// second lies ended for 20 ms.
    #[test]
    fn the_times_line_says_how_long_a_read_lay_ended() {
        const MS: u64 = 1_000_000;
        let ahead = 7_000 * MS;
        let quick = Moments { posted: 10 * MS, taken: ahead + 10 * MS, ended: ahead + 12 * MS, seen: 12 * MS };
        let lay = Moments { posted: 11 * MS, taken: ahead + 12 * MS, ended: ahead + 15 * MS, seen: 35 * MS };
        let mut clocks = Clocks::default();
        assert_eq!(times_line(&clocks, &[], 5.0, false), None);
        clocks.add(&quick);
        clocks.add(&lay);
        assert_eq!(times_line(&clocks, &[], 5.0, false), None);
        assert_eq!(
            times_line(&clocks, &[(quick, 13 * MS), (lay, 35 * MS + MS / 2)], 5.0, true).as_deref(),
            Some(
                "dstorage unpack times (5.0 s, the collector woken for each): 2 streams; ms p50/p95/max: posted to taken 1.00/1.00/1.00, with the helper 3.00/3.00/3.00, \
                 ended to seen 20.00/20.00/20.00, seen to written 1.00/1.00/1.00 (0.3 ms a second in all); the two clocks matched to 0.00 ms"
            )
        );
    }
}
