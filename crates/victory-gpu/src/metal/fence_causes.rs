//! mac (`VICTORY_METAL_FENCE_DEPS=causes`, off by default; log only): what
//! each of the title's dispatches after a pass would wait for, by cause, in
//! bits of the dispatch's command word; the bridge has the encoders' times
//! and works out what each cause costs (`fd_walk`).
//!
//! Beside `=check` ([`super::fence_deps`]): that one counts runs of
//! dispatches in the layer and has no times. This one keeps no accesses (the
//! collector does not run) and says, for each dispatch, at which steps the
//! rule would let it run beside the shading of the passes before it.
//!
//! What may stand between the passes and a dispatch, from the mildest: the
//! steps. At step k everything up to k is taken to be no reason to wait:
//! 0. [`NOTHING`]: the title put nothing between;
//! 1. [`QUIET`]: barriers whose sync before has no part of a pass's work
//!    ([`Before::Quiet`]);
//! 2. [`NAMED`]: barriers that name resources, none a target, with a pass's
//!    work before, or not told;
//! 3. [`GENERAL`]: the same of barriers that name no resource;
//! 4. [`COMMAND`]: another command of the title's that orders work;
//! 5. [`TARGET`]: a barrier that names a target.
//!
//! None of it is leave to let anything go: a rule by the title's syncs lost
//! needed barriers on 10 December (`crate::barrier_classes`). It is the size
//! of what each cause holds.
//!
//! **The series is each step's own.** The passes a dispatch would run beside
//! are those since the last dispatch that waited for the shared fence, and
//! which one waited depends on the step. (Pass 1, a general barrier, run 1,
//! pass 2, run 2: at step 0 run 1 waits, and run 2 has nothing after pass 2.
//! At step 3 run 1 is let go, so pass 1 may still shade under run 2 and the
//! barrier after it is run 2's too.) So a dispatch let go at one step may be
//! held at a later one, and the bits are a mask, not a class.
//!
//! **A list's start.** What was recorded before the list is not seen. It is
//! taken for a pass not known: barriers before the list's first pass count,
//! and a dispatch whose series reaches back to the start says so
//! ([`Stream::RUN_START_SHIFT`]), as a barrier at the end of the list before
//! would be missed. A dispatch before any pass of its list is never let go.
//!
//! **Clears.** The title's clear of a target is recorded later, in a pass of
//! its own before the next dispatch, or in the next pass. Its target is of
//! the series from the title's call on, so that a barrier after the call is
//! after it. A dispatch right after a pass of such clears alone says so
//! ([`Stream::RUN_AFTER_CLEARS_BIT`]).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::Stream;
use super::fence_deps::{Place, is_target};
use crate::barrier_classes::{Before, Records};

/// Whether `VICTORY_METAL_FENCE_DEPS=causes` is set.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_METAL_FENCE_DEPS").is_ok_and(|v| v.trim() == "causes");
        if on {
            tracing::info!(
                "VICTORY_METAL_FENCE_DEPS=causes: each of the title's dispatches says what the title put between it and the passes \
                 before it (log only: every encoder waits as it does without the switch)"
            );
        }
        on
    })
}

pub(crate) const NOTHING: u8 = 0;
pub(crate) const QUIET: u8 = 1;
pub(crate) const NAMED: u8 = 2;
pub(crate) const GENERAL: u8 = 3;
pub(crate) const COMMAND: u8 = 4;
pub(crate) const TARGET: u8 = 5;
pub(crate) const STEPS: usize = 6;

/// A dispatch's count by step, all dispatches, and records by sync.
static LET_GO: [AtomicU64; STEPS] = [const { AtomicU64::new(0) }; STEPS];
static DISPATCHES: AtomicU64 = AtomicU64::new(0);
static RECORDS: [[AtomicU64; 5]; 2] = [const { [const { AtomicU64::new(0) }; 5] }; 2];

/// One step's series: the passes since the last dispatch that waited at it.
#[derive(Clone, Copy, Debug)]
struct Step {
    /// There is one (a pass was begun, or the list's start stands for one).
    standing: bool,
    /// It reaches back to the list's start.
    from_start: bool,
    /// Its first target in [`Causes::targets`].
    from: usize,
    /// The strictest of what the title put after its first pass.
    between: u8,
}

/// A list's dispatches and what stands between them and its passes.
#[derive(Debug)]
pub(crate) struct Causes {
    /// A pass or a clear was recorded in the list.
    passed: bool,
    /// The targets of the passes, in their order: a step's series is the end
    /// of it.
    targets: Vec<(usize, Place)>,
    steps: [Step; STEPS],
    /// A pass of clears alone was recorded since the last dispatch or pass.
    after_clears: bool,
}

impl Default for Causes {
    /// At a list's start.
    fn default() -> Causes {
        let step = Step { standing: true, from_start: true, from: 0, between: NOTHING };
        Causes { passed: false, targets: Vec::new(), steps: [step; STEPS], after_clears: false }
    }
}

impl Causes {
    /// A barrier call of the title's: the resources it names, its records.
    /// `place`: where a resource is.
    pub(crate) fn barrier(&mut self, named: &[usize], records: &Records, place: impl Fn(usize) -> Place) {
        for (all, new) in RECORDS.iter().flatten().zip(records.iter().flatten()) {
            all.fetch_add(u64::from(*new), Relaxed);
        }
        if !self.steps.iter().any(|s| s.standing) {
            return;
        }
        let class = |of: &[u32; 5], with_draw: u8| {
            if of.iter().enumerate().any(|(kind, &n)| n != 0 && kind != Before::Quiet as usize) {
                with_draw
            } else if of[Before::Quiet as usize] != 0 {
                QUIET
            } else {
                NOTHING
            }
        };
        let class = class(&records[0], NAMED).max(class(&records[1], GENERAL));
        // (The newest target named: a step whose series has it has one.)
        let newest = named
            .iter()
            .filter_map(|&res| {
                let of = place(res);
                self.targets.iter().rposition(|&(target, at)| is_target(res, of, target, at))
            })
            .max();
        for step in self.steps.iter_mut().filter(|s| s.standing) {
            let class = if newest.is_some_and(|at| at >= step.from) { TARGET } else { class };
            step.between = step.between.max(class);
        }
    }

    /// Another command of the title's that orders work.
    pub(crate) fn command(&mut self) {
        for step in self.steps.iter_mut().filter(|s| s.standing) {
            step.between = step.between.max(COMMAND);
        }
    }

    /// A pass begins, with these targets (it may have none).
    pub(crate) fn pass(&mut self, targets: impl Iterator<Item = (usize, Place)>) {
        self.after_clears = false;
        self.drawn(targets);
    }

    /// The title clears a target out of a pass: a pass of its own as far as
    /// the order goes, whenever it is recorded.
    pub(crate) fn clear(&mut self, target: (usize, Place)) {
        self.drawn(std::iter::once(target));
    }

    /// A pass of clears put off, and of nothing else, is recorded.
    pub(crate) fn clears_recorded(&mut self) {
        self.after_clears = true;
    }

    fn drawn(&mut self, targets: impl Iterator<Item = (usize, Place)>) {
        self.passed = true;
        if self.steps.iter().all(|s| !s.standing) {
            self.targets.clear();
        }
        let from = self.targets.len();
        for step in self.steps.iter_mut().filter(|s| !s.standing) {
            *step = Step { standing: true, from_start: false, from, between: NOTHING };
        }
        self.targets.extend(targets);
    }

    /// A dispatch is recorded: the bits of its command word.
    pub(crate) fn dispatch(&mut self) -> u64 {
        DISPATCHES.fetch_add(1, Relaxed);
        let mut bits = Stream::RUN_TOLD_BIT;
        if std::mem::take(&mut self.after_clears) {
            bits |= Stream::RUN_AFTER_CLEARS_BIT;
        }
        for (k, step) in self.steps.iter_mut().enumerate() {
            if self.passed && step.standing && usize::from(step.between) <= k {
                bits |= 1 << (Stream::RUN_STEPS_SHIFT + k as u32);
                bits |= u64::from(step.from_start) << (Stream::RUN_START_SHIFT + k as u32);
                LET_GO[k].fetch_add(1, Relaxed);
            } else {
                // It waits for everything before it: the series ends.
                step.standing = false;
            }
        }
        bits
    }
}

/// The line since the last one, for `frames` frames.
pub(crate) fn line(frames: f64) -> Option<String> {
    if !on() || frames <= 0.0 {
        return None;
    }
    let take = |n: &AtomicU64| n.swap(0, Relaxed) as f64 / frames;
    let records = |of: &[AtomicU64; 5]| {
        let [quiet, draw, all, unknown, indirect] = std::array::from_fn(|i| take(&of[i]));
        format!(
            "none of a pass's work {quiet:.1}, a part of it {draw:.1}, everything {all:.1}, not told {unknown:.1}, indirect arguments {indirect:.1}"
        )
    };
    let steps: Vec<String> = LET_GO.iter().map(|n| format!("{:.1}", take(n))).collect();
    Some(format!(
        "fence deps causes (VICTORY_METAL_FENCE_DEPS=causes; a frame): the title's dispatches {:.1}, of them let go if no reason to wait is \
         nothing between, and besides barriers with none of a pass's work before, named ones, general ones, other commands, ones that name a \
         target: {}; barrier records by the sync before, those that name a resource: {}; those that name none: {} (all but the first kind are \
         taken to have drawing before; the milliseconds are in the bridge's \"fence causes\" line)",
        take(&DISPATCHES),
        steps.join(", "),
        records(&RECORDS[0]),
        records(&RECORDS[1]),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(res: usize) -> (usize, Place) {
        (res, Place::default())
    }

    /// One record of a kind, naming a resource or none.
    fn record(named: bool, before: Before) -> Records {
        let mut records = Records::default();
        records[usize::from(!named)][before as usize] = 1;
        records
    }

    /// `n` names resource n with drawing before; "general", "quiet" none.
    fn named(c: &mut Causes, res: usize) {
        c.barrier(&[res], &record(true, Before::Draw), |_| Place::default());
    }
    fn general(c: &mut Causes) {
        c.barrier(&[], &record(false, Before::Draw), |_| Place::default());
    }
    fn quiet(c: &mut Causes) {
        c.barrier(&[], &record(false, Before::Quiet), |_| Place::default());
    }

    /// The steps that let the dispatch go, and those of them whose series
    /// reaches the list's start.
    fn steps(bits: u64) -> (u64, u64) {
        assert_ne!(bits & Stream::RUN_TOLD_BIT, 0);
        ((bits >> Stream::RUN_STEPS_SHIFT) & 0x3f, (bits >> Stream::RUN_START_SHIFT) & 0x3f)
    }

    /// A list past its start: a pass and a dispatch before which nothing is
    /// let go, so that every series begins with the next pass.
    fn begun() -> Causes {
        let mut c = Causes::default();
        assert_eq!(steps(c.dispatch()), (0, 0), "before any pass of its list a dispatch waits");
        c
    }

    #[test]
    fn a_dispatch_is_let_go_from_the_step_of_the_strictest_between() {
        let after = |what: &dyn Fn(&mut Causes)| {
            let mut c = begun();
            c.pass([at(1), at(2)].into_iter());
            what(&mut c);
            steps(c.dispatch())
        };
        assert_eq!(after(&|_| {}), (0b11_1111, 0));
        assert_eq!(after(&quiet), (0b11_1110, 0));
        assert_eq!(after(&|c| named(c, 9)), (0b11_1100, 0));
        assert_eq!(after(&general), (0b11_1000, 0));
        assert_eq!(after(&Causes::command), (0b11_0000, 0));
        assert_eq!(after(&|c| named(c, 2)), (0b10_0000, 0));
        assert_eq!(after(&|c| { named(c, 1); quiet(c); }), (0b10_0000, 0), "the strictest holds");
        // What is not told, everything, and indirect arguments are drawing before; a target is one whatever the sync.
        for before in [Before::All, Before::Unknown, Before::Indirect] {
            assert_eq!(after(&|c| c.barrier(&[9], &record(true, before), |_| Place::default())), (0b11_1100, 0), "{before:?}");
        }
        assert_eq!(after(&|c| c.barrier(&[9], &record(true, Before::Quiet), |_| Place::default())), (0b11_1110, 0));
        assert_eq!(after(&|c| c.barrier(&[1], &record(true, Before::Quiet), |_| Place::default())), (0b10_0000, 0));
    }

    /// A barrier inside a run holds what follows it, not what is before; and
    /// after a dispatch that waited, nothing is let go until the next pass.
    #[test]
    fn a_barrier_inside_a_run_holds_the_dispatches_after_it() {
        let mut c = begun();
        c.pass([at(1)].into_iter());
        assert_eq!(steps(c.dispatch()), (0b11_1111, 0));
        general(&mut c);
        assert_eq!(steps(c.dispatch()), (0b11_1000, 0));
        assert_eq!(steps(c.dispatch()), (0b11_1000, 0), "steps 0 to 2 waited, and there is no pass since");
        c.pass([at(1)].into_iter());
        assert_eq!(steps(c.dispatch()), (0b11_1111, 0));
    }

    /// Pass 1, a barrier, run 1, pass 2, run 2: at the steps that let run 1
    /// go, the barrier after pass 1 is run 2's too.
    #[test]
    fn a_step_that_lets_a_run_go_carries_its_series_on() {
        let mut c = begun();
        c.pass([at(1)].into_iter());
        general(&mut c);
        assert_eq!(steps(c.dispatch()), (0b11_1000, 0));
        c.pass([at(2)].into_iter());
        assert_eq!(steps(c.dispatch()), (0b11_1111, 0), "nothing after pass 2, and at step 3 a general barrier is no reason");
        // A barrier on pass 1's target: a target only where pass 1 is still of the series.
        let mut c = begun();
        c.pass([at(1)].into_iter());
        general(&mut c);
        c.dispatch();
        c.pass([at(2)].into_iter());
        named(&mut c, 1);
        assert_eq!(steps(c.dispatch()), (0b10_0100, 0), "let go at step 2, held at 3 and 4: not in order");
    }

    #[test]
    fn a_barrier_before_the_lists_first_pass_counts_and_the_start_is_said() {
        let mut c = Causes::default();
        named(&mut c, 7);
        c.pass([at(1)].into_iter());
        assert_eq!(steps(c.dispatch()), (0b11_1100, 0b11_1100));
        // The steps that waited have a series of the list's own now; the others still reach the start.
        c.pass([at(2)].into_iter());
        assert_eq!(steps(c.dispatch()), (0b11_1111, 0b11_1100));
    }

    #[test]
    fn a_pass_without_targets_is_a_pass() {
        let mut c = begun();
        c.pass(std::iter::empty());
        general(&mut c);
        assert_eq!(steps(c.dispatch()), (0b11_1000, 0));
        c.pass(std::iter::empty());
        c.command();
        assert_eq!(steps(c.dispatch()), (0b11_0000, 0));
    }

    /// The title clears, puts a barrier on the target, dispatches; the clear
    /// is recorded right before the dispatch.
    #[test]
    fn a_clears_target_is_of_the_series_from_the_titles_call() {
        let mut c = begun();
        c.clear(at(3));
        named(&mut c, 3);
        c.clears_recorded();
        let bits = c.dispatch();
        assert_eq!(steps(bits), (0b10_0000, 0));
        assert_ne!(bits & Stream::RUN_AFTER_CLEARS_BIT, 0);
        assert_eq!(c.dispatch() & Stream::RUN_AFTER_CLEARS_BIT, 0, "said once");
        // A clear between two runs keeps what stood before it.
        let mut c = begun();
        c.pass([at(1)].into_iter());
        c.dispatch();
        general(&mut c);
        c.clear(at(3));
        c.clears_recorded();
        assert_eq!(steps(c.dispatch()), (0b11_1000, 0));
        // A real pass after the clears: the dispatch is after that.
        c.clears_recorded();
        c.pass([at(1)].into_iter());
        assert_eq!(c.dispatch() & Stream::RUN_AFTER_CLEARS_BIT, 0);
    }
}
