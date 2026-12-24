//! mac: `VICTORY_CHAIN_PLACES=<hash>,<hash>,...` (log only, off by default):
//! what each dispatch of a chain touches, place by place, for a script to
//! count the chain's levels from (how few steps its dispatches could run in,
//! against the steps the barriers make now).
//!
//! A chain is as [`super::light_sets`]'s: a dispatch of a program named and
//! the compute dispatches after it in the same command list, up to the
//! list's first draw, its close or the next chain. Of each program named one
//! chain in five seconds is read whole, by the same instrument
//! ([`super::light_sets::Dispatch`]), and said once it ended:
//!
//! ```text
//! chain begin: chain=<hash> frame=<n> seq=<k> places=<p> end=draw|closed|chain
//! chain place: frame=<n> seq=<k> at=<i> hash=<h> kind=direct|indirect step=<s> by=title|ours|list|- memory=r|w|rw|- user=<hex,...|-> uses=<D:A:start+length;...|-> stops=<why|...|->
//! ```
//!
//! `step` grows by one at a place with a barrier, whosever and however many,
//! between it and the place before; `by` says whose (`list`: the list's
//! commands were cut there, which the GPU runs as an encoder's end). The
//! barriers the bridge's group clamp puts before an indirect dispatch are
//! made in the bridge and are not in it. `uses`: D is B, a buffer by GPU address,
//! or T, a texture by its title resource, whole, of length 1; A is R read, M
//! opened for writing with no store found, W written. An indirect
//! dispatch's records and its count are read ones. `memory`: the program
//! reads (r) or may write (w) title memory at addresses it works out itself,
//! through the page table; which, no line says, but the root views it is
//! given are in `uses`. `stops`: what could not be worked out, by why.
//!
//! No command is put into the list, and with the switch the translations are
//! those of `VICTORY_LIGHT_SETS`, by the same key of the cache. (Unlike that
//! one's chain A, whose bitmap is copied.) The lines are made and written
//! by a thread of their own.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

use super::light_sets::{Access, Dispatch, Domain};

/// The most programs the switch may name.
const MOST: usize = 8;
/// Between two chains read of one program.
const EVERY_MS: u64 = 5000;

/// The programs the switch names.
fn chains() -> &'static [String] {
    static CHAINS: OnceLock<Vec<String>> = OnceLock::new();
    CHAINS.get_or_init(|| {
        let made = parse(std::env::var("VICTORY_CHAIN_PLACES").ok().as_deref());
        if !made.is_empty() {
            tracing::info!(programs = made.join(","), "VICTORY_CHAIN_PLACES: every 5 s one chain of compute dispatches from each of these programs is said place by place (\"chain begin\", \"chain place\")");
        }
        made
    })
}

/// The switch's value: 16-digit hashes, commas between, the first [`MOST`];
/// what is none is left out.
fn parse(value: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for hash in value.unwrap_or_default().split(',').map(|h| h.trim().to_ascii_lowercase()) {
        if hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit()) && !out.contains(&hash) && out.len() < MOST {
            out.push(hash);
        }
    }
    out
}

pub(crate) fn on() -> bool {
    !chains().is_empty()
}

/// When a chain of each program was last read, in milliseconds since the
/// first asked for, plus one (0: none yet).
static LAST: [AtomicU64; MOST] = [const { AtomicU64::new(0) }; MOST];

/// Whether a chain of program `k` is to be read now; it then is taken.
fn due(k: usize) -> bool {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1;
    let last = LAST[k].load(Ordering::Relaxed);
    (last == 0 || now >= last + EVERY_MS) && LAST[k].compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
}

/// Whose barrier stood before a place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    None,
    Title,
    Ours,
    /// The list's commands were cut between the two.
    List,
}

/// A dispatch of the chain.
struct Place {
    dispatch: Dispatch,
    indirect: bool,
    step: u32,
    by: By,
    /// Title memory by address: read, may be written.
    memory: [bool; 2],
}

/// A chain being read.
struct Run {
    k: usize,
    frame: u64,
    step: u32,
    /// Where the commands stood after the last place: the list's segment and
    /// its stream's words; and the title's barriers seen since.
    at: Option<(usize, usize)>,
    title: u32,
    /// The dispatch being recorded, until it is placed.
    pending: Option<(Dispatch, [bool; 2])>,
    places: Vec<Place>,
}

impl Run {
    /// The pending dispatch never came to the commands: a place that says so.
    fn unplaced(&mut self) {
        if let Some((mut dispatch, memory)) = self.pending.take() {
            dispatch.stop("not recorded: its arguments were not made".to_owned());
            self.places.push(Place { dispatch, indirect: false, step: self.step, by: By::None, memory });
        }
    }
}

/// A list's chain being read, if one is.
#[derive(Default)]
pub(crate) struct Places {
    run: Option<Box<Run>>,
}

impl Places {
    /// The arguments of a dispatch of program `hash` (or of a draw's stage,
    /// `!compute`) are being made: whether what it touches is to be read, for
    /// [`Places::read`].
    pub(super) fn wants(&mut self, compute: bool, hash: &str) -> bool {
        if !on() {
            return false;
        }
        if !compute {
            self.end("draw");
            return false;
        }
        if let Some(k) = chains().iter().position(|c| c == hash) {
            self.end("chain");
            if due(k) {
                self.begin(k);
            }
        }
        let Some(run) = &mut self.run else { return false };
        run.unplaced();
        run.pending = Some((Dispatch::of(hash), [false; 2]));
        true
    }

    fn begin(&mut self, k: usize) {
        self.run = Some(Box::new(Run { k, frame: crate::frame::current(), step: 0, at: None, title: 0, pending: None, places: Vec::new() }));
    }

    /// What it touches, and whether its program reads or may write title
    /// memory by address.
    pub(super) fn read(&mut self, dispatch: Dispatch, memory: [bool; 2]) {
        if let Some(run) = &mut self.run {
            run.pending = Some((dispatch, memory));
        }
    }

    /// The title asked for a barrier.
    pub(super) fn title_barrier(&mut self) {
        if let Some(run) = &mut self.run {
            run.title += 1;
        }
    }

    /// The dispatch read last is recorded next into `words`, the stream of the
    /// list's segment `segment`; `reads`: what an indirect one reads besides
    /// (GPU address and bytes; no address: not known), `None` for a direct one.
    pub(super) fn placed(&mut self, segment: usize, words: &[u64], reads: Option<&[(Option<u64>, u64)]>) {
        let Some(run) = &mut self.run else { return };
        let Some((mut dispatch, memory)) = run.pending.take() else { return };
        for &(gpu, len) in reads.unwrap_or_default() {
            match gpu {
                Some(gpu) => dispatch.touch(Domain::Buffer, Access::Read, gpu, len),
                None => dispatch.stop("an indirect dispatch's records or count: no wrap".to_owned()),
            }
        }
        let title = std::mem::take(&mut run.title) != 0;
        let by = match run.at {
            None => By::None,
            Some((was, _)) if was != segment => By::List,
            Some((_, from)) if !barrier_in(words.get(from..).unwrap_or_default()) => By::None,
            Some(_) if title => By::Title,
            Some(_) => By::Ours,
        };
        run.step += u32::from(by != By::None);
        run.at = Some((segment, words.len()));
        run.places.push(Place { dispatch, indirect: reads.is_some(), step: run.step, by, memory });
    }

    /// The list closes, and a chain under way ends with it.
    pub(super) fn list_closed(&mut self) {
        if self.run.is_some() {
            self.end("closed");
        }
    }

    fn end(&mut self, how: &'static str) {
        let Some(mut run) = self.run.take() else { return };
        run.unplaced();
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let say = move || {
            for line in lines(&run, seq, how) {
                tracing::info!("{line}");
            }
        };
        if let Err(e) = std::thread::Builder::new().name("chain places".into()).spawn(say) {
            tracing::warn!(error = %e, "VICTORY_CHAIN_PLACES: no thread to say a chain; it is left out");
        }
    }
}

impl Drop for Places {
    /// The list was reset in the middle of the chain: another may be read at once.
    fn drop(&mut self) {
        if let Some(run) = &self.run {
            LAST[run.k].store(0, Ordering::Relaxed);
        }
    }
}

/// Whether a barrier is among the commands `words` holds whole.
fn barrier_in(words: &[u64]) -> bool {
    let mut at = 0;
    while at < words.len() {
        if words[at] & 0xffff == crate::metal::stream::Kind::Barrier as u64 {
            return true;
        }
        at += ((words[at] >> 16) & 0xffff).max(1) as usize;
    }
    false
}

fn list<T>(items: impl Iterator<Item = T>, between: &str, one: impl Fn(T) -> String) -> String {
    let all: Vec<String> = items.map(one).collect();
    if all.is_empty() { "-".to_owned() } else { all.join(between) }
}

/// The chain's lines: its beginning, then a line for each place.
fn lines(run: &Run, seq: u64, how: &str) -> Vec<String> {
    let mut out = vec![format!("chain begin: chain={} frame={} seq={seq} places={} end={how}", chains().get(run.k).map_or("-", String::as_str), run.frame, run.places.len())];
    for (at, p) in run.places.iter().enumerate() {
        let (hash, ranges, stops) = p.dispatch.parts();
        out.push(format!(
            "chain place: frame={} seq={seq} at={at} hash={hash} kind={} step={} by={} memory={} user={} uses={} stops={}",
            run.frame,
            if p.indirect { "indirect" } else { "direct" },
            p.step,
            match p.by {
                By::None => "-",
                By::Title => "title",
                By::Ours => "ours",
                By::List => "list",
            },
            match p.memory {
                [false, false] => "-",
                [true, false] => "r",
                [false, true] => "w",
                [true, true] => "rw",
            },
            list(p.dispatch.user.iter(), ",", |v| format!("{v:x}")),
            list(ranges.iter(), ";", |&(d, a, start, end)| {
                let d = if d == Domain::Buffer { 'B' } else { 'T' };
                let a = match a {
                    Access::Read => 'R',
                    Access::MayWrite => 'M',
                    Access::Written => 'W',
                };
                format!("{d}:{a}:{start:#x}+{}", end - start)
            }),
            list(stops.iter(), "|", |(why, n)| {
                let why = why.replace(['|', '\n'], "/");
                if *n == 1 { why } else { format!("{why} x{n}") }
            }),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metal::stream::Stream;

    #[test]
    fn the_switch_names_programs() {
        assert!(parse(None).is_empty());
        assert_eq!(parse(Some(" 42683EEBEC081520,7c90,7c90a988167650a1,7c90a988167650a1")), ["42683eebec081520", "7c90a988167650a1"]);
        assert_eq!(parse(Some(&(0..12).map(|i| format!("{i:016x}")).collect::<Vec<_>>().join(","))).len(), MOST);
    }

    /// A chain of five: a barrier of the title's, two dispatches with none
    /// between, one of ours, a list cut; an indirect dispatch's reads; one
    /// that was never recorded; and the lines as the script reads them.
    #[test]
    fn a_chain_is_said_place_by_place() {
        let mut places = Places::default();
        places.begin(0);
        let mut s = Stream::default();
        let one = |places: &mut Places, s: &mut Stream, segment: usize, hash: &str, user: &[u32], ranges: &[(Domain, Access, u64, u64)], reads: Option<&[(Option<u64>, u64)]>| {
            let run = places.run.as_mut().expect("a chain");
            run.unplaced();
            let mut d = Dispatch::of(hash);
            d.user = user.to_vec();
            for &(domain, access, start, len) in ranges {
                d.touch(domain, access, start, len);
            }
            places.read(d, [true, false]);
            places.placed(segment, s.words(), reads);
            s.dispatch(1, [8, 8, 1], (0, 0), &[0; 8], [1, 1, 1]);
        };
        use Access::{MayWrite, Read, Written};
        use Domain::{Buffer, Texture};
        s.barrier(); // (before the chain: no step)
        one(&mut places, &mut s, 0, "aaaa", &[1, 0xff], &[(Buffer, Written, 0x1000, 256), (Texture, Read, 0xabc0, 1)], None);
        places.title_barrier();
        s.barrier();
        one(&mut places, &mut s, 0, "bbbb", &[], &[(Buffer, Read, 0x1080, 64)], Some(&[(Some(0x2000), 12), (None, 4)]));
        one(&mut places, &mut s, 0, "cccc", &[], &[], None);
        s.barrier();
        s.copy((1, 0), (2, 0), 16);
        s.barrier();
        one(&mut places, &mut s, 0, "dddd", &[], &[(Buffer, MayWrite, 0x1000, 16), (Buffer, MayWrite, 0x1010, 16)], None);
        let mut s = Stream::default();
        one(&mut places, &mut s, 1, "eeee", &[], &[], None);
        let run = places.run.as_mut().expect("a chain");
        run.pending = Some((Dispatch::of("ffff"), [false, true]));
        run.unplaced();
        run.frame = 77;
        let run = places.run.take().expect("a chain");
        let got = lines(&run, 3, "draw");
        assert!(got[0].ends_with("frame=77 seq=3 places=6 end=draw"), "{}", got[0]);
        assert_eq!(
            got[1..],
            [
                "chain place: frame=77 seq=3 at=0 hash=aaaa kind=direct step=0 by=- memory=r user=1,ff uses=B:W:0x1000+256;T:R:0xabc0+1 stops=-",
                "chain place: frame=77 seq=3 at=1 hash=bbbb kind=indirect step=1 by=title memory=r user=- uses=B:R:0x1080+64;B:R:0x2000+12 stops=an indirect dispatch's records or count: no wrap",
                "chain place: frame=77 seq=3 at=2 hash=cccc kind=direct step=1 by=- memory=r user=- uses=- stops=-",
                "chain place: frame=77 seq=3 at=3 hash=dddd kind=direct step=2 by=ours memory=r user=- uses=B:M:0x1000+32 stops=-",
                "chain place: frame=77 seq=3 at=4 hash=eeee kind=direct step=3 by=list memory=r user=- uses=- stops=-",
                "chain place: frame=77 seq=3 at=5 hash=ffff kind=direct step=3 by=- memory=w user=- uses=- stops=not recorded: its arguments were not made",
            ]
        );
    }
}
