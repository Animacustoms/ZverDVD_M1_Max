//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones Grand Theft Auto VI calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination (an address, or physical pages). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use victory_formats::bcpack::Tables;
use victory_formats::zlib;

use super::xasync::{E_INVALIDARG, E_NOINTERFACE, E_NOTIMPL, E_OUTOFMEMORY, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put, text};
use crate::{HleModule, hle_export};

// mac: `VICTORY_DSTORAGE_INFLATE_CACHE=<MiB>`, inflated zlib requests kept.
mod arm;
mod enqueue;
mod inflate_cache;
mod stats;
// mac: what the reads did inside a pause of the title's world (`VICTORY_DSTORAGE_STATS=1` with `VICTORY_PAUSE_WATCH=1`).
mod pause_reads;
// mac: the reads by half of `VICTORY_METAL_AB=read` (the workers' priority).
mod read_halves;
mod store;
mod unpack;

/// mac: `VICTORY_MEMORY_LEDGER`'s process line: this module's CPU caches.
pub fn ledger_parts() {
    victory_gpu::ledger_cpu_part("inflate cache", inflate_cache::held);
}

/// The factory interface Grand Theft Auto VI asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    tracing::info!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let generation = FILE_GENERATIONS.fetch_add(1, Ordering::Relaxed) + 1;
    // mac (`VICTORY_DSTORAGE_STORE`): the file as the store tells it apart.
    let id = store::asked().and_then(|_| store::FileId::of(&name, &file));
    let file =
        Instance::create(Object::new("dstorage file", &FILE_VTABLE), File { file, path: name, generation, id, helper: Default::default() });
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::info!(
        capacity,
        name = text(name).unwrap_or_default(),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries },
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus the queue's options, which Grand Theft Auto VI sets to 1.
/// The console SDK's header: bit 0 is "auto-submit disabled", so the queue
/// waits for the title's Submit instead of submitting itself half full
/// (honoured with [`options_on`]).
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    options: u64,
}

/// [`QueueDesc::options`]: the queue submits only at the title's Submit.
const AUTO_SUBMIT_DISABLED: u64 = 1;

/// mac: `VICTORY_DSTORAGE_OPTIONS=1` (off by default): a queue created
/// with auto-submit disabled is not submitted half full, only at the
/// title's Submit (and when it is full while the title waits to enqueue,
/// which it could not get out of otherwise). Without it every queue
/// submits itself half full, holding back its reads into physical pages,
/// whose page lists the title may not have written yet.
fn options_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_DSTORAGE_OPTIONS").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "VICTORY_DSTORAGE_OPTIONS=1: DirectStorage queues created with auto-submit disabled wait for the title's Submit"
            );
        }
        on
    })
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name).unwrap_or_default();
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        options = desc.options,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let mut lane = Lane::new(desc.priority, desc.capacity);
    lane.auto_submit = auto_submits(options_on(), desc.options);
    // mac (`VICTORY_DSTORAGE_STAGE=1`): the queue's own staging of commands.
    let stage = stage_on().then(|| Stage::new(lane.capacity, lane.auto_submit));
    lane.stage = stage.clone();
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(Object::new("dstorage queue", &QUEUE_VTABLE), Queue { id, stage }),
    )
}

/// Grand Theft Auto VI asks for 32 MiB and stops if this fails.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    tracing::info!(size, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        scheduler.lock().staging = u64::from(size);
    }
    S_OK
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),            // 0x18 (2020: queue creation)
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

struct File {
    file: std::fs::File,
    /// As the title named it (diagnostics).
    path: String,
    /// mac: this open's number, never given twice in a run: what the
    /// inflate cache keys a file by (`VICTORY_DSTORAGE_INFLATE_CACHE`), since
    /// an object's address may be a later open's.
    generation: u64,
    /// mac: its path, size and modification time, for the store
    /// (`VICTORY_DSTORAGE_STORE`); none without it.
    id: Option<store::FileId>,
    /// mac (`VICTORY_DSTORAGE_UNPACK`): its number with the helper process in
    /// use, named to it at the first read sent there; a new helper gives a new one.
    helper: victory_unpack::keeper::Named,
}

/// The last [`File::generation`] given.
static FILE_GENERATIONS: AtomicU64 = AtomicU64::new(0);

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let entries = &unsafe { &*this }.state.entries;
    entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire))
}

/// Grand Theft Auto VI polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    let done = status_result(this, index) != E_PENDING;
    if !done {
        stats::pending_poll();
    } else if stats::on()
        // SAFETY: an array we created and the title still holds.
        && let Some(entry) = unsafe { &*this }.state.entries.get(index as usize)
    {
        stats::entry_seen(std::ptr::from_ref(entry) as usize);
        stats::status_seen(std::ptr::from_ref(entry) as usize);
        // mac (with `VICTORY_PAUSE_WATCH=1`, [`pause_reads`]): the first look, for a pause's lines.
        pause_reads::seen(std::ptr::from_ref(entry) as usize);
    }
    done
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
    /// mac (`VICTORY_DSTORAGE_STAGE=1`): its staging of commands; `None`
    /// without the switch.
    stage: Option<Arc<Stage>>,
}

/// mac (`VICTORY_DSTORAGE_STAGE=1`, off by default): a queue's own staging
/// of the commands the title enqueues, from WinMac ab1d7f8
/// (`crates/winmac-hle/src/modules/dstorage.rs`, GPL-3.0-or-later: its
/// `Queue::unsubmitted`, `active` and `closed`, there with
/// `WINMAC_DSTORAGE_BATCH`).
///
/// Without it every enqueue takes the scheduler's lock, which the workers
/// take to start and to finish every read. In a pause of the world the
/// title's one thread enqueues about 2,500 reads for 1.3 s (a review of
/// 22 December). With it an enqueue into a queue that has room takes only
/// this queue's lock, which no worker takes; the commands go on to the
/// scheduler, in their order, where they went before: when half the queue
/// is enqueued and it submits itself, at the title's Submit, and when the
/// queue is full (then the enqueue goes the usual way and waits as ever).
/// The commands, their order and numbers, what is held for the title's
/// Submit, the status entries and the close are the scheduler's as before:
/// a command only reaches it later, and never after one enqueued behind it.
///
/// The lock order is this queue's lock, then the scheduler's. The counts
/// are the scheduler's own, left here under its lock after every change
/// ([`Lane::mirror`]): one that is behind is only too high (a read finished
/// since), and sends the enqueue the usual way.
struct Stage {
    /// Enqueued here, not yet with the scheduler.
    commands: Mutex<Vec<Command>>,
    capacity: usize,
    auto_submit: AtomicBool,
    /// The lane's entries ([`Lane::entries`]) and, of them, those enqueued
    /// and not submitted.
    active: AtomicUsize,
    unsubmitted: AtomicUsize,
    closed: AtomicBool,
}

// SAFETY: as for `Lane`: the commands' pointers are the title's, used by one
// thread at a time under the lock.
unsafe impl Send for Stage {}
// SAFETY: as above.
unsafe impl Sync for Stage {}

impl Stage {
    fn new(capacity: usize, auto_submit: bool) -> Arc<Stage> {
        Arc::new(Stage {
            commands: Mutex::new(Vec::new()),
            capacity,
            auto_submit: AtomicBool::new(auto_submit),
            active: AtomicUsize::new(0),
            unsubmitted: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Command>> {
        self.commands.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// mac: whether `VICTORY_DSTORAGE_STAGE=1` is set (read once; said once).
fn stage_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_DSTORAGE_STAGE").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "VICTORY_DSTORAGE_STAGE=1: DirectStorage enqueues are staged by queue, past the scheduler's lock, until the queue submits itself, the title's Submit or a full queue"
            );
        }
        on
    })
}

/// mac: closes a queue: what its stage holds is dropped with the rest.
fn close_queue(queue: &Queue) {
    let staged = queue.stage.as_ref().map(|stage| {
        stage.closed.store(true, Ordering::Release);
        std::mem::take(&mut *stage.lock())
    });
    close_lane(queue.id);
    staged.iter().flatten().for_each(drop_unrun);
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_queue(self);
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed.
    work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const COST: [u64; 3] = [100, 10, 1];
/// `VICTORY_DSTORAGE_BATCH=1`: how many smaller batches of a class may finish
/// ahead of one that waits before that one goes first.
const MAX_BATCH_BYPASS: u64 = 8;
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit.
    staged: u64,
    staging: u64,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 3],
    now: u64,
    lane_now: [u64; 3],
    /// Since the last debug summary: requests, bytes written, time spent
    /// running them.
    done: (u64, u64, std::time::Duration),
    refused: u64,
    /// BCPack bytes written and time spent on them.
    bcpack: (u64, std::time::Duration),
    /// Requests into physical pages.
    pages: u64,
    since: Option<std::time::Instant>,
    /// mac: commands keep the sequence numbers of their enqueue order while
    /// held ([`order_on`], `VICTORY_DSTORAGE_ORDER=1`; Native-Victory-macOS
    /// f28024f6).
    ordered: bool,
    /// mac: Submits that released held commands after reads queued behind
    /// them were numbered, and the reads and status entries they released
    /// (with [`Lanes::ordered`] these keep their place, else they go
    /// behind the later reads).
    overtaken: [u64; 3],
    /// mac (`VICTORY_DSTORAGE_UNPACK`): running reads the helper process was
    /// late with or lost, and when a worker first took each: the workers' to
    /// run before any that waits.
    returned: VecDeque<(Job, std::time::Instant)>,
    /// mac: `VICTORY_DSTORAGE_STATS=1`, the lag line ([`stats`]).
    stats: Option<Box<stats::Stats>>,
    /// mac: `VICTORY_METAL_AB=read`, the reads by half ([`read_halves`]).
    by_half: Option<Box<read_halves::ReadHalves>>,
    /// mac: batches are read shortest first ([`batch_on`]), and the batches
    /// whose last read has started, by class: the age of one that waits.
    batched: bool,
    batch_completions: [u64; 3],
    /// mac (`VICTORY_DSTORAGE_BATCH=oldest`, [`batch_order`]): the oldest
    /// batch first; and for the "dstorage order" line, since the last: the
    /// reads started, those at which the two orders chose different queues,
    /// and by queue the reads started while another queue's batch was older.
    oldest: bool,
    order: [u64; 2],
    beside: HashMap<u64, u64>,
}

/// The bytes a request counts for among the queues.
fn request_size(request: &Request) -> u64 {
    u64::from(request.destination_size.max(request.source_size)).max(1)
}

/// mac: whether the reads of one class go batch by batch: a batch is the
/// reads before a status entry, which is what the title waits for. Only with
/// `VICTORY_DSTORAGE_BATCH=1`. Without it the queues of a class take turns by
/// bytes, so with many queues busy every batch ends late; with it the batch
/// with the fewest bytes left goes first, and one passed by
/// [`MAX_BATCH_BYPASS`] others before anything else. The same reads by the
/// same workers; a queue's own order, and the classes' shares, are as they
/// were. From the WinMac port (525a124, GPL-3.0, `WINMAC_DSTORAGE_BATCH`),
/// without its queues' own staging of commands.
fn batch_on() -> bool {
    batch_order() != 0
}

/// `VICTORY_DSTORAGE_BATCH`: 0 unset, 1 the batch with the fewest bytes
/// left first (`=1`), 2 the oldest batch first (`=oldest`, mac, off by
/// default).
///
/// `=oldest`: the title takes its status entries strictly oldest first (it
/// polls the oldest it sent), so a batch done ahead of an older one waits
/// for that one whatever its size, and the shortest-first order of `=1`
/// leaves a long old batch for last. With `=oldest`, among the queues of
/// the class chosen (the choice of the class is as before) whose reads
/// have a status entry behind them, the one whose entry has the smallest
/// number goes first: the number is the order of the title's enqueues over
/// all queues (`Lanes::next_seq`, with `VICTORY_DSTORAGE_ORDER=1` given at
/// the enqueue). Reads with no entry behind them yet go by the rule of
/// `=1` whole: by bytes, and ahead of everything once passed by
/// [`MAX_BATCH_BYPASS`] batches (the title may stand at a full queue until
/// they go). The same reads by the same workers; the status entries'
/// order and the data are the same.
fn batch_order() -> u8 {
    static ORDER: OnceLock<u8> = OnceLock::new();
    *ORDER.get_or_init(|| {
        let value = std::env::var("VICTORY_DSTORAGE_BATCH").ok();
        match value.as_deref().map(str::trim) {
            Some("1") => {
                tracing::info!(
                    "VICTORY_DSTORAGE_BATCH=1: DirectStorage reads the batch with the fewest bytes left first (at most {MAX_BATCH_BYPASS} ahead of one that waits)"
                );
                1
            }
            Some("oldest") => {
                tracing::info!(
                    "VICTORY_DSTORAGE_BATCH=oldest: DirectStorage reads the batch whose status entry the title sent first, among the queues of a \
                     class; reads with no entry behind them yet as with =1"
                );
                2
            }
            None | Some("" | "0") => 0,
            Some(other) => {
                tracing::warn!("VICTORY_DSTORAGE_BATCH={other}: unknown (1, oldest): off");
                0
            }
        }
    })
}

/// The "dstorage order" line (`VICTORY_DSTORAGE_STATS=1` with
/// `VICTORY_DSTORAGE_BATCH`): `order`: the reads started and those at which
/// the oldest-first and the shortest-first order chose different queues;
/// `beside`: by queue, the reads started while a batch of another queue (of
/// any class) had an older status entry: what goes beside the order of the
/// title's entries (another class, reads with no entry behind them, a queue
/// the title does not take in that order). `ahead`: the status entries
/// written while an older one was not, that the title has looked at since
/// the last line, and the ms they waited for the look in all.
fn order_line(oldest: bool, order: [u64; 2], beside: HashMap<u64, u64>, ahead: (u64, f64)) -> String {
    let mut beside: Vec<(u64, u64)> = beside.into_iter().collect();
    beside.sort_by_key(|&(id, n)| (std::cmp::Reverse(n), id));
    let all: u64 = beside.iter().map(|&(_, n)| n).sum();
    let named: Vec<String> = beside.iter().take(6).map(|(id, n)| format!("queue {id} {n}")).collect();
    format!(
        "dstorage order (VICTORY_DSTORAGE_BATCH={}): reads started {}; at {} of them the oldest batch {} passed by a shorter one (the two orders \
         chose different queues); status entries written ahead of an older one and looked at since: {}, they waited {:.0} ms for the look \
         in all; reads started while another queue's batch was older {all}{}{}",
        if oldest { "oldest" } else { "1" },
        order[0],
        order[1],
        if oldest { "would have been" } else { "was" },
        ahead.0,
        ahead.1,
        if named.is_empty() { String::new() } else { format!(": {}", named.join(", ")) },
        if beside.len() > 6 { format!(", and {} more queues", beside.len() - 6) } else { String::new() }
    )
}

/// A queue's place among the busy queues of its class ([`Lanes::start`]
/// takes the least): by the order `oldest` or the one of `=1`. `passed`:
/// its batch was passed by [`MAX_BATCH_BYPASS`] others; `status`: the entry
/// behind its first reads, `remaining` the bytes before that; `clock` the
/// queue's bytes started; `first` its first read; `id` the queue.
type BatchKey = (u8, u64, u64, u64, u64);
fn batch_key(oldest: bool, passed: bool, status: Option<u64>, remaining: u64, clock: u64, first: u64, id: u64) -> BatchKey {
    match status {
        // mac (`=oldest`): by the entry's number, whatever passed it.
        Some(status) if oldest => (1, status, remaining, first, id),
        // Passed by enough others: the oldest such first. (Reads with no
        // entry behind them too: a batch of more than half a queue is
        // submitted before its entry comes, and the title may stand at the
        // full queue until they go.)
        status if passed => (0, status.unwrap_or(first), remaining, first, id),
        Some(status) => (1, remaining, status, first, id),
        // Reads nothing waits for yet take turns by bytes.
        None => (2, clock, first, first, id),
    }
}

/// mac: whether DirectStorage commands keep the sequence numbers of their
/// enqueue order while a queue that submitted itself holds them (from
/// Native-Victory-macOS f28024f6, their issue #550): only with
/// `VICTORY_DSTORAGE_ORDER=1`. Without it a held read into physical pages,
/// and a status entry behind it, are numbered only at the title's Submit:
/// after plain reads queued later, so held reads start after those, and a
/// status entry waits for later reads and can report their failure.
/// mac (`VICTORY_DSTORAGE_WORKERS=<primary>[+<burst>]`, e.g. `2+2`; unset:
/// one worker a core and no burst workers, as ever): how many threads run
/// the reads. From vodka-macos ee7f16f (`larp-hle` `dstorage.rs`) and WinMac
/// ab1d7f8 (`winmac-hle` `dstorage.rs`, `dstorage_worker_split`), both
/// GPL-3.0-or-later, which run 2 workers at normal priority and 2 below it
/// that take work only when reads have piled up, so that a burst of reads
/// does not take the cores from the title's own threads. Theirs: the split
/// in two kinds, the burst workers' priority, and the pile at which they
/// work (twice the primaries, 4 at least). Ours: the numbers come from the
/// switch alone, and the burst workers wait on the same signal as the
/// others (every wake here wakes all workers) and look at the pile then.
/// `None`: not asked for, or not such a value (said).
fn workers_asked() -> Option<(usize, usize)> {
    let value = std::env::var("VICTORY_DSTORAGE_WORKERS").ok()?;
    let asked = workers_from(&value);
    if asked.is_none() && !matches!(value.trim(), "" | "0") {
        tracing::warn!("VICTORY_DSTORAGE_WORKERS={value}: not <primary>[+<burst>] (1 to 64, 0 to 16): one worker a core, as without it");
    }
    asked
}

/// The workers a value of the switch asks for: primaries (1 to 64) and
/// burst workers (0 to 16).
fn workers_from(value: &str) -> Option<(usize, usize)> {
    let (primary, burst) = value.trim().split_once('+').unwrap_or((value.trim(), "0"));
    let (primary, burst) = (primary.trim().parse::<usize>().ok()?, burst.trim().parse::<usize>().ok()?);
    ((1..=64).contains(&primary) && burst <= 16).then_some((primary, burst))
}

/// The reads waiting at which the burst workers work, for `primary` primaries.
fn burst_pile(primary: usize) -> usize {
    (primary * 2).max(4)
}

fn order_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_DSTORAGE_ORDER").is_some_and(|v| v != "0");
        if on {
            tracing::info!(
                "VICTORY_DSTORAGE_ORDER=1: held DirectStorage reads and status entries keep their enqueue order"
            );
        }
        on
    })
}

/// Whether a queue created with `options` submits itself half full;
/// `honoured`: [`options_on`].
fn auto_submits(honoured: bool, options: u64) -> bool {
    !(honoured && options & AUTO_SUBMIT_DISABLED != 0)
}

/// A queue's requests in the scheduler.
struct Lane {
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Left out when the queue submitted itself, until the title's Submit:
    /// reads into physical pages and the status entries behind them, with
    /// the sequence numbers of their enqueue order when
    /// [`Lanes::ordered`] (else `None`: numbered at the Submit).
    held: Vec<(Option<u64>, Command)>,
    /// mac: a read was numbered while this lane held a read (queued later
    /// than it), since the last Submit that released the held ones.
    overtaken: bool,
    /// Submitted, by sequence number: reads not started, status entries
    /// not written, reads running, and failures not yet reported.
    reads: BTreeMap<u64, Request>,
    statuses: BTreeMap<u64, Status>,
    running: BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    closed: bool,
    /// Whether the queue submits itself half full (unless the title
    /// disabled that, [`options_on`]).
    auto_submit: bool,
    /// mac ([`Lanes::batched`]): the first status entry with reads ahead of it
    /// not started (`None`: the title has queued none behind them yet), their
    /// bytes, and the class's finished batches when they became the first
    /// (`None`: no read waits).
    head_batch_status: Option<u64>,
    head_batch_remaining: u64,
    head_batch_epoch: Option<u64>,
    /// mac (`VICTORY_DSTORAGE_STATS=1`): the bytes read since the last status
    /// entry, and the entries written since the scheduler last took them:
    /// microseconds from queued to written, and their batch's bytes.
    batch_bytes: u64,
    written: Vec<(u32, u64)>,
    /// mac (`VICTORY_DSTORAGE_STAGE=1`): the queue's stage, for the counts
    /// left there ([`Lane::mirror`]); `None` without the switch.
    stage: Option<Arc<Stage>>,
}

// SAFETY: requests point into title memory and our own objects, which stay
// valid until the title has seen them complete; status arrays count their
// references atomically.
unsafe impl Send for Lane {}

/// A read a worker runs.
struct Job {
    lane: u64,
    seq: u64,
    request: Request,
    staging: u64,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: STAGING,
                    starved: false,
                    clock: [0; 3],
                    now: 0,
                    lane_now: [0; 3],
                    done: Default::default(),
                    refused: 0,
                    bcpack: Default::default(),
                    pages: 0,
                    since: None,
                    ordered: order_on(),
                    overtaken: [0; 3],
                    returned: VecDeque::new(),
                    stats: stats::on().then(Box::default),
                    by_half: super::priority::read_halves().then(Box::default),
                    batched: batch_on(),
                    batch_completions: [0; 3],
                    oldest: batch_order() == 2,
                    order: [0; 2],
                    beside: HashMap::new(),
                }),
                work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        // One worker per core.
        // mac (`VICTORY_DSTORAGE_WORKERS`): or as many as asked for, with
        // burst workers after them (`workers_asked`); primaries first, so a
        // spawn that fails leaves no burst worker without a primary.
        let asked = workers_asked();
        let (workers, burst) = asked.unwrap_or((std::thread::available_parallelism().map_or(4, |n| n.get()), 0));
        let pile = burst_pile(workers);
        let started = (0..workers + burst)
            .filter(|&i| {
                let helper = i >= workers;
                std::thread::Builder::new()
                    .name(if helper { format!("dstorage burst {i}") } else { format!("dstorage {i}") })
                    .spawn(move || {
                        if helper {
                            // (Below the others; the raise of
                            // `VICTORY_THREAD_PRIORITY` is not for them.)
                            below_normal();
                            work(scheduler, Some(pile))
                        } else {
                            super::priority::dstorage_worker();
                            work(scheduler, None)
                        }
                    })
                    .is_ok()
            })
            .count();
        match asked {
            None => tracing::info!(workers = started, "dstorage: workers"),
            Some((primary, burst)) => tracing::info!(
                workers = started,
                primary,
                burst,
                "dstorage: workers (VICTORY_DSTORAGE_WORKERS: the burst workers, below normal priority, work while {pile} reads or more wait)"
            ),
        }
        // mac (`VICTORY_DSTORAGE_UNPACK`): the helper process and its collector.
        arm::start(scheduler);
    });
    Some(scheduler)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// mac (`VICTORY_DSTORAGE_WORKERS`): the calling burst worker goes below
/// normal priority.
fn below_normal() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // SAFETY: the calling thread's own pseudo-handle.
    if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) } == 0 {
        tracing::warn!("dstorage: a burst worker's priority was not set");
    }
}

/// A worker: runs the next read of the most deserving queue.
/// mac (`VICTORY_DSTORAGE_WORKERS`): `pile` for a burst worker: it takes a
/// read only while that many or more wait; `None` for the others.
fn work(scheduler: &'static Scheduler, pile: Option<usize>) {
    let mut input = Vec::new();
    let mut lanes = scheduler.lock();
    // mac (`VICTORY_METAL_AB=read`, [`read_halves`]): whether the halves are counted, and whether this worker slept since its last read.
    let by_halves = lanes.by_half.as_deref_mut().map(|h| h.worker()).is_some();
    let mut woken = false;
    loop {
        // mac (`VICTORY_DSTORAGE_UNPACK`): a read the helper process did not bring back in time comes first.
        if let Some((job, started)) = lanes.returned.pop_front() {
            drop(lanes);
            let began = std::time::Instant::now();
            let result = execute(&job.request, &mut input);
            arm::ran_back(began.elapsed());
            lanes = complete(scheduler, &job, result, started, read_halves::By::Helper);
            continue;
        }
        let idle = pile.is_some_and(|pile| lanes.lanes.values().map(|l| l.reads.len()).sum::<usize>() < pile);
        let Some(job) = (if idle { None } else { lanes.start() }) else {
            lanes = scheduler
                .work
                .wait(lanes)
                .unwrap_or_else(|e| e.into_inner());
            woken = true;
            continue;
        };
        if let Some(by_half) = lanes.by_half.as_deref_mut() {
            by_half.taken(job.seq, std::mem::take(&mut woken), std::time::Instant::now());
        }
        drop(lanes);
        let before = if by_halves { victory_gpu::metal_thread_cpu_ns() } else { None };
        let started = std::time::Instant::now();
        // `VICTORY_MIPS_ON_CARD`: a mip handle is no memory to write; a request
        // that names one fails.
        let (job, result) = if names_handle(&job.request) {
            (job, Err(E_INVALIDARG))
        } else {
            // mac (`VICTORY_DSTORAGE_UNPACK`): a large zlib read goes to the
            // helper process; its collector ends it (`complete`), and this
            // worker takes its next read.
            match arm::offer(job, started) {
                Ok(()) => {
                    lanes = scheduler.lock();
                    if let Some(by_half) = lanes.by_half.as_deref_mut() {
                        by_half.handed(std::time::Instant::now());
                    }
                    continue;
                }
                Err(job) => {
                    let result = execute(&job.request, &mut input);
                    (job, result)
                }
            }
        };
        // mac (`VICTORY_THREAD_PRIORITY=record_feed`, one load without it): its priority as macOS has it, for the line.
        super::priority::feed_tick();
        lanes = complete(scheduler, &job, result, started, read_halves::By::Worker(before));
    }
}

/// mac (`VICTORY_METAL_AB=read`): the workers' priorities were just set to
/// half B's (`b`) or A's (`super::priority`'s thread that turns them).
pub(crate) fn halves_turned(b: bool) {
    let Some(scheduler) = scheduler() else { return };
    let line = scheduler.lock().by_half.as_deref_mut().and_then(|h| h.turned(b, std::time::Instant::now()));
    // (The pair's end: the sound decoder, above normal in both halves, may fall behind workers at highest.
    // Taken at every one, so that the line has its own pair's.)
    let sound = (!b).then(crate::modules::audio::xma_takes_by_half);
    // (Said with the lock given back.)
    if let (Some(line), Some([a, b])) = (line, sound) {
        tracing::info!(
            "{line}; the title's takes of XMA sound (all, and of them those that found the decoder behind): A {} {}, B {} {}",
            a[0],
            a[1],
            b[0],
            b[1]
        );
    }
}

/// Ends a read that was run: by its worker, or (`VICTORY_DSTORAGE_UNPACK`)
/// by the collector of what the helper process unpacked. Returns with the
/// scheduler's lock held. `by`: which of the two (for [`read_halves`]); a
/// worker with its thread's processor time as it was when it took the read.
fn complete(
    scheduler: &'static Scheduler,
    job: &Job,
    result: Result<(), HRESULT>,
    started: std::time::Instant,
    by: read_halves::By,
) -> MutexGuard<'static, Lanes> {
    // A read into a mip handle's transient buffer: its bytes are in (or
    // failed), and the buffer it completes is detiled and its upload
    // queued here, before the status entry after it is written
    // (`Lanes::finish`): a view the title writes after the status never
    // names a level whose upload is not queued. Its hold on the buffer's
    // memory goes with it.
    if let Some(into) = take_hold(&job.request) {
        victory_gpu::mips::landed(into, result.is_ok());
    }
    // mac (`VICTORY_PAGER_ARENA=1`; one load without it): the read no longer writes its block of the arena.
    pager_read(&job.request, false);
    arm::tick();
    // mac (`VICTORY_METAL_AB=read`): the worker's processor time for the read, the detiling just above in it
    // (a review's finding: read before it, that work passed for a wait).
    let by = match by {
        read_halves::By::Worker(Some(before)) => {
            read_halves::By::Worker(victory_gpu::metal_thread_cpu_ns().map(|now| now.saturating_sub(before)))
        }
        by => by,
    };
    let asked = super::priority::read_halves().then(std::time::Instant::now);
    let mut lanes = scheduler.lock();
    if let (Some(asked), Some(by_half)) = (asked, lanes.by_half.as_deref_mut()) {
        let now = std::time::Instant::now();
        by_half.done(job.seq, by, u64::from(job.request.destination_size), now.saturating_duration_since(asked), now);
    }
    lanes.finish(job, result);
    lanes.count(job, started);
    if std::mem::take(&mut lanes.starved) {
        scheduler.work.notify_all();
    }
    scheduler.finished.notify_all();
    lanes
}

impl Lanes {
    /// Counts a finished request; every 5 s a debug line sums them up.
    fn count(&mut self, job: &Job, started: std::time::Instant) {
        if super::read_stats::on() {
            super::read_stats::add(source_name(&job.request), u64::from(job.request.source_size));
        }
        let (requests, bytes, busy) = &mut self.done;
        *requests += 1;
        *bytes += u64::from(job.request.destination_size);
        *busy += started.elapsed();
        if job.request.options & BCPACK != 0 {
            self.bcpack.0 += u64::from(job.request.destination_size);
            self.bcpack.1 += started.elapsed();
        }
        if job.request.options & PAGE_DESTINATION != 0 {
            self.pages += 1;
        }
        if let Some(stats) = self.stats.as_deref_mut() {
            let request = &job.request;
            let place = place_of(request);
            let done = stats::Done {
                source: request.source_size,
                written: request.destination_size,
                bcpack: ((request.options & BCPACK) >> 1) as u8,
                zlib: request.options & ZLIB != 0,
                place,
            };
            let file = if place.is_some() { source_name(request) } else { "memory" };
            stats.finished(job.seq, started.elapsed(), done, file);
            // mac ([`pause_reads`]): the read in its parts, for a pause's lines.
            pause_reads::done(job.seq, started, done);
        }
        let since = *self.since.get_or_insert(started);
        let elapsed = since.elapsed();
        if elapsed.as_secs() >= 5 {
            let waiting: usize = self.lanes.values().map(|l| l.reads.len()).sum();
            if let Some(stats) = self.stats.as_deref_mut() {
                let now = stats::Now {
                    waiting,
                    running: self.lanes.values().map(|l| l.running.len()).sum(),
                    held: self.lanes.values().map(|l| l.held.len()).sum(),
                    staged: self.staged,
                    staging: self.staging,
                    staging_waits: self.refused,
                };
                let (batches, again) = (stats.batches_line(), stats.again_line());
                tracing::info!("{}", stats.line(elapsed, &now));
                tracing::info!("{batches}");
                tracing::info!("{again}");
                // mac (`VICTORY_DSTORAGE_BATCH`): the order among the queues, with either value.
                if self.batched {
                    tracing::info!(
                        "{}",
                        order_line(self.oldest, std::mem::take(&mut self.order), std::mem::take(&mut self.beside), stats::ahead_taken())
                    );
                }
            }
            let reading = READING.swap(0, Ordering::Relaxed) as f64 / 1e9;
            tracing::debug!(
                requests = *requests,
                mb_per_s = format_args!("{:.1}", *bytes as f64 / elapsed.as_secs_f64() / 1e6),
                busy_workers = format_args!("{:.2}", busy.as_secs_f64() / elapsed.as_secs_f64()),
                reading_workers = format_args!("{:.2}", reading / elapsed.as_secs_f64()),
                staging_waits = std::mem::take(&mut self.refused),
                bcpack_mb = self.bcpack.0 / 1_000_000,
                bcpack_workers = format_args!("{:.2}", self.bcpack.1.as_secs_f64() / elapsed.as_secs_f64()),
                page_destinations = std::mem::take(&mut self.pages),
                waiting,
                "dstorage: last {:.1} s",
                elapsed.as_secs_f64()
            );
            self.done = Default::default();
            self.bcpack = Default::default();
            self.since = None;
        }
    }

    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes (or, with
    /// [`Lanes::batched`], whose batch has the fewest left), if the staging
    /// buffer has room for it (or nothing else holds any).
    fn start(&mut self) -> Option<Job> {
        let busy = || self.lanes.iter().filter(|(_, l)| !l.reads.is_empty());
        let (_, class) = busy().map(|(_, l)| (self.clock[l.class], l.class)).min()?;
        let of_class = busy().filter(|(_, l)| l.class == class);
        let id = if self.batched {
            let completions = self.batch_completions[class];
            // (Each queue's key by both orders: the one in effect chooses; the other is for the line.)
            let keys: Vec<[BatchKey; 2]> = of_class
                .filter_map(|(&id, l)| {
                    let first = *l.reads.keys().next()?;
                    let passed = l.head_batch_epoch.map_or(0, |since| completions.saturating_sub(since)) >= MAX_BATCH_BYPASS;
                    Some([false, true].map(|oldest| batch_key(oldest, passed, l.head_batch_status, l.head_batch_remaining, l.clock, first, id)))
                })
                .collect();
            let chosen = |oldest: bool| keys.iter().map(|k| k[usize::from(oldest)]).min().map(|k| k.4);
            let id = chosen(self.oldest)?;
            // mac (for the "dstorage order" line): the two orders chose different queues; and the read
            // starts while a batch of another queue (of any class) is older than its own.
            self.order[0] += 1;
            self.order[1] += u64::from(chosen(!self.oldest) != Some(id));
            let own = self.lanes.get(&id).and_then(|l| l.head_batch_status);
            let eldest = self.lanes.values().filter(|l| !l.reads.is_empty()).filter_map(|l| l.head_batch_status).min();
            if eldest.is_some_and(|eldest| own.is_none_or(|own| eldest < own)) {
                *self.beside.entry(id).or_default() += 1;
            }
            id
        } else {
            of_class.filter_map(|(&id, l)| Some((l.clock, *l.reads.keys().next()?, id))).min()?.2
        };
        let lane = self.lanes.get_mut(&id)?;
        let (&seq, &request) = lane.reads.first_key_value()?;
        let staging = staging_bytes(&request);
        if self.staged > 0 && self.staged + staging > self.staging {
            self.starved = true;
            self.refused += 1;
            return None;
        }
        lane.reads.pop_first();
        lane.running.insert(seq);
        self.staged += staging;
        let size = request_size(&request);
        if self.batched {
            lane.head_batch_remaining = lane.head_batch_remaining.saturating_sub(size);
            let next = lane.reads.keys().next().copied();
            let done = lane.head_batch_status.is_some_and(|status| next.is_none_or(|next| next > status));
            self.batch_completions[class] += u64::from(done);
            if done {
                // (What follows is another batch, whether its entry is there or not.)
                lane.head_batch_epoch = None;
            }
            if done || next.is_none() {
                lane.recompute_head_batch(self.batch_completions[class]);
            }
        }
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            seq,
            request,
            staging,
        })
    }

    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        self.staged -= job.staging;
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            lane.running.remove(&job.seq);
            if let Err(hr) = result {
                lane.failures.insert(job.seq, hr);
                if let Some(stats) = self.stats.as_deref_mut() {
                    stats.failed();
                }
            }
            lane.flush();
            if let Some(stats) = self.stats.as_deref_mut() {
                stats.written(lane.written.drain(..));
            }
            lane.mirror();
        }
    }

    /// Moves a queue's enqueued commands to the workers (the title's
    /// Submit).
    fn submit(&mut self, id: u64) {
        self.submit_as(id, true);
    }

    /// As [`Lanes::submit`]; `explicit` false when a half-full queue submits
    /// itself, which leaves reads into physical pages for the title's
    /// Submit: their page lists point into the title's page table, which
    /// Grand Theft Auto VI fills for the batch in its own submit path, right
    /// before Submit (`sub_1400e88f0`), so until then they name no page or a
    /// page that now holds something else. A status entry behind a held
    /// read waits with it.
    fn submit_as(&mut self, id: u64, explicit: bool) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        // mac: with `ordered` (Native-Victory-macOS f28024f6), commands are
        // numbered in enqueue order as they leave `unsubmitted`, held ones
        // too; without it, held ones get theirs at the Submit, after reads
        // queued later.
        let ordered = self.ordered;
        let mut commands: Vec<(Option<u64>, Command)> = Vec::new();
        if explicit {
            if std::mem::take(&mut lane.overtaken) && !lane.held.is_empty() {
                let reads = lane.held.iter().filter(|(_, c)| matches!(c, Command::Read(_))).count();
                let [submits, overtaken, statuses] = &mut self.overtaken;
                *submits += 1;
                *overtaken += reads as u64;
                *statuses += (lane.held.len() - reads) as u64;
            }
            commands = std::mem::take(&mut lane.held);
        }
        for command in std::mem::take(&mut lane.unsubmitted) {
            let seq = ordered.then(|| {
                self.next_seq += 1;
                self.next_seq - 1
            });
            commands.push((seq, command));
        }
        for (seq, command) in commands {
            let hold = !explicit
                && match &command {
                    Command::Read(r) => r.options & PAGE_DESTINATION != 0,
                    Command::Status(_) if ordered => lane
                        .held
                        .iter()
                        .any(|(s, c)| *s < seq && matches!(c, Command::Read(_))),
                    Command::Status(_) => !lane.held.is_empty(),
                };
            if hold {
                lane.held.push((seq, command));
                continue;
            }
            let seq = seq.unwrap_or_else(|| {
                self.next_seq += 1;
                self.next_seq - 1
            });
            match command {
                Command::Read(request) => {
                    if lane.held.iter().any(|(_, c)| matches!(c, Command::Read(_))) {
                        lane.overtaken = true;
                    }
                    lane.reads.insert(seq, request);
                    lane.batch_bytes += request_size(&request);
                    if let Some(stats) = self.stats.as_deref_mut() {
                        stats.submitted(seq, class, lane.reads.len());
                        pause_reads::ours(seq, id, class);
                    }
                    if let Some(by_half) = self.by_half.as_deref_mut() {
                        by_half.sent(seq, std::time::Instant::now());
                    }
                }
                Command::Status(mut status) => {
                    // mac ([`pause_reads`]; one load without its switches): the batch is sent.
                    pause_reads::sent(seq, id, std::ptr::from_ref(status.entry()) as usize);
                    // mac (for the "dstorage order" line; with `VICTORY_DSTORAGE_STATS=1` alone).
                    if status.queued.is_some() {
                        stats::status_sent(seq);
                    }
                    status.batch = std::mem::take(&mut lane.batch_bytes);
                    lane.statuses.insert(seq, status);
                }
            }
        }
        lane.flush();
        if let Some(stats) = self.stats.as_deref_mut() {
            stats.written(lane.written.drain(..));
        }
        if self.batched {
            lane.recompute_head_batch(self.batch_completions[class]);
        }
        lane.mirror();
    }
}

impl Lane {
    fn new(priority: i8, capacity: u16) -> Lane {
        Lane {
            class: priority.clamp(-1, 1).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            held: Vec::new(),
            overtaken: false,
            reads: BTreeMap::new(),
            statuses: BTreeMap::new(),
            running: BTreeSet::new(),
            failures: BTreeMap::new(),
            closed: false,
            auto_submit: true,
            head_batch_status: None,
            head_batch_remaining: 0,
            head_batch_epoch: None,
            batch_bytes: 0,
            written: Vec::new(),
            stage: None,
        }
    }

    /// mac (`VICTORY_DSTORAGE_STAGE=1`; nothing without it): leaves this
    /// lane's counts with the queue's stage. Called under the scheduler's
    /// lock after whatever changes them.
    fn mirror(&self) {
        if let Some(stage) = &self.stage {
            stage.active.store(self.entries(), Ordering::Release);
            stage.unsubmitted.store(self.unsubmitted.len(), Ordering::Release);
            stage.auto_submit.store(self.auto_submit, Ordering::Release);
            if self.closed {
                stage.closed.store(true, Ordering::Release);
            }
        }
    }

    /// Looks again which status entry the first waiting read is for, and the
    /// bytes of the reads before that. The batch's age starts at `epoch`
    /// when its reads come first in the queue, the entry queued behind them
    /// or not yet, and goes on when it comes.
    fn recompute_head_batch(&mut self, epoch: u64) {
        let status = self.reads.keys().next().and_then(|&first| Some(*self.statuses.range(first + 1..).next()?.0));
        let same = self.head_batch_status.is_none() || self.head_batch_status == status;
        self.head_batch_epoch = match self.head_batch_epoch {
            _ if self.reads.is_empty() => None,
            Some(since) if same => Some(since),
            _ => Some(epoch),
        };
        self.head_batch_status = status;
        self.head_batch_remaining = status.map_or(0, |status| self.reads.range(..status).map(|(_, r)| request_size(r)).sum());
    }

    /// Requests and status entries held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len()
            + self.held.len()
            + self.reads.len()
            + self.statuses.len()
            + self.running.len()
    }

    /// Writes the status entries whose earlier reads have all finished.
    fn flush(&mut self) {
        while let Some((&seq, _)) = self.statuses.first_key_value() {
            // mac: held reads numbered before the entry (only with
            // `Lanes::ordered`; else held reads have no number yet, and the
            // entries behind them are held too).
            let held_read = self
                .held
                .iter()
                .find_map(|(s, c)| s.filter(|_| matches!(c, Command::Read(_))));
            let waiting = self.reads.keys().next().copied();
            if held_read
                .into_iter()
                .chain(waiting)
                .chain(self.running.first().copied())
                .any(|s| s < seq)
            {
                return;
            }
            let Some((_, status)) = self.statuses.pop_first() else {
                return;
            };
            let later = self.failures.split_off(&seq);
            let first = std::mem::replace(&mut self.failures, later)
                .into_values()
                .next();
            if status.queued.is_some() {
                stats::entry_written(std::ptr::from_ref(status.entry()) as usize, status.batch);
                pause_reads::written(seq);
                stats::status_written(seq, std::ptr::from_ref(status.entry()) as usize);
            }
            status
                .entry()
                .store(first.unwrap_or(S_OK), Ordering::Release);
            if let Some(queued) = status.queued {
                self.written.push((stats::micros(queued.elapsed()), status.batch));
            }
        }
    }
}

/// Bytes reserved for a file input and for the intermediate decoded by
/// zlib before BCPack. Both buffers coexist during the inflation step.
fn staging_bytes(request: &Request) -> u64 {
    let options = request.options;
    let buffered = options & (ZLIB | BCPACK | PAGE_DESTINATION) != 0;
    let input = if buffered && options & MEMORY_SOURCE == 0 {
        u64::from(request.source_size)
    } else {
        0
    };
    let intermediate = if options & ZLIB != 0 && options & BCPACK != 0 {
        u64::from(request.intermediate_size)
    } else {
        0
    };
    input + intermediate
}

/// Tells `victory_gpu::mips` that a read into a mip handle's transient buffer
/// was dropped unrun, as failed: its change does not wait for it any more
/// ([`take_hold`]). Not under the scheduler's lock: it may complete a buffer.
fn drop_unrun(command: &Command) {
    if let Command::Read(request) = command {
        // mac (`VICTORY_PAGER_ARENA=1`; one load without it): a read that will never run writes no
        // block of the arena (the source left it resting for the run).
        pager_read(request, false);
        if let Some(into) = take_hold(request) {
            victory_gpu::mips::landed(into, false);
        }
    }
}

/// Ends a queue: what was not started is dropped, and this waits for the
/// reads already running (they write title memory).
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut lanes = scheduler.lock();
    let Lanes {
        lanes: map, stats, by_half, ..
    } = &mut *lanes;
    let Some(lane) = map.get_mut(&id) else {
        return;
    };
    if let Some(stats) = stats.as_deref_mut() {
        stats.dropped(lane.reads.keys().copied());
        stats::statuses_dropped(lane.statuses.keys().copied());
    }
    if let Some(by_half) = by_half.as_deref_mut() {
        by_half.dropped(lane.reads.keys().copied(), std::time::Instant::now());
    }
    lane.closed = true;
    let mut dropped = std::mem::take(&mut lane.unsubmitted);
    dropped.extend(lane.held.drain(..).map(|(_, command)| command));
    dropped.extend(std::mem::take(&mut lane.reads).into_values().map(Command::Read));
    lane.statuses.clear(); // releases their arrays
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty()) {
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
    }
    lanes.lanes.remove(&id);
    drop(lanes);
    scheduler.finished.notify_all();
    dropped.iter().for_each(drop_unrun);
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers.
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; Grand Theft Auto VI leaves it 0.
    tag: u64,
    name: *const c_char,
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// Grand Theft Auto VI's packages need neither, so requests with them fail.

const PAGE: usize = 64 * 1024;

enum Command {
    Read(Request),
    Status(Status),
}

/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// mac (`VICTORY_DSTORAGE_STATS=1`): when the title queued it, and the
    /// bytes of the reads queued since the status entry before.
    queued: Option<std::time::Instant>,
    batch: u64,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn new(array: Array, index: u32) -> Status {
        Status { array, index, queued: stats::on().then(std::time::Instant::now), batch: 0 }
    }

    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    super::priority::ordered(false);
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    hold(&request);
    // mac (`VICTORY_PAGER_ARENA=1`; one load without it): the allocator in the pager's place is told
    // of a read into its arena, from here to its end.
    pager_read(&request, true);
    queue(this, Command::Read(request));
}

/// mac (`VICTORY_PAGER_ARENA=1`; from WinMac ab1d7f8, its two calls in
/// `dstorage.rs`): the allocator that stands in the title's pager's place
/// is told of a read with an address destination, when the queue takes it
/// (`enqueued`) and when it is over. A block of the arena given back
/// meanwhile rests until the read no longer writes it
/// (`victory_gpu::pager`, "Reads in flight").
///
/// Ours: "over" is told from the one place every read that was run ends
/// at ([`complete`]: a worker's, and one the unpacking helper's collector
/// ends, late ones too), and for a read dropped unrun ([`drop_unrun`]: its
/// queue closed). The source tells it from its worker's loop alone, and a
/// read dropped unrun kept its block resting for the run.
fn pager_read(request: &Request, enqueued: bool) {
    if victory_gpu::pager::on() && request.options & PAGE_DESTINATION == 0 && !request.destination.is_null() {
        let (at, len) = (request.destination as usize, request.destination_size as usize);
        if enqueued {
            victory_gpu::pager::read_enqueued(at, len);
        } else {
            victory_gpu::pager::read_finished(at, len);
        }
    }
}

/// `VICTORY_MIPS_ON_CARD` (a table beside the queue, so that a request stays
/// the title's plain 0x48 bytes): the holds of the requests whose address
/// destination lies in a mip handle's transient buffer
/// (`victory_gpu::mips::destination`), from their enqueue to their end, by
/// destination and size. Two requests of one destination and size hold the
/// same bytes, so either's hold serves either. From the WinMac port
/// (GPL-3.0), as what uses it is.
type Holds = HashMap<(usize, u32), Vec<victory_gpu::mips::Destination>>;
static HOLDS: Mutex<Option<Holds>> = Mutex::new(None);
/// Holds in [`HOLDS`]: with none a request's end takes no lock.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Whether `request` has an address destination the mip handles may know.
fn address_destination(request: &Request) -> bool {
    // In tests the mip handles are asked without the switch (it is read once
    // per process): a destination none of them knows is title memory.
    (cfg!(test) || victory_gpu::mips::on()) && request.options & PAGE_DESTINATION == 0 && !request.destination.is_null()
}

/// Asks where `request`'s destination lies, at its enqueue: one in a mip
/// handle's transient buffer holds the buffer's memory from here until the
/// request has run ([`take_hold`]) or is dropped unrun ([`drop_unrun`]).
fn hold(request: &Request) {
    if !address_destination(request) {
        return;
    }
    let at = request.destination as usize;
    let into = victory_gpu::mips::destination(at, request.destination_size as usize);
    if matches!(into, victory_gpu::mips::Destination::Buffer(_)) {
        let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
        holds.get_or_insert_with(HashMap::new).entry((at, request.destination_size)).or_default().push(into);
        HELD.fetch_add(1, Ordering::Release);
    }
}

/// The hold `request` took at its enqueue, if any.
fn take_hold(request: &Request) -> Option<victory_gpu::mips::Destination> {
    if HELD.load(Ordering::Acquire) == 0 || !address_destination(request) {
        return None;
    }
    let key = (request.destination as usize, request.destination_size);
    let mut holds = HOLDS.lock().unwrap_or_else(|e| e.into_inner());
    let map = holds.as_mut()?;
    let list = map.get_mut(&key)?;
    let into = list.pop();
    if list.is_empty() {
        map.remove(&key);
    }
    if into.is_some() {
        HELD.fetch_sub(1, Ordering::Release);
    }
    into
}

/// Whether `request` holds a mip handle's transient buffer as its
/// destination (it took the hold at its enqueue, [`hold`], and has it until
/// it ends): it writes memory of our own, not the title's.
fn holds_buffer(request: &Request) -> bool {
    if HELD.load(Ordering::Acquire) == 0 || !address_destination(request) {
        return false;
    }
    let key = (request.destination as usize, request.destination_size);
    HOLDS.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|map| map.contains_key(&key))
}

/// Whether `request`'s address destination is a mip handle itself.
fn names_handle(request: &Request) -> bool {
    address_destination(request) && victory_gpu::mips::is_handle(request.destination as u64)
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    queue(this, Command::Status(Status::new(array, index)));
}

/// Adds a command to the queue; blocks while the queue is full, and
/// submits on its own once half of it is enqueued, as the console does.
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return drop_unrun(&command);
    };
    // mac (`VICTORY_DSTORAGE_STATS=1`; one load without it): what this
    // enqueue takes, with its waits for the lock and for room told apart
    // (`enqueue`); counted when `timed` goes, at every way out.
    let mut timed = enqueue::begin();
    // mac (`VICTORY_DSTORAGE_STAGE=1`): into the queue's own stage where it
    // has room, past the scheduler's lock (`Stage`); a full queue goes on
    // from here the usual way, with what was staged given to the scheduler.
    // SAFETY: as above.
    let stage = unsafe { &*this }.state.stage.as_deref();
    let (command, mut lanes) = match stage {
        Some(stage) => match staged(scheduler, id, stage, command, &mut timed) {
            Some(usual) => usual,
            None => return,
        },
        None => {
            let asked = timed.as_ref().map(|_| std::time::Instant::now());
            let lanes = scheduler.lock();
            if let (Some(timed), Some(asked)) = (&mut timed, asked) {
                timed.locked(asked);
            }
            (command, lanes)
        }
    };
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            drop(lanes);
            return drop_unrun(&command); // closed: dropped (a status releases its array)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        // Full with reads held for a Submit the title cannot make while it
        // waits here: they go now, page lists as they are.
        if !lane.held.is_empty() {
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!("dstorage: a full queue's reads into physical pages start before the title's Submit");
            }
            lanes.submit(id);
            scheduler.work.notify_all();
        } else if !lane.auto_submit && !lane.unsubmitted.is_empty() {
            // mac: full of requests that wait for a Submit the title cannot
            // make while it waits here (`VICTORY_DSTORAGE_OPTIONS`).
            static WARNED: AtomicBool = AtomicBool::new(false);
            if !WARNED.swap(true, Ordering::Relaxed) {
                tracing::warn!("dstorage: a full queue with auto-submit disabled submitted before the title's Submit");
            }
            lanes.submit(id);
            scheduler.work.notify_all();
        }
        let since = timed.as_ref().map(|_| std::time::Instant::now());
        lanes = scheduler
            .finished
            .wait(lanes)
            .unwrap_or_else(|e| e.into_inner());
        if let (Some(timed), Some(since)) = (&mut timed, since) {
            timed.waited(since);
        }
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        drop(lanes);
        return drop_unrun(&command);
    };
    lane.unsubmitted.push(command);
    lane.mirror();
    if lane.auto_submit && lane.unsubmitted.len() >= (lane.capacity / 2).max(1) {
        let capacity = lane.capacity;
        submit_itself(scheduler, &mut lanes, id, capacity);
    }
}

/// A queue half full submits itself (the scheduler's lock is held).
fn submit_itself(scheduler: &Scheduler, lanes: &mut Lanes, id: u64, capacity: usize) {
    lanes.submit_as(id, false);
    scheduler.work.notify_all();
    let held = lanes.lanes.get(&id).map_or(0, |l| l.held.len());
    let n = AUTO_SUBMITS.fetch_add(1, Ordering::Relaxed) + 1;
    if n.is_power_of_two() {
        tracing::info!(
            n,
            capacity,
            held,
            "dstorage: a queue half full submitted itself; reads into physical pages wait for the title's Submit"
        );
    }
}

/// mac (`VICTORY_DSTORAGE_STAGE=1`): an enqueue into the queue's stage.
/// `None`: done (staged, with the queue submitting itself where half of it
/// is enqueued; or dropped, the queue being closed). `Some`: the queue looks
/// full; what was staged is with the scheduler, in its order, and the
/// command goes the usual way under the scheduler's lock given back.
fn staged<'a>(
    scheduler: &'a Scheduler,
    id: u64,
    stage: &Stage,
    command: Command,
    timed: &mut Option<enqueue::Timed>,
) -> Option<(Command, MutexGuard<'a, Lanes>)> {
    let clock = |timed: &Option<enqueue::Timed>| timed.as_ref().map(|_| std::time::Instant::now());
    let got = |timed: &mut Option<enqueue::Timed>, asked: Option<std::time::Instant>| {
        if let (Some(timed), Some(asked)) = (timed, asked) {
            timed.locked(asked);
        }
    };
    let asked = clock(timed);
    let mut commands = stage.lock();
    got(timed, asked);
    if stage.closed.load(Ordering::Acquire) {
        drop(commands);
        drop_unrun(&command);
        return None;
    }
    // One slot stays free, as the console's count of empty slots says.
    let room = commands.len() + stage.active.load(Ordering::Acquire) + 1 < stage.capacity.max(2);
    let half = (stage.capacity / 2).max(1);
    let itself = room
        && stage.auto_submit.load(Ordering::Acquire)
        && commands.len() + 1 + stage.unsubmitted.load(Ordering::Acquire) >= half;
    if room && !itself {
        commands.push(command);
        return None;
    }
    // (This queue's lock is kept to here: a Submit or an enqueue of another
    // thread cannot put a command of this queue before these.)
    let asked = clock(timed);
    let mut lanes = scheduler.lock();
    got(timed, asked);
    let Some(lane) = lanes.lanes.get_mut(&id).filter(|l| !l.closed) else {
        let dropped = std::mem::take(&mut *commands);
        drop(lanes);
        drop(commands);
        dropped.iter().for_each(drop_unrun);
        drop_unrun(&command);
        return None;
    };
    lane.unsubmitted.append(&mut commands);
    if !room {
        lane.mirror();
        drop(commands);
        return Some((command, lanes));
    }
    lane.unsubmitted.push(command);
    let capacity = lane.capacity;
    submit_itself(scheduler, &mut lanes, id, capacity);
    None
}

extern "system" fn submit(this: QueueRef) {
    super::priority::ordered(true);
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    // mac (`VICTORY_DSTORAGE_STAGE=1`): what the queue's stage holds goes to
    // the scheduler first, in its order; the stage's lock is kept to the
    // end, so no enqueue of another thread comes between.
    // SAFETY: as above.
    let stage = unsafe { &*this }.state.stage.as_deref();
    let mut commands = stage.map(Stage::lock);
    let mut lanes = scheduler.lock();
    if let Some(commands) = commands.as_deref_mut() {
        match lanes.lanes.get_mut(&id).filter(|l| !l.closed) {
            Some(lane) => lane.unsubmitted.append(commands),
            None => {
                let dropped = std::mem::take(commands);
                drop(lanes);
                return dropped.iter().for_each(drop_unrun);
            }
        }
    }
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len() + l.held.len());
    tracing::debug!(commands = pending, "dstorage: submit");
    let before = lanes.overtaken[0];
    lanes.submit(id);
    scheduler.work.notify_all();
    let [submits, reads, statuses] = lanes.overtaken;
    if submits != before && submits.is_power_of_two() {
        let order = if lanes.ordered { "1" } else { "off" };
        let place = if lanes.ordered { "they keep their enqueue order" } else { "they go behind the later reads" };
        tracing::info!(
            "dstorage: {submits} Submits released held commands after later reads: reads reordered {reads}, \
             statuses matched {statuses} (VICTORY_DSTORAGE_ORDER={order}: {place})"
        );
    }
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. Grand Theft Auto VI calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_queue(&unsafe { &*this }.state);
}

/// Reads, inflates and/or unpacks, and writes one request.
fn execute(request: &Request, input: &mut Vec<u8>) -> Result<(), HRESULT> {
    execute_as(request, input, bcpack_direct())
}

/// mac: `VICTORY_DSTORAGE_BCPACK_DIRECT=1` (off by default), from vodka-macos
/// e64c6ae's BCPack path (`dstorage/store.rs`), without its disk store: a
/// BCPack request's buffers are the worker's own, kept between requests
/// ([`Scratch`]), where each request allocated and zeroed new ones: the
/// inflated source of a zlib-then-BCPack request (its intermediate size, up
/// to 24 MiB) and, for a destination of scattered physical pages, the
/// unpacked bytes before they are written to the pages. BCPack is still
/// unpacked straight into the destination otherwise, as before. The bytes
/// written are the same; what it saves (allocation, zeroing, the first
/// touch of fresh pages under Rosetta) is not measured yet.
fn bcpack_direct() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_DSTORAGE_BCPACK_DIRECT").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                keep_mib = Scratch::KEEP >> 20,
                "VICTORY_DSTORAGE_BCPACK_DIRECT=1: BCPack requests reuse each worker's buffers"
            );
        }
        on
    })
}

/// A worker's buffer kept between requests (`VICTORY_DSTORAGE_BCPACK_DIRECT`):
/// grown to the largest request since, never shrunk below [`Scratch::KEEP`];
/// one larger is given back after its request.
struct Scratch(std::cell::RefCell<Vec<u8>>);

impl Scratch {
    /// The most kept per buffer and worker: two buffers a worker, so with
    /// the pool's workers a bound of its own beside the staging budget,
    /// which counts a request's intermediate only while it runs.
    const KEEP: usize = 4 << 20;

    const fn new() -> Self {
        Self(std::cell::RefCell::new(Vec::new()))
    }

    /// Runs `f` on the buffer's first `len` bytes. Bytes there may be an
    /// earlier request's: `f` reads only what it wrote.
    fn with<R>(&self, len: usize, f: impl FnOnce(&mut [u8]) -> R) -> R {
        let mut buffer = self.0.borrow_mut();
        if buffer.len() < len {
            buffer.resize(len, 0);
        }
        let result = f(&mut buffer[..len]);
        if buffer.len() > Self::KEEP {
            *buffer = Vec::new();
        }
        result
    }
}

thread_local! {
    /// The inflated source of a zlib-then-BCPack request.
    static INFLATED: Scratch = const { Scratch::new() };
    /// A BCPack request's unpacked bytes for scattered physical pages.
    static SCATTERED: Scratch = const { Scratch::new() };
}

/// The inflated bytes of a plain zlib request from a file
/// (`VICTORY_DSTORAGE_INFLATE_CACHE`): kept from before, or read and
/// inflated now and kept within `budget` (a shard's). `None` when the read
/// or the stream fails: the request then goes the usual way, which reads it
/// again and writes and reports as it always did.
fn cached_inflate(request: &Request, input: &mut Vec<u8>, budget: usize) -> Option<std::sync::Arc<Vec<u8>>> {
    // SAFETY: a file object we created (no memory source: the caller
    // checked the options); the title keeps it open.
    let generation = unsafe { &*request.source.cast::<Instance<File>>() }.state.generation;
    let key = inflate_cache::Key {
        generation,
        offset: request.offset,
        source: request.source_size,
        size: request.destination_size,
    };
    if let Some(bytes) = inflate_cache::get(&key) {
        return Some(bytes);
    }
    let source = read_source(request, input).ok()?;
    let mut data = vec![0; request.destination_size as usize];
    let n = inflate(&source, &mut data).ok()?;
    data.truncate(n);
    let data = std::sync::Arc::new(data);
    inflate_cache::keep(key, data.clone(), budget);
    Some(data)
}

/// [`execute`], with `direct`: `VICTORY_DSTORAGE_BCPACK_DIRECT`.
fn execute_as(request: &Request, input: &mut Vec<u8>, direct: bool) -> Result<(), HRESULT> {
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| {
        tracing::warn!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            source_size = request.source_size,
            destination_size = request.destination_size,
            intermediate_size = request.intermediate_size,
            tag = request.tag,
            name = text(request.name).unwrap_or_default(),
            hr = format_args!("{:#010x}", hr as u32),
            "dstorage: request failed: {why}"
        );
        hr
    };
    if options & !(ZLIB | BCPACK | PAGE_DESTINATION | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        return into_destination(request, size, |out| read_into(request, out).map(|()| size))
            .map_err(|hr| fail(hr, "copying"));
    }
    // mac (`VICTORY_DSTORAGE_INFLATE_CACHE`): a plain zlib request from a
    // file whose stream inflated before is written from what it gave.
    if options == ZLIB && inflate_cache::Key::fits(size) {
        let budget = inflate_cache::shard_budget();
        if budget > 0 && let Some(bytes) = cached_inflate(request, input, budget) {
            into_destination(request, size, |out| {
                out[..bytes.len()].copy_from_slice(&bytes);
                Ok(bytes.len())
            })?;
            tracing::trace!(offset = request.offset, size, "dstorage: request done (inflate cache)");
            return Ok(());
        }
    }
    let tables = if bc != 0 {
        Some(bcpack_tables()?)
    } else {
        None
    };
    // mac (`VICTORY_DSTORAGE_STORE`): a BCPack request from a file the
    // store holds is written from there (with `_CHECK=1` only if a decode
    // of it gives the same bytes); one it does not hold is kept after its
    // decode.
    let wanted = store::wanted(request, file_id(request));
    if let Some(wanted) = &wanted
        && let Some(stored) = wanted.get()
    {
        let bytes = stored.bytes();
        let serve = !store::check() || wanted.checked(request, bytes, decoded(request, input, bc, tables, size).as_deref());
        if serve {
            let n = bytes.len().min(size);
            into_destination(request, size, |out| {
                out[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            })?;
            tracing::trace!(offset = request.offset, size, "dstorage: request done (store)");
            return Ok(());
        }
    }
    let kept = std::cell::Cell::new(None);
    let keep = |out: &[u8]| {
        if let Some(wanted) = &wanted {
            kept.set(wanted.keep(out));
        }
    };
    let source = read_source(request, input).map_err(|hr| fail(hr, "reading the source"))?;
    let done = || {
        tracing::trace!(
            options = format_args!("{options:#x}"),
            offset = request.offset,
            size,
            "dstorage: request done"
        );
    };
    // mac (`VICTORY_DSTORAGE_BCPACK_DIRECT`): BCPack through the worker's
    // own buffers.
    if let (true, Some(tables)) = (direct, tables) {
        let unpack = |packed: &[u8]| {
            into_destination_with(request, size, Some(&SCATTERED), |out| {
                unpack::unpack(bc, packed, out, tables, || place_of(request))
                    .map(|()| {
                        keep(out);
                        out.len()
                    })
                    .map_err(|e| fail(INVALID_DATA, &e.to_string()))
            })
        };
        if options & ZLIB != 0 {
            INFLATED.with(|scratch| {
                scratch.with(request.intermediate_size as usize, |packed| {
                    let n = inflate(&source, packed).map_err(|hr| fail(hr, "zlib"))?;
                    unpack(&packed[..n])
                })
            })?;
        } else {
            unpack(&source)?;
        }
        if let Some(kept) = kept.into_inner() {
            kept.put();
        }
        done();
        return Ok(());
    }
    // The console's order: zlib first, then BCPack.
    let source = if bc != 0 && options & ZLIB != 0 {
        let mut packed = vec![0; request.intermediate_size as usize];
        let n = inflate(&source, &mut packed).map_err(|hr| fail(hr, "zlib"))?;
        packed.truncate(n);
        Cow::Owned(packed)
    } else {
        source
    };
    into_destination(request, size, |out| match tables {
        Some(tables) => unpack::unpack(bc, &source, out, tables, || place_of(request))
            .map(|()| {
                keep(out);
                out.len()
            })
            .map_err(|e| fail(INVALID_DATA, &e.to_string())),
        None => inflate(&source, out).map_err(|hr| fail(hr, "zlib")),
    })?;
    if let Some(kept) = kept.into_inner() {
        kept.put();
    }
    done();
    Ok(())
}

/// mac (`VICTORY_DSTORAGE_STORE_CHECK=1`): a BCPack request decoded anew
/// into memory of its own, to be compared with what the store holds; none
/// when the read or a stage fails.
fn decoded(request: &Request, input: &mut Vec<u8>, bc: u8, tables: Option<&Tables>, size: usize) -> Option<Vec<u8>> {
    let tables = tables?;
    let source = read_source(request, input).ok()?;
    let packed = if request.options & ZLIB != 0 {
        let mut packed = vec![0; request.intermediate_size as usize];
        let n = inflate(&source, &mut packed).ok()?;
        packed.truncate(n);
        Cow::Owned(packed)
    } else {
        source
    };
    let mut out = vec![0; size];
    unpack::unpack(bc, &packed, &mut out, tables, || place_of(request)).ok()?;
    Some(out)
}

/// The store's name for a request's file (none for a memory source, or
/// without `VICTORY_DSTORAGE_STORE`).
fn file_id(request: &Request) -> Option<&store::FileId> {
    if request.options & MEMORY_SOURCE != 0 {
        return None;
    }
    // SAFETY: a file object we created; the title keeps it open until the
    // request completes.
    unsafe { &*request.source.cast::<Instance<File>>() }.state.id.as_ref()
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let options = inflate_options();
    let n = zlib::inflate(source, out, options).map_err(|error| {
        tracing::debug!(%error, "dstorage: zlib stream");
        INVALID_DATA
    })?;
    if n < out.len() {
        // libdeflate may have written past `n` (within `out`), where miniz
        // leaves the title's bytes: count such streams.
        let short = SHORT_STREAMS.fetch_add(1, Ordering::Relaxed) + 1;
        if short.is_power_of_two() {
            tracing::info!(
                short,
                inflated = n,
                buffer = out.len(),
                inflater = options.inflater.name(),
                "dstorage: a zlib stream ended short of its buffer"
            );
        }
    }
    Ok(n)
}

/// zlib streams that ended short of their buffer.
static SHORT_STREAMS: AtomicU32 = AtomicU32::new(0);

/// `VICTORY_DSTORAGE_INFLATE=miniz|libdeflate` (default `miniz`): the
/// inflater; `VICTORY_DSTORAGE_SKIP_ADLER=1` (off by default): no Adler-32
/// check of the inflated bytes, with either inflater. Read once.
///
/// What the check changes today: a request that fails it has its bytes
/// written in place anyway (only through a buffer, pages apart, are they
/// dropped), and the title never looks at a request's result
/// (`into_destination`). Skipped, a corrupt stream is written and goes
/// unreported.
fn inflate_options() -> zlib::Options {
    static OPTIONS: OnceLock<zlib::Options> = OnceLock::new();
    *OPTIONS.get_or_init(|| {
        let mut options = zlib::Options::default();
        if let Ok(name) = std::env::var("VICTORY_DSTORAGE_INFLATE") {
            match zlib::Inflater::parse(&name) {
                Some(inflater) => options.inflater = inflater,
                None => tracing::warn!("VICTORY_DSTORAGE_INFLATE={name}: unknown, miniz it is"),
            }
        }
        if options.inflater != zlib::Inflater::Miniz {
            tracing::info!(
                "VICTORY_DSTORAGE_INFLATE={}: zlib streams inflated with it",
                options.inflater.name()
            );
        }
        if std::env::var_os("VICTORY_DSTORAGE_SKIP_ADLER").is_some_and(|v| v == "1") {
            options.check_adler = false;
            tracing::info!(
                inflater = options.inflater.name(),
                "VICTORY_DSTORAGE_SKIP_ADLER=1: zlib streams' Adler-32 not checked"
            );
        }
        options
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why} (more at debug)");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::debug!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables VIctory ships with, or `VICTORY_BCPACK_TABLES`'s.
#[cfg(not(test))]
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::parse(&victory_formats::bcpack::table_file()?).map_err(|e| format!("the BCPack tables: {e}"))
}

/// Tests decode streams made against tables of their own, from this folder.
#[cfg(test)]
static BCPACK_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();

#[cfg(test)]
fn use_bcpack_tables(dir: std::path::PathBuf) {
    let _ = BCPACK_DIR.set(dir);
}

#[cfg(test)]
fn load_bcpack_tables() -> Result<Tables, String> {
    let dir = BCPACK_DIR
        .get()
        .ok_or("no folder set for the test tables")?;
    let bytes = std::fs::read(dir.join("tables.bin")).map_err(|e| e.to_string())?;
    Tables::parse(&bytes).map_err(|e| e.to_string())
}

/// A compressed request's source: borrowed from memory, or read from the
/// file.
fn read_source<'a>(request: &Request, input: &'a mut Vec<u8>) -> Result<Cow<'a, [u8]>, HRESULT> {
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return Ok(Cow::Borrowed(bytes));
    }
    // Bound retained scratch per worker. Larger requests keep their existing
    // temporary allocation and release it before the worker takes another job.
    const KEEP: usize = 512 * 1024;
    if size <= KEEP {
        if size > input.capacity() {
            input.reserve_exact(size - input.len());
        }
        input.resize(size, 0);
        read_into(request, input)?;
        return Ok(Cow::Borrowed(input));
    }
    let mut bytes = vec![0; size];
    read_into(request, &mut bytes)?;
    Ok(Cow::Owned(bytes))
}

/// Nanoseconds workers spent reading files, for the debug summary.
static READING: AtomicU64 = AtomicU64::new(0);

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe {
            std::slice::from_raw_parts(request.source.cast(), out.len())
        });
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let file = &unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .file;
    let started = std::time::Instant::now();
    let mut done = 0;
    let result = loop {
        if done == out.len() {
            break Ok(());
        }
        match file.seek_read(&mut out[done..], request.offset + done as u64) {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => done += n,
            Err(error) => break Err(from_win32(&error)),
        }
    };
    READING.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    // mac ([`pause_reads`]; one load without its switches): the file's part of this worker's read.
    pause_reads::disk(started.elapsed());
    result
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so an address is written in place;
/// physical pages are too when they are consecutive pages of one
/// allocation, and otherwise go through a buffer.
fn into_destination(
    request: &Request,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    into_destination_with(request, len, None, fill)
}

/// [`into_destination`], the buffer for scattered pages from `scratch`
/// (`VICTORY_DSTORAGE_BCPACK_DIRECT`) when given, else allocated.
fn into_destination_with(
    request: &Request,
    len: usize,
    scratch: Option<&'static std::thread::LocalKey<Scratch>>,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    if request.options & PAGE_DESTINATION == 0 {
        // Raw reads land through the kernel, which does not fault into the
        // GPU side's guard on title buffers; open them first.
        // mac (`VICTORY_MIPS_BUFFER_NOWATCH=1`): not for a read into a mip
        // handle's transient buffer, which is our own memory with no guard
        // on it: the guards' lock is not taken for it.
        let untold = victory_gpu::mips::buffer_unwatched() && holds_buffer(request);
        if untold {
            victory_gpu::mips::read_untold();
        }
        let _writing = (!untold).then(|| victory_gpu::kernel_will_write(request.destination as usize, len));
        // SAFETY: the title's destination holds `destination_size` bytes, at
        // least `len`, and nothing else writes it until completion.
        let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
        return fill(out).map(drop);
    }
    let offset = (request.page_offset & 0xffff) as usize;
    let count = (offset + len).div_ceil(PAGE);
    // The title's page list, copied: the title may still be filling it
    // (below), so each attempt is judged by the list it wrote through, not
    // by a later read of it.
    let list = || {
        // SAFETY: the title passes a page number per 64 KiB of destination,
        // which holds at least `len` bytes from `offset`.
        unsafe { std::slice::from_raw_parts(request.destination.cast::<usize>(), count) }.to_vec()
    };
    // Consecutive pages of one allocation (the usual case): written in
    // place through one view.
    if let Some(mut window) = super::xmem::page_window(&list(), offset, len) {
        return fill(window.bytes()).map(drop);
    }
    match scratch {
        Some(scratch) => scratch.with(|scratch| {
            scratch.with(len, |data| {
                let n = fill(data)?;
                write_scattered(request, offset, len, &list, &data[..n])
            })
        }),
        None => {
            let mut data = vec![0; len];
            let n = fill(&mut data)?;
            write_scattered(request, offset, len, &list, &data[..n])
        }
    }
}

/// Writes `data` (the first bytes of the destination's `len`) to the
/// physical pages the request's list names (`list` reads it), from `offset`
/// in the first.
fn write_scattered(
    request: &Request,
    offset: usize,
    len: usize,
    list: &dyn Fn() -> Vec<usize>,
    data: &[u8],
) -> Result<(), HRESULT> {
    let mut pages = list();
    if super::xmem::write_physical(&pages, offset, data) {
        return Ok(());
    }
    // Page number 0 is no page (numbers start at 0x10_0000): a list naming
    // it is one the title has not filled yet. The title writes a request's
    // page list after enqueueing it, and a queue half full is submitted on
    // its own, so a read can start first. Read the list again for a few
    // milliseconds before failing: the title never looks at a request's
    // result, so a failed one is a model or texture left unwritten.
    let mut rereads = 0;
    while pages.contains(&0) && rereads < LATE_LIST_TRIES {
        rereads += 1;
        victory_gpu::pause::sleep(std::time::Duration::from_millis(1));
        pages = list();
        if !pages.contains(&0) && super::xmem::write_physical(&pages, offset, data) {
            let late = LATE_LISTS.fetch_add(1, Ordering::Relaxed) + 1;
            if late.is_power_of_two() {
                tracing::info!(
                    late,
                    rereads,
                    "dstorage: a page list filled after its request started: written late"
                );
            }
            return Ok(());
        }
    }
    // `still_empty`: the list still named page 0 after the last read;
    // else the pages it names could not be written.
    tracing::warn!(
        offset,
        len,
        pages = pages.len(),
        still_empty = pages.contains(&0),
        rereads,
        unknown = super::xmem::unknown_pages(&pages),
        list = format_args!("{:x?}", &pages[..pages.len().min(8)]),
        options = format_args!("{:#x}", request.options),
        file = source_name(request),
        file_offset = request.offset,
        "dstorage: a destination's physical pages could not be written; its request fails"
    );
    Err(E_INVALIDARG)
}

/// The file and the place in it a request reads, as a hash (`None`: from memory).
fn place_of(request: &Request) -> Option<u64> {
    (request.options & MEMORY_SOURCE == 0 && !request.source.is_null()).then(|| {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        (source_name(request), request.offset, request.source_size).hash(&mut h);
        h.finish()
    })
}

/// The file a request reads, as the title named it, or "memory".
fn source_name(request: &Request) -> &str {
    if request.options & MEMORY_SOURCE != 0 {
        return "memory";
    }
    // SAFETY: a file object we created; the title keeps it open.
    &unsafe { &*request.source.cast::<Instance<File>>() }.state.path
}

/// Queues that submitted themselves, half full (diagnostics).
static AUTO_SUBMITS: AtomicU32 = AtomicU32::new(0);

/// Milliseconds a page list naming page 0 is read again for.
const LATE_LIST_TRIES: u32 = 8;
/// Page lists filled after their request started (written late).
static LATE_LISTS: AtomicU32 = AtomicU32::new(0);

/// Slots by the 2020 order, which the argument shapes at Grand Theft Auto
/// VI's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
static QUEUE_VTABLE: Methods<12> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (), // 0x18
    enqueue_status as *const (),  // 0x20
    missing::<5> as *const (),    // 0x28 (2020: fence signal)
    submit as *const (),          // 0x30
    missing::<7> as *const (),    // 0x38 (2020: cancel by tag)
    close as *const (),           // 0x40
    missing::<9> as *const (),    // 0x48 (2020: error event)
    missing::<10> as *const (),   // 0x50 (2020: error record)
    missing::<11> as *const (),   // 0x58 (2020: queue info)
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::modules::xgameruntime::method;

    /// mac (`VICTORY_DSTORAGE_STAGE=1`): the same commands through the
    /// queue's stage and the usual way give the same reads in the same
    /// order with the same numbers, the same held ones and the same status
    /// entries: with the queue submitting itself half full, filling up, and
    /// the title's Submit; with and without `VICTORY_DSTORAGE_ORDER`.
    #[test]
    fn a_staged_queue_runs_what_the_usual_way_runs() {
        const CAPACITY: u16 = 16;
        fn run_all(l: &mut Lanes, started: &mut Vec<(u64, u32)>) {
            while let Some(job) = l.start() {
                started.push((job.seq, job.request.destination_size));
                l.finish(&job, if job.request.destination_size % 7 == 0 { Err(INVALID_DATA) } else { Ok(()) });
            }
        }
        // The usual way's enqueue, a full queue being emptied by the title's Submit and the workers.
        fn usual(l: &mut Lanes, command: Command, started: &mut Vec<(u64, u32)>) {
            if l.lanes[&0].entries() + 1 >= usize::from(CAPACITY) {
                l.submit(0);
                run_all(l, started);
            }
            let lane = l.lanes.get_mut(&0).unwrap();
            lane.unsubmitted.push(command);
            lane.mirror();
            if lane.unsubmitted.len() >= usize::from(CAPACITY / 2) {
                l.submit_as(0, false);
            }
        }
        let run = |ordered: bool, with_stage: bool| {
            let mut l = lanes(STAGING);
            l.ordered = ordered;
            let stage = Stage::new(usize::from(CAPACITY), true);
            let mut lane = Lane::new(0, CAPACITY);
            lane.stage = with_stage.then(|| stage.clone());
            l.lanes.insert(0, lane);
            let scheduler = Scheduler { lanes: Mutex::new(l), work: Condvar::new(), finished: Condvar::new() };
            let array = status_array(16).cast::<Instance<StatusArray>>();
            let mut started = Vec::new();
            let mut statuses = 0;
            for i in 1..=60u32 {
                let command = if i % 5 == 0 {
                    add_ref_instance(array);
                    // SAFETY: an array we created.
                    unsafe { (*array).state.entries[statuses as usize].store(E_PENDING, Ordering::Release) };
                    statuses += 1;
                    Command::Status(Status::new(array, statuses - 1))
                } else {
                    let mut r = request(if i % 3 == 0 { PAGE_DESTINATION } else { 0 }, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
                    (r.destination_size, r.source_size) = (i, i);
                    Command::Read(r)
                };
                if with_stage {
                    if let Some((command, mut lanes)) = staged(&scheduler, 0, &stage, command, &mut None) {
                        usual(&mut lanes, command, &mut started);
                    }
                } else {
                    usual(&mut scheduler.lock(), command, &mut started);
                }
                // (Now and then the workers run what is theirs.)
                if i % 11 == 0 {
                    run_all(&mut scheduler.lock(), &mut started);
                }
            }
            // The title's Submit, as `submit` does it, and the workers to the end.
            let mut commands = stage.lock();
            let mut l = scheduler.lock();
            l.lanes.get_mut(&0).unwrap().unsubmitted.append(&mut commands);
            l.submit(0);
            run_all(&mut l, &mut started);
            let results: Vec<HRESULT> = (0..statuses).map(|index| result(array.cast(), index)).collect();
            assert!(results.iter().all(|r| *r != E_PENDING), "{results:?}");
            assert_eq!(l.lanes[&0].entries(), 0);
            (started, results, l.overtaken)
        };
        for ordered in [false, true] {
            let (usual, staged) = (run(ordered, false), run(ordered, true));
            assert_eq!(usual.0.len(), 48);
            assert_eq!(usual, staged, "ordered {ordered}");
        }
    }

    /// mac (`VICTORY_DSTORAGE_STAGE=1`): an enqueue into a queue with room
    /// stays in its stage (the scheduler has nothing of it); a full queue
    /// hands the staged ones to the scheduler, in order, and the command
    /// goes the usual way; a closed queue drops the command.
    #[test]
    fn a_stage_keeps_commands_until_the_queue_is_full_or_closed() {
        let mut l = lanes(STAGING);
        let stage = Stage::new(4, false);
        let mut lane = Lane::new(0, 4);
        (lane.auto_submit, lane.stage) = (false, Some(stage.clone()));
        l.lanes.insert(0, lane);
        let scheduler = Scheduler { lanes: Mutex::new(l), work: Condvar::new(), finished: Condvar::new() };
        let read = |size: u32| {
            let mut r = request(0, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
            (r.destination_size, r.source_size) = (size, size);
            Command::Read(r)
        };
        assert!(staged(&scheduler, 0, &stage, read(1), &mut None).is_none());
        assert!(staged(&scheduler, 0, &stage, read(2), &mut None).is_none());
        assert!(staged(&scheduler, 0, &stage, read(3), &mut None).is_none());
        assert_eq!((stage.lock().len(), scheduler.lock().lanes[&0].unsubmitted.len()), (3, 0));
        // A fourth would leave no slot free (one stays free of the 4): the
        // three go to the scheduler, the fourth the usual way.
        let Some((fourth, lanes)) = staged(&scheduler, 0, &stage, read(4), &mut None) else { panic!("staged into a full queue") };
        let sizes = |commands: &[Command]| commands.iter().map(|c| if let Command::Read(r) = c { r.destination_size } else { 0 }).collect::<Vec<_>>();
        assert_eq!(sizes(&lanes.lanes[&0].unsubmitted), [1, 2, 3]);
        assert_eq!(sizes(std::slice::from_ref(&fourth)), [4]);
        assert_eq!((stage.active.load(Ordering::Acquire), stage.unsubmitted.load(Ordering::Acquire)), (3, 3));
        drop(lanes);
        assert!(stage.lock().is_empty());
        // Closed: dropped, nothing staged, nothing given to the scheduler.
        stage.closed.store(true, Ordering::Release);
        assert!(staged(&scheduler, 0, &stage, read(5), &mut None).is_none());
        assert_eq!((stage.lock().len(), scheduler.lock().lanes[&0].unsubmitted.len()), (0, 3));
    }

    /// mac (`VICTORY_DSTORAGE_WORKERS`): primaries, and burst workers after a plus.
    #[test]
    fn the_workers_switch_names_primaries_and_burst_workers() {
        assert_eq!(workers_from("2+2"), Some((2, 2)));
        assert_eq!(workers_from(" 4 "), Some((4, 0)));
        assert_eq!(workers_from("3 + 1"), Some((3, 1)));
        for not_one in ["", "0", "0+2", "2+", "+2", "two", "65", "2+17", "2+2+2", "-1"] {
            assert_eq!(workers_from(not_one), None, "{not_one:?}");
        }
        // The pile at which burst workers work: twice the primaries, 4 at least.
        assert_eq!((burst_pile(1), burst_pile(2), burst_pile(4)), (4, 4, 8));
    }

    fn call<F: Copy>(object: *mut c_void, slot: usize) -> F {
        // SAFETY: every object here starts with the runtime header.
        method(unsafe { &*object.cast::<Object>() }, slot)
    }

    fn factory() -> *mut c_void {
        let mut factory = std::ptr::null_mut();
        assert_eq!(DStorageGetFactory(&FACTORY, &mut factory), S_OK);
        factory
    }

    fn open(path: &std::path::Path) -> *mut c_void {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let open: extern "system" fn(*mut c_void, *const u16, *const Guid, Out) -> HRESULT =
            call(factory(), 0x20);
        let mut file = std::ptr::null_mut();
        assert_eq!(
            open(factory(), wide.as_ptr(), std::ptr::null(), &mut file),
            S_OK
        );
        file
    }

    fn status_array(capacity: u32) -> *mut c_void {
        let create: extern "system" fn(
            *mut c_void,
            u32,
            *const c_char,
            *const Guid,
            Out,
        ) -> HRESULT = call(factory(), 0x28);
        let mut array = std::ptr::null_mut();
        let name = c"test".as_ptr();
        assert_eq!(
            create(factory(), capacity, name, std::ptr::null(), &mut array),
            S_OK
        );
        array
    }

    fn new_queue(source_type: u64) -> *mut c_void {
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type,
            capacity: 0x80,
            priority: 0,
            name: c"test".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        queue
    }

    fn request(
        options: u64,
        destination: *mut c_void,
        destination_size: usize,
        source: *const c_void,
        offset: u64,
        source_size: usize,
    ) -> Request {
        Request {
            options,
            destination,
            page_offset: 0,
            destination_size: destination_size as u32,
            source,
            offset,
            source_size: source_size as u32,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn enqueue(queue: *mut c_void, request: &Request) {
        let f: extern "system" fn(*mut c_void, *const Request) = call(queue, 0x18);
        f(queue, request);
    }

    fn enqueue_status(queue: *mut c_void, array: *mut c_void, index: u32) {
        let f: extern "system" fn(*mut c_void, *mut c_void, u32) = call(queue, 0x20);
        f(queue, array, index);
    }

    fn void(object: *mut c_void, slot: usize) {
        let f: extern "system" fn(*mut c_void) = call(object, slot);
        f(object);
    }

    fn result(array: *mut c_void, index: u32) -> HRESULT {
        let f: extern "system" fn(*mut c_void, u32) -> HRESULT = call(array, 0x20);
        f(array, index)
    }

    /// Polls as the title does, then returns the entry's result.
    fn wait(array: *mut c_void, index: u32) -> HRESULT {
        let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
        let start = Instant::now();
        while !done(array, index) {
            assert!(start.elapsed() < Duration::from_secs(10), "never completed");
            std::thread::sleep(Duration::from_millis(1));
        }
        result(array, index)
    }

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, *mut c_void) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.bin");
        std::fs::write(&path, bytes).unwrap();
        let file = open(&path);
        (dir, file)
    }

    fn pattern(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 + i / 251) as u8).collect()
    }

    #[test]
    fn request_layout_is_the_titles() {
        assert_eq!(size_of::<Request>(), 0x48);
        assert_eq!(std::mem::offset_of!(Request, destination_size), 0x18);
        assert_eq!(std::mem::offset_of!(Request, source), 0x20);
        assert_eq!(std::mem::offset_of!(Request, source_size), 0x30);
        assert_eq!(std::mem::offset_of!(Request, name), 0x40);
        assert_eq!(std::mem::offset_of!(QueueDesc, options), 0x18);
    }

    #[test]
    fn file_input_scratch_reuses_only_small_complete_reads() {
        let bytes = pattern(512 * 1024 + 1);
        let (_dir, file) = file_with(&bytes);
        let mut out = [0u8; 1];
        let mut scratch = Vec::new();
        for (offset, size) in [(32, 4096), (64, 512)] {
            let req = request(ZLIB, out.as_mut_ptr().cast(), 1, file, offset, size);
            let source = read_source(&req, &mut scratch).expect("file read");
            assert!(matches!(&source, Cow::Borrowed(_)));
            assert_eq!(source.as_ref(), &bytes[offset as usize..offset as usize + size]);
        }
        let reused = scratch.as_ptr();
        let oversized = request(ZLIB, out.as_mut_ptr().cast(), 1, file, 0, bytes.len());
        let source = read_source(&oversized, &mut scratch).expect("large file read");
        assert!(matches!(&source, Cow::Owned(_)));
        assert_eq!(source.as_ref(), bytes);
        drop(source);
        assert_eq!(scratch.as_ptr(), reused);

        let short = request(ZLIB, out.as_mut_ptr().cast(), 1, file, bytes.len() as u64 - 2, 8);
        assert!(read_source(&short, &mut scratch).is_err());
        let valid = request(ZLIB, out.as_mut_ptr().cast(), 1, file, 1, 8);
        assert_eq!(read_source(&valid, &mut scratch).unwrap().as_ref(), &bytes[1..9]);
    }

    #[test]
    #[ignore = "measures warm file-backed DirectStorage reads"]
    fn benchmark_zlib_file_input() {
        const REQUESTS: usize = 96;
        let mut state = 0x88_2231u32;
        let plain: Vec<u8> = (0..256 * 1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        let compressed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 1);
        let (_dir, file) = file_with(&compressed);
        let mut out = vec![0u8; plain.len()];
        let job = request(
            ZLIB, out.as_mut_ptr().cast(), out.len(), file, 0, compressed.len(),
        );
        let mut input = Vec::new();
        for sample in 0..=7 {
            for _ in 0..8 {
                assert_eq!(execute(&job, &mut input), Ok(()));
            }
            let start = std::time::Instant::now();
            for _ in 0..REQUESTS {
                assert_eq!(execute(&job, &mut input), Ok(()));
            }
            let duration = start.elapsed();
            assert_eq!(out, plain);
            if sample > 0 {
                eprintln!("dstorage-input sample={sample} requests={REQUESTS} wall_ns={}", duration.as_nanos());
            }
        }
    }

    #[test]
    fn raw_and_zlib_reads_from_a_file() {
        let plain = pattern(300_000);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        let mut contents = plain.clone();
        contents.extend_from_slice(&packed);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));

        let mut raw = vec![0u8; 1000];
        let mut inflated = vec![0u8; plain.len()];
        let at = |b: &mut Vec<u8>| b.as_mut_ptr().cast();
        enqueue(queue, &request(0, at(&mut raw), 1000, file, 5000, 1000));
        let offset = plain.len() as u64;
        let zlib = request(
            ZLIB,
            at(&mut inflated),
            plain.len(),
            file,
            offset,
            packed.len(),
        );
        enqueue(queue, &zlib);
        enqueue_status(queue, array, 0);
        assert_eq!(result(array, 0), E_PENDING, "pending until done");
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(raw, plain[5000..6000]);
        assert_eq!(inflated, plain);
        void(queue, 0x40);
    }

    #[test]
    fn memory_sources_inflate_too() {
        let plain = pattern(70_000);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut out = vec![0u8; plain.len()];
        let options = ZLIB | MEMORY_SOURCE;
        let r = request(
            options,
            out.as_mut_ptr().cast(),
            out.len(),
            packed.as_ptr().cast(),
            0,
            packed.len(),
        );
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, plain);
    }

    #[test]
    fn statuses_complete_in_order_with_the_first_failure() {
        let contents = pattern(4096);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(3));
        // Requests in flight together run in any order, so none of them
        // shares a destination (failed ones leave theirs undefined).
        let mut buffers = [[0u8; 16]; 5];
        let [failed, failed_too, out, other, bcpack] =
            buffers.each_mut().map(|b| b.as_mut_ptr().cast());

        // Segment 0: a read past the end, then a bad stream; the first wins.
        enqueue(queue, &request(0, failed, 16, file, 4090, 16));
        enqueue(queue, &request(ZLIB, failed_too, 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        // Segment 1: two reads.
        enqueue(queue, &request(0, other, 16, file, 0, 16));
        enqueue(queue, &request(0, out, 16, file, 100, 16));
        enqueue_status(queue, array, 1);
        void(queue, 0x30);
        // Segment 2: a BCPack request (BC7) whose stream is empty fails.
        with_test_tables();
        enqueue(queue, &request(7 << 1, bcpack, 16, file, 0, 0));
        enqueue_status(queue, array, 2);
        void(queue, 0x30);

        assert_eq!(wait(array, 2), INVALID_DATA);
        assert_eq!(result(array, 0), END_OF_FILE);
        assert_eq!(result(array, 1), S_OK);
        assert_eq!(buffers[2], contents[100..116]);
        assert_eq!(buffers[3], contents[..16]);
    }

    #[test]
    fn only_an_honoured_option_stops_a_queue_submitting_itself() {
        assert!(auto_submits(false, AUTO_SUBMIT_DISABLED));
        assert!(auto_submits(true, 0));
        assert!(auto_submits(true, 2));
        assert!(!auto_submits(true, AUTO_SUBMIT_DISABLED));
    }

    #[test]
    fn half_a_queue_submits_itself() {
        let (_dir, file) = file_with(&pattern(64));
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type: 0,
            capacity: 4,
            priority: 1,
            name: c"small".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 8, 16));
        enqueue_status(queue, array, 0); // the second of four: no submit needed
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, pattern(64)[8..24]);
    }

    /// Lanes without workers: what `start` picks, and when statuses land.
    fn lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            starved: false,
            clock: [0; 3],
            now: 0,
            lane_now: [0; 3],
            done: Default::default(),
            refused: 0,
            bcpack: Default::default(),
            pages: 0,
            since: None,
            ordered: false,
            overtaken: [0; 3],
            returned: VecDeque::new(),
            stats: None,
            by_half: None,
            batched: false,
            batch_completions: [0; 3],
            oldest: false,
            order: [0; 2],
            beside: HashMap::new(),
        }
    }

    fn read(lanes: &mut Lanes, id: u64, options: u64, size: u32) {
        let mut r = request(options, std::ptr::null_mut(), 0, std::ptr::null(), 0, 0);
        (r.destination_size, r.source_size) = (size, size);
        let lane = lanes.lanes.get_mut(&id).unwrap();
        lane.unsubmitted.push(Command::Read(r));
    }

    #[test]
    fn priorities_share_by_bytes_about_tenfold() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 4096));
        l.lanes.insert(1, Lane::new(1, 4096));
        l.lanes.insert(2, Lane::new(2, 4096)); // real-time: as high
        for _ in 0..400 {
            for id in 0..3 {
                read(&mut l, id, 0, 4096);
            }
        }
        (0..3).for_each(|id| l.submit(id));
        let mut started = [0u32; 3];
        for _ in 0..330 {
            let job = l.start().unwrap();
            started[job.lane as usize] += 1;
            l.finish(&job, Ok(()));
        }
        // Normal gets about a tenth of what high and real-time get together.
        assert_eq!(started[1] + started[2], 300, "{started:?}");
        assert_eq!(started[0], 30, "{started:?}");
        assert!(started[1].abs_diff(started[2]) <= 1, "{started:?}");
    }

    /// `VICTORY_DSTORAGE_STATS`: a read is open from its Submit to its
    /// worker's end, and the line sums the window up.
    #[test]
    fn the_lag_line_counts_reads_from_submit_to_done() {
        let mut l = lanes(STAGING);
        l.stats = Some(Box::default());
        l.lanes.insert(0, Lane::new(1, 64)); // high
        read(&mut l, 0, 0, 4096);
        read(&mut l, 0, 0, 4096);
        l.submit(0);
        let job = l.start().unwrap();
        l.finish(&job, Err(INVALID_DATA));
        l.count(&job, std::time::Instant::now());
        let now = stats::Now {
            waiting: 1,
            running: 0,
            held: 0,
            staged: 0,
            staging: STAGING,
            staging_waits: 0,
        };
        let line = l
            .stats
            .as_deref_mut()
            .unwrap()
            .line(std::time::Duration::from_secs(5), &now);
        assert!(line.contains("reads 1 "), "{line}");
        assert!(line.contains("(most on one queue 2)"), "{line}");
        assert!(line.contains("failed 1"), "{line}");
        assert!(line.contains("| 1 "), "high class: {line}");
    }

    #[test]
    fn same_class_status_batches_drain_to_completion_without_interleaving() {
        let mut l = lanes(STAGING);
        l.batched = true;
        let mut arrays = Vec::new();
        for id in 0..8u64 {
            l.lanes.insert(id, Lane::new(2, 64));
            let array = status_array(1).cast::<Instance<StatusArray>>();
            add_ref_instance(array);
            // SAFETY: an array we created.
            unsafe { (*array).state.entries[0].store(E_PENDING, Ordering::Release) };
            for _ in 0..4 {
                read(&mut l, id, 0, 4096);
            }
            l.lanes
                .get_mut(&id)
                .unwrap()
                .unsubmitted
                .push(Command::Status(Status::new(array, 0)));
            l.submit(id);
            arrays.push(array);
        }
        // Draining one status batch at a time means lane 0 flips after 4 reads,
        // lane 1 after 8, etc., instead of all 8 stalling until reads 25..32.
        for step in 1..=32usize {
            let job = l.start().unwrap();
            l.finish(&job, Ok(()));
            let completed = arrays
                .iter()
                .filter(|&&a| result(a.cast(), 0) == S_OK)
                .count();
            assert_eq!(completed, step / 4, "step {step}");
        }
        for array in arrays {
            release(array);
        }
    }

    /// mac (`VICTORY_DSTORAGE_BATCH=oldest`): among the queues whose reads
    /// have a status entry behind them, the one whose entry the title sent
    /// first is read first, whatever the sizes; with `=1` the shorter batch
    /// goes ahead. Reads with no entry behind them keep the rule of `=1`
    /// (by bytes, after the batches). The line counts where the two orders
    /// differ.
    #[test]
    fn the_oldest_status_batch_is_read_first_with_the_switch() {
        let batch = |l: &mut Lanes, id: u64, count: usize, size: u32, status: bool| {
            l.lanes.insert(id, Lane::new(2, 64));
            for _ in 0..count {
                read(l, id, 0, size);
            }
            if status {
                let array = status_array(1).cast::<Instance<StatusArray>>();
                add_ref_instance(array);
                // SAFETY: an array we created.
                unsafe { (*array).state.entries[0].store(E_PENDING, Ordering::Release) };
                l.lanes.get_mut(&id).unwrap().unsubmitted.push(Command::Status(Status::new(array, 0)));
            }
            l.submit(id);
        };
        let order = |oldest: bool| {
            let mut l = lanes(STAGING);
            (l.batched, l.oldest) = (true, oldest);
            // The old long batch, a later short one, and reads nothing waits for yet.
            batch(&mut l, 0, 6, 4096, true);
            batch(&mut l, 1, 2, 4096, true);
            batch(&mut l, 2, 2, 4096, false);
            let mut started = Vec::new();
            while let Some(job) = l.start() {
                started.push(job.lane);
                l.finish(&job, Ok(()));
            }
            (started, l.order)
        };
        let (started, counted) = order(true);
        assert_eq!(started, [0, 0, 0, 0, 0, 0, 1, 1, 2, 2], "the oldest batch first");
        // (The shortest-first order would have taken queue 1 while queue 0 had more left than it: at its first four reads.)
        assert_eq!(counted, [10, 4]);
        let (started, counted) = order(false);
        assert_eq!(started, [1, 1, 0, 0, 0, 0, 0, 0, 2, 2], "the shortest batch first, as before");
        assert_eq!(counted, [10, 2]);
        assert_eq!(batch_key(true, true, Some(7), 100, 5, 3, 1), (1, 7, 100, 3, 1), "an entry's number, whatever passed it");
        assert_eq!(batch_key(true, true, None, 0, 5, 3, 1), batch_key(false, true, None, 0, 5, 3, 1), "no entry behind: the rule of =1");
        let line = order_line(true, [10, 6], HashMap::from([(4, 3), (9, 5)]), (2, 41.0));
        assert_eq!(
            line,
            "dstorage order (VICTORY_DSTORAGE_BATCH=oldest): reads started 10; at 6 of them the oldest batch would have been passed by a shorter \
             one (the two orders chose different queues); status entries written ahead of an older one and looked at since: 2, they waited 41 \
             ms for the look in all; reads started while another queue's batch was older 8: queue 9 5, queue 4 3"
        );
    }

    #[test]
    fn smaller_status_batch_preempts_larger_without_starving_it() {
        let mut l = lanes(STAGING);
        l.batched = true;
        let add_batch = |l: &mut Lanes, id: u64, count: usize, size: u32| {
            l.lanes.insert(id, Lane::new(2, 64));
            let array = status_array(1).cast::<Instance<StatusArray>>();
            add_ref_instance(array);
            // SAFETY: an array we created.
            unsafe { (*array).state.entries[0].store(E_PENDING, Ordering::Release) };
            for _ in 0..count {
                read(l, id, 0, size);
            }
            l.lanes
                .get_mut(&id)
                .unwrap()
                .unsubmitted
                .push(Command::Status(Status::new(array, 0)));
            l.submit(id);
            array
        };
        let large = add_batch(&mut l, 0, 16, 4096);
        let mut smalls = Vec::new();
        for i in 1..=(MAX_BATCH_BYPASS + 2) {
            smalls.push(add_batch(&mut l, i, 2, 1024));
        }
        // The first MAX_BATCH_BYPASS urgent small batches finish before the
        // large preload, then the aging cap promotes the large preload so it
        // finishes ahead of the remaining small batches (no starvation).
        let mut completion_order = Vec::new();
        let mut seen_large = false;
        let mut seen_small = vec![false; smalls.len()];
        while let Some(job) = l.start() {
            l.finish(&job, Ok(()));
            if !seen_large && result(large.cast(), 0) == S_OK {
                seen_large = true;
                completion_order.push(0u64);
            }
            for (idx, &a) in smalls.iter().enumerate() {
                if !seen_small[idx] && result(a.cast(), 0) == S_OK {
                    seen_small[idx] = true;
                    completion_order.push((idx + 1) as u64);
                }
            }
        }
        assert_eq!(
            completion_order.iter().position(|&id| id == 0),
            Some(MAX_BATCH_BYPASS as usize),
            "completion order: {completion_order:?}"
        );
        release(large);
        for array in smalls {
            release(array);
        }
    }

    /// Without the switch the queues of a class take turns, as before it.
    #[test]
    fn without_the_switch_queues_take_turns_by_bytes() {
        let mut l = lanes(STAGING);
        for (id, count) in [(0u64, 8), (1, 2)] {
            l.lanes.insert(id, Lane::new(2, 64));
            (0..count).for_each(|_| read(&mut l, id, 0, 4096));
            l.submit(id);
        }
        let order: Vec<u64> = std::iter::from_fn(|| l.start().map(|j| j.lane)).collect();
        assert_eq!(order, [0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    }

    /// Small batches without end, one more after every read started: reads no
    /// status entry follows yet (a batch larger than half a queue, submitted
    /// before its entry) are passed by [`MAX_BATCH_BYPASS`] of them at most,
    /// and an entry that comes meanwhile does not start their wait again.
    #[test]
    fn reads_without_a_status_entry_are_not_starved() {
        for entry_after in [None, Some(5)] {
            let mut l = lanes(STAGING);
            l.batched = true;
            l.lanes.insert(0, Lane::new(2, 64));
            (0..20).for_each(|_| read(&mut l, 0, 0, 1 << 20));
            l.submit(0);
            let array = status_array(1).cast::<Instance<StatusArray>>();
            let status = || {
                add_ref_instance(array);
                Command::Status(Status::new(array, 0))
            };
            let (mut passed, mut started) = (0, 0);
            for id in 1..200 {
                if entry_after == Some(passed) && started == 0 {
                    l.lanes.get_mut(&0).unwrap().unsubmitted.push(status());
                    l.submit(0);
                }
                l.lanes.insert(id, Lane::new(2, 64));
                read(&mut l, id, 0, 16);
                l.lanes.get_mut(&id).unwrap().unsubmitted.push(status());
                l.submit(id);
                let job = l.start().unwrap();
                if job.lane == 0 {
                    started += 1;
                } else if started == 0 {
                    passed += 1;
                }
                l.finish(&job, Ok(()));
            }
            assert_eq!((passed, started), (MAX_BATCH_BYPASS, 20), "an entry after {entry_after:?}");
            l.lanes.clear();
            release(array);
        }
    }

    /// A batch whose entry is there waits from when it comes first in its
    /// queue, not from when the batch before it did.
    #[test]
    fn the_next_batch_of_a_queue_waits_anew() {
        let mut l = lanes(STAGING);
        l.batched = true;
        let array = status_array(1).cast::<Instance<StatusArray>>();
        l.lanes.insert(0, Lane::new(2, 64));
        for _ in 0..2 {
            read(&mut l, 0, 0, 4096);
            add_ref_instance(array);
            l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Status(Status::new(array, 0)));
        }
        read(&mut l, 0, 0, 4096); // and one with no entry yet
        l.submit(0);
        for batch in 1..=2 {
            let job = l.start().unwrap();
            l.finish(&job, Ok(()));
            assert_eq!(l.lanes[&0].head_batch_epoch, Some(batch));
        }
        assert_eq!(l.lanes[&0].head_batch_status, None);
        let job = l.start().unwrap();
        l.finish(&job, Ok(()));
        assert_eq!((l.lanes[&0].head_batch_epoch, l.batch_completions[2]), (None, 2));
        l.lanes.clear();
        release(array);
    }

    /// With it, reads no status entry follows yet give way to those of a
    /// batch, and are started all the same.
    #[test]
    fn reads_nothing_waits_for_go_after_batches() {
        let mut l = lanes(STAGING);
        l.batched = true;
        l.lanes.insert(0, Lane::new(2, 64));
        (0..3).for_each(|_| read(&mut l, 0, 0, 16));
        l.submit(0);
        l.lanes.insert(1, Lane::new(2, 64));
        let array = status_array(1).cast::<Instance<StatusArray>>();
        add_ref_instance(array);
        (0..2).for_each(|_| read(&mut l, 1, 0, 1 << 20));
        l.lanes.get_mut(&1).unwrap().unsubmitted.push(Command::Status(Status::new(array, 0)));
        l.submit(1);
        let order: Vec<u64> = std::iter::from_fn(|| l.start().map(|j| j.lane)).collect();
        assert_eq!(order, [1, 1, 0, 0, 0]);
        l.lanes.clear();
        release(array);
    }

    #[test]
    fn staging_bounds_compressed_bytes_in_flight() {
        let mut l = lanes(100);
        l.lanes.insert(0, Lane::new(0, 64));
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, ZLIB, 60);
        read(&mut l, 0, 0, 1000); // raw: straight to its destination
        l.submit(0);
        let first = l.start().unwrap();
        assert!(l.start().is_none(), "60 + 60 > 100");
        l.finish(&first, Ok(()));
        let second = l.start().unwrap();
        let raw = l.start().unwrap();
        assert_eq!((second.staging, raw.staging), (60, 0));
        // Alone, a request larger than the buffer still runs.
        read(&mut l, 0, ZLIB, 500);
        l.submit(0);
        assert!(l.start().is_none());
        l.finish(&second, Ok(()));
        assert!(l.start().is_some());
    }

    #[test]
    fn a_status_waits_for_every_earlier_read() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let status = |index| {
            add_ref_instance(array);
            Command::Status(Status::new(array, index))
        };
        read(&mut l, 0, 0, 16);
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
        // SAFETY: an array we created.
        for entry in unsafe { &(*array).state.entries }.iter() {
            entry.store(E_PENDING, Ordering::Release);
        }
        l.submit(0);
        let jobs: Vec<Job> = (0..3).map(|_| l.start().unwrap()).collect();
        // The last read and the first finish; the second then fails.
        l.finish(&jobs[2], Ok(()));
        l.finish(&jobs[0], Ok(()));
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        l.finish(&jobs[1], Err(INVALID_DATA));
        assert_eq!(results(), (INVALID_DATA, S_OK));
    }

    #[test]
    fn zlib_then_bcpack() {
        with_test_tables();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&BC4_STREAM, 6);
        let (_dir, file) = file_with(&packed);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        let options = ZLIB | 4 << 1;
        let mut r = request(options, out.as_mut_ptr().cast(), 16, file, 0, packed.len());
        r.intermediate_size = BC4_STREAM.len() as u32;
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    #[test]
    fn staging_bounds_zlib_bcpack_intermediates_from_memory() {
        with_test_tables();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&BC4_STREAM, 6);
        let mut outputs = [[0u8; 16]; 2];
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let options = ZLIB | (4 << 1) | MEMORY_SOURCE;
        let intermediate = 24 << 20;
        for out in &mut outputs {
            let mut r = request(
                options, out.as_mut_ptr().cast(), 16, packed.as_ptr().cast(), 0, packed.len(),
            );
            r.intermediate_size = intermediate;
            l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Read(r));
        }
        l.submit(0);
        let first = l.start().expect("first read has space");
        assert_eq!(execute(&first.request, &mut Vec::new()), Ok(()));
        assert_eq!(outputs[0], bc4_blocks());
        let second = l.start();
        assert_eq!(
            l.staged,
            u64::from(intermediate),
            "charge allocated scratch, even for memory input"
        );
        assert!(second.is_none(), "two 24 MiB intermediates exceed the 32 MiB budget");
        l.finish(&first, Ok(()));
        let second = l.start().expect("first completion frees space");
        assert_eq!(execute(&second.request, &mut Vec::new()), Ok(()));
        l.finish(&second, Ok(()));
        assert_eq!(l.staged, 0);
        assert_eq!(outputs[1], bc4_blocks());
    }

    /// `VICTORY_DSTORAGE_BCPACK_DIRECT`: zlib-then-BCPack and BCPack alone
    /// write the same bytes through the worker's buffers, request after
    /// request, with stale bytes left in them from a longer one.
    #[test]
    fn bcpack_through_the_workers_buffers_writes_the_same_bytes() {
        with_test_tables();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&BC4_STREAM, 6);
        // A longer intermediate first leaves stale bytes past the stream.
        INFLATED.with(|s| s.with(BC4_STREAM.len() + 64, |b| b.fill(0xEE)));
        for direct in [false, true, true] {
            let mut out = [0u8; 16];
            let mut r = request(
                ZLIB | (4 << 1) | MEMORY_SOURCE,
                out.as_mut_ptr().cast(),
                16,
                packed.as_ptr().cast(),
                0,
                packed.len(),
            );
            r.intermediate_size = BC4_STREAM.len() as u32;
            assert_eq!(execute_as(&r, &mut Vec::new(), direct), Ok(()), "zlib then BCPack, direct {direct}");
            assert_eq!(out, bc4_blocks(), "zlib then BCPack, direct {direct}");
            let mut out = [0u8; 16];
            let stream = BC4_STREAM.to_vec();
            let r = request(
                (4 << 1) | MEMORY_SOURCE,
                out.as_mut_ptr().cast(),
                16,
                stream.as_ptr().cast(),
                0,
                stream.len(),
            );
            assert_eq!(execute_as(&r, &mut Vec::new(), direct), Ok(()), "BCPack, direct {direct}");
            assert_eq!(out, bc4_blocks(), "BCPack, direct {direct}");
        }
    }

    /// `VICTORY_DSTORAGE_INFLATE_CACHE`: a stream from a file is inflated
    /// once and then served from what it gave; another open of the same
    /// file is another key; a bad stream is not kept.
    #[test]
    fn the_inflate_cache_serves_a_file_streams_bytes_again_and_keeps_no_failure() {
        let plain: Vec<u8> = (0..8192u32).map(|i| (i * 7 % 251) as u8).collect();
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        let (_dir, file) = file_with(&packed);
        let mut out = vec![0u8; plain.len()];
        let r = request(ZLIB, out.as_mut_ptr().cast(), plain.len(), file, 0, packed.len());
        let budget = 1 << 20;
        let first = cached_inflate(&r, &mut Vec::new(), budget).expect("inflates");
        assert_eq!(first.as_slice(), plain.as_slice());
        let again = cached_inflate(&r, &mut Vec::new(), budget).expect("kept");
        assert!(std::sync::Arc::ptr_eq(&first, &again), "served from the cache");
        let (_dir2, reopened) = file_with(&packed);
        let other = request(ZLIB, out.as_mut_ptr().cast(), plain.len(), reopened, 0, packed.len());
        let fresh = cached_inflate(&other, &mut Vec::new(), budget).expect("inflates");
        assert!(!std::sync::Arc::ptr_eq(&first, &fresh), "another open, another key");
        let mut bad = packed.clone();
        *bad.last_mut().unwrap() ^= 1;
        let (_dir3, broken) = file_with(&bad);
        let r = request(ZLIB, out.as_mut_ptr().cast(), plain.len(), broken, 0, bad.len());
        assert!(cached_inflate(&r, &mut Vec::new(), budget).is_none());
        assert!(cached_inflate(&r, &mut Vec::new(), budget).is_none(), "a failure is not kept");
    }

    #[test]
    fn a_workers_buffer_is_kept_up_to_its_bound_and_given_back_past_it() {
        let scratch = Scratch::new();
        scratch.with(100, |b| {
            assert_eq!(b.len(), 100);
            b.fill(7);
        });
        // Kept: a shorter request sees the earlier bytes, and keeps them.
        scratch.with(10, |b| assert_eq!(b, [7; 10]));
        assert_eq!(scratch.0.borrow().len(), 100);
        scratch.with(Scratch::KEEP + 1, |b| assert_eq!(b.len(), Scratch::KEEP + 1));
        assert_eq!(scratch.0.borrow().capacity(), 0, "past the bound it is given back");
    }

    /// BCPack tables we made (uniform models; BC4 index pairs: low 3 bits,
    /// next 3 bits), in a folder kept for the test process.
    fn with_test_tables() {
        static DIR: OnceLock<()> = OnceLock::new();
        DIR.get_or_init(|| {
            let mut t = Vec::new();
            for m in 0..128 {
                let g = m / 16;
                for b in 0..9 {
                    let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
                    t.extend_from_slice(&f.to_le_bytes());
                }
            }
            t.extend([0; 256 + 64 + 256]);
            t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4));
            t.resize(victory_formats::bcpack::TABLES_SIZE, 0);
            let dir = tempfile::tempdir().unwrap().keep();
            std::fs::write(dir.join("tables.bin"), t).unwrap();
            use_bcpack_tables(dir);
        });
    }

    /// Two BC4 blocks from the format's test encoder: endpoints 10, -3 with
    /// indices p -> p & 7, then the same block plus 1 everywhere.
    const BC4_STREAM: [u8; 88] = [
        0, 0, 0, 0, 0, 0, 0, 0, 5, 5, 5, 5, 4, 4, 4, 4, 1, 1, 1, 1, 0x10, 0x10, 0x10, 0x10, 2, 1,
        0, 0, 0, 0, 0, 0, 0, 0, 0x14, 5, 0x20, 0x68, 0xb0, 0xf8, 3, 3, 2, 2, 0x24, 0x24, 0x24,
        0x24, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 4, 4, 4, 4, 0x10, 0x10, 0x10, 0x10, 0, 0, 0, 0,
        0x20, 0x68, 0xb0, 0xf8, 0x24, 0x24, 0x24, 0x24, 0, 0, 0, 0, 0, 0, 0, 0,
    ];

    /// What `BC4_STREAM` unpacks to.
    fn bc4_blocks() -> [u8; 16] {
        let code = [0u64, 2, 3, 4, 5, 6, 7, 1];
        let block = |e0: u64, e1: u64, add: usize| {
            let bits = (0..16).fold(0, |a, p| a | code[(p + add) & 7] << (16 + 3 * p));
            (e0 | e1 << 8 | bits).to_le_bytes()
        };
        let mut out = [0; 16];
        out[..8].copy_from_slice(&block(138, 125, 0));
        out[8..].copy_from_slice(&block(139, 126, 1));
        out
    }

    /// `VICTORY_DSTORAGE_STORE=<folder>` (from the shell: read once; with
    /// `VICTORY_DSTORAGE_STORE_CHECK=1` too): a BCPack request from a file
    /// is decoded and kept; once the store's writer has it, the same request
    /// is written from the store, the same bytes, by the plain path and by
    /// the workers' buffers' (`VICTORY_DSTORAGE_BCPACK_DIRECT`); with the
    /// check every hit is compared and none differs.
    #[test]
    fn a_kept_bcpack_result_is_served_again_from_the_store() {
        let name = "a_kept_bcpack_result_is_served_again_from_the_store";
        if store::asked().is_none() {
            println!("SKIPPED {name}: needs VICTORY_DSTORAGE_STORE=<an absolute folder outside any checkout>");
            return;
        }
        with_test_tables();
        let mut contents = pattern(100);
        contents.extend_from_slice(&BC4_STREAM);
        let (_dir, file) = file_with(&contents);
        let run = |direct| {
            let mut out = [0u8; 16];
            let r = request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88);
            assert_eq!(execute_as(&r, &mut Vec::new(), direct), Ok(()), "{name}: direct {direct}");
            out
        };
        let before = store::counts();
        let deadline = Instant::now() + Duration::from_secs(10);
        while store::counts().hits == before.hits {
            assert_eq!(run(false), bc4_blocks(), "{name}: decoded or served");
            assert!(Instant::now() < deadline, "{name}: never served from the store ({:?})", store::counts());
            std::thread::sleep(Duration::from_millis(20));
        }
        let hits = store::counts().hits;
        assert_eq!(run(true), bc4_blocks(), "{name}: served, the workers' buffers");
        let after = store::counts();
        assert!(after.hits > hits, "{name}: the workers' buffers' path is served too ({after:?})");
        if store::check() {
            assert!(after.checked > before.checked && after.different == before.different, "{name}: {after:?}");
        }
        println!("{name}: {after:?}");
    }

    #[test]
    fn bcpack_requests_unpack_into_the_destination() {
        with_test_tables();
        let mut contents = pattern(100);
        contents.extend_from_slice(&BC4_STREAM);
        let (_dir, file) = file_with(&contents);
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(
            queue,
            &request(4 << 1, out.as_mut_ptr().cast(), 16, file, 100, 88),
        );
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, bc4_blocks());
    }

    #[test]
    fn a_closed_queue_completes_nothing() {
        let (_dir, file) = file_with(&pattern(64));
        let (queue, array) = (new_queue(0), status_array(1));
        let mut out = [0u8; 16];
        enqueue(queue, &request(0, out.as_mut_ptr().cast(), 16, file, 0, 16));
        enqueue_status(queue, array, 0);
        void(queue, 0x40);
        void(queue, 0x30);
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(result(array, 0), E_PENDING);
        assert_eq!(out, [0; 16]);
    }

    #[test]
    fn physical_page_destinations() {
        use crate::modules::xmem;
        let mut pages = [0usize; 2];
        let mut n = 2;
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut n, pages.as_mut_ptr()),
            1
        );
        // Where the title would see them: a reservation of 64 KiB pages.
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(
            xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()),
            mapped
        );

        let plain = pattern(100);
        let (queue, array) = (new_queue(1), status_array(1));
        let mut r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            pages.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        r.page_offset = (PAGE - 40) as u64; // across the page boundary
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        // SAFETY: both pages are mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE - 40), 100) };
        assert_eq!(seen, plain);
    }
    #[test]
    fn a_page_list_filled_after_its_request_starts() {
        use crate::modules::xmem;
        let (mut given, mut page) = (1usize, [0usize; 1]);
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut given, page.as_mut_ptr()),
            1
        );
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(xmem::XMemMapPhysicalPages(mapped, 1, page.as_ptr()), mapped);

        // The title's list, still empty when the request is submitted.
        let list = Box::leak(Box::new([0usize; 1]));
        let at = std::ptr::from_mut(list) as usize;
        let plain = pattern(4096);
        let (queue, array) = (new_queue(1), status_array(1));
        let r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        let number = page[0];
        let filler = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(2));
            // SAFETY: the leaked list, alive for the whole test.
            unsafe { std::ptr::write_volatile(at as *mut usize, number) };
        });
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        filler.join().unwrap();
        // SAFETY: the page is mapped read-write.
        let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), plain.len()) };
        assert_eq!(seen, plain);
    }

    #[test]
    fn a_page_list_never_filled_fails_its_request() {
        let list = [0usize; 1];
        let plain = pattern(4096);
        let (queue, array) = (new_queue(1), status_array(1));
        let r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_ptr().cast_mut().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        enqueue(queue, &r);
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), E_INVALIDARG);
    }
    #[test]
    fn a_queue_that_submits_itself_holds_reads_into_pages() {
        let mut l = lanes(STAGING);
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(1).cast::<Instance<StatusArray>>();
        read(&mut l, 0, PAGE_DESTINATION, 16);
        read(&mut l, 0, 0, 16);
        add_ref_instance(array);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(Command::Status(Status::new(array, 0)));
        l.submit_as(0, false);
        // Only the plain read starts; the status waits behind the held one.
        let plain = l.start().unwrap();
        assert_eq!(plain.request.options, 0);
        assert!(l.start().is_none());
        l.finish(&plain, Ok(()));
        assert_eq!(l.lanes[&0].held.len(), 2);
        l.submit(0);
        let paged = l.start().unwrap();
        assert_eq!(paged.request.options, PAGE_DESTINATION);
        assert!(l.lanes[&0].held.is_empty());
        assert!(!l.lanes[&0].statuses.is_empty());
        l.finish(&paged, Ok(()));
        assert!(l.lanes[&0].statuses.is_empty());
    }

    /// The sequence of Native-Victory-macOS f28024f6's test (their issue
    /// #550): two auto-submits hold a page read and two status entries
    /// while plain reads queued later run, one of them failing.
    /// Reads by (sequence number, size) in start order, the two status
    /// results, and [`Lanes::overtaken`].
    type Outcome = (Vec<(u64, u32)>, (HRESULT, HRESULT), [u64; 3]);

    fn held_auto_submits(ordered: bool) -> Outcome {
        let mut l = lanes(STAGING);
        l.ordered = ordered;
        l.lanes.insert(0, Lane::new(0, 64));
        let array = status_array(2).cast::<Instance<StatusArray>>();
        let status = |index| {
            add_ref_instance(array);
            // SAFETY: an array we created.
            unsafe { (*array).state.entries[index as usize].store(E_PENDING, Ordering::Release) };
            Command::Status(Status::new(array, index))
        };
        let results = || (result(array.cast(), 0), result(array.cast(), 1));
        let mut started = Vec::new();
        // Batch 1 submits itself: a page read and status 0 are held, plain
        // read A runs.
        read(&mut l, 0, PAGE_DESTINATION, 16);
        read(&mut l, 0, 0, 16);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(0));
        l.submit_as(0, false);
        let a = l.start().unwrap();
        started.push((a.seq, a.request.destination_size));
        l.finish(&a, Ok(()));
        assert_eq!(result(array.cast(), 0), E_PENDING);
        // Batch 2 submits itself before the title's Submit: plain read B
        // runs and fails, status 1 is held, plain read C waits.
        read(&mut l, 0, 0, 32);
        l.lanes.get_mut(&0).unwrap().unsubmitted.push(status(1));
        read(&mut l, 0, 0, 64);
        l.submit_as(0, false);
        let b = l.start().unwrap();
        started.push((b.seq, b.request.destination_size));
        l.finish(&b, Err(INVALID_DATA));
        assert_eq!(results(), (E_PENDING, E_PENDING));
        // The title's Submit; then every read runs.
        l.submit(0);
        while let Some(job) = l.start() {
            started.push((job.seq, job.request.destination_size));
            l.finish(&job, Ok(()));
        }
        (started, results(), l.overtaken)
    }

    /// mac: with `VICTORY_DSTORAGE_ORDER=1` (Native-Victory-macOS
    /// f28024f6), the held page read starts ahead of plain read C, queued
    /// after it, and each status entry reports its own segment: status 0
    /// `S_OK`, status 1 plain read B's failure.
    #[test]
    fn held_auto_submits_keep_sequence_order_status_boundaries_and_errors() {
        let (started, results, overtaken) = held_auto_submits(true);
        // Sequence numbers in enqueue order: page 0, A 1, status 0 2, B 3,
        // status 1 4, C 5.
        assert_eq!(started, [(1, 16), (3, 32), (0, 16), (5, 64)]);
        assert_eq!(results, (S_OK, INVALID_DATA), "status 0 must not take segment 1's failure");
        // One Submit released one read and two status entries held behind
        // later reads.
        assert_eq!(overtaken, [1, 1, 2]);
    }

    /// mac: without the switch (as before), the held page read and status
    /// entries are numbered at the Submit: the page read starts after
    /// plain read C, and status 0 reports read B's failure while status 1,
    /// whose segment it is, reports `S_OK`. The counters see the same.
    #[test]
    fn held_auto_submits_go_behind_later_reads_without_the_switch() {
        let (started, results, overtaken) = held_auto_submits(false);
        assert_eq!(started, [(0, 16), (1, 32), (2, 64), (3, 16)]);
        assert_eq!(results, (INVALID_DATA, S_OK));
        assert_eq!(overtaken, [1, 1, 2]);
    }

    #[test]
    fn a_page_list_the_title_changes_before_its_submit() {
        use crate::modules::xmem;
        let (mut given, mut pages) = (2usize, [0usize; 2]);
        assert_eq!(
            xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
            1
        );
        let mapped = xmem::XMemVirtualAlloc(
            std::ptr::null_mut(),
            2 * PAGE,
            0x2000 | 0x2040_0000, // reserve, 64 KiB pages
            0,
            0x04,
        );
        assert!(!mapped.is_null());
        assert_eq!(xmem::XMemMapPhysicalPages(mapped, 2, pages.as_ptr()), mapped);
        // The title's page table: still the page's previous owner when the
        // request is enqueued, the right page by its Submit.
        let mut list = [pages[0]];
        let plain = pattern(4096);
        let create: extern "system" fn(*mut c_void, *const QueueDesc, *const Guid, Out) -> HRESULT =
            call(factory(), 0x50);
        let desc = QueueDesc {
            source_type: 0,
            capacity: 4,
            priority: 1,
            name: c"pages".as_ptr(),
            options: 1,
        };
        let mut queue = std::ptr::null_mut();
        assert_eq!(create(factory(), &desc, std::ptr::null(), &mut queue), S_OK);
        let array = status_array(1);
        let r = request(
            PAGE_DESTINATION | MEMORY_SOURCE,
            list.as_mut_ptr().cast(),
            plain.len(),
            plain.as_ptr().cast(),
            0,
            plain.len(),
        );
        enqueue(queue, &r);
        let mut out = [0u8; 16];
        enqueue(queue, &request(MEMORY_SOURCE, out.as_mut_ptr().cast(), 16, plain.as_ptr().cast(), 0, 16));
        // Half of four: the queue submitted itself. Time for a read started
        // then to land in the old page.
        std::thread::sleep(std::time::Duration::from_millis(50));
        // SAFETY: the list outlives the request, which reads it when it runs.
        unsafe { std::ptr::write_volatile(list.as_mut_ptr(), pages[1]) };
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert_eq!(out, plain[..16]);
        // SAFETY: both pages are mapped read-write.
        let (first, second) = unsafe {
            (
                std::slice::from_raw_parts(mapped.cast::<u8>(), plain.len()),
                std::slice::from_raw_parts(mapped.cast::<u8>().add(PAGE), plain.len()),
            )
        };
        assert_eq!(second, plain);
        assert!(first.iter().all(|&b| b == 0), "the old page was written");
    }

    #[test]
    fn zlib_into_pages_in_place_and_across_allocations() {
        use crate::modules::xmem;
        let allocate = |n: usize| {
            let (mut pages, mut given) = (vec![0usize; n], n);
            assert_eq!(
                xmem::XMemAllocatePhysicalPages(0, &mut given, pages.as_mut_ptr()),
                1
            );
            pages
        };
        let (a, b) = (allocate(3), allocate(1));
        let plain = pattern(2 * PAGE + 100);
        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&plain, 6);
        // One allocation's pages in order (one window), then pages of two
        // (through a buffer), both from 50 bytes into the first.
        let mut destinations = [a.clone(), vec![a[0], a[1], b[0]]];
        let (queue, array) = (new_queue(1), status_array(1));
        for pages in &mut destinations {
            let mut r = request(
                ZLIB | PAGE_DESTINATION | MEMORY_SOURCE,
                pages.as_mut_ptr().cast(),
                plain.len(),
                packed.as_ptr().cast(),
                0,
                packed.len(),
            );
            r.page_offset = 50;
            enqueue(queue, &r);
        }
        enqueue_status(queue, array, 0);
        void(queue, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        for pages in &destinations {
            let mapped = xmem::XMemVirtualAlloc(
                std::ptr::null_mut(),
                3 * PAGE,
                0x2000 | 0x2040_0000, // reserve, 64 KiB pages
                0,
                0x04,
            );
            assert!(!mapped.is_null());
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, pages.as_ptr()),
                mapped
            );
            // SAFETY: all three pages are mapped read-write.
            let seen = unsafe { std::slice::from_raw_parts(mapped.cast::<u8>(), 3 * PAGE) };
            assert!(seen[..50].iter().all(|&b| b == 0));
            assert_eq!(seen[50..50 + plain.len()], plain);
            assert_eq!(
                xmem::XMemMapPhysicalPages(mapped, 3, std::ptr::null()),
                mapped
            );
        }
        assert_eq!(xmem::XMemFreePhysicalPages(3, a.as_ptr()), 1);
        assert_eq!(xmem::XMemFreePhysicalPages(1, b.as_ptr()), 1);
    }

    /// A mip handle over 64 KiB of tiled bytes whose level 0 the CPU reads
    /// (256x256 BC1, 4 KiB tiles), with one read asked for.
    fn mip_handle(size: u64) -> (u64, *mut u8) {
        use victory_gpu::mips;
        let handle = mips::hand_out(&mips::Range {
            kind: mips::Kind::Whole,
            texinfo: 0x1000,
            class: 0,
            desc: [3, 0, 0, 0, 256, 0, 256, 1 | 1 << 16, 71, 1, 0, 0, 0, 0],
            first: 0,
            size,
            cpu_read: true,
            shifted: false,
            content: None,
        });
        let at = mips::read_into(handle, 0, size);
        mips::issued(handle);
        assert!(mips::reads_pending(handle));
        (handle, at)
    }

    fn assert_dropped(handle: u64, at: *mut u8, how: &str) {
        use victory_gpu::mips;
        assert!(!mips::reads_pending(handle), "{how}: the read lands, failed");
        assert!(mips::cpu_image(handle).is_none(), "{how}: nothing of it is there");
        assert!(matches!(mips::destination(at as usize, 64), mips::Destination::Title), "{how}: its buffer is gone");
        assert!(take_hold(&request(MEMORY_SOURCE, at.cast(), 64, std::ptr::null(), 0, 64)).is_none(), "{how}: its hold is taken");
        mips::release(handle);
    }

    /// Reads into a mip handle's buffer, raw and inflated (a file's twice: the
    /// second time from the inflate cache where `VICTORY_DSTORAGE_INFLATE_CACHE`
    /// is set), in pieces of several requests: by the time the status after
    /// them is written the level is detiled, the image's.
    #[test]
    fn a_read_into_a_mip_handle_is_detiled_before_its_status() {
        use victory_formats::texture::{Dimension, Swizzle, Texture, TextureDesc};
        let desc = TextureDesc {
            dimension: Dimension::Tex2d,
            width: 256,
            height: 256,
            depth_or_array: 1,
            mips: 1,
            format: 71,
            samples: 1,
            swizzle: Swizzle::SW_4KB_S,
        };
        let layout = Texture::new(&desc).unwrap().planes[0].layout.clone();
        let tiled = pattern(layout.size as usize);
        let mut want = vec![0u8; 512 * 64];
        layout.detile(&tiled, 0, 0, &mut want, 512, 512 * 64).unwrap();
        let half = tiled.len() / 2;
        let packed = [&tiled[..half], &tiled[half..]].map(|part| miniz_oxide::deflate::compress_to_vec_zlib(part, 6));
        let whole = [&packed[0][..], &packed[1][..]].concat();
        let (_dir, file) = file_with(&whole);
        let (from_memory, from_file, array) = (new_queue(1), new_queue(0), status_array(1));
        for how in ["raw", "inflated", "inflated again"] {
            let (handle, at) = mip_handle(layout.size);
            let queue = if how == "raw" { from_memory } else { from_file };
            for k in 0..2 {
                // SAFETY: inside the handle's buffer.
                let to = unsafe { at.add(k * half) }.cast();
                let r = if how == "raw" {
                    request(MEMORY_SOURCE, to, half, tiled[k * half..].as_ptr().cast(), 0, half)
                } else {
                    request(ZLIB, to, half, file, if k == 0 { 0 } else { packed[0].len() as u64 }, packed[k].len())
                };
                enqueue(queue, &r);
            }
            enqueue_status(queue, array, 0);
            void(queue, 0x30);
            assert_eq!(wait(array, 0), S_OK, "{how}");
            assert!(!victory_gpu::mips::reads_pending(handle), "{how}: landed before the status");
            let image = victory_gpu::mips::cpu_image(handle).unwrap_or_else(|| panic!("{how}: no image"));
            assert!(image.bytes[..] == want[..], "{how}: the level's texels");
            victory_gpu::mips::release(handle);
        }
        // A request that names a handle itself is refused, and writes nothing.
        let (handle, at) = mip_handle(layout.size);
        enqueue(from_memory, &request(MEMORY_SOURCE, handle as *mut c_void, 64, tiled.as_ptr().cast(), 0, 64));
        enqueue_status(from_memory, array, 0);
        void(from_memory, 0x30);
        assert_eq!(wait(array, 0), E_INVALIDARG);
        assert!(victory_gpu::mips::reads_pending(handle));
        enqueue(from_memory, &request(MEMORY_SOURCE, at.cast(), tiled.len(), tiled.as_ptr().cast(), 0, tiled.len()));
        enqueue_status(from_memory, array, 0);
        void(from_memory, 0x30);
        assert_eq!(wait(array, 0), S_OK);
        assert!(victory_gpu::mips::cpu_image(handle).is_some());
        victory_gpu::mips::release(handle);
    }

    /// From the WinMac port (GPL-3.0): a read dropped unrun lands failed.
    #[test]
    fn closing_a_queue_lands_its_unrun_mip_reads_failed() {
        let q: QueueRef = new_queue(1).cast();
        let (handle, at) = mip_handle(1 << 15);
        enqueue_request(q, &request(MEMORY_SOURCE, at.cast(), 1 << 15, std::ptr::null(), 0, 1 << 15));
        // SAFETY: the test holds the queue.
        close_lane(unsafe { &*q }.state.id);
        assert_dropped(handle, at, "closing a queue with an unsubmitted read");

        let (handle, at) = mip_handle(1 << 15);
        enqueue_request(q, &request(MEMORY_SOURCE, at.cast(), 1 << 15, std::ptr::null(), 0, 1 << 15));
        assert_dropped(handle, at, "enqueueing onto a closed queue");

        // Submitted, and not started: the staging buffer is another's until the queue is closed.
        let q: QueueRef = new_queue(0).cast();
        // SAFETY: as above.
        let id = unsafe { &*q }.state.id;
        let scheduler = scheduler().unwrap();
        let (handle, at) = mip_handle(1 << 15);
        let all = {
            let mut lanes = scheduler.lock();
            lanes.staged += 1;
            u32::try_from(lanes.staging.max(1)).unwrap_or(u32::MAX)
        };
        enqueue_request(q, &request(ZLIB, at.cast(), 1 << 15, std::ptr::null(), 0, all as usize));
        {
            let mut lanes = scheduler.lock();
            lanes.submit(id);
            assert_eq!(lanes.lanes[&id].reads.len(), 1);
        }
        close_lane(id);
        scheduler.lock().staged -= 1;
        scheduler.work.notify_all();
        assert_dropped(handle, at, "closing a queue with a submitted read");
    }

    /// The log's lines on the test's output.
    struct Lines(Instant);

    impl tracing::Subscriber for Lines {
        fn enabled(&self, of: &tracing::Metadata<'_>) -> bool {
            *of.level() <= tracing::Level::INFO && of.target().ends_with("dstorage::arm")
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct Message(String);
            impl tracing::field::Visit for Message {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            let mut message = Message(String::new());
            event.record(&mut message);
            println!("{:8.3} {} {}", self.0.elapsed().as_secs_f64(), event.metadata().level(), message.0);
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// mac (`VICTORY_DSTORAGE_UNPACK=arm`): the title's way of reading, with
    /// the helper process as it is built, for as many seconds as
    /// `VICTORY_UNPACK_READS` says: two files of streams of 256 KiB to
    /// 6 MiB, read by batches, some of them at once. Every byte is compared,
    /// and so is what lies behind each destination. What the helper meets
    /// meanwhile (stopped, killed, short of cores) comes from outside
    /// (`tools/macos/unpack-trouble.sh`); no read may be wrong or missing.
    #[test]
    #[ignore = "needs the helper: tools/macos/unpack-trouble.sh"]
    fn reads_through_the_helper_are_right_whatever_becomes_of_it() {
        const BATCHES: usize = 6;
        const READS: usize = 12;
        /// Behind every destination: written by nobody.
        const BEHIND: usize = 4096;
        let seconds = std::env::var("VICTORY_UNPACK_READS").ok().and_then(|v| v.parse::<u64>().ok()).expect("VICTORY_UNPACK_READS: seconds");
        let began = Instant::now();
        let _ = tracing::subscriber::set_global_default(Lines(began));
        // The streams of both files have the same places and lengths there, and other bytes.
        let sizes = [256 << 10, 300_000, 512 << 10, 777_777, 1 << 20, 1 << 20, 2 << 20, 3_333_333, 6 << 20, 256 << 10, 400_000, 1 << 19];
        let plain = |file: usize, n: usize| -> Vec<u8> {
            let mut seed = (n * 7919 + 13) as u32;
            (0..sizes[n])
                .map(|i| {
                    if i % 5 == 0 {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    }
                    (seed >> 27) as u8 ^ if file == 0 { 0 } else { 0x80 }
                })
                .collect()
        };
        let made: Vec<Vec<(u64, usize, Vec<u8>)>> = (0..2)
            .map(|file| {
                let mut at = 0u64;
                (0..sizes.len())
                    .map(|n| {
                        let bytes = plain(file, n);
                        let packed = miniz_oxide::deflate::compress_to_vec_zlib(&bytes, 1);
                        let stream = (at, packed.len(), bytes);
                        at += packed.len() as u64;
                        stream
                    })
                    .collect()
            })
            .collect();
        let files: Vec<_> = made
            .iter()
            .map(|streams| {
                let mut whole = Vec::new();
                for (_, _, bytes) in streams {
                    whole.extend(miniz_oxide::deflate::compress_to_vec_zlib(bytes, 1));
                }
                file_with(&whole)
            })
            .collect();
        let queue = new_queue(0);
        let array = status_array(BATCHES as u32);
        let done: extern "system" fn(*mut c_void, u32) -> bool = call(array, 0x18);
        // By batch: its reads (file, stream, destination), and when it was submitted.
        type Batch = Option<(Vec<(usize, usize, Vec<u8>)>, Instant)>;
        let mut batches: Vec<Batch> = (0..BATCHES).map(|_| None).collect();
        let (mut next, mut reads, mut bytes, mut waits) = (0usize, 0u64, 0u64, Vec::new());
        let until = began.elapsed() + Duration::from_secs(seconds);
        let rest = Duration::from_secs(std::env::var("VICTORY_UNPACK_REST").ok().and_then(|v| v.parse().ok()).unwrap_or(0));
        let mut burst = Instant::now();
        println!("reading from {:.3} on", began.elapsed().as_secs_f64());
        loop {
            let over = began.elapsed() >= until;
            // (`VICTORY_UNPACK_REST`: every 2 s nothing is read for so many seconds, once all is there, as between two scenes.)
            let hold = over || (!rest.is_zero() && burst.elapsed() >= Duration::from_secs(2));
            for (index, batch) in batches.iter_mut().enumerate() {
                if let Some((_, at)) = batch {
                    if !done(array, index as u32) {
                        assert!(at.elapsed() < Duration::from_secs(20), "a batch never ended");
                        continue;
                    }
                    assert_eq!(result(array, index as u32), S_OK);
                    let (into, at) = batch.take().unwrap();
                    waits.push(at.elapsed().as_secs_f64() * 1e3);
                    for (file, n, out) in into {
                        let right = &made[file][n].2;
                        assert!(out[..right.len()] == right[..], "WRONG BYTES: file {file}, stream {n}");
                        assert!(out[right.len()..].iter().all(|&b| b == 0xa5), "written behind the destination: file {file}, stream {n}");
                        (reads, bytes) = (reads + 1, bytes + right.len() as u64);
                    }
                }
                if hold {
                    continue;
                }
                let mut into: Vec<(usize, usize, Vec<u8>)> = (0..READS)
                    .map(|_| {
                        next += 1;
                        let (file, n) = (next % 2, next * 5 % sizes.len());
                        (file, n, vec![0xa5u8; sizes[n] + BEHIND])
                    })
                    .collect();
                for (file, n, out) in &mut into {
                    let (at, len, right) = &made[*file][*n];
                    enqueue(queue, &request(ZLIB, out.as_mut_ptr().cast(), right.len(), files[*file].1, *at, *len));
                }
                enqueue_status(queue, array, index as u32);
                void(queue, 0x30);
                *batch = Some((into, Instant::now()));
            }
            if hold && batches.iter().all(Option::is_none) {
                if over {
                    break;
                }
                std::thread::sleep(rest);
                burst = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        waits.sort_by(f64::total_cmp);
        let at = |hundredth: usize| waits[(waits.len() * hundredth / 100).min(waits.len() - 1)];
        println!("{reads} reads, {:.1} MB, all right; a batch's ms p50 {:.1} p95 {:.1} p99 {:.1} max {:.1}", bytes as f64 / 1e6, at(50), at(95), at(99), at(100));
        println!("{}", arm::run_line().unwrap_or_else(|| "the helper was in time with every read".into()));
    }
}
