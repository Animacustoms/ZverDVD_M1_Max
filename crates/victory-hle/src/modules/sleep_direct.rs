//! macOS port (`VICTORY_SLEEP_DIRECT=audio|1|log`, off by default): the
//! title's `Sleep` without Wine's yield.
//!
//! from WinMac ab1d7f8 (`crates/winmac-hle/src/modules/sleep_direct.rs`,
//! GPL-3.0-or-later; there `WINMAC_SLEEP_DIRECT`): the switch's values, what
//! a `Sleep` does by thread and length ([`action`]), and the wait on an
//! event nobody sets. Ours here: the value `log`, the line every 5 s, and
//! the line at the title's first `Sleep`.
//!
//! Wine's `NtDelayExecution` calls `sched_yield` before every sleep, and for
//! `Sleep(0)` does nothing else. On macOS a yield with every core busy
//! depresses the thread's priority for up to a scheduler quantum (10 ms),
//! real-time threads included. The source measured the title's mixer's
//! `Sleep(2)` at exactly 10.0 ms again and again under CPU load. Here, by
//! a review of the image of 22 December, the title's loop that waits for
//! its reads spins without a sleep and sleeps 1 ms only where a lock is
//! busy (that the function it calls there is `Sleep` was not checked): what
//! the title's sleeps of 1 ms really take, `log` says.
//!
//! With the switch a timed sleep is a wait with a time limit on an event
//! nobody sets (no yield on the way), and `Sleep(0)` on an audio thread
//! returns at once.
//!
//! - `audio`: the title's audio threads only (those that have called the
//!   audio unit's queue, its result count, the DSP's submit, or the output
//!   stream's update: [`mark_audio_thread`]).
//! - `1`: timed sleeps of every thread of the title's; `Sleep(0)` still
//!   only on audio threads, since other threads spin on it and would hold a
//!   core. `Sleep(INFINITE)` is the host's with every value.
//! - `log`: nothing is changed (every `Sleep` is the host's); only the
//!   lines below, to see what the sleeps cost as they are.
//! - `waits`: nothing is changed either; the title's sleeps and its other
//!   waits with a time limit are counted by limit and priority, with how
//!   late they end, in a line of their own (`super::wait_lag`) in place of
//!   the one below.
//!
//! Unset (or `0`): the title's `Sleep` is not taken at all, it goes to the
//! host as ever. With any of the other values the title's import of `Sleep`
//! (kernel32, kernelbase, the synch API set) is this module's: a line at the
//! first one says that the import was caught, and every 5 s in which there
//! was a sleep of 1 or 2 ms a line gives how many sleeps there were, how
//! many of them `Sleep(0)`, and for those of 1 and 2 ms the count, the mean,
//! the 95th percentile and the longest of what they really took. The
//! measuring is two readings of the clock a sleep and a few atomic adds.
//!
//! Our own threads' sleeps are not the title's import and do not come here
//! (`VICTORY_SLEEP_PLAIN` is theirs).
#![allow(non_snake_case)]

use std::cell::Cell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::{HleModule, hle_export};

/// The switch.
pub(crate) const SWITCH: &str = "VICTORY_SLEEP_DIRECT";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Mode {
    Off,
    /// Counted and timed, nothing changed.
    Log,
    /// As `Log`, by `super::wait_lag`, with the other waits.
    Waits,
    Audio,
    All,
}

pub(crate) fn parse(value: Option<&str>) -> Mode {
    match value.map(str::trim) {
        Some("waits") => Mode::Waits,
        Some("audio") => Mode::Audio,
        Some("1") => Mode::All,
        Some("log") => Mode::Log,
        _ => Mode::Off,
    }
}

pub(crate) fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let value = std::env::var(SWITCH).ok();
        let mode = parse(value.as_deref());
        match (mode, value.as_deref().map(str::trim)) {
            (Mode::Off, None | Some("" | "0")) => {}
            (Mode::Off, Some(other)) => tracing::warn!("{SWITCH}={other}: unknown (audio, 1, log, waits): off"),
            (Mode::Waits, _) if super::event_watch::on() => {
                tracing::warn!("{SWITCH}=waits: OFF: the event watch (VICTORY_PAUSE_WATCH=1 with VICTORY_DSTORAGE_STATS=1) takes the title's WaitForSingleObject; leave one of the two out");
                return Mode::Off;
            }
            (Mode::Waits, _) => tracing::info!(
                "{SWITCH}=waits: the title's Sleep, WaitForSingleObject, WaitForSingleObjectEx and WaitForMultipleObjects are counted, nothing is changed; a \"wait lag\" line every 5 s"
            ),
            (Mode::Log, _) => tracing::info!(
                "{SWITCH}=log: the title's Sleep is counted and timed, nothing is changed; a line every 5 s with a sleep of 1 or 2 ms"
            ),
            _ => tracing::info!(
                ?mode,
                "{SWITCH}: the title's timed Sleep waits without Wine's yield (audio: on its audio threads; 1: on every thread; Sleep(0) returns at once on audio threads alone); a line every 5 s with a sleep of 1 or 2 ms"
            ),
        }
        mode
    })
}

/// Whether the title's `Sleep` is taken at all (`VICTORY_SLEEP_ZERO=1`
/// counts by it too, and changes none; `VICTORY_SLEEP_ZERO_SKIP` leaves
/// one `Sleep(0)` or two out).
pub(crate) fn on() -> bool {
    // (Each asked, so that each says at the start what it does.)
    let (zero, skip) = (super::sleep_zero::on(), super::sleep_yield::on());
    mode() != Mode::Off || zero || skip
}

thread_local! {
    static AUDIO: Cell<bool> = const { Cell::new(false) };
}

/// The calling thread mixes, decodes or writes the title's sound. (One
/// load of the mode where the switch is off.)
pub(crate) fn mark_audio_thread() {
    if on() {
        AUDIO.with(|a| a.set(true));
    }
}

/// What a `Sleep(ms)` on this thread does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Action {
    Host,
    Return,
    Wait,
}

pub(crate) fn action(mode: Mode, audio: bool, ms: u32) -> Action {
    match (mode, audio, ms) {
        (Mode::Off | Mode::Log | Mode::Waits, ..) | (Mode::Audio, false, _) | (Mode::All, false, 0) => Action::Host,
        // INFINITE: a thread parking itself for good.
        (_, _, u32::MAX) => Action::Host,
        (_, true, 0) => Action::Return,
        _ => Action::Wait,
    }
}

/// What the sleeps of 1 and 2 ms really took: a count by tenth of a
/// millisecond up to 25 ms (the last one: that and longer).
const BINS: usize = 250;
static TOOK: [AtomicU32; BINS] = [const { AtomicU32::new(0) }; BINS];
/// Their sum and the longest (us); all sleeps and those of 0 ms.
static SUM: AtomicU64 = AtomicU64::new(0);
static LONGEST: AtomicU64 = AtomicU64::new(0);
static ALL: AtomicU32 = AtomicU32::new(0);
static ZERO: AtomicU32 = AtomicU32::new(0);
/// When the next line is due (us from the first sleep).
static LINE_AT: AtomicU64 = AtomicU64::new(LINE_EVERY);
const LINE_EVERY: u64 = 5_000_000;

/// The line's numbers from the counts of one period: the count, the mean
/// and the 95th percentile (ms; a bin's upper edge); `None` without one.
fn figures(bins: &[u32], sum_us: u64) -> Option<(u32, f64, f64)> {
    let count: u32 = bins.iter().sum();
    if count == 0 {
        return None;
    }
    let rank = (u64::from(count) * 95).div_ceil(100);
    let mut seen = 0u64;
    let bin = bins
        .iter()
        .position(|n| {
            seen += u64::from(*n);
            seen >= rank
        })
        .unwrap_or(bins.len() - 1);
    Some((count, sum_us as f64 / 1e3 / f64::from(count), (bin + 1) as f64 / 10.))
}

/// One sleep of the title's is over: `asked` ms, it took `took_us`, at `now_us` from the first one.
fn note(asked: u32, took_us: u64, now_us: u64) {
    ALL.fetch_add(1, Ordering::Relaxed);
    if asked == 0 {
        ZERO.fetch_add(1, Ordering::Relaxed);
    } else if asked <= 2 {
        TOOK[((took_us / 100) as usize).min(BINS - 1)].fetch_add(1, Ordering::Relaxed);
        SUM.fetch_add(took_us, Ordering::Relaxed);
        LONGEST.fetch_max(took_us, Ordering::Relaxed);
    }
    let due = LINE_AT.load(Ordering::Relaxed);
    if now_us >= due && LINE_AT.compare_exchange(due, now_us + LINE_EVERY, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        // (One thread a period gets here; sleeps counted while it reads go to the next line.)
        let bins: Vec<u32> = TOOK.iter().map(|n| n.swap(0, Ordering::Relaxed)).collect();
        let (sum, longest) = (SUM.swap(0, Ordering::Relaxed), LONGEST.swap(0, Ordering::Relaxed));
        let (all, zero) = (ALL.swap(0, Ordering::Relaxed), ZERO.swap(0, Ordering::Relaxed));
        if let Some((count, mean, p95)) = figures(&bins, sum) {
            tracing::info!(
                "sleep direct: in {:.1} s {all} sleeps of the title's ({zero} of them Sleep(0)); of 1 and 2 ms: {count}, took {mean:.2} ms on average, 95% within {p95:.1} ms, the longest {:.1} ms ({SWITCH}={})",
                (now_us + LINE_EVERY - due) as f64 / 1e6,
                longest as f64 / 1e3,
                match mode() {
                    Mode::Log | Mode::Waits => "log: the host's Sleep",
                    Mode::Audio => "audio",
                    Mode::All => "1",
                    Mode::Off => "off",
                }
            );
        }
    }
}

/// `Sleep(ms)` for the title, called from `caller` (the return address): the
/// host's, or the one without the yield.
#[cfg(windows)]
extern "system" fn sleep(ms: u32, caller: usize) {
    #[cfg(test)]
    tests::CALLER.with(|c| c.set(caller));
    use windows_sys::Win32::System::Threading::{CreateEventW, GetCurrentThreadId, Sleep, WaitForSingleObject};
    static FIRST: OnceLock<std::time::Instant> = OnceLock::new();
    // mac (`=waits`, log only): the host's Sleep leaves the thread's last error alone, and so does the counting.
    let waits = mode() == Mode::Waits;
    let _kept = waits.then(super::wait_lag::LastError::keep);
    let audio = AUDIO.with(Cell::get);
    let what = action(mode(), audio, ms);
    let start = *FIRST.get_or_init(|| {
        // SAFETY: no arguments.
        let thread = unsafe { GetCurrentThreadId() };
        tracing::info!(thread, ms, "sleep direct: the title's import of Sleep is caught (its first call)");
        std::time::Instant::now()
    });
    let level = if waits && !super::wait_lag::untimed(true, ms) { Some(super::wait_lag::level()) } else { None };
    let before = std::time::Instant::now();
    // mac (`VICTORY_SLEEP_ZERO_SKIP`; one load without it): the yields in the middle of the title's work.
    let half_b = ms == 0 && super::sleep_yield::half_b();
    if ms == 0 && super::sleep_yield::skip(caller, half_b) {
        if super::sleep_zero::on() {
            super::sleep_zero::note(caller, None, half_b, before - start);
        }
        return;
    }
    match what {
        // SAFETY: the title's call, passed on.
        Action::Host => unsafe { Sleep(ms) },
        Action::Return => std::hint::spin_loop(),
        Action::Wait => {
            static NEVER: OnceLock<usize> = OnceLock::new();
            // SAFETY: an unnamed manual-reset event that nothing sets, kept for the life of the process.
            let event = *NEVER.get_or_init(|| unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) } as usize);
            if event == 0 {
                // SAFETY: as above.
                unsafe { Sleep(ms) }
            } else {
                // SAFETY: a wait on our own live handle; it ends at the time limit.
                unsafe { WaitForSingleObject(event as _, ms) };
            }
        }
    }
    if ms != u32::MAX {
        let after = std::time::Instant::now();
        if let Some(level) = level {
            super::wait_lag::over(true, ms, level, super::wait_lag::End::Out, after - before, caller);
        } else if mode() != Mode::Off && !waits {
            note(ms, (after - before).as_micros() as u64, (after - start).as_micros() as u64);
        }
        if ms == 0 && super::sleep_zero::on() {
            super::sleep_zero::note(caller, Some(after - before), half_b, after - start);
        }
    }
}

/// The title's import: the return address is on the stack only here, before
/// any frame of ours (the title may jump here from a function of its own:
/// it is then that one's caller).
#[cfg(windows)]
#[unsafe(naked)]
extern "system" fn Sleep(_ms: u32) {
    core::arch::naked_asm!("mov rdx, [rsp]", "jmp {f}", f = sym sleep)
}

#[cfg(windows)]
pub(crate) fn module() -> HleModule {
    HleModule {
        name: "sleep_direct",
        dlls: &["kernel32.dll", "kernelbase.dll", "api-ms-win-core-synch-*"],
        exports: vec![hle_export!(Sleep)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The return address the last `Sleep` of the thread was given.
        pub(super) static CALLER: Cell<usize> = const { Cell::new(0) };
    }

    /// The import's `Sleep` hands on where its call returns to, called
    /// outright and jumped to from a function that ends in it (as the
    /// recording task's does: then it is that one's caller), and the sleep
    /// takes its time.
    #[cfg(windows)]
    #[test]
    fn the_import_hands_on_the_return_address() {
        /// `Sleep(ecx)` by a jump.
        #[unsafe(naked)]
        extern "system" fn ends_in_sleep(_ms: u32) {
            core::arch::naked_asm!("jmp {f}", f = sym Sleep)
        }
        for f in [Sleep as *const () as usize, ends_in_sleep as *const () as usize] {
            for ms in [0u32, 20] {
                let start = std::time::Instant::now();
                let after: usize;
                // SAFETY: a call by the Windows convention with its 32 bytes of home space on an aligned stack.
                unsafe {
                    core::arch::asm!(
                        "mov r12, rsp", "and rsp, -16", "sub rsp, 32", "call r10", "2:", "mov rsp, r12", "lea rax, [rip + 2b]",
                        in("r10") f, lateout("rax") after, in("ecx") ms, out("r12") _, clobber_abi("system"),
                    );
                }
                assert_eq!(CALLER.with(Cell::get), after, "Sleep({ms})");
                assert!(start.elapsed().as_millis() as u32 + 1 >= ms, "Sleep({ms}) took {:?}", start.elapsed());
            }
        }
    }

    #[test]
    fn switch_values() {
        assert_eq!(parse(None), Mode::Off);
        assert_eq!(parse(Some("0")), Mode::Off);
        assert_eq!(parse(Some("all")), Mode::Off);
        assert_eq!(parse(Some("audio")), Mode::Audio);
        assert_eq!(parse(Some("1")), Mode::All);
        assert_eq!(parse(Some("log")), Mode::Log);
        assert_eq!(parse(Some(" waits")), Mode::Waits);
    }

    #[test]
    fn only_asked_for_sleeps_change() {
        for ms in [0, 1, 2, 10, u32::MAX] {
            assert_eq!(action(Mode::Off, true, ms), Action::Host);
            assert_eq!(action(Mode::Log, true, ms), Action::Host);
            assert_eq!(action(Mode::Log, false, ms), Action::Host);
            assert_eq!(action(Mode::Waits, true, ms), Action::Host);
            assert_eq!(action(Mode::Audio, false, ms), Action::Host);
        }
        assert_eq!(action(Mode::Audio, true, 0), Action::Return);
        assert_eq!(action(Mode::Audio, true, 2), Action::Wait);
        assert_eq!(action(Mode::All, false, 2), Action::Wait);
        // Other threads spin on Sleep(0): it stays the host's yield.
        assert_eq!(action(Mode::All, false, 0), Action::Host);
        assert_eq!(action(Mode::All, true, 0), Action::Return);
        assert_eq!(action(Mode::All, true, u32::MAX), Action::Host);
        assert_eq!(action(Mode::All, false, u32::MAX), Action::Host);
    }

    /// The line's figures: the mean of what the sleeps took, and the bin
    /// edge within which 95 of 100 fell.
    #[test]
    fn the_lines_figures() {
        assert_eq!(figures(&[0; BINS], 0), None);
        let mut bins = [0u32; BINS];
        bins[12] = 90; // 1.2 to 1.3 ms
        bins[100] = 10; // 10.0 to 10.1 ms
        let (count, mean, p95) = figures(&bins, 90 * 1_250 + 10 * 10_050).unwrap();
        assert_eq!(count, 100);
        assert!((mean - 2.13).abs() < 1e-9, "{mean}");
        assert_eq!(p95, 10.1);
        bins[100] = 4;
        assert_eq!(figures(&bins, 1).unwrap().2, 1.3);
    }
}
