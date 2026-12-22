//! mac (`VICTORY_XMEM_STATS=1`, off by default; log only): where the time of
//! the title's page mappings goes.
//!
//! A pause of the world of 22 December stood in the title's mapping of
//! physical pages: in the scatter call (`XMemMapPhysicalPagesScatter`) and
//! in the copy of page mappings the GPU side asks for (`map_alias`). At the
//! pause watch's looks the thread that held the title's read lock stood
//! twice in the wait for the lock of the heap slots taken alone, and once at
//! work in the memory watch. Looks 100 ms apart give no shares; this does.
//!
//! A call of either kind is timed whole on its thread ([`call`]), and inside
//! it the time of each part ([`start`], [`stop`]): the wait for the page
//! table's lock, the wait for the slots' lock taken alone (`BUILDING`), the
//! wait for the lock of the map of wraps, the memory watch at a view that
//! goes and at one that comes, the system's remap, and the switch's own
//! check (`VICTORY_XMEM_BATCH=check`); the rest is what is left. A part
//! inside a part counts for the inner one alone.
//!
//! Two lines: every 5 s with a call, all threads together; and, when a
//! pause of the title's with a system pause of kind 2 is over, what fell in
//! it, by thread (the pause watch says which thread held the read lock).
//! The timers cost: two readings of the clock a part; what that comes to is
//! measured once and said in the line as its own figure.

use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// The kinds of call: the scatter mapping; and, of the GPU side's copy of
/// page mappings, each range by its kind (a stretch of pages; one page
/// shown at many addresses, which goes one address at a time; an unmap) and
/// the settling of the queue's work before the ranges.
pub const SCATTER: usize = 0;
pub const COPY_STRETCH: usize = 1;
pub const COPY_ONE_PAGE: usize = 2;
pub const COPY_UNMAP: usize = 3;
pub const COPY_SETTLE: usize = 4;
const KINDS: usize = 5;
const KIND_NAMES: [&str; KINDS] =
    ["scatter", "copy, a stretch", "copy, one page at many addresses", "copy, unmap", "copy, the settle before"];

/// Who says which pause of the title's with a system pause of kind 2 is on
/// (0: none): the pause watch is another crate's; the console runtime, which
/// sees both, sets this at the start.
static PAUSE: OnceLock<fn() -> u32> = OnceLock::new();

pub fn pause_from(source: fn() -> u32) {
    let _ = PAUSE.set(source);
}

/// The parts of a call's time.
#[derive(Clone, Copy)]
pub enum Part {
    PageTable,
    Building,
    Wraps,
    WatchGoes,
    WatchComes,
    System,
    Check,
}
const PARTS: usize = 7;
const NAMES: [&str; PARTS] =
    ["page table lock", "slots' lock alone", "wraps' lock", "watch (a view goes)", "watch (a view comes)", "system remap", "check"];

/// Whether the switch is on (read once).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_XMEM_STATS").is_some_and(|v| v == "1"))
}

thread_local! {
    /// A call is being timed on this thread.
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// Its parts' time so far (ns), the parts begun, and the time of the
    /// parts ended inside the one that is open.
    static SPENT: Cell<[u64; PARTS]> = const { Cell::new([0; PARTS]) };
    static SPANS: Cell<u32> = const { Cell::new(0) };
    static INNER: Cell<u64> = const { Cell::new(0) };
}

/// A part begun: when, and the inner time of the part around it.
pub struct Span(Instant, u64);

/// A part of the call on this thread begins; `None` where no call is timed.
pub fn start() -> Option<Span> {
    if !ACTIVE.with(Cell::get) {
        return None;
    }
    SPANS.with(|n| n.set(n.get() + 1));
    Some(Span(Instant::now(), INNER.with(|inner| inner.replace(0))))
}

/// The part ends: its time, less that of the parts inside it.
pub fn stop(span: Option<Span>, part: Part) {
    let Some(Span(began, outer)) = span else { return };
    let whole = began.elapsed().as_nanos() as u64;
    let own = whole.saturating_sub(INNER.with(Cell::get));
    SPENT.with(|spent| {
        let mut parts = spent.get();
        parts[part as usize] += own;
        spent.set(parts);
    });
    INNER.with(|inner| inner.set(outer + whole));
}

/// A part that ends where this is dropped (every way out of a function).
pub struct Scoped(Option<Span>, Part);

pub fn scoped(part: Part) -> Scoped {
    Scoped(start(), part)
}

impl Drop for Scoped {
    fn drop(&mut self) {
        stop(self.0.take(), self.1);
    }
}

/// One kind's sums.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Sum {
    calls: u64,
    /// Calls that went by runs (`VICTORY_XMEM_BATCH`); the others went one page at a time.
    by_runs: u64,
    pages: u64,
    runs: u64,
    total: u64,
    parts: [u64; PARTS],
    spans: u64,
}

impl Sum {
    fn add(&mut self, by_runs: bool, pages: usize, runs: usize, total: u64, parts: [u64; PARTS], spans: u32) {
        self.calls += 1;
        self.by_runs += u64::from(by_runs);
        self.pages += pages as u64;
        self.runs += runs as u64;
        self.total += total;
        for (sum, part) in self.parts.iter_mut().zip(parts) {
            *sum += part;
        }
        self.spans += u64::from(spans);
    }

    /// The words of one kind; `span_ns`: what a part's two readings of the clock cost.
    fn words(&self, kind: usize, span_ns: u64) -> String {
        let ms = |ns: u64| ns as f64 / 1e6;
        let mut text = format!(
            "{}: {} calls ({} by runs, {} one page at a time), {} pages, {} runs; {:.2} ms:",
            KIND_NAMES[kind],
            self.calls,
            self.by_runs,
            self.calls - self.by_runs,
            self.pages,
            self.runs,
            ms(self.total)
        );
        for (name, part) in NAMES.iter().zip(self.parts) {
            let _ = write!(text, " {name} {:.2},", ms(part));
        }
        let _ = write!(
            text,
            " the rest {:.2} (the timers themselves about {:.2})",
            ms(self.total.saturating_sub(self.parts.iter().sum())),
            ms(self.spans * span_ns)
        );
        text
    }
}

#[derive(Default)]
struct All {
    since: Option<Instant>,
    window: [Sum; KINDS],
    /// The pause of kind 2 being counted (0: none), and its sums by thread.
    pause: u32,
    in_pause: HashMap<u32, [Sum; KINDS]>,
}

static ALL: Mutex<Option<All>> = Mutex::new(None);

/// What a part's two readings of the clock cost here (ns), measured once.
fn span_ns() -> u64 {
    static NS: OnceLock<u64> = OnceLock::new();
    *NS.get_or_init(|| {
        let began = Instant::now();
        for _ in 0..2_000 {
            std::hint::black_box(Instant::now());
        }
        (began.elapsed().as_nanos() as u64 / 1_000).max(1)
    })
}

/// The kinds that had a call, each in its words.
fn words_of(sums: &[Sum; KINDS], span_ns: u64) -> String {
    let said: Vec<String> = sums.iter().enumerate().filter(|(_, sum)| sum.calls != 0).map(|(kind, sum)| sum.words(kind, span_ns)).collect();
    said.join("; ")
}

/// A call being timed.
pub struct Call {
    kind: usize,
    began: Instant,
}

/// A call of `kind` begins on this thread; `None` unless the switch is on
/// (or a call is timed on this thread already: the outer one counts).
pub fn call(kind: usize) -> Option<Call> {
    if !on() || ACTIVE.with(|active| active.replace(true)) {
        return None;
    }
    SPENT.with(|spent| spent.set([0; PARTS]));
    SPANS.with(|n| n.set(0));
    INNER.with(|inner| inner.set(0));
    Some(Call { kind, began: Instant::now() })
}

impl Call {
    /// The call is over: `pages` in it, in `runs`, gone by runs or one page
    /// at a time.
    pub fn end(self, pages: usize, runs: usize, by_runs: bool) {
        let total = self.began.elapsed().as_nanos() as u64;
        let pause = PAUSE.get().map_or(0, |source| source());
        #[cfg(windows)]
        // SAFETY: no arguments.
        let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        #[cfg(not(windows))]
        let thread = 0;
        ACTIVE.with(|active| active.set(false));
        let (parts, spans) = (SPENT.with(Cell::get), SPANS.with(Cell::get));
        let span_ns = span_ns();
        let mut lines = Vec::new();
        {
            let mut all = ALL.lock().unwrap_or_else(|e| e.into_inner());
            let all = all.get_or_insert_default();
            // A pause that is over (another one, or none, now): said.
            if all.pause != pause {
                if all.pause != 0 {
                    let mut threads: Vec<(u32, [Sum; KINDS])> = all.in_pause.drain().collect();
                    threads.sort_by_key(|(thread, _)| *thread);
                    for (thread, sums) in threads {
                        lines.push(format!(
                            "xmem time in the title's pause of kind 2 (the pause watch's pause {} if it says one): thread {thread}: {}",
                            all.pause,
                            words_of(&sums, span_ns)
                        ));
                    }
                }
                all.pause = pause;
            }
            if pause != 0 {
                all.in_pause.entry(thread).or_default()[self.kind].add(by_runs, pages, runs, total, parts, spans);
            }
            all.window[self.kind].add(by_runs, pages, runs, total, parts, spans);
            let since = *all.since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(5) {
                let window = std::mem::take(&mut all.window);
                all.since = Some(Instant::now());
                lines.push(format!("xmem time (5 s, all threads): {}", words_of(&window, span_ns)));
            }
        }
        // (Said outside the lock.)
        for line in lines {
            tracing::info!("{line}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A part inside a part counts for the inner one alone; outside a call
    /// nothing is timed.
    #[test]
    fn a_part_inside_a_part_counts_once() {
        assert!(start().is_none());
        ACTIVE.with(|active| active.set(true));
        SPENT.with(|spent| spent.set([0; PARTS]));
        INNER.with(|inner| inner.set(0));
        let outer = start();
        std::thread::sleep(Duration::from_millis(4));
        let inner = start();
        std::thread::sleep(Duration::from_millis(8));
        stop(inner, Part::Building);
        stop(outer, Part::WatchGoes);
        ACTIVE.with(|active| active.set(false));
        let parts = SPENT.with(Cell::get);
        let (building, watch) = (parts[Part::Building as usize], parts[Part::WatchGoes as usize]);
        assert!(building >= 8_000_000, "{building}");
        assert!((4_000_000..building).contains(&watch), "the outer part holds the inner one's time: {watch} against {building}");
    }

    #[test]
    fn the_words_give_each_part_and_the_rest() {
        let mut sum = Sum::default();
        sum.add(true, 577, 12, 900_000_000, [1_000_000, 600_000_000, 2_000_000, 250_000_000, 0, 30_000_000, 5_000_000], 4_000);
        sum.add(false, 1, 1, 100_000, [0; PARTS], 3);
        assert_eq!(
            sum.words(SCATTER, 80),
            "scatter: 2 calls (1 by runs, 1 one page at a time), 578 pages, 13 runs; 900.10 ms: page table lock 1.00, slots' lock alone 600.00, wraps' lock 2.00, watch (a view goes) 250.00, watch (a view comes) 0.00, system remap 30.00, check 5.00, the rest 12.10 (the timers themselves about 0.32)"
        );
    }
}
