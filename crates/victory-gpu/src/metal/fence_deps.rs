//! mac (`VICTORY_METAL_FENCE_DEPS=check`, off by default; log only): how
//! much of the title's compute the rule of "fences by dependencies" could
//! let go, counted by runs of dispatches.
//!
//! The rule (a review's specification of 21 December, direction 1) lets
//! the title's compute that follows passes run beside those passes'
//! shading where the two do not depend on each other. The bridge's count
//! (`=count`) is the ceiling with no knowledge: every such encoder let go.
//!
//! A run: the dispatches of one list between two passes (or to the list's
//! end). The runs with a pass before them in their list are the ones the
//! rule is about. Two counts of them.
//!
//! **What is known of the run** (the access collector,
//! `Recording::wave_dry_dispatch`): the runs whose every dispatch has all
//! its writes known and reads no texture it cannot name; the rest by what
//! was not known and why. (The run of 22 December: none at all.)
//!
//! **What the title itself said** (a manager's rule of 22 December): the
//! title's own commands between the series of passes before the run and
//! the run. The series: the passes since the last run that would have
//! waited for the shared fence. Every run is in one of four classes:
//! - nothing between: no barrier and no other command of the title's that
//!   orders work. Only this one is let go;
//! - barriers that name resources, none a target of the series. Not let
//!   go: such a barrier says the series used the resource and what follows
//!   uses it otherwise (those among them with a record into a writing
//!   access are counted apart);
//! - a barrier that names no resource (a global one, a record with a null
//!   resource, a group of a kind not known), or another command of the
//!   title's that orders work: the console's pipeline sync, a wait or a
//!   write of a value in memory, a copy, an unordered clear;
//! - a barrier that names a target of the series: its resource, a
//!   resource of the same Metal texture, or one whose memory overlaps the
//!   target's (the render targets' pool places several resources in one
//!   memory); a resource of the pool whose memory is not known counts as a
//!   target.
//!
//! A run of the first class that no such command cuts leaves the series
//! standing (it would not have waited for the shared fence, so the passes
//! before it may still shade): the next passes are added, and a command
//! after the run's last dispatch stands between the series and the next
//! run. Any other run ends the series.
//!
//! The first class by three signs of the programs, which need no collector
//! (a doubt of 22 December: reads of memory by address and reads through
//! unordered views have no state, so the title may order nothing between
//! them and a later write):
//! - the run may write a buffer (a program of it has a buffer's unordered
//!   view, root unordered views, view marks, or unordered views by index);
//! - a program of the series' draws reads memory by address, or takes
//!   views by an index it computes;
//! - a program of the series' draws takes an unordered view.
//! "Clean": no program of the series takes an unordered view, and not both
//! of the first two.
//!
//! What this does not see: lists' borders (a list's first run before any
//! pass of it is not counted "after a pass"); passes merged later; clears
//! put off (a run begun with clears owed is counted apart); stub methods
//! of the list other than the ones told to it ([`Runs::stub`]).

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};

use super::barrier_stats::{Access, BUF_W, TEX_R, TEX_W};

/// Whether `VICTORY_METAL_FENCE_DEPS=check` is set.
pub(crate) fn check() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_METAL_FENCE_DEPS").is_ok_and(|v| v.trim() == "check");
        if on {
            tracing::info!(
                "VICTORY_METAL_FENCE_DEPS=check: the title's compute is counted by runs of dispatches between passes: what is known of \
                 them, and what the title's own barriers and commands say (log only: every encoder waits as it does without the switch)"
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
    /// The collector's nanoseconds.
    pub(super) const NS: usize = 9;
    /// By the title's commands, four classes: runs and dispatches each (8 numbers from here).
    pub(super) const CLASS: usize = 10;
    /// Of the second class: with a record into a writing access.
    pub(super) const NAMED_INTO_WRITE: usize = 18;
    /// Of the first class: cut inside (runs, dispatches before the cut); begun with clears owed; known too.
    pub(super) const FREE_CUT: usize = 19;
    pub(super) const FREE_CUT_BEFORE: usize = 20;
    pub(super) const FREE_CLEARS_OWED: usize = 21;
    pub(super) const FREE_KNOWN: usize = 22;
    /// Of the first class, by the three signs: the run may write a buffer; the series reads by address or by
    /// index; the series takes an unordered view; clean (runs, dispatches).
    pub(super) const FREE_WRITES_BUF: usize = 23;
    pub(super) const FREE_SERIES_READS: usize = 24;
    pub(super) const FREE_SERIES_UNORDERED: usize = 25;
    pub(super) const FREE_CLEAN: usize = 26;
    pub(super) const FREE_CLEAN_DISPATCHES: usize = 27;
    /// The four classes if every run ended the series before it (runs; 4 numbers from here).
    pub(super) const SHORT: usize = 28;
    /// Barrier records of the title's that name no resource, in all; of them the global ones whose sync
    /// before has no part of a pass's work in it (a count alone: the rule takes every one for a dependence).
    pub(super) const UNNAMED: usize = 32;
    pub(super) const GLOBAL_NOT_RENDER: usize = 33;
    pub(super) const COUNT: usize = 34;
}
static N: [AtomicU64; n::COUNT] = [const { AtomicU64::new(0) }; n::COUNT];
/// Runs after a pass that are not known, by the causes of their unknown accesses (a run in every cause it has).
static WHY: [AtomicU64; CAUSES] = [const { AtomicU64::new(0) }; CAUSES];
/// The dispatches of the first class's runs by pipeline (the bridge's handle): all, and those of clean runs.
static FREE_PIPELINES: Mutex<Vec<(u64, u64, u64)>> = Mutex::new(Vec::new());
/// The title's other commands that order work, met while a series stood, by the list's method slot.
static COMMANDS: Mutex<Vec<(u16, u64)>> = Mutex::new(Vec::new());
/// Stub methods of the list called between the series and a run of the first class, by slot.
static FREE_STUBS: Mutex<Vec<(u16, u64)>> = Mutex::new(Vec::new());

fn add(n: usize, by: u64) {
    N[n].fetch_add(by, Relaxed);
}

fn tally<K: PartialEq + Copy>(all: &Mutex<Vec<(K, u64)>>, key: K, by: u64) {
    let mut all = all.lock().unwrap_or_else(|e| e.into_inner());
    match all.iter_mut().find(|(k, _)| *k == key) {
        Some((_, n)) => *n += by,
        None => all.push((key, by)),
    }
}

/// What stands between a series and a run (bits).
mod b {
    pub(super) const NAMED: u8 = 1;
    pub(super) const GENERAL: u8 = 2;
    pub(super) const TARGET: u8 = 4;
    /// With `NAMED`: a record into a writing access (a count alone).
    pub(super) const WRITE: u8 = 8;
}

/// The class of what stood between: 0 nothing, 1 named and no target, 2 general, 3 a target.
fn class_of(between: u8) -> usize {
    if between & b::TARGET != 0 {
        3
    } else if between & b::GENERAL != 0 {
        2
    } else {
        usize::from(between & b::NAMED != 0)
    }
}

/// Signs of a series' draw programs ([`Runs::drawn`]).
pub(crate) mod sign {
    /// One reads title memory by address, or takes views by an index it computes.
    pub(crate) const READS_ANYWHERE: u8 = 1;
    /// One takes an unordered view.
    pub(crate) const UNORDERED: u8 = 2;
}

/// Where a resource is, for the comparison with the series' targets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Place {
    /// Its Metal texture (0: none known).
    pub(crate) texture: u64,
    /// The title memory it is in, start and end (none known: a buffer, a texture with no layout).
    pub(crate) memory: Option<(usize, usize)>,
    /// It is placed in the render targets' pool.
    pub(crate) pooled: bool,
}

/// A barrier call of the title's as the rule reads it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Barrier<'a> {
    /// The resources its records name.
    pub(crate) named: &'a [usize],
    /// Its records that name none: global ones, records with a null resource, groups of a kind not known.
    pub(crate) unnamed: u32,
    /// Of those, the global ones whose sync before has no part of a pass's work.
    pub(crate) global_not_render: u32,
    /// Whether a record that names a resource goes into a writing access.
    pub(crate) into_write: bool,
}

/// A list's run of dispatches going on, and the series of passes before it.
#[derive(Default)]
pub(crate) struct Runs {
    passed: bool,
    /// The run's dispatches; 0: none goes on.
    dispatches: u64,
    after: bool,
    /// What a dispatch of the run may read or write anywhere, or is guessed to (the collector's).
    anywhere: [bool; 4],
    causes: u32,
    /// The series' targets: the resource and where it is.
    series: Vec<(usize, Place)>,
    /// What stood between the series and the run ([`b`]'s bits).
    between: u8,
    /// Signs of the series' draw programs ([`sign`]'s bits).
    series_signs: u8,
    /// The run's dispatches when a command inside it cut it.
    cut: Option<u64>,
    /// Commands since the run's last dispatch ([`b`]'s bits).
    tail: u8,
    clears_owed: bool,
    /// A program of the run may write a buffer.
    writes_buffers: bool,
    /// The run's dispatches by pipeline.
    pipelines: Vec<(u64, u64)>,
    /// Stub methods called since the series began, by slot.
    stubs: Vec<(u16, u64)>,
    /// The series and what stood between as if every run ended the series (the count beside).
    short_series: Vec<(usize, Place)>,
    short_between: u8,
}

fn overlap(a: Option<(usize, usize)>, b: Option<(usize, usize)>) -> bool {
    matches!((a, b), (Some((a0, a1)), Some((b0, b1))) if a0 < b1 && b0 < a1)
}

/// Whether a resource at `place` is the target `target` at `at`, as far as can be told: the same
/// resource, the same Metal texture, memory that overlaps; or either is of the pool with its memory
/// not known (then it may be).
pub(super) fn is_target(res: usize, place: Place, target: usize, at: Place) -> bool {
    res == target
        || (place.texture != 0 && place.texture == at.texture)
        || overlap(place.memory, at.memory)
        || (place.pooled && at.pooled && (place.memory.is_none() || at.memory.is_none()))
}

impl Runs {
    /// A barrier call of the title's is recorded. `place`: where a resource is.
    pub(crate) fn barrier(&mut self, barrier: &Barrier, place: impl Fn(usize) -> Place) {
        add(n::UNNAMED, u64::from(barrier.unnamed));
        add(n::GLOBAL_NOT_RENDER, u64::from(barrier.global_not_render));
        let general = barrier.unnamed != 0;
        let bits = |series: &[(usize, Place)]| {
            let mut bits = if general { b::GENERAL } else { 0 };
            if !barrier.named.is_empty() {
                let target = barrier.named.iter().any(|&res| {
                    let of = place(res);
                    series.iter().any(|&(target, at)| is_target(res, of, target, at))
                });
                bits |= if target { b::TARGET } else { b::NAMED };
                if barrier.into_write {
                    bits |= b::WRITE;
                }
            }
            bits
        };
        // The count with the series ended by every run (see `end`).
        if !self.short_series.is_empty() && self.dispatches == 0 {
            self.short_between |= bits(&self.short_series);
        }
        if self.series.is_empty() {
            return;
        }
        let bits = bits(&self.series);
        self.met(bits);
    }

    /// Another command of the title's that orders work is recorded (the
    /// list's method `slot`): as a barrier that names no resource.
    pub(crate) fn command(&mut self, slot: u16) {
        if !self.short_series.is_empty() && self.dispatches == 0 {
            self.short_between |= b::GENERAL;
        }
        if self.series.is_empty() {
            return;
        }
        tally(&COMMANDS, slot, 1);
        self.met(b::GENERAL);
    }

    /// A stub method of the list (one that records nothing) is called, slot `slot`.
    pub(crate) fn stub(&mut self, slot: u16) {
        if !self.series.is_empty() && self.dispatches == 0 {
            match self.stubs.iter_mut().find(|(s, _)| *s == slot) {
                Some((_, n)) => *n += 1,
                None => self.stubs.push((slot, 1)),
            }
        }
    }

    /// Between the series and the run if no dispatch of a run has come;
    /// else after the run's last dispatch: inside the run if a dispatch
    /// follows (it cuts the run there), else between the series and the
    /// next run (`dispatch`, `end`).
    fn met(&mut self, bits: u8) {
        if self.dispatches == 0 {
            self.between |= bits;
        } else {
            self.tail |= bits;
        }
    }

    /// A program of a draw of the series' passes has these signs ([`sign`]).
    pub(crate) fn drawn(&mut self, signs: u8) {
        self.series_signs |= signs;
    }

    /// A dispatch is recorded. `acc`: its accesses and the nanoseconds the
    /// collector took for them (none where the collector does not run);
    /// `clears_owed`: clears put off are still to be recorded; `pipeline`:
    /// the dispatch's (the bridge's handle); `writes_buffers`: its program
    /// may write a buffer.
    pub(crate) fn dispatch(&mut self, acc: Option<(&Access, u64)>, clears_owed: bool, pipeline: u64, writes_buffers: bool) {
        if self.dispatches == 0 {
            self.after = self.passed;
            self.anywhere = [false; 4];
            self.causes = 0;
            self.cut = None;
            self.clears_owed = clears_owed;
            self.writes_buffers = false;
            self.pipelines.clear();
            self.tail = 0;
        }
        if std::mem::take(&mut self.tail) != 0 {
            // A command since the run's last dispatch: the run is cut before this one.
            self.cut.get_or_insert(self.dispatches);
        }
        self.writes_buffers |= writes_buffers;
        match self.pipelines.iter_mut().find(|(p, _)| *p == pipeline) {
            Some((_, n)) => *n += 1,
            None => self.pipelines.push((pipeline, 1)),
        }
        self.dispatches += 1;
        match acc {
            Some((acc, ns)) => {
                add(n::NS, ns);
                for i in 0..4 {
                    self.anywhere[i] |= acc.unknown[i] || acc.guessed[i];
                }
                self.causes |= acc.causes;
            }
            // (No collector: nothing is known of it.)
            None => self.anywhere = [true; 4],
        }
    }

    /// Whether the run going on would be let go as far as is told by now
    /// (the first class, not cut), and why not if not: for the switch that
    /// lets go. `strict`: only with the three signs clean.
    #[cfg(test)]
    pub(crate) fn lets_go(&self, strict: bool) -> Result<(), Kept> {
        if self.dispatches == 0 || !self.after {
            return Err(Kept::NoPassBefore);
        }
        match class_of(self.between) {
            1 => return Err(Kept::Named),
            2 => return Err(Kept::General),
            3 => return Err(Kept::Target),
            _ => {}
        }
        if self.cut.is_some() || self.tail != 0 {
            return Err(Kept::Cut);
        }
        if self.clears_owed {
            return Err(Kept::ClearsOwed);
        }
        if strict && !self.clean() {
            return Err(Kept::Signs);
        }
        Ok(())
    }

    fn clean(&self) -> bool {
        self.series_signs & sign::UNORDERED == 0 && !(self.writes_buffers && self.series_signs & sign::READS_ANYWHERE != 0)
    }

    /// A pass begins in the list, with these `targets` (resource, place):
    /// the run before it, if any, is over.
    pub(crate) fn pass(&mut self, targets: impl Iterator<Item = (usize, Place)>) {
        self.end();
        self.passed = true;
        if self.series.is_empty() {
            // (The series' first pass: what came before it is not between it and the run.)
            self.between = 0;
            self.series_signs = 0;
            self.stubs.clear();
        }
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
        add(n::RUNS, 1);
        add(n::DISPATCHES, dispatches);
        // The count with the series ended by every run, beside the one below (what carrying the series costs).
        let short = class_of(std::mem::take(&mut self.short_between));
        self.short_series.clear();
        let tail = std::mem::take(&mut self.tail);
        if !self.after {
            return;
        }
        add(n::AFTER, 1);
        add(n::AFTER_DISPATCHES, dispatches);
        add(n::SHORT + short, 1);
        let class = class_of(self.between);
        add(n::CLASS + 2 * class, 1);
        add(n::CLASS + 2 * class + 1, dispatches);
        if class == 1 && self.between & b::WRITE != 0 {
            add(n::NAMED_INTO_WRITE, 1);
        }
        let free = class == 0;
        let fails = [(TEX_R, n::TEX_READ), (BUF_W, n::BUF_WRITE), (TEX_W, n::TEX_WRITE)];
        let mut known = true;
        for (which, column) in fails {
            if self.anywhere[which] {
                known = false;
                add(column, 1);
            }
        }
        if known {
            add(n::KNOWN, 1);
            add(n::KNOWN_DISPATCHES, dispatches);
        } else {
            for (i, why) in WHY.iter().enumerate() {
                if self.causes & (1 << i) != 0 {
                    why.fetch_add(1, Relaxed);
                }
            }
        }
        if free {
            if let Some(before) = self.cut {
                add(n::FREE_CUT, 1);
                add(n::FREE_CUT_BEFORE, before);
            }
            add(n::FREE_CLEARS_OWED, u64::from(self.clears_owed));
            add(n::FREE_KNOWN, u64::from(known));
            add(n::FREE_WRITES_BUF, u64::from(self.writes_buffers));
            add(n::FREE_SERIES_READS, u64::from(self.series_signs & sign::READS_ANYWHERE != 0));
            add(n::FREE_SERIES_UNORDERED, u64::from(self.series_signs & sign::UNORDERED != 0));
            let clean = self.clean();
            if clean {
                add(n::FREE_CLEAN, 1);
                add(n::FREE_CLEAN_DISPATCHES, dispatches);
            }
            let mut all = FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner());
            for &(pipeline, n) in &self.pipelines {
                let of_clean = if clean { n } else { 0 };
                match all.iter_mut().find(|(p, _, _)| *p == pipeline) {
                    Some((_, sum, clean_sum)) => {
                        *sum += n;
                        *clean_sum += of_clean;
                    }
                    None => all.push((pipeline, n, of_clean)),
                }
            }
            drop(all);
            for &(slot, n) in &self.stubs {
                tally(&FREE_STUBS, slot, n);
            }
        }
        // A run of the first class that nothing cut would not have waited for the shared fence: the
        // shading of the passes before it may still go on while what follows is recorded. The series,
        // what stood between and its signs stay, the next passes are added, and what came after the
        // run's last dispatch stands between the series and the next run. (Else: pass 1, a run let go,
        // a barrier on pass 1's target, pass 2, a run that reads that target: the second run would be
        // counted "nothing between" and let go beside pass 1's shading.) Any other run waits for the
        // shared fence: the series ends with it.
        if free && self.cut.is_none() {
            self.between |= tail;
        } else {
            self.series.clear();
            self.between = 0;
            self.series_signs = 0;
            self.stubs.clear();
        }
    }
}

/// Why a run is not let go ([`Runs::lets_go`]).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kept {
    NoPassBefore,
    Named,
    General,
    Target,
    Cut,
    ClearsOwed,
    Signs,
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
    let take = |all: &Mutex<Vec<(u16, u64)>>| std::mem::take(&mut *all.lock().unwrap_or_else(|e| e.into_inner()));
    let pipelines = std::mem::take(&mut *FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner()));
    Some(words(c, why, pipelines, take(&COMMANDS), take(&FREE_STUBS), frames.max(1.0)))
}

fn by_slot(mut all: Vec<(u16, u64)>, frames: f64) -> String {
    all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    if all.is_empty() {
        return "none".to_owned();
    }
    all.iter().map(|&(slot, n)| format!("slot {slot} {:.2}", n as f64 / frames)).collect::<Vec<_>>().join(", ")
}

fn words(c: [u64; n::COUNT], why: [u64; CAUSES], mut pipelines: Vec<(u64, u64, u64)>, commands: Vec<(u16, u64)>, stubs: Vec<(u16, u64)>, frames: f64) -> String {
    let a = |i: usize| c[i] as f64 / frames;
    let causes: Vec<String> = why.iter().zip(CAUSE_NAMES).filter(|(n, _)| **n != 0).map(|(n, name)| format!("{name} {:.1}", *n as f64 / frames)).collect();
    pipelines.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
    let top: Vec<String> =
        pipelines.iter().take(10).map(|&(p, n, clean)| format!("{p:#x} {:.1} ({:.1} clean)", n as f64 / frames, clean as f64 / frames)).collect();
    format!(
        "fence deps check (VICTORY_METAL_FENCE_DEPS=check; a frame): runs of the title's compute dispatches between passes {:.1} ({:.0} \
         dispatches), of them after a pass of their list {:.1} ({:.0} dispatches); KNOWN: with all they write known and no texture read \
         anywhere {:.2} ({:.1} dispatches); not known, a run in every column it fails: reads a texture anywhere {:.1}, writes a buffer \
         anywhere {:.1}, writes a texture anywhere {:.1}; their causes, a run in each it has: {}; the collector {:.3} ms; BY THE TITLE'S \
         COMMANDS between the series of passes and the run, runs (dispatches): nothing {:.2} ({:.1}); barriers that name resources, none \
         a target of the series {:.2} ({:.1}), {:.2} of them with a record into a writing access; a barrier with no resource or another \
         command that orders work {:.2} ({:.1}); a barrier that names a target of the series {:.2} ({:.1}); OF THE FIRST: cut inside \
         {:.2} ({:.1} dispatches before the cut), begun with clears owed {:.2}, known too {:.2}; the run may write a buffer {:.2}, a \
         program of the series reads by address or by index {:.2}, one takes an unordered view {:.2}; clean by these three {:.2} ({:.1} \
         dispatches); their pipelines, the ten with the most dispatches (the bridge's handle as in \"gpu by pipeline\", dispatches, of \
         clean runs): {}; stub methods called between the series and such a run: {}; the four classes if every run ended the series \
         (runs): {:.2}, {:.2}, {:.2}, {:.2}; other commands met while a series stood: {}; barrier records with no resource {:.1}, of \
         them global ones whose sync before has no part of a pass {:.1}",
        a(n::RUNS),
        a(n::DISPATCHES),
        a(n::AFTER),
        a(n::AFTER_DISPATCHES),
        a(n::KNOWN),
        a(n::KNOWN_DISPATCHES),
        a(n::TEX_READ),
        a(n::BUF_WRITE),
        a(n::TEX_WRITE),
        if causes.is_empty() { "none".to_owned() } else { causes.join(", ") },
        c[n::NS] as f64 / 1e6 / frames,
        a(n::CLASS),
        a(n::CLASS + 1),
        a(n::CLASS + 2),
        a(n::CLASS + 3),
        a(n::NAMED_INTO_WRITE),
        a(n::CLASS + 4),
        a(n::CLASS + 5),
        a(n::CLASS + 6),
        a(n::CLASS + 7),
        a(n::FREE_CUT),
        a(n::FREE_CUT_BEFORE),
        a(n::FREE_CLEARS_OWED),
        a(n::FREE_KNOWN),
        a(n::FREE_WRITES_BUF),
        a(n::FREE_SERIES_READS),
        a(n::FREE_SERIES_UNORDERED),
        a(n::FREE_CLEAN),
        a(n::FREE_CLEAN_DISPATCHES),
        if top.is_empty() { "none".to_owned() } else { top.join(", ") },
        by_slot(stubs, frames),
        a(n::SHORT),
        a(n::SHORT + 1),
        a(n::SHORT + 2),
        a(n::SHORT + 3),
        by_slot(commands, frames),
        a(n::UNNAMED),
        a(n::GLOBAL_NOT_RENDER),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::barrier_stats::{BUF_R, cause};

    /// The counts are the process's: the tests that read them take turns.
    static TURN: Mutex<()> = Mutex::new(());

    struct Taken {
        c: [u64; n::COUNT],
        why: [u64; CAUSES],
        pipelines: Vec<(u64, u64, u64)>,
        commands: Vec<(u16, u64)>,
        stubs: Vec<(u16, u64)>,
    }

    fn taken() -> Taken {
        let take = |all: &Mutex<Vec<(u16, u64)>>| std::mem::take(&mut *all.lock().unwrap_or_else(|e| e.into_inner()));
        Taken {
            c: std::array::from_fn(|i| N[i].swap(0, Relaxed)),
            why: std::array::from_fn(|i| WHY[i].swap(0, Relaxed)),
            pipelines: std::mem::take(&mut *FREE_PIPELINES.lock().unwrap_or_else(|e| e.into_inner())),
            commands: take(&COMMANDS),
            stubs: take(&FREE_STUBS),
        }
    }

    fn classes(c: &[u64; n::COUNT]) -> [u64; 8] {
        std::array::from_fn(|i| c[n::CLASS + i])
    }

    fn target(res: usize) -> (usize, Place) {
        (res, Place::default())
    }

    fn named(named: &[usize]) -> Barrier<'_> {
        Barrier { named, ..Barrier::default() }
    }

    const GLOBAL: Barrier<'static> = Barrier { named: &[], unnamed: 1, global_not_render: 0, into_write: false };

    fn nowhere(_: usize) -> Place {
        Place::default()
    }

    /// A run before any pass is not one the rule is about; after a pass, a
    /// run is known only if every dispatch of it is; reads of buffers
    /// anywhere do not count against it; the list's end ends the last run;
    /// a dispatch with no collector is not known.
    #[test]
    fn a_run_is_known_only_if_every_dispatch_of_it_is() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _ = taken();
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
            runs.dispatch(Some((&by_heap, 10)), false, 1, false);
            runs.pass(std::iter::empty());
            // Known: two dispatches, one of them reading buffers anywhere.
            runs.dispatch(Some((&known, 10)), false, 1, false);
            runs.dispatch(Some((&reads_buffers, 10)), false, 1, false);
            runs.pass(std::iter::empty());
            // One dispatch of three reads a texture anywhere.
            runs.dispatch(Some((&known, 10)), false, 1, false);
            runs.dispatch(Some((&by_heap, 10)), false, 1, false);
            runs.dispatch(Some((&known, 10)), false, 1, false);
            runs.pass(std::iter::empty());
            // Two passes with nothing between; then a run to the list's end that fails two columns.
            runs.pass(std::iter::empty());
            runs.dispatch(Some((&marks, 10)), false, 1, false);
            runs.pass(std::iter::empty());
            // And one with no collector: all of it anywhere.
            runs.dispatch(None, false, 1, false);
        }
        let t = taken();
        let c = t.c;
        assert_eq!((c[n::RUNS], c[n::DISPATCHES]), (5, 8));
        assert_eq!((c[n::AFTER], c[n::AFTER_DISPATCHES]), (4, 7));
        assert_eq!((c[n::KNOWN], c[n::KNOWN_DISPATCHES]), (1, 2));
        assert_eq!((c[n::TEX_READ], c[n::BUF_WRITE], c[n::TEX_WRITE]), (2, 2, 2));
        assert_eq!(c[n::NS], 70);
        // (The known run's cause, title memory, is not counted: it is not a failing run.)
        assert_eq!(t.why, [0, 0, 1, 0, 0, 1, 1, 0, 0]);
        let line = words(c, t.why, t.pipelines, t.commands, t.stubs, 2.0);
        assert!(line.contains("of them after a pass of their list 2.0 (4 dispatches); KNOWN: with all they write known and no texture read anywhere 0.50"), "{line}");
        assert!(line.contains("their causes, a run in each it has: the heap by index 0.5, view marks 0.5, a table range by index 0.5; the collector"), "{line}");
    }

    /// The four classes by what the title recorded between the series and
    /// the run; what came before the series' first pass is not between; a
    /// named resource is a target by itself, by its Metal texture or by
    /// its memory; a global barrier beside named ones is general; another
    /// command that orders work is general; a command inside a run cuts it.
    #[test]
    fn a_run_is_classed_by_what_the_title_recorded_since_its_series_began() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _ = taken();
        // (77 is another resource of target 6's texture; 88 lies in memory that overlaps target 7's.)
        let place = |res: usize| match res {
            77 => Place { texture: 600, ..Place::default() },
            88 => Place { memory: Some((0x1800, 0x2800)), pooled: true, ..Place::default() },
            _ => Place::default(),
        };
        {
            let mut runs = Runs::default();
            // A: nothing between. A stub method is called between the series and it.
            runs.pass([target(1), target(2)].into_iter());
            runs.stub(99);
            runs.dispatch(None, false, 7, false);
            // B: a barrier that names another resource, into a writing access; then, inside the run, one
            // that names the target: the run is cut.
            runs.pass([target(3)].into_iter());
            runs.barrier(&Barrier { named: &[9], into_write: true, ..Barrier::default() }, place);
            runs.dispatch(None, false, 7, false);
            runs.dispatch(None, false, 7, false);
            runs.barrier(&named(&[3]), place);
            runs.dispatch(None, false, 7, false);
            // C: a global barrier, with a named record beside it.
            runs.pass([target(4)].into_iter());
            runs.barrier(&Barrier { named: &[9], unnamed: 2, global_not_render: 1, into_write: false }, place);
            runs.dispatch(None, false, 7, false);
            // D: the barrier that names its target came before the series' first pass: not between. Clears owed.
            runs.barrier(&named(&[5]), place);
            runs.pass([target(5)].into_iter());
            runs.dispatch(None, true, 9, false);
            // E: a barrier that names another resource of the target's texture.
            runs.pass([(6, Place { texture: 600, ..Place::default() })].into_iter());
            runs.barrier(&named(&[77]), place);
            runs.dispatch(None, false, 7, false);
            // F: a barrier that names a resource whose memory overlaps the target's.
            runs.pass([(7, Place { memory: Some((0x1000, 0x2000)), pooled: true, texture: 700 })].into_iter());
            runs.barrier(&named(&[88]), place);
            runs.dispatch(None, false, 7, false);
            // G: the console's pipeline sync between the series and the run.
            runs.pass([target(8)].into_iter());
            runs.command(129);
            runs.dispatch(None, false, 7, false);
        }
        let t = taken();
        let c = t.c;
        // A and D nothing; B named; C and G general; E and F a target.
        assert_eq!(classes(&c), [2, 2, 1, 3, 2, 2, 2, 2], "runs and dispatches by class");
        assert_eq!(c[n::NAMED_INTO_WRITE], 1);
        // (B is not of the first class any more: its cut is not counted there.)
        assert_eq!((c[n::FREE_CUT], c[n::FREE_CUT_BEFORE], c[n::FREE_CLEARS_OWED]), (0, 0, 1));
        assert_eq!((c[n::UNNAMED], c[n::GLOBAL_NOT_RENDER]), (2, 1));
        assert_eq!(t.commands, [(129, 1)]);
        assert_eq!(t.stubs, [(99, 1)]);
        let mut pipelines = t.pipelines.clone();
        pipelines.sort();
        assert_eq!(pipelines, [(7, 1, 1), (9, 1, 1)], "the first class's dispatches by pipeline, all of clean runs");
        assert_eq!([c[n::SHORT], c[n::SHORT + 1], c[n::SHORT + 2], c[n::SHORT + 3]], [2, 1, 2, 2]);
        let line = words(c, t.why, t.pipelines, t.commands, t.stubs, 1.0);
        assert!(line.contains("runs (dispatches): nothing 2.00 (2.0); barriers that name resources, none a target of the series 1.00 (3.0), 1.00 of them with a record into a writing access"), "{line}");
        assert!(line.contains("stub methods called between the series and such a run: slot 99 1.00;"), "{line}");
        assert!(line.contains("other commands met while a series stood: slot 129 1.00;"), "{line}");
        assert!(line.ends_with("barrier records with no resource 2.0, of them global ones whose sync before has no part of a pass 1.0"), "{line}");
    }

    /// A review's example: pass 1, a run let go, a barrier on pass 1's
    /// target, pass 2, a run that reads that target. The first run did not
    /// wait for the shared fence, so pass 1 is still of the series: the
    /// barrier stands between the series and the second run, which is not
    /// let go. (With every run ending the series it would be: the count
    /// beside says so.) A run that is not let go, or one cut inside, ends
    /// the series.
    #[test]
    fn a_run_let_go_leaves_the_series_before_it_standing() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _ = taken();
        {
            let mut runs = Runs::default();
            runs.pass([target(1)].into_iter());
            runs.dispatch(None, false, 7, false);
            runs.barrier(&named(&[1]), nowhere);
            runs.pass([target(2)].into_iter());
            runs.dispatch(None, false, 7, false);
        }
        let c = taken().c;
        assert_eq!(classes(&c), [1, 1, 0, 0, 0, 0, 1, 1], "the first is let go, the second meets the barrier on pass 1's target");
        assert_eq!((c[n::FREE_CUT], c[n::FREE_CUT_BEFORE]), (0, 0), "the barrier after the first run's last dispatch is no cut of it");
        assert_eq!([c[n::SHORT], c[n::SHORT + 1], c[n::SHORT + 2], c[n::SHORT + 3]], [2, 0, 0, 0], "with every run ending the series, both would be let go");
        {
            let mut runs = Runs::default();
            // A run let go; a pass; a run: let go too, its series both passes.
            runs.pass([target(1)].into_iter());
            runs.dispatch(None, false, 7, false);
            runs.pass([target(2)].into_iter());
            runs.dispatch(None, false, 7, false);
            // A global barrier after it, a pass, a run: not let go, and it ends the series; a barrier on
            // target 1 after it is dropped with the series, and the run after the next pass is let go.
            runs.barrier(&GLOBAL, nowhere);
            runs.pass([target(3)].into_iter());
            runs.dispatch(None, false, 7, false);
            runs.barrier(&named(&[1]), nowhere);
            runs.pass([target(4)].into_iter());
            runs.dispatch(None, false, 7, false);
            // A run cut inside by a barrier on its series' target ends the series as well.
            runs.pass([target(5)].into_iter());
            runs.dispatch(None, false, 7, false);
            runs.barrier(&named(&[4]), nowhere);
            runs.dispatch(None, false, 7, false);
            runs.pass([target(6)].into_iter());
            runs.dispatch(None, false, 7, false);
        }
        let c = taken().c;
        assert_eq!(classes(&c), [5, 6, 0, 0, 1, 1, 0, 0], "runs and dispatches by class");
        assert_eq!((c[n::FREE_CUT], c[n::FREE_CUT_BEFORE]), (1, 1), "one cut, one dispatch before it");
    }

    /// The first class by the three signs: a run that may write a buffer
    /// after a series with a program that reads by address is not clean;
    /// neither is any run after a series with a program that takes an
    /// unordered view; the signs stay with a series that a run let go left
    /// standing, and go with a series that ends. What the switch would let
    /// go says the same, and why not.
    #[test]
    fn the_first_class_is_clean_by_the_three_signs() {
        let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
        let _ = taken();
        {
            let mut runs = Runs::default();
            assert_eq!(runs.lets_go(false), Err(Kept::NoPassBefore));
            // A: the series reads by address; the run writes no buffer: clean.
            runs.pass([target(1)].into_iter());
            runs.drawn(sign::READS_ANYWHERE);
            runs.dispatch(None, false, 7, false);
            assert_eq!((runs.lets_go(false), runs.lets_go(true)), (Ok(()), Ok(())));
            // B: the series (still standing, with its sign) and a run that may write a buffer: not clean.
            runs.pass([target(2)].into_iter());
            runs.dispatch(None, false, 8, true);
            assert_eq!((runs.lets_go(false), runs.lets_go(true)), (Ok(()), Err(Kept::Signs)));
            // A global barrier ends that; C: a series with nothing of the kind, a run that may write a buffer: clean.
            runs.barrier(&GLOBAL, nowhere);
            runs.pass([target(3)].into_iter());
            runs.dispatch(None, false, 9, true);
            assert_eq!(runs.lets_go(true), Err(Kept::General));
            runs.pass([target(4)].into_iter());
            runs.dispatch(None, false, 9, true);
            assert_eq!(runs.lets_go(true), Ok(()));
            // D: a program of the series takes an unordered view: not clean, whatever the run.
            runs.pass([target(5)].into_iter());
            runs.drawn(sign::UNORDERED);
            runs.dispatch(None, false, 7, false);
            assert_eq!((runs.lets_go(false), runs.lets_go(true)), (Ok(()), Err(Kept::Signs)));
            // A barrier after a run's last dispatch: the run is not let go from there on.
            runs.barrier(&named(&[77]), nowhere);
            assert_eq!(runs.lets_go(false), Err(Kept::Cut));
        }
        let t = taken();
        let c = t.c;
        // Of the first class: A, B, the run after C's barrier's series ended (C itself is general), D.
        assert_eq!(classes(&c)[..2], [4, 4]);
        assert_eq!((c[n::FREE_WRITES_BUF], c[n::FREE_SERIES_READS], c[n::FREE_SERIES_UNORDERED]), (2, 2, 1));
        assert_eq!((c[n::FREE_CLEAN], c[n::FREE_CLEAN_DISPATCHES]), (2, 2));
        let mut pipelines = t.pipelines;
        pipelines.sort();
        assert_eq!(pipelines, [(7, 2, 1), (8, 1, 0), (9, 1, 1)]);
    }
}
