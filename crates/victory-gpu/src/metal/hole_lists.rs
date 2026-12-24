//! mac (`VICTORY_HOLE_LISTS=1`, log only, off by default): what stands behind
//! each pause of the GPU over 1 ms.
//!
//! `VICTORY_METAL_CPU_TIMES` has a "gpu holes" line that says which part of a
//! submission's way a pause went to; most of them went to "nothing sent by
//! the title", and that is where it stops. This says of the command buffer a
//! pause ended with: which `ExecuteCommandLists` of the frame sent it (from 1
//! after each present); of the lists of that call written by other threads
//! than the calling one the one closed last, with its thread, when it was
//! begun and closed, and how much of that time the thread had a processor;
//! and since when work of the command buffer had been with us already, held
//! behind another queue (`crate::hold`), which the other line counts as
//! "nothing sent by the title".
//!
//! (The calling thread nearly always closes a small list of its own right
//! before the call: of all the lists the last closed was that one, and what
//! the recording threads did went unseen, 24 December. It is said beside the
//! longest pauses alone.) The last closed is not known to be the one the
//! title waited for. A call with no list of another thread is a part of its
//! own, and lists of earlier calls do not stand in for one.
//!
//! When the list was ready and the calling thread late, was it the title's
//! code, or ours? For that the thread's time since its call before in our
//! functions of [`Ours`] is summed, and in those alone: the rest is not
//! surely the title's.
//!
//! Here the times are taken: at a list's Reset and Close, and at its
//! `ExecuteCommandLists`. They go to the bridge with the submission
//! (`SubmitArgs`), which knows the GPU's times and writes the "gpu holes by
//! list" line every 5 s. Nothing waits, and no order changes. Neither
//! `VICTORY_METAL_CPU_TIMES` nor `VICTORY_METAL_FRAME_THREAD` is needed.
//!
//! A list the title records without a Reset (its first use) has no times and
//! is said as not known.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// The switch, read once.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_HOLE_LISTS").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("VICTORY_HOLE_LISTS=1: the lists behind the GPU's pauses over 1 ms, every 5 s (log only)");
        }
        on
    })
}

/// A list's Reset, on the thread that called it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Began {
    at: Instant,
    thread: u32,
    cpu_ns: Option<u64>,
    /// The thread's Close before.
    after: Option<Instant>,
}

thread_local! {
    /// When this thread last closed a list.
    static CLOSED: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn this_thread() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

/// A list as it was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Written {
    /// The thread that closed it.
    pub(crate) thread: u32,
    pub(crate) began: Instant,
    pub(crate) closed: Instant,
    /// Its processor time between the two (0: not known, as for a list that
    /// another thread had begun).
    pub(crate) cpu_ns: u64,
    /// The Close before of the thread that began it: up to there that thread
    /// wrote its earlier lists, in our recording too.
    pub(crate) after: Option<Instant>,
}

/// At a list's Reset; `None` without the switch.
pub(crate) fn began() -> Option<Began> {
    on().then(Began::now)
}

impl Began {
    fn now() -> Began {
        Began { at: Instant::now(), thread: this_thread(), cpu_ns: super::thread_cpu_ns(), after: CLOSED.get() }
    }

    /// At its Close.
    pub(crate) fn closed(self) -> Written {
        let thread = this_thread();
        let cpu_ns = match (self.cpu_ns, super::thread_cpu_ns()) {
            (Some(from), Some(to)) if thread == self.thread => to.saturating_sub(from),
            _ => 0,
        };
        let closed = Instant::now();
        CLOSED.set(Some(closed));
        Written { thread, began: self.at, closed, cpu_ns, after: self.after }
    }
}

/// An `ExecuteCommandLists`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Call {
    /// Its number after the last present, from 1.
    number: u32,
    /// Its queue's type (0 graphics, 2 compute, 3 copy).
    kind: u32,
    /// When the title called.
    at: Instant,
    /// About when its segments were queued behind their waits (before the
    /// uploads of its textures).
    pushed: Instant,
    /// Of its lists by other threads the one closed last, and of the calling
    /// thread's own.
    other: Option<Written>,
    own: Option<Written>,
    /// How many lists it had by others, of its own and with no times.
    lists: [u32; 3],
    /// The calling thread, and its call before this one.
    thread: u32,
    before: Option<Instant>,
    /// Its time between the two in our functions (ns, by [`Ours`]).
    ours: [u64; 4],
}

/// Our functions whose time on a thread is counted between its calls (the
/// bridge's line has them in this order).
#[derive(Clone, Copy)]
pub(crate) enum Ours {
    Close,
    Present,
    /// A queue's Signal and Wait.
    Queue,
    /// The title's patched fence waits (`victory_loader::amd`).
    Fence,
}

thread_local! {
    /// This thread's time in our functions since its last call, the count of
    /// its fence waits at that call, and that call.
    static OURS: Cell<[u64; 4]> = const { Cell::new([0; 4]) };
    static FENCE: Cell<u64> = const { Cell::new(0) };
    static BEFORE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// The calling thread is in a function of ours until this goes.
pub(crate) struct Inside(Option<(Ours, Instant)>);

pub(crate) fn inside(what: Ours) -> Inside {
    Inside(on().then(|| (what, Instant::now())))
}

impl Drop for Inside {
    fn drop(&mut self) {
        if let Some((what, since)) = self.0 {
            let mut ours = OURS.get();
            ours[what as usize] += since.elapsed().as_nanos() as u64;
            OURS.set(ours);
        }
    }
}

static CALLS: AtomicU32 = AtomicU32::new(0);

/// A present: the calls after it are counted from 1.
pub(crate) fn presented() {
    if on() {
        CALLS.store(0, Ordering::Relaxed);
    }
}

thread_local! {
    /// The call this thread is in, from before its textures' uploads.
    static CURRENT: RefCell<Option<Arc<Call>>> = const { RefCell::new(None) };
}

/// The calling thread is in no call any more, when it goes.
pub(crate) struct InCall;

impl Drop for InCall {
    fn drop(&mut self) {
        CURRENT.set(None);
    }
}

/// A call that began at `at` on a queue of type `kind`, with `lists` written
/// so (`None`: not known): what its segments are to name, and the call is
/// this thread's until the second is dropped.
pub(crate) fn call(kind: u32, at: Instant, lists: impl Iterator<Item = Option<Written>>) -> (Arc<Call>, InCall) {
    let number = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let thread = this_thread();
    let (mut last, mut counts) = ([None::<Written>; 2], [0; 3]);
    for list in lists {
        let Some(list) = list else {
            counts[2] += 1;
            continue;
        };
        let own = usize::from(list.thread == thread);
        counts[own] += 1;
        if last[own].is_none_or(|l| l.closed <= list.closed) {
            last[own] = Some(list);
        }
    }
    let fence = super::frame_thread::waits(thread);
    let mut ours = OURS.take();
    ours[Ours::Fence as usize] = fence.saturating_sub(FENCE.replace(fence));
    let before = BEFORE.replace(Some(at));
    if before.is_none() {
        ours = [0; 4];
    }
    let call = Arc::new(Call { number, kind, at, pushed: Instant::now(), other: last[0], own: last[1], lists: counts, thread, before, ours });
    CURRENT.set(Some(call.clone()));
    (call, InCall)
}

/// What a command buffer says of itself to the bridge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sent {
    /// The call it was sent by: the one the thread is in, else (a value came
    /// that its segments waited for) the last that brought a segment of it.
    by: Call,
    /// Not sent in a call.
    by_value: bool,
    /// Since when a segment of it, of another call, had been held.
    held: Option<Instant>,
    /// Which piece of what went at once it is (from 0; `metal::queue` cuts
    /// it into command buffers), and its segments; none: the uploads of the
    /// textures the call's lists read, gone before them on their own.
    piece: u32,
    segments: u32,
    /// Pieces after it that the submit worker joined to it.
    joined: u32,
    /// The half, or pair of halves, the submit worker took it in
    /// ([`crate::ab_frames::half`]; 0: no halves).
    pub(crate) half: u32,
}

/// [`Sent`] of a command buffer, the `piece`th of what went at once, with
/// segments of `calls`.
pub(crate) fn sent<'a>(piece: u32, calls: impl Iterator<Item = &'a Arc<Call>>) -> Option<Sent> {
    CURRENT.with_borrow(|now| sent_in(now.as_deref(), piece, calls.map(|c| &**c)))
}

fn sent_in<'a>(now: Option<&Call>, piece: u32, calls: impl Iterator<Item = &'a Call>) -> Option<Sent> {
    let (mut held, mut newest, mut segments) = (None::<Instant>, None::<&Call>, 0);
    for call in calls {
        segments += 1;
        if now != Some(call) {
            held = Some(held.map_or(call.pushed, |h| h.min(call.pushed)));
        }
        if newest.is_none_or(|n| call.at > n.at) {
            newest = Some(call);
        }
    }
    Some(Sent { by: *now.or(newest)?, by_value: now.is_none(), held, piece, segments, joined: 0, half: 0 })
}

/// When uploads go to the submit worker by themselves, in the calling
/// thread's call; nothing without the switch.
pub(crate) fn uploads() -> super::queue::Since {
    if !on() {
        return Default::default();
    }
    super::queue::Since { prepared: None, queued: Some(Instant::now()), sent: sent(0, std::iter::empty()) }
}

impl Sent {
    /// The submit worker joined the piece `next` to this one, which stays
    /// what the command buffer is known by.
    pub(crate) fn join(&mut self, next: Option<Sent>) {
        self.joined += 1;
        self.segments += next.map_or(0, |n| n.segments);
    }

    /// The bridge's words ([`super::bridge::SubmitArgs`]), at this moment: 0
    /// is what is not known.
    pub(crate) fn words(&self, now: Instant) -> [u64; WORDS] {
        let ago = |at: Instant| (now.saturating_duration_since(at).as_nanos() as u64).max(1);
        let (list, own) = (self.by.other, self.by.own);
        // (16 bits each, in 10 us, begun ones whole: up to 655 ms.)
        let ours = self.by.ours.iter().rev().fold(0, |all, ns| all << 16 | ns.div_ceil(10_000).min(0xffff));
        let [others, owns, unknown] = self.by.lists.map(|n| u64::from(n.min(0xffff)));
        [
            u64::from(self.by.number) | u64::from(self.by.kind) << 32 | u64::from(self.by_value) << 40 | u64::from(self.half) << 41,
            ago(self.by.at),
            list.map_or(0, |l| u64::from(l.thread)),
            list.map_or(0, |l| ago(l.began)),
            list.map_or(0, |l| ago(l.closed)),
            list.map_or(0, |l| l.cpu_ns),
            self.held.map_or(0, ago),
            u64::from(self.piece.min(0xffff)) | u64::from(self.joined.min(0xffff)) << 16 | u64::from(self.segments) << 32,
            others | owns << 16 | unknown << 32,
            self.by.before.map_or(0, ago),
            ours,
            u64::from(self.by.thread),
            own.map_or(0, |l| ago(l.began)),
            own.map_or(0, |l| ago(l.closed)),
            own.map_or(0, |l| l.cpu_ns),
            list.and_then(|l| l.after).map_or(0, ago),
        ]
    }
}

/// How many words [`Sent::words`] are (`hole` of the bridge's `submit_args`).
pub(crate) const WORDS: usize = 16;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn call_at(base: Instant, number: u32, ms: u64, other: Option<Written>) -> Call {
        let lists = [u32::from(other.is_some()), 0, 0];
        Call { number, kind: 0, at: at(base, ms), pushed: at(base, ms + 1), other, own: None, lists, thread: 7, before: None, ours: [0; 4] }
    }

    /// The call a thread is in is what sent a command buffer, whatever its
    /// segments are of; those of other calls were held since they were queued.
    #[test]
    fn a_command_buffer_is_of_the_call_that_let_it_go() {
        let base = Instant::now();
        let (first, second, third) = (call_at(base, 1, 0, None), call_at(base, 2, 10, None), call_at(base, 3, 20, None));
        let own = Sent { by: third, by_value: false, held: None, piece: 0, segments: 1, joined: 0, half: 0 };
        assert_eq!(sent_in(Some(&third), 0, [&third].into_iter()), Some(own));
        let mixed = Sent { held: Some(at(base, 1)), piece: 2, segments: 3, ..own };
        assert_eq!(sent_in(Some(&third), 2, [&second, &first, &third].into_iter()), Some(mixed));
        // Let go by a value that came: of its own calls the last.
        assert_eq!(
            sent_in(None, 0, [&second, &first].into_iter()),
            Some(Sent { by: second, by_value: true, held: Some(at(base, 1)), segments: 2, ..own })
        );
        assert_eq!(sent_in(None, 0, std::iter::empty()), None);
        // Uploads alone: of the call that brought them, with no segment.
        assert_eq!(sent_in(Some(&third), 0, std::iter::empty()), Some(Sent { segments: 0, ..own }));
        // Joined by the submit worker: the first piece's, with the segments of all.
        let mut joined = own;
        joined.join(Some(mixed));
        joined.join(None);
        assert_eq!(joined, Sent { segments: 4, joined: 2, ..own });
    }

    #[test]
    fn the_words_are_times_before_now_and_0_is_not_known() {
        let base = Instant::now();
        let list = Written { thread: 77, began: at(base, 2), closed: at(base, 8), cpu_ns: 5_000_000, after: Some(base) };
        let ms = |n: u64| n * 1_000_000;
        let sent = Sent { by: call_at(base, 5, 10, Some(list)), by_value: true, held: Some(at(base, 11)), piece: 1, segments: 48, joined: 3, half: 2 };
        let first = [5 | 1 << 40 | 2 << 41,ms(2), 77, ms(10), ms(4), ms(5), ms(1), 1 | 3 << 16 | 48 << 32];
        assert_eq!(sent.words(at(base, 12)), [&first[..], &[1, 0, 0, 7, 0, 0, 0, ms(12)]].concat()[..]);
        let bare = Sent { by: call_at(base, 5, 10, None), by_value: false, held: None, piece: 0, segments: 1, joined: 0, half: 0 };
        assert_eq!(bare.words(at(base, 10)), [5, 1, 0, 0, 0, 0, 0, 1 << 32, 0, 0, 0, 7, 0, 0, 0, 0]);
        // With the thread's own last list, its call before and its time in ours: a Close of 10 us, a present
        // of 25, no Signal or Wait, and more in fence waits than there is room for.
        let own = Written { thread: 7, began: at(base, 7), closed: at(base, 9), cpu_ns: 1_000_000, after: None };
        let by = Call { own: Some(own), lists: [2, 3, 4], before: Some(at(base, 1)), ours: [10_000, 25_000, 0, ms(700)], ..sent.by };
        let rest = [2 | 3 << 16 | 4 << 32, ms(11), 1 | 3 << 16 | 0xffff << 48, 7, ms(5), ms(3), ms(1), ms(12)];
        assert_eq!(Sent { by, ..sent }.words(at(base, 12)), [&first[..], &rest].concat()[..]);
    }

    /// A call names the last closed of the lists other threads wrote, the
    /// calling thread's own beside it, and its thread is in it only until it
    /// ends. Lists of the call before do not stand in for one it has not.
    #[test]
    fn a_call_names_the_other_threads_list_closed_last() {
        let (base, me) = (Instant::now(), this_thread());
        // (With one test thread the tests may share it.)
        BEFORE.set(None);
        OURS.set([0; 4]);
        // (No thread has an odd id.)
        let list = |thread, closed| Some(Written { thread, began: base, closed: at(base, closed), cpu_ns: 0, after: None });
        let (call, inside) = super::call(2, base, [list(1, 5), list(3, 9), list(5, 7), list(me, 12), None, list(me, 11)].into_iter());
        assert_eq!((call.other, call.own, call.lists), (list(3, 9), list(me, 12), [3, 2, 1]));
        assert_eq!((call.kind, call.thread, call.before), (2, me, None));
        assert_eq!(sent(0, [&call].into_iter()).map(|s| (s.by_value, s.held)), Some((false, None)));
        drop(inside);
        assert_eq!(sent(0, [&call].into_iter()).map(|s| (s.by_value, s.held)), Some((true, Some(call.pushed))));
        // The time in ours since that call goes to the next, once.
        drop(Inside(Some((Ours::Queue, base))));
        let (next, _in) = super::call(0, at(base, 20), [list(me, 15)].into_iter());
        assert_eq!((next.other, next.own, next.lists, next.before), (None, list(me, 15), [0, 1, 0], Some(base)));
        assert!(next.ours[Ours::Queue as usize] > 0 && next.ours[Ours::Close as usize] == 0, "{:?}", next.ours);
        let (third, _in) = super::call(0, at(base, 30), std::iter::empty());
        assert_eq!((third.other, third.lists, third.before, third.ours), (None, [0; 3], Some(at(base, 20)), [0; 4]));
    }

    /// A list says when its thread closed the one before it.
    #[test]
    fn a_list_knows_the_close_before_it() {
        CLOSED.set(None);
        let first = Began::now().closed();
        let second = Began::now().closed();
        assert_eq!((first.after, second.after), (None, Some(first.closed)));
        assert!(second.after.is_some_and(|after| after <= second.began));
        // Another thread's Close is none of this one's.
        std::thread::spawn(|| Began::now().closed()).join().expect("the other thread");
        assert_eq!(Began::now().after, Some(second.closed));
    }

    /// Pauses of known parts, for the bridge's line, by hand: `known_pauses
    /// -- --ignored --nocapture` with `VICTORY_HOLE_LISTS=1` and the bridge's
    /// variables, alone. In turns, for 6 s: a list written by another thread
    /// for 4 ms with a processor (call 1) or asleep (call 2), closed 2 ms
    /// before its call, then 1 ms of ours. The line is to say 4 ms of writing
    /// each, of it with a processor 4 for call 1 and next to 0 for call 2, 2
    /// closed, 1 in our call; and 3 ms not begun, for 2 of them its writer
    /// between two lists, for 1 before. The calling thread's own list, closed right
    /// before the call, is to show in the longest pauses alone. Of the 2 ms
    /// before call 2, 1 is in our Close. Call 3 has no list of another thread
    /// for 3 ms, 2 of them in our Close; call 4 has one closed before call 3,
    /// for 3 ms. Of call 1 every other command buffer is said to be uploads,
    /// of call 2 a later piece, and those between to have one joined.
    #[test]
    #[ignore = "a measurement, read by eye"]
    fn known_pauses() {
        let Some(m) = crate::metal::metal().filter(|_| on()) else {
            println!("SKIPPED known_pauses: needs VICTORY_HOLE_LISTS=1 and the Metal bridge");
            return;
        };
        let (bytes, mut turns) = (32u64 << 20, 0u32);
        let buffer = m.new_buffer(bytes as usize).expect("a buffer");
        // (In a run with halves the turns are of each pair in order; no frame passes here.)
        let work = |mut sent: Option<Sent>, turn: u32| {
            if let Some(sent) = sent.as_mut().filter(|_| crate::ab_frames::half() != 0) {
                sent.half = 2 + turn % 4;
            }
            let mut s = crate::metal::Stream::default();
            s.fill(buffer.handle, 0, bytes, 7);
            let since = crate::metal::queue::Since { prepared: None, queued: Some(Instant::now()), sent };
            let serial = m.submit_words_since(s.sealed(), since).expect("submit");
            m.wait(serial, Duration::from_secs(2));
        };
        let from = Instant::now();
        while from.elapsed() < Duration::from_secs(6) {
            presented();
            for asleep in [false, true] {
                let write = || {
                    // (A list before it, written for 1 ms, and 2 ms between the two.)
                    let earlier = Began::now();
                    std::thread::sleep(Duration::from_millis(1));
                    earlier.closed();
                    std::thread::sleep(Duration::from_millis(2));
                    let began = Began::now();
                    if asleep {
                        std::thread::sleep(Duration::from_millis(4));
                    } else {
                        while began.at.elapsed() < Duration::from_millis(4) {
                            std::hint::spin_loop();
                        }
                    }
                    began.closed()
                };
                let written = std::thread::scope(|s| s.spawn(write).join()).expect("the other thread");
                std::thread::sleep(Duration::from_millis(1));
                {
                    let _ours = asleep.then(|| inside(Ours::Close));
                    std::thread::sleep(Duration::from_millis(1));
                }
                let own = began().map(Began::closed);
                let (call, _in) = super::call(0, Instant::now(), [Some(written), own].into_iter());
                std::thread::sleep(Duration::from_millis(1));
                let every_other = turns.is_multiple_of(2);
                let mut says = sent(u32::from(asleep && every_other), [&call].into_iter().take(usize::from(asleep || every_other)));
                if let Some(says) = says.as_mut().filter(|_| asleep && !every_other) {
                    says.join(Some(*says));
                }
                work(says, turns);
            }
            let early = std::thread::scope(|s| s.spawn(|| began().map(Began::closed)).join()).expect("the other thread");
            for lists in [[None, began().map(Began::closed)], [early, None]] {
                std::thread::sleep(Duration::from_millis(1));
                {
                    let _ours = lists[0].is_none().then(|| inside(Ours::Close));
                    std::thread::sleep(Duration::from_millis(2));
                }
                let (call, _in) = super::call(0, Instant::now(), lists.into_iter().flatten().map(Some));
                work(sent(0, [&call].into_iter()), turns);
            }
            turns += 1;
        }
        println!("RAN known_pauses: {turns} turns of 4 command buffers");
    }

    /// What the switch costs a list (its Reset and Close) and a call of 10
    /// lists: by hand, `the_cost_of_the_times -- --ignored --nocapture`, with
    /// the Metal bridge's variables.
    #[test]
    #[ignore = "a measurement"]
    fn the_cost_of_the_times() {
        const N: u32 = 20_000;
        let from = Instant::now();
        let mut last = None;
        for _ in 0..N {
            last = Some(Began::now().closed());
        }
        let list = from.elapsed() / N;
        let written = last.unwrap();
        let from = Instant::now();
        for _ in 0..N {
            let (call, _in) = super::call(0, from, std::iter::repeat_n(Some(written), 10));
            std::hint::black_box(sent(0, std::iter::repeat_n(&call, 10)).map(|s| s.words(Instant::now())));
        }
        println!("RAN the_cost_of_the_times: a list {list:?}, a call of 10 lists {:?}, processor time known {}", from.elapsed() / N, crate::metal::thread_cpu_ns().is_some());
    }
}
