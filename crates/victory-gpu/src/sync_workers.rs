//! mac: how many of rayon's workers a heap sync shares its changed slots
//! among (`VICTORY_MIRROR_SYNC_WORKERS=<1-6>`, off by default: up to 6, as
//! before).
//!
//! The heap sync before a submission (`descriptor::sync`) makes the slots
//! the title's stores report (the told path) and the slots its writes
//! touched (the written path) on up to 6 of rayon's workers. Those run at
//! normal priority (Mach 31), level with the DirectStorage workers. Under
//! `VICTORY_MIRROR_PUT_OFF=1` the told path makes about twice the slots
//! (series pa/pb, 12 Dec), and streaming's latency p95 went from 64.7 to
//! 124.4 ms with the worker's own time per read unchanged: the reads waited
//! longer (for a core, by the hypothesis this switch tests). With the switch at `n`, at most `n` workers share the slots;
//! at 1 the submitting thread makes them alone.

#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::OnceLock;

/// The most workers a heap sync shares slots among, with or without the
/// switch.
pub(crate) const MOST: usize = 6;

/// The switch's value: 1 to [`MOST`]; anything else is off.
fn parse(value: Option<&str>) -> Option<usize> {
    value?.trim().parse::<usize>().ok().filter(|n| (1..=MOST).contains(n))
}

/// The switch's limit, read once (said once); [`MOST`] without it.
fn limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let value = std::env::var("VICTORY_MIRROR_SYNC_WORKERS").ok();
        match (parse(value.as_deref()), value) {
            (Some(n), _) => {
                tracing::info!(n, "VICTORY_MIRROR_SYNC_WORKERS: a heap sync shares its changed slots among at most n of rayon's workers");
                n
            }
            (None, Some(value)) => {
                tracing::warn!(value, "VICTORY_MIRROR_SYNC_WORKERS: not 1-6; a heap sync uses up to 6 workers");
                MOST
            }
            (None, None) => MOST,
        }
    })
}

/// The workers a heap sync shares its slots among: rayon's, at most the
/// switch's limit, at least 1 (1: on the calling thread alone). rayon is a
/// Windows dependency of this crate.
#[cfg(windows)]
pub(crate) fn workers() -> usize {
    rayon::current_num_threads().clamp(1, limit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_to_six_turn_it_on() {
        for off in [None, Some(""), Some("0"), Some("7"), Some("-1"), Some("two"), Some("1.5")] {
            assert_eq!(parse(off), None, "{off:?}");
        }
        assert_eq!(parse(Some("1")), Some(1));
        assert_eq!(parse(Some(" 2 ")), Some(2));
        assert_eq!(parse(Some("6")), Some(MOST));
    }
}
