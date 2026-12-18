//! The BCPack microtest: MB of blocks a second, on one thread, of our decoder
//! and of `fast-bcpack`'s (`VICTORY_BCPACK_FAST`), and whether they give the
//! same bytes, by format.
//!
//! The streams are the title's own from the folder in `VICTORY_BCPACK_SAMPLES`
//! (`bc<n>_<unpacked size>_<what>_<...>.bcpack`, as `VICTORY_BCPACK_FAST=check`
//! writes them); they stay outside the repository. Without it they are the
//! library's encoder's of random symbols: every format's models and lengths,
//! not a texture's, and no measure of the title's. Run as the `inflate`
//! benchmark is (its notes), under Wine, where the title runs.
//!
//! `VICTORY_BCPACK_ROUNDS` (default 9) rounds, the two in turns; the best
//! round of each counts, and its spread is said: the second worst over the
//! best.

use std::hint::black_box;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use fast_bcpack::{encode, format::Mode};
use victory_formats::bcpack::{self, fast};

struct Stream {
    bc: u8,
    packed: Vec<u8>,
    size: usize,
}

/// The title's streams in `folder`, those of the name above.
fn samples(folder: &str) -> Vec<Stream> {
    let folder = PathBuf::from(if cfg!(windows) && folder.starts_with('/') { format!("Z:{folder}") } else { folder.to_owned() });
    let mut streams: Vec<(String, Stream)> = std::fs::read_dir(&folder)
        .expect("the folder")
        .filter_map(|e| {
            let path = e.ok()?.path();
            let name = path.file_name()?.to_str()?.to_owned();
            let mut parts = name.strip_suffix(".bcpack")?.split('_');
            let bc = parts.next()?.strip_prefix("bc")?.parse().ok()?;
            let size = parts.next()?.parse().ok()?;
            Some((name, Stream { bc, packed: std::fs::read(&path).ok()?, size }))
        })
        .collect();
    streams.sort_by(|a, b| a.0.cmp(&b.0));
    streams.into_iter().map(|s| s.1).collect()
}

/// Textures of 64 KiB, 1 MiB and 4 MiB of each format, of the encoder.
fn made() -> Vec<Stream> {
    let tables = fast_bcpack::Tables::parse(include_bytes!("../src/bcpack-tables.bin")).expect("the tables");
    let mut streams = Vec::new();
    for mode in [Mode::Bc1, Mode::Bc3, Mode::Bc4, Mode::Bc5, Mode::Bc6h, Mode::Bc7] {
        for (seed, size) in [(1, 64 << 10), (2, 1 << 20), (3, 4 << 20)] {
            let blocks = size / mode.block_bytes();
            let (mut packed, _) = encode::synthetic(mode, seed, blocks, 4096, &tables);
            packed.extend([0; 256]);
            streams.push(Stream { bc: mode.codec() / 4, packed, size });
        }
    }
    streams
}

fn main() {
    let rounds = std::env::var("VICTORY_BCPACK_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(9usize).max(3);
    let folder = std::env::var("VICTORY_BCPACK_SAMPLES").ok().filter(|v| !v.is_empty());
    let streams = folder.as_deref().map_or_else(made, samples);
    let (ours, library) = (bcpack::Tables::builtin().expect("our tables"), fast::Tables::builtin().expect("the library's tables"));
    #[cfg(target_arch = "x86_64")]
    println!("AVX2: {}", std::arch::is_x86_feature_detected!("avx2"));
    println!("{} streams, {}; {rounds} rounds", streams.len(), if folder.is_some() { "the title's" } else { "synthetic" });
    for bc in 1..8u8 {
        let of: Vec<&Stream> = streams.iter().filter(|s| s.bc == bc).collect();
        if of.is_empty() {
            continue;
        }
        let (mut differ, mut refused) = (0, [0; 2]);
        for s in &of {
            let (mut a, mut b) = (vec![0; s.size], vec![0; s.size]);
            let done = [bcpack::decode(bc, &s.packed, &mut a, &ours).is_ok(), fast::decode(bc, &s.packed, &mut b, &library).is_ok()];
            refused = [refused[0] + u32::from(!done[0]), refused[1] + u32::from(!done[1])];
            differ += u32::from(done == [true; 2] && a != b);
        }
        let mut out = vec![0u8; of.iter().map(|s| s.size).max().unwrap_or(0)];
        let mut took = [Vec::new(), Vec::new()];
        for round in 0..rounds {
            for k in 0..2 {
                let which = (round + k) % 2;
                let started = Instant::now();
                for s in &of {
                    let out = &mut out[..s.size];
                    let _ = if which == 0 { bcpack::decode(bc, &s.packed, out, &ours) } else { fast::decode(bc, &s.packed, out, &library) };
                    black_box(out);
                }
                took[which].push(started.elapsed());
            }
        }
        let bytes: usize = of.iter().map(|s| s.size).sum();
        let [(a, sa), (b, sb)] = took.map(|mut t: Vec<Duration>| {
            t.sort();
            (bytes as f64 / 1e6 / t[0].as_secs_f64(), (t[t.len() - 2].as_secs_f64() / t[0].as_secs_f64() - 1.0) * 100.0)
        });
        println!(
            "BC{bc}: {} streams, {:.1} MB; ours {a:.1} MB/s (spread {sa:.0} %), the library {b:.1} MB/s (spread {sb:.0} %), x{:.2}; differ {differ}, refused by ours {}, by the library {}",
            of.len(),
            bytes as f64 / 1e6,
            b / a,
            refused[0],
            refused[1],
        );
    }
}
