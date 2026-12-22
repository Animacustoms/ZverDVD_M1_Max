//! The unpack microtest (mac): how fast this build turns the title's
//! DirectStorage streams into bytes on one core, in MB of output a second,
//! and a hash of every byte it wrote. Built for two targets on one Mac
//! (`aarch64-apple-darwin`, and `x86_64-apple-darwin`, which Rosetta runs),
//! the two speeds are what native code would gain over the translated code,
//! and the two hashes must be the same.
//!
//! From the inflate microtest of `fd25e97c` (taken out in `4de0a6a5`), with
//! BCPack beside zlib and a hash that does not depend on the target.
//!
//! The streams are the title's own and stay outside the repository:
//! `VICTORY_UNPACK_STREAMS=<folder>` with files
//! `<number>_<unpacked size>_<z|zb>.zlib` (a zlib stream; `zb`: BCPack
//! follows) and `<number>_<unpacked size>_bc<1..7>.bcpack` (a BCPack stream
//! of that block format). Without the folder: synthetic zlib streams, a
//! smoke test only.
//!
//! Or `VICTORY_UNPACK_SCAN=<file>[:<from MiB>[:<MiB to look through>]]`
//! (default: from 0, 512 MiB): zlib streams found in a file of the title's,
//! read only, kept in memory: where two header bytes say zlib, miniz is
//! tried on what follows, and a stream that ends with its checksum right
//! and gives 4 KiB to 16 MiB is one. At most 256 MiB of output are taken.
//! No BCPack this way: its streams have no header to find.
//!
//! `VICTORY_UNPACK_ROUNDS` (default 7): the best round counts. The output
//! buffer is reused, as a worker writes into memory the title has touched.

use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use victory_formats::bcpack::{self, Tables};
use victory_formats::zlib::{self, Inflater, Options};

/// What a stream is unpacked with.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Zlib,
    /// The block format (`bc` of `bcpack::decode`).
    Bcpack(u8),
}

struct Stream {
    kind: Kind,
    source: Vec<u8>,
    /// The size its name gives: the output buffer's.
    unpacked: usize,
}

/// FNV-1a, 64 bits: the same on every target.
fn fnv(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
}

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;

/// What a zlib stream is inflated with.
#[derive(Clone, Copy, PartialEq)]
enum Method {
    /// `victory_formats::zlib`'s inflater, with the stream's Adler-32
    /// checked or not.
    Ours(Inflater, bool),
    /// macOS's own (libcompression, `COMPRESSION_ZLIB`), which takes the
    /// deflate data alone: the stream without its 2 bytes of header and 4 of
    /// checksum. It checks nothing.
    #[cfg(target_os = "macos")]
    Apple,
    /// zlib-rs (the Rust port of zlib-ng), which checks the Adler-32.
    ZlibRs,
}

#[cfg(target_os = "macos")]
#[link(name = "compression")]
unsafe extern "C" {
    fn compression_decode_buffer(
        dst: *mut u8,
        dst_size: usize,
        src: *const u8,
        src_size: usize,
        scratch: *mut std::ffi::c_void,
        algorithm: u32,
    ) -> usize;
}

/// `COMPRESSION_ZLIB` of `<compression.h>`.
#[cfg(target_os = "macos")]
const COMPRESSION_ZLIB: u32 = 0x205;

/// Unpacks `stream` into `out` (its `unpacked` bytes): the bytes written.
fn unpack(stream: &Stream, out: &mut [u8], method: Method, tables: Option<&Tables>) -> Result<usize, String> {
    match stream.kind {
        Kind::Zlib => match method {
            Method::Ours(inflater, check_adler) => zlib::inflate(&stream.source, out, Options { inflater, check_adler }).map_err(|e| e.to_string()),
            #[cfg(target_os = "macos")]
            Method::Apple => {
                let deflate = stream.source.get(2..stream.source.len().saturating_sub(4)).filter(|d| !d.is_empty()).ok_or("too short for a zlib stream")?;
                // SAFETY: both buffers are ours and of the lengths given; no scratch buffer is asked for.
                let n = unsafe { compression_decode_buffer(out.as_mut_ptr(), out.len(), deflate.as_ptr(), deflate.len(), std::ptr::null_mut(), COMPRESSION_ZLIB) };
                if n == 0 { Err("libcompression gave nothing".into()) } else { Ok(n) }
            }
            Method::ZlibRs => {
                let (done, code) = zlib_rs::decompress_slice(out, &stream.source, zlib_rs::InflateConfig::default());
                match code {
                    zlib_rs::ReturnCode::Ok => Ok(done.len()),
                    code => Err(format!("zlib-rs: {code:?}")),
                }
            }
        },
        Kind::Bcpack(bc) => {
            let tables = tables.ok_or("no BCPack tables")?;
            bcpack::decode(bc, &stream.source, out, tables).map(|()| out.len()).map_err(|e| e.0.to_string())
        }
    }
}

fn main() {
    let rounds = std::env::var("VICTORY_UNPACK_ROUNDS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
        .unwrap_or(7);
    let (streams, from) = match std::env::var_os("VICTORY_UNPACK_STREAMS") {
        Some(folder) => {
            let folder = PathBuf::from(folder);
            (read_streams(&folder), folder.display().to_string())
        }
        None => match std::env::var("VICTORY_UNPACK_SCAN") {
            Ok(spec) => (scan(&spec), format!("zlib streams found in {spec}")),
            Err(_) => (synthetic(), "synthetic streams (a smoke test, not the title's)".into()),
        },
    };
    println!("target {}-{}, {from}, {rounds} rounds", std::env::consts::ARCH, std::env::consts::OS);
    let largest = streams.iter().map(|s| s.unpacked).max().unwrap_or(0);
    let mut out = vec![0u8; largest];
    let tables = streams.iter().any(|s| matches!(s.kind, Kind::Bcpack(_))).then(|| Tables::builtin().map_err(|e| e.0));
    let tables = match tables {
        Some(Ok(tables)) => Some(tables),
        Some(Err(why)) => {
            println!("  the BCPack tables: {why}: BCPack streams fail");
            None
        }
        None => None,
    };
    let zlib = |s: &Stream| s.kind == Kind::Zlib;
    let packed = |s: &Stream| matches!(s.kind, Kind::Bcpack(_));
    let mut groups: Vec<(&str, &dyn Fn(&Stream) -> bool, Method)> = vec![
        ("libdeflate", &zlib, Method::Ours(Inflater::Libdeflate, true)),
        ("libdeflate, no Adler", &zlib, Method::Ours(Inflater::Libdeflate, false)),
        ("miniz", &zlib, Method::Ours(Inflater::Miniz, true)),
    ];
    #[cfg(target_os = "macos")]
    groups.push(("Apple libcompression", &zlib, Method::Apple));
    groups.push(("zlib-rs", &zlib, Method::ZlibRs));
    groups.push(("BCPack", &packed, Method::Ours(Inflater::Libdeflate, true)));
    // `VICTORY_UNPACK_THREADS` (default 1): as many threads unpack at once,
    // each every stream into a buffer of its own; `VICTORY_UNPACK_BUSY`
    // (default 0): and so many more threads only spin, as the game's own
    // threads keep the other cores.
    let count = |name: &str, default: usize| std::env::var(name).ok().and_then(|v| v.trim().parse::<usize>().ok()).unwrap_or(default);
    let (threads, busy) = (count("VICTORY_UNPACK_THREADS", 1).max(1), count("VICTORY_UNPACK_BUSY", 0));
    println!("{threads} threads unpacking, {busy} more spinning");
    let stop = std::sync::atomic::AtomicBool::new(false);
    // By the size a stream unpacks to: the leader may differ.
    let sizes: [(&str, usize, usize); 4] = [("all", 0, usize::MAX), ("under 64 KiB", 0, 64 << 10), ("64 KiB to 1 MiB", 64 << 10, 1 << 20), ("1 MiB and more", 1 << 20, usize::MAX)];
    println!(
        "{:<22} {:<16} {:>7} {:>9} {:>9} {:>10} {:>10} {:>10} {:>7} {:>6}  {}",
        "what", "streams of", "streams", "MB in", "MB out", "MB/s best", "MB/s worst", "MB/cpu s", "failed", "short", "hash of the bytes"
    );
    // (MB/s: of all the threads together, by the clock. MB/cpu s: by the
    // threads' own processor time, what one thread does while it has a core.)
    std::thread::scope(|scope| {
        for _ in 0..busy {
            scope.spawn(|| {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    std::hint::spin_loop();
                }
            });
        }
        for (name, of, method) in &groups {
            for (size, from, below) in sizes {
                let chosen: Vec<&Stream> = streams.iter().filter(|s| of(s) && s.unpacked >= from && s.unpacked < below).collect();
                if chosen.is_empty() {
                    continue;
                }
                // A first pass: the bytes' hash, and the streams that fail or end short.
                let (mut hash, mut failed, mut short, mut written) = (FNV_START, 0usize, 0usize, 0usize);
                for stream in &chosen {
                    let out = &mut out[..stream.unpacked];
                    out.fill(0xa5);
                    match unpack(stream, out, *method, tables.as_ref()) {
                        Ok(len) if len <= out.len() => {
                            short += usize::from(len < out.len());
                            written += len;
                            hash = fnv(hash, &out[..len]);
                        }
                        _ => failed += 1,
                    }
                }
                let (mut best, mut worst) = (Duration::MAX, Duration::ZERO);
                // The threads' processor time in the round that was best by the clock.
                let mut processor = 0.0;
                // (The threads' buffers are made, and touched, before the clock runs.)
                let mut buffers: Vec<Vec<u8>> = (0..threads).map(|_| vec![0xa5u8; largest]).collect();
                for _ in 0..rounds {
                    let started = Instant::now();
                    let spent: f64 = std::thread::scope(|workers| {
                        let running: Vec<_> = buffers
                            .iter_mut()
                            .map(|out| {
                                let (chosen, method, tables) = (&chosen, *method, tables.as_ref());
                                workers.spawn(move || {
                                    let began = thread_seconds();
                                    for stream in chosen {
                                        let _ = black_box(unpack(stream, &mut out[..stream.unpacked], method, tables));
                                    }
                                    thread_seconds() - began
                                })
                            })
                            .collect();
                        running.into_iter().map(|thread| thread.join().unwrap_or(0.0)).sum()
                    });
                    let took = started.elapsed();
                    if took < best {
                        processor = spent;
                    }
                    (best, worst) = (best.min(took), worst.max(took));
                }
                let source: usize = chosen.iter().map(|s| s.source.len()).sum();
                // (Every thread wrote all of it.)
                let all = (written * threads) as f64 / 1e6;
                println!(
                    "{name:<22} {size:<16} {:>7} {:>9.1} {:>9.1} {:>10.1} {:>10.1} {:>10.1} {failed:>7} {short:>6}  {hash:016x}",
                    chosen.len(),
                    source as f64 / 1e6,
                    written as f64 / 1e6,
                    all / best.as_secs_f64(),
                    all / worst.as_secs_f64(),
                    if processor > 0.0 { all / processor } else { 0.0 }
                );
            }
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}

/// What a thread's processor time is to be multiplied by: under Rosetta the
/// thread clock gives the kernel's ticks (24 MHz on Apple silicon) as if
/// they were nanoseconds, 125/3 times too few (measured here: one thread's
/// 446.8 MB/s by the wall clock read as 18,652 by this one).
#[cfg(target_os = "macos")]
fn translated_scale() -> f64 {
    static SCALE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *SCALE.get_or_init(|| {
        unsafe extern "C" {
            fn sysctlbyname(name: *const std::ffi::c_char, old: *mut std::ffi::c_void, old_len: *mut usize, new: *mut std::ffi::c_void, new_len: usize) -> i32;
        }
        let (mut translated, mut len) = (0i32, size_of::<i32>());
        // SAFETY: a read of one integer the system keeps, into a value of ours of its size.
        let known = unsafe { sysctlbyname(c"sysctl.proc_translated".as_ptr(), (&raw mut translated).cast(), &mut len, std::ptr::null_mut(), 0) } == 0;
        if known && translated == 1 { 125.0 / 3.0 } else { 1.0 }
    })
}

/// The calling thread's processor time so far, in seconds (0 where the
/// system has no such clock).
fn thread_seconds() -> f64 {
    #[cfg(target_os = "macos")]
    {
        #[repr(C)]
        struct Timespec {
            seconds: i64,
            nanoseconds: i64,
        }
        unsafe extern "C" {
            fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
        }
        /// `CLOCK_THREAD_CPUTIME_ID` of macOS's `<time.h>`.
        const THREAD_CPUTIME: i32 = 16;
        let mut time = Timespec { seconds: 0, nanoseconds: 0 };
        // SAFETY: a clock read into a value of ours.
        if unsafe { clock_gettime(THREAD_CPUTIME, &mut time) } == 0 {
            return (time.seconds as f64 + time.nanoseconds as f64 / 1e9) * translated_scale();
        }
    }
    0.0
}

/// The largest stream and the largest output a file's name may ask for:
/// the sizes come from names, and nothing of them is trusted further.
const MOST: usize = 256 << 20;

fn read_streams(folder: &Path) -> Vec<Stream> {
    let mut names: Vec<PathBuf> = std::fs::read_dir(folder)
        .unwrap_or_else(|e| panic!("{}: {e}", folder.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    names.sort();
    names
        .iter()
        .filter_map(|path| {
            let extension = path.extension()?.to_str()?;
            let mut parts = path.file_stem()?.to_str()?.split('_');
            let _number = parts.next()?;
            let unpacked: usize = parts.next()?.parse().ok().filter(|&n| n > 0 && n <= MOST)?;
            let tag = parts.next()?;
            let kind = match (extension, tag) {
                ("zlib", "z" | "zb") => Kind::Zlib,
                ("bcpack", tag) => Kind::Bcpack(tag.strip_prefix("bc")?.parse().ok().filter(|bc| (1..=7).contains(bc))?),
                _ => return None,
            };
            let source = std::fs::read(path).ok().filter(|s| !s.is_empty() && s.len() <= MOST)?;
            Some(Stream { kind, source, unpacked })
        })
        .collect()
}

/// Synthetic zlib streams: texture-like blocks and text-like runs, 64 KiB
/// to 1 MiB, from miniz at level 6. Never the title's data.
fn synthetic() -> Vec<Stream> {
    let mut seed = 0x1234_5678_u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    (0..64)
        .map(|i| {
            let len = (64 << 10) << (i % 5);
            let palette: Vec<[u8; 16]> = (0..32).map(|_| std::array::from_fn(|_| next() as u8)).collect();
            let mut plain = Vec::with_capacity(len + 16);
            while plain.len() < len {
                if i % 2 == 0 {
                    plain.extend_from_slice(&palette[(next() % 32) as usize]);
                } else {
                    plain.extend_from_slice(&palette[(next() % 32) as usize][..(next() % 12) as usize]);
                    plain.push(b' ');
                }
            }
            plain.truncate(len);
            Stream { kind: Kind::Zlib, source: miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6), unpacked: len }
        })
        .collect()
}

/// `VICTORY_UNPACK_SCAN`: the zlib streams of a stretch of a file.
fn scan(spec: &str) -> Vec<Stream> {
    use miniz_oxide::inflate::stream::{InflateState, inflate};
    use miniz_oxide::{DataFormat, MZFlush, MZStatus};
    use std::io::{Read, Seek, SeekFrom};
    const LEAST: usize = 4 << 10;
    const LARGEST: usize = 16 << 20;
    const ENOUGH: usize = 256 << 20;
    // (A path may hold colons: the numbers are taken from the right.)
    let mut parts: Vec<&str> = spec.rsplitn(3, ':').collect();
    parts.reverse();
    let number = |text: &str| text.parse::<u64>().ok();
    let (path, from, through) = match parts.as_slice() {
        [path, from, through] if number(from).is_some() && number(through).is_some() => (path.to_string(), number(from).unwrap(), number(through).unwrap()),
        [a, b, from] if number(from).is_some() => (format!("{a}:{b}"), number(from).unwrap(), 512),
        [path, from] if number(from).is_some() => (path.to_string(), number(from).unwrap(), 512),
        _ => (spec.to_string(), 0, 512),
    };
    let mut file = std::fs::File::open(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    file.seek(SeekFrom::Start(from << 20)).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut bytes = Vec::new();
    file.take(through.min(4096) << 20).read_to_end(&mut bytes).unwrap_or_else(|e| panic!("{path}: {e}"));
    let mut out = vec![0u8; LARGEST];
    let (mut streams, mut taken, mut at) = (Vec::new(), 0usize, 0usize);
    while at + 2 < bytes.len() && taken < ENOUGH {
        // A zlib header: deflate with a 32 KiB window at most, no dictionary, and the check of the two bytes.
        let (cmf, flg) = (bytes[at], bytes[at + 1]);
        if cmf & 0x0f != 8 || cmf >> 4 > 7 || flg & 0x20 != 0 || (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0 {
            at += 1;
            continue;
        }
        let mut state = InflateState::new_boxed(DataFormat::Zlib);
        let result = inflate(&mut state, &bytes[at..], &mut out, MZFlush::Finish);
        match result.status {
            Ok(MZStatus::StreamEnd) if (LEAST..=LARGEST).contains(&result.bytes_written) => {
                streams.push(Stream { kind: Kind::Zlib, source: bytes[at..at + result.bytes_consumed].to_vec(), unpacked: result.bytes_written });
                taken += result.bytes_written;
                at += result.bytes_consumed;
            }
            _ => at += 1,
        }
    }
    streams
}
