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

/// The switch's level: 0 (off), 1 or 2. Read once; said once.
pub(crate) fn level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        let level = parse(std::env::var("VICTORY_ARGS_LEAN").ok().as_deref());
        if level > 0 {
            tracing::info!(
                level,
                "VICTORY_ARGS_LEAN: a draw's arguments with less work (1: no zeroing of whole arrays, the view heap's twin once a call, heap handles kept; 2: and a buffer found before answers by its range)"
            );
        }
        level
    })
}

fn parse(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        Some("1") => 1,
        Some("2") => 2,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_one_and_two_turn_it_on() {
        assert_eq!([super::parse(None), super::parse(Some("0")), super::parse(Some("1")), super::parse(Some(" 2 ")), super::parse(Some("3")), super::parse(Some("check"))], [0, 0, 1, 2, 0, 0]);
    }
}
