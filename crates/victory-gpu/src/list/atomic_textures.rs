//! mac: `VICTORY_ATOMIC_TEXTURES=1` (log only, off by default): into which
//! textures the title's programs do 32-bit atomic operations. Metal has them
//! on textures of 32 bits a texel only: measured on an M1 Max, one on an
//! R8Uint or R16Uint texture loses most of its bits and writes past the
//! texture's end (D3D12.X allows it, and the title clears such textures each
//! frame).
//!
//! The programs are a list ([`uses_of`]): the 67 with a 32-bit atomic on a
//! texture among 1627 pixel and 2669 compute programs translated outside the
//! game; of one of them also a texture it is thought to read the others' bits
//! from. The title has more pixel programs: of the 2033 a run of 24 December
//! loaded, 683 are not among those, and by the shader cache some of them have
//! such atomics too (its compute programs are all there). A program that is
//! not in the list is not seen, and the line does not say so: its programs,
//! uses and narrow textures are the least there are, and "no other narrow
//! texture" does not follow from it.
//!
//! Each takes its texture from the resource heap at
//! `(user data word + offset) / 32`; the list holds the word and the offset,
//! read off the translations, so nothing is translated for the counter (the
//! shader cache is the run's own, `VICTORY_ARGS_PLAN` stays as it is).
//!
//! In every 16th frame each argument set made for such a program has its
//! slots read by the title's descriptor records; nothing is made for it, and
//! no command changes. Every 5 s one line:
//!
//! ```text
//! atomic textures: s=<s> frames=<n> sets=<n> programs=<n>/67 narrow=<n> textures=<texture>;...|- more=<n> unknown=<hash>:<op>:<why>:<n>;...|-
//! ```
//!
//! `frames`: the sampled frames any of them were seen in; `programs`: how
//! many of the list; `narrow`: the textures below of less than 32 bits a
//! texel with an atomic. A texture (the narrow ones first):
//!
//! ```text
//! <bits>bit:t<title's DXGI format>/v<view's>/m<Metal's>:<w>x<h>x<depth or layers>:l<levels>:<pool|own>:<resource>:<uses>/<frames>:by=<hash>.<op>*<n>,...[,+<n>]:behind=<neighbours>
//! ```
//!
//! `bits`: of the view's format (the resource's where the view names none);
//! `uses` are argument sets, not draws: draws that keep theirs are one;
//! `op=read` is the reader. `behind`, of a narrow texture in the render
//! targets' pool: the members laid out in the three times its size after its
//! end, `m<format>:<w>x<h>@<bytes from the end>`, up to four, `none`, or
//! `?` (no layout names it); `-`: not in the pool (its heap's other textures
//! are Metal's to place) or not narrow. `unknown`: a slot that was not worked
//! out, by why.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Frames between two that are read.
const EVERY: u64 = 16;
/// Programs in the list.
const PROGRAMS: usize = TRANSPARENT.len() + OTHERS.len();
/// Textures kept in a window, and those a line says.
const KEPT: usize = 256;
const SAID: usize = 24;
/// Programs said of a narrow texture, and of another.
const BY: [usize; 2] = [48, 4];

/// One texture of a program: the user data word that holds the base of its
/// slot, the byte offset from it, and the operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Use {
    pub(super) word: u32,
    pub(super) offset: u32,
    pub(super) op: &'static str,
}

const fn at(word: u32, offset: u32, op: &'static str) -> Use {
    Use { word, offset, op }
}

/// The depth pass of transparent things: the nearest depth at half size, and
/// a mask at a quarter.
const TRANSPARENT: [&str; 40] = [
    "12c6a9cfcdd2825e", "2117f1b15024dd73", "25d65ddc95925f2b", "3d0ee4f3aa00758c", "3d46fd20777ab845",
    "3e394e2c24cabfb5", "3f1c61d954b46f31", "4144eaa5e864f64c", "5436c45060d74ebe", "5745ea12effca47f",
    "5894845099be8892", "629743ca412296d4", "663d1c4f50206212", "75c0dbd88cca7374", "783771bb40fcc6c9",
    "787b693fae9d6481", "7e34468f0fdf57bf", "82b7719a9232280b", "85ed05c1914e0874", "8ba01719b71d1d35",
    "913512a61052ce7e", "91a3cf8c2cec7347", "9616b2b43090f859", "97175c2c1a214a2f", "9a326171ff144fc9",
    "9f0912ef5d6e1ecd", "a702fe08c42e8aaf", "aad44729dfb5ab59", "b514f9ff216c9974", "b6e7a1d41b618738",
    "bc532d6ab7945f77", "c2c7dc37d15fdcad", "c69cc7e93b396173", "c834a7d1cb9b4984", "ca34c264c930ef2f",
    "d16aa6328e7f5025", "db719792f915ee0b", "e3594def92bc4514", "e40174e01d7d84bf", "f6836fb360c58f80",
];
const TRANSPARENT_USES: &[Use] = &[at(8, 7904, "umin"), at(8, 7712, "or")];

/// The other pixel programs, then the compute programs.
const OTHERS: [(&str, &[Use]); 27] = [
    ("15c34c906ac8b908", &[at(9, 416, "add"), at(9, 448, "umin"), at(9, 384, "umax")]),
    ("1b21e65fa2d87625", &[at(8, 7744, "or")]),
    ("a8eb1a0cbb89ea6c", &[at(8, 7744, "or")]),
    ("4273011b11446435", &[at(9, 32, "or")]),
    ("c3f65a5eb6b8cbb3", &[at(9, 96, "or"), at(9, 128, "or"), at(9, 64, "or")]),
    ("ea8689d4263d085e", &[at(9, 192, "add")]),
    ("7933d968ca095766", &[at(9, 224, "add")]),
    ("f54215a13ceea892", &[at(9, 96, "add")]),
    ("5ad3a82b1c3cc63a", &[at(9, 256, "umax")]),
    ("7336d395d1a55aa6", &[at(4, 0, "add")]),
    ("0e366d15868e17bd", &[at(5, 288, "or"), at(5, 256, "or")]),
    ("5d113aa6830760b6", &[at(5, 96, "or")]),
    ("6298cb5bfeb38e94", &[at(5, 192, "or")]),
    ("2f03a2df10503cef", &[at(5, 192, "or")]),
    ("d98ec8f21a943f44", &[at(4, 192, "umax")]),
    ("ee153b918d4ef2c9", &[at(4, 192, "umax")]),
    ("1129812278f68d5f", &[at(4, 32, "umin")]),
    ("a3d1a26ad0c8c2cd", &[at(5, 192, "umin"), at(5, 96, "umin"), at(5, 160, "umin"), at(5, 64, "umin")]),
    ("433cc979eb566e2f", &[at(5, 64, "cmp")]),
    ("76c35de1c2444e67", &[at(5, 96, "add")]),
    ("2d6bfdace895de59", &[at(4, 128, "umax")]),
    ("11bbed94ee7a3243", &[at(5, 64, "umax")]),
    // (Thought to read the mask of the transparent things too, by four texels at once.)
    ("a14c1da4be7b9837", &[at(5, 416, "or"), at(5, 384, "or"), at(4, 3744, READ)]),
    ("2cc4c197ee29e291", &[at(5, 416, "or"), at(5, 384, "or")]),
    ("5e7cd6d3557a6c35", &[at(5, 416, "or"), at(5, 384, "or")]),
    ("1aa247ed3653b616", &[at(5, 160, "or")]),
    ("ac11be2c8599804e", &[at(5, 160, "or")]),
];

/// The operation of a texture that is only read.
pub(super) const READ: &str = "read";

/// Whether the switch is on.
fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_ATOMIC_TEXTURES").is_ok_and(|v| v.trim() == "1");
        if on {
            tracing::info!("VICTORY_ATOMIC_TEXTURES: the textures the title's programs do atomic operations in, read in every {EVERY}th frame (the \"atomic textures\" line every 5 s)");
        }
        on
    })
}

/// Whether what is recorded now is read (one load without the switch).
pub(super) fn sampled() -> bool {
    on() && crate::frame::current().is_multiple_of(EVERY)
}

/// The textures of program `hash` that are looked at, with its hash as the
/// list has it.
pub(super) fn uses_of(hash: &str) -> Option<(&'static str, &'static [Use])> {
    static BY_HASH: OnceLock<HashMap<&'static str, &'static [Use]>> = OnceLock::new();
    BY_HASH
        .get_or_init(|| TRANSPARENT.iter().map(|&h| (h, TRANSPARENT_USES)).chain(OTHERS).collect())
        .get_key_value(hash)
        .map(|(&h, &uses)| (h, uses))
}

/// A texture as a program's slot names it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Texture {
    /// Bits a texel of the view (0: a format not known).
    pub(crate) bits: u64,
    /// DXGI: the title's resource and view (0: the resource's); Metal's (0: it has no Metal texture yet).
    pub(crate) title: u32,
    pub(crate) view: u32,
    pub(crate) metal: u64,
    /// Width, height, depth or layers.
    pub(crate) size: [u64; 3],
    pub(crate) levels: u32,
    /// Placed in the render targets' pool.
    pub(crate) pool: bool,
    pub(crate) resource: u64,
}

impl Texture {
    fn narrow(&self) -> bool {
        (1..32).contains(&self.bits)
    }
}

#[derive(Default)]
struct Seen {
    uses: u64,
    frames: u64,
    last: Option<u64>,
    by: BTreeMap<(&'static str, &'static str), u64>,
    behind: Option<String>,
}

#[derive(Default)]
struct Window {
    sets: u64,
    frames: u64,
    last: Option<u64>,
    programs: std::collections::BTreeSet<&'static str>,
    textures: HashMap<Texture, Seen>,
    /// Uses of textures past [`KEPT`].
    left_out: u64,
    unknown: BTreeMap<(&'static str, &'static str, &'static str), u64>,
}

impl Window {
    fn add(&mut self, frame: u64, hash: &'static str, found: Vec<(&'static str, Result<Texture, &'static str>)>, behind: impl Fn(&Texture) -> String) {
        self.sets += 1;
        // (Several threads record: a frame's sets come one after the other but for a few at its edges.)
        if self.last != Some(frame) {
            (self.last, self.frames) = (Some(frame), self.frames + 1);
        }
        self.programs.insert(hash);
        for (op, texture) in found {
            let texture = match texture {
                Ok(texture) => texture,
                Err(why) => {
                    *self.unknown.entry((hash, op, why)).or_default() += 1;
                    continue;
                }
            };
            if self.textures.len() >= KEPT && !self.textures.contains_key(&texture) {
                self.left_out += 1;
                continue;
            }
            let wants_behind = texture.narrow() && texture.pool && op != READ;
            let said = if wants_behind && self.textures.get(&texture).is_none_or(|s| s.behind.is_none()) { Some(behind(&texture)) } else { None };
            let seen = self.textures.entry(texture).or_default();
            seen.uses += 1;
            if seen.last != Some(frame) {
                (seen.last, seen.frames) = (Some(frame), seen.frames + 1);
            }
            *seen.by.entry((hash, op)).or_default() += 1;
            if said.is_some() {
                seen.behind = said;
            }
        }
    }

    fn line(&self, seconds: f64) -> String {
        let atomic = |s: &Seen| s.by.keys().any(|(_, op)| *op != READ);
        let mut textures: Vec<_> = self.textures.iter().collect();
        // The narrow ones first, an atomic's before one only read, then by use.
        textures.sort_by(|(a, s), (b, t)| (!a.narrow(), !atomic(s), t.uses, *a).cmp(&(!b.narrow(), !atomic(t), s.uses, *b)));
        let narrow = textures.iter().filter(|(t, s)| t.narrow() && atomic(s)).count();
        let said: Vec<String> = textures
            .iter()
            .take(SAID)
            .map(|(t, s)| {
                let most = BY[usize::from(!t.narrow())];
                let mut by: Vec<String> = s.by.iter().take(most).map(|((hash, op), n)| format!("{hash}.{op}*{n}")).collect();
                if s.by.len() > most {
                    by.push(format!("+{}", s.by.len() - most));
                }
                format!(
                    "{}bit:t{}/v{}/m{}:{}x{}x{}:l{}:{}:{:#x}:{}/{}:by={}:behind={}",
                    t.bits,
                    t.title,
                    t.view,
                    t.metal,
                    t.size[0],
                    t.size[1],
                    t.size[2],
                    t.levels,
                    if t.pool { "pool" } else { "own" },
                    t.resource,
                    s.uses,
                    s.frames,
                    by.join(","),
                    s.behind.as_deref().unwrap_or("-"),
                )
            })
            .collect();
        let unknown: Vec<String> = self.unknown.iter().map(|((hash, op, why), n)| format!("{hash}:{op}:{why}:{n}")).collect();
        let or_none = |v: Vec<String>| if v.is_empty() { "-".to_owned() } else { v.join(";") };
        format!(
            "atomic textures: s={seconds:.1} frames={} sets={} programs={}/{PROGRAMS} narrow={narrow} textures={} more={} unknown={}",
            self.frames,
            self.sets,
            self.programs.len(),
            or_none(said),
            textures.len().saturating_sub(SAID) as u64 + self.left_out,
            or_none(unknown),
        )
    }
}

/// What lies after the pooled texture of title memory `memory`, by the pool's layout.
fn behind(memory: usize) -> String {
    match crate::metal::poolheap::behind(memory) {
        None => "?".to_owned(),
        Some(after) if after.is_empty() => "none".to_owned(),
        Some(after) => after.iter().take(4).map(|(from, format, w, h)| format!("m{format}:{w}x{h}@{from}")).collect::<Vec<_>>().join(","),
    }
}

/// An argument set made for program `hash`: what each of its slots names
/// (with the title memory the texture lies at), or why that is not known.
pub(super) fn seen(hash: &'static str, found: Vec<(&'static str, Result<(Texture, usize), &'static str>)>) {
    static WINDOW: Mutex<Option<(Instant, Window)>> = Mutex::new(None);
    let memory: HashMap<Texture, usize> = found.iter().filter_map(|(_, t)| t.as_ref().ok().cloned()).collect();
    let found = found.into_iter().map(|(op, t)| (op, t.map(|(t, _)| t))).collect();
    let mut w = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    let (at, window) = w.get_or_insert_with(|| (Instant::now(), Window::default()));
    window.add(crate::frame::current(), hash, found, |t| behind(memory.get(t).copied().unwrap_or(0)));
    let elapsed = at.elapsed();
    if elapsed < Duration::from_secs(5) {
        return;
    }
    let done = std::mem::take(window);
    *at = Instant::now();
    drop(w);
    tracing::info!("{}", done.line(elapsed.as_secs_f64()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texture(bits: u64, size: [u64; 3], pool: bool) -> Texture {
        Texture { bits, title: 62, view: 0, metal: 13, size, levels: 1, pool, resource: 0x1000 + size[0] }
    }

    #[test]
    fn the_list_holds_each_program_once() {
        let mut all: Vec<&str> = TRANSPARENT.iter().copied().chain(OTHERS.iter().map(|o| o.0)).collect();
        assert_eq!(all.len(), PROGRAMS);
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), PROGRAMS);
        assert!(all.iter().all(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit())));
        assert_eq!(uses_of("12c6a9cfcdd2825e").unwrap().1, TRANSPARENT_USES);
        assert_eq!(uses_of("0000000000000000"), None);
    }

    #[test]
    fn the_line_says_the_narrow_textures_first_and_what_was_not_found() {
        let mut w = Window::default();
        let (mask, depth) = (texture(8, [320, 180, 1], false), texture(32, [640, 360, 1], true));
        let pooled = texture(16, [64, 64, 1], true);
        for frame in [16, 16, 32] {
            w.add(frame, "12c6a9cfcdd2825e", vec![("umin", Ok(depth.clone())), ("or", Ok(mask.clone()))], |_| unreachable!());
        }
        w.add(32, "a14c1da4be7b9837", vec![("or", Err("an empty slot")), (READ, Ok(mask))], |_| unreachable!());
        w.add(32, "4273011b11446435", vec![("or", Ok(pooled))], |t| format!("m10:{}x1@0", t.size[0]));
        assert_eq!(
            w.line(5.04),
            "atomic textures: s=5.0 frames=2 sets=5 programs=3/67 narrow=2 \
             textures=8bit:t62/v0/m13:320x180x1:l1:own:0x1140:4/2:by=12c6a9cfcdd2825e.or*3,a14c1da4be7b9837.read*1:behind=-;\
             16bit:t62/v0/m13:64x64x1:l1:pool:0x1040:1/1:by=4273011b11446435.or*1:behind=m10:64x1@0;\
             32bit:t62/v0/m13:640x360x1:l1:pool:0x1280:3/2:by=12c6a9cfcdd2825e.umin*3:behind=- \
             more=0 unknown=a14c1da4be7b9837:or:an empty slot:1"
        );
        assert_eq!(Window::default().line(5.0), "atomic textures: s=5.0 frames=0 sets=0 programs=0/67 narrow=0 textures=- more=0 unknown=-");
    }
}
