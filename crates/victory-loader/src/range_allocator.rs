//! The race in the title's 16-bit range allocator, fixed
//! (`VICTORY_RANGE_ALLOCATOR_FIX=1`; off unless asked).
//!
//! The allocator's slot ensure reads a slot's sizes, calls its free and
//! alloc helpers (each of which takes the allocator's lock for itself) and
//! ends in a tail call, with nothing held across the whole: two workers can
//! both pass the size test on one slot and overwrite a live node. The free
//! lists then take a cycle (a walker spins for good) or a link becomes -1,
//! and the free-node check takes -1 for a free node's head, so the merge
//! scales it by the node's 20 bytes and writes far outside the array. Two
//! fixes: the slot ensure runs whole under the allocator's own lock (it is
//! recursive: it counts its owner's re-entries, so the helpers' own lock and
//! unlock nest), through a detour that keeps the function as it was
//! callable ([`crate::detour::detour`]); and the free-node check's `je`
//! becomes `jbe`, one byte, same target, so -1 (above the heads) is not
//! taken for one.
//!
//! From the fork of the same base (larp d3ef0dae, GPL-3.0-or-later:
//! `apps/larp/src/hooks.rs` `range_allocator`, `slot_ensure_locked`, the
//! offsets in `crates/larp-game/src/hooks.rs` `RangeAllocator`), there
//! ported from Victory-xmem `crates/victory-loader/src/range_allocator.rs`
//! (upstream PR #466, by vMohammad24, GPL-3.0-or-later). Here: only for the
//! build the offsets are for (by its BLAKE3), and only if every byte this
//! relies on is the expected one in the mapped image ([`CHECKS`]: the two
//! sites, the lock's and unlock's entries, and a helper's own lock of the
//! object), before anything is written; otherwise nothing is written and
//! the start-up line says which.
//!
//! One start-up line says what was done. Only offsets and short byte
//! patterns of the build are stored here (docs/asset-policy.md).

#[cfg(windows)]
use std::sync::atomic::{AtomicUsize, Ordering};

/// The switch: `1` puts the fixes in; unset or anything else leaves the
/// title as it is and says nothing.
pub const SWITCH: &str = "VICTORY_RANGE_ALLOCATOR_FIX";

/// How the BLAKE3 (hex) of the executable the offsets are for starts.
const BUILD: &str = "b99f876b74d4a77f";

/// The slot ensure, `(this, size, slot)`, by RVA, and its first whole
/// instructions, the detour's displaced bytes: `push rsi; push rdi; push rbp;
/// push rbx; sub rsp, 0x28; mov ebp, [r8+4]; mov rdi, r8`. No RIP-relative
/// operand, no relative branch, and none of the function's branches lands in
/// them (its targets are +0x35 and later).
const SLOT_ENSURE: u32 = 0x00BC_0380;
const SLOT_ENSURE_ENTRY: [u8; 15] = [0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x28, 0x41, 0x8B, 0x68, 0x04, 0x4C, 0x89, 0xC7];

/// The allocator's lock object, and its lock and unlock (each takes it in
/// `rcx`), by RVA.
const LOCK_OBJECT: u32 = 0x076B_8E70;
const LOCK: u32 = 0x0000_4B40;
const UNLOCK: u32 = 0x04D9_DAB0;

/// The free-node check: `cmp word [rip+…] (head A, +0x908F030), cx; je +0xA`,
/// and the same with `jbe`.
const FREE_NODE: u32 = 0x00AD_52DB;
const FREE_NODE_JE: [u8; 9] = [0x66, 0x39, 0x0D, 0x4E, 0x9D, 0x5B, 0x08, 0x74, 0x0A];
const FREE_NODE_JBE: [u8; 9] = [0x66, 0x39, 0x0D, 0x4E, 0x9D, 0x5B, 0x08, 0x76, 0x0A];

/// A helper of the slot ensure (its slot free, +0xBC04D0) taking the lock:
/// `lea rcx, [rip+…] (the object); call (the lock)`.
const HELPER_LOCKS: u32 = 0x00BC_04D8;
const HELPER_LOCKS_BYTES: [u8; 12] = [0x48, 0x8D, 0x0D, 0x91, 0x89, 0xAF, 0x06, 0xE8, 0x5C, 0x46, 0x44, 0xFF];

/// Every byte the fixes rely on, by RVA, compared before anything is
/// written: one differs and nothing is.
const CHECKS: [(u32, &[u8], &str); 5] = [
    (SLOT_ENSURE, &SLOT_ENSURE_ENTRY, "the slot ensure's entry"),
    (FREE_NODE, &FREE_NODE_JE, "the free-node check"),
    // push r15; push r14; push rsi; push rdi; push rbp; push rbx; sub rsp, 0x28.
    (LOCK, &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x28], "the lock's entry"),
    // mov rax, [rcx]; dec dword [rcx+0x10]; jne (the owner's re-entries).
    (UNLOCK, &[0x48, 0x8B, 0x01, 0xFF, 0x49, 0x10, 0x75, 0x2A], "the unlock's entry"),
    (HELPER_LOCKS, &HELPER_LOCKS_BYTES, "a helper's lock of the allocator's object"),
];

/// Whether to put the fixes in, from everything but the image's bytes.
/// `None`: not asked for, so nothing is done or said. `Some(Err(why))`:
/// asked for, and the title stays as it is. `switch_value` is the value of
/// [`SWITCH`] and `build` the BLAKE3 (hex) of the original executable.
pub fn wanted(switch_value: Option<&str>, build: &str) -> Option<Result<(), String>> {
    if switch_value.map(str::trim) != Some("1") {
        return None;
    }
    let known = build.get(..BUILD.len()).is_some_and(|start| start.eq_ignore_ascii_case(BUILD));
    Some(if known { Ok(()) } else { Err("not the build it was written for (another executable)".into()) })
}

/// The first of [`CHECKS`] whose bytes are not the expected ones in an image
/// of `size` bytes read by `at(rva, len)`, as the reason to write nothing.
fn first_differing<'a>(size: u32, at: impl Fn(u32, usize) -> &'a [u8]) -> Result<(), String> {
    for (rva, bytes, what) in CHECKS {
        if u64::from(rva) + bytes.len() as u64 > u64::from(size) {
            return Err("not the build it was written for (the image is too small)".into());
        }
        if at(rva, bytes.len()) != bytes {
            return Err(format!("the bytes at +{rva:#x} ({what}) are not the expected ones; nothing written"));
        }
    }
    Ok(())
}

/// The start-up line's text, after the `range alloc` label.
fn line(done: &Result<(), String>) -> String {
    match done {
        Ok(()) => format!(
            "fixed: the slot ensure at +{SLOT_ENSURE:#x} runs under the allocator's lock, the free-node check at +{FREE_NODE:#x} rejects the -1 link ({SWITCH}=1)"
        ),
        Err(why) => format!("left as it was, its race stays ({SWITCH}=1): {why}"),
    }
}

#[cfg(windows)]
type LockFn = unsafe extern "system" fn(usize);
#[cfg(windows)]
type SlotEnsureFn = unsafe extern "system" fn(usize, u32, usize) -> usize;

/// The lock object, the lock and the unlock in the mapped image, and the
/// slot ensure as it was (the detour's copy); stored before the detour is
/// placed and never changed (but by the tests).
#[cfg(windows)]
static OBJECT_AT: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static LOCK_AT: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static UNLOCK_AT: AtomicUsize = AtomicUsize::new(0);
#[cfg(windows)]
static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

/// In place of the slot ensure: the function as it was, whole, under the
/// allocator's lock.
#[cfg(windows)]
unsafe extern "system" fn slot_ensure_locked(this: usize, size: u32, slot: usize) -> usize {
    // SAFETY: stored before the detour is placed (`at_start`, or a test's own).
    let (lock, unlock, original) = unsafe {
        (
            std::mem::transmute::<usize, LockFn>(LOCK_AT.load(Ordering::Relaxed)),
            std::mem::transmute::<usize, LockFn>(UNLOCK_AT.load(Ordering::Relaxed)),
            std::mem::transmute::<usize, SlotEnsureFn>(ORIGINAL.load(Ordering::Acquire)),
        )
    };
    let object = OBJECT_AT.load(Ordering::Relaxed);
    // SAFETY: the allocator's own object and entry points, and the function
    // as it was with its own arguments.
    unsafe {
        lock(object);
        let out = original(this, size, slot);
        unlock(object);
        out
    }
}

/// Puts the fixes in the image of `size` bytes mapped at `base` if
/// [`wanted`] says so and every byte of [`CHECKS`] is the expected one.
/// Before any title thread runs. Returns what to print at start-up; `None`
/// when not asked for.
#[cfg(windows)]
pub fn at_start(switch_value: Option<&str>, build: &str, base: u64, size: u32) -> Option<String> {
    let done = wanted(switch_value, build)?.and_then(|()| {
        // SAFETY: inside the mapped image (`first_differing` checks the size first).
        first_differing(size, |rva, len| unsafe { std::slice::from_raw_parts((base + u64::from(rva)) as *const u8, len) })?;
        let base = base as usize;
        OBJECT_AT.store(base + LOCK_OBJECT as usize, Ordering::Relaxed);
        LOCK_AT.store(base + LOCK as usize, Ordering::Relaxed);
        UNLOCK_AT.store(base + UNLOCK as usize, Ordering::Relaxed);
        // SAFETY: the bytes are this build's, checked above: whole
        // instructions no branch targets, without relative operands; no
        // title code runs yet; the hook has the function's signature.
        unsafe {
            crate::detour::detour(
                base + SLOT_ENSURE as usize,
                &SLOT_ENSURE_ENTRY,
                &[],
                slot_ensure_locked as *const () as usize,
                &ORIGINAL,
            )
        }
        .map_err(|e| format!("the slot ensure not wrapped: {e}; nothing written"))?;
        if crate::patch_code(base as u64, FREE_NODE, &FREE_NODE_JE, &FREE_NODE_JBE) {
            Ok(())
        } else {
            Err(format!(
                "the slot ensure runs under the lock, but the free-node check at +{FREE_NODE:#x} could not be written (it still takes -1)"
            ))
        }
    });
    Some(line(&done))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    /// The offsets agree with each other: the helper's `lea` aims at the
    /// object and its `call` at the lock; the free-node `cmp` reads head A;
    /// the patch is one byte, `je` to `jbe`, the same target.
    #[test]
    fn the_bytes_agree_with_the_offsets() {
        let disp = |at: usize| i32::from_le_bytes(HELPER_LOCKS_BYTES[at..at + 4].try_into().unwrap()) as i64;
        assert_eq!(i64::from(HELPER_LOCKS) + 7 + disp(3), i64::from(LOCK_OBJECT));
        assert_eq!(HELPER_LOCKS_BYTES[7], 0xE8, "call rel32");
        assert_eq!(i64::from(HELPER_LOCKS) + 12 + disp(8), i64::from(LOCK));
        let cmp = i32::from_le_bytes(FREE_NODE_JE[3..7].try_into().unwrap()) as i64;
        assert_eq!(i64::from(FREE_NODE) + 7 + cmp, 0x908_F030, "head A");
        assert_eq!((FREE_NODE_JE[7], FREE_NODE_JBE[7]), (0x74, 0x76), "je short, jbe short");
        assert_eq!(FREE_NODE_JE.iter().zip(FREE_NODE_JBE).filter(|(a, b)| *a != b).count(), 1);
        assert!((5..=19).contains(&SLOT_ENSURE_ENTRY.len()));
        assert_eq!(CHECKS[0].1, &SLOT_ENSURE_ENTRY[..]);
        assert_eq!(CHECKS[1].1, &FREE_NODE_JE[..]);
    }

    #[test]
    fn only_1_on_the_build_asks_for_it() {
        for value in [None, Some(""), Some("0"), Some("on"), Some("2")] {
            assert_eq!(wanted(value, KNOWN), None, "{value:?}");
        }
        assert_eq!(wanted(Some(" 1 "), &KNOWN.to_uppercase()), Some(Ok(())));
        for build in ["c99f876b74d4a77f03af", "", "b99f876b"] {
            assert!(wanted(Some("1"), build).unwrap().unwrap_err().contains("not the build"), "{build:?}");
        }
        assert!(KNOWN.starts_with(BUILD));
    }

    /// Every byte is checked before anything is written: an image with all
    /// of them passes, one byte off in any of them and the line names that
    /// one; one too small says so.
    #[test]
    fn one_byte_off_anywhere_writes_nothing() {
        let image = |off: Option<(usize, usize)>| {
            move |rva: u32, len: usize| -> &'static [u8] {
                let (i, (_, bytes, _)) = CHECKS.iter().enumerate().find(|(_, c)| c.0 == rva).unwrap();
                let mut v = bytes.to_vec();
                assert_eq!(v.len(), len);
                if let Some((_, byte)) = off.filter(|&(which, _)| which == i) {
                    v[byte] ^= 1;
                }
                Box::leak(v.into_boxed_slice())
            }
        };
        let size = 0x0800_0000;
        assert_eq!(first_differing(size, image(None)), Ok(()));
        for (i, (rva, bytes, what)) in CHECKS.iter().enumerate() {
            for byte in [0, bytes.len() - 1] {
                let why = first_differing(size, image(Some((i, byte)))).unwrap_err();
                assert!(why.contains(&format!("+{rva:#x}")) && why.contains(what) && why.contains("nothing written"), "{why}");
            }
        }
        // The unlock's eight bytes end past an image that ends where they start.
        assert!(first_differing(UNLOCK, image(None)).unwrap_err().contains("too small"));
        assert!(line(&Ok(())).contains("+0xbc0380") && line(&Err("x".into())).ends_with("=1): x"));
    }

    #[cfg(windows)]
    mod locked {
        use super::super::{LOCK_AT, OBJECT_AT, ORIGINAL, UNLOCK_AT, slot_ensure_locked};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        static HELD: AtomicBool = AtomicBool::new(false);
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        static UNLOCKS: AtomicUsize = AtomicUsize::new(0);
        static INSIDE: AtomicUsize = AtomicUsize::new(0);
        static OVERLAPS: AtomicUsize = AtomicUsize::new(0);
        static UNHELD: AtomicBool = AtomicBool::new(false);
        static CONTENDED: AtomicBool = AtomicBool::new(false);
        static ENTERED: AtomicBool = AtomicBool::new(false);
        static SLOT: AtomicUsize = AtomicUsize::new(0);
        static OBJECT_SEEN: AtomicUsize = AtomicUsize::new(0);

        unsafe extern "system" fn lock(object: usize) {
            OBJECT_SEEN.store(object, Ordering::Relaxed);
            ATTEMPTS.fetch_add(1, Ordering::SeqCst);
            let deadline = Instant::now() + Duration::from_secs(5);
            while HELD.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                assert!(Instant::now() < deadline, "the lock was never given back");
                std::thread::yield_now();
            }
        }

        unsafe extern "system" fn unlock(_: usize) {
            UNLOCKS.fetch_add(1, Ordering::SeqCst);
            HELD.store(false, Ordering::Release);
        }

        /// The slot ensure as it was: a read and a write of the slot's size
        /// with a wait between, the window of the title's race.
        unsafe extern "system" fn slot_ensure(_: usize, size: u32, slot: usize) -> usize {
            UNHELD.fetch_or(!HELD.load(Ordering::Acquire), Ordering::Relaxed);
            if INSIDE.fetch_add(1, Ordering::SeqCst) != 0 {
                OVERLAPS.fetch_add(1, Ordering::SeqCst);
            }
            ENTERED.store(true, Ordering::Release);
            let old = SLOT.load(Ordering::Relaxed);
            // The first stays until the second worker is at the lock.
            let deadline = Instant::now() + Duration::from_secs(2);
            while old == 0 && ATTEMPTS.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
                std::thread::yield_now();
            }
            CONTENDED.fetch_or(old == 0 && ATTEMPTS.load(Ordering::SeqCst) >= 2, Ordering::Relaxed);
            SLOT.store(old + size as usize, Ordering::Relaxed);
            INSIDE.fetch_sub(1, Ordering::SeqCst);
            slot
        }

        /// Two workers on one slot: the second waits at the lock while the
        /// first is inside, so neither's write is lost and each returns
        /// what the function did.
        #[test]
        fn two_workers_on_one_slot_go_in_one_at_a_time() {
            ORIGINAL.store(slot_ensure as *const () as usize, Ordering::Release);
            LOCK_AT.store(lock as *const () as usize, Ordering::Relaxed);
            UNLOCK_AT.store(unlock as *const () as usize, Ordering::Relaxed);
            OBJECT_AT.store(0x76B_8E70, Ordering::Relaxed);
            let (first, second) = std::thread::scope(|scope| {
                // SAFETY: the stand-ins above, stored first.
                let first = scope.spawn(|| unsafe { slot_ensure_locked(1, 3, 7) });
                let deadline = Instant::now() + Duration::from_secs(2);
                while !ENTERED.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::yield_now();
                }
                // SAFETY: as above.
                let second = scope.spawn(|| unsafe { slot_ensure_locked(1, 4, 8) });
                (first.join().unwrap(), second.join().unwrap())
            });
            assert_eq!((first, second), (7, 8));
            assert_eq!((ATTEMPTS.load(Ordering::SeqCst), UNLOCKS.load(Ordering::SeqCst)), (2, 2));
            assert!(CONTENDED.load(Ordering::Relaxed), "the second came to the lock while the first was inside");
            assert!(!UNHELD.load(Ordering::Relaxed) && OVERLAPS.load(Ordering::SeqCst) == 0);
            assert_eq!(SLOT.load(Ordering::Relaxed), 7, "both sizes, none lost");
            assert_eq!(OBJECT_SEEN.load(Ordering::Relaxed), 0x76B_8E70);
            assert!(!HELD.load(Ordering::Acquire));
        }
    }
}
