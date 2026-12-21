//! mac: `VICTORY_ARGS_STATS=1` (log only, off by default; step 0 of the
//! specification of 21 December for a draw's arguments): what
//! `Recording::arguments_into` does, counted and timed, for a line after the
//! frame summary. The profile of 20 December names the function alone (6.5
//! ms a frame over the title's recording threads) and none of its parts.
//!
//! Counted for every call: calls by kind (a draw's stage, a dispatch), root
//! views resolved and those of them `shadow::buffer_holding` looked up under
//! its lock, table entries asked of `needs_mirror` and those to be made, and
//! how often the call's table roots are those of the call before (the stage
//! before of the same draw) or of the same stage of the draw before with the
//! same program: what a memory between stages or draws could find. (The
//! roots compared are all the list's table roots, not only those the stage's
//! program reads.) Timed for every 64th call of a thread: the constants and
//! user data, the root views, the walk of the tables, and the making of
//! changed slots inside it, with the clock's own time taken off. A thread
//! adds its counts to the shared ones every 64 calls.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Whether the switch is on (read once; said once).
pub(super) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_ARGS_STATS").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("VICTORY_ARGS_STATS=1: a draw's arguments are counted and timed by part (the \"draw arguments\" line after the frame summary)");
        }
        on
    })
}

pub(super) const CONSTANTS: usize = 0;
pub(super) const VIEWS: usize = 1;
pub(super) const TABLES: usize = 2;
pub(super) const MIRROR: usize = 3;

const CALLS_DRAW: usize = 0;
const CALLS_COMPUTE: usize = 1;
const ROOT_VIEWS: usize = 2;
const HOLDING_MISSES: usize = 3;
const CHECKED: usize = 4;
const DIRTY: usize = 5;
const SAME_STAGE: usize = 6;
const SAME_DRAW: usize = 7;
const TIMED: usize = 8;
const PART_NS: usize = 9;
const CLOCKS: usize = PART_NS + 4;
/// `shadow::buffer_holding` calls answered from a buffer's range (`VICTORY_ARGS_LEAN=2`).
const RANGED: usize = CLOCKS + 1;
const COUNTS: usize = RANGED + 1;

static SHARED: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

#[derive(Clone, Copy)]
struct Own {
    counts: [u64; COUNTS],
    calls: u32,
    /// The call before: whether a dispatch, its stage, its table roots.
    before: (bool, usize, u64),
    /// By stage: the program and table roots of the last draw's call.
    by_stage: [(usize, u64); 4],
}

thread_local! {
    static OWN: std::cell::Cell<Own> = const { std::cell::Cell::new(Own { counts: [0; COUNTS], calls: 0, before: (true, 0, 0), by_stage: [(0, 0); 4] }) };
}

/// One call's counting; dropped at the call's end, however it ends.
pub(super) struct Probe {
    own: Own,
    timed: bool,
    misses_before: u64,
    ranged_before: u64,
}

/// A call begins: for a dispatch or stage `stage` of a draw, of the program
/// at `program`, with the list's table roots `tables` (each root's place
/// and handle). `None` without the switch.
pub(super) fn begin(compute: bool, stage: usize, program: usize, tables: impl Iterator<Item = (usize, u64)>) -> Option<Probe> {
    if !on() {
        return None;
    }
    let mut own = OWN.get();
    own.calls = own.calls.wrapping_add(1);
    own.counts[if compute { CALLS_COMPUTE } else { CALLS_DRAW }] += 1;
    let roots = tables.fold(0xcbf2_9ce4_8422_2325u64, |sum, (at, handle)| (sum ^ handle ^ at as u64).wrapping_mul(0x0000_0100_0000_01b3));
    if !compute {
        if stage > 0 && own.before == (false, stage - 1, roots) {
            own.counts[SAME_STAGE] += 1;
        }
        if let Some(last) = own.by_stage.get_mut(stage) {
            if *last == (program, roots) {
                own.counts[SAME_DRAW] += 1;
            }
            *last = (program, roots);
        }
    }
    own.before = (compute, stage, roots);
    let timed = own.calls % 64 == 0;
    if timed {
        own.counts[TIMED] += 1;
    }
    Some(Probe { own, timed, misses_before: crate::shadow::holding_misses(), ranged_before: crate::shadow::holding_ranged() })
}

impl Probe {
    /// The clock, if this call is timed.
    pub(super) fn clock(&self) -> Option<Instant> {
        self.timed.then(Instant::now)
    }

    /// The time since `started` goes to `part`.
    pub(super) fn part(&mut self, part: usize, started: Option<Instant>) {
        if let Some(started) = started {
            self.own.counts[PART_NS + part] += started.elapsed().as_nanos() as u64;
            self.own.counts[CLOCKS] += 1;
        }
    }

    pub(super) fn root_view(&mut self) {
        self.own.counts[ROOT_VIEWS] += 1;
    }

    /// A table entry was asked whether it is to be made, and was or was not.
    pub(super) fn checked(&mut self, dirty: bool) {
        self.own.counts[CHECKED] += 1;
        self.own.counts[DIRTY] += u64::from(dirty);
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let mut own = self.own;
        own.counts[HOLDING_MISSES] += crate::shadow::holding_misses().wrapping_sub(self.misses_before);
        own.counts[RANGED] += crate::shadow::holding_ranged().wrapping_sub(self.ranged_before);
        if own.calls % 64 == 0 {
            for (shared, count) in SHARED.iter().zip(&mut own.counts) {
                if *count != 0 {
                    shared.fetch_add(std::mem::take(count), Ordering::Relaxed);
                }
            }
        }
        OWN.set(own);
    }
}

/// The line for `frames` frames of `counts`, a timed call's clock readings
/// costing `clock_ns` each.
fn words(frames: f64, c: [u64; COUNTS], clock_ns: u64) -> String {
    let a = |n: u64| n as f64 / frames;
    let calls = c[CALLS_DRAW] + c[CALLS_COMPUTE];
    // The timed calls' parts over all the calls, less the clock's own time (shared among the parts by their readings).
    let scale = if c[TIMED] == 0 { 0.0 } else { calls as f64 / c[TIMED] as f64 / 1e6 / frames };
    let read: u64 = c[PART_NS..PART_NS + 4].iter().sum();
    let clocks = (c[CLOCKS] * clock_ns).min(read);
    let ms = |part: usize| {
        let ns = c[PART_NS + part];
        let own = if read == 0 { 0 } else { (clocks as u128 * ns as u128 / read as u128) as u64 };
        (ns - own.min(ns)) as f64 * scale
    };
    let tables = (ms(TABLES) - ms(MIRROR)).max(0.0);
    format!(
        "draw arguments (VICTORY_ARGS_STATS=1): {:.0} calls a frame for draws' stages, {:.0} for dispatches; about ms a frame (every 64th \
         call timed, the clock's own time taken off): constants and user data {:.2}, root views {:.2}, the tables' walk {:.2}, changed slots \
         made in it {:.2}; root views {:.0} a frame, {:.0} of them looked up under the buffers' lock; table entries asked {:.0}, to be made \
         {:.0}; stages with the table roots of the stage before {:.0}, with the program and table roots of the draw before {:.0}; \
         buffers found by a range kept (VICTORY_ARGS_LEAN=2) {:.0}",
        a(c[CALLS_DRAW]),
        a(c[CALLS_COMPUTE]),
        ms(CONSTANTS),
        ms(VIEWS),
        tables,
        ms(MIRROR),
        a(c[ROOT_VIEWS]),
        a(c[HOLDING_MISSES]),
        a(c[CHECKED]),
        a(c[DIRTY]),
        a(c[SAME_STAGE]),
        a(c[SAME_DRAW]),
        a(c[RANGED]),
    )
}

/// The line after the frame summary, `None` without the switch.
pub(crate) fn line(frames: f64) -> Option<String> {
    on().then(|| {
        let counts = std::array::from_fn(|i| SHARED[i].swap(0, Ordering::Relaxed));
        words(frames.max(1.0), counts, crate::metal::upload_stats::clock_ns())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_gives_the_parts_over_all_the_calls_less_the_clock() {
        let mut c = [0u64; COUNTS];
        (c[CALLS_DRAW], c[CALLS_COMPUTE], c[TIMED]) = (6000, 400, 100);
        (c[ROOT_VIEWS], c[HOLDING_MISSES], c[CHECKED], c[DIRTY], c[SAME_STAGE], c[SAME_DRAW]) = (9000, 3000, 20_000, 5000, 2500, 1000);
        // 100 timed calls: 20 us of constants, 50 of root views, 130 of tables of which 80 the slots; 400 readings of 100 ns.
        (c[PART_NS + CONSTANTS], c[PART_NS + VIEWS], c[PART_NS + TABLES], c[PART_NS + MIRROR]) = (20_000, 50_000, 130_000, 80_000);
        c[CLOCKS] = 400;
        let line = words(2.0, c, 100);
        // 280 us read, 40 of them the clock's: each part keeps six sevenths; 64 calls for each timed one, over 2 frames.
        assert!(line.contains("3000 calls a frame for draws' stages, 200 for dispatches"), "{line}");
        assert!(line.contains("constants and user data 0.55, root views 1.37, the tables' walk 1.37, changed slots made in it 2.19"), "{line}");
        assert!(line.contains("root views 4500 a frame, 1500 of them looked up under the buffers' lock; table entries asked 10000, to be made 2500"), "{line}");
        assert!(line.contains("stages with the table roots of the stage before 1250, with the program and table roots of the draw before 500"), "{line}");
        assert!(line.ends_with("buffers found by a range kept (VICTORY_ARGS_LEAN=2) 0"), "{line}");
        let mut ranged = c;
        ranged[RANGED] = 8000;
        assert!(words(2.0, ranged, 100).ends_with("(VICTORY_ARGS_LEAN=2) 4000"));
        assert!(words(1.0, [0; COUNTS], 100).contains("0 calls a frame"));
    }
}
