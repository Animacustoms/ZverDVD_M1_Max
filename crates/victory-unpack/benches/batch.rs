//! The test of the exchange by batches (mac): callers post their streams to
//! one helper and take what is done, against unpacking here. Built for
//! `x86_64-apple-darwin` with `VICTORY_UNPACK_HOST` naming the helper built
//! for the Mac's own architecture; `VICTORY_UNPACK_SCAN` names the file the
//! streams are found in (the helper reads them from it by itself).
//!
//! `VICTORY_UNPACK_THREADS` (default 1) callers at once,
//! `VICTORY_UNPACK_BUSY` (default 0) more threads only spinning,
//! `VICTORY_UNPACK_HELPER_THREADS` (default 4) threads of the helper's,
//! `VICTORY_UNPACK_AHEAD` (default 8) jobs a caller has in flight at most,
//! `VICTORY_UNPACK_ROUNDS` (default 3). A caller copies every job's bytes
//! out of the shared memory, as the game's side would into its memory.
//! Every byte is compared once with what this build unpacks.
//!
//! `VICTORY_UNPACK_KILL=<n>`: the helper is killed once n jobs are posted
//! (a test of its death in the middle of a batch): the callers then unpack
//! what is left by themselves, and the bytes must still be right.

#[cfg(target_os = "macos")]
fn main() {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use victory_formats::zlib::{self, Inflater, Options};
    use victory_unpack::batch::{Client, Job, Taken};
    use victory_unpack::{KIND_ZLIB, streams};

    let (Some(host), Ok(spec)) = (std::env::var_os("VICTORY_UNPACK_HOST"), std::env::var("VICTORY_UNPACK_SCAN")) else {
        println!("SKIPPED: VICTORY_UNPACK_HOST names no helper, or VICTORY_UNPACK_SCAN no file");
        return;
    };
    let count = |name: &str, default: usize| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(default);
    let (rounds, threads, busy) = (count("VICTORY_UNPACK_ROUNDS", 3).max(1), count("VICTORY_UNPACK_THREADS", 1).max(1), count("VICTORY_UNPACK_BUSY", 0));
    let (helpers, ahead, kill_at) = (count("VICTORY_UNPACK_HELPER_THREADS", 4).max(1), count("VICTORY_UNPACK_AHEAD", 8).max(1), count("VICTORY_UNPACK_KILL", 0));
    let all = streams::scan(&spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
    println!("this side {}, zlib streams found in {spec}, {rounds} rounds", std::env::consts::ARCH);
    println!("{threads} callers at once, {busy} more threads spinning, the helper's threads {helpers}, {ahead} jobs ahead a caller");
    let wait = Duration::from_secs(5);
    let client = Client::start(std::path::Path::new(&host), helpers, wait).unwrap_or_else(|e| panic!("the helper: {e}"));
    let file = client.file(&streams::file_of(&spec)).unwrap_or_else(|e| panic!("naming the file: {e}"));
    let largest = all.iter().map(|s| s.unpacked).max().unwrap_or(0);
    let options = Options { inflater: Inflater::Libdeflate, check_adler: true };
    let (stop, posted, by_ourselves, wrong) = (AtomicBool::new(false), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));

    // One caller's pass over `chosen` through the helper: posts up to
    // `ahead` jobs, takes what is done into `out` (compared with `expect`
    // when given), unpacks by itself what the helper lost.
    let pass = |chosen: &[&streams::Stream], out: &mut [u8], expect: Option<&mut [u8]>| {
        let mut expect = expect;
        let mut flying: VecDeque<(Job, usize)> = VecDeque::new();
        let mut next = 0;
        let settle = |job: Job, n: usize, out: &mut [u8], expect: &mut Option<&mut [u8]>| {
            let stream = chosen[n];
            let got = match client.look(&job) {
                Taken::Running => return Some(job),
                Taken::Done(bytes) => {
                    out[..bytes.len()].copy_from_slice(bytes);
                    Some(bytes.len())
                }
                Taken::Lost => {
                    by_ourselves.fetch_add(1, Ordering::Relaxed);
                    zlib::inflate(&stream.source, &mut out[..stream.unpacked], options).ok()
                }
            };
            client.done(job);
            if let Some(expect) = expect.as_deref_mut() {
                let here = zlib::inflate(&stream.source, &mut expect[..stream.unpacked], options).ok();
                if here.is_none() || here != got || here.is_some_and(|len| expect[..len] != out[..len]) {
                    wrong.fetch_add(1, Ordering::Relaxed);
                }
            }
            None
        };
        while next < chosen.len() || !flying.is_empty() {
            // Post while there is room ahead.
            while next < chosen.len() && flying.len() < ahead {
                let stream = chosen[next];
                match client.post(KIND_ZLIB, 0, file, stream.offset, stream.source.len(), stream.unpacked) {
                    Some(job) => {
                        flying.push_back((job, next));
                        if kill_at != 0 && posted.fetch_add(1, Ordering::Relaxed) + 1 == kill_at {
                            // SAFETY: a signal to a process of ours.
                            unsafe { kill(client.helper() as i32, 9) };
                        }
                    }
                    // No slot or no room now, or the helper is gone.
                    None if client.gone() || flying.is_empty() => {
                        by_ourselves.fetch_add(1, Ordering::Relaxed);
                        let got = zlib::inflate(&stream.source, &mut out[..stream.unpacked], options).ok();
                        if expect.is_some() && got.is_none() {
                            wrong.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    None => break,
                }
                next += 1;
            }
            // Take what is done, the oldest first; wait only with nothing else to do.
            let mut settled = false;
            for _ in 0..flying.len() {
                let (job, n) = flying.pop_front().expect("counted");
                match settle(job, n, out, &mut expect) {
                    Some(job) => flying.push_back((job, n)),
                    None => settled = true,
                }
            }
            if !settled && !flying.is_empty() && (next >= chosen.len() || flying.len() >= ahead) {
                client.wait(wait, || flying.iter().any(|(job, _)| !matches!(client.look(job), Taken::Running)));
            }
        }
    };

    std::thread::scope(|scope| {
        for _ in 0..busy {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            });
        }
        let sizes: [(&str, usize, usize); 6] = [
            ("under 16 KiB", 0, 16 << 10),
            ("16 to 64 KiB", 16 << 10, 64 << 10),
            ("64 to 256 KiB", 64 << 10, 256 << 10),
            ("256 KiB to 1 MiB", 256 << 10, 1 << 20),
            ("1 to 4 MiB", 1 << 20, 4 << 20),
            ("4 MiB and more", 4 << 20, usize::MAX),
        ];
        println!(
            "{:<18} {:>7} {:>9} {:>11} {:>11} {:>7} {:>12} {:>12} {:>9} {:>7}",
            "streams of", "streams", "MB out", "here MB/s", "helper MB/s", "times", "wakes there", "wakes back", "ourselves", "differ"
        );
        let mut buffers: Vec<(Vec<u8>, Vec<u8>)> = (0..threads).map(|_| (vec![0xa5u8; largest], vec![0xa5u8; largest])).collect();
        for (name, from, below) in sizes {
            let chosen: Vec<&streams::Stream> = all.iter().filter(|s| s.unpacked >= from && s.unpacked < below).collect();
            if chosen.is_empty() {
                continue;
            }
            let written: usize = chosen.iter().map(|s| s.unpacked).sum();
            // The bytes, once, by the first caller.
            {
                let (out, expect) = &mut buffers[0];
                pass(&chosen, out, Some(expect));
            }
            let (mut local, mut remote) = (Duration::MAX, Duration::MAX);
            let (wakes, ourselves) = (client.wakes(), by_ourselves.load(Ordering::Relaxed));
            for _ in 0..rounds {
                let started = Instant::now();
                std::thread::scope(|at_once| {
                    for (out, _) in buffers.iter_mut() {
                        let chosen = &chosen;
                        at_once.spawn(move || {
                            for stream in chosen {
                                let _ = std::hint::black_box(zlib::inflate(&stream.source, &mut out[..stream.unpacked], options));
                            }
                        });
                    }
                });
                local = local.min(started.elapsed());
                let started = Instant::now();
                std::thread::scope(|at_once| {
                    for (out, _) in buffers.iter_mut() {
                        let (chosen, pass) = (&chosen, &pass);
                        at_once.spawn(move || pass(chosen, out, None));
                    }
                });
                remote = remote.min(started.elapsed());
            }
            let after = client.wakes();
            // (Every caller unpacked all of it; the wakes are a thousand streams' share.)
            let mb = (written * threads) as f64 / 1e6;
            let per = 1000.0 / (chosen.len() * threads * rounds) as f64;
            println!(
                "{name:<18} {:>7} {:>9.1} {:>11.1} {:>11.1} {:>7.2} {:>12.0} {:>12.0} {:>9} {:>7}",
                chosen.len(),
                written as f64 / 1e6,
                mb / local.as_secs_f64(),
                mb / remote.as_secs_f64(),
                local.as_secs_f64() / remote.as_secs_f64(),
                (after[0] - wakes[0]) as f64 * per,
                (after[1] - wakes[1]) as f64 * per,
                by_ourselves.load(Ordering::Relaxed) - ourselves,
                wrong.load(Ordering::Relaxed)
            );
        }
        stop.store(true, Ordering::Relaxed);
    });
    println!("unpacked by ourselves in all: {}; wrong bytes: {}; the helper gone: {}", by_ourselves.load(Ordering::Relaxed), wrong.load(Ordering::Relaxed), client.gone());

    unsafe extern "C" {
        fn kill(process: i32, signal: i32) -> i32;
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
