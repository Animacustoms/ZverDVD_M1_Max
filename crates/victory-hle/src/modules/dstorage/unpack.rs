//! mac: `VICTORY_BCPACK_FAST` (off by default; P1 of the 17 December bundle,
//! from WinMac #263, 5f2e861, GPL-3.0): how BCPack requests are unpacked.
//!
//! - `1`: by the `fast-bcpack` library (`victory_formats::bcpack::fast`). A
//!   stream it refuses is unpacked by ours, with a warning and counted, so
//!   that the switch can lose no texture.
//! - `check`: by both, each into memory of the worker's own, in turns which
//!   goes first; the title gets ours. The line says how many reads were
//!   compared and of how many places, what differed or was refused, and what
//!   each decoder made a second, by format. Reads take longer: a run with it
//!   is not one to measure.
//!
//! `VICTORY_BCPACK_SAMPLES=<folder>` with `check` writes streams there for the
//! `bcpack` benchmark of `victory-formats`: those that differ or are refused
//! by one (the first [`samples::BAD`] of a format), and of BC1, BC5 and BC7 a few that
//! are alike. They are the title's data: an absolute folder outside any
//! checkout, and nothing of it may go into git.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use victory_formats::bcpack::{self, Tables, fast};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    Ours,
    Fast,
    Check,
}

fn way_of(value: Option<&str>) -> Option<Way> {
    match value.map(str::trim) {
        None | Some("" | "0") => Some(Way::Ours),
        Some("1") => Some(Way::Fast),
        Some("check") => Some(Way::Check),
        Some(_) => None,
    }
}

/// The switch, read and said once, and the library's tables; ours where they
/// do not parse.
fn way() -> (Way, Option<&'static fast::Tables>) {
    static SET: OnceLock<(Way, Option<fast::Tables>)> = OnceLock::new();
    let (way, tables) = SET.get_or_init(|| {
        let value = std::env::var("VICTORY_BCPACK_FAST").ok();
        let way = way_of(value.as_deref()).unwrap_or_else(|| {
            tracing::warn!(value, "VICTORY_BCPACK_FAST is neither 0, 1 nor check: off");
            Way::Ours
        });
        if way == Way::Ours {
            return (way, None);
        }
        match bcpack::table_file().and_then(|file| fast::Tables::parse(&file)) {
            Ok(tables) => {
                tracing::info!(avx2 = avx2(), "VICTORY_BCPACK_FAST={}: {}", if way == Way::Fast { "1" } else { "check" }, match way {
                    Way::Fast => "BCPack textures are unpacked by fast-bcpack",
                    _ => "BCPack textures are unpacked by both decoders and compared; the title gets ours (not a run to measure)",
                });
                (way, Some(tables))
            }
            Err(why) => {
                tracing::warn!("VICTORY_BCPACK_FAST: off: its tables: {why}");
                (Way::Ours, None)
            }
        }
    });
    (*way, tables.as_ref())
}

/// Whether the title gets fast-bcpack's results (`VICTORY_BCPACK_FAST=1`
/// with its tables): what the store keys a decoder by (`super::store`).
pub(super) fn fast_way() -> bool {
    way().0 == Way::Fast
}

fn avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    false
}

/// One format's reads so far in the run.
#[derive(Clone, Debug, Default, PartialEq)]
struct Format {
    reads: u64,
    places: HashSet<u64>,
    bytes: u64,
    /// Time spent by ours and by the library.
    took: [Duration; 2],
    differ: u64,
    /// Refused by ours alone, by the library alone, by both.
    refused: [u64; 3],
}

/// By BC number.
static SEEN: Mutex<Option<([Format; 8], Instant)>> = Mutex::new(None);

/// Counts one read of `bc`, and says the line every 5 seconds.
fn count(bc: u8, add: impl FnOnce(&mut Format)) {
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let (formats, said) = seen.get_or_insert_with(|| (Default::default(), Instant::now()));
    add(&mut formats[usize::from(bc & 7)]);
    if said.elapsed() >= Duration::from_secs(5) {
        *said = Instant::now();
        tracing::info!("{}", line(way().0 == Way::Check, formats));
    }
}

fn line(check: bool, formats: &[Format; 8]) -> String {
    let rate = |bytes: u64, took: Duration| bytes as f64 / 1e6 / took.as_secs_f64().max(1e-9);
    let each: Vec<String> = (1..8)
        .filter(|&bc| formats[bc].reads > 0)
        .map(|bc| {
            let f = &formats[bc];
            let mb = f.bytes as f64 / 1e6;
            if check {
                format!(
                    "BC{bc} {} reads of {} places, {mb:.1} MB: differ {}, refused by ours alone {}, by the library alone {}, by both {}; ours {:.1} MB/s, the library {:.1}",
                    f.reads,
                    f.places.len(),
                    f.differ,
                    f.refused[0],
                    f.refused[1],
                    f.refused[2],
                    rate(f.bytes, f.took[0]),
                    rate(f.bytes, f.took[1]),
                )
            } else {
                format!("BC{bc} {} reads, {mb:.1} MB, {:.1} MB/s, refused and left to ours {}", f.reads, rate(f.bytes, f.took[1]), f.refused[1])
            }
        })
        .collect();
    format!("dstorage bcpack {} (the run so far): {}", if check { "check" } else { "fast" }, each.join(" | "))
}

thread_local! {
    /// What each decoder made of a request being checked: ours, the library's.
    static MADE: RefCell<[Vec<u8>; 2]> = const { RefCell::new([Vec::new(), Vec::new()]) };
}

/// The most of [`MADE`] a worker keeps between requests, each.
const KEEP: usize = 8 << 20;

/// Unpacks `packed`, of BC format `bc`, into `out`, as the switch says;
/// `tables` are our decoder's, `place` the read's as `Stats` counts it.
pub(super) fn unpack(bc: u8, packed: &[u8], out: &mut [u8], tables: &Tables, place: impl FnOnce() -> Option<u64>) -> Result<(), bcpack::Error> {
    match way() {
        (Way::Fast, Some(fast)) => unpack_fast(bc, packed, out, tables, fast),
        (Way::Check, Some(fast)) => unpack_both(bc, packed, out, tables, fast, place()),
        _ => bcpack::decode(bc, packed, out, tables),
    }
}

fn unpack_fast(bc: u8, packed: &[u8], out: &mut [u8], tables: &Tables, fast: &fast::Tables) -> Result<(), bcpack::Error> {
    let started = Instant::now();
    let made = fast::decode(bc, packed, out, fast);
    let took = started.elapsed();
    count(bc, |f| {
        f.reads += 1;
        f.bytes += out.len() as u64;
        f.took[1] += took;
        f.refused[1] += u64::from(made.is_err());
    });
    made.or_else(|_| {
        tracing::warn!(bc, source = packed.len(), size = out.len(), "VICTORY_BCPACK_FAST=1: the library refuses a stream; unpacked by ours");
        bcpack::decode(bc, packed, out, tables)
    })
}

fn unpack_both(bc: u8, packed: &[u8], out: &mut [u8], tables: &Tables, fast: &fast::Tables, place: Option<u64>) -> Result<(), bcpack::Error> {
    static TURN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    MADE.with_borrow_mut(|made| {
        let first = usize::from(TURN.fetch_xor(true, std::sync::atomic::Ordering::Relaxed));
        let (mut took, mut results) = ([Duration::ZERO; 2], [Ok(()), Ok(())]);
        for m in made.iter_mut() {
            m.clear();
            m.resize(out.len(), 0);
        }
        for which in [first, 1 - first] {
            let started = Instant::now();
            results[which] = if which == 0 { bcpack::decode(bc, packed, &mut made[0], tables) } else { fast::decode(bc, packed, &mut made[1], fast) };
            took[which] = started.elapsed();
        }
        let differ = results == [Ok(()), Ok(())] && made[0] != made[1];
        let refused = match results.map(|r| r.is_err()) {
            [true, false] => Some(0),
            [false, true] => Some(1),
            [true, true] => Some(2),
            _ => None,
        };
        count(bc, |f| {
            f.reads += 1;
            f.places.extend(place);
            f.bytes += out.len() as u64;
            f.took[0] += took[0];
            f.took[1] += took[1];
            f.differ += u64::from(differ);
            if let Some(how) = refused {
                f.refused[how] += 1;
            }
        });
        if differ {
            let at = made[0].iter().zip(&made[1]).position(|(a, b)| a != b).unwrap_or(0);
            tracing::warn!(bc, source = packed.len(), size = out.len(), at, "VICTORY_BCPACK_FAST=check: the decoders differ");
        }
        samples::keep(bc, packed, out.len(), match (differ, refused) {
            (true, _) => "differ",
            (_, Some(0)) => "ours-refuses",
            (_, Some(1)) => "library-refuses",
            (_, Some(_)) => "both-refuse",
            _ => "alike",
        });
        out.copy_from_slice(&made[0]);
        for m in made.iter_mut().filter(|m| m.capacity() > KEEP) {
            *m = Vec::new();
        }
        results[0]
    })
}

mod samples {
    use super::*;

    /// Streams written of a format that differ or are refused, and alike ones
    /// of BC1, BC5 and BC7 of each of the two sizes (1 and 4 MiB unpacked, or
    /// more); and the most bytes written.
    pub(super) const BAD: u32 = 4;
    const ALIKE: u32 = 3;
    const MOST: u64 = 128 << 20;

    fn folder() -> Option<&'static Path> {
        static FOLDER: OnceLock<Option<PathBuf>> = OnceLock::new();
        FOLDER
            .get_or_init(|| {
                let given = std::env::var("VICTORY_BCPACK_SAMPLES").ok().filter(|v| !v.trim().is_empty())?;
                // A macOS path, as a launcher passes it: Wine's drive Z: is `/`.
                let folder = PathBuf::from(if cfg!(windows) && given.starts_with('/') { format!("Z:{given}") } else { given });
                if let Err(why) = usable(&folder) {
                    tracing::warn!(folder = %folder.display(), "VICTORY_BCPACK_SAMPLES refused: {why}");
                    return None;
                }
                tracing::info!(folder = %folder.display(), "VICTORY_BCPACK_SAMPLES: a few of the title's BCPack streams are written there");
                Some(folder)
            })
            .as_deref()
    }

    /// Whether `folder` may have the title's streams: absolute, there or to be
    /// made, and in no VIctory checkout.
    pub(super) fn usable(folder: &Path) -> Result<(), String> {
        if !folder.is_absolute() {
            return Err("not an absolute path".into());
        }
        if let Some(root) = folder.ancestors().find(|a| a.join(".victory-root").exists()) {
            return Err(format!("inside the checkout {}", root.display()));
        }
        std::fs::create_dir_all(folder).map_err(|e| e.to_string())
    }

    /// Streams written, by format and kind (bad, alike from 1 MiB, from 4 MiB).
    #[derive(Default)]
    pub(super) struct Kept {
        files: [[u32; 3]; 8],
        bytes: u64,
    }

    impl Kept {
        /// Whether to write one more stream; counted if so.
        pub(super) fn take(&mut self, bc: u8, packed: usize, size: usize, alike: bool) -> bool {
            let (kind, most) = match (alike, size) {
                (false, _) => (0, BAD),
                (true, s) if matches!(bc, 1 | 5 | 7) && s >= 4 << 20 => (2, ALIKE),
                (true, s) if matches!(bc, 1 | 5 | 7) && s >= 1 << 20 => (1, ALIKE),
                _ => return false,
            };
            let files = &mut self.files[usize::from(bc & 7)][kind];
            if *files >= most || self.bytes + packed as u64 > MOST {
                return false;
            }
            *files += 1;
            self.bytes += packed as u64;
            true
        }
    }

    pub(super) fn keep(bc: u8, packed: &[u8], size: usize, what: &str) {
        let Some(folder) = folder() else { return };
        static KEPT: Mutex<Option<Kept>> = Mutex::new(None);
        let number = {
            let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
            let kept = kept.get_or_insert_with(Kept::default);
            if !kept.take(bc, packed.len(), size, what == "alike") {
                return;
            }
            kept.files.as_flattened().iter().sum::<u32>()
        };
        // (Beside those of earlier runs: the process is in the name.)
        let path = folder.join(format!("bc{bc}_{size}_{what}_{}_{number}.bcpack", std::process::id()));
        if let Err(e) = std::fs::write(&path, packed) {
            tracing::warn!(path = %path.display(), "VICTORY_BCPACK_SAMPLES: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_is_one_check_or_off() {
        assert_eq!([None, Some(""), Some("0"), Some("1"), Some(" check "), Some("on")].map(way_of), [
            Some(Way::Ours),
            Some(Way::Ours),
            Some(Way::Ours),
            Some(Way::Fast),
            Some(Way::Check),
            None
        ]);
    }

    /// A packed stream of 16 blocks (the console SDK's packer's, from WinMac's
    /// tests), through either way: ours' bytes; and one cut short is refused.
    #[test]
    fn both_ways_give_our_decoders_bytes() {
        let packed: Vec<u8> = "1f1f1f1f1f1f1f1f03830303030303030101010101010101083fa6a6222222221dff2e2e0a0a0a0a20f18080c0c0c0c0131f1f1f1fe20303030301010101222222220a0a0a0ac0c0c0c013d213c213b213a2139213821372136213521342133213221312130212f212e212d212c212b212a2129212821272126212521242123212221212120211f211e211d211c211b211a2119211821172116211521142113211221112110210f210e210d210c210b210a210921082107210621052104210321022101210021001"
            .as_bytes()
            .chunks(2)
            .map(|h| u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap())
            .collect();
        let (ours, library) = (Tables::builtin().unwrap(), fast::Tables::builtin().unwrap());
        let mut want = vec![0; 1024];
        bcpack::decode(5, &packed, &mut want, &ours).unwrap();
        for _ in 0..2 {
            let (mut a, mut b) = (vec![7; 1024], vec![7; 1024]);
            unpack_fast(5, &packed, &mut a, &ours, &library).unwrap();
            unpack_both(5, &packed, &mut b, &ours, &library, Some(1)).unwrap();
            assert!(a == want && b == want);
        }
        let cut = &packed[..packed.len() / 2];
        assert!(unpack_fast(5, cut, &mut vec![0; 1024], &ours, &library).is_err());
        assert!(unpack_both(5, cut, &mut vec![0; 1024], &ours, &library, Some(2)).is_err());
        let seen = SEEN.lock().unwrap();
        let f = &seen.as_ref().unwrap().0[5];
        assert_eq!((f.reads, f.places.len(), f.differ, f.refused), (6, 2, 0, [0, 1, 1]));
        assert!(line(true, &seen.as_ref().unwrap().0).contains("BC5 6 reads of 2 places, 0.0 MB: differ 0, refused by ours alone 0, by the library alone 1, by both 1; ours "));
    }

    #[test]
    fn a_few_streams_of_each_kind_are_kept() {
        let mut kept = samples::Kept::default();
        let mut taken = |bc, size, alike| (0..10).filter(|_| kept.take(bc, 1000, size, alike)).count();
        assert_eq!((taken(7, 1 << 20, true), taken(7, 4 << 20, true), taken(7, 65536, true)), (3, 3, 0));
        assert_eq!((taken(7, 65536, false), taken(3, 1 << 20, true), taken(3, 16, false)), (samples::BAD as usize, 0, samples::BAD as usize));
        assert!(!kept.take(1, 1 << 30, 4 << 20, true), "past the most bytes");
        assert!(samples::usable(Path::new("relative")).is_err());
    }
}
