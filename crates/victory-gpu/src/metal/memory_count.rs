//! mac: `VICTORY_MEMORY_COUNT=1` (off by default; log lines only, nothing
//! behaves otherwise): one line at the start and one a minute, for telling
//! what a slow growth of the process's memory is.
//!
//! - What our own code holds, by the sizes it asked for, and what mimalloc
//!   keeps for it (`victory-alloc`'s `line`, which the application hands in:
//!   the allocator is its, not this crate's).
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

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Once, OnceLock};
use std::time::{Duration, Instant};

use super::bridge::ledger_words as lw;

const EVERY: Duration = Duration::from_secs(60);

/// Whether `VICTORY_MEMORY_COUNT` is `1`, as `victory-alloc` reads it.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_MEMORY_COUNT").is_ok_and(|v| v == "1"))
}

static OUR_HEAP: OnceLock<fn() -> String> = OnceLock::new();

/// The application's allocator in words (called on this module's thread).
pub fn our_heap(line: fn() -> String) {
    let _ = OUR_HEAP.set(line);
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
        let heap = OUR_HEAP.get().map_or_else(|| "our code's heap is not known here".to_owned(), |line| line());
        let handles = crate::mips::handed_out();
        let took = began.elapsed();
        let task = std::array::from_fn(|i| w[lw::NOW + i]);
        tracing::info!("{} (read in {:.2} ms)", line(minute, &heap, &task, TEXTURES.load(Relaxed), handles), took.as_secs_f64() * 1e3);
    }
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
        assert!(w.iter().enumerate().all(|(i, &v)| v == 0 || i == lw::DEVICE || (lw::NOW..lw::NOW + lw::SNAP).contains(&i)));
        println!("the_bridge_gives_the_tasks_figures_alone: {:.3} ms", took.as_secs_f64() * 1e3);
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
