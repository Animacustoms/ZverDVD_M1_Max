//! zlib streams for the test of a call: found in a file of the title's
//! (read only, kept in memory, never written anywhere), or synthetic.

use std::io::{Read, Seek, SeekFrom};

/// A zlib stream and the size it unpacks to.
pub struct Stream {
    pub source: Vec<u8>,
    pub unpacked: usize,
    /// Where the stream begins in the file it was found in (0 for a
    /// synthetic one).
    pub offset: u64,
}

/// The file a [`scan`] specification names.
pub fn file_of(spec: &str) -> std::path::PathBuf {
    let mut parts: Vec<&str> = spec.rsplitn(3, ':').collect();
    parts.reverse();
    let number = |text: &str| text.parse::<u64>().is_ok();
    std::path::PathBuf::from(match parts.as_slice() {
        [path, from, through] if number(from) && number(through) => path.to_string(),
        [a, b, from] if number(from) => format!("{a}:{b}"),
        [path, from] if number(from) => path.to_string(),
        _ => spec.to_string(),
    })
}

/// `<file>[:<from MiB>[:<MiB to look through>]]` (default: from 0,
/// 512 MiB): where two header bytes say zlib, miniz is tried on what
/// follows, and a stream that ends with its checksum right and gives 4 KiB
/// to 16 MiB is one. At most 256 MiB of output are taken.
pub fn scan(spec: &str) -> std::io::Result<Vec<Stream>> {
    use miniz_oxide::inflate::stream::{InflateState, inflate};
    use miniz_oxide::{DataFormat, MZFlush, MZStatus};
    const LEAST: usize = 4 << 10;
    const LARGEST: usize = 16 << 20;
    const ENOUGH: usize = 256 << 20;
    // (A path may hold colons: the numbers are taken from the right.)
    let mut parts: Vec<&str> = spec.rsplitn(3, ':').collect();
    parts.reverse();
    let number = |text: &str| text.parse::<u64>().ok();
    let (path, from, through) = match parts.as_slice() {
        [path, from, through] if number(from).is_some() && number(through).is_some() => (path.to_string(), number(from).unwrap_or(0), number(through).unwrap_or(512)),
        [a, b, from] if number(from).is_some() => (format!("{a}:{b}"), number(from).unwrap_or(0), 512),
        [path, from] if number(from).is_some() => (path.to_string(), number(from).unwrap_or(0), 512),
        _ => (spec.to_string(), 0, 512),
    };
    let mut file = std::fs::File::open(&path)?;
    file.seek(SeekFrom::Start(from << 20))?;
    let mut bytes = Vec::new();
    file.take(through.min(4096) << 20).read_to_end(&mut bytes)?;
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
                streams.push(Stream { source: bytes[at..at + result.bytes_consumed].to_vec(), unpacked: result.bytes_written, offset: (from << 20) + at as u64 });
                taken += result.bytes_written;
                at += result.bytes_consumed;
            }
            _ => at += 1,
        }
    }
    Ok(streams)
}

/// Synthetic streams, 16 KiB to 4 MiB: a smoke test, never the title's data.
pub fn synthetic() -> Vec<Stream> {
    let mut seed = 0x1234_5678_u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as u32
    };
    (0..72)
        .map(|i| {
            let len = (16 << 10) << (i % 9);
            let palette: Vec<[u8; 16]> = (0..32).map(|_| std::array::from_fn(|_| next() as u8)).collect();
            let mut plain = Vec::with_capacity(len + 16);
            while plain.len() < len {
                plain.extend_from_slice(&palette[(next() % 32) as usize][..1 + (next() % 15) as usize]);
            }
            plain.truncate(len);
            Stream { source: miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6), unpacked: len, offset: 0 }
        })
        .collect()
}
