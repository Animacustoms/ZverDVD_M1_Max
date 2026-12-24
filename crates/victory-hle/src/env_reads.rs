//! mac: `VICTORY_ENV_READS=1` (log only, off by default; the inventory of 21
//! December for a cleanup): which `VICTORY_*` and `WINE*` variables this
//! program asks for, whether each was set, with what and how many times; and
//! which are set and never asked for.
//!
//! Every read of the environment by Rust's `std::env` goes through
//! `GetEnvironmentVariableW`. With the switch, [`install`] (the first thing
//! `main` does) puts a function of ours into the program's own import table
//! in that function's place: it calls the real one and notes the name. The
//! import table of the executable alone is changed, in memory; without the
//! switch nothing is touched. The Metal bridge keeps a list of its own (its
//! `getenv`; `tools/macos/metal-bridge.sh`).
//!
//! A summary is written 240 s after the start (a run is often ended by
//! killing the process) and at `main`'s return; a name first read after a
//! summary is said at once. Not seen: what was read before `main` (the
//! allocator's and statics' reads), and tests' switches.
#![cfg_attr(not(windows), allow(dead_code))]

use std::sync::Mutex;

/// A name read: whether it was set, its value's start, how many times.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Read {
    name: String,
    set: bool,
    value: String,
    reads: u64,
}

/// The names read so far, and whether a summary was written (a new name
/// after it is said at once).
static READS: Mutex<(Vec<Read>, bool)> = Mutex::new((Vec::new(), false));

/// Reads of names not noted: the list was full (1024 names).
static NOT_NOTED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Whether a name is one of ours.
fn ours(name: &str) -> bool {
    name.starts_with("VICTORY_") || name.starts_with("WINE")
}

/// Notes a read of `name` (`value`: `None` if it is not set). The name if it
/// is new after a summary.
fn note(reads: &mut (Vec<Read>, bool), name: &str, value: Option<&str>) -> Option<String> {
    if let Some(read) = reads.0.iter_mut().find(|r| r.name == name) {
        read.reads += 1;
        return None;
    }
    if reads.0.len() >= 1024 {
        NOT_NOTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        return None;
    }
    reads.0.push(Read { name: name.to_owned(), set: value.is_some(), value: value.unwrap_or("").chars().take(64).collect(), reads: 1 });
    reads.1.then(|| name.to_owned())
}

/// The summary's lines: the names read, by name; then those of `set` (the
/// environment's names of ours, with their values) that were never read.
fn lines(reads: &[Read], set: &[(String, String)]) -> Vec<String> {
    let mut read: Vec<&Read> = reads.iter().collect();
    read.sort_by(|a, b| a.name.cmp(&b.name));
    let mut out = vec![format!(
        "env reads (VICTORY_ENV_READS): rust read {} names (the bridge says its own; a name neither read is in both \"set but not read\" lists)",
        read.len()
    )];
    for r in read {
        out.push(if r.set { format!("env read: {} set={:?} reads={} by=rust", r.name, r.value, r.reads) } else { format!("env read: {} unset reads={} by=rust", r.name, r.reads) });
    }
    let mut unread: Vec<&(String, String)> = set.iter().filter(|(name, _)| !reads.iter().any(|r| &r.name == name)).collect();
    unread.sort();
    for (name, value) in unread {
        let value: String = value.chars().take(64).collect();
        out.push(format!("env set but not read by rust: {name}={value:?}"));
    }
    out
}

/// Writes the summary to the log.
pub fn summary() {
    if !host::installed() {
        return;
    }
    let reads = {
        let mut reads = READS.lock().unwrap_or_else(|e| e.into_inner());
        reads.1 = true;
        reads.0.clone()
    };
    let set: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.to_string_lossy().into_owned())))
        .filter(|(name, _)| ours(name))
        .collect();
    for line in lines(&reads, &set) {
        tracing::info!("{line}");
    }
    let not_noted = NOT_NOTED.load(std::sync::atomic::Ordering::Relaxed);
    if not_noted != 0 {
        tracing::warn!("env reads: {not_noted} reads of names beyond the 1024 noted were not noted by rust");
    }
}

/// With `VICTORY_ENV_READS=1`: our function goes into the program's import
/// table in `GetEnvironmentVariableW`'s place, and a thread writes the
/// summary 240 s on. Call it first in `main`.
pub fn install() {
    host::install();
}

#[cfg(windows)]
mod host {
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use windows_sys::Win32::Foundation::{GetLastError, SetLastError};
    use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    use windows_sys::Win32::System::Memory::{PAGE_READWRITE, VirtualProtect};

    type Get = unsafe extern "system" fn(*const u16, *mut u16, u32) -> u32;

    /// The real `GetEnvironmentVariableW` (0: not installed).
    static REAL: AtomicUsize = AtomicUsize::new(0);
    static INSTALLED: AtomicBool = AtomicBool::new(false);

    pub(super) fn installed() -> bool {
        INSTALLED.load(Ordering::Acquire)
    }

    thread_local! {
        /// The thread is inside our function's noting (which may itself read the environment).
        static INSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// In `GetEnvironmentVariableW`'s place: the real one's answer, the name noted if it is ours.
    unsafe extern "system" fn get(name: *const u16, buffer: *mut u16, size: u32) -> u32 {
        // SAFETY: the real function, with what the caller gave.
        let real: Get = unsafe { std::mem::transmute(REAL.load(Ordering::Acquire)) };
        let n = unsafe { real(name, buffer, size) };
        if name.is_null() || INSIDE.with(|i| i.replace(true)) {
            return n;
        }
        // The caller reads the last error to tell "not set" from an empty value: kept over our noting.
        // SAFETY: plain calls; `name` is a NUL-terminated string of the caller's, `buffer` holds `n` units when `n < size`.
        let error = unsafe { GetLastError() };
        let len = (0..512).find(|&i| unsafe { *name.add(i) } == 0).unwrap_or(0);
        let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(name, len) });
        if super::ours(&text) {
            // (A value too long for the buffer: `n` is the size needed; the caller asks again.)
            let value = if n == 0 {
                (error != 203).then(String::new)
            } else if n < size && !buffer.is_null() {
                Some(String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(buffer, (n as usize).min(64)) }))
            } else {
                None
            };
            if n == 0 || n < size {
                let late = super::note(&mut super::READS.lock().unwrap_or_else(|e| e.into_inner()), &text, value.as_deref()).map(|name| (name, value.clone()));
                if let Some((name, value)) = late {
                    match value {
                        Some(v) => tracing::info!("env read after the summary: {name} set={v:?} by=rust"),
                        None => tracing::info!("env read after the summary: {name} unset by=rust"),
                    }
                }
            }
        }
        INSIDE.with(|i| i.set(false));
        unsafe { SetLastError(error) };
        n
    }

    /// The slots of this program's import table that hold `GetEnvironmentVariableW`: by its name where the
    /// table still has names, and by its address.
    ///
    /// # Safety
    /// `base` is this program's own image, mapped.
    unsafe fn slots(base: usize, real: usize) -> Vec<*mut usize> {
        let u32_at = |at: usize| unsafe { (at as *const u32).read_unaligned() } as usize;
        let mut found = Vec::new();
        // The PE header, its optional header (PE32+), the import directory (the second data directory).
        if unsafe { (base as *const u16).read_unaligned() } != 0x5a4d {
            return found;
        }
        let nt = base + u32_at(base + 0x3c);
        if u32_at(nt) != 0x4550 || unsafe { ((nt + 24) as *const u16).read_unaligned() } != 0x20b {
            return found;
        }
        let (imports, size) = (u32_at(nt + 24 + 112 + 8), u32_at(nt + 24 + 112 + 12));
        if imports == 0 {
            return found;
        }
        let mut descriptor = base + imports;
        let end = descriptor + size;
        // Each library's descriptor: its names (`OriginalFirstThunk`) beside its slots (`FirstThunk`).
        while descriptor + 20 <= end.max(descriptor + 20) && u32_at(descriptor + 12) != 0 {
            let (names, first) = (u32_at(descriptor), u32_at(descriptor + 16));
            let mut i = 0;
            loop {
                let slot = (base + first + i * 8) as *mut usize;
                let value = unsafe { slot.read_unaligned() };
                if value == 0 {
                    break;
                }
                let by_name = names != 0 && {
                    let entry = unsafe { ((base + names + i * 8) as *const u64).read_unaligned() };
                    entry != 0 && entry >> 63 == 0 && {
                        let name = unsafe { std::ffi::CStr::from_ptr((base + entry as usize + 2) as *const std::ffi::c_char) };
                        name.to_bytes() == b"GetEnvironmentVariableW"
                    }
                };
                if by_name || value == real {
                    found.push(slot);
                }
                i += 1;
            }
            descriptor += 20;
        }
        found
    }

    pub(super) fn install() {
        // (Asked the real way: our function is not there yet.)
        if !std::env::var("VICTORY_ENV_READS").is_ok_and(|v| v == "1") {
            return;
        }
        // SAFETY: this program's own image and kernel32, both loaded; the slots found are in the image's
        // import table, made writable for the one write and put back.
        unsafe {
            let base = GetModuleHandleW(std::ptr::null()) as usize;
            let kernel32: Vec<u16> = "kernel32.dll".encode_utf16().chain([0]).collect();
            let real = GetProcAddress(GetModuleHandleW(kernel32.as_ptr()), c"GetEnvironmentVariableW".as_ptr().cast()).map_or(0, |f| f as usize);
            let slots = if base == 0 { Vec::new() } else { slots(base, real) };
            let Some(&first) = slots.first() else {
                tracing::warn!("VICTORY_ENV_READS=1: GetEnvironmentVariableW was not found in this program's import table; nothing is noted");
                return;
            };
            REAL.store(first.read_unaligned(), Ordering::Release);
            for &slot in &slots {
                let mut before = 0;
                if VirtualProtect(slot.cast::<c_void>(), 8, PAGE_READWRITE, &mut before) != 0 {
                    slot.write_unaligned(get as *const () as usize);
                    VirtualProtect(slot.cast::<c_void>(), 8, before, &mut before);
                    INSTALLED.store(true, Ordering::Release);
                }
            }
            tracing::info!(
                slots = slots.len(),
                installed = installed(),
                "VICTORY_ENV_READS=1: the VICTORY_* and WINE* variables this program reads are noted (GetEnvironmentVariableW in its import table); \
                 a summary 240 s from now and at the end, a name read later said at once; not seen: reads before main"
            );
        }
        if installed() {
            let _ = std::thread::Builder::new().name("victory env reads".into()).spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(240));
                super::summary();
            });
        }
    }
}

#[cfg(not(windows))]
mod host {
    pub(super) fn installed() -> bool {
        false
    }

    pub(super) fn install() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name is noted once with what it was first read as, counted at each read; one first read after a
    /// summary is said; the summary names what was read and what is set and was not.
    #[test]
    fn reads_are_noted_and_summed() {
        let mut reads = (Vec::new(), false);
        assert_eq!(note(&mut reads, "VICTORY_A", Some("1")), None);
        assert_eq!(note(&mut reads, "VICTORY_B", None), None);
        assert_eq!(note(&mut reads, "VICTORY_A", Some("1")), None);
        reads.1 = true;
        assert_eq!(note(&mut reads, "VICTORY_A", Some("1")), None);
        assert_eq!(note(&mut reads, "WINEMSYNC", Some("1")), Some("WINEMSYNC".to_owned()));
        assert!(ours("VICTORY_X") && ours("WINEDEBUG") && !ours("PATH"));
        let set = [("VICTORY_A".to_owned(), "1".to_owned()), ("VICTORY_Z".to_owned(), "long".repeat(40)), ("WINEMSYNC".to_owned(), "1".to_owned())];
        let text = lines(&reads.0, &set);
        assert!(text[0].starts_with("env reads (VICTORY_ENV_READS): rust read 3 names"), "{}", text[0]);
        assert_eq!(text[1..4], ["env read: VICTORY_A set=\"1\" reads=3 by=rust", "env read: VICTORY_B unset reads=1 by=rust", "env read: WINEMSYNC set=\"1\" reads=1 by=rust"]);
        assert_eq!(text[4], format!("env set but not read by rust: VICTORY_Z={:?}", "long".repeat(16)));
        assert_eq!(text.len(), 5);
    }

    /// On this program's own image: with the function put in, `std::env::var` of a name of ours is noted,
    /// set or not, and the answers are the real ones.
    #[cfg(windows)]
    #[test]
    fn the_programs_own_reads_are_seen() {
        // SAFETY: the test's own environment, before any other thread of this test reads these names.
        unsafe {
            std::env::set_var("VICTORY_ENV_READS", "1");
            std::env::set_var("VICTORY_ENV_READS_TEST_SET", "yes");
        }
        install();
        assert!(host::installed(), "GetEnvironmentVariableW not found in the test program's import table");
        assert_eq!(std::env::var("VICTORY_ENV_READS_TEST_SET").as_deref(), Ok("yes"));
        assert!(std::env::var("VICTORY_ENV_READS_TEST_UNSET").is_err());
        assert_eq!(std::env::var("VICTORY_ENV_READS_TEST_SET").as_deref(), Ok("yes"));
        let reads = READS.lock().unwrap().0.clone();
        let of = |name: &str| reads.iter().find(|r| r.name == name).map(|r| (r.set, r.value.clone(), r.reads));
        assert_eq!(of("VICTORY_ENV_READS_TEST_SET"), Some((true, "yes".to_owned(), 2)));
        assert_eq!(of("VICTORY_ENV_READS_TEST_UNSET"), Some((false, String::new(), 1)));
    }
}
