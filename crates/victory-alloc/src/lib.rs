//! The global allocator of `victory.exe`, the one Windows binary of ours that
//! installs it (we build no DLL with Rust in it): mimalloc, or the Windows
//! heap when `VICTORY_ALLOC=system` is set as the process starts.
//!
//! Without it every Rust allocation goes through the Windows heap, which
//! under Wine is `RtlAllocateHeap`/`RtlFreeHeap` translated by Rosetta, and
//! a block of about 1 MiB or more is a `VirtualAlloc` and `VirtualFree` of
//! its own, each under Wine's one virtual-memory lock (which every page
//! fault of fault tracking takes too). mimalloc keeps its free blocks per
//! thread and its pages in reservations it reuses.
//!
//! The choice is made at the first allocation and kept: a block always goes
//! back to the allocator that made it. Each binary that installs [`Alloc`]
//! has a mimalloc of its own, so a block may never be freed by another
//! binary: nothing in VIctory hands a `Box`, `Vec` or `String` across the
//! boundaries between `victory.exe`, our DLLs, the title and Wine (objects
//! go across as COM objects or with a release callback into their owner;
//! system-made strings go back with `LocalFree`, and `CoTaskMemAlloc`
//! memory with `CoTaskMemFree`).
//!
//! mimalloc reads its own `MIMALLOC_*` variables (`MIMALLOC_SHOW_STATS=1`,
//! `MIMALLOC_PURGE_DELAY=<ms>`, `MIMALLOC_ARENA_RESERVE=<size>`, ...).
//!
//! `VICTORY_MEMORY_COUNT=1` (off by default): the bytes and blocks our code
//! holds are counted as it takes and frees them ([`held`]); [`line`] says
//! them with what mimalloc itself keeps ([`kept`]). Without it an allocation
//! has one test more, of the byte the choice is read from.

#[cfg(windows)]
mod imp {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::ffi::c_void;
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU64};

    use mimalloc::MiMalloc;
    use windows_sys::Win32::System::Environment::GetEnvironmentVariableW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;

    /// mimalloc, or the Windows heap with `VICTORY_ALLOC=system`.
    pub struct Alloc;

    /// The bits of [`CHOICE`]; 0: not decided yet.
    const DECIDED: u8 = 1;
    const SYSTEM: u8 = 2;
    const COUNTED: u8 = 4;

    static CHOICE: AtomicU8 = AtomicU8::new(0);

    /// Where blocks come from and whether they are counted. Decided once;
    /// threads that race to decide read the same environment and decide alike.
    #[inline(always)]
    fn choice() -> u8 {
        match CHOICE.load(Relaxed) {
            0 => decide(),
            c => c,
        }
    }

    #[cold]
    #[inline(never)]
    fn decide() -> u8 {
        let system = asked(&wide(b"VICTORY_ALLOC\0"), b"system");
        let counted = asked(&wide(b"VICTORY_MEMORY_COUNT\0"), b"1");
        let c = DECIDED | if system { SYSTEM } else { 0 } | if counted { COUNTED } else { 0 };
        CHOICE.store(c, Relaxed);
        c
    }

    const fn wide<const N: usize>(s: &[u8; N]) -> [u16; N] {
        let mut w = [0u16; N];
        let mut i = 0;
        while i < N {
            w[i] = s[i] as u16;
            i += 1;
        }
        w
    }

    /// Whether the variable `name` (NUL-terminated) is `want`, any case, read
    /// without allocating.
    fn asked(name: &[u16], want: &[u8]) -> bool {
        let mut value = [0u16; 16];
        // SAFETY: a NUL-terminated name and a buffer of `value.len()` units.
        let n = unsafe {
            GetEnvironmentVariableW(name.as_ptr(), value.as_mut_ptr(), value.len() as u32)
        } as usize;
        n == want.len()
            && value[..n]
                .iter()
                .zip(want)
                .all(|(&c, want)| c < 0x80 && (c as u8).eq_ignore_ascii_case(want))
    }

    /// Which allocator blocks come from: "mimalloc" or "system" (deciding
    /// now if nothing was allocated yet).
    pub fn name() -> &'static str {
        if choice() & SYSTEM == 0 { "mimalloc" } else { "system" }
    }

    /// The counts of the threads whose number falls on it, on cache lines of
    /// its own (128 bytes on Apple's cores). A block freed by another thread
    /// than made it is taken off that one's cell, so a cell may be below
    /// zero: only the sum means something. The cells are not the threads':
    /// nothing goes when a thread ends, and no thread-local value is needed.
    #[repr(align(128))]
    struct Cell {
        bytes: AtomicI64,
        blocks: AtomicI64,
        made: AtomicU64,
    }

    const CELLS: usize = 256;
    static COUNTS: [Cell; CELLS] = [const {
        Cell { bytes: AtomicI64::new(0), blocks: AtomicI64::new(0), made: AtomicU64::new(0) }
    }; CELLS];

    #[inline]
    fn cell() -> &'static Cell {
        // SAFETY: no premise.
        let thread = unsafe { GetCurrentThreadId() };
        // (Windows' thread numbers go by fours.)
        &COUNTS[thread as usize / 4 % CELLS]
    }

    #[inline(never)]
    fn count_made(size: usize) {
        let c = cell();
        c.bytes.fetch_add(size as i64, Relaxed);
        c.blocks.fetch_add(1, Relaxed);
        c.made.fetch_add(1, Relaxed);
    }

    #[inline(never)]
    fn count_freed(size: usize) {
        let c = cell();
        c.bytes.fetch_sub(size as i64, Relaxed);
        c.blocks.fetch_sub(1, Relaxed);
    }

    #[inline(never)]
    fn count_resized(from: usize, to: usize) {
        cell().bytes.fetch_add(to as i64 - from as i64, Relaxed);
    }

    /// What our code holds, by the sizes it asked for.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Held {
        pub bytes: i64,
        pub blocks: i64,
        /// Blocks made since the start.
        pub made: u64,
    }

    /// The counts' sum; none without `VICTORY_MEMORY_COUNT=1`. Threads go on
    /// meanwhile: it is as exact as what they do during the sum is small.
    pub fn held() -> Option<Held> {
        (choice() & COUNTED != 0).then(|| {
            COUNTS.iter().fold(Held { bytes: 0, blocks: 0, made: 0 }, |h, c| Held {
                bytes: h.bytes + c.bytes.load(Relaxed),
                blocks: h.blocks + c.blocks.load(Relaxed),
                made: h.made + c.made.load(Relaxed),
            })
        })
    }

    /// mimalloc's `mi_subproc_id_t`: one pointer.
    #[repr(C)]
    struct Subproc(*mut c_void);

    /// `mi_stats_t` of mimalloc 3.3 (its `mimalloc-stats.h`, version 5) in
    /// words of 8 bytes: the size and the version, 15 counts of three words
    /// (all, peak, now) and 21 of one, 4 and 4 more kept free, and the
    /// counts by size, 74, 74 and 6. mimalloc copies nothing unless the size
    /// and the version given are its own.
    const STATS_WORDS: usize = 2 + 15 * 3 + 21 + 4 * 3 + 4 + (74 + 74 + 6) * 3;
    const STATS_VERSION: u64 = 5;
    /// The second and the third count, `reserved` and `committed`: now.
    const RESERVED_NOW: usize = 2 + 3 + 2;
    const COMMITTED_NOW: usize = 2 + 2 * 3 + 2;

    unsafe extern "C" {
        fn mi_subproc_current() -> Subproc;
        fn mi_subproc_stats_get_exclusive(id: Subproc, stats: *mut u64) -> bool;
    }

    /// What mimalloc keeps, whoever holds its blocks: bytes it asked the
    /// system to commit and did not give back, and the address space it
    /// reserved.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct Kept {
        pub committed: i64,
        pub reserved: i64,
    }

    /// mimalloc's own figures: a copy of its counts, no walk of its heaps.
    /// None with the Windows heap, or if its structure is not the one above.
    pub fn kept() -> Option<Kept> {
        if choice() & SYSTEM != 0 {
            return None;
        }
        let mut stats = [0u64; STATS_WORDS];
        stats[0] = size_of_val(&stats) as u64;
        stats[1] = STATS_VERSION;
        // SAFETY: mimalloc writes the structure only if its size is the one
        // in the first word, which is this buffer's.
        let ok = unsafe { mi_subproc_stats_get_exclusive(mi_subproc_current(), stats.as_mut_ptr()) };
        ok.then(|| Kept {
            committed: stats[COMMITTED_NOW] as i64,
            reserved: stats[RESERVED_NOW] as i64,
        })
    }

    /// [`held`] and [`kept`] in words, for a line of the log.
    pub fn line() -> String {
        let mib = |b: i64| b as f64 / 1048576.0;
        let held = match held() {
            Some(h) => format!("our code holds {:.1} MiB in {} blocks ({} made so far)", mib(h.bytes), h.blocks, h.made),
            None => "our code's blocks are not counted".to_owned(),
        };
        let kept = match kept() {
            Some(k) => format!("mimalloc keeps {:.1} MiB committed of {:.0} reserved", mib(k.committed), mib(k.reserved)),
            None if name() == "system" => "the Windows heap is used, which says nothing".to_owned(),
            None => "mimalloc does not say what it keeps (another version of its counts)".to_owned(),
        };
        format!("{held}; {kept}")
    }

    // SAFETY: every call goes unchanged to one of two allocators, the same
    // one for the life of the process, so each block is freed and resized by
    // the allocator that made it. The counting allocates nothing.
    unsafe impl GlobalAlloc for Alloc {
        #[inline]
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let c = choice();
            // SAFETY: the caller's layout, passed on.
            let p = unsafe {
                if c & SYSTEM == 0 {
                    MiMalloc.alloc(layout)
                } else {
                    System.alloc(layout)
                }
            };
            if c & COUNTED != 0 && !p.is_null() {
                count_made(layout.size());
            }
            p
        }

        #[inline]
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            let c = choice();
            // SAFETY: as above.
            let p = unsafe {
                if c & SYSTEM == 0 {
                    MiMalloc.alloc_zeroed(layout)
                } else {
                    System.alloc_zeroed(layout)
                }
            };
            if c & COUNTED != 0 && !p.is_null() {
                count_made(layout.size());
            }
            p
        }

        #[inline]
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            let c = choice();
            // SAFETY: a block of this allocator, which made it with the
            // same choice.
            unsafe {
                if c & SYSTEM == 0 {
                    MiMalloc.dealloc(ptr, layout)
                } else {
                    System.dealloc(ptr, layout)
                }
            }
            if c & COUNTED != 0 {
                count_freed(layout.size());
            }
        }

        #[inline]
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let c = choice();
            // SAFETY: as above.
            let p = unsafe {
                if c & SYSTEM == 0 {
                    MiMalloc.realloc(ptr, layout, new_size)
                } else {
                    System.realloc(ptr, layout, new_size)
                }
            };
            // (Refused, the block is as it was.)
            if c & COUNTED != 0 && !p.is_null() {
                count_resized(layout.size(), new_size);
            }
            p
        }
    }
}

#[cfg(windows)]
pub use imp::{Alloc, Held, Kept, held, kept, line, name};

#[cfg(all(test, windows))]
mod tests {
    use std::alloc::{GlobalAlloc, Layout};
    use std::time::{Duration, Instant};

    use super::{Alloc, held, kept, line, name};

    #[global_allocator]
    static TEST_ALLOC: Alloc = Alloc;

    const MIB: i64 = 1 << 20;

    /// Test `name` of this file, by itself in a process of its own with
    /// `VICTORY_MEMORY_COUNT` set to `count` (the choice is made once, at a
    /// process's first allocation): what it printed.
    fn alone(name: &str, count: &str) -> String {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([&format!("tests::{name}"), "--exact", "--ignored", "--nocapture", "--test-threads=1"])
            .env("VICTORY_MEMORY_COUNT", count)
            .env_remove("VICTORY_ALLOC")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{text}{}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("1 passed"), "{text}");
        text
    }

    #[test]
    fn blocks_are_counted_only_when_asked() {
        alone("counts_come_back_to_what_they_were", "1");
        assert!(alone("says_whether_it_counts", "1").contains("our code holds "));
        assert!(alone("says_whether_it_counts", "0").contains("not counted"));
        assert!(alone("says_whether_it_counts", "").contains("not counted"));
    }

    #[test]
    #[ignore = "run by blocks_are_counted_only_when_asked, in a process of its own"]
    fn says_whether_it_counts() {
        println!("{}", line());
        assert_eq!(held().is_some(), line().contains("our code holds"));
    }

    #[test]
    #[ignore = "run by blocks_are_counted_only_when_asked, in a process of its own"]
    fn counts_come_back_to_what_they_were() {
        // (The test's own runner may take or free a little meanwhile.)
        let near = |a: i64, b: i64| (a - b).abs() < 64 << 10;
        let before = held().expect("counted");
        let layout = Layout::from_size_align(3 << 20, 16).unwrap();
        // SAFETY: non-zero layouts; the blocks are ours until freed.
        unsafe {
            let p = Alloc.alloc(layout);
            let z = Alloc.alloc_zeroed(layout);
            let two = held().unwrap();
            assert!(near(two.bytes - before.bytes, 6 * MIB), "{before:?} {two:?}");
            assert!(two.made >= before.made + 2);
            let q = Alloc.realloc(p, layout, 8 << 20);
            assert!(near(held().unwrap().bytes - before.bytes, 11 * MIB));
            // A size no allocator has: refused, nothing changes.
            let huge = Layout::from_size_align(1 << 60, 16).unwrap();
            assert!(Alloc.alloc(huge).is_null());
            assert!(Alloc.realloc(z, layout, 1 << 60).is_null());
            assert!(near(held().unwrap().bytes - before.bytes, 11 * MIB));
            Alloc.dealloc(z, layout);
            // Freed by another thread, which ends: its cell goes below zero, the sum is right.
            let q = q as usize;
            std::thread::spawn(move || Alloc.dealloc(q as *mut u8, Layout::from_size_align(8 << 20, 16).unwrap()))
                .join()
                .unwrap();
        }
        let after = held().unwrap();
        assert!(near(after.bytes, before.bytes), "{before:?} {after:?}");
        assert!((after.blocks - before.blocks).abs() < 64, "{before:?} {after:?}");
        // Made by threads that end, freed here.
        let blocks: Vec<Vec<Vec<u8>>> = (0..16)
            .map(|_| std::thread::spawn(|| (0..1_000).map(|_| vec![1u8; 1_024]).collect()).join().unwrap())
            .collect();
        let with = held().unwrap();
        assert!(with.bytes - after.bytes >= 16_000 * 1_024, "{after:?} {with:?}");
        assert!(with.blocks - after.blocks >= 16_000);
        drop(blocks);
        let end = held().unwrap();
        assert!(near(end.bytes, before.bytes) && (end.blocks - before.blocks).abs() < 64, "{before:?} {end:?}");
    }

    /// mimalloc takes the structure as described here, and its committed
    /// bytes go up with what is held (the experiment below has the figures).
    #[test]
    fn mimalloc_says_what_it_keeps() {
        if name() == "system" {
            assert_eq!(kept(), None);
            return;
        }
        let before = kept().expect("mimalloc's counts are of the version and size known here");
        assert!(before.committed > 0 && before.reserved >= before.committed, "{before:?}");
        let blocks: Vec<Vec<u8>> = (0..64).map(|_| vec![1u8; MIB as usize]).collect();
        let with = kept().unwrap();
        assert!(with.committed - before.committed >= 32 * MIB, "{before:?} {with:?}");
        drop(blocks);
    }

    /// `cargo test --release -p victory-alloc what_mimalloc_keeps -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "a measurement: run by name"]
    fn what_mimalloc_keeps_as_blocks_come_and_go() {
        let start = Instant::now();
        let say = |what: &str| {
            let k = kept().expect("mimalloc's counts");
            println!("{:5.1} s {what}: committed {:.1} MiB, reserved {:.0} MiB; {}", start.elapsed().as_secs_f64(), k.committed as f64 / MIB as f64, k.reserved as f64 / MIB as f64, line());
        };
        say("at the start");
        let small = |mib: usize| -> Vec<Vec<u8>> { (0..mib * 1_024).map(|i| vec![i as u8 | 1; 1_024]).collect() };
        let first = small(64);
        say("64 MiB in blocks of 1 KiB held");
        let second = small(512);
        say("and 512 MiB more");
        let large: Vec<Vec<u8>> = (0..64).map(|_| vec![1u8; 4 << 20]).collect();
        say("and 256 MiB in blocks of 4 MiB");
        drop((first, second, large));
        say("all freed");
        for _ in 0..5 {
            std::thread::sleep(Duration::from_secs(4));
            drop(std::hint::black_box(small(1)));
            say("4 s later, after a few new blocks");
        }
    }

    /// The price of one block made and freed, by one thread and by eight.
    /// `cargo test --release -p victory-alloc what_counting_costs -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "a measurement: run by name"]
    fn what_counting_costs() {
        const PAIRS: usize = 2_000_000;
        for threads in [1, 8] {
            for size in [64, 4_096] {
                let mut samples: Vec<f64> = (0..15)
                    .map(|_| {
                        let start = std::sync::Barrier::new(threads);
                        let slowest = std::thread::scope(|s| {
                            let running: Vec<_> = (0..threads)
                                .map(|_| {
                                    s.spawn(|| {
                                        let layout = Layout::from_size_align(size, 16).unwrap();
                                        start.wait();
                                        let began = Instant::now();
                                        for _ in 0..PAIRS {
                                            // SAFETY: a non-zero layout; freed at once.
                                            unsafe { Alloc.dealloc(std::hint::black_box(Alloc.alloc(layout)), layout) };
                                        }
                                        began.elapsed()
                                    })
                                })
                                .collect();
                            running.into_iter().map(|t| t.join().unwrap()).max().unwrap()
                        });
                        slowest.as_nanos() as f64 / PAIRS as f64
                    })
                    .collect();
                samples.sort_by(f64::total_cmp);
                println!(
                    "counted {}: {threads} threads, {size} bytes: least {:.1} median {:.1} ns a block made and freed",
                    held().is_some(), samples[0], samples[samples.len() / 2]
                );
            }
        }
    }

    #[test]
    fn mimalloc_unless_the_heap_is_asked_for() {
        let asked = std::env::var("VICTORY_ALLOC").is_ok_and(|v| v.eq_ignore_ascii_case("system"));
        assert_eq!(name(), if asked { "system" } else { "mimalloc" });
    }

    #[test]
    fn blocks_of_every_size_and_alignment_keep_their_bytes() {
        for shift in 0..27 {
            for align in [1, 8, 16, 64, 4096, 1 << 16] {
                let size = (1usize << shift) + shift;
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: a non-zero layout; the block is ours until freed.
                unsafe {
                    let p = Alloc.alloc_zeroed(layout);
                    assert!(
                        !p.is_null() && (p as usize).is_multiple_of(align),
                        "{size} {align}"
                    );
                    assert!(std::slice::from_raw_parts(p, size).iter().all(|&b| b == 0));
                    p.write_bytes(0xa5, size);
                    let q = Alloc.realloc(p, layout, 2 * size);
                    assert!(!q.is_null() && (q as usize).is_multiple_of(align));
                    assert!(
                        std::slice::from_raw_parts(q, size)
                            .iter()
                            .all(|&b| b == 0xa5)
                    );
                    Alloc.dealloc(q, Layout::from_size_align(2 * size, align).unwrap());
                }
            }
        }
    }

    #[test]
    fn blocks_go_back_from_other_threads_and_after_their_thread_ended() {
        // Made on threads that then end, freed here; made here, freed there.
        let made: Vec<Vec<Box<[u8]>>> = (0..8)
            .map(|t| {
                std::thread::spawn(move || {
                    (0..2_000)
                        .map(|i| vec![t as u8; 1 + (i * 37) % 70_000].into_boxed_slice())
                        .collect()
                })
                .join()
                .unwrap()
            })
            .collect();
        for (t, blocks) in made.iter().enumerate() {
            assert!(blocks.iter().all(|b| b.iter().all(|&x| x == t as u8)));
        }
        drop(made);
        let here: Vec<Vec<u64>> = (0..4_000).map(|i| vec![i; 1 + i as usize % 500]).collect();
        std::thread::scope(|s| {
            for chunk in here.chunks(1_000) {
                let chunk = chunk.to_vec();
                s.spawn(move || drop(chunk));
            }
        });
        drop(here);
    }
}
