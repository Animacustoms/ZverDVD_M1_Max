//! macOS port (`VICTORY_PAGER_ARENA`, off by default): the title's streaming
//! pager's entry points, to be replaced whole by an allocator of ours.
//!
//! from WinMac ab1d7f8 (`apps/winmac/src/pager.rs`, GPL-3.0-or-later; there
//! `WINMAC_PAGER_ARENA`). This is the first step of that port, and it
//! changes nothing in the title: with the switch set to any value the five
//! entries of the table (`victory_game::pager`) are compared with the image
//! as it is mapped, before any title code runs, and what the pager's
//! globals hold is read; one line says what matched. The replacements, the
//! allocator and its steps come with the next commits; until then the
//! title's own pager runs whatever the switch says.
//!
//! Why first: the replacements are all placed or none, and only over the
//! code the table names. Whether this build of the title is that code is
//! the one thing the rest stands on, and a run says it at no risk.

use victory_game::pager::{Entry, Pager};

/// The switch.
pub const SWITCH: &str = "VICTORY_PAGER_ARENA";

/// Whether the switch is set to anything but nothing or 0.
pub fn asked() -> bool {
    std::env::var(SWITCH).is_ok_and(|v| !v.trim().is_empty() && v.trim() != "0")
}

/// The entries of `table`, in the order they are said.
fn entries(table: &Pager) -> [&Entry; 5] {
    [&table.init, &table.alloc_map, &table.free_map, &table.span_encode, &table.readback_dest]
}

/// What the comparison of one entry found: its name, its offset, and
/// whether the image has the table's bytes there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compared {
    pub name: &'static str,
    pub rva: usize,
    pub same: bool,
}

/// Each entry of `table` against `image`, the title's image as mapped (its
/// first byte is the image's base); an entry past the image's end is not
/// the same.
pub fn compare(image: &[u8], table: &Pager) -> Vec<Compared> {
    entries(table)
        .into_iter()
        .map(|entry| Compared {
            name: entry.name,
            rva: entry.rva,
            same: image.get(entry.rva..entry.rva + entry.entry.len()).is_some_and(|bytes| bytes == entry.entry),
        })
        .collect()
}

/// The line of a comparison: all the same, or which entries are not.
pub fn said(compared: &[Compared], globals: &str) -> String {
    let differ: Vec<String> = compared.iter().filter(|c| !c.same).map(|c| format!("{} at title+{:#x}", c.name, c.rva)).collect();
    if differ.is_empty() {
        format!(
            "pager arena    {SWITCH}: the {} entries of the title's pager are the code the table names ({}); {globals}; nothing is replaced \
             yet (the comparison alone)",
            compared.len(),
            compared.iter().map(|c| format!("{} +{:#x}", c.name, c.rva)).collect::<Vec<_>>().join(", ")
        )
    } else {
        format!(
            "pager arena    {SWITCH}: NOT the code the table names: {}; {} of {} entries match; {globals}; nothing is replaced",
            differ.join(", "),
            compared.len() - differ.len(),
            compared.len()
        )
    }
}

/// The title's image mapped at `base`, `size` bytes of it, compared with
/// `table`, and the pager's globals as they stand before the title runs.
///
/// # Safety
/// `base` is the title's image, mapped and readable for `size` bytes, and
/// the table's globals lie in it.
#[cfg(windows)]
pub unsafe fn at_start(base: usize, size: usize, table: &Pager) -> String {
    // SAFETY: the caller's: the mapped image.
    let image = unsafe { std::slice::from_raw_parts(base as *const u8, size) };
    let compared = compare(image, table);
    let word = |rva: usize| {
        image.get(rva..rva + 8).map(|bytes| u64::from_le_bytes(bytes.try_into().expect("eight bytes"))).map_or("outside the image".to_owned(), |v| format!("{v:#x}"))
    };
    let globals = format!(
        "before the title runs: window A {}, window B {}, their size {}, the pool's used count {}, its budget {}",
        word(table.window_a),
        word(table.window_b),
        word(table.window_size),
        word(table.used),
        word(table.budget)
    );
    said(&compared, &globals)
}

/// Each entry's first 24 bytes in `image` against this build's
/// (`victory_game::pager::SIGNATURES`): the names of those that differ.
pub fn signatures_differ(image: &[u8], table: &Pager) -> Vec<&'static str> {
    entries(table)
        .into_iter()
        .zip(victory_game::pager::SIGNATURES)
        .filter(|(entry, signature)| image.get(entry.rva..entry.rva + signature.len()).is_none_or(|bytes| bytes != signature))
        .map(|(entry, _)| entry.name)
        .collect()
}

/// `VICTORY_PAGER_ARENA=check` (the port's step 6): the title's own pager
/// runs, and the allocator that is to stand in its place is asked the same
/// requests beside it and compared (`victory_gpu::pager::shadow`). The
/// allocation and the release of a resource map are wrapped: each wrap
/// calls the title's function as it was, with the title's arguments, and
/// gives its result back; the allocator works on copies of the maps, in an
/// arena that is no memory. Nothing of the title's is written but the two
/// entries' jumps.
#[cfg(windows)]
pub mod check {
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    use victory_game::pager::Pager;
    use victory_gpu::pager::shadow;

    /// Whether the switch asks for the check.
    pub fn asked() -> bool {
        std::env::var(super::SWITCH).is_ok_and(|v| v.trim() == "check")
    }

    /// The image's base and the table, and the title's two functions as they were.
    static BASE: AtomicUsize = AtomicUsize::new(0);
    static TABLE: std::sync::OnceLock<&'static Pager> = std::sync::OnceLock::new();
    static ALLOC: AtomicUsize = AtomicUsize::new(0);
    static FREE: AtomicUsize = AtomicUsize::new(0);
    static INNER: AtomicUsize = AtomicUsize::new(0);
    /// The inner release's calls from outside the two wrapped entries, so far (the first few are said with their callers).
    static OUTSIDE: AtomicUsize = AtomicUsize::new(0);

    /// The title's inner release of one block, `xmem_pager_free_block(address
    /// in window A, bytes)` (the name is ours; a review of 22 December read it
    /// in the image): the map's allocation and release call it, and so do
    /// other functions of the title's, round the two wrapped entries (through
    /// +0x41dbe0, which turns a window B address into window A's and jumps
    /// here, and +0x41db90). Its entry: push rsi, push rdi, push rbx,
    /// sub rsp, 0x20.
    const INNER_RELEASE: (usize, [u8; 7]) = (0x4F8_F330, [0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20]);

    thread_local! {
        /// How deep this thread is in the wrapped allocation or release of a map.
        static IN_MAP: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    /// This thread is in a map's allocation or release till the answer is dropped.
    fn in_map() -> impl Drop {
        struct In;
        impl Drop for In {
            fn drop(&mut self) {
                IN_MAP.with(|n| n.set(n.get() - 1));
            }
        }
        IN_MAP.with(|n| n.set(n.get() + 1));
        In
    }

    /// In place of the inner release: called from outside a map's allocation
    /// or release, the shadow is told (and the first few are said with who
    /// called); then the title's.
    extern "system" fn inner_release(at: u64, bytes: u64) {
        if IN_MAP.with(std::cell::Cell::get) == 0 {
            let base = BASE.load(Relaxed);
            let back = if OUTSIDE.fetch_add(1, Relaxed) < 8 { shadow::callers() } else { [0; 3] };
            shadow::inner_release(at, bytes, back.map(|at| at.saturating_sub(base)));
        }
        // SAFETY: the title's function as it was, with its own arguments.
        let original: extern "system" fn(u64, u64) = unsafe { std::mem::transmute(INNER.load(Relaxed)) };
        original(at, bytes);
    }

    fn global(rva: usize) -> u64 {
        // SAFETY: a global of the title's pager, eight bytes in its mapped image (the table's offsets, compared with this build).
        unsafe { ((BASE.load(Relaxed) + rva) as *const u64).read_volatile() }
    }

    /// In place of the map's allocation: the title's, then the shadow's look.
    extern "system" fn alloc_map(cmds: usize, map: *mut u8) -> u8 {
        let table = TABLE.get().expect("set before the wraps are placed");
        let before = global(table.used);
        // SAFETY: the title's function as it was (its moved entry), with its own arguments.
        let original: extern "system" fn(usize, *mut u8) -> u8 = unsafe { std::mem::transmute(ALLOC.load(Relaxed)) };
        let ok = {
            let _in = in_map();
            original(cmds, map)
        };
        let titles = shadow::Titles {
            used: (before, global(table.used)),
            budget: global(table.budget),
            windows: (global(table.window_a), global(table.window_b)),
            window_size: global(table.window_size),
            thread: shadow::this_thread(),
            frame: victory_gpu::frame::number(),
        };
        // SAFETY: the title's map, alive for this call; filled by the title's pager where it said yes.
        unsafe { shadow::allocated(map, ok != 0, titles) };
        if let Some(line) = shadow::line() {
            tracing::info!("{line}");
        }
        ok
    }

    /// In place of the map's release: the shadow's look at the map as it is, then the title's.
    extern "system" fn free_map(cmds: usize, map: *mut u8) {
        // SAFETY: the title's map, alive and as it was handed out.
        unsafe { shadow::releasing(map) };
        // SAFETY: the title's function as it was, with its own arguments.
        let original: extern "system" fn(usize, *mut u8) = unsafe { std::mem::transmute(FREE.load(Relaxed)) };
        let _in = in_map();
        original(cmds, map);
    }

    /// Wraps the two entries in the image at `base`. Both or neither is
    /// asked for: the release first, and the allocation only if it went in
    /// (a release wrapped alone only calls the title's function).
    ///
    /// # Safety
    /// `base` is the title's image, mapped, its entries the table's and this
    /// build's (compared by the caller), and no title code runs yet.
    pub unsafe fn install(base: usize, table: &'static Pager) -> Result<(), String> {
        BASE.store(base, Relaxed);
        let _ = TABLE.set(table);
        let wraps: [(&victory_game::pager::Entry, usize, &AtomicUsize); 2] =
            [(&table.free_map, free_map as *const () as usize, &FREE), (&table.alloc_map, alloc_map as *const () as usize, &ALLOC)];
        for (entry, hook, original) in wraps {
            // SAFETY: the caller's; the entries are whole instructions (pushes) with no relative operand or branch.
            unsafe { victory_loader::detour::detour(base + entry.rva, entry.entry, &[], hook, original) }
                .map_err(|e| format!("{} at title+{:#x} not wrapped: {e}", entry.name, entry.rva))?;
        }
        // The inner release, last: without it the check is as it was (the detour compares the entry's bytes itself).
        let (rva, entry) = INNER_RELEASE;
        // SAFETY: the caller's; whole instructions (three pushes and a subtraction from rsp), no relative operand or branch.
        if let Err(e) = unsafe { victory_loader::detour::detour(base + rva, &entry, &[], inner_release as *const () as usize, &INNER) } {
            println!("pager check    the title's inner release of a block at title+{rva:#x} is not wrapped ({e}): releases round the map's are not seen");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This build's signatures begin with the table's entries, and an
    /// image with them is this build's; one byte past an entry's short
    /// pattern names that entry.
    #[test]
    fn the_signatures_run_on_from_the_tables_entries() {
        let table = victory_game::pager::pager();
        let all = entries(table);
        for (entry, signature) in all.iter().zip(victory_game::pager::SIGNATURES) {
            assert!(signature.starts_with(entry.entry), "{}", entry.name);
        }
        let end = all.iter().map(|e| e.rva + 24).max().expect("entries");
        let mut image = vec![0u8; end];
        for (entry, signature) in all.iter().zip(victory_game::pager::SIGNATURES) {
            image[entry.rva..entry.rva + 24].copy_from_slice(&signature);
        }
        assert!(signatures_differ(&image, table).is_empty());
        assert!(compare(&image, table).iter().all(|c| c.same));
        image[table.alloc_map.rva + 20] ^= 1;
        assert_eq!(signatures_differ(&image, table), ["xmem_pager_alloc_resource_map"]);
        assert!(compare(&image, table).iter().all(|c| c.same), "the short patterns alone do not see it");
    }

    /// Every entry is compared by its own bytes at its own offset: an
    /// image with them all is the table's; one byte off in one entry, or an
    /// image that ends before an entry, names that entry and no other.
    #[test]
    fn the_entries_are_compared_each_by_its_bytes() {
        let table = victory_game::pager::pager();
        let all = entries(table);
        let end = all.iter().map(|e| e.rva + e.entry.len()).max().expect("entries");
        let mut image = vec![0u8; end];
        for entry in all {
            image[entry.rva..entry.rva + entry.entry.len()].copy_from_slice(entry.entry);
        }
        let compared = compare(&image, table);
        assert_eq!(compared.len(), 5);
        assert!(compared.iter().all(|c| c.same));
        let line = said(&compared, "globals");
        assert!(line.contains("the 5 entries of the title's pager are the code the table names") && line.ends_with("(the comparison alone)"), "{line}");
        // One byte of the release's entry is another.
        image[table.free_map.rva + 1] ^= 0xff;
        let compared = compare(&image, table);
        assert_eq!(compared.iter().filter(|c| !c.same).map(|c| c.name).collect::<Vec<_>>(), ["xmem_pager_free_resource_map"]);
        let line = said(&compared, "globals");
        assert!(line.contains("NOT the code the table names: xmem_pager_free_resource_map at title+0x4f8ed40; 4 of 5 entries match"), "{line}");
        // The image ends before the last entry by offset.
        let short = &image[..end - 1];
        assert!(compare(short, table).iter().any(|c| !c.same && c.rva + 8 > short.len()));
        // The entries do not lie over one another, and none is empty.
        let mut spans: Vec<(usize, usize)> = all.iter().map(|e| (e.rva, e.rva + e.entry.len())).collect();
        spans.sort_unstable();
        assert!(spans.windows(2).all(|w| w[0].1 <= w[1].0) && spans.iter().all(|s| s.1 > s.0));
    }
}
