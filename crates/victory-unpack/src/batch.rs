//! The exchange by batches (the helper: macOS; the client: macOS, and
//! Windows as Wine on a Mac gives it): a caller posts a job and goes on to its
//! next one; the helper's threads take jobs as they come, read the stream
//! from the file themselves and unpack it into shared memory; the caller
//! takes what is done when it comes back, and copies it where it belongs.
//! Nobody sleeps for one stream: the helper is woken when a job comes while
//! a thread of its is idle, a caller that waits when its oldest job is done
//! or half of those it has out are.
//!
//! The shared memory (a file the client makes and maps, which the helper
//! maps and removes; a file because the client under Wine has no other
//! memory to share with a process of the host): a header, [`SLOTS`] job slots, then the output area of [`AREA`] bytes.
//! The helper is told what to do through the slots and woken through its
//! standard input; it names files only as the client named them to it
//! ([`Client::file`]), opens them for reading, and writes nowhere but the
//! output area. Every number a slot holds is held to the area and to
//! [`crate::SOURCE_MOST`] before it is used. The helper ends when its input
//! ends.
//!
//! A caller need not wait for a job that is late: it takes back one the
//! helper has not begun ([`Client::withdraw`]), or gives up one it is at
//! ([`Client::abandon`]), whose place nobody gets before the helper has
//! ended it. A helper that is gone, or is ended ([`Client::kill`]), ends
//! this exchange for good: every job not taken yet is the caller's to unpack
//! by itself ([`Taken::Lost`]), and what the helper still writes stays in a
//! shared area nobody reads. The next helper has an exchange and an area of
//! its own ([`crate::keeper`]).

use std::collections::BTreeMap;
use std::ffi::{OsStr, c_void};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::SOURCE_MOST;

/// Jobs in flight at most.
pub const SLOTS: usize = 256;
/// The output area: what the jobs in flight unpack to, together. (Its
/// pages are a file's: the fewer of them are written, the less the system
/// writes behind; the area is given out from its beginning.)
pub const AREA: usize = 128 << 20;
/// What the area is given out in.
const GRAIN: usize = 64 << 10;
/// What `bc` says of a zlib job whose Adler-32 is not to be checked.
pub const ZLIB_NO_ADLER: u32 = 1;
/// Callers at most (each is woken by itself).
pub const CALLERS: usize = 64;

#[cfg(unix)]
unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileMappingW(file: *mut c_void, security: *const c_void, protect: u32, size_high: u32, size_low: u32, name: *const u16) -> *mut c_void;
    fn MapViewOfFile(mapping: *mut c_void, access: u32, offset_high: u32, offset_low: u32, bytes: usize) -> *mut c_void;
    fn UnmapViewOfFile(at: *const c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

/// A slot's state.
const FREE: u32 = 0;
const POSTED: u32 = 1;
const TAKEN: u32 = 2;
const DONE: u32 = 3;
const FAILED: u32 = 4;

#[repr(C)]
struct Header {
    /// The helper's threads that found no job and are about to sleep, or do.
    idle: AtomicU32,
    spare: AtomicU32,
    /// Wakes sent: to the helper, to the callers.
    woken: [AtomicU64; 2],
    /// By caller: the jobs of its the helper has ended, in all.
    ended: [AtomicU64; CALLERS],
    /// By caller: the count of `ended` at which it wants to be woken.
    wanted: [AtomicU64; CALLERS],
}

#[repr(C)]
struct Slot {
    state: AtomicU32,
    kind: AtomicU32,
    bc: AtomicU32,
    file: AtomicU32,
    /// Whose it is, and whether that caller waits for this very job.
    caller: AtomicU32,
    wake: AtomicU32,
    offset: AtomicU64,
    source: AtomicU64,
    at: AtomicU64,
    room: AtomicU64,
    written: AtomicU64,
}

/// When the helper took a slot's job and when it had ended it, in
/// nanoseconds of its own clock (0: not said).
#[repr(C)]
struct Times {
    taken: AtomicU64,
    ended: AtomicU64,
}

/// (Behind the slots: they are where they were, for a helper of an older
/// build too, which leaves the times 0.)
const TIMES_AT: usize = size_of::<Header>() + SLOTS * size_of::<Slot>();
/// Behind the times, by slot: which post of its client's the job is, from 1
/// (0: not said, by a client of an older build). The helper takes the oldest
/// job first; by the slots' own order a job in a high one waited for as long
/// as new ones kept coming into the lower ones.
const ORDER_AT: usize = TIMES_AT + SLOTS * size_of::<Times>();
const TABLE: usize = ORDER_AT + SLOTS * size_of::<AtomicU64>();
/// The area starts on a page (16 KiB on Apple silicon).
const AREA_AT: usize = TABLE.next_multiple_of(16 << 10);
const _: () = assert!(AREA_AT == 32 << 10, "the area moved: a helper of an older build would write beside it");
const SIZE: usize = AREA_AT + AREA;

struct Shared {
    at: *mut u8,
}

// SAFETY: the mapping is shared by design; its header and slots are atomics,
// and a part of the area belongs to one job, written by the helper while the
// slot says taken and read by the client once it says done.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    /// Maps `file` (of [`SIZE`] bytes, open for reading and writing), shared.
    #[cfg(unix)]
    fn map(file: &File) -> std::io::Result<Shared> {
        use std::os::fd::AsRawFd;
        // SAFETY: a shared mapping of a file of ours, of the size it has.
        let at = unsafe { mmap(std::ptr::null_mut(), SIZE, 1 | 2, 1, file.as_raw_fd(), 0) };
        if at as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Shared { at: at.cast() })
    }

    /// Maps `file` (of [`SIZE`] bytes, open for reading and writing), shared.
    #[cfg(windows)]
    fn map(file: &File) -> std::io::Result<Shared> {
        use std::os::windows::io::AsRawHandle;
        const PAGE_READWRITE: u32 = 4;
        const FILE_MAP_ALL_ACCESS: u32 = 0xf001f;
        // SAFETY: a mapping of a file of ours, all of it; the view outlives
        // the mapping's handle, as the system allows.
        let at = unsafe {
            let mapping = CreateFileMappingW(file.as_raw_handle().cast(), std::ptr::null(), PAGE_READWRITE, 0, 0, std::ptr::null());
            if mapping.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let at = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, SIZE);
            let error = std::io::Error::last_os_error();
            CloseHandle(mapping);
            if at.is_null() {
                return Err(error);
            }
            at
        };
        Ok(Shared { at: at.cast() })
    }

    fn header(&self) -> &Header {
        // SAFETY: the mapping begins with a header (zero bytes are a valid one).
        unsafe { &*self.at.cast::<Header>() }
    }

    fn slot(&self, n: usize) -> &Slot {
        assert!(n < SLOTS);
        // SAFETY: `SLOTS` slots follow the header (zero bytes are valid ones).
        unsafe { &*self.at.add(size_of::<Header>()).cast::<Slot>().add(n) }
    }

    fn times(&self, n: usize) -> &Times {
        assert!(n < SLOTS);
        // SAFETY: `SLOTS` pairs of times follow the slots (zero bytes are valid ones).
        unsafe { &*self.at.add(TIMES_AT).cast::<Times>().add(n) }
    }

    /// Which post of the client's slot `n`'s job is ([`ORDER_AT`]).
    fn order(&self, n: usize) -> &AtomicU64 {
        assert!(n < SLOTS);
        // SAFETY: `SLOTS` numbers follow the times (zero bytes are valid ones).
        unsafe { &*self.at.add(ORDER_AT).cast::<AtomicU64>().add(n) }
    }

    /// The helper's: takes the oldest job posted, if there is one.
    #[cfg(unix)]
    fn take(&self) -> Option<usize> {
        loop {
            let posted = |&n: &usize| self.slot(n).state.load(SeqCst) == POSTED;
            let oldest = (0..SLOTS).filter(posted).min_by_key(|&n| self.order(n).load(SeqCst))?;
            // (Taken by another thread since, or withdrawn: the next oldest.)
            if self.slot(oldest).state.compare_exchange(POSTED, TAKEN, SeqCst, SeqCst).is_ok() {
                return Some(oldest);
            }
        }
    }

    /// `len` bytes of the area from `at`, if they lie in it.
    fn part(&self, at: u64, len: u64) -> Option<*mut u8> {
        let (at, len) = (usize::try_from(at).ok()?, usize::try_from(len).ok()?);
        // SAFETY: inside the mapping, as just checked.
        (at <= AREA && len <= AREA - at).then(|| unsafe { self.at.add(AREA_AT + at) })
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `map`.
        #[cfg(unix)]
        unsafe {
            munmap(self.at.cast(), SIZE);
        }
        // SAFETY: the view made in `map`.
        #[cfg(windows)]
        unsafe {
            UnmapViewOfFile(self.at.cast());
        }
    }
}

/// The name on the host of a file this side names `wide` (NUL-terminated),
/// as Wine's own export gives it; none where there is no Wine, or no such
/// name.
#[cfg(windows)]
pub fn host_name_wide(wide: &[u16]) -> Option<std::ffi::OsString> {
    use std::ffi::{CStr, c_char};
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleA(name: *const u8) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const u8) -> *mut c_void;
        fn GetProcessHeap() -> *mut c_void;
        fn HeapFree(heap: *mut c_void, flags: u32, memory: *mut c_void) -> i32;
    }
    if wide.last() != Some(&0) {
        return None;
    }
    // SAFETY: kernel32 is loaded in every process; Wine's is
    // `char * CDECL wine_get_unix_file_name(LPCWSTR)`, whose answer is a
    // NUL-terminated string from the process heap, ours to free.
    unsafe {
        let kernel32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
        if kernel32.is_null() {
            return None;
        }
        let get = GetProcAddress(kernel32, c"wine_get_unix_file_name".as_ptr().cast());
        if get.is_null() {
            return None;
        }
        let get: unsafe extern "C" fn(*const u16) -> *mut c_char = std::mem::transmute(get);
        let name = get(wide.as_ptr());
        if name.is_null() {
            return None;
        }
        let text = CStr::from_ptr(name).to_str().ok().map(std::ffi::OsString::from);
        HeapFree(GetProcessHeap(), 0, name.cast());
        text
    }
}

/// [`host_name_wide`] of a path.
#[cfg(windows)]
pub fn host_name_of(path: &Path) -> Option<std::ffi::OsString> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    host_name_wide(&wide)
}

/// A job a caller posted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Job {
    slot: usize,
    at: usize,
    room: usize,
    caller: u32,
}

/// The moments of a job, in nanoseconds: when its caller posted it and when
/// it saw it ended, by the caller's clock; when the helper took it and when
/// it had ended it, by the helper's ([`Client::times`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moments {
    pub posted: u64,
    pub taken: u64,
    pub ended: u64,
    pub seen: u64,
}

impl Moments {
    /// The job's three parts, in nanoseconds: posted to taken, taken to
    /// ended, ended to seen; `apart`: the helper's clock less the caller's.
    pub fn parts(&self, apart: i64) -> [u64; 3] {
        let here = |theirs: u64| theirs as i64 - apart;
        let part = |from: i64, to: i64| to.saturating_sub(from).max(0) as u64;
        [part(self.posted as i64, here(self.taken)), self.ended.saturating_sub(self.taken), part(here(self.ended), self.seen as i64)]
    }
}

/// How far the helper's clock is from its client's (the two count from
/// moments of their own, and under Wine the client's is another one of the
/// system's). Nothing is asked of the helper for it: no job is taken before
/// it is posted, or seen ended before it is, so every job bounds the
/// distance from both sides, and the quickest ones closely.
#[derive(Clone, Copy, Debug, Default)]
pub struct Clocks {
    bounds: Option<(i64, i64)>,
}

impl Clocks {
    pub fn add(&mut self, job: &Moments) {
        let own = (job.ended as i64 - job.seen as i64, job.taken as i64 - job.posted as i64);
        let (least, most) = self.bounds.map_or(own, |(least, most)| (least.max(own.0), most.min(own.1)));
        // (No distance fits both: the clocks went apart since. From this job on anew.)
        self.bounds = Some(if least <= most { (least, most) } else { own });
    }

    /// The helper's clock less the client's, and how far off that may be.
    pub fn apart(&self) -> Option<(i64, u64)> {
        self.bounds.map(|(least, most)| (least + (most - least) / 2, ((most - least) / 2).unsigned_abs()))
    }
}

/// What became of a job.
pub enum Taken<'a> {
    /// Not done yet.
    Running,
    /// Done: the bytes, in the shared area until the job is let go.
    Done(&'a [u8]),
    /// The helper could not unpack it, or is gone: the caller's to do.
    Lost,
}

/// The client's state under its lock: free slots, and the area's free runs.
struct Books {
    slots: Vec<usize>,
    free: BTreeMap<usize, usize>,
    files: u32,
}

/// The client's end: any number of callers post through one.
pub struct Client {
    shared: Arc<Shared>,
    books: Mutex<Books>,
    to: Mutex<TcpStream>,
    child: Mutex<Child>,
    /// By caller, counts its wakes: what it waited for is done, or the helper is gone.
    turns: Arc<Vec<(Mutex<u64>, Condvar)>>,
    /// By caller: the jobs of its let go after the helper ended them.
    settled: Vec<AtomicU64>,
    callers: AtomicU32,
    /// Jobs posted, in all ([`ORDER_AT`]).
    posts: AtomicU64,
    gone: Arc<AtomicBool>,
    native: Arc<AtomicBool>,
    /// Jobs given up and still the helper's, the oldest first, and when each was given up.
    abandoned: Mutex<Vec<(Job, Instant)>>,
}

impl Client {
    /// Makes the shared file `shared` (it must not be there), starts
    /// `program batch <helper's name of the file> <threads> <port> <word>`
    /// and waits for the helper to connect, say the word and map the file;
    /// the helper removes the file once it has it. `named`: the file as the
    /// helper is to name it (the same path here; under Wine, the host's).
    ///
    /// The two talk over a connection of this machine to itself (Wine
    /// gives a process of the host neither our pipes, without a console,
    /// nor a handle to end it by): it ends with either of them, however
    /// that one ends.
    pub fn start(program: &Path, threads: usize, wait: Duration, shared: &Path, named: &OsStr) -> std::io::Result<Client> {
        Client::start_with(program, threads, wait, shared, named, || {})
    }

    /// [`Client::start`]; `replies` is called once on the thread that hears
    /// the helper's replies, before it hears any (for its priority).
    pub fn start_with(program: &Path, threads: usize, wait: Duration, shared: &Path, named: &OsStr, replies: impl FnOnce() + Send + 'static) -> std::io::Result<Client> {
        use std::hash::{BuildHasher, Hasher};
        let until = Instant::now() + wait;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        // A word nobody else on this machine knows: the first to connect and say it is the helper.
        let word: [u8; 16] = {
            let random = || std::collections::hash_map::RandomState::new().build_hasher().finish();
            let mut word = [0u8; 16];
            word[..8].copy_from_slice(&random().to_le_bytes());
            word[8..].copy_from_slice(&random().to_le_bytes());
            word
        };
        let said: String = word.iter().map(|b| format!("{b:02x}")).collect();
        let file = File::options().read(true).write(true).create_new(true).open(shared)?;
        let unlink = || {
            let _ = std::fs::remove_file(shared);
        };
        let made = file.set_len(SIZE as u64).and_then(|()| Shared::map(&file)).and_then(|shared| {
            let port = listener.local_addr()?.port();
            let child = Command::new(program)
                .arg("batch")
                .arg(named)
                .arg(threads.max(1).to_string())
                .arg(port.to_string())
                .arg(&said)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()?;
            Ok((shared, child))
        });
        drop(file);
        let (shared, mut child) = match made {
            Ok(made) => made,
            Err(e) => {
                unlink();
                return Err(e);
            }
        };
        let connected = loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut heard = [0u8; 16];
                    let right = stream.set_nonblocking(false).and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(1)))).and_then(|()| stream.read_exact(&mut heard)).is_ok() && heard == word;
                    if right {
                        // (A helper that reads nothing must not hold a caller in a write to it.)
                        break stream.set_read_timeout(None).and_then(|()| stream.set_write_timeout(Some(Duration::from_millis(100)))).and_then(|()| stream.set_nodelay(true)).map(|()| stream);
                    }
                }
                Err(e) if e.kind() != std::io::ErrorKind::WouldBlock => break Err(e),
                Err(_) => {}
            }
            if Instant::now() >= until {
                break Err(std::io::Error::other("the helper did not connect in time"));
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        let (to, mut from) = match connected.and_then(|stream| Ok((stream.try_clone()?, stream))) {
            Ok(both) => both,
            Err(e) => {
                unlink();
                // (Never waited for: see `Client::kill`.)
                let _ = child.kill();
                let _ = child.try_wait();
                return Err(e);
            }
        };
        let turns: Arc<Vec<(Mutex<u64>, Condvar)>> = Arc::new((0..CALLERS).map(|_| (Mutex::new(0u64), Condvar::new())).collect());
        let gone = Arc::new(AtomicBool::new(false));
        let native = Arc::new(AtomicBool::new(false));
        let told = native.clone();
        // The helper's first byte says the memory is mapped; every later one
        // names a caller to wake; the end says the helper is gone.
        let (ready, said) = (Arc::new((Mutex::new(false), Condvar::new())), (turns.clone(), gone.clone()));
        let heard = ready.clone();
        std::thread::Builder::new().name("unpack replies".into()).spawn(move || {
            replies();
            let mut bytes = [0u8; 64];
            let mut first = true;
            loop {
                let n = match from.read(&mut bytes) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                for &byte in &bytes[..n] {
                    if std::mem::take(&mut first) {
                        told.store(byte == b'a', SeqCst);
                        *heard.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        heard.1.notify_all();
                    } else if let Some(turn) = said.0.get(usize::from(byte)) {
                        *turn.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                        turn.1.notify_all();
                    }
                }
            }
            said.1.store(true, SeqCst);
            for turn in said.0.iter() {
                *turn.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                turn.1.notify_all();
            }
            heard.1.notify_all();
        })?;
        let mapped = {
            let guard = ready.0.lock().unwrap_or_else(|e| e.into_inner());
            let (guard, _) = ready.1.wait_timeout_while(guard, until.saturating_duration_since(Instant::now()), |ready| !*ready && !gone.load(SeqCst)).unwrap_or_else(|e| e.into_inner());
            *guard
        };
        unlink();
        if !mapped {
            let _ = to.shutdown(std::net::Shutdown::Both);
            let _ = child.kill();
            let _ = child.try_wait();
            return Err(std::io::Error::other("the helper did not map the shared memory in time"));
        }
        Ok(Client {
            shared: Arc::new(shared),
            books: Mutex::new(Books { slots: (0..SLOTS).rev().collect(), free: BTreeMap::from([(0, AREA)]), files: 0 }),
            to: Mutex::new(to),
            child: Mutex::new(child),
            turns,
            settled: (0..CALLERS).map(|_| AtomicU64::new(0)).collect(),
            callers: AtomicU32::new(0),
            posts: AtomicU64::new(0),
            gone,
            native,
            abandoned: Mutex::new(Vec::new()),
        })
    }

    /// Names a file to the helper (it opens it for reading): its number for [`Client::post`].
    pub fn file(&self, path: &Path) -> std::io::Result<u32> {
        let bytes = path.as_os_str().as_encoded_bytes();
        let len = u16::try_from(bytes.len()).map_err(std::io::Error::other)?;
        let id = {
            let mut books = self.books.lock().unwrap_or_else(|e| e.into_inner());
            books.files += 1;
            books.files
        };
        let mut message = vec![b'F'];
        message.extend_from_slice(&id.to_le_bytes());
        message.extend_from_slice(&len.to_le_bytes());
        message.extend_from_slice(bytes);
        self.to.lock().unwrap_or_else(|e| e.into_inner()).write_all(&message)?;
        Ok(id)
    }

    /// A caller's number, for [`Client::post`] and [`Client::wait`]: one a
    /// thread that posts. `None` past [`CALLERS`] of them.
    pub fn caller(&self) -> Option<u32> {
        let caller = self.callers.fetch_add(1, SeqCst);
        ((caller as usize) < CALLERS).then_some(caller)
    }

    /// Whether the helper says it is built for Apple silicon (one built for
    /// x86-64 unpacks no faster than its client does).
    pub fn native(&self) -> bool {
        self.native.load(SeqCst)
    }

    /// Whether the helper is gone (then nothing is posted any more).
    pub fn gone(&self) -> bool {
        self.gone.load(SeqCst)
    }

    /// Wakes sent so far: to the helper, to the callers.
    pub fn wakes(&self) -> [u64; 2] {
        let woken = &self.shared.header().woken;
        [woken[0].load(SeqCst), woken[1].load(SeqCst)]
    }

    /// Posts a job of `caller`'s: `source` bytes at `offset` of file `file`, of `kind`
    /// (and block format `bc`), unpacking to `room` bytes. `None`: no slot or
    /// no room in the area now (take what is done and try again), or the
    /// job is more than the helper takes, or the helper is gone.
    #[allow(clippy::too_many_arguments)]
    pub fn post(&self, caller: u32, kind: u32, bc: u32, file: u32, offset: u64, source: usize, room: usize) -> Option<Job> {
        if self.gone() || caller as usize >= CALLERS || source > SOURCE_MOST || room == 0 || room > AREA {
            return None;
        }
        let need = room.next_multiple_of(GRAIN);
        let (slot, at) = {
            let mut books = self.books.lock().unwrap_or_else(|e| e.into_inner());
            let (&at, &len) = books.free.iter().find(|&(_, &len)| len >= need)?;
            let slot = books.slots.pop()?;
            books.free.remove(&at);
            if len > need {
                books.free.insert(at + need, len - need);
            }
            (slot, at)
        };
        let s = self.shared.slot(slot);
        s.kind.store(kind, SeqCst);
        s.bc.store(bc, SeqCst);
        s.file.store(file, SeqCst);
        s.caller.store(caller, SeqCst);
        s.wake.store(0, SeqCst);
        s.offset.store(offset, SeqCst);
        s.source.store(source as u64, SeqCst);
        s.at.store(at as u64, SeqCst);
        s.room.store(room as u64, SeqCst);
        s.written.store(0, SeqCst);
        let times = self.shared.times(slot);
        times.taken.store(0, SeqCst);
        times.ended.store(0, SeqCst);
        self.shared.order(slot).store(self.posts.fetch_add(1, SeqCst) + 1, SeqCst);
        s.state.store(POSTED, SeqCst);
        // (The helper's thread counts itself idle before its last look at
        // the slots: either it sees this job, or this sees it idle.)
        let header = self.shared.header();
        if header.idle.load(SeqCst) > 0 {
            header.woken[0].fetch_add(1, SeqCst);
            if self.to.lock().unwrap_or_else(|e| e.into_inner()).write_all(b"W").is_err() {
                self.gone.store(true, SeqCst);
            }
        }
        Some(Job { slot, at, room, caller })
    }

    /// What became of `job`; it stays the caller's until [`Client::done`].
    pub fn look(&self, job: &Job) -> Taken<'_> {
        let s = self.shared.slot(job.slot);
        match s.state.load(SeqCst) {
            DONE => {
                // What it says it wrote is held to what was asked for.
                let written = usize::try_from(s.written.load(SeqCst)).ok().filter(|&n| n <= job.room);
                match written.and_then(|n| self.shared.part(job.at as u64, n as u64).map(|at| (at, n))) {
                    // SAFETY: inside the area, the job's own part, which the helper has done with.
                    Some((at, n)) => Taken::Done(unsafe { std::slice::from_raw_parts(at, n) }),
                    None => Taken::Lost,
                }
            }
            FAILED => Taken::Lost,
            _ if self.gone() => Taken::Lost,
            _ => Taken::Running,
        }
    }

    /// When the helper took `job` and when it had ended it, in nanoseconds
    /// of its own clock; `None` if it did not say. Of a job that is ended
    /// and not let go yet.
    pub fn times(&self, job: &Job) -> Option<[u64; 2]> {
        let times = self.shared.times(job.slot);
        let said = [times.taken.load(SeqCst), times.ended.load(SeqCst)];
        (said[0] != 0 && said[1] >= said[0]).then_some(said)
    }

    /// Lets `job` go: its slot and its part of the area are free again. A
    /// job the helper may still be at keeps both (the helper is gone or
    /// being killed then: nothing is posted again).
    pub fn done(&self, job: Job) {
        let s = self.shared.slot(job.slot);
        if !matches!(s.state.load(SeqCst), DONE | FAILED) {
            return;
        }
        s.state.store(FREE, SeqCst);
        self.settled[job.caller as usize].fetch_add(1, SeqCst);
        self.free(job);
    }

    /// Takes `job` back if no thread of the helper's has begun it: then the
    /// helper never will, and its slot and its part of the area are free
    /// again. `false`: it is the helper's (or ended), and nothing is changed.
    pub fn withdraw(&self, job: &Job) -> bool {
        // (The helper takes a job by the same exchange: one of the two has it.)
        if self.shared.slot(job.slot).state.compare_exchange(POSTED, FREE, SeqCst, SeqCst).is_err() {
            return false;
        }
        // (Not one of the `settled`: the helper has not counted it as ended.)
        self.free(*job);
        true
    }

    /// Whether a thread of the helper's is at `job` now.
    pub fn taken(&self, job: &Job) -> bool {
        self.shared.slot(job.slot).state.load(SeqCst) == TAKEN
    }

    /// The jobs of `caller`'s the helper has ended, in all: while this
    /// grows, the helper works, however late it is.
    pub fn ended(&self, caller: u32) -> u64 {
        self.shared.header().ended.get(caller as usize).map_or(0, |n| n.load(SeqCst))
    }

    /// `job`'s slot (its state is `FREE`) and its part of the area, for other jobs.
    fn free(&self, job: Job) {
        let mut books = self.books.lock().unwrap_or_else(|e| e.into_inner());
        let (mut at, mut len) = (job.at, job.room.next_multiple_of(GRAIN));
        if let Some((&before, &size)) = books.free.range(..at).next_back()
            && before + size == at
        {
            books.free.remove(&before);
            (at, len) = (before, size + len);
        }
        if let Some(size) = books.free.remove(&(at + len)) {
            len += size;
        }
        books.free.insert(at, len);
        books.slots.push(job.slot);
    }

    /// Waits, `wait` at most, until `oldest` (the oldest job its caller has
    /// out) is ended, or half of the `out` jobs that caller has out are, or
    /// the helper is gone (`out` 1: until any one job of its caller's is
    /// ended). `false`: `wait` passed with none of that (the
    /// caller's to say what then: [`Client::abandon`], [`Client::kill`]).
    pub fn wait(&self, wait: Duration, oldest: &Job, out: usize) -> bool {
        let (header, caller, slot) = (self.shared.header(), oldest.caller as usize, self.shared.slot(oldest.slot));
        // (Ended and not let go yet: `ended` less `settled`.)
        let wanted = self.settled[caller].load(SeqCst) + out.div_ceil(2).max(1) as u64;
        let ready = || !matches!(slot.state.load(SeqCst), POSTED | TAKEN) || header.ended[caller].load(SeqCst) >= wanted;
        let until = Instant::now() + wait;
        let mut turn = self.turns[caller].0.lock().unwrap_or_else(|e| e.into_inner());
        let seen = *turn;
        // Said before the look: the helper ends a job and then looks at
        // these, so either it sees them or `ready` sees the job ended.
        header.wanted[caller].store(wanted, SeqCst);
        slot.wake.store(1, SeqCst);
        let mut in_time = true;
        while !ready() && *turn == seen && !self.gone() {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                in_time = false;
                break;
            }
            turn = self.turns[caller].1.wait_timeout(turn, left.min(Duration::from_millis(50))).unwrap_or_else(|e| e.into_inner()).0;
        }
        slot.wake.store(0, SeqCst);
        header.wanted[caller].store(0, SeqCst);
        in_time
    }

    /// Gives `job` up: its caller unpacks the stream by itself and takes
    /// nothing of what the helper makes of it. Its slot and its part of the
    /// area stay taken until the helper has ended it ([`Client::reap`]), so
    /// that a late answer is written where nobody else's bytes are.
    pub fn abandon(&self, job: Job) {
        self.abandoned.lock().unwrap_or_else(|e| e.into_inner()).push((job, Instant::now()));
    }

    /// Lets go the abandoned jobs the helper has ended since. Returns how
    /// long ago the oldest still with the helper was abandoned (none: none
    /// is).
    pub fn reap(&self) -> Option<Duration> {
        let ended: Vec<Job> = {
            let mut abandoned = self.abandoned.lock().unwrap_or_else(|e| e.into_inner());
            let (ended, running): (Vec<_>, Vec<_>) = abandoned.drain(..).partition(|(job, _)| matches!(self.shared.slot(job.slot).state.load(SeqCst), DONE | FAILED));
            *abandoned = running;
            ended.into_iter().map(|(job, _)| job).collect()
        };
        for job in ended {
            self.done(job);
        }
        self.abandoned.lock().unwrap_or_else(|e| e.into_inner()).first().map(|(_, at)| at.elapsed())
    }

    /// Ends the helper for good.
    pub fn kill(&self) {
        self.gone.store(true, SeqCst);
        // The connection's end ends the helper (under Wine there is nothing else to end it by).
        let _ = self.to.lock().unwrap_or_else(|e| e.into_inner()).shutdown(std::net::Shutdown::Both);
        // The process is asked to end and never waited for: under Wine
        // there is no handle to it, and a wait for a helper that is stuck
        // would hold the caller (in the game, the collector with its reads)
        // for as long. The helper's own reading of the connection ends it.
        let mut child = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = child.kill();
        let _ = child.try_wait();
        drop(child);
        for turn in self.turns.iter() {
            *turn.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            turn.1.notify_all();
        }
    }

    /// The helper's process id (for the test that kills it).
    pub fn helper(&self) -> u32 {
        self.child.lock().unwrap_or_else(|e| e.into_inner()).id()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.kill();
    }
}

/// The helper's whole run in this way of exchange: `shared` is the shared
/// file (removed here once it is mapped), `threads` its unpacking threads;
/// messages come on `messages` (`W`: look at the slots; `F`, a number, a
/// length and a path: a file to read from), a byte goes to `replies` when
/// the memory is mapped, and then a caller's number when what that caller
/// waits for is ended. Ends when `messages` ends.
#[cfg(unix)]
pub fn serve(shared: &Path, threads: usize, mut messages: impl Read, replies: impl Write + Send + 'static) -> std::io::Result<()> {
    use victory_formats::bcpack::Tables;
    let file = File::options().read(true).write(true).open(shared)?;
    if file.metadata()?.len() != SIZE as u64 {
        return Err(std::io::Error::other("the shared file is not of the size agreed"));
    }
    let mapped = Shared::map(&file);
    // Mapped or not, the file has no further use: its pages live while the two mappings do.
    let _ = std::fs::remove_file(shared);
    let shared = Arc::new(mapped?);
    drop(file);
    let files: Arc<Files> = Arc::default();
    let turn = Arc::new((Mutex::new(0u64), Condvar::new()));
    let replies = Arc::new(Mutex::new(replies));
    // The threads below only unpack. This one alone reads `messages`, and
    // the process ends when it returns: threads stuck in their work do not
    // keep a helper whose client is gone or has given it up.
    // `VICTORY_UNPACK_STALL_MS` (a test's): every job waits that long first.
    let stall: u64 = std::env::var("VICTORY_UNPACK_STALL_MS").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    let began = Instant::now();
    let clock = move || began.elapsed().as_nanos() as u64 + 1;
    for n in 0..threads.max(1) {
        let (shared, files, turn, replies) = (shared.clone(), files.clone(), turn.clone(), replies.clone());
        std::thread::Builder::new().name(format!("unpack {n}")).spawn(move || {
            let mut source = Vec::new();
            let mut tables: Option<Result<Tables, &'static str>> = None;
            let header = shared.header();
            let take = || shared.take();
            loop {
                let slot = match take() {
                    Some(slot) => slot,
                    None => {
                        // Idle: counted before the last look, so that a job
                        // posted now is either seen here or wakes this thread.
                        let mut at = turn.0.lock().unwrap_or_else(|e| e.into_inner());
                        let seen = *at;
                        header.idle.fetch_add(1, SeqCst);
                        let found = take();
                        if found.is_none() {
                            while *at == seen {
                                at = turn.1.wait(at).unwrap_or_else(|e| e.into_inner());
                            }
                        }
                        header.idle.fetch_sub(1, SeqCst);
                        match found {
                            Some(slot) => slot,
                            None => continue,
                        }
                    }
                };
                let s = shared.slot(slot);
                shared.times(slot).taken.store(clock(), SeqCst);
                // (A test's: a helper whose threads are stuck in their work.)
                if stall != 0 {
                    std::thread::sleep(Duration::from_millis(stall));
                }
                let written = unpack(&shared, &files, s, &mut source, &mut tables);
                s.written.store(written.unwrap_or(0) as u64, SeqCst);
                shared.times(slot).ended.store(clock(), SeqCst);
                s.state.store(if written.is_some() { DONE } else { FAILED }, SeqCst);
                // The job is ended before its caller's wishes are looked at (see `Client::wait`).
                let mut wake = s.wake.swap(0, SeqCst) != 0;
                if let Some(caller) = u8::try_from(s.caller.load(SeqCst)).ok().filter(|&c| usize::from(c) < CALLERS) {
                    let ended = header.ended[usize::from(caller)].fetch_add(1, SeqCst) + 1;
                    wake |= ended == header.wanted[usize::from(caller)].load(SeqCst);
                    if wake {
                        header.woken[1].fetch_add(1, SeqCst);
                        let mut replies = replies.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = replies.write_all(&[caller]).and_then(|()| replies.flush());
                    }
                }
            }
        })?;
    }
    {
        // The memory is mapped and the threads are there.
        let mut replies = replies.lock().unwrap_or_else(|e| e.into_inner());
        // (The byte says what this helper is built for: see `Client::native`.)
        replies.write_all(if cfg!(target_arch = "aarch64") { b"a" } else { b"x" }).and_then(|()| replies.flush())?;
    }
    loop {
        let mut kind = [0u8; 1];
        match messages.read_exact(&mut kind) {
            Ok(()) => {}
            // The client is gone, in whatever way: so are we.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        match kind[0] {
            b'W' => {
                *turn.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
                turn.1.notify_all();
            }
            b'F' => {
                let (mut id, mut len) = ([0u8; 4], [0u8; 2]);
                messages.read_exact(&mut id)?;
                messages.read_exact(&mut len)?;
                let mut path = vec![0u8; usize::from(u16::from_le_bytes(len))];
                messages.read_exact(&mut path)?;
                // For reading, and nothing else of it is asked. (One that
                // does not open is written down as such: a job for it
                // fails at once, without waiting for it.)
                let file = File::open(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(&path)).ok().map(Arc::new);
                files.0.lock().unwrap_or_else(|e| e.into_inner()).insert(u32::from_le_bytes(id), file);
                files.1.notify_all();
            }
            _ => return Err(std::io::Error::other("a message the helper does not know")),
        }
    }
}

/// The files the client named, by their numbers (none: it did not open),
/// and the word that one more is there.
#[cfg(unix)]
type Files = (Mutex<BTreeMap<u32, Option<Arc<File>>>>, Condvar);

/// One job, by what its slot says: the bytes written, or none (a number
/// beyond what is agreed, a file not named, a read that fails, a bad stream).
#[cfg(unix)]
fn unpack(
    shared: &Shared,
    files: &Files,
    s: &Slot,
    source: &mut Vec<u8>,
    tables: &mut Option<Result<victory_formats::bcpack::Tables, &'static str>>,
) -> Option<usize> {
    use std::os::unix::fs::FileExt;
    use victory_formats::bcpack::{self, Tables};
    use victory_formats::zlib::{self, Inflater, Options};

    use crate::{KIND_BCPACK, KIND_ZLIB};
    let len = usize::try_from(s.source.load(SeqCst)).ok().filter(|&n| n <= SOURCE_MOST)?;
    let room = s.room.load(SeqCst);
    let into = shared.part(s.at.load(SeqCst), room)?;
    let room = usize::try_from(room).ok()?;
    // A file's first job may be here before its name is: the job comes
    // through the shared memory, the name through the connection, which
    // another thread reads. Waited for, not failed (in the game's first
    // run with the helper, 9 reads of 11,138 came back lost this way).
    let file = {
        let number = s.file.load(SeqCst);
        let named = files.0.lock().unwrap_or_else(|e| e.into_inner());
        // (Shorter than the game's side leaves a read with the helper: a
        // name that never comes makes the job lost, not late.)
        let (named, _) = files.1.wait_timeout_while(named, Duration::from_millis(150), |named| !named.contains_key(&number)).unwrap_or_else(|e| e.into_inner());
        named.get(&number).cloned().flatten()?
    };
    source.resize(len, 0);
    file.read_exact_at(source, s.offset.load(SeqCst)).ok()?;
    // SAFETY: the job's own part of the area, as `part` checked; the client reads it only once the slot says done.
    let into = unsafe { std::slice::from_raw_parts_mut(into, room) };
    match s.kind.load(SeqCst) {
        // (For zlib, `bc` 1: the client does not check the stream's Adler-32 either.)
        KIND_ZLIB => zlib::inflate(source, into, Options { inflater: Inflater::Libdeflate, check_adler: s.bc.load(SeqCst) != ZLIB_NO_ADLER }).ok(),
        KIND_BCPACK => {
            let bc = u8::try_from(s.bc.load(SeqCst)).ok()?;
            let tables = tables.get_or_insert_with(|| Tables::builtin().map_err(|e| e.0)).as_ref().ok()?;
            bcpack::decode(bc, source, into, tables).ok().map(|()| room)
        }
        _ => None,
    }
}

#[cfg(test)]
mod clock_tests {
    use super::*;

    /// The helper's clock is 1,000,000 ahead: jobs bound the distance from
    /// both sides, the quickest closest, and a job's parts come out right to
    /// within what is left open.
    #[test]
    fn jobs_tell_how_far_the_clocks_are_apart() {
        let job = |posted: u64, wait: u64, work: u64, seen: u64| {
            let taken = posted + wait + 1_000_000;
            Moments { posted, taken, ended: taken + work, seen: posted + wait + work + seen }
        };
        let mut clocks = Clocks::default();
        assert_eq!(clocks.apart(), None);
        let slow = job(1_000, 400, 5_000, 30_000);
        clocks.add(&slow);
        assert_eq!(clocks.apart(), Some((1_000_000 - 14_800, 15_200)));
        for job in [job(50_000, 20, 900, 9_000), job(70_000, 700, 900, 60), slow] {
            clocks.add(&job);
        }
        let (apart, off) = clocks.apart().unwrap();
        assert_eq!((apart, off), (999_980, 40));
        assert_eq!(slow.parts(apart), [420, 5_000, 29_980]);
        // Never less than nothing, whatever the distance is taken for.
        assert_eq!(slow.parts(apart + 100_000), [0, 5_000, 129_980]);
        assert_eq!(slow.parts(apart - 100_000), [100_420, 5_000, 0]);
        // The clocks went apart (one stood still while the machine slept): from there on anew.
        let later = Moments { posted: 100_000, taken: 5_000_000, ended: 5_000_100, seen: 100_200 };
        clocks.add(&later);
        assert_eq!(clocks.apart(), Some((4_899_950, 50)));
    }
}
