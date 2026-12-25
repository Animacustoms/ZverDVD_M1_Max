//! The test of the exchange by batches (mac): callers post their streams to
//! one helper and take what is done, against unpacking here. Built for
//! `x86_64-apple-darwin` with `VICTORY_UNPACK_HOST` naming the helper built
//! for the Mac's own architecture; `VICTORY_UNPACK_SCAN` names the file the
//! streams are found in (the helper reads them from it by itself).
//!
//! `VICTORY_UNPACK_THREADS` (default 1) callers at once,
//! `VICTORY_UNPACK_BUSY` (default 0) more threads only spinning,
//! `VICTORY_UNPACK_HELPER_THREADS` (default 4) threads of the helper's,
//! `VICTORY_UNPACK_AHEAD` (default 8) jobs a caller has out at most,
//! `VICTORY_UNPACK_FROM` (default 0) bytes a stream unpacks to from which it
//! goes to the helper (a smaller one is unpacked here, as in the game it
//! would be), `VICTORY_UNPACK_ROUNDS` (default 5). A caller copies every
//! job's bytes out of the shared memory, as the game's side would into its
//! memory. Every byte is compared once with what this build unpacks.
//!
//! The last line of the table is every stream, in the order found. The
//! delay of a stream is from when its caller comes to it (having fewer than
//! `AHEAD` out) to its bytes being in the caller's buffer; unpacking here,
//! from the end of the stream `AHEAD` before it to its own end.
//!
//! `VICTORY_UNPACK_KILL=<n>`: the helper is killed once n jobs are posted
//! (its death in the middle of a batch): the callers then unpack what is
//! left by themselves, and the bytes must still be right.
//! `VICTORY_UNPACK_FRESH=<n>` (150 at most): the first n jobs each name the
//! file to the helper anew just before they are posted; none may be lost.
//! `VICTORY_UNPACK_LEAVE=1`: this process exits without ending the helper,
//! which must end by itself.
//! `VICTORY_UNPACK_WAKE=each`: a caller with nothing else to do is woken for
//! every job ended, as with `VICTORY_DSTORAGE_UNPACK_WAKE=each` in the game;
//! without it, for its oldest or half of those it has out. The last line of
//! the table's says how long a job waited for the helper, was with it, and
//! lay ended until its caller saw it.

#[cfg(target_os = "macos")]
fn main() {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};
    use victory_formats::zlib::{self, Inflater, Options};
    use victory_unpack::batch::{Client, Clocks, Job, Moments, Taken};
    use victory_unpack::{KIND_ZLIB, streams};

    /// A stream's size and its delay, ms.
    type Delays = Vec<(usize, f32)>;

    let (Some(host), Ok(spec)) = (std::env::var_os("VICTORY_UNPACK_HOST"), std::env::var("VICTORY_UNPACK_SCAN")) else {
        println!("SKIPPED: VICTORY_UNPACK_HOST names no helper, or VICTORY_UNPACK_SCAN no file");
        return;
    };
    let count = |name: &str, default: usize| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(default);
    let (rounds, threads, busy) = (count("VICTORY_UNPACK_ROUNDS", 5).max(1), count("VICTORY_UNPACK_THREADS", 1).max(1), count("VICTORY_UNPACK_BUSY", 0));
    let (helpers, ahead, kill_at) = (count("VICTORY_UNPACK_HELPER_THREADS", 4).max(1), count("VICTORY_UNPACK_AHEAD", 8).max(1), count("VICTORY_UNPACK_KILL", 0));
    let (from, leave) = (count("VICTORY_UNPACK_FROM", 0), count("VICTORY_UNPACK_LEAVE", 0) != 0);
    let all = streams::scan(&spec).unwrap_or_else(|e| panic!("{spec}: {e}"));
    println!("this side {}, zlib streams found in {spec}, {rounds} rounds", std::env::consts::ARCH);
    println!("{threads} callers at once, {busy} more threads spinning, the helper's threads {helpers}, {ahead} jobs out a caller, to the helper from {from} bytes");
    let wait = Duration::from_secs(5);
    let shared = std::env::temp_dir().join(format!("victory-unpack-{}.shared", std::process::id()));
    let client = Client::start(std::path::Path::new(&host), helpers, wait, &shared, shared.as_os_str()).unwrap_or_else(|e| panic!("the helper: {e}"));
    let file = client.file(&streams::file_of(&spec)).unwrap_or_else(|e| panic!("naming the file: {e}"));
    let callers: Vec<u32> = (0..threads).map(|_| client.caller().expect("more callers than the exchange has")).collect();
    let largest = all.iter().map(|s| s.unpacked).max().unwrap_or(0);
    let options = Options { inflater: Inflater::Libdeflate, check_adler: true };
    let (stop, posted, by_ourselves, wrong) = (AtomicBool::new(false), AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    // `VICTORY_UNPACK_FRESH=<n>` (a test of a file's first job): the first n
    // jobs of the run each name the file to the helper anew.
    let fresh = AtomicUsize::new(count("VICTORY_UNPACK_FRESH", 0).min(150));
    // What the spinning threads got done (turns of their loop, all of them together).
    let spun = AtomicUsize::new(0);
    let each = std::env::var("VICTORY_UNPACK_WAKE").is_ok_and(|v| v.trim() == "each");
    println!("a caller is woken for {}", if each { "every job ended" } else { "its oldest job or half of them" });
    // The jobs' moments, ours counted from here.
    let began = Instant::now();
    let nanos = |at: Instant| at.saturating_duration_since(began).as_nanos() as u64;
    let times: std::sync::Mutex<(Clocks, Vec<Moments>)> = std::sync::Mutex::default();

    // What a stream came to (`got` bytes in `out`) against unpacking it here.
    let check = |stream: &streams::Stream, got: Option<usize>, out: &[u8], expect: &mut Option<&mut [u8]>| {
        if let Some(expect) = expect.as_deref_mut() {
            let here = zlib::inflate(&stream.source, &mut expect[..stream.unpacked], options).ok();
            if here.is_none() || here != got || here.is_some_and(|len| expect[..len] != out[..len]) {
                wrong.fetch_add(1, Ordering::Relaxed);
            }
        }
    };

    // One caller's pass over `chosen` through the helper: has up to `ahead`
    // jobs out, takes what is ended into `out` (compared with `expect` when
    // given), unpacks by itself the small ones and what the helper lost.
    let pass = |caller: u32, chosen: &[&streams::Stream], out: &mut [u8], mut expect: Option<&mut [u8]>| -> Delays {
        let mut delays = Delays::with_capacity(chosen.len());
        let mut flying: VecDeque<(Job, usize, Instant)> = VecDeque::new();
        let mut next = 0;
        while next < chosen.len() || !flying.is_empty() {
            let mut full = false;
            while next < chosen.len() && flying.len() < ahead {
                let stream = chosen[next];
                let came = Instant::now();
                let ours = stream.unpacked >= from;
                // `VICTORY_UNPACK_FRESH`: the file named anew just before the
                // job, as a file's first read in the game is.
                let file = if ours && fresh.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_ok() { client.file(&streams::file_of(&spec)).unwrap_or(file) } else { file };
                let job = if ours { client.post(caller, KIND_ZLIB, 0, file, stream.offset, stream.source.len(), stream.unpacked) } else { None };
                match job {
                    Some(job) => {
                        flying.push_back((job, next, came));
                        if kill_at != 0 && posted.fetch_add(1, Ordering::Relaxed) + 1 == kill_at {
                            // SAFETY: a signal to a process of ours.
                            unsafe { kill(client.helper() as i32, 9) };
                        }
                    }
                    // No slot or no room now: once something of ours is taken.
                    None if ours && !client.gone() && !flying.is_empty() => {
                        full = true;
                        break;
                    }
                    None => {
                        if ours {
                            // (Not posted: no slot or no room with nothing of this caller's out, or the helper gone.)
                            if !client.gone() {
                                eprintln!("not posted, {} bytes: no slot or no room", stream.unpacked);
                            }
                            by_ourselves.fetch_add(1, Ordering::Relaxed);
                        }
                        let got = zlib::inflate(&stream.source, &mut out[..stream.unpacked], options).ok();
                        delays.push((stream.unpacked, came.elapsed().as_secs_f32() * 1e3));
                        check(stream, got, out, &mut expect);
                    }
                }
                next += 1;
            }
            // Take what is ended, the oldest first; wait only with nothing else to do.
            let mut taken = false;
            for _ in 0..flying.len() {
                let (job, n, came) = flying.pop_front().expect("counted");
                let stream = chosen[n];
                let got = match client.look(&job) {
                    Taken::Running => {
                        flying.push_back((job, n, came));
                        continue;
                    }
                    Taken::Done(bytes) => {
                        let seen = Instant::now();
                        if let Some([taken, ended]) = client.times(&job) {
                            let moments = Moments { posted: nanos(came), taken, ended, seen: nanos(seen) };
                            let mut times = times.lock().expect("the times");
                            times.0.add(&moments);
                            times.1.push(moments);
                        }
                        out[..bytes.len()].copy_from_slice(bytes);
                        Some(bytes.len())
                    }
                    Taken::Lost => {
                        if !client.gone() {
                            eprintln!("lost by the helper, {} bytes", stream.unpacked);
                        }
                        by_ourselves.fetch_add(1, Ordering::Relaxed);
                        zlib::inflate(&stream.source, &mut out[..stream.unpacked], options).ok()
                    }
                };
                client.done(job);
                delays.push((stream.unpacked, came.elapsed().as_secs_f32() * 1e3));
                check(stream, got, out, &mut expect);
                taken = true;
            }
            if !taken
                && (full || next >= chosen.len() || flying.len() >= ahead)
                && let Some((oldest, _, _)) = flying.front()
            {
                // (Here a helper that keeps a stream that long is taken for dead.)
                if !client.wait(wait, oldest, if each { 1 } else { flying.len() }) {
                    client.kill();
                }
            }
        }
        delays
    };

    // The same pass, all of it here.
    let here = |chosen: &[&streams::Stream], out: &mut [u8]| -> Delays {
        let mut delays = Delays::with_capacity(chosen.len());
        let mut ends: Vec<Instant> = Vec::with_capacity(chosen.len());
        let started = Instant::now();
        for (n, stream) in chosen.iter().enumerate() {
            let _ = std::hint::black_box(zlib::inflate(&stream.source, &mut out[..stream.unpacked], options));
            let end = Instant::now();
            let came = if n >= ahead { ends[n - ahead] } else { started };
            delays.push((stream.unpacked, (end - came).as_secs_f32() * 1e3));
            ends.push(end);
        }
        delays
    };

    // The median and the 95th of a hundred of the delays of streams of `least` bytes and more.
    let of = |delays: &Delays, least: usize| -> (f32, f32) {
        let mut chosen: Vec<f32> = delays.iter().filter(|d| d.0 >= least).map(|d| d.1).collect();
        if chosen.is_empty() {
            return (0.0, 0.0);
        }
        chosen.sort_by(f32::total_cmp);
        (chosen[chosen.len() / 2], chosen[(chosen.len() * 95 / 100).min(chosen.len() - 1)])
    };

    std::thread::scope(|scope| {
        for _ in 0..busy {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    for _ in 0..4096 {
                        std::hint::spin_loop();
                    }
                    spun.fetch_add(4096, Ordering::Relaxed);
                }
            });
        }
        // The spinning threads by themselves: their turns a second.
        let alone = {
            let (before, started) = (spun.load(Ordering::Relaxed), Instant::now());
            std::thread::sleep(Duration::from_millis(if busy == 0 { 0 } else { 1000 }));
            (spun.load(Ordering::Relaxed) - before) as f64 / started.elapsed().as_secs_f64().max(1e-9)
        };
        let sizes: [(&str, usize, usize); 7] = [
            ("under 16 KiB", 0, 16 << 10),
            ("16 to 64 KiB", 16 << 10, 64 << 10),
            ("64 to 256 KiB", 64 << 10, 256 << 10),
            ("256 KiB to 1 MiB", 256 << 10, 1 << 20),
            ("1 to 4 MiB", 1 << 20, 4 << 20),
            ("4 MiB and more", 4 << 20, usize::MAX),
            ("all, as found", 0, usize::MAX),
        ];
        println!(
            "{:<17} {:>7} {:>8} {:>9} {:>9} {:>6} {:>6} {:>6} {:>6} {:>6} {:>15} {:>15} {:>6}",
            "streams of", "streams", "MB out", "here MB/s", "help MB/s", "best x", "med x", "wk to", "wk bk", "ours", "here ms 50/95", "help ms 50/95", "differ"
        );
        let mut buffers: Vec<(Vec<u8>, Vec<u8>)> = (0..threads).map(|_| (vec![0xa5u8; largest], vec![0xa5u8; largest])).collect();
        for (name, least, below) in sizes {
            let chosen: Vec<&streams::Stream> = all.iter().filter(|s| s.unpacked >= least && s.unpacked < below).collect();
            if chosen.is_empty() {
                continue;
            }
            let written: usize = chosen.iter().map(|s| s.unpacked).sum();
            // The bytes, once, by the first caller.
            {
                let (out, expect) = &mut buffers[0];
                pass(callers[0], &chosen, out, Some(expect));
            }
            let (mut local, mut remote): (Vec<f64>, Vec<f64>) = (Vec::new(), Vec::new());
            // The spinning threads' turns and the seconds they had: while unpacking here, and through the helper.
            let mut neighbours = [(0usize, 0f64); 2];
            let (mut delays_here, mut delays_there) = (Delays::new(), Delays::new());
            let (wakes, ourselves) = (client.wakes(), by_ourselves.load(Ordering::Relaxed));
            // (Of the rounds alone: the pass that compares the bytes is behind.)
            times.lock().expect("the times").1.clear();
            for _ in 0..rounds {
                let before = spun.load(Ordering::Relaxed);
                let started = Instant::now();
                delays_here = std::thread::scope(|at_once| {
                    let running: Vec<_> = buffers.iter_mut().map(|(out, _)| at_once.spawn(|| here(&chosen, out))).collect();
                    running.into_iter().flat_map(|r| r.join().expect("a caller")).collect()
                });
                local.push(started.elapsed().as_secs_f64());
                let turns = spun.load(Ordering::Relaxed);
                neighbours[0] = (neighbours[0].0 + turns - before, neighbours[0].1 + local[local.len() - 1]);
                let started = Instant::now();
                delays_there = std::thread::scope(|at_once| {
                    let (pass, chosen) = (&pass, &chosen);
                    let running: Vec<_> = buffers.iter_mut().zip(&callers).map(|((out, _), &caller)| at_once.spawn(move || pass(caller, chosen, out, None))).collect();
                    running.into_iter().flat_map(|r| r.join().expect("a caller")).collect()
                });
                remote.push(started.elapsed().as_secs_f64());
                neighbours[1] = (neighbours[1].0 + spun.load(Ordering::Relaxed) - turns, neighbours[1].1 + remote[remote.len() - 1]);
            }
            let after = client.wakes();
            local.sort_by(f64::total_cmp);
            remote.sort_by(f64::total_cmp);
            // (Every caller unpacked all of it; the wakes are a thousand streams' share.)
            let mb = (written * threads) as f64 / 1e6;
            let per = 1000.0 / (chosen.len() * threads * rounds) as f64;
            let (h, t) = (of(&delays_here, 0), of(&delays_there, 0));
            println!(
                "{name:<17} {:>7} {:>8.1} {:>9.1} {:>9.1} {:>6.2} {:>6.2} {:>6.0} {:>6.0} {:>6} {:>15} {:>15} {:>6}",
                chosen.len(),
                written as f64 / 1e6,
                mb / local[0],
                mb / remote[0],
                local[0] / remote[0],
                local[rounds / 2] / remote[rounds / 2],
                (after[0] - wakes[0]) as f64 * per,
                (after[1] - wakes[1]) as f64 * per,
                by_ourselves.load(Ordering::Relaxed) - ourselves,
                format!("{:.2}/{:.2}", h.0, h.1),
                format!("{:.2}/{:.2}", t.0, t.1),
                wrong.load(Ordering::Relaxed)
            );
            if below == usize::MAX && least == 0 {
                let ratios: Vec<String> = local.iter().zip(&remote).map(|(l, r)| format!("{:.2}", l / r)).collect();
                println!("  rounds, the fastest of each side first: {}", ratios.join(" "));
                if neighbours[0].0 != 0 {
                    let rate = |n: (usize, f64)| n.0 as f64 / n.1;
                    // (For the same streams: a shorter pass leaves the neighbours the cores sooner.)
                    println!(
                        "  the spinning threads' turns a second against theirs alone: here {:.2}, through the helper {:.2}; their turns lost to a pass, M: here {:.0}, through the helper {:.0}",
                        rate(neighbours[0]) / alone,
                        rate(neighbours[1]) / alone,
                        (neighbours[0].1 * alone - neighbours[0].0 as f64) / 1e6 / rounds as f64,
                        (neighbours[1].1 * alone - neighbours[1].0 as f64) / 1e6 / rounds as f64
                    );
                }
                for (what, least) in [("256 KiB and more", 256 << 10), ("1 MiB and more", 1 << 20)] {
                    let (h, t) = (of(&delays_here, least), of(&delays_there, least));
                    println!("  delay of streams of {what}, ms, 50/95: here {:.2}/{:.2}, the helper {:.2}/{:.2}", h.0, h.1, t.0, t.1);
                }
                let times = times.lock().expect("the times");
                if let Some((apart, off)) = times.0.apart() {
                    let parts: [String; 3] = std::array::from_fn(|k| {
                        let mut part: Vec<u64> = times.1.iter().map(|m| m.parts(apart)[k]).collect();
                        part.sort_unstable();
                        let at = |hundredth: usize| part.get(part.len() * hundredth / 100).map_or(0.0, |&ns| ns as f64 / 1e6);
                        format!("{:.2}/{:.2}", at(50), at(95))
                    });
                    println!(
                        "  a job's parts, ms, 50/95, of {} jobs: posted to taken {}, with the helper {}, ended to seen {}; the two clocks matched to {:.3} ms",
                        times.1.len(),
                        parts[0],
                        parts[1],
                        parts[2],
                        off as f64 / 1e6
                    );
                }
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    println!("unpacked by ourselves in all: {}; wrong bytes: {}; the helper gone: {}", by_ourselves.load(Ordering::Relaxed), wrong.load(Ordering::Relaxed), client.gone());
    if leave {
        println!("leaving the helper {} to end by itself", client.helper());
        std::process::exit(0);
    }

    unsafe extern "C" {
        fn kill(process: i32, signal: i32) -> i32;
    }
}

#[cfg(not(target_os = "macos"))]
fn main() {}
