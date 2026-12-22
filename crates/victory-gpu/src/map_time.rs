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
/// A whole copy of page mappings gone by portions (`VICTORY_XMEM_BATCH`):
/// its ranges are not told apart then; its runs are the portions.
pub const COPY_PORTIONS: usize = 5;
const KINDS: usize = 6;
const KIND_NAMES: [&str; KINDS] = [
    "scatter",
    "copy, a stretch",
    "copy, one page at many addresses",
    "copy, unmap",
    "copy, the settle before",
    "copy, by portions",
];

/// A pause of the title's with a system pause of kind 2: its number, when it
/// began and when it ended (`None`: it is on).
pub type Pause = (u32, Instant, Option<Instant>);

/// Who says which such pause is on, or was last: the pause watch is another
/// crate's; the console runtime, which sees both, sets this at the start.
static PAUSE: OnceLock<fn() -> Option<Pause>> = OnceLock::new();

pub fn pause_from(source: fn() -> Option<Pause>) {
    let _ = PAUSE.set(source);
}

/// The part of a call from `began` to `ended` that fell in `pause`: the
/// pause's number and the share of the call's time (0: none of it).
fn share_in(pause: Option<Pause>, began: Instant, ended: Instant) -> (u32, f64) {
    let Some((number, from, to)) = pause else { return (0, 0.) };
    let (from, to) = (began.max(from), to.map_or(ended, |to| to.min(ended)));
    let whole = ended.saturating_duration_since(began).as_nanos().max(1) as f64;
    let inside = to.saturating_duration_since(from).as_nanos() as f64;
    if inside <= 0. { (0, 0.) } else { (number, (inside / whole).min(1.)) }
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
    /// A view entered in the graphics side's page tables (`pages::added`,
    /// with the lazy sections' tree: under the slots' lock taken alone).
    Pages,
    /// Addresses released and mapped by the system where the view is not in
    /// a direct reservation (the placeholder cut, the section's view).
    Address,
}
const PARTS: usize = 9;
const NAMES: [&str; PARTS] = [
    "page table lock",
    "slots' lock alone",
    "wraps' lock",
    "watch (a view goes)",
    "watch (a view comes)",
    "system remap",
    "check",
    "graphics page tables",
    "addresses (placeholders, views)",
];

/// The lengths of a page's list of the addresses it is shown at, as met at
/// a view that comes (0) and at one that goes (1): by powers of two, the
/// sum, the most.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
struct Lists {
    bins: [[u32; 16]; 2],
    sum: [u64; 2],
    most: [u32; 2],
    count: [u32; 2],
}

impl Lists {
    fn note(&mut self, len: usize, goes: bool) {
        let (i, len) = (usize::from(goes), len.min(u32::MAX as usize) as u32);
        self.bins[i][(len.max(1).ilog2() as usize).min(15)] += 1;
        self.sum[i] += u64::from(len);
        self.most[i] = self.most[i].max(len);
        self.count[i] += 1;
    }

    fn add(&mut self, other: &Lists) {
        for i in 0..2 {
            for (bin, more) in self.bins[i].iter_mut().zip(other.bins[i]) {
                *bin += more;
            }
            self.sum[i] += other.sum[i];
            self.most[i] = self.most[i].max(other.most[i]);
            self.count[i] += other.count[i];
        }
    }

    /// "mean, 95% under, most" of one side; empty where none was met.
    fn words(&self) -> String {
        let side = |i: usize, name: &str| {
            if self.count[i] == 0 {
                return String::new();
            }
            let rank = (u64::from(self.count[i]) * 95).div_ceil(100);
            let mut seen = 0u64;
            let bin = self.bins[i].iter().position(|n| {
                seen += u64::from(*n);
                seen >= rank
            });
            format!(
                " a page's addresses where a view {name}: {:.1} on average, 95% under {}, the most {};",
                self.sum[i] as f64 / f64::from(self.count[i]),
                1u32 << (bin.unwrap_or(15) + 1),
                self.most[i]
            )
        };
        side(0, "comes") + &side(1, "goes")
    }
}

/// A view longer than what goes was taken out whole, and what is left of it
/// put back (two more views to enter); counted where a call is timed.
pub fn cut_view() {
    if ACTIVE.with(Cell::get) {
        CUTS.with(|n| n.set(n.get() + 1));
    }
}

/// The list of the addresses a page is shown at has `len` entries, at a
/// view that comes or (`goes`) goes; counted where a call is timed.
pub fn shown(len: usize, goes: bool) {
    if ACTIVE.with(Cell::get) {
        LISTS.with(|lists| {
            let mut all = lists.get();
            all.note(len, goes);
            lists.set(all);
        });
    }
}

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
    static CUTS: Cell<u32> = const { Cell::new(0) };
    static TAKES: Cell<u32> = const { Cell::new(0) };
    static LISTS: Cell<Lists> = const {
        Cell::new(Lists { bins: [[0; 16]; 2], sum: [0; 2], most: [0; 2], count: [0; 2] })
    };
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
    // (How many times the slots' lock was taken alone in the call.)
    if matches!(part, Part::Building) {
        TAKES.with(|n| n.set(n.get() + 1));
    }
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
    /// Calls counted in part (a pause's end fell inside them).
    cut: u64,
    lists: Lists,
    /// Views longer than what went, taken out whole with the rest put back.
    views_cut: u64,
    /// Takes of the slots' lock alone.
    takes: u64,
}

impl Sum {
    fn add(&mut self, by_runs: bool, pages: usize, runs: usize, total: u64, parts: [u64; PARTS], spans: u32) {
        self.add_share(by_runs, pages, runs, total, parts, spans, 1.);
    }

    /// A call of which only `share` counts (a pause began or ended inside
    /// it): its time and each part by that share, its pages and runs too
    /// (which of them fell inside is not known), and it is counted as cut.
    #[allow(clippy::too_many_arguments)]
    fn add_share(&mut self, by_runs: bool, pages: usize, runs: usize, total: u64, parts: [u64; PARTS], spans: u32, share: f64) {
        let of = |n: u64| (n as f64 * share).round() as u64;
        self.calls += 1;
        self.cut += u64::from(share < 0.999);
        self.by_runs += u64::from(by_runs);
        self.pages += of(pages as u64);
        self.runs += of(runs as u64);
        self.total += of(total);
        for (sum, part) in self.parts.iter_mut().zip(parts) {
            *sum += of(part);
        }
        self.spans += of(u64::from(spans));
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
        if self.takes != 0 {
            let _ = write!(text, "; the slots' lock taken alone {} times", self.takes);
        }
        if self.views_cut != 0 {
            let _ = write!(text, "; {} views longer than what went were taken out whole and the rest put back", self.views_cut);
        }
        let lists = self.lists.words();
        if !lists.is_empty() {
            let _ = write!(text, ";{}", lists.trim_end_matches(';'));
        }
        if self.cut != 0 {
            let _ = write!(text, " [{} calls cut at the pause's ends, counted by their share of time]", self.cut);
        }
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
    LISTS.with(|lists| lists.set(Lists::default()));
    CUTS.with(|n| n.set(0));
    TAKES.with(|n| n.set(0));
    Some(Call { kind, began: Instant::now() })
}

impl Call {
    /// The call is over: `pages` in it, in `runs`, gone by runs or one page
    /// at a time.
    pub fn end(self, pages: usize, runs: usize, by_runs: bool) {
        let ended = Instant::now();
        let total = ended.saturating_duration_since(self.began).as_nanos() as u64;
        // (What of the call fell in a pause of kind 2: cut at the pause's ends.)
        let (pause, share) = share_in(PAUSE.get().and_then(|source| source()), self.began, ended);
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
            let (lists, views_cut, takes) =
                (LISTS.with(Cell::get), u64::from(CUTS.with(Cell::get)), u64::from(TAKES.with(Cell::get)));
            if pause != 0 {
                let sum = &mut all.in_pause.entry(thread).or_default()[self.kind];
                sum.add_share(by_runs, pages, runs, total, parts, spans, share);
                sum.lists.add(&lists);
                sum.views_cut += views_cut;
                sum.takes += takes;
            }
            all.window[self.kind].add(by_runs, pages, runs, total, parts, spans);
            all.window[self.kind].lists.add(&lists);
            all.window[self.kind].views_cut += views_cut;
            all.window[self.kind].takes += takes;
            let since = *all.since.get_or_insert_with(Instant::now);
            if since.elapsed() >= Duration::from_secs(5) {
                let window = std::mem::take(&mut all.window);
                all.since = Some(Instant::now());
                // mac (`VICTORY_XMEM_WRAPS`; empty without it): the portions' holds of the wraps' lock.
                #[cfg(windows)]
                let wraps = crate::metal::memory::many::words();
                #[cfg(not(windows))]
                let wraps = String::new();
                lines.push(format!("xmem time (5 s, all threads): {}{}", words_of(&window, span_ns), wraps.trim_end_matches(';')));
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

    /// A call is counted in a pause by the part of it that fell inside: one
    /// that began before the pause, one that ended after it, one beside it.
    #[test]
    fn a_call_is_cut_at_the_pauses_ends() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let pause = Some((7, at(1_000), Some(at(2_000))));
        assert_eq!(share_in(pause, at(1_200), at(1_300)), (7, 1.));
        assert_eq!(share_in(pause, at(700), at(1_100)), (7, 0.25));
        assert_eq!(share_in(pause, at(1_900), at(2_300)), (7, 0.25));
        assert_eq!(share_in(pause, at(100), at(900)), (0, 0.));
        assert_eq!(share_in(pause, at(2_000), at(2_400)), (0, 0.));
        // A pause still on: to the call's end.
        assert_eq!(share_in(Some((8, at(1_000), None)), at(500), at(1_500)), (8, 0.5));
        assert_eq!(share_in(None, at(0), at(10)), (0, 0.));
        let mut sum = Sum::default();
        sum.add_share(false, 400, 4, 400_000_000, [0, 200_000_000, 0, 0, 0, 0, 0, 0, 0], 800, 0.25);
        assert_eq!((sum.calls, sum.cut, sum.pages, sum.total, sum.parts[1]), (1, 1, 100, 100_000_000, 50_000_000));
    }

    #[test]
    fn the_words_give_each_part_and_the_rest() {
        let mut sum = Sum::default();
        sum.add(true, 577, 12, 900_000_000, [1_000_000, 600_000_000, 2_000_000, 250_000_000, 0, 30_000_000, 5_000_000, 4_000_000, 0], 4_000);
        // (A page's list of addresses: 3 and 500 long where a view came, none where one went.)
        sum.lists.note(3, false);
        sum.lists.note(500, false);
        sum.add(false, 1, 1, 100_000, [0; PARTS], 3);
        assert_eq!(
            sum.words(SCATTER, 80),
            "scatter: 2 calls (1 by runs, 1 one page at a time), 578 pages, 13 runs; 900.10 ms: page table lock 1.00, slots' lock alone 600.00, wraps' lock 2.00, watch (a view goes) 250.00, watch (a view comes) 0.00, system remap 30.00, check 5.00, graphics page tables 4.00, addresses (placeholders, views) 0.00, the rest 8.10 (the timers themselves about 0.32); a page's addresses where a view comes: 251.5 on average, 95% under 512, the most 500"
        );
    }
}
