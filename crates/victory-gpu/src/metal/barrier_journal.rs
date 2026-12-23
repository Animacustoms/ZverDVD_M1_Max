//! mac (`VICTORY_METAL_FENCE_DEPS=causes`, off by default; log only): how
//! much of title compute's waiting for the shading before it the title's own
//! barriers give leave to drop, and which rule gives how much.
//!
//! Beside [`super::fence_causes`], which says at which *step* a dispatch
//! would be let go and does not know what was recorded before its list. Here
//! each list keeps what matters of its commands in their order ([`Event`]),
//! and the rules run at the submission ([`submitted`]), over the lists in
//! the order the GPU gets them: the end of the list before is the beginning
//! of the next. What each rule ([`RULES`]) says of a dispatch goes into its
//! command word ([`Stream::RUN_RULES_SHIFT`]); the bridge has the encoders'
//! times and works out the milliseconds ("barrier journal" there).
//!
//! **Nothing is let go.** Every encoder waits as it does without the switch.
//! Reading the title's barriers to drop waits was closed by the owner on 10
//! December; this counts what opening it again could give.
//!
//! A record of a barrier is judged against the series: the passes since the
//! last dispatch that waited (each rule has its own, as each step of
//! `fence_causes` has). A dispatch is let go by a rule only if every record
//! since the series began is one the rule lets by ([`Kind`]):
//! - one that names a target of the series, or its memory, only if its sync
//!   after is some of draw, index input, vertex, pixel, depth stencil and
//!   render target, and nothing else (Б): it gives compute no right to the
//!   target. Resolve is not among them: ours may be a compute encoder's;
//! - one of another resource whose sync before has no part of a pass's work:
//!   the wait for compute and copies stays (`gfence`);
//! - one of a read to a read, both syncs told, of a resource nothing in the
//!   series wrote. By the whole chain of the resource's records: "target to
//!   pixel read" and then "pixel read to compute read" is no such pair;
//! - everything else holds: no sync or access on a side, a split one, a bit
//!   not known, a record that names nothing, a call of the older kind.
//!
//! What else holds: another command of the title's that orders work, a wait
//! or another queue, and the boundary of two `ExecuteCommandLists`: D3D12
//! says that of two calls in succession the first finishes before the second
//! begins, so the title needs no barrier there. Rules that look past that
//! boundary are apart, as sizes of what it holds, not as leave.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use super::Stream;
use super::fence_deps::{Place, is_target, sign};
use super::stream::Kind as Word;
use crate::barrier_classes::Raw;

/// What a list recorded, in its order.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Event {
    /// A pass begins with these targets; or the title clears one.
    Drawn(Vec<(usize, Place)>),
    /// The signs of a draw's programs (`fence_deps::sign`).
    Signs(u8),
    /// A barrier call's records, each with its resource's place.
    Barrier(Vec<(Raw, Place)>),
    /// Another command of the title's that orders work.
    Command,
    /// A dispatch, and whether its program may write a buffer.
    Dispatch { writes: bool },
}

/// What a record is to a series.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
enum Kind {
    /// Not a target, and the sync before has none of a pass's work.
    Quiet = 0,
    /// Б: a target, and after it drawing alone.
    TargetDraw = 1,
    /// Г: a target, and no sync after.
    TargetNone = 2,
    /// А: a target that work besides drawing reads after.
    TargetRead = 3,
    /// В: a target that work besides drawing may write after.
    TargetWrite = 4,
    /// A read to a read, nothing in the series wrote it.
    Reads = 5,
    /// The same, or no access, with a side that has no sync.
    ReadsNone = 6,
    /// Not a target, after it drawing alone.
    NamedDraw = 7,
    /// Not a target, anything else.
    Named = 8,
    /// Names nothing: after it drawing alone; anything else.
    GeneralDraw = 9,
    General = 10,
    /// Not records: another command; a call's boundary; a wait of the
    /// title's or another queue; the programs' signs.
    Command = 11,
    Call = 12,
    Queue = 13,
    Signs = 14,
}
const KINDS: usize = 15;
const KIND_NAMES: [&str; KINDS] = [
    "no drawing before, not a target",
    "a target, drawing alone after",
    "a target, no sync after",
    "a target compute or a copy reads after",
    "a target compute or a copy may write after",
    "a read to a read, not written in the series",
    "the same with a side without a sync",
    "no target, drawing alone after",
    "no target, anything else",
    "names nothing, drawing alone after",
    "names nothing, anything else",
    "another command",
    "a boundary of two ExecuteCommandLists",
    "a wait or another queue",
    "the programs' signs",
];

const fn of(kinds: &[Kind]) -> u32 {
    let (mut bits, mut i) = (0, 0);
    while i < kinds.len() {
        bits |= 1 << kinds[i] as u32;
        i += 1;
    }
    bits
}

const LEGAL: u32 = of(&[Kind::Quiet, Kind::TargetDraw, Kind::Reads]);
const NONE_TOO: u32 = of(&[Kind::TargetNone, Kind::ReadsNone]);
const DRAW_TOO: u32 = of(&[Kind::NamedDraw, Kind::GeneralDraw]);
const NOT_TARGETS: u32 = of(&[Kind::ReadsNone, Kind::NamedDraw, Kind::Named, Kind::GeneralDraw, Kind::General, Kind::Command]);
const PAST_CALLS: u32 = of(&[Kind::Call]);
const ALL: u32 = (1 << KINDS) - 1;
const SIGNS: u32 = of(&[Kind::Signs]);
const QUEUE: u32 = of(&[Kind::Queue]);

/// What each rule lets by, in the order of the word's bits; the bridge's
/// `FD_RULE` names them in the same order. The first is the note's П1 and П2
/// (review of 23 December), the second that with the programs' signs: the
/// one to decide by. The sixth is to be set against the second: what
/// barriers of no target hold, drawing alone after them.
pub(crate) const RULES: [u32; Stream::RUN_RULES] = [
    LEGAL | SIGNS,
    LEGAL,
    LEGAL | SIGNS | PAST_CALLS,
    LEGAL | PAST_CALLS,
    LEGAL | SIGNS | NONE_TOO,
    LEGAL | DRAW_TOO,
    LEGAL | SIGNS | NONE_TOO | DRAW_TOO | PAST_CALLS,
    LEGAL | SIGNS | NOT_TARGETS,
    ALL & !PAST_CALLS & !QUEUE,
    ALL & !QUEUE,
];

/// `D3D12_BARRIER_SYNC`: drawing alone, as the review lists it.
fn draws_alone(sync: u32) -> bool {
    const DRAWS: u32 = 0x2 | 0x4 | 0x8 | 0x10 | 0x20 | 0x40;
    sync != 0 && sync & !DRAWS == 0
}

/// `D3D12_BARRIER_ACCESS`: reads alone (no access: `none`).
fn reads(access: u32, none: bool) -> bool {
    const NO_ACCESS: u32 = 0x8000_0000;
    const READS: u32 = 0x1 | 0x2 | 0x4 | 0x40 | 0x80 | 0x200 | 0x800 | 0x2000;
    access != 0 && access & !(READS | if none { NO_ACCESS } else { 0 }) == 0
}

/// `D3D12_BARRIER_SYNC_SPLIT`.
const SPLIT: u32 = 0x8000_0000;

/// The kind of `r`, whose resource is at `at`, to a series with these
/// targets in which these were written otherwise.
fn kind_of(r: &Raw, at: Place, targets: &[(usize, Place)], wrote: &[(usize, Place)]) -> Kind {
    if !r.told {
        return if r.resource == 0 { Kind::General } else { Kind::Named };
    }
    let among = |all: &[(usize, Place)]| all.iter().any(|&(res, place)| is_target(r.resource, at, res, place));
    let quiet = crate::barrier_classes::quiet_before(r.syncs.0) && r.syncs.1 & SPLIT == 0;
    if r.resource == 0 {
        return if quiet {
            Kind::Quiet
        } else if draws_alone(r.syncs.1) {
            Kind::GeneralDraw
        } else {
            Kind::General
        };
    }
    if among(targets) {
        return if draws_alone(r.syncs.1) {
            Kind::TargetDraw
        } else if r.syncs.1 == 0 {
            Kind::TargetNone
        } else if reads(r.accesses.1, true) {
            Kind::TargetRead
        } else {
            Kind::TargetWrite
        };
    }
    if quiet {
        return Kind::Quiet;
    }
    if reads(r.accesses.0, true) && reads(r.accesses.1, true) && (r.syncs.0 | r.syncs.1) & SPLIT == 0 && !among(wrote) {
        let told = r.syncs.0 != 0 && r.syncs.1 != 0 && reads(r.accesses.0, false) && reads(r.accesses.1, false);
        return if told { Kind::Reads } else { Kind::ReadsNone };
    }
    if draws_alone(r.syncs.1) { Kind::NamedDraw } else { Kind::Named }
}

/// Whether `r` says its resource is written on a side (or may be: common
/// access, a record not told), other than as a target.
fn writes(r: &Raw) -> bool {
    r.resource != 0 && (!r.told || !reads(r.accesses.0, true) || !reads(r.accesses.1, true))
}

/// One rule's series.
#[derive(Clone, Debug, Default)]
struct Series {
    /// A pass was begun since the last dispatch that waited.
    standing: bool,
    /// What the rule does not let by stands after it ([`Kind`]'s bits).
    held: u32,
    signs: u8,
    targets: Vec<(usize, Place)>,
    /// Resources that records of the series say are written.
    wrote: Vec<(usize, Place)>,
}

fn enter(all: &mut Vec<(usize, Place)>, what: (usize, Place)) {
    if !all.contains(&what) {
        all.push(what);
    }
}

impl Series {
    fn drawn(&mut self, targets: &[(usize, Place)], rule: u32) {
        self.standing = true;
        // (A rule that lets every record by asks for no targets.)
        if self.held == 0 && rule & ALL_RECORDS != ALL_RECORDS {
            for &target in targets {
                enter(&mut self.targets, target);
            }
        }
    }

    /// The kinds of these records, all of them.
    fn kinds(&mut self, records: &[(Raw, Place)]) -> u32 {
        for (r, at) in records.iter().filter(|(r, _)| writes(r)) {
            enter(&mut self.wrote, (r.resource, *at));
        }
        records.iter().fold(0, |kinds, (r, at)| kinds | 1 << kind_of(r, *at, &self.targets, &self.wrote) as u32)
    }

    /// A dispatch: whether it goes; if not, the series ends.
    fn dispatch(&mut self, rule: u32, writes: bool) -> bool {
        if rule & SIGNS == 0 && self.signs & sign::UNORDERED != 0 || rule & SIGNS == 0 && writes && self.signs & sign::READS_ANYWHERE != 0 {
            self.held |= SIGNS;
        }
        let goes = self.standing && self.held == 0;
        if !goes {
            self.end();
        }
        goes
    }

    fn end(&mut self) {
        (self.standing, self.held, self.signs) = (false, 0, 0);
        self.targets.clear();
        self.wrote.clear();
    }
}

/// The kinds that are records.
const ALL_RECORDS: u32 = (1 << Kind::Command as u32) - 1;

/// The rules over the submissions, and the counts since the last line.
#[derive(Debug, Default)]
struct Walk {
    rules: [Series; Stream::RUN_RULES],
    /// The series as it is today: every dispatch waits, and ends it. What
    /// stands in it is counted.
    today: Series,
    /// The call and the queue of the segment before.
    call: u64,
    queue: usize,
    /// Dispatches by rule; all; runs after a pass, and by kind those it
    /// stands before at all, and alone (nothing else that the first rule
    /// holds for).
    goes: [u64; Stream::RUN_RULES],
    dispatches: u64,
    runs: u64,
    by_kind: [[u64; 2]; KINDS],
    /// Records of a series by kind; dispatches whose word was not found.
    records: [u64; KINDS],
    lost: u64,
}

impl Walk {
    fn hold(&mut self, kinds: u32) {
        for (series, rule) in self.rules.iter_mut().zip(RULES).filter(|(s, _)| s.standing) {
            series.held |= kinds & !rule;
        }
        if self.today.standing {
            self.today.held |= kinds;
        }
    }

    /// A segment begins: of call `call` on `queue`, behind waits of its own
    /// or not.
    fn segment(&mut self, call: u64, queue: usize, waits: bool) {
        if waits || queue != self.queue {
            self.hold(QUEUE);
        } else if call != self.call || call == 0 {
            self.hold(PAST_CALLS);
        }
        (self.call, self.queue) = (call, queue);
    }

    /// An event; for a dispatch, the bits of the rules that let it go.
    fn event(&mut self, event: &Event) -> Option<u64> {
        match event {
            Event::Drawn(targets) => {
                for (series, rule) in self.rules.iter_mut().zip(RULES) {
                    series.drawn(targets, rule);
                }
                self.today.standing = true;
                for &target in targets {
                    enter(&mut self.today.targets, target);
                }
            }
            Event::Signs(signs) => {
                for series in self.rules.iter_mut().chain([&mut self.today]) {
                    series.signs |= signs;
                }
            }
            Event::Command => self.hold(1 << Kind::Command as u32),
            Event::Barrier(records) => {
                for (series, rule) in self.rules.iter_mut().zip(RULES) {
                    if series.standing && series.held == 0 && rule & ALL_RECORDS != ALL_RECORDS {
                        series.held |= series.kinds(records) & !rule;
                    }
                }
                if self.today.standing {
                    self.today.held |= self.today.kinds(records);
                    for (r, at) in records {
                        self.records[kind_of(r, *at, &self.today.targets, &self.today.wrote) as usize] += 1;
                    }
                }
            }
            Event::Dispatch { writes } => {
                self.dispatches += 1;
                // (What stood in it is counted before: `count_today`.)
                self.runs += u64::from(self.today.standing);
                self.today.end();
                let mut bits = 0;
                for (k, (series, rule)) in self.rules.iter_mut().zip(RULES).enumerate() {
                    if series.dispatch(rule, *writes) {
                        bits |= 1 << k;
                        self.goes[k] += 1;
                    }
                }
                return Some(bits);
            }
        }
        None
    }

    /// Before a dispatch: what stands in today's series, counted.
    fn count_today(&mut self, writes: bool) {
        if !self.today.standing {
            return;
        }
        let signs = self.today.signs;
        let mut held = self.today.held;
        if signs & sign::UNORDERED != 0 || writes && signs & sign::READS_ANYWHERE != 0 {
            held |= SIGNS;
        }
        let holds = held & !RULES[0];
        for (k, [any, alone]) in self.by_kind.iter_mut().enumerate() {
            *any += u64::from(held >> k & 1 != 0);
            *alone += u64::from(holds == 1 << k);
        }
    }

    /// The segment's events, its dispatches' bits written into `words`, its
    /// commands as they are submitted.
    fn run(&mut self, events: &[Event], words: &mut [u64]) {
        let mut at = 0;
        for event in events {
            if let Event::Dispatch { writes } = event {
                self.count_today(*writes);
            }
            let Some(bits) = self.event(event) else { continue };
            match next_told(words, &mut at) {
                Some(word) => *word |= bits << Stream::RUN_RULES_SHIFT,
                None => self.lost += 1,
            }
        }
    }
}

/// The next command from `at` on whose word says what stands before it: a
/// title dispatch; `at` goes behind it.
fn next_told<'a>(words: &'a mut [u64], at: &mut usize) -> Option<&'a mut u64> {
    const TITLES: [u64; 2] = [Word::Dispatch as u64, Word::Indirect as u64];
    while let Some(&word) = words.get(*at) {
        let len = (word >> 16 & 0xffff) as usize;
        if len == 0 {
            return None;
        }
        let here = *at;
        *at += len;
        if word & Stream::RUN_TOLD_BIT != 0 && TITLES.contains(&(word & 0xffff)) {
            return words.get_mut(here);
        }
    }
    None
}

static WALK: Mutex<Option<Walk>> = Mutex::new(None);

/// The number of the next `ExecuteCommandLists`; from 1 (0: a segment no
/// call submitted).
pub(crate) fn next_call() -> u64 {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    CALLS.fetch_add(1, Relaxed) + 1
}

/// A segment is submitted, in the order the GPU gets them (under the
/// queues' lock): `events` of its list, `words` its commands.
pub(crate) fn submitted(events: &[Event], words: &mut [u64], call: u64, queue: usize, waits: bool) {
    let mut walk = WALK.lock().unwrap_or_else(|e| e.into_inner());
    let walk = walk.get_or_insert_default();
    walk.segment(call, queue, waits);
    walk.run(events, words);
}

/// A colour target the title may write from a shader (so ours has a usage
/// that turns the GPU's lossless compression off): what it is, the passes
/// that drew into it, the barriers into unordered access, both since the
/// last line and since the start.
struct Colour {
    of: [u32; 4],
    format: u64,
    passes: [u64; 2],
    unordered: [u64; 2],
}
static COLOURS: Mutex<Vec<(u64, Colour)>> = Mutex::new(Vec::new());

/// A pass draws into colour target `t`.
pub(crate) fn colour_drawn(t: &super::texture::MetalTexture) {
    const SHADER_WRITE: u64 = 2;
    if t.usage & SHADER_WRITE == 0 {
        return;
    }
    let mut all = COLOURS.lock().unwrap_or_else(|e| e.into_inner());
    let at = all.iter().position(|(handle, _)| *handle == t.handle).unwrap_or_else(|| {
        let of = [t.width, t.height, t.depth_or_layers, t.samples];
        all.push((t.handle, Colour { of, format: t.format, passes: [0; 2], unordered: [0; 2] }));
        all.len() - 1
    });
    all[at].1.passes[0] += 1;
}

/// A barrier call's records: those of such a target into or out of
/// unordered access (or not told) are counted: the title may have written
/// it from a shader. (One made before the target's first pass is not seen.)
pub(crate) fn colours_named(records: &[(Raw, Place)]) {
    const UNORDERED: u32 = 0x10;
    let mut all = COLOURS.lock().unwrap_or_else(|e| e.into_inner());
    for (r, at) in records.iter().filter(|(r, at)| at.texture != 0 && (!r.told || (r.accesses.0 | r.accesses.1) & UNORDERED != 0)) {
        if let Some((_, colour)) = all.iter_mut().find(|(handle, _)| *handle == at.texture) {
            colour.unordered[0] += u64::from(r.told || r.resource != 0);
        }
    }
}

/// The census' line: the targets drawn most (by bytes), and what the title
/// never took into unordered access.
pub(crate) fn colours_line(frames: f64) -> Option<String> {
    if !super::fence_causes::on() || frames <= 0.0 {
        return None;
    }
    use std::fmt::Write;
    let mut all = COLOURS.lock().unwrap_or_else(|e| e.into_inner());
    let bytes = |c: &Colour| super::rt_usage::bytes_of(c.of[0], c.of[1], c.of[2], c.format);
    let mut drawn: Vec<&mut Colour> = all.iter_mut().map(|(_, c)| c).filter(|c| c.passes[0] != 0).collect();
    drawn.sort_by_key(|c| std::cmp::Reverse(bytes(c) * c.passes[0]));
    let mut s = String::new();
    let mut sums = [0.0f64; 2];
    for (i, c) in drawn.iter_mut().enumerate() {
        let mb = (bytes(c) * c.passes[0]) as f64 / 1048576.0 / frames;
        c.passes[1] += std::mem::take(&mut c.passes[0]);
        let now = std::mem::take(&mut c.unordered[0]);
        c.unordered[1] += now;
        sums[usize::from(c.unordered[1] == 0)] += mb;
        if i < 16 {
            let [w, h, layers, _] = c.of;
            let _ = write!(s, "; {w}x{h}x{layers} format {} {mb:.1} MiB, unordered {:.2} a frame, {} since the start", c.format, now as f64 / frames, c.unordered[1]);
        }
    }
    (!drawn.is_empty()).then(|| {
        format!(
            "colour targets with shader write (not compressed; VICTORY_METAL_FENCE_DEPS=causes; MiB a frame, a target's size once a pass): {} drawn, \
             of targets the title took into or out of unordered access {:.1}, of those it never did since their first pass {:.1}{s}",
            drawn.len(),
            sums[0],
            sums[1]
        )
    })
}

/// The journal's line since the last one, for `frames` frames.
pub(crate) fn line(frames: f64) -> Option<String> {
    if !super::fence_causes::on() || frames <= 0.0 {
        return None;
    }
    let mut walk = WALK.lock().unwrap_or_else(|e| e.into_inner());
    let w = walk.as_mut()?;
    let text = words_of(w, frames);
    (w.goes, w.dispatches, w.runs, w.lost) = ([0; Stream::RUN_RULES], 0, 0, 0);
    (w.by_kind, w.records) = ([[0; 2]; KINDS], [0; KINDS]);
    Some(text)
}

fn words_of(w: &Walk, frames: f64) -> String {
    let a = |n: u64| n as f64 / frames;
    let goes: Vec<String> = w.goes.iter().map(|&n| format!("{:.1}", a(n))).collect();
    let kinds: Vec<String> = KIND_NAMES
        .iter()
        .enumerate()
        .filter(|&(k, _)| w.by_kind[k][0] != 0 || w.records[k] != 0)
        .map(|(k, name)| format!("{name}: {:.1} (alone {:.1}; records {:.1})", a(w.by_kind[k][0]), a(w.by_kind[k][1]), a(w.records[k])))
        .collect();
    format!(
        "barrier journal (VICTORY_METAL_FENCE_DEPS=causes; a frame; log only): the title's dispatches {:.1}, let go by each rule, in the order of the \
         bridge's \"barrier journal\" line: {}; first dispatches after a pass {:.1}, of them with this between (alone: nothing else that holds under \
         the first rule): {}; dispatches whose word was not found {} in all (to be 0)",
        a(w.dispatches),
        goes.join(", "),
        a(w.runs),
        kinds.join("; "),
        w.lost
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPUTE: u32 = 0x80;
    const PIXEL: u32 = 0x10;
    const VERTEX: u32 = 0x8;
    const TARGET_SYNC: u32 = 0x40;
    const TARGET: u32 = 0x8;
    const UNORDERED: u32 = 0x10;
    const RESOURCE: u32 = 0x80;
    const NO_ACCESS: u32 = 0x8000_0000;

    fn at(res: usize) -> (usize, Place) {
        (res, Place::default())
    }

    fn record(resource: usize, syncs: (u32, u32), accesses: (u32, u32)) -> (Raw, Place) {
        (Raw { resource, syncs, accesses, told: true }, Place::default())
    }

    /// The rules that let the last dispatch of `events` go, the first
    /// segment of the first call.
    fn goes(events: &[Event]) -> u64 {
        let mut w = Walk::default();
        w.segment(1, 5, false);
        events.iter().filter_map(|e| w.event(e)).last().expect("a dispatch")
    }

    fn drawn(res: usize) -> Event {
        Event::Drawn(vec![at(res)])
    }
    const DISPATCH: Event = Event::Dispatch { writes: true };
    const EVERY: u64 = (1 << Stream::RUN_RULES) - 1;
    fn first(bits: u64) -> bool {
        bits & 1 != 0
    }

    #[test]
    fn a_dispatch_with_nothing_between_goes_and_one_with_no_pass_does_not() {
        assert_eq!(goes(&[drawn(1), DISPATCH]), EVERY);
        assert_eq!(goes(&[DISPATCH]), 0);
        // Let go, the series stands on.
        assert_eq!(goes(&[drawn(1), DISPATCH, DISPATCH]), EVERY);
    }

    /// А to Г: only a target that drawing alone reads after is let by.
    #[test]
    fn a_barrier_on_a_target_is_let_by_only_for_drawing_after() {
        let after = |sync: u32, access: u32| goes(&[drawn(1), Event::Barrier(vec![record(1, (TARGET_SYNC, sync), (TARGET, access))]), DISPATCH]);
        assert!(first(after(PIXEL, RESOURCE)), "Б");
        assert!(first(after(PIXEL | VERTEX, RESOURCE)));
        assert!(!first(after(PIXEL | COMPUTE, RESOURCE)), "А");
        assert!(!first(after(COMPUTE, UNORDERED)), "В");
        assert!(!first(after(0, NO_ACCESS)), "Г");
        assert_eq!(after(0, NO_ACCESS) >> 4 & 1, 1, "Г goes by the rule with no sync after");
        for other in [0x1, 0x400, 0x1000, 0x2000, PIXEL | SPLIT, PIXEL | 0x1_0000] {
            assert!(!first(after(other, RESOURCE)), "{other:#x}");
        }
        // Whatever holds, the last two let by: the one but a call's boundary, the other that too.
        assert_eq!(after(COMPUTE, UNORDERED) >> 8, 0b11);
        // The memory of a target under another name.
        let place = Place { memory: Some((0x1000, 0x2000)), ..Place::default() };
        let mut other = record(2, (TARGET_SYNC, COMPUTE), (TARGET, RESOURCE));
        other.1 = Place { memory: Some((0x1800, 0x2800)), ..Place::default() };
        assert!(!first(goes(&[Event::Drawn(vec![(1, place)]), Event::Barrier(vec![other]), DISPATCH])), "Д");
    }

    /// The review's example: the second record is a read to a read, but
    /// through it compute waits for the shading.
    #[test]
    fn a_read_to_a_read_is_judged_by_the_resources_whole_chain() {
        let to_pixel = record(1, (TARGET_SYNC, PIXEL), (TARGET, RESOURCE));
        let to_compute = |res| record(res, (PIXEL, COMPUTE), (RESOURCE, RESOURCE));
        assert!(first(goes(&[drawn(1), Event::Barrier(vec![to_compute(2)]), DISPATCH])), "a read to a read of another");
        assert!(!first(goes(&[drawn(1), Event::Barrier(vec![to_pixel]), Event::Barrier(vec![to_compute(1)]), DISPATCH])));
        // Written in the series through an unordered view, then drawn from, then compute's.
        let written = record(3, (PIXEL, PIXEL), (UNORDERED, RESOURCE));
        assert!(!first(goes(&[drawn(1), Event::Barrier(vec![written]), Event::Barrier(vec![to_compute(3)]), DISPATCH])));
        let both = goes(&[drawn(1), Event::Barrier(vec![written, to_compute(3)]), DISPATCH]);
        assert_eq!(both >> 5 & 1, 0, "in one call too, by the rule that lets drawing after by");
        // A side without a sync: apart.
        let half = goes(&[drawn(1), Event::Barrier(vec![record(2, (PIXEL, 0), (RESOURCE, NO_ACCESS))]), DISPATCH]);
        assert_eq!((half & 1, half >> 4 & 1), (0, 1));
    }

    #[test]
    fn every_record_has_to_be_let_by() {
        let draw_reads = record(1, (TARGET_SYNC, PIXEL), (TARGET, RESOURCE));
        // The review's: vertices read a buffer, compute writes it.
        let buffer = record(9, (VERTEX, COMPUTE), (0x1, UNORDERED));
        assert!(!first(goes(&[drawn(1), Event::Barrier(vec![draw_reads, buffer]), DISPATCH])));
        // Compute to compute: that wait stays, no pass is in it.
        let quiet = record(9, (COMPUTE, COMPUTE), (UNORDERED, UNORDERED));
        assert!(first(goes(&[drawn(1), Event::Barrier(vec![draw_reads, quiet]), DISPATCH])));
        assert!(!first(goes(&[drawn(9), Event::Barrier(vec![quiet]), DISPATCH])), "not of a target");
        // Named nothing, not told, another command.
        for sync in [(PIXEL, COMPUTE), (0x1, 0x1), (0, 0)] {
            assert!(!first(goes(&[drawn(1), Event::Barrier(vec![record(0, sync, (0, 0))]), DISPATCH])), "{sync:x?}");
        }
        let old = (Raw { resource: 9, ..Raw::default() }, Place::default());
        assert!(!first(goes(&[drawn(1), Event::Barrier(vec![old]), DISPATCH])));
        assert!(!first(goes(&[drawn(1), Event::Command, DISPATCH])));
        // By targets alone the buffer and the command are no reason, the target compute reads is.
        assert_eq!(goes(&[drawn(1), Event::Command, Event::Barrier(vec![buffer, draw_reads]), DISPATCH]) >> 7 & 1, 1);
        assert_eq!(goes(&[drawn(1), Event::Barrier(vec![record(1, (TARGET_SYNC, COMPUTE), (TARGET, RESOURCE))]), DISPATCH]) >> 7 & 1, 0);
    }

    #[test]
    fn the_programs_signs_hold_the_rules_that_ask_them() {
        let with = |signs, writes| goes(&[drawn(1), Event::Signs(signs), Event::Dispatch { writes }]);
        assert_eq!(with(sign::READS_ANYWHERE, false), EVERY);
        assert_eq!(with(sign::READS_ANYWHERE, true), EVERY & !0b10_1010);
        assert_eq!(with(sign::UNORDERED, false), EVERY & !0b10_1010);
        // A texture that is no target of the series yet becomes one: the sixth rule lets it by, the second does not.
        let next_target = Event::Barrier(vec![record(2, (PIXEL, TARGET_SYNC), (RESOURCE, TARGET))]);
        assert_eq!(goes(&[drawn(1), next_target.clone(), DISPATCH]) & 0b10_0011, 0b10_0000);
        assert_eq!(goes(&[drawn(1), Event::Signs(sign::UNORDERED), next_target, DISPATCH]) & 0b10_0011, 0);
    }

    /// The end of one list is the beginning of the next; a call's boundary,
    /// a wait and another queue hold.
    #[test]
    fn a_series_goes_on_into_the_next_list_of_its_call() {
        let next = |call, queue, waits, barrier: Option<(Raw, Place)>| {
            let mut w = Walk::default();
            w.segment(1, 5, false);
            w.run(&[drawn(1)], &mut []);
            w.segment(call, queue, waits);
            barrier.map(|b| w.event(&Event::Barrier(vec![b])));
            w.event(&DISPATCH).unwrap()
        };
        assert_eq!(next(1, 5, false, None), EVERY);
        assert!(!first(next(1, 5, false, Some(record(1, (TARGET_SYNC, COMPUTE), (TARGET, RESOURCE))))), "the target is known in the next list");
        assert!(first(next(1, 5, false, Some(record(1, (TARGET_SYNC, PIXEL), (TARGET, RESOURCE))))));
        assert_eq!(next(2, 5, false, None), 0b10_0100_1100, "past a call's boundary only the rules that look past it");
        assert_eq!(next(1, 6, false, None), 0);
        assert_eq!(next(1, 5, true, None), 0);
        // A dispatch that waited ends the series: what stood before it holds the next no more.
        let mut w = Walk::default();
        w.segment(1, 5, false);
        w.run(&[drawn(1)], &mut []);
        w.segment(2, 5, false);
        w.event(&DISPATCH);
        w.event(&drawn(2));
        assert_eq!(w.event(&DISPATCH), Some(EVERY));
    }

    /// The bits go into the title's dispatches' words, in their order, and
    /// into nothing else.
    #[test]
    fn the_bits_are_written_into_the_dispatches_words() {
        let word = |kind: Word, len: u64, told: bool| kind as u64 | len << 16 | if told { Stream::RUN_TOLD_BIT } else { 0 };
        let mut words = vec![
            word(Word::Barrier, 1, false),
            word(Word::Dispatch, 2, false),
            Stream::RUN_TOLD_BIT | Word::Dispatch as u64,
            word(Word::Dispatch, 2, true),
            0,
            word(Word::Indirect, 3, true),
            2,
            0,
        ];
        let was = words.clone();
        let mut w = Walk::default();
        w.segment(1, 5, false);
        w.run(&[drawn(1), DISPATCH, Event::Command, DISPATCH, DISPATCH], &mut words);
        assert_eq!(w.lost, 1, "a third dispatch has no word");
        assert_eq!(words[3] ^ was[3], EVERY << Stream::RUN_RULES_SHIFT);
        let second = (words[5] ^ was[5]) >> Stream::RUN_RULES_SHIFT;
        assert_eq!(second, 0b11_1000_0000);
        (words[3], words[5]) = (was[3], was[5]);
        assert_eq!(words, was);
        let s = words_of(&w, 1.0);
        assert!(s.contains("dispatches 3.0") && s.contains("first dispatches after a pass 1.0"), "{s}");
    }

    #[test]
    fn what_stands_before_todays_runs_is_counted_by_kind() {
        let mut w = Walk::default();
        w.segment(1, 5, false);
        let read = record(1, (TARGET_SYNC, COMPUTE), (TARGET, RESOURCE));
        let draw = record(1, (TARGET_SYNC, PIXEL), (TARGET, RESOURCE));
        let mut words = [];
        w.run(&[drawn(1), Event::Barrier(vec![draw, read]), DISPATCH, DISPATCH], &mut words);
        w.run(&[drawn(1), Event::Barrier(vec![read]), Event::Command, DISPATCH], &mut words);
        assert_eq!(w.runs, 2);
        assert_eq!(w.by_kind[Kind::TargetRead as usize], [2, 1], "alone where only a barrier that is let by stands beside it");
        assert_eq!(w.by_kind[Kind::TargetDraw as usize], [1, 0]);
        assert_eq!(w.by_kind[Kind::Command as usize], [1, 0]);
        assert_eq!(w.records[Kind::TargetRead as usize], 2);
    }
}
