//! mac: `VICTORY_METAL_FRAME_THREAD=1` (off by default, log only): what the
//! title's threads that submit, present and close lists spend a frame on.
//!
//! Every thread measures itself, at its own calls, through the bridge, which
//! asks macOS: under Wine `GetThreadTimes` gives 0 for another thread and the
//! whole process's time for the calling one (17 December 2026, the test
//! below), and to ask macOS for another thread by its block could stop threads. So its window closes at its
//! first call after the lines were said, and the lines tell of the window
//! before: some 5 s late.
//!
//! Every 5 s, per frame, a line for each thread that called
//! `ExecuteCommandLists` or PresentX: its processor time (`GetThreadTimes`),
//! its time in our `execute` (the heap sync, `upload_viewed`, the rest up to
//! the end of `pump`) and in our `present` (of which waiting for the present
//! before), its waits for the GPU in the title's patched fence waits
//! (`victory_loader::amd`, which counts them by thread), and what is left of
//! the window. One more line has the threads that closed lists: their
//! processor time and how many each closed.
//!
//! Of a thread that closes lists the lines also say (series 5,
//! the CPU report "the instrument"): its processor time in the frames of
//! half A and of half B apart (read at the thread's first Close after the
//! halves turn, so a line's 5 s do not mix the two); its lists' time by the
//! clock from Reset to Close, which less the processor time is what the
//! thread waited inside its recording, for a lock or a core; its time making
//! the slots of the draws' tables while recording (every 16th batch of the
//! thread is timed and counted sixteen times: reading the clock costs what a
//! slot's making does) and making slots put off at Close; and the draws and
//! dispatches it recorded.
//!
//! With `VICTORY_METAL_CORE_WAIT=1` (log only; an ask of 19 December,
//! the QoS report section 4; it turns these lines on too): a thread's
//! processor time inside its lists (asked of macOS at every Reset and Close),
//! so that the clock less it is what it waited inside its recording; the core
//! a thread is on, read at its Close, its execute and present and every 16th
//! batch of slots, counted as fast or slow by the machine's performance
//! levels; and every 5 s the process's time waiting for a core and its share
//! on the fast cores (`proc_pid_rusage`). Under Rosetta the core's number may
//! not be the core's: the line gives the numbers seen, to tell.
//!
//! Reading it: the processor time is what the thread computed; in the rest of
//! the frame it waited, or got no core (8.5 of 10 were busy), which the line
//! cannot tell apart. Waits through events (`SetEventOnCompletion`) and fences
//! read straight from memory are in what is left, not in the GPU waits.

#![cfg_attr(not(windows), allow(dead_code))]

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Whether `VICTORY_METAL_CORE_WAIT=1` is on (read and said once).
pub(crate) fn core_wait() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_METAL_CORE_WAIT");
        if on {
            tracing::info!(
                "VICTORY_METAL_CORE_WAIT=1: the threads' processor time inside their lists, the cores they are on and the process's waits for a core (log only; with the frame threads' lines)"
            );
        }
        on
    })
}

/// Whether the switch is on (read and said once); `VICTORY_METAL_CORE_WAIT=1` turns it on too.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_METAL_FRAME_THREAD") || core_wait();
        if on {
            tracing::info!("VICTORY_METAL_FRAME_THREAD=1: the submitting, presenting and closing threads' time a frame, a line each every 5 s (log only)");
        }
        on
    })
}

/// A part of a thread's time, in nanoseconds since the last line.
#[derive(Clone, Copy)]
pub(crate) enum Part {
    Execute = 0,
    HeapSync = 1,
    Upload = 2,
    Present = 3,
    PresentQueue = 4,
    /// A list from its Reset to its Close, by the clock.
    Recording = 5,
    /// The slots of a draw's tables made while recording (sampled).
    Slots = 6,
    /// The slots put off made at a list's Close.
    CloseSlots = 7,
    /// The thread's processor time inside its lists, Reset to Close
    /// (`VICTORY_METAL_CORE_WAIT=1`).
    RecordingCpu = 8,
}
const PARTS: usize = 9;

/// A batch of slots in this many is timed, on each thread ([`slots_timer`]).
const SLOTS_TIMED_EVERY: u32 = 16;

use crate::frame::half_b;

/// What a thread did how many times since the last line.
#[derive(Clone, Copy)]
enum Call {
    Execute = 0,
    Present = 1,
    Close = 2,
}

/// What a thread spent in the frames of one pair of halves
/// ([`crate::frame::pair`]): its processor time (100 ns units), the frames,
/// its lists by the clock and its processor time inside them (ns).
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
struct Spent {
    processor: u64,
    frames: u64,
    recording: u64,
    recording_cpu: u64,
}

/// With `VICTORY_METAL_AB2`: a thread's times by the pairs of both switches'
/// halves. The frames after a turn go to no pair, so its processor time is
/// read twice every 32 frames: at a turn, and once those are over.
struct Pairs {
    /// Where the thread was last seen: the 32 frames' number and the pair
    /// (`None` just after a turn), with its processor time and the frame then.
    seen: (u64, Option<usize>),
    processor: u64,
    frame: u64,
    spent: [Spent; 4],
}

impl Pairs {
    fn place(frame: u64) -> (u64, Option<usize>) {
        (frame / crate::frame::SECOND_HALF_FRAMES, crate::frame::pair(frame))
    }

    fn at(frame: u64, processor: u64) -> Pairs {
        Pairs { seen: Pairs::place(frame), processor, frame, spent: [Spent::default(); 4] }
    }

    /// The thread's processor time is `processor` in frame `frame`: what it
    /// spent since the last mark goes to the pair it was seen in then.
    fn mark(&mut self, frame: u64, processor: u64) {
        if let Some(at) = self.seen.1 {
            self.spent[at].processor += processor.saturating_sub(self.processor);
            self.spent[at].frames += frame.saturating_sub(self.frame);
        }
        (self.seen, self.processor, self.frame) = (Pairs::place(frame), processor, frame);
    }
}

/// The calling thread's open window.
struct Open {
    epoch: u64,
    since: Instant,
    frame: u64,
    /// Its processor time (100 ns units) and GPU waits (ns) at the start.
    processor: u64,
    waits: u64,
    ns: [u64; PARTS],
    calls: [u64; 3],
    /// Draws and dispatches recorded.
    commands: u64,
    /// The batches of slots met ([`slots_timer`]).
    batches: u32,
    /// The half the thread was last seen in, with its processor time and
    /// the frame then, and the processor time (100 ns units) and frames
    /// counted to each half since the window opened.
    half: bool,
    half_processor: u64,
    half_frame: u64,
    by_half: [(u64, u64); 2],
    /// Its lists' time by the clock ([`Part::Recording`], ns) by the half of
    /// the frame each Close came in: with `VICTORY_METAL_AB=title` (series 6,
    /// an ask) a lift shows as the clock less the processor, the waits
    /// for a core.
    recording_by_half: [u64; 2],
    /// And its processor time inside them ([`Part::RecordingCpu`], ns), so.
    recording_cpu_by_half: [u64; 2],
    /// With `VICTORY_METAL_AB2` only.
    pairs: Option<Pairs>,
    /// The cores it was seen on at its calls (`VICTORY_METAL_CORE_WAIT=1`):
    /// fast, slow, not known.
    cores: [u64; 3],
}

/// Counts the times the lines were said: a thread whose window is of an
/// earlier one closes it.
static EPOCH: AtomicU64 = AtomicU64::new(0);

/// Windows closed and not said yet.
static CLOSED: Mutex<Vec<Window>> = Mutex::new(Vec::new());

/// The GPU waits of a thread so far in ns, by its id
/// (`victory_loader::amd::thread_waits`; that crate is not ours to name).
static WAITS: OnceLock<fn(u32) -> u64> = OnceLock::new();

/// Takes the count of the title's waits for the GPU by thread.
pub(crate) fn waits_from(of: fn(u32) -> u64) {
    let _ = WAITS.set(of);
}

pub(super) fn waits(id: u32) -> u64 {
    WAITS.get().map_or(0, |of| of(id))
}

/// The calling thread's processor time so far in 100 ns units (0 without
/// the bridge).
fn processor_time() -> u64 {
    super::thread_cpu_ns().unwrap_or(0) / 100
}

#[cfg(windows)]
fn thread_id() -> u32 {
    // SAFETY: no arguments, no failure.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn thread_id() -> u32 {
    0
}

impl Open {
    fn new() -> Open {
        Open::at(crate::frame::current(), processor_time())
    }

    /// A window opened in frame `frame` with the thread's processor time `processor`.
    fn at(frame: u64, processor: u64) -> Open {
        Open {
            epoch: EPOCH.load(Relaxed),
            since: Instant::now(),
            frame,
            processor,
            waits: waits(thread_id()),
            ns: [0; PARTS],
            calls: [0; 3],
            commands: 0,
            batches: 0,
            half: half_b(frame),
            half_processor: processor,
            half_frame: frame,
            by_half: [(0, 0); 2],
            recording_by_half: [0; 2],
            recording_cpu_by_half: [0; 2],
            pairs: crate::frame::second_halves().map(|_| Pairs::at(frame, processor)),
            cores: [0; 3],
        }
    }

    /// What the thread spent in the frame now, if it is counted to a pair of halves.
    fn spent_now(&mut self) -> Option<&mut Spent> {
        let pairs = self.pairs.as_mut()?;
        crate::frame::pair(crate::frame::current()).map(|at| &mut pairs.spent[at])
    }

    /// The thread's processor time is `processor` in frame `frame`: what it
    /// spent since the last such mark goes to the half it was seen in then.
    fn mark_half(&mut self, frame: u64, processor: u64) {
        let half = &mut self.by_half[usize::from(self.half)];
        half.0 += processor.saturating_sub(self.half_processor);
        half.1 += frame.saturating_sub(self.half_frame);
        (self.half, self.half_processor, self.half_frame) = (half_b(frame), processor, frame);
    }

    /// At a Close: if the halves turned since the thread was last seen, its
    /// processor time is read (one call of the bridge a thread every 64
    /// frames) and counted to the half that passed.
    fn half_turned(&mut self) {
        let frame = crate::frame::current();
        if half_b(frame) != self.half {
            self.mark_half(frame, processor_time());
        }
        if let Some(pairs) = &mut self.pairs
            && pairs.seen != Pairs::place(frame)
        {
            pairs.mark(frame, processor_time());
        }
    }

    /// This window up to `next`, which begins now.
    fn closed(&mut self, next: &Open) -> Window {
        let pairs = self.pairs.as_mut().map(|pairs| {
            pairs.mark(next.frame, next.processor);
            pairs.spent
        });
        // The time since the last turn of the halves belongs to the half the window ends in.
        let mut by_half = self.by_half;
        let last = &mut by_half[usize::from(self.half)];
        last.0 += next.processor.saturating_sub(self.half_processor);
        last.1 += next.frame.saturating_sub(self.half_frame);
        Window {
            commands: self.commands,
            by_half: by_half.map(|(processor, frames)| (processor as f64 / 1e4, frames)),
            id: thread_id(),
            ms: next.since.duration_since(self.since).as_secs_f64() * 1e3,
            frames: next.frame.saturating_sub(self.frame).max(1),
            processor: next.processor.saturating_sub(self.processor) as f64 / 1e4,
            parts: self.ns.map(|ns| ns as f64 / 1e6),
            recording_by_half: self.recording_by_half.map(|ns| ns as f64 / 1e6),
            recording_cpu_by_half: self.recording_cpu_by_half.map(|ns| ns as f64 / 1e6),
            pairs,
            cores: self.cores,
            calls: self.calls,
            waits: next.waits.saturating_sub(self.waits) as f64 / 1e6,
        }
    }
}

/// `f` on the calling thread's window; `end`: a call of its ends here, so
/// that the window may too.
fn mine(end: bool, f: impl FnOnce(&mut Open)) {
    thread_local! {
        static MINE: RefCell<Option<Open>> = const { RefCell::new(None) };
    }
    MINE.with_borrow_mut(|open| {
        let window = open.get_or_insert_with(Open::new);
        f(window);
        if end && window.epoch != EPOCH.load(Relaxed) {
            window.commands += COMMANDS.with(|c| c.replace(0));
            let next = Open::new();
            let closed = window.closed(&next);
            *window = next;
            CLOSED.lock().unwrap_or_else(|e| e.into_inner()).push(closed);
        }
    });
}

/// Counts `time` to the calling thread's `part`.
pub(crate) fn add(part: Part, time: Duration) {
    if on() {
        mine(false, |w| {
            w.ns[part as usize] += time.as_nanos() as u64;
            if matches!(part, Part::Recording) {
                w.recording_by_half[usize::from(half_b(crate::frame::current()))] += time.as_nanos() as u64;
                if let Some(spent) = w.spent_now() {
                    spent.recording += time.as_nanos() as u64;
                }
            }
        });
    }
}

/// The calling thread is in our `execute` or `present` until this goes.
pub(crate) struct Inside(Option<(Call, Instant)>);

pub(crate) fn executing() -> Inside {
    Inside(on().then(|| (Call::Execute, Instant::now())))
}

pub(crate) fn presenting() -> Inside {
    Inside(on().then(|| (Call::Present, Instant::now())))
}

impl Drop for Inside {
    fn drop(&mut self) {
        let Some((call, started)) = self.0 else { return };
        let part = if matches!(call, Call::Present) { Part::Present } else { Part::Execute };
        add(part, started.elapsed());
        let core = core_now();
        mine(true, |w| {
            w.calls[call as usize] += 1;
            seen_on(w, core);
        });
        if matches!(call, Call::Present) {
            report();
        }
    }
}

/// The calling thread closed a list.
pub(crate) fn closed() {
    if on() {
        let core = core_now();
        mine(true, |w| {
            w.calls[Call::Close as usize] += 1;
            w.half_turned();
            seen_on(w, core);
        });
    }
}

/// The cores of each performance level (fast, slow), once known.
static LEVELS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The times a thread was seen on each core, by its number plus 1 (0: not
/// known; the last: numbers past the rest).
const CORE_SLOTS: usize = 34;
static SEEN_ON: [AtomicU64; CORE_SLOTS] = [const { AtomicU64::new(0) }; CORE_SLOTS];

/// The calling thread's core now, plus 1 (0: not known; none without
/// `VICTORY_METAL_CORE_WAIT=1`).
fn core_now() -> Option<u64> {
    if !core_wait() {
        return None;
    }
    let a = super::core_wait(0)?;
    LEVELS[0].store(a.fast, Relaxed);
    LEVELS[1].store(a.slow, Relaxed);
    SEEN_ON[(a.cpu as usize).min(CORE_SLOTS - 1)].fetch_add(1, Relaxed);
    Some(a.cpu)
}

/// Which of [`Open::cores`] core `cpu` (plus 1) counts to: the slow cores are
/// taken to be the first numbers (`slow` of them) [unverified: the line
/// gives the numbers seen].
fn core_kind(cpu: u64, slow: u64) -> usize {
    match cpu {
        0 => 2,
        _ if slow == 0 => 2,
        n if n - 1 < slow => 1,
        _ => 0,
    }
}

fn seen_on(w: &mut Open, core: Option<u64>) {
    if let Some(cpu) = core {
        w.cores[core_kind(cpu, LEVELS[1].load(Relaxed))] += 1;
    }
}

/// At a list's Reset: the thread's processor time (ns), with
/// `VICTORY_METAL_CORE_WAIT=1` only.
pub(crate) fn recording_processor() -> Option<u64> {
    if core_wait() { super::thread_cpu_ns() } else { None }
}

/// At its Close: its processor time inside the list, from `at_reset` (ns).
pub(crate) fn recorded_processor(at_reset: u64) {
    if let Some(now) = super::thread_cpu_ns() {
        let ns = now.saturating_sub(at_reset);
        mine(false, |w| {
            w.ns[Part::RecordingCpu as usize] += ns;
            w.recording_cpu_by_half[usize::from(half_b(crate::frame::current()))] += ns;
            if let Some(spent) = w.spent_now() {
                spent.recording_cpu += ns;
            }
        });
    }
}

thread_local! {
    /// The draws and dispatches the thread recorded since its window last
    /// took them: a plain count beside the window, as there are thousands a
    /// frame (the review of 18 December).
    static COMMANDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The calling thread recorded a draw or a dispatch.
#[inline]
pub(crate) fn command() {
    if on() {
        COMMANDS.with(|c| c.set(c.get() + 1));
    }
}

/// Before the calling thread makes a batch of slots while recording: the
/// clock's reading for every [`SLOTS_TIMED_EVERY`]th batch of the thread,
/// for [`slots_timed`]; none otherwise, and none without the switch.
#[inline]
pub(crate) fn slots_timer() -> Option<Instant> {
    if !on() {
        return None;
    }
    let mut timed = false;
    mine(false, |w| {
        w.batches = w.batches.wrapping_add(1);
        timed = w.batches.is_multiple_of(SLOTS_TIMED_EVERY);
    });
    if timed && core_wait() {
        let core = core_now();
        mine(false, |w| seen_on(w, core));
    }
    timed.then(Instant::now)
}

/// The batch timed from `started` is made: it stands for
/// [`SLOTS_TIMED_EVERY`] batches.
pub(crate) fn slots_timed(started: Option<Instant>) {
    if let Some(started) = started {
        let ns = started.elapsed().as_nanos() as u64 * u64::from(SLOTS_TIMED_EVERY);
        mine(false, |w| w.ns[Part::Slots as usize] += ns);
    }
}

/// One thread's window, in milliseconds.
struct Window {
    id: u32,
    ms: f64,
    frames: u64,
    processor: f64,
    parts: [f64; PARTS],
    calls: [u64; 3],
    waits: f64,
    commands: u64,
    /// The processor time (ms) and the frames of half A and of half B.
    by_half: [(f64, u64); 2],
    /// Its lists by the clock (ms) in half A and in half B.
    recording_by_half: [f64; 2],
    /// And its processor time inside them.
    recording_cpu_by_half: [f64; 2],
    /// By the pairs of halves, with `VICTORY_METAL_AB2` only.
    pairs: Option<[Spent; 4]>,
    /// The cores it was seen on: fast, slow, not known.
    cores: [u64; 3],
}

impl Window {
    /// What a thread that closes lists spent recording, per frame: its
    /// processor time by half, its lists by the clock, its slots, its commands.
    fn recording(&self) -> String {
        let per = |ms: f64| ms / self.frames as f64;
        let half = |(ms, frames): (f64, u64)| if frames == 0 { "-".to_string() } else { format!("{:.2}", ms / frames as f64) };
        let clock = |h: usize| half((self.recording_by_half[h], self.by_half[h].1));
        format!(
            "(A {}, B {}), recording {:.2} ms by the clock (A {}, B {}), slots while recording ~{:.2} ms, at Close {:.2} ms, {:.0} commands",
            half(self.by_half[0]),
            half(self.by_half[1]),
            per(self.parts[Part::Recording as usize]),
            clock(0),
            clock(1),
            per(self.parts[Part::Slots as usize]),
            per(self.parts[Part::CloseSlots as usize]),
            per(self.commands as f64),
        ) + &self.core_wait()
            + &self.by_pair()
    }

    /// With `VICTORY_METAL_AB2`: per frame of each pair of halves, its
    /// processor time, its lists by the clock and (`VICTORY_METAL_CORE_WAIT=1`)
    /// its processor time inside them; the frames, by which lines are added up.
    fn by_pair(&self) -> String {
        let Some(pairs) = &self.pairs else { return String::new() };
        let parts: Vec<String> = crate::frame::PAIRS
            .iter()
            .zip(pairs)
            .map(|(pair, s)| {
                if s.frames == 0 {
                    return format!("{pair} 0 frames");
                }
                let per = |units: u64, a_ms: f64| units as f64 / a_ms / s.frames as f64;
                format!(
                    "{pair} {} frames: processor {:.2}, recording {:.2}, processor inside {:.2}",
                    s.frames,
                    per(s.processor, 1e4),
                    per(s.recording, 1e6),
                    per(s.recording_cpu, 1e6)
                )
            })
            .collect();
        format!(", by both halves (ms a frame; {})", parts.join("; "))
    }

    /// With `VICTORY_METAL_CORE_WAIT=1`: its processor time inside its lists
    /// and the clock's rest, and the cores it was seen on.
    fn core_wait(&self) -> String {
        let cpu = self.parts[Part::RecordingCpu as usize];
        if cpu == 0.0 && self.cores == [0; 3] {
            return String::new();
        }
        let per = |ms: f64| ms / self.frames as f64;
        let clock = self.parts[Part::Recording as usize];
        let [fast, slow, unknown] = self.cores;
        // (By half too, for `VICTORY_METAL_AB=title` and `=record`: a lift shows in the rest.)
        let rest = |h: usize| match self.by_half[h].1 {
            0 => "-".to_string(),
            frames => format!("{:.2}", (self.recording_by_half[h] - self.recording_cpu_by_half[h]).max(0.0) / frames as f64),
        };
        format!(
            ", processor inside the lists {:.2} ms (the clock's rest {:.2} ms: waits inside the recording), seen on fast cores {fast}, slow {slow}, not known {unknown}, \
             the clock's rest by half (A {}, B {})",
            per(cpu),
            per((clock - cpu).max(0.0)),
            rest(0),
            rest(1),
        )
    }
}

/// The process's times at the last line (the kernel's units) and getrusage's
/// (ns), and the frame then.
static PROCESS_LAST: Mutex<Option<(super::bridge::CoreWaitArgs, u64)>> = Mutex::new(None);

/// With `VICTORY_METAL_CORE_WAIT=1`: the process's line, for the time since
/// the last one.
fn process_line() -> Option<String> {
    if !core_wait() {
        return None;
    }
    let now = super::core_wait(1)?;
    let frame = crate::frame::current();
    let last = PROCESS_LAST.lock().unwrap_or_else(|e| e.into_inner()).replace((now, frame));
    let seen: Vec<String> = SEEN_ON
        .iter()
        .enumerate()
        .filter_map(|(i, n)| {
            let n = n.swap(0, Relaxed);
            (n > 0).then(|| match i {
                0 => format!("not known {n}"),
                _ if i == CORE_SLOTS - 1 => format!("past {} {n}", CORE_SLOTS - 2),
                _ => format!("{} {n}", i - 1),
            })
        })
        .collect();
    let (before, before_frame) = last?;
    let frames = frame.saturating_sub(before_frame).max(1);
    tracing::info!("{}", super::memory::wraps_wait_line(frames));
    tracing::info!("{}", super::memory::wraps_reads_line(frames));
    Some(process_text(&before, &now, frames, &seen.join(", ")))
}

/// The process's line from two readings `frames` frames apart.
fn process_text(a: &super::bridge::CoreWaitArgs, b: &super::bridge::CoreWaitArgs, frames: u64, seen: &str) -> String {
    let d = |x: u64, y: u64| y.saturating_sub(x) as f64;
    if a.ok == 0 || b.ok == 0 {
        return format!("core wait: proc_pid_rusage refused; cores of the threads seen at their calls by number: {seen}");
    }
    let (ticks, ns) = (d(a.user + a.system, b.user + b.system), d(a.ru_user_ns + a.ru_system_ns, b.ru_user_ns + b.ru_system_ns));
    // The kernel's units in ns, by getrusage's time over the same span.
    let scale = if ticks > 0.0 { ns / ticks } else { 0.0 };
    let per = |x: f64| x * scale / 1e6 / frames as f64;
    let fast = d(a.user_p + a.system_p, b.user_p + b.system_p);
    // The runnable time holds the running time too (measured 19 December on
    // the owner's machine, the test below: 2401.6 ms runnable for 2400.8 ms
    // run, idle): the wait for a core is what is left.
    let waited = (d(a.runnable, b.runnable) - ticks).max(0.0);
    format!(
        "core wait ({frames} frames; per frame): the process waited for a core {:.2} ms, ran {:.2} ms, of it on the fast cores {:.0} %; \
         the kernel's unit {:.2} ns by getrusage (timebase {} Hz); cores fast {}, slow {}; the threads' cores at their calls by number: {seen}",
        per(waited),
        per(ticks),
        if ticks > 0.0 { fast * 100.0 / ticks } else { 0.0 },
        scale,
        b.tb,
        b.fast,
        b.slow,
    )
}

/// The lines every 5 s, from the presenting thread: the windows closed since
/// the last ones; then every thread's next call closes another.
fn report() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.get_or_insert_with(Instant::now).elapsed() < Duration::from_secs(5) {
            return;
        }
        *last = Some(Instant::now());
    }
    let windows = std::mem::take(&mut *CLOSED.lock().unwrap_or_else(|e| e.into_inner()));
    EPOCH.fetch_add(1, Relaxed);
    for line in lines(windows) {
        tracing::info!("{line}");
    }
    if let Some(line) = process_line() {
        tracing::info!("{line}");
    }
}

fn lines(mut windows: Vec<Window>) -> Vec<String> {
    let a_frame = |w: &Window, ms: f64| ms / w.frames as f64;
    windows.sort_by(|a, b| a_frame(b, b.processor).total_cmp(&a_frame(a, a.processor)));
    let mut out: Vec<String> = windows
        .iter()
        .filter(|w| w.calls[0] + w.calls[1] > 0)
        .map(|w| {
            let per = |ms: f64| a_frame(w, ms);
            let role = match (w.calls[0] > 0, w.calls[1] > 0) {
                (true, true) => "submits and presents",
                (true, false) => "submits",
                _ => "presents",
            };
            let closes = if w.calls[2] > 0 { format!(" and closes {:.1} lists", per(w.calls[2] as f64)) } else { String::new() };
            // Its recording, where it closes lists: after the line as it was.
            let recording = if w.calls[2] > 0 { format!("; its lists: processor by half {}", w.recording()) } else { String::new() };
            let [execute, sync, upload, present, queue, ..] = w.parts;
            format!(
                "frame thread {} {role}{closes} ({:.1} s, {} frames of {:.1} ms; per frame): processor {:.2} ms; \
                 in execute {:.2} ms ({:.1} times: heap_sync {:.2}, upload_viewed {:.2}, the rest {:.2}); \
                 in present {:.2} ms (behind the one before {:.2}); GPU waits {:.2} ms; the title's own and other waits {:.2} ms{recording}",
                w.id,
                w.ms / 1e3,
                w.frames,
                per(w.ms),
                per(w.processor),
                per(execute),
                per(w.calls[0] as f64),
                per(sync),
                per(upload),
                per((execute - sync - upload).max(0.0)),
                per(present),
                per(queue),
                per(w.waits),
                per((w.ms - execute - present - w.waits).max(0.0)),
            )
        })
        .collect();
    let closers: Vec<String> = windows
        .iter()
        .filter(|w| w.calls[0] + w.calls[1] == 0)
        .map(|w| {
            let per = |ms: f64| a_frame(w, ms);
            format!("{} processor {:.2} ms {}, {:.1} lists, GPU waits {:.2} ms", w.id, per(w.processor), w.recording(), per(w.calls[2] as f64), per(w.waits))
        })
        .collect();
    if !closers.is_empty() {
        out.push(format!("frame threads closing lists alone (per frame): {}", closers.join(" | ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the lines stand on: a thread's own processor time grows while it
    /// computes and not while it sleeps, whatever other threads do meanwhile
    /// (Wine's `GetThreadTimes` counted theirs too: 1500 ms for these 200).
    #[cfg(windows)]
    #[test]
    fn processor_time_grows_with_work_and_not_with_sleep() {
        if super::super::metal().is_none() {
            println!("SKIPPED processor_time_grows_with_work_and_not_with_sleep: no Metal bridge");
            return;
        }
        let ms = |from: u64| (processor_time() - from) as f64 / 1e4;
        let done = std::sync::atomic::AtomicBool::new(false);
        let done = &done;
        std::thread::scope(|s| {
            // Three threads that compute beside it.
            for _ in 0..3 {
                s.spawn(move || {
                    while !done.load(Relaxed) {
                        std::hint::spin_loop();
                    }
                });
            }
            let (start, started) = (processor_time(), Instant::now());
            while started.elapsed() < Duration::from_millis(200) {
                std::hint::spin_loop();
            }
            let worked = ms(start);
            let start = processor_time();
            std::thread::sleep(Duration::from_millis(200));
            let slept = ms(start);
            done.store(true, Relaxed);
            println!("200 ms of work: {worked:.1} ms; 200 ms of sleep: {slept:.1} ms");
            // (Other tests run beside it too: it may have had no core for a while.)
            assert!(worked > 20.0 && worked < 230.0, "{worked}");
            assert!(slept < 20.0, "{slept}");
        });
    }

    /// A thread's priority as macOS has it follows the Windows priority it
    /// sets for itself, as Wine's server turns one into the other (`31 +
    /// (p - 1) * 63 / 14 - 31` with `p` 8 plus the thread's own, by its
    /// source): normal 31, below normal 27. What it makes of the -15 the title
    /// gives six of its threads is printed.
    #[cfg(windows)]
    #[test]
    fn a_threads_priority_on_macos_follows_the_one_it_sets() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
        if super::super::metal().is_none() {
            println!("SKIPPED a_threads_priority_on_macos_follows_the_one_it_sets: no Metal bridge");
            return;
        }
        // On a thread of its own: the priority is left as it was set.
        let read = std::thread::spawn(|| {
            [0, -1, -2, -15, 1, 2, 15].map(|windows| {
                // SAFETY: the calling thread's own priority.
                let set = unsafe { SetThreadPriority(GetCurrentThread(), windows) };
                assert_ne!(set, 0, "priority {windows} was not set");
                // (The scheduler's own word on it may come a moment later.)
                std::thread::sleep(Duration::from_millis(20));
                (windows, super::super::thread_mac_priority().expect("the bridge's answer"))
            })
        })
        .join()
        .expect("the thread");
        for (windows, [base, current]) in read {
            println!("Windows priority {windows}: macOS base {base}, current {current}");
        }
        let base = |windows: i32| read.iter().find(|r| r.0 == windows).expect("read").1[0];
        assert_eq!((base(0), base(-1)), (31, 27), "normal and below normal as the server's formula has them");
        assert!(base(-15) < base(-2) && base(-2) < base(-1) && base(1) > base(0) && base(15) > base(2), "in order");
    }

    /// The bridge's `core_wait` on this machine: the cores of both levels,
    /// the core a busy thread is seen on (printed: under Rosetta its number
    /// may not be the core's), and the kernel's unit by getrusage over a
    /// second of work.
    #[cfg(windows)]
    #[test]
    fn the_bridge_says_the_cores_and_the_process_times() {
        if super::super::metal().is_none() {
            println!("SKIPPED the_bridge_says_the_cores_and_the_process_times: no Metal bridge");
            return;
        }
        let a = super::super::core_wait(1).expect("the bridge's answer");
        assert_eq!(a.ok, 1, "proc_pid_rusage");
        assert!(a.fast + a.slow > 0, "the performance levels: {a:?}");
        let started = Instant::now();
        let mut seen = std::collections::BTreeMap::<u64, u32>::new();
        let mut x = 1u64;
        while started.elapsed() < Duration::from_secs(1) {
            for _ in 0..10_000 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            }
            *seen.entry(super::super::core_wait(0).expect("the bridge").cpu).or_default() += 1;
        }
        let b = super::super::core_wait(1).expect("the bridge's answer");
        let line = process_text(&a, &b, 1, &format!("{seen:?}"));
        println!("{line} ({x})");
        let ticks = (b.user + b.system - a.user - a.system) as f64;
        let ns = (b.ru_user_ns + b.ru_system_ns - a.ru_user_ns - a.ru_system_ns) as f64;
        println!("cores fast {} slow {}, timebase {} Hz, ticks {ticks}, getrusage ns {ns}, unit {:.2} ns", a.fast, a.slow, b.tb, ns / ticks);
        assert!(ticks > 0.0 && ns > 0.5e9, "a second of work counted: {ticks} ticks, {ns} ns");
    }

    /// A thread's window closes at its first call after the lines, with what
    /// it did since the last.
    #[cfg(windows)]
    #[test]
    fn a_window_closes_at_the_threads_next_call() {
        std::thread::spawn(|| {
            let id = thread_id();
            let closed = || -> Vec<([u64; 3], f64)> {
                CLOSED.lock().unwrap().iter().filter(|w| w.id == id).map(|w| (w.calls, w.parts[Part::HeapSync as usize])).collect()
            };
            mine(true, |w| w.calls[0] += 1);
            mine(false, |w| w.ns[Part::HeapSync as usize] += 3_000_000);
            mine(true, |w| w.calls[0] += 1);
            assert!(closed().is_empty());
            EPOCH.fetch_add(1, Relaxed);
            mine(false, |w| w.ns[Part::HeapSync as usize] += 1_000_000);
            assert!(closed().is_empty(), "in the middle of a call");
            mine(true, |w| w.calls[0] += 1);
            assert_eq!(closed(), [([3, 0, 0], 4.0)]);
            mine(true, |w| w.calls[2] += 1);
            assert_eq!(closed().len(), 1);
        })
        .join()
        .unwrap();
    }

    /// A thread's processor time goes to the half it was spent in: marked
    /// when the halves turn, and the rest when the window closes.
    #[test]
    fn processor_time_is_counted_to_the_half_it_was_spent_in() {
        // Opened in frame 100 (half B: frames 64 to 127) at 1.0000 s of processor time, in 100 ns units.
        let mut w = Open::at(100, 10_000_000);
        assert!(w.half);
        // Seen again in frame 130, of half A, at 1.0300 s: 30 ms and 30 frames of half B.
        w.mark_half(130, 10_300_000);
        assert_eq!((w.half, w.by_half), (false, [(0, 0), (300_000, 30)]));
        // And in frame 200, of half B again, at 1.0900 s: 60 ms and 70 frames of half A.
        w.mark_half(200, 10_900_000);
        assert_eq!(w.by_half, [(600_000, 70), (300_000, 30)]);
        // The window closes in frame 210 at 1.1000 s: 10 ms and 10 frames more of half B.
        let closed = w.closed(&Open::at(210, 11_000_000));
        assert_eq!(closed.by_half, [(60.0, 70), (40.0, 40)]);
        assert_eq!((closed.frames, closed.processor), (110, 100.0));
    }

    /// With both switches' halves a thread's time goes to the pair of them it
    /// was spent in, and that of the frames after a turn to none.
    #[test]
    fn processor_time_is_counted_to_the_pair_of_halves_it_was_spent_in() {
        // Frame 40 is of the pair AB (32 to 63); 100 ns units.
        let mut p = Pairs::at(40, 1_000_000);
        // The first Close after the turn, in frame 64: 24 frames, 20 ms.
        p.mark(64, 1_200_000);
        // Frames 64 to 66 count to none; from 67 on to BA.
        assert_eq!(p.seen, (2, None));
        p.mark(67, 1_290_000);
        assert_eq!(p.seen, (2, Some(2)));
        p.mark(96, 1_580_000);
        let spent = |processor, frames| Spent { processor, frames, ..Spent::default() };
        assert_eq!(p.spent, [spent(0, 0), spent(200_000, 24), spent(290_000, 29), spent(0, 0)]);
        let mut pairs = p.spent;
        (pairs[2].recording, pairs[2].recording_cpu) = (58_000_000, 14_500_000);
        let w = Window {
            id: 7,
            ms: 5000.0,
            frames: 100,
            processor: 58.0,
            parts: [0.0; PARTS],
            calls: [0, 0, 100],
            waits: 0.0,
            commands: 0,
            by_half: [(0.0, 0); 2],
            recording_by_half: [0.0; 2],
            recording_cpu_by_half: [0.0; 2],
            pairs: Some(pairs),
            cores: [0; 3],
        };
        assert!(
            w.recording().ends_with(
                " commands, by both halves (ms a frame; AA 0 frames; AB 24 frames: processor 0.83, recording 0.00, processor inside 0.00; \
                 BA 29 frames: processor 1.00, recording 2.00, processor inside 0.50; BB 0 frames)"
            ),
            "{}",
            w.recording()
        );
    }

    /// Every 16th batch of slots of a thread is timed, and counts for sixteen.
    #[cfg(windows)]
    #[test]
    fn a_batch_of_slots_in_sixteen_is_timed_for_sixteen() {
        if !on() {
            println!("SKIPPED a_batch_of_slots_in_sixteen_is_timed_for_sixteen: VICTORY_METAL_FRAME_THREAD=1 is not set");
            return;
        }
        std::thread::spawn(|| {
            let timed: Vec<bool> = (0..32).map(|_| slots_timer().is_some()).collect();
            assert_eq!(timed.iter().filter(|&&t| t).count(), 2);
            assert!(timed[15] && timed[31]);
            slots_timed(Some(Instant::now() - Duration::from_micros(50)));
            slots_timed(None);
            let mut ns = 0;
            mine(false, |w| ns = w.ns[Part::Slots as usize]);
            // 50 us or more (more under the load of other tests) counted sixteen times.
            assert!(ns >= 800_000 && ns.is_multiple_of(16), "{ns}");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn each_thread_has_its_line_by_what_it_does() {
        // Of the 100 frames 60 were of half A; thread 3 was not seen in half B.
        let w = |id, processor: f64, calls, parts, commands, b: (f64, u64)| Window {
            id,
            ms: 5000.0,
            frames: 100,
            processor,
            parts,
            calls,
            waits: 500.0,
            commands,
            by_half: [(processor - b.0, 100 - b.1), b],
            // The lists' clock: 2/3 of it in half A.
            recording_by_half: [parts[Part::Recording as usize] * 2.0 / 3.0, parts[Part::Recording as usize] / 3.0],
            recording_cpu_by_half: [0.0; 2],
            pairs: None,
            cores: [0; 3],
        };
        let out = lines(vec![
            w(3, 900.0, [0, 0, 400], [0.0; PARTS], 0, (0.0, 0)),
            w(1, 2500.0, [300, 100, 100], [800.0, 300.0, 100.0, 200.0, 50.0, 1200.0, 150.0, 20.0, 0.0], 30_000, (900.0, 40)),
            w(4, 1200.0, [0, 0, 200], [0.0, 0.0, 0.0, 0.0, 0.0, 3100.0, 390.0, 70.0, 0.0], 183_000, (400.0, 40)),
        ]);
        assert_eq!(out, [
            "frame thread 1 submits and presents and closes 1.0 lists (5.0 s, 100 frames of 50.0 ms; per frame): processor 25.00 ms; \
             in execute 8.00 ms (3.0 times: heap_sync 3.00, upload_viewed 1.00, the rest 4.00); in present 2.00 ms (behind the one before 0.50); \
             GPU waits 5.00 ms; the title's own and other waits 35.00 ms; its lists: processor by half (A 26.67, B 22.50), \
             recording 12.00 ms by the clock (A 13.33, B 10.00), slots while recording ~1.50 ms, at Close 0.20 ms, 300 commands",
            "frame threads closing lists alone (per frame): 4 processor 12.00 ms (A 13.33, B 10.00), recording 31.00 ms by the clock (A 34.44, B 25.83), \
             slots while recording ~3.90 ms, at Close 0.70 ms, 1830 commands, 2.0 lists, GPU waits 5.00 ms | \
             3 processor 9.00 ms (A 9.00, B -), recording 0.00 ms by the clock (A 0.00, B -), slots while recording ~0.00 ms, at Close 0.00 ms, \
             0 commands, 4.0 lists, GPU waits 5.00 ms",
        ]);
    }

    /// With `VICTORY_METAL_CORE_WAIT=1` a closing thread's line gains its
    /// processor time inside its lists and its cores; the slow cores are the
    /// first numbers.
    #[test]
    fn the_core_wait_parts_are_said_with_the_switch() {
        assert_eq!([core_kind(0, 4), core_kind(1, 4), core_kind(4, 4), core_kind(5, 4), core_kind(3, 0)], [2, 1, 1, 0, 2]);
        let mut parts = [0.0; PARTS];
        parts[Part::Recording as usize] = 3000.0;
        parts[Part::RecordingCpu as usize] = 1800.0;
        let w = Window {
            id: 7,
            ms: 5000.0,
            frames: 100,
            processor: 2000.0,
            parts,
            calls: [0, 0, 100],
            waits: 0.0,
            commands: 0,
            by_half: [(1200.0, 60), (800.0, 40)],
            recording_by_half: [2000.0, 1000.0],
            recording_cpu_by_half: [1100.0, 700.0],
            pairs: None,
            cores: [90, 10, 0],
        };
        assert!(
            w.recording().ends_with(
                ", processor inside the lists 18.00 ms (the clock's rest 12.00 ms: waits inside the recording), seen on fast cores 90, slow 10, not known 0, \
                 the clock's rest by half (A 15.00, B 7.50)"
            ),
            "{}",
            w.recording()
        );
    }

    /// The process's line scales the kernel's units by getrusage's ns.
    #[test]
    fn the_process_line_scales_the_kernels_units() {
        use super::super::bridge::CoreWaitArgs;
        let a = CoreWaitArgs { ok: 1, fast: 6, slow: 4, tb: 24_000_000, ..CoreWaitArgs::default() };
        // 1.2e6 ticks of 41.67 ns: 50 ms ran, 75 % fast; runnable 1.8e6, of it 0.6e6 waited.
        let b = CoreWaitArgs {
            runnable: 1_800_000,
            user: 1_000_000,
            system: 200_000,
            user_p: 800_000,
            system_p: 100_000,
            ru_user_ns: 41_666_667,
            ru_system_ns: 8_333_333,
            ..a
        };
        let line = process_text(&a, &b, 10, "4 3");
        assert!(line.starts_with("core wait (10 frames; per frame): the process waited for a core 2.50 ms, ran 5.00 ms, of it on the fast cores 75 %"), "{line}");
        assert!(line.contains("unit 41.67 ns") && line.ends_with("by number: 4 3"), "{line}");
        assert!(process_text(&CoreWaitArgs::default(), &b, 10, "").contains("refused"));
    }
}
