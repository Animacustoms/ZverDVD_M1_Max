//! The title's crowd and traffic, thinned out (`VICTORY_CROWD_DENSITY`,
//! `VICTORY_TRAFFIC_DENSITY`; each off unless asked).
//!
//! The title keeps the density of its people and vehicles in a few small
//! functions, each of which returns a multiplier in `xmm0`: the share of the
//! wanted crowd that is active, the crowd's density around the player and at
//! set places; the density of the vehicles on the road and of the parked
//! ones. A detour runs the function as it was ([`crate::detour::detour`])
//! and multiplies its answer. Fewer people and vehicles are fewer
//! animations, skinned meshes and draws, for the processor first of all.
//! How many frames that is worth has not been measured here.
//!
//! Each switch is a part of 1 (`0.5`) or a percentage (`50%`), from 0 to 1;
//! unset, empty and 1 leave the title's own and touch no code. A group, the
//! crowd's three functions or the traffic's two, is changed only in the build
//! the offsets are for (by its BLAKE3), and only if every function of it
//! starts with the expected bytes, all compared before any is written.
//!
//! What it does to the title beyond the picture is not known: missions that
//! count on people or vehicles around the player ask for the same densities.
//!
//! From the WinMac port (GPL-3.0-or-later: `apps/winmac/src/hooks.rs`
//! `population`, `crates/winmac-hle/src/population.rs`, the offsets in
//! `crates/winmac-game/src/hooks.rs` `Population`), where both are 0.5 unless
//! set and go up to 1.5. Ours: no more than the title's own, so that its
//! pools are never asked for more than they were made for. The five entries
//! were compared with our title's image, and read there: the functions' first
//! instructions are whole in the bytes below and no branch of theirs lands
//! in them.
//!
//! One start-up line for each switch says what was done. Only offsets and
//! short byte patterns of the build are stored here (docs/asset-policy.md).

#[cfg(windows)]
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// The switches.
pub const CROWD: &str = "VICTORY_CROWD_DENSITY";
pub const TRAFFIC: &str = "VICTORY_TRAFFIC_DENSITY";

/// How the BLAKE3 (hex) of the executable the offsets are for starts.
const BUILD: &str = "b99f876b74d4a77f";

/// One of the title's density functions: its RVA, its first whole
/// instructions (the detour's displaced bytes), and where in them a 32-bit
/// displacement from `rip` is.
#[derive(Debug, Clone, Copy)]
struct Getter {
    what: &'static str,
    rva: u32,
    entry: &'static [u8],
    rip_relative: &'static [usize],
}

/// The crowd's: the first has a frame (`sub rsp, 0x48; vmovaps [rsp+0x30],
/// xmm7`); the others, and the traffic's, are leaves that start with
/// `vmovss xmm0, [rip+…]` and multiply it by the title's other factors.
const CROWDS: [Getter; 3] = [
    Getter {
        what: "the crowd's active share",
        rva: 0x0004_0580,
        entry: &[0x48, 0x83, 0xEC, 0x48, 0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x30],
        rip_relative: &[],
    },
    Getter { what: "the crowd", rva: 0x04ED_4F00, entry: &[0xC5, 0xFA, 0x10, 0x05, 0x78, 0x09, 0xF0, 0x01], rip_relative: &[4] },
    Getter {
        what: "the crowd at set places",
        rva: 0x000E_9F40,
        entry: &[0xC5, 0xFA, 0x10, 0x05, 0x3C, 0xB9, 0xCE, 0x06],
        rip_relative: &[4],
    },
];
const VEHICLES: [Getter; 2] = [
    Getter {
        what: "the traffic on the road",
        rva: 0x0513_F300,
        entry: &[0xC5, 0xFA, 0x10, 0x05, 0x0C, 0x8A, 0x36, 0x05],
        rip_relative: &[4],
    },
    Getter {
        what: "the parked vehicles",
        rva: 0x04F5_66A0,
        entry: &[0xC5, 0xFA, 0x10, 0x05, 0x78, 0x16, 0x55, 0x05],
        rip_relative: &[4],
    },
];

/// The density a switch's `value` asks for: `None` for the title's own
/// (unset, empty, 1), `Err` for what is no density.
fn wanted(value: Option<&str>) -> Option<Result<f32, String>> {
    let text = value.map(str::trim).filter(|v| !v.is_empty())?;
    let number = match text.strip_suffix('%') {
        Some(part) => part.trim().parse::<f32>().map(|p| p / 100.0),
        None => text.parse::<f32>(),
    };
    match number {
        Ok(1.0) => None,
        Ok(d) if (0.0..1.0).contains(&d) => Some(Ok(d)),
        _ => Some(Err(format!("{text} is not a density from 0 to 1 (0.5 or 50%)"))),
    }
}

/// Whether `build` (the original executable's BLAKE3, hex) is the one the
/// offsets are for.
fn known(build: &str) -> Result<(), String> {
    let same = build.get(..BUILD.len()).is_some_and(|start| start.eq_ignore_ascii_case(BUILD));
    if same { Ok(()) } else { Err("not the build it was written for (another executable)".into()) }
}

/// The first of `group` that does not start with its expected bytes in an
/// image of `size` bytes read by `at(rva, len)`, as the reason to write
/// nothing.
fn first_differing<'a>(group: &[Getter], size: u32, at: impl Fn(u32, usize) -> &'a [u8]) -> Result<(), String> {
    for g in group {
        if u64::from(g.rva) + g.entry.len() as u64 > u64::from(size) {
            return Err("not the build it was written for (the image is too small)".into());
        }
        if at(g.rva, g.entry.len()) != g.entry {
            return Err(format!("the bytes at +{:#x} ({}) are not the expected ones; nothing written", g.rva, g.what));
        }
    }
    Ok(())
}

/// A switch's start-up line.
fn line(switch: &str, done: &Result<f32, String>) -> String {
    match done {
        Ok(density) => format!("the fix is applied: {density} of the title's own ({switch})"),
        Err(why) => format!("NOT applied, the title's own ({switch}): {why}"),
    }
}

/// What a group's answers are multiplied by (the bits of a `f32`): 1 until
/// the whole group is in place.
#[cfg(windows)]
static CROWD_SCALE: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
#[cfg(windows)]
static TRAFFIC_SCALE: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

/// The functions as they were, in the order of [`CROWDS`] and [`VEHICLES`].
#[cfg(windows)]
static CROWD_WAS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];
#[cfg(windows)]
static TRAFFIC_WAS: [AtomicUsize; 2] = [const { AtomicUsize::new(0) }; 2];

/// In place of a getter: the function as it was, and its answer in `xmm0`
/// times the group's scale. Nothing else is touched, the flags neither: the
/// title's compiler sees that its small functions leave registers alone and
/// may count on it. No unwind data: a stack walk through it goes astray,
/// which only one from inside a getter would.
#[cfg(windows)]
macro_rules! scaled {
    ($name:ident, $was:ident, $index:literal, $scale:ident) => {
        #[unsafe(naked)]
        extern "system" fn $name() {
            core::arch::naked_asm!(
                "pushfq",
                "sub rsp, 0x20",
                "call qword ptr [rip + {was} + 8 * {index}]",
                "vmulss xmm0, xmm0, dword ptr [rip + {scale}]",
                "add rsp, 0x20",
                "popfq",
                "ret",
                was = sym $was,
                index = const $index,
                scale = sym $scale,
            )
        }
    };
}
#[cfg(windows)]
scaled!(crowd_active, CROWD_WAS, 0, CROWD_SCALE);
#[cfg(windows)]
scaled!(crowd, CROWD_WAS, 1, CROWD_SCALE);
#[cfg(windows)]
scaled!(crowd_places, CROWD_WAS, 2, CROWD_SCALE);
#[cfg(windows)]
scaled!(traffic, TRAFFIC_WAS, 0, TRAFFIC_SCALE);
#[cfg(windows)]
scaled!(traffic_parked, TRAFFIC_WAS, 1, TRAFFIC_SCALE);

/// Detours `group` in the image of `size` bytes at `base` to `hooks`, all of
/// it or, where a byte differs, nothing; then its scale is `density`. Where a
/// detour cannot be placed after the first, the scale stays 1 and the ones
/// placed change nothing.
///
/// # Safety
/// The image is mapped at `base` and nothing of it runs yet; `group` is its
/// functions, as [`Getter`] says, `hooks` theirs, `was` what those call.
#[cfg(windows)]
unsafe fn place(base: usize, size: u32, group: &[Getter], hooks: &[usize], was: &[AtomicUsize], scale: &AtomicU32, density: f32) -> Result<(), String> {
    // SAFETY: inside the mapped image (`first_differing` checks the size first).
    first_differing(group, size, |rva, len| unsafe { std::slice::from_raw_parts((base + rva as usize) as *const u8, len) })?;
    for ((g, &hook), was) in group.iter().zip(hooks).zip(was) {
        // SAFETY: the bytes were compared; whole instructions no branch
        // targets (looked at in the build); the hook keeps every register.
        unsafe { crate::detour::detour(base + g.rva as usize, g.entry, g.rip_relative, hook, was) }
            .map_err(|e| format!("{} at +{:#x} not wrapped: {e}", g.what, g.rva))?;
    }
    scale.store(density.to_bits(), Ordering::Release);
    Ok(())
}

/// Puts what the two switches' values ask for in the image of `size` bytes
/// mapped at `base`; `build` is the BLAKE3 (hex) of the original executable.
/// Before any title thread runs. Returns what to print at start-up, a line
/// for each switch that asks for something.
#[cfg(windows)]
pub fn at_start(crowd_value: Option<&str>, traffic_value: Option<&str>, build: &str, base: u64, size: u32) -> Vec<String> {
    let crowds = [crowd_active as *const () as usize, crowd as *const () as usize, crowd_places as *const () as usize];
    let vehicles = [traffic as *const () as usize, traffic_parked as *const () as usize];
    let base = base as usize;
    let done = |value, group: &[Getter], hooks: &[usize], was: &[AtomicUsize], scale| {
        Some(wanted(value)?.and_then(|density| {
            known(build)?;
            // SAFETY: the build the offsets are for, by its hash, mapped by the caller; no title code runs yet.
            unsafe { place(base, size, group, hooks, was, scale, density) }?;
            Ok(density)
        }))
    };
    let crowd = done(crowd_value, &CROWDS, &crowds, &CROWD_WAS, &CROWD_SCALE).map(|d| format!("crowd          {}", line(CROWD, &d)));
    let traffic = done(traffic_value, &VEHICLES, &vehicles, &TRAFFIC_WAS, &TRAFFIC_SCALE).map(|d| format!("traffic        {}", line(TRAFFIC, &d)));
    crowd.into_iter().chain(traffic).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_density_is_a_part_or_a_percentage_and_never_more_than_the_titles() {
        for own in [None, Some(""), Some("  "), Some("1"), Some("1.0"), Some("100%")] {
            assert_eq!(wanted(own), None, "{own:?}");
        }
        for (text, density) in [("0.5", 0.5), (" 50% ", 0.5), ("0", 0.0), ("75 %", 0.75)] {
            assert_eq!(wanted(Some(text)), Some(Ok(density)), "{text}");
        }
        for text in ["1.5", "150%", "-0.5", "half", "nan", "inf", "%"] {
            assert!(matches!(wanted(Some(text)), Some(Err(_))), "{text}");
        }
    }

    /// The entries can be displaced, and one byte off anywhere in a group
    /// refuses all of it.
    #[test]
    fn a_group_is_the_expected_code_or_is_left_alone() {
        for g in CROWDS.iter().chain(&VEHICLES) {
            assert!((5..=19).contains(&g.entry.len()), "{}", g.what);
            assert!(g.rip_relative.iter().all(|&at| at + 4 == g.entry.len()), "{}", g.what);
            // `vmovss xmm0, [rip+disp32]` where there is a displacement.
            assert_eq!(g.entry[..4] == [0xC5, 0xFA, 0x10, 0x05], g.rip_relative == [4], "{}", g.what);
        }
        let image = |off: Option<u32>| {
            move |rva: u32, len: usize| {
                let g = VEHICLES.iter().find(|g| g.rva == rva).expect("a place of the group");
                assert_eq!(len, g.entry.len());
                if off == Some(rva) { &[0u8; 8][..] } else { g.entry }
            }
        };
        assert_eq!(first_differing(&VEHICLES, u32::MAX, image(None)), Ok(()));
        for g in &VEHICLES {
            let why = first_differing(&VEHICLES, u32::MAX, image(Some(g.rva))).unwrap_err();
            assert!(why.contains(g.what) && why.contains("nothing written"), "{why}");
        }
        assert!(first_differing(&VEHICLES, 0x1000, image(None)).unwrap_err().contains("too small"));
        assert_eq!(known("b99f876b74d4a77f03af"), Ok(()));
        assert!(known("a99f876b74d4a77f03af").is_err() && known("").is_err());
    }

    #[test]
    fn the_line_says_whether_it_is_applied() {
        assert_eq!(line(CROWD, &Ok(0.5)), "the fix is applied: 0.5 of the title's own (VICTORY_CROWD_DENSITY)");
        assert_eq!(line(TRAFFIC, &Err("x".into())), "NOT applied, the title's own (VICTORY_TRAFFIC_DENSITY): x");
    }

    /// Functions of the title's two shapes, in memory of our own: each
    /// answers its value times the density once its group is in place, and
    /// its own where a byte differs; the flags and the frame are kept.
    #[cfg(windows)]
    #[test]
    fn a_getters_answer_is_scaled() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc};
        // SAFETY: a fresh block of ours, executable and writable.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 0x1000, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE) } as usize;
        assert_ne!(base, 0);
        let put = |at: usize, bytes: &[u8]| {
            // SAFETY: inside the block.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + at) as *mut u8, bytes.len()) };
        };
        // +0: sub rsp, 0x48; vmovaps [rsp+0x30], xmm7; vmovss xmm7, [+0x800]; vmovaps xmm0, xmm7;
        //     vmovaps xmm7, [rsp+0x30]; add rsp, 0x48; ret (its store faults on a stack out of line).
        const FRAMED: &[u8] = &[0x48, 0x83, 0xEC, 0x48, 0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x30];
        put(0, FRAMED);
        put(10, &[0xC5, 0xFA, 0x10, 0x3D]);
        put(14, &(0x800i32 - 18).to_le_bytes());
        put(18, &[0xC5, 0xF8, 0x28, 0xC7, 0xC5, 0xF8, 0x28, 0x7C, 0x24, 0x30, 0x48, 0x83, 0xC4, 0x48, 0xC3]);
        // +0x100: vmovss xmm0, [+0x804]; ret.
        const LEAF: &[u8] = &[0xC5, 0xFA, 0x10, 0x05, 0xFC, 0x06, 0x00, 0x00];
        put(0x100, LEAF);
        put(0x108, &[0xC3]);
        put(0x800, &0.8f32.to_le_bytes());
        put(0x804, &3.0f32.to_le_bytes());
        let group = [
            Getter { what: "framed", rva: 0, entry: FRAMED, rip_relative: &[] },
            Getter { what: "leaf", rva: 0x100, entry: LEAF, rip_relative: &[4] },
        ];
        let ask = |rva: usize| {
            // SAFETY: a function of the block's, no arguments, an `f32` back.
            let f: extern "system" fn() -> f32 = unsafe { std::mem::transmute(base + rva) };
            f()
        };
        assert_eq!((ask(0), ask(0x100)), (0.8, 3.0));
        let hooks = [traffic as *const () as usize, traffic_parked as *const () as usize];
        let try_it = |group: &[Getter], density| {
            // SAFETY: the block's own functions; no other thread runs them.
            unsafe { place(base, 0x1000, group, &hooks, &TRAFFIC_WAS, &TRAFFIC_SCALE, density) }
        };
        let other = [group[0], Getter { entry: &[0xC5, 0xFA, 0x10, 0x05, 0, 0, 0, 0], ..group[1] }];
        assert!(try_it(&other, 0.5).unwrap_err().contains("leaf"));
        assert_eq!((ask(0), ask(0x100)), (0.8, 3.0), "one differs: none is touched");
        assert_eq!(try_it(&group, 0.5), Ok(()));
        assert_eq!((ask(0), ask(0x100)), (0.4, 1.5));
        // The carry goes in and comes out.
        for carry in [0u8, 1] {
            let out: u8;
            // SAFETY: a call of the leaf; what a call may change is said.
            unsafe {
                core::arch::asm!(
                    "neg cl", "call rax", "setc cl",
                    inout("cl") carry => out, inout("rax") base + 0x100 => _,
                    clobber_abi("system"),
                )
            };
            assert_eq!(out, carry);
        }
    }
}
