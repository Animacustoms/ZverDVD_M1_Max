//! `VICTORY_THREAD_PRIORITY` (off by default): a probe of thread priorities
//! on the frame's path under Wine on macOS.
//!
//! Wine's server turns a Windows priority into a Mach one
//! (`server/thread.c`, `get_mach_importance`: base 31 plus
//! `-31 + (p - 1) * 63 / 14`, with `p` the class base 8 plus the thread's
//! own): below normal 27, normal 31, above normal 36, highest 40, time
//! critical 63 (fixed, not timeshare). The title runs its command-list and
//! memory threads below normal (27): under its recording workers and under
//! our own threads, all at normal (31).
//!
//! - `title`: a thread the title sets below normal runs above normal
//!   (27 -> 36); `GetThreadPriority` still answers below normal for it.
//! - `title_ds`: that, and the DirectStorage workers run above normal too
//!   (31 -> 36), level with those threads, so the lift takes no core from
//!   streaming.
//! - mac: `ds`: the DirectStorage workers alone run above normal (31 -> 36);
//!   the title's threads stay where it set them. Above the title's recording
//!   threads (27) and our own (31, rayon's among them), which under
//!   `VICTORY_MIRROR_PUT_OFF=1` make slots instead of sleeping on BUILDING
//!   (series pb, 12 Dec: streaming p95 64.7 -> 124.4 ms with the worker's own
//!   time unchanged).
//!
//! Nothing here runs streaming below where it was: a slower stream shows as
//! models and buildings loading late, a loss of quality.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::OnceLock;

/// What [`VICTORY_THREAD_PRIORITY`](self) changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mode {
    /// The title's below-normal threads run above normal.
    pub title: bool,
    /// The DirectStorage workers run above normal.
    pub streaming: bool,
    /// leonida: `VICTORY_AUDIO_REALTIME=1`: a thread the title sets to
    /// highest runs time critical (Mach 63, fixed: never preempted by the
    /// render threads), and so does our XMA decoder. The cure measured on
    /// BareMetalVI (the title's mixer made 68 to 84 of its 100 passes a
    /// second; real time brought it to 100), idea from neonframes and
    /// MTrv0/AMD-UM#6 (`VICTORY_XMA_PRIORITY`).
    pub audio: bool,
}

pub(crate) const BELOW_NORMAL: i32 = -1;
pub(crate) const ABOVE_NORMAL: i32 = 1;

const fn mode_of(title: bool, streaming: bool) -> Mode {
    Mode { title, streaming, audio: false }
}

pub(crate) const HIGHEST: i32 = 2;
pub(crate) const TIME_CRITICAL: i32 = 15;

/// `VICTORY_AUDIO_REALTIME`, read once.
pub(crate) fn audio_realtime() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_AUDIO_REALTIME").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("VICTORY_AUDIO_REALTIME: highest -> time critical, XMA decoder time critical");
        }
        on
    })
}

/// leonida: `VICTORY_AUDIO_LIVE=1` makes the audio fixes switchable while the
/// game runs, from `Z:\tmp\leonida-audio-live` (`steady=0|1 rt=0|1 prio=0|1`),
/// read every 250 ms. Each change is logged (`leonida audio live`), so one run
/// can measure each fix on and off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Live {
    pub steady: bool,
    pub rt: bool,
    pub prio: bool,
}

pub(crate) fn live_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_AUDIO_LIVE").is_ok_and(|v| v.trim() == "1"))
}

fn parse_live(text: &str) -> Live {
    let mut l = Live { steady: true, rt: true, prio: true };
    for word in text.split_whitespace() {
        let on = word.ends_with("=1");
        match word.split('=').next() {
            Some("steady") => l.steady = on,
            Some("rt") => l.rt = on,
            Some("prio") => l.prio = on,
            _ => {}
        }
    }
    l
}

static LIVE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0b111);

/// The current live settings (all on until the file says otherwise).
pub(crate) fn live() -> Live {
    let b = LIVE.load(std::sync::atomic::Ordering::Relaxed);
    Live { steady: b & 1 != 0, rt: b & 2 != 0, prio: b & 4 != 0 }
}

/// Starts the file poller once; applies `rt` and `prio` on each change.
pub(crate) fn start_live() {
    static STARTED: OnceLock<()> = OnceLock::new();
    if !live_on() {
        return;
    }
    STARTED.get_or_init(|| {
        let _ = std::thread::Builder::new().name("leonida audio live".into()).spawn(|| {
            let mut last = live();
            loop {
                std::thread::sleep(std::time::Duration::from_millis(250));
                let Ok(text) = std::fs::read_to_string("Z:\\tmp\\leonida-audio-live") else { continue };
                let now = parse_live(&text);
                if now == last {
                    continue;
                }
                LIVE.store(now.steady as u8 | (now.rt as u8) << 1 | (now.prio as u8) << 2, std::sync::atomic::Ordering::Relaxed);
                if now.rt != last.rt {
                    host::reapply(now.rt);
                }
                if now.prio != last.prio {
                    host::process_priority(now.prio);
                }
                tracing::info!(steady = now.steady, rt = now.rt, prio = now.prio, "leonida audio live");
                last = now;
            }
        });
    });
}

/// Our XMA decoder thread starting: time critical under the switch.
static DECODER_THREAD: OnceLock<u32> = OnceLock::new();

pub(crate) fn audio_worker() {
    #[cfg(windows)]
    {
        // SAFETY: a plain query.
        let _ = DECODER_THREAD.set(unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() });
    }
    start_live();
    if audio_realtime() {
        host::raise_current_to(TIME_CRITICAL);
    }
}

/// The switch's value: `title`, `title_ds` or `ds`; anything else is off.
pub(crate) fn parse(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("title") => mode_of(true, false),
        Some("title_ds") => mode_of(true, true),
        Some("ds") => mode_of(false, true),
        _ => Mode::default(),
    }
}

/// The switch, read once.
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mut mode = parse(std::env::var("VICTORY_THREAD_PRIORITY").ok().as_deref());
        mode.audio = audio_realtime();
        if mode != Mode::default() {
            tracing::info!(
                title = mode.title,
                streaming = mode.streaming,
                "VICTORY_THREAD_PRIORITY: title = the title's below-normal threads at above normal; \
                 streaming = dstorage workers at above normal"
            );
        }
        mode
    })
}

/// The priority a thread is given when the title asks for `asked`.
pub(crate) fn given(mode: Mode, asked: i32) -> i32 {
    if mode.title && asked == BELOW_NORMAL {
        ABOVE_NORMAL
    } else if mode.audio && asked == HIGHEST {
        TIME_CRITICAL
    } else {
        asked
    }
}

/// `SetThreadPriority` for the title; bound only under `title`.
pub extern "system" fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32 {
    host::set_priority(mode(), thread, priority)
}

/// `GetThreadPriority` for the title: what it asked for; bound only under
/// `title`.
pub extern "system" fn GetThreadPriority(thread: *mut c_void) -> i32 {
    host::get_priority(thread)
}

/// A DirectStorage worker starting: raised under `title_ds`.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn dstorage_worker() {
    if mode().streaming {
        host::raise_current();
    }
}

#[cfg(windows)]
mod host {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};

    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetThreadId, GetThreadPriority as get, SetThreadPriority as set,
    };

    use super::{ABOVE_NORMAL, Mode, given};

    /// The threads given above normal for a below-normal ask (few: a list).
    static LIFTED: Mutex<Vec<(u32, i32)>> = Mutex::new(Vec::new());

    fn lifted() -> std::sync::MutexGuard<'static, Vec<(u32, i32)>> {
        LIFTED.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn set_priority(mode: Mode, thread: *mut c_void, asked: i32) -> i32 {
        let given = given(mode, asked);
        // SAFETY: the title's own handle and value, passed on.
        let ok = unsafe { set(thread, given) };
        // SAFETY: as above; 0 for a handle that is not a thread's.
        let id = unsafe { GetThreadId(thread) };
        if ok != 0 && id != 0 {
            let mut list = lifted();
            list.retain(|&(t, _)| t != id);
            if given != asked {
                list.push((id, asked));
            }
        }
        static SEEN: AtomicU32 = AtomicU32::new(0);
        let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 || n.is_power_of_two() {
            tracing::info!(
                n,
                thread = id,
                asked,
                given,
                ok,
                "VICTORY_THREAD_PRIORITY: the title set a thread's priority"
            );
        }
        ok
    }

    pub(super) fn get_priority(thread: *mut c_void) -> i32 {
        // SAFETY: the title's own handle, passed on.
        let now = unsafe { get(thread) };
        // SAFETY: as above.
        let id = unsafe { GetThreadId(thread) };
        if id != 0
            && let Some(&(_, asked)) = lifted().iter().find(|&&(t, _)| t == id)
        {
            asked
        } else {
            now
        }
    }

    /// Every thread the audio switch lifted, back to what it asked (`on`
    /// false) or lifted again (`on` true).
    pub(super) fn reapply(on: bool) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenThread, THREAD_SET_INFORMATION, THREAD_QUERY_INFORMATION};
        let list: Vec<(u32, i32)> = lifted().clone();
        let mut n = 0;
        for (id, asked) in list {
            if asked != super::HIGHEST {
                continue;
            }
            let p = if on { super::TIME_CRITICAL } else { asked };
            // SAFETY: a thread id we saw; a failed open is skipped.
            let h = unsafe { OpenThread(THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION, 0, id) };
            if !h.is_null() {
                // SAFETY: the handle just opened.
                n += unsafe { set(h, p) } as u32;
                // SAFETY: as above.
                unsafe { CloseHandle(h) };
            }
        }
        if let Some(t) = super::DECODER_THREAD.get() {
            // SAFETY: as above.
            let h = unsafe { OpenThread(THREAD_SET_INFORMATION, 0, *t) };
            if !h.is_null() {
                // SAFETY: as above.
                unsafe { set(h, if on { super::TIME_CRITICAL } else { 0 }) };
                // SAFETY: as above.
                unsafe { CloseHandle(h) };
            }
        }
        tracing::info!(on, threads = n, "leonida audio live: real-time threads reapplied");
    }

    pub(super) fn process_priority(on: bool) {
        use windows_sys::Win32::System::Threading::{
            ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass,
        };
        let class = if on { ABOVE_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS };
        // SAFETY: a plain process setting.
        unsafe { SetPriorityClass(GetCurrentProcess(), class) };
    }

    pub(super) fn raise_current_to(p: i32) {
        // SAFETY: a plain call on our own thread.
        if unsafe { set(GetCurrentThread(), p) } == 0 {
            tracing::warn!("VICTORY_AUDIO_REALTIME: a thread was not raised");
        }
    }

    pub(super) fn raise_current() {
        // SAFETY: a plain call on our own thread.
        if unsafe { set(GetCurrentThread(), ABOVE_NORMAL) } == 0 {
            tracing::warn!("VICTORY_THREAD_PRIORITY: a dstorage worker was not raised");
        }
    }
}

#[cfg(not(windows))]
mod host {
    use std::ffi::c_void;

    use super::Mode;

    pub(super) fn set_priority(_: Mode, _: *mut c_void, _: i32) -> i32 {
        0
    }

    pub(super) fn get_priority(_: *mut c_void) -> i32 {
        0
    }

    #[allow(dead_code)]
    /// Every thread the audio switch lifted, back to what it asked (`on`
    /// false) or lifted again (`on` true).
    pub(super) fn reapply(on: bool) {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Threading::{OpenThread, THREAD_SET_INFORMATION, THREAD_QUERY_INFORMATION};
        let list: Vec<(u32, i32)> = lifted().clone();
        let mut n = 0;
        for (id, asked) in list {
            if asked != super::HIGHEST {
                continue;
            }
            let p = if on { super::TIME_CRITICAL } else { asked };
            // SAFETY: a thread id we saw; a failed open is skipped.
            let h = unsafe { OpenThread(THREAD_SET_INFORMATION | THREAD_QUERY_INFORMATION, 0, id) };
            if !h.is_null() {
                // SAFETY: the handle just opened.
                n += unsafe { set(h, p) } as u32;
                // SAFETY: as above.
                unsafe { CloseHandle(h) };
            }
        }
        if let Some(t) = super::DECODER_THREAD.get() {
            // SAFETY: as above.
            let h = unsafe { OpenThread(THREAD_SET_INFORMATION, 0, *t) };
            if !h.is_null() {
                // SAFETY: as above.
                unsafe { set(h, if on { super::TIME_CRITICAL } else { 0 }) };
                // SAFETY: as above.
                unsafe { CloseHandle(h) };
            }
        }
        tracing::info!(on, threads = n, "leonida audio live: real-time threads reapplied");
    }

    pub(super) fn process_priority(on: bool) {
        use windows_sys::Win32::System::Threading::{
            ABOVE_NORMAL_PRIORITY_CLASS, GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass,
        };
        let class = if on { ABOVE_NORMAL_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS };
        // SAFETY: a plain process setting.
        unsafe { SetPriorityClass(GetCurrentProcess(), class) };
    }

    pub(super) fn raise_current_to(p: i32) {
        // SAFETY: a plain call on our own thread.
        if unsafe { set(GetCurrentThread(), p) } == 0 {
            tracing::warn!("VICTORY_AUDIO_REALTIME: a thread was not raised");
        }
    }

    pub(super) fn raise_current() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_values_turn_it_on() {
        assert_eq!(parse(None), Mode::default());
        assert_eq!(parse(Some("")), Mode::default());
        assert_eq!(parse(Some("1")), Mode::default());
        assert_eq!(parse(Some("ours")), Mode::default());
        assert_eq!(parse(Some("title")), mode_of(true, false));
        assert_eq!(parse(Some(" title_ds ")), mode_of(true, true));
        assert_eq!(parse(Some("ds")), mode_of(false, true));
        assert_eq!(parse(Some("DS")), Mode::default());
    }

    /// Under `ds` the title's threads keep what it asks for: the workers
    /// alone are raised.
    #[test]
    fn ds_lifts_no_title_thread() {
        let ds = parse(Some("ds"));
        assert!(ds.streaming && !ds.title);
        for p in [-15, -2, BELOW_NORMAL, 0, ABOVE_NORMAL, 2, 15] {
            assert_eq!(given(ds, p), p);
        }
    }

    #[test]
    fn only_below_normal_is_lifted() {
        for mode in [parse(Some("title")), parse(Some("title_ds"))] {
            for p in [-15, -2, 0, 1, 2, 15] {
                assert_eq!(given(mode, p), p);
            }
            assert_eq!(given(mode, BELOW_NORMAL), ABOVE_NORMAL);
        }
        assert_eq!(given(Mode::default(), BELOW_NORMAL), BELOW_NORMAL);
    }

    #[test]
    fn audio_lifts_only_highest() {
        let m = Mode { audio: true, ..Mode::default() };
        for p in [-15, -2, BELOW_NORMAL, 0, ABOVE_NORMAL, 15] {
            assert_eq!(given(m, p), p);
        }
        assert_eq!(given(m, HIGHEST), TIME_CRITICAL);
        assert_eq!(given(Mode::default(), HIGHEST), HIGHEST);
    }

    /// A thread the title sets below normal runs above normal, the title
    /// reads back below normal, and a later normal ask is kept as asked.
    #[test]
    #[cfg(windows)]
    fn a_lifted_thread_reads_back_as_asked() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority as real};
        std::thread::spawn(|| {
            let title = parse(Some("title"));
            // SAFETY: the pseudo-handle of this thread.
            let me = unsafe { GetCurrentThread() };
            assert_ne!(host::set_priority(title, me, BELOW_NORMAL), 0);
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, ABOVE_NORMAL);
            assert_eq!(host::get_priority(me), BELOW_NORMAL);
            assert_ne!(host::set_priority(title, me, 0), 0);
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, 0);
            assert_eq!(host::get_priority(me), 0);
            // Off: passed on unchanged.
            assert_ne!(host::set_priority(Mode::default(), me, BELOW_NORMAL), 0);
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, BELOW_NORMAL);
            assert_eq!(host::get_priority(me), BELOW_NORMAL);
            // A raised worker runs above normal.
            host::raise_current();
            // SAFETY: as above.
            assert_eq!(unsafe { real(me) }, ABOVE_NORMAL);
        })
        .join()
        .unwrap();
    }
}
