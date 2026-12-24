//! mac: the title's queues on Metal (`VICTORY_GPU=metal`).
//!
//! What the title submits is held per queue in order, behind the memory
//! values its segments wait for (`crate::hold`, as on the D3D12 path).
//! What may run is submitted to the one Metal queue at once, a command
//! buffer per segment, with no CPU wait: the title's work runs while it
//! records the next. Each submission owes, once the GPU has run it, its
//! segments' bottom-of-pipe writes and query values, and the fence Signals
//! queued behind it; a thread of ours waits for each serial in turn and pays
//! what it owes, then runs what that let run ([`completion`]). Every
//! submission goes to the same Metal queue, so a serial is run after every
//! smaller one: a Signal behind anything submitted is owed at the last
//! serial submitted.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::hold::{Held, Item, World};
use crate::list::metal::Segment;
use crate::object::This;
use crate::queue::Written;
use super::unpaid::Met;

/// What a serial owes once the GPU has run it.
#[derive(Default)]
struct Owed {
    serial: u64,
    writes: Vec<(u64, Written, usize)>,
    signals: Vec<(usize, u64)>,
    /// IDs in [`PENDING`] cleared once `pay` has written `writes` and `signals`.
    pending_ids: Vec<u64>,
    /// The segments, kept until then (their streams' argument bytes and
    /// textures).
    segments: Vec<Arc<Segment>>,
    /// Wraps resolved anew at submission time, pinned until the GPU finishes.
    pins: super::memory::Pins,
    /// Staging memory of texture uploads.
    staging: Vec<super::texture::Staging>,
    since: Since,
}

/// When work of the title's was on its way (log only, the bridge's "gpu
/// holes"): its `ExecuteCommandLists` began (none: it waited for a value, and
/// went when that came), and it was queued for the submit worker.
#[derive(Clone, Copy, Default)]
pub(crate) struct Since {
    pub(crate) prepared: Option<std::time::Instant>,
    pub(crate) queued: Option<std::time::Instant>,
    /// mac (`VICTORY_HOLE_LISTS=1`, else `None`): the call and the list
    /// behind it.
    pub(crate) sent: Option<super::hole_lists::Sent>,
}

thread_local! {
    /// When this thread's `ExecuteCommandLists` began, while it runs.
    static EXECUTING: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// [`EXECUTING`] until it is dropped.
struct Executing;

impl Executing {
    fn now() -> Executing {
        EXECUTING.set(Some(std::time::Instant::now()));
        Executing
    }
}

impl Drop for Executing {
    fn drop(&mut self) {
        EXECUTING.set(None);
    }
}

/// Bottom-of-pipe writes and fence signals already submitted to Metal's single
/// FIFO command queue but not yet paid to CPU memory / `crate::fence`.
/// Visible only to `pump()`'s GPU-to-GPU dependency checks so dependent work
/// streams onto the GPU without waiting for a CPU completion round-trip.
struct PendingEntry {
    id: u64,
    writes: Vec<(u64, Written, usize)>,
    /// Title memory its copies are to write (`Segment::copies_to`).
    copies: Vec<(usize, usize)>,
    signals: Vec<(usize, u64)>,
}

impl PendingEntry {
    fn writes_memory(&self) -> bool {
        !self.writes.is_empty() || !self.copies.is_empty()
    }

    /// Its writes to `[lo, hi)`.
    fn meets(&self, lo: usize, hi: usize) -> Met {
        let meets = |from: usize, to: usize| from < hi && lo < to;
        Met {
            marks: self.writes.iter().filter(|&&(at, _, n)| meets(at as usize, at as usize + n)).count() as u64,
            copies: self.copies.iter().filter(|&&(from, to)| meets(from, to)).count() as u64,
        }
    }
}

static NEXT_PENDING_ID: AtomicU64 = AtomicU64::new(1);
static PENDING: Mutex<VecDeque<PendingEntry>> = Mutex::new(VecDeque::new());
/// Entries of [`PENDING`] that are to write title memory; and told, with its
/// lock, when one of them goes.
static UNPAID: AtomicU64 = AtomicU64::new(0);
static UNPAID_LESS: Condvar = Condvar::new();

fn record_pending(writes: Vec<(u64, Written, usize)>, signals: Vec<(usize, u64)>) -> u64 {
    record_pending_with(writes, Vec::new(), signals)
}

fn record_pending_with(writes: Vec<(u64, Written, usize)>, copies: Vec<(usize, usize)>, signals: Vec<(usize, u64)>) -> u64 {
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    // (With the lock held: a later one has a greater id.)
    let id = NEXT_PENDING_ID.fetch_add(1, Ordering::Relaxed);
    let entry = PendingEntry { id, writes, copies, signals };
    UNPAID.fetch_add(u64::from(entry.writes_memory()), Ordering::Release);
    p.push_back(entry);
    id
}

/// Our writes still to come to memory being unmapped ([`unpaid_to`]).
#[must_use]
pub(super) struct Unpaid {
    lo: usize,
    hi: usize,
    /// The last entry there was: later ones are the memory's after it.
    last: u64,
}

/// Whether anything of ours is still to write title memory.
pub(super) fn any_unpaid() -> bool {
    UNPAID.load(Ordering::Acquire) != 0
}

/// Those to `[lo, hi)`, which the title unmaps, if they are to be waited for
/// (`super::unpaid`). Asked with `BUILDING` held alone, waited for without.
pub(super) fn unpaid_to(lo: usize, hi: usize) -> Option<Unpaid> {
    if !any_unpaid() {
        super::unpaid::looked(Met::default());
        return None;
    }
    let (met, last) = {
        let p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let met = p.iter().map(|e| e.meets(lo, hi)).fold(Met::default(), |a, b| Met { marks: a.marks + b.marks, copies: a.copies + b.copies });
        (met, p.back().map_or(0, |e| e.id))
    };
    super::unpaid::looked(met).then_some(Unpaid { lo, hi, last })
}

impl Unpaid {
    /// Returns once they are made, or after `super::unpaid::MOST`.
    pub(super) fn wait(self) {
        let started = Instant::now();
        let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
        let left = |p: &VecDeque<PendingEntry>| p.iter().any(|e| e.id <= self.last && e.meets(self.lo, self.hi) != Met::default());
        let mut paid = true;
        while left(&p) {
            let Some(more) = super::unpaid::MOST.checked_sub(started.elapsed()).filter(|d| !d.is_zero()) else {
                paid = false;
                break;
            };
            p = UNPAID_LESS.wait_timeout(p, more).unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(p);
        super::unpaid::waited(started, paid);
    }
}

fn finish_pending(ids: &[u64]) {
    if ids.is_empty() {
        return;
    }
    let mut p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    let before = p.iter().filter(|e| e.writes_memory()).count();
    p.retain(|e| !ids.contains(&e.id));
    let gone = before - p.iter().filter(|e| e.writes_memory()).count();
    if gone > 0 {
        UNPAID.fetch_sub(gone as u64, Ordering::Release);
        UNPAID_LESS.notify_all();
    }
}

fn pending_leaves_check(wait: &crate::hold::ValueWait) -> Option<Option<bool>> {
    let p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    for e in p.iter().rev() {
        if let Some(&(at, what, bytes)) = e.writes.iter().rev().find(|&&(at, _, n)| wait.reads(at, n as u64)) {
            return Some(match what {
                Written::Value(v) if at == wait.address && bytes >= usize::from(wait.bytes) => wait.holds_for(v),
                _ => None,
            });
        }
    }
    None
}

fn pending_fence_value(f: usize) -> u64 {
    let mut v = crate::fence::value(f as This);
    let p = PENDING.lock().unwrap_or_else(|e| e.into_inner());
    for e in p.iter() {
        for &(pf, pv) in &e.signals {
            if pf == f && pv > v {
                v = pv;
            }
        }
    }
    v
}

struct State {
    /// The frame whose viewed textures were brought up to date.
    refreshed: u64,
    held: Held<Arc<Segment>>,
}

/// Jobs handed from `execute` / `pump` / `upload_viewed` / `signal` to the
/// dedicated Metal submit worker in strict FIFO submission order.
enum SubmitJob {
    Batch {
        seq: u64,
        words: Vec<u64>,
        keep_bytes: Vec<Vec<u128>>,
        owed: Owed,
    },
    Uploads {
        seq: u64,
        stream: super::Stream,
        staging: Vec<super::texture::Staging>,
        /// mac (`VICTORY_HOLE_LISTS=1`, else nothing): the call that brought
        /// them ([`super::hole_lists::uploads`]).
        since: Since,
    },
    Signal {
        fence: usize,
        value: u64,
        pending_id: u64,
    },
    Present {
        frame: u64,
        size: Option<(u32, u32)>,
        texture: Option<Arc<super::texture::MetalTexture>>,
        pq: bool,
        overlay: Option<Arc<super::texture::MetalTexture>>,
    },
    Sync(Arc<(Mutex<bool>, Condvar)>),
}

/// Lock-free submission token tracking so deferred unmaps (`memory::unwrap_deferred`)
/// capture an exact FIFO ordering token without stalling on `flush_submits()`.
static ENQUEUED_SEQ: AtomicU64 = AtomicU64::new(0);
static COMMITTED_SEQ: AtomicU64 = AtomicU64::new(0);
static FINISHED_SEQ: AtomicU64 = AtomicU64::new(0);
static COMMITTED_MAP: Mutex<VecDeque<(u64, u64)>> = Mutex::new(VecDeque::new());

fn record_committed_token(seq: u64, serial: u64) {
    if seq == 0 {
        return;
    }
    COMMITTED_MAP.lock().unwrap_or_else(|e| e.into_inner()).push_back((seq, serial));
    COMMITTED_SEQ.fetch_max(seq, Ordering::Release);
}

/// Advances [`FINISHED_SEQ`] for all committed submission tokens whose Metal
/// command buffer serial has completed on the GPU.
pub(crate) fn advance_finished_tokens() {
    let Some(m) = super::metal() else { return };
    let done = m.completed();
    let mut advanced = 0u64;
    {
        let mut map = COMMITTED_MAP.lock().unwrap_or_else(|e| e.into_inner());
        while map.front().is_some_and(|&(_, serial)| serial <= done) {
            if let Some((seq, _)) = map.pop_front() {
                advanced = advanced.max(seq);
            }
        }
    }
    if advanced != 0 {
        FINISHED_SEQ.fetch_max(advanced, Ordering::Release);
    }
}

/// Monotonic token covering every GPU submission enqueued so far (zero locks/stalls).
pub(crate) fn pending_token() -> u64 {
    ENQUEUED_SEQ.load(Ordering::Acquire)
}

/// Whether all GPU work covered by `token` has completed on the GPU.
pub(crate) fn token_finished(token: u64) -> bool {
    if token == 0 || FINISHED_SEQ.load(Ordering::Acquire) >= token {
        return true;
    }
    advance_finished_tokens();
    FINISHED_SEQ.load(Ordering::Acquire) >= token
}

/// Resolves `token` to the Metal command-buffer serial that must complete before
/// all work up to `token` is done, flushing the submit queue only if `token` has
/// not yet been committed. Returns `None` if already finished.
pub(crate) fn serial_for_token(token: u64) -> Option<u64> {
    if token_finished(token) {
        return None;
    }
    if COMMITTED_SEQ.load(Ordering::Acquire) < token {
        flush_submits();
    }
    if token_finished(token) {
        return None;
    }
    let map = COMMITTED_MAP.lock().unwrap_or_else(|e| e.into_inner());
    map.iter().find(|&&(seq, _)| seq >= token).map(|&(_, serial)| serial)
}

struct CompletionState {
    /// By serial, in order.
    owed: VecDeque<(u64, Owed)>,
    last: u64,
    /// Entries taken from `owed` whose payment is not over ([`settle`]).
    paying: usize,
}

/// Held while what finished serials owe is paid, so that it is paid in their
/// order whichever threads look ([`settle`]). Taken before [`COMPLETION`];
/// nothing paid under it takes a lock of this queue but that and [`PENDING`].
static PAYING: Mutex<()> = Mutex::new(());

static STATE: Mutex<State> = Mutex::new(State { refreshed: u64::MAX, held: Held::new() });
static SUBMIT: Mutex<VecDeque<SubmitJob>> = Mutex::new(VecDeque::new());
static SUBMIT_CV: Condvar = Condvar::new();
static PENDING_PRESENTS: Mutex<u64> = Mutex::new(0);
static PRESENT_CV: Condvar = Condvar::new();
static COMPLETION: Mutex<CompletionState> = Mutex::new(CompletionState { owed: VecDeque::new(), last: 0, paying: 0 });
/// Wakes the completion thread when something is owed.
static OWING: Condvar = Condvar::new();
static STREAM_ERRORS: AtomicU64 = AtomicU64::new(0);
/// mac: submissions of the texture uploads' stream that failed (the stream
/// did not decode: nothing of it reached the GPU, and the textures it
/// carried keep what they had), since the start. They went by unsaid.
static UPLOAD_ERRORS: AtomicU64 = AtomicU64::new(0);

/// A submission of the uploads' stream failed at `word`: counted, and said
/// for the first and then every 64th, with the count.
fn upload_failed(word: u64) {
    let n = UPLOAD_ERRORS.fetch_add(1, Ordering::Relaxed) + 1;
    if upload_failure_said(n) {
        tracing::error!(word, failed = n, "metal: a stream of texture uploads did not decode; its textures are not updated");
    }
}

/// Whether failure `n` (from 1) of the uploads' submissions gets a line.
fn upload_failure_said(n: u64) -> bool {
    n == 1 || n.is_multiple_of(64)
}

/// The uploads' submissions that failed since the start
/// (`super::Metal`'s frame summary says them when there are any).
pub(crate) fn upload_errors() -> u64 {
    UPLOAD_ERRORS.load(Ordering::Relaxed)
}

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// At a present of frame `frame` (called on `victory metal submit` or after
/// `flush_submits`, so all prior submissions are already committed): reaps
/// finished deferred frees.
fn note_present_on_submit(frame: u64) {
    if super::metal().is_none() {
        return;
    }
    let last = COMPLETION.lock().unwrap_or_else(|e| e.into_inner()).last;
    // mac (`VICTORY_UNWRAP_BATCH=1`, one load without it): none is left over a frame's end.
    super::memory::leave_now(super::memory::leave::FRAME);
    super::memory::reap(frame, last);
}

/// Enqueues a present onto the async Metal submit worker so `PresentX` never
/// stalls the title's render thread waiting for command-buffer encoding or
/// drawable acquisition; runs synchronously only when attaching or refitting
/// the window layer (`macdrv->on_main_thread`) and caps async presents at 1.
/// `pq`: `texture` is the title's HDR10 plane (`crate::hdr`).
pub(crate) fn present(
    frame: u64,
    size: Option<(u32, u32)>,
    texture: Option<Arc<super::texture::MetalTexture>>,
    pq: bool,
    overlay: Option<Arc<super::texture::MetalTexture>>,
) {
    // mac: the auto-exposure's step (`VICTORY_EXPOSURE_REALTIME`).
    crate::exposure_rate::presented();
    // mac (`VICTORY_WIRE_OVERLAY`): wires no upscale drew this frame go, unless work held behind a wait may
    // still bring its upscale.
    if super::wire_overlay::on()
        && let Ok(s) = STATE.try_lock()
        && s.held.is_empty()
    {
        super::wire_overlay::presented();
    }
    // mac: the frames' times by half (`VICTORY_METAL_AB=<a switch of ours>`).
    crate::ab_frames::presented();
    // mac (`VICTORY_FRAME_SEAM`, log only; one load without it): a frame ends here, and the next one begins.
    if crate::list::frame_seam::on() {
        crate::list::frame_seam::presented(frame, texture.as_deref());
    }
    // mac: the title's barrier groups by class (log only, `VICTORY_METAL_BARRIER_RUNS=1`).
    crate::barrier_classes::presented();
    // mac (`VICTORY_HOLE_LISTS=1`, log only): the frame's calls are counted anew.
    super::hole_lists::presented();
    // mac (`VICTORY_METAL_AB=bias2`): the sampler slots of the second bias follow the half.
    crate::descriptor::sampler_bias_turned();
    // mac: where the samplers with a second LOD bias are (log only).
    crate::descriptor::metal::second_bias::presented();
    let Some(m) = super::metal() else {
        return;
    };
    // mac (`VICTORY_METAL_BG_REFRESH=1`): the next frame's look through the
    // viewed textures begins now, beside the title's work up to its next
    // submission (`upload_viewed` takes it).
    super::texture::background::start(crate::frame::current() + 1);
    if !m.has_layer() || frame.is_multiple_of(super::REFIT) {
        let flushed = std::time::Instant::now();
        flush_submits();
        super::waits::add(super::waits::Wait::RefitFlush, flushed.elapsed());
        note_present_on_submit(frame);
        let tex_h = texture.as_ref().map_or(0, |t| t.handle);
        let ov_h = overlay.as_ref().map_or(0, |t| t.handle);
        m.present(frame, size, tex_h, pq, ov_h);
        return;
    }
    {
        let queued = std::time::Instant::now();
        let mut pending = PENDING_PRESENTS.lock().unwrap_or_else(|e| e.into_inner());
        while *pending >= 1 {
            pending = PRESENT_CV.wait(pending).unwrap_or_else(|e| e.into_inner());
        }
        *pending += 1;
        drop(pending);
        super::waits::add(super::waits::Wait::PresentQueue, queued.elapsed());
        super::frame_thread::add(super::frame_thread::Part::PresentQueue, queued.elapsed());
    }
    enqueue_submit(SubmitJob::Present { frame, size, texture, pq, overlay });
}

/// Diagnostic (`VICTORY_METAL_SYNC=1`, off by default): each submission
/// waits until the GPU ran it, so the GPU never lags the title.
fn sync() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_METAL_SYNC"))
}

/// A memory value the title's waits read.
fn read(address: u64, bytes: u8) -> Option<u64> {
    let mut b = [0u8; 8];
    crate::host::read_into(address as *const u8, &mut b[..usize::from(bytes)]).then(|| u64::from_le_bytes(b))
}

fn enqueue_submit(mut job: SubmitJob) {
    workers();
    let mut q = SUBMIT.lock().unwrap_or_else(|e| e.into_inner());
    match &mut job {
        SubmitJob::Batch { seq, .. } | SubmitJob::Uploads { seq, .. } => {
            *seq = ENQUEUED_SEQ.fetch_add(1, Ordering::AcqRel) + 1;
        }
        _ => {}
    }
    q.push_back(job);
    SUBMIT_CV.notify_one();
}

/// Waits until all queued submissions have been committed to the Metal command queue.
pub(crate) fn flush_submits() {
    if super::metal().is_none() {
        return;
    }
    workers();
    let pair = Arc::new((Mutex::new(false), Condvar::new()));
    {
        let mut q = SUBMIT.lock().unwrap_or_else(|e| e.into_inner());
        q.push_back(SubmitJob::Sync(pair.clone()));
        SUBMIT_CV.notify_one();
    }
    let (lock, cv) = &*pair;
    let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*done {
        done = cv.wait(done).unwrap_or_else(|e| e.into_inner());
    }
}

/// Pays what every finished serial owes, in their order; returns whether
/// anything was finished.
fn complete() -> bool {
    let Some(m) = super::metal() else { return false };
    advance_finished_tokens();
    // (What it lets go of may unmap: not to wait for itself.)
    let _pays = super::unpaid::Pays::begin();
    settle(&PAYING, &COMPLETION, || m.completed(), pay)
}

/// Pays the entries of `completion` up to the serial `done` gives, oldest
/// first, one thread at a time under `paying`: a thread that takes later ones
/// pays them after those another took before it, so that the title is never
/// told of a later submission before an earlier one's copies have landed.
/// What they held is let go after that lock. Whether there were any.
fn settle(paying: &Mutex<()>, completion: &Mutex<CompletionState>, done: impl Fn() -> u64, pay: impl Fn(&mut Owed)) -> bool {
    let state = || completion.lock().unwrap_or_else(|e| e.into_inner());
    let due = |c: &CompletionState, done: u64| c.owed.front().is_some_and(|(serial, _)| *serial <= done);
    // (Nothing of ours to pay: another thread's payment is not waited for.)
    let now = done();
    if !due(&state(), now) {
        return false;
    }
    let mut finished: Vec<Owed> = Vec::new();
    {
        let _paying = paying.lock().unwrap_or_else(|e| e.into_inner());
        let now = done();
        {
            let mut c = state();
            while due(&c, now) {
                finished.push(c.owed.pop_front().unwrap().1);
            }
            c.paying = finished.len();
        }
        finished.iter_mut().for_each(pay);
        state().paying = 0;
    }
    !finished.is_empty()
}

fn pay(owed: &mut Owed) {
    let mut texbacks = Vec::new();
    for seg in &owed.segments {
        seg.finish_downloads();
        texbacks.extend_from_slice(&seg.texbacks);
    }
    if !texbacks.is_empty() {
        crate::texback::land_all_metal(&texbacks);
    }
    for (address, what, bytes) in std::mem::take(&mut owed.writes) {
        what.write(address as *mut u8, bytes);
    }
    for (fence, value) in std::mem::take(&mut owed.signals) {
        crate::fence::set(fence as This, value);
    }
    finish_pending(&owed.pending_ids);
}

/// mac (`VICTORY_UNWRAP_BATCH=1`, `super::memory`): submissions between their
/// look at the places' epoch and their queueing (0 or 1: `pump` runs under
/// the queue's lock). A mapped view that goes without `BUILDING` taken alone
/// steps the epoch and then reads this: a submission counted before that
/// step may have looked at the epoch as it was, and the view's number to
/// wait for and its unpaid writes are taken once it is queued; one counted
/// after sees the epoch stepped and resolves its addresses anew, without
/// the view. Both sides in one order of all (`SeqCst`).
static SUBMITTING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub(crate) fn submitting() -> u32 {
    SUBMITTING.load(Ordering::SeqCst)
}

struct Submitting;

impl Submitting {
    fn begin() -> Self {
        SUBMITTING.fetch_add(1, Ordering::SeqCst);
        Submitting
    }
}

impl Drop for Submitting {
    fn drop(&mut self) {
        SUBMITTING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs what may run, queueing ready batches to the async Metal submit worker.
fn pump(s: &mut State) {
    if super::metal().is_none() {
        return;
    }
    let State { held, .. } = s;
    let fence = |f: usize| pending_fence_value(f);
    // (`piece`: which of the pieces that go at once, for `super::hole_lists` alone.)
    let submit_chunk = |piece: u32, items: Vec<(Arc<Segment>, bool)>| {
        let mut batch_words: Vec<u64> = Vec::new();
        let mut keep_bytes: Vec<Vec<u128>> = Vec::new();
        let mut o = Owed::default();
        let mut any_commands = false;
        let mut pending_barrier = false;
        // Hold `BUILDING.read()` across `move_epoch` / address resolution AND
        // `enqueue_submit` so any concurrent `unwrap_deferred` (which takes
        // `BUILDING.write()` before sampling `pending_token()`) is guaranteed to
        // capture a token >= this batch's `seq`.
        // mac (`VICTORY_UNWRAP_BATCH=1`): counted from before the look at the epoch until after the
        // queueing (declared first: let go last).
        let _submitting = Submitting::begin();
        // And the views that went before the count are let go whole (their slots emptied) now: one that
        // goes from here on sees this submission counted and takes its number after it (a review's finding:
        // done before the count, a view could go between the two and its slots go with this submission).
        super::memory::leave_now(super::memory::leave::SUBMISSION);
        let _building = super::memory::BUILDING.read().unwrap_or_else(|e| e.into_inner());
        // mac: how long it is held shared here (`crate::mirror_cover`, log only).
        let _held = crate::mirror_cover::SharedHold::begin(crate::mirror_cover::Shared::Submission);
        for (segment, need_barrier) in items {
            o.writes.extend_from_slice(&segment.after);
            // mac (`VICTORY_WIRE_OVERLAY`): its wire draws, kept in submission order.
            super::wire_overlay::submitted(&segment.wire_captures);
            let has_commands = !segment.stream.is_empty();
            let mut own_words = 0;
            if step_barrier(any_commands, &mut pending_barrier, need_barrier, has_commands) {
                batch_words.push(super::Stream::BARRIER_WORD);
            }
            if has_commands {
                // Depth/stencil textures with compute-writable twins: bring the side
                // this segment's first use needs up to date in submission order.
                let mut prelude = super::Stream::default();
                for u in &segment.twin_uses {
                    let Some(newer) = u.depth.twin_newer() else { continue };
                    let (to_depth, after) =
                        crate::list::metal::twin_submitted(u.first, u.late, u.last, newer.load(Ordering::Relaxed));
                    newer.store(after, Ordering::Relaxed);
                    if let Some(to_depth) = to_depth {
                        u.depth.record_twin_sync(to_depth, &mut prelude);
                    }
                }
                if !prelude.is_empty() {
                    batch_words.extend_from_slice(prelude.sealed());
                }
                // The title addresses it names, where they are mapped now;
                // skip re-resolution when no active mapping changed since recording
                // (segment.pins already holds every wrap resolved at recording time).
                let resolved = if segment.move_epoch != 0
                    && !segment.pins.had_miss
                    && segment.move_epoch == super::memory::move_epoch()
                {
                    None
                } else {
                    // mac (`VICTORY_METAL_CORE_WAIT=1`, log only): its lookups counted apart.
                    let _from = super::memory::ReadsFrom::submission();
                    let (res, resolved_pins) = super::memory::collecting(|| {
                        segment.stream.resolved(|va, len, root_view| {
                            if root_view { super::memory::resolve_root_view(va) } else { super::memory::resolve(va, len) }
                        })
                    });
                    o.pins.extend_from(resolved_pins);
                    res
                };
                segment.expand_rects();
                own_words = batch_words.len();
                if let Some((w, b)) = resolved {
                    batch_words.extend_from_slice(&w);
                    keep_bytes.push(b);
                } else {
                    batch_words.extend_from_slice(segment.stream.words());
                }
                any_commands = true;
            }
            // mac (`VICTORY_METAL_FENCE_DEPS=causes`, log only; one load without it): what its commands say to
            // the rules, in the GPU's order; with no commands too (its waits and barriers count).
            if super::fence_causes::on() {
                let (call, queue) = (segment.call.load(Ordering::Relaxed), segment.queue.load(Ordering::Relaxed));
                let words = if has_commands { &mut batch_words[own_words..] } else { &mut [] };
                super::barrier_journal::submitted(&segment.journal, words, call, queue, !segment.waits.is_empty());
            }
            // mac (`VICTORY_WIRE_OVERLAY`; from WinMac 0e60f97): the wires kept so far, drawn over the output
            // of the upscale this segment ends with. Their title addresses are resolved now and pinned with
            // the submission's own; a draw whose memory the title has unmapped since is left out (counted).
            // The addresses are found twice, by that check and by the replay's own resolving, and between the
            // two a view may still go (`VICTORY_UNWRAP_BATCH=1`: its first step takes no `BUILDING`): if the
            // second finds nothing where the first found memory, the whole replay is left out of this frame
            // and its draws counted with the others whose memory had gone.
            if let Some(target) = segment.wire_replay {
                let _from = super::memory::ReadsFrom::submission();
                let (replay, pins) = super::memory::collecting(|| {
                    let there = super::wire_overlay::still_there(super::wire_overlay::take());
                    super::wire_overlay::replay(&there, &target).map(|overlay| {
                        let stand_in = super::pages::scratch().map_or(0, |(handle, _)| handle);
                        let gone = std::cell::Cell::new(false);
                        let resolved = overlay.resolved(|va, len, root_view| {
                            let place = if root_view { super::memory::resolve_root_view(va) } else { super::memory::resolve(va, len) };
                            if place.0 == 0 || place.0 == stand_in {
                                gone.set(true);
                            }
                            place
                        });
                        (overlay, resolved, gone.get().then_some(there.len()))
                    })
                });
                o.pins.extend_from(pins);
                if let Some((_, _, Some(draws))) = replay {
                    super::wire_overlay::went_before_the_replay(draws);
                } else if let Some((mut overlay, resolved, None)) = replay {
                    if any_commands {
                        batch_words.push(super::Stream::BARRIER_WORD);
                    }
                    if let Some((w, b)) = resolved {
                        batch_words.extend_from_slice(&w);
                        keep_bytes.push(b);
                    } else {
                        batch_words.extend_from_slice(overlay.sealed());
                        keep_bytes.push(overlay.into_bytes());
                    }
                    any_commands = true;
                }
            }
            o.segments.push(segment);
        }
        let copies: Vec<(usize, usize)> = o.segments.iter().flat_map(|s| s.copies_to()).collect();
        if !o.writes.is_empty() || !copies.is_empty() {
            let pid = record_pending_with(o.writes.clone(), copies, Vec::new());
            o.pending_ids.push(pid);
        }
        if super::queue_stats::on() {
            super::queue_stats::command_buffer();
        }
        // mac (`VICTORY_HOLE_LISTS=1`, log only; one load without it).
        let sent = if super::hole_lists::on() {
            let calls: Vec<_> = o.segments.iter().filter_map(|s| s.sent_by()).collect();
            super::hole_lists::sent(piece, calls.iter())
        } else {
            None
        };
        o.since = Since { prepared: EXECUTING.get(), queued: Some(std::time::Instant::now()), sent };
        enqueue_submit(SubmitJob::Batch { seq: 0, words: batch_words, keep_bytes, owed: o });
    };
    // Stream large batches as reasonably-sized command buffers: first chunk
    // smaller so the GPU wakes up in < 0.7 ms while `victory metal submit`
    // encodes the rest in parallel, without over-splitting into tiny CBs.
    let submit_batch = |items: Vec<(Arc<Segment>, bool)>| {
        const FIRST_MAX_SEGS: usize = 16;
        const FIRST_MAX_WORDS: usize = 20_000;
        const NEXT_MAX_SEGS: usize = 48;
        const NEXT_MAX_WORDS: usize = 56_000;
        let mut chunk: Vec<(Arc<Segment>, bool)> = Vec::new();
        let mut non_empty = 0usize;
        let mut words = 0usize;
        let mut first = true;
        let mut piece = 0u32;
        for (seg, barrier) in items {
            let w = seg.stream.words().len();
            let (max_segs, max_words) = if first { (FIRST_MAX_SEGS, FIRST_MAX_WORDS) } else { (NEXT_MAX_SEGS, NEXT_MAX_WORDS) };
            if w > 0 && non_empty > 0 && (non_empty >= max_segs || words + w > max_words) {
                submit_chunk(piece, std::mem::take(&mut chunk));
                piece += 1;
                non_empty = 0;
                words = 0;
                first = false;
            }
            if w > 0 {
                non_empty += 1;
                words += w;
            }
            chunk.push((seg, barrier));
        }
        if !chunk.is_empty() {
            submit_chunk(piece, chunk);
        }
    };
    let mut run = |queue: usize, segments: Vec<Arc<Segment>>| {
        if super::queue_stats::on() {
            super::queue_stats::piece(Some(crate::queue::kind(queue)));
        }
        submit_batch(segments.into_iter().map(|s| (s, false)).collect());
    };
    let mut run_joined = |queue: Option<usize>, segments: Vec<(Arc<Segment>, bool)>| {
        if super::queue_stats::on() {
            super::queue_stats::piece(queue.map(crate::queue::kind));
        }
        submit_batch(segments);
    };
    let leaves = |s: &Arc<Segment>, wait: &crate::hold::ValueWait| -> Option<Option<bool>> {
        let &(at, what, bytes) = s.after.iter().rev().find(|&&(at, _, n)| wait.reads(at, n as u64))?;
        Some(match what {
            Written::Value(v) if at == wait.address && bytes >= usize::from(wait.bytes) => wait.holds_for(v),
            _ => None,
        })
    };
    let cap = crate::hold::joined::cap();
    let can_join = |piece: &[(Arc<Segment>, bool)], _next: &Arc<Segment>| piece.len() < cap;
    let mut signal = |f: usize, value: u64| {
        let pending_id = record_pending(Vec::new(), vec![(f, value)]);
        enqueue_submit(SubmitJob::Signal { fence: f, value, pending_id });
    };
    // Bottom-of-pipe writes come only from finished serials: test again
    // after paying them.
    let mut finished = |_: &[crate::hold::ValueWait], _: &[&Arc<Segment>]| false;
    let pumped = held.pump(&mut World {
        read: &read,
        fence: &fence,
        run: &mut run,
        signal: &mut signal,
        owed: &mut finished,
        ahead: false,
        met_ahead: &|_| false,
        joining: Some(crate::hold::Joining {
            leaves: &leaves,
            pending_leaves: Some(&pending_leaves_check),
            can_join: &can_join,
            run: &mut run_joined,
        }),
    });
    if super::queue_stats::on() {
        for (queue, _) in pumped.waited {
            super::queue_stats::segment_waited(crate::queue::kind(queue));
        }
        super::queue_stats::holding(held.holding().map(|(queue, items, waited)| (crate::queue::kind(queue), items, waited)));
    }
}

/// Adds `o` to what `serial` owes (after what it owes already).
fn owe(owed: &mut VecDeque<(u64, Owed)>, serial: u64, o: Owed) {
    match owed.back_mut() {
        Some((s, last)) if *s == serial => {
            last.writes.extend(o.writes);
            last.signals.extend(o.signals);
            last.pending_ids.extend(o.pending_ids);
            last.segments.extend(o.segments);
            last.pins.extend_from(o.pins);
            last.staging.extend(o.staging);
        }
        _ => owed.push_back((serial, o)),
    }
}

/// `ExecuteCommandLists` on queue `queue`: the lists' segments, held in
/// order behind their waits, then what may run.
pub(crate) fn execute(queue: This, lists: &[This]) {
    // mac: one begun while another runs is counted (`VICTORY_MIRROR_PUT_OFF=1`).
    let _executing = crate::put_off::Executing::enter();
    // mac: this thread's time here (`VICTORY_METAL_FRAME_THREAD=1`, log only).
    let _inside = super::frame_thread::executing();
    let _began = Executing::now();
    // mac: a probe of the frame's path (`VICTORY_DEBUG_DELAY_US`; one load without it).
    crate::debug_delay::here(crate::debug_delay::Place::Execute);
    crate::debug_delay::report();
    // mac: slots mirrored while recording and the waits for BUILDING (`VICTORY_MIRROR_COVER=1`).
    crate::mirror_cover::report();
    // mac: a slow frame's parts (log only): this execute, from here (the frame may have changed just above).
    let _in_execute = crate::slow_frame::execute();
    // mac: slots put off from recording to the heap sync (`VICTORY_MIRROR_PUT_OFF=1`).
    crate::put_off::report();
    // mac: unmappings that met our writes to come (`VICTORY_PAID_BEFORE_UNMAP`).
    super::unpaid::report();
    workers();
    // mac (`VICTORY_METAL_SEND_REPORT=1`, log only): whether the GPU has
    // nothing of ours to run while this submission is prepared.
    let gpu_idle = || token_finished(pending_token());
    let mut report = super::send_report::begin(gpu_idle);
    // mac (`VICTORY_UNWRAP_BATCH=1`, one load without it): the views that went since are let go whole
    // before the heaps are synced for this submission.
    super::memory::leave_now(super::memory::leave::HEAP_SYNC);
    // Notify `watch` of any title-memory pages shaders wrote via the page table
    // so tracked descriptor heaps and textures refresh before this submission.
    super::pages::drain_bitmap();
    // What the title wrote into its heaps as bytes, before the lists that
    // index them run (as the D3D12 path syncs before each submission).
    let synced = std::time::Instant::now();
    crate::descriptor::sync_heaps();
    // mac: a probe of the frame's path, counted with the heap sync (`VICTORY_DEBUG_DELAY_US=heap_sync:<us>`; one load without it).
    crate::debug_delay::heap_sync();
    super::waits::add(super::waits::Wait::HeapSync, synced.elapsed());
    crate::put_off::synced(synced.elapsed());
    super::frame_thread::add(super::frame_thread::Part::HeapSync, synced.elapsed());
    crate::slow_frame::heap_synced(synced.elapsed());
    if let Some(r) = &mut report {
        r.synced();
    }
    // mac (`VICTORY_HOLE_LISTS=1`, log only; one load without it): this call and how its lists were written, for the
    // GPU's pauses; it is this thread's call, the uploads' too, until the pump below has run. (A list with nothing
    // in it is left out; the last segment of one says how it was written.)
    let hole_call = super::hole_lists::on().then(|| {
        let began = EXECUTING.get().unwrap_or_else(std::time::Instant::now);
        let written = lists.iter().filter_map(|&list| crate::list::metal::segments(list).last().map(|s| s.written()));
        super::hole_lists::call(crate::queue::kind(queue as usize), began, written)
    });
    let viewed = std::time::Instant::now();
    upload_viewed();
    super::frame_thread::add(super::frame_thread::Part::Upload, viewed.elapsed());
    crate::slow_frame::uploaded(viewed.elapsed());
    if let Some(r) = &mut report {
        r.uploaded();
    }
    complete();
    // mac (`VICTORY_LIGHT_SETS`, log only; one load without it): the lists' pieces, in their order (W).
    if crate::list::light_sets::on() {
        for &list in lists {
            if let Some(log) = crate::list::metal::light_log(list) {
                crate::list::light_sets::executed(log, queue as usize);
            }
        }
        // mac (`VICTORY_CHAIN_PLACES`, log only): their dispatches, for the chains that go on through them.
        if crate::list::chain_places::on() {
            lists.iter().filter_map(|&list| crate::list::metal::places_log(list)).for_each(|log| crate::list::chain_places::executed(&log, queue as usize));
        }
        // mac (`VICTORY_FRAME_SEAM`, log only): and for the seam of two frames.
        if crate::list::frame_seam::on() {
            lists.iter().filter_map(|&list| crate::list::metal::seam_log(list)).for_each(|log| crate::list::frame_seam::executed(&log));
        }
    }
    let segments: Vec<Arc<Segment>> = lists.iter().flat_map(|&list| crate::list::metal::segments(list)).collect();
    // mac (`VICTORY_METAL_QUEUE_STATS=1`): what each queue type executes.
    if super::queue_stats::on() {
        let kind = crate::queue::kind(queue as usize);
        super::queue_stats::executed(kind, lists.len(), segments.iter().map(|s| s.stream.words()));
    }
    // mac (`VICTORY_METAL_FENCE_DEPS=causes`, log only; one load without it): which call submits them, and on
    // which queue. (Of a list executed again before the first time is submitted, the later call.)
    if super::fence_causes::on() {
        let call = super::barrier_journal::next_call();
        for segment in &segments {
            segment.call.store(call, Ordering::Relaxed);
            segment.queue.store(queue as usize, Ordering::Relaxed);
        }
    }
    if let Some((call, _)) = &hole_call {
        segments.iter().for_each(|s| s.send_by(call));
    }
    let mut s = state();
    for segment in segments {
        let waits = segment.waits.clone();
        s.held.push(queue as usize, Item::Segment(segment, waits));
    }
    if let Some(r) = report {
        r.done(gpu_idle);
    }
    pump(&mut s);
}

/// CPU time in [`upload_viewed`] (ns).
static UPLOAD_NS: AtomicU64 = AtomicU64::new(0);

/// The CPU time spent bringing viewed textures up to date since the last call.
pub(crate) fn take_upload_ns() -> u64 {
    UPLOAD_NS.swap(0, Ordering::Relaxed)
}

/// Held from taking the slots' late entries to having their stream queued: a
/// second submission's entries follow them, and its lists, which may read
/// those slots, wait while another thread has them. The first lock a
/// submission takes; nobody who holds another takes it.
pub(crate) fn hold_late() -> std::sync::MutexGuard<'static, ()> {
    static LATE: Mutex<()> = Mutex::new(());
    LATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`hold_late`] for a test that takes the late entries and submits them
/// itself, not through the worker: once what the worker has is submitted, or
/// the test's would run before other tests' older entries there.
#[cfg(test)]
pub(crate) fn hold_late_alone() -> std::sync::MutexGuard<'static, ()> {
    let held = hold_late();
    flush_submits();
    held
}

/// Once a frame, before the frame's first submission and outside the
/// queues' lock: the uploads the textures heaps view need, submitted first.
/// On later submissions in the same frame, also uploads any newly bound
/// untried CPU-fed textures so mid-frame `sync_heaps` does not leave them
/// blank for a frame.
fn upload_viewed() {
    let frame = crate::frame::current();
    // mac (`VICTORY_METAL_BG_REFRESH=1`): the look begun at the last present
    // (`texture::background`), waited for if it still runs. Its uploads go
    // first, before any look of this thread's and before the submission.
    // Taken by whichever submission comes first after it, a later one of the
    // presented frame too: what it recorded is never held back. The wait is
    // part of `upload_ms`, as the look it stands for was.
    let started = std::time::Instant::now();
    use super::texture::background::{self, Taken};
    let background = background::take();
    // mac (`VICTORY_METAL_BG_NO_WAIT=1`): a look left running stands for the
    // frame's whole look all the same; a later submission takes it.
    let taken = !matches!(background, Taken::None);
    if let Taken::Uploads(stream, staging) = background {
        UPLOAD_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        if !stream.is_empty() {
            enqueue_submit(SubmitJob::Uploads { seq: 0, stream, staging, since: super::hole_lists::uploads() });
        }
    }
    let full = {
        let mut s = state();
        if s.refreshed == frame {
            false
        } else {
            s.refreshed = frame;
            true
        }
    };
    // The background look stands for the frame's whole look; the textures
    // bound since it began are looked at here, as on a later submission.
    let full = full && !taken;
    // Slots' late entries (`crate::descriptor::metal::take_late`) go in front
    // of this submission's lists.
    // So do the mip handles' uploads, copies and exchanges
    // (`super::mipcard::drain`), whose order and place in a stream are the
    // same question: held from taking them to queueing them.
    if crate::mips::on() {
        super::mipcard::tick();
    }
    let late = (crate::descriptor::metal::late_pending() || super::mipcard::pending()).then(hold_late);
    if !full && late.is_none() && !super::texture::has_untried() {
        return;
    }
    if super::metal().is_none() {
        return;
    }
    let started = std::time::Instant::now();
    let mut uploads = super::Stream::default();
    let staging = if full {
        super::texture::refresh_viewed(frame, &mut uploads)
    } else {
        let staging = super::texture::refresh_untried(frame, &mut uploads);
        // mac: the longest single later look of the window (the upload split's line).
        super::upload_stats::longest(super::upload_stats::C::WorstUntriedNs, started.elapsed().as_nanos() as u64);
        staging
    };
    UPLOAD_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    // mac (`VICTORY_METAL_BG_NO_WAIT=1`): a look left running that has ended
    // meanwhile took its pages before this thread's later look took any of
    // the same textures (`texture::background::wait_if_shared`): its uploads
    // go first.
    if background::no_wait()
        && let Some((stream, staging)) = background::take_done()
        && !stream.is_empty()
    {
        enqueue_submit(SubmitJob::Uploads { seq: 0, stream, staging, since: super::hole_lists::uploads() });
    }
    let mut staging = staging;
    let taken = late.as_ref().map(|_| {
        let (handles, drained) = super::mipcard::drain(&mut uploads);
        staging.extend(handles);
        let (entries, taken) = crate::descriptor::metal::take_late(&mut uploads);
        staging.extend(entries);
        (drained, taken)
    });
    if !uploads.is_empty() {
        enqueue_submit(SubmitJob::Uploads { seq: 0, stream: uploads, staging, since: super::hole_lists::uploads() });
    }
    if let Some((drained, taken)) = taken {
        super::mipcard::drained(drained);
        crate::descriptor::metal::late_queued(taken);
    }
}

/// A queue's `Signal`: behind what the queue holds, else once what was
/// submitted has run.
pub(crate) fn signal(queue: This, fence: This, value: u64) {
    // mac (`VICTORY_HOLE_LISTS=1`, log only; one load without it): the calling thread's time here.
    let _ours = super::hole_lists::inside(super::hole_lists::Ours::Queue);
    if super::queue_stats::on() {
        super::queue_stats::signal(crate::queue::kind(queue as usize));
    }
    workers();
    complete();
    let mut s = state();
    if s.held.holds_work(queue as usize) {
        crate::fence::keep(fence);
        s.held.push(queue as usize, Item::Signal(fence as usize, value));
        pump(&mut s);
    } else {
        let pending_id = record_pending(Vec::new(), vec![(fence as usize, value)]);
        enqueue_submit(SubmitJob::Signal { fence: fence as usize, value, pending_id });
    }
}

/// A queue's fence `Wait`: the queue's later work waits for the value.
pub(crate) fn wait(queue: This, fence: This, value: u64) {
    // mac (`VICTORY_HOLE_LISTS=1`, log only; one load without it): the calling thread's time here.
    let _ours = super::hole_lists::inside(super::hole_lists::Ours::Queue);
    let met = crate::fence::value(fence) >= value;
    if super::queue_stats::on() {
        super::queue_stats::wait(crate::queue::kind(queue as usize), !met);
    }
    if met {
        return;
    }
    complete();
    let mut s = state();
    s.held.push(queue as usize, Item::FenceWait(fence as usize, value));
    pump(&mut s);
}

/// Runs what may run now (PresentX, a fence read).
pub(crate) fn run_ready() {
    complete();
    let mut s = state();
    pump(&mut s);
}

/// `VICTORY_METAL_HIGH_PRIORITY`: `1` runs the submit and completion workers
/// at Wine's `THREAD_PRIORITY_HIGHEST`; `2` also the global pool that detiles
/// textures inside the title's submission (one thread a CPU, more than the
/// performance cores). On Apple silicon a Wine thread's core kind follows its
/// Mach priority (a QoS class is refused with EPERM). Off (0) by default.
fn priority_level() -> u8 {
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let level = std::env::var("VICTORY_METAL_HIGH_PRIORITY").ok().and_then(|v| v.parse::<u8>().ok()).unwrap_or(0).min(2);
        if level > 0 {
            tracing::info!(level, "metal: submit and completion threads (2: and the texture pool) at THREAD_PRIORITY_HIGHEST (VICTORY_METAL_HIGH_PRIORITY)");
        }
        level
    })
}

fn high_priority() -> bool {
    priority_level() > 0
}

/// Raises the calling thread to `THREAD_PRIORITY_HIGHEST` when [`high_priority`].
fn raise_priority() {
    if high_priority() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        // SAFETY: a plain call on our own thread.
        let ok = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        if ok == 0 {
            tracing::warn!("metal: SetThreadPriority(THREAD_PRIORITY_HIGHEST) failed");
        }
    }
}

/// The submit worker's next job from `q`, which has one, with the jobs behind
/// it that go into the same command buffer; and what `take` says of it
/// (`VICTORY_METAL_FIRST_PIECE=1`, else `None`).
fn next_job(
    q: &mut VecDeque<SubmitJob>,
    take: impl FnOnce() -> Option<super::first_piece::Taken>,
) -> (SubmitJob, Option<super::first_piece::Taken>) {
    let first = q.pop_front().unwrap();
    // Coalesce an Uploads job with an immediately-following non-empty Batch,
    // and coalesce back-to-back queued non-empty Batches up to 56k words so
    // steady-state CB count stays low while an idle queue still commits immediately.
    let mut job = match first {
        SubmitJob::Uploads { seq: up_seq, mut stream, staging, since: _ }
            if matches!(q.front(), Some(SubmitJob::Batch { words, .. }) if !words.is_empty()) =>
        {
            let Some(SubmitJob::Batch { seq: b_seq, words, keep_bytes, mut owed }) = q.pop_front() else {
                unreachable!()
            };
            let up = stream.sealed();
            let mut combined = Vec::with_capacity(up.len() + words.len());
            combined.extend_from_slice(up);
            combined.extend_from_slice(&words);
            owed.staging.extend(staging);
            SubmitJob::Batch { seq: up_seq.max(b_seq), words: combined, keep_bytes, owed }
        }
        other => other,
    };
    let mut taken = take();
    // mac (`VICTORY_HOLE_LISTS=1` with the halves of `VICTORY_METAL_AB=first_piece`, log only): a pause that ends
    // with it, or with uploads alone, is of this half.
    if let Some(taken) = taken.as_ref().filter(|taken| taken.half() != 0)
        && let SubmitJob::Batch { owed: Owed { since, .. }, .. } | SubmitJob::Uploads { since, .. } = &mut job
        && let Some(sent) = &mut since.sent
    {
        sent.half = taken.half();
    }
    if let SubmitJob::Batch { ref mut seq, ref mut words, ref mut keep_bytes, ref mut owed } = job
        && !words.is_empty()
    {
        const MAX_MERGED_WORDS: usize = 56_000;
        while let Some(SubmitJob::Batch { words: next, .. }) = q.front()
            && !next.is_empty()
            && words.len() + next.len() <= MAX_MERGED_WORDS
        {
            // mac (`VICTORY_METAL_FIRST_PIECE=1`): the GPU has nothing to run, and this piece goes at once.
            if taken.as_mut().is_some_and(|taken| taken.goes_alone(words, next)) {
                break;
            }
            let Some(SubmitJob::Batch { seq: next_seq, words: next_words, keep_bytes: next_keep, owed: next_owed }) = q.pop_front() else {
                unreachable!()
            };
            *seq = (*seq).max(next_seq);
            words.push(super::Stream::BARRIER_WORD);
            words.extend_from_slice(&next_words);
            keep_bytes.extend(next_keep);
            owed.writes.extend(next_owed.writes);
            owed.signals.extend(next_owed.signals);
            owed.pending_ids.extend(next_owed.pending_ids);
            owed.segments.extend(next_owed.segments);
            owed.pins.extend_from(next_owed.pins);
            owed.staging.extend(next_owed.staging);
            // mac (`VICTORY_HOLE_LISTS=1`, log only; `None` without it).
            if let Some(sent) = &mut owed.since.sent {
                sent.join(next_owed.since.sent);
            }
        }
    }
    (job, taken)
}

/// Starts, once, the dedicated Metal submit worker and completion worker.
fn workers() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        // The pool's size, for the log (`RAYON_NUM_THREADS` from outside shows here).
        tracing::info!(threads = rayon::current_num_threads(), "metal: rayon's global pool");
        if priority_level() >= 2 {
            // The global pool detiles viewed textures (`texture::refresh_viewed`) while the title's submission waits.
            rayon::broadcast(|_| raise_priority());
        }
        let _ = std::thread::Builder::new().name("victory metal submit".into()).spawn(|| {
            raise_priority();
            // (Never waits for what it is itself to do.)
            let _pays = super::unpaid::Pays::begin();
            let Some(m) = super::metal() else { return };
            // mac (`VICTORY_METAL_FIRST_PIECE=1`; nothing without it): which pieces go alone.
            let mut first_piece = super::first_piece::Worker::new();
            loop {
                let (job, taken) = {
                    let mut q = SUBMIT.lock().unwrap_or_else(|e| e.into_inner());
                    while q.is_empty() {
                        q = SUBMIT_CV.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                    next_job(&mut q, || first_piece.take(m.completed()))
                };
                match job {
                    SubmitJob::Batch { seq, words, keep_bytes, owed } => {
                        if words.is_empty() {
                            let (pay_now, last) = {
                                let mut c = COMPLETION.lock().unwrap_or_else(|e| e.into_inner());
                                let last = c.last;
                                let p = if can_pay_immediately(&c, m.completed()) {
                                    Some(owed)
                                } else {
                                    owe(&mut c.owed, last, owed);
                                    OWING.notify_one();
                                    None
                                };
                                (p, last)
                            };
                            record_committed_token(seq, last);
                            if let Some(mut owed) = pay_now {
                                pay(&mut owed);
                                drop(owed);
                                let mut s = state();
                                pump(&mut s);
                            }
                            continue;
                        }
                        let res = m.submit_words_since(&words, owed.since);
                        first_piece.sent(taken, res.ok(), m.completed());
                        drop(keep_bytes);
                        let serial = match res {
                            Ok(serial) => {
                                if sync() {
                                    m.wait(serial, Duration::from_secs(2));
                                }
                                Some(serial)
                            }
                            Err(bad) => {
                                if STREAM_ERRORS.fetch_add(1, Ordering::Relaxed) == 0 {
                                    tracing::error!(word = bad, "metal: a recorded stream did not decode");
                                }
                                None
                            }
                        };
                        let mut owed = owed;
                        let s = {
                            let mut c = COMPLETION.lock().unwrap_or_else(|e| e.into_inner());
                            let s = match serial {
                                Some(s) => {
                                    c.last = c.last.max(s);
                                    s
                                }
                                None => c.last,
                            };
                            owed.serial = s;
                            owe(&mut c.owed, s, owed);
                            OWING.notify_one();
                            s
                        };
                        record_committed_token(seq, s);
                    }
                    SubmitJob::Uploads { seq, mut stream, staging, since } => {
                        let res = m.submit_words_since(stream.sealed(), since);
                        let s = {
                            let mut c = COMPLETION.lock().unwrap_or_else(|e| e.into_inner());
                            match res {
                                Ok(serial) => {
                                    c.last = c.last.max(serial);
                                    owe(&mut c.owed, serial, Owed { staging, ..Default::default() });
                                    OWING.notify_one();
                                    serial
                                }
                                Err(word) => {
                                    upload_failed(word);
                                    c.last
                                }
                            }
                        };
                        record_committed_token(seq, s);
                    }
                    SubmitJob::Signal { fence, value, pending_id } => {
                        let immediate = {
                            let mut c = COMPLETION.lock().unwrap_or_else(|e| e.into_inner());
                            if can_pay_immediately(&c, m.completed()) {
                                true
                            } else {
                                let last = c.last;
                                owe(
                                    &mut c.owed,
                                    last,
                                    Owed {
                                        signals: vec![(fence, value)],
                                        pending_ids: vec![pending_id],
                                        ..Default::default()
                                    },
                                );
                                OWING.notify_one();
                                false
                            }
                        };
                        if immediate {
                            crate::fence::set(fence as This, value);
                            finish_pending(&[pending_id]);
                        }
                    }
                    SubmitJob::Present { frame, size, texture, pq, overlay } => {
                        note_present_on_submit(frame);
                        let tex_h = texture.as_ref().map_or(0, |t| t.handle);
                        let ov_h = overlay.as_ref().map_or(0, |t| t.handle);
                        m.present(frame, size, tex_h, pq, ov_h);
                        drop(texture);
                        drop(overlay);
                        let mut pending = PENDING_PRESENTS.lock().unwrap_or_else(|e| e.into_inner());
                        *pending = pending.saturating_sub(1);
                        PRESENT_CV.notify_all();
                    }
                    SubmitJob::Sync(pair) => {
                        let (lock, cv) = &*pair;
                        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                        *done = true;
                        cv.notify_all();
                    }
                }
            }
        });
        let _ = std::thread::Builder::new().name("victory metal completion".into()).spawn(|| {
            raise_priority();
            // (Never waits for what it is itself to do.)
            let _pays = super::unpaid::Pays::begin();
            let Some(m) = super::metal() else { return };
            loop {
                let next = {
                    let mut c = COMPLETION.lock().unwrap_or_else(|e| e.into_inner());
                    while c.owed.is_empty() {
                        c = OWING.wait_timeout(c, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
                        if c.owed.is_empty() {
                            drop(c);
                            let mut s = state();
                            if !s.held.is_empty() {
                                // Held work whose waits a title store may meet.
                                pump(&mut s);
                            }
                            c = COMPLETION.lock().unwrap_or_else(|e| e.into_inner());
                        }
                    }
                    c.owed.front().map_or(0, |(serial, _)| *serial)
                };
                m.wait(next, Duration::from_millis(100));
                if complete() {
                    let mut s = state();
                    pump(&mut s);
                }
            }
        });
    });
}

/// Carries a segment boundary's `need_barrier` across empty segments so a
/// barrier requested on an empty segment still fires before the next non-empty
/// segment in the same batch.
fn step_barrier(any_commands: bool, pending_barrier: &mut bool, need_barrier: bool, has_commands: bool) -> bool {
    if need_barrier {
        *pending_barrier = true;
    }
    if !has_commands {
        return false;
    }
    let emit = any_commands && *pending_barrier;
    *pending_barrier = false;
    emit
}

/// Empty batches and fence signals may pay immediately only once both the GPU
/// has reached `last` and no earlier serial's writes/signals are still queued
/// in `owed` waiting for the completion thread to pay them, or taken from it
/// and being paid by another thread ([`settle`]). The submit worker pays so
/// without [`PAYING`], which is right only while it alone adds to `owed`: what
/// another thread added meanwhile could be paid before it.
fn can_pay_immediately(c: &CompletionState, completed: u64) -> bool {
    c.owed.is_empty() && c.paying == 0 && completed >= c.last
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failed submission of the uploads' stream is said the first time
    /// and every 64th after it.
    #[test]
    fn a_failed_submission_of_uploads_is_said_first_and_every_64th() {
        let said: Vec<u64> = (1..=200).filter(|&n| upload_failure_said(n)).collect();
        assert_eq!(said, [1, 64, 128, 192]);
    }

    /// `VICTORY_METAL_FIRST_PIECE=1`: whether the GPU has nothing to run when
    /// the worker takes a job, or always something, the same commands go in
    /// the same order, with the same marks and signals behind them; only the
    /// command buffers' ends differ.
    #[test]
    fn a_piece_sent_alone_changes_no_command_and_no_order() {
        use super::super::first_piece::Worker;
        // What each piece does is told by its number; no barrier of its own.
        let words = |n: u64, len: u64| {
            let mut s = super::super::Stream::default();
            (0..len).for_each(|k| s.fill(n, k, 16, 1));
            s
        };
        let batch = |n: u64, len: u64| SubmitJob::Batch {
            seq: n,
            words: words(n, len).sealed().to_vec(),
            keep_bytes: vec![vec![u128::from(n)]],
            owed: Owed { pending_ids: vec![n], ..Default::default() },
        };
        let jobs = || {
            let uploads = |n| SubmitJob::Uploads { seq: n, stream: words(n, 2), staging: Vec::new(), since: Since::default() };
            // (Two of 6,000 fills of 5 words do not fit into one command buffer of 56,000.)
            VecDeque::from([
                uploads(1),
                batch(2, 40),
                batch(3, 3),
                batch(4, 6000),
                batch(5, 6000),
                SubmitJob::Signal { fence: 9, value: 1, pending_id: 100 },
                batch(6, 1),
                uploads(7),
                batch(8, 2),
                batch(9, 0),
                batch(10, 5),
                batch(11, 5),
            ])
        };
        // The jobs as sent, with the GPU `behind` serials back: the commands in order, the ids, the command buffers.
        let sent = |mut worker: Worker, behind: u64| {
            let (mut q, mut all, mut ids, mut ends, mut seq) = (jobs(), Vec::new(), Vec::new(), Vec::new(), 0);
            while !q.is_empty() {
                let serial = ends.len() as u64;
                let (job, taken) = next_job(&mut q, || worker.take(serial.saturating_sub(behind)));
                match job {
                    SubmitJob::Batch { seq: s, words, keep_bytes, owed } => {
                        assert!(s > seq, "{s} after {seq}");
                        assert_eq!(keep_bytes.len(), owed.pending_ids.len());
                        (seq, ids) = (s, [ids, owed.pending_ids].concat());
                        if words.is_empty() {
                            continue;
                        }
                        worker.sent(taken, Some(serial + 1), serial.saturating_sub(behind));
                        ends.push(s);
                        all.extend(words.into_iter().filter(|&w| w != super::super::Stream::BARRIER_WORD));
                    }
                    SubmitJob::Uploads { mut stream, .. } => all.extend_from_slice(stream.sealed()),
                    SubmitJob::Signal { pending_id, .. } => ids.push(pending_id),
                    _ => unreachable!(),
                }
            }
            (all, ids, ends)
        };
        let without = sent(Worker::off(), 0);
        assert_eq!(without.1, [2, 3, 4, 5, 100, 6, 8, 9, 10, 11]);
        assert_eq!(without.2, [4, 5, 6, 8, 11], "the command buffers, by their last pieces");
        // With work before it always unfinished the switch does nothing but for the very first.
        let busy = sent(Worker::on(), 100);
        assert_eq!((&busy.0, &busy.1), (&without.0, &without.1));
        assert_eq!(busy.2, [2, 4, 5, 6, 8, 11]);
        let idle = sent(Worker::on(), 0);
        assert_eq!((&idle.0, &idle.1), (&without.0, &without.1));
        assert_eq!(idle.2, [2, 3, 4, 5, 6, 8, 10, 11]);
    }

    #[test]
    fn empty_segment_carries_barrier_to_next_non_empty_segment() {
        let mut any_commands = false;
        let mut pending = false;

        // First non-empty segment: no prior commands -> no barrier emitted.
        assert!(!step_barrier(any_commands, &mut pending, true, true));
        any_commands = true;
        assert!(!pending);

        // Empty segment requests a barrier: nothing emitted yet, carried forward.
        assert!(!step_barrier(any_commands, &mut pending, true, false));
        assert!(pending);

        // Second empty segment without its own barrier keeps pending set.
        assert!(!step_barrier(any_commands, &mut pending, false, false));
        assert!(pending);

        // Next non-empty segment (even with need_barrier=false) emits the carried barrier.
        assert!(step_barrier(any_commands, &mut pending, false, true));
        assert!(!pending);

        // Following non-empty segment without a barrier emits none.
        assert!(!step_barrier(any_commands, &mut pending, false, true));
    }

    /// `VICTORY_PAID_BEFORE_UNMAP`: an unmapping meets the marks and the copies
    /// to come to its own memory alone, and none once they are paid. (From
    /// macbox-gdk #268, cfec6bc, GPL-3.0.)
    #[test]
    fn an_unmapping_meets_our_writes_to_its_memory_alone() {
        super::super::unpaid::TEST.set(Some(true));
        // (Addresses no other test's writes have.)
        const AT: usize = 0x7000_0000_0000;
        let marks = record_pending(vec![((AT + 0x10004) as u64, Written::Value(0x200c), 4)], Vec::new());
        let copies = record_pending_with(Vec::new(), vec![(AT + 0x30000, AT + 0x31000)], Vec::new());
        let signal = record_pending(Vec::new(), vec![(1, 2)]);
        let meets = |lo: usize, hi: usize| unpaid_to(AT + lo, AT + hi).is_some();
        assert!(any_unpaid());
        assert!(!meets(0x20000, 0x21000) && !meets(0x10008, 0x20000) && !meets(0x10000, 0x10004), "beside them");
        assert!(meets(0x10000, 0x20000) && meets(0x10007, 0x10008) && meets(0x30fff, 0x40000));
        finish_pending(&[marks]);
        assert!(!meets(0x10000, 0x20000) && meets(0x30000, 0x30001));
        // One that comes after the unmapping looked is the new memory's.
        let unpaid = unpaid_to(AT + 0x30000, AT + 0x40000).expect("the copy");
        let later = record_pending_with(Vec::new(), vec![(AT + 0x30000, AT + 0x31000)], Vec::new());
        finish_pending(&[copies]);
        let started = Instant::now();
        unpaid.wait();
        assert!(started.elapsed() < Duration::from_millis(500), "waited for a later one");
        finish_pending(&[later, signal]);
        assert!(!meets(0, 0x40000));
        super::super::unpaid::TEST.set(None);
    }

    /// The same, by another thread's payment: an unmapping returns only after
    /// it, however long it takes; a thread that pays does not wait for itself.
    #[test]
    fn an_unmapping_waits_for_another_threads_payment() {
        super::super::unpaid::TEST.set(Some(true));
        const AT: usize = 0x7000_1000_0000;
        let id = record_pending(vec![(AT as u64, Written::Value(1), 8)], Vec::new());
        {
            let _pays = super::super::unpaid::Pays::begin();
            assert!(unpaid_to(AT, AT + 4096).is_none(), "a thread that pays");
        }
        let unpaid = unpaid_to(AT, AT + 4096).expect("the mark");
        let paid = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(150));
                paid.store(true, Ordering::Release);
                finish_pending(&[id]);
            });
            unpaid.wait();
            assert!(paid.load(Ordering::Acquire), "went on before the payment");
        });
        super::super::unpaid::TEST.set(None);
    }

    /// And through the queue, as the title does it: a page of a heap is
    /// unmapped and another mapped at its address with a mark, or a copy, of
    /// ours still to come. Waited for, it lands in the first page; with the
    /// switch at 0 in the second, over the title's data. (From macbox-gdk
    /// #268, cfec6bc, GPL-3.0.)
    #[test]
    fn a_remapping_does_not_send_our_write_to_the_next_page() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        let name = "a_remapping_does_not_send_our_write_to_the_next_page";
        if super::super::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge");
            return;
        }
        const PAGE: usize = 64 << 10;
        const DATA: u64 = 0x1234_5678_9abc_def0;
        static COPY: [u8; 8] = [0x0c, 0x20, 0, 0, 0x0c, 0x20, 0, 0];
        for (copied, waits) in [(false, true), (true, true), (false, false), (true, false)] {
            let heap = crate::alias::MetalPhysicalHeap::new(2 * PAGE).expect("a heap");
            // SAFETY: a reservation of ours; both physical pages outlive the view.
            let base = unsafe { VirtualAlloc(std::ptr::null(), PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
            assert_ne!(base, 0);
            // SAFETY: committed, and inside the heap.
            unsafe {
                assert!(heap.alias_view(base, 0, PAGE));
                ((heap.cpu_address() + PAGE) as *mut u64).write(DATA);
            }
            let (handle, offset, gpu) = heap.slice(0);
            super::super::memory::wrap_slice(base, PAGE, handle, offset, gpu);
            // The submit worker stands still, a list that only writes behind it.
            let pause = Arc::new((Mutex::new(false), Condvar::new()));
            let held = pause.0.lock().unwrap();
            enqueue_submit(SubmitJob::Sync(pause.clone()));
            let segment = if copied {
                Segment::copying(base, &COPY)
            } else {
                let mut s = Segment::default();
                s.after.push((base as u64, Written::Value(0x200c_0000_200c), 8));
                s
            };
            {
                let mut s = state();
                s.held.push(base, Item::Segment(Arc::new(segment), Vec::new()));
                pump(&mut s);
            }
            let (tell, told) = std::sync::mpsc::channel();
            std::thread::scope(|s| {
                let heap = &heap;
                s.spawn(move || {
                    super::super::unpaid::TEST.set(Some(waits));
                    super::super::memory::unwrap_deferred(base, PAGE);
                    // SAFETY: the view's other physical page.
                    assert!(unsafe { heap.alias_view(base, PAGE, PAGE) });
                    tell.send(()).unwrap();
                });
                // Time for a remapping that waits for nothing to be done first.
                let early = told.recv_timeout(Duration::from_millis(300)).is_ok();
                assert_eq!(early, !waits, "copied {copied}: whether it waited");
                drop(held);
            });
            flush_submits();
            // (Nothing left for the GPU: the completion thread's writes.)
            let until = Instant::now() + Duration::from_secs(5);
            while PENDING.lock().unwrap().iter().any(|e| e.meets(base, base + PAGE) != Met::default()) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            // SAFETY: both pages are live, and nothing writes them now.
            let (first, second) = unsafe { ((heap.cpu_address() as *const u64).read(), (base as *const u64).read()) };
            if waits {
                assert_eq!((first, second), (0x200c_0000_200c, DATA), "copied {copied}: in the first page, the title's data as it was");
            } else {
                assert_eq!(second, 0x200c_0000_200c, "copied {copied}: without the wait it went to the next page");
            }
            // SAFETY: ours, no longer used.
            unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
        }
    }

    #[test]
    fn fifo_completion_waits_while_earlier_owed_entries_remain_unpaid() {
        let mut c = CompletionState { owed: VecDeque::new(), last: 5, paying: 0 };
        assert!(can_pay_immediately(&c, 5));
        assert!(!can_pay_immediately(&c, 4));

        // Even once GPU completed >= last, queued unpaid writes/signals must go first.
        owe(&mut c.owed, 5, Owed { signals: vec![(1, 10)], ..Default::default() });
        assert!(!can_pay_immediately(&c, 5));
        assert!(!can_pay_immediately(&c, 99));

        // And those another thread took and is still paying.
        c.owed.pop_front();
        c.paying = 1;
        assert!(!can_pay_immediately(&c, 99));
        c.paying = 0;
        assert!(can_pay_immediately(&c, 5));
    }

    /// Several threads looking for what is finished at once, with the submit
    /// worker paying by itself what it finds nothing before: everything is
    /// paid once, in the order of the serials, and a thread that looked while
    /// nothing was due goes on.
    #[test]
    fn what_finished_serials_owe_is_paid_in_order_by_many_threads() {
        const SERIALS: u64 = 3000;
        let paying = Mutex::new(());
        let completion = Mutex::new(CompletionState { owed: VecDeque::new(), last: 0, paying: 0 });
        let (done, paid) = (AtomicU64::new(0), Mutex::new(Vec::new()));
        // A payment: long at times (a copy into title memory), then told of.
        let pay = |o: &mut Owed| {
            if o.serial % 7 == 0 {
                std::thread::sleep(Duration::from_micros(50));
            } else if o.serial % 3 == 0 {
                std::thread::yield_now();
            }
            paid.lock().unwrap().push(o.serial);
        };
        let mut alone = 0;
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    while paid.lock().unwrap().len() < SERIALS as usize {
                        settle(&paying, &completion, || done.load(Ordering::Acquire), pay);
                    }
                });
            }
            for serial in 1..=SERIALS {
                let mut owed = Owed { serial, ..Default::default() };
                let mut c = completion.lock().unwrap();
                // (Every tenth comes when all before it is paid.)
                while serial % 10 == 0 && !can_pay_immediately(&c, done.load(Ordering::Acquire)) {
                    drop(c);
                    std::thread::yield_now();
                    c = completion.lock().unwrap();
                }
                if serial % 2 == 0 && can_pay_immediately(&c, done.load(Ordering::Acquire)) {
                    // (An empty batch behind the last serial, as the worker's.)
                    drop(c);
                    alone += 1;
                    pay(&mut owed);
                    continue;
                }
                c.last = serial;
                owe(&mut c.owed, serial, owed);
                drop(c);
                done.store(serial, Ordering::Release);
                if serial % 5 == 0 {
                    std::thread::sleep(Duration::from_micros(60));
                }
            }
        });
        let paid = paid.into_inner().unwrap();
        let first = paid.windows(2).find(|w| w[0] > w[1]);
        assert_eq!((paid.len() as u64, first), (SERIALS, None), "told of a later one first");
        assert!(alone >= SERIALS / 10, "{alone} paid by the worker at once");
        assert_eq!(completion.lock().unwrap().paying, 0);
    }
}
