//! mac: `VICTORY_WIRE_OVERLAY=1` (off by default): overhead wires drawn again at the output's size
//! after the temporal upscale. From WinMac 0e60f97 (GPL-3.0, as this project; itself "adapted from
//! earlier GPL-3.0-or-later projects"), fitted to this bridge.
//!
//! The title draws power lines and similar thin geometry with conservative rasterization, which lights
//! every pixel a triangle touches. Apple GPUs have none, so at the render size a wire thinner than a
//! pixel loses most of its pixels, and the upscaler is left with a thin, broken line (strokes in the sky
//! along the wires).
//!
//! Such draws (opaque scene geometry with conservative rasterization: `pipeline::metal::scene_wire`)
//! stay in the G-buffer as they are, and are kept ([`Capture`]): the title's vertex or mesh program and
//! its arguments, with the library's coverage fragment program in place of the title's. Right after the
//! upscale, in submission order (`metal::queue`), they are drawn again into an `R16Float` coverage target
//! of the output's size, at a grid of sub-pixel offsets, each adding its share of coverage where the wire
//! is not behind the scene depth. A compute pass (`K_WIRE_RESOLVE`, tools/macos/metal-bridge.sh) then
//! darkens the upscaled colour toward the wire colour by that coverage, in a tone-mapped space, so a
//! sub-pixel wire against bright sky stays a smooth line once the title tone-maps. Here the upscale's
//! command ends with our own sharpening into the title's output, so the wires are drawn after it.
//!
//! Switches (read once):
//! - `VICTORY_WIRE_OVERLAY=1`: on.
//! - `VICTORY_WIRE_OVERLAY_COLOR=r,g,b` (or one value): linear colour wires darken toward (0.05).
//! - `VICTORY_WIRE_OVERLAY_SAMPLES=1|4|9`: draws per wire at sub-pixel offsets (9, a 3x3 grid).
//! - `VICTORY_WIRE_OVERLAY_GAIN`: coverage multiplier (0.85).
//! - `VICTORY_WIRE_OVERLAY_BIAS`: relative depth tolerance (0.01).
//! - `VICTORY_WIRE_OVERLAY_FADE=<metres>`: fades wires out toward this distance (140; 0: none; reversed
//!   depth only).
//! - `VICTORY_WIRE_OVERLAY_JITTER=1|-1|0`: takes the upscaler's jitter out of the replay (1), adds it
//!   (-1) or leaves it (0).
//!
//! A line after the frame summary counts the pipelines taken for wires and the draws kept, drawn again,
//! dropped and discarded.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::stream::{Attachment, RenderStage, Stream};
use super::{Handle, Metal, Object, TextureArgs};
use crate::pipeline::metal::{Raster, WireOverlay};

struct Config {
    on: bool,
    color: [f32; 3],
    gain: f32,
    bias: f32,
    fade: f32,
    jitter: f32,
    samples: Vec<(f32, f32)>,
}

fn env_f32(name: &str) -> Option<f32> {
    std::env::var(name).ok().and_then(|v| v.trim().parse::<f32>().ok()).filter(|f| f.is_finite())
}

fn config() -> &'static Config {
    static C: OnceLock<Config> = OnceLock::new();
    C.get_or_init(|| {
        let color = std::env::var("VICTORY_WIRE_OVERLAY_COLOR")
            .ok()
            .and_then(|v| {
                let parts: Vec<f32> = v.split(',').filter_map(|p| p.trim().parse::<f32>().ok()).collect();
                match parts.as_slice() {
                    [g] => Some([*g; 3]),
                    [r, g, b] => Some([*r, *g, *b]),
                    _ => None,
                }
            })
            .map_or([0.05; 3], |c| c.map(|x| x.max(0.0)));
        let n = std::env::var("VICTORY_WIRE_OVERLAY_SAMPLES").ok().and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(9);
        let c = Config {
            on: std::env::var("VICTORY_WIRE_OVERLAY").is_ok_and(|v| v == "1"),
            color,
            gain: env_f32("VICTORY_WIRE_OVERLAY_GAIN").map_or(0.85, |g| g.max(0.0)),
            bias: env_f32("VICTORY_WIRE_OVERLAY_BIAS").map_or(0.01, |b| b.clamp(0.0, 1.0)),
            fade: env_f32("VICTORY_WIRE_OVERLAY_FADE").map_or(140.0, |f| f.max(0.0)),
            jitter: env_f32("VICTORY_WIRE_OVERLAY_JITTER").map_or(1.0, |j| j.clamp(-1.0, 1.0)),
            samples: sample_offsets(n),
        };
        if c.on {
            tracing::info!(
                color = ?c.color,
                samples = c.samples.len() as u64,
                gain = c.gain,
                bias = c.bias,
                fade = c.fade,
                jitter = c.jitter,
                "VICTORY_WIRE_OVERLAY=1: wires drawn again at the output's size after the upscale (the \"wire overlay\" line counts them)"
            );
        }
        c
    })
}

/// Sub-pixel offsets (output pixels) of the `n` draws per wire: 1, a 2x2 grid or a 3x3 grid, centred on
/// the pixel.
fn sample_offsets(n: u32) -> Vec<(f32, f32)> {
    let grid = match n {
        0 | 1 => 1,
        2..=4 => 2,
        _ => 3,
    };
    // (k + 0.5) / grid - 0.5: the middle sample of an odd grid is exactly the pixel's centre.
    let at = |k: u32| (k as f32 + 0.5) / grid as f32 - 0.5;
    (0..grid * grid).map(|i| (at(i % grid), at(i / grid))).collect()
}

/// Whether `VICTORY_WIRE_OVERLAY` is on for this run.
pub(crate) fn on() -> bool {
    config().on
}

/// A wire draw kept from a recorded segment.
pub(crate) struct Capture {
    /// The pipeline's overlay variant, shared with the pipeline: the title may release that before the
    /// draw is replayed.
    pub(crate) overlay: Arc<WireOverlay>,
    pub(crate) raster: Raster,
    pub(crate) viewports: Vec<[f32; 6]>,
    /// The title's non-fragment arguments and the draw.
    pub(crate) stream: Stream,
}

/// The most draws kept between two upscales or presents.
const MOST: usize = 8192;

/// Whether captures wait (so a present need not take the lock).
static HAS_PENDING: AtomicBool = AtomicBool::new(false);
/// Captures in submission order, until the upscale that replays them.
static PENDING: Mutex<Vec<Arc<Capture>>> = Mutex::new(Vec::new());

/// Draws kept, upscales that replayed, wires replayed, draws of them recorded (wires times samples),
/// draws dropped (too many, or no target to draw them over), draws discarded at a present with no
/// upscale: since the last line.
static KEPT: AtomicU64 = AtomicU64::new(0);
static REPLAYS: AtomicU64 = AtomicU64::new(0);
static REPLAYED: AtomicU64 = AtomicU64::new(0);
static DRAWS: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static DISCARDED: AtomicU64 = AtomicU64::new(0);
/// Mesh draws of wire pipelines that were pulled (`VICTORY_METAL_MESH_PULL`) and so not kept; and the time
/// the replays' recording took on the submitting thread, ns: since the last line.
static PULLED: AtomicU64 = AtomicU64::new(0);
static REPLAY_NS: AtomicU64 = AtomicU64::new(0);
/// Kept draws not drawn again because a title address of theirs named nothing by the replay: since the
/// last line.
static GONE: AtomicU64 = AtomicU64::new(0);
/// Kept draws not drawn again because their viewport was not the upscaler's input (another view: a
/// reflection, a probe): since the last line.
static OTHER_VIEW: AtomicU64 = AtomicU64::new(0);

/// Indirect draws (calls of `ExecuteIndirect`) of wire pipelines, none of which is kept, and of them the
/// mesh ones: since the last line.
static INDIRECT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// A wire pipeline's mesh draw was pulled: it is not kept (its arguments are its pull variant's).
pub(crate) fn pulled() {
    PULLED.fetch_add(1, Ordering::Relaxed);
}

/// A wire pipeline's indirect draw (`mesh`: a mesh one): it is not kept, so the line can say whether
/// every wire was.
pub(crate) fn indirect(mesh: bool) {
    INDIRECT[0].fetch_add(1, Ordering::Relaxed);
    if mesh {
        INDIRECT[1].fetch_add(1, Ordering::Relaxed);
    }
}

fn pending() -> std::sync::MutexGuard<'static, Vec<Arc<Capture>>> {
    PENDING.lock().unwrap_or_else(|e| e.into_inner())
}

/// A segment's captures, as it goes to the GPU in submission order.
pub(crate) fn submitted(captures: &[Arc<Capture>]) {
    if captures.is_empty() {
        return;
    }
    KEPT.fetch_add(captures.len() as u64, Ordering::Relaxed);
    let mut p = pending();
    for c in captures {
        if p.len() >= MOST {
            let n = p.len() / 2;
            p.drain(..n);
            DROPPED.fetch_add(n as u64, Ordering::Relaxed);
        }
        p.push(c.clone());
    }
    HAS_PENDING.store(true, Ordering::Release);
}

/// Everything kept up to the upscale that runs now.
pub(crate) fn take() -> Vec<Arc<Capture>> {
    HAS_PENDING.store(false, Ordering::Release);
    std::mem::take(&mut *pending())
}

/// Whether every title address `stream` names still resolves to memory of the title's: `resolve` gives
/// the buffer an address is in (0 or `scratch`, our stand-in buffer, when nothing is mapped there).
fn names_live_memory(stream: &Stream, resolve: impl Fn(u64, u64, bool) -> Handle, scratch: Handle) -> bool {
    stream.title_addresses().all(|(va, len, root_view)| {
        let handle = resolve(va, len, root_view);
        handle != 0 && handle != scratch
    })
}

/// Of the draws kept, those to draw again now. A kept draw's arguments name title memory by address, and
/// the replay comes after the upscale, in a later submission than the draw's own as a rule: the title may
/// have unmapped that memory since (its segment's pins are let go). Such an address resolves to our
/// stand-in buffer, the GPU reads zeros through it, and the wire would be drawn nowhere or not where it
/// is: the draw is left out and counted. Called where the replay's addresses are resolved, so that what
/// is found here is pinned with the submission's own.
pub(crate) fn still_there(caps: Vec<Arc<Capture>>) -> Vec<Arc<Capture>> {
    let scratch = super::pages::scratch().map_or(0, |(handle, _)| handle);
    let resolve = |va, len, root_view| if root_view { super::memory::resolve_root_view(va).0 } else { super::memory::resolve(va, len).0 };
    let all = caps.len();
    let there: Vec<Arc<Capture>> = caps.into_iter().filter(|c| names_live_memory(&c.stream, resolve, scratch)).collect();
    GONE.fetch_add((all - there.len()) as u64, Ordering::Relaxed);
    there
}

/// A replay of `draws` kept draws was left out whole: an address of one resolved to nothing when the
/// replay's own addresses were resolved, after [`still_there`] had found them all (a view went between
/// the two). Counted with the draws whose memory had gone; the replay's own counts were taken already.
pub(crate) fn went_before_the_replay(draws: usize) {
    GONE.fetch_add(draws as u64, Ordering::Relaxed);
}

/// At a present: what no upscale replayed this frame goes, so it is not drawn over the next frame.
pub(crate) fn presented() {
    if !HAS_PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let mut p = pending();
    DISCARDED.fetch_add(p.len() as u64, Ordering::Relaxed);
    p.clear();
}

/// What the overlay draws over: the upscaler's output and the scene depth.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    pub(crate) dst: Handle,
    pub(crate) depth_resource_id: u64,
    pub(crate) input: [u32; 2],
    pub(crate) output: [u32; 2],
    /// The upscaler's jitter (input pixels).
    pub(crate) jitter: [f32; 2],
    pub(crate) reversed: bool,
    pub(crate) near: f32,
}

/// The coverage target for an output size.
fn coverage(m: &Metal, w: u32, h: u32) -> Option<Object> {
    static TEX: Mutex<Option<(u32, u32, Object)>> = Mutex::new(None);
    let mut t = TEX.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((tw, th, o)) = *t
        && (tw, th) == (w, h)
    {
        return Some(o);
    }
    let made = m.texture(TextureArgs {
        kind: 2, // MTLTextureType2D
        format: super::format::mtl::R16_FLOAT,
        width: u64::from(w),
        height: u64::from(h),
        depth: 1,
        layers: 1,
        levels: 1,
        samples: 1,
        usage: 1 | 4, // shader read, render target
        storage: 2,   // private
        ..Default::default()
    })?;
    // An older one may still be in use by a command buffer in flight: it stays (sizes rarely change).
    *t = Some((w, h, made));
    Some(made)
}

fn put_f32(b: &mut [u8], at: usize, v: f32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

/// Whether a kept draw's first viewport is of the size the upscaler takes in (none set: it is). What
/// makes a wire's draw is its pipeline, whatever pass it draws in; the replay scales the viewport by
/// output over input and tests against the main view's depth, so a draw of the same pipeline into
/// another view (a reflection, a probe of the surroundings) would land on the screen where no wire is.
fn of_the_main_view(viewports: &[[f32; 6]], input: [u32; 2]) -> bool {
    viewports.first().is_none_or(|v| (v[2] - input[0] as f32).abs() < 0.5 && (v[3] - input[1] as f32).abs() < 0.5)
}

/// A stream that draws `caps` over `t`, right after its upscale; `None` when nothing is drawn.
pub(crate) fn replay(caps: &[Arc<Capture>], t: &Target) -> Option<Stream> {
    if caps.is_empty() {
        return None;
    }
    let m = super::metal()?;
    let items: Vec<Item> = caps
        .iter()
        .filter(|c| of_the_main_view(&c.viewports, t.input))
        .map(|c| Item { pipeline: c.overlay.handle, raster: c.raster, viewports: &c.viewports, draw: &c.stream })
        .collect();
    OTHER_VIEW.fetch_add((caps.len() - items.len()) as u64, Ordering::Relaxed);
    if items.is_empty() {
        return None;
    }
    let started = std::time::Instant::now();
    let mut s = Stream::default();
    let Some(draws) = record(&mut s, m, t, &items) else {
        DROPPED.fetch_add(items.len() as u64, Ordering::Relaxed);
        return None;
    };
    REPLAY_NS.fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
    REPLAYS.fetch_add(1, Ordering::Relaxed);
    REPLAYED.fetch_add(items.len() as u64, Ordering::Relaxed);
    DRAWS.fetch_add(draws, Ordering::Relaxed);
    Some(s)
}

/// One wire draw to replay: its overlay pipeline, raster state, the title's viewports (render size) and
/// its arguments and draw.
pub(crate) struct Item<'a> {
    pub(crate) pipeline: Handle,
    pub(crate) raster: Raster,
    pub(crate) viewports: &'a [[f32; 6]],
    pub(crate) draw: &'a Stream,
}

/// The coverage fragment program's arguments (`struct WireArgs` in the bridge): the depth texture, the
/// scale and offset back to the render size, the depth test's factor, the near plane, the fade, a
/// sample's weight, the flags (1: reversed depth).
fn fragment_args(t: &Target, cfg: &Config, sx: f32, sy: f32, shift: [f32; 2]) -> [u8; 48] {
    let mut frag = [0u8; 48];
    frag[..8].copy_from_slice(&t.depth_resource_id.to_le_bytes());
    put_f32(&mut frag, 8, 1.0 / sx);
    put_f32(&mut frag, 12, 1.0 / sy);
    put_f32(&mut frag, 16, shift[0]);
    put_f32(&mut frag, 20, shift[1]);
    put_f32(&mut frag, 24, if t.reversed { 1.0 + cfg.bias } else { cfg.bias * 0.02 });
    put_f32(&mut frag, 28, t.near);
    put_f32(&mut frag, 32, if t.reversed && t.near > 0.0 { cfg.fade } else { 0.0 });
    put_f32(&mut frag, 36, 1.0 / cfg.samples.len() as f32);
    frag[40..44].copy_from_slice(&u32::from(t.reversed).to_le_bytes());
    frag
}

/// Records the coverage pass of `items` and the resolve into the target: the draws recorded, `None` when
/// there is nothing to draw or no target.
pub(crate) fn record(s: &mut Stream, m: &Metal, t: &Target, items: &[Item]) -> Option<u64> {
    if items.is_empty() || t.input.contains(&0) || t.output.contains(&0) || t.depth_resource_id == 0 || t.dst == 0 {
        return None;
    }
    let cfg = config();
    let (ow, oh) = (t.output[0], t.output[1]);
    let cov = coverage(m, ow, oh)?;
    let sx = ow as f32 / t.input[0] as f32;
    let sy = oh as f32 / t.input[1] as f32;
    // The upscaler's output has no jitter.
    let shift = [-cfg.jitter * t.jitter[0] * sx, -cfg.jitter * t.jitter[1] * sy];
    let frag = fragment_args(t, cfg, sx, sy, shift);
    let clear = Attachment { texture: cov.handle, level: 0, slice: 0, load: 1, store: 0 };
    s.pass(&[(clear, [0.0; 4])], None, None, (ow, oh), 1, 1);
    let mut current = None;
    let mut draws = 0u64;
    let mut vps: Vec<[f32; 6]> = Vec::new();
    let fallback = [[0.0, 0.0, t.input[0] as f32, t.input[1] as f32, 0.0, 1.0]];
    for it in items {
        if current != Some(it.pipeline) {
            s.render_pipeline(it.pipeline, 0);
            s.args(RenderStage::Fragment, (0, 0), &frag);
            s.scissors(&[[0, 0, ow, oh]]);
            current = Some(it.pipeline);
        }
        let r = it.raster;
        s.raster(r.cull, r.winding, r.fill, [0.0; 3], r.clip);
        let src = if it.viewports.is_empty() { &fallback[..] } else { it.viewports };
        for &(ox, oy) in &cfg.samples {
            vps.clear();
            vps.extend(src.iter().map(|v| [v[0] * sx + shift[0] + ox, v[1] * sy + shift[1] + oy, v[2] * sx, v[3] * sy, v[4], v[5]]));
            s.viewports(&vps);
            s.append(it.draw);
            draws += 1;
        }
    }
    s.end_pass();
    s.barrier();
    s.wire_resolve(cov.handle, t.dst, [ow, oh], cfg.gain, cfg.color);
    s.barrier();
    Some(draws)
}

/// The line after the frame summary, `None` without the switch.
pub(crate) fn line(frames: f64) -> Option<String> {
    on().then(|| {
        let take = |c: &AtomicU64| c.swap(0, Ordering::Relaxed);
        let counts = [
            take(&KEPT),
            take(&REPLAYS),
            take(&REPLAYED),
            take(&DRAWS),
            take(&DROPPED),
            take(&DISCARDED),
            take(&PULLED),
            take(&REPLAY_NS),
            take(&GONE),
            take(&OTHER_VIEW),
            take(&INDIRECT[0]),
            take(&INDIRECT[1]),
        ];
        words(frames.max(1.0), counts, crate::pipeline::metal::wire_pipelines())
    })
}

fn words(frames: f64, c: [u64; 12], pipelines: [u64; 2]) -> String {
    let a = |n: u64| n as f64 / frames;
    format!(
        "wire overlay (VICTORY_WIRE_OVERLAY=1): pipelines of conservative rasterization over the scene's targets {} so far, of them left out {}; \
         wire draws kept {:.1} a frame, upscales that drew them again {:.2} a frame, wires drawn again {:.1} a frame in {:.1} draws, \
         dropped (too many, or nothing to draw them over) {:.1} a frame, not drawn because their memory had gone by then {:.2} a frame \
         or their viewport was not the upscaler's input {:.1} a frame, \
         discarded at a present with no upscale {:.1} a frame; \
         pulled mesh draws of wire pipelines, not kept {:.1} a frame; the replays' recording took {:.3} ms a frame of the submitting thread; \
         indirect draws of wire pipelines, not kept {:.1} a frame, of them mesh draws {:.1}",
        pipelines[0],
        pipelines[1],
        a(c[0]),
        a(c[1]),
        a(c[2]),
        a(c[3]),
        a(c[4]),
        a(c[8]),
        a(c[9]),
        a(c[5]),
        a(c[6]),
        c[7] as f64 / 1e6 / frames,
        a(c[10]),
        a(c[11]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_grids_are_centred_in_the_pixel() {
        assert_eq!(sample_offsets(1), vec![(0.0, 0.0)]);
        assert_eq!(sample_offsets(4), vec![(-0.25, -0.25), (0.25, -0.25), (-0.25, 0.25), (0.25, 0.25)]);
        let nine = sample_offsets(9);
        assert_eq!(nine.len(), 9);
        assert_eq!(nine[4], (0.0, 0.0));
        let sum = nine.iter().fold((0.0, 0.0), |s, p| (s.0 + p.0, s.1 + p.1));
        assert!(sum.0.abs() < 1e-6 && sum.1.abs() < 1e-6);
    }

    /// A kept draw is drawn again only while every title address it names resolves to the title's memory:
    /// not to nothing, not to our stand-in buffer; a draw that names none always is.
    #[test]
    fn a_draw_whose_memory_has_gone_is_not_drawn_again() {
        use crate::metal::stream::ArgFix;
        let scratch: Handle = 77;
        let mut plain = Stream::default();
        plain.draw(3, 0, 3, 1, 0);
        assert!(names_live_memory(&plain, |_, _, _| 0, scratch));
        let mut s = Stream::default();
        s.args(RenderStage::Mesh, (3, 4), &[9u8; 40]);
        s.fix_bytes(&[ArgFix::Gpu { byte: 8, va: 0x1000, len: 16 }]);
        s.draw_indexed(3, 6, false, (5, 64), 1, 0, 0);
        s.fix_place(3, 4, 0x2000, 12);
        assert!(s.title_addresses().count() >= 2);
        assert!(names_live_memory(&s, |_, _, _| 5, scratch));
        assert!(!names_live_memory(&s, |va, _, _| if va == 0x2000 { scratch } else { 5 }, scratch), "an address in the stand-in buffer");
        assert!(!names_live_memory(&s, |va, _, _| if va == 0x1000 { 0 } else { 5 }, scratch), "an address that names nothing");
    }

    /// The fragment program's arguments as the bridge's struct lays them out, and the line.
    #[test]
    fn the_arguments_are_laid_out_as_the_bridge_reads_them() {
        let t = Target { dst: 7, depth_resource_id: 0x1122_3344_5566_7788, input: [1280, 720], output: [1920, 1080], jitter: [0.25, -0.5], reversed: true, near: 0.1 };
        let cfg = Config { on: true, color: [0.05; 3], gain: 0.85, bias: 0.01, fade: 140.0, jitter: 1.0, samples: sample_offsets(9) };
        let a = fragment_args(&t, &cfg, 1.5, 1.5, [-0.375, 0.75]);
        let f = |at: usize| f32::from_le_bytes(a[at..at + 4].try_into().unwrap());
        assert_eq!(u64::from_le_bytes(a[..8].try_into().unwrap()), 0x1122_3344_5566_7788);
        assert_eq!([f(8), f(12), f(16), f(20)], [1.0 / 1.5, 1.0 / 1.5, -0.375, 0.75]);
        assert_eq!([f(24), f(28), f(32), f(36)], [1.0 + 0.01f32, 0.1, 140.0, 1.0 / 9.0]);
        assert_eq!(u32::from_le_bytes(a[40..44].try_into().unwrap()), 1);
        let line = words(10.0, [500, 10, 480, 4320, 20, 0, 30, 2_500_000, 5, 4000, 70, 60], [3, 1]);
        assert!(
            line.contains(
                "dropped (too many, or nothing to draw them over) 2.0 a frame, not drawn because their memory had gone by then 0.50 a frame or their viewport was not the upscaler's input 400.0 a frame, discarded"
            ),
            "{line}"
        );
        // The main view's draws only: a viewport of the upscaler's input size, or none set.
        assert!(of_the_main_view(&[], [1280, 720]));
        assert!(of_the_main_view(&[[0.0, 0.0, 1280.0, 720.0, 0.0, 1.0]], [1280, 720]));
        assert!(!of_the_main_view(&[[0.0, 0.0, 256.0, 256.0, 0.0, 1.0]], [1280, 720]));
        assert!(!of_the_main_view(&[[0.0, 0.0, 1280.0, 360.0, 0.0, 1.0]], [1280, 720]));
        assert!(
            line.ends_with(
                "not kept 3.0 a frame; the replays' recording took 0.250 ms a frame of the submitting thread; indirect draws of wire pipelines, not kept 7.0 a frame, of them mesh draws 6.0"
            ),
            "{line}"
        );
        assert!(line.contains("so far, of them left out 1; wire draws kept 50.0 a frame, upscales that drew them again 1.00 a frame, wires drawn again 48.0 a frame in 432.0 draws"), "{line}");
    }
}
