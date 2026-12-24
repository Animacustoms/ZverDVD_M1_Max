//! mac: `VICTORY_METAL_FIRST_PIECE=1` (off by default, not measured in the
//! game yet): while the GPU has nothing to run, the submit worker sends the
//! piece it took alone.
//!
//! `metal::queue` cuts what goes at once into pieces, the first a small one,
//! so that the GPU begins early and the rest is encoded beside it; the submit
//! worker joins the pieces it finds queued behind the one it took into one
//! command buffer again, up to 56,000 words. In the runs of 24 December four
//! of five of the GPU's pauses that a first piece ended were ended by such a
//! joined one, encoded some 2 ms while the GPU stood still. With the switch
//! nothing is joined to a piece taken while the GPU has run everything but
//! uploads; the pieces behind it are taken next, when the GPU is busy with
//! the first, and are joined as ever. Uploads right before a piece still go
//! with it. A command buffer more for each piece sent alone.
//!
//! Not where the piece ends with a render pass the next one goes on with
//! (the same targets, no clear, nothing but barriers between, as the bridge's
//! `bpx_cont`): `VICTORY_METAL_MERGE_PASSES` joins two passes only inside a
//! command buffer, and the first pass of the next would wait for all of the
//! one before. Such a piece is joined.
//!
//! The commands and their order are the same with it and without; only where
//! one command buffer ends and the next begins changes. With
//! `VICTORY_METAL_AB=first_piece` it is on in every other 64 frames
//! (`crate::frame::half_b`), by the frame in which a piece was taken; with
//! `VICTORY_METAL_AB2=first_piece` in every other 32, beside another switch's
//! halves. Every 5 s a line says what it did.
//!
//! The GPU's present of a frame has no serial here: while it alone runs, the
//! GPU counts as having nothing to run. And the end of a command buffer is
//! known here only once its completion handler has run, later than the GPU
//! ended it: some pieces taken while it stood still are joined as if it were
//! busy, and neither "taken with the GPU empty" nor "empty at the commit"
//! has them. Both are more than the line says.

use std::time::{Duration, Instant};

use super::stream::Kind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum How {
    Off,
    On,
    /// In half B of `VICTORY_METAL_AB=first_piece`.
    Halves,
    /// In half B of `VICTORY_METAL_AB2=first_piece`, the run's second switch.
    Second,
}

fn how(on: bool, ab: Option<&str>, ab2: Option<&str>) -> How {
    let names = |ab: Option<&str>| ab.is_some_and(|ab| ab.trim() == "first_piece");
    match on {
        false => How::Off,
        true if names(ab) => How::Halves,
        true if names(ab2) => How::Second,
        true => How::On,
    }
}

/// What the line counts, by half.
#[derive(Clone, Copy)]
enum Count {
    /// Command buffers of the title's lists sent.
    Sent,
    /// Of them taken while the GPU had nothing to run.
    Idle,
    /// Of these sent alone with a piece behind them that would have been
    /// joined: the command buffers the switch costs.
    Alone,
    /// Pieces joined all the same, as a pass goes on. (Passes parted by a cut
    /// are the bridge's to count, "gpu holes by list": here it would be the
    /// rule above looked at again.)
    Pass,
    /// Taken while the GPU was busy, but it had run all of it once they were
    /// committed: what the switch does not see.
    Late,
    /// Of these the ones with others joined to them.
    LateJoined,
}
const COUNTS: usize = 6;

/// The submit worker's own state; nothing else touches it.
pub(super) struct Worker {
    how: How,
    /// The serial of the last command buffer that was not uploads alone:
    /// uploads the GPU still runs are no work it would begin the piece after.
    last_work: u64,
    counts: [[u64; COUNTS]; 2],
    /// The last line's time, and the frame it was in.
    said: Option<(Instant, u64)>,
}

/// A piece the worker took.
pub(super) struct Taken {
    /// Half B, or the switch without halves.
    acts: bool,
    idle: bool,
    alone: bool,
    joined: bool,
    passes: u64,
}

impl Worker {
    pub(super) fn new() -> Worker {
        let [ab, ab2] = ["VICTORY_METAL_AB", "VICTORY_METAL_AB2"].map(|name| std::env::var(name).ok());
        let how = how(crate::switch::on("VICTORY_METAL_FIRST_PIECE"), ab.as_deref(), ab2.as_deref());
        match how {
            How::Off if [ab, ab2].iter().flatten().any(|ab| ab.trim() == "first_piece") => {
                tracing::warn!("the halves of first_piece do nothing: its switch (VICTORY_METAL_FIRST_PIECE=1) is off");
            }
            How::Off => {}
            How::On => tracing::info!("VICTORY_METAL_FIRST_PIECE=1: a piece taken while the GPU has nothing to run is sent alone"),
            How::Halves => {
                tracing::info!("VICTORY_METAL_FIRST_PIECE=1, VICTORY_METAL_AB=first_piece: so in every other 64 frames (half B)");
            }
            How::Second => {
                tracing::info!("VICTORY_METAL_FIRST_PIECE=1, VICTORY_METAL_AB2=first_piece: so in every other 32 frames (half B of the second halves)");
            }
        }
        Worker::with(how)
    }

    /// Without the switch and with it, whatever the environment says.
    #[cfg(test)]
    pub(super) fn off() -> Worker {
        Worker::with(How::Off)
    }

    #[cfg(test)]
    pub(super) fn on() -> Worker {
        Worker::with(How::On)
    }

    fn with(how: How) -> Worker {
        Worker { how, last_work: 0, counts: [[0; COUNTS]; 2], said: None }
    }

    /// A piece is taken, with the GPU at serial `completed`; `None` without
    /// the switch.
    pub(super) fn take(&self, completed: u64) -> Option<Taken> {
        self.take_in(crate::frame::current, completed)
    }

    fn take_in(&self, frame: impl FnOnce() -> u64, completed: u64) -> Option<Taken> {
        let acts = match self.how {
            How::Off => return None,
            How::On => true,
            How::Halves => crate::frame::half_b(frame()),
            How::Second => crate::frame::second_half_b(frame()),
        };
        Some(Taken { acts, idle: completed >= self.last_work, alone: false, joined: false, passes: 0 })
    }

    /// The piece taken as `taken` went as serial `serial` (`None`: it did
    /// not), and `completed` is the GPU's serial after that.
    pub(super) fn sent(&mut self, taken: Option<Taken>, serial: Option<u64>, completed: u64) {
        let before = self.last_work;
        self.last_work = before.max(serial.unwrap_or(0));
        let Some(taken) = taken else { return };
        let late = !taken.idle && completed >= before;
        let counts = &mut self.counts[usize::from(taken.acts)];
        for (what, n) in [
            (Count::Sent, 1),
            (Count::Idle, u64::from(taken.idle)),
            (Count::Alone, u64::from(taken.alone)),
            (Count::Pass, taken.passes),
            (Count::Late, u64::from(late)),
            (Count::LateJoined, u64::from(late && taken.joined)),
        ] {
            counts[what as usize] += n;
        }
        self.say();
    }

    /// The line, every 5 s.
    fn say(&mut self) {
        let (now, frame) = (Instant::now(), crate::frame::current());
        let (since, from) = *self.said.get_or_insert((now, frame));
        if now.duration_since(since) < Duration::from_secs(5) {
            return;
        }
        self.said = Some((now, frame));
        let counts = std::mem::take(&mut self.counts);
        let all = frame.saturating_sub(from);
        let (halves, in_b) = match self.how {
            How::Halves => (true, crate::list::metal::frames_by_half(from, frame)[1]),
            How::Second => (true, crate::frame::second_half_frames(from, frame)),
            _ => (false, all),
        };
        let frames = [all - in_b, in_b];
        let parts: Vec<String> = (usize::from(!halves)..2)
            .map(|half| format!("{}{}", ["A (without) ", "B (with) "][half].repeat(usize::from(halves)), text(&counts[half], frames[half])))
            .collect();
        tracing::info!("metal first piece (5 s; a frame): {}", parts.join("; "));
    }
}

fn text(counts: &[u64; COUNTS], frames: u64) -> String {
    let n = |what: Count| counts[what as usize] as f64 / frames.max(1) as f64;
    format!(
        "{frames} frames, command buffers {:.2}, taken with the GPU empty {:.2}, of them sent alone (command buffers more) {:.2}, joined as a pass goes on {:.2}; \
         taken with the GPU busy and it was empty at the commit {:.2}, with others joined {:.2}",
        n(Count::Sent),
        n(Count::Idle),
        n(Count::Alone),
        n(Count::Pass),
        n(Count::Late),
        n(Count::LateJoined),
    )
}

impl Taken {
    /// Whether the piece, `words` so far, goes without `next`, which would
    /// be joined to it.
    pub(super) fn goes_alone(&mut self, words: &[u64], next: &[u64]) -> bool {
        if self.acts && self.idle {
            // (Whether `next` begins with a pass at all is seen at once; only then are `words` walked.)
            if first_pass(next).is_none() || !last_pass(words).is_some_and(|last| goes_on(last, next)) {
                self.alone = true;
                return true;
            }
            self.passes += 1;
        }
        self.joined = true;
        false
    }
}

/// The commands of `words`: each one's kind and operands.
fn commands(mut words: &[u64]) -> impl Iterator<Item = (u64, &[u64])> {
    std::iter::from_fn(move || {
        let header = *words.first()?;
        let (command, rest) = words.split_at_checked((header >> 16 & 0xffff) as usize)?;
        let (_, operands) = command.split_first()?;
        words = rest;
        Some((header & 0xffff, operands))
    })
}

const PASS_OPERANDS: usize = 52;

/// The operands of the pass `words` begins with, barriers before it aside.
fn first_pass(words: &[u64]) -> Option<&[u64]> {
    let (kind, operands) = commands(words).find(|&(kind, _)| kind != Kind::Barrier as u64)?;
    (kind == Kind::Pass as u64 && operands.len() == PASS_OPERANDS).then_some(operands)
}

/// The operands of the pass `words` ends with, barriers after it aside.
fn last_pass(words: &[u64]) -> Option<&[u64]> {
    let (mut last, mut open) = (None, false);
    for (kind, operands) in commands(words) {
        if kind == Kind::Pass as u64 {
            (last, open) = ((operands.len() == PASS_OPERANDS).then_some(operands), true);
        } else if kind == Kind::EndPass as u64 {
            open = false;
        } else if !open && kind != Kind::Barrier as u64 {
            last = None;
        }
    }
    last
}

/// Whether the pass `next` begins with, if any, goes on with the pass
/// `last`: the targets are the same and it clears none (the bridge's
/// `bpx_same_targets`).
fn goes_on(last: &[u64], next: &[u64]) -> bool {
    let Some(next) = first_pass(next) else { return false };
    // Eight colours of five operands, depth and stencil of four: the texture, its place, its actions.
    let targets = (0..8).map(|k| 5 * k).chain([40, 44]);
    targets.into_iter().all(|at| last[at..at + 2] == next[at..at + 2] && !(next[at] != 0 && (next[at + 2] & 0xff) % 3 == 1)) && last[48..52] == next[48..52]
}

#[cfg(test)]
mod tests {
    use super::super::stream::{Attachment, Stream};
    use super::*;

    fn pass(s: &mut Stream, texture: u64, load: u8) {
        let target = Attachment { texture, load, ..Default::default() };
        s.pass(&[(target, [0.0; 4])], None, None, (0, 0), 1, 1);
        s.render_pipeline(3, 0);
        s.end_pass();
    }

    fn stream(record: impl FnOnce(&mut Stream)) -> Vec<u64> {
        let mut s = Stream::default();
        record(&mut s);
        s.sealed().to_vec()
    }

    #[test]
    fn a_pass_goes_on_over_a_cut_with_the_same_targets_and_no_clear() {
        let onto = |texture, load| stream(|s| pass(s, texture, load));
        let ends = |record: fn(&mut Stream)| {
            stream(|s| {
                s.fill(9, 0, 16, 0);
                pass(s, 8, 1);
                pass(s, 7, 1);
                record(s);
            })
        };
        let joins = |words: &[u64], next: &[u64]| last_pass(words).is_some_and(|last| goes_on(last, next));
        let words = ends(|_| {});
        assert!(joins(&words, &onto(7, 0)) && joins(&words, &onto(7, 2)));
        assert!(!joins(&words, &onto(7, 1)), "it clears");
        assert!(!joins(&words, &onto(8, 0)), "the one before the last");
        // Barriers between are nothing, all else is.
        assert!(joins(&ends(Stream::barrier), &stream(|s| (s.barrier(), pass(s, 7, 0)).1)));
        assert!(!joins(&ends(|s| s.fill(9, 0, 16, 1)), &onto(7, 0)));
        assert!(!joins(&words, &stream(|s| (s.fill(9, 0, 16, 1), pass(s, 7, 0)).1)));
        assert!(!joins(&[], &onto(7, 0)) && !joins(&words, &[]));
        assert_eq!(last_pass(&stream(|s| s.fill(9, 0, 16, 1))), None);
    }

    #[test]
    fn the_switch_and_its_halves() {
        let own = Some(" first_piece ");
        assert_eq!([how(false, own, own), how(false, None, None)], [How::Off; 2]);
        assert_eq!([how(true, None, None), how(true, Some("title"), Some("once")), how(true, own, None)], [How::On, How::On, How::Halves]);
        assert_eq!([how(true, Some("sync_ahead"), own), how(true, own, own)], [How::Second, How::Halves]);
        let acts = |how, frame| Worker::with(how).take_in(|| frame, 0).map(|taken| taken.acts);
        assert_eq!([acts(How::Off, 70), acts(How::On, 5)], [None, Some(true)]);
        assert_eq!([31, 63, 64, 127, 128].map(|frame| acts(How::Halves, frame).unwrap()), [false, false, true, true, false]);
        assert_eq!([31, 32, 63, 64, 96].map(|frame| acts(How::Second, frame).unwrap()), [false, true, true, false, true]);
    }

    /// Alone while the GPU has run all but uploads, joined while it is busy
    /// and where a pass goes on; what the line counts.
    #[test]
    fn a_piece_goes_alone_while_the_gpu_has_nothing_to_run() {
        let copy = stream(|s| s.fill(9, 0, 16, 1));
        let (drawn, more) = (stream(|s| pass(s, 7, 1)), stream(|s| pass(s, 7, 0)));
        let mut w = Worker::with(How::On);
        let mut first = w.take_in(|| 0, 0).unwrap();
        assert!(first.goes_alone(&copy, &copy));
        w.sent(Some(first), Some(4), 0);
        // Serial 4 runs: the next are joined. It ends before they are committed.
        let mut next = w.take_in(|| 0, 3).unwrap();
        assert!(!next.goes_alone(&copy, &copy));
        w.sent(Some(next), Some(6), 5);
        // (7 were uploads alone, of which the worker is not told: with 6 done the GPU counts as empty.)
        let mut pass_on = w.take_in(|| 0, 6).unwrap();
        assert!(!pass_on.goes_alone(&drawn, &more));
        assert!(pass_on.goes_alone(&[&drawn[..], &more].concat(), &copy));
        w.sent(Some(pass_on), Some(8), 6);
        let last = w.take_in(|| 0, 6);
        w.sent(last, Some(9), 6);
        // Sent, taken idle, alone, a pass went on, late, late with others joined.
        assert_eq!(w.counts, [[0; COUNTS], [4, 2, 2, 1, 1, 1]]);
    }

    /// What a command buffer more costs, by hand: `the_cost_of_a_cut --
    /// --ignored --nocapture` with the Metal bridge's variables, alone. Two
    /// small copies in one command buffer and in two, in turns: the worker's
    /// time to send them, and to the GPU's end of both.
    #[test]
    #[ignore = "a measurement"]
    fn the_cost_of_a_cut() {
        const TURNS: u32 = 2000;
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED the_cost_of_a_cut: needs the Metal bridge");
            return;
        };
        let bytes = 1u64 << 20;
        let buffer = m.new_buffer(bytes as usize).expect("a buffer");
        let one = stream(|s| s.fill(buffer.handle, 0, bytes, 7));
        let both = [&one[..], &[Stream::BARRIER_WORD], &one].concat();
        let mut took = [[Duration::ZERO; 2]; 2];
        for _ in 0..TURNS {
            for (cut, pieces) in [vec![&both], vec![&one, &one]].into_iter().enumerate() {
                let from = Instant::now();
                let last = pieces.into_iter().map(|words| m.submit_words(words).expect("submit")).last().unwrap();
                took[cut][0] += from.elapsed();
                m.wait(last, Duration::from_secs(2));
                took[cut][1] += from.elapsed();
            }
        }
        let [[one_sent, one_done], [two_sent, two_done]] = took.map(|t| t.map(|t| t / TURNS));
        println!("RAN the_cost_of_a_cut: one command buffer sent in {one_sent:?}, done in {one_done:?}; two {two_sent:?}, {two_done:?}");
    }
}
