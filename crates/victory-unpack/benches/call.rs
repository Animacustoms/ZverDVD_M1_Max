//! The test of a call (mac): what unpacking through the helper costs
//! against unpacking here, by the size of the stream. Built for
//! `x86_64-apple-darwin` (translated code, as the game's side is) with
//! `VICTORY_UNPACK_HOST` naming the helper built for the Mac's own
//! architecture.
//!
//! The streams: `VICTORY_UNPACK_SCAN` (`victory_unpack::streams::scan`), else
//! synthetic ones. `VICTORY_UNPACK_ROUNDS` (default 5): the best round
//! counts. `VICTORY_UNPACK_THREADS` (default 1): as many callers at once,
//! each with a helper of its own; `VICTORY_UNPACK_BUSY` (default 0): and so
//! many more threads only spin, as the game's threads keep the other cores.
//! Every byte a helper gives is compared with what this build unpacks.

#[cfg(target_os = "macos")]
fn main() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};
    use victory_formats::zlib::{self, Inflater, Options};
    use victory_unpack::{Helper, KIND_NOTHING, KIND_ZLIB, streams};

    let Some(host) = std::env::var_os("VICTORY_UNPACK_HOST") else {
        println!("SKIPPED: VICTORY_UNPACK_HOST names no helper");
        return;
    };
    let count = |name: &str, default: usize| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(default);
    let (rounds, threads, busy) = (count("VICTORY_UNPACK_ROUNDS", 5).max(1), count("VICTORY_UNPACK_THREADS", 1).max(1), count("VICTORY_UNPACK_BUSY", 0));
    let (all, from) = match std::env::var("VICTORY_UNPACK_SCAN") {
        Ok(spec) => (streams::scan(&spec).unwrap_or_else(|e| panic!("{spec}: {e}")), format!("zlib streams found in {spec}")),
        Err(_) => (streams::synthetic(), "synthetic streams (a smoke test, not the title's)".into()),
    };
    println!("this side {}, {from}, {rounds} rounds", std::env::consts::ARCH);
    println!("{threads} callers at once, {busy} more threads spinning");
    let wait = Duration::from_secs(5);
    let largest = all.iter().map(|s| s.unpacked).max().unwrap_or(0);
    let options = Options { inflater: Inflater::Libdeflate, check_adler: true };
    // A caller: its helper and its two buffers (here, through the helper).
    let mut callers: Vec<(Helper, Vec<u8>, Vec<u8>)> = (0..threads)
        .map(|_| (Helper::start(std::path::Path::new(&host), wait).unwrap_or_else(|e| panic!("{e}")), vec![0xa5u8; largest], vec![0xa5u8; largest]))
        .collect();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..busy {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            });
        }
        // Every caller runs `work` at once: the time by the clock.
        let together = |callers: &mut Vec<(Helper, Vec<u8>, Vec<u8>)>, work: &(dyn Fn(&mut Helper, &mut Vec<u8>, &mut Vec<u8>) + Sync)| -> Duration {
            let started = Instant::now();
            std::thread::scope(|at_once| {
                for (helper, here, there) in callers.iter_mut() {
                    at_once.spawn(move || work(helper, here, there));
                }
            });
            started.elapsed()
        };

        // The way there and back alone: nothing copied, nothing unpacked.
        let calls = 2000u32;
        let mut best = Duration::MAX;
        for _ in 0..rounds {
            best = best.min(together(&mut callers, &|helper, _, _| {
                for _ in 0..calls {
                    helper.unpack(KIND_NOTHING, 0, &[], &mut [], wait).unwrap_or_else(|e| panic!("{e}"));
                }
            }));
        }
        println!("an empty call: {:.1} us", best.as_secs_f64() * 1e6 / f64::from(calls));

        let sizes: [(&str, usize, usize); 6] = [
            ("under 16 KiB", 0, 16 << 10),
            ("16 to 64 KiB", 16 << 10, 64 << 10),
            ("64 to 256 KiB", 64 << 10, 256 << 10),
            ("256 KiB to 1 MiB", 256 << 10, 1 << 20),
            ("1 to 4 MiB", 1 << 20, 4 << 20),
            ("4 MiB and more", 4 << 20, usize::MAX),
        ];
        println!("{:<18} {:>7} {:>9} {:>11} {:>11} {:>8} {:>12} {:>9}", "streams of", "streams", "MB out", "here MB/s", "helper MB/s", "times", "us a stream", "differ");
        for (name, from, below) in sizes {
            let chosen: Vec<&streams::Stream> = all.iter().filter(|s| s.unpacked >= from && s.unpacked < below).collect();
            if chosen.is_empty() {
                continue;
            }
            // The bytes, once, by the first caller.
            let (mut differ, mut written) = (0usize, 0usize);
            {
                let (helper, here, there) = &mut callers[0];
                for stream in &chosen {
                    let a = zlib::inflate(&stream.source, &mut here[..stream.unpacked], options).ok();
                    let b = helper.unpack(KIND_ZLIB, 0, &stream.source, &mut there[..stream.unpacked], wait).ok();
                    written += a.unwrap_or(0);
                    differ += usize::from(a.is_none() || a != b || a.is_some_and(|n| here[..n] != there[..n]));
                }
            }
            let (mut local, mut remote) = (Duration::MAX, Duration::MAX);
            for _ in 0..rounds {
                local = local.min(together(&mut callers, &|_, here, _| {
                    for stream in &chosen {
                        let _ = std::hint::black_box(zlib::inflate(&stream.source, &mut here[..stream.unpacked], options));
                    }
                }));
                remote = remote.min(together(&mut callers, &|helper, _, there| {
                    for stream in &chosen {
                        let _ = std::hint::black_box(helper.unpack(KIND_ZLIB, 0, &stream.source, &mut there[..stream.unpacked], wait));
                    }
                }));
            }
            // (Every caller unpacked all of it.)
            let mb = (written * threads) as f64 / 1e6;
            println!(
                "{name:<18} {:>7} {:>9.1} {:>11.1} {:>11.1} {:>8.2} {:>12.1} {differ:>9}",
                chosen.len(),
                written as f64 / 1e6,
                mb / local.as_secs_f64(),
                mb / remote.as_secs_f64(),
                local.as_secs_f64() / remote.as_secs_f64(),
                remote.as_secs_f64() * 1e6 / chosen.len() as f64
            );
        }
        stop.store(true, Ordering::Relaxed);
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {}
