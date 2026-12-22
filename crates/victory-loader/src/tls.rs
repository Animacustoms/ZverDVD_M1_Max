//! Static TLS of an executable mapped as a DLL.
//!
//! An exe always gets TLS index 0, so title code reaches its thread-local
//! block as `mov r64, gs:[0x58]` (the thread's TLS array) followed by
//! `[r64]`, without reading `_tls_index`. Mapped as a DLL, the image gets
//! another index. Every such load is turned into a call to a thunk that
//! yields `&array[index]` instead, and the image's `_tls_index` (which CRT
//! code does read, and adds to the array pointer) is set to 0.
//!
//! mac: `VICTORY_TLS_DIRECT` (off by default; the levers report
//! of 21 December, section 5). The thunks are a call and a
//! return at each of the title's 53,246 reads of its thread-local block:
//! 10.7 ms of the title's threads' time a frame in a profile of 20
//! December. With `=1` a read stays one instruction in place,
//! `mov r64, gs:[8 * key]`: under this Wine on macOS a thread's `gs` is the
//! base of its pthread keys' values, and `key` is a pthread key of the
//! process's own that the Metal bridge makes ([`set_direct_key`]; the 64
//! slots Windows has in the thread block lie among those keys, so Wine
//! gives none out). The key's value on a thread is the address of a word
//! of ours, one a thread, that holds the address of the title's block on
//! that thread: what the title finds at `&array[index]`. Nothing of it
//! goes by the thread's TLS array once written, so a larger array given to
//! a thread later (a module with static TLS loaded after) changes nothing;
//! a thread's block does not move while the thread lives. The word is made
//! and the key's value set as a thread starts, before any title code runs
//! on it (`crate::threads`, the thread callback: whatever the value was, it
//! is written), and for the thread that gives the key; the words are
//! filled when the image is redirected, each from its thread's array. The
//! threads that were there before the key get their word and value when
//! the key is given, written from the giving thread at the key's place
//! from each thread's own `gs` base, which this Wine keeps in the thread's
//! block ([`fill_other_threads`]: believed only if the giving thread's own
//! block names its own base there); with any thread left without a value
//! `=1` keeps the thunks. Only the first image redirected reads so;
//! another with static TLS keeps its thunks.
//!
//! `=check` keeps the thunks and has each compare the block's address it
//! leads to with the one the key leads to: a line every 5 s with the
//! compares, those that differed (the word or the key's value written over,
//! or another's) and those on a thread whose value is empty (0 and 0
//! expected). A run with `=1` is for after a whole run of `=check`.

use std::ffi::c_void;

use anyhow::{Result, bail};
use victory_pe::ImageInfo;
use victory_pe::layout::section_flags;
use windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache;
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
    VirtualAlloc, VirtualProtect,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

/// `VICTORY_TLS_DIRECT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direct {
    Off,
    Check,
    On,
}

fn direct_of(value: Option<&str>) -> Direct {
    match value.map(str::trim) {
        Some("1") => Direct::On,
        Some("check") => Direct::Check,
        _ => Direct::Off,
    }
}

const TEB_TLS_ARRAY: usize = 0x58;

/// `VICTORY_TLS_DIRECT`: the pthread key plus one (0: none given), and the
/// index of the image that reads through it plus one (0: no image yet).
static DIRECT_KEY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static DIRECT_INDEX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// The threads that were there before the key and whose value of it could
/// not be written ([`fill_other_threads`], at the key's giving): with any,
/// `=1` keeps the thunks (such a thread would read 0 in place).
static DIRECT_LEFT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The threads' words: each thread's block (`TEB`) and the word the key's
/// value on it points to. A thread that ends is taken out; its word is
/// never freed (8 bytes a thread: title code may still read it).
static WORDS: std::sync::Mutex<Vec<(usize, usize)>> = std::sync::Mutex::new(Vec::new());

fn words() -> std::sync::MutexGuard<'static, Vec<(usize, usize)>> {
    WORDS.lock().unwrap_or_else(|e| e.into_inner())
}

fn direct_key() -> Option<u32> {
    DIRECT_KEY.load(std::sync::atomic::Ordering::Acquire).checked_sub(1)
}

/// mac (`VICTORY_RUSH=check`, [`crate::rush`]): the calling thread's title
/// TLS block as the title reads it through the key of `VICTORY_TLS_DIRECT`
/// (`mov rax, gs:[8 * key]`, then the word there): to compare with the one
/// the thread's TLS array gives. `None` without a key, or where the
/// thread's word of it is empty.
pub(crate) fn direct_block_now() -> Option<usize> {
    let offset = 8 * u64::from(direct_key()?);
    let word: usize;
    // SAFETY: a read of the calling thread's own block of slots, as the
    // title's rewritten loads do.
    unsafe {
        std::arch::asm!("mov {word}, gs:[{offset}]", word = out(reg) word, offset = in(reg) offset, options(nostack, readonly, preserves_flags));
    }
    if word == 0 {
        return None;
    }
    // SAFETY: the key's value is the address of a word of ours that holds
    // the block ([`direct_selftest`] writes it the same way).
    let block = unsafe { (word as *const usize).read_volatile() };
    (block != 0).then_some(block)
}

/// The calling thread's block.
fn teb() -> usize {
    let teb: usize;
    // SAFETY: reads TEB.Self.
    unsafe { std::arch::asm!("mov {}, gs:[0x30]", out(reg) teb, options(nostack, preserves_flags, readonly)) };
    teb
}

/// The calling thread's value of pthread key `key`, as title code reads it.
fn key_value(key: u32) -> usize {
    let value: usize;
    // SAFETY: a read of the thread's own key value, at the key's place from gs.
    unsafe { std::arch::asm!("mov {v}, gs:[{at}]", at = in(reg) 8 * key as usize, v = out(reg) value, options(nostack, preserves_flags, readonly)) };
    value
}

fn set_key_value(key: u32, value: usize) {
    // SAFETY: a key of the process's own (the bridge made it): its value on this thread is ours to write.
    unsafe { std::arch::asm!("mov gs:[{at}], {v}", at = in(reg) 8 * key as usize, v = in(reg) value, options(nostack, preserves_flags)) };
}

/// The address of the title's block on the thread whose block is `teb`, as
/// its TLS array has it at `index`; 0 with no array or no block yet.
///
/// # Safety
/// `teb` is a living thread's block (or bytes laid out as one).
unsafe fn block_of(teb: usize, index: usize) -> usize {
    // SAFETY: the thread block's field; the array has the title's index while the image is loaded.
    unsafe {
        let array = ((teb + TEB_TLS_ARRAY) as *const *const usize).read_volatile();
        if array.is_null() { 0 } else { array.add(index).read_volatile() }
    }
}

/// `VICTORY_TLS_DIRECT`: the calling thread gets its word, and its value of
/// the key is the word's address, whatever it was; the word is filled if an
/// image reads through the key already. Called as a thread starts, before
/// any title code runs on it. Nothing without a key.
pub(crate) fn thread_started() {
    let Some(key) = direct_key() else { return };
    let word = word_of(teb());
    set_key_value(key, word);
}

/// The word of the thread whose block is `teb`, made if it has none, and
/// filled if an image reads through the key already.
fn word_of(teb: usize) -> usize {
    let mut words = words();
    let word = match words.iter().find(|w| w.0 == teb) {
        Some(w) => w.1,
        None => {
            let word = Box::leak(Box::new(0usize)) as *mut usize as usize;
            words.push((teb, word));
            word
        }
    };
    if let Some(index) = DIRECT_INDEX.load(std::sync::atomic::Ordering::Acquire).checked_sub(1) {
        // SAFETY: a living thread's block; a word of ours.
        unsafe { (word as *mut usize).write_volatile(block_of(teb, index as usize)) };
    }
    word
}

/// `TEB.Instrumentation[0]`: where this Wine keeps a thread's `gs` base
/// (the base of its pthread keys' values), for its own use from another
/// thread. Believed for a thread only if the word at `0x30` from it is that
/// thread's block, as `gs:[0x30]` is.
const TEB_GS_BASE: usize = 0x16B8;

/// Whether `base` can be what a thread's block names as its `gs` base for
/// the thread whose block is `teb`: memory that reads at `0x30` and can be
/// written at `key`'s place (asked with the system's probes, which read
/// under an exception handler: its query of memory does not know a
/// pthread's values, which are not Wine's to map), and that holds the
/// thread's block at `0x30`, as `gs:[0x30]` does. (A probe of a bad address
/// faults under its own handler, but through our vectored one first; with
/// the thread whose base it is stopped holding the guards' lock, that would
/// wait for ever. No base on this Wine is bad: 29 threads of 29 in the test.)
///
/// # Safety
/// `teb` is a living thread's block.
unsafe fn is_base(base: usize, teb: usize, key: u32) -> bool {
    use windows_sys::Win32::System::Memory::{IsBadReadPtr, IsBadWritePtr};
    // SAFETY: the probes fault at most under their own handler; the read follows a probe that passed.
    unsafe {
        base != 0
            && base % 8 == 0
            && IsBadReadPtr((base + 0x30) as *const c_void, 8) == 0
            && IsBadWritePtr((base + 8 * key as usize) as *mut c_void, 8) == 0
            && ((base + 0x30) as *const usize).read_volatile() == teb
    }
}

/// The threads that were there before the key: each gets its word, and its
/// value of the key is written from here, at the key's place from the
/// thread's own `gs` base as its block names it ([`TEB_GS_BASE`]). The
/// threads written, and those left (no base named that [`is_base`], or the
/// thread could not be stopped): on those the key reads as it did, which
/// `=check` counts and with which `=1` keeps the thunks. A thread is
/// stopped while its block is read and its value written, and passed by if
/// it has ended. The calling thread is not among either.
#[doc(hidden)]
pub fn fill_other_threads() -> (usize, usize) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcessId, GetCurrentThreadId, OpenThread, ResumeThread, SuspendThread, THREAD_GET_CONTEXT, THREAD_QUERY_INFORMATION, THREAD_SUSPEND_RESUME,
        WaitForSingleObject,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, GetThreadContext};
    /// `CONTEXT_CONTROL` for this processor: the least a context can be asked for.
    const CONTEXT_CONTROL: u32 = 0x0010_0001;
    /// `SYNCHRONIZE`: the right to ask whether a thread has ended.
    const SYNCHRONIZE: u32 = 0x0010_0000;
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQueryInformationThread(thread: *mut c_void, class: u32, info: *mut c_void, len: u32, returned: *mut u32) -> i32;
    }
    let Some(key) = direct_key() else { return (0, 0) };
    let index = DIRECT_INDEX.load(std::sync::atomic::Ordering::Acquire).checked_sub(1);
    let (mut written, mut left) = (0, 0);
    // The list is held throughout, so that no thread stopped below holds it; and a word is made
    // before its thread is stopped, so that nothing is allocated while a thread that may hold the
    // allocator's lock stands still.
    let mut words = words();
    // SAFETY: a snapshot of threads, walked and closed. Each thread is stopped while its block and the
    // words its gs base names are read and our key's value there is written, so it cannot end and
    // have them freed meanwhile; one that has ended already is passed by. Its basic information
    // (class 0: exit status, TEB, ids, affinity, priorities: 48 bytes) is read through a handle of
    // ours, closed once.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            // (How many threads there are is not known: one left stands for that.)
            return (0, 1);
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut more = Thread32First(snapshot, &mut entry) != 0;
        while more {
            if entry.th32OwnerProcessID == GetCurrentProcessId() && entry.th32ThreadID != GetCurrentThreadId() {
                let thread =
                    OpenThread(THREAD_QUERY_INFORMATION | THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | SYNCHRONIZE, 0, entry.th32ThreadID);
                if thread.is_null() {
                    // (Not opened: a thread that may live with no value.)
                    left += 1;
                } else {
                    let fresh = Box::leak(Box::new(0usize)) as *mut usize as usize;
                    // (Room for it in the list now: nothing is allocated while the thread stands still.)
                    words.reserve(1);
                    let mut used = false;
                    if SuspendThread(thread) != u32::MAX {
                        // The call comes back before the thread has stopped (under Wine it is stopped by a
                        // signal, and goes on a while inside a system call that holds signals off): asking
                        // for its context waits until it has.
                        let mut context: CONTEXT = std::mem::zeroed();
                        context.ContextFlags = CONTEXT_CONTROL;
                        let stopped = GetThreadContext(thread, &mut context) != 0;
                        let mut basic = [0usize; 6];
                        let lives = WaitForSingleObject(thread, 0) != WAIT_OBJECT_0;
                        if lives && !(stopped && NtQueryInformationThread(thread, 0, basic.as_mut_ptr().cast(), 48, std::ptr::null_mut()) >= 0 && basic[1] != 0) {
                            // (Living, and not stopped for sure or its block not told: left.)
                            left += 1;
                        } else if lives {
                            let teb = basic[1];
                            let base = ((teb + TEB_GS_BASE) as *const usize).read_volatile();
                            if is_base(base, teb, key) {
                                let word = match words.iter().find(|w| w.0 == teb) {
                                    Some(w) => w.1,
                                    None => {
                                        used = true;
                                        words.push((teb, fresh));
                                        fresh
                                    }
                                };
                                if let Some(index) = index {
                                    (word as *mut usize).write_volatile(block_of(teb, index as usize));
                                }
                                ((base + 8 * key as usize) as *mut usize).write_volatile(word);
                                written += 1;
                            } else {
                                left += 1;
                            }
                        }
                        ResumeThread(thread);
                    } else {
                        left += 1;
                    }
                    if !used {
                        drop(Box::from_raw(fresh as *mut usize));
                    }
                    CloseHandle(thread);
                }
            }
            more = Thread32Next(snapshot, &mut entry) != 0;
        }
        CloseHandle(snapshot);
    }
    (written, left)
}

/// Whether what the calling thread's block names as its `gs` base
/// ([`TEB_GS_BASE`]) is that: it [`is_base`], and `probe`, just written as
/// the thread's value of `key` from `gs`, is read at the key's place from
/// it. Asked once, on the thread that gives the key, before any other
/// thread's base is believed.
fn own_base_holds(key: u32, probe: usize) -> bool {
    // SAFETY: this thread's block; the base it names, read after the probes of `is_base` passed.
    unsafe {
        let base = ((teb() + TEB_GS_BASE) as *const usize).read_volatile();
        is_base(base, teb(), key) && ((base + 8 * key as usize) as *const usize).read_volatile() == probe
    }
}

/// The calling thread ends: its word is filled no more.
pub(crate) fn thread_ended() {
    if direct_key().is_some() {
        let teb = teb();
        words().retain(|w| w.0 != teb);
    }
}

/// `VICTORY_TLS_DIRECT`: `key` is a pthread key of the process's own (the
/// Metal bridge's, `victory_gpu::metal_tls_key`) for the title's
/// thread-local reads. Given once, before the title's image is loaded and
/// before the threads that run title code start; the calling thread gets
/// its word now. Refused (the reads keep their thunks) if a value written
/// at the key's place from `gs` does not read back, or the key is not one
/// whose place one instruction's address holds.
pub fn set_direct_key(key: u32) -> Result<(), String> {
    if direct_key().is_some() {
        return Err("a key is given already".into());
    }
    if key == 0 || key >= 4096 {
        return Err(format!("key {key} is not one to read from gs"));
    }
    let before = key_value(key);
    let probe = &raw const DIRECT_KEY as usize;
    set_key_value(key, probe);
    let read = key_value(key);
    if read != probe {
        set_key_value(key, before);
        return Err(format!("key {key}'s value written from gs read back as {read:#x}"));
    }
    // The threads there are already are written through the gs base their blocks name: only if this
    // thread's own block names its base so.
    if !own_base_holds(key, probe) {
        set_key_value(key, before);
        return Err("this thread's block does not name its gs base where this Wine is known to keep it".into());
    }
    DIRECT_KEY.store(key + 1, std::sync::atomic::Ordering::Release);
    thread_started();
    // The threads there are already (ours, some of which run the title's callbacks later).
    let (written, left) = fill_other_threads();
    DIRECT_LEFT.store(left as u32, std::sync::atomic::Ordering::Release);
    tracing::info!(
        key,
        written,
        left,
        "VICTORY_TLS_DIRECT: the key's value written for the threads that were there before it (with any left, =1 keeps the thunks; =check counts their reads as empty)"
    );
    Ok(())
}

/// Whether `VICTORY_TLS_DIRECT` asks for anything (the app then gives the key).
pub fn direct_asked() -> bool {
    direct_of(std::env::var("VICTORY_TLS_DIRECT").ok().as_deref()) != Direct::Off
}

/// Tests outside this crate (`victory-hle`, where there is a key): the
/// image of TLS index `index` reads through the key from now on, as
/// [`redirect`] has it for the title's; then, for the calling thread, the
/// address a load in place yields (run as code: `mov rax, gs:[8 * key]`),
/// and the three counts of a check thunk for `rax` after one call of it.
#[doc(hidden)]
pub fn direct_selftest(index: u32) -> Result<(usize, [u64; 3]), String> {
    let key = direct_key().ok_or("no key")?;
    let _ = DIRECT_INDEX.compare_exchange(0, index + 1, std::sync::atomic::Ordering::AcqRel, std::sync::atomic::Ordering::Acquire);
    for &(teb, word) in words().iter() {
        // SAFETY: a living thread's block; a word of ours.
        unsafe { (word as *mut usize).write_volatile(block_of(teb, index as usize)) };
    }
    let page = near(direct_selftest as *const () as usize, 0).map_err(|e| e.to_string())?;
    let mut code = vec![0x65, 0x48, 0x8B, 0x04, 0x25, 0x58, 0, 0, 0, 0xC3];
    if patch_direct(&mut code, 8 * key) != 1 {
        return Err("the load was not rewritten".into());
    }
    let block = near_image(direct_selftest as *const () as usize, 0, 2 * 4096).map_err(|e| e.to_string())?;
    // SAFETY: two pages of ours: the thunks' and the counts'.
    let counts = unsafe { block.add(4096) } as usize;
    let thunks = check_thunks(block, index, 8 * key, counts).map_err(|e| e.to_string())?;
    let mut old = 0;
    // SAFETY: a page of ours: the rewritten load and a return, made executable and run; then the check thunk for rax.
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), page, code.len());
        VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old);
        let load: extern "system" fn() -> usize = std::mem::transmute(page);
        let yielded = load();
        let thunk: extern "system" fn() -> usize = std::mem::transmute(thunks);
        thunk();
        Ok((yielded, std::array::from_fn(|i| ((counts + 8 * i) as *const u64).read_volatile())))
    }
}

/// The image whose index is `index` reads through the key, if
/// `VICTORY_TLS_DIRECT` asks, a key is given and no image has it yet: the
/// threads' words are filled, each from its thread's array. `None`: the
/// image reads through plain thunks.
fn take_direct(index: u32) -> Option<(Direct, u32)> {
    use std::sync::atomic::Ordering::{AcqRel, Acquire};
    let direct = direct_of(std::env::var("VICTORY_TLS_DIRECT").ok().as_deref());
    if direct == Direct::Off {
        return None;
    }
    let Some(key) = direct_key() else {
        tracing::warn!("VICTORY_TLS_DIRECT: no key was given (it is the Metal bridge's: VICTORY_GPU=metal); the reads keep their thunks");
        return None;
    };
    let left = DIRECT_LEFT.load(Acquire);
    if direct == Direct::On && left != 0 {
        tracing::warn!(left, "VICTORY_TLS_DIRECT=1: threads that were there before the key have no value of it, and would read 0 in place; the reads keep their thunks");
        return None;
    }
    let words = words();
    if DIRECT_INDEX.compare_exchange(0, index + 1, AcqRel, Acquire).is_err() {
        tracing::info!(index, "VICTORY_TLS_DIRECT: another image reads through the key already; this one keeps its thunks");
        return None;
    }
    for &(teb, word) in words.iter() {
        // SAFETY: a living thread's block (it is taken out as the thread ends, under this lock); a word of ours.
        unsafe { (word as *mut usize).write_volatile(block_of(teb, index as usize)) };
    }
    tracing::info!(
        ?direct,
        key,
        index,
        threads = words.len(),
        "VICTORY_TLS_DIRECT: the title's thread-local reads go by a pthread key of ours, its value a word that holds the thread's block's address"
    );
    Some((direct, key))
}

const TLS64_ADDRESS_OF_INDEX: usize = 16;
/// `mov r64, gs:[0x58]` is `65 REX 8B ModRM 25 58 00 00 00`.
const LOAD_LEN: usize = 9;
const THUNK_SIZE: usize = 32;

/// The TLS index the OS gave the title's image (`u32::MAX`: none yet).
/// For code of ours that does what a title function did with its TLS block.
static TITLE_INDEX: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// The slot of the thread's TLS array that holds the title's static TLS
/// block (`gs:[0x58]` then `[index]`): what the title's `[gs:58h][0]`
/// reads once its loads are redirected. `None` before the image is mapped,
/// or if it has no static TLS.
pub fn title_tls_index() -> Option<u32> {
    let index = TITLE_INDEX.load(std::sync::atomic::Ordering::Relaxed);
    (index != u32::MAX).then_some(index)
}

/// Redirects the image's TLS-array loads if the OS gave it an index other
/// than 0. Returns the number of loads patched.
///
/// # Safety
/// `base` is the image `info` describes, mapped and not yet running.
pub(crate) unsafe fn redirect(base: usize, info: &ImageInfo) -> Result<usize> {
    let Some(tls) = &info.tls else { return Ok(0) };
    // SAFETY: the TLS directory and the index it points to are in the image;
    // the OS relocated the pointer and wrote the index.
    let index_at = unsafe {
        ((base + tls.directory_rva as usize + TLS64_ADDRESS_OF_INDEX) as *const usize).read()
    } as *mut u32;
    // SAFETY: as above.
    let index = unsafe { index_at.read() };
    TITLE_INDEX.store(index, std::sync::atomic::Ordering::Relaxed);
    if index == 0 {
        return Ok(0);
    }
    // mac (`VICTORY_TLS_DIRECT`): by our two slots, in place or through thunks that compare.
    let direct = take_direct(index);
    let (thunks, thunk_size) = match direct {
        Some((Direct::Check, key)) => {
            let block = near_image(base, info.size_of_image as usize, 2 * 4096)?;
            // SAFETY: two pages of ours: the thunks' and, after it, the counts'.
            let counts = unsafe { block.add(4096) };
            check_line(counts as usize);
            (check_thunks(block, index, 8 * key, counts as usize)?, CHECK_THUNK_SIZE)
        }
        Some((_, _)) => (0, THUNK_SIZE),
        None => (thunks(near(base, info.size_of_image as usize)?, index)?, THUNK_SIZE),
    };
    let in_place = match direct {
        Some((Direct::On, key)) => Some(8 * key),
        _ => None,
    };
    let mut patched = 0;
    for section in info
        .sections
        .iter()
        .filter(|s| s.characteristics & section_flags::MEM_EXECUTE != 0)
    {
        let start = base + section.rva as usize;
        let len = section.virtual_size as usize;
        let mut old = 0;
        // SAFETY: the section is part of the mapped image.
        if unsafe { VirtualProtect(start as _, len, PAGE_EXECUTE_READWRITE, &mut old) } == 0 {
            bail!(
                "VirtualProtect(code) failed: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: writable now, and no title code runs yet.
        let code = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, len) };
        patched += match in_place {
            Some(slot) => patch_direct(code, slot),
            None => patch(code, start, thunks, thunk_size),
        };
        // SAFETY: restoring the protection we changed; flushing our own code.
        unsafe {
            VirtualProtect(start as _, len, old, &mut old);
            FlushInstructionCache(GetCurrentProcess(), start as _, len);
        }
    }
    // SAFETY: see `index_at`; `.data` is writable.
    unsafe { index_at.write(0) };
    tracing::info!(index, patched, "static TLS redirected");
    Ok(patched)
}

/// The register a `mov r64, gs:[0x58]` at the start of `c` loads, if `c`
/// starts with one.
fn load_at(c: &[u8]) -> Option<usize> {
    let rex = c[1];
    let reg = usize::from((c[3] >> 3) & 7) | if rex & 4 != 0 { 8 } else { 0 };
    // shortcut: a byte match, not a decode. In the title all
    // 53,246 hits are instruction starts and none is missed (checked
    // against a full disassembly); decode .text if a title shows one.
    (c[0] == 0x65 && (rex == 0x48 || rex == 0x4C) && c[2] == 0x8B && c[3] & 0xC7 == 0x04 && c[4..] == [0x25, 0x58, 0, 0, 0] && reg != 4)
        .then_some(reg)
}

/// Rewrites each `mov r64, gs:[0x58]` in `code` (at address `at`) as
/// `call thunks[r]; nop4`, the thunks `size` bytes each. `thunks` must be
/// within 2 GiB of `code`.
fn patch(code: &mut [u8], at: usize, thunks: usize, size: usize) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + LOAD_LEN <= code.len() {
        if let Some(reg) = load_at(&code[i..i + LOAD_LEN]) {
            let rel = (thunks + reg * size) as i64 - (at + i + 5) as i64;
            code[i] = 0xE8;
            code[i + 1..i + 5].copy_from_slice(&(rel as i32).to_le_bytes());
            code[i + 5..i + 9].copy_from_slice(&[0x0F, 0x1F, 0x40, 0x00]);
            count += 1;
            i += LOAD_LEN;
        } else {
            i += 1;
        }
    }
    count
}

/// mac (`VICTORY_TLS_DIRECT=1`): rewrites each `mov r64, gs:[0x58]` in
/// `code` as `mov r64, gs:[slot]`, the same instruction with another
/// address: the load of our key's value.
fn patch_direct(code: &mut [u8], slot: u32) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i + LOAD_LEN <= code.len() {
        if load_at(&code[i..i + LOAD_LEN]).is_some() {
            code[i + 5..i + 9].copy_from_slice(&slot.to_le_bytes());
            count += 1;
            i += LOAD_LEN;
        } else {
            i += 1;
        }
    }
    count
}

const CHECK_THUNK_SIZE: usize = 96;

/// mac (`VICTORY_TLS_DIRECT=check`): fills `block` with one thunk per
/// register that yields `&array[index]` as [`thunks`]' do and besides
/// compares the block's address there with the one the value at `gs:[at]`
/// leads to (our key's), counting at `counts` (three counts of 8 bytes:
/// compares, those that differed, those that found the value empty). Flags and every other
/// register are as they were:
///
/// ```text
/// mov r, gs:[0x58]; lea r, [r + index * 8]
/// pushfq; push s                 ; s: rax, or rcx when r is rax
/// mov s, gs:[at]; inc qword [counts]
/// test s, s; jz empty
/// mov s, [s]; cmp s, [r]; je done
/// lock inc qword [counts + 8]; jmp done
/// empty: lock inc qword [counts + 16]
/// done: pop s; popfq; ret
/// ```
fn check_thunks(block: *mut u8, index: u32, at_gs: u32, counts: usize) -> Result<usize> {
    for reg in 0..16u8 {
        let at = block as usize + usize::from(reg) * CHECK_THUNK_SIZE;
        let (r, low) = (reg >> 3, reg & 7);
        let s = u8::from(reg == 0);
        let mut code = vec![0x65, 0x48 | r << 2, 0x8B, low << 3 | 4, 0x25, 0x58, 0, 0, 0];
        code.extend([0x48 | r << 2 | r, 0x8D, 0x80 | low << 3 | low]);
        if low == 4 {
            code.push(0x24);
        }
        code.extend((index * 8).to_le_bytes());
        code.extend([0x9C, 0x50 + s]);
        code.extend([0x65, 0x48, 0x8B, s << 3 | 4, 0x25]);
        code.extend(at_gs.to_le_bytes());
        // `inc qword [rip + rel32]`, the count at `counts + 8 * which`, with a lock or without.
        let inc = |code: &mut Vec<u8>, which: usize, lock: bool| {
            if lock {
                code.push(0xF0);
            }
            code.extend([0x48, 0xFF, 0x05]);
            let rel = (counts + 8 * which) as i64 - (at + code.len() + 4) as i64;
            code.extend((rel as i32).to_le_bytes());
        };
        inc(&mut code, 0, false);
        code.extend([0x48, 0x85, 0xC0 | s << 3 | s]);
        // cmp s, [r]: [r12] takes a SIB byte, [rbp] and [r13] a zero displacement.
        let mut cmp = vec![0x48 | r, 0x3B];
        match low {
            4 => cmp.extend([s << 3 | 4, 0x24]),
            5 => cmp.extend([0x40 | s << 3 | 5, 0]),
            _ => cmp.push(s << 3 | low),
        }
        // jz empty: over mov, cmp, je, the locked inc (8 bytes) and jmp.
        code.extend([0x74, (3 + cmp.len() + 2 + 8 + 2) as u8]);
        code.extend([0x48, 0x8B, s << 3 | s]);
        code.extend(cmp);
        // je done: over the locked inc, jmp and the other locked inc.
        code.extend([0x74, 8 + 2 + 8]);
        inc(&mut code, 1, true);
        code.extend([0xEB, 8]);
        inc(&mut code, 2, true);
        code.extend([0x58 + s, 0x9D, 0xC3]);
        assert!(code.len() <= CHECK_THUNK_SIZE);
        // SAFETY: `block` holds 16 thunks and is still writable.
        unsafe { std::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
    }
    let mut old = 0;
    // SAFETY: the first page of our allocation of two.
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!("VirtualProtect(TLS check thunks) failed: {}", std::io::Error::last_os_error());
    }
    Ok(block as usize)
}

/// What `=check`'s line says of the three counts at `counts`: the compares
/// since `before`, and the two that are to stay 0.
fn check_words(now: [u64; 3], before: u64) -> String {
    format!(
        "VICTORY_TLS_DIRECT=check (5 s): {} reads compared, {} so far led to another block than the key does, {} so far found the thread's value of the key empty (0 and 0 expected)",
        now[0].wrapping_sub(before),
        now[1],
        now[2]
    )
}

/// Starts the thread that says `=check`'s line every 5 s.
fn check_line(counts: usize) {
    let line = move || {
        let mut before = 0;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            // SAFETY: the counts' page, ours for the life of the process; the thunks write it.
            let now: [u64; 3] = std::array::from_fn(|i| unsafe { ((counts + 8 * i) as *const u64).read_volatile() });
            tracing::info!("{}", check_words(now, before));
            before = now[0];
        }
    };
    if std::thread::Builder::new().name("victory tls check".into()).spawn(line).is_err() {
        tracing::warn!("VICTORY_TLS_DIRECT=check: its line's thread did not start");
    }
}

/// Fills `block` with one thunk per register: `mov r, gs:[0x58];
/// lea r, [r + index * 8]; ret` (flags untouched, like the load it replaces).
fn thunks(block: *mut u8, index: u32) -> Result<usize> {
    let disp = (index * 8).to_le_bytes();
    for reg in 0..16u8 {
        let (r, low) = (reg >> 3, reg & 7);
        let mut code = vec![0x65, 0x48 | r << 2, 0x8B, low << 3 | 4, 0x25, 0x58, 0, 0, 0];
        code.extend([0x48 | r << 2 | r, 0x8D, 0x80 | low << 3 | low]);
        if low == 4 {
            code.push(0x24); // SIB: [r12 + disp32]
        }
        code.extend(disp);
        code.push(0xC3);
        // SAFETY: `block` holds 16 thunks and is still writable.
        unsafe {
            std::ptr::copy_nonoverlapping(
                code.as_ptr(),
                block.add(usize::from(reg) * THUNK_SIZE),
                code.len(),
            )
        };
    }
    let mut old = 0;
    // SAFETY: `block` is our allocation of one page.
    if unsafe { VirtualProtect(block as _, 4096, PAGE_EXECUTE_READ, &mut old) } == 0 {
        bail!(
            "VirtualProtect(TLS thunks) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(block as usize)
}

/// One writable page within `rel32` reach of `[base, base + size)`. Leaked:
/// title code calls into it for the life of the process.
pub(crate) fn near(base: usize, size: usize) -> Result<*mut u8> {
    near_image(base, size, 4096)
}

/// Writable storage within the reach of a relative branch from the image.
pub(crate) fn near_image(base: usize, size: usize, bytes: usize) -> Result<*mut u8> {
    const GRANULE: usize = 0x1_0000;
    // The search spans 1 GiB each side, so every call site stays in reach.
    if size >= 1 << 30 {
        bail!("image too large for TLS thunks within rel32 reach");
    }
    let above = (base + size).next_multiple_of(GRANULE);
    for k in 0..(1usize << 14) {
        for hint in [
            // (Below the image by the bytes asked for, on the granule, as the
            // fork's `near_block`: a block of more than one granule hinted one
            // granule below would lie over the image. For one granule or less
            // the hints are as they were.)
            base.checked_sub(bytes.max(1).next_multiple_of(GRANULE) + k * GRANULE),
            Some(above + k * GRANULE),
        ] {
            let Some(hint) = hint else { continue };
            // SAFETY: a fresh allocation at a free address, or null.
            let p = unsafe {
                VirtualAlloc(
                    hint as *const c_void,
                    bytes,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_READWRITE,
                )
            };
            if !p.is_null() {
                return Ok(p.cast());
            }
        }
    }
    bail!("no free page near the image for TLS thunks")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the thread's TLS array pointer the way title code does.
    fn tls_array() -> usize {
        let array: usize;
        // SAFETY: reads TEB.ThreadLocalStoragePointer.
        unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array) };
        array
    }

    /// `VICTORY_TLS_DIRECT=1` rewrites a load's address alone, for every
    /// register, and nothing else. (That the rewritten load reads the key's
    /// value on its thread is tested where there is a key: `victory-hle`,
    /// with the Metal bridge.)
    #[test]
    fn a_load_in_place_changes_its_address_alone() {
        assert_eq!((direct_of(None), direct_of(Some("1")), direct_of(Some(" check ")), direct_of(Some("0"))), (Direct::Off, Direct::On, Direct::Check, Direct::Off));
        for (rex, modrm) in [(0x48u8, 0x04u8), (0x48, 0x0C), (0x4C, 0x04), (0x4C, 0x24), (0x4C, 0x3C)] {
            let load = [0x65, rex, 0x8B, modrm, 0x25, 0x58, 0, 0, 0];
            let mut code = vec![0x90, 0x58];
            code.extend(load);
            // (And a load into rsp, which is left as it is.)
            code.extend([0xC3, 0x65, 0x48, 0x8B, 0x24, 0x25, 0x58, 0, 0, 0]);
            let before = code.clone();
            assert_eq!(patch_direct(&mut code, 8 * 700), 1);
            assert_eq!(code[..7], before[..7]);
            assert_eq!(code[7..11], (8u32 * 700).to_le_bytes());
            assert_eq!(code[11..], before[11..]);
        }
    }

    /// A thread's word is filled from its TLS array at the title's index;
    /// a thread with no array, or no block there, gives 0.
    #[test]
    fn a_threads_block_is_read_from_its_array() {
        let mut teb = vec![0usize; 0x100 / 8];
        let at = teb.as_ptr() as usize;
        // SAFETY: bytes laid out as a thread block, of this test's own.
        assert_eq!(unsafe { block_of(at, 3) }, 0, "no array");
        let array = vec![0x1000usize, 0x2000, 0x3000, 0xB10C, 0];
        teb[TEB_TLS_ARRAY / 8] = array.as_ptr() as usize;
        // SAFETY: as above.
        assert_eq!(unsafe { (block_of(at, 3), block_of(at, 4)) }, (0xB10C, 0));
        // This thread's own: what title code reads at `[gs:58h][index]`.
        // SAFETY: the calling thread's block and its array.
        assert_eq!(unsafe { block_of(super::teb(), 0) }, unsafe { (tls_array() as *const usize).read() });
    }

    /// `VICTORY_TLS_DIRECT=check`: every register's thunk yields
    /// `&array[index]` with the flags as they were and counts a compare;
    /// a value that leads to the same block counts nothing more, one that
    /// leads to another counts as differing. (Here the value compared is
    /// read at `gs:[0x58]`, the array's own address, which leads to the
    /// block of index 0: the same for index 0, another for index 1. With a
    /// key, and an empty value, in `victory-hle`.)
    #[test]
    fn check_thunks_yield_the_same_and_count_what_differs() {
        let page = near(tls_array as *const () as usize, 0).unwrap();
        // Runs `code` at `page`.
        let run = |code: &[u8]| {
            let mut old = 0;
            // SAFETY: the page is ours: written, made executable, run, made writable again.
            unsafe {
                std::slice::from_raw_parts_mut(page, code.len()).copy_from_slice(code);
                VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old);
                let f: extern "system" fn() -> usize = std::mem::transmute(page);
                let out = f();
                VirtualProtect(page as _, 4096, PAGE_READWRITE, &mut old);
                out
            }
        };
        for index in [0usize, 1] {
            let block = near_image(tls_array as *const () as usize, 0, 2 * 4096).unwrap();
            // SAFETY: the second page of the two.
            let counts = unsafe { block.add(4096) } as usize;
            let thunks = check_thunks(block, index as u32, 0x58, counts).unwrap();
            // SAFETY: the counts' page.
            let count = |i: usize| unsafe { ((counts + 8 * i) as *const u64).read_volatile() };
            let call = |code: &mut Vec<u8>, reg: usize| {
                code.push(0xE8);
                let rel = (thunks + reg * CHECK_THUNK_SIZE) as i64 - (page as usize + code.len() + 4) as i64;
                code.extend((rel as i32).to_le_bytes());
            };
            for reg in (0..16usize).filter(|&r| r != 4) {
                let (r, low) = ((reg >> 3) as u8, (reg & 7) as u8);
                // push r; call thunk; mov rax, r; pop r; ret (the register kept for the caller); rax itself: call; ret.
                let mut code = Vec::new();
                if reg != 0 {
                    if r != 0 {
                        code.push(0x41);
                    }
                    code.push(0x50 + low);
                }
                call(&mut code, reg);
                if reg != 0 {
                    code.extend([0x48 | r << 2, 0x89, 0xC0 | low << 3]);
                    if r != 0 {
                        code.push(0x41);
                    }
                    code.push(0x58 + low);
                }
                code.push(0xC3);
                let before = [count(0), count(1), count(2)];
                assert_eq!(run(&code), tls_array() + index * 8, "register {reg}");
                // (Index 1's block is another module's, or none: not the one of index 0 either way.)
                assert_eq!([count(0), count(1), count(2)], [before[0] + 1, before[1] + index as u64, before[2]], "register {reg}, index {index}");
            }
            // The flags are the caller's: carry set, and carry clear, come back as they went in
            // (stc or clc; call thunk for rcx; setc al; movzx eax, al; ret).
            for (set, want) in [(0xF9u8, 1usize), (0xF8, 0)] {
                let mut code = vec![set];
                call(&mut code, 1);
                code.extend([0x0F, 0x92, 0xC0, 0x0F, 0xB6, 0xC0, 0xC3]);
                assert_eq!(run(&code), want, "index {index}");
            }
        }
        assert_eq!(
            check_words([1500, 2, 1], 500),
            "VICTORY_TLS_DIRECT=check (5 s): 1000 reads compared, 2 so far led to another block than the key does, 1 so far found the thread's value of the key empty (0 and 0 expected)"
        );
    }

    #[test]
    fn loads_become_calls_that_yield_the_title_slot() {
        let page = near(tls_array as *const () as usize, 0).unwrap();
        let thunks = thunks(near(page as usize, 4096).unwrap(), 3).unwrap();
        assert_eq!((direct_of(None), direct_of(Some("1")), direct_of(Some(" check ")), direct_of(Some("0"))), (Direct::Off, Direct::On, Direct::Check, Direct::Off));
        // (before the load, REX, ModRM, after the load): each case returns
        // the loaded register in rax; r12 is saved, being callee-saved.
        let cases: [(&[u8], u8, u8, &[u8]); 3] = [
            (&[], 0x48, 0x04, &[0xC3]),                   // rax
            (&[], 0x4C, 0x04, &[0x4C, 0x89, 0xC0, 0xC3]), // r8
            (
                &[0x41, 0x54],
                0x4C,
                0x24,
                &[0x4C, 0x89, 0xE0, 0x41, 0x5C, 0xC3],
            ), // r12
        ];
        for (before, rex, modrm, after) in cases {
            let mut code = before.to_vec();
            code.extend([0x65, rex, 0x8B, modrm, 0x25, 0x58, 0, 0, 0]);
            code.extend(after);
            // SAFETY: the page is ours and writable.
            let bytes = unsafe { std::slice::from_raw_parts_mut(page, code.len()) };
            bytes.copy_from_slice(&code);
            assert_eq!(patch(bytes, page as usize, thunks, THUNK_SIZE), 1);
            let mut old = 0;
            // SAFETY: our page, made executable to run the patched code.
            unsafe { VirtualProtect(page as _, 4096, PAGE_EXECUTE_READ, &mut old) };
            // SAFETY: the page holds the patched load and a return.
            let f: extern "system" fn() -> usize = unsafe { std::mem::transmute(page) };
            assert_eq!(f(), tls_array() + 3 * 8, "REX {rex:#x} ModRM {modrm:#x}");
            // SAFETY: our page again.
            unsafe { VirtualProtect(page as _, 4096, PAGE_READWRITE, &mut old) };
        }
    }
}
