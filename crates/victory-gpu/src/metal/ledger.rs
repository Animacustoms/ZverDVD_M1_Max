//! mac: `VICTORY_MEMORY_LEDGER=1` (off by default; log lines only, nothing
//! behaves otherwise): where the device's allocated memory and the process's
//! memory go, once a minute and at the device's peaks.
//!
//! The device line adds up what made the device's allocated size, so that
//! the parts meet it: the title's wraps, the title's physical-page sections
//! (the standalone buffers), the standalone textures, the three heap pools
//! (with the textures in them by kind, the kept mip textures of
//! `VICTORY_KEPT_MIPS_MB` among them, and the buffers by source), the mesh
//! pull ring, the bridge's scratch and helper buffers, the upscaler and the
//! frame generator; the pipelines as the device grew while they were made
//! (an estimate from the makings nothing else overlapped); what is left is
//! said as not accounted. The bridge counts its half (`ledger` in
//! tools/macos/metal-bridge.sh, [`super::bridge::LedgerArgs`]).
//!
//! The other lines: the wraps the GPU was never handed and that no page
//! table named, by the title's XMem kind; the sections' pages ever mapped
//! into a title view or written by DirectStorage (the most of them anything
//! can have touched) and, with `=2`, the pages that are not zero now (a read
//! of all of them, at most every 5 minutes, on this module's thread); the
//! ring's bytes taken between two presents; the pipeline archives' loading
//! (the device and the process before and after it); the process as the
//! kernel counts it (`TASK_VM_INFO`) with our own large CPU caches
//! ([`cpu_part`]); with the minute lines, every region of the address space
//! by kind (resident, dirtied, swapped out: whether the archives' files are
//! in memory).
//!
//! Everything is read on this module's own thread, once a second; the frame
//! only starts it ([`tick`]). What the creation paths count with the switch
//! on: a map entry a texture (its Metal size and kind), two bits a mapped or
//! written section page.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::Handle;
use super::bridge::ledger_words as lw;

/// 0 off; 1 the lines; 2 also the sections' pages that are not zero.
pub(crate) fn level() -> u8 {
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let level = parse_level(std::env::var("VICTORY_MEMORY_LEDGER").ok().as_deref());
        if level > 0 {
            tracing::info!(
                level,
                "VICTORY_MEMORY_LEDGER: the memory ledger lines once a minute and at the device's peaks (log only{})",
                if level > 1 { "; the sections' pages read for the ones not zero, at most every 5 minutes" } else { "" }
            );
        }
        level
    })
}

fn parse_level(value: Option<&str>) -> u8 {
    match value.map(str::trim) {
        None | Some("" | "0") => 0,
        Some("2") => 2,
        Some(_) => 1,
    }
}

pub fn on() -> bool {
    level() > 0
}

// ---------------------------------------------------------------------------
// Textures by kind.

/// What a texture is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TexKind {
    /// Not told (a promoted one's, a test's).
    Other = 0,
    /// The title's, read by shaders.
    Title = 1,
    /// The title's render targets and depth.
    Target = 2,
    /// A mip handle's (`crate::mips`), shown or kept.
    MipHandle = 3,
    /// A depth texture's integer twin (`MetalTexture::depth_twin`).
    DepthTwin = 4,
    /// The null descriptors' textures.
    Null = 5,
}

const TEX_KINDS: usize = 6;
const TEX_NAMES: [&str; TEX_KINDS] = ["other", "title", "targets", "mip handles", "depth twins", "nulls"];

/// Live textures and their bytes, by kind.
static TEX: [[AtomicU64; 2]; TEX_KINDS] = [const { [const { AtomicU64::new(0) }; 2] }; TEX_KINDS];
type Live = HashMap<Handle, (u64, TexKind), crate::fast_keys::Keys>;
static TEXTURES: Mutex<Option<Live>> = Mutex::new(None);

fn textures() -> std::sync::MutexGuard<'static, Option<Live>> {
    TEXTURES.lock().unwrap_or_else(|e| e.into_inner())
}

fn count(kind: TexKind, bytes: u64, add: bool) {
    let c = &TEX[kind as usize];
    if add {
        c[0].fetch_add(1, Relaxed);
        c[1].fetch_add(bytes, Relaxed);
    } else {
        c[0].fetch_sub(1, Relaxed);
        c[1].fetch_sub(bytes, Relaxed);
    }
}

/// The bridge made texture `handle` of `size` bytes (its `allocatedSize`).
pub(crate) fn texture_made(handle: Handle, size: u64) {
    if !on() || handle == 0 {
        return;
    }
    if let Some((was, kind)) = textures().get_or_insert_with(Default::default).insert(handle, (size, TexKind::Other)) {
        count(kind, was, false);
    }
    count(TexKind::Other, size, true);
}

/// Texture `handle` is of `kind`.
pub(crate) fn texture_kind(handle: Handle, kind: TexKind) {
    if !on() {
        return;
    }
    if let Some(e) = textures().as_mut().and_then(|m| m.get_mut(&handle))
        && e.1 != kind
    {
        count(e.1, e.0, false);
        count(kind, e.0, true);
        e.1 = kind;
    }
}

/// A handle let go (any object's: one not a texture is not in the map).
pub(crate) fn released(handle: Handle) {
    if !on() {
        return;
    }
    if let Some((size, kind)) = textures().as_mut().and_then(|m| m.remove(&handle)) {
        count(kind, size, false);
    }
}

// ---------------------------------------------------------------------------
// The title's physical-page sections.

/// The sections' page: the title's 64 KiB.
const PAGE: usize = 64 << 10;

/// One section (`crate::alias::MetalPhysicalHeap`): its bytes, and which of
/// its pages were ever mapped into a title view or written by DirectStorage.
pub(crate) struct Section {
    cpu: usize,
    len: usize,
    /// Seconds from the ledger's start.
    made: f64,
    /// The title's `XMemAllocatePhysicalPages`: its flags and the pages it
    /// asked for, and which call it was (from 1).
    flags: AtomicU64,
    asked: AtomicU64,
    call: AtomicU64,
    mapped: Box<[AtomicU64]>,
    written: Box<[AtomicU64]>,
    /// Pages not zero at the last read (`=2`), and when (seconds; 0: none).
    nonzero: AtomicU64,
    read_at: AtomicU64,
    alive: AtomicBool,
}

static SECTIONS: Mutex<Vec<Arc<Section>>> = Mutex::new(Vec::new());

fn start() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn bits(pages: usize) -> Box<[AtomicU64]> {
    (0..pages.div_ceil(64)).map(|_| AtomicU64::new(0)).collect()
}

/// Sets pages `[first, first + n)` of `pages` (none past them).
fn set(bits: &[AtomicU64], pages: usize, first: usize, n: usize) {
    for page in first..first.saturating_add(n).min(pages) {
        bits[page / 64].fetch_or(1 << (page % 64), Relaxed);
    }
}

impl Section {
    /// Bytes `[offset, offset + len)` were mapped into a title view.
    pub(crate) fn mapped(&self, offset: usize, len: usize) {
        set(&self.mapped, self.len / PAGE, offset / PAGE, len.div_ceil(PAGE));
    }

    /// Pages `[first, first + n)` were written by DirectStorage.
    pub(crate) fn written(&self, first: usize, n: usize) {
        set(&self.written, self.len / PAGE, first, n);
    }

    /// The title's call that asked for it.
    pub(crate) fn asked_by(&self, flags: u64, pages: usize, call: u64) {
        self.flags.store(flags, Relaxed);
        self.asked.store(pages as u64, Relaxed);
        self.call.store(call, Relaxed);
    }

    /// The section's buffer goes: its memory is not read again, and its
    /// record leaves the list (a reader holding it sees `alive` false; kept,
    /// the list grew by one for every allocation the title ever freed).
    pub(crate) fn gone(&self) {
        let mut sections = SECTIONS.lock().unwrap_or_else(|e| e.into_inner());
        self.alive.store(false, Relaxed);
        sections.retain(|s| !std::ptr::eq(Arc::as_ptr(s), self));
    }

    /// (pages, mapped, written, mapped or written, the highest page mapped or written + 1).
    fn pages(&self) -> [u64; 5] {
        let pages = self.len / PAGE;
        let (mut m, mut w, mut either, mut top) = (0u64, 0u64, 0u64, 0u64);
        for (i, (a, b)) in self.mapped.iter().zip(self.written.iter()).enumerate() {
            let (a, b) = (a.load(Relaxed), b.load(Relaxed));
            m += u64::from(a.count_ones());
            w += u64::from(b.count_ones());
            let e = a | b;
            either += u64::from(e.count_ones());
            if e != 0 {
                top = (i * 64 + 64 - e.leading_zeros() as usize) as u64;
            }
        }
        [pages as u64, m, w, either, top]
    }

    /// Of its pieces of `per` pages (the last may be short): how many, and
    /// how many hold a page ever mapped (what a section made resident at its
    /// first view, the memory levers' plan PHYS_LAZY `map`, would make so).
    fn pieces(&self, per: usize) -> [u64; 2] {
        let pages = self.len / PAGE;
        let mut touched = 0u64;
        for first in (0..pages).step_by(per) {
            let any = (first..(first + per).min(pages)).any(|p| self.mapped[p / 64].load(Relaxed) & (1 << (p % 64)) != 0);
            touched += u64::from(any);
        }
        [pages.div_ceil(per) as u64, touched]
    }

    /// Counts the pages not zero now (`=2`), of those ever mapped or written:
    /// the rest are zero as Metal made them (every write comes through a
    /// view or DirectStorage), and reading them could make them exist
    /// (`VICTORY_METAL_PHYS_LAZY`). In pieces of 64 MiB, the sections' lock
    /// taken for each (its going takes it, and its buffer outlives that by a
    /// few frames in the grave).
    fn read(&self) {
        const PIECE: usize = 1024;
        let words = PAGE / 8;
        let pages = self.len / PAGE;
        let mut nonzero = 0u64;
        let mut first = 0;
        while first < pages {
            let _sections = SECTIONS.lock().unwrap_or_else(|e| e.into_inner());
            if !self.alive.load(Relaxed) || self.cpu == 0 {
                return;
            }
            for page in first..(first + PIECE).min(pages) {
                let (word, bit) = (page / 64, 1u64 << (page % 64));
                if (self.mapped[word].load(Relaxed) | self.written[word].load(Relaxed)) & bit == 0 {
                    continue;
                }
                let at = (self.cpu + page * PAGE) as *mut u64;
                // SAFETY: the section's buffer is live (`alive`, under the lock
                // its going takes) and holds `len` bytes; plain loads of words
                // other threads may be writing (relaxed atomics, no tearing).
                let any = (0..words).any(|k| unsafe { AtomicU64::from_ptr(at.add(k)) }.load(Relaxed) != 0);
                nonzero += u64::from(any);
            }
            first += PIECE;
        }
        self.nonzero.store(nonzero, Relaxed);
        self.read_at.store(start().elapsed().as_secs().max(1), Relaxed);
    }
}

/// A section's buffer of `len` bytes at `cpu` was made: its record (none
/// with the switch off).
pub(crate) fn section_made(cpu: usize, len: usize) -> Option<Arc<Section>> {
    if !on() {
        return None;
    }
    let pages = len / PAGE;
    let s = Arc::new(Section {
        cpu,
        len,
        made: start().elapsed().as_secs_f64(),
        flags: AtomicU64::new(0),
        asked: AtomicU64::new(0),
        call: AtomicU64::new(0),
        mapped: bits(pages),
        written: bits(pages),
        nonzero: AtomicU64::new(0),
        read_at: AtomicU64::new(0),
        alive: AtomicBool::new(true),
    });
    SECTIONS.lock().unwrap_or_else(|e| e.into_inner()).push(s.clone());
    Some(s)
}

// ---------------------------------------------------------------------------
// Our CPU caches.

static CPU_PARTS: Mutex<Vec<(&'static str, fn() -> u64)>> = Mutex::new(Vec::new());

/// `name`'s bytes, as `bytes` gives them, in the process line (a crate
/// above this one tells of its caches; called on the ledger's thread).
pub fn cpu_part(name: &'static str, bytes: fn() -> u64) {
    let mut parts = CPU_PARTS.lock().unwrap_or_else(|e| e.into_inner());
    if !parts.iter().any(|(n, _)| *n == name) {
        parts.push((name, bytes));
    }
}

// ---------------------------------------------------------------------------
// The thread and its lines.

/// Once a frame (`super::memory::reap`): starts the ledger's thread.
pub(crate) fn tick() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    if !on() {
        return;
    }
    STARTED.call_once(|| {
        let _ = start();
        if let Err(e) = std::thread::Builder::new().name("victory-ledger".into()).spawn(run) {
            tracing::warn!(%e, "VICTORY_MEMORY_LEDGER: no thread for the ledger");
        }
    });
}

/// A line at a peak: the device past the most it held at a line before by
/// this much, and at most this often.
const PEAK_STEP: u64 = 128 << 20;
const PEAK_SPACE: Duration = Duration::from_secs(10);
/// The sections' read (`=2`), at most this often.
const READ_SPACE: Duration = Duration::from_secs(300);

/// The ring between lines: the most taken between two presents, the
/// presents and bytes summed; the most since the start.
#[derive(Default)]
struct Ring {
    most: u64,
    frames: u64,
    taken: u64,
    ever: u64,
}

impl Ring {
    /// A call's ring counters (the bridge starts them again with each).
    fn add(&mut self, w: &[u64; lw::WORDS]) {
        self.most = self.most.max(w[lw::RING_FRAME_MOST]);
        self.ever = self.ever.max(w[lw::RING_FRAME_MOST]);
        self.frames += w[lw::RING_FRAMES];
        self.taken += w[lw::RING_TAKEN];
    }
}

fn run() {
    let Some(m) = super::metal() else { return };
    let mut ring = Ring::default();
    let mut minute = 0u64;
    let mut high = 0u64;
    let mut last_peak: Option<Instant> = None;
    let mut last_read: Option<Instant> = None;
    let mut last_walk_ns = 0u64;
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let elapsed = start().elapsed();
        let due = elapsed >= Duration::from_secs(60 * (minute + 1));
        // Every second the light call (the device and the ring's counters,
        // no lock of the bridge's pools); the whole one only for a line.
        let light = m.ledger(lw::LIGHT);
        ring.add(&light.w);
        let device = light.w[lw::DEVICE];
        let peak = device > high + PEAK_STEP && last_peak.is_none_or(|t| t.elapsed() >= PEAK_SPACE);
        if !due && !peak {
            continue;
        }
        let walk = due && walk_due(elapsed.as_secs() / 60, last_walk_ns);
        let a = m.ledger(if walk { lw::WALK } else { lw::FULL });
        ring.add(&a.w);
        if walk {
            last_walk_ns = a.w[lw::REGION_NS];
        }
        if level() > 1 && due && last_read.is_none_or(|t| t.elapsed() >= READ_SPACE) {
            last_read = Some(Instant::now());
            let sections: Vec<Arc<Section>> = SECTIONS.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for s in sections {
                s.read();
            }
        }
        let when = if due {
            minute = elapsed.as_secs() / 60;
            format!("minute {minute}")
        } else {
            last_peak = Some(Instant::now());
            "a peak".to_owned()
        };
        high = high.max(device);
        for line in lines(&a.w, &when, elapsed.as_secs_f64(), &ring) {
            tracing::info!("{line}");
        }
        ring = Ring { ever: ring.ever, ..Ring::default() };
    }
}

/// Whether minute `minute`'s line walks the address space: minutes 1, 2
/// and 5, then every fifth; the second not if the first took more than 50
/// ms (the walk holds the task's map lock as it goes).
fn walk_due(minute: u64, last_ns: u64) -> bool {
    minute == 1 || (minute == 2 && last_ns <= 50_000_000) || (minute > 0 && minute.is_multiple_of(5))
}

fn gib(b: u64) -> f64 {
    b as f64 / (1u64 << 30) as f64
}

fn mib(b: u64) -> f64 {
    b as f64 / (1u64 << 20) as f64
}

/// The signed difference `b - a`, in MiB.
fn dmib(a: u64, b: u64) -> f64 {
    (b as f64 - a as f64) / (1u64 << 20) as f64
}

/// What the texture map holds by kind now: (count, bytes).
fn texture_kinds() -> [(u64, u64); TEX_KINDS] {
    std::array::from_fn(|i| (TEX[i][0].load(Relaxed), TEX[i][1].load(Relaxed)))
}

/// The lines for the bridge's words `w`, at `when` (`secs` from the start).
fn lines(w: &[u64; lw::WORDS], when: &str, secs: f64, ring: &Ring) -> Vec<String> {
    let mut out = Vec::new();
    let pipes_n = w[lw::PIPE_N];
    let samples = w[lw::PIPE_SAMPLES];
    // The pipelines' estimate: the mean of the clean makings, for all.
    let pipes = if samples > 0 { (w[lw::PIPE_BYTES] as f64 / samples as f64 * pipes_n as f64) as u64 } else { 0 };
    let heaps = w[lw::TEX_HEAPS] + w[lw::RT_HEAPS] + w[lw::BUF_HEAPS];
    // (And the placement heaps of the render targets' pool, `VICTORY_METAL_ALIAS_SHARE`: 0 without it.)
    let pool_heaps = super::poolheap::heaps_bytes();
    let ours = w[lw::RING] + w[lw::SCRATCH] + w[lw::HELPERS] + w[lw::UPSCALE] + w[lw::FG] + pool_heaps;
    let parts = w[lw::WRAPS] + w[lw::BUFFERS] + w[lw::TEXTURES] + heaps + ours + pipes;
    let device = w[lw::DEVICE];
    let tex = texture_kinds();
    let size_of = {
        let map = textures();
        let sizes: HashMap<Handle, u64, crate::fast_keys::Keys> =
            map.as_ref().map(|m| m.iter().map(|(&h, &(s, _))| (h, s)).collect()).unwrap_or_default();
        move |h: u64| sizes.get(&h).copied()
    };
    let mips = crate::mips::ledger_figures(&size_of);
    let sources = super::buffer_sources::live();
    let sections_bytes = sources.iter().find(|s| s.0 == "sections").map_or(0, |s| s.1);
    // The device line.
    let mut l = format!(
        "memory ledger ({when}, {secs:.0} s), device: allocated {:.2} GiB of {:.1} working set (residency set {:.2} in {}); \
         the parts {:.2}, not accounted {:+.2}: title wraps {:.2}; standalone buffers {:.2} (the title's sections {:.2}); \
         standalone textures {:.3}; tex heaps {} {:.2} (used {:.2}); rt heaps {} {:.2} (used {:.2}); buf heaps {} {:.2} \
         (used {:.2}); mesh pull ring {:.2}; scratch {:.3}; helpers {:.3}; upscaler {:.3} ({} made, {} measured); frame \
         generation {:.3}; pipelines {:.3} [estimate: {} made, {} measured, {:.0} KiB each]; render targets' pool heaps {:.3}",
        gib(device),
        gib(w[lw::WORKING_SET]),
        gib(w[lw::RESIDENT_SET]),
        w[lw::RESIDENT_SET_N],
        gib(parts),
        gib(device) - gib(parts),
        gib(w[lw::WRAPS]),
        gib(w[lw::BUFFERS]),
        gib(sections_bytes),
        gib(w[lw::TEXTURES]),
        w[lw::TEX_N],
        gib(w[lw::TEX_HEAPS]),
        gib(w[lw::TEX_USED]),
        w[lw::RT_N],
        gib(w[lw::RT_HEAPS]),
        gib(w[lw::RT_USED]),
        w[lw::BUF_N],
        gib(w[lw::BUF_HEAPS]),
        gib(w[lw::BUF_USED]),
        gib(w[lw::RING]),
        gib(w[lw::SCRATCH]),
        gib(w[lw::HELPERS]),
        gib(w[lw::UPSCALE]),
        w[lw::UPSCALE_N],
        w[lw::UPSCALE_CLEAN],
        gib(w[lw::FG]),
        gib(pipes),
        pipes_n,
        samples,
        if samples > 0 { w[lw::PIPE_BYTES] as f64 / samples as f64 / 1024.0 } else { 0.0 },
        gib(pool_heaps),
    );
    let tex_sum: u64 = tex.iter().map(|t| t.1).sum();
    let _ = write!(
        l,
        "; textures by kind {:.2} (heaps used and standalone {:.2}):",
        gib(tex_sum),
        gib(w[lw::TEX_USED] + w[lw::RT_USED] + w[lw::TEXTURES])
    );
    for (name, (n, b)) in TEX_NAMES.iter().zip(tex) {
        let _ = write!(l, " {name} {n} {:.3}", gib(b));
    }
    let _ = write!(
        l,
        "; of the mip handles' kept (VICTORY_KEPT_MIPS_MB, D1) {} {:.3} ({:.3} as their ceiling counts), shown {} {:.3}; \
         buffers by source (live, in the pool):",
        mips[0],
        gib(mips[2]),
        gib(mips[1]),
        mips[3],
        gib(mips[4]),
    );
    for (name, live, pooled) in &sources {
        let _ = write!(l, " {name} {:.3}/{:.3}", gib(*live), gib(*pooled));
    }
    out.push(l);
    // The wraps.
    out.push(super::memory::ledger_wraps_line(|at| crate::memory_kinds::kind_of(at)));
    // The sections.
    {
        let sections: Vec<Arc<Section>> = SECTIONS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut l = String::from("memory ledger, sections (the title's physical pages, 64 KiB each):");
        let mut all = [0u64; 4];
        let mut pieces = [0u64; 4];
        // By the title's call (`VICTORY_METAL_PHYS_LAZY` makes one call's
        // pages many sections): sections, bytes, pages [all, mapped, written,
        // either], pieces [32 MiB n, touched, 1 MiB n, touched], not zero
        // and the latest read.
        #[derive(Default)]
        struct Call {
            flags: u64,
            asked: u64,
            made: f64,
            sections: u64,
            bytes: u64,
            pages: [u64; 4],
            pieces: [u64; 4],
            nonzero: u64,
            read_at: u64,
        }
        let mut calls: std::collections::BTreeMap<u64, Call> = std::collections::BTreeMap::new();
        for s in sections.iter().filter(|s| s.alive.load(Relaxed)) {
            let p = s.pages();
            let (big, small) = (s.pieces(512), s.pieces(16));
            let c = calls.entry(s.call.load(Relaxed)).or_default();
            if c.sections == 0 {
                (c.flags, c.asked, c.made) = (s.flags.load(Relaxed), s.asked.load(Relaxed), s.made);
            }
            c.sections += 1;
            c.bytes += s.len as u64;
            for k in 0..4 {
                c.pages[k] += p[k];
                all[k] += p[k];
            }
            for (k, v) in [big[0], big[1], small[0], small[1]].into_iter().enumerate() {
                c.pieces[k] += v;
                pieces[k] += v;
            }
            c.nonzero += s.nonzero.load(Relaxed);
            c.read_at = c.read_at.max(s.read_at.load(Relaxed));
        }
        for (call, c) in &calls {
            let _ = write!(
                l,
                " call {call} {:.0} MiB in {} section{} (flags {:#x}, {} pages asked, at {:.1} s): pages ever mapped {} ({:.0} MiB), \
                 written by DirectStorage {} ({:.0} MiB), either {} ({:.0} MiB: the most touched); pieces with a page ever \
                 mapped: of 32 MiB {} of {}, of 1 MiB {} of {}{};",
                mib(c.bytes),
                c.sections,
                if c.sections == 1 { "" } else { "s" },
                c.flags,
                c.asked,
                c.made,
                c.pages[1],
                mib(c.pages[1] * PAGE as u64),
                c.pages[2],
                mib(c.pages[2] * PAGE as u64),
                c.pages[3],
                mib(c.pages[3] * PAGE as u64),
                c.pieces[1],
                c.pieces[0],
                c.pieces[3],
                c.pieces[2],
                if c.read_at > 0 {
                    format!(", not zero {} ({:.0} MiB) at {} s", c.nonzero, mib(c.nonzero * PAGE as u64), c.read_at)
                } else {
                    String::new()
                },
            );
        }
        let _ = write!(
            l,
            " all {} pages ({:.0} MiB): ever mapped {:.0} MiB, written by DirectStorage {:.0} MiB, either {:.0} MiB; pieces \
             with a page ever mapped: of 32 MiB {} of {} ({:.0} MiB), of 1 MiB {} of {} ({:.0} MiB)",
            all[0],
            mib(all[0] * PAGE as u64),
            mib(all[1] * PAGE as u64),
            mib(all[2] * PAGE as u64),
            mib(all[3] * PAGE as u64),
            pieces[1],
            pieces[0],
            pieces[1] as f64 * 32.0,
            pieces[3],
            pieces[2],
            pieces[3] as f64,
        );
        out.push(l);
    }
    // The ring.
    out.push(format!(
        "memory ledger, mesh pull ring: {:.0} MiB with its header; taken between two presents since the line before: most \
         {:.1} MiB, mean {:.1} MiB over {} presents; most since the start {:.1} MiB; the largest pass {:.1} MiB",
        mib(w[lw::RING]),
        mib(ring.most),
        if ring.frames > 0 { mib(ring.taken) / ring.frames as f64 } else { 0.0 },
        ring.frames,
        mib(ring.ever),
        mib(w[lw::RING_PASS_MOST]),
    ));
    // The pipelines and their archives (the moments around their loading are
    // taken with the switch on and a cache folder, `VICTORY_METAL_CACHE`).
    let (b, a) = (lw::BEFORE_ARCHIVES, lw::AFTER_ARCHIVES);
    let span = |k: usize| dmib(w[b + k], w[a + k]);
    let loading = if w[a + lw::S_WHEN_NS] == 0 {
        "no moments of their loading (no cache folder, or the switch off then)".to_owned()
    } else {
        format!(
            "in {:.2} s; across their loading: device {:+.1} MiB, footprint {:+.1}, resident {:+.1}, internal {:+.1}, \
             external {:+.1}, compressed {:+.1}; since then: footprint {:+.1} MiB, resident {:+.1}, external {:+.1}",
            (w[a + lw::S_WHEN_NS].saturating_sub(w[b + lw::S_WHEN_NS])) as f64 / 1e9,
            span(lw::S_DEVICE),
            span(lw::S_FOOTPRINT),
            span(lw::S_RESIDENT),
            span(lw::S_INTERNAL),
            span(lw::S_EXTERNAL),
            span(lw::S_COMPRESSED),
            dmib(w[a + lw::S_FOOTPRINT], w[lw::NOW + lw::S_FOOTPRINT]),
            dmib(w[a + lw::S_RESIDENT], w[lw::NOW + lw::S_RESIDENT]),
            dmib(w[a + lw::S_EXTERNAL], w[lw::NOW + lw::S_EXTERNAL]),
        )
    };
    out.push(format!(
        "memory ledger, pipelines: archives loaded {} files ({:.1} MB) {loading}; this run's archives {} ({:.1} MB); IR \
         cache entries {}; pipelines made {}",
        w[lw::ARCHIVES_N],
        w[lw::ARCHIVES_BYTES] as f64 / 1e6,
        w[lw::ARCHIVE_SEGMENTS],
        w[lw::ARCHIVE_RUN_BYTES] as f64 / 1e6,
        w[lw::IR_CACHE_N],
        pipes_n,
    ));
    // The process.
    {
        let n = |k: usize| w[lw::NOW + k];
        let d = lw::AT_DEVICE;
        let mut l = format!(
            "memory ledger, process: footprint {:.2} GiB (peak {:.2}), resident {:.2} (peak {:.2}), compressed {:.2}, \
             internal {:.2}, external {:.2}, graphics {:.2} (compressed {:.2}, outside the footprint {:.2}); swap-ins {}, \
             decompressions {}; at the device's making: {}; ours on the CPU:",
            gib(n(lw::S_FOOTPRINT)),
            gib(n(lw::S_FOOTPRINT_PEAK)),
            gib(n(lw::S_RESIDENT)),
            gib(n(lw::S_RESIDENT_PEAK)),
            gib(n(lw::S_COMPRESSED)),
            gib(n(lw::S_INTERNAL)),
            gib(n(lw::S_EXTERNAL)),
            gib(n(lw::S_GRAPHICS)),
            gib(n(lw::S_GRAPHICS_COMPRESSED)),
            gib(n(lw::S_GRAPHICS_NOFOOTPRINT)),
            n(lw::S_SWAPINS),
            n(lw::S_DECOMPRESSIONS),
            if w[d + lw::S_WHEN_NS] == 0 {
                "not taken (the switch off then)".to_owned()
            } else {
                format!("footprint {:.2}, resident {:.2}", gib(w[d + lw::S_FOOTPRINT]), gib(w[d + lw::S_RESIDENT]))
            },
        );
        let parts: Vec<(&'static str, fn() -> u64)> = CPU_PARTS.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for (name, bytes) in parts {
            let _ = write!(l, " {name} {:.1} MiB,", mib(bytes()));
        }
        let entries = textures().as_ref().map_or(0, HashMap::len);
        let _ = write!(
            l,
            " mip read buffers {} {:.1} MiB, textures known {} ({} in the texture map)",
            mips[5],
            mib(mips[6]),
            entries,
            super::texture::map_len(),
        );
        out.push(l);
    }
    // The regions, with the minute lines.
    if w[lw::REGION_N] > 0 {
        const KINDS: [&str; lw::REGION_KINDS] =
            ["pipeline archive files", "other files", "Metal's", "malloc's", "Rosetta's", "anonymous untagged", "other tags"];
        let mut l = format!(
            "memory ledger, regions ({} in {:.1} ms; resident/dirtied/swapped out of the size, GiB; a page two mappings \
             share counts in each):",
            w[lw::REGION_N],
            w[lw::REGION_NS] as f64 / 1e6
        );
        for (k, name) in KINDS.iter().enumerate() {
            let r = lw::REGIONS + 4 * k;
            let _ = write!(l, " {name} {:.2}/{:.2}/{:.2} of {:.2};", gib(w[r]), gib(w[r + 1]), gib(w[r + 2]), gib(w[r + 3]));
        }
        out.push(l);
    }
    out
}

/// [`lines`] for the bridge's tests (`super::tests`).
#[cfg(test)]
pub(crate) fn tests_lines(w: &[u64; lw::WORDS]) -> Vec<String> {
    lines(w, "a test", 0.0, &Ring::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_level_is_read_from_the_value() {
        assert_eq!(parse_level(None), 0);
        assert_eq!(parse_level(Some("0")), 0);
        assert_eq!(parse_level(Some(" ")), 0);
        assert_eq!(parse_level(Some("1")), 1);
        assert_eq!(parse_level(Some("2")), 2);
        assert_eq!(parse_level(Some("yes")), 1);
    }

    #[test]
    fn a_section_counts_its_pages_once_however_often_they_come() {
        let s = Section {
            cpu: 0,
            len: 200 * PAGE,
            made: 0.0,
            flags: AtomicU64::new(0),
            asked: AtomicU64::new(0),
            call: AtomicU64::new(0),
            mapped: bits(200),
            written: bits(200),
            nonzero: AtomicU64::new(0),
            read_at: AtomicU64::new(0),
            alive: AtomicBool::new(true),
        };
        s.mapped(0, 2 * PAGE);
        s.mapped(PAGE, 3 * PAGE);
        s.mapped(130 * PAGE, PAGE / 2);
        s.written(3, 2);
        s.written(150, 1);
        // Past the end: nothing.
        s.written(250, 4);
        // Mapped 0-3 and 130, written 3-4 and 150: either 0-4, 130, 150.
        assert_eq!(s.pages(), [200, 5, 3, 7, 151]);
        // Pieces of 16 pages: 0-15 and 128-143 hold mapped pages (written ones do not count).
        assert_eq!(s.pieces(16), [13, 2]);
        assert_eq!(s.pieces(512), [1, 1]);
    }

    /// The device line's parts and what is left meet the device's size.
    #[test]
    fn the_parts_and_what_is_left_make_the_device() {
        const G: u64 = 1 << 30;
        let mut w = [0u64; lw::WORDS];
        w[lw::DEVICE] = 10 * G;
        w[lw::WRAPS] = 4 * G;
        w[lw::BUFFERS] = 3 * G;
        w[lw::TEX_HEAPS] = G;
        w[lw::RING] = G / 2;
        // Pipelines: 4 made, 2 measured of 2 MiB in all: 4 MiB.
        w[lw::PIPE_N] = 4;
        w[lw::PIPE_SAMPLES] = 2;
        w[lw::PIPE_BYTES] = 2 << 20;
        let lines = lines(&w, "minute 1", 60.0, &Ring::default());
        let device = &lines[0];
        assert!(device.contains("allocated 10.00 GiB"), "{device}");
        // 8.5 GiB and 4 MiB of parts: 1.496 GiB left.
        assert!(device.contains("the parts 8.50, not accounted +1.50"), "{device}");
        assert!(device.contains("pipelines 0.004 [estimate: 4 made, 2 measured, 1024 KiB each]"), "{device}");
        // No walk asked for: no regions line.
        assert!(!lines.iter().any(|l| l.contains("regions (")));
    }

    #[test]
    fn the_word_layout_matches_the_bridge() {
        // tools/macos/metal-bridge.sh `_Static_assert`s the same.
        assert_eq!(lw::WORDS, 123);
        assert_eq!(lw::RING_PASS_MOST, 30);
        assert_eq!(lw::NOW, 37);
        assert_eq!(lw::REGIONS, 93);
    }
}
