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
//!
//! **`VICTORY_METAL_LAZY_WRAPS=cpu|large|cpu,large`** (off by default;
//! spec_memory_levers2.md, lever A): the same for the title's commits. A
//! commit is wrapped at once, as ever, so the page tables know it, but its
//! buffer is left out of the residency set until the GPU can reach it: a
//! lookup hands it to GPU work (`memory::Wrap::used`) or a page of it is
//! named in a page table (`pages`), the only ways a shader reaches title
//! memory. `cpu`: commits the title asked for as CPU-only (XMem flags & 3
//! = 1, or the protection's 0x800: the condition of florida's
//! `FDS_METAL_LAZY_CPU_WRAPS`, GPL-3.0, crates/fds-hle/src/modules/xmem.rs).
//! `large`: any commit of 64 MiB or more, wrapped as steps of 32 MiB, each
//! a buffer of its own (winmac's `WINMAC_METAL_LAZY_RESIDENCY`, GPL-3.0,
//! crates/winmac-gpu/src/metal/memory.rs, whose mechanism this is). A page
//! the title committed and never wrote is not wired then, so it does not
//! exist.
//!
//! **`VICTORY_METAL_ALIAS_LAZY=1`** (off by default; lever B of the same
//! spec): the physical allocation of the title's pool of render targets
//! (known by its count of pages, [`pool_allocation`]) is made of sections
//! of [`POOL_SECTION_PAGES`] pages, each a buffer left out of the residency
//! set not until a view of it is mapped, as `VICTORY_METAL_PHYS_LAZY=map`
//! has the others, but until the GPU can reach one, as a lazy wrap: the
//! title maps every page of the pool, and the pages under its render
//! targets no shader reads (the targets are textures on the card). After
//! winmac's `WINMAC_METAL_ALIAS_LAZY` (GPL-3.0,
//! crates/winmac-gpu/src/metal/poolheap.rs `lazy_section`, memory.rs).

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

/// Why a buffer was made resident.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// XMem, before mapping a title view onto it.
    Mapped,
    /// `wrap_slice`, finding it still waiting: a way XMem did not see.
    Late,
    /// A lookup handed it to GPU work (`memory::Wrap::used`).
    Lookup,
    /// A page of it was named in a page table (`pages`).
    PageTable,
}
const WHYS: usize = 4;

/// What a buffer made without residency is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A section of a physical allocation (`VICTORY_METAL_PHYS_LAZY`).
    Section,
    /// A commit the title asked for as CPU-only (`VICTORY_METAL_LAZY_WRAPS=cpu`).
    CpuWrap,
    /// A step of a large commit (`VICTORY_METAL_LAZY_WRAPS=large`).
    LargeStep,
    /// A section of the render targets' pool (`VICTORY_METAL_ALIAS_LAZY`):
    /// resident when the GPU can reach a view of it, not when one is mapped.
    PoolSection,
}

/// The pages of a section of the pool's allocation: 1 MiB, so that a buffer
/// the title has in the pool wires little beside itself (winmac's).
pub const POOL_SECTION_PAGES: usize = 16;

/// The pool's count of 64 KiB pages as a Series S and as a Series X, from
/// winmac's table for its build of the title [not confirmed for this one:
/// the "XMem physical allocation" lines say]; `VICTORY_METAL_ALIAS_LAZY_PAGES`
/// (decimal or 0x hex) names another count.
const POOL_PAGES: [usize; 2] = [0x1290, 0x2C60];

/// Whether an allocation of `pages` physical pages is the pool's and is to
/// be made of sections resident when the GPU reaches them
/// (`VICTORY_METAL_ALIAS_LAZY=1`).
pub fn pool_allocation(pages: usize) -> bool {
    match pool_switch() {
        None => false,
        Some(Some(named)) => pages == named,
        Some(None) => POOL_PAGES.contains(&pages),
    }
}

/// `VICTORY_METAL_ALIAS_LAZY`: off, or on with the count of pages named
/// (none: the table's).
fn pool_switch() -> Option<Option<usize>> {
    static ON: OnceLock<Option<Option<usize>>> = OnceLock::new();
    *ON.get_or_init(|| {
        if !std::env::var("VICTORY_METAL_ALIAS_LAZY").is_ok_and(|v| v.trim() == "1") {
            return None;
        }
        let named = parse_pages(std::env::var("VICTORY_METAL_ALIAS_LAZY_PAGES").ok().as_deref());
        tracing::info!(
            pages = ?named.map_or(POOL_PAGES.to_vec(), |n| vec![n]),
            "VICTORY_METAL_ALIAS_LAZY: the render targets' pool's physical pages in sections of 1 MiB, resident when the GPU reaches them"
        );
        Some(named)
    })
}

/// With `VICTORY_METAL_ALIAS_LAZY` on and no section of the pool made a
/// minute into the run: said once (no allocation had the pool's count of
/// pages, so the switch does nothing).
fn pool_not_found() {
    static START: OnceLock<Instant> = OnceLock::new();
    static SAID: AtomicBool = AtomicBool::new(false);
    let Some(named) = pool_switch() else { return };
    if POOL_MADE.load(Relaxed) != 0 || START.get_or_init(Instant::now).elapsed().as_secs() < 60 || SAID.swap(true, Relaxed) {
        return;
    }
    tracing::warn!(
        pages = ?named.map_or(POOL_PAGES.to_vec(), |n| vec![n]),
        "VICTORY_METAL_ALIAS_LAZY: no physical allocation of the pool's count of pages in the run's first minute: 0 sections of the pool made, the switch does nothing (the \"XMem physical allocation\" lines say the counts; VICTORY_METAL_ALIAS_LAZY_PAGES names one)"
    );
}

fn parse_pages(v: Option<&str>) -> Option<usize> {
    let v = v?.trim();
    let n = match v.strip_prefix("0x") {
        Some(hex) => usize::from_str_radix(hex, 16).ok()?,
        None => v.parse().ok()?,
    };
    (n > 0).then_some(n)
}

/// `VICTORY_METAL_LAZY_WRAPS`: (cpu, large).
pub fn wraps() -> (bool, bool) {
    static ON: OnceLock<(bool, bool)> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = parse_wraps(std::env::var("VICTORY_METAL_LAZY_WRAPS").ok().as_deref());
        if on.0 || on.1 {
            tracing::info!(
                cpu = on.0,
                large = on.1,
                "VICTORY_METAL_LAZY_WRAPS: the title's commits wrapped without residency until the GPU can reach them"
            );
        }
        on
    })
}

fn parse_wraps(v: Option<&str>) -> (bool, bool) {
    let mut on = (false, false);
    for word in v.unwrap_or("").split(',').map(str::trim) {
        match word {
            "cpu" => on.0 = true,
            "large" => on.1 = true,
            _ => {}
        }
    }
    on
}

/// A commit of this many bytes or more is wrapped as steps (`large`), and a
/// step's bytes.
pub(crate) const LARGE_MIN: usize = 64 << 20;
pub(crate) const LARGE_STEP: usize = 32 << 20;

/// Wraps made without residency (count, bytes) and gone (count, bytes, of
/// them resident), by kind (`CpuWrap`, `LargeStep`).
static WRAPS_MADE: [[AtomicU64; 2]; 2] = [const { [const { AtomicU64::new(0) }; 2] }; 2];
static WRAPS_GONE: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];

/// The wrap's buffer `handle` of `len` bytes was made without residency.
pub(crate) fn wrap_made(handle: Handle, len: usize, kind: Kind) -> Arc<Lazy> {
    let k = usize::from(kind == Kind::LargeStep);
    WRAPS_MADE[k][0].fetch_add(1, Relaxed);
    WRAPS_MADE[k][1].fetch_add(len as u64, Relaxed);
    Arc::new(Lazy { handle, len, kind, resident: AtomicBool::new(false), calls: AtomicU64::new(0), gate: Mutex::new(()) })
}

impl std::fmt::Debug for Lazy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Lazy({:?} {:#x}, {} bytes, resident {})", self.kind, self.handle, self.len, self.resident())
    }
}

impl Drop for Lazy {
    /// A wrap's goes with the wrap (a section's is counted by [`gone`]).
    fn drop(&mut self) {
        if self.is_wrap() {
            let g = &WRAPS_GONE[usize::from(self.kind == Kind::LargeStep)];
            g[0].fetch_add(1, Relaxed);
            g[1].fetch_add(self.len as u64, Relaxed);
            if self.resident.load(Relaxed) {
                g[2].fetch_add(self.len as u64, Relaxed);
            }
        }
    }
}

thread_local! {
    /// The buffers a lookup of this thread found still waiting, to be made
    /// resident once the lookup's locks are let go ([`settle`]).
    static PENDING: std::cell::RefCell<Vec<Arc<Lazy>>> = const { std::cell::RefCell::new(Vec::new()) };
}
/// Buffers queued by lookups and not settled yet (all threads): a lookup
/// with none skips the thread's list.
static QUEUED: AtomicUsize = AtomicUsize::new(0);

/// `lazy` was handed to GPU work under a lock of the wraps: it is resident
/// when the thread's lookup is over ([`settle`]). Nothing if it is already.
pub(crate) fn queue(lazy: &Arc<Lazy>) -> bool {
    if lazy.resident() {
        return false;
    }
    QUEUED.fetch_add(1, Relaxed);
    PENDING.with_borrow_mut(|p| p.push(lazy.clone()));
    true
}

/// After a lookup, with no lock of the wraps held: what it queued is
/// resident when this returns (the bridge's call takes milliseconds: not
/// under the wraps' lock, where every other lookup would wait for it).
#[inline]
pub(crate) fn settle() {
    if QUEUED.load(Relaxed) == 0 {
        return;
    }
    let queued = PENDING.with_borrow_mut(std::mem::take);
    if queued.is_empty() {
        return;
    }
    QUEUED.fetch_sub(queued.len(), Relaxed);
    for lazy in queued {
        lazy.resident_now(Why::Lookup);
    }
}

/// A buffer made without residency.
pub struct Lazy {
    handle: Handle,
    len: usize,
    kind: Kind,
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
/// Made (count, bytes); resident (count, bytes) by [`Why`], for sections
/// and for wraps; gone (count, bytes, of them resident).
static MADE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static RESIDENT: [[[AtomicU64; 2]; WHYS]; 2] = [const { [const { [const { AtomicU64::new(0) }; 2] }; WHYS] }; 2];
static GONE: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
/// `resident` calls since the line before: count, ns, the longest; and the
/// threads that waited for another's. For sections, and for wraps.
static CALLS: [[AtomicU64; 4]; 2] = [const { [const { AtomicU64::new(0) }; 4] }; 2];
/// The longest `resident` call (ns) since the start, by [`Why`]: one at a
/// page's naming is made under the page tables' lock (Timur's review, R3).
static LONGEST: [AtomicU64; WHYS] = [const { AtomicU64::new(0) }; WHYS];

/// The buffer `handle` of `len` bytes was made without residency.
pub(crate) fn made(handle: Handle, len: usize) -> Arc<Lazy> {
    made_as(handle, len, Kind::Section)
}

/// [`made`] for a section of the render targets' pool.
pub(crate) fn made_pool(handle: Handle, len: usize) -> Arc<Lazy> {
    POOL_LIVE.fetch_add(1, Relaxed);
    POOL_MADE.fetch_add(1, Relaxed);
    made_as(handle, len, Kind::PoolSection)
}

/// Live sections of the pool, for a lookup skipped while there are none;
/// and those made since the start.
static POOL_LIVE: AtomicUsize = AtomicUsize::new(0);
static POOL_MADE: AtomicU64 = AtomicU64::new(0);

fn made_as(handle: Handle, len: usize, kind: Kind) -> Arc<Lazy> {
    let lazy = Arc::new(Lazy { handle, len, kind, resident: AtomicBool::new(false), calls: AtomicU64::new(0), gate: Mutex::new(()) });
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
        if lazy.kind == Kind::PoolSection {
            POOL_LIVE.fetch_sub(1, Relaxed);
        }
    }
    GONE[0].fetch_add(1, Relaxed);
    GONE[1].fetch_add(lazy.len as u64, Relaxed);
    if lazy.resident.load(Relaxed) {
        GONE[2].fetch_add(lazy.len as u64, Relaxed);
    }
}

impl Lazy {
    /// A wrap's buffer (not a section's).
    fn is_wrap(&self) -> bool {
        matches!(self.kind, Kind::CpuWrap | Kind::LargeStep)
    }

    /// Whether it is a section to be made resident before a view of it is
    /// mapped (`VICTORY_METAL_PHYS_LAZY=map`), and still waits; the pool's
    /// wait for the GPU instead.
    pub fn waits_for_a_view(&self) -> bool {
        self.kind == Kind::Section && !self.resident()
    }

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
        let group = usize::from(self.is_wrap());
        let calls = &CALLS[group];
        let waited = self.gate.try_lock().is_err();
        let _gate = self.gate.lock().unwrap_or_else(|e| e.into_inner());
        if waited {
            calls[3].fetch_add(1, Relaxed);
        }
        if self.resident() {
            return;
        }
        let ns = super::metal().map_or(0, |m| m.resident(self.handle));
        self.calls.fetch_add(1, Relaxed);
        self.resident.store(true, std::sync::atomic::Ordering::Release);
        let k = why as usize;
        RESIDENT[group][k][0].fetch_add(1, Relaxed);
        RESIDENT[group][k][1].fetch_add(self.len as u64, Relaxed);
        calls[0].fetch_add(1, Relaxed);
        calls[1].fetch_add(ns, Relaxed);
        calls[2].fetch_max(ns, Relaxed);
        LONGEST[k].fetch_max(ns, Relaxed);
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
    // (A section of the pool waits for the GPU, not for a view: [`waiting_pool`].)
    if let Some(lazy) = lazy
        && lazy.kind == Kind::Section
    {
        lazy.resident_now(Why::Late);
    }
}

/// `handle` is the buffer of a view entering the wraps: the pool's section
/// it is of, if that still waits for the GPU (`VICTORY_METAL_ALIAS_LAZY`):
/// the view's wrap and its pages carry it, and make it resident when a
/// lookup hands the view to GPU work or a page of it is named.
pub(crate) fn waiting_pool(handle: Handle) -> Option<Arc<Lazy>> {
    if POOL_LIVE.load(Relaxed) == 0 {
        return None;
    }
    let lazy = SECTIONS.read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&handle).cloned())?;
    (lazy.kind == Kind::PoolSection && !lazy.resident()).then_some(lazy)
}

/// Every 5 s while any were made (from `memory::reap`): the sections and
/// what was made resident, and the cost.
pub(crate) fn maybe_log() {
    pool_not_found();
    let (sections, wraps) =
        (MADE[0].load(Relaxed) != 0, WRAPS_MADE[0][0].load(Relaxed) + WRAPS_MADE[1][0].load(Relaxed) != 0);
    if !sections && !wraps {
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
    if sections {
        tracing::info!("{}", line());
    }
    if wraps {
        tracing::info!("{}", wraps_line());
    }
}

/// "lazy wraps (...)": the commits wrapped without residency by kind, what
/// of them the GPU reached and how, and the calls' cost (the 5 s before).
fn wraps_line() -> String {
    let mib = |b: u64| b as f64 / 1048576.0;
    let made = |k: usize, i: usize| WRAPS_MADE[k][i].load(Relaxed);
    let gone = |k: usize, i: usize| WRAPS_GONE[k][i].load(Relaxed);
    let r = |why: Why, i: usize| RESIDENT[1][why as usize][i].load(Relaxed);
    let c = &CALLS[1];
    let (n, ns, most, waited) = (c[0].swap(0, Relaxed), c[1].swap(0, Relaxed), c[2].swap(0, Relaxed), c[3].swap(0, Relaxed));
    let kind = |k: usize, name: &str| {
        format!(
            "{name} made {} ({:.0} MiB), gone {} ({:.0} MiB, {:.0} of it resident)",
            made(k, 0),
            mib(made(k, 1)),
            gone(k, 0),
            mib(gone(k, 1)),
            mib(gone(k, 2)),
        )
    };
    format!(
        "lazy wraps (VICTORY_METAL_LAZY_WRAPS): {}; {}; made resident in all: by a lookup {} ({:.0} MiB), by a page \
         table {} ({:.0} MiB); resident calls (5 s): {n}, {:.1} ms in all, longest {:.1} ms; waited for another thread {waited}; \
         the longest call since the start (wraps and sections): by a lookup {:.1} ms, by a page table (under the tables' lock) {:.1} ms",
        kind(0, "CPU-only commits"),
        kind(1, "steps of large commits"),
        r(Why::Lookup, 0),
        mib(r(Why::Lookup, 1)),
        r(Why::PageTable, 0),
        mib(r(Why::PageTable, 1)),
        ns as f64 / 1e6,
        most as f64 / 1e6,
        LONGEST[Why::Lookup as usize].load(Relaxed) as f64 / 1e6,
        LONGEST[Why::PageTable as usize].load(Relaxed) as f64 / 1e6,
    )
}

/// For the memory ledger's wraps line: lazy wraps made and of them made
/// resident (count, bytes each), since the start.
pub(crate) fn wraps_figures() -> [u64; 4] {
    let resident = |i: usize| RESIDENT[1][Why::Lookup as usize][i].load(Relaxed) + RESIDENT[1][Why::PageTable as usize][i].load(Relaxed);
    [
        WRAPS_MADE[0][0].load(Relaxed) + WRAPS_MADE[1][0].load(Relaxed),
        WRAPS_MADE[0][1].load(Relaxed) + WRAPS_MADE[1][1].load(Relaxed),
        resident(0),
        resident(1),
    ]
}

fn line() -> String {
    let mib = |b: u64| b as f64 / 1048576.0;
    let (mut live, mut live_b, mut res, mut res_b) = (0u64, 0u64, 0u64, 0u64);
    // Of them the pool's (`VICTORY_METAL_ALIAS_LAZY`): live, bytes, resident, bytes.
    let mut pool = [0u64; 4];
    if let Some(map) = SECTIONS.read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        for s in map.values() {
            live += 1;
            live_b += s.len as u64;
            if s.resident() {
                res += 1;
                res_b += s.len as u64;
            }
            if s.kind == Kind::PoolSection {
                pool[0] += 1;
                pool[1] += s.len as u64;
                if s.resident() {
                    pool[2] += 1;
                    pool[3] += s.len as u64;
                }
            }
        }
    }
    let r = |k: usize, i: usize| RESIDENT[0][k][i].load(Relaxed);
    let of_pool = if pool[0] != 0 || r(Why::Lookup as usize, 0) + r(Why::PageTable as usize, 0) != 0 {
        format!(
            "; of them the render targets' pool's (VICTORY_METAL_ALIAS_LAZY, {POOL_SECTION_PAGES} pages each): made {}, live {} ({:.0} MiB), \
             resident {} ({:.0} MiB); made resident in all: by a lookup {} ({:.0} MiB), by a page table {} ({:.0} MiB); the \
             longest call since the start (sections and wraps): by a lookup {:.1} ms, by a page table (under the tables' lock) {:.1} ms",
            POOL_MADE.load(Relaxed),
            pool[0],
            mib(pool[1]),
            pool[2],
            mib(pool[3]),
            r(Why::Lookup as usize, 0),
            mib(r(Why::Lookup as usize, 1)),
            r(Why::PageTable as usize, 0),
            mib(r(Why::PageTable as usize, 1)),
            LONGEST[Why::Lookup as usize].load(Relaxed) as f64 / 1e6,
            LONGEST[Why::PageTable as usize].load(Relaxed) as f64 / 1e6,
        )
    } else {
        String::new()
    };
    let c = &CALLS[0];
    let (n, ns, most, waited) = (c[0].swap(0, Relaxed), c[1].swap(0, Relaxed), c[2].swap(0, Relaxed), c[3].swap(0, Relaxed));
    format!(
        "lazy sections (VICTORY_METAL_PHYS_LAZY=map, {} pages each): live {live} ({:.0} MiB), resident {res} ({:.0} MiB), \
         not yet {} ({:.0} MiB); made {} ({:.0} MiB) in all; made resident in all: by a view mapped {} ({:.0} MiB), \
         late (in wrap_slice) {} ({:.0} MiB); gone {} ({:.0} MiB, {:.0} of it resident); resident calls (5 s): {n}, \
         {:.1} ms in all, longest {:.1} ms; waited for another thread {waited}{of_pool}",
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
    [RESIDENT[0][0][0].load(Relaxed), RESIDENT[0][1][0].load(Relaxed)]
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

    #[test]
    fn the_lazy_wraps_switch_is_read() {
        assert_eq!(parse_wraps(None), (false, false));
        assert_eq!(parse_wraps(Some("1")), (false, false));
        assert_eq!(parse_wraps(Some("cpu")), (true, false));
        assert_eq!(parse_wraps(Some("large")), (false, true));
        assert_eq!(parse_wraps(Some(" cpu , large ")), (true, true));
    }

    #[test]
    fn the_pools_page_count_is_read() {
        assert_eq!(parse_pages(None), None);
        assert_eq!(parse_pages(Some("0x1290")), Some(0x1290));
        assert_eq!(parse_pages(Some(" 4752 ")), Some(4752));
        assert_eq!(parse_pages(Some("0")), None);
        assert_eq!(parse_pages(Some("pool")), None);
    }
}
