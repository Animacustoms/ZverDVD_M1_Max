//! mac: `VICTORY_LIGHT_SETS=<hash>,<hash>` (log only, off by default; the
//! specification of 21 December for the light's sets): what the chains of compute
//! dispatches that begin with the title programs named read and write, and
//! where the two meet, to tell whether the second chain (the volumetric
//! light) could run beside the first (the clustered light and the shadows
//! after it).
//!
//! A chain is a dispatch of a program named (by its 16-digit hash; A the
//! first, B the second) and the compute dispatches after it in the same
//! command list, up to the list's first draw or its end. Each one is a
//! place of its chain, numbered from 0. Every 8th frame (by the frame its
//! chain begins in) each place's dispatch is read in
//! `Recording::arguments_into`:
//!
//! - its root views, by GPU address range: read, or may be written for an
//!   unordered one;
//! - its table slots, by what the slot names when the dispatch is recorded
//!   (`MetalHeap::slot_now`: by the title's record where our slot is not made
//!   from it yet; how many were so, the line says);
//! - the resources its program takes from the resource heap
//!   (`HostShader::heap_uses`, translated with the switch): the heap index
//!   of each is worked out from the dispatch's user data by the programs
//!   the translator made of it, every choice of them; the slot's buffer by
//!   GPU address range, its texture by the title resource.
//!
//! A resource is written where a store or an atomic of the program goes
//! through it, may be written where it is only opened for unordered access.
//! What is said of a meeting says whether it holds only on "may be
//! written". Not seen: what a program reads or writes at an address it works
//! out (through the page table), and what the title writes into a slot
//! between the recording and the GPU's reading.
//!
//! The sets of a window (the 5 s of a frame summary) are the union over its
//! sampled frames. Without the switch: one load of a flag a dispatch.
//!
//! What chain A writes at addresses its programs work out (the clustered
//! light's first program marks the pages it writes through the page table
//! in the written-pages bitmap, `crate::metal::pages`): in a sampled run the
//! bitmap is copied into a buffer of ours before the chain's first dispatch
//! and into another after its last (in the list's own commands, in their
//! order), and the pages marked in the second and not in the first are
//! written by the chain (or by work that ran beside it). Marks the
//! submission takes from the bitmap meanwhile (`pages::drain_bitmap`) are
//! kept for the snapshot while it is open and counted in (and those found
//! only so counted apart: drained before the first copy ran, they may be
//! older). The copies are read once the GPU has set a flag word of ours,
//! copied in after them, and has finished what was submitted by then
//! (given up 600 frames on); a snapshot left open
//! (its list reset in the middle of chain A) is dropped after 600 frames
//! and counted. The pages, by title address, are met with chain B's ranges
//! through their wraps' GPU addresses; those with no wrap now are counted.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// The two programs that begin a chain, by hash (A, then B), if the switch
/// names any.
fn chains() -> &'static [Option<String>; 2] {
    static CHAINS: OnceLock<[Option<String>; 2]> = OnceLock::new();
    CHAINS.get_or_init(|| {
        let made = parse(std::env::var("VICTORY_LIGHT_SETS").ok().as_deref());
        if made.iter().any(Option::is_some) {
            tracing::info!(
                a = made[0].as_deref().unwrap_or("-"),
                b = made[1].as_deref().unwrap_or("-"),
                "VICTORY_LIGHT_SETS: the chains of compute dispatches from these programs are read every 8th frame (the \"light sets\" line after the frame summary)"
            );
        }
        made
    })
}

/// The switch's value: two 16-digit hashes, a comma between (either may be
/// left out); anything else names nothing.
fn parse(value: Option<&str>) -> [Option<String>; 2] {
    let mut out = [None, None];
    let Some(value) = value else { return out };
    for (k, hash) in value.split(',').map(str::trim).take(2).enumerate() {
        if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            out[k] = Some(hash.to_ascii_lowercase());
        }
    }
    out
}

/// Whether the switch names a program (the translations then list their
/// heap resources: `crate::shader_cache`).
/// (And `VICTORY_CHAIN_PLACES` and `VICTORY_FRAME_SEAM`, which read their
/// dispatches by the same translations: `super::chain_places`,
/// `super::frame_seam`.)
pub(crate) fn on() -> bool {
    sets_on() || super::chain_places::on() || super::frame_seam::on()
}

/// Whether the switch itself names a program.
fn sets_on() -> bool {
    chains().iter().any(Option::is_some)
}

/// Which chain program `hash` begins, if any.
fn chain_of(hash: &str) -> Option<usize> {
    chains().iter().position(|c| c.as_deref() == Some(hash))
}

/// What a range is to its dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Access {
    Read,
    /// Opened for unordered access, with no store or atomic found on it.
    MayWrite,
    Written,
}

/// Buffers by GPU address range, textures by their title resource (a range
/// of one).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Domain {
    Buffer,
    Texture,
}

/// The slots looked at, by whose they are (a table's, one the program takes
/// from the heap itself) and by [`Access`]: all, those the title had changed
/// since they were last made (what they were made from says nothing of
/// them: they are read by their records), and those not known.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Slots([[[u64; 3]; 3]; 2]);

impl Slots {
    pub(super) const NONE: Slots = Slots([[[0; 3]; 3]; 2]);

    pub(super) fn add(&mut self, other: &Slots) {
        for (all, now) in self.0.iter_mut().flatten().flatten().zip(other.0.iter().flatten().flatten()) {
            *all += now;
        }
    }

    /// `table:R:<all>/<changed>/<unknown>;heap:W:...`, those there are; `-`: none.
    pub(super) fn words(&self) -> String {
        let said: Vec<String> = ["table", "heap"]
            .iter()
            .zip(&self.0)
            .flat_map(|(whose, by)| ["R", "M", "W"].iter().zip(by).map(move |(access, n)| (whose, access, n)))
            .filter(|(.., n)| n[0] != 0)
            .map(|(whose, access, n)| format!("{whose}:{access}:{}/{}/{}", n[0], n[1], n[2]))
            .collect();
        if said.is_empty() { "-".to_owned() } else { said.join(";") }
    }
}

/// What a sampled dispatch was seen to touch, and its counts.
#[derive(Clone, Default)]
pub(super) struct Dispatch {
    hash: String,
    ranges: Vec<(Domain, Access, u64, u64)>,
    /// The user data the dispatch's program reads (its constants).
    pub(super) user: Vec<u32>,
    /// Heap resources whose index is of no form worked out, whose index
    /// programs read title memory (and of those, what could not be read),
    /// with more than one choice of index, and slots whose content is not
    /// known.
    not_of_form: u64,
    from_memory: u64,
    memory_unread: u64,
    choices: u64,
    unknown_slots: u64,
    /// Everything counted in `not_of_form` and `unknown_slots`, by why, and
    /// the heap resources and slots looked at in all.
    stops: std::collections::BTreeMap<String, u64>,
    looked: u64,
    pub(super) slots: Slots,
    /// A draw's stage of W (counted apart); and, for a dispatch that keeps
    /// only what it may write (none now: N-560 takes draws' reads too), the
    /// reads not taken.
    draw: bool,
    writes_only: bool,
    reads_not_taken: u64,
}

impl Dispatch {
    pub(super) fn touch(&mut self, domain: Domain, access: Access, start: u64, len: u64) {
        if self.writes_only && access == Access::Read {
            self.reads_not_taken += 1;
            return;
        }
        if len != 0 {
            self.ranges.push((domain, access, start, start.saturating_add(len)));
        }
    }

    /// One more not worked out, for `why`.
    pub(super) fn stop(&mut self, why: String) {
        *self.stops.entry(why).or_default() += 1;
    }

    /// Of program `hash`, with nothing read yet.
    pub(super) fn of(hash: &str) -> Dispatch {
        Dispatch { hash: hash.to_owned(), ..Dispatch::default() }
    }

    pub(super) fn hash(&self) -> &str {
        &self.hash
    }

    /// The same, named as a draw's stage.
    pub(super) fn of_draw(mut self) -> Dispatch {
        if !self.hash.starts_with("draw ") {
            self.hash.insert_str(0, "draw ");
        }
        self
    }

    /// Whether it is of the same name and touches the same.
    pub(super) fn same(&self, other: &Dispatch) -> bool {
        self.hash == other.hash && self.ranges == other.ranges
    }

    /// Work that is no program's (`what`): title resources (textures, 0: none)
    /// and title memory ranges written and read.
    pub(super) fn touching(what: &str, textures: &[(u64, Access)], memory: &[(u64, u64, Access)]) -> Dispatch {
        let mut d = Dispatch::of(what);
        for &(resource, access) in textures {
            if resource != 0 {
                d.touch(Domain::Texture, access, resource, 1);
            }
        }
        for &(va, len, access) in memory {
            match crate::metal::memory::peek(va) {
                Some((gpu, left)) => d.touch(Domain::Buffer, access, gpu, len.min(left)),
                None => {
                    d.unknown_slots += 1;
                    d.looked += 1;
                    d.stop(format!("title memory with no wrap, {access:?}"));
                }
            }
        }
        d
    }

    /// Its program, its ranges (those of a domain and an access that touch as
    /// one) and what was not worked out, by why (`super::chain_places`).
    #[allow(clippy::type_complexity)]
    pub(super) fn parts(&self) -> (&str, Vec<(Domain, Access, u64, u64)>, &std::collections::BTreeMap<String, u64>) {
        let mut ranges = self.ranges.clone();
        merge(&mut ranges);
        (&self.hash, ranges, &self.stops)
    }

    /// What a slot names now (`MetalHeap::slot_now`), touched so: a slot of
    /// a table of the title's or one the program takes from the heap itself,
    /// which the title had `changed` since it was last made.
    pub(super) fn slot(&mut self, table: bool, held: crate::descriptor::metal::SlotResource, changed: bool, access: Access) {
        use crate::descriptor::metal::SlotResource;
        self.looked += 1;
        let counted = &mut self.slots.0[usize::from(!table)][access as usize];
        counted[0] += 1;
        counted[1] += u64::from(changed);
        counted[2] += u64::from(held == SlotResource::Unknown);
        if held == SlotResource::Unknown {
            self.stop(format!("slot's content not known, {access:?}"));
        }
        match held {
            SlotResource::Buffer(gpu, bytes) => self.touch(Domain::Buffer, access, gpu, bytes),
            SlotResource::Texture(root) => self.touch(Domain::Texture, access, root, 1),
            SlotResource::Null => {}
            SlotResource::Unknown => self.unknown_slots += 1,
        }
    }

    /// The program's heap resources: each index worked out from the user
    /// data by every choice of its programs; `root` answers a program's
    /// read of a root view's dword (`None`: not read), `slot` what a heap
    /// slot holds.
    pub(super) fn heap_uses(
        &mut self,
        uses: &[victory_shader::emit::HeapUse],
        root: &mut dyn FnMut(u32, u32) -> Option<u32>,
        slot: &mut dyn FnMut(u32) -> (crate::descriptor::metal::SlotResource, bool),
    ) {
        use victory_shader::emit::host_slot::{Load, loads, run_with};
        for u in uses {
            let access = if u.written {
                Access::Written
            } else if u.unordered {
                Access::MayWrite
            } else {
                Access::Read
            };
            let what = if u.texture { "texture" } else { "buffer" };
            if u.programs.is_empty() {
                self.not_of_form += 1;
                self.looked += 1;
                self.stop(format!("{}, {what} {access:?}", u.stop));
                continue;
            }
            if u.programs.len() > 1 {
                self.choices += 1;
            }
            let user = std::mem::take(&mut self.user);
            for program in &u.programs {
                let memory = loads(program);
                self.from_memory += u64::from(memory);
                let mut unread = "no load";
                let index = run_with(program, &user, &mut |load| match load {
                    Load::Root { param, offset } => {
                        unread = "a root view's dword not read";
                        root(param, offset)
                    }
                    // (The dword of a heap buffer view, or of the stride table: not read here.)
                    Load::Heap { .. } => {
                        unread = "the dword of a heap buffer view";
                        None
                    }
                    Load::Stride { .. } => {
                        unread = "the stride table's dword";
                        None
                    }
                });
                if index.is_none() {
                    self.looked += 1;
                    self.stop(format!("run: {unread}, {what} {access:?}"));
                }
                match index {
                    // As the shader clamps it: past the heap, the last slot (a review's note).
                    Some(index) => {
                        let (held, changed) = slot(index.min(victory_shader::emit::HEAP_VIEWS - 1));
                        self.slot(false, held, changed, access);
                    }
                    // Counted, not left out unsaid (a review's note).
                    None if memory => {
                        self.memory_unread += 1;
                        self.not_of_form += 1;
                    }
                    None => self.not_of_form += 1,
                }
            }
            self.user = user;
        }
    }
}

/// A list's chain under way: which, its place count, whether its frame is
/// sampled, and the places read. Given to the window when it ends (a draw,
/// another chain, the list's close; dropped with its recording otherwise).
#[derive(Default)]
pub(crate) struct Chain {
    which: Option<usize>,
    places: u32,
    sampled: bool,
    read: Vec<(u32, Dispatch)>,
    /// A snapshot of the written-pages bitmap was taken before this run
    /// (chain A, sampled): the one after is taken at its end.
    snapping: bool,
    /// W: what the list does in sampled frames, in its order, for the
    /// submission to cut at the chains' ends and starts ([`executed`]); the
    /// frame of its first piece; the dispatch handed out is not of a chain.
    log: Vec<Piece>,
    log_frame: u64,
    other_open: bool,
    /// The pieces were given to a submission already.
    given: bool,
    /// `VICTORY_FRAME_SEAM`'s pieces of the list, told the same passes, copies and clears.
    pub(super) seam: super::frame_seam::Seam,
}

/// A piece of a list's work in a sampled frame.
pub(crate) enum Piece {
    /// Work that is not of a chain: a compute dispatch or draw (by its
    /// program), a pass's targets, a copy or a clear.
    Other(Dispatch),
    /// Chain `k`'s first dispatch, and its end.
    Start(usize),
    End(usize),
}

/// A list's pieces, given to [`executed`] in the order lists are submitted.
pub(crate) struct Log {
    frame: u64,
    pieces: Vec<Piece>,
}

/// The snapshots of the written-pages bitmap around a sampled run of chain
/// A: the two buffers of ours, the words copied, and where it stands.
struct Snap {
    buffers: Option<(super::super::metal::pages::Ours, super::super::metal::pages::Ours)>,
    words: usize,
    /// 0: none under way; 1: the copy before is recorded; 2: both are, in
    /// the run of this frame (`frame`).
    state: u8,
    frame: u64,
    /// What `drain_bitmap` took from the bitmap while the snapshot was open.
    drained: Vec<u64>,
    /// The frame of the copy before; the serial the copies wait for (0:
    /// not taken yet).
    opened: u64,
    target: u64,
    /// The word the GPU sets after the copy after (a review's flag): at
    /// 0 the CPU's zero, at 8 the word copied in (1), at 16 the one it sets
    /// after the copy at chain B's start (state 3), W's. Read only once it
    /// is set, whenever the list was submitted.
    flag: Option<crate::metal::pages::Ours>,
    /// W's: the bitmap at chain B's first dispatch of the frame (state 3),
    /// and whether the submission put chain A's end before it ([`executed`]).
    at_b: Option<crate::metal::pages::Ours>,
    w_ordered: bool,
}

static SNAP: Mutex<Snap> =
    Mutex::new(Snap {
    buffers: None,
    words: 0,
    state: 0,
    frame: 0,
    drained: Vec::new(),
    opened: 0,
    target: 0,
    flag: None,
    at_b: None,
    w_ordered: false,
});

impl Snap {
    /// The flag word as the GPU left it (false with no flag buffer).
    fn flagged(&self) -> bool {
        // SAFETY: our flag buffer's first word (W's third, in state 3), written by the GPU's copy.
        let word = if self.state == 3 { 2 } else { 0 };
        self.flag.as_ref().is_some_and(|f| unsafe { std::ptr::read_volatile(f.at.cast::<u64>().add(word)) } != 0)
    }
}
static SNAP_OPEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn snap() -> std::sync::MutexGuard<'static, Snap> {
    SNAP.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether a snapshot is open (`pages::drain_bitmap` keeps what it takes).
pub(crate) fn snap_open() -> bool {
    SNAP_OPEN.load(Ordering::Acquire)
}

/// `pages::drain_bitmap` took `bits` of the bitmap's word `word` while a
/// snapshot was open.
pub(crate) fn drained(word: usize, bits: u64) {
    let mut s = snap();
    if s.state == 0 {
        return;
    }
    if s.drained.len() <= word {
        s.drained.resize(word + 1, 0);
    }
    s.drained[word] |= bits;
}

/// What the snapshots found since the last line.
#[derive(Default)]
struct Seen {
    /// The pages chain A was seen to write by address, by title address.
    pages: Vec<u64>,
    /// Snapshots read; given up (the list ended before the chain did, the
    /// bitmap was not there, or the GPU was not past it 600 frames on); left
    /// open and dropped.
    read: u64,
    given_up: u64,
    dropped: u64,
    /// Pages found only in what the drain took (they may be from before the
    /// first copy ran); bitmap words past what is copied.
    drain_only: u64,
    not_copied: u64,
    /// W's pages by address (with what the drain took while open: it may be
    /// A's), the snapshots of W read, and those not taken (no copy at B, or
    /// B's list submitted before A's end).
    w_pages: Vec<u64>,
    w_read: u64,
    w_not_taken: u64,
}

static PAGES: Mutex<Seen> =
    Mutex::new(Seen::new());

fn seen() -> std::sync::MutexGuard<'static, Seen> {
    PAGES.lock().unwrap_or_else(|e| e.into_inner())
}

/// A snapshot under way moves on: read when the GPU is past it, given up or
/// dropped when too old.
fn poll(s: &mut Snap) {
    let now = crate::frame::current();
    match s.state {
        1 if now > s.opened + 600 => {
            s.state = 0;
            SNAP_OPEN.store(false, Ordering::Release);
            seen().dropped += 1;
        }
        2 | 3 => {
            let Some(m) = crate::metal::metal() else { return };
            // The GPU has run the copy of the flag (after the copy after): what was submitted by
            // then is waited for, which holds the command buffer of both copies.
            // (Not in the frame of A's run while only A's copies are in: chain B, and W's copy, may come yet.)
            if s.target == 0 && s.flagged() && (s.state == 3 || now > s.frame) {
                s.target = m.last_submitted();
            }
            if s.target != 0 && m.completed() >= s.target {
                read_snapshot(s);
            } else if now > s.frame + 600 {
                s.state = 0;
                SNAP_OPEN.store(false, Ordering::Release);
                seen().given_up += 1;
            }
        }
        _ => {}
    }
}

/// The copy before a sampled run of chain A, into `stream`, if none is
/// under way; what an earlier one found is read first, its GPU work being
/// frames behind.
fn snap_before(stream: &mut crate::metal::stream::Stream) -> bool {
    let mut s = snap();
    poll(&mut s);
    if s.state != 0 {
        return false;
    }
    let Some((bitmap, words)) = crate::metal::pages::bitmap_in_use() else { return false };
    if s.flag.is_none() {
        s.flag = crate::metal::pages::Ours::new(1 << 16);
    }
    let Some(flag) = &s.flag else { return false };
    // SAFETY: our flag buffer: the CPU's zero, and the word the GPU copies in.
    unsafe {
        std::ptr::write_volatile(flag.at.cast::<u64>(), 0);
        std::ptr::write_volatile(flag.at.cast::<u64>().add(1), 1);
        std::ptr::write_volatile(flag.at.cast::<u64>().add(2), 0);
    }
    s.w_ordered = false;
    if s.buffers.is_none() {
        let bytes = (words * 8).next_multiple_of(1 << 16).max(1 << 20);
        s.buffers = crate::metal::pages::Ours::new(bytes).zip(crate::metal::pages::Ours::new(bytes));
    }
    let Some((before, _)) = &s.buffers else { return false };
    let copied = words.min(1 << 17);
    if words > copied {
        seen().not_copied += (words - copied) as u64;
    }
    stream.copy((bitmap, 0), (before.handle(), 0), (copied * 8) as u64);
    s.words = copied;
    s.state = 1;
    s.opened = crate::frame::current();
    s.target = 0;
    s.drained.clear();
    SNAP_OPEN.store(true, Ordering::Release);
    true
}

/// The copy after the run, into `stream` (`None`: the list ends with no
/// stream to record into, and the snapshot is given up).
fn snap_after(stream: Option<&mut crate::metal::stream::Stream>) {
    let mut s = snap();
    if s.state != 1 {
        return;
    }
    match (stream, crate::metal::pages::bitmap_in_use(), &s.buffers) {
        (Some(stream), Some((bitmap, _)), Some((_, after))) if s.flag.is_some() => {
            stream.copy((bitmap, 0), (after.handle(), 0), (s.words * 8) as u64);
            let flag = s.flag.as_ref().map(|f| f.handle()).expect("checked above");
            stream.copy((flag, 8), (flag, 0), 8);
            s.state = 2;
            s.frame = crate::frame::current();
        }
        _ => {
            s.state = 0;
            SNAP_OPEN.store(false, Ordering::Release);
            seen().given_up += 1;
        }
    }
}

/// W's copy: the bitmap at chain B's first dispatch, into `stream`, in the
/// frame chain A's run was copied after (state 2 to 3).
fn snap_at_b(stream: &mut crate::metal::stream::Stream) {
    let mut s = snap();
    if s.state != 2 || s.frame != crate::frame::current() {
        return;
    }
    if s.at_b.is_none() {
        s.at_b = crate::metal::pages::Ours::new((s.words * 8).next_multiple_of(1 << 16).max(1 << 20));
    }
    let (Some((bitmap, _)), Some(at_b), Some(flag)) = (crate::metal::pages::bitmap_in_use(), &s.at_b, &s.flag) else { return };
    stream.copy((bitmap, 0), (at_b.handle(), 0), (s.words * 8) as u64);
    stream.copy((flag.handle(), 8), (flag.handle(), 16), 8);
    s.state = 3;
}

/// The pages marked after the run and not before (or taken by the drain
/// meanwhile), by title address, into [`PAGES`]; W's, marked at chain B's
/// start and not after A's end, if the copy at B was made and submitted
/// after A's; the snapshot is done.
fn read_snapshot(s: &mut Snap) {
    SNAP_OPEN.store(false, Ordering::Release);
    let with_w = s.state == 3 && s.w_ordered;
    if s.state == 3 && !with_w {
        seen().w_not_taken += 1;
    }
    s.state = 0;
    if let (true, Some((_, after)), Some(at_b)) = (with_w, &s.buffers, &s.at_b) {
        // SAFETY: buffers of ours of at least `words` words, which the GPU wrote frames ago.
        let (a, w) = unsafe {
            (std::slice::from_raw_parts(after.at.cast::<u64>(), s.words), std::slice::from_raw_parts(at_b.at.cast::<u64>(), s.words))
        };
        let mut seen = seen();
        seen.w_read += 1;
        for k in 0..s.words {
            let drained = s.drained.get(k).copied().unwrap_or(0);
            let mut bits = (w[k] | drained) & !a[k];
            while bits != 0 {
                let bit = bits.trailing_zeros();
                bits &= bits - 1;
                let page = crate::metal::pages::bitmap_page(k, bit);
                if !seen.w_pages.contains(&page) {
                    seen.w_pages.push(page);
                }
            }
        }
    }
    let Some((before, after)) = &s.buffers else { return };
    // SAFETY: two buffers of ours of at least `words` words, which the GPU wrote frames ago.
    let (b, a) = unsafe {
        (std::slice::from_raw_parts(before.at.cast::<u64>(), s.words), std::slice::from_raw_parts(after.at.cast::<u64>(), s.words))
    };
    let mut seen = seen();
    seen.read += 1;
    for w in 0..s.words {
        let drained = s.drained.get(w).copied().unwrap_or(0);
        let mut bits = (a[w] | drained) & !b[w];
        seen.drain_only += u64::from((drained & !a[w] & !b[w]).count_ones());
        while bits != 0 {
            let bit = bits.trailing_zeros();
            bits &= bits - 1;
            let page = crate::metal::pages::bitmap_page(w, bit);
            if !seen.pages.contains(&page) {
                seen.pages.push(page);
            }
        }
    }
}

impl Chain {
    /// A dispatch of program `hash` (or a draw's stage, `!compute`) is recorded: the
    /// chain it is a place of, if it is one and its frame is sampled, with
    /// the dispatch to fill (given back by [`Chain::done`]).
    pub(super) fn dispatch(&mut self, compute: bool, hash: &str, stream: &mut crate::metal::stream::Stream) -> Option<Dispatch> {
        if !sets_on() {
            return None;
        }
        self.other_open = false;
        if !compute {
            self.end(Some(stream));
            // W's draws, what they read too (a review's note).
            return self.other(hash, true);
        }
        if let Some(k) = chain_of(hash) {
            self.end(Some(&mut *stream));
            self.which = Some(k);
            self.sampled = crate::frame::current().is_multiple_of(8);
            // Chain A's writes at computed addresses: the bitmap before its first dispatch.
            self.snapping = k == 0 && self.sampled && snap_before(stream);
            if self.sampled {
                // W's writes at computed addresses: the bitmap at B's first dispatch.
                if k == 1 {
                    snap_at_b(stream);
                }
                self.piece(Piece::Start(k));
            }
        }
        if self.which.is_none() {
            return self.other(hash, false);
        }
        let place = self.places;
        self.places += 1;
        DISPATCHES[self.which? * 2 + usize::from(self.sampled)].fetch_add(1, Ordering::Relaxed);
        let _ = place;
        self.sampled.then(|| Dispatch { hash: hash.to_owned(), ranges: Vec::with_capacity(16), ..Dispatch::default() })
    }

    /// A sampled dispatch's reading, done.
    pub(super) fn done(&mut self, d: Dispatch) {
        if std::mem::take(&mut self.other_open) {
            self.piece(Piece::Other(d));
            return;
        }
        let place = self.places.saturating_sub(1);
        self.read.push((place, d));
    }

    /// In a sampled frame, work that is not of a chain (`what`: its
    /// program, "draw ..."; `writes_only` for draws): a dispatch to fill.
    fn other(&mut self, what: &str, draw: bool) -> Option<Dispatch> {
        if !crate::frame::current().is_multiple_of(8) {
            return None;
        }
        self.other_open = true;
        let hash = if draw { format!("draw {what}") } else { what.to_owned() };
        Some(Dispatch { hash, draw, ..Dispatch::default() })
    }

    fn piece(&mut self, p: Piece) {
        if self.log.is_empty() {
            self.log_frame = crate::frame::current();
        }
        self.log.push(p);
    }

    /// W's passes, copies and clears (`what`), in a sampled frame: their
    /// title resources (textures) and title memory ranges written and read.
    pub(super) fn wrote(&mut self, what: &'static str, textures: &[(u64, Access)], memory: &[(u64, u64, Access)]) {
        self.seam.wrote(what, textures, memory);
        if !sets_on() || !crate::frame::current().is_multiple_of(8) {
            return;
        }
        self.piece(Piece::Other(Dispatch::touching(what, textures, memory)));
    }

    /// The list's pieces of sampled frames, for the submission.
    pub(super) fn take_log(&mut self) -> Option<Log> {
        if self.log.is_empty() {
            if self.given {
                executed_again();
            }
            return None;
        }
        self.given = true;
        Some(Log { frame: self.log_frame, pieces: std::mem::take(&mut self.log) })
    }

    /// The list closes: a chain under way ends with it.
    pub(super) fn list_closed(&mut self, stream: &mut crate::metal::stream::Stream) {
        self.end(Some(stream));
    }

    fn end(&mut self, stream: Option<&mut crate::metal::stream::Stream>) {
        if std::mem::take(&mut self.snapping) {
            snap_after(stream);
        }
        if let Some(k) = self.which.take() {
            let read = std::mem::take(&mut self.read);
            if self.sampled {
                window().add(k, read);
                self.piece(Piece::End(k));
            }
        }
        self.places = 0;
        self.sampled = false;
    }
}

impl Drop for Chain {
    fn drop(&mut self) {
        self.end(None);
    }
}

/// W of the submission under way: after chain A's last end, the pieces since
/// (in the frame `frame`), until chain B starts.
struct Between {
    frame: u64,
    after_a: bool,
    queue: usize,
    pieces: Vec<Dispatch>,
}

static BETWEEN: Mutex<Between> = Mutex::new(Between { frame: 0, after_a: false, queue: 0, pieces: Vec::new() });

/// A list of a sampled frame executed again with no reset: its pieces were
/// given at its first execution, W misses them here (N-560).
pub(crate) fn executed_again() {
    window().w_again += 1;
}

/// The lists of a submission, in their order (`metal::queue::execute`): W is
/// what lies between chain A's last end and chain B's first start of a
/// frame, through any lists; a W whose frame ends without B is counted.
pub(crate) fn executed(log: Log, queue: usize) {
    let mut b = BETWEEN.lock().unwrap_or_else(|e| e.into_inner());
    // Only the queue chain A ended on: another queue's order of calls is not the GPU's (counted).
    if b.after_a && queue != b.queue {
        let n = log.pieces.iter().filter(|p| matches!(p, Piece::Other(_))).count() as u64;
        window().w_other_queue += n;
        return;
    }
    if b.after_a && b.frame != log.frame {
        b.after_a = false;
        b.pieces.clear();
        window().w_without_b += 1;
    }
    for piece in log.pieces {
        match piece {
            Piece::End(0) => {
                // After A's last end: W begins (again).
                b.after_a = true;
                b.queue = queue;
                b.frame = log.frame;
                b.pieces.clear();
            }
            Piece::Other(d) if b.after_a => b.pieces.push(d),
            Piece::Start(1) if b.after_a => {
                b.after_a = false;
                let w = std::mem::take(&mut b.pieces);
                window().add_w(w);
                let mut s = snap();
                if s.state == 3 && s.frame == log.frame {
                    s.w_ordered = true;
                }
            }
            _ => {}
        }
    }
}

/// Dispatches of chain A and B, not sampled and sampled, since the last line.
static DISPATCHES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// A place of a chain over a window: its program, and what it touched.
#[derive(Default)]
struct Place {
    hash: String,
    ranges: Vec<(Domain, Access, u64, u64)>,
}

#[derive(Default)]
struct Window {
    /// By chain: its sampled runs, and by place what was read.
    runs: [u64; 2],
    places: [Vec<Place>; 2],
    counts: [u64; 5],
    /// Pages chain A wrote by address in the snapshots read, snapshots read
    /// and given up, and those pages as GPU address ranges (through their
    /// wraps), for the line.
    pages: (Seen, u64, Vec<(Domain, u64, u64)>),
    /// W: its runs, its places by what they are (program, "draw ...",
    /// "pass", "copy", "clear"), their counts (computes, draws, others);
    /// frames with W and no B; draws' reads not taken; pieces of no wrap or
    /// slot known.
    w_runs: u64,
    w: Vec<Place>,
    w_kinds: [u64; 3],
    w_without_b: u64,
    w_reads_not_taken: u64,
    w_unknown: u64,
    /// Pieces of another queue's lists while W was under way; lists of a
    /// sampled frame executed again with no reset.
    w_other_queue: u64,
    w_again: u64,
    /// W's pages by address as GPU ranges, and those with no wrap now.
    w_pages: (Vec<(Domain, u64, u64)>, u64),
    /// Of the chains, then of W: what was not worked out, by program and
    /// why, and the heap resources and slots looked at in all.
    stops: [(std::collections::BTreeMap<(String, String), u64>, u64); 2],
    slots: [Slots; 2],
}

impl Window {
    /// The dispatch's `stops`, to the chains' (0) or W's (1).
    fn add_stops(&mut self, of: usize, d: &mut Dispatch) {
        let (stops, looked) = &mut self.stops[of];
        *looked += std::mem::take(&mut d.looked);
        self.slots[of].add(&std::mem::take(&mut d.slots));
        for (why, n) in std::mem::take(&mut d.stops) {
            *stops.entry((d.hash.clone(), why)).or_default() += n;
        }
    }

    fn add(&mut self, k: usize, read: Vec<(u32, Dispatch)>) {
        self.runs[k] += 1;
        for (place, mut d) in read {
            self.add_stops(0, &mut d);
            let places = &mut self.places[k];
            if places.len() <= place as usize {
                places.resize_with(place as usize + 1, Place::default);
            }
            let p = &mut places[place as usize];
            // (The same place with another program in another run: one place, the first program named.)
            if p.hash.is_empty() {
                p.hash = d.hash;
            }
            p.ranges.extend(d.ranges);
            for (n, c) in [d.not_of_form, d.from_memory, d.memory_unread, d.choices, d.unknown_slots].into_iter().zip(&mut self.counts) {
                *c += n;
            }
        }
        for p in &mut self.places[k] {
            merge(&mut p.ranges);
        }
    }
}

impl Window {
    /// A run of W: its pieces, by what they are.
    fn add_w(&mut self, pieces: Vec<Dispatch>) {
        self.w_runs += 1;
        for mut d in pieces {
            self.add_stops(1, &mut d);
            let kind = if d.draw {
                1
            } else if matches!(d.hash.as_str(), "pass" | "copy" | "clear") {
                2
            } else {
                0
            };
            self.w_kinds[kind] += 1;
            self.w_reads_not_taken += d.reads_not_taken;
            self.w_unknown += d.unknown_slots + d.not_of_form;
            match self.w.iter_mut().find(|p| p.hash == d.hash) {
                Some(p) => p.ranges.extend(d.ranges),
                None => self.w.push(Place { hash: d.hash, ranges: d.ranges }),
            }
        }
        for p in &mut self.w {
            merge(&mut p.ranges);
        }
    }
}

impl Seen {
    const fn new() -> Self {
        Seen {
            pages: Vec::new(),
            read: 0,
            given_up: 0,
            dropped: 0,
            drain_only: 0,
            not_copied: 0,
            w_pages: Vec::new(),
            w_read: 0,
            w_not_taken: 0,
        }
    }
}

impl Window {
    const fn new() -> Self {
        Window {
            runs: [0; 2],
            places: [Vec::new(), Vec::new()],
            counts: [0; 5],
            pages: (Seen::new(), 0, Vec::new()),
            w_runs: 0,
            w: Vec::new(),
            w_kinds: [0; 3],
            w_without_b: 0,
            w_reads_not_taken: 0,
            w_unknown: 0,
            w_other_queue: 0,
            w_again: 0,
            w_pages: (Vec::new(), 0),
            stops: [const { (std::collections::BTreeMap::new(), 0) }; 2],
            slots: [Slots::NONE; 2],
        }
    }
}

fn window() -> std::sync::MutexGuard<'static, Window> {
    static WINDOW: Mutex<Window> = Mutex::new(Window::new());
    WINDOW.lock().unwrap_or_else(|e| e.into_inner())
}

/// Sorts `ranges` and merges the ones of a domain and an access that touch.
fn merge(ranges: &mut Vec<(Domain, Access, u64, u64)>) {
    ranges.sort_unstable();
    let mut out: Vec<(Domain, Access, u64, u64)> = Vec::with_capacity(ranges.len());
    for &r in ranges.iter() {
        match out.last_mut() {
            Some(last) if (last.0, last.1) == (r.0, r.1) && r.2 <= last.3 => last.3 = last.3.max(r.3),
            _ => out.push(r),
        }
    }
    *ranges = out;
}

/// The ranges of `places` of a domain with one of `accesses`, merged.
fn of(places: &[Place], accesses: &[Access]) -> Vec<(Domain, u64, u64)> {
    let mut all: Vec<(Domain, Access, u64, u64)> = places
        .iter()
        .flat_map(|p| p.ranges.iter().copied())
        .filter(|r| accesses.contains(&r.1))
        .map(|(d, _, s, e)| (d, Access::Read, s, e))
        .collect();
    merge(&mut all);
    all.into_iter().map(|(d, _, s, e)| (d, s, e)).collect()
}

/// How many ranges of `a` and `b` (each merged, of one domain each range)
/// meet, and their bytes in common (textures count a resource as 1).
fn meet(a: &[(Domain, u64, u64)], b: &[(Domain, u64, u64)]) -> (u64, u64) {
    let (mut n, mut bytes) = (0, 0);
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let (x, y) = (a[i], b[j]);
        if (x.0, x.2) <= (y.0, y.1) {
            i += 1;
            continue;
        }
        if (y.0, y.2) <= (x.0, x.1) {
            j += 1;
            continue;
        }
        let (start, end) = (x.1.max(y.1), x.2.min(y.2));
        n += 1;
        bytes += end - start;
        if x.2 <= y.2 {
            i += 1;
        } else {
            j += 1;
        }
    }
    (n, bytes)
}

fn bytes(ranges: &[(Domain, u64, u64)]) -> (usize, u64) {
    (ranges.len(), ranges.iter().filter(|r| r.0 == Domain::Buffer).map(|r| r.2 - r.1).sum())
}

const MIB: f64 = 1024.0 * 1024.0;

/// The line's words for a window (and the meetings to say, the first ones).
fn words(w: &Window, dispatches: [u64; 4]) -> String {
    use Access::{MayWrite, Read, Written};
    let names = chains();
    let mut line = format!("light sets (VICTORY_LIGHT_SETS, 5 s, sampled runs A {} B {})", w.runs[0], w.runs[1]);
    for k in 0..2 {
        let reads = bytes(&of(&w.places[k], &[Read]));
        let writes = bytes(&of(&w.places[k], &[Written]));
        let may = bytes(&of(&w.places[k], &[MayWrite]));
        line += &format!(
            ": chain {} {} places {} dispatches {} (sampled {}), reads {} ranges / {:.1} MiB, writes {} / {:.1} MiB, may write {} / {:.1} MiB",
            ["A", "B"][k],
            names[k].as_deref().unwrap_or("-"),
            w.places[k].len(),
            dispatches[2 * k] + dispatches[2 * k + 1],
            dispatches[2 * k + 1],
            reads.0,
            reads.1 as f64 / MIB,
            writes.0,
            writes.1 as f64 / MIB,
            may.0,
            may.1 as f64 / MIB,
        );
    }
    let [a, b] = &w.places;
    let pair = |x: &[Place], xs: &[Access], y: &[Place], ys: &[Access]| meet(&of(x, xs), &of(y, ys));
    let say = |(n, bytes): (u64, u64)| format!("{n} ranges / {:.2} MiB", bytes as f64 / MIB);
    line += &format!(
        "; A writes ∩ B reads {} (with A's may-write {}); B writes ∩ A reads {} (with B's may-write {}); A writes ∩ B writes {} (with may-write {})",
        say(pair(a, &[Written], b, &[Read])),
        say(pair(a, &[Written, MayWrite], b, &[Read])),
        say(pair(b, &[Written], a, &[Read])),
        say(pair(b, &[Written, MayWrite], a, &[Read])),
        say(pair(a, &[Written], b, &[Written])),
        say(pair(a, &[Written, MayWrite], b, &[Written, MayWrite])),
    );
    // By place of A: those that meet B either way, the most bytes first.
    let b_any = of(b, &[Read, Written, MayWrite]);
    let b_writes = of(b, &[Written, MayWrite]);
    let mut by_place: Vec<(u64, usize, &str, bool)> = a
        .iter()
        .enumerate()
        .filter_map(|(n, p)| {
            let one = std::slice::from_ref(p);
            let sure = meet(&of(one, &[Written]), &b_any).1 + meet(&of(one, &[Read]), &of(b, &[Written])).1;
            let all = meet(&of(one, &[Written, MayWrite]), &b_any).1 + meet(&of(one, &[Read]), &b_writes).1;
            (all > 0).then_some((all, n, p.hash.as_str(), sure == 0))
        })
        .collect();
    by_place.sort_unstable_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(&y.1)));
    let shown: Vec<String> = by_place
        .iter()
        .take(12)
        .map(|(bytes, n, hash, only_may)| format!("{n} {hash} {:.2} MiB{}", *bytes as f64 / MIB, if *only_may { " (only on may-write)" } else { "" }))
        .collect();
    line += &format!("; places of A that meet B: {} ({})", by_place.len(), if shown.is_empty() { "none".to_owned() } else { shown.join(", ") });
    let (seen, unwrapped, by_gpu) = &w.pages;
    let b_reads_writes = of(b, &[Read, Written, MayWrite]);
    let meets = meet(by_gpu, &b_reads_writes);
    let pages = seen.pages.len();
    line += &format!(
        "; pages A wrote by address (bitmap snapshots, {} runs read, {} given up, {} left open and dropped) {} / {:.1} MiB \
         (only from what the drain took {}, with no wrap now {unwrapped}, bitmap words not copied {}), of them met by B {} ranges / {:.2} MiB",
        seen.read,
        seen.given_up,
        seen.dropped,
        pages,
        pages as f64 * 65536.0 / MIB,
        seen.drain_only,
        seen.not_copied,
        meets.0,
        meets.1 as f64 / MIB
    );
    line += &w_words(w);
    let [not_of_form, from_memory, memory_unread, choices, unknown] = w.counts;
    line += &format!(
        "; heap resources of no form worked out {not_of_form}, indices read from title memory {from_memory} (not read {memory_unread}), \
         with more than one choice {choices}; slots not known {unknown}; not seen: reads and writes at computed addresses, slots changed after the recording"
    );
    line += &stop_words(w);
    line
}

/// What was not worked out, for the line: of the chains and of W, how many
/// of the heap resources and slots looked at, by why (the 16 most
/// frequent), and the 8 programs with the most, each with its own first why.
fn stop_words(w: &Window) -> String {
    let mut line = String::new();
    if w.slots != [Slots::NONE; 2] {
        line += &format!("; slots looked at (all/changed since last made/not known): the chains {}, W {}", w.slots[0].words(), w.slots[1].words());
    }
    for (whose, (stops, looked)) in ["the chains", "W"].into_iter().zip(&w.stops) {
        let all: u64 = stops.values().sum();
        if all == 0 {
            continue;
        }
        let (mut by_why, mut by_program) = (std::collections::BTreeMap::new(), std::collections::BTreeMap::new());
        for ((program, why), &n) in stops {
            *by_why.entry(why.as_str()).or_insert(0u64) += n;
            let (sum, most) = by_program.entry(program.as_str()).or_insert((0u64, (0u64, why.as_str())));
            *sum += n;
            *most = (*most).max((n, why.as_str()));
        }
        let (whys, programs) = (by_why.len(), by_program.len());
        let mut by_why: Vec<_> = by_why.into_iter().collect();
        by_why.sort_by_key(|x| std::cmp::Reverse(x.1));
        let mut by_program: Vec<_> = by_program.into_iter().collect();
        by_program.sort_by_key(|x| std::cmp::Reverse(x.1.0));
        let why: Vec<String> = by_why.iter().take(16).map(|(why, n)| format!("{n} {why}")).collect();
        let program: Vec<String> = by_program.iter().take(8).map(|(p, (sum, (n, why)))| format!("{p} {sum} (of them {n} {why})")).collect();
        line += &format!(
            "; not worked out in {whose}: {all} of {looked} looked at, by why ({whys}): {}; by program ({programs}): {}",
            why.join(" | "),
            program.join(" | ")
        );
    }
    line
}

/// W's words for the line (the specification for running the chains side by side): its sets,
/// its pages by address, its meetings with B both ways, and its places that
/// meet B, those that do only on may-write marked.
fn w_words(w: &Window) -> String {
    use Access::{MayWrite, Read, Written};
    let b = &w.places[1];
    let say = |(n, bytes): (u64, u64)| format!("{n} ranges / {:.2} MiB", bytes as f64 / MIB);
    let targets = bytes(&of(w.w.iter().filter(|p| p.hash == "pass").map(|p| Place { hash: String::new(), ranges: p.ranges.clone() }).collect::<Vec<_>>().as_slice(), &[Written])).0;
    let writes = bytes(&of(&w.w, &[Written]));
    let may = bytes(&of(&w.w, &[MayWrite]));
    let reads = bytes(&of(&w.w, &[Read]));
    let (w_pages, unwrapped) = &w.w_pages;
    let mut line = format!(
        "; W (between A and B, {} sampled runs): computes {}, draws {}, passes/copies/clears {}; writes {} ranges / {:.1} MiB (of it pass targets {} textures), may write {} / {:.1} MiB, reads {} / {:.1} MiB; \
         pages W wrote by address {} ranges / {:.1} MiB (snapshots of W read {}, not taken {}, with no wrap now {unwrapped}); \
         B reads ∩ W writes {} (with W's may-write {}); B writes ∩ W reads {}; B writes ∩ W writes {} (with may-write {}); B reads ∩ W's pages by address {}; \
         W without B {}; draw reads not taken {}; W pieces not worked out {}; pieces of other queues left out {}; lists executed again (pieces gone) {}",
        w.w_runs,
        w.w_kinds[0],
        w.w_kinds[1],
        w.w_kinds[2],
        writes.0,
        writes.1 as f64 / MIB,
        targets,
        may.0,
        may.1 as f64 / MIB,
        reads.0,
        reads.1 as f64 / MIB,
        w_pages.len(),
        bytes(w_pages).1 as f64 / MIB,
        w.pages.0.w_read,
        w.pages.0.w_not_taken,
        say(meet(&of(b, &[Read]), &of(&w.w, &[Written]))),
        say(meet(&of(b, &[Read]), &of(&w.w, &[Written, MayWrite]))),
        say(meet(&of(b, &[Written, MayWrite]), &of(&w.w, &[Read]))),
        say(meet(&of(b, &[Written]), &of(&w.w, &[Written]))),
        say(meet(&of(b, &[Written, MayWrite]), &of(&w.w, &[Written, MayWrite]))),
        say(meet(&of(b, &[Read]), w_pages)),
        w.w_without_b,
        w.w_reads_not_taken,
        w.w_unknown,
        w.w_other_queue,
        w.w_again,
    );
    let b_reads = of(b, &[Read]);
    let b_any = of(b, &[Read, Written, MayWrite]);
    let b_writes = of(b, &[Written, MayWrite]);
    let mut by_place: Vec<(u64, &str, bool)> = w
        .w
        .iter()
        .filter_map(|p| {
            let one = std::slice::from_ref(p);
            let sure = meet(&of(one, &[Written]), &b_any).1 + meet(&of(one, &[Read]), &of(b, &[Written])).1;
            let all = meet(&of(one, &[Written, MayWrite]), &b_any).1 + meet(&of(one, &[Read]), &b_writes).1;
            let _ = &b_reads;
            (all > 0).then_some((all, p.hash.as_str(), sure == 0))
        })
        .collect();
    by_place.sort_unstable_by(|x, y| y.0.cmp(&x.0).then(x.1.cmp(y.1)));
    let shown: Vec<String> = by_place
        .iter()
        .take(12)
        .map(|(bytes, hash, only_may)| format!("{hash} {:.2} MiB{}", *bytes as f64 / MIB, if *only_may { " (only on may-write)" } else { "" }))
        .collect();
    line += &format!("; places of W that meet B: {} ({})", by_place.len(), if shown.is_empty() { "none".to_owned() } else { shown.join(", ") });
    line
}

/// The first meetings of a run said one by one (the first 8): a range of
/// a place of A that one of B's places reads, writes or may write, or the
/// other way, with both programs and what each does there.
fn say_meetings(w: &Window) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.load(Ordering::Relaxed) >= 8 {
        return;
    }
    let [a, b] = &w.places;
    for (pa, x) in a.iter().chain(w.w.iter()).enumerate() {
        for (pb, y) in b.iter().enumerate() {
            for &(da, aa, sa, ea) in &x.ranges {
                for &(db, ab, sb, eb) in &y.ranges {
                    let writes = aa != Access::Read || ab != Access::Read;
                    if da != db || !writes || ea <= sb || eb <= sa {
                        continue;
                    }
                    if SAID.fetch_add(1, Ordering::Relaxed) >= 8 {
                        return;
                    }
                    let (start, end) = (sa.max(sb), ea.min(eb));
                    tracing::warn!(
                        domain = ?da,
                        start = format_args!("{start:#x}"),
                        bytes = end - start,
                        a_place = pa,
                        a_program = x.hash.as_str(),
                        a_does = ?aa,
                        b_place = pb,
                        b_program = y.hash.as_str(),
                        b_does = ?ab,
                        "VICTORY_LIGHT_SETS: chain A (places past A's count: W, by what they are) and chain B meet here (buffers by GPU address, textures by title resource)"
                    );
                }
            }
        }
    }
}

/// The line after the frame summary, `None` without the switch; a new window.
pub(crate) fn line() -> Option<String> {
    if !sets_on() {
        return None;
    }
    let mut w = std::mem::replace(&mut *window(), Window::new());
    // A snapshot waiting is read here too (or given up), not only at the next run.
    poll(&mut snap());
    // The pages of the snapshots read: as GPU ranges through their wraps (those with none now counted).
    let seen = std::mem::take(&mut *seen());
    let mut unwrapped = 0;
    let mut by_gpu: Vec<(Domain, Access, u64, u64)> = seen
        .pages
        .iter()
        .filter_map(|&page| {
            let p = crate::metal::memory::translate(page, 1 << 16);
            unwrapped += u64::from(p.is_none());
            p.map(|p| (Domain::Buffer, Access::Written, p.gpu, p.gpu + (p.left as u64).min(1 << 16)))
        })
        .collect();
    merge(&mut by_gpu);
    let mut w_unwrapped = 0;
    let mut w_gpu: Vec<(Domain, Access, u64, u64)> = seen
        .w_pages
        .iter()
        .filter_map(|&page| {
            let p = crate::metal::memory::translate(page, 1 << 16);
            w_unwrapped += u64::from(p.is_none());
            p.map(|p| (Domain::Buffer, Access::Written, p.gpu, p.gpu + (p.left as u64).min(1 << 16)))
        })
        .collect();
    merge(&mut w_gpu);
    w.w_pages = (w_gpu.into_iter().map(|(d, _, s, e)| (d, s, e)).collect(), w_unwrapped);
    w.pages = (seen, unwrapped, by_gpu.into_iter().map(|(d, _, s, e)| (d, s, e)).collect());
    say_meetings(&w);
    let dispatches = std::array::from_fn(|i| DISPATCHES[i].swap(0, Ordering::Relaxed));
    Some(words(&w, dispatches))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held by the tests of the snapshots: the open flag and the pages are the process's.
    static ALONE: Mutex<()> = Mutex::new(());

    /// A snapshot's pages: marked after and not before, or taken by the
    /// drain while it was open; marked before stay out.
    #[test]
    fn a_snapshot_gives_the_pages_marked_between_its_copies() {
        let (Some(before), Some(after)) = (crate::metal::pages::Ours::new(1 << 16), crate::metal::pages::Ours::new(1 << 16)) else {
            println!("SKIPPED a_snapshot_gives_the_pages_marked_between_its_copies: no Metal bridge");
            return;
        };
        // SAFETY: buffers of ours of 64 KiB, written here as the GPU's copies would be.
        unsafe {
            let (b, a) = (before.at.cast::<u64>(), after.at.cast::<u64>());
            b.add(9).write(0b0001);
            a.add(9).write(0b0011);
            a.add(10).write(0b1000_0000);
        }
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        let mut s = Snap { buffers: Some((before, after)), words: 16, state: 2, frame: 0, drained: vec![0; 12], opened: 0, target: 0, flag: None, at_b: None, w_ordered: false };
        s.drained[11] = 1 << 5;
        let was = std::mem::take(&mut *seen());
        read_snapshot(&mut s);
        let got = std::mem::replace(&mut *seen(), was);
        let want: Vec<u64> = [(9, 1), (10, 7), (11, 5)].iter().map(|&(w, b)| crate::metal::pages::bitmap_page(w, b)).collect();
        assert_eq!((got.pages, got.read, got.drain_only, s.state), (want, 1, 1, 0));
        assert!(!snap_open());
    }

    /// On the GPU: the copies before and after go into the commands in
    /// their order, a page marked in the bitmap between them is found, and
    /// one marked before them is not; marks the drain takes meanwhile are
    /// counted in.
    #[test]
    fn the_bitmap_copied_around_a_run_gives_the_pages_marked_in_it() {
        let name = "the_bitmap_copied_around_a_run_gives_the_pages_marked_in_it";
        let (Some(m), Some(bitmap)) = (crate::metal::metal(), crate::metal::pages::bitmap_at()) else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        if snap().state != 0 {
            println!("SKIPPED {name}: a snapshot of the process's is under way");
            return;
        }
        let word = 3usize;
        // SAFETY: the bitmap's shared memory, words of the null block's (no shader of a test marks them).
        let mark = |bit: u32| unsafe { std::ptr::write_volatile(bitmap.add(word), std::ptr::read_volatile(bitmap.add(word)) | 1 << bit) };
        mark(2);
        let mut s = crate::metal::stream::Stream::default();
        assert!(snap_before(&mut s), "{name}: no copy before");
        let serial = m.submit(&mut s).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
        assert!(snap_open());
        mark(9);
        drained(word, 1 << 11);
        let mut s = crate::metal::stream::Stream::default();
        snap_after(Some(&mut s));
        assert!(!snap().flagged(), "{name}: the flag before the copy after ran");
        let serial = m.submit(&mut s).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
        assert_eq!(m.errors(), 0);
        assert!(snap().flagged(), "{name}: the GPU set the flag after the copy after");
        // W: a page marked between A's end and B's start, found by the copy at B (in the order of submission).
        mark(13);
        let mut s = crate::metal::stream::Stream::default();
        snap_at_b(&mut s);
        assert_eq!(snap().state, 3, "{name}: the copy at B");
        assert!(!snap().flagged(), "{name}: W's flag before its copy ran");
        let serial = m.submit(&mut s).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
        assert!(snap().flagged(), "{name}: the GPU set W's flag");
        snap().w_ordered = true;
        let was = std::mem::take(&mut *seen());
        read_snapshot(&mut snap());
        let got = std::mem::replace(&mut *seen(), was);
        let (pages, runs) = (got.pages, got.read);
        // SAFETY: as above; the marks of this test taken out again.
        unsafe { std::ptr::write_volatile(bitmap.add(word), 0) };
        let want: Vec<u64> = [9u32, 11].iter().map(|&b| crate::metal::pages::bitmap_page(word, b)).collect();
        assert_eq!((pages, runs), (want, 1), "{name}");
        // (W's pages: 13, and 11 taken by the drain while open: it may be A's, and is counted on the safe side.)
        let want_w: Vec<u64> = [11u32, 13].iter().map(|&b| crate::metal::pages::bitmap_page(word, b)).collect();
        assert_eq!((got.w_pages, got.w_read), (want_w, 1), "{name}: W's pages");
    }

    /// W is what the submission puts between chain A's last end and chain
    /// B's first start of a frame, through lists; a frame whose W meets no B
    /// is counted; the line says where B meets W, by W's places.
    #[test]
    fn w_lies_between_a_and_b_in_the_order_of_submission() {
        let _alone = ALONE.lock().unwrap_or_else(|e| e.into_inner());
        use Access::{MayWrite, Read, Written};
        use Domain::{Buffer, Texture};
        let d = |hash: &str, ranges: Vec<(Domain, Access, u64, u64)>| Dispatch { hash: hash.into(), ranges, ..Dispatch::default() };
        let was = std::mem::replace(&mut *window(), Window::new());
        *BETWEEN.lock().unwrap() = Between { frame: 0, after_a: false, queue: 0, pieces: Vec::new() };
        // Frame 8: before A (not W), A, then W over two lists, then B; another piece after B (not W).
        executed(Log { frame: 8, pieces: vec![Piece::Other(d("before", vec![(Buffer, Written, 0, 10)])), Piece::Start(0), Piece::End(0), Piece::Other(d("3287", vec![(Texture, Written, 7, 8)]))] }, 1);
        // Another queue's piece meanwhile: left out, counted.
        executed(Log { frame: 8, pieces: vec![Piece::Other(d("async", vec![(Texture, Written, 7, 8)]))] }, 2);
        executed(Log {
            frame: 8,
            pieces: vec![
                Piece::Other(d("pass", vec![(Texture, Written, 9, 10)])),
                Piece::Other(Dispatch { hash: "draw ab".into(), draw: true, reads_not_taken: 3, ranges: vec![(Buffer, MayWrite, 100, 200)], ..Dispatch::default() }),
                Piece::Start(1),
                Piece::Other(d("after", vec![(Buffer, Written, 0, 10)])),
            ],
        }, 1);
        // Frame 16: A ends and its frame ends with no B.
        executed(Log { frame: 16, pieces: vec![Piece::Start(0), Piece::End(0), Piece::Other(d("x", vec![]))] }, 1);
        executed(Log { frame: 24, pieces: vec![] }, 1);
        let mut w = std::mem::replace(&mut *window(), was);
        assert_eq!((w.w_runs, w.w_without_b, w.w_kinds, w.w_reads_not_taken, w.w_other_queue), (1, 1, [1, 1, 1], 3, 1));
        let names: Vec<&str> = w.w.iter().map(|p| p.hash.as_str()).collect();
        assert_eq!(names, ["3287", "pass", "draw ab"]);
        w.places[1] = vec![Place { hash: "8bbc".into(), ranges: vec![(Texture, Read, 7, 8), (Buffer, Read, 150, 160)] }];
        let line = w_words(&w);
        assert!(line.contains("computes 1, draws 1, passes/copies/clears 1"), "{line}");
        assert!(line.contains("B reads ∩ W writes 1 ranges / 0.00 MiB (with W's may-write 2 ranges / 0.00 MiB)"), "{line}");
        assert!(line.contains("W without B 1; draw reads not taken 3"), "{line}");
        assert!(line.contains("places of W that meet B: 2 (draw ab 0.00 MiB (only on may-write), 3287 0.00 MiB)"), "{line}");
    }

    #[test]
    fn the_switch_names_two_programs() {
        assert_eq!(parse(None), [None, None]);
        assert_eq!(parse(Some("7c90a988167650a1,4E65E4280BE47B4B")), [Some("7c90a988167650a1".into()), Some("4e65e4280be47b4b".into())]);
        assert_eq!(parse(Some(" 7c90a988167650a1 ")), [Some("7c90a988167650a1".into()), None]);
        assert_eq!(parse(Some("7c90,4e65e4280be47b4b")), [None, Some("4e65e4280be47b4b".into())]);
    }

    /// The heap resources' indices from the user data, every choice; a
    /// resource of no form, and one whose index reads memory that is not
    /// read, are counted; a written one is written, one only opened may be.
    #[test]
    fn heap_resources_are_found_by_their_index_programs() {
        use crate::descriptor::metal::SlotResource;
        use victory_shader::emit::HeapUse;
        use victory_shader::emit::host_slot::{CONST, LOAD_ROOT, LSHR, USER};
        let mut d = Dispatch { user: vec![64, 128], ..Dispatch::default() };
        let index = |word: u32| vec![USER, word, CONST, 5, LSHR];
        let uses = [
            HeapUse { programs: vec![index(0)], ..HeapUse::default() },
            HeapUse { programs: vec![index(1), index(0)], unordered: true, written: true, texture: true, ..HeapUse::default() },
            HeapUse { programs: vec![index(1)], unordered: true, ..HeapUse::default() },
            HeapUse { stop: "page table".to_owned(), ..HeapUse::default() },
            HeapUse { programs: vec![vec![CONST, 0, LOAD_ROOT, 3]], ..HeapUse::default() },
        ];
        let mut slot = |index: u32| match index {
            2 => (SlotResource::Buffer(0x1000, 0x100), true),
            4 => (SlotResource::Texture(0xabc), false),
            _ => (SlotResource::Unknown, false),
        };
        d.heap_uses(&uses, &mut |_, _| None, &mut slot);
        assert_eq!(
            d.ranges,
            [
                (Domain::Buffer, Access::Read, 0x1000, 0x1100),
                (Domain::Texture, Access::Written, 0xabc, 0xabd),
                (Domain::Buffer, Access::Written, 0x1000, 0x1100),
                (Domain::Texture, Access::MayWrite, 0xabc, 0xabd),
            ]
        );
        assert_eq!((d.not_of_form, d.from_memory, d.memory_unread, d.choices, d.unknown_slots), (2, 1, 1, 1, 0));
        assert_eq!(d.user, [64, 128], "the user data stays");
        // Every one not worked out has its why, and all looked at are counted (one use has two choices).
        assert_eq!(d.stops.values().sum::<u64>(), d.not_of_form + d.unknown_slots);
        assert_eq!(d.looked, 6);
        d.slot(true, SlotResource::Unknown, true, Access::MayWrite);
        assert_eq!(d.slots.words(), "table:M:1/1/1;heap:R:1/1/0;heap:M:1/0/0;heap:W:2/1/0");
        (d.stops, d.looked, d.unknown_slots) = (d.stops.into_iter().filter(|(why, _)| !why.starts_with("slot's")).collect(), 6, 0);
        // In the line: by why and by program, W's apart.
        let mut w = Window::new();
        d.hash = "aaaa".to_owned();
        w.add_w(vec![d]);
        let line = stop_words(&w);
        assert_eq!(
            line,
            "; slots looked at (all/changed since last made/not known): the chains -, W table:M:1/1/1;heap:R:1/1/0;heap:M:1/0/0;heap:W:2/1/0\
             ; not worked out in W: 2 of 6 looked at, by why (2): 1 page table, buffer Read | 1 run: a root view's dword not read, buffer Read; \
             by program (1): aaaa 2 (of them 1 run: a root view's dword not read, buffer Read)"
        );
    }

    /// Meetings over merged ranges, by domain; and the line says them, with
    /// the places of A that meet B, the ones that do only on may-write marked.
    #[test]
    fn the_line_says_where_the_chains_meet() {
        let r = |d, a, s, e| (d, a, s, e);
        use Access::{MayWrite, Read, Written};
        use Domain::{Buffer, Texture};
        let place = |hash: &str, ranges: Vec<(Domain, Access, u64, u64)>| Place { hash: hash.into(), ranges };
        let w = Window {
            runs: [2, 2],
            places: [
                vec![
                    place("aaaa", vec![r(Buffer, Written, 0, 1 << 20), r(Buffer, Read, 8 << 20, 9 << 20)]),
                    place("bbbb", vec![r(Buffer, MayWrite, 4 << 20, 5 << 20)]),
                    place("cccc", vec![r(Texture, Read, 7, 8)]),
                ],
                vec![place("dddd", vec![r(Buffer, Read, 0, 2 << 20), r(Buffer, Read, 4 << 20, 6 << 20), r(Texture, Written, 7, 8)])],
            ],
            counts: [1, 2, 0, 3, 4],
            pages: (Seen { pages: vec![1 << 16, 2 << 16], read: 1, drain_only: 1, ..Seen::new() }, 0, vec![(Buffer, 5 << 20, 7 << 20)]),
            ..Window::new()
        };
        let line = words(&w, [10, 2, 5, 1]);
        assert!(line.contains("A writes ∩ B reads 1 ranges / 1.00 MiB (with A's may-write 2 ranges / 2.00 MiB)"), "{line}");
        assert!(line.contains("B writes ∩ A reads 1 ranges / 0.00 MiB"), "{line}");
        assert!(line.contains("places of A that meet B: 3 (0 aaaa 1.00 MiB, 1 bbbb 1.00 MiB (only on may-write), 2 cccc 0.00 MiB)"), "{line}");
        assert!(line.contains("dispatches 12 (sampled 2)"), "{line}");
        assert!(
            line.contains("pages A wrote by address (bitmap snapshots, 1 runs read, 0 given up, 0 left open and dropped) 2 / 0.1 MiB (only from what the drain took 1, with no wrap now 0, bitmap words not copied 0), of them met by B 1 ranges / 1.00 MiB"),
            "{line}"
        );
        assert!(line.contains("heap resources of no form worked out 1, indices read from title memory 2 (not read 0), with more than one choice 3; slots not known 4"), "{line}");
        assert_eq!(meet(&[(Buffer, 0, 10)], &[(Texture, 0, 10)]), (0, 0), "domains apart");
    }
}
