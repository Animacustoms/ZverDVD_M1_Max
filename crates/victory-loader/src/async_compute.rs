//! The title's own async compute switched off (`VICTORY_TITLE_ASYNC_COMPUTE=0`;
//! on as the title has it unless asked).
//!
//! At start-up the title stores 1 into its async compute switch with
//! `mov byte [rip+disp32], 1`; the last byte made 0 stores 0, and the
//! title's work that would go to its compute queues goes with the rest.
//! Here its four compute queues are held in order and given to the one
//! Metal queue as their waits hold (`victory_gpu` `hold`), so there is no
//! real parallel async compute to lose: what changes is the order of the
//! title's work and the waits across queues. The "metal queue stats" line
//! comes on with it (compute lists executed, segments that waited).
//!
//! The site and its bytes from the fork of the same base (larp, GPL-3.0-or-later:
//! `crates/larp-game/src/subrender.rs` `async_compute`, written there with
//! its last byte 0 in `apps/larp/src/subrender.rs`). Only for the build the
//! offset is for (by its BLAKE3), and only if all seven bytes are the
//! expected ones in the mapped image; otherwise nothing is written and the
//! start-up line says so. Only an offset and a short byte pattern of the
//! build are stored here (docs/asset-policy.md).

/// The switch: `0` turns the title's async compute off; unset, `1` or
/// anything else leaves the title as it is and says nothing.
pub const SWITCH: &str = "VICTORY_TITLE_ASYNC_COMPUTE";

/// How the BLAKE3 (hex) of the executable the offset is for starts.
const BUILD: &str = "b99f876b74d4a77f";

/// The store of the switch, by RVA: `mov byte [rip+0x08F4E9DA], 1`.
const SITE: u32 = 0x019F_4F78;
const STORE_ON: [u8; 7] = [0xC6, 0x05, 0xDA, 0xE9, 0xF4, 0x08, 0x01];
const STORE_OFF: [u8; 7] = [0xC6, 0x05, 0xDA, 0xE9, 0xF4, 0x08, 0x00];

/// `None`: not asked for. `Some(Err(why))`: asked for, and the title stays
/// as it is. `switch_value` is [`SWITCH`]'s value and `build` the BLAKE3
/// (hex) of the original executable.
pub fn wanted(switch_value: Option<&str>, build: &str) -> Option<Result<(), String>> {
    if switch_value.map(str::trim) != Some("0") {
        return None;
    }
    let known = build.get(..BUILD.len()).is_some_and(|start| start.eq_ignore_ascii_case(BUILD));
    Some(if known { Ok(()) } else { Err("not the build it was written for (another executable)".into()) })
}

/// The bytes that go at [`SITE`] if `found` (the image's there, `size` the
/// image's) are the expected ones; why not otherwise.
fn replacement(size: u32, found: Option<&[u8]>) -> Result<[u8; 7], String> {
    if u64::from(SITE) + STORE_ON.len() as u64 > u64::from(size) {
        return Err("not the build it was written for (the image is too small)".into());
    }
    match found {
        Some(bytes) if bytes == STORE_ON => Ok(STORE_OFF),
        _ => Err(format!("bytes differ at +{SITE:#x}, left on")),
    }
}

/// The start-up line's text, after the `async compute` label.
fn line(done: &Result<(), String>) -> String {
    match done {
        Ok(()) => format!("{SWITCH}=0: the title's async compute switched off (1 byte at +{SITE:#x})"),
        Err(why) => format!("{SWITCH}=0: left on: {why}"),
    }
}

/// Writes the switch's store in the image of `size` bytes mapped at `base`
/// if [`wanted`] says so and its bytes are the expected ones. Before any
/// title thread runs. Returns what to print at start-up; `None` when not
/// asked for.
#[cfg(windows)]
pub fn at_start(switch_value: Option<&str>, build: &str, base: u64, size: u32) -> Option<String> {
    let done = wanted(switch_value, build)?.and_then(|()| {
        let found = (u64::from(SITE) + STORE_ON.len() as u64 <= u64::from(size))
            // SAFETY: inside the mapped image, checked just above.
            .then(|| unsafe { std::slice::from_raw_parts((base + u64::from(SITE)) as *const u8, STORE_ON.len()) });
        let off = replacement(size, found)?;
        if crate::patch_code(base, SITE, &STORE_ON, &off) {
            Ok(())
        } else {
            Err(format!("the bytes at +{SITE:#x} could not be written, left on"))
        }
    });
    Some(line(&done))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    #[test]
    fn only_0_on_the_build_asks_for_it() {
        for value in [None, Some(""), Some("1"), Some("off"), Some("00"), Some("x")] {
            assert_eq!(wanted(value, KNOWN), None, "{value:?}");
        }
        assert_eq!(wanted(Some(" 0 "), &KNOWN.to_uppercase()), Some(Ok(())));
        assert!(wanted(Some("0"), "c99f876b74d4a77f").unwrap().unwrap_err().contains("not the build"));
        assert!(KNOWN.starts_with(BUILD));
    }

    /// The store's displacement and immediate: one byte changes, the last.
    #[test]
    fn the_patch_is_the_stores_last_byte() {
        assert_eq!(&STORE_ON[..2], &[0xC6, 0x05], "mov byte [rip+disp32], imm8");
        assert_eq!(STORE_ON[..6], STORE_OFF[..6]);
        assert_eq!((STORE_ON[6], STORE_OFF[6]), (1, 0));
    }

    /// Written only where all seven bytes are the expected ones.
    #[test]
    fn other_bytes_write_nothing() {
        let size = 0x0800_0000;
        assert_eq!(replacement(size, Some(&STORE_ON)), Ok(STORE_OFF));
        for k in 0..STORE_ON.len() {
            let mut other = STORE_ON;
            other[k] ^= 0x10;
            assert!(replacement(size, Some(&other)).unwrap_err().contains("left on"), "byte {k}");
        }
        // Already off (written once before): not taken for the expected bytes.
        assert!(replacement(size, Some(&STORE_OFF)).is_err());
        assert!(replacement(SITE + 3, None).unwrap_err().contains("too small"));
        assert!(line(&Ok(())).contains("+0x19f4f78") && line(&Err("x".into())).ends_with("left on: x"));
    }
}
