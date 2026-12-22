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

#[cfg(test)]
mod tests {
    use super::*;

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
