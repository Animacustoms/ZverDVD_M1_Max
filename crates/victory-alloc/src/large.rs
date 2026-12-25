//! `VICTORY_MEMORY_COUNT=1`: the blocks of [`AT_LEAST`] bytes or more our
//! code holds, each with the place in the program that asked for it: what
//! holds the memory when it grows by few and large blocks.
//!
//! A table of its own, of a fixed size: nothing here allocates. A place is
//! the return addresses above the allocation, as far as they lie in this
//! program, less its base: they are found with the program's own unwind
//! table, read from its headers, so that no lock of the loader's is taken
//! (an allocation may be made while another thread holds it), and the walk
//! ends where the title's code called us. Names are looked up afterwards, in
//! the same `victory.exe` (docs/macos.md, `VICTORY_MEMORY_COUNT`).

use std::fmt::Write as _;
use std::sync::Mutex;

use windows_sys::Win32::System::Diagnostics::Debug::{
    CONTEXT, IMAGE_RUNTIME_FUNCTION_ENTRY, RtlCaptureContext, RtlVirtualUnwind, UNW_FLAG_NHANDLER,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;

pub(crate) const AT_LEAST: usize = 4 << 20;
/// Blocks the table holds; those made past it are only counted as such.
const BLOCKS: usize = 512;
/// Return addresses kept of a place: the first few are the allocator's and
/// the growing collection's.
const DEPTH: usize = 14;
/// Places said in the line.
const SAID: usize = 10;

type Place = [u32; DEPTH];

#[derive(Clone, Copy)]
pub(crate) struct Block {
    at: usize,
    size: usize,
    thread: u32,
    place: Place,
}

const NONE: Block = Block { at: 0, size: 0, thread: 0, place: [0; DEPTH] };

struct Table {
    blocks: [Block; BLOCKS],
    held: usize,
    /// Blocks there was no room for, since the start.
    left_out: u64,
}

static TABLE: Mutex<Table> = Mutex::new(Table { blocks: [NONE; BLOCKS], held: 0, left_out: 0 });

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(|e| e.into_inner())
}

/// The block at `at`, just made with `size` bytes.
#[inline(never)]
pub(crate) fn made(at: usize, size: usize) {
    // (Before the lock: the walk is the slow part.)
    let place = place();
    // SAFETY: no premise.
    let thread = unsafe { GetCurrentThreadId() };
    put(Block { at, size, thread, place });
}

/// `block` is (again) held: what [`gone`] gave, when a resize was refused.
pub(crate) fn put(block: Block) {
    let mut t = table();
    let held = t.held;
    if held == BLOCKS {
        t.left_out += 1;
        return;
    }
    t.blocks[held] = block;
    t.held += 1;
}

/// The block at `at` is about to be freed or resized: called before, since
/// its address may be another thread's block right after.
#[inline(never)]
pub(crate) fn gone(at: usize) -> Option<Block> {
    let mut t = table();
    let held = t.held;
    let i = t.blocks[..held].iter().position(|b| b.at == at)?;
    let block = t.blocks[i];
    t.blocks[i] = t.blocks[held - 1];
    t.held -= 1;
    Some(block)
}

/// The places that hold the most, in words; the lines' own thread's, which
/// may allocate (the table is copied first).
pub(crate) fn line() -> String {
    let (blocks, left_out) = {
        let mut copy = Vec::with_capacity(BLOCKS);
        let t = table();
        copy.extend_from_slice(&t.blocks[..t.held]);
        (copy, t.left_out)
    };
    said(&blocks, left_out)
}

struct Group {
    place: Place,
    bytes: usize,
    blocks: usize,
    largest: usize,
    threads: Vec<u32>,
}

fn said(blocks: &[Block], left_out: u64) -> String {
    let mib = |b: usize| b as f64 / 1048576.0;
    let mut groups: Vec<Group> = Vec::new();
    for b in blocks {
        let i = groups.iter().position(|g| g.place == b.place).unwrap_or_else(|| {
            groups.push(Group { place: b.place, bytes: 0, blocks: 0, largest: 0, threads: Vec::new() });
            groups.len() - 1
        });
        let g = &mut groups[i];
        g.bytes += b.size;
        g.blocks += 1;
        g.largest = g.largest.max(b.size);
        if !g.threads.contains(&b.thread) {
            g.threads.push(b.thread);
        }
    }
    groups.sort_by_key(|g| std::cmp::Reverse(g.bytes));
    let all: usize = blocks.iter().map(|b| b.size).sum();
    let mut s = format!("{:.1} MiB in {} blocks of 4 MiB or more, made at {} places", mib(all), blocks.len(), groups.len());
    if left_out > 0 {
        let _ = write!(s, " ({left_out} blocks since the start had no room in the table)");
    }
    for g in groups.iter().take(SAID) {
        let _ = write!(s, "; {:.1} MiB in {} (largest {:.1}, by {} threads) at", mib(g.bytes), g.blocks, mib(g.largest), g.threads.len());
        for (i, at) in g.place.iter().take_while(|&&at| at != 0).enumerate() {
            let _ = write!(s, "{}{at:x}", if i == 0 { " " } else { "<" });
        }
    }
    s
}

unsafe extern "C" {
    /// The start of this program's image (the linker's).
    static __ImageBase: u8;
}

fn base() -> usize {
    &raw const __ImageBase as usize
}

/// This program's functions, in the order of their addresses.
fn functions() -> &'static [IMAGE_RUNTIME_FUNCTION_ENTRY] {
    let base = base();
    // SAFETY: the headers of the image this code runs from: a DOS header,
    // whose word at 0x3c says where the 64-bit PE header is; its fourth data
    // directory (24 + 112 + 3 * 8 bytes in) is the function table's place
    // and size.
    unsafe {
        let pe = base + ((base + 0x3c) as *const u32).read_unaligned() as usize;
        let [at, size] = ((pe + 24 + 112 + 3 * 8) as *const [u32; 2]).read_unaligned();
        if at == 0 {
            return &[];
        }
        std::slice::from_raw_parts((base + at as usize) as *const _, size as usize / size_of::<IMAGE_RUNTIME_FUNCTION_ENTRY>())
    }
}

/// The function `at` (from the base) lies in; none for one that saves
/// nothing and calls nothing.
fn function(functions: &[IMAGE_RUNTIME_FUNCTION_ENTRY], at: u32) -> Option<&IMAGE_RUNTIME_FUNCTION_ENTRY> {
    let i = functions.partition_point(|f| f.BeginAddress <= at).checked_sub(1)?;
    (at < functions[i].EndAddress).then_some(&functions[i])
}

/// `RtlCaptureContext` and `RtlVirtualUnwind` store with 16-byte alignment,
/// which windows-sys' `CONTEXT` does not say.
#[repr(C, align(16))]
struct Aligned(CONTEXT);

/// The return addresses from here up, less the program's base, until one
/// that is not in the program; the rest 0.
#[inline(never)]
fn place() -> Place {
    let mut place = [0; DEPTH];
    let base = base();
    let functions = functions();
    let Some(last) = functions.last() else { return place };
    // SAFETY: plain data, filled by the call below.
    let mut context: Aligned = unsafe { std::mem::zeroed() };
    let c = &mut context.0;
    // SAFETY: an aligned context of ours.
    unsafe { RtlCaptureContext(c) };
    let mut n = 0;
    while n < DEPTH {
        let Some(at) = (c.Rip as usize).checked_sub(base).filter(|&at| at < last.EndAddress as usize) else { break };
        // Every function met here has called another, so the compiler gave it
        // an entry. One without is an assembly thunk of ours that the title
        // calls: what it did to the stack is not known, and the walk ends.
        let Some(f) = function(functions, at as u32) else { break };
        // SAFETY: a function of this image in which this thread is, with the
        // registers it has there: the walk reads what the function saved on
        // this thread's own stack.
        unsafe {
            let (mut data, mut frame) = (std::ptr::null_mut(), 0);
            RtlVirtualUnwind(UNW_FLAG_NHANDLER, base as u64, c.Rip, f, c, &mut data, &mut frame, std::ptr::null_mut());
        }
        let Some(at) = (c.Rip as usize).checked_sub(base).filter(|&at| at < last.EndAddress as usize) else { break };
        place[n] = at as u32;
        n += 1;
    }
    place
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(at: usize, mib: usize, thread: u32, place: u32) -> Block {
        let mut b = Block { at, size: mib << 20, thread, ..NONE };
        b.place[..2].copy_from_slice(&[place, 0x10]);
        b
    }

    #[test]
    fn the_line_puts_a_places_blocks_together_the_largest_first() {
        let blocks = [block(1, 5, 4, 0xa0), block(2, 30, 4, 0xb0), block(3, 7, 8, 0xa0), block(4, 30, 8, 0xa0)];
        assert_eq!(
            said(&blocks, 0),
            "72.0 MiB in 4 blocks of 4 MiB or more, made at 2 places; 42.0 MiB in 3 (largest 30.0, by 2 threads) at a0<10; \
             30.0 MiB in 1 (largest 30.0, by 1 threads) at b0<10"
        );
        assert!(said(&blocks, 3).contains("3 blocks since the start had no room"));
        assert_eq!(said(&[], 0), "0.0 MiB in 0 blocks of 4 MiB or more, made at 0 places");
    }

    #[inline(never)]
    fn asks_for_its_place() -> Place {
        std::hint::black_box(place())
    }

    /// The walk names the functions it was called through, and ends (at the
    /// runner's first function or at the last address kept).
    #[test]
    fn a_place_is_the_functions_above() {
        let place = asks_for_its_place();
        let of = |f: usize| function(functions(), (f - base()) as u32).expect("a function of ours").BeginAddress;
        let asks = of(asks_for_its_place as fn() -> Place as usize);
        let test = of(a_place_is_the_functions_above as fn() as usize);
        let above: Vec<u32> = place.iter().take_while(|&&at| at != 0).filter_map(|&at| Some(function(functions(), at)?.BeginAddress)).collect();
        assert_eq!(above[..2], [asks, test], "{place:x?}");
        assert!(above.len() > 2);
    }

    // A thunk without unwind data, as those the title calls: on top of its
    // stack, where the shadow space of its call is, lies an address of this
    // program that is no return address.
    std::arch::global_asm!(
        ".globl victory_alloc_test_thunk",
        "victory_alloc_test_thunk:",
        "sub rsp, 0x38",
        "lea rax, [rip + victory_alloc_test_thunk]",
        "mov [rsp], rax",
        "mov [rsp + 0x20], rax",
        "call rcx",
        "add rsp, 0x38",
        "ret",
    );

    unsafe extern "C" {
        fn victory_alloc_test_thunk(f: extern "C" fn());
    }

    static THROUGH: Mutex<Place> = Mutex::new([0; DEPTH]);

    #[inline(never)]
    extern "C" fn asks_through_the_thunk() {
        *THROUGH.lock().unwrap() = asks_for_its_place();
    }

    #[test]
    fn a_thunk_without_unwind_data_ends_the_walk() {
        // SAFETY: the thunk calls the function it is given.
        unsafe { victory_alloc_test_thunk(asks_through_the_thunk) };
        let place = *THROUGH.lock().unwrap();
        let thunk = (victory_alloc_test_thunk as *const () as usize - base()) as u32;
        // The return address in it is the last, and what lies on its stack is no place.
        let n = place.iter().take_while(|&&at| at != 0).count();
        let within: Vec<usize> = (0..n).filter(|&i| (thunk..thunk + 0x1b).contains(&place[i])).collect();
        assert_eq!(within, [n - 1], "{place:x?}, the thunk at {thunk:x}");
    }

    #[test]
    fn a_thread_of_its_own_ends_the_walk() {
        let place = std::thread::spawn(asks_for_its_place).join().unwrap();
        assert!(place[0] != 0);
    }
}
