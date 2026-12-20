//! mac (`VICTORY_METAL_PHYS_LAZY=map`, off by default): the title's large
//! physical-page allocations are made of sections of
//! `VICTORY_METAL_PHYS_LAZY_PAGES` pages (512, 32 MiB) whose buffers are left
//! out of the residency set (`Metal::new_buffer_deferred`) until a title
//! view is first mapped onto them: a page no one wired or touched does not
//! exist, and a pool the title maps a part of at a time then holds only what
//! it shows. After winmac's `WINMAC_METAL_ALIAS_LAZY` (GPL-3.0,
//! crates/winmac-gpu/src/metal/memory.rs and alias.rs `new_lazy`).
//!
//! The GPU reaches a section only through a title view of it, which enters
//! the wraps in `memory::wrap_slice` and the page tables there: XMem makes
//! the sections of the pages it is about to map resident before it takes its
//! own lock ([`Lazy::resident_now`]), and `wrap_slice` checks again
//! ([`resident_by_handle`]) before any view goes in, counting what it finds
//! still waiting as late (a way to a section this file does not know of).
//! Residency is not taken back when a view goes: frames in flight may still
//! read it. It goes with the section (`XMemFreePhysicalPages`).

use std::collections::HashMap;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use super::Handle;

/// `VICTORY_METAL_PHYS_LAZY`: whether sections are made lazily (`map`).
/// `use` (winmac's residency at the GPU's first use) is not in this build
/// and is taken as off, said once.
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| match std::env::var("VICTORY_METAL_PHYS_LAZY").as_deref() {
        Ok("map") => {
            tracing::info!(
                pages = pages(),
                from = least(),
                "VICTORY_METAL_PHYS_LAZY=map: large physical-page allocations in sections made resident when first mapped"
            );
            true
        }
        Ok("0" | "") | Err(_) => false,
        Ok(other) => {
            tracing::warn!(value = other, "VICTORY_METAL_PHYS_LAZY: only `map` is in this build; off");
            false
        }
    })
}

/// `VICTORY_METAL_PHYS_LAZY_PAGES`: a section's 64 KiB pages (512, 32 MiB).
pub fn pages() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| parse_count(std::env::var("VICTORY_METAL_PHYS_LAZY_PAGES").ok().as_deref(), 512))
}

/// `VICTORY_METAL_PHYS_LAZY_MIN`: the fewest pages an allocation is made of
/// lazy sections from (513: those past the buffer heaps' 32 MiB, which
/// without the switch are standalone buffers; smaller ones stay in the
/// heaps, resident, as they are without it).
pub fn least() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| parse_count(std::env::var("VICTORY_METAL_PHYS_LAZY_MIN").ok().as_deref(), 513))
}

fn parse_count(v: Option<&str>, default: usize) -> usize {
    v.and_then(|v| v.trim().parse::<usize>().ok()).filter(|&n| n > 0).unwrap_or(default)
}

/// Why a section was made resident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// XMem, before mapping a title view onto it.
    Mapped,
    /// `wrap_slice`, finding it still waiting: a way XMem did not see.
    Late,
}

/// A section's buffer made without residency.
pub struct Lazy {
    handle: Handle,
    len: usize,
    resident: AtomicBool,
    /// Its `resident` calls into the bridge (one at most).
    calls: AtomicU64,
    /// Held by the thread making it resident: a second one waits here and
    /// finds it resident, rather than going on before the commit.
    gate: Mutex<()>,
}

static SECTIONS: RwLock<Option<HashMap<Handle, Arc<Lazy>>>> = RwLock::new(None);
/// Live sections, for a lookup skipped while there are none.
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Made (count, bytes); resident (count, bytes) by [`Why`]; gone (count,
/// bytes, of them resident).
static MADE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static RESIDENT: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];
static GONE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// `resident` calls since the line before: count, ns, the longest; and the
/// threads that waited for another's.
static CALLS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The buffer `handle` of `len` bytes was made without residency.
pub(crate) fn made(handle: Handle, len: usize) -> Arc<Lazy> {
    let lazy = Arc::new(Lazy { handle, len, resident: AtomicBool::new(false), calls: AtomicU64::new(0), gate: Mutex::new(()) });
    SECTIONS.write().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(handle, lazy.clone());
    LIVE.fetch_add(1, Relaxed);
    MADE[0].fetch_add(1, Relaxed);
    MADE[1].fetch_add(len as u64, Relaxed);
    lazy
}

/// The section of `lazy` is gone (its buffer is buried after this).
pub(crate) fn gone(lazy: &Lazy) {
    if let Some(map) = SECTIONS.write().unwrap_or_else(|e| e.into_inner()).as_mut()
        && map.remove(&lazy.handle).is_some()
    {
        LIVE.fetch_sub(1, Relaxed);
    }
    GONE[0].fetch_add(1, Relaxed);
    GONE[1].fetch_add(lazy.len as u64, Relaxed);
    if lazy.resident.load(Relaxed) {
        GONE[2].fetch_add(lazy.len as u64, Relaxed);
    }
}

impl Lazy {
    /// Its calls into the bridge so far (tests: one at most).
    pub fn calls(&self) -> u64 {
        self.calls.load(Relaxed)
    }

    /// Whether it is resident.
    pub fn resident(&self) -> bool {
        self.resident.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Resident when this returns: the bridge is asked once a section, and a
    /// second thread waits for the first's commit. To be called holding no
    /// lock of ours (the commit takes milliseconds).
    pub fn resident_now(&self, why: Why) {
        if self.resident() {
            return;
        }
        let waited = self.gate.try_lock().is_err();
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if waited {
            CALLS[3].fetch_add(1, Relaxed);
        }
        if self.resident() {
            return;
        }
        let ns = super::metal().map_or(0, |m| m.resident(self.handle));
        self.calls.fetch_add(1, Relaxed);
        self.resident.store(true, std::sync::atomic::Ordering::Release);
        let k = why as usize;
        RESIDENT[k][0].fetch_add(1, Relaxed);
        RESIDENT[k][1].fetch_add(self.len as u64, Relaxed);
        CALLS[0].fetch_add(1, Relaxed);
        CALLS[1].fetch_add(ns, Relaxed);
        CALLS[2].fetch_max(ns, Relaxed);
        if why == Why::Late {
            static SAID: AtomicU64 = AtomicU64::new(0);
            if SAID.fetch_add(1, Relaxed) < 8 {
                tracing::warn!(
                    handle = self.handle,
                    len = self.len,
                    "VICTORY_METAL_PHYS_LAZY: a section was still not resident when a view of it entered the wraps"
                );
            }
        }
    }
}

/// `handle` is the buffer of a view entering the wraps: resident first if
/// it is a lazy section's still waiting (`memory::wrap_slice`).
pub(crate) fn resident_by_handle(handle: Handle) {
    if LIVE.load(Relaxed) == 0 {
        return;
    }
    let lazy = SECTIONS.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&handle).cloned());
    if let Some(lazy) = lazy {
        lazy.resident_now(Why::Late);
    }
}

/// Every 5 s while any were made (from `memory::reap`): the sections and
/// what was made resident, and the cost.
pub(crate) fn maybe_log() {
    if MADE[0].load(Relaxed) == 0 {
        return;
    }
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        if last.is_some_and(|t| t.elapsed().as_secs() < 5) {
            return;
        }
        *last = Some(Instant::now());
    }
    tracing::info!("{}", line());
}

fn line() -> String {
    let mib = |b: u64| b as f64 / 1048576.0;
    let (mut live, mut live_b, mut res, mut res_b) = (0u64, 0u64, 0u64, 0u64);
    if let Some(map) = SECTIONS.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        for s in map.values() {
            live += 1;
            live_b += s.len as u64;
            if s.resident() {
                res += 1;
                res_b += s.len as u64;
            }
        }
    }
    let r = |k: usize, i: usize| RESIDENT[k][i].load(Relaxed);
    let (n, ns, most, waited) = (
        CALLS[0].swap(0, Relaxed),
        CALLS[1].swap(0, Relaxed),
        CALLS[2].swap(0, Relaxed),
        CALLS[3].swap(0, Relaxed),
    );
    format!(
        "lazy sections (VICTORY_METAL_PHYS_LAZY=map, {} pages each): live {live} ({:.0} MiB), resident {res} ({:.0} MiB), \
         not yet {} ({:.0} MiB); made {} ({:.0} MiB) in all; made resident in all: by a view mapped {} ({:.0} MiB), \
         late (in wrap_slice) {} ({:.0} MiB); gone {} ({:.0} MiB, {:.0} of it resident); resident calls (5 s): {n}, \
         {:.1} ms in all, longest {:.1} ms; waited for another thread {waited}",
        pages(),
        mib(live_b),
        mib(res_b),
        live - res,
        mib(live_b - res_b),
        MADE[0].load(Relaxed),
        mib(MADE[1].load(Relaxed)),
        r(0, 0),
        mib(r(0, 1)),
        r(1, 0),
        mib(r(1, 1)),
        GONE[0].load(Relaxed),
        mib(GONE[1].load(Relaxed)),
        mib(GONE[2].load(Relaxed)),
        ns as f64 / 1e6,
        most as f64 / 1e6,
    )
}

/// Made resident in all, by [`Why`]: by a view mapped, late.
pub fn resident_counts() -> [u64; 2] {
    [RESIDENT[0][0].load(Relaxed), RESIDENT[1][0].load(Relaxed)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_read_with_their_defaults() {
        assert_eq!(parse_count(None, 512), 512);
        assert_eq!(parse_count(Some("16"), 512), 16);
        assert_eq!(parse_count(Some("0"), 512), 512);
        assert_eq!(parse_count(Some("x"), 513), 513);
    }
}
