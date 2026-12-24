//! mac: `VICTORY_FRAME_SEAM=<n>` (log only, off by default): at every n-th
//! present (1: at each), whether the beginning of the next frame touches
//! memory the end of this one is still using, to tell whether the GPU could
//! begin the one before it has ended the other. (The bridge's part of the
//! switch, "frame seam times", says how much time there would be for it.)
//!
//! The tail is what the submissions hold after the frame's last upscaling,
//! up to the present, and the present itself. The head is what they hold
//! after the present, up to the first draw. Each piece of them (a compute
//! dispatch, a draw's stage, a pass's targets, a draw's vertex and index
//! buffers, a copy, a clear) is read when it is recorded, by the instrument
//! of [`super::light_sets`]. Every piece of the head is met with every one
//! of the tail, and one line says a present:
//!
//! ```text
//! frame seam: frame=<n> tail=<pieces> head=<pieces> end=draw|present|full lacks=<tail|head|both|-> sure=<k> may=<k> memory=<k> upscale=<sure>/<may> open=<tail>/<head> open_head=<piece,...|-> first=<at>:<piece>|- meets=<tail piece>@<i><<head piece>@<j>:<raw|war|waw>:<sure|may>:<how>:<start>+<length>x<times>;...|- more=<k> more_by=<raw|war|waw>:<sure|may>x<k>;...|- tail_slots=<slots> head_slots=<slots> cleared=<resource>@<j>:<piece>@<k>:<R|M|W>,...|-;...|-
//! ```
//!
//! and every 16th present said, one for all of them since the start:
//!
//! ```text
//! frame seam total: pairs=<n> lacks=<n> none=<n> none_open=<n> none_upscale=<n> sure=<n> may=<n> resources=<how>:<start>+<length>x<pairs>;<how>:<resource>:<w>x<h>:f<Metal format>x<pairs>;...|- pieces=<tail piece><<head piece>:<raw|war|waw>:<how>x<pairs>;...|- sure_in=<pairs>:<meetings>,...|- may_in=<pairs>:<meetings>,...|- slots=<slots>
//! ```
//!
//! Of the pairs that lack nothing (`pairs` less `lacks`), `none` met nowhere
//! after the upscaling with nothing open, `none_open` with something open;
//! `none_upscale` of both did not meet the upscaling either; `sure` have a
//! sure meeting, `may` only possible ones. `resources` and `pieces`: the
//! twenty-four met in the most pairs, as the head touches them. `sure_in`
//! and `may_in`: how many meetings (by the two pieces' names, the hazard and
//! `how`) were in how many pairs: `3:2` is two that three pairs had each. One
//! that few of the pairs have is no steady one. Of a line's fields:
//!
//! - `sure`: pairs of a range each, one of them written, that name the same
//!   memory to the GPU: a buffer's by address (`how` is `buffer`), the same
//!   Metal texture (`same`), or two textures of the render targets' pool
//!   whose title memory overlaps (`alias`). `may`: the same, where one side
//!   is only opened for writing.
//! - `memory`: two textures whose title memory overlaps, each with Metal
//!   memory of its own: no meeting for the GPU as we run it.
//! - `upscale`: the same as `sure` and `may`, with the upscaling itself (its
//!   inputs read, its output written), which is not in the other numbers.
//! - `open`: pieces with something not worked out, or whose program reaches
//!   title memory at addresses it computes. A present with no meeting and
//!   nothing open has none; with something open, none that was seen.
//! - `lacks`: a list there was recorded in a frame that is not read.
//! - `first`: the head's first piece that meets the tail (sure or may, the
//!   upscaling left out): what is before it could begin.
//! - `<start>+<length>`: a buffer's GPU addresses, a texture's title memory;
//!   of a texture (`same`) with no title memory of its own to say, the
//!   title's resource and `+0`.
//! - `more`, `more_by`: the kinds of meeting past the 128 said, and those by
//!   hazard and whether sure.
//! - `tail_slots`, `head_slots`: the descriptor slots the pieces' programs
//!   look at, `<table|heap>:<R|M|W>:<all>/<changed>/<unknown>;...|-`: by where
//!   they are and what for (R read, M opened for writing, W written), how
//!   many, how many of them the title had changed since ours were last made,
//!   and how many could not be told. A changed one is read by the title's
//!   record as it is when the dispatch is recorded (`MetalHeap::slot_now`):
//!   a table's slot is made then, but the heap's, which a program takes by
//!   itself, not before the submission.
//! - `cleared`: each target the tail touches that the head's piece `j` clears,
//!   with the other pieces of the head that touch it: one before `j` that
//!   reads it reads the last frame's. (`meets` says no two reads.)
//!
//! A texture is one whole, whatever its levels and slices; a root view is as
//! long as its buffer. So a meeting said may be none, and one not said is
//! none but for what is open, and but for our own work, which is not here:
//! texture uploads before a submission, mesh pull kernels, the overlay.
//! Submissions held behind a wait of the title's count where it made them.
//!
//! Without the switch: a flag's load at each place. With it the shader
//! translations are those of `VICTORY_LIGHT_SETS` (the same cache key), and
//! no command is put into any list. A list recorded in a frame read whole
//! has all its draws read; one recorded in the frame after it, only the
//! compute before its first draw; the others nothing.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};

use super::light_sets::{Access, Dispatch, Domain, Slots};
use crate::object::This;

/// The most pieces a head or a tail keeps.
const PIECES: usize = 4096;
/// The most meetings a line says.
const SAID: usize = 128;

#[cfg(test)]
thread_local! {
    /// Tests: the switch's value for this thread (0: the process's).
    pub(super) static FORCED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Every how many presents (0: off).
fn every() -> u64 {
    #[cfg(test)]
    if FORCED.get() != 0 {
        return FORCED.get();
    }
    static EVERY: OnceLock<u64> = OnceLock::new();
    *EVERY.get_or_init(|| {
        let n = std::env::var("VICTORY_FRAME_SEAM").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        if n != 0 {
            tracing::info!(every = n, "VICTORY_FRAME_SEAM: what the beginning of a frame shares with the end of the one before (\"frame seam\" lines)");
        }
        n
    })
}

pub(crate) fn on() -> bool {
    every() != 0
}

/// What is read of the lists recorded in frame `frame`: everything, and the
/// compute before a list's first draw.
fn reads(frame: u64, every: u64) -> (bool, bool) {
    if every == 0 { (false, false) } else { (frame.is_multiple_of(every), frame % every == 1 % every) }
}

#[derive(Clone)]
struct Piece {
    dispatch: Dispatch,
    /// Its program reaches title memory by address: reads, may write.
    memory: [bool; 2],
}

/// What one list holds.
#[derive(Clone, Default)]
pub(crate) struct Log {
    pieces: Vec<Piece>,
    /// Where its first draw stands among them, and its last upscaling, if
    /// that was recorded in a frame read whole.
    first_draw: Option<usize>,
    upscaled: Option<usize>,
    /// Something is not in them; and of that, something before the first draw.
    lacks: bool,
    head_lacks: bool,
    /// Where the textures of its pieces are, by title resource, as they were
    /// found when a piece was recorded: at the submission a resource a slot
    /// was made of may be gone, and its address means nothing.
    places: HashMap<u64, Place>,
}

/// Slot `index` of `heap` names `now`, a piece's: where its texture is, into
/// `into` (what a slot not made from its record yet has is another texture).
pub(super) fn slot(heap: &crate::descriptor::metal::MetalHeap, index: u32, now: &crate::descriptor::metal::SlotNow, into: &mut Vec<(u64, Place)>) {
    if let crate::descriptor::metal::SlotResource::Texture(root) = now.resource
        && !into.iter().any(|p| p.0 == root)
        && let Some(place) = if now.unmade { now.texture.as_deref().map(Place::of) } else { heap.slot_texture(index, Place::of) }
    {
        into.push((root, place));
    }
}

/// A list's own, while it is recorded.
#[derive(Default)]
pub(crate) struct Seam {
    log: Log,
    /// The last pass's targets and the last draw's buffers: said once while they stay.
    last: [Option<Dispatch>; 2],
    /// The dispatch being recorded is kept.
    open: bool,
}

impl Seam {
    /// Whether a piece recorded now is kept.
    fn takes(&mut self, draw: bool) -> bool {
        self.takes_in(draw, reads(crate::frame::current(), every()))
    }

    fn takes_in(&mut self, draw: bool, (whole, head): (bool, bool)) -> bool {
        let at = self.log.pieces.len();
        if draw {
            self.log.first_draw.get_or_insert(at);
        }
        let takes = (whole || head && self.log.first_draw.is_none()) && at < PIECES;
        self.log.lacks |= !takes;
        self.log.head_lacks |= !takes && self.log.first_draw.is_none();
        takes
    }

    fn push(&mut self, dispatch: Dispatch, memory: [bool; 2]) {
        self.log.pieces.push(Piece { dispatch, memory });
    }

    /// The arguments of a dispatch (or of a draw's stage, `!compute`) are
    /// being made: whether what it touches is to be read, for [`Seam::read`].
    pub(super) fn wants(&mut self, compute: bool) -> bool {
        self.open = on() && self.takes(!compute);
        self.open
    }

    /// What it touches, whether its program reaches title memory by address,
    /// and where the textures of its slots are ([`slot`]).
    pub(super) fn read(&mut self, dispatch: Dispatch, memory: [bool; 2], places: Vec<(u64, Place)>) {
        if std::mem::take(&mut self.open) {
            self.log.places.extend(places);
            self.push(dispatch, memory);
        }
    }

    /// The dispatch just read is an indirect one, and reads these (GPU
    /// address, none: not known; and bytes) besides.
    pub(super) fn indirect(&mut self, reads: &[(Option<u64>, u64)]) {
        let Some(p) = self.log.pieces.last_mut().filter(|_| !self.log.lacks) else { return };
        for &(gpu, len) in reads {
            match gpu {
                Some(gpu) => p.dispatch.touch(Domain::Buffer, Access::Read, gpu, len),
                None => p.dispatch.stop("an indirect dispatch's records or count: no wrap".to_owned()),
            }
        }
    }

    /// Work that is no program's (`what`): a pass's targets, a copy, a clear.
    pub(super) fn wrote(&mut self, what: &'static str, textures: &[(u64, Access)], memory: &[(u64, u64, Access)]) {
        let buffers = what == "draw buffers";
        let draw = buffers || what == "pass";
        if !on() || !self.takes(draw) {
            return;
        }
        let d = Dispatch::touching(what, textures, memory);
        if draw {
            let last = &mut self.last[usize::from(buffers)];
            if last.as_ref().is_some_and(|l| l.same(&d)) {
                return;
            }
            *last = Some(d.clone());
        }
        self.named(textures);
        self.push(d, [false; 2]);
    }

    /// Where `textures` are, resources the title names in the call being recorded.
    fn named(&mut self, textures: &[(u64, Access)]) {
        for &(resource, _) in textures {
            if let Some(t) = crate::metal::texture::known(resource as usize as This) {
                self.log.places.insert(resource, Place::of(&t));
            }
        }
    }

    /// The upscaling is recorded: `inputs` read, `output` written.
    pub(super) fn upscaled(&mut self, inputs: &[u64], output: u64) {
        if !on() {
            return;
        }
        let whole = reads(crate::frame::current(), every()).0;
        if !self.takes(false) || !whole {
            return;
        }
        self.last = [None, None];
        self.log.upscaled = Some(self.log.pieces.len());
        let textures: Vec<(u64, Access)> = inputs.iter().map(|&t| (t, Access::Read)).chain([(output, Access::Written)]).collect();
        self.named(&textures);
        self.push(Dispatch::touching(UPSCALE,&textures, &[]), [false; 2]);
    }

    /// Tests: the pieces' dispatches, taken.
    #[cfg(test)]
    pub(super) fn dispatches(&mut self) -> Vec<Dispatch> {
        std::mem::take(&mut self.log.pieces).into_iter().map(|p| p.dispatch).collect()
    }

    /// What the list holds, for the submission (none: nothing of ours).
    pub(super) fn log(&self) -> Option<Log> {
        (!self.log.pieces.is_empty() || self.log.lacks || self.log.first_draw.is_some()).then(|| self.log.clone())
    }
}

const UPSCALE: &str = "upscale";

/// Where a texture is: its Metal texture, its title memory, whether it is in the pool.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Place {
    texture: u64,
    memory: Option<(u64, u64)>,
    pooled: bool,
    /// Its width, height and Metal format, to know it by.
    look: (u32, u32, u64),
}

impl Place {
    fn of(t: &crate::metal::texture::MetalTexture) -> Place {
        Place {
            texture: t.handle,
            memory: t.memory_range().map(|(a, b)| (a as u64, b as u64)),
            pooled: t.in_pool(),
            look: (t.width, t.height, t.format),
        }
    }
}

/// What a piece touches, as the submission finds it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum What {
    Buffer(u64, u64),
    /// By its title resource (0: none, the presented picture).
    Texture(u64, Place),
}

/// A piece of the head or the tail.
#[derive(Clone, Debug, Default)]
struct Done {
    name: String,
    touches: Vec<(Access, What)>,
    open: bool,
    slots: Slots,
}

/// `p`, with where its textures are (one not in `places`: known by its resource alone).
fn done(p: &Piece, places: &HashMap<u64, Place>) -> Done {
    let (name, ranges, stops) = p.dispatch.parts();
    Done {
        slots: p.dispatch.slots,
        name: name.replace(' ', "-"),
        touches: ranges
            .into_iter()
            .map(|(domain, access, start, end)| {
                let what = match domain {
                    Domain::Buffer => What::Buffer(start, end),
                    Domain::Texture => What::Texture(start, places.get(&start).copied().unwrap_or_default()),
                };
                (access, what)
            })
            .collect(),
        open: p.memory != [false; 2] || !stops.is_empty(),
    }
}

/// How two things touched meet, and where: not at all, or the way's name,
/// the start and the length.
fn meet(a: What, b: What) -> Option<(&'static str, u64, u64)> {
    let shared = |a: (u64, u64), b: (u64, u64)| {
        let (start, end) = (a.0.max(b.0), a.1.min(b.1));
        (start < end).then(|| (start, end - start))
    };
    match (a, b) {
        (What::Buffer(a0, a1), What::Buffer(b0, b1)) => shared((a0, a1), (b0, b1)).map(|(at, n)| ("buffer", at, n)),
        (What::Texture(ra, a), What::Texture(rb, b)) => {
            let (at, n) = a.memory.zip(b.memory).and_then(|(a, b)| shared(a, b)).unwrap_or((0, 0));
            // (By the title's resource only where a texture is not known: its address may be another's later.)
            let known = a.texture != 0 && b.texture != 0;
            if if known { a.texture == b.texture } else { ra != 0 && ra == rb } {
                // (With no title memory known: its title resource, of no length.)
                Some(("same", if n == 0 { rb } else { at }, n))
            } else if n == 0 {
                None
            } else {
                Some((if a.pooled && b.pooled { "alias" } else { "memory" }, at, n))
            }
        }
        // (A texture's Metal memory is not a buffer's, whatever title memory both have.)
        _ => None,
    }
}

/// A frame's end, waiting for the next one's beginning; and that beginning.
#[derive(Default)]
struct Pair {
    frame: u64,
    tail: Vec<Done>,
    tail_lacks: bool,
    head: Vec<Done>,
    head_lacks: bool,
}

/// The submissions as they come.
#[derive(Default)]
struct State {
    /// The tail under way: none before the frame's upscaling.
    tail: Option<(Vec<Done>, bool)>,
    pair: Option<Pair>,
}

impl State {
    /// A list is submitted. Gives the pair its first draw ends, and why.
    fn list(&mut self, log: &Log) -> Option<(Pair, &'static str)> {
        let mut ended = None;
        if let Some(pair) = &mut self.pair {
            let upto = log.first_draw.unwrap_or(log.pieces.len());
            pair.head.extend(log.pieces[..upto].iter().map(|p| done(p, &log.places)));
            pair.head_lacks |= log.head_lacks;
            if log.first_draw.is_some() {
                ended = Some("draw");
            } else if pair.head.len() >= PIECES {
                ended = Some("full");
            }
        }
        let from = match log.upscaled {
            Some(at) => {
                self.tail = Some((Vec::new(), false));
                at
            }
            None => 0,
        };
        if let Some((tail, lacks)) = &mut self.tail {
            tail.extend(log.pieces[from..].iter().map(|p| done(p, &log.places)));
            *lacks |= log.lacks;
        }
        ended.and_then(|why| self.pair.take().map(|p| (p, why)))
    }

    /// A present of frame `frame` that reads `shown`. Gives the pair it
    /// ends, if no draw has.
    fn present(&mut self, frame: u64, shown: Option<Place>) -> Option<(Pair, &'static str)> {
        let before = self.pair.take().map(|p| (p, "present"));
        if let Some((mut tail, tail_lacks)) = self.tail.take() {
            tail.push(Done { name: "present".to_owned(), touches: shown.map(|p| (Access::Read, What::Texture(0, p))).into_iter().collect(), ..Done::default() });
            self.pair = Some(Pair { frame, tail, tail_lacks, ..Pair::default() });
        }
        before
    }
}

static STATE: Mutex<State> = Mutex::new(State { tail: None, pair: None });

fn say(pair: Option<(Pair, &'static str)>) {
    let Some((pair, end)) = pair else { return };
    let lines = move || {
        let (line, found) = line(&pair, end);
        tracing::info!("{line}");
        if let Some(total) = TOTAL.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Total::default).add(found) {
            tracing::info!("{total}");
        }
    };
    if let Err(e) = std::thread::Builder::new().name("frame seam".into()).spawn(lines) {
        tracing::warn!(error = %e, "VICTORY_FRAME_SEAM: no thread to say a frame's end; it is left out");
    }
}

/// The lists of a submission, one by one in their order (`metal::queue::execute`).
pub(crate) fn executed(log: &Log) {
    say(STATE.lock().unwrap_or_else(|e| e.into_inner()).list(log));
}

/// A present of frame `frame`, after the lists submitted before it.
pub(crate) fn presented(frame: u64, shown: Option<&crate::metal::texture::MetalTexture>) {
    say(STATE.lock().unwrap_or_else(|e| e.into_inner()).present(frame, shown.map(Place::of)));
}

/// What a pair came to, for the total.
#[derive(Default)]
struct Found {
    lacks: bool,
    open: bool,
    /// Pairs of ranges that meet after the upscaling, sure and may; and with it.
    after: [u64; 2],
    upscale: u64,
    /// What meets after the upscaling, each once: the resources of the head,
    /// and the pieces by name.
    resources: BTreeSet<String>,
    pieces: BTreeSet<String>,
    /// The pieces' meetings, those that are sure and those only possible.
    by: [BTreeSet<String>; 2],
    slots: Slots,
}

/// All pairs since the start.
#[derive(Default)]
struct Total {
    pairs: u64,
    lacks: u64,
    /// Of the pairs that lack nothing: with no meeting after the upscaling
    /// (and nothing open; with something open), with none with the
    /// upscaling either, with a sure one, with only possible ones.
    none: [u64; 2],
    none_upscale: u64,
    sure: u64,
    may: u64,
    resources: HashMap<String, u64>,
    pieces: HashMap<String, u64>,
    by: [HashMap<String, u64>; 2],
    slots: Slots,
}

static TOTAL: Mutex<Option<Total>> = Mutex::new(None);

impl Total {
    /// One pair more. Every 16th gives the line.
    fn add(&mut self, f: Found) -> Option<String> {
        self.pairs += 1;
        if f.lacks {
            self.lacks += 1;
        } else {
            if f.after == [0; 2] {
                self.none[usize::from(f.open)] += 1;
                self.none_upscale += u64::from(f.upscale == 0);
            } else if f.after[0] != 0 {
                self.sure += 1;
            } else {
                self.may += 1;
            }
            self.slots.add(&f.slots);
            let [sure, may] = &mut self.by;
            let [f_sure, f_may] = f.by;
            for (all, now) in [(&mut self.resources, f.resources), (&mut self.pieces, f.pieces), (sure, f_sure), (may, f_may)] {
                for name in now {
                    if all.len() < PIECES || all.contains_key(&name) {
                        *all.entry(name).or_default() += 1;
                    }
                }
            }
        }
        self.pairs.is_multiple_of(16).then(|| self.line())
    }

    fn line(&self) -> String {
        let top = |all: &HashMap<String, u64>| {
            let mut all: Vec<_> = all.iter().collect();
            all.sort_unstable_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            let said: Vec<String> = all.iter().take(24).map(|(name, n)| format!("{name}x{n}")).collect();
            if said.is_empty() { "-".to_owned() } else { said.join(";") }
        };
        // In how many pairs a meeting is: how many meetings are in as many.
        let spread = |all: &HashMap<String, u64>| {
            let mut by: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
            all.values().for_each(|&n| *by.entry(n).or_default() += 1);
            let said: Vec<String> = by.iter().map(|(pairs, n)| format!("{pairs}:{n}")).collect();
            if said.is_empty() { "-".to_owned() } else { said.join(",") }
        };
        format!(
            "frame seam total: pairs={} lacks={} none={} none_open={} none_upscale={} sure={} may={} resources={} pieces={} sure_in={} may_in={} slots={}",
            self.pairs,
            self.lacks,
            self.none[0],
            self.none[1],
            self.none_upscale,
            self.sure,
            self.may,
            top(&self.resources),
            top(&self.pieces),
            spread(&self.by[0]),
            spread(&self.by[1]),
            self.slots.words(),
        )
    }
}

/// The line of a pair, and what it came to.
fn line(pair: &Pair, end: &str) -> (String, Found) {
    let mut found = Found { lacks: pair.tail_lacks || pair.head_lacks, ..Found::default() };
    // (sure, may) after the upscaling, and with it.
    let (mut after, mut upscale, mut memory) = ([0u64; 2], [0u64; 2], 0u64);
    let mut first: Option<usize> = None;
    // By the two pieces' names, the hazard, whether it is sure and how: the
    // first two pieces, the first place, and how many.
    type Key<'a> = (&'a str, &'a str, &'static str, bool, &'static str);
    let mut meets: Vec<(Key, (usize, usize, u64, u64), u64)> = Vec::new();
    let mut at: HashMap<Key, usize> = HashMap::new();
    for (j, h) in pair.head.iter().enumerate() {
        for (i, t) in pair.tail.iter().enumerate() {
            for &(ta, tw) in &t.touches {
                for &(ha, hw) in &h.touches {
                    if ta == Access::Read && ha == Access::Read {
                        continue;
                    }
                    let Some((how, start, len)) = meet(tw, hw) else { continue };
                    let sure = ta != Access::MayWrite && ha != Access::MayWrite;
                    if how == "memory" {
                        memory += 1;
                    } else if t.name == UPSCALE {
                        upscale[usize::from(!sure)] += 1;
                    } else {
                        after[usize::from(!sure)] += 1;
                        first.get_or_insert(j);
                    }
                    let hazard = match (ta, ha) {
                        (Access::Read, _) => "war",
                        (_, Access::Read) => "raw",
                        _ => "waw",
                    };
                    if how != "memory" && t.name != UPSCALE {
                        found.resources.insert(match hw {
                            What::Buffer(at, end) => format!("{how}:{at:#x}+{}", end - at),
                            What::Texture(resource, Place { look: (w, h, format), .. }) => format!("{how}:{resource:#x}:{w}x{h}:f{format}"),
                        });
                        let pieces = format!("{}<{}:{hazard}:{how}", t.name, h.name);
                        found.by[usize::from(!sure)].insert(pieces.clone());
                        found.pieces.insert(pieces);
                    }
                    let key = (t.name.as_str(), h.name.as_str(), hazard, sure, how);
                    let k = *at.entry(key).or_insert_with(|| {
                        meets.push((key, (i, j, start, len), 0));
                        meets.len() - 1
                    });
                    meets[k].2 += 1;
                }
            }
        }
    }
    // What the GPU would meet first, the sure ones before.
    meets.sort_by_key(|m| (m.0.4 == "memory", m.0.0 == UPSCALE, !m.0.3));
    let or_none = |text: String| if text.is_empty() { "-".to_owned() } else { text };
    let mut open_head: Vec<&str> = Vec::new();
    for h in pair.head.iter().filter(|h| h.open) {
        if !open_head.contains(&h.name.as_str()) {
            open_head.push(&h.name);
        }
    }
    let said: Vec<String> = meets
        .iter()
        .take(SAID)
        .map(|((t, h, hazard, sure, how), (i, j, start, len), n)| format!("{t}@{i}<{h}@{j}:{hazard}:{}:{how}:{start:#x}+{len}x{n}", if *sure { "sure" } else { "may" }))
        .collect();
    // Those not said, by hazard and whether sure.
    let mut unsaid: std::collections::BTreeMap<(&str, bool), u64> = std::collections::BTreeMap::new();
    meets.iter().skip(SAID).for_each(|m| *unsaid.entry((m.0.2, !m.0.3)).or_default() += 1);
    let unsaid: Vec<String> = unsaid.iter().map(|((hazard, may), n)| format!("{hazard}:{}x{n}", if *may { "may" } else { "sure" })).collect();
    let slots = |pieces: &[Done]| {
        let mut all = Slots::NONE;
        pieces.iter().for_each(|p| all.add(&p.slots));
        all
    };
    // What else of the head touches a target of the tail's that the head clears.
    let mut cleared: Vec<String> = Vec::new();
    for (j, clear) in pair.head.iter().enumerate().filter(|(_, h)| h.name == "clear") {
        for &(_, target) in &clear.touches {
            let met = |other: What| meet(target, other).is_some_and(|(how, ..)| how != "memory");
            let What::Texture(resource, _) = target else { continue };
            if !pair.tail.iter().flat_map(|t| &t.touches).any(|&(_, w)| met(w)) {
                continue;
            }
            let mut by: Vec<String> = Vec::new();
            for (k, h) in pair.head.iter().enumerate().filter(|&(k, _)| k != j) {
                for (access, letter) in [(Access::Read, 'R'), (Access::MayWrite, 'M'), (Access::Written, 'W')] {
                    if h.touches.iter().any(|&(a, w)| a == access && met(w)) {
                        by.push(format!("{}@{k}:{letter}", h.name));
                    }
                }
            }
            cleared.push(format!("{resource:#x}@{j}:{}", or_none(by.join(","))));
        }
    }
    let (tail_slots, head_slots) = (slots(&pair.tail), slots(&pair.head));
    found.slots = tail_slots;
    found.slots.add(&head_slots);
    found.after = after;
    found.upscale = upscale[0] + upscale[1];
    found.open = pair.tail.iter().chain(&pair.head).any(|p| p.open);
    let line = format!(
        "frame seam: frame={} tail={} head={} end={end} lacks={} sure={} may={} memory={memory} upscale={}/{} open={}/{} open_head={} first={} meets={} more={} more_by={} tail_slots={} head_slots={} cleared={}",
        pair.frame,
        pair.tail.len(),
        pair.head.len(),
        match (pair.tail_lacks, pair.head_lacks) {
            (false, false) => "-",
            (true, false) => "tail",
            (false, true) => "head",
            (true, true) => "both",
        },
        after[0],
        after[1],
        upscale[0],
        upscale[1],
        pair.tail.iter().filter(|t| t.open).count(),
        pair.head.iter().filter(|h| h.open).count(),
        or_none(open_head.join(",")),
        first.map_or_else(|| "-".to_owned(), |j| format!("{j}:{}", pair.head[j].name)),
        or_none(said.join(";")),
        meets.len().saturating_sub(SAID),
        or_none(unsaid.join(";")),
        tail_slots.words(),
        head_slots.words(),
        or_none(cleared.join(";")),
    );
    (line, found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Access::{MayWrite, Read, Written};

    fn piece(name: &str, touches: &[(Domain, Access, u64, u64)], memory: [bool; 2]) -> Piece {
        let mut dispatch = Dispatch::of(name);
        for &(d, a, start, len) in touches {
            dispatch.touch(d, a, start, len);
        }
        Piece { dispatch, memory }
    }

    /// Resource 1 and 2 are two textures of the pool in some of the same
    /// memory, 3 has the same title memory and Metal memory of its own.
    fn place(r: u64) -> Place {
        Place { texture: 100 + r, memory: Some((0x1000 * r.min(2), 0x3000)), pooled: r < 3, look: (64, 32, 70) }
    }

    #[test]
    fn frames_are_read_by_twos() {
        assert_eq!(reads(8, 0), (false, false));
        assert_eq!([7, 8, 9, 10].map(|f| reads(f, 8)), [(false, false), (true, false), (false, true), (false, false)]);
        assert_eq!([7, 8].map(|f| reads(f, 1)), [(true, true); 2]);
    }

    /// A list recorded in a frame whose compute alone is read ends at its
    /// first draw; what is after it is told to lack.
    #[test]
    fn a_head_is_read_up_to_its_first_draw() {
        let mut s = Seam::default();
        assert!(s.log().is_none());
        for (draw, kept) in [(false, true), (false, true), (true, false), (false, false)] {
            assert_eq!(s.takes_in(draw, (false, true)), kept);
            if kept {
                s.push(Dispatch::of("a"), [false; 2]);
            }
        }
        let log = s.log().expect("a log");
        assert_eq!((log.pieces.len(), log.first_draw, log.lacks, log.head_lacks), (2, Some(2), true, false));
        // In a frame not read: nothing, and it says so.
        let mut s = Seam::default();
        assert!(!s.takes_in(false, (false, false)));
        assert!(!s.takes_in(true, (false, false)));
        assert_eq!(s.log().map(|l| (l.pieces.len(), l.first_draw, l.lacks, l.head_lacks)), Some((0, Some(0), true, true)));
    }

    #[test]
    fn a_frames_end_is_met_with_the_next_ones_beginning() {
        use Domain::{Buffer, Texture};
        let mut s = State::default();
        // Before the upscaling: not of the tail. After it: a draw that reads texture 1.
        let end = Log {
            pieces: vec![
                piece("early", &[(Buffer, Written, 0x9000, 64)], [false; 2]),
                piece(UPSCALE, &[(Texture, Read, 1, 1), (Texture, Written, 3, 1)], [false; 2]),
                piece("draw aaaa", &[(Texture, Read, 3, 1), (Buffer, Read, 0x100, 0x100)], [true, false]),
                piece("bbbb", &[(Buffer, Written, 0x800, 0x100)], [false; 2]),
            ],
            first_draw: Some(2),
            upscaled: Some(1),
            places: [1, 3].map(|r| (r, place(r))).into(),
            ..Log::default()
        };
        assert!(s.list(&end).is_none());
        assert!(s.present(8, Some(place(3))).is_none());
        let mut begin = Log {
            pieces: vec![
                piece("copy", &[(Buffer, Read, 0x9000, 64)], [false; 2]),
                piece("cccc", &[(Buffer, MayWrite, 0x180, 0x10), (Buffer, Read, 0x840, 0x10)], [false, true]),
            ],
            ..Log::default()
        };
        begin.pieces[0].dispatch.slot(false, crate::descriptor::metal::SlotResource::Null, true, Read);
        assert!(s.list(&begin).is_none(), "the head goes on through lists with no draw");
        let next = Log { pieces: vec![piece("dddd", &[(Texture, Written, 2, 1)], [false; 2])], first_draw: Some(1), lacks: true, places: [(2, place(2))].into(), ..Log::default() };
        let (pair, why) = s.list(&next).expect("the draw ends the head");
        let (said, found) = line(&pair, why);
        let mut total = Total::default();
        assert!(total.add(found).is_none());
        for n in 0..15 {
            // Then: one that lacks, and with nothing that meets, one open, the others whole.
            let said = total.add(Found { lacks: n == 0, open: n == 1, upscale: u64::from(n == 2), ..Found::default() });
            assert_eq!(said.is_some(), n == 14);
        }
        assert_eq!(
            total.line(),
            "frame seam total: pairs=16 lacks=1 none=13 none_open=1 none_upscale=13 sure=1 may=0 \
             resources=buffer:0x180+16x1;buffer:0x840+16x1 pieces=bbbb<cccc:raw:bufferx1;draw-aaaa<cccc:war:bufferx1 \
             sure_in=1:1 may_in=1:1 slots=heap:R:1/1/0"
        );
        assert_eq!(
            said,
            "frame seam: frame=8 tail=4 head=3 end=draw lacks=- sure=1 may=1 memory=3 upscale=1/0 open=1/1 open_head=cccc first=1:cccc \
             meets=bbbb@2<cccc@1:raw:sure:buffer:0x840+16x1;draw-aaaa@1<cccc@1:war:may:buffer:0x180+16x1;\
             upscale@0<dddd@2:war:sure:alias:0x2000+4096x1;draw-aaaa@1<dddd@2:war:sure:memory:0x2000+4096x1;\
             present@3<dddd@2:war:sure:memory:0x2000+4096x1;upscale@0<dddd@2:waw:sure:memory:0x2000+4096x1 more=0 more_by=- tail_slots=- head_slots=heap:R:1/1/0 cleared=-"
        );
        // A frame with no upscaling read has no tail; a head with no draw ends at the next present.
        assert!(s.present(9, None).is_none());
        s.list(&end);
        s.present(16, None);
        s.list(&Log { lacks: true, head_lacks: true, ..Log::default() });
        let (pair, why) = s.present(17, None).expect("the present ends the head");
        assert_eq!((pair.head.len(), pair.head_lacks, pair.tail_lacks, why), (0, true, false, "present"));
    }

    /// Of a target the tail reads and the head clears, the line says who else
    /// of the head touches it, and on which side of the clear; not of one the
    /// tail leaves alone.
    #[test]
    fn a_cleared_targets_other_uses_are_said() {
        use Domain::Texture;
        let one = |name: &str, touches: &[(Domain, Access, u64, u64)]| done(&piece(name, touches, [false; 2]), &[(1, place(1)), (5, place(9))].into());
        let pair = Pair {
            frame: 8,
            tail: vec![one("draw aaaa", &[(Texture, Read, 1, 1)])],
            head: vec![
                one("bbbb", &[(Texture, Read, 1, 1)]),
                one("clear", &[(Texture, Written, 1, 1)]),
                one("clear", &[(Texture, Written, 5, 1)]),
                one("cccc", &[(Texture, Read, 1, 1), (Texture, MayWrite, 1, 1), (Texture, Read, 5, 1)]),
            ],
            ..Pair::default()
        };
        let (said, _) = line(&pair, "draw");
        assert!(said.ends_with(" cleared=0x1@1:bbbb@0:R,cccc@3:R,cccc@3:M"), "{said}");
    }

    #[test]
    fn the_same_texture_meets_itself() {
        assert_eq!(meet(What::Texture(7, Place::default()), What::Texture(7, Place::default())).map(|m| m.0), Some("same"));
        assert_ne!(meet(What::Texture(7, place(4)), What::Texture(7, place(5))).map(|m| m.0), Some("same"), "an address used again");
        assert_eq!(meet(What::Texture(0, place(5)),What::Texture(9, place(5))).map(|m| m.0), Some("same"));
        assert_eq!(meet(What::Texture(7, Place::default()), What::Texture(8, Place::default())), None);
        assert_eq!(meet(What::Buffer(0, 16), What::Buffer(16, 32)), None);
    }
}
