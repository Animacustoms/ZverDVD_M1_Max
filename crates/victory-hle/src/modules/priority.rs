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
//! - mac: `log`: nothing is changed. Every priority the title sets is said,
//!   and every 5 s a line: the threads it set below normal, and which
//!   threads ordered reads, at what priority and with how much processor
//!   time (each measures its own as it orders, through the Metal bridge:
//!   under Wine the time of another thread reads as 0 and one's own as the
//!   whole process's, so that of one that orders none is not known). (It sets
//!   some to -15, next to nothing on macOS: whether those order its reads is
//!   the question.) With the time each says its priority as macOS has it,
//!   the base one and the one it runs at ("mac 27/27"): what Wine's server
//!   made of the Windows one is then read, not taken from the formula above.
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
    /// Only said, nothing changed.
    pub log: bool,
}

pub(crate) const BELOW_NORMAL: i32 = -1;
pub(crate) const ABOVE_NORMAL: i32 = 1;

const fn mode_of(title: bool, streaming: bool) -> Mode {
    Mode { title, streaming, log: false }
}

/// The switch's value: `title`, `title_ds`, `ds` or `log`; anything else is
/// off.
pub(crate) fn parse(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("title") => mode_of(true, false),
        Some("title_ds") => mode_of(true, true),
        Some("ds") => mode_of(false, true),
        Some("log") => Mode { log: true, ..Mode::default() },
        _ => Mode::default(),
    }
}

/// The switch, read once.
pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = parse(std::env::var("VICTORY_THREAD_PRIORITY").ok().as_deref());
        if mode != Mode::default() {
            tracing::info!(
                title = mode.title,
                streaming = mode.streaming,
                log = mode.log,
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
    } else {
        asked
    }
}

/// Whether the title's priorities pass through us.
pub(crate) fn bound() -> bool {
    mode().title || mode().log
}

/// Under `log`: the calling thread ordered a read, or (`submit`) sent what
/// it ordered.
pub(crate) fn ordered(submit: bool) {
    if mode().log {
        host::ordered(submit);
    }
}

/// The 5 s line's words on a thread: its number, the priority it was given
/// and has now, its priority as macOS has it (base/current) if it said it,
/// the percent of one processor it got if it is known, its orders and
/// submits.
#[cfg_attr(not(windows), allow(dead_code))]
fn words(
    thread: u32,
    asked: Option<i32>,
    now: i32,
    mac: Option<[u32; 2]>,
    percent: Option<f64>,
    [orders, submits]: [u64; 2],
) -> String {
    let asked = asked.map_or("-".to_owned(), |a| a.to_string());
    let mac = mac.map_or(String::new(), |[base, current]| format!(", mac {base}/{current}"));
    let percent = percent.map_or("time not known".to_owned(), |p| format!("{p:.1}%"));
    format!("{thread} (asked {asked}, has {now}{mac}) {percent} orders {orders} submits {submits}")
}

/// `SetThreadPriority` for the title; bound only under `title` and `log`.
pub extern "system" fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32 {
    host::set_priority(mode(), thread, priority)
}

/// `GetThreadPriority` for the title: what it asked for; bound only under
/// `title` and `log`.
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
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, GetCurrentThreadId, GetThreadId, GetThreadPriority as get, OpenThread,
        SetThreadPriority as set, THREAD_QUERY_LIMITED_INFORMATION,
    };

    use super::{ABOVE_NORMAL, BELOW_NORMAL, Mode, given};

    /// The threads given above normal for a below-normal ask (few: a list).
    static LIFTED: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    fn lifted() -> std::sync::MutexGuard<'static, Vec<u32>> {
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
            list.retain(|&t| t != id);
            if given != asked {
                list.push(id);
            }
        }
        if mode.log && ok != 0 && id != 0 {
            watched(|w| w.entry(id).or_default().asked = Some(asked));
        }
        static SEEN: AtomicU32 = AtomicU32::new(0);
        let n = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 || n.is_power_of_two() || mode.log {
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
        if now == ABOVE_NORMAL && id != 0 && lifted().contains(&id) {
            BELOW_NORMAL
        } else {
            now
        }
    }

    /// A thread under `log`: the last priority the title gave it, its orders
    /// and submits since the last line, and its processor time (100 ns) as it
    /// measured it itself, with when: at the last line's end, and last.
    #[derive(Default)]
    struct Watched {
        asked: Option<i32>,
        ordered: [u64; 2],
        was: Option<(Instant, u64)>,
        is: Option<(Instant, u64)>,
        /// Its priority as macOS has it, base and current, as it last read it.
        mac: Option<[u32; 2]>,
    }

    /// The calling thread's processor time (100 ns), if it can be known.
    pub(super) fn own_time() -> Option<u64> {
        victory_gpu::metal_thread_cpu_ns().map(|ns| ns / 100)
    }

    /// Looks at the threads under `log`; the first look starts the thread
    /// that says the line.
    fn watched<T>(look: impl FnOnce(&mut HashMap<u32, Watched>) -> T) -> T {
        static WATCHED: Mutex<Option<HashMap<u32, Watched>>> = Mutex::new(None);
        static LINE: std::sync::Once = std::sync::Once::new();
        LINE.call_once(|| {
            let line = || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(5));
                    watched(say);
                }
            };
            if std::thread::Builder::new().name("victory priorities".into()).spawn(line).is_err() {
                tracing::warn!("VICTORY_THREAD_PRIORITY=log: its thread did not start");
            }
        });
        look(WATCHED.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_default())
    }

    pub(super) fn ordered(submit: bool) {
        // SAFETY: a plain call.
        let id = unsafe { GetCurrentThreadId() };
        watched(|w| {
            let t = w.entry(id).or_default();
            t.ordered[usize::from(submit)] += 1;
            // (Not at each of thousands of orders.)
            if t.is.is_none_or(|(at, _)| at.elapsed() >= Duration::from_millis(50))
                && let Some(time) = own_time()
            {
                t.is = Some((Instant::now(), time));
                t.was = t.was.or(t.is);
                t.mac = victory_gpu::metal_thread_mac_priority();
            }
        });
    }

    /// The line: threads below normal, and those that ordered reads. One that
    /// is gone is forgotten.
    fn say(threads: &mut HashMap<u32, Watched>) {
        let mut said = Vec::new();
        threads.retain(|&id, t| {
            // SAFETY: a thread's number; null if there is none.
            let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, id) };
            if handle.is_null() {
                return false;
            }
            // SAFETY: an open handle, closed once.
            let now = unsafe {
                let now = get(handle);
                CloseHandle(handle);
                now
            };
            // Between its first and last order of the window.
            let percent = match (t.was, t.is) {
                (Some((from, was)), Some((to, is))) if to > from + Duration::from_millis(500) => {
                    Some(is.saturating_sub(was) as f64 / 1e5 / to.duration_since(from).as_secs_f64())
                }
                _ => None,
            };
            t.was = t.is;
            let ordered = std::mem::take(&mut t.ordered);
            if now < 0 || t.asked.is_some_and(|a| a < 0) || ordered != [0; 2] {
                said.push((id, super::words(id, t.asked, now, t.mac, percent, ordered)));
            }
            true
        });
        said.sort_unstable();
        if !said.is_empty() {
            let said: Vec<String> = said.into_iter().map(|(_, s)| s).collect();
            tracing::info!("thread priorities (5 s; of one processor; reads ordered): {}", said.join("; "));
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
    pub(super) fn raise_current() {}

    pub(super) fn ordered(_: bool) {}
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

    /// `log` lifts nothing, and says a thread's numbers.
    #[test]
    fn log_changes_no_priority() {
        let log = parse(Some("log"));
        assert!(log.log && !log.title && !log.streaming);
        for p in [-15, BELOW_NORMAL, 0, 15] {
            assert_eq!(given(log, p), p);
        }
        assert_eq!(words(40, Some(-15), -15, None, Some(0.25), [3, 1]), "40 (asked -15, has -15) 0.2% orders 3 submits 1");
        assert_eq!(words(7, None, 0, None, None, [0, 0]), "7 (asked -, has 0) time not known orders 0 submits 0");
        assert_eq!(
            words(564, Some(-15), -15, Some([0, 4]), Some(2.25), [9, 0]),
            "564 (asked -15, has -15, mac 0/4) 2.2% orders 9 submits 0"
        );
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
