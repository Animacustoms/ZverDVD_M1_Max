//! mac: `VICTORY_MEMORY_COUNT=1` (off by default; log lines only, nothing
//! behaves otherwise): four lines at the start and each minute, for telling
//! what a slow growth of the process's memory is.
//!
//! - What our own code holds, by the sizes it asked for, and what mimalloc
//!   keeps for it (`victory-alloc`'s `line`, which the application hands in:
//!   the allocator is its, not this crate's); on a line of its own the
//!   places in the program that made the blocks of 4 MiB or more.
//! - On a line of its own two tables that only grow: the shapes of placed
//!   views with every thread's copy (`crate::descriptor`), and the threads'
//!   buffers for textures' tiled bytes ([`Arrays`]).
//! - On a line of its own what macOS's malloc holds, by its own counts.
//! - The process as the kernel counts it (`TASK_VM_INFO`): its footprint,
//!   and of it the ordinary memory, the compressed, and the graphics.
//! - The textures in our map, as [`super::texture::evict_unused`] counted
//!   them last (every 15 frames, with the switch or without), and the
//!   handles the title holds ([`crate::mips::handed_out`]).
//!
//! Not in our code's bytes: what the bridge, Metal and its driver take,
//! Wine's heaps and the title's own memory; they are in the process's
//! figures alone.
//!
//! Nothing walks the address space, as `VICTORY_MEMORY_LEDGER`'s lines do at
//! some minutes (434 to 604 ms with the task's map lock held, 20 December).
//! Everything is read on this module's own thread; the frame only starts it
//! ([`tick`]).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

use super::bridge::ledger_words as lw;

const EVERY: Duration = Duration::from_secs(60);

/// Whether `VICTORY_MEMORY_COUNT` is `1`, as `victory-alloc` reads it.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MEMORY_COUNT").is_ok_and(|v| v == "1"))
}

/// The allocator's two lines: all it holds, and its large blocks by place.
type OurHeap = (fn() -> String, fn() -> Option<String>);

static OUR_HEAP: OnceLock<OurHeap> = OnceLock::new();

/// The application's allocator in words (called on this module's thread).
pub fn our_heap(line: fn() -> String, large: fn() -> Option<String>) {
    let _ = OUR_HEAP.set((line, large));
}

/// The arrays a kind of table has, one a thread, together: their capacity in
/// bytes, the threads that have one, and the longest asked for (in bytes, as
/// far as its owner says). Counted with the switch or without: a count is
/// touched only when an array grows or its thread ends.
#[derive(Default)]
pub(crate) struct Arrays {
    bytes: AtomicUsize,
    threads: AtomicUsize,
    longest: AtomicUsize,
}

impl Arrays {
    pub(crate) const fn new() -> Self {
        Self { bytes: AtomicUsize::new(0), threads: AtomicUsize::new(0), longest: AtomicUsize::new(0) }
    }

    /// `bytes` were asked for at once.
    #[inline]
    pub(crate) fn asked(&self, bytes: usize) {
        if bytes > self.longest.load(Relaxed) {
            self.longest.fetch_max(bytes, Relaxed);
        }
    }

    /// (bytes, threads, longest asked for.)
    pub(crate) fn now(&self) -> (usize, usize, usize) {
        (self.bytes.load(Relaxed), self.threads.load(Relaxed), self.longest.load(Relaxed))
    }
}

/// A thread's array of the kind `of`, kept in its thread-local value: what of
/// it is counted there, taken off when the thread ends.
pub(crate) struct Counted<T: 'static> {
    pub(crate) array: Vec<T>,
    counted: usize,
    of: &'static Arrays,
}

impl<T> Counted<T> {
    pub(crate) const fn new(of: &'static Arrays) -> Self {
        Self { array: Vec::new(), counted: 0, of }
    }

    /// The array may have grown.
    #[inline]
    pub(crate) fn count(&mut self) {
        let bytes = self.array.capacity() * size_of::<T>();
        if bytes != self.counted {
            self.set(bytes);
        }
    }

    #[cold]
    fn set(&mut self, bytes: usize) {
        self.of.bytes.fetch_add(bytes.wrapping_sub(self.counted), Relaxed);
        let threads = usize::from(bytes > 0).wrapping_sub(usize::from(self.counted > 0));
        self.of.threads.fetch_add(threads, Relaxed);
        self.counted = bytes;
    }
}

impl<T> Drop for Counted<T> {
    fn drop(&mut self) {
        self.set(0);
    }
}

/// The tables suspected of the growth, in words (24 December).
fn tables() -> String {
    let mib = |b: usize| b as f64 / 1048576.0;
    let s = crate::descriptor::shape_memory();
    let (bytes, threads, longest) = super::texture::tiled_memory();
    format!(
        "memory count, tables: view shapes {}, the list {:.1} MiB, the hash map {:.1}, the tree about {:.1}, the threads' copies {:.1} by {} \
         threads, the short forms {:.1} by {} (0 threads: one table for all); the threads' texture buffers {:.1} MiB by {threads} threads, the longest asked for {:.1}",
        s.shapes,
        mib(s.list),
        mib(s.map),
        mib(s.tree),
        mib(s.copies),
        s.threads,
        mib(s.shorts.0),
        s.shorts.1,
        mib(bytes),
        mib(longest),
    )
}

/// The textures in our map at the last count of them.
static TEXTURES: AtomicU64 = AtomicU64::new(0);

pub(super) fn textures_in_the_map(n: u64) {
    TEXTURES.store(n, Relaxed);
}

/// Once a frame (`super::memory::reap`): starts the thread.
pub(crate) fn tick() {
    static STARTED: Once = Once::new();
    if !on() {
        return;
    }
    STARTED.call_once(|| {
        if let Err(e) = std::thread::Builder::new().name("victory-memcount".into()).spawn(run) {
            tracing::warn!(%e, "VICTORY_MEMORY_COUNT: no thread for the lines");
        }
    });
}

fn run() {
    let Some(m) = super::metal() else { return };
    let start = Instant::now();
    for minute in 0u32.. {
        std::thread::sleep((EVERY * minute).saturating_sub(start.elapsed()));
        let began = Instant::now();
        let w = m.ledger(lw::TASK).w;
        let heap = OUR_HEAP.get().map_or_else(|| "our code's heap is not known here".to_owned(), |(line, _)| line());
        let handles = crate::mips::handed_out();
        let took = began.elapsed();
        let task = std::array::from_fn(|i| w[lw::NOW + i]);
        tracing::info!("{} (read in {:.2} ms)", line(minute, &heap, &task, TEXTURES.load(Relaxed), handles), took.as_secs_f64() * 1e3);
        tracing::info!("{}", macos_malloc(&w));
        tracing::info!("{}", tables());
        if let Some(large) = OUR_HEAP.get().and_then(|(_, large)| large()) {
            tracing::info!("memory count, large blocks: {large}");
        }
    }
}

/// What macOS's own malloc holds, all its zones together (the bridge, Metal,
/// its driver and Wine's Mac side take from it; our own code does not). Its
/// count of blocks is left out: it is not of live ones, and grows as threads
/// take and give back.
fn macos_malloc(w: &[u64; lw::WORDS]) -> String {
    let mib = |word: usize| w[word] as f64 / 1048576.0;
    if w[lw::MALLOC_KEPT] == 0 {
        return "memory count, macOS malloc: it did not say".to_owned();
    }
    format!(
        "memory count, macOS malloc: in use {:.1} MiB, kept from the system {:.1} (asked in {:.2} ms, on this line's own thread)",
        mib(lw::MALLOC_USED),
        mib(lw::MALLOC_KEPT),
        w[lw::MALLOC_NS] as f64 / 1e6,
    )
}

fn line(minute: u32, heap: &str, task: &[u64; lw::SNAP], textures: u64, handles: usize) -> String {
    let mib = |word: usize| task[word] as f64 / 1048576.0;
    let process = if task[lw::S_FOOTPRINT] == 0 {
        "the kernel did not say".to_owned()
    } else {
        format!(
            "footprint {:.0} MiB, internal {:.0}, compressed {:.0}, graphics {:.0} (and compressed {:.0})",
            mib(lw::S_FOOTPRINT),
            mib(lw::S_INTERNAL),
            mib(lw::S_COMPRESSED),
            mib(lw::S_GRAPHICS),
            mib(lw::S_GRAPHICS_COMPRESSED),
        )
    };
    format!(
        "memory count (minute {minute}): {heap}; the process: {process}; textures in our map {textures}, handles the title holds {handles}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_has_each_part_and_says_what_is_missing() {
        let mut task = [0u64; lw::SNAP];
        assert!(line(0, "heap", &task, 0, 0).contains("the kernel did not say"));
        for (word, mib) in
            [(lw::S_FOOTPRINT, 9000), (lw::S_INTERNAL, 5000), (lw::S_COMPRESSED, 700), (lw::S_GRAPHICS, 3000), (lw::S_GRAPHICS_COMPRESSED, 20)]
        {
            task[word] = mib << 20;
        }
        assert_eq!(
            line(3, "heap", &task, 39035, 812),
            "memory count (minute 3): heap; the process: footprint 9000 MiB, internal 5000, compressed 700, graphics 3000 \
             (and compressed 20); textures in our map 39035, handles the title holds 812"
        );
    }

    /// The threads' arrays are counted by capacity while their threads live.
    #[test]
    fn a_threads_array_is_counted_until_the_thread_ends() {
        static OF: Arrays = Arrays::new();
        thread_local! {
            static ARRAY: std::cell::RefCell<Counted<u32>> = const { std::cell::RefCell::new(Counted::new(&OF)) };
        }
        let grow = |n: usize| {
            ARRAY.with_borrow_mut(|a| {
                a.array.reserve_exact(n);
                a.count();
                a.count();
                a.array.capacity() * 4
            })
        };
        let here = grow(100);
        assert_eq!((OF.now(), here >= 400), ((here, 1, 0), true));
        std::thread::spawn(move || {
            assert_eq!(OF.now().1, 1);
            let there = grow(1_000);
            assert_eq!(OF.now(), (here + there, 2, 0));
            let there = grow(5_000);
            assert_eq!(OF.now(), (here + there, 2, 0));
            // An array taken away for a use counts as gone only if counted then.
            ARRAY.with_borrow_mut(|a| drop(std::mem::take(&mut a.array)));
            assert_eq!(OF.now(), (here + there, 2, 0));
        })
        .join()
        .unwrap();
        assert_eq!(OF.now(), (here, 1, 0));
        OF.asked(7);
        OF.asked(5);
        assert_eq!(OF.now().2, 7);
    }

    #[test]
    fn the_tables_line_has_both() {
        let line = tables();
        assert!(line.starts_with("memory count, tables: view shapes ") && line.contains("; the threads' texture buffers "), "{line}");
    }

    /// The bridge's call for the task's figures gives them and nothing else:
    /// the ring's counters, which the ledger's lines take, stay as they are.
    #[test]
    fn the_bridge_gives_the_tasks_figures_alone() {
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED the_bridge_gives_the_tasks_figures_alone: no Metal bridge");
            return;
        };
        let began = Instant::now();
        let w = m.ledger(lw::TASK).w;
        let took = began.elapsed();
        assert!(w[lw::NOW + lw::S_FOOTPRINT] > 1 << 20 && w[lw::NOW + lw::S_INTERNAL] > 1 << 20);
        let malloc = [lw::MALLOC_USED, lw::MALLOC_KEPT, lw::MALLOC_NS];
        assert!(w.iter().enumerate().all(|(i, &v)| {
            v == 0 || i == lw::DEVICE || (lw::NOW..lw::NOW + lw::SNAP).contains(&i) || malloc.contains(&i)
        }));
        println!("the_bridge_gives_the_tasks_figures_alone: {:.3} ms", took.as_secs_f64() * 1e3);
    }

    /// macOS malloc's own counts: some memory is in use, not more than is
    /// kept, and what the bridge makes shows in them.
    #[test]
    fn the_bridge_says_what_macos_malloc_holds() {
        let name = "the_bridge_says_what_macos_malloc_holds";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        let w = m.ledger(lw::TASK).w;
        assert!(w[lw::MALLOC_USED] > 1 << 20 && w[lw::MALLOC_USED] <= w[lw::MALLOC_KEPT], "{}", macos_malloc(&w));
        let said = macos_malloc(&w);
        println!("{name}: {said}");
        assert!(said.starts_with("memory count, macOS malloc: in use ") && said.contains(" MiB, kept from the system "), "{said}");
        assert_eq!(macos_malloc(&[0; lw::WORDS]), "memory count, macOS malloc: it did not say");
    }

    /// How long macOS malloc is asked while other threads make and free
    /// blocks in it, with as many blocks as a long session has: the bridge's
    /// objects (event-sized resources) are what this process can make there.
    /// `cargo test --release -p victory-gpu --lib asking_macos_malloc -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "a measurement: run by name"]
    fn the_time_of_asking_macos_malloc() {
        let name = "the_time_of_asking_macos_malloc";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        };
        let zeros = crate::metal::pages::Ours::new(1 << 20).expect("a buffer");
        let view = |k: u64| m.buffer_view(zeros.handle(), 256 * (k % 4000), 16, crate::metal::format::mtl::RGBA32_FLOAT, 16).expect("a view").handle;
        let ask = |said: &str| {
            let mut took: Vec<f64> = (0..50).map(|_| m.ledger(lw::TASK).w[lw::MALLOC_NS] as f64 / 1e6).collect();
            took.sort_by(f64::total_cmp);
            println!("{name}: {said}: median {:.3} ms, longest {:.3}; {}", took[25], took[49], macos_malloc(&m.ledger(lw::TASK).w));
        };
        ask("as the test starts");
        let mut held = Vec::new();
        for many in [20_000u64, 100_000] {
            held.extend((held.len() as u64..many).map(view));
            ask(&format!("with {many} views more"));
        }
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            for t in 0..4u64 {
                let (done, view) = (&done, &view);
                scope.spawn(move || {
                    let mut longest = Duration::ZERO;
                    while !done.load(Relaxed) {
                        let began = Instant::now();
                        m.release(view(t));
                        longest = longest.max(began.elapsed());
                    }
                    println!("{name}: a view made and let go beside it took {:.3} ms at the longest", longest.as_secs_f64() * 1e3);
                });
            }
            ask("while four threads make and let go views");
            done.store(true, Relaxed);
        });
        held.into_iter().for_each(|h| m.release(h));
    }

    #[test]
    fn the_lines_time_does_not_drift() {
        // (The lines' moments are counted from the start, not from the line before.)
        let at = |minute: u32, elapsed: u64| (EVERY * minute).saturating_sub(Duration::from_secs(elapsed));
        assert_eq!(at(0, 0), Duration::ZERO);
        assert_eq!(at(2, 61), Duration::from_secs(59));
        assert_eq!(at(2, 130), Duration::ZERO);
    }
}
