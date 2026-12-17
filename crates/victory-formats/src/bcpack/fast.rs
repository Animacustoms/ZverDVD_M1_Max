//! BCPack through `fast-bcpack` 0.2.0 (Sergey Aksenov's, from Ahmet Dedeler's
//! bcpack-rs; MIT OR Apache-2.0): the same bytes as [`super::decode`], with
//! AVX2 where the processor says it has it (Rosetta does since macOS 15).
//! `VICTORY_BCPACK_FAST=1` of the DirectStorage workers.
//!
//! From WinMac #263 (5f2e861, GPL-3.0): the wrapper, [`decode_controls`] and
//! the tests that compare the two.

use fast_bcpack::{bc6h, bc7, format::Mode, rans};

use super::Error;

/// The format's constant tables as the library keeps them.
pub struct Tables(fast_bcpack::Tables);

impl Tables {
    /// The tables VIctory ships with.
    pub fn builtin() -> Result<Tables, String> {
        Tables::parse(super::BUILTIN)
    }

    /// [`super::Tables::parse`]'s file.
    pub fn parse(bytes: &[u8]) -> Result<Tables, String> {
        fast_bcpack::Tables::parse(bytes).map(Tables).map_err(|e| e.to_string())
    }
}

/// [`super::decode`], the same blocks and the same streams refused.
pub fn decode(bc: u8, src: &[u8], dst: &mut [u8], tables: &Tables) -> Result<(), Error> {
    // (The library takes BC2 with tables of its own; we have none.)
    if !matches!(bc, 1 | 3..=7) {
        return Err(Error("unsupported BC format"));
    }
    match fast_bcpack::decode(bc, src, dst, &tables.0) {
        Err(_) if matches!(bc, 6 | 7) && !dst.is_empty() && dst.len().is_multiple_of(16) => decode_controls(bc, src, dst, &tables.0),
        result => result.map_err(|_| Error("a stream the fast decoder refuses")),
    }
}

/// The reference ignores BC7's reserved control bit. It also writes the
/// valid prefix before reporting an undefined BC6H/BC7 control, but never
/// writes anything on entropy errors. Only retry these formats on failure.
#[cold]
fn decode_controls(
    bc: u8,
    src: &[u8],
    dst: &mut [u8],
    tables: &fast_bcpack::Tables,
) -> Result<(), Error> {
    let error = Error("a stream the fast decoder refuses");
    let mode = if bc == 6 { Mode::Bc6h } else { Mode::Bc7 };
    let Ok(mut lanes) = rans::decode_slice(src, mode.alphabet_bits(), dst.len() / 8) else {
        return Err(error);
    };
    let invalid = lanes.lane(15).chunks_exact(2).position(|pair| {
        if bc == 6 {
            pair[0] >= 14
        } else {
            tables.bc7.control[bc7::control_code(pair[0], pair[1])].is_none()
        }
    });
    if let Some(block) = invalid {
        if block == 0 {
            return Err(error);
        }
        // Compact the lane-major symbols to just the preceding blocks.
        let keep = block * 2;
        for lane in 1..lanes.lanes {
            let start = lane * lanes.target;
            lanes.symbols.copy_within(start..start + keep, lane * keep);
        }
        lanes.target = keep;
        lanes.symbols.truncate(lanes.lanes * keep);
    }
    let blocks = if bc == 6 {
        bc6h::assemble(&lanes, &tables.bc6h).map_err(|_| error)?.blocks
    } else {
        bc7::assemble(&lanes, &tables.bc7).blocks
    };
    dst[..blocks.len()].copy_from_slice(&blocks);
    if invalid.is_some() {
        Err(error)
    } else {
        Ok(())
    }
}

#[cfg(test)]
#[path = "parity.rs"]
mod parity;
