//! mac: DirectStorage streams unpacked by a helper process of the Mac's own
//! architecture. The game's process is x86-64 code that Rosetta translates,
//! our code in it too; a process under Rosetta runs no native code, so the
//! native unpacker is a process of its own, and the bytes go through memory
//! the two share.
//!
//! One helper serves one caller at a time:
//!
//! - The shared memory is a file made by the client, mapped by both and
//!   unlinked once the helper has it: [`SOURCE_MOST`] bytes for a stream,
//!   then [`OUTPUT_MOST`] for what it unpacks to.
//! - A call is a [`Request`] written to the helper's standard input and a
//!   [`Reply`] read from its standard output, both of a fixed size. The
//!   client copies the stream in before the request and the bytes out after
//!   the reply.
//! - The helper ends when its standard input ends: when the client lets go
//!   of it, and when the client's process dies in any way.
//! - Nothing the other side says is trusted: the helper holds every length
//!   of a request to the two areas, the client holds what a reply says was
//!   written to what it asked for, and waits for a reply only so long.
//!
//! On other systems the crate is empty.

#[cfg(any(target_os = "macos", windows))]
pub mod batch;
#[cfg(any(target_os = "macos", windows))]
pub mod keeper;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub mod streams;

#[cfg(target_os = "macos")]
pub use mac::{Error, Helper, serve};

/// The most a stream may be, and the most it may unpack to: the sizes of
/// the two areas of the shared memory. (The console's staging buffer is
/// 32 MiB; a request beyond either stays with the caller's own unpacker.)
pub const SOURCE_MOST: usize = 32 << 20;
pub const OUTPUT_MOST: usize = 64 << 20;

/// What a request asks for.
pub const KIND_NOTHING: u32 = 0;
pub const KIND_ZLIB: u32 = 1;
pub const KIND_BCPACK: u32 = 2;

/// A reply's status.
pub const DONE: u32 = 0;
pub const REFUSED: u32 = 1;
pub const FAILED: u32 = 2;

/// A call: `kind` ([`KIND_ZLIB`], [`KIND_BCPACK`] with its block format in
/// `bc`, or [`KIND_NOTHING`]: the way there and back alone), the stream's
/// length in the source area and the room in the output area.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request {
    pub kind: u32,
    pub bc: u32,
    pub source: u64,
    pub output: u64,
}

impl Request {
    pub const SIZE: usize = 24;

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[0..4].copy_from_slice(&self.kind.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.bc.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.source.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.output.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: [u8; Self::SIZE]) -> Request {
        let word = |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let long = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
        Request { kind: word(0), bc: word(4), source: long(8), output: long(16) }
    }

    /// The lengths as the two areas allow them, else none: what the helper
    /// asks before it touches the memory.
    pub fn bounded(self) -> Option<(usize, usize)> {
        let source = usize::try_from(self.source).ok().filter(|&n| n <= SOURCE_MOST)?;
        let output = usize::try_from(self.output).ok().filter(|&n| n <= OUTPUT_MOST)?;
        Some((source, output))
    }
}

/// The answer: [`DONE`] with the bytes written, [`REFUSED`] (a request the
/// helper does not take: a length beyond an area, a kind it does not know)
/// or [`FAILED`] (the stream is bad).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    pub status: u32,
    pub written: u64,
}

impl Reply {
    pub const SIZE: usize = 16;

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[0..4].copy_from_slice(&self.status.to_le_bytes());
        bytes[8..16].copy_from_slice(&self.written.to_le_bytes());
        bytes
    }

    pub fn from_bytes(bytes: [u8; Self::SIZE]) -> Reply {
        let mut written = [0; 8];
        written.copy_from_slice(&bytes[8..16]);
        Reply { status: u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]), written: u64::from_le_bytes(written) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_and_a_reply_are_read_as_written() {
        let request = Request { kind: KIND_BCPACK, bc: 7, source: 0x1_0000_0003, output: 65536 };
        assert_eq!(Request::from_bytes(request.to_bytes()), request);
        let reply = Reply { status: FAILED, written: 0xffff_ffff_0000 };
        assert_eq!(Reply::from_bytes(reply.to_bytes()), reply);
    }

    /// A length beyond its area is no request the helper takes.
    #[test]
    fn lengths_are_held_to_the_areas() {
        let ok = Request { kind: KIND_ZLIB, bc: 0, source: SOURCE_MOST as u64, output: OUTPUT_MOST as u64 };
        assert_eq!(ok.bounded(), Some((SOURCE_MOST, OUTPUT_MOST)));
        assert_eq!(Request { source: SOURCE_MOST as u64 + 1, ..ok }.bounded(), None);
        assert_eq!(Request { output: OUTPUT_MOST as u64 + 1, ..ok }.bounded(), None);
        assert_eq!(Request { source: u64::MAX, ..ok }.bounded(), None);
    }
}
