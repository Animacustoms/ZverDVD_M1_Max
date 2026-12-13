//! mac (`VICTORY_METAL_CHUNK_WORDS`, off by default): how much of the title's
//! work goes into one command buffer. A piece the pump hands over is cut
//! into chunks (`queue::pump`: the first small, so the GPU starts while the
//! submit thread encodes the rest), and the submit thread joins batches that
//! stand in its queue (`queue::submit_thread`); each chunk or joined batch is
//! one `MTLCommandBuffer`. Their limits were constants: 16 segments or
//! 20,000 words for the first chunk, 48 segments or 56,000 words for the
//! next ones, 56,000 words for a joined batch. Unset, they still are.
//!
//! `VICTORY_METAL_CHUNK_WORDS=<next>` or `<next>,<first>`: the word limit of
//! the chunks after the first and of a joined batch, and (after the comma)
//! of the first chunk. A limit's segments go with its words, as the
//! constants' did (48 per 56,000, 16 per 20,000; one at least), so 56000 and
//! 56000,20000 are the constants. Each number is kept within 1,000 and
//! 1,000,000 words; a value that is not such a number, or 0, leaves the
//! constants. A measure of command buffers per frame against the gaps at
//! their ends (docs/fable/gpu_gaps_impl.md); nothing here changes what is
//! recorded, only where a command buffer ends.

/// The limits of a chunk and of a joined batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) first_segs: usize,
    pub(crate) first_words: usize,
    pub(crate) next_segs: usize,
    pub(crate) next_words: usize,
    pub(crate) merged_words: usize,
}

/// The constants `queue` had.
pub(crate) const DEFAULT: Limits =
    Limits { first_segs: 16, first_words: 20_000, next_segs: 48, next_words: 56_000, merged_words: 56_000 };

const LEAST: usize = 1_000;
const MOST: usize = 1_000_000;

impl Limits {
    /// Whether a segment of `w` words (not empty) begins a new chunk: the
    /// chunk so far has `non_empty` segments that are not empty and `words`
    /// words, and is the piece's first chunk or not.
    pub(crate) fn splits(&self, first: bool, non_empty: usize, words: usize, w: usize) -> bool {
        let (max_segs, max_words) =
            if first { (self.first_segs, self.first_words) } else { (self.next_segs, self.next_words) };
        w > 0 && non_empty > 0 && (non_empty >= max_segs || words + w > max_words)
    }
}

/// The segments that go with `words`, as `like_segs` go with `like_words`.
fn segs_for(words: usize, like_segs: usize, like_words: usize) -> usize {
    (words * like_segs).div_ceil(like_words).max(1)
}

/// The limits `value` (the variable's text) asks for.
pub(crate) fn parse(value: Option<&str>) -> Limits {
    let number = |text: &str| text.trim().parse::<usize>().ok().filter(|&n| n > 0).map(|n| n.clamp(LEAST, MOST));
    let Some(value) = value else { return DEFAULT };
    let (next, first) = match value.split_once(',') {
        Some((next, first)) => (number(next), Some(number(first))),
        None => (number(value), None),
    };
    // One part that is no number: the constants, not half of what was asked.
    let (Some(next), Some(first)) = (next, first.unwrap_or(Some(DEFAULT.first_words))) else { return DEFAULT };
    Limits {
        first_segs: segs_for(first, DEFAULT.first_segs, DEFAULT.first_words),
        first_words: first,
        next_segs: segs_for(next, DEFAULT.next_segs, DEFAULT.next_words),
        next_words: next,
        merged_words: next,
    }
}

/// The limits of this run (read once; said once when they are not the
/// constants).
pub(crate) fn get() -> &'static Limits {
    static LIMITS: std::sync::OnceLock<Limits> = std::sync::OnceLock::new();
    LIMITS.get_or_init(|| {
        let value = std::env::var("VICTORY_METAL_CHUNK_WORDS").ok();
        let limits = parse(value.as_deref());
        if limits != DEFAULT {
            tracing::info!(
                first_segs = limits.first_segs,
                first_words = limits.first_words,
                next_segs = limits.next_segs,
                next_words = limits.next_words,
                merged_words = limits.merged_words,
                "metal: VICTORY_METAL_CHUNK_WORDS: the limits of a command buffer's chunk and joined batch"
            );
        }
        limits
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cut `queue::pump` made before the limits were read from here.
    fn old_splits(first: bool, non_empty: usize, words: usize, w: usize) -> bool {
        const FIRST_MAX_SEGS: usize = 16;
        const FIRST_MAX_WORDS: usize = 20_000;
        const NEXT_MAX_SEGS: usize = 48;
        const NEXT_MAX_WORDS: usize = 56_000;
        let (max_segs, max_words) =
            if first { (FIRST_MAX_SEGS, FIRST_MAX_WORDS) } else { (NEXT_MAX_SEGS, NEXT_MAX_WORDS) };
        w > 0 && non_empty > 0 && (non_empty >= max_segs || words + w > max_words)
    }

    #[test]
    fn unset_or_not_a_number_the_limits_are_the_constants() {
        for value in [None, Some(""), Some("0"), Some("x"), Some("-5"), Some("56000,x"), Some("x,20000"), Some("56000,0"), Some(",")]
        {
            assert_eq!(parse(value), DEFAULT, "{value:?}");
        }
        assert_eq!(parse(Some("56000")), DEFAULT);
        assert_eq!(parse(Some(" 56000 , 20000 ")), DEFAULT);
    }

    #[test]
    fn the_constants_cut_where_the_queue_cut() {
        for first in [false, true] {
            for non_empty in [0, 1, 15, 16, 17, 47, 48, 49] {
                for words in [0, 1, 19_999, 20_000, 20_001, 55_999, 56_000, 56_001] {
                    for w in [0, 1, 2, 20_000, 56_000] {
                        assert_eq!(
                            DEFAULT.splits(first, non_empty, words, w),
                            old_splits(first, non_empty, words, w),
                            "first {first}, {non_empty} segments, {words} words, then {w}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_number_sets_the_next_chunks_and_the_joined_batch_with_segments_in_step() {
        let l = parse(Some("112000"));
        assert_eq!(
            l,
            Limits { first_segs: 16, first_words: 20_000, next_segs: 96, next_words: 112_000, merged_words: 112_000 }
        );
        // A chunk after the first now takes what two took.
        assert!(!l.splits(false, 48, 56_000, 1_000));
        assert!(l.splits(false, 96, 56_000, 1_000));
        assert!(l.splits(false, 2, 111_500, 1_000));
        // The first chunk is as it was.
        assert!(l.splits(true, 16, 100, 1));
        assert!(l.splits(true, 1, 19_500, 1_000));
    }

    #[test]
    fn a_second_number_sets_the_first_chunk() {
        let l = parse(Some("28000,56000"));
        assert_eq!(
            l,
            Limits { first_segs: 45, first_words: 56_000, next_segs: 24, next_words: 28_000, merged_words: 28_000 }
        );
        assert!(!l.splits(true, 16, 20_000, 1_000));
        assert!(l.splits(false, 24, 100, 1));
    }

    #[test]
    fn numbers_are_kept_within_bounds_and_a_limit_has_one_segment_at_least() {
        let l = parse(Some("1,5000000"));
        assert_eq!((l.next_words, l.merged_words, l.first_words), (1_000, 1_000, 1_000_000));
        assert_eq!((l.next_segs, l.first_segs), (1, 800));
        // An empty segment never begins a chunk, nor does the chunk's first segment.
        assert!(!l.splits(false, 5, 999_999, 0));
        assert!(!l.splits(false, 0, 0, 2_000_000));
    }
}
