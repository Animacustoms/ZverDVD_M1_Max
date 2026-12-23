//! mac (`VICTORY_SLEEP_ZERO_SKIP=1`, off by default): the title's `Sleep(0)`
//! in the middle of a recording task returns at once.
//!
//! from vodka-macos d16acab (`crates/larp-hle/src/modules/waits.rs` and
//! `apps/larp/src/subrender.rs`, GPL-3.0-or-later; there
//! `LARP_SUBRENDER_SKIP_YIELD`): the place, the title's code checked there
//! and that this one `Sleep(0)` may be left out. What it is and what it
//! costs is told, and counted, by `sleep_zero`.
//!
//! A `Sleep(0)` is left out where all of this holds:
//!
//! - it returns to [`TASK_YIELD`] of the title's image;
//! - the title's code there is the one known ([`CHECKS`]: the call, the
//!   flag's taking that jumps on, the `Sleep(0)` it jumps to). It is looked
//!   at once, at the first call that returns there; any other code, and every
//!   call goes to the host as without the switch, which the log says;
//! - with `VICTORY_METAL_AB=yield`, the frame is of half B.
//!
//! The source also asks that its hook of the recording task's start is under
//! way. We have no such hook: the place alone decides (in the run of 22
//! December every call from it came from the recording threads, one a frame).
//! The flag is taken and the phase runs as the title wrote them; every other
//! `Sleep(0)` stays, as threads that spin on one would hold a core.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use super::sleep_zero::TASK_YIELD;

/// The switch.
pub(crate) const SWITCH: &str = "VICTORY_SLEEP_ZERO_SKIP";

/// The title's code that makes the call at [`TASK_YIELD`] a `Sleep(0)`, by
/// offset in its image.
const CHECKS: [(usize, &[u8]); 3] = [
    // call 0x11fa20
    (TASK_YIELD - 5, &[0xe8, 0x1d, 0x8f, 0x79, 0xff]),
    // The end of it: lock cmpxchg [rcx + rdx], r8b; je 0x4fb0e90; ret
    (0x0011_fa40, &[0xf0, 0x44, 0x0f, 0xb0, 0x04, 0x11, 0x0f, 0x84, 0x44, 0x14, 0xe9, 0x04, 0xc3]),
    // xor ecx, ecx; jmp [the import slot of Sleep]
    (0x04fb_0e90, &[0x31, 0xc9, 0x48, 0xff, 0x25, 0xff, 0x2c, 0x7e, 0x01]),
];

/// Whether the switch's value and the run's halves leave the yield out:
/// (on, by halves).
fn parse(value: Option<&str>, ab: Option<&str>) -> (bool, bool) {
    let on = value.map(str::trim) == Some("1");
    (on, on && ab.map(str::trim) == Some("yield"))
}

fn mode() -> (bool, bool) {
    static MODE: OnceLock<(bool, bool)> = OnceLock::new();
    *MODE.get_or_init(|| {
        let (value, ab) = (std::env::var(SWITCH).ok(), std::env::var("VICTORY_METAL_AB").ok());
        let mode = parse(value.as_deref(), ab.as_deref());
        match (mode, value.as_deref().map(str::trim)) {
            ((true, halves), _) => tracing::info!(
                halves,
                "{SWITCH}=1: the title's Sleep(0) in the middle of a recording task (returns to title+{TASK_YIELD:#x}) returns at once (halves: in half B of VICTORY_METAL_AB=yield alone)"
            ),
            (_, None | Some("" | "0")) => {}
            (_, Some(other)) => tracing::warn!("{SWITCH}={other}: unknown (1): off"),
        }
        if !mode.0 && ab.as_deref().map(str::trim) == Some("yield") {
            tracing::warn!("VICTORY_METAL_AB=yield does nothing: its switch ({SWITCH}=1) is off");
        }
        mode
    })
}

pub(crate) fn on() -> bool {
    mode().0
}

/// Whether the title's code is the one known; `read` gives the byte at an
/// offset in its image, `None` past the end. The offset it differs at.
fn check(read: impl Fn(usize) -> Option<u8>) -> Result<(), usize> {
    for (at, code) in CHECKS {
        for (k, byte) in code.iter().enumerate() {
            if read(at + k) != Some(*byte) {
                return Err(at + k);
            }
        }
    }
    Ok(())
}

/// What is known of the place: nothing yet, its address, or that the
/// title's code there is another.
const UNKNOWN: usize = 0;
const OTHER_CODE: usize = 1;

/// Whether a call that returns to `caller` is the yield. `find` looks at the
/// title's image (once, for the first `caller` that can be the place).
fn is_yield(place: &AtomicUsize, caller: usize, find: impl FnOnce(usize) -> Option<bool>) -> bool {
    match place.load(Relaxed) {
        // An image lies at a multiple of 64 KiB: the offset's low bits are the address's.
        UNKNOWN if (caller ^ TASK_YIELD) & 0xffff == 0 => match find(caller) {
            Some(known) => {
                place.store(if known { caller } else { OTHER_CODE }, Relaxed);
                known
            }
            None => false,
        },
        UNKNOWN | OTHER_CODE => false,
        known => known == caller,
    }
}

/// Whether `caller` is the place in the title's image, and the code there
/// the one known; `None` where it is another place.
fn find(caller: usize) -> Option<bool> {
    if victory_loader::title_offset(caller) != Some(TASK_YIELD) {
        return None;
    }
    let base = caller - TASK_YIELD;
    // SAFETY: a byte of the title's image, mapped for the life of the process, at an offset the image holds.
    let read = |at: usize| (victory_loader::title_offset(base + at) == Some(at)).then(|| unsafe { ((base + at) as *const u8).read() });
    Some(match check(read) {
        Ok(()) => {
            tracing::info!("sleep yield: met at title+{TASK_YIELD:#x}, the title's code there is the one known: it is left out from here on ({SWITCH}=1)");
            true
        }
        Err(at) => {
            tracing::warn!("sleep yield: the title's code differs at title+{at:#x}: its Sleep(0) stays ({SWITCH}=1 does nothing)");
            false
        }
    })
}

/// Whether the title's `Sleep(0)` that returns to `caller` is left out now
/// (it is then counted).
pub(crate) fn skip(caller: usize) -> bool {
    static PLACE: AtomicUsize = AtomicUsize::new(UNKNOWN);
    static SKIPPED: AtomicU64 = AtomicU64::new(0);
    let (on, halves) = mode();
    // (The place first: it is looked at in half A too, so the log says early whether the switch can do anything.)
    if !on || !is_yield(&PLACE, caller, find) || (halves && !victory_gpu::ab_half_b()) {
        return false;
    }
    let n = SKIPPED.fetch_add(1, Relaxed) + 1;
    if n == 1 || (n >= 512 && n.is_power_of_two()) {
        tracing::info!("sleep yield: {n} left out so far ({SWITCH}=1)");
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn off_unless_asked_for_and_by_halves_only_with_the_switch() {
        for value in [None, Some(""), Some("0"), Some("on"), Some("2")] {
            assert_eq!(parse(value, Some("yield")), (false, false), "{value:?}");
        }
        assert_eq!(parse(Some(" 1 "), None), (true, false));
        assert_eq!(parse(Some("1"), Some("record")), (true, false));
        assert_eq!(parse(Some("1"), Some(" yield ")), (true, true));
    }

    /// The three pieces of code lead from one to the next, and any other
    /// byte in them, or an image too short, is found.
    #[test]
    fn the_code_checked_is_the_call_the_flag_and_the_sleep() {
        let rel = |at: usize, k: usize| {
            let (rva, code) = CHECKS[at];
            (rva + k + 4).wrapping_add_signed(i32::from_le_bytes(code[k..k + 4].try_into().unwrap()) as isize)
        };
        assert_eq!(rel(0, 1), 0x0011_fa20, "the call goes to the flag's taking");
        assert!(CHECKS[1].0 > 0x0011_fa20);
        assert_eq!(rel(1, 8), CHECKS[2].0, "which jumps on to the Sleep");

        let byte = |at: usize| CHECKS.iter().find_map(|(rva, code)| code.get(at.checked_sub(*rva)?).copied());
        assert_eq!(check(byte), Ok(()));
        for (rva, code) in CHECKS {
            for at in rva..rva + code.len() {
                assert_eq!(check(|a| byte(a).map(|b| if a == at { b ^ 1 } else { b })), Err(at));
                assert_eq!(check(|a| byte(a).filter(|_| a != at)), Err(at));
            }
        }
    }

    /// The image is looked at once; after that only the place found counts,
    /// or none where the code is another.
    #[test]
    fn only_the_place_is_the_yield() {
        const BASE: usize = 0x1_4000_0000;
        let at = BASE + TASK_YIELD;
        let place = AtomicUsize::new(UNKNOWN);
        assert!(!is_yield(&place, at + 4, |_| panic!("cannot be the place")));
        assert!(!is_yield(&place, at + 0x1_0000, |_| None), "the same low bits elsewhere");
        assert_eq!(place.load(Relaxed), UNKNOWN);
        assert!(is_yield(&place, at, |c| Some(c == at)));
        let never = |_: usize| -> Option<bool> { panic!("known") };
        assert!(is_yield(&place, at, never));
        assert!(!is_yield(&place, at + 0x1_0000, never));
        assert!(!is_yield(&place, at - 5, never));

        let place = AtomicUsize::new(UNKNOWN);
        assert!(!is_yield(&place, at, |_| Some(false)));
        assert!(!is_yield(&place, at, never), "other code: the host's for good");
    }

    /// A caller outside the title's image is never the place.
    #[test]
    fn a_caller_outside_the_title_is_not_looked_at() {
        assert_eq!(find(0x1_0000 + TASK_YIELD), None);
    }
}
