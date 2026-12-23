//! A probe of the exchange by batches as the game's side would have it: a
//! Windows program for Wine on a Mac, without the game. It says, step by
//! step, whether a file of the host can be started from here with pipes,
//! what the host's names of our files are, whether the shared file is seen
//! from both sides, and whether the helper's bytes are right.
//!
//! `victory-unpack-probe <the helper as Wine names it> [leave|hang]`
//! - nothing more: the helper is ended at the end;
//! - `leave`: this program exits without ending the helper, which must end
//!   by itself;
//! - `hang`: this program sleeps (to be killed from outside), and the
//!   helper must end when it is.

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use std::io::{Seek, SeekFrom, Write};
    use std::time::Duration;
    use victory_unpack::KIND_ZLIB;
    use victory_unpack::batch::{Client, Clocks, Moments, Taken, host_name_of};

    let arguments: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let Some(program) = arguments.first() else {
        println!("victory-unpack-probe <the helper as Wine names it> [leave|hang]");
        return std::process::ExitCode::FAILURE;
    };
    let then = arguments.get(1).and_then(|a| a.to_str()).unwrap_or("");
    let fail = |step: &str, why: String| {
        println!("FAILED at {step}: {why}");
        std::process::ExitCode::FAILURE
    };

    // A stream of our own in a file, not at its beginning.
    let plain: Vec<u8> = (0..1usize << 20).map(|i| (i / 7 % 251) as u8 ^ (i >> 11) as u8).collect();
    let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
    let folder = std::env::temp_dir();
    let (data, shared) = (folder.join(format!("victory-unpack-probe-{}.data", std::process::id())), folder.join(format!("victory-unpack-probe-{}.shared", std::process::id())));
    let written = std::fs::File::create(&data).and_then(|mut file| {
        file.seek(SeekFrom::Start(4096))?;
        file.write_all(&packed)
    });
    if let Err(e) = written {
        return fail("writing the data file", format!("{}: {e}", data.display()));
    }
    println!("1. the data file: {} ({} bytes of zlib at 4096, {} unpacked)", data.display(), packed.len(), plain.len());

    let (Some(data_named), Some(shared_named)) = (host_name_of(&data), host_name_of(&shared)) else {
        return fail("the host's names", "wine_get_unix_file_name is not there, or gives no name".into());
    };
    println!("2. the host's names: {} and {}", data_named.to_string_lossy(), shared_named.to_string_lossy());

    let client = match Client::start(std::path::Path::new(program), 2, Duration::from_secs(10), &shared, &shared_named) {
        Ok(client) => client,
        Err(e) => return fail("starting the helper", e.to_string()),
    };
    println!("3. the helper is started (process {}) and has mapped the shared file; the file is still there: {}", client.helper(), shared.exists());

    let (Ok(file), Some(caller)) = (client.file(std::path::Path::new(&data_named)), client.caller()) else {
        return fail("naming the data file to the helper", "the pipe to the helper is closed".into());
    };
    let mut right = 0;
    // The jobs' moments, ours counted from here: Wine's clock is another one than the helper's.
    let began = std::time::Instant::now();
    let nanos = || began.elapsed().as_nanos() as u64;
    let (mut clocks, mut times) = (Clocks::default(), Vec::new());
    for round in 0..if then == "stall" { 0 } else { 8 } {
        let posted = nanos();
        let Some(job) = client.post(caller, KIND_ZLIB, 0, file, 4096, packed.len(), plain.len()) else {
            return fail("posting", format!("round {round}: no slot, no room, or the helper is gone ({})", client.gone()));
        };
        let in_time = client.wait(Duration::from_secs(5), &job, 1);
        let seen = nanos();
        if let Some([taken, ended]) = client.times(&job) {
            let moments = Moments { posted, taken, ended, seen };
            clocks.add(&moments);
            times.push(moments);
        }
        match client.look(&job) {
            Taken::Done(bytes) if bytes == plain => right += 1,
            Taken::Done(bytes) => return fail("the bytes", format!("round {round}: {} bytes, not ours", bytes.len())),
            Taken::Running => return fail("waiting", format!("round {round}: not ended in 5 s (woken in time: {in_time})")),
            Taken::Lost => return fail("the helper's work", format!("round {round}: lost (the helper gone: {})", client.gone())),
        }
        client.done(job);
    }
    let wakes = client.wakes();
    println!("4. {right} streams of 8 came back right; wakes to the helper {}, back {}", wakes[0], wakes[1]);
    if let Some((apart, off)) = clocks.apart() {
        let ms = |ns: u64| ns as f64 / 1e6;
        let said: Vec<String> = times.iter().map(|m| m.parts(apart).map(|ns| format!("{:.3}", ms(ns))).join("/")).collect();
        println!("   posted to taken/with the helper/ended to seen, ms: {}; the two clocks matched to {:.3} ms", said.join(" "), ms(off));
    }
    let _ = std::fs::remove_file(&data);

    match then {
        "leave" => {
            println!("5. leaving the helper {} to end by itself: look for it on the host", client.helper());
            std::process::exit(0);
        }
        // (Run with VICTORY_UNPACK_STALL_MS=60000: the helper's threads are stuck in these jobs.)
        "stall" => {
            let jobs: Vec<_> = (0..4).filter_map(|_| client.post(caller, KIND_ZLIB, 0, file, 4096, packed.len(), plain.len())).collect();
            let in_time = jobs.first().is_some_and(|job| client.wait(Duration::from_millis(300), job, jobs.len()));
            println!("5. {} jobs posted to a stalled helper; the oldest came in 300 ms: {in_time}; given up, and the connection is closed: look for the helper on the host", jobs.len());
            for job in jobs {
                client.abandon(job);
            }
            client.kill();
            println!("6. after that: posting gives {:?}, the oldest given-up job is still kept: {}", client.post(caller, KIND_ZLIB, 0, file, 4096, packed.len(), plain.len()).is_some(), client.reap().is_some());
            std::thread::sleep(Duration::from_secs(5));
            return std::process::ExitCode::SUCCESS;
        }
        "hang" => {
            println!("5. sleeping; kill this program and look for the helper {} on the host", client.helper());
            std::thread::sleep(Duration::from_secs(600));
        }
        _ => {}
    }
    drop(client);
    println!("5. the helper is ended. ALL RIGHT");
    std::process::ExitCode::SUCCESS
}

#[cfg(not(windows))]
fn main() {}
