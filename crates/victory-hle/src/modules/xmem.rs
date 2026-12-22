//! `xmem.dll`: console memory, served from host memory. The GPU side works
//! from CPU addresses (unified memory), so memory types and bandwidth
//! classes change nothing here; what constrains addresses (alignment,
//! 2 MiB pages, address-bit limits) is honoured.
#![allow(non_snake_case)]
// Title code calls these through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::alloc::{Layout, alloc, dealloc};
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, RwLock};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_COMMITMENT_LIMIT, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MEM_ADDRESS_REQUIREMENTS, MEM_COMMIT, MEM_EXTENDED_PARAMETER,
    MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER, MEM_RESERVE,
    MEM_RESERVE_PLACEHOLDER, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile3,
    MemExtendedParameterAddressRequirements, PAGE_NOACCESS, PAGE_READWRITE, SEC_COMMIT,
    SEC_RESERVE, UnmapViewOfFile2, VirtualAlloc, VirtualAlloc2, VirtualFree, VirtualQueryEx,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetPerformanceInfo, K32GetProcessMemoryInfo, PERFORMANCE_INFORMATION,
    PROCESS_MEMORY_COUNTERS,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::core::BOOL;

use crate::{HleModule, hle_export};

const MIB: usize = 1 << 20;

/// Whether we run under Wine (its ntdll exports `wine_get_version`).
pub(crate) fn on_wine() -> bool {
    static WINE: LazyLock<bool> = LazyLock::new(|| {
        use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
        // SAFETY: plain lookups in ntdll, always loaded.
        unsafe {
            let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
            !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()).is_some()
        }
    });
    *WINE
}

/// Direct-mapped Metal physical reservations (`start -> end`): single committed
/// Wine regions where `XMemMapPhysicalPages` remaps `MetalPhysicalHeap` slices
/// directly via `mach_vm_remap` / `metal_detach_view` with zero wineserver
/// `MapViewOfFile3` / `UnmapViewOfFile2` churn.
static DIRECT_RESERVATIONS: RwLock<BTreeMap<usize, usize>> = RwLock::new(BTreeMap::new());

fn in_direct_reservation(base: usize, len: usize) -> bool {
    let Some(end) = base.checked_add(len) else { return false };
    let map = DIRECT_RESERVATIONS.read().unwrap_or_else(|e| e.into_inner());
    map.range(..=base).next_back().is_some_and(|(_, &r_end)| end <= r_end)
}

/// mac (`VICTORY_PAGER_ARENA`; from WinMac ab1d7f8, its
/// `is_direct_reservation`): whether `at` lies in a reservation made whole
/// for Metal buffers' pages to be shown in (as the title's own pager's
/// windows are): what the pager's arena must be for a step of its GPU half
/// to show a buffer of its own.
pub fn is_direct_reservation(at: usize) -> bool {
    in_direct_reservation(at, 1)
}

fn take_direct_reservation(base: usize) -> Option<usize> {
    DIRECT_RESERVATIONS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&base)
        .map(|end| end.saturating_sub(base))
}

/// mac: the host placeholder reservations of 64 KiB pages `XMemVirtualAlloc`
/// made (`start -> end`; not the direct Metal ones), so that
/// [`title_virtual_free`] can tell their release and, with
/// `VICTORY_XMEM_UNMAP_PLACEHOLDER=1`, take the physical-page views still in
/// one down as it does a direct reservation's: a view left in `views` holds
/// its section, and the section's Metal buffer, for ever.
static PLACEHOLDER_RESERVATIONS: RwLock<BTreeMap<usize, usize>> = RwLock::new(BTreeMap::new());

/// `VICTORY_XMEM_UNMAP_PLACEHOLDER=1` (off by default): see
/// [`PLACEHOLDER_RESERVATIONS`].
fn unmap_placeholder_on_free() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_XMEM_UNMAP_PLACEHOLDER").as_deref() == Ok("1"))
}

/// mac: the title's releases (`VirtualFree` with `MEM_RELEASE` and no size)
/// by path: a direct reservation, a placeholder reservation, anything else;
/// then the placeholder ones that still had physical-page views in them and
/// those views. Counted always (a few atomics a release); an `xmem releases`
/// line at a release, at most every 5 s.
static RELEASES: [AtomicUsize; 5] = [const { AtomicUsize::new(0) }; 5];
const RELEASE_DIRECT: usize = 0;
const RELEASE_PLACEHOLDER: usize = 1;
const RELEASE_OTHER: usize = 2;

fn note_release(path: usize, views: usize) {
    RELEASES[path].fetch_add(1, Ordering::Relaxed);
    if views > 0 {
        RELEASES[3].fetch_add(1, Ordering::Relaxed);
        RELEASES[4].fetch_add(views, Ordering::Relaxed);
    }
    static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.is_some_and(|t| t.elapsed().as_secs() < 5) {
        return;
    }
    *last = Some(std::time::Instant::now());
    let r: Vec<usize> = RELEASES.iter().map(|a| a.load(Ordering::Relaxed)).collect();
    tracing::info!(
        "xmem releases since the start: direct reservations {}, placeholder reservations {} ({} with physical-page \
         views still in them, {} views; taken down: {}), other {}",
        r[RELEASE_DIRECT],
        r[RELEASE_PLACEHOLDER],
        r[3],
        r[4],
        if unmap_placeholder_on_free() { "yes, VICTORY_XMEM_UNMAP_PLACEHOLDER=1" } else { "no" },
        r[RELEASE_OTHER],
    );
}

/// Standard memory the title has handed to the system.
static TRANSFERRED: AtomicUsize = AtomicUsize::new(0);

// Console additions to the host's flags.
/// 2 MiB pages; the host reads this bit as large pages, which need a
/// privilege.
const PAGES_2M: u32 = 0x2000_0000;
/// With `PAGES_2M`: 64 KiB pages; the host reads it as AWE memory.
const PAGES_64K_BIT: u32 = 0x40_0000;
const PAGES_64K: u32 = PAGES_2M | PAGES_64K_BIT;
/// The host's protection constants and `PAGE_GUARD`. Above them the console
/// adds GPU access bits (0x800-0x40000). Write-combining and uncached are
/// dropped too: our GPU side reads this memory through the CPU.
const HOST_PROTECTION: u32 = 0x1ff;
/// XMem flags of memory both processors reach: all of ours.
const GRAPHICS: u64 = 3;
/// XMem flag bit of 32-bit graphics memory.
const ADDRESS_32BIT: u64 = 4;
/// The host's write watching (not in windows-sys' memory module).
const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// The addresses XMem `flags` allow, first and last: the low 4 GiB for
/// 32-bit memory; else from 4 GiB (kept for 32-bit requests, which the
/// title's big pools would otherwise crowd out) up to 46 down to 40 bits
/// from the field at bit 12, or 40 bits without one: the console keeps
/// title memory there, and its ray-tracing structures must be (Grand Theft
/// Auto VI's BVH builder refuses one above; the title asks for its GPU heap
/// with no field). Decision 0001.
fn address_range(flags: u64) -> (usize, usize) {
    let bits = match (flags & ADDRESS_32BIT, flags >> 12 & 7) {
        (0, 0) => 40,
        (0, field) => 47 - field,
        _ => return (0, u32::MAX as usize),
    };
    (1 << 32, (1 << bits) - 1)
}

pub extern "system" fn XMemVirtualAlloc(
    base: *mut c_void,
    size: usize,
    kind: u32,
    flags: u64,
    protect: u32,
) -> *mut c_void {
    let (lowest, highest) = address_range(flags);
    // mac: the protection as the title asked, before the console bits go.
    let asked = protect;
    // mac: and the kind (for the reservations' log line below).
    let asked_kind = kind;
    let mut requirements = MEM_ADDRESS_REQUIREMENTS {
        LowestStartingAddress: lowest as *mut c_void,
        HighestEndingAddress: highest as *mut c_void,
        Alignment: if kind & (PAGES_2M | PAGES_64K_BIT) == PAGES_2M {
            2 * MIB
        } else {
            0
        },
    };
    let mut protect = match protect & HOST_PROTECTION {
        0 => PAGE_NOACCESS,
        p => p,
    };
    // A reservation of 64 KiB pages takes physical pages later
    // (`XMemMapPhysicalPages`); on the host only a placeholder can.
    // shortcut: committing part of such a reservation later would fail
    // (Grand Theft Auto VI's 23 calls never do); replace that part of the
    // placeholder then.
    let placeholder = kind & PAGES_64K == PAGES_64K && kind & MEM_COMMIT == 0;
    if placeholder {
        if kind & MEM_REPLACE_PLACEHOLDER != 0 {
            // Part of a placeholder the title split: it stays one.
            return base;
        }
        protect = PAGE_NOACCESS;
    }
    let mut kind = kind & !(PAGES_2M | PAGES_64K_BIT);
    let mut direct_metal = false;
    if placeholder {
        if base.is_null() && victory_gpu::metal_physical_heaps() {
            // Direct-mapped Metal physical reservation: one committed region in
            // Wine, remapped per slice via `mach_vm_remap` with no wineserver views.
            kind |= MEM_RESERVE | MEM_COMMIT;
            protect = PAGE_READWRITE;
            direct_metal = true;
        } else {
            kind |= MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
        }
    }
    let mut parameter = MEM_EXTENDED_PARAMETER::default();
    parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
    parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
    // Address requirements apply to reservations at an address of our choice.
    let constrained = base.is_null();
    if constrained {
        kind |= MEM_RESERVE;
        // The GPU side copies only the pages the title wrote since its last
        // copy (`victory_gpu`, decision 0007); placeholders cannot be
        // watched (their physical-page views are copied whole). Nor is
        // anything under Rosetta, where Wine's watch faults on first writes
        // Rosetta cannot resume (`victory_gpu::fault_tracking`).
        if !placeholder && kind & MEM_RESERVE_PLACEHOLDER == 0 && victory_gpu::fault_tracking() {
            kind |= MEM_WRITE_WATCH;
        }
    }
    // SAFETY: the title's own arguments, cleaned of console bits; the
    // parameter points at `requirements`, which outlives the call.
    let allocate = |parameter: &mut MEM_EXTENDED_PARAMETER, k: u32, p: u32| unsafe {
        VirtualAlloc2(
            GetCurrentProcess(),
            base,
            size,
            k,
            p,
            if constrained {
                parameter
            } else {
                std::ptr::null_mut()
            },
            constrained.into(),
        )
    };
    // Zero-copy buffers (`VICTORY_ALIAS_BUFFERS`): what of a commit at a
    // given address was not committed before it.
    let aliasing = victory_gpu::alias_buffers();
    let before = (aliasing && !base.is_null() && kind & MEM_COMMIT != 0)
        .then(|| victory_gpu::alias_uncommitted(base as usize, size));
    let mut at = allocate(&mut parameter, kind, protect);
    // If Wine refused a direct committed reservation (e.g. commit limit), fall
    // back seamlessly to a regular placeholder reservation.
    if at.is_null() && direct_metal {
        direct_metal = false;
        kind = (kind & !MEM_COMMIT) | MEM_RESERVE | MEM_RESERVE_PLACEHOLDER;
        protect = PAGE_NOACCESS;
        at = allocate(&mut parameter, kind, protect);
    }
    // A 32-bit request that found no room below 4 GiB: the guards there
    // make way for it.
    if at.is_null() && constrained && highest < FOUR_GIB {
        at = low_guards::retry(size, || allocate(&mut parameter, kind, protect));
    }
    if at.is_null() {
        let error = std::io::Error::last_os_error();
        if kind & MEM_COMMIT != 0 {
            commit_refused(size, "virtual memory", error);
        } else {
            tracing::warn!(
                size,
                kind = format_args!("{kind:#x}"),
                flags = format_args!("{flags:#x}"),
                %error,
                "XMemVirtualAlloc refused"
            );
        }
    }
    if !at.is_null() && direct_metal {
        DIRECT_RESERVATIONS
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(at as usize, (at as usize).saturating_add(size));
        victory_gpu::metal_physical_reserved(at as usize, size);
    }
    if !at.is_null() && placeholder && !direct_metal && kind & MEM_RESERVE_PLACEHOLDER != 0 {
        PLACEHOLDER_RESERVATIONS
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(at as usize, (at as usize).saturating_add(size));
    }
    if !at.is_null() && !placeholder && kind & MEM_COMMIT != 0 && kind & MEM_RESERVE_PLACEHOLDER == 0 {
        // mac (`VICTORY_METAL_LAZY_WRAPS=cpu`; nothing differs without it):
        // whether the title asked for CPU-only memory, as florida's
        // `FDS_METAL_LAZY_CPU_WRAPS` tells it (GPL-3.0,
        // crates/fds-hle/src/modules/xmem.rs): XMem flags bits 0-1 of 1
        // (3 is graphics), or the console protection's 0x800 alone of its
        // bits 11-18 (no access for graphics).
        let cpu_only = cpu_only_commit(flags, asked);
        victory_gpu::title_memory_committed_with(at as usize, size, cpu_only);
    }
    if !at.is_null() && aliasing {
        let eligible = kind & MEM_COMMIT != 0
            && kind & MEM_RESERVE_PLACEHOLDER == 0
            && protect == PAGE_READWRITE
            && (at as usize).is_multiple_of(PAGE)
            && size >= PAGE
            && size.is_multiple_of(PAGE);
        victory_gpu::alias_committed(at as usize, size, base.is_null(), eligible, before.as_deref());
    }
    // mac: stage 2's counts (`notes/alias-physical-design.md`, I0;
    // `VICTORY_ALIAS_PHYSICAL` set): the reservations physical pages are
    // mapped into, and their sizes.
    if placeholder && !at.is_null() && victory_gpu::physical_counts() {
        victory_gpu::physical_reserved(at as usize, size);
        // mac: stage 2's GPU side (`=gpu`): the reservation's pieces.
        if victory_gpu::physical_gpu_mode() {
            victory_gpu::alias_physical_reserved(at as usize, size);
        }
    }
    // The native Metal bridge (`VICTORY_METAL=1`): a buffer over each
    // read-write commit of whole pages (docs/metal/DECISIONS.md D9).
    if !at.is_null()
        && kind & MEM_COMMIT != 0
        && kind & MEM_RESERVE_PLACEHOLDER == 0
        && protect == PAGE_READWRITE
        && (at as usize).is_multiple_of(PAGE)
        && size >= PAGE
        && size.is_multiple_of(PAGE)
        && victory_gpu::native_metal_on()
    {
        victory_gpu::native_private_committed(at as usize, size);
    }
    if base.is_null() {
        tracing::debug!(
            size,
            kind = format_args!("{kind:#x}"),
            flags = format_args!("{flags:#x}"),
            at = format_args!("{at:p}"),
            "XMemVirtualAlloc"
        );
    }
    // mac: `VICTORY_MEMORY_KINDS` (one load without it).
    // (And with `VICTORY_MEMORY_LEDGER`, for its wraps line.)
    if !at.is_null() && (victory_gpu::memory_kinds() || victory_gpu::ledger_on()) {
        victory_gpu::memory_kind_region(at as usize, size, asked, flags);
    }
    // mac (`VICTORY_METAL_ALIAS_SHARE`; one load without it): the
    // reservation of the title's pool of render targets, and what another
    // reservation takes of its addresses (`victory_gpu`'s `metal::poolheap`).
    if !at.is_null() {
        victory_gpu::alias_pool_reservation(at as usize, size, asked_kind, flags, asked, !base.is_null());
    }
    // mac (log only; the memory levers' plan step 0): each reservation of
    // 64 KiB pages with its arguments as the title gave them, to tell the
    // title's pool of render targets by them (a neighbouring port knows it
    // by kind 0x20402000, flags 0x23, protection 0x2404). A handful a run;
    // the first 64 are said.
    if placeholder {
        static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
            tracing::info!(
                "XMem reservation of 64 KiB pages: {} pages ({} MiB), kind {asked_kind:#x}, flags {flags:#x}, protection {asked:#x}, {} at {at:p}",
                size / PAGE,
                size >> 20,
                if base.is_null() { "placed by us" } else { "at the title's address" },
            );
        }
    }
    at
}

/// mac (`VICTORY_METAL_LAZY_WRAPS=cpu`): whether a commit with XMem `flags`
/// and the title's `protect` asks for memory the GPU does not use.
fn cpu_only_commit(flags: u64, protect: u32) -> bool {
    flags & 3 == 1 || protect & 0x7_F800 == 0x0800
}

/// `MEMORY_BASIC_INFORMATION` (the console's first 0x30 bytes are the
/// same), then the XMem flags and tag.
#[repr(C)]
pub struct BasicInformation {
    host: MEMORY_BASIC_INFORMATION,
    flags: u64,
    tag_code: u32,
    tag: [u8; 4],
}

// shortcut: every committed page reports graphics memory and no tag, since
// all of it is GPU-reachable here (Grand Theft Auto VI's BVH builder, the
// only caller, wants graphics memory); remember the flags of
// `XMemVirtualAlloc` regions if a title tells CPU-only memory apart.
pub extern "system" fn XMemVirtualQuery(
    process: HANDLE,
    address: *const c_void,
    out: *mut BasicInformation,
) -> BOOL {
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: the title passes room for the whole structure; the host
    // fails on a null one.
    unsafe {
        if VirtualQueryEx(process, address, out.cast(), size) == 0 {
            return 0;
        }
        let info = &mut *out;
        if in_direct_reservation(address as usize, 1)
            && key_at(&physical_as(table_lock::QUERY), address as usize).is_none()
        {
            info.host.State = MEM_RESERVE;
            info.host.Protect = PAGE_NOACCESS;
        }
        info.flags = if info.host.State == MEM_COMMIT {
            GRAPHICS
        } else {
            0
        };
        info.tag_code = 0;
        info.tag = [0; 4];
    }
    1
}

// `XMemAlloc` attributes: alignment as log2 (5 bits at 24, 4 bytes and up
// from 2), then the memory type, then bit 33: a 32-bit address.
const ALIGNMENT_SHIFT: u64 = 24;
const ALLOC_32BIT: u64 = 1 << 33;
/// Our block header: the block's size and alignment, just below the
/// pointer handed out.
const HEADER: usize = 2 * size_of::<usize>();

fn layout(size: usize, attributes: u64) -> Option<Layout> {
    // An alignment of at least 16 leaves room for the header.
    let align = 1usize << (attributes >> ALIGNMENT_SHIFT & 0x1f).max(4);
    Layout::from_size_align(size.checked_add(align)?, align).ok()
}

type AllocRoutine = extern "system" fn(usize, u64) -> *mut c_void;
type FreeRoutine = extern "system" fn(*mut c_void, u64);

/// The allocation and free routines the title's exe exports as
/// `__XMemAllocationHooks__` (Grand Theft Auto VI does): `XMemAlloc` and
/// `XMemFree` call them, for the title's own calls and its middleware's;
/// the `…Default` exports do not.
fn hooks() -> [usize; 2] {
    static AT: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let at = match AT.get() {
        Some(&at) => at,
        // Looked up once the title is mapped, which is before it runs.
        None => match crate::runtime::main_image() {
            Some(base) => *AT.get_or_init(|| {
                use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
                // SAFETY: a mapped image and a NUL-terminated name.
                let at = unsafe {
                    GetProcAddress(base as _, c"__XMemAllocationHooks__".as_ptr().cast())
                }
                .map_or(0, |f| f as usize);
                tracing::info!(found = at != 0, "xmem allocation hooks");
                at
            }),
            None => 0,
        },
    };
    if at == 0 {
        return [0; 2];
    }
    // SAFETY: the export is two routine pointers.
    unsafe { (at as *const [usize; 2]).read() }
}

/// The title's general allocator, for middleware too: its hook if it has
/// one, else [`XMemAllocDefault`].
pub extern "system" fn XMemAlloc(size: usize, attributes: u64) -> *mut c_void {
    match hooks()[0] {
        0 => XMemAllocDefault(size, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let alloc: AllocRoutine = unsafe { std::mem::transmute(hook) };
            alloc(size, attributes)
        }
    }
}

/// See [`XMemAlloc`].
pub extern "system" fn XMemFree(address: *mut c_void, attributes: u64) {
    match hooks()[1] {
        0 => XMemFreeDefault(address, attributes),
        hook => {
            // SAFETY: the title's own routine of this type.
            let free: FreeRoutine = unsafe { std::mem::transmute(hook) };
            free(address, attributes)
        }
    }
}

/// The system allocator behind [`XMemAlloc`].
pub extern "system" fn XMemAllocDefault(size: usize, attributes: u64) -> *mut c_void {
    if attributes & ALLOC_32BIT != 0 {
        return XMemVirtualAlloc(
            std::ptr::null_mut(),
            size,
            MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | ADDRESS_32BIT,
            PAGE_READWRITE,
        );
    }
    let Some(layout) = layout(size, attributes) else {
        return std::ptr::null_mut();
    };
    // shortcut: the host heap's addresses lie above 2^40, unlike the
    // console's; nothing seen builds ray-tracing structures in this memory
    // (Grand Theft Auto VI uses its GPU heap). Sub-allocate from a
    // reservation below 2^40 if one does.
    // SAFETY: the layout has a non-zero size.
    let block = unsafe { alloc(layout) };
    if block.is_null() {
        tracing::warn!(size, "XMemAllocDefault: the host heap is out of memory");
        return block.cast();
    }
    // SAFETY: the block holds the alignment (at least the header) and then
    // `size` bytes.
    unsafe {
        let user = block.add(layout.align());
        user.sub(HEADER)
            .cast::<[usize; 2]>()
            .write([layout.size(), layout.align()]);
        user.cast()
    }
}

/// Frees what [`XMemAllocDefault`] returned, given the same attributes.
pub extern "system" fn XMemFreeDefault(address: *mut c_void, attributes: u64) {
    if address.is_null() {
        return;
    }
    // SAFETY: the address came from `XMemAlloc` with these attributes: a
    // whole reservation, or a header-prefixed block.
    unsafe {
        if attributes & ALLOC_32BIT != 0 {
            if victory_gpu::alias_buffers() {
                victory_gpu::unalias_region(address as usize);
            }
            victory_gpu::native_private_released(address as usize);
            victory_gpu::metal_memory_unmapping(address as usize, 0);
            VirtualFree(address, 0, MEM_RELEASE);
            return;
        }
        let user = address.cast::<u8>();
        let [size, align] = user.sub(HEADER).cast::<[usize; 2]>().read();
        dealloc(
            user.sub(align),
            Layout::from_size_align_unchecked(size, align),
        );
    }
}

/// A retail console has no tools memory.
pub extern "system" fn XMemIsToolsMemAvailable() -> BOOL {
    0
}

// Physical pages: on the console, 64 KiB frames a title maps into its own
// reservations, at more than one address if it likes. Here each allocation
// is a pagefile-backed section, its pages are 64 KiB slices of it, and a
// mapping is a view of consecutive slices in place of a host placeholder.

const PAGE: usize = 64 << 10;
/// Whether the Wine address-space hints are on (`VICTORY_WINE_ADDR=1`, off by
/// default until measured): the 2.75 GiB low-address slack and own section
/// views above 2 TiB, for an unpatched Wine.
pub(crate) fn wine_addr_hints() -> bool {
    static ON: LazyLock<bool> = LazyLock::new(|| {
        on_wine() && std::env::var_os("VICTORY_WINE_ADDR").is_some_and(|v| v == "1")
    });
    *ON
}

/// Minimum starting address for our own whole-section and fallback views under
/// Wine (`2 TiB`): above the title's 40-bit address space (`< 1 TiB`) and
/// above Metal's `~1 TiB` host GPU heaps on macOS, so an unpatched Wine's
/// `try_map_free_area` does not step 64 KiB at a time across `< 4 GiB` or
/// gigabytes of host mappings while holding `virtual_mutex`.
const OWN_VIEW_FLOOR: usize = 2 << 40;

/// Maps `[offset, offset + size)` of `section` writable for our own CPU writes
/// (DirectStorage destinations), starting at or above [`OWN_VIEW_FLOOR`] under
/// Wine and falling back to [`MapViewOfFile`] if the host refuses the hint.
unsafe fn map_own_view(section: HANDLE, offset: u64, size: usize) -> MEMORY_MAPPED_VIEW_ADDRESS {
    use windows_sys::Win32::System::Memory::{FILE_MAP_WRITE, MapViewOfFile};
    if wine_addr_hints() {
        let mut requirements = MEM_ADDRESS_REQUIREMENTS {
            LowestStartingAddress: OWN_VIEW_FLOOR as *mut c_void,
            HighestEndingAddress: std::ptr::null_mut(),
            Alignment: 0,
        };
        let mut parameter = MEM_EXTENDED_PARAMETER::default();
        parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
        parameter.Anonymous2.Pointer = (&raw mut requirements).cast();
        // SAFETY: caller owns `section`; `parameter` points at `requirements`,
        // which outlives the call.
        let view = unsafe {
            MapViewOfFile3(
                section,
                GetCurrentProcess(),
                std::ptr::null(),
                offset,
                size,
                0,
                PAGE_READWRITE,
                &mut parameter,
                1,
            )
        };
        if !view.Value.is_null() {
            return view;
        }
    }
    // SAFETY: caller owns `section`.
    unsafe {
        MapViewOfFile(
            section,
            FILE_MAP_WRITE,
            (offset >> 32) as u32,
            offset as u32,
            size,
        )
    }
}

struct Section {
    handle: HANDLE,
    size: usize,
    /// Optional shared CPU/GPU backing. The file still supplies Wine's
    /// placeholder-view metadata.
    ///
    /// mac: in every build, with `VICTORY_ALIAS_PHYSICAL=cpu`
    /// (`victory_gpu::physical_heap`); every title view of the section's
    /// pages is remapped onto it ([`map`]), and [`Section::whole`] is it.
    shared: Option<victory_gpu::PhysicalHeap>,
    /// Optional shared Metal backing (`VICTORY_GPU=metal`).
    metal: Option<victory_gpu::MetalPhysicalHeap>,
    /// Our own view of the whole section, mapped the first time a
    /// DirectStorage request writes its pages and kept while the section
    /// lives (0: it could not be mapped). A view per request cost a map
    /// and an unmap, and under Wine each holds the process's one
    /// virtual-memory lock across a wineserver request: every page fault
    /// and protection change on other threads waits for it (#50).
    whole: OnceLock<usize>,
}

// SAFETY: a section handle may be used from any thread, and the view is
// plain memory.
unsafe impl Send for Section {}
// SAFETY: as above.
unsafe impl Sync for Section {}

impl Section {
    /// The address of our view of the whole section, mapped the first time;
    /// `None` if the host would not map it.
    fn whole(&self) -> Option<usize> {
        if let Some(shared) = &self.shared {
            return Some(shared.cpu_address());
        }
        if let Some(metal) = &self.metal {
            return Some(metal.cpu_address());
        }
        let at = *self.whole.get_or_init(|| {
            // SAFETY: our section; the view is ours until the section drops.
            unsafe { map_own_view(self.handle, 0, self.size) }.Value as usize
        });
        (at != 0).then_some(at)
    }
}

impl Drop for Section {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        // mac: stage 2's counts.
        if victory_gpu::physical_counts() {
            victory_gpu::physical_section(self.size, -1);
        }
        // Before the whole view goes: the native Metal buffer over it.
        victory_gpu::native_section_dropped(self as *const Section as usize);
        if let Some(&at) = self.whole.get()
            && at != 0
        {
            // SAFETY: our view of the section; nothing borrows it any more
            // (views of it hold the section).
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: at as *mut c_void,
                })
            };
        }
        // SAFETY: our handle; views keep the section alive on their own.
        unsafe { CloseHandle(self.handle) };
    }
}

/// Where a page lives, or what a view starts with: a section and a page
/// index in it.
#[derive(Clone)]
struct Slice {
    section: Arc<Section>,
    index: usize,
}

#[derive(Default)]
struct Physical {
    next_page: usize,
    pages: HashMap<usize, Slice>,
    /// Mapped views by address: their length and what they show.
    views: BTreeMap<usize, (usize, Slice)>,
    /// Where each slice (section, page index) is mapped: the addresses of
    /// its page in every view showing it (the GPU side's change tracking
    /// follows writes through one view to the others,
    /// `victory_gpu::title_memory_aliased`).
    shown: HashMap<(usize, usize), Vec<usize>>,
    /// Once numbers are given again: the free ones from [`FIRST_PAGE`] to
    /// [`PAGE_LIMIT`], as runs (start to end, apart and not touching),
    /// kept up as pages are given and freed so that giving one never sorts
    /// every live number under this lock. `None` until then; from then on
    /// they hold [`Physical::next_page`]'s numbers too, so it gives none.
    free: Option<BTreeMap<usize, usize>>,
    /// Metal serial that must complete before an unmapped physical slice
    /// `(section_ptr, page_index)` is remapped or overwritten by DirectStorage.
    unmapped_until: HashMap<(usize, usize), u64>,
}

/// The first page number given out; 0 stays unused.
const FIRST_PAGE: usize = 0x10_0000;
/// Numbers from here on do not survive the title's 21-bit `number >> 4`
/// ([`FRAMES`]).
const PAGE_LIMIT: usize = 1 << 25;

impl Physical {
    /// The first of `n` numbers, [`FRAMES`] apart, for new pages: after the
    /// last one given while they fit the title's 21 bits (as before), then
    /// the lowest run of `n` freed ones. `None` if there is no such run.
    fn take(&mut self, n: usize) -> Option<usize> {
        let len = n.checked_mul(FRAMES)?;
        let end = self.next_page.checked_add(len);
        if let Some(end) = end.filter(|&end| end <= PAGE_LIMIT) {
            let first = self.next_page;
            self.next_page = end;
            return Some(first);
        }
        if self.free.is_none() {
            tracing::info!("page numbers reach the title's 21 bits: freed ones are given again");
            // Once: the live numbers sorted, for the runs between them.
            let mut used: Vec<usize> = self.pages.keys().copied().collect();
            used.sort_unstable();
            self.free = Some(free_runs(used));
            // The runs hold every number now, the top ones too: giving any
            // out here as well gave the same numbers twice.
            self.next_page = PAGE_LIMIT;
        }
        take_run(self.free.as_mut()?, len)
    }

    /// Forgets page `number`; once numbers are given again, it is free.
    fn free(&mut self, number: usize) {
        if let Some(slice) = self.pages.remove(&number) {
            self.unmapped_until.remove(&slice.key(0));
            if let Some(free) = &mut self.free {
                free_number(free, number);
            }
        }
    }
}

/// The runs (start to end) from [`FIRST_PAGE`] to [`PAGE_LIMIT`] with no
/// number in `used` (sorted, multiples of [`FRAMES`] apart).
fn free_runs(used: impl IntoIterator<Item = usize>) -> BTreeMap<usize, usize> {
    let mut runs = BTreeMap::new();
    let mut start = FIRST_PAGE;
    for at in used.into_iter().chain([PAGE_LIMIT]) {
        if at > start {
            runs.insert(start, at);
        }
        start = start.max(at.saturating_add(FRAMES));
    }
    runs
}

/// The lowest run of `len` (a multiple of [`FRAMES`]) free numbers, taken
/// out of `free`: the start of the first run that long.
fn take_run(free: &mut BTreeMap<usize, usize>, len: usize) -> Option<usize> {
    let (&start, &end) = free.iter().find(|(start, end)| *end - *start >= len)?;
    free.remove(&start);
    if end - start > len {
        free.insert(start + len, end);
    }
    Some(start)
}

/// Puts `number` back into `free`, joined with the runs it touches.
fn free_number(free: &mut BTreeMap<usize, usize>, number: usize) {
    let (mut start, mut end) = (number, number + FRAMES);
    if let Some((&s, &e)) = free.range(..=number).next_back()
        && e >= number
    {
        if e >= end {
            return; // already free
        }
        free.remove(&s);
        start = s;
    }
    if let Some(e) = free.remove(&end) {
        end = e;
    }
    free.insert(start, end);
}

/// The lowest `start` from [`FIRST_PAGE`] where `len` (a multiple of
/// [`FRAMES`]) numbers up to [`PAGE_LIMIT`] are all outside `used`
/// (sorted): what [`Physical::take`] did before keeping [`Physical::free`],
/// the tests' reference.
#[cfg(test)]
fn free_run(used: impl IntoIterator<Item = usize>, len: usize) -> Option<usize> {
    let mut start = FIRST_PAGE;
    for at in used.into_iter().chain([PAGE_LIMIT]) {
        if at.checked_sub(start).is_some_and(|gap| gap >= len) {
            return Some(start);
        }
        start = start.max(at.checked_add(FRAMES)?);
    }
    None
}

impl Slice {
    /// The key of page `k` of the slices from this one on in `shown`.
    fn key(&self, k: usize) -> (usize, usize) {
        (Arc::as_ptr(&self.section) as usize, self.index + k)
    }
}

/// Every address of a title view showing a page that title memory at
/// `[at, at + len)` shows, except the page's own address: pushed to `out`
/// as (page address, other address). Tests read `shown` back with it; the
/// GPU side's change tracking (`victory_gpu::watch`) marks writes there too.
#[cfg(test)]
fn aliases(at: usize, len: usize, out: &mut Vec<(usize, usize)>) {
    let physical = physical();
    let end = at.saturating_add(len);
    let first = physical
        .views
        .range(..=at)
        .next_back()
        .filter(|(base, (size, _))| *base + size > at)
        .map(|(base, _)| *base);
    let starts = first.into_iter().chain(physical.views.range(at.saturating_add(1)..end).map(|(b, _)| *b));
    for base in starts.collect::<Vec<_>>() {
        let (size, slice) = &physical.views[&base];
        let (from, to) = (at.max(base), end.min(base + size));
        for page in (from / PAGE..to.div_ceil(PAGE)).map(|p| p * PAGE) {
            let k = (page - base) / PAGE;
            if let Some(addresses) = physical.shown.get(&slice.key(k)) {
                out.extend(addresses.iter().filter(|&&a| a != page).map(|&a| (page, a)));
            }
        }
    }
}

/// The addresses of title views showing `pages` (page numbers): writes into
/// them through our own views must be reported there.
fn shown_at(pages: &[usize]) -> Vec<usize> {
    let physical = physical_as(table_lock::READS);
    pages
        .iter()
        .filter_map(|p| physical.pages.get(p))
        .filter_map(|slice| physical.shown.get(&slice.key(0)))
        .flatten()
        .copied()
        .collect()
}

/// Reports writes into physical pages through our own views at every title
/// view showing them (DirectStorage's page destinations).
fn report_written(shown: &[usize]) {
    for &page in shown {
        #[cfg(test)]
        REPORTED.with(|r| r.borrow_mut().push(page));
        drop(victory_gpu::kernel_will_write(page, PAGE));
    }
}

#[cfg(test)]
thread_local! {
    /// The title addresses this thread's writes into physical pages reported.
    static REPORTED: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

static PHYSICAL: LazyLock<Mutex<Physical>> = LazyLock::new(|| {
    // mac (`VICTORY_METAL_ALIAS_SHARE`): the layout of the render targets'
    // pool asks what pages are mapped where ([`mapped_pages`]).
    victory_gpu::alias_pool_pages_from(mapped_pages);
    Mutex::new(Physical {
        // Page numbers are opaque to titles; 0 stays unused.
        next_page: FIRST_PAGE,
        ..Default::default()
    })
});

/// mac (`VICTORY_METAL_ALIAS_SHARE`, `victory_gpu`'s `metal::poolheap`):
/// each 64 KiB page of `[from, to)` a view shows now, as its address and
/// the physical page it shows, named by its section and its place there.
/// `false`, with nothing listed, while a mapping call holds the table: the
/// asker holds locks of `victory_gpu`'s that such a call takes after this
/// one, and does not wait for it. (After winmac's, GPL-3.0,
/// crates/winmac-hle/src/modules/xmem.rs.)
fn mapped_pages(from: usize, to: usize, out: &mut Vec<(usize, [usize; 2])>) -> bool {
    let physical = match PHYSICAL.try_lock() {
        Ok(physical) => physical,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return false,
    };
    let first = physical
        .views
        .range(..=from)
        .next_back()
        .filter(|(base, (len, _))| **base + *len > from)
        .map_or(from, |(&base, _)| base);
    for (&base, (len, slice)) in physical.views.range(first..to) {
        let section = Arc::as_ptr(&slice.section) as usize;
        let mut at = if base < from { base + (from - base).next_multiple_of(PAGE) } else { base };
        while at < (base + len).min(to) {
            out.push((at, [section, slice.index + (at - base) / PAGE]));
            at += PAGE;
        }
    }
    true
}

/// The tables' lock held. mac (`VICTORY_XMEM_STATS=1`, [`table_lock`]):
/// with what took it and when, where that is counted (`mark`).
struct Held {
    guard: std::mem::ManuallyDrop<MutexGuard<'static, Physical>>,
    mark: Option<table_lock::Mark>,
}

impl std::ops::Deref for Held {
    type Target = Physical;
    fn deref(&self) -> &Physical {
        &self.guard
    }
}

impl std::ops::DerefMut for Held {
    fn deref_mut(&mut self) -> &mut Physical {
        &mut self.guard
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let line = self.mark.take().and_then(table_lock::let_go);
        // SAFETY: dropped here once and never used after (the lock is let go before the line is said).
        unsafe { std::mem::ManuallyDrop::drop(&mut self.guard) };
        if let Some(line) = line {
            tracing::info!("{line}");
        }
    }
}

fn physical() -> Held {
    physical_as(table_lock::OTHER)
}

/// The tables' lock, taken for `who` (a kind of [`table_lock`]; counted
/// only with `VICTORY_XMEM_STATS=1`).
fn physical_as(who: usize) -> Held {
    // mac (`VICTORY_XMEM_STATS=1`; a thread-local load without it): the wait, for a page mapping's line.
    let span = victory_gpu::map_time::start();
    let tables: &'static Mutex<Physical> = &PHYSICAL;
    let (guard, mark) = table_lock::take(tables, who);
    victory_gpu::map_time::stop(span, victory_gpu::map_time::Part::PageTable);
    Held { guard: std::mem::ManuallyDrop::new(guard), mark }
}

/// `count` is in and out (pages wanted, pages given); all or nothing here.
pub extern "system" fn XMemAllocatePhysicalPages(
    flags: u64,
    count: *mut usize,
    pages: *mut usize,
) -> BOOL {
    if count.is_null() || pages.is_null() {
        return 0;
    }
    // SAFETY: checked non-null.
    let n = unsafe { *count };
    let Some(size) = n.checked_mul(PAGE).filter(|&s| s > 0) else {
        return 0;
    };
    // mac: the "buffer sources" line's count of the title's allocations.
    victory_gpu::note_physical_allocation(n);
    if victory_gpu::metal_physical_heaps() {
        // mac (`VICTORY_METAL_PHYS_LAZY=map`): a large allocation in sections
        // of `phys_lazy_pages` pages made resident when first mapped.
        let lazy = victory_gpu::phys_lazy_on() && n >= victory_gpu::phys_lazy_least();
        // mac (`VICTORY_METAL_ALIAS_LAZY=1`): the pool of render targets in
        // sections of 1 MiB resident when the GPU reaches them, whatever
        // `VICTORY_METAL_PHYS_LAZY` says of the rest.
        let pool = victory_gpu::alias_lazy_pool(n);
        let limit = if pool {
            victory_gpu::alias_lazy_section_pages
        } else if lazy {
            victory_gpu::phys_lazy_pages()
        } else {
            n
        };
        let Some(sections) = allocate_sections(n, limit, |pages| {
            let size = pages * PAGE;
            let metal_heap = if pool {
                victory_gpu::MetalPhysicalHeap::new_lazy_pool(size)?
            } else if lazy {
                victory_gpu::MetalPhysicalHeap::new_lazy(size)?
            } else {
                victory_gpu::MetalPhysicalHeap::new(size)?
            };
            // SAFETY: plain section creation; file supplies Wine's placeholder metadata.
            let handle = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    std::ptr::null(),
                    PAGE_READWRITE | if on_wine() { SEC_COMMIT } else { SEC_RESERVE },
                    (size as u64 >> 32) as u32,
                    size as u32,
                    std::ptr::null(),
                )
            };
            (!handle.is_null()).then(|| {
                Arc::new(Section {
                    handle,
                    size,
                    shared: None,
                    metal: Some(metal_heap),
                    whole: OnceLock::new(),
                })
            })
        }) else {
            tracing::warn!(n, "XMemAllocatePhysicalPages could not allocate Metal backing");
            // SAFETY: checked non-null.
            unsafe { count.write(0) };
            return 0;
        };
        tracing::debug!(
            n,
            flags = format_args!("{flags:#x}"),
            "XMemAllocatePhysicalPages"
        );
        // mac (log only; the memory levers' plan step 0): the title's large
        // physical allocations (a handful a run), to tell its render
        // targets' pool by its pages.
        if n >= 256 {
            static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 64 {
                tracing::info!("XMem physical allocation: {n} pages ({n:#x}, {} MiB), flags {flags:#x}", (n * PAGE) >> 20);
            }
        }
        // mac: `VICTORY_MEMORY_LEDGER`'s sections line (log only).
        if victory_gpu::ledger_on() {
            static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            for (_, section) in &sections {
                if let Some(metal) = &section.metal {
                    metal.ledger_asked(flags, n, call);
                }
            }
        }
        let mut physical = physical_as(table_lock::PAGES);
        let Some(first) = physical.take(n) else {
            drop(physical);
            tracing::warn!(n, "XMemAllocatePhysicalPages: out of page numbers");
            // SAFETY: checked non-null.
            unsafe { count.write(0) };
            return 0;
        };
        let mut page = 0;
        for (length, section) in sections {
            for index in 0..length {
                let slice = Slice {
                    section: section.clone(),
                    index,
                };
                let number = first + page * FRAMES;
                physical.pages.insert(number, slice);
                // SAFETY: the title passes room for all `n` page numbers.
                unsafe { pages.add(page).write(number) };
                page += 1;
            }
        }
        return 1;
    }
    // A pagefile-backed section of `size` bytes, its pages committed when
    // first mapped or written (`commit`): Grand Theft Auto VI asks for 6.1
    // GiB at once, which a busy host often cannot commit (error 1450).
    // SAFETY: plain section creation.
    let handle = unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            std::ptr::null(),
            // Under Wine a committed section is a sparse file, free until
            // touched, and committing a reserved one page by page costs a
            // wineserver request each that scans every range committed so
            // far: commit it whole there.
            PAGE_READWRITE | if on_wine() { SEC_COMMIT } else { SEC_RESERVE },
            (size as u64 >> 32) as u32,
            size as u32,
            std::ptr::null(),
        )
    };
    if handle.is_null() {
        let error = std::io::Error::last_os_error();
        tracing::warn!(n, %error, "XMemAllocatePhysicalPages failed");
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
        return 0;
    }
    tracing::debug!(
        n,
        flags = format_args!("{flags:#x}"),
        "XMemAllocatePhysicalPages"
    );
    let section = Arc::new(Section {
        handle,
        size,
        shared: victory_gpu::physical_heap(size),
        metal: None,
        whole: OnceLock::new(),
    });
    // mac: stage 2's counts.
    if victory_gpu::physical_counts() {
        victory_gpu::physical_section(size, 1);
    }
    // The native Metal bridge (`VICTORY_METAL=1`, docs/metal/): one buffer
    // over our view of the whole section, which title views resolve to.
    if victory_gpu::native_metal_on()
        && let Some(whole) = section.whole()
    {
        victory_gpu::native_section_made(Arc::as_ptr(&section) as usize, whole, size);
    }
    let mut physical = physical_as(table_lock::PAGES);
    let Some(first) = physical.take(n) else {
        drop(physical);
        // The title keeps 21 bits of a number (`FRAMES`).
        tracing::warn!(n, "XMemAllocatePhysicalPages: out of page numbers");
        // SAFETY: checked non-null. The section goes with `section`.
        unsafe { count.write(0) };
        return 0;
    };
    for index in 0..n {
        let slice = Slice {
            section: section.clone(),
            index,
        };
        let number = first + index * FRAMES;
        physical.pages.insert(number, slice);
        // SAFETY: the title passes room for `n` page numbers.
        unsafe { pages.add(index).write(number) };
    }
    1
}

/// Splits a physical-page allocation across multiple Metal heaps if a single
/// allocation exceeds Metal's maximum buffer length, or into sections of at
/// most `limit` pages (`VICTORY_METAL_PHYS_LAZY`; `n` otherwise).
fn allocate_sections<T>(n: usize, limit: usize, mut make: impl FnMut(usize) -> Option<T>) -> Option<Vec<(usize, T)>> {
    let mut left = n;
    let mut limit = limit.clamp(1, n.max(1));
    let mut sections = Vec::new();
    while left != 0 {
        let size = left.min(limit);
        if let Some(section) = make(size) {
            sections.push((size, section));
            left -= size;
        } else if size > 1 {
            limit = size.div_ceil(2);
        } else {
            return None;
        }
    }
    Some(sections)
}

/// Page numbers count 4 KiB frames, so a 64 KiB page's is a multiple of
/// 16: Grand Theft Auto VI keeps them as 21-bit `number >> 4` and rebuilds
/// them with `<< 4` (128 GiB of pages at most).
const FRAMES: usize = PAGE >> 12;

/// How many of `pages` are no allocated page (diagnostics: a DirectStorage
/// destination that could not be written).
pub(crate) fn unknown_pages(pages: &[usize]) -> usize {
    let physical = physical();
    pages.iter().filter(|p| !physical.pages.contains_key(p)).count()
}

/// Pages still mapped stay readable through their views until unmapped.
pub extern "system" fn XMemFreePhysicalPages(n: usize, pages: *const usize) -> BOOL {
    if pages.is_null() {
        return 0;
    }
    let mut physical = physical_as(table_lock::PAGES);
    for i in 0..n {
        // SAFETY: the title passes `n` page numbers.
        physical.free(unsafe { *pages.add(i) });
    }
    1
}

/// Consecutive slices of one section, committed and writable: through our
/// view of the whole section, or through a view of their own if the host
/// would not map all of it, unmapped when dropped.
struct View {
    at: usize,
    len: usize,
    /// The view this maps for itself, if any.
    own: Option<MEMORY_MAPPED_VIEW_ADDRESS>,
    /// Keeps the section, and with it the whole view, while this lives.
    _section: Arc<Section>,
}

impl View {
    /// `n` slices from `slice` on.
    fn map(slice: &Slice, n: usize) -> Option<View> {
        let (offset, len) = ((slice.index * PAGE) as u64, n * PAGE);
        let section = slice.section.clone();
        if let Some(whole) = section.whole() {
            let at = whole + offset as usize;
            return commit(at, len).then_some(View {
                at,
                len,
                own: None,
                _section: section,
            });
        }
        // SAFETY: slices of a section we own; the view is ours until dropped.
        let own = unsafe { map_own_view(section.handle, offset, len) };
        if own.Value.is_null() {
            return None;
        }
        let view = View {
            at: own.Value as usize,
            len,
            own: Some(own),
            _section: section,
        };
        commit(view.at, len).then_some(view)
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the view holds `len` committed read-write bytes, ours
        // alone while `self` lives (other views of the slices only alias
        // them, as the console's do).
        unsafe { std::slice::from_raw_parts_mut(self.at as *mut u8, self.len) }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        if let Some(own) = self.own {
            // SAFETY: the view this mapped.
            unsafe { UnmapViewOfFile(own) };
        }
    }
}

/// The pages behind bytes `[offset, offset + len)` of `pages` (64 KiB
/// each), as runs of consecutive slices of one section: each run's first
/// slice and its length in pages. One look at the page table, which the
/// title's own mapping calls share with every DirectStorage worker. `None`
/// if a page is unknown or `pages` ends early.
fn runs(pages: &[usize], offset: usize, len: usize) -> Option<Vec<(Slice, usize)>> {
    let end = offset.checked_add(len)?;
    let pages = pages.get(offset / PAGE..end.div_ceil(PAGE))?;
    let mut wait_serial = 0u64;
    let runs = {
        let mut physical = physical_as(table_lock::READS);
        let mut runs: Vec<(Slice, usize)> = Vec::new();
        for page in pages {
            let slice = physical.pages.get(page)?.clone();
            if let Some(s) = physical.unmapped_until.remove(&slice.key(0)) {
                wait_serial = wait_serial.max(s);
            }
            // mac: `VICTORY_MEMORY_LEDGER`: a page DirectStorage writes (both
            // callers write).
            if let Some(metal) = &slice.section.metal {
                metal.ledger_written(slice.index, 1);
            }
            match runs.last_mut() {
                Some((first, n))
                    if Arc::ptr_eq(&first.section, &slice.section)
                        && slice.index == first.index + *n =>
                {
                    *n += 1;
                }
                _ => runs.push((slice, 1)),
            }
        }
        runs
    };
    if wait_serial != 0 {
        victory_gpu::metal_wait_serial(wait_serial);
    }
    Some(runs)
}

/// Copies `data` into physical pages, from `offset` bytes into the first,
/// whether or not they are mapped anywhere (DirectStorage destinations).
/// Through each section's whole view ([`View`]), one run of consecutive
/// pages at a time. False if a page is unknown or the host fails.
pub(crate) fn write_physical(pages: &[usize], offset: usize, data: &[u8]) -> bool {
    let Some(runs) = runs(pages, offset, data.len()) else {
        return false;
    };
    let (mut within, mut done) = (offset % PAGE, 0);
    for (slice, n) in &runs {
        let Some(mut view) = View::map(slice, *n) else {
            return false;
        };
        let k = (n * PAGE - within).min(data.len() - done);
        view.bytes()[within..within + k].copy_from_slice(&data[done..done + k]);
        (within, done) = (0, done + k);
    }
    // Where the pages show once written (see `PageWindow`).
    report_written(&shown_at(pages.get(offset / PAGE..(offset + data.len()).div_ceil(PAGE)).unwrap_or(&[])));
    true
}

/// Bytes `[offset, offset + len)` of physical pages, writable in place
/// until dropped: DirectStorage decodes into it instead of a buffer it
/// would then copy.
pub(crate) struct PageWindow {
    view: View,
    within: usize,
    len: usize,
    /// The pages (page numbers) the bytes reach: the title views showing
    /// them when the window is done are told. Looked up then, not when the
    /// window opens: a decode takes milliseconds, and the title may map a
    /// page at another address meanwhile (its GPU heap); a copy that took
    /// the page there before the bytes landed would never hear of them. An
    /// address that stops showing a page meanwhile was told by the unmap.
    pages: Vec<usize>,
}

impl Drop for PageWindow {
    fn drop(&mut self) {
        report_written(&shown_at(&self.pages));
    }
}

impl PageWindow {
    pub(crate) fn bytes(&mut self) -> &mut [u8] {
        let (within, len) = (self.within, self.len);
        &mut self.view.bytes()[within..within + len]
    }
}

/// A window on bytes `[offset, offset + len)` of `pages` when they are
/// consecutive pages of one allocation (how titles usually hand them out);
/// `None` otherwise (pages of several allocations, out of order, or
/// unknown, or a host failure), which `write_physical` then handles or
/// reports.
pub(crate) fn page_window(pages: &[usize], offset: usize, len: usize) -> Option<PageWindow> {
    let runs = runs(pages, offset, len)?;
    let [(slice, n)] = runs.as_slice() else {
        return None;
    };
    Some(PageWindow {
        view: View::map(slice, *n)?,
        within: offset % PAGE,
        len,
        pages: pages.get(offset / PAGE..(offset + len).div_ceil(PAGE)).unwrap_or(&[]).to_vec(),
    })
}

/// Maps `n` pages at `address`, in place of what is mapped there; null
/// `pages` unmaps. Returns `address`, or null if a page or the host fails.
pub extern "system" fn XMemMapPhysicalPages(
    address: *mut c_void,
    n: usize,
    pages: *const usize,
) -> *mut c_void {
    let base = address as usize;
    // mac (`VICTORY_PAGER_ARENA=1`; one load without it): no pool pages over the arena's own memory.
    if victory_gpu::pager::refuses_pages_at(base, "XMemMapPhysicalPages") {
        return std::ptr::null_mut();
    }
    // mac: stage 2's counts (`VICTORY_ALIAS_PHYSICAL` set), else nothing.
    let counting = victory_gpu::physical_counts();
    if victory_gpu::phys_lazy_on() && !pages.is_null() {
        // SAFETY: the title passes `n` page numbers.
        let pages = unsafe { std::slice::from_raw_parts(pages, n) };
        let waiting = {
            let physical = physical_as(table_lock::MAP);
            waiting_sections(pages.iter().filter_map(|p| physical.pages.get(p)))
        };
        resident_now(waiting);
    }
    let mut physical = physical_as(table_lock::MAP);
    if !pages.is_null() {
        // SAFETY: the title passes `n` page numbers.
        let pages = unsafe { std::slice::from_raw_parts(pages, n) };
        if pages.iter().zip((base..).step_by(PAGE)).all(|(page, at)| {
            physical
                .pages
                .get(page)
                .is_some_and(|slice| shows(&physical, at, slice))
        }) {
            if counting {
                victory_gpu::physical_pages_changed([0, 0, 0, n]);
            }
            return address;
        }
    }
    // mac: what the call changes, read before it does (added once it has).
    let tally = counting.then(|| {
        if pages.is_null() {
            return [
                0,
                0,
                victory_gpu::physical_mapped_in(&physical.views, base, n),
                0,
            ];
        }
        // SAFETY: the title passes `n` page numbers.
        let pages = unsafe { std::slice::from_raw_parts(pages, n) };
        let to = |k: usize| physical.pages.get(&pages[k]).map(|s| s.key(0));
        victory_gpu::physical_tally_call(&physical.views, Slice::key, base, n, to)
    });
    let direct_overwrite = !pages.is_null()
        && in_direct_reservation(base, n * PAGE)
        && unsafe { std::slice::from_raw_parts(pages, n) }
            .iter()
            .all(|p| physical.pages.get(p).is_some_and(|s| s.section.metal.is_some()));
    unmap_as(&mut physical, base, n * PAGE, !direct_overwrite, true);
    if pages.is_null() {
        if let Some(tally) = tally {
            victory_gpu::physical_pages_changed(tally);
        }
        return address;
    }
    // SAFETY: the title passes `n` page numbers.
    let pages = unsafe { std::slice::from_raw_parts(pages, n) };
    let mut i = 0;
    while i < n {
        let Some(first) = physical.pages.get(&pages[i]).cloned() else {
            tracing::warn!(page = pages[i], "XMemMapPhysicalPages: unknown page");
            return std::ptr::null_mut();
        };
        // One view per run of consecutive slices of one section.
        let run = 1 + pages[i + 1..]
            .iter()
            .zip(1..)
            .take_while(|&(page, k)| {
                physical.pages.get(page).is_some_and(|s| {
                    Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + k
                })
            })
            .count();
        if !map(&mut physical, base + i * PAGE, run * PAGE, first) {
            if direct_overwrite {
                // SAFETY: caller owns direct reservation `[base + i*PAGE, base + n*PAGE)`.
                unsafe { victory_gpu::metal_detach_view(base + i * PAGE, (n - i) * PAGE) };
            }
            return std::ptr::null_mut();
        }
        i += run;
    }
    if let Some(tally) = tally {
        victory_gpu::physical_pages_changed(tally);
    }
    address
}

/// One page at each address; null `pages`, or a page number 0, unmaps
/// (Grand Theft Auto VI passes 0 for addresses to clear).
pub extern "system" fn XMemMapPhysicalPagesScatter(
    addresses: *const *mut c_void,
    n: usize,
    pages: *const usize,
) -> BOOL {
    // mac (`VICTORY_PAGER_ARENA=1`; one load without it): no pool pages over the arena's own
    // memory: a call with any address in the arena is refused whole.
    if victory_gpu::pager::on() && !addresses.is_null() {
        // SAFETY: the title passes `n` addresses.
        let at = unsafe { std::slice::from_raw_parts(addresses, n) };
        if at.iter().any(|&a| victory_gpu::pager::refuses_pages_at(a as usize, "XMemMapPhysicalPagesScatter")) {
            return 0;
        }
    }
    // mac (`VICTORY_XMEM_STATS=1`, log only; one load without it): what the
    // call takes (`scatter_stats`).
    let began = scatter_stats::on().then(std::time::Instant::now);
    // (And where its time goes, with the copies of mappings: `victory_gpu::map_time`.)
    let timed = victory_gpu::map_time::call(victory_gpu::map_time::SCATTER);
    let by_runs = n > 1 && scatter_batch::mode() != scatter_batch::Mode::Off;
    let done = scatter(addresses, n, pages);
    if let Some(began) = began {
        // SAFETY: the title's `n` addresses and, unless null, `n` pages (read again, for the count alone).
        let runs = unsafe { scatter_stats::runs(addresses, n, pages) };
        if let Some(timed) = timed {
            timed.end(n, runs, by_runs);
        }
        scatter_stats::note(n, runs, pages.is_null(), began.elapsed());
    }
    done
}

/// mac (`VICTORY_XMEM_STATS=1`, off by default; log only): the title's
/// scatter mappings, a line every 5 s with one.
///
/// A pause of the world of 22 December stood in this call (the pause
/// watch's looks at the stack of the thread that held the title's read
/// lock): one page at a time, each unmapped and mapped with the graphics
/// side's lock taken alone. The line says how many calls, how many pages a
/// call (half of the calls have that many or fewer; the most), how many
/// runs those pages would make if pages that follow one another, at
/// addresses that follow one another, went as one piece (what mapping by
/// runs could save), the time in the calls in all, and the longest. The
/// waits for the graphics side's lock are in its own line ("building
/// holds").
mod scatter_stats {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    pub(super) fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| {
            let on = std::env::var_os("VICTORY_XMEM_STATS").is_some_and(|v| v == "1");
            if on {
                tracing::info!("VICTORY_XMEM_STATS=1: the title's scatter mappings of physical pages, a line every 5 s with one");
            }
            on
        })
    }

    /// The runs `n` scatter entries make: an entry goes on a run when its
    /// address and its page number both follow the entry before by one page.
    ///
    /// # Safety
    /// `addresses` holds `n` addresses and `pages`, unless null, `n` page numbers.
    pub(super) unsafe fn runs(addresses: *const *mut c_void, n: usize, pages: *const usize) -> usize {
        if addresses.is_null() || n == 0 {
            return 0;
        }
        // SAFETY: the caller's promise.
        let (addresses, pages) = unsafe {
            (std::slice::from_raw_parts(addresses, n), (!pages.is_null()).then(|| std::slice::from_raw_parts(pages, n)))
        };
        runs_of(addresses.iter().map(|a| *a as usize), pages)
    }

    pub(super) fn runs_of(addresses: impl Iterator<Item = usize>, pages: Option<&[usize]>) -> usize {
        let mut before: Option<(usize, usize)> = None;
        let mut runs = 0;
        for (i, address) in addresses.enumerate() {
            let page = pages.map_or(0, |pages| pages[i]);
            let follows = before.is_some_and(|(a, p)| {
                address == a + super::PAGE && if p == 0 { page == 0 } else { page == p + 1 }
            });
            runs += usize::from(!follows);
            before = Some((address, page));
        }
        runs
    }

    /// Calls by the pages in them: bin `b` holds calls of `2^b` pages and up to twice that.
    const BINS: usize = 24;
    static BY_PAGES: [AtomicU64; BINS] = [const { AtomicU64::new(0) }; BINS];
    static CALLS: AtomicU64 = AtomicU64::new(0);
    static UNMAPS: AtomicU64 = AtomicU64::new(0);
    static PAGES: AtomicU64 = AtomicU64::new(0);
    static RUNS: AtomicU64 = AtomicU64::new(0);
    static MOST: AtomicU64 = AtomicU64::new(0);
    static TOOK_NS: AtomicU64 = AtomicU64::new(0);
    static LONGEST_NS: AtomicU64 = AtomicU64::new(0);
    static LINE_AT: AtomicU64 = AtomicU64::new(0);

    pub(super) fn note(pages: usize, runs: usize, unmap: bool, took: Duration) {
        static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let now = START.get_or_init(Instant::now).elapsed().as_millis() as u64;
        CALLS.fetch_add(1, Ordering::Relaxed);
        UNMAPS.fetch_add(u64::from(unmap), Ordering::Relaxed);
        PAGES.fetch_add(pages as u64, Ordering::Relaxed);
        RUNS.fetch_add(runs as u64, Ordering::Relaxed);
        MOST.fetch_max(pages as u64, Ordering::Relaxed);
        BY_PAGES[(pages.max(1).ilog2() as usize).min(BINS - 1)].fetch_add(1, Ordering::Relaxed);
        TOOK_NS.fetch_add(took.as_nanos() as u64, Ordering::Relaxed);
        LONGEST_NS.fetch_max(took.as_nanos() as u64, Ordering::Relaxed);
        let due = LINE_AT.load(Ordering::Relaxed);
        if now >= due + 5_000 && LINE_AT.compare_exchange(due, now, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            let take = |n: &AtomicU64| n.swap(0, Ordering::Relaxed);
            let by_pages: Vec<u64> = BY_PAGES.iter().map(take).collect();
            tracing::info!("{}", line(take(&CALLS), take(&UNMAPS), take(&PAGES), take(&RUNS), take(&MOST), &by_pages, take(&TOOK_NS), take(&LONGEST_NS)));
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn line(calls: u64, unmaps: u64, pages: u64, runs: u64, most: u64, by_pages: &[u64], took_ns: u64, longest_ns: u64) -> String {
        let mut seen = 0;
        let half = by_pages
            .iter()
            .position(|n| {
                seen += n;
                seen * 2 >= calls
            })
            .unwrap_or(0);
        format!(
            "xmem scatter: {calls} calls ({unmaps} of them unmap), {pages} pages (half of the calls under {} pages, the most {most}), {runs} runs if pages in a row went as one; {:.1} ms in all, {:.1} us a page, the longest call {:.2} ms",
            1u64 << (half + 1),
            took_ns as f64 / 1e6,
            took_ns as f64 / 1e3 / pages.max(1) as f64,
            longest_ns as f64 / 1e6
        )
    }
}

/// mac (`VICTORY_XMEM_BATCH=1|check`, off by default): a scatter call's
/// entries go by runs, not one page at a time. Step A of two.
///
/// From Florida Driving Sim ab50149 (`crates/fds-hle/src/modules/xmem.rs`,
/// `XMemMapPhysicalPagesScatter`, GPL-3.0-or-later): the entries sorted by
/// address, the last entry of an address winning (as the page-at-a-time way
/// has it: a later entry maps over an earlier one), and entries at
/// addresses in a row that all map or all unmap made one call of
/// [`XMemMapPhysicalPages`], which takes the page table's lock once, unmaps
/// the whole range once and maps one view a run of a section's pages. Their
/// `scatter_direct_batch` (one hold of the graphics side's lock a call) is
/// step B and is not here.
///
/// Ours: the switch and `check`; a run is cut before a page number the
/// table does not know, so that the pages before it are mapped and the call
/// fails at that page, as one page at a time does. (What differs on that
/// failure: entries of lower addresses that came later in the call are
/// mapped already.)
///
/// `check`: the runs are applied, and then every address of the call is
/// looked at under the page table's lock: it must show its last entry's
/// page, or nothing where that unmaps, which is what one page at a time
/// leaves. A difference: a line, and the switch is off for the rest of the
/// run. The check's own time is said apart, not to be taken for the
/// mapping's.
mod scatter_batch {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum Mode {
        Off,
        On,
        Check,
    }

    pub(super) fn parse(value: Option<&str>) -> Mode {
        match value.map(str::trim) {
            Some("1") => Mode::On,
            Some("check") => Mode::Check,
            _ => Mode::Off,
        }
    }

    /// A check found a difference: off from then on.
    pub(super) static FAILED: AtomicBool = AtomicBool::new(false);
    /// `check`: calls, addresses looked at, and the time of the looks (ns).
    pub(super) static CHECKED: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

    pub(super) fn mode() -> Mode {
        static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
        let mode = *MODE.get_or_init(|| {
            let value = std::env::var("VICTORY_XMEM_BATCH").ok();
            let mode = parse(value.as_deref());
            match (mode, value.as_deref().map(str::trim)) {
                (Mode::Off, None | Some("" | "0")) => {}
                (Mode::Off, Some(other)) => tracing::warn!("VICTORY_XMEM_BATCH={other}: unknown (1, check): off"),
                _ => tracing::info!(
                    ?mode,
                    "VICTORY_XMEM_BATCH: a scatter mapping's entries go by runs of addresses in a row (check: and every address is looked at after the call)"
                ),
            }
            mode
        });
        if FAILED.load(Ordering::Relaxed) { Mode::Off } else { mode }
    }

    /// The call's entries `(address, page number; 0 unmaps)` as what is to
    /// be at each address after it, by address (the last entry of an
    /// address wins), and those as runs: an address and the pages of the
    /// addresses in a row from it, all mapping or all unmapping.
    pub(super) fn runs(entries: &[(usize, usize)]) -> (Vec<(usize, usize)>, Vec<(usize, Vec<usize>)>) {
        let mut sorted: Vec<(usize, usize, usize)> = entries.iter().enumerate().map(|(i, &(address, page))| (address, i, page)).collect();
        sorted.sort_unstable_by_key(|&(address, i, _)| (address, i));
        let mut last: Vec<(usize, usize)> = Vec::with_capacity(sorted.len());
        for (address, _, page) in sorted {
            match last.last_mut() {
                Some((before, its)) if *before == address => *its = page,
                _ => last.push((address, page)),
            }
        }
        let mut runs: Vec<(usize, Vec<usize>)> = Vec::new();
        for &(address, page) in &last {
            match runs.last_mut() {
                Some((from, pages))
                    if address == from.wrapping_add(pages.len() * super::PAGE) && (page == 0) == (pages[0] == 0) =>
                {
                    pages.push(page)
                }
                _ => runs.push((address, vec![page])),
            }
        }
        (last, runs)
    }
}

/// mac (`VICTORY_XMEM_BATCH`): a scatter call by runs ([`scatter_batch`]).
fn scatter_by_runs(entries: &[(usize, usize)], check: bool) -> BOOL {
    let (last, runs) = scatter_batch::runs(entries);
    for (address, pages) in &runs {
        let mut pages = &pages[..];
        if pages[0] != 0 {
            // (Cut before a page the table does not know: see the module.)
            let known = {
                let physical = physical_as(table_lock::SCATTER_RUNS);
                pages.iter().take_while(|page| physical.pages.contains_key(page)).count()
            };
            if known < pages.len() {
                if known != 0 && XMemMapPhysicalPages(*address as *mut c_void, known, pages.as_ptr()).is_null() {
                    return 0;
                }
                // The unknown one, one page: it fails as it does one page at a time.
                let at = address + known * PAGE;
                pages = &pages[known..known + 1];
                return BOOL::from(!XMemMapPhysicalPages(at as *mut c_void, 1, pages.as_ptr()).is_null());
            }
        }
        let numbers = if pages[0] == 0 { std::ptr::null() } else { pages.as_ptr() };
        if XMemMapPhysicalPages(*address as *mut c_void, pages.len(), numbers).is_null() {
            return 0;
        }
    }
    if check {
        let began = std::time::Instant::now();
        // (Its time apart in the mappings' line, not to be taken for the mapping's.)
        let _timed = victory_gpu::map_time::scoped(victory_gpu::map_time::Part::Check);
        let wrong = {
            let physical = physical_as(table_lock::SCATTER_RUNS);
            last.iter()
                .filter(|&&(address, page)| match page {
                    0 => slice_at(&physical, address).is_some(),
                    page => !physical.pages.get(&page).is_some_and(|slice| shows(&physical, address, slice)),
                })
                .count()
        };
        use std::sync::atomic::Ordering::Relaxed;
        let calls = scatter_batch::CHECKED[0].fetch_add(1, Relaxed) + 1;
        let looked = scatter_batch::CHECKED[1].fetch_add(last.len() as u64, Relaxed) + last.len() as u64;
        let took = scatter_batch::CHECKED[2].fetch_add(began.elapsed().as_nanos() as u64, Relaxed) + began.elapsed().as_nanos() as u64;
        if wrong != 0 {
            scatter_batch::FAILED.store(true, Relaxed);
            tracing::error!(
                wrong,
                of = last.len(),
                "VICTORY_XMEM_BATCH=check: after a scatter call by runs, addresses do not show what one page at a time leaves; the switch is off from here on"
            );
        } else if calls.is_power_of_two() {
            tracing::info!("VICTORY_XMEM_BATCH=check: {calls} scatter calls by runs, {looked} addresses looked at, none differed; the looks took {:.1} ms in all (not the mapping's time)", took as f64 / 1e6);
        }
    }
    1
}

/// mac (`VICTORY_XMEM_BATCH=1|check`, step B): a call's pages by portions:
/// in each portion every address that is to change is unmapped first, and
/// then every one is mapped.
///
/// Why: with one page at a time each page is a view taken out and a view put
/// in at the same address, and each of the two takes the slots' lock alone.
/// Two switches that exist already take that lock out of both, but only
/// where the views of many pages go before any comes:
/// `VICTORY_UNWRAP_BATCH=1` (a view that goes leaves the map of wraps at
/// once and is let go whole later, the slots' lock taken once for many) and
/// `VICTORY_MIRROR_VIEW_NOLOCK=1` (a view that takes no wrap's place enters
/// without that lock). With a portion unmapped first, the first view that
/// comes lets every view that went go whole under one take, and the rest
/// enter without it. Without those two switches this changes only the order
/// inside a portion, and the takes stay as they were.
///
/// What is not changed: `unmap_as` and `map`, which do for every view what
/// they did (the graphics side's wraps and its wait number, the system's
/// remap in place, the memory watch after it, the lists of addresses); the
/// page table's lock is held across both halves of a portion, so the title
/// cannot touch those addresses between them.
///
/// A call goes this way only where every address lies in a direct
/// reservation and every page is of a section with a Metal buffer, the
/// stage counts of `VICTORY_ALIAS_PHYSICAL` are off, and (a copy of
/// mappings) no source address is a destination of the same call, since one
/// range at a time such a source shows what the range before it put there;
/// otherwise the usual way, counted by why. Addresses that show their page
/// already are left as they are and counted (the usual way's quick way out).
/// The page numbers of the whole call are known before the first unmap.
/// The portion is `VICTORY_XMEM_BATCH_PAGES` pages (64 unset; 1 to 1024).
mod wraps;
// mac (`VICTORY_XMEM_STATS=1`, log only): who holds the tables' lock while another waits.
mod table_lock;

mod portions {
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Why a call went the usual way.
    pub(super) const NOT_DIRECT: usize = 0;
    pub(super) const COUNTS_ON: usize = 1;
    pub(super) const SOURCE_IS_DESTINATION: usize = 2;
    pub(super) const UNKNOWN_PAGE: usize = 3;
    /// (Pages, not calls: the rest of a call from the portion where a source had changed.)
    pub(super) const SOURCE_CHANGED: usize = 4;
    const WHY: [&str; 5] = [
        "an address outside a direct reservation or a page without a Metal buffer",
        "the stage counts are on",
        "a source address is a destination of the same call",
        "a page number or source address the table does not know",
        "(the rest of a call) a source named another page, or none, when its portion came",
    ];

    /// Calls and pages by portions; portions; pages left as they showed
    /// already; calls and pages the usual way by why.
    static BY_PORTIONS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
    static USUAL: [[AtomicU64; 2]; 5] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 5];

    pub(super) fn pages() -> usize {
        static PAGES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *PAGES.get_or_init(|| {
            let asked = std::env::var("VICTORY_XMEM_BATCH_PAGES").ok().and_then(|v| v.trim().parse::<usize>().ok());
            // mac (`VICTORY_XMEM_WRAPS`): a portion's addresses stand without wraps from its first
            // half to its end, so its portion is half as long unless asked for otherwise.
            let unset = if victory_gpu::wraps_many::asked() { 32 } else { 64 };
            let pages = asked.filter(|n| (1..=1024).contains(n)).unwrap_or(unset);
            if asked.is_some() || unset != 64 {
                tracing::info!(pages, "VICTORY_XMEM_BATCH_PAGES: the pages of a portion (1 to 1024; 64 otherwise, 32 with VICTORY_XMEM_WRAPS)");
            }
            pages
        })
    }

    pub(super) fn usual(why: usize, pages: usize) {
        USUAL[why][0].fetch_add(1, Ordering::Relaxed);
        USUAL[why][1].fetch_add(pages as u64, Ordering::Relaxed);
    }

    /// A call went by portions; the line at 1, 2, 4, … such calls.
    pub(super) fn went(pages: usize, portions: usize, shown: usize) {
        let calls = BY_PORTIONS[0].fetch_add(1, Ordering::Relaxed) + 1;
        BY_PORTIONS[1].fetch_add(pages as u64, Ordering::Relaxed);
        BY_PORTIONS[2].fetch_add(portions as u64, Ordering::Relaxed);
        BY_PORTIONS[3].fetch_add(shown as u64, Ordering::Relaxed);
        if calls.is_power_of_two() {
            let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
            let usual: Vec<String> = (0..5)
                .filter(|&why| n(&USUAL[why][0]) != 0)
                .map(|why| format!("{} calls, {} pages: {}", n(&USUAL[why][0]), n(&USUAL[why][1]), WHY[why]))
                .collect();
            tracing::info!(
                "xmem portions: {calls} calls by portions, {} pages in {} portions, {} pages left as they showed already; the usual way: {}",
                n(&BY_PORTIONS[1]),
                n(&BY_PORTIONS[2]),
                n(&BY_PORTIONS[3]),
                if usual.is_empty() { "none".to_owned() } else { usual.join("; ") }
            );
        }
    }
}

/// mac ([`portions`]): what is to be at each address after the call
/// (`None`: nothing), in the call's order; `Err` with why where the call is
/// not one for portions.
fn portionable(entries: &[Entry]) -> Result<(), usize> {
    if victory_gpu::physical_counts() {
        return Err(portions::COUNTS_ON);
    }
    let fits = entries
        .iter()
        .all(|(at, slice, _)| in_direct_reservation(*at, PAGE) && slice.as_ref().is_none_or(|s| s.section.metal.is_some()));
    if fits { Ok(()) } else { Err(portions::NOT_DIRECT) }
}

/// mac ([`portions`]): an address, the page that is to show there (`None`:
/// nothing), and where that page was read from when the call began: a page
/// number (a scatter call) or the address it is copied from (a copy of
/// mappings); 0 where nothing is to show.
type Entry = (usize, Option<Slice>, usize);

/// A scatter call's source: the page number still names that page.
fn page_still(physical: &Physical, page: usize, slice: &Slice) -> bool {
    physical.pages.get(&page).is_some_and(|now| now.key(0) == slice.key(0))
}

/// A copy's source: the address still shows that page.
fn address_still(physical: &Physical, address: usize, slice: &Slice) -> bool {
    slice_at(physical, address).is_some_and(|now| now.key(0) == slice.key(0))
}

/// mac ([`portions`]): applies them; `check`: and looks at every address
/// after. False where a map failed (the addresses of that portion not yet
/// mapped are detached, as the usual way detaches the rest of its range).
///
/// The pages were read when the call began, and the page table's lock is
/// taken anew for every portion: another thread may free or remap a source
/// between two portions. So under each portion's lock every source of the
/// portion is asked again (`still`); where one names another page now, or
/// none, nothing of that portion is touched, and that portion and all after
/// it are given back (address, source) for the usual way, which reads its
/// sources as it goes.
fn by_portions(entries: Vec<Entry>, still: fn(&Physical, usize, &Slice) -> bool, check: bool) -> (bool, Vec<(usize, usize)>) {
    // The last entry of an address wins, as one at a time has it; by address.
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&i| (entries[i].0, i));
    let mut last: Vec<&Entry> = Vec::with_capacity(entries.len());
    for i in order {
        match last.last_mut() {
            Some(before) if before.0 == entries[i].0 => *before = &entries[i],
            _ => last.push(&entries[i]),
        }
    }
    let (mut count, mut shown, mut applied) = (0, 0, last.len());
    for (nth, portion) in last.chunks(portions::pages()).enumerate() {
        // (A copy of mappings' portions count as the copy's: `table_lock::copying`.)
        let mut physical = physical_as(table_lock::SCATTER_PORTIONS);
        if portion.iter().any(|(_, want, source)| want.as_ref().is_some_and(|slice| !still(&physical, *source, slice))) {
            applied = nth * portions::pages();
            portions::usual(portions::SOURCE_CHANGED, last.len() - applied);
            break;
        }
        count += 1;
        // What shows its page already (or nothing, where nothing is to be) is left.
        let todo: Vec<&Entry> = portion
            .iter()
            .copied()
            .filter(|(at, want, _)| match want {
                Some(slice) => !shows(&physical, *at, slice),
                None => slice_at(&physical, *at).is_some(),
            })
            .collect();
        shown += portion.len() - todo.len();
        // The first half: every address of the portion that changes is
        // unmapped, addresses in a row of one kind at once (a page that
        // comes is mapped over in place, without a detach; one that only
        // goes is detached: as the usual way has both).
        let mut rows: Vec<(usize, usize, bool)> = Vec::new();
        let mut i = 0;
        while i < todo.len() {
            let (at, goes) = (todo[i].0, todo[i].1.is_none());
            let mut n = 1;
            while i + n < todo.len() && todo[i + n].0 == at + n * PAGE && todo[i + n].1.is_none() == goes {
                n += 1;
            }
            rows.push((at, n * PAGE, goes));
            i += n;
        }
        // mac (`VICTORY_XMEM_WRAPS`, [`wraps`]; nothing without it): the
        // wraps of every view the rows take out go first, together, and
        // the writes owed to them are made, before any row is unmapped.
        let wraps_open = wraps::open(&if victory_gpu::wraps_many::on() { views_of(&physical, &rows) } else { Vec::new() });
        for &(at, len, goes) in &rows {
            unmap_as(&mut physical, at, len, goes, true);
        }
        // (What was left of views cut in two enters, after the whole views left.)
        wraps::flush();
        let cut = wraps::remnants();
        let second = wraps_open.is_some().then(std::time::Instant::now);
        // The second half: every page that comes, pages in a row of one
        // section at addresses in a row as one view.
        let mut i = 0;
        while i < todo.len() {
            let (at, Some(first)) = (todo[i].0, todo[i].1.as_ref()) else {
                i += 1;
                continue;
            };
            let mut n = 1;
            while i + n < todo.len()
                && todo[i + n].0 == at + n * PAGE
                && todo[i + n].1.as_ref().is_some_and(|s| Arc::ptr_eq(&s.section, &first.section) && s.index == first.index + n)
            {
                n += 1;
            }
            if !map(&mut physical, at, n * PAGE, first.clone()) {
                // (What of the portion was to come and has not: detached, not left showing its old page.)
                for (at, _, _) in todo[i..].iter().filter(|(_, want, _)| want.is_some()) {
                    // SAFETY: an address inside a direct reservation owned by the title.
                    unsafe { victory_gpu::metal_detach_view(*at, PAGE) };
                }
                return (false, Vec::new());
            }
            i += n;
        }
        // mac (`VICTORY_XMEM_WRAPS`): the wraps of the views that came enter together; how long the
        // addresses showed their new pages with no wrap is said; and, asked for, the check.
        if let Some(second) = second {
            wraps::flush();
            victory_gpu::wraps_many::window(second.elapsed().as_nanos() as u64);
            if victory_gpu::wraps_many::checking() {
                wraps_check(&todo, &cut);
            }
        }
        drop(wraps_open);
    }
    // (What was not applied goes back to the caller; the check is of what was.)
    let rest: Vec<(usize, usize)> = last[applied..].iter().map(|(at, _, source)| (*at, *source)).collect();
    let last = &last[..applied];
    portions::went(last.len(), count, shown);
    if check {
        let began = std::time::Instant::now();
        let _timed = victory_gpu::map_time::scoped(victory_gpu::map_time::Part::Check);
        let wrong = {
            let physical = physical_as(table_lock::SCATTER_PORTIONS);
            last.iter()
                .filter(|(at, want, _)| match want {
                    Some(slice) => !shows(&physical, *at, slice) || !physical.shown.get(&slice.key(0)).is_some_and(|list| list.contains(at)),
                    None => slice_at(&physical, *at).is_some(),
                })
                .count()
        };
        use std::sync::atomic::Ordering::Relaxed;
        scatter_batch::CHECKED[0].fetch_add(1, Relaxed);
        scatter_batch::CHECKED[1].fetch_add(last.len() as u64, Relaxed);
        scatter_batch::CHECKED[2].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        if wrong != 0 {
            scatter_batch::FAILED.store(true, Relaxed);
            tracing::error!(
                wrong,
                of = last.len(),
                "VICTORY_XMEM_BATCH=check: ==== after a call by portions, addresses do not show their pages; THE SWITCH IS OFF from here on: read the rest of this run as without it ===="
            );
        }
    }
    (true, rest)
}

/// mac (`VICTORY_XMEM_WRAPS`, [`wraps`]): the views the rows of a portion's
/// first half (`(at, len, _)`) will take out whole through the wraps:
/// those with a Metal buffer in a direct reservation, found as `unmap_as`
/// finds them (the view holding a row's first address, then those that
/// start inside), each once, as `(at, len)`.
fn views_of(physical: &Physical, rows: &[(usize, usize, bool)]) -> Vec<(usize, usize)> {
    let mut views: Vec<(usize, usize)> = Vec::new();
    for &(base, len, _) in rows {
        let end = base + len;
        let first = physical.views.range(..=base).next_back().filter(|(at, (size, _))| *at + size > base);
        for (&at, (size, slice)) in first.into_iter().chain(physical.views.range(base + 1..end)) {
            if slice.section.metal.is_some() && in_direct_reservation(at, *size) {
                views.push((at, *size));
            }
        }
    }
    views.sort_unstable();
    views.dedup();
    views
}

/// mac (`VICTORY_XMEM_WRAPS=check`): after a portion, the wraps against
/// what the portion was to leave: every address that got a page of a
/// section with a Metal buffer is held by a wrap of that very slice; no
/// wrap holds an address that only lost its page; what was left of a view
/// cut in two stands as it was; and the views between their two steps are
/// no more than their list takes. Anything else is said loudly and the
/// switch is off from then on.
fn wraps_check(todo: &[&Entry], cut: &[victory_gpu::PhysicalMetalView]) {
    let mut wrong = 0usize;
    for (at, want, _) in todo {
        let want = match want {
            Some(slice) => match &slice.section.metal {
                Some(metal) => Some(metal.slice(slice.index * PAGE)),
                // (No Metal buffer: its wrap is not a slice's; not looked at.)
                None => continue,
            },
            None => None,
        };
        if !wraps::right(*at, want, victory_gpu::wraps_many::holding(*at)) {
            wrong += 1;
        }
    }
    let mut cut_wrong = 0usize;
    for &(at, len, handle, offset, gpu, _, _) in cut {
        if victory_gpu::wraps_many::holding(at) != Some((at, len, handle, offset, gpu)) {
            cut_wrong += 1;
        }
    }
    let leaving = victory_gpu::wraps_many::leaving();
    if wrong != 0 || cut_wrong != 0 || leaving > 256 {
        victory_gpu::wraps_many::broken();
        tracing::error!(
            wrong,
            of = todo.len(),
            cut_wrong,
            cut = cut.len(),
            leaving,
            "VICTORY_XMEM_WRAPS=check: ==== after a portion the wraps are not what the portion was to leave; THE SWITCH IS OFF from here on: read the rest of this run as without it ===="
        );
    }
}

/// Tests that depend on an address staying free between two calls
/// (`low_guards`' two, which reserve at a hole just freed) and tests that
/// reserve address space in this module take this, one at a time: run in
/// parallel, a reservation of one fell into the hole of another (two
/// failures in about ten runs of the whole set on 22 December; none in five
/// runs in one thread). The event watch's test, which starts a thread (a
/// thread's stack is a reservation too), takes it as well. That is not
/// what makes `low_guards`' two fail now and then: with it taken they
/// still failed in 2 runs of 10 of the whole set that day; the cause is
/// not found.
#[cfg(test)]
pub(crate) static ADDRESS_TESTS: Mutex<()> = Mutex::new(());

/// mac (`VICTORY_XMEM_BATCH`): whether the switch asks for anything (read
/// once; a check that turned it off later is not looked at here).
pub fn batch_asked() -> bool {
    scatter_batch::mode() != scatter_batch::Mode::Off
}

/// mac ([`portions`]): whether any page a range of the call copies from lies
/// at an address the call maps to (`(to, from, len)` each; `from` 0 unmaps).
fn source_is_destination(ranges: &[(u64, u64, u64)]) -> bool {
    let pages = |r: &(u64, u64, u64)| (0..r.2).step_by(PAGE).map(move |k| k);
    let mut destinations: Vec<u64> = ranges.iter().flat_map(|r| pages(r).map(move |k| r.0 + k)).collect();
    destinations.sort_unstable();
    ranges.iter().filter(|r| r.1 != 0).any(|r| pages(r).any(|k| destinations.binary_search(&(r.1 + k)).is_ok()))
}

/// mac ([`portions`]): the page mapper for every range of one copy of page
/// mappings (`victory_gpu` `copy_page_mappings`), `(to, from, len)` each;
/// `None`: not by portions (the ranges then go one by one, [`map_alias`]).
pub fn map_alias_many(ranges: &[(u64, u64, u64)]) -> Option<bool> {
    let batch = scatter_batch::mode();
    if batch == scatter_batch::Mode::Off || ranges.is_empty() {
        return None;
    }
    let pages: usize = ranges.iter().map(|r| r.2 as usize / PAGE).sum();
    // (Each page of a range: its destination, the range's source, and the page's offset in the range.)
    fn addresses(r: &(u64, u64, u64)) -> impl Iterator<Item = (usize, usize, usize)> {
        let (to, from, len) = (r.0 as usize, r.1 as usize, r.2 as usize);
        (0..len).step_by(PAGE).map(move |k| (to + k, from, k))
    }
    // A source that is a destination of the same call: one range at a time
    // it would show what the range before put there.
    if source_is_destination(ranges) {
        portions::usual(portions::SOURCE_IS_DESTINATION, pages);
        return None;
    }
    // (`VICTORY_METAL_PHYS_LAZY`: the sources' sections resident before the page table's lock, as `map_alias`.)
    if victory_gpu::phys_lazy_on() {
        let waiting = {
            let physical = physical_as(table_lock::COPY);
            let slices: Vec<Slice> =
                ranges.iter().flat_map(addresses).filter(|(_, from, _)| *from != 0).filter_map(|(_, from, k)| slice_at(&physical, from + k)).collect();
            waiting_sections(slices.iter())
        };
        resident_now(waiting);
    }
    // Every source page known before anything is unmapped.
    let entries: Option<Vec<Entry>> = {
        let physical = physical_as(table_lock::COPY);
        ranges
            .iter()
            .flat_map(addresses)
            .map(|(to, from, k)| {
                if from == 0 { Some((to, None, 0)) } else { slice_at(&physical, from + k).map(|slice| (to, Some(slice), from + k)) }
            })
            .collect()
    };
    let Some(entries) = entries else {
        portions::usual(portions::UNKNOWN_PAGE, pages);
        return None;
    };
    if let Err(why) = portionable(&entries) {
        portions::usual(why, pages);
        return None;
    }
    let timed = victory_gpu::map_time::call(victory_gpu::map_time::COPY_PORTIONS);
    // (For the table lock's line: these portions are a copy's.)
    let _copy = table_lock::copying();
    let (mut done, rest) = by_portions(entries, address_still, batch == scatter_batch::Mode::Check);
    // (What a changed source sent back: a page at a time, the usual way.)
    for (to, from) in rest {
        done &= map_alias(to as u64, from as u64, PAGE as u64);
    }
    if let Some(timed) = timed {
        timed.end(pages, pages.div_ceil(portions::pages()), true);
    }
    Some(done)
}

/// [`XMemMapPhysicalPagesScatter`]'s work.
fn scatter(addresses: *const *mut c_void, n: usize, pages: *const usize) -> BOOL {
    if addresses.is_null() {
        return 0;
    }
    // mac (`VICTORY_XMEM_BATCH=1|check`; one load without it): by portions
    // where the call is one for them ([`portions`]), else by runs.
    let batch = scatter_batch::mode();
    if batch != scatter_batch::Mode::Off && n > 1 {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let entries: Vec<(usize, usize)> =
            (0..n).map(|i| unsafe { (*addresses.add(i) as usize, if pages.is_null() { 0 } else { *pages.add(i) }) }).collect();
        let check = batch == scatter_batch::Mode::Check;
        // (`VICTORY_METAL_PHYS_LAZY`: the pages' sections resident before the page table's lock, as `XMemMapPhysicalPages`.)
        if victory_gpu::phys_lazy_on() {
            let waiting = {
                let physical = physical_as(table_lock::SCATTER_PORTIONS);
                waiting_sections(entries.iter().filter_map(|(_, page)| physical.pages.get(page)))
            };
            resident_now(waiting);
        }
        // Every page number known before anything is unmapped.
        let wanted: Option<Vec<Entry>> = {
            let physical = physical_as(table_lock::SCATTER_PORTIONS);
            entries
                .iter()
                .map(|&(at, page)| {
                    if page == 0 { Some((at, None, 0)) } else { physical.pages.get(&page).cloned().map(|slice| (at, Some(slice), page)) }
                })
                .collect()
        };
        match wanted.ok_or(portions::UNKNOWN_PAGE).and_then(|wanted| portionable(&wanted).map(|()| wanted)) {
            Ok(wanted) => {
                let (done, rest) = by_portions(wanted, page_still, check);
                // (What a changed page number sent back: by runs, the usual way.)
                return BOOL::from(done && (rest.is_empty() || scatter_by_runs(&rest, check) != 0));
            }
            Err(why) => portions::usual(why, n),
        }
        return scatter_by_runs(&entries, check);
    }
    for i in 0..n {
        // SAFETY: the title passes `n` addresses and, unless null, `n` pages.
        let (address, page) = unsafe {
            (
                *addresses.add(i),
                if pages.is_null() || *pages.add(i) == 0 {
                    std::ptr::null()
                } else {
                    pages.add(i)
                },
            )
        };
        if XMemMapPhysicalPages(address, 1, page).is_null() {
            return 0;
        }
    }
    1
}

/// Maps the physical pages shown at `[from, from + len)` at `to` as well,
/// in place of what `to` shows; `from` 0 unmaps. The GPU's page-mapping
/// copies (`victory_gpu`, queue `CopyPageMappingsBatchX`): Grand Theft Auto
/// VI maps pages into a pool view, then has the GPU map them into its tiled
/// heap. Page by page; false if a source page is not mapped physical memory.
pub fn map_alias(to: u64, from: u64, len: u64) -> bool {
    let (to, from, len) = (to as usize, from as usize, len as usize);
    // mac (`VICTORY_PAGER_ARENA=1`; one load without it): no pool pages over the arena's own memory.
    if victory_gpu::pager::refuses_pages_at(to, "a copy of page mappings") {
        return false;
    }
    // mac: stage 2's counts (`VICTORY_ALIAS_PHYSICAL` set), else nothing.
    let counting = victory_gpu::physical_counts();
    if victory_gpu::phys_lazy_on() && from != 0 {
        let waiting = {
            let physical = physical_as(table_lock::COPY);
            let slices: Vec<Slice> = (0..len).step_by(PAGE).filter_map(|k| slice_at(&physical, from + k)).collect();
            waiting_sections(slices.iter())
        };
        resident_now(waiting);
    }
    let mut physical = physical_as(table_lock::COPY);
    if from != 0
        && (0..len).step_by(PAGE).all(|k| {
            slice_at(&physical, from + k).is_some_and(|slice| shows(&physical, to + k, &slice))
        })
    {
        if counting {
            victory_gpu::physical_pages_changed([0, 0, 0, len.div_ceil(PAGE)]);
        }
        return true;
    }
    // mac: what the call changes, read before it does (added once it has).
    let tally = counting.then(|| {
        let n = len.div_ceil(PAGE);
        if from == 0 {
            return [
                0,
                0,
                victory_gpu::physical_mapped_in(&physical.views, to, n),
                0,
            ];
        }
        let source = |k: usize| key_at(&physical, from + k * PAGE);
        victory_gpu::physical_tally_call(&physical.views, Slice::key, to, n, source)
    });
    let mut source_runs: Vec<(usize, Slice)> = Vec::new();
    let mut direct_overwrite = false;
    if from != 0 {
        let mut all_valid = true;
        let mut all_metal = in_direct_reservation(to, len);
        for k in (0..len).step_by(PAGE) {
            let Some(slice) = slice_at(&physical, from + k) else {
                all_valid = false;
                all_metal = false;
                break;
            };
            if slice.section.metal.is_none() {
                all_metal = false;
            }
            if all_metal {
                match source_runs.last_mut() {
                    Some((run_len, first))
                        if Arc::ptr_eq(&first.section, &slice.section)
                            && slice.index == first.index + (*run_len / PAGE) =>
                    {
                        *run_len += PAGE;
                    }
                    _ => source_runs.push((PAGE, slice)),
                }
            } else {
                source_runs.push((PAGE, slice));
            }
        }
        direct_overwrite = all_valid && all_metal;
    }
    unmap_as(&mut physical, to, len, !direct_overwrite, true);
    if from != 0 {
        let mut off = 0;
        for (run_len, slice) in source_runs {
            if !map(&mut physical, to + off, run_len, slice) {
                if direct_overwrite {
                    // SAFETY: caller owns direct reservation `[to + off, to + len)`.
                    unsafe { victory_gpu::metal_detach_view(to + off, len - off) };
                }
                return false;
            }
            off += run_len;
        }
        if off < len {
            return false;
        }
    }
    if let Some(tally) = tally {
        victory_gpu::physical_pages_changed(tally);
    }
    true
}

/// mac (`VICTORY_STREAMED_FINAL`, log only): the title views in
/// `[from, to)` by the physical section they show, the largest first: the
/// section's bytes, the pages shown there (with repeats) and the distinct
/// pages of the section shown. For telling which of the title's physical
/// allocations its streaming pool's window is. Under the lock only the
/// views are copied (other threads' maps and unmaps wait for it); they are
/// summed after.
pub fn window_views(from: usize, to: usize) -> Vec<(usize, u64, u64)> {
    // (section, its bytes, the view's first page in it, pages in the range)
    let views: Vec<(usize, usize, usize, usize)> = {
        let physical = physical();
        // Views do not overlap: the one holding `from` and those starting in the range.
        let before = physical.views.range(..from).next_back().filter(|(at, (size, _))| **at + *size > from);
        before
            .into_iter()
            .chain(physical.views.range(from..to))
            .map(|(&base, (len, slice))| {
                // Only the part inside the range.
                let first = (base.max(from) - base) / PAGE;
                let last = (base + len).min(to).saturating_sub(base).div_ceil(PAGE);
                (Arc::as_ptr(&slice.section) as usize, slice.section.size, slice.index + first, last - first)
            })
            .collect()
    };
    let mut by: Vec<(usize, usize, u64, std::collections::BTreeSet<usize>)> = Vec::new();
    for (key, size, first, pages) in views {
        let i = match by.iter().position(|b| b.0 == key) {
            Some(i) => i,
            None => {
                by.push((key, size, 0, std::collections::BTreeSet::new()));
                by.len() - 1
            }
        };
        by[i].2 += pages as u64;
        by[i].3.extend(first..first + pages);
    }
    let mut out: Vec<(usize, u64, u64)> = by.into_iter().map(|b| (b.1, b.2, b.3.len() as u64)).collect();
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out
}

/// mac (`VICTORY_METAL_PHYS_LAZY=map`): of `slices`, the sections made
/// without residency and not resident yet, once each (read under the
/// physical lock, made resident after it by [`resident_now`]).
fn waiting_sections<'a>(slices: impl Iterator<Item = &'a Slice>) -> Vec<Arc<Section>> {
    let mut waiting: Vec<Arc<Section>> = Vec::new();
    for slice in slices {
        if slice.section.metal.as_ref().is_some_and(|m| m.waits_for_a_view())
            && !waiting.iter().any(|s| Arc::ptr_eq(s, &slice.section))
        {
            waiting.push(slice.section.clone());
        }
    }
    waiting
}

/// mac (`VICTORY_METAL_PHYS_LAZY=map`): `sections` resident before a view
/// of them is mapped, with no lock of ours held: the commit takes
/// milliseconds, and the GPU reaches a page from the moment its view is in
/// the page tables. A section freed meanwhile is held by its `Arc` here.
fn resident_now(sections: Vec<Arc<Section>>) {
    for section in sections {
        if let Some(metal) = &section.metal {
            metal.resident_now();
        }
    }
}

/// mac: the key in `shown` of the page a title view shows at `at`, if any
/// (stage 2's counts: [`slice_at`] without its clone).
fn key_at(physical: &Physical, at: usize) -> Option<(usize, usize)> {
    physical
        .views
        .range(..=at)
        .next_back()
        .filter(|(base, (size, _))| at < *base + size)
        .map(|(base, (_, s))| s.key((at - base) / PAGE))
}

/// The page a title view shows at `at`, if any.
fn slice_at(physical: &Physical, at: usize) -> Option<Slice> {
    physical
        .views
        .range(..=at)
        .next_back()
        .filter(|(base, (size, _))| at < *base + size)
        .map(|(base, (_, s))| Slice {
            index: s.index + (at - base) / PAGE,
            section: s.section.clone(),
        })
}

/// Whether a title view shows `slice` at `at` already. Mapping it there
/// again would change nothing, and would cost an unmap and a map, which
/// under Wine each hold the process's one virtual-memory lock across a
/// wineserver request: every page fault and protection change on other
/// threads waits for them (#50).
fn shows(physical: &Physical, at: usize, slice: &Slice) -> bool {
    slice_at(physical, at).is_some_and(|s| s.key(0) == slice.key(0))
}

/// Maps `slice` and the slices after it over `[base, base + len)`, which
/// must lie in one placeholder.
fn map(physical: &mut Physical, base: usize, len: usize, slice: Slice) -> bool {
    #[cfg(test)]
    tests::MAPS.with(|m| m.set(m.get() + 1));
    // Wait only if any of these exact physical pages was unmapped from a Metal
    // view whose GPU work has not yet finished.
    let mut wait_serial = 0u64;
    for k in 0..len / PAGE {
        if let Some(s) = physical.unmapped_until.remove(&slice.key(k)) {
            wait_serial = wait_serial.max(s);
        }
    }
    if wait_serial != 0 {
        victory_gpu::metal_wait_serial(wait_serial);
    }
    // Direct-mapped Metal physical reservation: remap the shared MTLBuffer
    // slice directly into the committed VA range with zero wineserver IPC.
    if let Some(metal) = &slice.section.metal
        && in_direct_reservation(base, len)
    {
        // SAFETY: `[base, base + len)` lies inside a direct Metal reservation
        // owned by the title; `slice` keeps `metal` alive until unmapped.
        // mac (`VICTORY_XMEM_STATS=1`): the system's remap, timed for the mappings' line.
        let span = victory_gpu::map_time::start();
        let aliased = unsafe { metal.alias_view(base, slice.index * PAGE, len) };
        victory_gpu::map_time::stop(span, victory_gpu::map_time::Part::System);
        if !aliased {
            tracing::warn!(
                address = format_args!("{base:#x}"),
                len,
                "direct Metal remap of XMem physical view failed"
            );
            return false;
        }
    } else {
        // SAFETY: splits the placeholder around the range (failing harmlessly
        // when the range is the whole placeholder), then maps the section
        // there; both act only on placeholders.
        // mac (`VICTORY_XMEM_STATS=1`): timed for the mappings' line.
        let _timed = victory_gpu::map_time::scoped(victory_gpu::map_time::Part::Address);
        let view = unsafe {
            VirtualFree(
                base as *mut c_void,
                len,
                MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER,
            );
            MapViewOfFile3(
                slice.section.handle,
                GetCurrentProcess(),
                base as *const c_void,
                (slice.index * PAGE) as u64,
                len,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                std::ptr::null_mut(),
                0,
            )
        };
        if view.Value as usize != base {
            tracing::warn!(
                address = format_args!("{base:#x}"),
                len,
                error = %std::io::Error::last_os_error(),
                "mapping physical pages failed (not a placeholder?)"
            );
            return false;
        }
        let mapped = commit(base, len);
        let mapped = mapped
            && slice
                .section
                .shared
                .as_ref()
                .is_none_or(|shared| view_on_heap(shared, base, slice.index, len))
            && slice.section.metal.as_ref().is_none_or(|metal| {
                // SAFETY: this live view is ours. The slice holds the section
                // (and its backing MetalPhysicalHeap) until the view is unmapped.
                let aliased = unsafe { metal.alias_view(base, slice.index * PAGE, len) };
                if !aliased {
                    tracing::warn!(
                        address = format_args!("{base:#x}"),
                        len,
                        "sharing the mapped XMem view with the Metal heap failed"
                    );
                }
                aliased
            });
        if !mapped {
            // SAFETY: the view just mapped, back to a placeholder.
            unsafe { UnmapViewOfFile2(GetCurrentProcess(), view, MEM_PRESERVE_PLACEHOLDER) };
            return false;
        }
    }
    // New contents, read-write: the GPU side's copies no longer guard it.
    victory_gpu::title_memory_remapped(base, len);
    // mac: stage 2's counts of pages at two or more addresses, if kept.
    let (counting, mut twice) = (victory_gpu::physical_counts(), [0; 2]);
    for k in 0..len / PAGE {
        let shown = physical.shown.entry(slice.key(k)).or_default();
        // Pages shown elsewhere already: guarded here too if they are there.
        // mac (`VICTORY_XMEM_STATS=1`; a thread-local load without it): the list's length, for the mappings' line.
        victory_gpu::map_time::shown(shown.len(), false);
        victory_gpu::title_memory_aliased(base + k * PAGE, shown);
        shown.push(base + k * PAGE);
        if counting {
            let [d, e] = victory_gpu::physical_shown_delta(shown.len() - 1, shown.len());
            twice = [twice[0] + d, twice[1] + e];
        }
    }
    if counting {
        victory_gpu::physical_shown_changed(twice);
    }
    // mac: `VICTORY_PHYSICAL_RUNS` counts what refreshes copy from runs of a section's pages.
    if let Some(metal) = &slice.section.metal {
        let (handle, offset, gpu) = metal.slice(slice.index * PAGE);
        // (With a portion of `VICTORY_XMEM_WRAPS` open, at its half's end: [`wraps`].)
        wraps::mapped((base, len, handle, offset, gpu, Arc::as_ptr(&slice.section) as usize, slice.index), None);
    } else {
        victory_gpu::physical_mapped(base, len, Arc::as_ptr(&slice.section) as usize, slice.index);
    }
    // mac: stage 2's GPU side (`=gpu`): the tiles the view's pages are.
    if victory_gpu::physical_gpu_mode() {
        let heap = slice
            .section
            .shared
            .as_ref()
            .and_then(victory_gpu::PhysicalHeap::id);
        victory_gpu::alias_physical_mapped(base, len, heap, slice.index as u32);
    }
    physical.views.insert(base, (len, slice));
    true
}

/// mac: points the title view `[base, base + len)`, just mapped from page
/// `index` of a heap-backed section, at the heap's pages
/// (`VICTORY_ALIAS_PHYSICAL=cpu`, VIctory-macOS #275), with one retry.
/// There is no safe fallback when both fail: the view left on the section's
/// file would show other bytes than the heap does at the pages' other
/// addresses and to DirectStorage. So the title's map fails, as #275's
/// does; the first failure also goes to `crashes.log`.
fn view_on_heap(shared: &victory_gpu::PhysicalHeap, base: usize, index: usize, len: usize) -> bool {
    #[cfg(test)]
    let refused = || tests::REFUSE_REMAPS.with(|n| n.replace(n.get().saturating_sub(1)) > 0);
    #[cfg(not(test))]
    let refused = || false;
    // SAFETY: this live view is ours. The slice will hold the backing heap
    // until the view is unmapped.
    let remap = || !refused() && unsafe { shared.alias_view(base, index * PAGE, len) };
    if remap() {
        return true;
    }
    let again = remap();
    victory_gpu::physical_view_remap_retried(!again);
    if !again {
        static FAILED: AtomicUsize = AtomicUsize::new(0);
        let text = format!(
            "VIctory: VICTORY_ALIAS_PHYSICAL: remapping a title view of physical pages onto its section's heap failed \
             twice (at {base:#x}, {len} bytes from page {index}); the title's XMemMapPhysicalPages or page-mapping \
             copy fails there, since a view left on the section's file would hold other bytes than the heap at the \
             pages' other addresses."
        );
        // The first ten in the log, the first in `crashes.log` too; all are
        // counted in the physical pages line.
        let n = FAILED.fetch_add(1, Ordering::Relaxed);
        if n < 10 {
            tracing::error!("{text}");
        }
        if n == 0 {
            victory_loader::log_crash(&text);
        }
    }
    again
}

/// Commits the section pages a view shows (once per page, whichever view).
fn commit(base: usize, len: usize) -> bool {
    if on_wine() {
        return true; // sections are committed whole there
    }
    // SAFETY: `[base, base + len)` is a view of a reserved section.
    if !unsafe { VirtualAlloc(base as *const c_void, len, MEM_COMMIT, PAGE_READWRITE) }.is_null() {
        return true;
    }
    commit_refused(len, "physical pages", std::io::Error::last_os_error());
    false
}

/// Reports memory the host would not give: at the Windows commit limit to
/// `crashes.log`, since the title usually faults soon after on the null it
/// gets; otherwise as a warning.
fn commit_refused(len: usize, what: &str, error: std::io::Error) {
    if error.raw_os_error() == Some(ERROR_COMMITMENT_LIMIT as i32) {
        victory_loader::log_crash(&commit_limit_message(
            len,
            what,
            &error,
            system_commit().as_ref(),
        ));
    } else {
        tracing::warn!(len, %error, "committing {what} failed");
    }
}

/// Reports to `crashes.log` that the host allocator refused `len_bytes` of
/// APU heap memory. There is no Windows error code to give: `std::alloc`
/// allocates with `HeapAlloc`, which does not set one when it fails.
pub(crate) fn report_allocator_refusal(len_bytes: usize) {
    victory_loader::log_crash(&allocator_refusal_message(
        len_bytes,
        system_commit().as_ref(),
    ));
}

/// The system commit, if Windows reports it.
fn system_commit() -> Option<PERFORMANCE_INFORMATION> {
    let mut info = PERFORMANCE_INFORMATION {
        cb: size_of::<PERFORMANCE_INFORMATION>() as u32,
        ..Default::default()
    };
    // SAFETY: the buffer and size describe a writable PERFORMANCE_INFORMATION.
    (unsafe { K32GetPerformanceInfo(&mut info, info.cb) } != 0).then_some(info)
}

fn commit_limit_message(
    len: usize,
    what: &str,
    error: &std::io::Error,
    info: Option<&PERFORMANCE_INFORMATION>,
) -> String {
    refusal_message(
        format_args!(
            "Windows commit limit reached while committing {len} bytes of {what}: {error}"
        ),
        info,
    )
}

fn allocator_refusal_message(len_bytes: usize, info: Option<&PERFORMANCE_INFORMATION>) -> String {
    refusal_message(
        format_args!("the host allocator refused {len_bytes} bytes of APU heap memory"),
        info,
    )
}

/// What the host refused, then the system commit and what the user can do.
fn refusal_message(
    refusal: std::fmt::Arguments<'_>,
    info: Option<&PERFORMANCE_INFORMATION>,
) -> String {
    let mut message = format!("VIctory: {refusal}.\n");
    if let Some(info) = info {
        use std::fmt::Write;

        let committed = info.CommitTotal * info.PageSize / MIB;
        let limit = info.CommitLimit * info.PageSize / MIB;
        let _ = writeln!(
            message,
            "System commit: {committed} MiB of {limit} MiB in use."
        );
    }
    message.push_str(
        "Close other applications or increase the Windows paging file size, then retry.\n",
    );
    message
}

/// Returns `[base, base + len)` to placeholders; views reaching past it
/// are mapped again outside it.
fn unmap(physical: &mut Physical, base: usize, len: usize, detach: bool) {
    unmap_as(physical, base, len, detach, false);
}

/// [`unmap`]; `over`: for a mapping over the range (`VICTORY_STREAMED_FINAL`
/// counts those apart).
fn unmap_as(physical: &mut Physical, base: usize, len: usize, detach: bool, over: bool) {
    // No bytes: no view to return. The search below would still find the
    // view holding `base` and cut it in two there, and its range of views
    // starting inside would run backwards (which `BTreeMap` panics on).
    if len == 0 {
        return;
    }
    let end = base + len;
    // Views do not overlap: the one holding `base`, then those starting
    // inside (the GPU's page mappings make one view per page).
    let first = physical
        .views
        .range(..=base)
        .next_back()
        .filter(|(at, (size, _))| *at + size > base)
        .map(|(at, _)| *at);
    let hit: Vec<usize> = first
        .into_iter()
        .chain(physical.views.range(base + 1..end).map(|(at, _)| *at))
        .collect();
    // mac (`VICTORY_STREAMED_FINAL`, log only; one load without it): only
    // where views were (the review I7).
    if !hit.is_empty() {
        victory_gpu::streamed::unmapped(base, len, over);
    }
    for at in hit {
        let Some((size, slice)) = physical.views.remove(&at) else {
            continue;
        };
        if let Some(metal) = &slice.section.metal
            && in_direct_reservation(at, size)
        {
            let lo = at.max(base);
            let hi = (at + size).min(end);
            // mac (`VICTORY_XMEM_WRAPS`, [`wraps`]; a thread-local load without it): an open portion
            // took the wrap out already, with the others of its first half.
            let wait_serial = wraps::gone(at).unwrap_or_else(|| victory_gpu::metal_memory_unmapping_physical(at, size));
            victory_gpu::physical_unmapped(at);
            let (counting, mut twice) = (victory_gpu::physical_counts(), [0; 2]);
            for page in (lo..hi).step_by(PAGE) {
                let k = (page - at) / PAGE;
                let key = slice.key(k);
                if let Some(serial) = wait_serial {
                    physical
                        .unmapped_until
                        .entry(key)
                        .and_modify(|s| *s = (*s).max(serial))
                        .or_insert(serial);
                }
                if let Some(addresses) = physical.shown.get_mut(&key) {
                    let before = addresses.len();
                    victory_gpu::map_time::shown(before, true);
                    addresses.retain(|&a| a != page);
                    if counting {
                        let [d, e] = victory_gpu::physical_shown_delta(before, addresses.len());
                        twice = [twice[0] + d, twice[1] + e];
                    }
                    if addresses.is_empty() {
                        physical.shown.remove(&key);
                    }
                }
            }
            if counting {
                victory_gpu::physical_shown_changed(twice);
            }
            victory_gpu::title_memory_remapped(lo, hi - lo);
            if detach {
                // mac (`VICTORY_XMEM_STATS=1`): the system's remap, timed for the mappings' line.
                let span = victory_gpu::map_time::start();
                // SAFETY: `[lo, hi)` is inside a direct Metal reservation owned by the title.
                unsafe { victory_gpu::metal_detach_view(lo, hi - lo) };
                victory_gpu::map_time::stop(span, victory_gpu::map_time::Part::System);
            }
            // mac (`VICTORY_XMEM_STATS=1`; a thread-local load without it): a
            // view longer than what goes is taken out whole and what is left
            // of it put back: counted for the mappings' line.
            if at < lo || hi < at + size {
                victory_gpu::map_time::cut_view();
            }
            // Untouched remnants stay mapped in hardware; restore their metadata only.
            if at < lo {
                let left_len = lo - at;
                let (handle, offset, gpu) = metal.slice(slice.index * PAGE);
                // (With a portion of `VICTORY_XMEM_WRAPS` open, at its half's end: [`wraps`].)
                wraps::mapped((at, left_len, handle, offset, gpu, Arc::as_ptr(&slice.section) as usize, slice.index), Some(wait_serial));
                physical.views.insert(at, (left_len, slice.clone()));
            }
            if hi < at + size {
                let right_len = at + size - hi;
                let right_index = slice.index + (hi - at) / PAGE;
                let (handle, offset, gpu) = metal.slice(right_index * PAGE);
                wraps::mapped((hi, right_len, handle, offset, gpu, Arc::as_ptr(&slice.section) as usize, right_index), Some(wait_serial));
                physical.views.insert(
                    hi,
                    (
                        right_len,
                        Slice {
                            index: right_index,
                            section: slice.section.clone(),
                        },
                    ),
                );
            }
            continue;
        }
        let wait_serial = if slice.section.metal.is_some() {
            victory_gpu::metal_memory_unmapping_physical(at, size)
        } else {
            victory_gpu::metal_memory_unmapping(at, size);
            None
        };
        victory_gpu::physical_unmapped(at);
        // mac: stage 2's GPU side (`=gpu`); the remnants are mapped again below.
        if victory_gpu::physical_gpu_mode() {
            victory_gpu::alias_physical_unmapped(at, size);
        }
        // mac: stage 2's counts of pages at two or more addresses, if kept.
        let (counting, mut twice) = (victory_gpu::physical_counts(), [0; 2]);
        for k in 0..size / PAGE {
            let key = slice.key(k);
            let page = at + k * PAGE;
            if let Some(serial) = wait_serial
                && page >= base
                && page < end
            {
                physical
                    .unmapped_until
                    .entry(key)
                    .and_modify(|s| *s = (*s).max(serial))
                    .or_insert(serial);
            }
            if let Some(addresses) = physical.shown.get_mut(&key) {
                let before = addresses.len();
                victory_gpu::map_time::shown(before, true);
                addresses.retain(|&a| a != page);
                if counting {
                    let [d, e] = victory_gpu::physical_shown_delta(before, addresses.len());
                    twice = [twice[0] + d, twice[1] + e];
                }
                if addresses.is_empty() {
                    physical.shown.remove(&key);
                }
            }
        }
        if counting {
            victory_gpu::physical_shown_changed(twice);
        }
        victory_gpu::title_memory_remapped(at, size);
        // mac (`VICTORY_XMEM_STATS=1`): the system's unmap of the view, timed for the mappings' line.
        // (The call alone: the views put back below are not in it.)
        let span = victory_gpu::map_time::start();
        // SAFETY: a view we mapped; it becomes a placeholder again.
        unsafe {
            UnmapViewOfFile2(
                GetCurrentProcess(),
                MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: at as *mut c_void,
                },
                MEM_PRESERVE_PLACEHOLDER,
            )
        };
        victory_gpu::map_time::stop(span, victory_gpu::map_time::Part::Address);
        if at < base {
            map(physical, at, base - at, slice.clone());
        }
        if at + size > end {
            let index = slice.index + (end - at) / PAGE;
            map(physical, end, at + size - end, Slice { index, ..slice });
        }
    }
}

/// The oldest layout we know; newer titles pass other flag values (Minecraft
/// 0x20000001) and read the same leading fields.
#[repr(C)]
#[derive(Debug, Default)]
pub struct WorkingSet {
    pub title_limit: usize,
    pub title_used: usize,
    pub tools_limit: usize,
    pub tools_used: usize,
    pub stack_used: u32,
    pub physical_pages: u32,
    pub gpu_optimal_limit: usize,
    pub gpu_optimal_used: usize,
    pub tools_gpu_optimal_limit: usize,
    pub tools_gpu_optimal_used: usize,
    pub kernel_pool_used: u32,
    pub kernel_pool_limit: u32,
}

/// The title's budget and what it is told it uses ([`told_used`]: by
/// default our process's `PagefileUsage`, which this Wine gives as the
/// process's whole virtual size, reservations and all: 41 GiB for a bare
/// test process, 105 after reserving 64 GiB, unchanged by commits and
/// touches; so the title has been told its memory is many times over its
/// limit). No tools memory: a retail console.
// shortcut: all fields are filled whatever the flags ask for, and use is
// not split by bandwidth class (GPU-optimal use reads 0); track
// allocations per class if a title budgets from that field.
pub extern "system" fn XMemGetWorkingSetStatistics(_which: u32, out: *mut WorkingSet) -> BOOL {
    if out.is_null() {
        return 0;
    }
    let (commit, resident) = our_memory();
    let (used, limit) = (told_used(commit, resident, told_rule()), title_limit());
    let stats = WorkingSet {
        title_limit: limit,
        title_used: used,
        gpu_optimal_limit: victory_gpu::console::current().title_memory().0,
        ..Default::default()
    };
    // SAFETY: checked non-null; the title passes room for the structure.
    unsafe { out.write(stats) };
    told::note(told::WORKING_SET, [commit as u64, used as u64, limit as u64, resident as u64]);
    1
}

/// Our process's `PagefileUsage` (this Wine: its virtual size) and
/// `WorkingSetSize` (resident: the title's memory and ours, the translator,
/// the mirrors, what of Metal's the process holds).
fn our_memory() -> (usize, usize) {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    (counters.PagefileUsage, counters.WorkingSetSize)
}

/// The title's budget: its console's title memory, less what it handed to the system.
fn title_limit() -> usize {
    let (gpu_optimal, standard) = victory_gpu::console::current().title_memory();
    gpu_optimal + standard - TRANSFERRED.load(Ordering::Relaxed)
}

/// mac: `VICTORY_XMEM_TITLE_USED=<MiB>[,<cap MiB>]` (off by default): the
/// title is told it uses `<MiB>`; and its whole limit once our process's
/// resident memory is over the cap (14,336 MiB unless given), so that a
/// title told it has room does not take us over what the Mac gives (16 GiB
/// at the peak, code 8): the guard goes by what the process holds, not by
/// what the title is told. As (told, cap) in bytes.
///
/// Why a set figure: `PagefileUsage` is the virtual size here (see
/// [`XMemGetWorkingSetStatistics`]), nothing to take an offset from; the
/// resident size is the title's and ours together (the translator's
/// tables, the mirrors), with no steady share of ours to take off; and the
/// title's own commit goes through XMemAlloc, its VirtualAlloc, physical
/// pages, placeholders and views, none counted apart (a count that misses
/// a path tells it less than it uses, with no bound). A set figure under
/// the limit says "room, but not much"; the cap answers for the real
/// memory. Both sizes are in the "xmem title memory" line to set it by.
fn told_rule() -> Option<(usize, usize)> {
    static RULE: OnceLock<Option<(usize, usize)>> = OnceLock::new();
    *RULE.get_or_init(|| {
        let value = std::env::var("VICTORY_XMEM_TITLE_USED").ok()?;
        let rule = parse_told_rule(&value);
        match rule {
            Some((offset, cap)) => tracing::info!(
                offset_mib = offset >> 20,
                cap_mib = cap >> 20,
                "VICTORY_XMEM_TITLE_USED: the title is told it uses our commit less the offset, all of it over the cap"
            ),
            None => tracing::warn!(value, "VICTORY_XMEM_TITLE_USED: not <MiB>[,<cap MiB>]: off"),
        }
        rule
    })
}

fn parse_told_rule(value: &str) -> Option<(usize, usize)> {
    let mut parts = value.split(',').map(str::trim);
    let told: usize = parts.next()?.parse().ok()?;
    let cap: usize = match parts.next() {
        Some(cap) => cap.parse().ok()?,
        None => 14_336,
    };
    (told > 0 && parts.next().is_none()).then_some((told << 20, cap << 20))
}

/// What the title is told it uses ([`told_rule`]): without the switch our
/// `PagefileUsage` (`commit`) as before; with it the set figure, or the
/// whole limit (at least) once our resident size is over the cap.
fn told_used(commit: usize, resident: usize, rule: Option<(usize, usize)>) -> usize {
    match rule {
        None => commit,
        Some((told, cap)) if resident <= cap => told,
        Some(_) => title_limit().max(commit.min(resident)),
    }
}

/// mac: `VICTORY_XMEM_CONSOLE_STATUS=1` (off by default): the title's
/// `GlobalMemoryStatusEx` gives the console's memory, not the Mac's: its
/// total ([`victory_gpu::console::Console::total_memory`]) as physical and
/// page file, and as available the title's budget less what it is told it
/// uses ([`told_used`], as `XMemGetWorkingSetStatistics` tells it). Without
/// it the host's answer (Wine's: the Mac's 32 GiB, a few GiB available
/// under load) goes to the title as it is.
fn console_status() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_XMEM_CONSOLE_STATUS").is_ok_and(|v| v == "1"))
}

/// The title's `GlobalMemoryStatusEx` ([`console_status`]).
extern "system" fn title_global_memory_status(status: *mut MEMORYSTATUSEX) -> BOOL {
    // SAFETY: the title's own argument (the host checks it and its length).
    let ok = unsafe { GlobalMemoryStatusEx(status) };
    if ok == 0 {
        return ok;
    }
    // SAFETY: the host filled it.
    let s = unsafe { &mut *status };
    if console_status() {
        let total = victory_gpu::console::current().total_memory() as u64;
        let (commit, resident) = our_memory();
        let used = told_used(commit, resident, told_rule()) as u64;
        let avail = (title_limit() as u64).saturating_sub(used).min(total);
        s.ullTotalPhys = total;
        s.ullAvailPhys = avail;
        s.ullTotalPageFile = total;
        s.ullAvailPageFile = avail;
        s.dwMemoryLoad = ((total - avail) * 100 / total) as u32;
    }
    told::note(told::STATUS, [s.ullTotalPhys, s.ullAvailPhys, u64::from(s.dwMemoryLoad), 0]);
    ok
}

/// [`title_global_memory_status`] for the title's imports of `GlobalMemoryStatusEx`.
pub(crate) fn memory_status_module() -> HleModule {
    HleModule {
        name: "xmem-memory-status",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-sysinfo-*"],
        exports: vec![crate::HleExport {
            name: "GlobalMemoryStatusEx",
            address: title_global_memory_status as *const () as usize,
        }],
    }
}

/// mac: what the title is told of memory, one line at most every 5 s
/// ("xmem title memory"): calls of each since the last line, the last
/// answer, and where the first call came from.
mod told {
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::{Mutex, OnceLock};

    pub(super) const WORKING_SET: usize = 0;
    pub(super) const STATUS: usize = 1;
    static CALLS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    /// The last answer: our PagefileUsage, told used, limit, resident; total, available, load.
    static LAST: [[AtomicU64; 4]; 2] = [const { [const { AtomicU64::new(0) }; 4] }; 2];
    static FIRST: [OnceLock<String>; 2] = [const { OnceLock::new() }; 2];

    /// The return addresses above this, as `module+rva`: ours first (how many
    /// of them inlining leaves is the build's), then the title's.
    fn callers() -> String {
        use windows_sys::Win32::System::Diagnostics::Debug::RtlCaptureStackBackTrace;
        let mut frames = [std::ptr::null_mut(); 6];
        // SAFETY: fills at most `frames.len()` return addresses.
        let n = unsafe { RtlCaptureStackBackTrace(1, frames.len() as u32, frames.as_mut_ptr(), std::ptr::null_mut()) };
        let names: Vec<_> = frames[..usize::from(n)].iter().map(|&f| victory_loader::locate(f as usize)).collect();
        names.join(" < ")
    }

    pub(super) fn note(which: usize, answer: [u64; 4]) {
        CALLS[which].fetch_add(1, Relaxed);
        for (to, v) in LAST[which].iter().zip(answer) {
            to.store(v, Relaxed);
        }
        FIRST[which].get_or_init(callers);
        static AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
        let Ok(mut at) = AT.try_lock() else { return };
        if at.is_some_and(|t| t.elapsed().as_secs() < 5) {
            return;
        }
        let secs = at.map_or(5.0, |t| t.elapsed().as_secs_f64());
        *at = Some(std::time::Instant::now());
        drop(at);
        let mib = |v: &AtomicU64| v.load(Relaxed) as f64 / 1048576.0;
        let [ws, st] = [&CALLS[0], &CALLS[1]].map(|c| c.swap(0, Relaxed) as f64 / secs);
        let rule = super::told_rule().map_or("off".to_owned(), |(t, c)| format!("{} MiB, cap {} MiB resident", t >> 20, c >> 20));
        tracing::info!(
            "xmem title memory: XMemGetWorkingSetStatistics {ws:.1}/s, our PagefileUsage (virtual size here) {:.0} MiB, resident {:.0} MiB, \
             told used {:.0} MiB of limit {:.0} MiB \
             (VICTORY_XMEM_TITLE_USED {rule}); GlobalMemoryStatusEx {st:.1}/s, told total {:.0} MiB, available {:.0} MiB, load {}% \
             ({}, VICTORY_XMEM_CONSOLE_STATUS); first called from: working set {}, status {}",
            mib(&LAST[0][0]),
            mib(&LAST[0][3]),
            mib(&LAST[0][1]),
            mib(&LAST[0][2]),
            mib(&LAST[1][0]),
            mib(&LAST[1][1]),
            LAST[1][2].load(Relaxed),
            if super::console_status() { "the console's" } else { "the host's" },
            FIRST[0].get().map_or("-", String::as_str),
            FIRST[1].get().map_or("-", String::as_str),
        );
    }
}

/// Hands title memory (standard, in 2 MiB pages) to the system. The other
/// transfers involve tools memory, which a retail console has none of.
pub extern "system" fn XMemTransferMemory(kind: u32, size: usize) -> BOOL {
    const TITLE_TO_SYSTEM: u32 = 0;
    tracing::info!(kind, size, "XMemTransferMemory");
    if size == 0 {
        return 1;
    }
    let Some(size) = size.checked_next_multiple_of(2 * MIB) else {
        return 0;
    };
    let standard = victory_gpu::console::current().title_memory().1;
    let moved = kind == TITLE_TO_SYSTEM
        && TRANSFERRED
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |t| {
                t.checked_add(size).filter(|&t| t <= standard)
            })
            .is_ok();
    moved.into()
}

/// Hooks the title's `VirtualFree` so Metal unwraps any GPU buffer covering
/// the allocation before the OS frees or recycles the address range.
extern "system" fn title_virtual_free(address: *mut c_void, size: usize, kind: u32) -> BOOL {
    const MEM_COALESCE_PLACEHOLDERS: u32 = 1;
    if kind & (MEM_PRESERVE_PLACEHOLDER | MEM_COALESCE_PLACEHOLDERS) != 0 {
        if in_direct_reservation(address as usize, size.max(1)) {
            return 1;
        }
    } else {
        if kind & MEM_RELEASE != 0 && size == 0 {
            let res_len = DIRECT_RESERVATIONS
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&(address as usize))
                .map(|&end| end.saturating_sub(address as usize));
            if let Some(res_len) = res_len {
                unmap(&mut physical(), address as usize, res_len, false);
                let _ = take_direct_reservation(address as usize);
                victory_gpu::metal_physical_released(address as usize);
                note_release(RELEASE_DIRECT, 0);
            } else if let Some(end) = PLACEHOLDER_RESERVATIONS
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&(address as usize))
            {
                // mac: views still in a placeholder reservation the title lets go.
                let at = address as usize;
                let mut physical = physical();
                let views = physical.views.range(at..end).count();
                if views > 0 && unmap_placeholder_on_free() {
                    unmap(&mut physical, at, end - at, false);
                }
                drop(physical);
                note_release(RELEASE_PLACEHOLDER, views);
            } else {
                note_release(RELEASE_OTHER, 0);
            }
        }
        let len = if kind & MEM_RELEASE != 0 { 0 } else { size };
        victory_gpu::metal_memory_unmapping(address as usize, len);
    }
    // SAFETY: the title's own arguments.
    unsafe { VirtualFree(address, size, kind) }
}

/// [`title_virtual_free`] for the title's imports of `VirtualFree`.
pub(crate) fn virtual_free_module() -> HleModule {
    HleModule {
        name: "xmem-virtual-free",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-memory-*"],
        exports: vec![crate::HleExport {
            name: "VirtualFree",
            address: title_virtual_free as *const () as usize,
        }],
    }
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "xmem",
        dlls: &["xmem.dll"],
        exports: vec![
            hle_export!(XMemAlloc),
            hle_export!(XMemFree),
            hle_export!(XMemAllocDefault),
            hle_export!(XMemFreeDefault),
            hle_export!(XMemIsToolsMemAvailable),
            hle_export!(XMemAllocatePhysicalPages),
            hle_export!(XMemFreePhysicalPages),
            hle_export!(XMemMapPhysicalPages),
            hle_export!(XMemMapPhysicalPagesScatter),
            hle_export!(XMemVirtualAlloc),
            hle_export!(XMemVirtualQuery),
            hle_export!(XMemGetWorkingSetStatistics),
            hle_export!(XMemTransferMemory),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// mac (`VICTORY_XMEM_BATCH`): the last entry of an address wins, as one
    /// page at a time has it; addresses in a row that all map or all unmap
    /// are one run, whatever the order they came in.
    #[test]
    fn scatter_runs_keep_the_last_entry_of_an_address() {
        use scatter_batch::{Mode, parse, runs};
        let at = |k: usize| 0x1000_0000 + k * PAGE;
        assert_eq!((parse(Some("1")), parse(Some("check")), parse(Some("0")), parse(None)), (Mode::On, Mode::Check, Mode::Off, Mode::Off));
        // Out of order, address 1 twice (7, then 9: 9 wins), an unmap at 3, a gap before 6.
        let entries = [(at(2), 8), (at(1), 7), (at(0), 5), (at(1), 9), (at(3), 0), (at(4), 0), (at(6), 4)];
        let (last, by_runs) = runs(&entries);
        assert_eq!(last, [(at(0), 5), (at(1), 9), (at(2), 8), (at(3), 0), (at(4), 0), (at(6), 4)]);
        assert_eq!(by_runs, [(at(0), vec![5, 9, 8]), (at(3), vec![0, 0]), (at(6), vec![4])]);
        // An address mapped and then unmapped in one call: unmapped.
        assert_eq!(runs(&[(at(0), 5), (at(0), 0)]).0, [(at(0), 0)]);
        assert_eq!(runs(&[]).1, []);
    }

    /// mac (`VICTORY_XMEM_STATS=1`): pages in a row at addresses in a row
    /// are one run; and the line's words.
    #[test]
    fn scatter_entries_in_a_row_are_one_run() {
        let at = |k: usize| 0x1000_0000 + k * PAGE;
        // Three in a row, a gap in the addresses, two in a row, a gap in the pages.
        let addresses = [at(0), at(1), at(2), at(5), at(6), at(7)];
        let pages = [10, 11, 12, 13, 14, 40];
        assert_eq!(scatter_stats::runs_of(addresses.into_iter(), Some(&pages)), 3);
        // An unmap (no pages): by the addresses alone.
        assert_eq!(scatter_stats::runs_of(addresses.into_iter(), None), 2);
        assert_eq!(scatter_stats::runs_of(std::iter::empty(), None), 0);
        let mut by_pages = [0u64; 24];
        (by_pages[0], by_pages[9]) = (3, 2);
        assert_eq!(
            scatter_stats::line(5, 1, 1_157, 40, 577, &by_pages, 180_000_000, 170_500_000),
            "xmem scatter: 5 calls (1 of them unmap), 1157 pages (half of the calls under 2 pages, the most 577), 40 runs if pages in a row went as one; 180.0 ms in all, 155.6 us a page, the longest call 170.50 ms"
        );
    }

    #[test]
    fn page_numbers_freed_are_given_again_past_the_title_s_21_bits() {
        let mut table = Physical {
            next_page: PAGE_LIMIT - 2 * FRAMES,
            ..Default::default()
        };
        // The last numbers that fit, as before.
        assert_eq!(table.take(2), Some(PAGE_LIMIT - 2 * FRAMES));
        assert_eq!(table.next_page, PAGE_LIMIT);
        // Then the lowest free run, still packed into 21 bits.
        assert_eq!(table.take(3), Some(FIRST_PAGE));
        assert_eq!(table.take(usize::MAX), None);
        let f = |k: usize| FIRST_PAGE + k * FRAMES;
        assert_eq!(free_run([f(0), f(1), f(3)], FRAMES), Some(f(2)));
        assert_eq!(free_run([f(0), f(1), f(3)], 2 * FRAMES), Some(f(4)));
        assert_eq!(free_run([], PAGE_LIMIT - FIRST_PAGE), Some(FIRST_PAGE));
        assert_eq!(free_run([f(0)], PAGE_LIMIT - FIRST_PAGE), None);
        assert_eq!(free_run([], PAGE_LIMIT - FIRST_PAGE + FRAMES), None);
        let p = free_run([PAGE_LIMIT - FRAMES], FRAMES).unwrap();
        assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
    }

    /// The free runs kept as pages are given and freed give the same
    /// numbers as sorting every live one each time (`free_run`).
    #[test]
    fn kept_free_runs_give_what_sorting_the_live_numbers_gave() {
        let f = |k: usize| FIRST_PAGE + k * FRAMES;
        let mut runs = free_runs([f(0), f(1), f(3)]);
        assert_eq!(runs.iter().next(), Some((&f(2), &f(3))));
        assert_eq!(take_run(&mut runs.clone(), FRAMES), Some(f(2)));
        assert_eq!(take_run(&mut runs, 2 * FRAMES), Some(f(4)));
        free_number(&mut runs, f(3));
        free_number(&mut runs, f(3)); // twice: no change
        free_number(&mut runs, f(1));
        assert_eq!(runs.iter().next(), Some((&f(1), &f(4))));
        assert_eq!(
            free_runs([]).into_iter().collect::<Vec<_>>(),
            [(FIRST_PAGE, PAGE_LIMIT)]
        );

        // Numbers given and freed at random once they are given again.
        let mut table = Physical {
            next_page: PAGE_LIMIT,
            ..Default::default()
        };
        let mut live: Vec<usize> = Vec::new();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % m) as usize
        };
        // The low numbers mostly in use, so runs there are short and
        // scattered; one long run after them.
        for k in 0..20_000 {
            if k % 7 != 3 {
                table.pages.insert(f(k), dummy_slice());
                live.push(f(k));
            }
        }
        for round in 0..4000 {
            if round % 3 != 2 && !live.is_empty() {
                let number = live.swap_remove(next(live.len() as u64));
                table.free(number);
                // An unknown number freed changes nothing.
                table.free(PAGE_LIMIT + FRAMES);
            } else {
                let n = 1 + next(12);
                let mut used: Vec<usize> = table.pages.keys().copied().collect();
                used.sort_unstable();
                let want = free_run(used, n * FRAMES);
                assert_eq!(table.take(n), want, "round {round}, {n} pages");
                for k in 0..want.map_or(0, |_| n) {
                    let number = want.unwrap() + k * FRAMES;
                    table.pages.insert(number, dummy_slice());
                    live.push(number);
                }
            }
        }
    }

    /// Once the free runs are built they hold the top too: the bump and the
    /// runs once named the same numbers near [`PAGE_LIMIT`] twice.
    #[test]
    fn the_top_is_given_once_when_the_free_runs_hold_it() {
        let f = |k: usize| FIRST_PAGE + k * FRAMES;
        let total = (PAGE_LIMIT - FIRST_PAGE) / FRAMES;
        let mut table = Physical {
            next_page: PAGE_LIMIT - 2 * FRAMES,
            ..Default::default()
        };
        // Pages in use at the bottom; the runs are what is left of the rest.
        let mut given = vec![false; total];
        for k in 0..1024 {
            table.pages.insert(f(k), dummy_slice());
            given[k] = true;
        }
        // Every number given, marked: none may come out twice.
        let mut give = |table: &mut Physical, n: usize| {
            let Some(first) = table.take(n) else { return };
            for k in 0..n {
                let number = first + k * FRAMES;
                let index = (number - FIRST_PAGE) / FRAMES;
                assert!(!given[index], "page number {number:#x} given twice");
                given[index] = true;
            }
        };
        give(&mut table, 3); // builds the runs
        give(&mut table, 2); // the last two that fit the title's 21 bits
        give(&mut table, total - 1024 - 5); // the rest of the runs
        give(&mut table, 2); // at the top, where the old code gave them again
        assert!(given.iter().all(|&given| given));
    }

    /// A slice of no section, for tests that only count page numbers.
    fn dummy_slice() -> Slice {
        // Never dropped: no handle is closed.
        static NONE: LazyLock<Arc<Section>> = LazyLock::new(|| {
            Arc::new(Section {
                handle: std::ptr::null_mut(),
                size: 0,
                shared: None,
                metal: None,
                whole: OnceLock::new(),
            })
        });
        Slice {
            section: Arc::clone(&NONE),
            index: 0,
        }
    }

    fn query(address: *const c_void) -> BasicInformation {
        // SAFETY: plain data; zero is a valid value.
        let mut info: BasicInformation = unsafe { std::mem::zeroed() };
        // SAFETY: a pseudo handle needs no closing.
        let process = unsafe { GetCurrentProcess() };
        assert_eq!(XMemVirtualQuery(process, address, &mut info), 1);
        info
    }

    #[test]
    fn alloc_honours_alignment_and_frees() {
        for (field, align) in [(0, 16), (4, 16), (0xc, 4096), (0x10, 64 * 1024)] {
            let attributes = field << ALIGNMENT_SHIFT | 1 << 29; // a graphics type
            let p = XMemAlloc(100, attributes);
            assert!(!p.is_null());
            assert_eq!(p as usize % align, 0, "field {field:#x}");
            // SAFETY: 100 bytes were allocated.
            unsafe { p.cast::<u8>().write_bytes(0xab, 100) };
            XMemFree(p, attributes);
        }
        let p = XMemAlloc(4096, ALLOC_32BIT);
        assert!(!p.is_null() && (p as usize) < 1 << 32);
        XMemFree(p, ALLOC_32BIT);
    }

    #[test]
    fn virtual_alloc_meets_console_constraints() {
        const GPU_READ_WRITE: u32 = 0x2000;
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            4 * MIB,
            PAGES_2M | MEM_RESERVE | MEM_COMMIT,
            GRAPHICS | 7 << 12, // 40-bit addresses
            PAGE_READWRITE | GPU_READ_WRITE,
        );
        assert!(!p.is_null());
        assert_eq!(p as usize % (2 * MIB), 0);
        assert!((p as usize) < 1 << 40);
        let info = query(p);
        assert_eq!(info.host.State, MEM_COMMIT);
        assert_eq!(info.host.Protect, PAGE_READWRITE);
        assert_eq!(info.flags & GRAPHICS, GRAPHICS);
        // Write-watched, for the GPU side's copies.
        let (mut found, mut count, mut granularity) = ([0usize; 4], 4, 0);
        // SAFETY: room for `count` addresses.
        let watched = unsafe {
            windows_sys::Win32::System::Memory::GetWriteWatch(
                0,
                p,
                4 * MIB,
                found.as_mut_ptr().cast(),
                &mut count,
                &mut granularity,
            )
        };
        // Not under Rosetta (`victory_gpu::fault_tracking`).
        assert_eq!(watched == 0, victory_gpu::fault_tracking());
        // SAFETY: our own reservation.
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
        assert_eq!(query(p).flags, 0);
        // No address field: above the 32-bit range and below 2^40, where
        // the console keeps it.
        let p = XMemVirtualAlloc(
            std::ptr::null_mut(),
            16 << 30,
            MEM_RESERVE,
            GRAPHICS,
            PAGE_NOACCESS,
        );
        assert!(!p.is_null() && (p as usize) >= 1 << 32, "{p:p}");
        assert!((p as usize) + (16 << 30) <= 1 << 40, "{p:p}");
        // SAFETY: our own reservation.
        assert_ne!(unsafe { VirtualFree(p, 0, MEM_RELEASE) }, 0);
    }

    #[test]
    fn transfers_shrink_the_title_budget() {
        let mut before = WorkingSet::default();
        assert_eq!(XMemGetWorkingSetStatistics(0x2000_0001, &mut before), 1);
        assert!(before.title_used > 0);
        assert_eq!(XMemTransferMemory(0, 128 * MIB - 1), 1);
        assert_eq!(XMemTransferMemory(2, MIB), 0, "no tools memory");
        let standard = victory_gpu::console::current().title_memory().1;
        assert_eq!(XMemTransferMemory(0, standard), 0, "over budget");
        let mut after = WorkingSet::default();
        XMemGetWorkingSetStatistics(0x2000_0001, &mut after);
        assert_eq!(before.title_limit - after.title_limit, 128 * MIB);
    }

    #[test]
    fn the_title_is_told_the_set_figure_and_its_whole_limit_over_the_cap() {
        const MIB: usize = 1 << 20;
        assert_eq!(parse_told_rule("5500"), Some((5500 * MIB, 14_336 * MIB)));
        assert_eq!(parse_told_rule(" 5500 , 12000 "), Some((5500 * MIB, 12_000 * MIB)));
        for bad in ["", "0", "x", "5500,y", "1,2,3"] {
            assert_eq!(parse_told_rule(bad), None, "{bad:?}");
        }
        let (virtual_size, resident) = (100_000 * MIB, 9000 * MIB);
        assert_eq!(told_used(virtual_size, resident, None), virtual_size, "off: PagefileUsage as before");
        let rule = parse_told_rule("5500,12000");
        assert_eq!(told_used(virtual_size, resident, rule), 5500 * MIB);
        assert_eq!(told_used(virtual_size, 12_000 * MIB, rule), 5500 * MIB, "at the cap: still the figure");
        let over = told_used(virtual_size, 12_001 * MIB, rule);
        assert_eq!(over, title_limit().max(12_001 * MIB), "over the cap: full, by the resident size");
    }

    #[test]
    fn this_wine_gives_the_virtual_size_as_pagefile_usage() {
        // What XMemGetWorkingSetStatistics told the title: a bare test
        // process's virtual size (41 GiB, 16 December; a reservation of 64
        // GiB took it to 105, a commit and touches did not move it) is over
        // any title limit, its resident size far under.
        let (pagefile, resident) = our_memory();
        assert!(pagefile > title_limit(), "a bare process is told it is over its limit: {pagefile}");
        assert!(resident < pagefile / 4, "{resident} of {pagefile}");
    }

    #[test]
    fn without_the_switch_the_title_gets_the_host_s_memory_status() {
        // SAFETY: zeroed is a valid MEMORYSTATUSEX.
        let mut ours: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        ours.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
        let mut host = MEMORYSTATUSEX { ..ours };
        assert_ne!(title_global_memory_status(&mut ours), 0);
        // SAFETY: a sized structure.
        assert_ne!(unsafe { GlobalMemoryStatusEx(&mut host) }, 0);
        assert!(!console_status());
        assert_eq!(ours.ullTotalPhys, host.ullTotalPhys, "the host's total, untouched");
        let mut short = MEMORYSTATUSEX { dwLength: 8, ..ours };
        assert_eq!(title_global_memory_status(&mut short), 0, "a wrong length is the host's to refuse");
    }

    #[test]
    fn statistics_have_the_console_layout() {
        assert_eq!(size_of::<WorkingSet>(), 0x50);
        assert_eq!(size_of::<BasicInformation>(), 0x40);
        assert_eq!(std::mem::offset_of!(WorkingSet, gpu_optimal_limit), 0x28);
    }

    #[test]
    fn commit_limit_report_includes_request_and_system_commit() {
        let error = std::io::Error::from_raw_os_error(ERROR_COMMITMENT_LIMIT as i32);
        let info = PERFORMANCE_INFORMATION {
            CommitTotal: 512,
            CommitLimit: 768,
            PageSize: 4096,
            ..Default::default()
        };
        let report = commit_limit_message(4 * MIB, "physical pages", &error, Some(&info));
        assert!(report.contains("4194304 bytes of physical pages"));
        assert!(report.contains("2 MiB of 3 MiB in use"));
        let fallback = commit_limit_message(4 * MIB, "virtual memory", &error, None);
        assert!(fallback.contains("4194304 bytes of virtual memory"));
        for report in [&report, &fallback] {
            assert!(report.contains("os error 1455"));
            assert!(report.contains("Windows paging file size"));
        }
        assert!(!fallback.contains("System commit:"));
    }

    thread_local! {
        /// Views this thread mapped for the title (`map`).
        pub(super) static MAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// mac: how many of this thread's next remaps of a view onto its
        /// section's heap fail (`view_on_heap`).
        pub(super) static REFUSE_REMAPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// mac: whether this test process runs with `VICTORY_ALIAS_PHYSICAL=cpu`
    /// (with `VICTORY_ALIAS_BUFFERS=1` and `VICTORY_COPY_ORDER=split`, which
    /// it needs): then its sections must be heap-backed, or the switch did
    /// not take. The values whose sections get heaps (victory-gpu's
    /// `AliasPhysical::heaps`).
    fn forced_heap() -> bool {
        std::env::var("VICTORY_ALIAS_PHYSICAL").is_ok_and(|v| {
            matches!(
                v.trim(),
                "cpu" | "gpu" | "gpu-tiles" | "gpu-single" | "verify" | "verify-tiles"
                    | "gpu-sections" | "verify-sections" | "gpu-ranges-old" | "verify-ranges-old"
            )
        })
            || cfg!(feature = "diagnostics")
                && std::env::var("VICTORY_PHYSICAL_TILES").as_deref() == Ok("1")
    }

    /// The heap behind `page`, if its section has one: its CPU address and
    /// the page's offset in it.
    fn heap_of(page: usize) -> Option<(usize, usize)> {
        let physical = physical();
        let slice = &physical.pages[&page];
        let heap = slice.section.shared.as_ref()?;
        Some((heap.cpu_address(), slice.index * PAGE))
    }

    /// mac: with `VICTORY_ALIAS_PHYSICAL=cpu` a page is one RAM at every
    /// title address and in its heap: written at one, through DirectStorage's
    /// writes or the heap, it reads the same everywhere, also after a view is
    /// unmapped and mapped again elsewhere. (Without the switch the file's
    /// pages are shared the same way; the heap checks are skipped.)
    #[test]
    fn heap_backed_pages_are_one_ram_at_every_address() {
        let pages = allocate(2);
        let heap = heap_of(pages[1]);
        assert_eq!(
            heap.is_some(),
            forced_heap(),
            "heap-backed exactly when the switch is on"
        );
        let reserve = || {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                2 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            )
        };
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let second = a.wrapping_byte_add(PAGE);
        assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
        // The GPU's page-mapping copy: page 1 at `b` too.
        assert!(map_alias(b as u64, second as u64, PAGE as u64));
        // Wine sees committed read-write views, as before.
        assert_eq!(query(second).host.State, MEM_COMMIT);
        assert_eq!(query(b).host.Protect, PAGE_READWRITE);
        let read = |p: *mut c_void, at: usize| {
            // SAFETY: mapped read-write.
            unsafe { p.cast::<u8>().add(at).read_volatile() }
        };
        // SAFETY: mapped read-write.
        unsafe { second.cast::<u8>().add(10).write_volatile(0x41) };
        assert_eq!(read(b, 10), 0x41);
        // DirectStorage: through our view of the whole section (the heap).
        assert!(write_physical(&pages[1..], 20, &[0x42]));
        assert_eq!((read(second, 20), read(b, 20)), (0x42, 0x42));
        if let Some((cpu, offset)) = heap {
            assert_eq!(
                physical().pages[&pages[1]].section.whole(),
                Some(cpu),
                "whole() is the heap"
            );
            // SAFETY: the heap's page, mapped while the section lives.
            unsafe {
                assert_eq!(
                    ((cpu + offset + 10) as *const u8).read_volatile(),
                    0x41,
                    "title writes land in the heap"
                );
                ((cpu + offset + 30) as *mut u8).write_volatile(0x43);
            }
            assert_eq!(
                (read(second, 30), read(b, 30)),
                (0x43, 0x43),
                "heap writes show at both addresses"
            );
        }
        // Unmapped at `a`: `b` still shows it. Mapped again at `a`, page 1
        // first: the same bytes there.
        assert_eq!(XMemMapPhysicalPages(a, 2, std::ptr::null()), a);
        assert_eq!(query(a).host.State, MEM_RESERVE);
        assert_eq!(read(b, 20), 0x42);
        let swapped = [pages[1], pages[0]];
        assert_eq!(XMemMapPhysicalPages(a, 2, swapped.as_ptr()), a);
        assert_eq!((read(a, 10), read(a, 20)), (0x41, 0x42));
        // SAFETY: mapped read-write.
        unsafe { a.cast::<u8>().add(40).write_volatile(0x44) };
        assert_eq!(read(b, 40), 0x44);
        for at in [a, b] {
            assert_eq!(XMemMapPhysicalPages(at, 2, std::ptr::null()), at);
        }
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    /// mac: a view the heap's remap refuses once is remapped at the second
    /// try; refused twice, the title's map fails and leaves a placeholder,
    /// with no view of the file there (`VICTORY_ALIAS_PHYSICAL=cpu` only).
    #[test]
    fn a_view_the_heap_cannot_take_fails_the_map() {
        let pages = allocate(2);
        if heap_of(pages[0]).is_none() {
            eprintln!("not heap-backed (VICTORY_ALIAS_PHYSICAL unset): nothing to check");
            assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
            return;
        }
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert!(write_physical(&pages, 0, &[0x51]));
        // Refused once: the retry takes it.
        REFUSE_REMAPS.with(|n| n.set(1));
        assert_eq!(XMemMapPhysicalPages(a, 1, pages.as_ptr()), a);
        // SAFETY: mapped read-write.
        let first = unsafe { a.cast::<u8>().read_volatile() };
        assert_eq!(first, 0x51, "the heap's page");
        // Refused twice: the map fails, the address is a placeholder again.
        let second = a.wrapping_byte_add(PAGE);
        REFUSE_REMAPS.with(|n| n.set(2));
        assert!(XMemMapPhysicalPages(second, 1, pages[1..].as_ptr()).is_null());
        assert_eq!(REFUSE_REMAPS.with(std::cell::Cell::get), 0);
        assert_eq!(query(second).host.State, MEM_RESERVE);
        assert!(
            !physical().views.contains_key(&(second as usize)),
            "no view registered"
        );
        assert_eq!(
            shown_at(&pages[1..]),
            Vec::<usize>::new(),
            "page 1 is shown nowhere"
        );
        // The first page is untouched; the second maps once the heap takes it.
        assert_eq!(XMemMapPhysicalPages(second, 1, pages[1..].as_ptr()), second);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(XMemMapPhysicalPages(a, 2, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    /// mac (`VICTORY_METAL_PHYS_LAZY=map`; run with `_PAGES=2`, `_MIN=3`):
    /// an allocation past `_MIN` in sections of `_PAGES`; a view across two
    /// is two views; each section is made resident once, before its first
    /// view, however often it is mapped; one never mapped stays waiting.
    #[test]
    fn lazy_sections_split_and_go_resident_once() {
        if !victory_gpu::phys_lazy_on() || !victory_gpu::metal_physical_heaps() || victory_gpu::phys_lazy_pages() != 2 {
            println!("SKIPPED lazy_sections_split_and_go_resident_once: VICTORY_METAL_PHYS_LAZY=map, _PAGES=2 and Metal heaps");
            return;
        }
        assert!(victory_gpu::phys_lazy_least() <= 5);
        let pages = allocate(5);
        let sections: Vec<Arc<Section>> = {
            let physical = physical();
            pages.iter().map(|p| physical.pages[p].section.clone()).collect()
        };
        let metal = |k: usize| sections[k].metal.as_ref().expect("Metal-backed");
        assert!(Arc::ptr_eq(&sections[0], &sections[1]) && Arc::ptr_eq(&sections[2], &sections[3]));
        assert!(!Arc::ptr_eq(&sections[1], &sections[2]) && !Arc::ptr_eq(&sections[3], &sections[4]));
        assert!((0..5).all(|k| metal(k).waits() && metal(k).lazy_calls() == Some(0)), "none resident yet");
        let late = victory_gpu::phys_lazy_resident_counts()[1];
        let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let maps = || MAPS.with(std::cell::Cell::get);
        let before = maps();
        // Pages 1-3: across the first two sections, so two views.
        assert_eq!(XMemMapPhysicalPages(a, 3, pages[1..4].as_ptr()), a);
        assert_eq!(maps(), before + 2, "one view a section");
        assert!((0..4).all(|k| !metal(k).waits()), "the mapped sections resident");
        assert!(metal(4).waits(), "the section never mapped still waits");
        // Mapped again elsewhere, and by the GPU's page-mapping copy: no more calls.
        assert_eq!(XMemMapPhysicalPages(b, 2, pages[0..2].as_ptr()), b);
        assert!(map_alias(b.wrapping_byte_add(2 * PAGE) as u64, a.wrapping_byte_add(PAGE) as u64, 2 * PAGE as u64));
        assert!((0..4).all(|k| metal(k).lazy_calls() == Some(1)), "once a section");
        assert_eq!(metal(4).lazy_calls(), Some(0));
        // The last one, mapped alone.
        assert_eq!(XMemMapPhysicalPages(a.wrapping_byte_add(3 * PAGE), 1, pages[4..].as_ptr()), a.wrapping_byte_add(3 * PAGE));
        assert_eq!(metal(4).lazy_calls(), Some(1));
        assert_eq!(victory_gpu::phys_lazy_resident_counts()[1], late, "none late: XMem made them resident first");
        // SAFETY: mapped read-write: the pages are the sections' own.
        unsafe {
            a.cast::<u8>().write(9);
            assert_eq!(b.wrapping_byte_add(PAGE).cast::<u8>().read(), 9, "page 1 at both");
        }
        for at in [a, b] {
            assert_eq!(XMemMapPhysicalPages(at, 4, std::ptr::null()), at);
        }
        assert_eq!(XMemFreePhysicalPages(5, pages.as_ptr()), 1);
    }

    /// mac (`VICTORY_METAL_ALIAS_LAZY=1`; run with `_PAGES=40`): the
    /// allocation of the render targets' pool is made of sections of 16
    /// pages, and mapping views of them makes none resident: they wait for
    /// the GPU. Another allocation is as ever.
    #[test]
    fn the_pools_sections_are_not_made_resident_by_mapping() {
        if !victory_gpu::alias_lazy_pool(40) || !victory_gpu::metal_physical_heaps() {
            println!("SKIPPED the_pools_sections_are_not_made_resident_by_mapping: VICTORY_METAL_ALIAS_LAZY=1, _PAGES=40 and Metal heaps");
            return;
        }
        let pages = allocate(40);
        let sections: Vec<Arc<Section>> = {
            let physical = physical();
            pages.iter().map(|p| physical.pages[p].section.clone()).collect()
        };
        let metal = |k: usize| sections[k].metal.as_ref().expect("Metal-backed");
        assert!(Arc::ptr_eq(&sections[0], &sections[15]) && !Arc::ptr_eq(&sections[15], &sections[16]));
        assert!(Arc::ptr_eq(&sections[16], &sections[31]) && !Arc::ptr_eq(&sections[31], &sections[32]));
        assert!(Arc::ptr_eq(&sections[32], &sections[39]), "sections of 16, 16 and 8 pages");
        let at = XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!at.is_null());
        // Pages 14-17: across the first two sections.
        assert_eq!(XMemMapPhysicalPages(at, 4, pages[14..18].as_ptr()), at);
        assert!([0, 16, 32].into_iter().all(|k| metal(k).waits() && metal(k).lazy_calls() == Some(0)), "none resident");
        // SAFETY: mapped read-write: the pages are the sections' own.
        unsafe {
            at.cast::<u8>().write(7);
            assert_eq!(at.cast::<u8>().read(), 7);
        }
        assert_eq!(XMemMapPhysicalPages(at, 4, std::ptr::null()), at);
        assert_eq!(XMemFreePhysicalPages(40, pages.as_ptr()), 1);
        // Another allocation: one section, resident as made.
        let other = allocate(8);
        let section = physical().pages[&other[0]].section.clone();
        assert!(!section.metal.as_ref().expect("Metal-backed").waits());
        assert_eq!(XMemFreePhysicalPages(8, other.as_ptr()), 1);
    }

    /// mac (`VICTORY_XMEM_BATCH`): a scatter call by runs leaves at every
    /// address what one page at a time leaves (its own check finds nothing):
    /// pages out of order, an address twice, pages moved over mapped ones,
    /// an unmap; and an unknown page fails the call with the pages before it
    /// mapped.
    #[test]
    fn a_scatter_call_by_runs_leaves_what_one_page_at_a_time_leaves() {
        let _one = ADDRESS_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let pages = allocate(4);
        let base = XMemVirtualAlloc(std::ptr::null_mut(), 4 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!base.is_null());
        let at = |k: usize| base as usize + k * PAGE;
        let shown = |k: usize| slice_at(&physical(), at(k)).map(|s| s.key(0));
        let key = |page: usize| physical().pages[&page].key(0);
        // Out of order, and address 1 twice: the last entry (page 3) wins.
        assert_eq!(scatter_by_runs(&[(at(2), pages[2]), (at(1), pages[0]), (at(0), pages[1]), (at(1), pages[3])], true), 1);
        assert_eq!([shown(0), shown(1), shown(2), shown(3)], [Some(key(pages[1])), Some(key(pages[3])), Some(key(pages[2])), None]);
        // Over mapped addresses: two swapped, one unmapped, one new.
        assert_eq!(scatter_by_runs(&[(at(0), pages[3]), (at(1), pages[1]), (at(2), 0), (at(3), pages[0])], true), 1);
        assert_eq!([shown(0), shown(1), shown(2), shown(3)], [Some(key(pages[3])), Some(key(pages[1])), None, Some(key(pages[0]))]);
        // An unknown page in a run: the call fails there; the page before it is mapped, the one after is as it was.
        assert_eq!(scatter_by_runs(&[(at(0), pages[2]), (at(1), usize::MAX - 7), (at(2), pages[1])], true), 0);
        assert_eq!([shown(0), shown(2)], [Some(key(pages[2])), None]);
        assert!(!scatter_batch::FAILED.load(Ordering::Relaxed), "the check found a difference");
        // All unmapped, in one run.
        assert_eq!(scatter_by_runs(&[(at(0), 0), (at(1), 0), (at(2), 0), (at(3), 0)], true), 1);
        assert_eq!([shown(0), shown(1), shown(2), shown(3)], [None; 4]);
        assert!(!scatter_batch::FAILED.load(Ordering::Relaxed), "the check found a difference");
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    /// mac (`VICTORY_XMEM_BATCH`, by portions): every address of a portion
    /// that changes is unmapped, then every one mapped, and the call leaves
    /// what one page at a time leaves (its check finds nothing): a first
    /// mapping, pages swapped among mapped addresses, one page at several
    /// addresses, an unmap, an address twice (the last wins); what shows
    /// already is left alone (no map is made for it).
    #[test]
    fn a_call_by_portions_leaves_what_one_page_at_a_time_leaves() {
        let _one = ADDRESS_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let pages = allocate(4);
        let base = XMemVirtualAlloc(std::ptr::null_mut(), 6 * PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        assert!(!base.is_null());
        let at = |k: usize| base as usize + k * PAGE;
        let slice = |i: usize| physical().pages[&pages[i]].clone();
        let shown = |k: usize| slice_at(&physical(), at(k)).map(|s| s.key(0));
        let key = |i: usize| slice(i).key(0);
        let maps = || MAPS.with(std::cell::Cell::get);
        // A first mapping, out of order.
        // (An address and the index of the page that is to show there, as a scatter call's entries; applied whole.)
        let go = |wanted: Vec<(usize, Option<usize>)>| {
            let entries = wanted.into_iter().map(|(k, page)| (at(k), page.map(&slice), page.map_or(0, |i| pages[i]))).collect();
            by_portions(entries, page_still, true) == (true, Vec::new())
        };
        assert!(go(vec![(2, Some(2)), (0, Some(0)), (1, Some(1)), (3, Some(3))]));
        assert_eq!([shown(0), shown(1), shown(2), shown(3)], [Some(key(0)), Some(key(1)), Some(key(2)), Some(key(3))]);
        // Pages swapped among mapped addresses, one left as it shows, one unmapped, an address twice.
        let before = maps();
        assert!(go(vec![(0, Some(1)), (1, Some(0)), (2, Some(2)), (3, Some(0)), (3, None)]));
        assert_eq!([shown(0), shown(1), shown(2), shown(3)], [Some(key(1)), Some(key(0)), Some(key(2)), None]);
        // (Address 2 showed its page: nothing was mapped for it. The two swapped pages are not in a row of their section: a map each.)
        assert_eq!(maps(), before + 2);
        // One page at several addresses (a copy's "one page at many"), and it shows at all of them.
        assert!(go(vec![(3, Some(2)), (4, Some(2)), (5, Some(2))]));
        assert_eq!([shown(2), shown(3), shown(4), shown(5)], [Some(key(2)); 4]);
        // (The key first: the page table's lock is not taken twice in one statement.)
        let page = key(2);
        let list = physical().shown[&page].clone();
        assert!([at(2), at(3), at(4), at(5)].iter().all(|a| list.contains(a)), "{list:x?}");
        // All unmapped.
        // A source that names another page when its portion comes (a copy
        // from address 0, which showed page 1 when the call began and shows
        // page 3 now): nothing of the portion is touched, and all of it comes
        // back for the usual way.
        let was = slice(1);
        assert!(go(vec![(0, Some(3))]));
        let (done, rest) = by_portions(vec![(at(4), Some(was.clone()), at(0)), (at(5), None, 0)], address_still, true);
        assert_eq!((done, rest), (true, vec![(at(4), at(0)), (at(5), 0)]));
        assert_eq!([shown(4), shown(5)], [Some(key(2)); 2], "untouched");
        // (A source that still shows its page: applied.)
        assert_eq!(by_portions(vec![(at(4), Some(slice(3)), at(0))], address_still, true), (true, Vec::new()));
        assert_eq!(shown(4), Some(key(3)));
        assert!(go((0..6).map(|k| (k, None)).collect()));
        assert_eq!((0..6).filter_map(shown).count(), 0);
        assert!(!physical().shown.contains_key(&page));
        assert!(!scatter_batch::FAILED.load(Ordering::Relaxed), "the check found a difference");
        assert_eq!(XMemFreePhysicalPages(4, pages.as_ptr()), 1);
    }

    /// mac (`VICTORY_XMEM_BATCH`): a copy whose source is a destination of
    /// the same call is not one for portions.
    #[test]
    fn a_copy_from_an_address_it_also_maps_is_not_for_portions() {
        let p = PAGE as u64;
        // Two ranges beside each other, sources elsewhere.
        assert!(!source_is_destination(&[(0x1000 * p, 0x9000 * p, 4 * p), (0x1004 * p, 0x9010 * p, 2 * p)]));
        // The second copies from what the first maps to (its third page).
        assert!(source_is_destination(&[(0x1000 * p, 0x9000 * p, 4 * p), (0x2000 * p, 0x1002 * p, p)]));
        // An unmap has no source.
        assert!(!source_is_destination(&[(0x1000 * p, 0, 4 * p), (0x2000 * p, 0x9000 * p, p)]));
        assert!(!source_is_destination(&[]));
    }

    #[test]
    fn mapping_what_shows_already_maps_nothing() {
        let pages = allocate(2);
        let reserve = || {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                2 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            )
        };
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let maps = || MAPS.with(std::cell::Cell::get);
        assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
        let before = maps();
        // The same pages at the same address: nothing to do.
        assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
        let scattered = [a, a.wrapping_byte_add(PAGE)];
        assert_eq!(
            XMemMapPhysicalPagesScatter(scattered.as_ptr(), 2, pages.as_ptr()),
            1
        );
        assert_eq!(maps(), before);
        // The GPU's page-mapping copy, made twice: the second maps nothing.
        // Direct Metal reservations coalesce consecutive slices into one map call.
        let alias_maps = if victory_gpu::metal_physical_heaps() { 1 } else { 2 };
        assert!(map_alias(b as u64, a as u64, 2 * PAGE as u64));
        assert_eq!(maps(), before + alias_maps);
        assert!(map_alias(b as u64, a as u64, 2 * PAGE as u64));
        assert!(map_alias(
            b.wrapping_byte_add(PAGE) as u64,
            a.wrapping_byte_add(PAGE) as u64,
            PAGE as u64
        ));
        assert_eq!(maps(), before + alias_maps);
        // Another page, or one page of the range changed, maps again.
        assert!(map_alias(
            b as u64,
            a.wrapping_byte_add(PAGE) as u64,
            PAGE as u64
        ));
        assert_eq!(maps(), before + alias_maps + 1);
        // SAFETY: both mapped read-write, showing the second page.
        unsafe {
            a.wrapping_byte_add(PAGE).cast::<u8>().write(6);
            assert_eq!(b.cast::<u8>().read(), 6);
        }
        // Pages swapped at `a`: both differ, so both map again.
        let swapped = [pages[1], pages[0]];
        assert_eq!(XMemMapPhysicalPages(a, 2, swapped.as_ptr()), a);
        assert_eq!(maps(), before + alias_maps + 3);
        // SAFETY: mapped read-write; `a` shows the second page now.
        assert_eq!(unsafe { a.cast::<u8>().read() }, 6);
        for at in [a, b] {
            assert_eq!(XMemMapPhysicalPages(at, 2, std::ptr::null()), at);
        }
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    #[test]
    fn allocator_refusal_report_names_apu_heap_and_system_commit() {
        let info = PERFORMANCE_INFORMATION {
            CommitTotal: 512,
            CommitLimit: 768,
            PageSize: 4096,
            ..Default::default()
        };
        let report = allocator_refusal_message(4 * MIB, Some(&info));
        assert!(report.contains("host allocator refused 4194304 bytes of APU heap memory"));
        assert!(report.contains("System commit: 2 MiB of 3 MiB in use"));
        assert!(report.contains("Windows paging file size"));
        let fallback = allocator_refusal_message(4 * MIB, None);
        assert!(fallback.contains("4194304 bytes of APU heap memory"));
        assert!(!fallback.contains("System commit:"));
    }

    #[test]
    fn physical_pages_map_alias_and_unmap() {
        let mut pages = [0usize; 3];
        let mut n = 3;
        assert_eq!(XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()), 1);
        assert_eq!(n, 3);
        // mac: forced on (`VICTORY_ALIAS_PHYSICAL=cpu`), the test runs on a
        // heap-backed section.
        if forced_heap() {
            let physical = physical();
            assert!(
                physical.pages[&pages[0]].section.shared.is_some(),
                "the test must use heap-backed physical pages (VICTORY_ALIAS_PHYSICAL=cpu needs \
                 VICTORY_ALIAS_BUFFERS=1 and VICTORY_COPY_ORDER=split, under Rosetta)"
            );
        }
        // Packed into 21 bits as `number >> 4`, as the title keeps them.
        for p in pages {
            assert_eq!((p >> 4 & 0x1f_ffff) << 4, p);
        }
        // Reservations of 64 KiB pages, as titles make them for mapping.
        let reserve = || {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            )
        };
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let at = |p: *mut c_void, page: usize| p.wrapping_byte_add(page * PAGE);
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);

        // The same page at a second address shows the same bytes.
        assert_eq!(
            XMemMapPhysicalPages(at(b, 1), 1, pages[2..].as_ptr()),
            at(b, 1)
        );
        // SAFETY: both pages are mapped read-write.
        unsafe {
            at(a, 2).cast::<u8>().write(7);
            assert_eq!(at(b, 1).cast::<u8>().read(), 7);
            a.cast::<u8>().write(1);
        }
        // Each mapping knows the other (the GPU side's change tracking).
        let others = |p: *mut c_void| {
            let mut out = Vec::new();
            aliases(p as usize, PAGE, &mut out);
            out.into_iter().map(|(_, a)| a).collect::<Vec<_>>()
        };
        assert_eq!(others(at(a, 2)), [at(b, 1) as usize]);
        assert_eq!(others(at(b, 1)), [at(a, 2) as usize]);
        assert!(others(a).is_empty());
        // Writes into pages (DirectStorage's) show through their views: at
        // both addresses of the page (mac: through the heap with
        // `VICTORY_ALIAS_PHYSICAL=cpu`, whose `whole()` it is).
        assert!(write_physical(&pages[2..], 1, &[9]));
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { at(b, 1).cast::<u8>().add(1).read() }, 9);
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { at(a, 2).cast::<u8>().add(1).read() }, 9);

        // Unmapping the middle page keeps its neighbours.
        assert_eq!(
            XMemMapPhysicalPages(at(a, 1), 1, std::ptr::null()),
            at(a, 1)
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(at(a, 2)).host.State, MEM_COMMIT);
        // SAFETY: still mapped.
        assert_eq!(unsafe { at(a, 2).cast::<u8>().read() }, 7);

        // A scattered page lands in the hole.
        let addresses = [at(a, 1)];
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, pages.as_ptr()),
            1
        );
        // SAFETY: page 0 is now mapped at both `a` and `a + PAGE`.
        assert_eq!(unsafe { at(a, 1).cast::<u8>().read() }, 1);
        // Page number 0 unmaps.
        assert_eq!(
            XMemMapPhysicalPagesScatter(addresses.as_ptr(), 1, [0usize].as_ptr()),
            1
        );
        assert_eq!(query(at(a, 1)).host.State, MEM_RESERVE);
        // The GPU's page-mapping copy: what `a + 2 pages` shows, at `b`.
        assert!(map_alias(b as u64, at(a, 2) as u64, PAGE as u64));
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { b.cast::<u8>().read() }, 7);
        let mut both = others(at(a, 2));
        both.sort_unstable();
        assert_eq!(both, [b as usize, at(b, 1) as usize]);
        assert!(map_alias(b as u64, 0, PAGE as u64));
        assert_eq!(others(at(a, 2)), [at(b, 1) as usize], "unmapped views are forgotten");
        assert_eq!(query(b).host.State, MEM_RESERVE);
        assert!(!map_alias(b as u64, at(a, 1) as u64, PAGE as u64));
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
        assert_eq!(XMemIsToolsMemAvailable(), 0);
    }

    /// mac: with `VICTORY_ALIAS_PHYSICAL=gpu` (and its prerequisites, under
    /// Wine on Rosetta), xmem's reservations, maps, page-mapping copies and
    /// unmaps reach the reservations' pieces: after a flush each title
    /// address's tile shows its page's heap tile, an unmapped one the sink,
    /// and an unmap's remnants keep theirs.
    #[test]
    fn maps_reach_the_reservations_pieces() {
        if !victory_gpu::physical_gpu_mode() {
            eprintln!("VICTORY_ALIAS_PHYSICAL=gpu unset: nothing to check");
            return;
        }
        let pages = allocate(3);
        let id = physical().pages[&pages[0]]
            .section
            .shared
            .as_ref()
            .and_then(victory_gpu::PhysicalHeap::id);
        let id = id.expect("a heap of the pieces' (the GPU side on)");
        let index = |p: usize| physical().pages[&p].index as u32;
        let reserve = || {
            XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                MEM_RESERVE | PAGES_64K,
                0,
                PAGE_READWRITE,
            )
        };
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        let at = |p: *mut c_void, k: usize| p as usize + k * PAGE;
        assert_eq!(XMemMapPhysicalPages(a, 3, pages.as_ptr()), a);
        // The GPU's page-mapping copy: page 2 at `b` too.
        assert!(map_alias(b as u64, at(a, 2) as u64, PAGE as u64));
        assert!(victory_gpu::alias_physical_flush_now());
        for k in 0..3 {
            assert_eq!(
                victory_gpu::alias_physical_tile_at(at(a, k)),
                Some((id, index(pages[k]))),
                "page {k}"
            );
        }
        assert_eq!(
            victory_gpu::alias_physical_tile_at(at(b, 0)),
            Some((id, index(pages[2])))
        );
        assert_eq!(
            victory_gpu::alias_physical_tile_at(at(b, 1)),
            None,
            "never mapped"
        );
        // The middle page unmapped: its tile goes to the sink; the view's
        // remnants, mapped again, keep theirs.
        assert_eq!(
            XMemMapPhysicalPages(at(a, 1) as *mut c_void, 1, std::ptr::null()),
            at(a, 1) as *mut c_void
        );
        assert!(victory_gpu::alias_physical_flush_now());
        assert_eq!(victory_gpu::alias_physical_tile_at(at(a, 1)), None);
        assert_eq!(
            victory_gpu::alias_physical_tile_at(at(a, 0)),
            Some((id, index(pages[0])))
        );
        assert_eq!(
            victory_gpu::alias_physical_tile_at(at(a, 2)),
            Some((id, index(pages[2])))
        );
        // Swapped pages over mapped ones: nulled, then mapped (unmap then map).
        let swapped = [pages[2], pages[1], pages[0]];
        assert_eq!(XMemMapPhysicalPages(a, 3, swapped.as_ptr()), a);
        assert!(victory_gpu::alias_physical_flush_now());
        for k in 0..3 {
            assert_eq!(
                victory_gpu::alias_physical_tile_at(at(a, k)),
                Some((id, index(swapped[k]))),
                "swapped {k}"
            );
        }
        for p in [a, b] {
            assert_eq!(XMemMapPhysicalPages(p, 3, std::ptr::null()), p);
        }
        assert!(victory_gpu::alias_physical_flush_now());
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    /// mac: stage 2's counts read what each address shows in xmem's own
    /// views, across views and holes, before a call changes them.
    #[test]
    fn stage2_counts_read_what_each_address_shows() {
        let pages = allocate(3);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            5 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        let at = |k: usize| a.wrapping_byte_add(k * PAGE);
        let k: Vec<_> = pages.iter().map(|p| physical().pages[p].key(0)).collect();
        assert_eq!(XMemMapPhysicalPages(at(1), 2, pages.as_ptr()), at(1));
        assert_eq!(XMemMapPhysicalPages(at(4), 1, pages[2..].as_ptr()), at(4));
        // Page 2 at the first address, page 1 over page 0, page 0 over
        // page 1; then an unmap of all five.
        let to = [k[2], k[1], k[0]];
        let tally = |from: usize, n: usize, to: &[(usize, usize)]| {
            let physical = physical();
            victory_gpu::physical_tally_call(&physical.views, Slice::key, from, n, |i| {
                to.get(i).copied()
            })
        };
        assert_eq!(tally(a as usize, 3, &to), [1, 2, 0, 0]);
        assert_eq!(
            tally(at(2) as usize, 1, &[k[1]]),
            [0, 0, 0, 1],
            "inside a view"
        );
        assert_eq!(tally(a as usize, 5, &[]), [0, 0, 3, 0]);
        let mapped =
            |from: usize, n: usize| victory_gpu::physical_mapped_in(&physical().views, from, n);
        assert_eq!(mapped(a as usize, 5), 3);
        assert_eq!(mapped(at(3) as usize, 1), 0, "the hole");
        assert_eq!(mapped(a as usize, 0), 0);
        let swapped = [pages[2], pages[1], pages[0]];
        assert_eq!(XMemMapPhysicalPages(a, 3, swapped.as_ptr()), a);
        assert_eq!(mapped(a as usize, 5), 4);
        assert_eq!(XMemMapPhysicalPages(a, 5, std::ptr::null()), a);
        assert_eq!(mapped(a as usize, 5), 0);
        assert_eq!(XMemFreePhysicalPages(3, pages.as_ptr()), 1);
    }

    #[test]
    fn mapping_no_pages_changes_nothing() {
        let pages = allocate(2);
        let a = XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            MEM_RESERVE | PAGES_64K,
            0,
            PAGE_READWRITE,
        );
        assert!(!a.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 2, pages.as_ptr()), a);
        // SAFETY: both pages are mapped read-write.
        unsafe { a.cast::<u8>().write(5) };
        let second = a.wrapping_byte_add(PAGE);

        // A count of 0 at the start of a view, inside it and past it: with
        // pages, without (an unmap), and as the GPU's page-mapping copy.
        for at in [a, second, a.wrapping_byte_add(2 * PAGE)] {
            assert_eq!(XMemMapPhysicalPages(at, 0, pages.as_ptr()), at);
            assert_eq!(XMemMapPhysicalPages(at, 0, std::ptr::null()), at);
            assert!(map_alias(at as u64, a as u64, 0));
            assert!(map_alias(at as u64, 0, 0));
        }

        // The view is still the one view it was.
        let view = physical().views.get(&(a as usize)).map(|v| v.0);
        assert_eq!(view, Some(2 * PAGE));
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(query(second).host.State, MEM_COMMIT);
        // SAFETY: still mapped.
        assert_eq!(unsafe { a.cast::<u8>().read() }, 5);

        // A count of 1 still unmaps that page alone.
        assert_eq!(XMemMapPhysicalPages(second, 1, std::ptr::null()), second);
        assert_eq!(query(second).host.State, MEM_RESERVE);
        assert_eq!(query(a).host.State, MEM_COMMIT);
        assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }

    /// `n` pages of one new allocation.
    fn allocate(n: usize) -> Vec<usize> {
        let (mut pages, mut given) = (vec![0; n], n);
        assert_eq!(
            XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        assert_eq!(given, n);
        pages
    }

    /// The bytes of one page, through our view of its section.
    fn page_bytes(page: usize) -> Vec<u8> {
        let slice = physical().pages.get(&page).cloned().expect("known page");
        View::map(&slice, 1).expect("mapped").bytes().to_vec()
    }

    #[test]
    fn runs_group_consecutive_pages_of_one_allocation() {
        let (a, b) = (allocate(3), allocate(1));
        let lengths = |pages: &[usize], offset, len| {
            runs(pages, offset, len).map(|r| r.iter().map(|&(_, n)| n).collect::<Vec<_>>())
        };
        assert_eq!(lengths(&a, 0, 3 * PAGE), Some(vec![3]));
        // Only the pages the bytes reach.
        assert_eq!(lengths(&a, PAGE + 5, 10), Some(vec![1]));
        assert_eq!(lengths(&a, PAGE - 1, 2), Some(vec![2]));
        assert_eq!(lengths(&a, 0, 0), Some(vec![]));
        // Out of order, or across allocations: one run each.
        assert_eq!(
            lengths(&[a[0], a[2], a[1]], 0, 3 * PAGE),
            Some(vec![1, 1, 1])
        );
        assert_eq!(lengths(&[a[1], a[2], b[0]], 0, 3 * PAGE), Some(vec![2, 1]));
        // A slice that follows on in another section starts a run.
        assert_eq!(lengths(&[b[0], a[1]], 0, 2 * PAGE), Some(vec![1, 1]));
        // Too few pages for the bytes, or an unknown one.
        assert_eq!(lengths(&a, 0, 3 * PAGE + 1), None);
        assert_eq!(lengths(&[a[0], 0x10], 0, 2 * PAGE), None);
        assert_eq!(lengths(&a, usize::MAX, 2), None);
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn writes_cross_runs_and_allocations() {
        let (a, b) = (allocate(2), allocate(1));
        let pages = [a[0], a[1], b[0]];
        let data: Vec<u8> = (0..2 * PAGE + 64).map(|i| (i * 7 % 251) as u8).collect();
        let offset = PAGE - 32;
        // Past the third page: the second run is too short.
        assert!(!write_physical(&pages, offset, &data));
        assert!(write_physical(&pages, offset, &data[..2 * PAGE]));
        let seen: Vec<u8> = pages.iter().flat_map(|&p| page_bytes(p)).collect();
        assert!(seen[..offset].iter().all(|&b| b == 0), "before the offset");
        assert_eq!(seen[offset..offset + 2 * PAGE], data[..2 * PAGE]);
        assert!(seen[offset + 2 * PAGE..].iter().all(|&b| b == 0), "after");
        assert!(
            !write_physical(&[a[0], 0x10], 0, &data[..PAGE + 1]),
            "unknown page"
        );
        assert_eq!(XMemFreePhysicalPages(2, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    /// A page mapped at a second address while a window writes it is
    /// reported there too when the window is done (the title maps streamed
    /// pages into its GPU heap while their reads decode); an address that
    /// stopped showing it meanwhile is not.
    #[test]
    fn page_windows_report_where_the_pages_show_when_done() {
        let pages = allocate(1);
        let reserve = || XMemVirtualAlloc(std::ptr::null_mut(), PAGE, MEM_RESERVE | PAGES_64K, 0, PAGE_READWRITE);
        let (a, b) = (reserve(), reserve());
        assert!(!a.is_null() && !b.is_null());
        assert_eq!(XMemMapPhysicalPages(a, 1, pages.as_ptr()), a);
        REPORTED.with(|r| r.borrow_mut().clear());
        let mut window = page_window(&pages, 0, 16).expect("one run");
        // Mapped at `b`, unmapped from `a`, while the bytes are written.
        assert_eq!(XMemMapPhysicalPages(b, 1, pages.as_ptr()), b);
        assert_eq!(XMemMapPhysicalPages(a, 1, std::ptr::null()), a);
        window.bytes().fill(3);
        drop(window);
        assert_eq!(REPORTED.with(|r| r.borrow().clone()), [b as usize]);
        // SAFETY: mapped read-write.
        assert_eq!(unsafe { b.cast::<u8>().read() }, 3);
        // `write_physical` the same way.
        REPORTED.with(|r| r.borrow_mut().clear());
        assert!(write_physical(&pages, 0, &[4]));
        assert_eq!(REPORTED.with(|r| r.borrow().clone()), [b as usize]);
        assert_eq!(XMemMapPhysicalPages(b, 1, std::ptr::null()), b);
        assert_eq!(XMemFreePhysicalPages(1, pages.as_ptr()), 1);
    }

    #[test]
    fn page_windows_cover_one_run_in_place() {
        let (a, b) = (allocate(3), allocate(1));
        let mut window = page_window(&a, PAGE + 3, PAGE).expect("one run");
        assert_eq!(window.bytes().len(), PAGE);
        window.bytes().fill(0x5a);
        drop(window);
        let (second, third) = (page_bytes(a[1]), page_bytes(a[2]));
        assert!(second[..3].iter().all(|&b| b == 0));
        assert!(second[3..].iter().all(|&b| b == 0x5a));
        assert!(third[..3].iter().all(|&b| b == 0x5a));
        assert!(third[3..].iter().all(|&b| b == 0));
        // Several runs, or an unknown page: no window.
        assert!(page_window(&[a[0], b[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[a[1], a[0]], 0, PAGE + 1).is_none());
        assert!(page_window(&[0x10], 0, 1).is_none());
        // One page of several is still one run.
        assert!(page_window(&[a[0], b[0]], 0, PAGE).is_some());
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    #[test]
    fn page_writes_share_one_view_of_their_section() {
        let a = allocate(3);
        let slice = |p| physical().pages.get(&p).cloned().expect("known page");
        let section = Arc::downgrade(&slice(a[0]).section);
        // Every request on the section goes through the same view, each
        // page at its place in it, with no view of its own to map and unmap.
        let (first, third) = (
            View::map(&slice(a[0]), 1).expect("mapped"),
            View::map(&slice(a[2]), 1).expect("mapped"),
        );
        assert_eq!(third.at - first.at, 2 * PAGE);
        assert!(first.own.is_none() && third.own.is_none());
        let at = first.at;
        drop((first, third));
        assert_eq!(View::map(&slice(a[1]), 2).expect("mapped").at, at + PAGE);
        assert!(write_physical(&a, 2 * PAGE + 3, &[4, 5]));
        assert_eq!(page_bytes(a[2])[3..5], [4, 5]);
        // The view lives as long as the section: until its pages are freed.
        assert_eq!(XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert!(section.upgrade().is_none());
    }

    #[test]
    fn own_section_views_start_above_two_tib_under_wine() {
        use windows_sys::Win32::System::Memory::UnmapViewOfFile;
        let pages = allocate(2);
        let slice = physical().pages.get(&pages[1]).cloned().expect("known page");
        let whole = slice.section.whole().expect("whole view");
        // SAFETY: our section's second page, mapped and unmapped here to cover
        // the per-slice `View::map` fallback path as well.
        let fallback = unsafe { map_own_view(slice.section.handle, PAGE as u64, PAGE) };
        assert!(!fallback.Value.is_null());
        if wine_addr_hints() {
            assert!(
                whole >= OWN_VIEW_FLOOR,
                "whole view {whole:#x} below {OWN_VIEW_FLOOR:#x}"
            );
            assert!(
                fallback.Value as usize >= OWN_VIEW_FLOOR,
                "fallback view {:p} below {OWN_VIEW_FLOOR:#x}",
                fallback.Value
            );
        }
        // SAFETY: mapped just above.
        unsafe { UnmapViewOfFile(fallback) };
        assert_eq!(XMemFreePhysicalPages(2, pages.as_ptr()), 1);
    }
}

/// The space below 4 GiB, which the title's 32-bit memory (`XMemVirtualAlloc`
/// with the 32-bit address flag) has to fit in.
const FOUR_GIB: usize = 1 << 32;

/// Guards over the space below 4 GiB. Windows places allocations bottom up,
/// so the host's own memory (the driver's, heaps, the shader and pipeline
/// caches read at startup) filled it first: with a large pipeline cache only
/// 22 MB was left, in pieces, when Grand Theft Auto VI asked for a 185 MB
/// 32-bit placeholder at startup, the request was refused
/// (`ERROR_NOT_ENOUGH_MEMORY`) and the title stopped at an assertion. The
/// debug layer's memory did the same. So the free space below 4 GiB is
/// reserved at startup, past [`low_guards::SLACK`] (or
/// [`low_guards::WINE_SLACK`] under Wine) left for the host, and a 32-bit
/// request that finds no room releases guards and tries again.
/// `VICTORY_LOW_GUARDS=0` (`false`, `off`) disables these guards.
pub mod low_guards {
    use std::sync::Mutex;

    use windows_sys::Win32::System::Memory::{
        MEM_FREE, MEM_RELEASE, MEM_RESERVE, MEMORY_BASIC_INFORMATION, PAGE_NOACCESS, VirtualAlloc,
        VirtualFree, VirtualQuery,
    };

    use super::FOUR_GIB;

    /// Free space left to the host below 4 GiB on native Windows (the lowest
    /// free space).
    pub(crate) const SLACK: usize = 256 << 20;
    /// Free space left to the host below 4 GiB under Wine (`2.75 GiB`). Host
    /// GPU drivers such as D3DMetal/Metal allocate outside Wine above 4 GiB,
    /// while Wine's own heap segments and thread stacks search bottom-up from
    /// `0x10000`: leaving 2.75 GiB at the bottom keeps them out of gigabytes
    /// of host mappings on unpatched Wine (`try_map_free_area` under
    /// `virtual_mutex`), while reserving the top `~1 GiB` below 4 GiB for the
    /// title's 32-bit `XMemVirtualAlloc` requests.
    pub(crate) const WINE_SLACK: usize = 2816 << 20;
    /// The allocation granularity of Windows.
    const GRANULE: usize = 64 << 10;

    /// The guards, `(base, bytes)`.
    static GUARDS: Mutex<Vec<(usize, usize)>> = Mutex::new(Vec::new());

    fn guards() -> std::sync::MutexGuard<'static, Vec<(usize, usize)>> {
        GUARDS.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether `VICTORY_LOW_GUARDS` leaves low-address guards enabled.
    fn enabled_from(value: Option<&str>) -> bool {
        !value.is_some_and(|v| {
            let v = v.trim();
            v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off")
        })
    }

    /// Low-address slack to leave unguarded at the bottom of `< 4 GiB`.
    const fn slack_for(wine: bool) -> usize {
        if wine { WINE_SLACK } else { SLACK }
    }

    /// Skips the lowest `slack` free bytes across ascending `runs` so the
    /// free headroom stays at the bottom of `< 4 GiB` and the guarded region
    /// sits at the top.
    fn plan_guards(runs: &[(usize, usize)], mut slack: usize) -> Vec<(usize, usize)> {
        let mut planned = Vec::new();
        for &(mut base, mut bytes) in runs {
            let left = slack.min(bytes);
            (base, bytes, slack) = (base + left, bytes - left, slack - left);
            if bytes > 0 {
                planned.push((base, bytes));
            }
        }
        planned
    }

    /// The free runs in `[from, to)`, granule-aligned.
    fn free_runs(from: usize, to: usize) -> Vec<(usize, usize)> {
        let mut runs = Vec::new();
        let mut at = from.max(GRANULE);
        while at < to {
            // SAFETY: plain data filled in by the query.
            let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: a valid out pointer of the right size.
            if unsafe { VirtualQuery(at as *const _, &mut m, size_of_val(&m)) } == 0 {
                break;
            }
            let base = m.BaseAddress as usize;
            let end = (base + m.RegionSize).min(to);
            if m.State == MEM_FREE {
                let (start, end) = (
                    base.max(from).next_multiple_of(GRANULE),
                    end & !(GRANULE - 1),
                );
                if end > start {
                    runs.push((start, end - start));
                }
            }
            at = base + m.RegionSize;
        }
        runs
    }

    /// Reserves `[base, base + bytes)` as a guard; false if something took it.
    fn guard(base: usize, bytes: usize) -> bool {
        // SAFETY: a reservation of free address space; nothing refers to it.
        let at = unsafe { VirtualAlloc(base as *const _, bytes, MEM_RESERVE, PAGE_NOACCESS) };
        at as usize == base
    }

    /// Reserves the free space below 4 GiB past the lowest [`SLACK`] (or
    /// [`WINE_SLACK`] under Wine). Call once, before the host allocates much
    /// (the GPU device, the caches).
    pub fn install() {
        if !enabled_from(std::env::var("VICTORY_LOW_GUARDS").ok().as_deref()) {
            tracing::info!("space below 4 GiB left unguarded (VICTORY_LOW_GUARDS)");
            return;
        }
        let mut guards = guards();
        let slack = slack_for(super::wine_addr_hints());
        for (base, bytes) in plan_guards(&free_runs(0, FOUR_GIB), slack) {
            if guard(base, bytes) {
                guards.push((base, bytes));
            }
        }
        let total: usize = guards.iter().map(|g| g.1).sum();
        tracing::info!(
            guards = guards.len(),
            mb = total >> 20,
            slack_mb = slack >> 20,
            "space below 4 GiB kept for the title"
        );
    }

    /// Try the smallest fitting guards first, then try smaller guards in
    /// descending size order. A replacement guard cannot be retried here.
    pub(crate) fn retry(
        bytes: usize,
        mut allocate: impl FnMut() -> *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void {
        use windows_sys::Win32::Foundation::{GetLastError, SetLastError};

        // Preserve the allocation error across address queries and reservations.
        // SAFETY: reads this thread's last-error value.
        let mut error = unsafe { GetLastError() };
        let mut guards = guards();
        let mut candidates = guards.clone();
        candidates.sort_unstable_by_key(|&(_, size)| {
            let fits = size >= bytes;
            (!fits, if fits { size } else { usize::MAX - size })
        });
        for (base, size) in candidates {
            // SAFETY: our own reservation, with no allocations inside it.
            if unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) } == 0 {
                continue;
            }
            guards.retain(|&(b, _)| b != base);
            let at = allocate();
            // SAFETY: reads this thread's last-error value.
            error = unsafe { GetLastError() };
            for (start, len) in free_runs(base, base + size) {
                if guard(start, len) {
                    guards.push((start, len));
                }
            }
            if !at.is_null() {
                return at;
            }
        }
        // SAFETY: sets this thread's last-error value.
        unsafe { SetLastError(error) };
        std::ptr::null_mut()
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        // (The module's one lock for tests that depend on an address staying
        // free: these two reserve at a hole just freed, and another test that
        // reserves memory between the two calls took it.)
        use super::super::ADDRESS_TESTS as TEST;

        #[test]
        fn switch_and_wine_slack_leave_bottom_free_and_guard_top_gib() {
            assert!(enabled_from(None));
            assert!(enabled_from(Some("")));
            assert!(enabled_from(Some("1")));
            assert!(enabled_from(Some("true")));
            assert!(enabled_from(Some("on")));
            for off in ["0", "false", "FALSE", "off", "Off", " 0 "] {
                assert!(!enabled_from(Some(off)), "{off:?}");
            }
            assert_eq!(slack_for(false), 256 << 20);
            assert_eq!(slack_for(true), 2816 << 20);

            // Across two free runs below 4 GiB (~4,073 MiB total, as at Wine
            // startup), `plan_guards` leaves the lowest 2,816 MiB unguarded
            // for bottom-up allocations and guards the top >1 GiB up to 4 GiB.
            let runs = [
                (GRANULE, (2047 << 20) - GRANULE),
                (2048 << 20, (2048 << 20) - GRANULE),
            ];
            let planned = plan_guards(&runs, WINE_SLACK);
            assert_eq!(planned.len(), 1);
            let (guard_base, guard_len) = planned[0];
            assert_eq!(guard_base + guard_len, FOUR_GIB - GRANULE);
            assert!(guard_base > (2816 << 20));
            assert!(guard_len >= (1024 << 20));
        }

        #[test]
        fn a_refused_retry_leaves_the_guards_in_place() {
            let _one = TEST.lock().unwrap();
            // SAFETY: a fresh reservation, released at once.
            let hole =
                unsafe { VirtualAlloc(std::ptr::null(), 4 * GRANULE, MEM_RESERVE, PAGE_NOACCESS) };
            assert!(!hole.is_null());
            let first = hole as usize;
            // SAFETY: ours.
            assert_ne!(unsafe { VirtualFree(hole, 0, MEM_RELEASE) }, 0);
            assert!(guard(first, 4 * GRANULE));
            guards().push((first, 4 * GRANULE));
            let mut attempts = 0;
            let result = retry(4 * GRANULE, || {
                attempts += 1;
                std::ptr::null_mut()
            });
            assert!(result.is_null());
            assert_eq!(attempts, 1);
            assert!(guards().contains(&(first, 4 * GRANULE)));
            guards().retain(|&(base, _)| base != first);
            // SAFETY: the guard the retry put back, ours.
            assert_ne!(unsafe { VirtualFree(hole, 0, MEM_RELEASE) }, 0);
        }

        /// A released guard is guarded again around what took part of it.
        #[test]
        fn a_released_guard_is_guarded_again_around_what_took_it() {
            let _one = TEST.lock().unwrap();
            // A known hole of four granules: reserved, then freed.
            // SAFETY: a fresh reservation, released at once.
            let hole =
                unsafe { VirtualAlloc(std::ptr::null(), 4 * GRANULE, MEM_RESERVE, PAGE_NOACCESS) }
                    as usize;
            assert_ne!(hole, 0);
            // SAFETY: ours.
            unsafe { VirtualFree(hole as *mut _, 0, MEM_RELEASE) };
            assert!(guard(hole, 4 * GRANULE));
            guards().push((hole, 4 * GRANULE));
            let taken = retry(GRANULE, || {
                // SAFETY: a reservation of the first granule at a known address.
                unsafe { VirtualAlloc(hole as *const _, GRANULE, MEM_RESERVE, PAGE_NOACCESS) }
            }) as usize;
            assert_eq!(taken, hole);
            assert!(guards().contains(&(hole + GRANULE, 3 * GRANULE)));
            guards().retain(|&(b, _)| b != hole + GRANULE);
            // SAFETY: ours.
            unsafe {
                VirtualFree(taken as *mut _, 0, MEM_RELEASE);
                VirtualFree((hole + GRANULE) as *mut _, 0, MEM_RELEASE);
            }
        }
    }
}
