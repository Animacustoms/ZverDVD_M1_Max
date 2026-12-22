//! mac: how many of rayon's workers a heap sync shares its changed slots
//! among: up to [`MOST`].
//!
//! The heap sync before a submission (`descriptor::sync`) makes the slots
//! the title's stores report (the told path) and the slots its writes
//! touched (the written path) on up to 6 of rayon's workers.

#![cfg_attr(not(windows), allow(dead_code))]

/// The most workers a heap sync shares slots among.
pub(crate) const MOST: usize = 6;

/// The workers a heap sync shares its slots among: rayon's, at most
/// [`MOST`], at least 1 (1: on the calling thread alone). rayon is a
/// Windows dependency of this crate.
#[cfg(windows)]
pub(crate) fn workers() -> usize {
    rayon::current_num_threads().clamp(1, MOST)
}
