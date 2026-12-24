//! mac (`VICTORY_HOLE_LISTS=1`, log only, off by default): what stands behind
//! each pause of the GPU over 1 ms.
//!
//! `VICTORY_METAL_CPU_TIMES` has a "gpu holes" line that says which part of a
//! submission's way a pause went to; most of them went to "nothing sent by
//! the title", and that is where it stops. This says of the command buffer a
//! pause ended with: which `ExecuteCommandLists` of the frame sent it (from 1
//! after each present); the list of that call that was closed last, with the
//! thread that wrote it, when it was begun and closed, and how much of that
//! time the thread had a processor; and since when work of the command buffer
//! had been with us already, held behind another queue (`crate::hold`), which
//! the other line counts as "nothing sent by the title".
//!
//! Here the times are taken: at a list's Reset and Close, and at its
//! `ExecuteCommandLists`. They go to the bridge with the submission
//! (`SubmitArgs`), which knows the GPU's times and writes the "gpu holes by
//! list" line every 5 s. Nothing waits, and no order changes. Neither
//! `VICTORY_METAL_CPU_TIMES` nor `VICTORY_METAL_FRAME_THREAD` is needed.
//!
//! A list the title records without a Reset (its first use) has no times and
//! is said as not known.

use std::cell::RefCell;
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
}

/// At a list's Reset; `None` without the switch.
pub(crate) fn began() -> Option<Began> {
    on().then(|| Began { at: Instant::now(), thread: this_thread(), cpu_ns: super::thread_cpu_ns() })
}

impl Began {
    /// At its Close.
    pub(crate) fn closed(self) -> Written {
        let thread = this_thread();
        let cpu_ns = match (self.cpu_ns, super::thread_cpu_ns()) {
            (Some(from), Some(to)) if thread == self.thread => to.saturating_sub(from),
            _ => 0,
        };
        Written { thread, began: self.at, closed: Instant::now(), cpu_ns }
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
    /// The one of its lists closed last.
    last: Option<Written>,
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
/// so: what its segments are to name, and the call is this thread's until the
/// second is dropped.
pub(crate) fn call(kind: u32, at: Instant, lists: impl Iterator<Item = Written>) -> (Arc<Call>, InCall) {
    let number = CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let call = Arc::new(Call { number, kind, at, pushed: Instant::now(), last: lists.max_by_key(|l| l.closed) });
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
    Some(Sent { by: *now.or(newest)?, by_value: now.is_none(), held, piece, segments, joined: 0 })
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
    pub(crate) fn words(&self, now: Instant) -> [u64; 8] {
        let ago = |at: Instant| (now.saturating_duration_since(at).as_nanos() as u64).max(1);
        let list = self.by.last;
        [
            u64::from(self.by.number) | u64::from(self.by.kind) << 32 | u64::from(self.by_value) << 40,
            ago(self.by.at),
            list.map_or(0, |l| u64::from(l.thread)),
            list.map_or(0, |l| ago(l.began)),
            list.map_or(0, |l| ago(l.closed)),
            list.map_or(0, |l| l.cpu_ns),
            self.held.map_or(0, ago),
            u64::from(self.piece.min(0xffff)) | u64::from(self.joined.min(0xffff)) << 16 | u64::from(self.segments) << 32,
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    fn call_at(base: Instant, number: u32, ms: u64, last: Option<Written>) -> Call {
        Call { number, kind: 0, at: at(base, ms), pushed: at(base, ms + 1), last }
    }

    /// The call a thread is in is what sent a command buffer, whatever its
    /// segments are of; those of other calls were held since they were queued.
    #[test]
    fn a_command_buffer_is_of_the_call_that_let_it_go() {
        let base = Instant::now();
        let (first, second, third) = (call_at(base, 1, 0, None), call_at(base, 2, 10, None), call_at(base, 3, 20, None));
        let own = Sent { by: third, by_value: false, held: None, piece: 0, segments: 1, joined: 0 };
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
        let list = Written { thread: 77, began: at(base, 2), closed: at(base, 8), cpu_ns: 5_000_000 };
        let ms = |n: u64| n * 1_000_000;
        let sent = Sent { by: call_at(base, 5, 10, Some(list)), by_value: true, held: Some(at(base, 11)), piece: 1, segments: 48, joined: 3 };
        assert_eq!(sent.words(at(base, 12)), [5 | 1 << 40, ms(2), 77, ms(10), ms(4), ms(5), ms(1), 1 | 3 << 16 | 48 << 32]);
        let bare = Sent { by: call_at(base, 5, 10, None), by_value: false, held: None, piece: 0, segments: 1, joined: 0 };
        assert_eq!(bare.words(at(base, 10)), [5, 1, 0, 0, 0, 0, 0, 1 << 32]);
    }

    /// A call names the list of its closed last, and its thread is in it only
    /// until it ends.
    #[test]
    fn a_call_names_the_list_closed_last() {
        let base = Instant::now();
        let list = |thread, closed| Written { thread, began: base, closed: at(base, closed), cpu_ns: 0 };
        let (call, inside) = super::call(2, base, [list(1, 5), list(2, 9), list(3, 7)].into_iter());
        assert_eq!((call.last.map(|l| l.thread), call.kind), (Some(2), 2));
        assert_eq!(sent(0, [&call].into_iter()).map(|s| (s.by_value, s.held)), Some((false, None)));
        drop(inside);
        assert_eq!(sent(0, [&call].into_iter()).map(|s| (s.by_value, s.held)), Some((true, Some(call.pushed))));
    }

    /// Pauses of known parts, for the bridge's line, by hand: `known_pauses
    /// -- --ignored --nocapture` with `VICTORY_HOLE_LISTS=1` and the bridge's
    /// variables, alone. In turns, for 6 s: a list written for 4 ms with a
    /// processor (call 1) or asleep (call 2), closed 2 ms before its call,
    /// then 1 ms of ours. The line is to say 4 ms of writing each, of it with
    /// a processor 4 for call 1 and next to 0 for call 2, 2 closed, 1 in our
    /// call. Of call 1 every other command buffer is said to be uploads, of
    /// call 2 a later piece, and those between to have one joined.
    #[test]
    #[ignore = "a measurement, read by eye"]
    fn known_pauses() {
        let Some(m) = crate::metal::metal().filter(|_| on()) else {
            println!("SKIPPED known_pauses: needs VICTORY_HOLE_LISTS=1 and the Metal bridge");
            return;
        };
        let (bytes, mut turns) = (32u64 << 20, 0u32);
        let buffer = m.new_buffer(bytes as usize).expect("a buffer");
        let work = |sent| {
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
                let began = began().expect("the switch is on");
                if asleep {
                    std::thread::sleep(Duration::from_millis(4));
                } else {
                    while began.at.elapsed() < Duration::from_millis(4) {
                        std::hint::spin_loop();
                    }
                }
                let written = began.closed();
                std::thread::sleep(Duration::from_millis(2));
                let (call, _in) = super::call(0, Instant::now(), [written].into_iter());
                std::thread::sleep(Duration::from_millis(1));
                let every_other = turns.is_multiple_of(2);
                let mut says = sent(u32::from(asleep && every_other), [&call].into_iter().take(usize::from(asleep || every_other)));
                if let Some(says) = says.as_mut().filter(|_| asleep && !every_other) {
                    says.join(Some(*says));
                }
                work(says);
            }
            turns += 1;
        }
        println!("RAN known_pauses: {turns} turns of 2 command buffers");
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
            last = Some(Began { at: Instant::now(), thread: this_thread(), cpu_ns: crate::metal::thread_cpu_ns() }.closed());
        }
        let list = from.elapsed() / N;
        let written = last.unwrap();
        let from = Instant::now();
        for _ in 0..N {
            let (call, _in) = super::call(0, from, std::iter::repeat_n(written, 10));
            std::hint::black_box(sent(0, std::iter::repeat_n(&call, 10)).map(|s| s.words(Instant::now())));
        }
        println!("RAN the_cost_of_the_times: a list {list:?}, a call of 10 lists {:?}, processor time known {}", from.elapsed() / N, crate::metal::thread_cpu_ns().is_some());
    }
}
