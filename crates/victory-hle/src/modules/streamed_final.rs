//! mac (`VICTORY_STREAMED_FINAL=log|check`, off unless set; L7-0, log only):
//! the title's streaming pager's placement and releases of physical chunks
//! wrapped, the title's functions still run, and what they say counted
//! (`victory_gpu::streamed`). Nothing behaves differently.
//!
//! Three functions of the title's, wrapped with their originals kept
//! callable (`victory_loader::detour`): the call every place function of a
//! streamed resource ends with (its map's physical chunks are final from
//! here), the release of one chunk and the release of a resource map. The
//! releases go in first and the placement last, and the placement only if
//! both releases did: a placement without them would leave ranges final
//! after they went back. Every byte is the expected one before anything is
//! written, else nothing is and the start-up line says why.
//!
//! The offsets, entries and the pager's window globals from the fork of
//! the same base (larp, GPL-3.0-or-later: `crates/larp-game/src/hooks.rs`
//! `StreamedChunks`, the wraps after `apps/larp/src/hooks.rs`
//! `chunks_placed`, `chunk_released`, `map_released`, `streamed_final`,
//! where the placement is replaced; here it runs). Only offsets and short
//! byte patterns of the build are stored here (docs/asset-policy.md).
//!
//! A line every 5 s while anything is placed: the windows, the ranges live
//! (and the counts, unless the delivery log takes them per frame); at
//! the first line and when the windows change also where the title's views
//! of each window lie by its physical section (which of its allocations the
//! streaming pool is), timed.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use victory_gpu::streamed::{self, Mode, Release, Windows};

/// The switch: `log` counts, `check` counts and checks by checksums; unset
/// or anything else leaves the title as it is and says nothing.
pub const SWITCH: &str = "VICTORY_STREAMED_FINAL";

/// How the BLAKE3 (hex) of the executable the offsets are for starts.
const BUILD: &str = "b99f876b74d4a77f";

/// A function's RVA, its first whole instructions (moved by the detour)
/// and the offsets of RIP-relative displacements in them.
struct Function {
    rva: u32,
    entry: &'static [u8],
    rip_relative: &'static [usize],
    name: &'static str,
}

/// The placement's walk of a map's physical chunks: the load of window A's
/// base, RIP-relative.
const PLACE: Function =
    Function { rva: 0x050F_75C0, entry: &[0x48, 0x8B, 0x05, 0xF9, 0x64, 0xD2, 0x04], rip_relative: &[3], name: "the placement" };
/// The release of one chunk, `(address, size, is_physical)`: the frame's allocation.
const RELEASE: Function =
    Function { rva: 0x04F8_EB60, entry: &[0x48, 0x81, 0xEC, 0x98, 0x00, 0x00, 0x00], rip_relative: &[], name: "the chunk's release" };
/// The release of a resource map, `(manager, map)`: five pushes.
const RELEASE_MAP: Function =
    Function { rva: 0x04F8_EA40, entry: &[0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53], rip_relative: &[], name: "the map's release" };
/// The pager's globals: window A's base, the windows' size, window B's base.
const WINDOW_GLOBALS: [u32; 3] = [0x09E1_DAC0, 0x09E1_DAC8, 0x09E1_DAD0];

/// The placement's displacement, as the entry holds it: window A's global.
#[cfg(test)]
fn place_reads(rva: u32, entry: &[u8]) -> i64 {
    i64::from(rva) + entry.len() as i64 + i64::from(i32::from_le_bytes([entry[3], entry[4], entry[5], entry[6]]))
}

/// `None`: not asked for. `Some(Err(why))`: asked for, and the title stays
/// as it is.
pub fn wanted(switch_value: Option<&str>, build: &str) -> Option<Result<Mode, String>> {
    let mode = streamed::parse_mode(switch_value);
    if mode == Mode::Off {
        return None;
    }
    let known = build.get(..BUILD.len()).is_some_and(|start| start.eq_ignore_ascii_case(BUILD));
    Some(if known { Ok(mode) } else { Err("not the build it was written for (another executable)".into()) })
}

/// The first function whose entry is not the expected bytes in an image of
/// `size` bytes read by `at(rva, len)`, as the reason to write nothing.
fn first_differing<'a>(size: u32, at: impl Fn(u32, usize) -> &'a [u8]) -> Result<(), String> {
    for f in [&RELEASE, &RELEASE_MAP, &PLACE] {
        if u64::from(f.rva) + f.entry.len() as u64 > u64::from(size) {
            return Err("not the build it was written for (the image is too small)".into());
        }
        if at(f.rva, f.entry.len()) != f.entry {
            return Err(format!("the bytes at +{:#x} ({}) are not the expected ones; nothing written", f.rva, f.name));
        }
    }
    if WINDOW_GLOBALS.iter().any(|&g| u64::from(g) + 8 > u64::from(size)) {
        return Err("not the build it was written for (the image is too small)".into());
    }
    Ok(())
}

/// The originals, and where the window globals are; stored before the
/// detours go in.
static PLACE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static RELEASE_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static RELEASE_MAP_ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static GLOBALS: [AtomicUsize; 3] = [const { AtomicUsize::new(0) }; 3];

/// The pager's windows as the title's globals hold them now.
fn windows() -> Windows {
    // SAFETY: the title's globals, eight bytes each, in its mapped image
    // (stored before any detour could run).
    let read = |i: usize| unsafe { (GLOBALS[i].load(Ordering::Relaxed) as *const usize).read_volatile() };
    Windows { cpu: read(0), size: read(1), gpu: read(2) }
}

/// The physical chunks of a resource map as the title lays it out: counts
/// of virtual and physical chunks at +0 and +1, chunks of 24 bytes
/// `{source, destination, size}` from +16, the physical ones after the
/// virtual ones; (destination, size) of each.
///
/// # Safety
/// `map` is a resource map the title passed to one of its functions, alive
/// for the call.
unsafe fn physical_chunks(map: *const u8) -> Vec<(usize, usize)> {
    if map.is_null() {
        return Vec::new();
    }
    // SAFETY: by the contract, the header and the chunks it counts.
    unsafe {
        let (virtuals, physicals) = (usize::from(map.read()), usize::from(map.add(1).read()));
        (virtuals..virtuals + physicals)
            .map(|i| {
                let chunk = map.add(16 + 24 * i).cast::<u64>();
                (chunk.add(1).read_unaligned() as usize, chunk.add(2).read_unaligned() as usize)
            })
            .collect()
    }
}

/// Of a map's chunks, those its release gives back itself (the rest go
/// through the one-chunk release): all when it has a page count (`whole`),
/// else those under 0x801 bytes.
fn released_by_map(whole: bool, chunks: &[(usize, usize)]) -> impl Iterator<Item = (usize, usize)> + '_ {
    chunks.iter().copied().filter(move |&(at, len)| at != 0 && (whole || len < 0x801))
}

/// In place of the placement's walk `(map)`: its chunks are final, then
/// the title's function.
extern "system" fn chunks_placed(map: *const u8) -> u64 {
    // SAFETY: the original as stored before the detour went in; one argument.
    let original: extern "system" fn(*const u8) -> u64 =
        unsafe { std::mem::transmute(PLACE_ORIGINAL.load(Ordering::Acquire)) };
    // SAFETY: the map the title passed, alive for this call.
    let chunks = unsafe { physical_chunks(map) };
    streamed::placed(windows(), &chunks);
    maybe_report();
    original(map)
}

/// In place of the one-chunk release `(address, size, is_physical)`: a
/// physical chunk stops being final, then the title's function gives it back.
extern "system" fn chunk_released(address: u64, size: u64, is_physical: u64) -> u64 {
    // SAFETY: as above, three arguments.
    let original: extern "system" fn(u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(RELEASE_ORIGINAL.load(Ordering::Acquire)) };
    // A byte, in the low byte of its register.
    if is_physical & 0xff != 0 {
        streamed::released(windows(), address as usize, size as usize, Release::Chunk);
    }
    original(address, size, is_physical)
}

/// In place of the map's release `(manager, map)`: the chunks it gives back
/// itself stop being final, then the title's function.
extern "system" fn map_released(manager: usize, map: *const u8) -> u64 {
    // SAFETY: as above, two arguments.
    let original: extern "system" fn(usize, *const u8) -> u64 =
        unsafe { std::mem::transmute(RELEASE_MAP_ORIGINAL.load(Ordering::Acquire)) };
    if !map.is_null() {
        // SAFETY: the map the title passed, alive for this call.
        let (whole, chunks) = unsafe { (map.add(2).cast::<u16>().read_unaligned() != 0, physical_chunks(map)) };
        let w = windows();
        for (at, len) in released_by_map(whole, &chunks) {
            streamed::released(w, at, len, Release::InMap);
        }
    }
    original(manager, map)
}

/// The line every 5 s, from the placements.
fn maybe_report() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed() < Duration::from_secs(5)) {
            return;
        }
        *last = Some(Instant::now());
    }
    // The views only at the first line and when the windows change (a walk
    // of every view of both windows, on the title's thread: Eva's review
    // I2), timed.
    static VIEWS_FOR: Mutex<Option<Windows>> = Mutex::new(None);
    let w = streamed::seen_windows();
    {
        let mut seen = VIEWS_FOR.lock().unwrap_or_else(|e| e.into_inner());
        if *seen == Some(w) {
            tracing::info!("streamed final {}", streamed::line());
            return;
        }
        *seen = Some(w);
    }
    let started = Instant::now();
    let views = |base: usize| -> String {
        if w.size == 0 {
            return "none".into();
        }
        let by = crate::modules::xmem::window_views(base, base + w.size);
        if by.is_empty() {
            return "none".into();
        }
        by.iter()
            .map(|(section, shown, distinct)| {
                format!("section of {:.0} MiB: {shown} pages shown, {distinct} distinct", *section as f64 / 1048576.0)
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (a, b) = (views(w.cpu), if w.gpu == w.cpu { "the same".to_owned() } else { views(w.gpu) });
    let took = started.elapsed().as_secs_f64() * 1e3;
    tracing::info!(
        "streamed final {}; views of window A: {a}; of window B: {b} (looked at in {took:.1} ms, at the first line and when the windows change)",
        streamed::line()
    );
}

/// The start-up line's text, after the `streamed` label.
fn line(done: &Result<Mode, String>) -> String {
    match done {
        Ok(mode) => format!(
            "final chunks counted ({SWITCH}={}): the releases at +{:#x} and +{:#x} and the placement at +{:#x} placed",
            if *mode == Mode::Check { "check" } else { "log" },
            RELEASE.rva,
            RELEASE_MAP.rva,
            PLACE.rva
        ),
        Err(why) => format!("not counted ({SWITCH}): {why}"),
    }
}

/// Wraps the three functions in the image of `size` bytes mapped at `base`
/// if [`wanted`] says so and every entry is the expected bytes. Before any
/// title thread runs. Returns what to print at start-up; `None` when not
/// asked for.
pub fn at_start(switch_value: Option<&str>, build: &str, base: u64, size: u32) -> Option<String> {
    let done = wanted(switch_value, build)?.and_then(|mode| {
        // SAFETY: inside the mapped image (`first_differing` checks the size first).
        first_differing(size, |rva, len| unsafe { std::slice::from_raw_parts((base + u64::from(rva)) as *const u8, len) })?;
        let base = base as usize;
        for (slot, rva) in GLOBALS.iter().zip(WINDOW_GLOBALS) {
            slot.store(base + rva as usize, Ordering::Relaxed);
        }
        // The releases first; the placement only if both went in.
        let detours: [(&Function, usize, &AtomicUsize); 3] = [
            (&RELEASE, chunk_released as *const () as usize, &RELEASE_ORIGINAL),
            (&RELEASE_MAP, map_released as *const () as usize, &RELEASE_MAP_ORIGINAL),
            (&PLACE, chunks_placed as *const () as usize, &PLACE_ORIGINAL),
        ];
        for (k, (f, hook, original)) in detours.into_iter().enumerate() {
            // SAFETY: the bytes are this build's, checked above: whole
            // instructions no branch targets, without relative branches
            // (the placement's one RIP-relative load is moved); no title
            // code runs yet; each wrap has its function's signature.
            unsafe { victory_loader::detour::detour(base + f.rva as usize, f.entry, f.rip_relative, hook, original) }.map_err(
                |e| {
                    if k == 0 {
                        format!("{} at +{:#x} not wrapped: {e}; nothing written", f.name, f.rva)
                    } else {
                        // The ones before stay in place: they call the title's
                        // functions as they were, and count nothing (not activated).
                        format!(
                            "{} at +{:#x} not wrapped: {e}; nothing counted, but the releases before it stay wrapped \
                             (they only call the title's functions as they were)",
                            f.name, f.rva
                        )
                    }
                },
            )?;
        }
        streamed::activate(mode);
        Ok(mode)
    });
    Some(line(&done))
}

#[cfg(test)]
mod tests {
    use super::*;

    const KNOWN: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

    #[test]
    fn only_log_or_check_on_the_build_asks_for_it() {
        for value in [None, Some(""), Some("0"), Some("1"), Some("on")] {
            assert!(wanted(value, KNOWN).is_none(), "{value:?}");
        }
        assert_eq!(wanted(Some("log"), KNOWN), Some(Ok(Mode::Log)));
        assert_eq!(wanted(Some("check"), &KNOWN.to_uppercase()), Some(Ok(Mode::Check)));
        assert!(wanted(Some("log"), "c99f876b74d4a77f").unwrap().unwrap_err().contains("not the build"));
        assert!(KNOWN.starts_with(BUILD));
    }

    /// The placement's RIP-relative load reads window A's global; the
    /// entries are whole instructions of the lengths the detour moves.
    #[test]
    fn the_entries_agree_with_the_globals() {
        assert_eq!(place_reads(PLACE.rva, PLACE.entry), i64::from(WINDOW_GLOBALS[0]));
        assert_eq!(WINDOW_GLOBALS[1] - WINDOW_GLOBALS[0], 8);
        assert_eq!(WINDOW_GLOBALS[2] - WINDOW_GLOBALS[1], 8);
        for f in [&PLACE, &RELEASE, &RELEASE_MAP] {
            assert!(f.entry.len() >= 5, "{}: room for the jump", f.name);
        }
        assert_eq!(&RELEASE.entry[..3], &[0x48, 0x81, 0xEC], "sub rsp, imm32");
    }

    /// Every entry is checked before anything is written: one byte off in
    /// any names that one; an image too small says so.
    #[test]
    fn one_byte_off_writes_nothing() {
        let image = |off: Option<(u32, usize)>| {
            move |rva: u32, len: usize| -> &'static [u8] {
                let f = [&PLACE, &RELEASE, &RELEASE_MAP].into_iter().find(|f| f.rva == rva).unwrap();
                let mut v = f.entry.to_vec();
                assert_eq!(v.len(), len);
                if let Some((_, byte)) = off.filter(|&(at, _)| at == rva) {
                    v[byte] ^= 1;
                }
                Box::leak(v.into_boxed_slice())
            }
        };
        let size = 0x0A00_0000;
        assert_eq!(first_differing(size, image(None)), Ok(()));
        for f in [&PLACE, &RELEASE, &RELEASE_MAP] {
            let why = first_differing(size, image(Some((f.rva, f.entry.len() - 1)))).unwrap_err();
            assert!(why.contains(&format!("+{:#x}", f.rva)) && why.contains(f.name), "{why}");
        }
        assert!(first_differing(0x0500_0000, image(None)).unwrap_err().contains("too small"));
        assert!(line(&Ok(Mode::Log)).contains("=log") && line(&Err("x".into())).ends_with(": x"));
    }

    /// A map's chunks: the physical ones after the virtual ones; its
    /// release gives back the small ones, or all with a page count; a zero
    /// address is passed over.
    #[test]
    fn a_maps_chunks_are_read_and_its_release_takes_the_small_ones() {
        let mut map = vec![0u8; 16 + 24 * 4];
        map[0] = 1;
        map[1] = 3;
        let chunk = |map: &mut Vec<u8>, i: usize, at: u64, len: u64| {
            map[16 + 24 * i + 8..16 + 24 * i + 16].copy_from_slice(&at.to_le_bytes());
            map[16 + 24 * i + 16..16 + 24 * i + 24].copy_from_slice(&len.to_le_bytes());
        };
        chunk(&mut map, 0, 0xdead, 0x10);
        chunk(&mut map, 1, 0x1000, 0x800);
        chunk(&mut map, 2, 0x2000, 0x801);
        chunk(&mut map, 3, 0, 0x10);
        // SAFETY: a map laid out as the title's, alive for the call.
        let chunks = unsafe { physical_chunks(map.as_ptr()) };
        assert_eq!(chunks, [(0x1000, 0x800), (0x2000, 0x801), (0, 0x10)]);
        assert_eq!(released_by_map(false, &chunks).collect::<Vec<_>>(), [(0x1000, 0x800)]);
        assert_eq!(released_by_map(true, &chunks).collect::<Vec<_>>(), [(0x1000, 0x800), (0x2000, 0x801)]);
        // SAFETY: none.
        assert!(unsafe { physical_chunks(std::ptr::null()) }.is_empty());
    }
}
