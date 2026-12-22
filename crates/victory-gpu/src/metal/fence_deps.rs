//! mac (`VICTORY_METAL_FENCE_DEPS=check`, off by default; log only): how
//! much of the title's compute the rule of "fences by dependencies" could
//! let go at all, counted by runs of dispatches, before the rule is
//! written.
//!
//! The rule (a review's specification of 21 December, direction 1) lets
//! the title's compute that follows passes run beside those passes'
//! shading only where everything the compute reads and writes is known.
//! The bridge's count (`=count`) is the ceiling with no knowledge: every
//! such encoder let go. An older run of the access collector
//! (`Recording::wave_dry_dispatch`, 9 December) said that 82 % of the
//! dispatches read any texture and 74 % write any buffer; but it counted
//! dispatches, and the rule lets go a whole run of them or none.
//!
//! This counts runs: the dispatches of one list between two passes (or to
//! the list's end), of those the runs with a pass before them in the list
//! (the ones the rule is about), and of those the runs whose every
//! dispatch has all its writes known and reads no texture it cannot name
//! (a texture read anywhere may be a target the passes before it still
//! shade). The rest by what was not known, a run in every column it fails,
//! and why (the collector's causes). Reads of buffers anywhere do not
//! count against a run: shading writes no buffer.
//!
//! What it does not look at, so its "known" is still an upper bound of
//! what the rule lets go: the passes' targets against the run's textures,
//! the title's barriers, the passes' own programs, lists' borders.
//!
//! The collector then runs at every dispatch; its time is in the line.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::barrier_stats::{Access, BUF_W, TEX_R, TEX_W};

/// Whether `VICTORY_METAL_FENCE_DEPS=check` is set.
pub(crate) fn check() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_METAL_FENCE_DEPS").is_ok_and(|v| v.trim() == "check");
        if on {
            tracing::info!(
                "VICTORY_METAL_FENCE_DEPS=check: the title's compute is counted by runs of dispatches between passes: how many have all \
                 they read and write known (log only: every encoder waits as it does without the switch)"
            );
        }
        on
    })
}

/// The collector's causes counted ([`super::barrier_stats::cause`]'s bits, in their order).
const CAUSES: usize = 9;
const CAUSE_NAMES: [&str; CAUSES] = [
    "no translation",
    "nothing named",
    "the heap by index",
    "the heap written by index",
    "title memory by address",
    "view marks",
    "a table range by index",
    "a slot not known",
    "an address not wrapped",
];

mod n {
    pub(super) const RUNS: usize = 0;
    pub(super) const DISPATCHES: usize = 1;
    /// Runs with a pass before them in their list, and their dispatches.
    pub(super) const AFTER: usize = 2;
    pub(super) const AFTER_DISPATCHES: usize = 3;
    /// Of those: all known; and by what was not (a run in every column it fails).
    pub(super) const KNOWN: usize = 4;
    pub(super) const KNOWN_DISPATCHES: usize = 5;
    pub(super) const TEX_READ: usize = 6;
    pub(super) const BUF_WRITE: usize = 7;
    pub(super) const TEX_WRITE: usize = 8;
    /// Of the known runs: those that write a buffer, a texture (the rule's last condition is about them).
    pub(super) const KNOWN_WRITES_BUF: usize = 9;
    pub(super) const KNOWN_WRITES_TEX: usize = 10;
    /// The collector's nanoseconds.
    pub(super) const NS: usize = 11;
    pub(super) const COUNT: usize = 12;
}
static N: [AtomicU64; n::COUNT] = [const { AtomicU64::new(0) }; n::COUNT];
/// Runs after a pass that are not known, by the causes of their unknown accesses (a run in every cause it has).
static WHY: [AtomicU64; CAUSES] = [const { AtomicU64::new(0) }; CAUSES];

/// The second count (a manager's question of 22 December): the title's own
/// barriers as the knowledge. For a compute run to read a target of the
/// passes before it, or to write what they read, the title has to record a
/// barrier between them; with none, or with barriers that name only other
/// resources, the title asked for no order between the run and those
/// passes' shading, whatever the run may read by an index. Every run after
/// a pass is in one of four classes, by the title's barriers between the
/// first pass of the series before it and its first dispatch:
/// none at all; named ones, none a target of the series; one that names no
/// resource (or is of the general class: a null resource, a depth texture
/// that changes sides); one that names a target of the series.
///
/// The series: the passes of the list since its last run of dispatches
/// ended. A target is named if the barrier names its resource or a resource
/// with the same Metal texture (the depth twin is its resource's). A
/// barrier inside the run, after its first dispatch, that is general or
/// names a target of the series cuts the run there: the dispatches before
/// the cut are counted apart.
///
/// What this does not see, and what in our own order of commands is beside
/// the title's (said with the numbers, not hidden in them): targets that
/// share memory in the pool without sharing a Metal texture; clears put off
/// past a barrier or a pass (a run that begins with clears owed is counted
/// apart); the title's copies and clears between the series and the run,
/// which wait for the shared fence themselves and so end the series
/// earlier than this takes it (the series here is the longer one: the
/// cautious side); passes merged later; barriers of ours.
mod b {
    pub(super) const NAMED: u8 = 1;
    pub(super) const GENERAL: u8 = 2;
    pub(super) const TARGET: u8 = 4;
    /// Runs after a pass and their dispatches, by class: none, named others, general, a target.
    pub(super) const CLASSES: usize = 4;
}
static BY_BARRIERS: [[AtomicU64; 2]; b::CLASSES] = [const { [const { AtomicU64::new(0) }; 2] }; b::CLASSES];
/// Of the runs of the first two classes: with all known too; cut inside by a barrier, and their dispatches before the cut; with clears owed at their begin.
static FREE_KNOWN: AtomicU64 = AtomicU64::new(0);
static FREE_CUT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static FREE_CLEARS_OWED: AtomicU64 = AtomicU64::new(0);
/// The runs by class if every run ended the series before it.
static BY_BARRIERS_SHORT: [AtomicU64; b::CLASSES] = [const { AtomicU64::new(0) }; b::CLASSES];
/// Of the runs of each of the first two classes: those where a target of the series, or a texture the run
/// names, is placed in the render targets' pool (memory another target may hold under another Metal texture:
/// such a run's class cannot be trusted).
static FREE_POOLED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// The dispatches of the runs of the first two classes, by pipeline (the bridge's handle, as its "gpu by pipeline" lines name it).
static FREE_PIPELINES: std::sync::Mutex<Vec<(u64, u64)>> = std::sync::Mutex::new(Vec::new());

/// A list's run of dispatches going on, and whether the list has had a pass.
#[derive(Default)]
pub(crate) struct Runs {
    passed: bool,
    /// The run's dispatches; 0: none goes on.
    dispatches: u64,
    after: bool,
    /// What a dispatch of the run may read or write anywhere, or is guessed to (the collector's).
    anywhere: [bool; 4],
    causes: u32,
    writes: [bool; 2],
    /// The series' targets: the resource, and its Metal texture (0: none known).
    series: Vec<(usize, u64)>,
    /// The title's barriers since the series' first pass ([`b`]'s bits).
    between: u8,
    /// The run's dispatches when a barrier inside it cut it.
    cut: Option<u64>,
    /// Barriers since the run's last dispatch that are general or name a target ([`b`]'s bits).
    tail: u8,
    /// The series and its barriers as if every run ended the series (the count beside).
    short_series: Vec<(usize, u64)>,
    short_between: u8,
    clears_owed: bool,
    /// A target of the series is placed in the render targets' pool; a texture the run names is.
    series_pooled: bool,
    run_pooled: bool,
    /// The run's dispatches by pipeline.
    pipelines: Vec<(u64, u64)>,
}

impl Runs {
    /// A barrier of the title's is recorded: `general` (it names no
    /// resource, or is of the general class), else the resources it
    /// `named`; `texture`: a resource's Metal texture (0: none).
    pub(crate) fn barrier(&mut self, general: bool, named: &[usize], texture: impl Fn(usize) -> u64) {
        let names = |series: &[(usize, u64)]| {
            !general
                && named.iter().any(|&res| {
                    let of = texture(res);
                    series.iter().any(|&(r, t)| r == res || (of != 0 && t == of))
                })
        };
        let bits = |target: bool| if general { b::GENERAL } else if target { b::TARGET } else if named.is_empty() { 0 } else { b::NAMED };
        // The count with the series ended by every run (see `end`).
        if !self.short_series.is_empty() && self.dispatches == 0 {
            self.short_between |= bits(names(&self.short_series));
        }
        if self.series.is_empty() {
            return;
        }
        let target = names(&self.series);
        if self.dispatches == 0 {
            self.between |= bits(target);
        } else if general || target {
            // Inside the run if a dispatch follows (it cuts the run there); else after it, between
            // the series and the next run (`dispatch`, `end`).
            self.tail |= bits(target);
        }
    }

    /// A dispatch with accesses `acc` is recorded; the collector took `ns`
    /// for it. `clears_owed`: clears put off are still to be recorded.
    /// `pipeline`: the dispatch's (the bridge's handle); `pooled`: a texture
    /// it names is placed in the render targets' pool.
    pub(crate) fn dispatch(&mut self, acc: &Access, ns: u64, clears_owed: bool, pipeline: u64, pooled: bool) {
        N[n::NS].fetch_add(ns, Relaxed);
        if self.dispatches == 0 {
            self.after = self.passed;
            self.anywhere = [false; 4];
            self.causes = 0;
            self.writes = [false; 2];
            self.cut = None;
            self.clears_owed = clears_owed;
            self.run_pooled = false;
            self.pipelines.clear();
            self.tail = 0;
        }
        if std::mem::take(&mut self.tail) != 0 {
            // A barrier since the run's last dispatch that is general or names a target: the run is cut before this one.
            self.cut.get_or_insert(self.dispatches);
        }
        self.run_pooled |= pooled;
        match self.pipelines.iter_mut().find(|(p, _)| *p == pipeline) {
            Some((_, n)) => *n += 1,
            None => self.pipelines.push((pipeline, 1)),
        }
        self.dispatches += 1;
        for i in 0..4 {
            self.anywhere[i] |= acc.unknown[i] || acc.guessed[i];
        }
        self.causes |= acc.causes;
        self.writes[0] |= !acc.buf_writes.is_empty();
        self.writes[1] |= !acc.tex_writes.is_empty();
    }

    /// A pass begins in the list, with these `targets` (resource, Metal
    /// texture or 0): the run before it, if any, is over. `pooled`: one of
    /// the targets is placed in the render targets' pool.
    pub(crate) fn pass(&mut self, targets: impl Iterator<Item = (usize, u64)>, pooled: bool) {
        self.end();
        self.passed = true;
        if self.series.is_empty() {
            // (The series' first pass: barriers before it are not between it and the run.)
            self.between = 0;
            self.series_pooled = false;
        }
        self.series_pooled |= pooled;
        if self.short_series.is_empty() {
            self.short_between = 0;
        }
        for target in targets {
            if !self.series.contains(&target) {
                self.series.push(target);
            }
            if !self.short_series.contains(&target) {
                self.short_series.push(target);
            }
        }
    }

    fn end(&mut self) {
        let dispatches = std::mem::take(&mut self.dispatches);
        if dispatches == 0 {
            return;
        }
        N[n::RUNS].fetch_add(1, Relaxed);
        N[n::DISPATCHES].fetch_add(dispatches, Relaxed);
        let class_of = |between: u8| {
            if between & b::TARGET != 0 {
                3
            } else if between & b::GENERAL != 0 {
                2
            } else {
                usize::from(between & b::NAMED != 0)
            }
        };
        // The count with the series ended by every run, beside the one below (what carrying the series costs).
        let short = class_of(std::mem::take(&mut self.short_between));
        self.short_series.clear();
        let tail = std::mem::take(&mut self.tail);
        if !self.after {
            return;
        }
        N[n::AFTER].fetch_add(1, Relaxed);
        N[n::AFTER_DISPATCHES].fetch_add(dispatches, Relaxed);
        BY_BARRIERS_SHORT[short].fetch_add(1, Relaxed);
        let class = class_of(self.between);
        BY_BARRIERS[class][0].fetch_add(1, Relaxed);
        BY_BARRIERS[class][1].fetch_add(dispatches, Relaxed);
        let free = class < 2;
        // The series (a review of the count, 22 December): the passes since the last encoder that waited
        // for the shared fence. A run of the first two kinds would not have waited for it, so the shading
        // of the passes before it may still go on while what follows is recorded: the series, its
        // barriers and its pool mark stay, the next passes are added to them, and a barrier that came
        // after the run's last dispatch stands between the series and the next run. (Else pass 1, a run
        // let go, a barrier on pass 1's target, pass 2, a run that reads that target: the second run
        // would be counted "no barrier" and let go beside pass 1's shading.) A run of the other two
        // kinds, or one cut inside, waits for the shared fence: the series ends with it.
        let series_pooled = self.series_pooled;
        if free && self.cut.is_none() {
            self.between |= tail;
        } else {
            self.series.clear();
            self.between = 0;
            self.series_pooled = false;
        }
        if free {
            if let Some(before) = self.cut {
                FREE_CUT[0].fetch_add(1, Relaxed);
                FREE_CUT[1].fetch_add(before, Relaxed);
            }
            FREE_CLEARS_OWED.fetch_add(u64::from(self.clears_owed), Relaxed);
            FREE_POOLED[class].fetch_add(u64::from(series_pooled || self.run_pooled), Relaxed);
            let mut all = FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner());
            for &(pipeline, n) in &self.pipelines {
                match all.iter_mut().find(|(p, _)| *p == pipeline) {
                    Some((_, sum)) => *sum += n,
                    None => all.push((pipeline, n)),
                }
            }
        }
        let fails = [(TEX_R, n::TEX_READ), (BUF_W, n::BUF_WRITE), (TEX_W, n::TEX_WRITE)];
        let mut known = true;
        for (which, column) in fails {
            if self.anywhere[which] {
                known = false;
                N[column].fetch_add(1, Relaxed);
            }
        }
        if known && free {
            FREE_KNOWN.fetch_add(1, Relaxed);
        }
        if known {
            N[n::KNOWN].fetch_add(1, Relaxed);
            N[n::KNOWN_DISPATCHES].fetch_add(dispatches, Relaxed);
            N[n::KNOWN_WRITES_BUF].fetch_add(u64::from(self.writes[0]), Relaxed);
            N[n::KNOWN_WRITES_TEX].fetch_add(u64::from(self.writes[1]), Relaxed);
        } else {
            for (i, why) in WHY.iter().enumerate() {
                if self.causes & (1 << i) != 0 {
                    why.fetch_add(1, Relaxed);
                }
            }
        }
    }
}

impl Drop for Runs {
    /// The list's end ends its last run.
    fn drop(&mut self) {
        self.end();
    }
}

/// The line after the frame summary over `frames` frames; `None` without the switch.
pub(crate) fn line(frames: f64) -> Option<String> {
    if !check() {
        return None;
    }
    let c: [u64; n::COUNT] = std::array::from_fn(|i| N[i].swap(0, Relaxed));
    let why: [u64; CAUSES] = std::array::from_fn(|i| WHY[i].swap(0, Relaxed));
    let frames = frames.max(1.0);
    let pooled = [FREE_POOLED[0].swap(0, Relaxed), FREE_POOLED[1].swap(0, Relaxed)];
    let pipelines = std::mem::take(&mut *FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner()));
    Some(format!(
        "{}; {}; {}",
        words(c, why, frames),
        barrier_words(taken_by_barriers(), frames),
        free_words(pooled, pipelines, frames)
    ))
}

/// Of the runs of the first two classes: those that touch the render
/// targets' pool, and the ten pipelines with the most dispatches in them.
fn free_words(pooled: [u64; 2], mut pipelines: Vec<(u64, u64)>, frames: f64) -> String {
    pipelines.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let top: Vec<String> = pipelines.iter().take(10).map(|&(p, n)| format!("{p:#x} {:.1}", n as f64 / frames)).collect();
    format!(
        "of those runs with a target of the series or a texture of the run in the render targets' pool (their class is not to be trusted: \
         memory shared under another Metal texture is not seen): of the first kind {:.2}, of the second {:.2}; the pipelines of the first \
         two kinds' dispatches, the ten with the most (the bridge's handle as in \"gpu by pipeline\", dispatches a frame): {}",
        pooled[0] as f64 / frames,
        pooled[1] as f64 / frames,
        if top.is_empty() { "none".to_owned() } else { top.join(", ") }
    )
}

/// The second count's numbers: the four classes (runs, dispatches), then known too, cut (runs, dispatches before), clears owed.
fn taken_by_barriers() -> [u64; 16] {
    let mut out = [0; 16];
    for (class, count) in BY_BARRIERS_SHORT.iter().enumerate() {
        out[12 + class] = count.swap(0, Relaxed);
    }
    for (class, counts) in BY_BARRIERS.iter().enumerate() {
        out[2 * class] = counts[0].swap(0, Relaxed);
        out[2 * class + 1] = counts[1].swap(0, Relaxed);
    }
    out[8] = FREE_KNOWN.swap(0, Relaxed);
    out[9] = FREE_CUT[0].swap(0, Relaxed);
    out[10] = FREE_CUT[1].swap(0, Relaxed);
    out[11] = FREE_CLEARS_OWED.swap(0, Relaxed);
    out
}

fn barrier_words(c: [u64; 16], frames: f64) -> String {
    let a = |i: usize| c[i] as f64 / frames;
    format!(
        "by the title's barriers between the series of passes and the run (the series: the passes since the last run that would have \
         waited for the shared fence), runs after a pass (dispatches): none {:.2} ({:.1}), only named \
         ones and none a target of the series {:.2} ({:.1}), one that names no resource or is general {:.2} ({:.1}), one that names a \
         target of the series {:.2} ({:.1}); of the first two kinds: with all known too {:.2}, cut inside by such a barrier {:.2} ({:.1} \
         dispatches before the cut), begun with clears owed {:.2}; the four kinds if every run ended the series before it (runs): \
         {:.2}, {:.2}, {:.2}, {:.2}",
        a(0),
        a(1),
        a(2),
        a(3),
        a(4),
        a(5),
        a(6),
        a(7),
        a(8),
        a(9),
        a(10),
        a(11),
        a(12),
        a(13),
        a(14),
        a(15)
    )
}

fn words(c: [u64; n::COUNT], why: [u64; CAUSES], frames: f64) -> String {
    let a = |i: usize| c[i] as f64 / frames;
    let causes: Vec<String> = why.iter().zip(CAUSE_NAMES).filter(|(n, _)| **n != 0).map(|(n, name)| format!("{name} {:.1}", *n as f64 / frames)).collect();
    format!(
        "fence deps check (VICTORY_METAL_FENCE_DEPS=check; a frame): runs of the title's compute dispatches between passes {:.1} ({:.0} \
         dispatches), of them after a pass of their list {:.1} ({:.0} dispatches); of those with all they write known and no texture read \
         anywhere {:.2} ({:.1} dispatches; {:.2} of them write a buffer, {:.2} a texture); not known, a run in every column it fails: \
         reads a texture anywhere {:.1}, writes a buffer anywhere {:.1}, writes a texture anywhere {:.1}; their causes, a run in each it \
         has: {}; the collector {:.3} ms",
        a(n::RUNS),
        a(n::DISPATCHES),
        a(n::AFTER),
        a(n::AFTER_DISPATCHES),
        a(n::KNOWN),
        a(n::KNOWN_DISPATCHES),
        a(n::KNOWN_WRITES_BUF),
        a(n::KNOWN_WRITES_TEX),
        a(n::TEX_READ),
        a(n::BUF_WRITE),
        a(n::TEX_WRITE),
        if causes.is_empty() { "none".to_owned() } else { causes.join(", ") },
        c[n::NS] as f64 / 1e6 / frames
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::barrier_stats::{BUF_R, cause};

    /// The counts are the process's: the tests that read them take turns.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn taken() -> ([u64; n::COUNT], [u64; CAUSES]) {
        (std::array::from_fn(|i| N[i].swap(0, Relaxed)), std::array::from_fn(|i| WHY[i].swap(0, Relaxed)))
    }

    /// A list: a run before any pass is not one the rule is about; after a
    /// pass, a run is known only if every dispatch of it is; reads of
    /// buffers anywhere do not count against it; the list's end ends the
    /// last run.
    #[test]
    fn a_run_is_known_only_if_every_dispatch_of_it_is() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _ = (taken(), taken_by_barriers());
        let known = Access { buf_writes: vec![(16, 32)], ..Access::default() };
        let mut reads_buffers = Access { tex_writes: vec![7], ..Access::default() };
        reads_buffers.unknown[BUF_R] = true;
        reads_buffers.causes = cause::MEMORY;
        let mut by_heap = Access::default();
        by_heap.unknown[TEX_R] = true;
        by_heap.causes = cause::HEAP;
        let mut marks = Access::default();
        marks.guessed[BUF_W] = true;
        marks.unknown[TEX_W] = true;
        marks.causes = cause::VIEW_MARKS | cause::INDEXED_RANGE;
        {
            let mut runs = Runs::default();
            // Before the list's first pass.
            runs.dispatch(&by_heap, 10, false, 1, false);
            runs.pass(std::iter::empty(), false);
            // Known: two dispatches, one of them reading buffers anywhere.
            runs.dispatch(&known, 10, false, 1, false);
            runs.dispatch(&reads_buffers, 10, false, 1, false);
            runs.pass(std::iter::empty(), false);
            // One dispatch of three reads a texture anywhere.
            runs.dispatch(&known, 10, false, 1, false);
            runs.dispatch(&by_heap, 10, false, 1, false);
            runs.dispatch(&known, 10, false, 1, false);
            runs.pass(std::iter::empty(), false);
            // Two passes with nothing between; then a run to the list's end that fails two columns.
            runs.pass(std::iter::empty(), false);
            runs.dispatch(&marks, 10, false, 1, false);
        }
        let (c, why) = taken();
        assert_eq!((c[n::RUNS], c[n::DISPATCHES]), (4, 7));
        assert_eq!((c[n::AFTER], c[n::AFTER_DISPATCHES]), (3, 6));
        assert_eq!((c[n::KNOWN], c[n::KNOWN_DISPATCHES], c[n::KNOWN_WRITES_BUF], c[n::KNOWN_WRITES_TEX]), (1, 2, 1, 1));
        assert_eq!((c[n::TEX_READ], c[n::BUF_WRITE], c[n::TEX_WRITE]), (1, 1, 1));
        assert_eq!(c[n::NS], 70);
        // (The known run's cause, title memory, is not counted: it is not a failing run.)
        assert_eq!(why, [0, 0, 1, 0, 0, 1, 1, 0, 0]);
        let line = words(c, why, 2.0);
        assert!(line.contains("of them after a pass of their list 1.5 (3 dispatches); of those with all they write known and no texture read anywhere 0.50"), "{line}");
        assert!(line.contains("their causes, a run in each it has: the heap by index 0.5, view marks 0.5, a table range by index 0.5; the collector"), "{line}");
        let _ = taken_by_barriers();
    }

    /// The four classes by the title's barriers between the series and
    /// the run; a barrier before the series' first pass is not between; a
    /// target is named by its resource or by a resource of the same Metal
    /// texture; a barrier inside a run cuts it.
    #[test]
    fn a_run_is_classed_by_the_titles_barriers_since_its_series_began() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _ = (taken(), taken_by_barriers());
        // (What the other test's runs left of the pool's count and the pipelines' is put out.)
        let _ = (FREE_POOLED[0].swap(0, Relaxed), FREE_POOLED[1].swap(0, Relaxed));
        FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let known = Access::default();
        // (A resource's Metal texture: 77 is another resource of target 6's texture.)
        let texture = |res: usize| if res == 77 { 600 } else { 0 };
        {
            let mut runs = Runs::default();
            // A: no barrier at all.
            runs.pass([(1, 100), (2, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
            // B: a barrier that names another resource; then one inside the run that names the target.
            // (A target of this series is in the pool.)
            runs.pass([(3, 300)].into_iter(), true);
            runs.barrier(false, &[9], texture);
            runs.dispatch(&known, 0, false, 7, false);
            runs.dispatch(&known, 0, false, 7, false);
            runs.barrier(false, &[3], texture);
            runs.dispatch(&known, 0, false, 7, false);
            // C: a barrier with no resource.
            runs.pass([(4, 400)].into_iter(), true);
            runs.barrier(true, &[], texture);
            runs.dispatch(&known, 0, false, 7, false);
            // D: the barrier that names its target came before the series' first pass: not between. Clears owed.
            runs.barrier(false, &[5], texture);
            // (And a texture this run names is in the pool; another pipeline's dispatch.)
            runs.pass([(5, 500)].into_iter(), false);
            runs.dispatch(&known, 0, true, 9, true);
            // E: a barrier that names another resource of the target's texture.
            runs.pass([(6, 600)].into_iter(), false);
            runs.barrier(false, &[77], texture);
            runs.dispatch(&known, 0, false, 7, false);
        }
        let c = taken_by_barriers();
        assert_eq!(c[..8], [2, 2, 1, 3, 1, 1, 1, 1], "runs and dispatches by class");
        assert_eq!(c[8..12], [3, 1, 2, 1], "known too; cut and the dispatches before; clears owed");
        assert_eq!(c[12..], [2, 1, 1, 1], "the same here if every run ended the series");
        let line = barrier_words(c, 1.0);
        assert!(line.contains("none 2.00 (2.0), only named ones and none a target of the series 1.00 (3.0)"), "{line}");
        assert!(line.contains("with all known too 3.00, cut inside by such a barrier 1.00 (2.0 dispatches before the cut), begun with clears owed 1.00; the four"), "{line}");
        assert!(line.ends_with("(runs): 2.00, 1.00, 1.00, 1.00"), "{line}");
        // Of the first two kinds, touching the pool: D (its run) of the first, B (its series) of the second; C
        // is of neither kind. Their dispatches by pipeline: A 1 and B 3 of pipeline 7, D 1 of pipeline 9.
        let pooled = [FREE_POOLED[0].swap(0, Relaxed), FREE_POOLED[1].swap(0, Relaxed)];
        let pipelines = std::mem::take(&mut *FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner()));
        assert_eq!(pooled, [1, 1]);
        let line = free_words(pooled, pipelines, 1.0);
        assert!(line.contains("of the first kind 1.00, of the second 1.00"), "{line}");
        assert!(line.ends_with("dispatches a frame): 0x7 4.0, 0x9 1.0"), "{line}");
        let _ = taken();
    }

    /// A review's example: pass 1, a run let go, a barrier on pass 1's
    /// target, pass 2, a run that reads that target. The first run did not
    /// wait for the shared fence, so pass 1 is still of the series: the
    /// barrier stands between the series and the second run, which is not
    /// let go. (With every run ending the series it would be: the count
    /// beside says so.) A run that is not let go, or one cut inside, ends
    /// the series; a named barrier after a run let go, not on a target,
    /// does not count against the next.
    #[test]
    fn a_run_let_go_leaves_the_series_before_it_standing() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _ = (taken(), taken_by_barriers());
        let known = Access::default();
        let texture = |_: usize| 0;
        {
            let mut runs = Runs::default();
            runs.pass([(1, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
            runs.barrier(false, &[1], texture);
            runs.pass([(2, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
        }
        let c = taken_by_barriers();
        assert_eq!(c[..8], [1, 1, 0, 0, 0, 0, 1, 1], "the first is let go, the second meets the barrier on pass 1's target");
        assert_eq!(c[9..12], [0, 0, 0], "the barrier after the first run's last dispatch is no cut of it");
        assert_eq!(c[12..], [2, 0, 0, 0], "with every run ending the series, both would be let go");
        {
            let mut runs = Runs::default();
            // A run let go; a barrier after it that names another resource; a pass; a run: let go too.
            runs.pass([(1, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
            runs.barrier(false, &[9], texture);
            runs.pass([(2, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
            // A general barrier, a pass, a run: not let go, and it ends the series; the barrier on target 1
            // after it finds no series, and the run after the next pass is let go.
            runs.barrier(true, &[], texture);
            runs.pass([(3, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
            runs.barrier(false, &[1], texture);
            runs.pass([(4, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
            // A run cut inside by a barrier on its series' target ends the series as well.
            runs.pass([(5, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
            runs.barrier(false, &[4], texture);
            runs.dispatch(&known, 0, false, 7, false);
            runs.pass([(6, 0)].into_iter(), false);
            runs.dispatch(&known, 0, false, 7, false);
        }
        let c = taken_by_barriers();
        assert_eq!(c[..8], [5, 6, 0, 0, 1, 1, 0, 0], "runs and dispatches by class");
        assert_eq!(c[9..11], [1, 1], "one cut, one dispatch before it");
        let _ = taken();
        let _ = (FREE_POOLED[0].swap(0, Relaxed), FREE_POOLED[1].swap(0, Relaxed));
        FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}
