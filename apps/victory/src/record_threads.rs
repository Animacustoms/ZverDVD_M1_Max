//! mac (`VICTORY_RECORD_THREADS=check`, off unless set; the plan's step 1):
//! whether the fork's table for more recording threads than the title's
//! five (`victory_game::record_threads`, from larp) fits this image as this
//! tree leaves it, said in the start-up lines. Nothing is written to the
//! image, and the title runs as it would without the switch.
//!
//! The fork moves 52 static arrays of the title's and aims the 4,224
//! instructions that address them at the copies, before any other patch of
//! its own. This tree rewrites title code right after the image is loaded
//! (cache-line clears, `insertq`) and again later (masked and wide stores,
//! the console CPU's instructions, hooks), some of it compared with the
//! file as it was. So two questions, in two looks:
//!
//! - **Right after the load** ([`at_load`]), on the image as the file has
//!   it: is every array addressed by as many instructions as the table
//!   says (`victory_loader::relocate::search`, which also refuses a pointer
//!   into an array or an image-relative operand), and does every place the
//!   table names hold the bytes it expects? The code sections are kept as
//!   they are now.
//! - **Before the title starts** ([`Check::at_end`]), after every patch
//!   that is placed at start-up: which bytes of the code changed since, and
//!   do any lie in an instruction that addresses an array, in a place the
//!   table names, or at the entry of a function the fork runs again for an
//!   added thread? And does the search still find the same count?
//!
//! What it cannot see: patches placed after the title has started (at a
//! first exception, say).
//!
//! `6`, `7`, `8` (steps 2 and 3): the installation, [`install`], placed
//! by [`threads_at_load`] where the first look is.

use std::ops::Range;

pub mod install;

use victory_game::record_threads::RecordThreads;
use victory_loader::relocate::{self, MoveError, Moved, Site};

/// The switch.
pub const SWITCH: &str = "VICTORY_RECORD_THREADS";

/// What the switch asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// Unset, empty or `5`: the title as it is.
    Off,
    Check,
    /// `6` to `8`: the installation ([`threads_at_load`]).
    Threads(u8),
    /// Anything else.
    Unknown,
}

pub fn asked(value: Option<&str>) -> Asked {
    match value.map(str::trim) {
        None | Some("" | "5") => Asked::Off,
        Some("check") => Asked::Check,
        Some("6") => Asked::Threads(6),
        Some("7") => Asked::Threads(7),
        Some("8") => Asked::Threads(8),
        Some(_) => Asked::Unknown,
    }
}

/// The arrays as `relocate` takes them. `room` is not used by the search:
/// each keeps its own length.
fn moved(table: &RecordThreads) -> Vec<Moved> {
    table
        .tables
        .iter()
        .map(|t| Moved { rva: t.rva as u32, len: t.len as u32, room: t.len as u32, sites: t.sites, extra: t.extra, fields: t.fields })
        .collect()
}

/// The bytes the block of ours would take for the arrays with every thread
/// that can be added (the fork's `room` and `move_data`'s span: each array
/// keeps its address modulo 64, its last row as long as the highest index
/// byte needs).
fn block_bytes(table: &RecordThreads) -> usize {
    use victory_game::record_threads::By;
    const BUILT: usize = 5;
    let highest = table.added.iter().copied().max().unwrap_or(0) as usize;
    table
        .tables
        .iter()
        .map(|t| {
            let (built, all) = match t.by {
                By::Slot => (BUILT + 1, highest + 2),
                By::Worker => (BUILT, highest + 1),
                By::Thread | By::Rank => (BUILT, 16),
            };
            let room = t.len - built * t.stride + all * t.stride;
            ((t.rva & 63) + room.max(t.len)).next_multiple_of(64)
        })
        .sum()
}

/// Every place of title code the table names with its bytes: (what, offset
/// in the image, the bytes).
fn named(table: &'static RecordThreads) -> Vec<(String, u32, &'static [u8])> {
    let mut out: Vec<(String, u32, &'static [u8])> = Vec::new();
    let mut site = |what: String, s: &victory_game::record_threads::Site| out.push((what, s.rva as u32, s.old));
    site("the threads' count".into(), &table.count);
    site("the index byte's store".into(), &table.index_store);
    site("the waiter's tag".into(), &table.tag_index);
    for (i, s) in table.rank_bounds.iter().enumerate() {
        site(format!("rank bound {i}"), s);
    }
    site("the async compute switch".into(), &table.async_compute);
    site("the context slots' mask".into(), &table.context_slots);
    for (i, s) in table.track_slots.iter().enumerate() {
        site(format!("texture state slot {i}"), s);
    }
    for (i, s) in table.shadow_views.iter().enumerate() {
        site(format!("shadow view {i}"), s);
    }
    site("the async queue's allocation".into(), &table.async_queue.alloc);
    site("the async queue's free".into(), &table.async_queue.free);
    for (i, (s, _)) in table.grown.iter().enumerate() {
        site(format!("grown object size {i}"), s);
    }
    site("the particles' allocation".into(), &table.particles.alloc);
    site("the particles' free".into(), &table.particles.free);
    drop(site);
    // The calls: five bytes each.
    out.push(("the call clearing a texture state record".into(), table.track_made.rva as u32, &table.track_made.bytes));
    out.push(("the async queue's constructor call".into(), table.async_queue.construct.rva as u32, &table.async_queue.construct.bytes));
    for (i, b) in table.built.iter().enumerate() {
        out.push((format!("built-one-by-one call {i}"), b.call.rva as u32, &b.call.bytes));
    }
    out
}

/// The search with the table's counts; where a count differs, with that
/// one as found, up to `MOST` times: the references, and the arrays whose
/// count differed (array, offset, found, wanted). `Err`: what else stopped it.
fn counted(base: usize, mut moved: Vec<Moved>) -> Result<(Vec<Site>, Vec<Range<u32>>, Vec<(usize, u32, u32, u32)>), MoveError> {
    const MOST: usize = 8;
    let mut differed = Vec::new();
    loop {
        // SAFETY: the mapped image; only read.
        match unsafe { relocate::search(base, &moved) } {
            Ok((sites, _, _, code)) => return Ok((sites, code, differed)),
            Err(MoveError::Sites(i, rva, found, wanted)) if differed.len() < MOST => {
                differed.push((i, rva, found, wanted));
                moved[i].sites = found;
            }
            Err(e) => return Err(e),
        }
    }
}

/// The image's bytes at `rva`, if inside it.
fn bytes(base: usize, size: usize, rva: u32, len: usize) -> Option<&'static [u8]> {
    // SAFETY: inside the mapped image, which stays mapped for the process.
    (rva as usize).checked_add(len).filter(|&end| end <= size).map(|_| unsafe { std::slice::from_raw_parts((base + rva as usize) as *const u8, len) })
}

/// The first look's findings, and the code as it was then.
pub struct Check {
    base: usize,
    size: usize,
    table: &'static RecordThreads,
    /// The references found at the load (none if the search was stopped).
    sites: Vec<Site>,
    /// The code sections as they were at the load: their range and bytes.
    code: Vec<(Range<u32>, Vec<u8>)>,
}

/// Right after the image is loaded, before any patch: the first look. The
/// lines to print (after the `record threads` label), and what the second
/// look needs (`check` on the known build only).
pub fn at_load(value: Option<&str>, build: &str, base: usize, size: usize) -> (Vec<String>, Option<Check>) {
    match asked(value) {
        // (A count: `threads_at_load`.)
        Asked::Off | Asked::Threads(_) => return (Vec::new(), None),
        Asked::Unknown => return (vec![format!("{SWITCH}: only `check`, 6, 7 and 8 are known; the title keeps its five")], None),
        Asked::Check => {}
    }
    let Some(table) = victory_game::record_threads::for_build(build) else {
        return (vec![format!("{SWITCH}=check: not the build the table was written for (another executable); nothing looked at")], None);
    };
    let mut lines = Vec::new();
    let arrays = table.tables.len();
    let wanted: u32 = table.tables.iter().map(|t| t.sites).sum();
    let started = std::time::Instant::now();
    let (sites, code) = match counted(base, moved(table)) {
        Ok((sites, code, differed)) => {
            let found = sites.len();
            let named_by_table: usize = table.tables.iter().map(|t| t.extra.len() + t.fields.len()).sum();
            if differed.is_empty() {
                lines.push(format!(
                    "check, at the load: {arrays} arrays, {} instructions address them as the table says ({wanted}), and {named_by_table} more the table names; no pointer and no image-relative operand reaches one ({:.0} ms); moved with room for every thread that can be added they would take a block of {} bytes near the image",
                    found - named_by_table,
                    started.elapsed().as_secs_f64() * 1e3,
                    block_bytes(table)
                ));
            } else {
                let list: Vec<String> =
                    differed.iter().map(|(i, rva, found, wanted)| format!("array {i} (+{rva:#x}) has {found}, not {wanted}")).collect();
                lines.push(format!(
                    "check, at the load: THE TABLE DOES NOT FIT: of {arrays} arrays {} are addressed by another count of instructions than the table says: {} (the first {} are said)",
                    differed.len(),
                    list.join("; "),
                    differed.len()
                ));
            }
            (sites, code)
        }
        Err(e) => {
            lines.push(format!("check, at the load: THE TABLE DOES NOT FIT: the search stopped: {e}"));
            // The code sections all the same, for the second look.
            // SAFETY: the mapped image; only read.
            let code = unsafe { relocate::search(base, &[]) }.map(|found| found.3).unwrap_or_default();
            (Vec::new(), code)
        }
    };
    // The places the table names, by their bytes.
    let places = named(table);
    let off: Vec<String> = places
        .iter()
        .filter(|(_, rva, old)| bytes(base, size, *rva, old.len()) != Some(*old))
        .map(|(what, rva, _)| format!("{what} (+{rva:#x})"))
        .collect();
    // The particles' displacements: each holds its array's offset in the object.
    let uses_off = table
        .particles
        .uses
        .iter()
        .filter(|&&(rva, which)| {
            let want = table.particles.arrays.get(which).map(|a| a.0 as u32);
            bytes(base, size, rva as u32, 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) != want
        })
        .count();
    // The functions run again for an added thread: each the start of a function.
    let replay: Vec<u32> = table.replay.iter().map(|r| r.0 as u32).collect();
    // SAFETY: the mapped image; only read.
    let no_function = unsafe { relocate::function_ends(base, &replay) }.iter().filter(|end| end.is_none()).count();
    lines.push(format!(
        "check, at the load: of {} places the table names by their bytes {} hold other bytes{}; of {} displacements into the particles' arrays {uses_off} hold another offset; of {} functions run again for an added thread {no_function} are no function start",
        places.len(),
        off.len(),
        if off.is_empty() { String::new() } else { format!(": {}", off.join(", ")) },
        table.particles.uses.len(),
        replay.len(),
    ));
    let code: Vec<(Range<u32>, Vec<u8>)> = code
        .into_iter()
        .filter_map(|range| bytes(base, size, range.start, range.len()).map(|b| (range, b.to_vec())))
        .collect();
    (lines, Some(Check { base, size, table, sites, code }))
}

/// `6` to `8`: the installation, right after the image is loaded and before
/// any other patch. `None`: not asked for. `Ok`: the line to print, and
/// whether the threads were added (async compute is off then, by the
/// title's own switch). `Err`: the image is partly patched and the title
/// must not be started.
pub fn threads_at_load(value: Option<&str>, build: &str, base: usize) -> Option<Result<(String, bool), String>> {
    let Asked::Threads(n) = asked(value) else { return None };
    Some(install::recording_threads(usize::from(n), build, base).map(|outcome| match outcome {
        install::Outcome::Installed(said) => (said, true),
        install::Outcome::Kept(why) => (format!("{SWITCH}={n}: {why}"), false),
    }))
}

/// The runs of bytes that differ between `was` and `now` (equal lengths),
/// as offsets from `start`; runs fewer than 16 equal bytes apart are one.
fn changed(start: u32, was: &[u8], now: &[u8]) -> Vec<Range<u32>> {
    const GAP: usize = 16;
    let mut out: Vec<Range<u32>> = Vec::new();
    let mut at = 0;
    // By words first: nearly all of it is the same.
    while at < was.len() {
        let step = 4096.min(was.len() - at);
        if was[at..at + step] != now[at..at + step] {
            for i in at..at + step {
                if was[i] != now[i] {
                    let here = start + i as u32;
                    match out.last_mut() {
                        Some(last) if (here - last.end) as usize <= GAP => last.end = here + 1,
                        _ => out.push(here..here + 1),
                    }
                }
            }
        }
        at += step;
    }
    out
}

/// Whether `[at, at + len)` meets any of `ranges` (sorted, apart).
fn meets(ranges: &[Range<u32>], at: u32, len: u32) -> bool {
    let i = ranges.partition_point(|r| r.end <= at);
    ranges.get(i).is_some_and(|r| r.start < at + len)
}

impl Check {
    /// Before the title starts, after every patch placed at start-up: the
    /// second look. The lines to print.
    pub fn at_end(self) -> Vec<String> {
        let Check { base, size, table, sites, code } = self;
        let mut lines = Vec::new();
        let mut ranges: Vec<Range<u32>> = Vec::new();
        for (range, was) in &code {
            if let Some(now) = bytes(base, size, range.start, was.len()) {
                ranges.extend(changed(range.start, was, now));
            }
        }
        ranges.sort_by_key(|r| r.start);
        let written: u64 = ranges.iter().map(|r| u64::from(r.end - r.start)).sum();
        // The instructions that address an array, the places named, the entries of the functions run again.
        let hit_sites: Vec<&Site> = sites.iter().filter(|s| meets(&ranges, s.at, u32::from(s.len))).collect();
        let hit_places: Vec<String> = named(table)
            .into_iter()
            .filter(|(_, rva, old)| meets(&ranges, *rva, old.len() as u32))
            .map(|(what, rva, _)| format!("{what} (+{rva:#x})"))
            .collect();
        // (An entry: the bytes a detour would take, and a little more.)
        let hit_entries: Vec<String> =
            table.replay.iter().filter(|r| meets(&ranges, r.0 as u32, 16)).map(|r| format!("+{:#x}", r.0)).collect();
        let first = |list: &[String]| if list.is_empty() { String::new() } else { format!(": {}", list.iter().take(12).cloned().collect::<Vec<_>>().join(", ")) };
        let site_list: Vec<String> =
            hit_sites.iter().map(|s| format!("+{:#x} (array {}, +{:#x})", s.at, s.range, table.tables[s.range].rva)).collect();
        lines.push(format!(
            "check, before the title starts: this tree's patches changed {written} bytes of code in {} places since the load; of {} instructions that address an array {} lie in them{}; of the places the table names {}{}; of {} functions run again for an added thread {} have a changed entry{}",
            ranges.len(),
            sites.len(),
            hit_sites.len(),
            first(&site_list),
            hit_places.len(),
            first(&hit_places),
            table.replay.len(),
            hit_entries.len(),
            first(&hit_entries),
        ));
        // And the search again, on the code as it is now.
        let wanted: u32 = table.tables.iter().map(|t| t.sites).sum();
        lines.push(match counted(base, moved(table)) {
            Ok((_, _, differed)) if differed.is_empty() => {
                format!("check, before the title starts: the search still finds the table's counts ({wanted} instructions): a move placed here, after these patches, would be whole")
            }
            Ok((_, _, differed)) => {
                let list: Vec<String> =
                    differed.iter().map(|(i, rva, found, wanted)| format!("array {i} (+{rva:#x}) has {found}, not {wanted}")).collect();
                format!(
                    "check, before the title starts: AFTER THESE PATCHES THE COUNTS DIFFER: {} (a move must be placed before them, right after the load)",
                    list.join("; ")
                )
            }
            Err(e) => format!("check, before the title starts: AFTER THESE PATCHES THE SEARCH STOPS: {e} (a move must be placed before them, right after the load)"),
        });
        let clean = hit_sites.is_empty() && hit_places.is_empty() && hit_entries.is_empty();
        lines.push(if clean {
            "check: no patch placed at start-up touches what the move would change (patches placed after the title starts are not seen)".to_owned()
        } else {
            "check: PATCHES OF THIS TREE AND THE MOVE MEET (above): to be settled before step 2 (patches placed after the title starts are not seen)".to_owned()
        });
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_read() {
        assert_eq!(asked(None), Asked::Off);
        assert_eq!(asked(Some("")), Asked::Off);
        assert_eq!(asked(Some("5")), Asked::Off);
        assert_eq!(asked(Some(" check ")), Asked::Check);
        assert_eq!(asked(Some("6")), Asked::Threads(6));
        assert_eq!(asked(Some("8")), Asked::Threads(8));
        assert_eq!(asked(Some("9")), Asked::Unknown);
        assert_eq!(asked(Some("on")), Asked::Unknown);
    }

    /// Off, a count, or another build: nothing is looked at.
    #[test]
    fn nothing_is_looked_at_unless_check_on_the_build() {
        let build = victory_game::record_threads::BUILD;
        assert!(matches!(at_load(None, build, 0, 0), (lines, None) if lines.is_empty()));
        assert!(matches!(at_load(Some("7"), build, 0, 0), (lines, None) if lines.is_empty()));
        assert!(threads_at_load(None, build, 0).is_none() && threads_at_load(Some("check"), build, 0).is_none());
        // Another build: said, and nothing is written.
        assert!(matches!(threads_at_load(Some("7"), "0000", 0), Some(Ok((said, false))) if said.contains("another executable")));
        assert!(matches!(at_load(Some("check"), "0000", 0, 0), (lines, None) if lines[0].contains("another executable")));
    }

    /// The table as the fork has it: 52 arrays addressed by 4,224
    /// instructions, and every place named with bytes to compare.
    #[test]
    fn the_table_is_the_forks() {
        let table = victory_game::record_threads::for_build(victory_game::record_threads::BUILD).expect("the build");
        assert_eq!(table.tables.len(), 52);
        assert_eq!(table.tables.iter().map(|t| t.sites).sum::<u32>(), 4224);
        assert_eq!(table.replay.len(), 100);
        assert!(table.built.len() >= 18);
        let places = named(table);
        assert_eq!(places.len(), 3 + 3 + 2 + 6 + 2 + 2 + 8 + 2 + 2 + table.built.len());
        assert!(places.iter().all(|(_, rva, old)| *rva != 0 && !old.is_empty()));
        // The block: more than the arrays' own bytes, and within what a block near the image holds.
        let own: usize = table.tables.iter().map(|t| t.len).sum();
        assert!(block_bytes(table) > own && block_bytes(table) < 16 << 20, "{}", block_bytes(table));
        // The arrays do not overlap.
        let mut spans: Vec<(usize, usize)> = table.tables.iter().map(|t| (t.rva, t.rva + t.len)).collect();
        spans.sort_unstable();
        assert!(spans.windows(2).all(|w| w[0].1 <= w[1].0));
    }

    #[test]
    fn changed_bytes_are_found_as_runs() {
        let was = vec![0u8; 10_000];
        let mut now = was.clone();
        for i in [5, 6, 20, 4095, 4096, 9_000] {
            now[i] = 1;
        }
        let runs = changed(0x1000, &was, &now);
        assert_eq!(runs, [0x1005..0x1015, 0x1fff..0x2001, 0x3328..0x3329]);
        assert!(meets(&runs, 0x1010, 4) && meets(&runs, 0x1000, 6) && !meets(&runs, 0x1000, 5));
        assert!(!meets(&runs, 0x1015, 8) && meets(&runs, 0x2000, 1) && !meets(&runs, 0x4000, 16));
        assert!(changed(0, &was, &was).is_empty());
    }

    /// On the real image (`VICTORY_TEST_TITLE_IMAGE`: the executable's path;
    /// skipped without it): mapped as its sections say, the table fits.
    #[test]
    fn the_table_fits_the_real_image() {
        let Some(path) = std::env::var_os("VICTORY_TEST_TITLE_IMAGE") else {
            println!("SKIPPED the_table_fits_the_real_image: VICTORY_TEST_TITLE_IMAGE is not set");
            return;
        };
        let file = std::fs::read(&path).expect("the executable");
        let hash = blake3::hash(&file).to_hex().to_string();
        let image = mapped(&file).expect("a PE32+ image");
        let (lines, check) = at_load(Some("check"), &hash, image.as_ptr() as usize, image.len());
        for line in &lines {
            println!("{line}");
        }
        assert!(check.is_some(), "the known build");
        assert!(lines.iter().all(|l| !l.contains("DOES NOT FIT")), "{lines:?}");
        assert!(lines[1].contains("names by their bytes 0 hold other bytes"), "{}", lines[1]);
        let after = check.expect("checked").at_end();
        assert!(after[2].starts_with("check: no patch"), "{after:?}");
    }

    /// A PE32+ file laid out as mapped: its headers, and each section's raw
    /// bytes at its address.
    fn mapped(file: &[u8]) -> Option<Vec<u8>> {
        let u16_at = |at: usize| file.get(at..at + 2).map(|b| u16::from_le_bytes([b[0], b[1]]) as usize);
        let u32_at = |at: usize| file.get(at..at + 4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize);
        let pe = u32_at(0x3C)?;
        let (sections, optional_len) = (u16_at(pe + 6)?, u16_at(pe + 20)?);
        let optional = pe + 24;
        let (size, headers) = (u32_at(optional + 56)?, u32_at(optional + 60)?);
        let mut image = vec![0u8; size];
        image.get_mut(..headers)?.copy_from_slice(file.get(..headers)?);
        for k in 0..sections {
            let s = optional + optional_len + 40 * k;
            let (virtual_size, rva, raw_len, raw) = (u32_at(s + 8)?, u32_at(s + 12)?, u32_at(s + 16)?, u32_at(s + 20)?);
            let len = if virtual_size == 0 { raw_len } else { raw_len.min(virtual_size) };
            image.get_mut(rva..rva + len)?.copy_from_slice(file.get(raw..raw + len)?);
        }
        Some(image)
    }
}
