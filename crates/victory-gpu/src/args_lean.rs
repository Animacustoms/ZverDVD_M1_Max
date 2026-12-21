//! mac: `VICTORY_ARGS_LEAN=1` or `=2` (off by default; the specification of
//! 21 December for a draw's arguments): the same arguments with less work.
//!
//! `1`: in `Recording::arguments_into` the constants' words and the root
//! views' places of a call are kept in buffers of the recording and only the
//! words used are zeroed (not 64 words and 16 places a parameter); the view
//! heap's twin is found once a call; a draw's heap handles are kept while
//! the heaps bound are the same. The bytes, the fixes and the slots given
//! are the same by construction.
//!
//! `2`: `1`, and `shadow::buffer_holding` answers a question of one byte
//! from the range of a buffer it has found before (8 ranges a thread, under
//! the same epoch as its answers by exact address): the constants of each
//! draw are at a new address in the same few buffers, and each asked the
//! buffers' map under its lock (about 4,400 times a frame in session 8b).
//! The answer is the one the map would give, by construction: a range is
//! kept only for a buffer that alone starts where it does, and answers
//! only addresses below the next buffer's start.
//!
//! `VICTORY_ARGS_STATS=1` says how many questions the ranges answered.
//!
//! `3`: `2`, and with `VICTORY_METAL_ROOT_KEEP` a root view's place is
//! worked out from a place the thread found before in the same wrap
//! (`crate::metal::memory::translate_root_view`): the same object and the
//! same bytes, the address' distance on. `ROOT_KEEP` alone keeps a place
//! by its exact address, and each draw's constants are at a new one: it
//! found 12 % of them (session 9). Not the same by construction: where
//! spans overlap, the whole lookup might give another span over the same
//! memory (another handle and pair, the same bytes). So first `check`:
//! `2`, and every place worked out so is also looked up whole and compared
//! (the GPU address must be the same; another object is counted), the
//! lookup's answer being the one given. The "wraps lock reads by source"
//! line (`VICTORY_METAL_CORE_WAIT=1`) counts both.

/// The switch's level: 0 (off), 1, 2 or 3 (`check`: 2, see [`check`]). Read once; said once.
pub(crate) fn level() -> u8 {
    set().0
}

/// `VICTORY_ARGS_LEAN=check`: a root view's place worked out from its wrap's
/// range is compared with the whole lookup's, which is the one given.
pub(crate) fn check() -> bool {
    set().1
}

fn set() -> (u8, bool) {
    static SET: std::sync::OnceLock<(u8, bool)> = std::sync::OnceLock::new();
    *SET.get_or_init(|| {
        let set = parse(std::env::var("VICTORY_ARGS_LEAN").ok().as_deref());
        if set.0 > 0 {
            tracing::info!(
                level = set.0,
                check = set.1,
                "VICTORY_ARGS_LEAN: a draw's arguments with less work (1: no zeroing of whole arrays, the view heap's twin once a call, heap handles kept;                  2: and a buffer found before answers by its range; 3: and a root view's place is worked out from one found before in its wrap, with                  VICTORY_METAL_ROOT_KEEP; check: 2, and each such place compared with the whole lookup's)"
            );
        }
        set
    })
}

fn parse(value: Option<&str>) -> (u8, bool) {
    match value.map(str::trim) {
        Some("1") => (1, false),
        Some("2") => (2, false),
        Some("3") => (3, false),
        Some("check") => (2, true),
        _ => (0, false),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn its_values() {
        let levels = [None, Some("0"), Some("1"), Some(" 2 "), Some("3"), Some("check"), Some("4")].map(super::parse);
        assert_eq!(levels, [(0, false), (0, false), (1, false), (2, false), (3, false), (2, true), (0, false)]);
    }
}
