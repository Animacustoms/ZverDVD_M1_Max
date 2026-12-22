//! The helper's side and its client (macOS).

use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use victory_formats::bcpack::{self, Tables};
use victory_formats::zlib::{self, Inflater, Options};

use crate::{DONE, FAILED, KIND_BCPACK, KIND_NOTHING, KIND_ZLIB, OUTPUT_MOST, REFUSED, Reply, Request, SOURCE_MOST};

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, offset: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
    fn poll(fds: *mut PollFd, count: u32, timeout_ms: i32) -> i32;
}

#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

const PROT_READ_WRITE: i32 = 1 | 2;
const MAP_SHARED: i32 = 1;
const POLLIN: i16 = 1;

/// The shared memory: the source area, then the output area.
struct Shared {
    at: *mut u8,
}

// SAFETY: the mapping is this value's alone on its side, and a call's two
// sides touch it one after the other (the request and the reply order them).
unsafe impl Send for Shared {}

impl Shared {
    const SIZE: usize = SOURCE_MOST + OUTPUT_MOST;

    fn map(file: &File) -> std::io::Result<Shared> {
        // SAFETY: a new shared mapping of a file of ours, of the size it was given.
        let at = unsafe { mmap(std::ptr::null_mut(), Self::SIZE, PROT_READ_WRITE, MAP_SHARED, file.as_raw_fd(), 0) };
        if at as isize == -1 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Shared { at: at.cast() })
    }

    /// The two areas. The other process may write them at any time: they
    /// are bytes, and nothing is read from them but bytes.
    fn areas(&mut self) -> (&mut [u8], &mut [u8]) {
        // SAFETY: the mapping is `SIZE` bytes, and the two slices do not overlap.
        unsafe { (std::slice::from_raw_parts_mut(self.at, SOURCE_MOST), std::slice::from_raw_parts_mut(self.at.add(SOURCE_MOST), OUTPUT_MOST)) }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `map`.
        unsafe { munmap(self.at.cast(), Self::SIZE) };
    }
}

/// Why a call gave no bytes: the caller then unpacks by itself.
#[derive(Debug)]
pub enum Error {
    /// The stream or what it unpacks to is more than an area holds.
    TooLarge,
    /// The helper said the stream is bad, or would not take the request.
    Refused(u32),
    /// The helper did not answer in time, or is gone: it is let go, and no
    /// further call reaches it.
    Gone(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::TooLarge => f.write_str("the request is more than the shared memory holds"),
            Error::Refused(status) => write!(f, "the helper answered {status}"),
            Error::Gone(why) => write!(f, "the helper is gone: {why}"),
        }
    }
}

/// The client's end of one helper.
pub struct Helper {
    child: Child,
    to: ChildStdin,
    from: ChildStdout,
    shared: Shared,
    gone: bool,
}

impl Helper {
    /// Starts `program` (the helper's binary) and waits for it to map the
    /// shared memory, `wait` at most.
    pub fn start(program: &Path, wait: Duration) -> Result<Helper, Error> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let gone = |what: &str, e: std::io::Error| Error::Gone(format!("{what}: {e}"));
        let name = format!("victory-unpack-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        let path: PathBuf = std::env::temp_dir().join(name);
        let file = File::options().read(true).write(true).create_new(true).open(&path).map_err(|e| gone("the shared file", e))?;
        // (Whatever happens next, the file's name goes: the mappings keep its memory.)
        let made = file.set_len(Shared::SIZE as u64).and_then(|()| Shared::map(&file)).and_then(|shared| {
            let child = Command::new(program).arg(&path).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn()?;
            Ok((shared, child))
        });
        let (shared, mut child) = match made {
            Ok(made) => made,
            Err(e) => {
                let _ = std::fs::remove_file(&path);
                return Err(gone("starting the helper", e));
            }
        };
        let (to, from) = (child.stdin.take().expect("piped"), child.stdout.take().expect("piped"));
        let mut helper = Helper { child, to, from, shared, gone: false };
        // Its first reply says the memory is mapped.
        let ready = helper.reply(wait);
        let _ = std::fs::remove_file(&path);
        match ready {
            Ok(Reply { status: DONE, .. }) => Ok(helper),
            Ok(reply) => {
                helper.let_go();
                Err(Error::Refused(reply.status))
            }
            Err(e) => Err(e),
        }
    }

    /// Waits `wait` at most for a reply; a helper that gives none is let go.
    fn reply(&mut self, wait: Duration) -> Result<Reply, Error> {
        let until = Instant::now() + wait;
        let mut bytes = [0u8; Reply::SIZE];
        let mut have = 0;
        while have < bytes.len() {
            let left = until.saturating_duration_since(Instant::now());
            let mut fd = PollFd { fd: self.from.as_raw_fd(), events: POLLIN, revents: 0 };
            // SAFETY: one descriptor of ours, for the time left.
            let ready = unsafe { poll(&mut fd, 1, left.as_millis().min(i32::MAX as u128) as i32) };
            if ready == 0 {
                self.let_go();
                return Err(Error::Gone("no reply in time".into()));
            }
            match if ready < 0 { Err(std::io::Error::last_os_error()) } else { self.from.read(&mut bytes[have..]) } {
                Ok(0) => {
                    self.let_go();
                    return Err(Error::Gone("its output ended".into()));
                }
                Ok(n) => have += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.let_go();
                    return Err(Error::Gone(format!("reading its reply: {e}")));
                }
            }
        }
        Ok(Reply::from_bytes(bytes))
    }

    fn let_go(&mut self) {
        if !std::mem::replace(&mut self.gone, true) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// Unpacks `source` into `out` with the helper: the bytes written.
    /// `kind` and `bc` as a [`Request`] has them.
    pub fn unpack(&mut self, kind: u32, bc: u32, source: &[u8], out: &mut [u8], wait: Duration) -> Result<usize, Error> {
        if self.gone {
            return Err(Error::Gone("let go before".into()));
        }
        if source.len() > SOURCE_MOST || out.len() > OUTPUT_MOST {
            return Err(Error::TooLarge);
        }
        self.shared.areas().0[..source.len()].copy_from_slice(source);
        let request = Request { kind, bc, source: source.len() as u64, output: out.len() as u64 };
        if let Err(e) = self.to.write_all(&request.to_bytes()).and_then(|()| self.to.flush()) {
            self.let_go();
            return Err(Error::Gone(format!("writing the request: {e}")));
        }
        let reply = self.reply(wait)?;
        if reply.status != DONE {
            return Err(Error::Refused(reply.status));
        }
        // What it says it wrote is held to what was asked for.
        let Some(written) = usize::try_from(reply.written).ok().filter(|&n| n <= out.len()) else {
            self.let_go();
            return Err(Error::Gone(format!("a reply of {} bytes for {} asked", reply.written, out.len())));
        };
        out[..written].copy_from_slice(&self.shared.areas().1[..written]);
        Ok(written)
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.let_go();
    }
}

/// The helper's whole run: maps the shared file `path`, says so, and
/// answers requests from `requests` on `replies` until `requests` ends.
pub fn serve(path: &Path, mut requests: impl Read, mut replies: impl Write) -> std::io::Result<()> {
    let file = File::options().read(true).write(true).open(path)?;
    if file.metadata()?.len() != Shared::SIZE as u64 {
        return Err(std::io::Error::other("the shared file is not of the size agreed"));
    }
    let mut shared = Shared::map(&file)?;
    drop(file);
    let mut tables: Option<Result<Tables, &'static str>> = None;
    let mut say = |reply: Reply| replies.write_all(&reply.to_bytes()).and_then(|()| replies.flush());
    say(Reply { status: DONE, written: 0 })?;
    loop {
        let mut bytes = [0u8; Request::SIZE];
        match requests.read_exact(&mut bytes) {
            Ok(()) => {}
            // The client is gone, in whatever way: so are we.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let request = Request::from_bytes(bytes);
        let Some((source, output)) = request.bounded() else {
            say(Reply { status: REFUSED, written: 0 })?;
            continue;
        };
        let (from, into) = shared.areas();
        let (from, into) = (&from[..source], &mut into[..output]);
        let done = match request.kind {
            KIND_NOTHING => Ok(0),
            KIND_ZLIB => zlib::inflate(from, into, Options { inflater: Inflater::Libdeflate, check_adler: true }).map_err(|_| FAILED),
            KIND_BCPACK => match u8::try_from(request.bc) {
                Ok(bc) => match tables.get_or_insert_with(|| Tables::builtin().map_err(|e| e.0)) {
                    Ok(tables) => bcpack::decode(bc, from, into, tables).map(|()| output).map_err(|_| FAILED),
                    Err(_) => Err(REFUSED),
                },
                Err(_) => Err(REFUSED),
            },
            _ => Err(REFUSED),
        };
        say(match done {
            Ok(written) => Reply { status: DONE, written: written as u64 },
            Err(status) => Reply { status, written: 0 },
        })?;
    }
}
