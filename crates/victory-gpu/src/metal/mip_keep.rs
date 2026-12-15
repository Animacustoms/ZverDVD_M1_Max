//! mac: which textures `VICTORY_METAL_TEX_MIP_DROP` leaves whole for the
//! screen, the copies into a level it left out, and a census of what it
//! cuts (log only).
//!
//! A cut texture's finest level is the title's level `n`. The world mostly
//! samples coarser levels, but loading-screen art and the UI are drawn 1:1
//! and sample level 0: with `n = 2` they come out at a quarter of their
//! resolution a side. Textures with 4 levels or fewer are not cut at all
//! (`mip_drop` keeps 4), so the blurred art is art with a whole mip chain.
//!
//! - `VICTORY_METAL_TEX_MIP_KEEP_SCREEN=1` (off by default): a texture whose
//!   sides are not both powers of two (1920x1080, 1280x720), or whose format
//!   is not block-compressed (RGBA8, sRGB or not), keeps every level. The
//!   world's large textures are BC and powers of two. Decided when the
//!   texture is made, from its description: nothing made is rebound. (Making
//!   a texture whole later, at its first draw into a screen-sized pass, would
//!   need its descriptor slots rewritten to the new texture, and the promote
//!   path that does that copies between textures of one shape, which a cut
//!   and a whole texture are not; and the CPU sees only the first slot of a
//!   table a draw reads.)
//! - `VICTORY_METAL_TEX_MIP_COPY_REMADE=1` (off by default): a GPU copy that
//!   names a level a texture left out goes to (or from) the texture made
//!   again with every level, instead of being dropped.
//! - The census, with `VICTORY_METAL_TEX_MIP_CENSUS=1` or either switch above
//!   (and `MIP_DROP` set): an info line at most every 5 s with the textures
//!   cut and kept whole, by reason and by phase, and one line for each new
//!   shape (size, format, levels, reason, phase). The phase is the frame's:
//!   `loading` until the first frame of the world (a frame of
//!   [`WORLD_DRAWS`] draws or more: the loading screen draws 4-16 a frame,
//!   the world 1,800, run z_t1_M2 15.12), `world` after it, `light` for a
//!   later frame of fewer draws (a menu, the map, a loading screen again).
//!   One run through the loading screen says what the art is, and whether
//!   the rule above or one by phase would keep it.
//!
//! Plain std; the census takes one lock per texture of 1024 texels or more.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

/// Draws in a frame from which it is the world's, not a loading screen's.
pub(crate) const WORLD_DRAWS: u64 = 200;

fn env_on(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| v == "1")
}

/// `VICTORY_METAL_TEX_MIP_KEEP_SCREEN=1`.
pub(crate) fn keep_screen() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    #[cfg(test)]
    if let Some(on) = TEST_KEEP.with(|c| c.get()) {
        return on;
    }
    *ON.get_or_init(|| env_on("VICTORY_METAL_TEX_MIP_KEEP_SCREEN"))
}

/// `VICTORY_METAL_TEX_MIP_COPY_REMADE=1`.
pub(crate) fn copy_remade() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("VICTORY_METAL_TEX_MIP_COPY_REMADE"))
}

/// Whether the census is kept.
pub(crate) fn census() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| env_on("VICTORY_METAL_TEX_MIP_CENSUS") || env_on("VICTORY_METAL_TEX_MIP_KEEP_SCREEN") || copy_remade())
}

#[cfg(test)]
thread_local! {
    pub(crate) static TEST_KEEP: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Why a texture `MIP_DROP` would cut keeps every level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Keep {
    /// A side not a power of two.
    NotPow2,
    /// A format that is not block-compressed.
    Uncompressed,
}

impl Keep {
    fn name(self) -> &'static str {
        match self {
            Keep::NotPow2 => "not_pow2",
            Keep::Uncompressed => "uncompressed",
        }
    }
}

/// The screen rule: why a texture of `width` x `height` in Metal format
/// `compressed` (block-compressed or not) is kept whole, none if it is cut.
pub(crate) fn screen_rule(width: u64, height: u32, compressed: bool) -> Option<Keep> {
    if !width.is_power_of_two() || !height.is_power_of_two() {
        Some(Keep::NotPow2)
    } else if !compressed {
        Some(Keep::Uncompressed)
    } else {
        None
    }
}

/// The frame's phase (see the module's notes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    Loading,
    World,
    Light,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Phase::Loading => "loading",
            Phase::World => "world",
            Phase::Light => "light",
        }
    }
}

/// The phase from the draws counted so far, looked at when a texture is
/// made: the draws a frame since the last look.
#[derive(Default)]
pub(crate) struct PhaseTrack {
    frame: u64,
    draws: u64,
    world: bool,
    now: Option<Phase>,
}

impl PhaseTrack {
    /// The phase at frame `frame`, `draws` draws recorded so far in all.
    pub(crate) fn at(&mut self, frame: u64, draws: u64) -> Phase {
        if frame > self.frame {
            let per = draws.saturating_sub(self.draws) / (frame - self.frame);
            let heavy = per >= WORLD_DRAWS;
            self.world |= heavy;
            self.now = Some(match (self.world, heavy) {
                (false, _) => Phase::Loading,
                (true, true) => Phase::World,
                (true, false) => Phase::Light,
            });
            self.frame = frame;
            self.draws = draws;
        }
        self.now.unwrap_or(Phase::Loading)
    }
}

#[cfg(windows)]
fn draws_so_far() -> u64 {
    crate::list::title_draws()
}
#[cfg(not(windows))]
fn draws_so_far() -> u64 {
    0
}

/// What became of a texture `MIP_DROP` would cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Fate {
    Cut,
    Kept(Keep),
    /// Kept for a copy that named a left-out level (`KEEP_MIPS`).
    Copied,
}

impl Fate {
    fn name(self) -> &'static str {
        match self {
            Fate::Cut => "cut",
            Fate::Kept(k) => k.name(),
            Fate::Copied => "copied",
        }
    }
    fn index(self) -> usize {
        match self {
            Fate::Cut => 0,
            Fate::Kept(Keep::NotPow2) => 1,
            Fate::Kept(Keep::Uncompressed) => 2,
            Fate::Copied => 3,
        }
    }
}

/// One texture for the census.
pub(crate) struct Made {
    pub(crate) memory: usize,
    pub(crate) width: u64,
    pub(crate) height: u32,
    /// The host (DXGI) format.
    pub(crate) format: u32,
    pub(crate) mips: u32,
    /// The levels it leaves out (0 for one kept whole).
    pub(crate) drop: u32,
    /// The levels it would leave out, kept or not.
    pub(crate) would: u32,
    /// Its bytes with every level.
    pub(crate) bytes: u64,
    pub(crate) fate: Fate,
}

#[derive(Default)]
struct Census {
    phase: PhaseTrack,
    /// Per fate and phase: textures and bytes (with every level) since the last line.
    n: [[u64; 3]; 4],
    bytes: [[u64; 3]; 4],
    /// The same since the start.
    total_n: [[u64; 3]; 4],
    total_bytes: [[u64; 3]; 4],
    shapes: BTreeSet<(u64, u32, u32, u32, Fate, Phase)>,
    last: Option<Instant>,
}

static CENSUS: Mutex<Option<Census>> = Mutex::new(None);
/// Copies sent to a texture made again with every level, so far
/// (`VICTORY_METAL_TEX_MIP_COPY_REMADE=1`).
static COPIES_REMADE: AtomicU64 = AtomicU64::new(0);
/// Copies dropped for a left-out level, so far.
static COPIES_DROPPED: AtomicU64 = AtomicU64::new(0);

/// Shapes listed one per line, at most.
const SHAPES: usize = 256;

/// A copy that named a left-out level went to the texture made again (or was dropped).
pub(crate) fn note_copy(remade: bool) {
    let counter = if remade { &COPIES_REMADE } else { &COPIES_DROPPED };
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Counts a texture `MIP_DROP` would cut (with the census on).
pub(crate) fn note(made: Made) {
    let frame = crate::frame::current();
    let draws = draws_so_far();
    let mut guard = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
    let c = guard.get_or_insert_with(Census::default);
    let phase = c.phase.at(frame, draws);
    let (f, p) = (made.fate.index(), phase as usize);
    c.n[f][p] += 1;
    c.bytes[f][p] += made.bytes;
    c.total_n[f][p] += 1;
    c.total_bytes[f][p] += made.bytes;
    if c.shapes.len() < SHAPES && c.shapes.insert((made.width, made.height, made.format, made.mips, made.fate, phase)) {
        tracing::info!(
            memory = format_args!("{:#x}", made.memory),
            width = made.width,
            height = made.height,
            format = made.format,
            mips = made.mips,
            drop = made.drop,
            would = made.would,
            mib = made.bytes as f64 / 1048576.0,
            fate = made.fate.name(),
            phase = phase.name(),
            frame,
            "metal: mip census: a new shape"
        );
    }
    let now = Instant::now();
    let due = c.last.is_none_or(|l| now.duration_since(l).as_secs() >= 5);
    if due {
        c.last = Some(now);
        let line = |n: &[[u64; 3]; 4], b: &[[u64; 3]; 4]| {
            let mut s = String::new();
            for (i, fate) in ["cut", "not_pow2", "uncompressed", "copied"].iter().enumerate() {
                use std::fmt::Write;
                let mib = |p: usize| b[i][p] as f64 / 1048576.0;
                let _ = write!(s, "{fate} {}/{}/{} ({:.0}/{:.0}/{:.0} MiB) ", n[i][0], n[i][1], n[i][2], mib(0), mib(1), mib(2));
            }
            s
        };
        let window = line(&c.n, &c.bytes);
        let total = line(&c.total_n, &c.total_bytes);
        c.n = Default::default();
        c.bytes = Default::default();
        tracing::info!(
            phase = phase.name(),
            frame,
            copies_remade = COPIES_REMADE.load(Ordering::Relaxed),
            copies_dropped = COPIES_DROPPED.load(Ordering::Relaxed),
            "metal: mip census (since the last line; textures loading/world/light, bytes with every level): {window}| since the start: {total}"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_screen_rule_keeps_art_sizes_and_plain_formats_and_cuts_the_world() {
        // The world: BC, powers of two, square or not.
        assert_eq!(screen_rule(1024, 1024, true), None);
        assert_eq!(screen_rule(2048, 1024, true), None);
        assert_eq!(screen_rule(4096, 4096, true), None);
        // Screens and art: not powers of two.
        assert_eq!(screen_rule(1920, 1080, true), Some(Keep::NotPow2));
        assert_eq!(screen_rule(1920, 1080, false), Some(Keep::NotPow2));
        assert_eq!(screen_rule(1280, 720, true), Some(Keep::NotPow2));
        assert_eq!(screen_rule(1024, 1536, true), Some(Keep::NotPow2));
        // Plain formats (RGBA8 and the like) at powers of two.
        assert_eq!(screen_rule(2048, 2048, false), Some(Keep::Uncompressed));
    }

    #[test]
    fn the_phase_is_loading_until_a_world_frame_then_world_or_light() {
        let mut t = PhaseTrack::default();
        // The loading screen: 4-16 draws a frame (z_t1_M2 15.12).
        assert_eq!(t.at(137, 137 * 4), Phase::Loading);
        assert_eq!(t.at(400, 400 * 16), Phase::Loading);
        // A second texture in the same frame: the same phase.
        assert_eq!(t.at(400, 400 * 16 + 5000), Phase::Loading);
        // The world: 1,800 a frame.
        let d = 400 * 16 + 5000;
        assert_eq!(t.at(410, d + 10 * 1800), Phase::World);
        // A menu later: few draws, after the world.
        let d = d + 10 * 1800;
        assert_eq!(t.at(450, d + 40 * 10), Phase::Light);
        // And the world again.
        let d = d + 40 * 10;
        assert_eq!(t.at(451, d + 1800), Phase::World);
    }

    #[test]
    fn no_frame_seen_is_loading() {
        let mut t = PhaseTrack::default();
        assert_eq!(t.at(0, 0), Phase::Loading);
    }
}
