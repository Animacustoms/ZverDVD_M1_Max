//! mac (`VICTORY_STREAMED_FINAL=log|check`, off unless set; L7-0): the title's
//! streamed chunks that its pager calls final, counted; nothing behaves
//! differently. Whether a later step may leave such chunks unguarded and
//! uncopied once taken is decided on what this finds.
//!
//! **What the title says** (the fork of the same base, larp, GPL-3.0-or-later:
//! `crates/larp-gpu/src/streamed.rs` and `finals.rs`, the scheme taken, not
//! the code): every streamed resource is placed by a place function that
//! ends in one call, which walks the resource map's physical chunks; the
//! title writes none of them from then on until it releases the chunk (one
//! chunk, or the chunks of a map). The front end (`victory_hle`'s
//! `streamed_final`) wraps those three functions and says each placed and
//! released chunk here ([`placed`], [`released`]).
//!
//! **Kept here**: the final ranges, at the addresses the GPU is given (a
//! chunk named in the pager's CPU window A is kept at its place in window
//! B, [`Windows::bound`]), none overlapping, each with a generation; one
//! placed over another replaces it, a release or a write of ours ends every
//! range it touches. Behind one leaf lock (nothing is taken under it), with
//! a check without the lock first ([`may_touch`]).
//!
//! **Counted** (a line every 5 s from the front end, [`line`]): the windows;
//! ranges live and their MiB (and the most since the start); placements and
//! releases; the title's write faults on our guards (all, in the windows,
//! in a final range: none if the title's word holds, on a 64 KiB page with
//! one); the bytes our copies of title memory copied, and of them those in
//! final ranges the same copy had taken in the same generation (what a
//! later step would leave); pages put under guard, and those wholly in
//! final ranges; our writes that ended ranges, by kind; unmappings, in the
//! windows and touching a final range (none expected: the pager unmaps
//! after the release). With `check`, a copy that takes again the same bytes
//! of a range it took in the same generation compares their checksum with
//! the first's: a difference is a write the title said would not come.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize};

/// What `VICTORY_STREAMED_FINAL` asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off = 0,
    /// Counted.
    Log = 1,
    /// Counted, and checked by checksums (dearer: not for counting frames).
    Check = 2,
}

/// The switch's value read: `log`, `check`; anything else off.
pub fn parse_mode(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("log") => Mode::Log,
        Some("check") => Mode::Check,
        _ => Mode::Off,
    }
}

/// The mode once the front end's wraps are in place ([`activate`]): off
/// until then, and for good if any of them could not be placed.
static ACTIVE: AtomicU8 = AtomicU8::new(0);

/// The front end placed its three wraps: from now on in `mode`.
pub fn activate(mode: Mode) {
    ACTIVE.store(mode as u8, Relaxed);
    #[cfg(test)]
    TEST_MODE.with(|m| m.set(mode as u8));
}

// Tests: the mode is the thread's (set by `reset`, or `enter` in threads a
// test starts), so that other tests' copies and faults running meanwhile
// count nothing here.
#[cfg(test)]
thread_local! {
    static TEST_MODE: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn enter(mode: Mode) {
    TEST_MODE.with(|m| m.set(mode as u8));
}

#[inline]
fn mode() -> u8 {
    #[cfg(test)]
    return TEST_MODE.with(|m| m.get());
    #[cfg(not(test))]
    ACTIVE.load(Relaxed)
}

/// Whether anything is counted (one load).
#[inline]
pub fn on() -> bool {
    mode() != 0
}

fn checking() -> bool {
    mode() == Mode::Check as u8
}

/// The pager's windows, as the title's globals hold them at a call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Windows {
    /// Window A's base: the CPU's.
    pub cpu: usize,
    /// The bytes of each window.
    pub size: usize,
    /// Window B's base: the GPU's.
    pub gpu: usize,
}

impl Windows {
    /// The address the GPU is given for title address `at`: moved from
    /// window A to window B, as the title does; else itself.
    pub fn bound(&self, at: usize) -> usize {
        if self.size != 0 && at >= self.cpu && at - self.cpu < self.size { at - self.cpu + self.gpu } else { at }
    }

    /// Whether `[at, at + len)` lies partly in either window.
    fn meets(&self, at: usize, len: usize) -> bool {
        let end = at.saturating_add(len);
        let meets = |base: usize| self.size != 0 && at < base.saturating_add(self.size) && end > base;
        meets(self.cpu) || meets(self.gpu)
    }
}

/// The windows last seen (each word on its own: read for counts only).
static WINDOWS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
/// Window changes seen.
static WINDOW_CHANGES: AtomicU64 = AtomicU64::new(0);

fn windows() -> Windows {
    Windows { cpu: WINDOWS[0].load(Relaxed), size: WINDOWS[1].load(Relaxed), gpu: WINDOWS[2].load(Relaxed) }
}

fn saw(w: Windows) {
    if windows() != w {
        WINDOWS[0].store(w.cpu, Relaxed);
        WINDOWS[1].store(w.size, Relaxed);
        WINDOWS[2].store(w.gpu, Relaxed);
        WINDOW_CHANGES.fetch_add(1, Relaxed);
    }
}

/// A final range: where it ends and its generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Range {
    end: usize,
    generation: u64,
}

/// What copies took of a range in one generation: by copy, the bytes taken
/// first (`[from, to)`) and, checking, their checksum.
#[derive(Default)]
struct Taken {
    generation: u64,
    by: Vec<(usize, usize, usize, u64)>,
}

#[derive(Default)]
struct Registry {
    ranges: BTreeMap<usize, Range>,
    next: u64,
    taken: HashMap<usize, Taken>,
}

impl Registry {
    /// Ends every range meeting `[from, to)`: how many, and their bytes.
    fn end(&mut self, from: usize, to: usize) -> (u64, u64) {
        let mut gone = Vec::new();
        // Ranges do not overlap: by start they are by end too.
        for (&start, r) in self.ranges.range(..to).rev() {
            if r.end <= from {
                break;
            }
            gone.push(start);
        }
        let mut bytes = 0;
        for start in &gone {
            if let Some(r) = self.ranges.remove(start) {
                bytes += (r.end - start) as u64;
            }
            self.taken.remove(start);
        }
        (gone.len() as u64, bytes)
    }

    /// `[from, to)` final, with a new generation, in place of what it meets.
    fn place(&mut self, from: usize, to: usize) -> u64 {
        let (replaced, _) = self.end(from, to);
        self.next += 1;
        self.ranges.insert(from, Range { end: to, generation: self.next });
        replaced
    }

    /// The ranges meeting `[from, to)`: (start, range).
    fn meeting(&self, from: usize, to: usize) -> Vec<(usize, Range)> {
        let mut out: Vec<(usize, Range)> = Vec::new();
        for (&start, r) in self.ranges.range(..to).rev() {
            if r.end <= from {
                break;
            }
            out.push((start, *r));
        }
        out.reverse();
        out
    }

    /// The bytes of `[from, to)` in final ranges.
    fn inside(&self, from: usize, to: usize) -> usize {
        self.meeting(from, to).iter().map(|(s, r)| r.end.min(to) - (*s).max(from)).sum()
    }

    fn live(&self) -> (u64, u64) {
        (self.ranges.len() as u64, self.ranges.iter().map(|(s, r)| (r.end - s) as u64).sum())
    }
}

/// The registry: a leaf lock, nothing taken under it.
static REGISTRY: Mutex<Option<Registry>> = Mutex::new(None);

fn registry() -> std::sync::MutexGuard<'static, Option<Registry>> {
    REGISTRY.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ranges live, and the lowest start and highest end ever held while any
/// was (the check without the lock, [`may_touch`]).
static LIVE: AtomicUsize = AtomicUsize::new(0);
static LOW: AtomicUsize = AtomicUsize::new(usize::MAX);
static HIGH: AtomicUsize = AtomicUsize::new(0);
/// Bytes live, and the most since the start.
static LIVE_BYTES: AtomicU64 = AtomicU64::new(0);
static PEAK_BYTES: AtomicU64 = AtomicU64::new(0);

/// After a change under the lock: the counts the lock-free check reads.
fn published(reg: &Registry) {
    let (n, bytes) = reg.live();
    LIVE.store(n as usize, Relaxed);
    LIVE_BYTES.store(bytes, Relaxed);
    PEAK_BYTES.fetch_max(bytes, Relaxed);
    if n == 0 {
        LOW.store(usize::MAX, Relaxed);
        HIGH.store(0, Relaxed);
    }
}

/// Whether `[from, to)` may meet a final range (no lock: a false yes costs
/// a look under it; a range being placed meanwhile is not missed by a count
/// or a copy that comes after the placement's return).
#[inline]
fn may_touch(from: usize, to: usize) -> bool {
    LIVE.load(Relaxed) != 0 && from < HIGH.load(Relaxed) && to > LOW.load(Relaxed)
}

/// Counts, by name in [`line`]. Those marked "since the line before" are
/// taken by it.
#[derive(Clone, Copy)]
#[repr(usize)]
enum C {
    Placements,
    Chunks,
    Replaced,
    ReleasesChunk,
    ReleasesMap,
    Ended,
    Faults,
    FaultsInWindows,
    FaultsFinal,
    FaultsFinalPage,
    Copied,
    CopiedFinal,
    CopiedAgain,
    Guarded,
    GuardedFinal,
    OursDisk,
    OursShaders,
    OursCopyBack,
    Unmaps,
    UnmapsInWindows,
    UnmapsFinal,
    Checked,
    Differed,
}
const COUNTS: usize = 23;
static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
/// Since the start: write faults in a final range, unmappings meeting one,
/// checksums that differed.
static EVER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// The first difference: the range's start (+1; 0 none).
static FIRST_DIFFERED: AtomicU64 = AtomicU64::new(0);

fn add(c: C, n: u64) {
    COUNT[c as usize].fetch_add(n, Relaxed);
}

/// The front end: a resource map's physical chunks (address in either
/// window, bytes) were placed, `windows` as the title's globals say now.
pub fn placed(windows: Windows, chunks: &[(usize, usize)]) {
    if !on() {
        return;
    }
    saw(windows);
    add(C::Placements, 1);
    let mut guard = registry();
    let reg = guard.get_or_insert_with(Registry::default);
    for &(at, len) in chunks {
        if at == 0 || len == 0 {
            continue;
        }
        let from = windows.bound(at);
        let to = from.saturating_add(len);
        add(C::Chunks, 1);
        add(C::Replaced, reg.place(from, to));
        LOW.fetch_min(from, Relaxed);
        HIGH.fetch_max(to, Relaxed);
    }
    published(reg);
}

/// How a chunk goes back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Release {
    /// The one-chunk release.
    Chunk,
    /// The map's release (its small chunks, or all with a page count).
    InMap,
}

/// The front end: the chunk at `at` (either window) of `len` bytes goes back
/// (before the title's function runs, so before it can be handed out).
pub fn released(windows: Windows, at: usize, len: usize, how: Release) {
    if !on() {
        return;
    }
    saw(windows);
    add(if how == Release::Chunk { C::ReleasesChunk } else { C::ReleasesMap }, 1);
    let from = windows.bound(at);
    let mut guard = registry();
    if let Some(reg) = guard.as_mut() {
        add(C::Ended, reg.end(from, from.saturating_add(len.max(1))).0);
        published(reg);
    }
}

/// Our own writes into title memory, by kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ours {
    /// A read from the disk or DirectStorage (`watch::writing`).
    Disk,
    /// Shaders' writes marked through the page tables (`watch::notify_written`).
    Shaders,
    /// Shaders' results copied back (`watch::writing_runs`).
    CopyBack,
}

/// We write `[at, at + len)` (at either window's address): the final ranges
/// it meets end first.
pub(crate) fn ours_written(at: usize, len: usize, why: Ours) {
    if !on() || len == 0 {
        return;
    }
    let w = windows();
    let froms = [at, w.bound(at)];
    if !froms.iter().any(|&f| may_touch(f, f.saturating_add(len))) {
        return;
    }
    let mut guard = registry();
    let Some(reg) = guard.as_mut() else { return };
    let mut ended = 0;
    for (k, &from) in froms.iter().enumerate() {
        if k == 1 && from == at {
            break;
        }
        ended += reg.end(from, from.saturating_add(len)).0;
    }
    published(reg);
    drop(guard);
    add(
        match why {
            Ours::Disk => C::OursDisk,
            Ours::Shaders => C::OursShaders,
            Ours::CopyBack => C::OursCopyBack,
        },
        ended,
    );
}

/// The title's write fault at `at` on one of our guards.
pub(crate) fn faulted(at: usize) {
    if !on() {
        return;
    }
    add(C::Faults, 1);
    let w = windows();
    if w.meets(at, 1) {
        add(C::FaultsInWindows, 1);
    }
    let b = w.bound(at);
    let page = b & !(crate::watch::PAGE - 1);
    if !may_touch(page, page + crate::watch::PAGE) {
        return;
    }
    let guard = registry();
    let Some(reg) = guard.as_ref() else { return };
    let (exact, on_page) = (reg.inside(b, b + 1) != 0, reg.inside(page, page + crate::watch::PAGE) != 0);
    drop(guard);
    if exact {
        add(C::FaultsFinal, 1);
        EVER[0].fetch_add(1, Relaxed);
    }
    if on_page {
        add(C::FaultsFinalPage, 1);
    }
}

/// Pages (64 KiB, by number) about to be put under guard.
pub(crate) fn guarded(pages: &[usize]) {
    if !on() || pages.is_empty() {
        return;
    }
    add(C::Guarded, pages.len() as u64);
    let w = windows();
    let page = crate::watch::PAGE;
    let candidates: Vec<usize> = pages
        .iter()
        .map(|&p| w.bound(p * page))
        .filter(|&at| may_touch(at, at + page))
        .collect();
    if candidates.is_empty() {
        return;
    }
    let guard = registry();
    let Some(reg) = guard.as_ref() else { return };
    let whole = candidates.iter().filter(|&&at| reg.inside(at, at + page) == page).count();
    drop(guard);
    add(C::GuardedFinal, whole as u64);
}

/// A checksum of `bytes` (FNV-1a over words, then the tail).
fn checksum(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    let mut words = bytes.chunks_exact(8);
    for w in &mut words {
        h = (h ^ u64::from_le_bytes(w.try_into().unwrap_or([0; 8]))).wrapping_mul(0x0000_0100_0000_01b3);
    }
    for &b in words.remainder() {
        h = (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Copy `copy` (its address, an id) copied title memory `[from, to)` into
/// `ours` (those bytes, as just copied).
pub(crate) fn copied(copy: usize, from: usize, to: usize, ours: &[u8]) {
    if !on() || to <= from {
        return;
    }
    add(C::Copied, (to - from) as u64);
    let b = windows().bound(from);
    let (bf, bt) = (b, b + (to - from));
    if !may_touch(bf, bt) {
        return;
    }
    let check = checking();
    let mut guard = registry();
    let Some(reg) = guard.as_mut() else { return };
    let (mut inside, mut again, mut checked, mut differed, mut first) = (0usize, 0usize, 0u64, 0u64, 0usize);
    for (start, r) in reg.meeting(bf, bt) {
        let (of, ot) = (start.max(bf), r.end.min(bt));
        inside += ot - of;
        let sum = if check { checksum(&ours[of - bf..ot - bf]) } else { 0 };
        let taken = reg.taken.entry(start).or_default();
        if taken.generation != r.generation {
            *taken = Taken { generation: r.generation, by: Vec::new() };
        }
        match taken.by.iter_mut().find(|t| t.0 == copy) {
            Some(t) => {
                again += ot - of;
                if check && (t.1, t.2) == (of, ot) {
                    checked += 1;
                    if t.3 != sum {
                        // Counted once: the changed bytes are what the next
                        // take compares with.
                        t.3 = sum;
                        differed += 1;
                        if first == 0 {
                            first = start;
                        }
                    }
                }
            }
            None => taken.by.push((copy, of, ot, sum)),
        }
    }
    drop(guard);
    add(C::CopiedFinal, inside as u64);
    add(C::CopiedAgain, again as u64);
    add(C::Checked, checked);
    add(C::Differed, differed);
    if differed > 0 {
        EVER[2].fetch_add(differed, Relaxed);
        if FIRST_DIFFERED.compare_exchange(0, first as u64 + 1, Relaxed, Relaxed).is_ok() {
            tracing::warn!(
                range = format_args!("{first:#x}"),
                copied = format_args!("{from:#x}..{to:#x}"),
                "VICTORY_STREAMED_FINAL=check: a final range's bytes changed within its generation (the first)"
            );
        }
    }
}

/// XMem unmaps `[at, at + len)` of title views.
pub fn unmapped(at: usize, len: usize) {
    if !on() || len == 0 {
        return;
    }
    add(C::Unmaps, 1);
    let w = windows();
    if !w.meets(at, len) {
        return;
    }
    add(C::UnmapsInWindows, 1);
    let froms = [at, w.bound(at)];
    if !froms.iter().any(|&f| may_touch(f, f.saturating_add(len))) {
        return;
    }
    let guard = registry();
    let Some(reg) = guard.as_ref() else { return };
    let meets = froms.iter().any(|&f| reg.inside(f, f.saturating_add(len)) != 0);
    drop(guard);
    if meets {
        add(C::UnmapsFinal, 1);
        EVER[1].fetch_add(1, Relaxed);
    }
}

/// The windows as last seen, for the front end's line.
pub fn seen_windows() -> Windows {
    windows()
}

/// Whether the counts go to the delivery log's line, per frame
/// (`VICTORY_METAL_DELIVERY_LOG=1`): then the front end's line has only the
/// windows and the ranges live.
static BY_FRAME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The windows and the ranges live.
fn live_text() -> String {
    let w = windows();
    let mib = |b: u64| b as f64 / 1048576.0;
    format!(
        "windows A {:#x} B {:#x} of {:.0} MiB ({}; changed {}); final ranges live {} ({:.1} MiB, the most {:.1})",
        w.cpu,
        w.gpu,
        mib(w.size as u64),
        if w.cpu == w.gpu { "one" } else { "two" },
        WINDOW_CHANGES.load(Relaxed),
        LIVE.load(Relaxed),
        mib(LIVE_BYTES.load(Relaxed)),
        mib(PEAK_BYTES.load(Relaxed)),
    )
}

/// The counts since taken last, divided by `per` (frames, or 1), taken.
fn counts_text(per: f64) -> String {
    let per = per.max(1.0);
    let n = |c: C| format!("{:.1}", COUNT[c as usize].swap(0, Relaxed) as f64 / per);
    let mib = |c: C| format!("{:.2}", COUNT[c as usize].swap(0, Relaxed) as f64 / 1048576.0 / per);
    let ever = |i: usize| EVER[i].load(Relaxed);
    format!(
        "placements {} ({} chunks, {} replaced a range), releases {} of a chunk and {} of a map ending {} ranges; \
         write faults on our guards {}: in the windows {}, in a final range {} (since the start {}), on a 64 KiB page \
         with one {}; copies {} MiB, of it in final ranges {}, taken again in the same generation by the same copy {} \
         (what a later step would leave); pages put under guard {}, wholly in final ranges {}; our writes ending \
         ranges: reads {}, shaders' marks {}, copies back {}; unmappings {}: in the windows {}, meeting a final range \
         {} (since the start {}); checked {} (differed {}, since the start {})",
        n(C::Placements),
        n(C::Chunks),
        n(C::Replaced),
        n(C::ReleasesChunk),
        n(C::ReleasesMap),
        n(C::Ended),
        n(C::Faults),
        n(C::FaultsInWindows),
        n(C::FaultsFinal),
        ever(0),
        n(C::FaultsFinalPage),
        mib(C::Copied),
        mib(C::CopiedFinal),
        mib(C::CopiedAgain),
        n(C::Guarded),
        n(C::GuardedFinal),
        n(C::OursDisk),
        n(C::OursShaders),
        n(C::OursCopyBack),
        n(C::Unmaps),
        n(C::UnmapsInWindows),
        n(C::UnmapsFinal),
        ever(1),
        n(C::Checked),
        n(C::Differed),
        ever(2),
    )
}

/// The front end's line (after "streamed final"): the windows and ranges
/// live, and the counts of the 5 s unless the delivery log takes them.
pub fn line() -> String {
    if BY_FRAME.load(Relaxed) {
        format!("{} (the counts per frame in the delivery line)", live_text())
    } else {
        format!("(5 s): {}; {}", live_text(), counts_text(1.0))
    }
}

/// The delivery log's part, per frame over `frames` (taking the counts);
/// `None` when off.
pub(crate) fn frame_line(frames: f64) -> Option<String> {
    if !on() {
        return None;
    }
    BY_FRAME.store(true, Relaxed);
    Some(format!("{}; per frame: {}", live_text(), counts_text(frames)))
}

/// Tests: everything back to its start (the registry, the counts, the mode).
#[cfg(test)]
pub(crate) fn reset(mode: Mode) {
    *registry() = None;
    for c in &COUNT {
        c.store(0, Relaxed);
    }
    for c in &EVER {
        c.store(0, Relaxed);
    }
    FIRST_DIFFERED.store(0, Relaxed);
    BY_FRAME.store(false, Relaxed);
    LIVE.store(0, Relaxed);
    LIVE_BYTES.store(0, Relaxed);
    PEAK_BYTES.store(0, Relaxed);
    LOW.store(usize::MAX, Relaxed);
    HIGH.store(0, Relaxed);
    for w in &WINDOWS {
        w.store(0, Relaxed);
    }
    activate(mode);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One test at a time over the statics.
    static ALONE: Mutex<()> = Mutex::new(());

    fn count(c: C) -> u64 {
        COUNT[c as usize].load(Relaxed)
    }

    fn ranges() -> Vec<(usize, usize, u64)> {
        registry().as_ref().map_or(Vec::new(), |r| r.ranges.iter().map(|(&s, r)| (s, r.end, r.generation)).collect())
    }

    const W: Windows = Windows { cpu: 0x1000_0000, size: 0x100_0000, gpu: 0x2000_0000 };

    #[test]
    fn the_switch_is_read() {
        assert_eq!(parse_mode(None), Mode::Off);
        assert_eq!(parse_mode(Some("1")), Mode::Off);
        assert_eq!(parse_mode(Some(" log")), Mode::Log);
        assert_eq!(parse_mode(Some("check")), Mode::Check);
    }

    /// Off: nothing is kept or counted.
    #[test]
    fn off_keeps_nothing() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        reset(Mode::Off);
        placed(W, &[(0x1000_1000, 0x1000)]);
        assert!(ranges().is_empty() && count(C::Placements) == 0);
    }

    /// A chunk named in window A is kept at its place in window B; one
    /// placed over it replaces it with a new generation; a release of part
    /// ends the whole; zero addresses and sizes are passed over.
    #[test]
    fn placements_replace_and_releases_end_whole_ranges() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        reset(Mode::Log);
        placed(W, &[(0x1000_1000, 0x1000), (0, 0x1000), (0x1000_4000, 0), (0x2000_8000, 0x2000)]);
        assert_eq!(ranges(), [(0x2000_1000, 0x2000_2000, 1), (0x2000_8000, 0x2000_A000, 2)]);
        placed(W, &[(0x1000_1800, 0x1000)]);
        assert_eq!(ranges(), [(0x2000_1800, 0x2000_2800, 3), (0x2000_8000, 0x2000_A000, 2)]);
        assert_eq!((count(C::Chunks), count(C::Replaced)), (3, 1));
        released(W, 0x2000_9000, 0x100, Release::Chunk);
        assert_eq!(ranges(), [(0x2000_1800, 0x2000_2800, 3)]);
        released(W, 0x1000_2000, 0x10, Release::InMap);
        assert!(ranges().is_empty());
        assert_eq!((count(C::ReleasesChunk), count(C::ReleasesMap), count(C::Ended)), (1, 1, 2));
        assert_eq!(LIVE.load(Relaxed), 0);
        assert_eq!(PEAK_BYTES.load(Relaxed), 0x3000);
    }

    /// Ranges never overlap, whatever comes: against a model of bytes.
    #[test]
    fn ranges_never_overlap_against_a_model() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        reset(Mode::Log);
        let w = Windows { cpu: 0, size: 0, gpu: 0 };
        // The model: the start of the range each 256-byte cell lies in.
        let mut model = vec![None::<usize>; 256];
        let mut seed = 0x1234_5678u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..4000 {
            let (cell, n) = ((next() % 250) as usize, 1 + (next() % 6) as usize);
            let (from, to) = (0x10_0000 + cell * 256, 0x10_0000 + (cell + n) * 256);
            let hit = |m: &Vec<Option<usize>>| -> Vec<usize> {
                let mut s: Vec<usize> = m[cell..cell + n].iter().flatten().copied().collect();
                s.dedup();
                s
            };
            for start in hit(&model) {
                for c in model.iter_mut() {
                    if *c == Some(start) {
                        *c = None;
                    }
                }
            }
            if next() % 3 == 0 {
                released(w, from, to - from, Release::Chunk);
            } else {
                placed(w, &[(from, to - from)]);
                for c in &mut model[cell..cell + n] {
                    *c = Some(from);
                }
            }
            let got = ranges();
            for pair in got.windows(2) {
                assert!(pair[0].1 <= pair[1].0, "overlap {pair:?}");
            }
            let mut want: Vec<(usize, usize)> = Vec::new();
            for (i, c) in model.iter().enumerate() {
                if let Some(s) = c {
                    let at = 0x10_0000 + i * 256;
                    match want.last_mut() {
                        Some(last) if last.0 == *s && last.1 == at => last.1 = at + 256,
                        _ => want.push((*s, at + 256)),
                    }
                }
            }
            assert_eq!(got.iter().map(|r| (r.0, r.1)).collect::<Vec<_>>(), want);
        }
    }

    /// Our write at window A's address ends the range kept at window B's.
    #[test]
    fn our_write_through_window_a_ends_the_range() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        reset(Mode::Log);
        placed(W, &[(0x1000_1000, 0x1000)]);
        ours_written(0x1000_1800, 4, Ours::Disk);
        assert!(ranges().is_empty());
        assert_eq!(count(C::OursDisk), 1);
        placed(W, &[(0x1000_1000, 0x1000)]);
        ours_written(0x2000_0000, 0x1000, Ours::Shaders);
        assert_eq!(ranges().len(), 1, "a write beside it ends nothing");
    }

    /// Copies: bytes in final ranges, those the same copy takes again in
    /// the same generation; with `check`, a change of them counts once.
    #[test]
    fn copies_taken_again_count_and_a_change_is_found_once() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        reset(Mode::Check);
        placed(W, &[(0x2000_1000, 0x100)]);
        let mut bytes = vec![7u8; 0x200];
        copied(1, 0x2000_0F00, 0x2000_1100, &bytes);
        assert_eq!((count(C::Copied), count(C::CopiedFinal), count(C::CopiedAgain)), (0x200, 0x100, 0));
        copied(1, 0x2000_0F00, 0x2000_1100, &bytes);
        copied(2, 0x2000_0F00, 0x2000_1100, &bytes);
        assert_eq!(count(C::CopiedAgain), 0x100, "copy 2 took it first");
        assert_eq!((count(C::Checked), count(C::Differed)), (1, 0));
        // A write the registry was not told of.
        bytes[0x150] = 8;
        copied(1, 0x2000_0F00, 0x2000_1100, &bytes);
        assert_eq!((count(C::Checked), count(C::Differed)), (2, 1));
        // The same change taken again: counted once.
        copied(1, 0x2000_0F00, 0x2000_1100, &bytes);
        assert_eq!((count(C::Checked), count(C::Differed)), (3, 1));
        // A new generation starts again.
        placed(W, &[(0x2000_1000, 0x100)]);
        copied(1, 0x2000_0F00, 0x2000_1100, &bytes);
        assert_eq!(count(C::Differed), 1);
        assert_eq!(FIRST_DIFFERED.load(Relaxed), 0x2000_1001);
    }

    /// Faults, guards and unmappings in and beside final ranges.
    #[test]
    fn faults_guards_and_unmappings_are_told_apart() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        reset(Mode::Log);
        let page = crate::watch::PAGE;
        placed(W, &[(0x2000_0000, page), (0x2001_0000 + 0x1000, 0x1000)]);
        faulted(0x2000_0010);
        faulted(0x2001_0010);
        faulted(0x3000_0000);
        assert_eq!(
            [count(C::Faults), count(C::FaultsInWindows), count(C::FaultsFinal), count(C::FaultsFinalPage)],
            [3, 2, 1, 2]
        );
        guarded(&[0x2000_0000 / page, 0x2001_0000 / page, 0x3000_0000 / page]);
        assert_eq!((count(C::Guarded), count(C::GuardedFinal)), (3, 1));
        unmapped(0x1001_1000, 0x10);
        unmapped(0x1002_0000, page);
        unmapped(0x3000_0000, page);
        assert_eq!([count(C::Unmaps), count(C::UnmapsInWindows), count(C::UnmapsFinal)], [3, 2, 1]);
        assert!(line().contains("in a final range 1.0 (since the start 1)"));
    }

    /// A thread placing and releasing, others copying: a copy taken again
    /// is never counted against an older generation than the latest
    /// placement it met, and the registry stays whole.
    #[test]
    fn placing_and_copying_race_without_harm() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        reset(Mode::Check);
        let w = W;
        std::thread::scope(|s| {
            s.spawn(|| {
                enter(Mode::Check);
                for i in 0..5000usize {
                    let at = 0x2000_0000 + (i % 64) * 0x1000;
                    placed(w, &[(at, 0x800)]);
                    if i % 3 == 0 {
                        released(w, at, 0x800, Release::Chunk);
                    }
                }
            });
            for t in 0..2usize {
                s.spawn(move || {
                    enter(Mode::Check);
                    let bytes = vec![t as u8; 0x1000];
                    for i in 0..5000usize {
                        let at = 0x2000_0000 + (i % 64) * 0x1000;
                        copied(t + 1, at, at + 0x1000, &bytes);
                        faulted(at + 0x10);
                        ours_written(at + 0x400, 0x10, Ours::CopyBack);
                    }
                });
            }
        });
        let got = ranges();
        for pair in got.windows(2) {
            assert!(pair[0].1 <= pair[1].0);
        }
        assert_eq!(count(C::Differed), 0, "the same bytes every time");
        // What copies took is never of an older generation than the range's.
        {
            let guard = registry();
            let reg = guard.as_ref().unwrap();
            for (start, t) in &reg.taken {
                let r = reg.ranges.get(start).expect("a taken range is live");
                assert!(t.generation <= r.generation);
                assert!(t.by.iter().all(|b| b.1 >= *start && b.2 <= r.end));
            }
        }
        assert_eq!(LIVE.load(Relaxed), got.len());
        reset(Mode::Off);
    }
}
