//! mac: `VICTORY_CHAIN_PLACES=<hash>,<hash>,...` (log only, off by default):
//! what each dispatch of a chain touches, place by place, for a script to
//! count the chain's levels from (how few steps its dispatches could run in,
//! against the steps the barriers make now).
//!
//! A chain is a dispatch of a program named and the compute dispatches after
//! it in the order the GPU's queue gets them, through as many command lists
//! as they are in, up to the first draw or the next chain. (It ended with
//! its list before: of some chains that was the first few dispatches.) Which
//! lists follow a chain's is not known while they are recorded, by several
//! threads at once: so every 5 s all compute dispatches of the lists recorded
//! in two frames, one after the other, are read, by the instrument of
//! [`super::light_sets`] ([`super::light_sets::Dispatch`]), and the
//! submissions put them together ([`executed`]). Of each program named the
//! first chain submitted of those is said, once it ended:
//!
//! ```text
//! chain begin: chain=<hash> frame=<n> seq=<k> places=<p> end=draw|chain|unread|full lists=<n> slots=<table|heap>:<R|M|W>:<all>/<changed>/<unknown>;...|-
//! chain place: frame=<n> seq=<k> at=<i> hash=<h> kind=direct|indirect step=<s> by=title|ours|list|- memory=r|w|rw|- user=<hex,...|-> uses=<D:A:start+length;...|-> stops=<why|...|->
//! ```
//!
//! `end`: `unread`, a list recorded in a frame that is not read came next:
//! the chain is longer than said; `full`, after 4096 places. `lists`: how
//! many the places are in. `slots`: the descriptor slots looked at, those the
//! title had changed since ours were last made (read by the title's record:
//! `MetalHeap::slot_now`), and those not known.
//!
//! `step` grows by one at a place with a barrier, whosever and however many,
//! between it and the place before; `by` says whose (`list`: the list's
//! commands were cut there, or another list begins, which the GPU runs as an
//! encoder's end). The barriers the bridge's group clamp puts before an
//! indirect dispatch are made in the bridge and are not in it, nor is what
//! ends an encoder with no barrier (a clear, the upscaling). `uses`: D is B,
//! a buffer by GPU address, or T, a texture by its title resource, whole, of
//! length 1; A is R read, M opened for writing with no store found, W
//! written. An indirect dispatch's records and its count are read ones.
//! `memory`: the program reads (r) or may write (w) title memory at addresses
//! it works out itself, through the page table; which, no line says, but the
//! root views it is given are in `uses`. `stops`: what could not be worked
//! out, by why.
//!
//! No command is put into the list, and with the switch the translations are
//! those of `VICTORY_LIGHT_SETS`, by the same key of the cache. (Unlike that
//! one's chain A, whose bitmap is copied.) The lines are made and written
//! by a thread of their own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::light_sets::{Access, Dispatch, Domain, Slots};

/// The most programs the switch may name.
const MOST: usize = 8;
/// Between two pairs of frames read.
const EVERY_MS: u64 = 5000;
/// How many frames, one after the other, are read.
const FRAMES: u64 = 2;
/// The most places of a chain, and dispatches of a list, kept.
const PLACES: usize = 4096;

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

/// The frames read: the first of them (0: none yet), and when the next may be
/// chosen, in milliseconds.
struct Frames {
    from: AtomicU64,
    due: AtomicU64,
}

static FRAMES_READ: Frames = Frames { from: AtomicU64::new(0), due: AtomicU64::new(0) };

impl Frames {
    /// Whether the lists recorded in `frame` are read: then the first of the
    /// frames it is read with. Chooses the next ones, from the frame after
    /// this, when it is time.
    fn reads(&self, frame: u64, now_ms: u64) -> Option<u64> {
        let from = self.from.load(Ordering::Acquire);
        if from != 0 && (from..from + FRAMES).contains(&frame) {
            return Some(from);
        }
        let due = self.due.load(Ordering::Relaxed);
        if (from == 0 || frame >= from + FRAMES) && now_ms >= due && self.due.compare_exchange(due, now_ms + EVERY_MS, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            self.from.store(frame + 1, Ordering::Release);
        }
        None
    }
}

/// [`Frames::reads`] of the frame under way, with that frame.
fn reads() -> Option<(u64, u64)> {
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    let now = START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;
    let frame = crate::frame::current();
    FRAMES_READ.reads(frame, now).map(|from| (from, frame))
}

/// Whose barrier stood before a place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum By {
    None,
    Title,
    Ours,
    /// The list's commands were cut between the two, or they are in two lists.
    List,
}

/// A dispatch.
struct Place {
    dispatch: Dispatch,
    indirect: bool,
    /// In its list.
    by: By,
    /// Title memory by address: read, may be written.
    memory: [bool; 2],
}

/// What a list holds, in its order.
enum Item {
    Place(Place),
    /// Draws.
    Draw,
    /// Dispatches or draws recorded in a frame that is not read.
    Unread,
}

/// A closed list's items, for its submissions.
pub(crate) struct Log {
    /// The first of the frames it was read with, and the one it was recorded in.
    from: u64,
    frame: u64,
    items: Vec<Item>,
}

/// A list's own, while it is recorded.
#[derive(Default)]
pub(crate) struct Places {
    items: Vec<Item>,
    read_in: (u64, u64),
    /// Where the commands stood after the last place: the list's segment and
    /// its stream's words; and the title's barriers seen since.
    at: Option<(usize, usize)>,
    title: u32,
    /// The dispatch being recorded, until it is placed.
    pending: Option<(Dispatch, [bool; 2])>,
    closed: Option<Arc<Log>>,
}

impl Places {
    /// The arguments of a dispatch of program `hash` (or of a draw's stage,
    /// `!compute`) are being made: whether what it touches is to be read, for
    /// [`Places::read`].
    pub(super) fn wants(&mut self, compute: bool, hash: &str) -> bool {
        on() && self.wants_in(compute, hash, reads())
    }

    fn wants_in(&mut self, compute: bool, hash: &str, read: Option<(u64, u64)>) -> bool {
        self.unplaced();
        let Some(read) = read.filter(|_| self.items.len() < PLACES) else {
            if !matches!(self.items.last(), Some(Item::Unread)) {
                self.items.push(Item::Unread);
            }
            return false;
        };
        self.read_in = read;
        if !compute {
            if !matches!(self.items.last(), Some(Item::Draw)) {
                self.items.push(Item::Draw);
            }
            return false;
        }
        self.pending = Some((Dispatch::of(hash), [false; 2]));
        true
    }

    /// The pending dispatch never came to the commands: a place that says so.
    fn unplaced(&mut self) {
        if let Some((mut dispatch, memory)) = self.pending.take() {
            dispatch.stop("not recorded: its arguments were not made".to_owned());
            self.items.push(Item::Place(Place { dispatch, indirect: false, by: By::None, memory }));
        }
    }

    /// What it touches, and whether its program reads or may write title
    /// memory by address.
    pub(super) fn read(&mut self, dispatch: Dispatch, memory: [bool; 2]) {
        if let Some(pending) = &mut self.pending {
            *pending = (dispatch, memory);
        }
    }

    /// The title asked for a barrier.
    pub(super) fn title_barrier(&mut self) {
        if self.at.is_some() {
            self.title += 1;
        }
    }

    /// The dispatch read last is recorded next into `words`, the stream of the
    /// list's segment `segment`; `reads`: what an indirect one reads besides
    /// (GPU address and bytes; no address: not known), `None` for a direct one.
    pub(super) fn placed(&mut self, segment: usize, words: &[u64], reads: Option<&[(Option<u64>, u64)]>) {
        let Some((mut dispatch, memory)) = self.pending.take() else { return };
        for &(gpu, len) in reads.unwrap_or_default() {
            match gpu {
                Some(gpu) => dispatch.touch(Domain::Buffer, Access::Read, gpu, len),
                None => dispatch.stop("an indirect dispatch's records or count: no wrap".to_owned()),
            }
        }
        let title = std::mem::take(&mut self.title) != 0;
        let by = match self.at {
            None => By::None,
            Some((was, _)) if was != segment => By::List,
            Some((_, from)) if !barrier_in(words.get(from..).unwrap_or_default()) => By::None,
            Some(_) if title => By::Title,
            Some(_) => By::Ours,
        };
        self.at = Some((segment, words.len()));
        self.items.push(Item::Place(Place { dispatch, indirect: reads.is_some(), by, memory }));
    }

    /// The list closes: what it holds is for its submissions.
    pub(super) fn list_closed(&mut self) {
        self.unplaced();
        if !self.items.is_empty() {
            let (from, frame) = self.read_in;
            self.closed = Some(Arc::new(Log { from, frame, items: std::mem::take(&mut self.items) }));
        }
    }

    /// What the closed list holds (none: no dispatch and no draw).
    pub(super) fn log(&self) -> Option<Arc<Log>> {
        self.closed.clone()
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

/// A place of a chain: its list and which item of it, whose barrier stood
/// before it, and its step.
type At = (Arc<Log>, usize, By, u32);

/// A chain being put together.
struct Run {
    k: usize,
    frame: u64,
    lists: u32,
    places: Vec<At>,
}

/// The submissions as they come: each queue's chain under way, and by program
/// the frames ([`Log::from`]) its last chain was of.
#[derive(Default)]
struct State {
    runs: HashMap<usize, Run>,
    said: [u64; MOST],
}

impl State {
    /// A list is submitted to `queue`. The chains that end in it, and how.
    fn list(&mut self, names: &[String], log: &Arc<Log>, queue: usize) -> Vec<(Run, &'static str)> {
        let mut ended = Vec::new();
        // (Whether a place of the list is in the chain under way already.)
        let mut within = false;
        for (i, item) in log.items.iter().enumerate() {
            let place = match item {
                Item::Place(place) => place,
                Item::Draw | Item::Unread => {
                    let how = if matches!(item, Item::Draw) { "draw" } else { "unread" };
                    ended.extend(self.runs.remove(&queue).map(|run| (run, how)));
                    continue;
                }
            };
            if let Some(k) = names.iter().take(MOST).position(|n| n == place.dispatch.hash()) {
                ended.extend(self.runs.remove(&queue).map(|run| (run, "chain")));
                if self.said[k] != log.from {
                    self.said[k] = log.from;
                    within = false;
                    self.runs.insert(queue, Run { k, frame: log.frame, lists: 0, places: Vec::new() });
                }
            }
            let Some(run) = self.runs.get_mut(&queue) else { continue };
            let last = run.places.last().map(|p| p.3);
            let by = match last {
                None => By::None,
                Some(_) if !within => By::List,
                Some(_) => place.by,
            };
            run.lists += u32::from(!within);
            within = true;
            run.places.push((log.clone(), i, by, last.unwrap_or(0) + u32::from(by != By::None)));
            if run.places.len() >= PLACES {
                ended.extend(self.runs.remove(&queue).map(|run| (run, "full")));
            }
        }
        ended
    }
}

/// The lists of a submission to `queue`, one by one in their order
/// (`metal::queue::execute`).
pub(crate) fn executed(log: &Arc<Log>, queue: usize) {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    let ended = STATE.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner()).list(chains(), log, queue);
    for (run, how) in ended {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let say = move || {
            for line in lines(&run, chains(), seq, how) {
                tracing::info!("{line}");
            }
        };
        if let Err(e) = std::thread::Builder::new().name("chain places".into()).spawn(say) {
            tracing::warn!(error = %e, "VICTORY_CHAIN_PLACES: no thread to say a chain; it is left out");
        }
    }
}

fn list<T>(items: impl Iterator<Item = T>, between: &str, one: impl Fn(T) -> String) -> String {
    let all: Vec<String> = items.map(one).collect();
    if all.is_empty() { "-".to_owned() } else { all.join(between) }
}

/// The chain's lines: its beginning, then a line for each place.
fn lines(run: &Run, names: &[String], seq: u64, how: &str) -> Vec<String> {
    let places: Vec<(&Place, By, u32)> = run
        .places
        .iter()
        .filter_map(|(log, i, by, step)| match log.items.get(*i) {
            Some(Item::Place(place)) => Some((place, *by, *step)),
            _ => None,
        })
        .collect();
    let mut slots = Slots::NONE;
    places.iter().for_each(|(p, ..)| slots.add(&p.dispatch.slots));
    let mut out = vec![format!(
        "chain begin: chain={} frame={} seq={seq} places={} end={how} lists={} slots={}",
        names.get(run.k).map_or("-", String::as_str),
        run.frame,
        places.len(),
        run.lists,
        slots.words()
    )];
    for (at, (p, by, step)) in places.into_iter().enumerate() {
        let (hash, ranges, stops) = p.dispatch.parts();
        out.push(format!(
            "chain place: frame={} seq={seq} at={at} hash={hash} kind={} step={step} by={} memory={} user={} uses={} stops={}",
            run.frame,
            if p.indirect { "indirect" } else { "direct" },
            match by {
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

    /// Two frames are read, from the one after they are chosen, every five seconds.
    #[test]
    fn two_frames_are_read_every_five_seconds() {
        let f = Frames { from: AtomicU64::new(0), due: AtomicU64::new(0) };
        let read = |frames: std::ops::Range<u64>, now| frames.map(|frame| f.reads(frame, now)).collect::<Vec<_>>();
        assert_eq!(read(7..11, 0), [None, Some(8), Some(8), None]);
        assert_eq!(read(11..13, 4999), [None, None]);
        assert_eq!(f.reads(9, 6000), Some(8), "a list still recorded as of that frame");
        assert_eq!(read(20..24, 6000), [None, Some(21), Some(21), None]);
    }

    /// A dispatch of `hash`, read and recorded in `segment`.
    fn one(places: &mut Places, s: &mut Stream, segment: usize, hash: &str, user: &[u32], ranges: &[(Domain, Access, u64, u64)], reads: Option<&[(Option<u64>, u64)]>) {
        assert!(places.wants_in(true, hash, Some((77, 78))));
        let mut d = Dispatch::of(hash);
        d.user = user.to_vec();
        for &(domain, access, start, len) in ranges {
            d.touch(domain, access, start, len);
        }
        places.read(d, [true, false]);
        places.placed(segment, s.words(), reads);
        s.dispatch(1, [8, 8, 1], (0, 0), &[0; 8], [1, 1, 1]);
    }

    fn closed(mut places: Places) -> Arc<Log> {
        places.list_closed();
        places.log().expect("a log")
    }

    /// A chain of six: a barrier of the title's, two dispatches with none
    /// between, one of ours, a list cut; an indirect dispatch's reads; one
    /// that was never recorded; and the lines as the script reads them.
    #[test]
    fn a_chain_is_said_place_by_place() {
        use Access::{MayWrite, Read, Written};
        use Domain::{Buffer, Texture};
        let mut places = Places::default();
        let mut s = Stream::default();
        one(&mut places, &mut s, 0, "0000", &[], &[], None); // (before the chain)
        s.barrier();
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
        assert!(places.wants_in(true, "ffff", Some((77, 78))));
        assert!(!places.wants_in(false, "a draw's", Some((77, 78))));
        let names = ["aaaa".to_owned()];
        let mut ended = State::default().list(&names, &closed(places), 1);
        let (run, how) = ended.pop().expect("the draw ends it");
        assert!(ended.is_empty());
        let got = lines(&run, &names, 3, how);
        assert_eq!(
            got,
            [
                "chain begin: chain=aaaa frame=78 seq=3 places=6 end=draw lists=1 slots=-",
                "chain place: frame=78 seq=3 at=0 hash=aaaa kind=direct step=0 by=- memory=r user=1,ff uses=B:W:0x1000+256;T:R:0xabc0+1 stops=-",
                "chain place: frame=78 seq=3 at=1 hash=bbbb kind=indirect step=1 by=title memory=r user=- uses=B:R:0x1080+64;B:R:0x2000+12 stops=an indirect dispatch's records or count: no wrap",
                "chain place: frame=78 seq=3 at=2 hash=cccc kind=direct step=1 by=- memory=r user=- uses=- stops=-",
                "chain place: frame=78 seq=3 at=3 hash=dddd kind=direct step=2 by=ours memory=r user=- uses=B:M:0x1000+32 stops=-",
                "chain place: frame=78 seq=3 at=4 hash=eeee kind=direct step=3 by=list memory=r user=- uses=- stops=-",
                "chain place: frame=78 seq=3 at=5 hash=ffff kind=direct step=3 by=- memory=- user=- uses=- stops=not recorded: its arguments were not made",
            ]
        );
    }

    /// A chain goes on through the lists submitted after its own to the same
    /// queue, to the first draw; one of each program in the frames read; a
    /// list of a frame that is not read ends it, said so.
    #[test]
    fn a_chain_goes_on_through_the_next_lists() {
        let of = |hashes: &[&str], draw: bool| {
            let (mut places, mut s) = (Places::default(), Stream::default());
            hashes.iter().for_each(|h| one(&mut places, &mut s, 0, h, &[], &[], None));
            if draw {
                assert!(!places.wants_in(false, "a draw's", Some((77, 78))));
            }
            closed(places)
        };
        let names = ["aaaa".to_owned(), "bbbb".to_owned()];
        let said = |ended: Vec<(Run, &'static str)>| -> Vec<String> {
            ended
                .iter()
                .map(|(run, how)| {
                    let lines = lines(run, &names, 0, how);
                    let field = |line: &String, name: &str| line.split(' ').find_map(|f| f.strip_prefix(name).map(str::to_owned)).expect("the field");
                    let places: Vec<String> = lines[1..].iter().map(|l| format!("{}/{}{}", field(l, "hash="), field(l, "step="), field(l, "by="))).collect();
                    format!("{} {} {}: {}", field(&lines[0], "chain="), field(&lines[0], "end="), field(&lines[0], "lists="), places.join(" "))
                })
                .collect()
        };
        let mut state = State::default();
        assert!(state.list(&names, &of(&["1111", "aaaa", "2222"], false), 1).is_empty(), "the list's end does not end it");
        // Another queue's list is no part of it.
        assert!(state.list(&names, &of(&["9999"], true), 2).is_empty());
        assert!(state.list(&names, &of(&["3333", "4444"], false), 1).is_empty());
        assert_eq!(said(state.list(&names, &of(&["5555"], true), 1)), ["aaaa draw 3: aaaa/0- 2222/0- 3333/1list 4444/1- 5555/2list"]);
        // The same program once in the frames read; the other's chain, which the first's next ends.
        assert_eq!(said(state.list(&names, &of(&["aaaa", "bbbb", "6666", "aaaa", "7777"], true), 1)), ["bbbb chain 1: bbbb/0- 6666/0-"]);
        // In later frames again, and a list that is not read ends it.
        let mut later = Places::default();
        assert!(later.wants_in(true, "aaaa", Some((90, 91))));
        assert!(!later.wants_in(true, "8888", None) && !later.wants_in(false, "a draw's", None));
        assert_eq!(later.items.len(), 2, "what is not read is said once");
        assert_eq!(said(state.list(&names, &closed(later), 1)), ["aaaa unread 1: aaaa/0-"]);
        // A list with neither dispatch nor draw holds nothing.
        let mut empty = Places::default();
        empty.list_closed();
        assert!(empty.log().is_none());
    }
}
