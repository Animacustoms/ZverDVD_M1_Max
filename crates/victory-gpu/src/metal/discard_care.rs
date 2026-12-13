//! mac (`VICTORY_GPU=metal` with `VICTORY_METAL_DISCARD=1`, off by default):
//! the title's `DiscardResource` taken as leave to skip a render pass
//! attachment's load or store. Without the switch the call is ignored
//! (`crate::list::discard_resource`) and every attachment is loaded and
//! stored, as the contents might be read again. D3D12 says a discarded
//! subresource's contents are undefined until it is written, so:
//!
//! - the next pass of the same list that has the subresource as a target
//!   takes it with `MTLLoadActionDontCare`, if only barriers were recorded
//!   between the discard and that pass (anything else might have written
//!   the target through a view the recording does not follow) and no clear
//!   of that resource is waiting for a pass;
//! - the pass that last had it as a target stores it with
//!   `MTLStoreActionDontCare`, if only barriers were recorded since that
//!   pass's last draw (nothing can have read what it drew).
//!
//! Within one segment of one list alone: what another list or a later
//! segment does to the target is not known when this one is recorded. Only
//! discards without rectangles count (a null region: the whole resource; a
//! region with no rectangles: its subresources). Left as they were: a
//! texture copied back to title memory (`crate::texback`), a depth texture
//! with a compute twin (its two sides are synced by copies of the whole),
//! and a pass whose depth view is read-only (its load).
//!
//! The risk is the title's, not D3D12's: a console driver may leave a
//! discarded target as it was, and a title may have come to lean on that.
//! Where a pass with a load of don't care does not draw every pixel, Metal
//! leaves the others undefined on a tile-based GPU.
//!
//! This file is the part with no GPU in it: which attachments a discard
//! covers, which discards still hold when a pass begins, and the counters.

use std::sync::atomic::{AtomicU64, Ordering};

/// Whether discards are taken: the Metal backend with the switch set to 1.
#[cfg(windows)]
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| super::on() && std::env::var("VICTORY_METAL_DISCARD").is_ok_and(|v| v == "1"))
}

#[cfg(not(windows))]
pub(crate) fn on() -> bool {
    false
}

/// A pass attachment's store action in its actions word (`load | store << 8`,
/// `stream::Attachment`): don't care.
pub(crate) const STORE_DONT_CARE: u64 = 1 << 8;

/// The subresources `[first, first + count)` a `DiscardResource` names, or
/// `None` when it leaves the contents alone as far as a pass goes: `region`
/// is `None` for a null region (the whole resource), else the region's
/// rectangle count, first subresource and subresource count. A region with
/// rectangles discards parts of subresources, which no load or store action
/// can say.
pub(crate) fn range(region: Option<(u32, u32, u32)>) -> Option<(u32, u32)> {
    match region {
        None => Some((0, u32::MAX)),
        Some((0, first, count)) if count > 0 => Some((first, count)),
        Some(_) => None,
    }
}

/// The first and last D3D12 subresource of an attachment: mip `level`,
/// `slices` array slices from `slice` (a 3D texture: slice 0, one slice),
/// of a texture with `mips` levels; `plane_base` is 0 for colour and depth,
/// `mips * array size` for the stencil plane.
pub(crate) fn subresources(level: u32, slice: u32, slices: u32, mips: u32, plane_base: u32) -> (u32, u32) {
    let mips = mips.max(1);
    let lo = plane_base + level + slice * mips;
    (lo, lo + (slices.max(1) - 1) * mips)
}

/// Whether `[first, first + count)` holds every subresource from `lo` to `hi`.
pub(crate) fn covers(first: u32, count: u32, lo: u32, hi: u32) -> bool {
    lo >= first && u64::from(hi) < u64::from(first) + u64::from(count)
}

/// Whether every command of `words` from word `from` on is a barrier or a
/// pass's end (`barrier`, `end_pass`: their kinds, `stream::Kind`; a header
/// is `kind | length << 16`, hints above). True when nothing follows `from`.
pub(crate) fn only_barriers(words: &[u64], from: usize, barrier: u64, end_pass: u64) -> bool {
    let mut at = from;
    while at < words.len() {
        let (kind, len) = (words[at] & 0xffff, (words[at] >> 16 & 0xffff) as usize);
        if len == 0 || (kind != barrier && kind != end_pass) {
            return false;
        }
        at += len;
    }
    at == words.len()
}

/// One discard: the resource (the title's, by address), its subresources,
/// and where the recording stood (segments closed, words in the open one).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Mark {
    resource: usize,
    first: u32,
    count: u32,
    segment: usize,
    at: usize,
}

/// The discards a list recorded since its last pass began.
#[derive(Default)]
pub(crate) struct Marks(Vec<Mark>);

impl Marks {
    /// The most kept: a list that discards more between two passes loses
    /// the oldest.
    const MOST: usize = 32;

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) fn clear(&mut self) {
        self.0.clear();
    }

    /// A discard of `resource`'s subresources `[first, first + count)`,
    /// recorded in segment `segment` with `at` words in its stream.
    pub(crate) fn add(&mut self, resource: usize, first: u32, count: u32, segment: usize, at: usize) {
        self.0.retain(|m| !(m.resource == resource && m.first == first && m.count == count));
        if self.0.len() >= Self::MOST {
            self.0.remove(0);
        }
        self.0.push(Mark { resource, first, count, segment, at });
    }

    /// Keeps the discards that still hold as a pass begins in `segment`:
    /// those of that segment with nothing but barriers recorded since
    /// (`quiet(at)`). The number let go.
    pub(crate) fn keep_fresh(&mut self, segment: usize, quiet: impl Fn(usize) -> bool) -> usize {
        let before = self.0.len();
        self.0.retain(|m| m.segment == segment && quiet(m.at));
        before - self.0.len()
    }

    /// Whether a discard kept covers `resource`'s subresources `lo..=hi`.
    pub(crate) fn covers(&self, resource: usize, lo: u32, hi: u32) -> bool {
        self.0.iter().any(|m| m.resource == resource && covers(m.first, m.count, lo, hi))
    }
}

/// An attachment of a recorded pass: its actions operand in the pass
/// command (2, 7, .. for colours, 42 depth, 46 stencil), its resource and
/// its subresources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) operand: usize,
    pub(crate) resource: usize,
    pub(crate) lo: u32,
    pub(crate) hi: u32,
}

/// The pass a list last began (by `Recording::pass`): the segment it is in,
/// its first operand's word, the stream's length after its end (`None`
/// while it is open), its attachments, and the discards recorded while it
/// was open (an attachment's operand, the words then in the stream), which
/// are settled when it ends.
#[derive(Default)]
pub(crate) struct LastPass {
    pub(crate) segment: usize,
    pub(crate) at: usize,
    pub(crate) end: Option<usize>,
    pub(crate) targets: Vec<Target>,
    pub(crate) pending: Vec<(usize, usize)>,
}

impl LastPass {
    /// The actions operands of its attachments that a discard of
    /// `resource`'s subresources `[first, first + count)` covers whole.
    pub(crate) fn covered(&self, resource: usize, first: u32, count: u32) -> impl Iterator<Item = usize> + '_ {
        self.targets
            .iter()
            .filter(move |t| t.resource == resource && covers(first, count, t.lo, t.hi))
            .map(|t| t.operand)
    }
}

/// What is counted (`count`, `line`).
#[derive(Clone, Copy)]
pub(crate) enum Counter {
    /// `DiscardResource` calls seen.
    Calls,
    /// Left alone: not a texture made to be a render or depth target.
    NotTarget,
    /// Left alone: rectangles, or no subresource.
    Rects,
    /// Left alone: copied back to title memory.
    Texback,
    /// Left alone: a depth attachment with a compute twin, or a read-only one.
    Depth,
    /// Attachments begun with a load of don't care.
    Loads,
    /// Attachments ended with a store of don't care.
    Stores,
    /// Discards let go when a pass began: something recorded in between,
    /// or another segment.
    Stale,
}

static COUNTS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

pub(crate) fn count(c: Counter) {
    COUNTS[c as usize].fetch_add(1, Ordering::Relaxed);
}

/// The counts since the last call, per frame, as a line.
pub(crate) fn line(frames: f64) -> String {
    let frames = frames.max(1.0);
    let n = |c: Counter| COUNTS[c as usize].swap(0, Ordering::Relaxed) as f64 / frames;
    format!(
        "calls {:.2}/frame (left alone: not a target {:.2}, rectangles or no subresource {:.2}, copied back {:.2}); \
         attachments loaded as don't care {:.2}/frame, stored as don't care {:.2}/frame; depth attachments left alone \
         (a twin, or a read-only view) {:.2}/frame; discards let go when a pass began {:.2}/frame",
        n(Counter::Calls),
        n(Counter::NotTarget),
        n(Counter::Rects),
        n(Counter::Texback),
        n(Counter::Loads),
        n(Counter::Stores),
        n(Counter::Depth),
        n(Counter::Stale),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BARRIER: u64 = 2;
    const END_PASS: u64 = 6;

    #[test]
    fn a_region_without_rectangles_names_its_subresources_and_none_names_all() {
        assert_eq!(range(None), Some((0, u32::MAX)));
        assert_eq!(range(Some((0, 0, 1))), Some((0, 1)));
        assert_eq!(range(Some((0, 3, 2))), Some((3, 2)));
        // Rectangles, or no subresource at all: nothing a load or store action can say.
        assert_eq!(range(Some((1, 0, 1))), None);
        assert_eq!(range(Some((0, 0, 0))), None);
    }

    #[test]
    fn an_attachments_subresources_are_d3d12s() {
        // One mip, one slice.
        assert_eq!(subresources(0, 0, 1, 1, 0), (0, 0));
        // Level 2 of slice 3 of a texture with 5 mips: 2 + 3 * 5.
        assert_eq!(subresources(2, 3, 1, 5, 0), (17, 17));
        // Four slices from slice 1 at level 0 of a texture with 3 mips: 3, 6, 9, 12.
        assert_eq!(subresources(0, 1, 4, 3, 0), (3, 12));
        // The stencil plane of a one-mip array of 6 comes after the 6 depth subresources.
        assert_eq!(subresources(0, 2, 1, 1, 6), (8, 8));
        // No mip count given is one; no slices is one.
        assert_eq!(subresources(0, 2, 0, 0, 0), (2, 2));
    }

    #[test]
    fn a_range_covers_what_lies_in_it() {
        assert!(covers(0, u32::MAX, 0, 0));
        assert!(covers(0, u32::MAX, 17, 400));
        assert!(covers(0, 1, 0, 0));
        assert!(!covers(0, 1, 0, 1));
        assert!(!covers(0, 1, 1, 1));
        assert!(covers(3, 2, 3, 4));
        assert!(!covers(3, 2, 2, 4));
        assert!(!covers(3, 2, 3, 5));
        // (No overflow at the top.)
        assert!(covers(u32::MAX - 1, 5, u32::MAX, u32::MAX));
    }

    #[test]
    fn only_barriers_and_pass_ends_are_quiet() {
        let barrier = BARRIER | 1 << 16;
        let hinted = barrier | 1 << 33;
        let with_textures = BARRIER | 3 << 16;
        let end = END_PASS | 1 << 16;
        let copy = 3 | 6 << 16;
        let words = [copy, 1, 2, 3, 4, 5, barrier, end, hinted, with_textures, 7, 8];
        assert!(!only_barriers(&words, 0, BARRIER, END_PASS));
        assert!(only_barriers(&words, 6, BARRIER, END_PASS));
        assert!(only_barriers(&words, 9, BARRIER, END_PASS));
        assert!(only_barriers(&words, words.len(), BARRIER, END_PASS));
        let then_copy = [barrier, copy, 1, 2, 3, 4, 5];
        assert!(!only_barriers(&then_copy, 0, BARRIER, END_PASS));
        assert!(!only_barriers(&then_copy, 1, BARRIER, END_PASS));
        // A header of no length, or a command that runs past the end: not quiet.
        assert!(!only_barriers(&[BARRIER], 0, BARRIER, END_PASS));
        assert!(!only_barriers(&[with_textures, 7], 0, BARRIER, END_PASS));
        // A place past the end is not one a discard was recorded at.
        assert!(!only_barriers(&words, words.len() + 1, BARRIER, END_PASS));
    }

    #[test]
    fn marks_hold_for_their_segment_while_it_stays_quiet() {
        let mut marks = Marks::default();
        assert!(marks.is_empty());
        marks.add(0x1000, 0, u32::MAX, 2, 40);
        marks.add(0x2000, 0, 1, 2, 50);
        marks.add(0x3000, 0, 1, 1, 10);
        assert!(marks.covers(0x1000, 5, 9));
        assert!(marks.covers(0x2000, 0, 0));
        assert!(!marks.covers(0x2000, 1, 1));
        assert!(!marks.covers(0x4000, 0, 0));
        // A pass begins in segment 2, with something other than barriers recorded after word 40 and before 50.
        assert_eq!(marks.keep_fresh(2, |at| at >= 50), 2);
        assert!(!marks.covers(0x1000, 0, 0));
        assert!(marks.covers(0x2000, 0, 0));
        assert!(!marks.covers(0x3000, 0, 0));
        marks.clear();
        assert!(marks.is_empty());
    }

    #[test]
    fn a_discard_again_takes_the_place_of_the_one_before_and_the_oldest_go_first() {
        let mut marks = Marks::default();
        marks.add(0x1000, 0, 1, 0, 10);
        marks.add(0x1000, 0, 1, 0, 90);
        // Only the later one is kept: quiet since word 90, not since 10.
        assert_eq!(marks.keep_fresh(0, |at| at >= 90), 0);
        assert!(marks.covers(0x1000, 0, 0));
        for i in 0..Marks::MOST {
            marks.add(0x2000 + i, 0, 1, 0, 100 + i);
        }
        assert!(!marks.covers(0x1000, 0, 0));
        assert!(marks.covers(0x2000, 0, 0));
        assert!(marks.covers(0x2000 + Marks::MOST - 1, 0, 0));
    }

    #[test]
    fn a_pass_gives_the_operands_of_the_attachments_a_discard_covers() {
        let pass = LastPass {
            segment: 0,
            at: 1,
            end: None,
            targets: vec![
                Target { operand: 2, resource: 0x1000, lo: 0, hi: 0 },
                Target { operand: 7, resource: 0x2000, lo: 4, hi: 4 },
                Target { operand: 42, resource: 0x3000, lo: 0, hi: 0 },
                Target { operand: 46, resource: 0x3000, lo: 1, hi: 1 },
            ],
            pending: Vec::new(),
        };
        let of = |resource, first, count| pass.covered(resource, first, count).collect::<Vec<_>>();
        assert_eq!(of(0x1000, 0, u32::MAX), [2]);
        assert_eq!(of(0x2000, 0, 4), [0usize; 0]);
        assert_eq!(of(0x2000, 4, 1), [7]);
        // The whole depth texture: both planes; its first subresource: depth alone.
        assert_eq!(of(0x3000, 0, u32::MAX), [42, 46]);
        assert_eq!(of(0x3000, 0, 1), [42]);
        assert_eq!(of(0x4000, 0, u32::MAX), [0usize; 0]);
    }

    #[test]
    fn the_line_gives_the_counts_per_frame_and_starts_anew() {
        // One test owns COUNTS: the line takes them all.
        let _ = line(1.0);
        for _ in 0..4 {
            count(Counter::Calls);
        }
        count(Counter::Loads);
        count(Counter::Stores);
        count(Counter::Stores);
        let text = line(2.0);
        assert!(text.starts_with("calls 2.00/frame (left alone: not a target 0.00,"), "{text}");
        assert!(text.contains("loaded as don't care 0.50/frame, stored as don't care 1.00/frame"), "{text}");
        assert!(line(1.0).starts_with("calls 0.00/frame"));
    }
}
