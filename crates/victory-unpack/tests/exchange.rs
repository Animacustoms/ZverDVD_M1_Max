//! The exchange with a helper process as it is built (`victory-unpack-host`),
//! on the Mac itself: synthetic streams, no game, no Wine.
#![cfg(target_os = "macos")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use victory_unpack::KIND_ZLIB;
use victory_unpack::batch::{Client, Job, Taken};

const HOST: &str = env!("CARGO_BIN_EXE_victory-unpack-host");

/// A name of its own in the temporary folder.
fn name(what: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    std::env::temp_dir().join(format!("victory-unpack-test-{}-{}-{what}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)))
}

/// A file of streams, each with what it unpacks to; removed at the end.
struct Data {
    path: PathBuf,
    /// Where a stream begins, how long it is, and its bytes.
    streams: Vec<(u64, usize, Vec<u8>)>,
}

impl Data {
    /// `count` streams of `size` bytes each; no two files of other `seed`s are alike anywhere.
    fn new(seed: u8, count: usize, size: usize) -> Data {
        let path = name("data");
        let mut file = std::fs::File::create(&path).unwrap();
        let (mut streams, mut at) = (Vec::new(), 0u64);
        for n in 0..count {
            let plain: Vec<u8> = (0..size).map(|i| ((i / 7) as u8 ^ (i >> 11) as u8).wrapping_mul(3).wrapping_add(seed).wrapping_add(n as u8)).collect();
            let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
            file.write_all(&packed).unwrap();
            streams.push((at, packed.len(), plain));
            at += packed.len() as u64;
        }
        Data { path, streams }
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// `program` started with `environment`, by way of a script (a client gives its helper no variables of its own).
fn helper(environment: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let script = name("host.sh");
    std::fs::write(&script, format!("#!/bin/sh\nexec env {environment} '{HOST}' \"$@\"\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn client(program: &Path, threads: usize) -> Client {
    let shared = name("shared");
    Client::start(program, threads, Duration::from_secs(10), &shared, shared.as_os_str()).unwrap()
}

fn post(client: &Client, caller: u32, file: u32, data: &Data, n: usize) -> Job {
    let (at, len, plain) = &data.streams[n];
    client.post(caller, KIND_ZLIB, 0, file, *at, *len, plain.len()).expect("room for it")
}

/// Waits for `job` to be ended; whether its bytes are `plain`.
fn right(client: &Client, job: &Job, plain: &[u8]) -> bool {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        match client.look(job) {
            Taken::Done(bytes) => return bytes == plain,
            Taken::Lost => panic!("lost"),
            Taken::Running => assert!(Instant::now() < until, "never ended"),
        }
        client.wait(Duration::from_millis(50), job, 1);
    }
}

/// One thread at the helper, 20 ms a job. A job lies in a high slot while new ones keep coming into
/// the low ones that fall free: it is taken in its turn, not after the last of them.
#[test]
fn the_oldest_job_is_taken_first() {
    let data = Data::new(1, 1, 64 << 10);
    let script = helper("VICTORY_UNPACK_STALL_MS=20");
    let client = client(&script, 1);
    let (file, caller) = (client.file(&data.path).unwrap(), client.caller().unwrap());
    let mut others: Vec<Job> = (0..4).map(|_| post(&client, caller, file, &data, 0)).collect();
    let waits = post(&client, caller, file, &data, 0);
    // (Four are before it: it is ended with the fifth. Every one ended is let go and another posted.)
    let (mut after, until) = (0, Instant::now() + Duration::from_secs(20));
    while matches!(client.look(&waits), Taken::Running) {
        assert!(Instant::now() < until);
        for job in &mut others {
            if matches!(client.look(job), Taken::Done(_)) {
                client.done(*job);
                *job = post(&client, caller, file, &data, 0);
                after += 1;
            }
        }
        assert!(after <= 8, "{after} jobs posted after it were ended before it");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(right(&client, &waits, &data.streams[0].2));
    let _ = std::fs::remove_file(script);
}
