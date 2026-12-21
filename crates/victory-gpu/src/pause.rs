//! mac: a sleep that makes no timer (`VICTORY_SLEEP_PLAIN=1`, off by
//! default).
//!
//! `std::thread::sleep` on Windows makes a high-resolution waitable timer,
//! sets it, waits on it and closes it: under Wine three requests to the
//! server and a wait through it for every sleep. A thread that sleeps a few
//! milliseconds at a time (the pad's poll, the haptics' feed, the held
//! work's timer) spends more in those requests than in its own work. With
//! the switch [`sleep`] waits instead on a word of its own that nobody
//! wakes, for the same time in the same 100 ns units (`RtlWaitOnAddress`
//! with a timeout: the wait std's own parking uses, which Wine keeps in the
//! thread, with no request to the server). Without the switch it is
//! `std::thread::sleep`.
//!
//! A plain delay (`NtDelayExecution`, what `Sleep` is) was tried first and
//! does not keep the time under Wine on a Mac: 50 sleeps of 8 ms took 532 ms
//! against the timer's 418 to 484, and 50 of 2 ms 144 to 359 ms against 120
//! (this module's test, 20 December). One wait on a word for the whole
//! time took 9.6 ms for 8; asked in parts ([`sleep`]'s loop) it takes 8.2
//! for 8 and 2.0 for 2, where the timer takes 8.5 to 9.2 and 2.4: nearer
//! what is asked than the timer, never under it.

use std::time::Duration;

/// Whether `VICTORY_SLEEP_PLAIN=1` is set (read once; said once).
pub fn plain() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = cfg!(windows) && std::env::var("VICTORY_SLEEP_PLAIN").is_ok_and(|v| v == "1");
        if on {
            tracing::info!("VICTORY_SLEEP_PLAIN=1: our threads' short sleeps are waits on a word with a timeout, with no timer made for each");
        }
        on
    })
}

/// The wait's length for the kernel: `time` in 100 ns units rounded up,
/// at least one, negative (a relative time).
fn interval(time: Duration) -> i64 {
    let units = time.as_nanos().div_ceil(100).clamp(1, i64::MAX as u128) as i64;
    -units
}

/// Sleeps for `time`: as `std::thread::sleep`, or with the switch a wait
/// with no timer ([`plain`]). Nothing for no time, as there.
pub fn sleep(time: Duration) {
    if !plain() {
        return std::thread::sleep(time);
    }
    sleep_plain(time);
}

#[cfg(windows)]
fn sleep_plain(time: Duration) {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlWaitOnAddress(address: *const core::ffi::c_void, compare: *const core::ffi::c_void, size: usize, timeout: *const i64) -> i32;
    }
    // A word of this call's own that nobody writes or wakes: the wait ends by its time alone.
    let (word, same) = (std::sync::atomic::AtomicU32::new(0), 0u32);
    let started = std::time::Instant::now();
    let mut left = time;
    // (A wait may end early, by the clock's step or for nothing; what is left is waited out, as std does.)
    while !left.is_zero() {
        // A wait of this kind ends late by about a tenth of its length here (8 ms took 9.6, the timer's 8.5 to 9):
        // four fifths of what is left is asked while more than 200 us is, and the rest then.
        let ask = if left > Duration::from_micros(200) { left.mul_f64(0.8) } else { left };
        let interval = interval(ask);
        // SAFETY: two words of this frame, four bytes each, and an interval of ours, all read by the call.
        unsafe { RtlWaitOnAddress(word.as_ptr().cast(), (&raw const same).cast(), 4, &interval) };
        left = time.saturating_sub(started.elapsed());
    }
}

#[cfg(not(windows))]
fn sleep_plain(time: Duration) {
    std::thread::sleep(time);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_delay_is_the_time_in_100_ns_units_rounded_up() {
        assert_eq!(interval(Duration::from_millis(8)), -80_000);
        assert_eq!(interval(Duration::from_micros(20)), -200);
        assert_eq!(interval(Duration::from_nanos(1)), -1);
        assert_eq!(interval(Duration::from_nanos(101)), -2);
        assert_eq!(interval(Duration::MAX), -i64::MAX);
    }

    /// The sleep with no timer keeps a loop's period as the timer's does:
    /// 50 sleeps of 2 ms and of 8 ms each take no less than asked and, in
    /// all, stay within what `std::thread::sleep` takes for the same plus a
    /// millisecond a sleep.
    #[test]
    fn a_plain_sleep_keeps_the_period() {
        for ms in [2u64, 8] {
            let period = Duration::from_millis(ms);
            let time = |sleep: &dyn Fn(Duration)| {
                let started = std::time::Instant::now();
                for _ in 0..50 {
                    let one = std::time::Instant::now();
                    sleep(period);
                    assert!(one.elapsed() >= period, "{ms} ms: a sleep of {:?}", one.elapsed());
                }
                started.elapsed()
            };
            let (std_took, plain_took) = (time(&|d| std::thread::sleep(d)), time(&sleep_plain));
            println!("{ms} ms x 50: std {std_took:?}, plain {plain_took:?}");
            assert!(plain_took >= period * 50, "{ms} ms: {plain_took:?}");
            assert!(plain_took <= std_took + Duration::from_millis(50), "{ms} ms: plain {plain_took:?}, std {std_took:?}");
        }
    }
}
