//! mac: the title's command lists recorded for Metal (`VICTORY_GPU=metal`).
//!
//! A list gets its own method table here ([`table`]): the same slots as
//! [`super::list_table`], the commands recorded into plain command streams
//! (`crate::metal::Stream`) instead of a host D3D12 list. A list is cut
//! into segments where it waits for a memory value after commands, as on
//! the D3D12 path; the queues run segments in order once their waits hold
//! (`crate::queue`, `crate::hold`).
//!
//! What each draw or dispatch binds is worked out when it is recorded, from
//! the pipeline's layout (`crate::pipeline::layout`): each stage's root
//! arguments (user data by the D3D12 path's rules, root views as GPU
//! addresses of title memory) and the view and sampler heaps' Metal twins
//! (`crate::descriptor::metal`), whose view heap twin holds the page table
//! and view addresses of shaders reading title memory at addresses they
//! compute (`crate::metal::pages`). Render passes follow the render targets.
//!
//! Not recorded yet, and counted ([`dropped`]): indirect calls of other
//! signatures, texture copies of depth, resolves, unordered-access clears,
//! draws in topologies Metal has not, and what needs a page table where a
//! view heap's twin has none (root views read through the heap, title
//! memory).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

use super::{List, list_table};
use crate::descriptor::RtvRecord;
use crate::draw::{IndexView, VertexView};
use crate::hold::ValueWait;
use crate::metal::stream::{Attachment, RenderStage};
use crate::metal::texture::MetalTexture;
use crate::metal::{Handle, Stream, format};
use crate::object::This;
use crate::queue::Written;
use victory_shader::emit::root::{ParamKind, Visibility};
use victory_shader::native::RootType;

pub(crate) mod plan;

/// Expanded vertex buffer for a rectangle-list draw with an input layout:
/// filled at submission time via `crate::primitive::expand_rects` so updates
/// written by the title between recording and submission are seen.
pub(crate) struct RectExpand {
    src_va: u64,
    dst_ptr: *mut u8,
    rects: usize,
    stride: usize,
    elements: Vec<(u32, u32)>,
    handle: Handle,
}

// SAFETY: `dst_ptr` points into the Metal shared buffer `handle`, owned here.
unsafe impl Send for RectExpand {}
unsafe impl Sync for RectExpand {}

impl Drop for RectExpand {
    fn drop(&mut self) {
        if self.handle != 0
            && let Some(m) = crate::metal::metal()
        {
            m.release(self.handle);
        }
    }
}

/// A temporary Metal buffer kept alive until its owning segment finishes on the GPU.
struct TempBuffer(Handle);

impl Drop for TempBuffer {
    fn drop(&mut self) {
        if self.0 != 0
            && let Some(m) = crate::metal::metal()
        {
            m.release(self.0);
        }
    }
}

/// CPU-to-GPU staging copy for a `CopyTextureRegion` whose source title buffer
/// lives outside wrapped memory: filled from title memory at submission time.
pub(crate) struct BufferUpload {
    src_va: u64,
    dst_ptr: *mut u8,
    len: usize,
    handle: Handle,
}

// SAFETY: `dst_ptr` points into the Metal shared buffer `handle`, owned here.
unsafe impl Send for BufferUpload {}
unsafe impl Sync for BufferUpload {}

impl Drop for BufferUpload {
    fn drop(&mut self) {
        if self.handle != 0
            && let Some(m) = crate::metal::metal()
        {
            m.release(self.handle);
        }
    }
}

/// GPU-to-CPU staging copy for a `CopyTextureRegion` whose destination title
/// buffer lives outside wrapped memory: copied into title memory on completion.
pub(crate) struct BufferDownload {
    dst_va: u64,
    src_ptr: *const u8,
    len: usize,
    handle: Handle,
}

// SAFETY: `src_ptr` points into the Metal shared buffer `handle`, owned here.
unsafe impl Send for BufferDownload {}
unsafe impl Sync for BufferDownload {}

impl Drop for BufferDownload {
    fn drop(&mut self) {
        if self.handle != 0
            && let Some(m) = crate::metal::metal()
        {
            m.release(self.handle);
        }
    }
}

/// A depth texture's use in a segment: which side its first use needs,
/// an optional second side needed before any write in the segment, and
/// which side the segment left newer (`None`: unchanged).
pub(crate) struct TwinUse {
    pub(crate) depth: Arc<MetalTexture>,
    pub(crate) first: u8,
    pub(crate) late: Option<u8>,
    pub(crate) last: Option<u8>,
}

/// Submission-order depth-twin transition (matches `crate::twin::submitted`):
/// returns `(Some(to_depth), after_newer)` when a prelude sync is needed.
pub(crate) fn twin_submitted(first: u8, late: Option<u8>, last: Option<u8>, newer: u8) -> (Option<bool>, u8) {
    use crate::metal::texture::{BOTH, DEPTH, TWIN};
    let copy = if newer == DEPTH && (first == TWIN || late == Some(TWIN)) {
        Some(false)
    } else if newer == TWIN && (first == DEPTH || late == Some(DEPTH)) {
        Some(true)
    } else {
        None
    };
    let start = if copy.is_some() { BOTH } else { newer };
    (copy, last.unwrap_or(start))
}

/// What a list has recorded and keeps until the queue has run it.
#[derive(Default)]
pub(crate) struct Segment {
    pub(crate) stream: Stream,
    /// The waits at its start.
    pub(crate) waits: Vec<ValueWait>,
    /// Bottom-of-pipe writes and query values, stored once the GPU has run it.
    pub(crate) after: Vec<(u64, Written, usize)>,
    /// Depth/stencil textures used in this segment, synced at submission in order.
    pub(crate) twin_uses: Vec<TwinUse>,
    /// What its commands name, kept alive until then.
    keep: Vec<Arc<MetalTexture>>,
    /// Staging memory of the uploads it records (copy sources brought up
    /// to date), kept until then.
    staging: Vec<crate::metal::texture::Staging>,
    /// Rectangle-list vertex expansions to run before submission.
    rect_expands: Vec<RectExpand>,
    /// Unwrapped buffer-to-texture staging uploads populated before submission.
    buffer_uploads: Vec<BufferUpload>,
    /// Unwrapped texture-to-buffer staging downloads copied back on completion.
    buffer_downloads: Vec<BufferDownload>,
    /// `VICTORY_TEXTURE_BACK` GPU->CPU texture copy-backs tiled into title memory on completion.
    pub(crate) texbacks: Vec<Arc<crate::texback::MetalBack>>,
    /// Title memory ranges written directly on the GPU (`copy_memory`, `t2b`),
    /// notified to `crate::watch` once the segment finishes.
    gpu_writes: Vec<(usize, usize)>,
    /// Temporary GPU buffers (e.g. uncompressed <-> BC texture copies).
    temp_buffers: Vec<TempBuffer>,
    /// List upload allocations (0x4a0) kept alive until this segment finishes on the GPU.
    uploads: Vec<Arc<super::Upload>>,
    /// The wraps and spans its commands name, kept alive while it lives.
    pub(crate) pins: crate::metal::memory::Pins,
    /// `memory::move_epoch()` captured before the first command in this segment
    /// was recorded (0: no commands yet). When unchanged at submission and
    /// `!pins.had_miss`, no title address in `stream` could have moved.
    pub(crate) move_epoch: u64,
    /// mac (`VICTORY_WIRE_OVERLAY`, `crate::metal::wire_overlay`): the wire draws it recorded, drawn again
    /// after the next upscale in submission order (`metal::queue`).
    pub(crate) wire_captures: Vec<Arc<crate::metal::wire_overlay::Capture>>,
    /// mac (`VICTORY_WIRE_OVERLAY`): it ends with an upscale; the wires kept so far are drawn over its output.
    pub(crate) wire_replay: Option<crate::metal::wire_overlay::Target>,
    /// mac (`VICTORY_METAL_FENCE_DEPS=causes`, log only; empty without it): what it recorded, for
    /// `crate::metal::barrier_journal`, and the `ExecuteCommandLists` and queue that submit it.
    pub(crate) journal: Vec<crate::metal::barrier_journal::Event>,
    pub(crate) call: std::sync::atomic::AtomicU64,
    pub(crate) queue: std::sync::atomic::AtomicUsize,
    /// mac (`VICTORY_HOLE_LISTS=1`, log only; empty without it): how its
    /// list was written (with the list's last segment), and the call that
    /// submitted it last.
    written: Option<crate::metal::hole_lists::Written>,
    sent_by: std::sync::Mutex<Option<Arc<crate::metal::hole_lists::Call>>>,
}

impl Segment {
    /// `VICTORY_HOLE_LISTS=1`: [`Segment::written`]'s field.
    pub(crate) fn written(&self) -> Option<crate::metal::hole_lists::Written> {
        self.written
    }

    /// `VICTORY_HOLE_LISTS=1`: the call that submitted it last.
    pub(crate) fn sent_by(&self) -> Option<Arc<crate::metal::hole_lists::Call>> {
        self.sent_by.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn send_by(&self, call: &Arc<crate::metal::hole_lists::Call>) {
        *self.sent_by.lock().unwrap_or_else(|e| e.into_inner()) = Some(call.clone());
    }

    /// Expands any recorded rectangle-list input-layout vertex buffers and fills
    /// any unwrapped buffer-to-texture staging uploads from live title memory
    /// before submission.
    pub(crate) fn expand_rects(&self) {
        for r in &self.rect_expands {
            let in_bytes = r.rects.saturating_mul(3).saturating_mul(r.stride);
            let out_bytes = r.rects.saturating_mul(6).saturating_mul(r.stride);
            if in_bytes == 0 || out_bytes == 0 {
                continue;
            }
            let mut src = vec![0u8; in_bytes];
            if crate::host::read_into(r.src_va as *const u8, &mut src) {
                // SAFETY: `dst_ptr` points to a shared Metal buffer of at least `out_bytes`.
                let dst = unsafe { std::slice::from_raw_parts_mut(r.dst_ptr, out_bytes) };
                crate::primitive::expand_rects(&src, dst, r.stride, &r.elements);
            }
        }
        for u in &self.buffer_uploads {
            if u.len == 0 {
                continue;
            }
            // SAFETY: `dst_ptr` points to a shared Metal buffer of at least `u.len` bytes.
            let dst = unsafe { std::slice::from_raw_parts_mut(u.dst_ptr, u.len) };
            let _ = crate::host::read_into(u.src_va as *const u8, dst);
        }
    }

    /// The title memory [`Segment::finish_downloads`] is to write, `(from,
    /// to)` each.
    pub(crate) fn copies_to(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.buffer_downloads.iter().filter(|d| d.len > 0).map(|d| (d.dst_va as usize, d.dst_va as usize + d.len))
    }

    /// A segment that only copies `bytes` to title address `to`.
    #[cfg(test)]
    pub(crate) fn copying(to: usize, bytes: &'static [u8]) -> Segment {
        Segment {
            buffer_downloads: vec![BufferDownload { dst_va: to as u64, src_ptr: bytes.as_ptr(), len: bytes.len(), handle: 0 }],
            ..Segment::default()
        }
    }

    /// Copies any unwrapped texture-to-buffer staging downloads back into title
    /// memory once the GPU has finished running this segment, and notifies
    /// `crate::watch` of any GPU writes into title memory.
    pub(crate) fn finish_downloads(&self) {
        for d in &self.buffer_downloads {
            if d.len > 0 {
                let _writing = crate::watch::writing(d.dst_va as usize, d.len);
                crate::host::copy_mapped(d.dst_va as *mut u8, d.src_ptr, d.len, true);
            }
        }
        for &(at, len) in &self.gpu_writes {
            crate::watch::notify_written(at, len);
        }
    }
}

/// Root views a stage's argument bytes hold ([`Recording::arguments`]):
/// resolved again at submission (`metal::stream::Stream::fix_bytes`).
type ArgFixes = Vec<crate::metal::stream::ArgFix>;

// SAFETY: the stream's words and bytes are plain memory; textures are shared.
unsafe impl Send for Segment {}
// SAFETY: as above.
unsafe impl Sync for Segment {}

/// A root argument the title set.
#[derive(Clone, Debug, Default)]
enum Root {
    #[default]
    None,
    Table(u64),
    Constants(Vec<u32>),
    View(u64),
}

/// The open render pass: its colour and depth records, and size for targetless passes.
#[derive(Clone, Copy, PartialEq)]
struct PassKey {
    colors: [Option<(usize, [u32; 7])>; 8],
    depth: Option<(usize, [u32; 7])>,
    no_target_size: (u32, u32),
}

use crate::metal::clear_stats::Why as ClearWhy;

/// A full-target `ClearRenderTargetView` / `ClearDepthStencilView` deferred so
/// the next `pass()` targeting the same subresource can merge it into
/// `MTLLoadActionClear` instead of opening an empty store+reload render pass.
struct PendingClear {
    resource: This,
    a: Attachment,
    tex: Arc<MetalTexture>,
    size: (u32, u32),
    slice_count: u32,
    view_format: u64,
    depth: bool,
    flags: u32,
    color: [f32; 4],
    dval: f32,
    sval: u8,
    /// A barrier of the title's was recorded since.
    barrier: bool,
    /// Kept past a pass that does not draw to its target ([`clear_past_pass`]).
    past_pass: bool,
    /// Where the target starts and ends in title memory (only with
    /// [`clear_past_pass`]; else nowhere).
    memory: (usize, usize),
}

/// What a pass draws to of a texture: the level, the first slice, the
/// slices, and where the texture starts and ends in title memory.
type Drawn = (Arc<MetalTexture>, u16, u16, u32, (usize, usize));

/// Whether two stretches of memory, from a start to an end, share a byte.
fn share(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

impl PendingClear {
    /// mac (`VICTORY_METAL_CLEAR_CENSUS=1`, log only): its target and value.
    fn census(&self) -> crate::metal::clear_census::Target {
        crate::metal::clear_census::Target {
            depth: self.depth,
            format: self.tex.format,
            view: self.view_format,
            size: self.size,
            samples: self.tex.samples,
            usage: self.tex.usage,
            lazy: crate::metal::texture::would_promote(&self.tex),
            pooled: self.tex.in_pool(),
            level: self.a.level,
            slices: (self.a.slice, self.slice_count),
            color: self.color,
            deep: (self.dval, self.sval, self.flags),
        }
    }

    /// Whether it clears any of these `slices` slices of `t` from `slice`.
    fn meets(&self, t: &Arc<MetalTexture>, level: u16, slice: u16, slices: u32) -> bool {
        let (from, own) = (u32::from(slice), u32::from(self.a.slice));
        Arc::ptr_eq(t, &self.tex) && level == self.a.level && from < own + self.slice_count && own < from + slices
    }

    /// Whether the clear may wait past a pass that draws to `drawn`
    /// ([`clear_past_pass`]): no barrier since, and nothing of what it clears
    /// among what the pass draws to, nor in its memory.
    fn may_wait_past(&self, drawn: &[Drawn]) -> bool {
        !self.barrier
            && drawn.iter().all(|(t, level, slice, slices, memory)| {
                if Arc::ptr_eq(t, &self.tex) { !self.meets(t, *level, *slice, *slices) } else { !share(*memory, self.memory) }
            })
    }
}

// SAFETY: `resource` is only used for pointer identity comparison, never dereferenced.
unsafe impl Send for PendingClear {}

/// One list's recording.
#[derive(Default)]
pub(crate) struct Recording {
    /// Segments closed before the current one (cut at waits), in order.
    done: Vec<Arc<Segment>>,
    current: Segment,
    /// The root views the last [`Recording::arguments`] put in its bytes.
    arg_fixes: ArgFixes,
    pipeline: usize,
    /// Graphics (0) and compute (1) root arguments.
    roots: [Vec<Root>; 2],
    /// The view and sampler heaps.
    heaps: [usize; 2],
    /// Cached `(start, end, step, twin)` for bound `[view, sampler]` heaps.
    heap_spans: [Option<(u64, u64, u64, &'static crate::descriptor::metal::MetalHeap)>; 2],
    /// Reusable scratch buffers for `arguments_into` (avoiding per-draw/dispatch Vec allocs).
    arg_buf: Vec<u8>,
    stage_args: Vec<(RenderStage, Vec<u8>, ArgFixes)>,
    colors: Vec<Option<RtvRecord>>,
    depth: Option<RtvRecord>,
    viewports: Vec<[f32; 6]>,
    scissors: Vec<[u32; 4]>,
    topology: u32,
    blend: [f32; 4],
    stencil: u32,
    index: Option<(u64, u32, u32)>,
    pass: Option<PassKey>,
    /// Thread counts of the dispatch being bound (`DispatchX` counted in threads).
    thread_counts: [u32; 3],
    /// The title's vertex buffers by slot (pipelines with input layouts).
    vertex: [Option<VertexView>; 16],
    /// Depth/stencil textures used in the current segment (keyed by `Arc::as_ptr`).
    twin_uses: std::collections::HashMap<usize, TwinUse>,
    /// Depth/stencil table descriptors discovered in `arguments()` for the current call.
    pending_twin_uses: Vec<(Arc<MetalTexture>, bool)>,
    /// mac (`VICTORY_MIRROR_PUT_OFF=1`): slots were put off since the last
    /// Close, which then tries to make them ([`close`]).
    put_off_any: bool,
    /// `VICTORY_TEXTURE_BACK` textures written in the current segment, downloaded on segment close.
    texback_targets: Vec<crate::texback::MetalTarget>,
    /// Deferred full-target RTV/DSV clears merged into the next matching render pass.
    pending_clears: Vec<PendingClear>,
    /// Render state already emitted in the open pass (reset when a pass opens/ends).
    pass_rpipe: Option<(Handle, Handle)>,
    pass_raster: Option<(u64, u64, u64, [u32; 3], u64)>,
    pass_vp_dirty: bool,
    pass_sc_dirty: bool,
    pass_blend_dirty: bool,
    pass_sref_dirty: bool,
    /// Bitmask of vertex buffer slots already emitted in the open render pass.
    pass_vb_valid: u32,
    /// Epoch-validated per-segment wrap & root-view translation caches (cleared
    /// on segment close or `move_epoch` change so every hit is already pinned
    /// in `self.current.pins`).
    cache_epoch: u64,
    wrap_cache: [Option<(u64, u64, crate::metal::memory::Place)>; 8],
    wrap_cache_next: usize,
    root_cache: [Option<(u64, crate::metal::memory::Place)>; 16],
    root_cache_next: usize,
    /// `VICTORY_METAL_WAVE_DRY_RUN=1` (log only): the compute waves a planner
    /// would form ([`Recording::wave_dry_dispatch`]).
    wave_dry: crate::metal::barrier_stats::DryRun,
    /// `VICTORY_METAL_FENCE_DEPS=check` (log only): the list's runs of
    /// compute dispatches between passes (`crate::metal::fence_deps`).
    fence_runs: crate::metal::fence_deps::Runs,
    /// `VICTORY_METAL_FENCE_DEPS=causes` (log only): what stands between the
    /// list's passes and its dispatches (`crate::metal::fence_causes`).
    fence_causes: crate::metal::fence_causes::Causes,
    /// mac (`VICTORY_LIGHT_SETS`, log only): the chain of the light's dispatches under way.
    light: super::light_sets::Chain,
    /// mac (`VICTORY_CHAIN_PLACES`, log only): the list's dispatches, place by place, in a frame that is read.
    chain_places: super::chain_places::Places,
    /// mac (`VICTORY_ARGS_LEAN`): a call's constants and its root views' places, kept between calls
    /// (taken for the call and given back); and a draw's heap handles while the heaps bound are the same.
    lean_values: Vec<u32>,
    lean_places: Vec<(u64, Option<crate::metal::memory::Place>)>,
    lean_heaps: Option<(Handle, Handle)>,
    /// mac (`VICTORY_ARGS_PLAN`, [`plan`]): how this list makes its arguments, taken at its start; the
    /// calls it made by the plan; and the slots of the view heap and of the sampler heap a call found changed.
    plan_now: plan::Now,
    planned: u32,
    plan_changed: [Vec<(u32, u64)>; 2],
    /// mac (`VICTORY_METAL_CLEAR_PAST_BARRIER=1`): a barrier with no
    /// resource is owed. The clears pending were recorded before it and are
    /// not emitted yet; nothing was recorded since. The next pass takes
    /// those of its targets as its load action and the barrier goes before
    /// it; any other work emits them, then the barrier, as without the
    /// switch ([`Recording::settle_owed`]).
    clears_owed: bool,
    /// mac (`VICTORY_METAL_CLEAR_PAST_PASS=1`): whether this list's clears
    /// wait past other passes, the same from its first command to its last
    /// ([`Recording::clears_past_passes`]).
    past_pass: Option<bool>,
    /// mac (`VICTORY_METAL_RECT_VERTEX=1`): whether this list's rectangle lists
    /// are drawn by their vertex programs ([`Recording::rects_by_vertices`]),
    /// and whether the draw being bound is.
    rect_vertex: Option<bool>,
    rect_draw: bool,
    /// mac (`VICTORY_METAL_PULL_LEAN` with `VICTORY_METAL_AB=lean`): whether
    /// this list's pulled draws take their pipelines' lean variants
    /// ([`Recording::lean_pulls`]).
    lean_pulls: Option<bool>,
    /// mac (`crate::slow_frame`, with `VICTORY_METAL_FRAME_THREAD=1`): when
    /// the list was Reset, for its time by the clock at its Close.
    reset_at: Option<std::time::Instant>,
    /// mac (`VICTORY_METAL_CORE_WAIT=1`): the thread's processor time (ns)
    /// at the Reset, for its processor time inside the list at its Close.
    reset_cpu: Option<u64>,
    /// mac (`VICTORY_HOLE_LISTS=1`): the list's Reset, by the clock and in
    /// its thread's processor time.
    began: Option<crate::metal::hole_lists::Began>,
    /// Tests: the switch for this recording alone.
    #[cfg(test)]
    past_barrier_test: Option<bool>,
}

/// mac: `VICTORY_METAL_CLEAR_PAST_BARRIER=1` (off by default; R2 of the
/// 16 December GPU plan): a barrier with no resource no longer flushes the
/// deferred full-target clears into passes of their own. They wait for the
/// next render pass, which takes those of its targets as its load action
/// (the barrier is recorded before it); any other work first.
///
/// Why the order holds: nothing is recorded between the clears and the
/// barrier they cross (the barrier is owed, [`Recording::clears_owed`]).
/// A pass that draws to a cleared target clears it at its load, after the
/// barrier, as a clear recorded after the barrier would. The clears it
/// does not take are emitted before the barrier, then the barrier, then
/// the pass. A dispatch, copy, unordered clear, sync, wait or the close
/// (all end the open pass first: [`Recording::end_pass`]) emit them all and
/// then the barrier: what the call without the switch records, one step
/// later. A barrier with resources does the same first; another barrier
/// with none keeps them. A barrier that syncs a depth twin flushes them as
/// before, and so does a barrier that names a cleared resource (for it).
fn clear_past_barrier() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_METAL_CLEAR_PAST_BARRIER");
        if on {
            tracing::info!(
                "VICTORY_METAL_CLEAR_PAST_BARRIER=1: a barrier with no resource keeps deferred clears for their pass \
                 (\"metal clear flushes\" with VICTORY_METAL_GPU_TIMES: kept past a barrier, past_barrier)"
            );
        }
        on
    })
}

/// How `VICTORY_METAL_CLEAR_PAST_PASS` is set ([`clear_past_pass`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PastPass {
    Off,
    On,
    /// On in every other [`HALF_FRAMES`] frames (`VICTORY_METAL_AB=clearpass`).
    Halves,
}

/// Frames a half of a run with `VICTORY_METAL_AB=clearpass` lasts at a time.
const HALF_FRAMES: u64 = crate::frame::HALF_FRAMES;

/// Whether frame `frame` is of half B, the one with the switch.
pub(crate) fn half_b(frame: u64) -> bool {
    crate::frame::half_b(frame)
}

/// Whether the halves of this run differ by `VICTORY_METAL_RECT_VERTEX`
/// (`VICTORY_METAL_AB=rects`).
fn rect_halves() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var("VICTORY_METAL_AB").is_ok_and(|ab| ab.trim() == "rects");
        if asked && !crate::mac_switches::rect_vertex() {
            tracing::warn!("VICTORY_METAL_AB=rects does nothing: its switch (VICTORY_METAL_RECT_VERTEX=1) is off");
        }
        asked && crate::mac_switches::rect_vertex()
    })
}

/// Whether the halves of this run differ by [`clear_past_pass`].
pub(crate) fn clear_halves() -> bool {
    clear_past_pass() == PastPass::Halves
}

/// Of the frames from `from` up to `to`, those of halves A and B.
pub(crate) fn frames_by_half(from: u64, to: u64) -> [u64; 2] {
    let b = |frame: u64| frame / (2 * HALF_FRAMES) * HALF_FRAMES + (frame % (2 * HALF_FRAMES)).saturating_sub(HALF_FRAMES);
    let in_b = b(to).saturating_sub(b(from));
    [to.saturating_sub(from) - in_b, in_b]
}

/// The setting for the switch and `VICTORY_METAL_AB`.
fn past_pass_rule(on: bool, ab: Option<&str>) -> PastPass {
    match (on, ab.map(str::trim)) {
        (false, _) => PastPass::Off,
        (true, Some("clearpass")) => PastPass::Halves,
        (true, _) => PastPass::On,
    }
}

/// mac: `VICTORY_METAL_CLEAR_PAST_PASS=1` (off by default; T2 of the
/// 16 December tile review): a pass that does not draw to a cleared target
/// no longer flushes its deferred clear into a pass of its own, if no
/// barrier was recorded since the clear. It waits on for its own pass.
///
/// Why the order holds: without a barrier the target is still in the state
/// of one, so that nothing but a pass drawing to it may touch it, and that
/// pass takes the clear as its load action; the pass between and the clear
/// do not depend on each other. A pass that draws to any of what it clears,
/// or to another texture in its memory, flushes it as before, and so does
/// all other work. Two clears of some of the same slices do not wait either:
/// their order would be lost to the pass that takes one of them. A title that reads a target with no barrier (no D3D12
/// program may) would read what it held before the clear.
///
/// With `VICTORY_METAL_AB=clearpass` a list has it or not by the frame its
/// recording began in ([`HALF_FRAMES`]), and its passes say which half they
/// are of for the bridge's "ab clearpass" line
/// (`crate::metal::stream::Stream::PASS_HALF_B_BIT`).
fn clear_past_pass() -> PastPass {
    static HOW: std::sync::OnceLock<PastPass> = std::sync::OnceLock::new();
    *HOW.get_or_init(|| {
        let ab = std::env::var("VICTORY_METAL_AB").ok();
        let how = past_pass_rule(crate::switch::on("VICTORY_METAL_CLEAR_PAST_PASS"), ab.as_deref());
        if how != PastPass::Off {
            tracing::info!(
                ?how,
                "VICTORY_METAL_CLEAR_PAST_PASS=1: a deferred clear with no barrier since waits past passes to other targets \
                 (\"metal clear flushes\" with VICTORY_METAL_GPU_TIMES: other_pass, kept past another pass)"
            );
        } else if ab.is_some_and(|ab| ab.trim() == "clearpass") {
            tracing::warn!("VICTORY_METAL_AB=clearpass does nothing: its switch (VICTORY_METAL_CLEAR_PAST_PASS=1) is off");
        }
        how
    })
}

/// mac (`VICTORY_METAL_BLEND_ONES=1`, off by default): a new or reset list's
/// blend factor is ones, as D3D12's, until the title sets one; without it,
/// zeros (`derive(Default)`). From the WinMac port's #234 (GPL-3.0).
fn blend_ones() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_METAL_BLEND_ONES");
        if on {
            tracing::info!("VICTORY_METAL_BLEND_ONES=1: a list's blend factor is ones until the title sets one");
        }
        on
    })
}

/// The blend factor a new or reset list starts with ([`blend_ones`]).
fn first_blend(ones: bool) -> [f32; 4] {
    if ones { [1.0; 4] } else { [0.0; 4] }
}

impl Recording {
    /// A new or reset list's recording: `Default`, but for the blend factor
    /// with `VICTORY_METAL_BLEND_ONES=1`.
    fn new_list() -> Recording {
        Recording { blend: first_blend(blend_ones()), plan_now: plan::now(), ..Recording::default() }
    }
}

/// Root views by what went wrong (no wrap holds the address, its wrap ends
/// before the view's range does, a null view), and the shaders of the
/// first few: what the GPU would fault on (a root view has no bounds).
static ROOT_VIEW_MISSES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn root_view_note(hash: &str, why: usize, address: u64, len: u64, left: u64) {
    if ROOT_VIEW_MISSES[why].fetch_add(1, Ordering::Relaxed) < 8 {
        let what = ["no wrap holds it", "its wrap ends first", "null"][why];
        tracing::warn!(hash, address = format_args!("{address:#x}"), len, left, "metal: a root view {what}");
    }
}

/// Runs `f` with list `this`'s recording for state-only methods (never calls
/// `memory::translate`, so skips `collecting_into` and timing overhead).
#[inline]
fn with_state(this: This, f: impl FnOnce(&mut Recording)) {
    // SAFETY: called from the list's own methods.
    let list = unsafe { &*this.cast::<List>() };
    let mut r = list.metal.lock().unwrap_or_else(|e| e.into_inner());
    let r = r.get_or_insert_with(Recording::new_list);
    r.mark_half();
    f(&mut *r);
}

/// Runs `f` with list `this`'s recording for command methods that may resolve
/// title memory, pinning wraps directly into the current segment's `Pins`.
fn with(this: This, f: impl FnOnce(&mut Recording)) {
    // SAFETY: called from the list's own methods.
    let list = unsafe { &*this.cast::<List>() };
    let mut r = list.metal.lock().unwrap_or_else(|e| e.into_inner());
    let r = r.get_or_insert_with(Recording::new_list);
    r.mark_half();
    let epoch = crate::metal::memory::move_epoch();
    if r.current.move_epoch == 0 {
        r.current.move_epoch = epoch;
        r.cache_epoch = epoch;
    } else if r.cache_epoch != epoch {
        r.wrap_cache = [None; 8];
        r.root_cache = [None; 16];
        r.cache_epoch = epoch;
    }
    // Pin directly into `r.current.pins` so wraps already pinned by this
    // segment never touch `PIN_STATE` again.
    let mut pins = std::mem::take(&mut r.current.pins);
    crate::metal::memory::collecting_into(&mut pins, || f(&mut *r));
    r.current.pins = pins;
}

/// The list's segments to submit: those it closed, in order.
/// mac (`VICTORY_LIGHT_SETS`, log only): the list's pieces of sampled
/// frames, taken for the submission (`crate::metal::queue::execute`).
pub(crate) fn light_log(this: This) -> Option<super::light_sets::Log> {
    // SAFETY: the queue passes lists the title submits.
    let list = unsafe { &*this.cast::<List>() };
    let mut r = list.metal.lock().unwrap_or_else(|e| e.into_inner());
    r.as_mut().and_then(|r| r.light.take_log())
}

/// mac (`VICTORY_FRAME_SEAM`, log only): what the list holds for the seam of
/// two frames, for the submission.
pub(crate) fn seam_log(this: This) -> Option<super::frame_seam::Log> {
    // SAFETY: the queue passes lists the title submits.
    let list = unsafe { &*this.cast::<List>() };
    let r = list.metal.lock().unwrap_or_else(|e| e.into_inner());
    r.as_ref().and_then(|r| r.light.seam.log())
}

/// mac (`VICTORY_CHAIN_PLACES`, log only): the list's dispatches as they were
/// read, for the submission.
pub(crate) fn places_log(this: This) -> Option<Arc<super::chain_places::Log>> {
    // SAFETY: the queue passes lists the title submits.
    let list = unsafe { &*this.cast::<List>() };
    let r = list.metal.lock().unwrap_or_else(|e| e.into_inner());
    r.as_ref().and_then(|r| r.chain_places.log())
}

pub(crate) fn segments(this: This) -> Vec<Arc<Segment>> {
    // SAFETY: the queue passes lists the title submits.
    let list = unsafe { &*this.cast::<List>() };
    let r = list.metal.lock().unwrap_or_else(|e| e.into_inner());
    r.as_ref().map(|r| r.done.clone()).unwrap_or_default()
}

/// mac (`VICTORY_METAL_UPSCALER=metalfx`): an upscaling the title asks of
/// its upscaler, to be run by the library's own in its place: the title's
/// textures (`exposure` null: none) and the constants the library reads
/// (20 dwords: render width and height, output width and height, jitter x
/// and y, motion-vector scale x and y as float bits, flags (1 HDR, 2 depth
/// inverted, 4 exposure found by the upscaler, 8 reset, 16 motion vectors of
/// the output's size), pre-exposure and sharpening as float bits, the
/// context's number, the largest render and output sizes; then, for what
/// follows the upscaler, the camera's near and far planes, its vertical
/// field of view and the frame's time in milliseconds as float bits, as the
/// title gives them).
pub(crate) struct Upscale {
    pub(crate) color: This,
    pub(crate) depth: This,
    pub(crate) motion: This,
    pub(crate) exposure: This,
    pub(crate) output: This,
    pub(crate) constants: [u32; 20],
}

/// Records `asked` in list `this` where it stands. Gives each texture's
/// Metal format, width and height (colour, depth, motion vectors, exposure,
/// output; zeros for none), or why nothing was recorded.
pub(crate) fn upscale(this: This, asked: &Upscale) -> Result<[[u64; 3]; 5], &'static str> {
    if this.is_null() {
        return Err("the upscaling names no list");
    }
    if crate::metal::metal().is_none() {
        return Err("there is no Metal backend");
    }
    let mut done = Err("the list has no recording");
    with(this, |r| done = r.upscale(asked));
    // mac (`VICTORY_WIRE_OVERLAY`): a segment that ends with an upscale the wires are drawn after is closed
    // here, outside `with`: that has put what the segment pinned back into it by now (closed inside, the
    // segment would go without its pins, which would then lie in the next one).
    with_state(this, |r| {
        if r.current.wire_replay.is_some() {
            r.close_with(Vec::new());
        }
    });
    done
}

impl Recording {
    fn upscale(&mut self, asked: &Upscale) -> Result<[[u64; 3]; 5], &'static str> {
        use crate::metal::texture::{DEPTH, kind, texture};
        let given = [asked.color, asked.depth, asked.motion, asked.exposure, asked.output];
        let missing = [
            "its colour is no Metal texture",
            "its depth is no Metal texture",
            "its motion vectors are no Metal texture",
            "its exposure is no Metal texture",
            "its output is no Metal texture",
        ];
        let mut textures: [Option<Arc<MetalTexture>>; 5] = Default::default();
        let mut handles = [0; 5];
        let mut said = [[0u64; 3]; 5];
        for (i, &resource) in given.iter().enumerate() {
            if resource.is_null() {
                if i == 3 {
                    continue;
                }
                return Err(missing[i]);
            }
            let t = texture(resource).ok_or(missing[i])?;
            if t.kind != kind::TWO && t.kind != kind::TWO_ARRAY {
                return Err("one of its textures is not a 2D texture");
            }
            let view = t
                .view((t.format, kind::TWO, 0, 1, 0, 1, 0))
                .ok_or("one of its textures has no 2D view of its first level")?;
            handles[i] = view.handle;
            said[i] = [t.format, u64::from(t.width), u64::from(t.height)];
            textures[i] = Some(t);
        }
        self.flush_pending_clears(ClearWhy::Dispatch);
        self.end_pass();
        // The depth side of a depth texture is the one read, as a shader
        // view's is; the output is written.
        for (i, t) in textures.iter().enumerate() {
            if let Some(t) = t {
                self.use_depth_twin(t, DEPTH, i == 4);
            }
        }
        let bytes: Vec<u8> = asked.constants.iter().flat_map(|w| w.to_le_bytes()).collect();
        // mac (`VICTORY_FRAME_SEAM`, log only; one load without it): the frame's end begins here.
        self.light.seam.upscaled(&[asked.color, asked.depth, asked.motion, asked.exposure].map(|t| t as usize as u64), asked.output as usize as u64);
        self.current.stream.upscale(handles, &bytes);
        // mac (`VICTORY_WIRE_OVERLAY`): the wires kept so far are drawn over the output right after this
        // upscale, in submission order (`metal::queue`), so before any pass recorded after it in this
        // list: the segment ends here (closed by the caller, once this call's pins are back in it). Only
        // with a plain 2D depth texture a shader may read and an output a shader may read and write.
        let wire_replay = crate::metal::wire_overlay::on()
            && textures[1].as_ref().is_some_and(|d| d.kind == kind::TWO && d.usage & 1 != 0 && d.resource_id != 0)
            && textures[4].as_ref().is_some_and(|o| o.usage & 3 == 3);
        if wire_replay && let Some(d) = &textures[1] {
            let c = &asked.constants;
            self.current.wire_replay = Some(crate::metal::wire_overlay::Target {
                dst: handles[4],
                depth_resource_id: d.resource_id,
                input: [c[0], c[1]],
                output: [c[2], c[3]],
                jitter: [f32::from_bits(c[4]), f32::from_bits(c[5])],
                reversed: c[8] & 2 != 0,
                near: f32::from_bits(c[16]),
            });
        }
        self.current.keep.extend(textures.into_iter().flatten());
        Ok(said)
    }
}

impl Recording {
    fn reset_pass_state(&mut self) {
        self.pass_rpipe = None;
        self.pass_raster = None;
        self.pass_vp_dirty = true;
        self.pass_sc_dirty = true;
        self.pass_blend_dirty = true;
        self.pass_sref_dirty = true;
        self.pass_vb_valid = 0;
    }

    fn translate_cached(&mut self, va: u64, len: u64) -> Option<crate::metal::memory::Place> {
        if va != 0
            && let Some(end_need) = va.checked_add(len.max(1))
        {
            for entry in &self.wrap_cache {
                if let Some((start, end, base)) = *entry
                    && va >= start
                    && end_need <= end
                {
                    let d = va - start;
                    return Some(crate::metal::memory::Place {
                        handle: base.handle,
                        offset: base.offset + d,
                        wrap_offset: d,
                        gpu: base.gpu + d,
                        left: (end - va) as usize,
                        id: base.id,
                        wrap_id: base.wrap_id,
                    });
                }
            }
        }
        let (p, is_single) = crate::metal::memory::translate_checked(va, len)?;
        if is_single && va != 0 && (p.left as u64) >= len && p.offset >= p.wrap_offset && p.gpu >= p.wrap_offset {
            let start = va - p.wrap_offset;
            let end = va + p.left as u64;
            let base = crate::metal::memory::Place {
                handle: p.handle,
                offset: p.offset - p.wrap_offset,
                wrap_offset: 0,
                gpu: p.gpu - p.wrap_offset,
                left: (end - start) as usize,
                id: p.id,
                wrap_id: p.wrap_id,
            };
            let slot = self.wrap_cache_next & 7;
            self.wrap_cache[slot] = Some((start, end, base));
            self.wrap_cache_next = self.wrap_cache_next.wrapping_add(1);
        }
        Some(p)
    }

    fn translate_root_view_cached(&mut self, va: u64) -> Option<crate::metal::memory::Place> {
        if va == 0 {
            return None;
        }
        for entry in &self.root_cache {
            if let Some((cached_va, place)) = *entry
                && cached_va == va
            {
                return Some(place);
            }
        }
        let p = crate::metal::memory::translate_root_view(va)?;
        let slot = self.root_cache_next & 15;
        self.root_cache[slot] = Some((va, p));
        self.root_cache_next = self.root_cache_next.wrapping_add(1);
        Some(p)
    }

    /// Log only (`crate::barrier_classes`): a call with groups is about to
    /// be recorded as a barrier for everything; what it meets is counted,
    /// and its class noted for the barrier's word.
    fn barrier_groups_seen(&mut self, call: &crate::barrier_classes::Call) {
        let pass_open = self.pass.is_some();
        let own_target = pass_open
            && call.named.iter().any(|&res| {
                let handle = crate::metal::texture::texture(res).map(|t| t.handle);
                let is = |r: This| r == res || (handle.is_some() && crate::metal::texture::texture(r).map(|t| t.handle) == handle);
                self.colors.iter().flatten().any(|c| is(c.resource)) || self.depth.is_some_and(|d| is(d.resource))
            });
        let clears = self.pending_clears.len() as u64;
        let unnamed = self.pending_clears.iter().filter(|c| !call.named.contains(&c.resource)).count() as u64;
        crate::barrier_classes::note(call, pass_open, own_target, clears, unnamed);
        self.current.stream.barrier_class(call.class);
    }

    /// A barrier the title records: `global` (for no resource, or one that
    /// must be: aliasing, a depth twin sync), `need` (else for the resources
    /// `touched`), `syncs` (depth twins to bring up to date after it).
    fn barrier_recorded(
        &mut self,
        global_barrier: bool,
        need_barrier: bool,
        touched: &[This],
        syncs: Vec<(Arc<MetalTexture>, bool)>,
    ) {
        // mac (`VICTORY_CHAIN_PLACES`, log only): whose the next barrier is.
        self.chain_places.title_barrier();
        for c in &mut self.pending_clears {
            c.barrier = true;
        }
        if global_barrier && syncs.is_empty() && !self.pending_clears.is_empty() && self.clears_past_barriers() {
            // VICTORY_METAL_CLEAR_PAST_BARRIER: those of resources it names
            // as before; the others wait for their pass, the barrier owed.
            for &res in touched {
                self.flush_clears_for(res, ClearWhy::ResourceBarrier);
            }
            self.end_pass_only();
            if !self.pending_clears.is_empty() {
                if !self.clears_owed {
                    crate::metal::clear_stats::kept(self.pending_clears.len() as u64);
                }
                self.clears_owed = true;
                return;
            }
        }
        if !global_barrier {
            self.settle_owed();
        }
        if global_barrier {
            self.flush_pending_clears(ClearWhy::GlobalBarrier);
            self.end_pass();
        } else {
            let hits_target = self.pass.is_some()
                && touched.iter().any(|&res| {
                    let direct = self.colors.iter().flatten().any(|c| c.resource == res)
                        || self.depth.is_some_and(|d| d.resource == res);
                    if direct {
                        return true;
                    }
                    let Some(th) = crate::metal::texture::texture(res).map(|t| t.handle) else {
                        return false;
                    };
                    self.colors
                        .iter()
                        .flatten()
                        .any(|c| crate::metal::texture::texture(c.resource).is_some_and(|t| t.handle == th))
                        || self.depth.is_some_and(|d| {
                            crate::metal::texture::texture(d.resource).is_some_and(|t| t.handle == th)
                        })
                });
            for &res in touched {
                self.flush_clears_for(res, ClearWhy::ResourceBarrier);
            }
            if hits_target {
                self.end_pass();
            }
        }
        if need_barrier {
            self.current.stream.barrier();
        }
        for (t, to_depth) in syncs {
            let side = if to_depth { crate::metal::texture::DEPTH } else { crate::metal::texture::TWIN };
            self.use_depth_twin(&t, side, !to_depth);
        }
    }

    /// The title's clear of render target view `record` to `colour`, of
    /// `rects` (none: all of it). A full clear waits for the next render
    /// pass ([`Recording::pending_clears`]).
    fn clear_target(&mut self, record: &RtvRecord, colour: [f32; 4], rects: &[super::Rect]) {
        self.end_pass();
        if let Some((a, t, size, slice_count, view_format)) = attachment(record, false) {
            // mac (`VICTORY_METAL_R8_ATOMICS`): what the title's 8 bits would hold.
            let colour = if t.wide_r8() { crate::metal::wide_r8::clear_colour(colour) } else { colour };
            self.fence_clear(record.resource);
            let full_clear = rects.is_empty()
                || (rects.len() == 1
                    && rects[0].left <= 0
                    && rects[0].top <= 0
                    && rects[0].right >= size.0 as i32
                    && rects[0].bottom >= size.1 as i32);
            let first = a.slice;
            // mac: a target made without shader write is promoted for it
            // (`VICTORY_METAL_RT_LAZY_USAGE`).
            let t = if !full_clear && format::shader_writable(view_format) {
                crate::metal::texture::with_shader_write(t)
            } else {
                t
            };
            if !full_clear && format::shader_writable(view_format) && t.usage & 2 != 0 {
                self.flush_clears_for(record.resource, ClearWhy::PartialClear);
                let kind = if slice_count > 1 && t.kind != crate::metal::texture::kind::THREE {
                    crate::metal::texture::kind::TWO_ARRAY
                } else if t.kind == crate::metal::texture::kind::THREE {
                    crate::metal::texture::kind::THREE
                } else {
                    crate::metal::texture::kind::TWO
                };
                let (v_slice, v_slices) = if kind == crate::metal::texture::kind::THREE { (0, 1) } else { (u32::from(first), slice_count) };
                if let Some(v) = t.view((view_format, kind, u32::from(a.level), 1, v_slice, v_slices, 0)) {
                    let base = match kind {
                        crate::metal::texture::kind::TWO_ARRAY => 4,
                        crate::metal::texture::kind::THREE => 7,
                        _ => 1,
                    };
                    let vals = colour.map(f32::to_bits);
                    for rc in rects {
                        let x0 = rc.left.max(0) as u32;
                        let y0 = rc.top.max(0) as u32;
                        let x1 = (rc.right.max(0) as u32).min(size.0);
                        let y1 = (rc.bottom.max(0) as u32).min(size.1);
                        if x1 > x0 && y1 > y0 {
                            self.current.stream.clear_uav(
                                base,
                                v.handle,
                                u64::from(x0) | (u64::from(y0) << 32),
                                u64::from(x1 - x0) | (u64::from(y1 - y0) << 32),
                                u64::from(slice_count),
                                vals,
                            );
                        }
                    }
                    self.current.keep.push(t);
                    return;
                }
            }
            self.flush_kept_beside(record.resource, &a, &t, slice_count);
            let memory = self.clear_memory(record.resource);
            // Defer full-target clear so the next render pass can merge it into MTLLoadActionClear.
            self.pending_clears.retain(|c| {
                !(!c.depth && c.a.texture == a.texture && c.a.level == a.level && c.a.slice == a.slice && c.slice_count == slice_count)
            });
            self.pending_clears.push(PendingClear {
                resource: record.resource,
                a,
                tex: t,
                size,
                slice_count,
                view_format,
                depth: false,
                flags: 0,
                color: colour,
                dval: 1.0,
                sval: 0,
                barrier: false,
                past_pass: false,
                memory,
            });
        }
    }

    /// Ends the open pass, if any; first the barrier owed and the clears
    /// before it ([`Recording::settle_owed`]).
    fn end_pass(&mut self) {
        self.settle_owed();
        self.end_pass_only();
    }

    /// `VICTORY_METAL_CLEAR_PAST_BARRIER=1`: whether a barrier with no
    /// resource keeps the clears pending.
    fn clears_past_barriers(&self) -> bool {
        #[cfg(test)]
        if let Some(on) = self.past_barrier_test {
            return on;
        }
        clear_past_barrier()
    }

    /// `VICTORY_METAL_CLEAR_PAST_PASS=1`: whether this list's clears wait
    /// past passes to other targets. Decided once a list: by the frame now,
    /// where the halves of a run differ by it.
    fn clears_past_passes(&mut self) -> bool {
        *self.past_pass.get_or_insert_with(|| match clear_past_pass() {
            PastPass::Off => false,
            PastPass::On => true,
            PastPass::Halves => half_b(crate::frame::current()),
        })
    }

    /// Where title texture `resource` is in title memory, for what its clears
    /// wait past; nowhere without [`clear_past_pass`].
    fn clear_memory(&mut self, resource: This) -> (usize, usize) {
        if self.clears_past_passes() { crate::resource::texture_span(resource).unwrap_or((0, 0)) } else { (0, 0) }
    }

    /// The half of the run this list is of, for what is counted by halves
    /// (without `VICTORY_METAL_AB=clearpass`: A without the switch, B with).
    fn half(&mut self) -> usize {
        usize::from(self.clears_past_passes())
    }

    /// `VICTORY_METAL_RECT_VERTEX=1`: whether this list's rectangle lists are
    /// drawn by their vertex programs. Decided once a list, with
    /// `VICTORY_METAL_AB=rects` by the frame now.
    fn rects_by_vertices(&mut self) -> bool {
        *self
            .rect_vertex
            .get_or_insert_with(|| crate::mac_switches::rect_vertex() && (!rect_halves() || half_b(crate::frame::current())))
    }

    /// `VICTORY_METAL_PULL_LEAN` with `VICTORY_METAL_AB=lean`: whether this
    /// list's pulled draws take the lean variants. Decided once a list, by
    /// the frame now, as [`Recording::rects_by_vertices`]: a draw's compute
    /// form, vertex and render pipeline are of one variant either way.
    fn lean_pulls(&mut self) -> bool {
        *self.lean_pulls.get_or_insert_with(|| half_b(crate::frame::current()))
    }

    /// With `VICTORY_METAL_AB=clearpass`, `=rects` or `=lean`, has the passes
    /// recorded from here on say their half.
    #[inline]
    fn mark_half(&mut self) {
        if clear_past_pass() == PastPass::Halves {
            let b = self.clears_past_passes();
            self.current.stream.set_half_b(b);
        } else if rect_halves() {
            let b = self.rects_by_vertices();
            self.current.stream.set_half_b(b);
        } else if crate::pipeline::pull_lean_halves() {
            let b = self.lean_pulls();
            self.current.stream.set_half_b(b);
        }
    }

    /// The barrier owed ([`Recording::clears_owed`]): the clears pending,
    /// which were recorded before it, then the barrier.
    fn settle_owed(&mut self) {
        if !std::mem::take(&mut self.clears_owed) {
            return;
        }
        self.end_pass_only();
        let pending = std::mem::take(&mut self.pending_clears);
        if !pending.is_empty() {
            self.emit_clears(pending, ClearWhy::PastBarrier);
        }
        self.current.stream.barrier();
    }

    /// Ends the open pass, if any, and nothing else.
    fn end_pass_only(&mut self) {
        if self.pass.take().is_some() {
            self.current.stream.end_pass();
            self.reset_pass_state();
        }
    }

    /// `VICTORY_METAL_WAVE_DRY_RUN=1` (log only, `crate::metal::barrier_stats`;
    /// nothing recorded changes): the buffers and textures a compute dispatch
    /// of `p` reads and writes, given to the dry run of compute waves before
    /// the dispatch is recorded (its arguments are made: the table slots it
    /// reads are current). As the other fork's planner reads them
    /// (`collect_compute_access` there), without its barriers held back for
    /// the resources they name:
    /// - `indirect` (title address, bytes: an indirect dispatch's records
    ///   and count) and root views: read or written at their GPU addresses;
    /// - table ranges of one descriptor: what the slot names now, a buffer
    ///   view by GPU address and bytes, a texture view by its title resource
    ///   (any view of a texture is that texture), a null view nothing;
    /// - table ranges the program indexes, the heap indexed at will, title
    ///   memory through the page table, view marks, and anything not found:
    ///   any buffer or any texture, as it reads or writes them.
    ///
    /// Guessed, for the cautious count alone: a program that binds the page
    /// bitmap writes any buffer (this translator binds it whenever a program
    /// reads title memory, and does not say whether it writes), one with
    /// root views of the host's and none of the title's reads or writes any
    /// buffer, and a null root view is any buffer.
    fn wave_dry_dispatch(&mut self, p: &crate::pipeline::metal::MetalPipeline, indirect: &[(u64, u64)]) {
        use crate::descriptor::metal::SlotResource;
        use crate::metal::barrier_stats::{BUF_R, BUF_W, TEX_R, TEX_W, cause};
        use victory_shader::ResourceType;
        // mac (`VICTORY_METAL_FENCE_DEPS=check`, log only): the same accesses, for the count by runs.
        let by_runs = crate::metal::fence_deps::check();
        let dry = crate::metal::barrier_stats::wave_dry();
        if !dry && !by_runs {
            return;
        }
        let collecting = by_runs.then(std::time::Instant::now);
        let gap = self.current.stream.dry_gap();
        let mut acc = std::mem::take(&mut self.wave_dry.scratch);
        acc.clear();
        for &(va, len) in indirect {
            match self.translate_cached(va, len) {
                Some(place) => acc.buf_reads.push((place.gpu, place.gpu.saturating_add(len))),
                None => {
                    acc.unknown[BUF_R] = true;
                    acc.causes |= cause::ADDRESS;
                }
            }
        }
        match p.stages.first().and_then(|(shader, _)| shader.translated()) {
            None => {
                acc.unknown = [true; 4];
                acc.causes |= cause::UNTRANSLATED;
            }
            Some(translated) => {
                let host = &translated.host;
                let host_access = host.heap
                    || host.heap_writes
                    || host.memory
                    || host.memory_writes
                    || host.view_marks
                    || !host.root_uavs.is_empty()
                    || !host.root_srvs.is_empty();
                if translated.used.is_empty() && !host_access {
                    acc.unknown = [true; 4];
                    acc.causes |= cause::NOTHING_NAMED;
                }
                if host.heap {
                    acc.unknown[BUF_R] = true;
                    acc.unknown[TEX_R] = true;
                    acc.causes |= cause::HEAP;
                }
                if host.heap_writes {
                    acc.unknown = [true; 4];
                    acc.causes |= cause::HEAP_WRITES;
                }
                if host.memory {
                    acc.unknown[BUF_R] = true;
                    acc.causes |= cause::MEMORY;
                }
                if host.view_marks {
                    acc.unknown[BUF_R] = true;
                    acc.unknown[BUF_W] = true;
                    acc.causes |= cause::VIEW_MARKS;
                }
                if host.memory_writes {
                    acc.guessed[BUF_R] = true;
                    acc.guessed[BUF_W] = true;
                }
                let (mut root_uav, mut root_srv) = (false, false);
                let mut last_slot: Option<(u8, u64, u64, u64, u64, &'static crate::descriptor::metal::MetalHeap)> = None;
                for u in &translated.used {
                    if matches!(u.kind, ResourceType::Sampler)
                        || matches!(u.root, RootType::ImmediateSampler | RootType::SamplerHeap | RootType::Constants | RootType::ResourceHeap)
                    {
                        continue;
                    }
                    let unordered = matches!(u.kind, ResourceType::Uav);
                    // Of the domain (a texture's descriptor is 8 dwords), read or written.
                    let which = |texture: bool| match (unordered, texture) {
                        (false, false) => BUF_R,
                        (true, false) => BUF_W,
                        (false, true) => TEX_R,
                        (true, true) => TEX_W,
                    };
                    let texture = u.dwords == 8;
                    match u.root {
                        RootType::Descriptor => {
                            root_uav |= unordered;
                            root_srv |= matches!(u.kind, ResourceType::Srv);
                            let address = match self.roots[1].get(usize::from(u.slot)) {
                                Some(Root::View(a)) => *a,
                                _ => 0,
                            };
                            if address == 0 {
                                acc.guessed[which(false)] = true;
                                continue;
                            }
                            // The bytes `arguments_into` gives a root view.
                            let constants = matches!(u.kind, ResourceType::Cbv);
                            let (fallback, cap): (u64, u64) = if constants { (1 << 16, 1 << 16) } else { (1 << 20, 256 << 20) };
                            let len = crate::shadow::buffer_holding(address, 1).map_or(fallback, |(start, len)| (start + len - address).clamp(4, cap));
                            match self.translate_cached(address, len) {
                                Some(place) => {
                                    let range = (place.gpu, place.gpu.saturating_add(len.min(place.left as u64).max(1)));
                                    if unordered { acc.buf_writes.push(range) } else { acc.buf_reads.push(range) }
                                }
                                None => {
                                    acc.unknown[which(false)] = true;
                                    acc.causes |= cause::ADDRESS;
                                }
                            }
                        }
                        RootType::Table if u.stride == 0 => {
                            let resolved = match last_slot {
                                Some((s, handle, start, end, step, twin)) if s == u.slot => Some((handle, start, end, step, twin)),
                                _ => {
                                    let found = self.roots[1].get(usize::from(u.slot)).and_then(|r| {
                                        let Root::Table(handle) = *r else { return None };
                                        self.heap_spans.into_iter().flatten().find(|span| handle >= span.0 && handle < span.1).map(|span| (handle, span.0, span.1, span.2, span.3))
                                    });
                                    if let Some((h, st, en, sp, tw)) = found {
                                        last_slot = Some((u.slot, h, st, en, sp, tw));
                                    }
                                    found
                                }
                            };
                            let slot = resolved.and_then(|(handle, start, end, step, twin)| {
                                let at = handle + u64::from(u.table_offset_dwords) * 4;
                                // (By its record where the slot is not made from it yet: put off, `crate::put_off`.)
                                // SAFETY: a mapped descriptor slot in title memory, as `arguments_into` takes it.
                                (at >= start && at < end && step != 0)
                                    .then(|| twin.slot_now(((at - start) / step) as u32, Some(unsafe { (at as *const [u32; 3]).read_unaligned() })).resource)
                            });
                            match slot {
                                Some(SlotResource::Null) => {}
                                Some(SlotResource::Buffer(gpu, bytes)) => {
                                    let range = (gpu, gpu.saturating_add(bytes));
                                    if unordered { acc.buf_writes.push(range) } else { acc.buf_reads.push(range) }
                                }
                                Some(SlotResource::Texture(root)) => {
                                    if unordered { acc.tex_writes.push(root) } else { acc.tex_reads.push(root) }
                                }
                                Some(SlotResource::Unknown) | None => {
                                    acc.unknown[which(texture)] = true;
                                    acc.causes |= cause::SLOT;
                                }
                            }
                        }
                        // A range the program indexes: any of its domain
                        // (a descriptor of neither size: of both).
                        RootType::Table => {
                            let buffer = u.dwords == 4 || matches!(u.kind, ResourceType::Cbv);
                            acc.causes |= cause::INDEXED_RANGE;
                            if buffer || !texture {
                                acc.unknown[which(false)] = true;
                            }
                            if texture || !buffer {
                                acc.unknown[which(true)] = true;
                            }
                        }
                        _ => {}
                    }
                }
                if !host.root_uavs.is_empty() && !root_uav {
                    acc.guessed[BUF_R] = true;
                    acc.guessed[BUF_W] = true;
                }
                if !host.root_srvs.is_empty() && !root_srv {
                    acc.guessed[BUF_R] = true;
                }
            }
        }
        if dry {
            self.wave_dry.dispatch(gap, &acc);
        }
        if let Some(began) = collecting {
            self.fence_runs.dispatch(Some((&acc, began.elapsed().as_nanos() as u64)), !self.pending_clears.is_empty(), p.handle, fence_writes_buffers(p));
        }
        self.wave_dry.scratch = acc;
    }

    /// Closes the current segment (its pass ended, its stream sealed) into
    /// `done`.
    #[cfg_attr(not(test), allow(dead_code))]
    fn close(&mut self) {
        self.close_with(Vec::new());
    }

    fn note_texback(&mut self, resource: This) {
        if !crate::texback::wanted(resource)
            || self.texback_targets.iter().any(|t| t.owner() == resource as usize && t.valid())
        {
            return;
        }
        if let Some(target) = crate::texback::MetalTarget::new(resource) {
            self.texback_targets.push(target);
        }
    }

    /// Flushes `clears` (taken off the pending ones) for `why`. Clears of
    /// one subresource each (not layered, not a 3D texture's planes), of one
    /// size and sample count, go into one render pass: up to eight colour
    /// targets and one depth-stencil target, each cleared by its load
    /// action, in place of a pass per clear. A clear of a subresource its
    /// pass already holds ends that pass and starts the next, so clears of
    /// one target keep their order (those of different targets have none).
    /// The others take passes of their own ([`Self::emit_clear`]), as
    /// before.
    fn emit_clears(&mut self, clears: Vec<PendingClear>, why: ClearWhy) {
        #[derive(Default)]
        struct Group {
            colors: Vec<(Attachment, [f32; 4])>,
            depth: Option<(Attachment, f32)>,
            stencil: Option<(Attachment, u8)>,
            size: (u32, u32),
            samples: u32,
            held: Vec<(Handle, u16, u16)>,
        }
        fn close(stream: &mut crate::metal::Stream, g: &mut Group) -> u64 {
            if g.colors.is_empty() && g.depth.is_none() {
                return 0;
            }
            stream.pass(&g.colors, g.depth, g.stencil, g.size, 1, 1);
            stream.end_pass();
            *g = Group::default();
            1
        }
        let (n, mut passes) = (clears.len() as u64, 0u64);
        let (half, past) = (self.half(), clears.iter().filter(|c| c.past_pass).count() as u64);
        // mac (`VICTORY_METAL_CLEAR_CENSUS=1`, log only; one load without it): their targets.
        let census: Vec<crate::metal::clear_census::Target> =
            if crate::metal::clear_census::on() { clears.iter().map(PendingClear::census).collect() } else { Vec::new() };
        // One open pass per size and sample count: clears of different
        // subresources do not depend on each other's order.
        let mut groups: Vec<Group> = Vec::new();
        for c in clears {
            if c.slice_count != 1 {
                passes += self.emit_clear(c);
                continue;
            }
            let key = (c.a.texture, c.a.level, c.a.slice);
            let at = match groups.iter().position(|g| g.size == c.size && g.samples == c.tex.samples) {
                Some(at) => at,
                None => {
                    groups.push(Group { size: c.size, samples: c.tex.samples, ..Group::default() });
                    groups.len() - 1
                }
            };
            let g = &mut groups[at];
            let full = if c.depth { g.depth.is_some() } else { g.colors.len() == 8 };
            if full || g.held.contains(&key) {
                passes += close(&mut self.current.stream, g);
                g.size = c.size;
                g.samples = c.tex.samples;
            }
            g.held.push(key);
            if c.depth {
                let d = Attachment { load: if c.flags & 1 != 0 { 1 } else { 0 }, ..c.a };
                let st = Attachment { load: if c.flags & 2 != 0 { 1 } else { 0 }, ..c.a };
                g.depth = Some((d, c.dval));
                g.stencil = format::has_stencil(c.tex.format).then_some((st, c.sval));
            } else {
                g.colors.push((Attachment { load: 1, ..c.a }, c.color));
            }
            self.current.keep.push(c.tex);
        }
        for g in &mut groups {
            passes += close(&mut self.current.stream, g);
        }
        crate::metal::clear_stats::flushed(why, n, passes, half, past);
        crate::metal::clear_census::flushed(why, &census, passes);
        // mac (`VICTORY_METAL_FENCE_DEPS=causes`, log only): the next dispatch comes after a pass of ours, not the title's.
        if passes != 0 && crate::metal::fence_causes::on() {
            self.fence_causes.clears_recorded();
        }
    }

    /// `VICTORY_METAL_FENCE_DEPS=causes` (log only; one load without it):
    /// the title clears `resource`'s target out of a pass. Told here, where
    /// the title asks for it, not where the clear is recorded: a barrier of
    /// the title's may come between the two.
    fn fence_clear(&mut self, resource: This) {
        if crate::metal::fence_causes::on() {
            let target = (resource as usize, fence_place(resource as usize));
            self.fence_causes.clear(target);
            self.current.journal.push(crate::metal::barrier_journal::Event::Drawn(vec![target]));
        }
    }

    /// `VICTORY_METAL_FENCE_DEPS=causes` (log only; one load without it):
    /// the title's dispatch recorded next says in its word what stands
    /// between it and the passes before it.
    fn fence_dispatch(&mut self, p: &crate::pipeline::metal::MetalPipeline) {
        if crate::metal::fence_causes::on() {
            let bits = self.fence_causes.dispatch();
            self.current.stream.run_bits(bits);
            self.current.journal.push(crate::metal::barrier_journal::Event::Dispatch { writes: fence_writes_buffers(p) });
        }
    }

    /// `VICTORY_METAL_FENCE_DEPS=causes` (log only, called with it alone):
    /// a barrier call's records, each with where its resource is, for
    /// `crate::metal::barrier_journal`.
    fn journal_barrier(&mut self, records: impl Iterator<Item = crate::barrier_classes::Raw>) {
        let records = records.map(|r| (r, if r.resource == 0 { Default::default() } else { fence_place(r.resource) })).collect::<Vec<_>>();
        crate::metal::barrier_journal::colours_named(&records);
        self.current.journal.push(crate::metal::barrier_journal::Event::Barrier(records));
    }

    /// One clear in passes of its own (a layered target's, or a 3D
    /// texture's planes): how many.
    fn emit_clear(&mut self, c: PendingClear) -> u64 {
        let mut passes = 0;
        let mut a = c.a;
        let first = a.slice;
        let layered = c.slice_count > 1 && c.tex.kind != crate::metal::texture::kind::THREE;
        if c.depth {
            let has_stencil = format::has_stencil(c.tex.format);
            let emit = |stream: &mut crate::metal::Stream, base: Attachment, layers: u32| {
                let d = Attachment { load: if c.flags & 1 != 0 { 1 } else { 0 }, ..base };
                let s = Attachment { load: if c.flags & 2 != 0 { 1 } else { 0 }, ..base };
                stream.pass(&[], Some((d, c.dval)), has_stencil.then_some((s, c.sval)), c.size, 1, layers);
                stream.end_pass();
            };
            if layered && first == 0 {
                emit(&mut self.current.stream, a, c.slice_count);
                passes += 1;
            } else if layered
                && let Some(v) = c.tex.view((c.view_format, c.tex.kind, 0, c.tex.mips, u32::from(first), c.slice_count, 0))
            {
                a.texture = v.handle;
                a.slice = 0;
                emit(&mut self.current.stream, a, c.slice_count);
                passes += 1;
            } else {
                for s in 0..c.slice_count {
                    a.slice = first + s as u16;
                    emit(&mut self.current.stream, a, 1);
                    passes += 1;
                }
            }
        } else {
            a.load = 1;
            if layered && first == 0 {
                self.current.stream.pass(&[(a, c.color)], None, None, c.size, 1, c.slice_count);
                self.current.stream.end_pass();
                passes += 1;
            } else if layered
                && let Some(v) = c.tex.view((c.view_format, c.tex.kind, 0, c.tex.mips, u32::from(first), c.slice_count, 0))
            {
                a.texture = v.handle;
                a.slice = 0;
                self.current.stream.pass(&[(a, c.color)], None, None, c.size, 1, c.slice_count);
                self.current.stream.end_pass();
                passes += 1;
            } else {
                for s in 0..c.slice_count {
                    a.slice = first + s as u16;
                    self.current.stream.pass(&[(a, c.color)], None, None, c.size, 1, 1);
                    self.current.stream.end_pass();
                    passes += 1;
                }
            }
        }
        self.current.keep.push(c.tex);
        passes
    }

    fn flush_pending_clears(&mut self, why: ClearWhy) {
        self.settle_owed();
        if self.pending_clears.is_empty() {
            return;
        }
        self.end_pass();
        let pending = std::mem::take(&mut self.pending_clears);
        self.emit_clears(pending, why);
    }

    /// Flushes the clears of `resource`; with [`clear_past_pass`], those of
    /// every target in some of its memory (another resource of the title's
    /// may name the same texture).
    fn flush_clears_for(&mut self, resource: This, why: ClearWhy) {
        if self.pending_clears.is_empty() {
            return;
        }
        let memory = self.clear_memory(resource);
        self.flush_clears_where(|c| c.resource == resource || share(c.memory, memory), why);
    }

    fn flush_clears_where(&mut self, own: impl Fn(&PendingClear) -> bool, why: ClearWhy) {
        if !self.pending_clears.iter().any(&own) {
            return;
        }
        if self.pass.is_some() {
            // (Only a clear kept past the open pass: it would have gone before that.)
            crate::metal::clear_stats::split(self.half());
        }
        self.end_pass();
        if self.pending_clears.is_empty() {
            // The barrier owed took them ([`Recording::settle_owed`]).
            return;
        }
        let pending = std::mem::take(&mut self.pending_clears);
        let (flush, keep): (Vec<_>, Vec<_>) = pending.into_iter().partition(&own);
        self.pending_clears = keep;
        self.emit_clears(flush, why);
    }

    /// Before a new clear of `slices` slices of `t` at `a`: the clears of
    /// `resource` are flushed if one kept past a pass ([`clear_past_pass`])
    /// clears some of the same slices, but not through the same view of the
    /// same ones (which the new clear replaces), or another texture in some
    /// of its memory (as the target is after a promotion: its clears by its
    /// old handle and its new would go into one pass).
    fn flush_kept_beside(&mut self, resource: This, a: &Attachment, t: &Arc<MetalTexture>, slices: u32) {
        let same = |c: &PendingClear| c.a.texture == a.texture && c.a.slice == a.slice && c.slice_count == slices;
        if !self.pending_clears.iter().any(|c| c.past_pass) {
            return;
        }
        let memory = self.clear_memory(resource);
        let beside = |c: &PendingClear| {
            if Arc::ptr_eq(&c.tex, t) { c.meets(t, a.level, a.slice, slices) && !same(c) } else { share(c.memory, memory) }
        };
        if self.pending_clears.iter().any(|c| c.past_pass && beside(c)) {
            self.flush_clears_for(resource, ClearWhy::PartialClear);
        }
    }

    fn close_with(&mut self, uploads: Vec<Arc<super::Upload>>) {
        self.flush_pending_clears(ClearWhy::Close);
        self.end_pass();
        if !self.texback_targets.is_empty() {
            crate::metal::barrier_stats::other(crate::metal::barrier_stats::Other::Texback, 2);
            self.current.stream.barrier();
            for target in self.texback_targets.drain(..) {
                if let Some((back, tex)) = crate::texback::record_metal(&mut self.current.stream, target) {
                    self.current.texbacks.push(back);
                    self.current.keep.push(tex);
                }
            }
            self.current.stream.barrier();
        }
        self.wrap_cache = [None; 8];
        self.root_cache = [None; 16];
        self.cache_epoch = 0;
        let mut segment = std::mem::take(&mut self.current);
        segment.twin_uses = self.twin_uses.drain().map(|(_, u)| u).collect();
        segment.uploads = uploads;
        segment.stream.sealed();
        self.done.push(Arc::new(segment));
    }

    /// Tracks a use of depth/stencil texture `t` on `side` (`DEPTH` or `TWIN`),
    /// recording an intra-segment sync when an earlier write in this segment
    /// left the other side newer.
    fn use_depth_twin(&mut self, t: &Arc<MetalTexture>, side: u8, writes: bool) {
        use crate::metal::texture::{BOTH, DEPTH};
        if !format::has_depth(t.format) {
            return;
        }
        let key = Arc::as_ptr(t) as usize;
        let copy = match self.twin_uses.entry(key) {
            std::collections::hash_map::Entry::Vacant(e) => {
                e.insert(TwinUse { depth: t.clone(), first: side, late: None, last: writes.then_some(side) });
                None
            }
            std::collections::hash_map::Entry::Occupied(mut e) => {
                let u = e.get_mut();
                let current = match u.last {
                    None => u.first == side,
                    Some(newer) => newer == BOTH || newer == side,
                };
                let mut copy = (!current).then_some(side == DEPTH);
                if copy.is_some() && u.last.is_none() {
                    u.late = u.late.or(Some(side));
                    copy = None;
                }
                if copy.is_some() {
                    u.last = Some(BOTH);
                }
                if writes {
                    u.last = Some(side);
                }
                copy
            }
        };
        if let Some(to_depth) = copy {
            if self.clears_past_passes() {
                // (A clear of it that waits was recorded before this use.)
                self.flush_clears_where(|c| Arc::ptr_eq(&c.tex, t), ClearWhy::Copy);
            }
            self.end_pass();
            if t.record_twin_sync(to_depth, &mut self.current.stream) {
                self.current.keep.push(t.clone());
            }
        }
    }

    /// Applies depth/stencil descriptor uses collected by `arguments()`.
    fn apply_pending_twin_uses(&mut self) {
        use crate::metal::texture::{DEPTH, TWIN};
        let pending = std::mem::take(&mut self.pending_twin_uses);
        for (t, uav) in pending {
            let side = if uav { TWIN } else { DEPTH };
            self.use_depth_twin(&t, side, uav);
        }
    }

    /// The view and sampler heaps' Metal twins; with no view heap bound,
    /// ours (for title memory).
    #[inline]
    /// mac (`VICTORY_ARGS_LEAN`): [`Recording::heap_handles`], kept while the heaps bound are the same.
    /// Kept only where both come from the bound heaps' own twins (or no sampler heap is bound): a
    /// twin's handle is its for good, so what is kept is what would be found.
    fn heap_handles_lean(&mut self) -> (Handle, Handle) {
        if crate::args_lean::level() == 0 {
            return self.heap_handles();
        }
        if let Some(kept) = self.lean_heaps {
            return kept;
        }
        let found = self.heap_handles();
        if self.heap_spans[0].is_some() && (self.heap_spans[1].is_some() || self.heaps[1] == 0) {
            self.lean_heaps = Some(found);
        }
        found
    }

    fn heap_handles(&self) -> (Handle, Handle) {
        let views = self.view_twin().map_or(0, |t| t.handle());
        let samplers = self.heap_spans[1]
            .map(|(_, _, _, t)| t.handle())
            .or_else(|| (self.heaps[1] != 0).then(|| crate::descriptor::heap(self.heaps[1] as This).metal().map(|t| t.handle())).flatten())
            .unwrap_or(0);
        (views, samplers)
    }

    /// The bound view heap's Metal twin, else ours.
    #[inline]
    fn view_twin(&self) -> Option<&'static crate::descriptor::metal::MetalHeap> {
        if let Some((_, _, _, t)) = self.heap_spans[0] {
            return Some(t);
        }
        match self.heaps[0] {
            0 => crate::descriptor::metal::own(),
            h => crate::descriptor::heap(h as This).metal(),
        }
    }

    /// The bound heap holding `handle`: its start, and which.
    fn heap_of(&self, handle: u64) -> Option<(u64, usize)> {
        for (i, span) in self.heap_spans.iter().enumerate() {
            if let Some((start, end, _, _)) = *span
                && handle >= start
                && handle < end
            {
                return Some((start, i));
            }
        }
        self.heaps.iter().enumerate().filter(|(_, h)| **h != 0).find_map(|(i, &h)| {
            let heap = crate::descriptor::heap(h as This);
            heap.index(handle).map(|_| (heap.start, i))
        })
    }

    /// Stage `stage`'s root arguments into `out` and `arg_fixes` (cleared and
    /// reused by the caller to avoid per-draw/dispatch heap allocations).
    fn arguments_into(
        &mut self,
        p: &crate::pipeline::metal::MetalPipeline,
        stage: usize,
        compute: bool,
        out: &mut Vec<u8>,
        arg_fixes: &mut ArgFixes,
    ) -> bool {
        // mac (`VICTORY_ATOMIC_TEXTURES`, log only; one load without it): the textures the program does atomic
        // operations in, whichever way its arguments are made.
        if super::atomic_textures::sampled()
            && let Some((hash, uses)) = super::atomic_textures::uses_of(p.stages[stage].0.hash.as_str())
        {
            let found = self.atomic_textures(p, stage, compute, uses);
            super::atomic_textures::seen(hash, found);
        }
        // mac (`VICTORY_ARGS_PLAN`, [`plan`]): the list's way, taken at its start.
        if self.plan_now == plan::Now::Plan
            && let Some(ok) = self.arguments_by_plan(p, stage, compute, out, arg_fixes, true)
        {
            self.planned += 1;
            // (Tests compare each call with the usual way's.)
            #[cfg(test)]
            {
                let noted = self.pending_twin_uses.len();
                let (mut usual, mut usual_fixes) = (Vec::new(), ArgFixes::new());
                let usual_ok = self.arguments_into_as(p, stage, compute, &mut usual, &mut usual_fixes, crate::args_lean::level() > 0);
                self.pending_twin_uses.truncate(noted);
                self.check_plan(p, stage, compute, (usual_ok, &usual, &usual_fixes));
                assert_eq!((ok, &out[..]), (usual_ok, &usual[..]), "VICTORY_ARGS_PLAN: a call's arguments differ");
            }
            return ok;
        }
        let lean = crate::args_lean::level() > 0;
        let ok = self.arguments_into_as(p, stage, compute, out, arg_fixes, lean);
        if self.plan_now == plan::Now::Check {
            self.check_plan(p, stage, compute, (ok, out, arg_fixes));
        }
        // Tests run with `VICTORY_ARGS_LEAN` set make every call's arguments the plain way too and compare:
        // the bytes and the fixes are the same (the slots the first making made are made; the uses it
        // noted are noted once).
        #[cfg(test)]
        if lean {
            let noted = self.pending_twin_uses.len();
            let (mut plain, mut plain_fixes) = (Vec::new(), ArgFixes::new());
            let plain_ok = self.arguments_into_as(p, stage, compute, &mut plain, &mut plain_fixes, false);
            self.pending_twin_uses.truncate(noted);
            assert_eq!((ok, &*out, format!("{arg_fixes:?}")), (plain_ok, &plain, format!("{plain_fixes:?}")), "VICTORY_ARGS_LEAN: a call's arguments differ");
        }
        ok
    }

    /// mac (`VICTORY_ATOMIC_TEXTURES`, log only): what the slots of `uses`
    /// name for stage `stage` of `p` now, by the title's descriptor records
    /// (nothing is made), with the title memory each texture lies at; or why
    /// one was not worked out.
    #[allow(clippy::type_complexity)]
    fn atomic_textures(
        &mut self,
        p: &crate::pipeline::metal::MetalPipeline,
        stage: usize,
        compute: bool,
        uses: &[super::atomic_textures::Use],
    ) -> Vec<(&'static str, Result<(super::atomic_textures::Texture, usize), &'static str>)> {
        let Some(translated) = p.stages[stage].0.translated() else { return Vec::new() };
        let mut one = |u: &super::atomic_textures::Use| {
            let data = translated.host.user_data.iter().find(|d| d.index == u.word).ok_or("its user data word is not the program's")?;
            if data.root == RootType::Descriptor {
                return Err("its user data word is a root view's");
            }
            let base = self.user_value(compute, data.slot, data.root, data.dword).ok_or("its user data word is not set")?;
            // (As the program works it out, clamped as it clamps it.)
            let index = (base.wrapping_add(u.offset) >> 5).min(victory_shader::emit::HEAP_VIEWS - 1);
            let (start, end, step, _) = self.heap_spans[0].ok_or("no view heap is bound")?;
            let at = start + u64::from(index) * step;
            if at >= end {
                return Err("past the heap");
            }
            let mut words = [[0u8; 4]; 3];
            if !crate::host::read_into(at as *const u8, words.as_flattened_mut()) {
                return Err("its record is not readable");
            }
            let (unordered, texture, memory) = crate::descriptor::metal::texture_viewed(words.map(u32::from_le_bytes))?;
            if !unordered && u.op != super::atomic_textures::READ {
                return Err("not an unordered view");
            }
            Ok((texture, memory))
        };
        uses.iter().map(|u| (u.op, one(u))).collect()
    }

    /// [`Recording::arguments_into`], the plain way or `lean` (`VICTORY_ARGS_LEAN`, `crate::args_lean`).
    #[allow(clippy::too_many_arguments)]
    fn arguments_into_as(
        &mut self,
        p: &crate::pipeline::metal::MetalPipeline,
        stage: usize,
        compute: bool,
        out: &mut Vec<u8>,
        arg_fixes: &mut ArgFixes,
        lean: bool,
    ) -> bool {
        use crate::metal::stream::ArgFix;
        out.clear();
        arg_fixes.clear();
        let (shader, visibility) = &p.stages[stage];
        let Some(translated) = shader.translated() else { return false };
        let t = &translated.host;
        let binding = &p.layout.stages[stage];
        let roots_i = usize::from(compute);
        // mac (`VICTORY_LIGHT_SETS`, log only; one load without it): a dispatch of a chain of the light, read.
        let mut light =
            if super::light_sets::on() { self.light.dispatch(compute, shader.hash.as_str(), &mut self.current.stream) } else { None };
        // mac (`VICTORY_CHAIN_PLACES`, log only; one load without it): read by the same hand, for that one too or alone.
        let (for_light, for_places) = (light.is_some(), self.chain_places.wants(compute, shader.hash.as_str()));
        // mac (`VICTORY_FRAME_SEAM`, log only; one load without it): and for the seam of two frames.
        let for_seam = self.light.seam.wants(compute);
        // (Where the textures of its slots are, looked up now: at the submission their resources may be gone.)
        let mut seam_places = Vec::new();
        if (for_places || for_seam) && light.is_none() {
            light = Some(super::light_sets::Dispatch::of(shader.hash.as_str()));
        }
        // mac (`VICTORY_ARGS_STATS=1`, log only; one load without it): this call counted and, every 64th, timed by part.
        let mut probe = super::arg_stats::begin(
            compute,
            stage,
            std::sync::Arc::as_ptr(shader) as usize,
            self.roots[roots_i].iter().enumerate().filter_map(|(at, root)| match root {
                Root::Table(handle) => Some((at, *handle)),
                _ => None,
            }),
        );
        if out.capacity() < 192 {
            out.reserve(192 - out.len());
        }
        // mac (`VICTORY_ARGS_LEAN`): the view heap's twin found once for the call (the heaps bound do not
        // change inside it), and the buffers below kept by the recording.
        let twin_once = lean.then(|| self.view_twin());
        let mut lean_values = if lean { std::mem::take(&mut self.lean_values) } else { Vec::new() };
        let mut lean_places = if lean { std::mem::take(&mut self.lean_places) } else { Vec::new() };
        let seen = |v: Visibility| v == *visibility || v == Visibility::All;
        for (index, param) in p.layout.root.params.iter().enumerate() {
            // Each stage's container carries `layout.root.for_stage(*visibility)`,
            // so its top-level argument buffer holds only parameters visible to
            // this stage (or all stages), in order from offset 0.
            if !seen(param.visibility) {
                continue;
            }
            let index = index as u32;
            let part_started = probe.as_ref().and_then(super::arg_stats::Probe::clock);
            let part_kind = if matches!(param.kind, ParamKind::Constants { .. }) { super::arg_stats::CONSTANTS } else { super::arg_stats::VIEWS };
            match param.kind {
                ParamKind::Constants { dwords } => {
                    let base = out.len();
                    let n = dwords as usize;
                    // mac (`VICTORY_ARGS_LEAN`): only the words of this parameter are zeroed, in the
                    // recording's buffer; else 64 words here whatever the parameter holds.
                    let mut values_stack = std::mem::MaybeUninit::<[u32; 64]>::uninit();
                    let mut values_heap = Vec::new();
                    let values: &mut [u32] = if lean {
                        lean_values.clear();
                        lean_values.resize(n, 0);
                        &mut lean_values
                    } else if n <= 64 {
                        &mut values_stack.write([0u32; 64])[..n]
                    } else {
                        values_heap.resize(n, 0);
                        &mut values_heap
                    };
                    if binding.user_data.is_some_and(|(at, _)| at == index) {
                        // mac (`VICTORY_ARGS_LEAN`): the places found for this parameter's root views go into the
                        // recording's list (emptied here), not into 16 zeroed places and a list of the call's.
                        let mut rp_stack = std::mem::MaybeUninit::<[(u64, Option<crate::metal::memory::Place>); 16]>::uninit();
                        let rp_stack: &mut [(u64, Option<crate::metal::memory::Place>)] =
                            if lean { &mut [] } else { &mut rp_stack.write([(0u64, None); 16])[..] };
                        let mut rp_len = 0usize;
                        let mut rp_heap_own: Vec<(u64, Option<crate::metal::memory::Place>)> = Vec::new();
                        let rp_heap = if lean {
                            lean_places.clear();
                            &mut lean_places
                        } else {
                            &mut rp_heap_own
                        };
                        for u in &t.user_data {
                            let root_addr = if u.root == RootType::Descriptor
                                && matches!(
                                    u.dword,
                                    victory_shader::emit::ROOT_SRV_VIEW
                                        | victory_shader::emit::ROOT_UAV_VIEW
                                        | victory_shader::emit::ROOT_VIEW_OFFSET
                                )
                                && let Some(Root::View(address)) = self.roots[roots_i].get(usize::from(u.slot))
                                && *address != 0
                            {
                                Some(*address)
                            } else {
                                None
                            };
                            let cached_place = if let Some(address) = root_addr {
                                if let Some(&(_, p)) = rp_stack[..rp_len]
                                    .iter()
                                    .chain(rp_heap.iter())
                                    .find(|&&(a, _)| a == address)
                                {
                                    Some(p)
                                } else {
                                    crate::metal::pages::name_holding(address, 1);
                                    let p = self.translate_root_view_cached(address);
                                    if rp_len < rp_stack.len() {
                                        rp_stack[rp_len] = (address, p);
                                        rp_len += 1;
                                    } else {
                                        rp_heap.push((address, p));
                                    }
                                    Some(p)
                                }
                            } else {
                                None
                            };
                            let value = match cached_place {
                                Some(place) => self.root_view_value(u.dword, place),
                                None => self.user_value(compute, u.slot, u.root, u.dword),
                            };
                            if let Some(v) = values.get_mut(u.index as usize) {
                                let Some(val) = value else { return false };
                                *v = val;
                                if let Some(address) = root_addr {
                                    let byte = base + u.index as usize * 4;
                                    if u.dword == victory_shader::emit::ROOT_VIEW_OFFSET {
                                        arg_fixes.push(ArgFix::WrapOffset { byte, va: address });
                                    } else if u.dword == victory_shader::emit::ROOT_SRV_VIEW
                                        || u.dword == victory_shader::emit::ROOT_UAV_VIEW
                                    {
                                        if let Some(first) = twin_once.unwrap_or_else(|| self.view_twin()).and_then(|tw| tw.pair_first()) {
                                            arg_fixes.push(ArgFix::PairIndex {
                                                byte,
                                                va: address,
                                                first,
                                                uav: u.dword == victory_shader::emit::ROOT_UAV_VIEW,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(d) = &mut light
                        && binding.user_data.is_some_and(|(at, _)| at == index)
                    {
                        d.user = values.to_vec();
                    }
                    out.extend(values.iter().flat_map(|v| v.to_le_bytes()));
                }
                _ => {
                    let title_slot = binding
                        .root_cbvs
                        .iter()
                        .chain(&binding.root_srvs)
                        .chain(&binding.root_uavs)
                        .find(|(_, at)| *at == index)
                        .map(|(slot, _)| *slot);
                    // The view-stride table (root SRV t255): the view heap
                    // twin's, as the D3D12 path binds its host heap's.
                    let strides = matches!(param.kind, ParamKind::Srv) && title_slot == Some(victory_shader::emit::VIEW_STRIDES);
                    let mut fix = None;
                    let slot_addr = title_slot.map(|s| match self.roots[roots_i].get(usize::from(s)) {
                        Some(Root::View(a)) => Some(*a),
                        _ => None,
                    });
                    // A merged draw's table (VICTORY_MERGE_DRAWS): the bridge writes its address.
                    // And a pull variant's record and scratch ring (VICTORY_METAL_MESH_PULL).
                    let draw_table = (matches!(param.kind, ParamKind::Srv)
                        && matches!(title_slot, Some(victory_shader::emit::DRAW_TABLE | victory_shader::emit::PULL_RECORD)))
                        || (matches!(param.kind, ParamKind::Uav) && title_slot == Some(victory_shader::emit::PULL_RING));
                    let gpu = match slot_addr {
                        _ if strides => twin_once.unwrap_or_else(|| self.view_twin()).and_then(|t| t.strides()).unwrap_or(0),
                        _ if draw_table => 0,
                        Some(Some(address)) if address != 0 => {
                            let fallback: u64 = if matches!(param.kind, ParamKind::Cbv) { 1 << 16 } else { 1 << 20 };
                            let cap: u64 = if matches!(param.kind, ParamKind::Cbv) { 1 << 16 } else { 256 << 20 };
                            if let Some(probe) = &mut probe {
                                probe.root_view();
                            }
                            let len = crate::shadow::buffer_holding(address, 1)
                                .map_or(fallback, |(start, len)| (start + len - address).clamp(4, cap));
                            crate::metal::pages::name_holding(address, len);
                            // Resolved again at submission (below, `fix`).
                            fix = Some((address, len));
                            match self.translate_cached(address, len) {
                                Some(p) => {
                                    if let Some(d) = &mut light {
                                        use super::light_sets::{Access, Domain};
                                        let access = if matches!(param.kind, ParamKind::Uav) { Access::MayWrite } else { Access::Read };
                                        d.touch(Domain::Buffer, access, p.gpu, len.min(p.left as u64));
                                    }
                                    if (p.left as u64) < len {
                                        root_view_note(&shader.hash, 1, address, len, p.left as u64);
                                    }
                                    p.gpu
                                }
                                None => {
                                    root_view_note(&shader.hash, 0, address, len, 0);
                                    crate::metal::pages::no_memory(matches!(param.kind, ParamKind::Uav)).unwrap_or(0)
                                }
                            }
                        }
                        // A null root view (address 0, or never set): ours,
                        // as above, rather than GPU address 0.
                        Some(_) => {
                            root_view_note(&shader.hash, 2, 0, 0, 0);
                            crate::metal::pages::no_memory(matches!(param.kind, ParamKind::Uav)).unwrap_or(0)
                        }
                        // Title memory: the page table, the written-pages
                        // bitmap and the view addresses (`crate::metal::pages`).
                        None => {
                            let memory = twin_once.unwrap_or_else(|| self.view_twin()).and_then(|t| t.memory());
                            let ours = if binding.memory == Some(index) {
                                memory.map(|(table, _)| table)
                            } else if binding.memory_dirty == Some(index) {
                                crate::metal::pages::bitmap()
                            } else if binding.view_addresses == Some(index) {
                                memory.map(|(_, addresses)| addresses)
                            } else if p.layout.marks.is_some_and(|(marks, _)| marks == index) {
                                twin_once.unwrap_or_else(|| self.view_twin()).and_then(|t| t.marks())
                            } else if p.layout.marks.is_some_and(|(_, writes)| writes == index) {
                                crate::metal::pages::view_writes()
                            } else {
                                None
                            };
                            ours.unwrap_or(0)
                        }
                    };
                    // 8-byte entries at 8-byte offsets, as the converter
                    // lays them out after an odd count of constants.
                    out.resize(out.len().next_multiple_of(8), 0);
                    if let Some((va, len)) = fix {
                        arg_fixes.push(ArgFix::Gpu { byte: out.len(), va, len });
                    }
                    out.extend(gpu.to_le_bytes());
                }
            }
            if let Some(probe) = &mut probe {
                probe.part(part_kind, part_started);
            }
        }
        // mac (`VICTORY_ARGS_LEAN`): the call's buffers back to the recording (a call that stops early
        // leaves them to be made again).
        if lean {
            self.lean_values = lean_values;
            self.lean_places = lean_places;
        }
        let tables_started = probe.as_ref().and_then(super::arg_stats::Probe::clock);
        // The stage's static samplers' table, after its parameters
        // (`descriptor::metal::static_sampler_table`).
        if p.layout.root.samplers.iter().any(|s| seen(s.visibility)) {
            out.resize(out.len().next_multiple_of(8), 0);
            out.extend(p.static_samplers.get(stage).copied().unwrap_or(0).to_le_bytes());
        }
        // Each table the stage reads: batch-mirror any newly written slots
        // (sharing one `BUILDING` read lock, `WrapCacheGuard`, stripe lock,
        // `VIEWS` read lock, and `USES` update) and record depth-twin uses.
        let mut last_slot: Option<(u8, u64, u64, u64, u64, &'static crate::descriptor::metal::MetalHeap)> = None;
        let mut dirty_twin: Option<&'static crate::descriptor::metal::MetalHeap> = None;
        let mut dirty_stack = [(0u32, 0u64); 32];
        let mut dirty_len = 0usize;
        let mut dirty_heap: Vec<(u32, u64)> = Vec::new();
        // mac (log only: a dispatch read by one of the instruments above): its tables' slots, for reading once
        // those that changed are made: whose heap, which, its record, opened for writing, changed.
        let mut table_slots: Vec<(&'static crate::descriptor::metal::MetalHeap, u32, u64, bool, bool)> = Vec::new();
        // mac (`VICTORY_ARGS_LEAN`): the program's tables picked out once, not at every call.
        let (mut picked, mut all);
        let tables: &mut dyn Iterator<Item = &victory_shader::UsedResource> = if lean {
            picked = translated.tables().iter();
            &mut picked
        } else {
            all = translated.used.iter().filter(|u| u.root == RootType::Table);
            &mut all
        };
        for u in tables {
            let resolved = match last_slot {
                Some((s, handle, start, end, step, twin)) if s == u.slot => Some((handle, start, end, step, twin)),
                _ => {
                    let found = self.roots[roots_i].get(usize::from(u.slot)).and_then(|r| {
                        let Root::Table(handle) = *r else { return None };
                        for span in self.heap_spans.into_iter().flatten() {
                            if handle >= span.0 && handle < span.1 {
                                return Some((handle, span.0, span.1, span.2, span.3));
                            }
                        }
                        None
                    });
                    if let Some((h, st, en, sp, tw)) = found {
                        last_slot = Some((u.slot, h, st, en, sp, tw));
                    }
                    found
                }
            };
            if let Some((handle, start, end, step, twin)) = resolved {
                let at = handle + u64::from(u.table_offset_dwords) * 4;
                if at >= start && at < end {
                    let index = ((at - start) / step) as u32;
                    let dirty = twin.needs_mirror(index, at);
                    if light.is_some() {
                        table_slots.push((twin, index, at, matches!(u.kind, victory_shader::ResourceType::Uav), dirty));
                    }
                    if let Some(probe) = &mut probe {
                        probe.checked(dirty);
                    }
                    if dirty {
                        if dirty_twin.is_some_and(|dt| !std::ptr::eq(dt, twin)) {
                            let prev = dirty_twin.unwrap();
                            let mirror_started = probe.as_ref().and_then(super::arg_stats::Probe::clock);
                            if !dirty_heap.is_empty() {
                                self.mirror_slots(prev, &mut dirty_heap);
                                dirty_heap.clear();
                            } else {
                                self.mirror_slots(prev, &mut dirty_stack[..dirty_len]);
                            }
                            if let Some(probe) = &mut probe {
                                probe.part(super::arg_stats::MIRROR, mirror_started);
                            }
                            dirty_len = 0;
                        }
                        dirty_twin = Some(twin);
                        if !dirty_heap.is_empty() {
                            dirty_heap.push((index, at));
                        } else if dirty_len < dirty_stack.len() {
                            dirty_stack[dirty_len] = (index, at);
                            dirty_len += 1;
                        } else {
                            dirty_heap.extend_from_slice(&dirty_stack);
                            dirty_heap.push((index, at));
                        }
                    } else {
                        if let Some(dt) = twin.depth_at(index) {
                            self.pending_twin_uses.push(dt);
                        }
                        if let Some(res) = twin.texback_at(index) {
                            self.note_texback(res);
                        }
                    }
                }
            }
        }
        if let Some(twin) = dirty_twin {
            let mirror_started = probe.as_ref().and_then(super::arg_stats::Probe::clock);
            if !dirty_heap.is_empty() {
                self.mirror_slots(twin, &mut dirty_heap);
            } else if dirty_len > 0 {
                self.mirror_slots(twin, &mut dirty_stack[..dirty_len]);
            }
            if let Some(probe) = &mut probe {
                probe.part(super::arg_stats::MIRROR, mirror_started);
            }
        }
        if let Some(probe) = &mut probe {
            probe.part(super::arg_stats::TABLES, tables_started);
        }
        if let Some(mut d) = light {
            for (twin, index, at, unordered, changed) in table_slots {
                // SAFETY: a mapped descriptor slot in title memory, as `needs_mirror` took it above.
                let record = unsafe { (at as *const [u32; 3]).read_unaligned() };
                // (Made just now, but where `crate::put_off` put it off: then by its record.)
                let now = twin.slot_now(index, Some(record));
                d.slot(true, now.resource, changed, if unordered { super::light_sets::Access::MayWrite } else { super::light_sets::Access::Read });
                if for_seam {
                    super::frame_seam::slot(twin, index, &now, &mut seam_places);
                }
            }
            let roots = &self.roots[roots_i];
            let heap = self.view_twin();
            let records = self.heap_spans[0];
            d.heap_uses(
                &t.heap_uses,
                &mut |param, offset| match roots.get(param as usize) {
                    Some(Root::View(address)) if *address != 0 => {
                        let mut word = [0u8; 4];
                        crate::host::read_into((address + u64::from(offset)) as *const u8, &mut word).then(|| u32::from_le_bytes(word))
                    }
                    _ => None,
                },
                &mut |index| {
                    let Some(heap) = heap else { return (crate::descriptor::metal::SlotResource::Unknown, false) };
                    // Nothing makes these slots before the heap sync at the submission: one that changed is
                    // read by its record (`None`: no title heap; or a page of it that is not there).
                    let record = records.map(|(start, end, step, _)| (start + u64::from(index) * step, end)).filter(|(at, end)| at < end).and_then(|(at, _)| {
                        let mut words = [0u8; 12];
                        crate::host::read_into(at as *const u8, &mut words).then(|| [0, 4, 8].map(|k| u32::from_le_bytes([words[k], words[k + 1], words[k + 2], words[k + 3]])))
                    });
                    let now = heap.slot_now(index, record);
                    if for_seam {
                        super::frame_seam::slot(heap, index, &now, &mut seam_places);
                    }
                    (now.resource, now.unmade)
                },
            );
            if for_places || for_seam {
                let memory = [binding.memory.is_some(), binding.memory_dirty.is_some()];
                let d = self.with_root_views(d.clone(), translated, roots_i);
                if for_seam {
                    self.light.seam.read(if compute { d.clone() } else { d.clone().of_draw() }, memory, seam_places);
                }
                if for_places {
                    self.chain_places.read(d, memory);
                }
            }
            if for_light {
                self.light.done(d);
            }
        }
        true
    }

    /// mac (`VICTORY_CHAIN_PLACES`, `VICTORY_FRAME_SEAM`, log only): `d`, a
    /// dispatch or a draw's stage as read, with the root views its program
    /// reaches through the view heap or the page table, whose addresses are
    /// among its constants (those bound as root views are in `d`).
    fn with_root_views(&mut self, mut d: super::light_sets::Dispatch, t: &crate::pipeline::Translated, roots_i: usize) -> super::light_sets::Dispatch {
        use super::light_sets::{Access, Domain};
        for u in t.used.iter().filter(|u| u.root == RootType::Descriptor) {
            let Some(Root::View(address)) = self.roots[roots_i].get(usize::from(u.slot)) else { continue };
            let address = *address;
            if address == 0 {
                continue;
            }
            let access = if matches!(u.kind, victory_shader::ResourceType::Uav) { Access::MayWrite } else { Access::Read };
            // (The bytes `arguments_into` gives a root view.)
            let (fallback, cap): (u64, u64) = if matches!(u.kind, victory_shader::ResourceType::Cbv) { (1 << 16, 1 << 16) } else { (1 << 20, 256 << 20) };
            let len = crate::shadow::buffer_holding(address, 1).map_or(fallback, |(start, len)| (start + len - address).clamp(4, cap));
            match self.translate_cached(address, len) {
                Some(p) => d.touch(Domain::Buffer, access, p.gpu, len.min(p.left as u64)),
                None => d.stop(format!("root view with no wrap, {access:?}")),
            }
        }
        d
    }

    /// Mirrors changed `slots` of `twin` and notes what the draw needs of
    /// them at once: the depth twins it reads and the copy-back textures it
    /// writes (mac: from their view records where `crate::put_off` put the
    /// slots off to the heap sync).
    fn mirror_slots(&mut self, twin: &crate::descriptor::metal::MetalHeap, slots: &mut [(u32, u64)]) {
        // mac: the recording thread's time in its slots, sampled (`VICTORY_METAL_FRAME_THREAD=1`, log only).
        let timed = crate::metal::frame_thread::slots_timer();
        let made = twin.sync_indices(slots);
        crate::metal::frame_thread::slots_timed(timed);
        match made {
            None => {
                for &(idx, _) in slots.iter() {
                    if let Some(dt) = twin.depth_at(idx) {
                        self.pending_twin_uses.push(dt);
                    }
                    if let Some(res) = twin.texback_at(idx) {
                        self.note_texback(res);
                    }
                }
            }
            Some(uses) => {
                self.put_off_any = true;
                for (depth, texback) in uses {
                    if let Some(dt) = depth {
                        self.pending_twin_uses.push(dt);
                    }
                    if let Some(res) = texback {
                        self.note_texback(res);
                    }
                }
            }
        }
    }

    fn root_view_value(&self, dword: u32, place: Option<crate::metal::memory::Place>) -> Option<u32> {
        if dword == victory_shader::emit::ROOT_VIEW_OFFSET {
            return Some(place.map_or(0, |p| p.wrap_offset as u32));
        }
        let uav = u32::from(dword == victory_shader::emit::ROOT_UAV_VIEW);
        Some(self.view_twin().and_then(|t| t.pair_index(place.and_then(|p| p.id))).map_or(0, |index| index + uav))
    }

    /// A user-data dword as the D3D12 path computes it (`draw::State::user_value`).
    fn user_value(&mut self, compute: bool, slot: u8, root: RootType, dword: u32) -> Option<u32> {
        let roots_i = usize::from(compute);
        Some(match (self.roots[roots_i].get(usize::from(slot)), root) {
            (_, RootType::Other(victory_shader::emit::USER_DISPATCH_THREADS)) => {
                self.thread_counts.get(dword as usize).copied().unwrap_or(0)
            }
            // mac: the host's frame time, as f32 bits (`crate::exposure_rate`).
            (_, RootType::Other(victory_shader::emit::USER_FRAME_SECONDS)) => crate::exposure_rate::step_bits(),
            // A root view the shader reads through the heap
            // (`victory_shader::emit`, "Root SRVs and root UAVs"): the raw
            // view of the wrap (or contiguous multi-wrap span) holding the
            // root address, which the view heap's twin keeps in its pairs,
            // and the address's offset in it. No wrap holds it: the null pair,
            // which reads 0.
            (Some(Root::View(address)), RootType::Descriptor)
                if dword == victory_shader::emit::ROOT_SRV_VIEW
                    || dword == victory_shader::emit::ROOT_UAV_VIEW
                    || dword == victory_shader::emit::ROOT_VIEW_OFFSET =>
            {
                let address = *address;
                if address != 0 {
                    crate::metal::pages::name_holding(address, 1);
                }
                let place = (address != 0).then(|| self.translate_root_view_cached(address)).flatten();
                return self.root_view_value(dword, place);
            }
            (Some(Root::View(address)), RootType::Descriptor) if dword < 2 => {
                // The shader reads title memory there through the page table:
                // named, as the D3D12 path makes sure a copy holds it.
                if dword == 0 && *address != 0 {
                    crate::metal::pages::name_holding(*address, 1);
                }
                (address >> (32 * dword)) as u32
            }
            (Some(Root::Table(handle)), RootType::Table) => {
                self.heap_of(*handle).map_or(0, |(start, _)| (handle - start) as u32)
            }
            (Some(Root::Constants(c)), RootType::Constants) => c.get(dword as usize).copied().unwrap_or(0),
            _ => 0,
        })
    }

    /// Opens the render pass the targets need, unless it is open.
    fn pass(&mut self) -> bool {
        // mac (`VICTORY_LIGHT_SETS`, log only; one load without it): W's pass targets, written.
        if super::light_sets::on() {
            use super::light_sets::Access;
            let targets: Vec<(u64, Access)> =
                self.colors.iter().flatten().map(|r| r.resource).chain(self.depth.map(|r| r.resource)).map(|r| (r as usize as u64, Access::Written)).collect();
            self.light.wrote("pass", &targets, &[]);
            // mac (`VICTORY_FRAME_SEAM`, log only): and the draw's vertex and index buffers, read.
            if super::frame_seam::on() {
                let vertex = self.vertex.iter().flatten().map(|v| (v.address, u64::from(v.size)));
                let buffers: Vec<(u64, u64, Access)> =
                    vertex.chain(self.index.map(|(va, size, _)| (va, u64::from(size)))).filter(|&(va, size)| va != 0 && size != 0).map(|(va, size)| (va, size, Access::Read)).collect();
                self.light.seam.wrote("draw buffers", &[], &buffers);
            }
        }
        let mut no_target_size = (0, 0);
        if self.colors.iter().all(|c| c.is_none()) && self.depth.is_none() {
            no_target_size = self
                .viewports
                .first()
                .map(|v| ((v[0] + v[2]).ceil().clamp(0.0, 16384.0) as u32, (v[1] + v[3]).ceil().clamp(0.0, 16384.0) as u32))
                .filter(|&(w, h)| w > 0 && h > 0)
                .or_else(|| {
                    self.scissors
                        .first()
                        .map(|s| ((s[0] + s[2]).min(16384), (s[1] + s[3]).min(16384)))
                        .filter(|&(w, h)| w > 0 && h > 0)
                })
                .unwrap_or((0, 0));
        }
        let key = PassKey {
            colors: std::array::from_fn(|i| self.colors.get(i).copied().flatten().map(|r| r.key())),
            depth: self.depth.map(|r| r.key()),
            no_target_size,
        };
        if self.pass == Some(key) {
            return true;
        }
        // (A barrier owed waits for the clears this pass may take.)
        self.end_pass_only();
        let mut color_meta: Vec<Option<(Attachment, Arc<MetalTexture>, u32, u64)>> = Vec::with_capacity(self.colors.len());
        let mut size = (0, 0);
        let mut layers = u32::MAX;
        let mut back_colors = Vec::new();
        for record in &self.colors {
            match record.and_then(|r| attachment(&r, false).map(|x| (r.resource, x))) {
                Some((res, (a, t, dims, slice_count, view_format))) => {
                    // What every target holds, as D3D12 renders only
                    // there (a store past a smaller target faults).
                    size = smallest(size, dims);
                    let eff_layers = if t.kind == crate::metal::texture::kind::THREE && a.slice > 0 { 1 } else { slice_count };
                    layers = layers.min(eff_layers);
                    t.written.store(crate::frame::current(), Ordering::Relaxed);
                    crate::metal::texture::note_target(&t);
                    if t.wide_r8() {
                        crate::metal::wide_r8::note(crate::metal::wide_r8::Left::Drawn, u64::from(t.width), u64::from(t.height));
                    }
                    if crate::texback::wanted(res) {
                        back_colors.push(res);
                    }
                    color_meta.push(Some((a, t, slice_count, view_format)));
                }
                None => color_meta.push(None),
            }
        }
        for res in back_colors {
            self.note_texback(res);
        }
        let depth = self.depth.and_then(|r| {
            let (_, words) = r.key();
            let (a, t, dims, slice_count, view_format) = attachment(&r, true)?;
            let has_stencil = format::has_stencil(t.format);
            let read_only = words[0] != 0 && (words[3] & 1 != 0) && (!has_stencil || (words[3] & 2 != 0));
            Some((a, t, dims, slice_count, view_format, has_stencil, !read_only))
        });
        if let Some((_, ref t, _, _, _, _, writes)) = depth {
            self.use_depth_twin(t, crate::metal::texture::DEPTH, writes);
        }
        // mac (VICTORY_METAL_MESH_PULL with position invariance): every
        // pass's use of its depth target is noted (`Recording::pull_variant`).
        if crate::pipeline::mesh_pull()
            && crate::pipeline::pull_invariant()
            && let Some((_, t, ..)) = depth.as_ref()
        {
            let _ = t.depth_alone(color_meta.iter().any(Option::is_some));
        }
        let mut depth = depth.map(|(a, t, dims, slice_count, view_format, stencil, _)| {
            size = smallest(size, dims);
            let eff_layers = if t.kind == crate::metal::texture::kind::THREE && a.slice > 0 { 1 } else { slice_count };
            layers = layers.min(eff_layers);
            (a, t, view_format, stencil)
        });
        if layers == u32::MAX || layers == 0 {
            layers = 1;
        }
        let past_passes = self.clears_past_passes();
        // What this pass draws to, as the title's views name it (below they
        // may become views of their own).
        let drawn: Vec<Drawn> = if past_passes && !self.pending_clears.is_empty() {
            let records = self.colors.iter().map(|&r| (r, false)).chain([(self.depth, true)]);
            records
                .filter_map(|(r, depth)| {
                    let r = r?;
                    let (a, t, _, slices, _) = attachment(&r, depth)?;
                    Some((t, a.level, a.slice, slices, crate::resource::texture_span(r.resource)?))
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut colors = Vec::with_capacity(color_meta.len());
        for entry in color_meta {
            let (a, clear_color) = match entry {
                Some((mut a, t, slice_count, view_format)) => {
                    let orig_tex = a.texture;
                    let orig_slice = a.slice;
                    let mut cval = [0.0; 4];
                    if let Some(pos) = self.pending_clears.iter().position(|c| {
                        !c.depth
                            && c.a.texture == orig_tex
                            && c.a.level == a.level
                            && c.a.slice == orig_slice
                            && c.slice_count == slice_count
                            && slice_count == layers
                    }) {
                        let c = self.pending_clears.remove(pos);
                        crate::metal::clear_stats::taken(usize::from(past_passes), c.past_pass);
                        a.load = 1;
                        cval = c.color;
                    }
                    if layers > 1 && a.slice > 0 {
                        if let Some(v) = t.view((view_format, t.kind, 0, t.mips, u32::from(a.slice), layers, 0)) {
                            a.texture = v.handle;
                            a.slice = 0;
                        } else {
                            layers = 1;
                        }
                    }
                    self.current.keep.push(t);
                    (a, cval)
                }
                None => (Attachment::default(), [0.0; 4]),
            };
            colors.push((a, clear_color));
        }
        let depth = depth.take().map(|(mut a, t, view_format, stencil)| {
            let orig_tex = a.texture;
            let orig_slice = a.slice;
            let mut d_load = 0u8;
            let mut s_load = 0u8;
            let mut dval = 1.0f32;
            let mut sval = 0u8;
            if let Some(pos) = self.pending_clears.iter().position(|c| {
                c.depth
                    && c.a.texture == orig_tex
                    && c.a.level == a.level
                    && c.a.slice == orig_slice
                    && c.slice_count == layers
            }) {
                let c = self.pending_clears.remove(pos);
                crate::metal::clear_stats::taken(usize::from(past_passes), c.past_pass);
                if c.flags & 1 != 0 {
                    d_load = 1;
                    dval = c.dval;
                }
                if c.flags & 2 != 0 {
                    s_load = 1;
                    sval = c.sval;
                }
            }
            if layers > 1 && a.slice > 0 {
                if let Some(v) = t.view((view_format, t.kind, 0, t.mips, u32::from(a.slice), layers, 0)) {
                    a.texture = v.handle;
                    a.slice = 0;
                } else {
                    layers = 1;
                }
            }
            self.current.keep.push(t);
            let d = Attachment { load: d_load, ..a };
            let s = Attachment { load: s_load, ..a };
            (d, dval, stencil.then_some((s, sval)))
        });
        // Flush any remaining unmatched pending clears before starting this pass.
        if !self.pending_clears.is_empty() {
            let rest = std::mem::take(&mut self.pending_clears);
            let after_barrier = rest.iter().filter(|c| c.barrier).count() as u64;
            // VICTORY_METAL_CLEAR_PAST_PASS: those this pass has nothing to
            // do with wait on. (None with a barrier owed: it is since them.)
            let waits: Vec<bool> = rest
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let alone = |(k, o): (usize, &PendingClear)| k == i || !o.meets(&c.tex, c.a.level, c.a.slice, c.slice_count);
                    past_passes && c.may_wait_past(&drawn) && rest.iter().enumerate().all(alone)
                })
                .collect();
            let mut waits = waits.into_iter();
            let (mut keep, flush): (Vec<_>, Vec<_>) = rest.into_iter().partition(|_| waits.next() == Some(true));
            debug_assert!(keep.is_empty() || !self.clears_owed);
            let all = (keep.len() + flush.len()) as u64;
            let again = keep.iter().filter(|c| c.past_pass).count() as u64;
            crate::metal::clear_stats::met_other_pass(usize::from(past_passes), after_barrier, all - after_barrier, keep.len() as u64 - again);
            for c in &mut keep {
                c.past_pass = true;
            }
            self.pending_clears = keep;
            if !flush.is_empty() {
                self.emit_clears(flush, ClearWhy::OtherPass);
            }
        }
        // VICTORY_METAL_CLEAR_PAST_BARRIER: the barrier owed, after the
        // clears it follows and before this pass, which took its own.
        if std::mem::take(&mut self.clears_owed) {
            self.current.stream.barrier();
        }
        if colors.iter().all(|(a, _)| a.texture == 0) && depth.is_none() {
            if no_target_size == (0, 0) {
                return false;
            }
            size = no_target_size;
            colors.clear();
            layers = 1;
        }
        // mac (`VICTORY_METAL_FENCE_DEPS=check`, log only; one load without it): a pass ends the run
        // of dispatches before it, and its targets are the series' (`crate::metal::fence_deps`).
        if crate::metal::fence_deps::check() {
            let targets = self.colors.iter().flatten().map(|c| c.resource).chain(self.depth.map(|d| d.resource));
            let targets: Vec<(usize, crate::metal::fence_deps::Place)> = targets.map(|res| (res as usize, fence_place(res as usize))).collect();
            self.fence_runs.pass(targets.into_iter());
        }
        // mac (`VICTORY_METAL_FENCE_DEPS=causes`, log only; one load without it): the same, for the causes.
        if crate::metal::fence_causes::on() {
            let targets = self.colors.iter().flatten().map(|c| c.resource).chain(self.depth.map(|d| d.resource));
            let targets: Vec<(usize, crate::metal::fence_deps::Place)> = targets.map(|res| (res as usize, fence_place(res as usize))).collect();
            self.fence_causes.pass(targets.iter().copied());
            self.current.journal.push(crate::metal::barrier_journal::Event::Drawn(targets));
            for c in self.colors.iter().flatten() {
                if let Some(t) = crate::metal::texture::texture(c.resource) {
                    crate::metal::barrier_journal::colour_drawn(&t);
                }
            }
        }
        self.current.stream.pass(
            &colors,
            depth.as_ref().map(|&(d, dval, _)| (d, dval)),
            depth.as_ref().and_then(|&(_, _, s)| s),
            size,
            1,
            layers,
        );
        // mac (VICTORY_METAL_MERGE_PASSES, read by the bridge): a depth view
        // with D3D12_DSV_FLAG_READ_ONLY_DEPTH, whose pass may sample the
        // depth it is bound to.
        if depth.is_some()
            && self.depth.is_some_and(|r| {
                let (_, words) = r.key();
                words[0] != 0 && words[3] & 1 != 0
            })
        {
            self.current.stream.pass_reads_depth();
        }
        self.pass = Some(key);
        self.reset_pass_state();
        true
    }

    /// Records the draw's state and arguments; false if it cannot draw.
    fn bind_draw(&mut self) -> Option<&'static crate::pipeline::metal::MetalPipeline> {
        self.bind_draw_rects(None)
    }

    /// mac (`VICTORY_WIRE_OVERLAY`, one load of the pipeline's flag without it; from WinMac 0e60f97): keeps
    /// a wire draw of `p` (its non-fragment arguments as just bound, and the draw `emit` records) on this
    /// segment, to be drawn again after the upscale. The draw itself stays in the G-buffer. Call right
    /// after the draw was bound (`stage_args` hold its arguments) and only for a draw that is not pulled.
    /// The title addresses in the copy are resolved again at its replay, and what they name is pinned
    /// then, as for any recorded command (the list's own pins hold them until the segment has run).
    fn capture_wire(&mut self, p: &'static crate::pipeline::metal::MetalPipeline, emit: &dyn Fn(&mut crate::metal::Stream)) {
        let Some(overlay) = p.wire.clone() else {
            return;
        };
        let heaps = self.heap_handles();
        let mut s = crate::metal::Stream::default();
        for (stage, args, fixes) in &self.stage_args[..p.stages.len().min(self.stage_args.len())] {
            if *stage != RenderStage::Fragment {
                s.args(*stage, heaps, args);
                s.fix_bytes(fixes);
            }
        }
        emit(&mut s);
        self.current.wire_captures.push(Arc::new(crate::metal::wire_overlay::Capture { overlay, raster: p.raster, viewports: self.viewports.clone(), stream: s }));
    }

    /// [`Recording::bind_draw`] for a mesh draw; `pullable`: the draw has a
    /// shape the pull path takes (direct with groups in x alone, indirect
    /// with one record and no count). Also whether it is recorded as a
    /// pulled draw (`VICTORY_METAL_MESH_PULL`): then the pull variant's
    /// render pipeline is the one set, and the draw has the compute form's
    /// arguments (`Stream::pull_args`) in place of the mesh stage's.
    fn bind_mesh(&mut self, pullable: bool) -> Option<(&'static crate::pipeline::metal::MetalPipeline, bool)> {
        self.bind_draw_with(None, pullable, false)
    }

    /// [`Recording::bind_mesh`] for a direct draw (`DispatchMesh`), the kind [`Recording::capture_wire`]
    /// keeps. mac (`VICTORY_WIRE_OVERLAY=1`): a pipeline with an overlay variant is not pulled then
    /// ([`may_pull`]), so its draw has the mesh stage's own arguments and is kept.
    fn bind_mesh_direct(&mut self, pullable: bool) -> Option<(&'static crate::pipeline::metal::MetalPipeline, bool)> {
        self.bind_draw_with(None, pullable, true)
    }

    /// `VICTORY_METAL_MESH_PULL`: the bound mesh pipeline's pull variant, if
    /// a draw to the bound targets may be pulled: any targets where mesh
    /// and compute programs give the same positions, else only a depth
    /// target no pass with a colour target draws to
    /// (`crate::pipeline::pull_invariant`, `MetalTexture::depth_alone`).
    fn pull_variant(&mut self) -> Option<&'static crate::pipeline::metal::PullPipeline> {
        if !crate::pipeline::mesh_pull() {
            return None;
        }
        let pull = crate::pipeline::metal_pull(self.pipeline as This)?;
        let colours = self.colors.iter().any(Option::is_some);
        // VICTORY_METAL_MESH_PULL_SCOPE (a diagnostic): depth-only passes, or passes with a colour target.
        match crate::pipeline::pull_scope() {
            1 if colours => return None,
            2 if !colours => return None,
            _ => {}
        }
        if crate::pipeline::pull_invariant() {
            let (_, t, ..) = attachment(&self.depth?, true)?;
            if !t.depth_alone(colours) {
                return None;
            }
        }
        // `VICTORY_METAL_AB=lean`: the lean variant beside it, in the lists
        // of half B. (Without the halves the variant is the lean one itself.)
        match pull.lean.as_deref() {
            Some(lean) if self.lean_pulls() => Some(lean),
            _ => Some(pull),
        }
    }

    /// Records the draw's state and arguments; when `expand` is `Some((rects, first))`,
    /// expands per-vertex input-layout rectangle buffers (`p.rect_inputs`) into shared
    /// Metal staging buffers for a triangle-list draw of `rects * 6` vertices from 0.
    fn bind_draw_rects(&mut self, expand: Option<(u32, u32)>) -> Option<&'static crate::pipeline::metal::MetalPipeline> {
        self.bind_draw_with(expand, false, false).map(|(p, _)| p)
    }

    /// `direct`: a direct mesh draw ([`Recording::bind_mesh_direct`]).
    fn bind_draw_with(
        &mut self,
        expand: Option<(u32, u32)>,
        pullable: bool,
        direct: bool,
    ) -> Option<(&'static crate::pipeline::metal::MetalPipeline, bool)> {
        let Some(p) = crate::pipeline::metal_pipeline(self.pipeline as This).filter(|p| !p.compute) else {
            // mac: counted for the frame line (`skipped_unmade`, `skipped_refused`).
            crate::pipeline::note_left_out(self.pipeline as This);
            return None;
        };
        let pull = if may_pull(pullable, p.mesh, direct, p.wire.is_some()) { self.pull_variant() } else { None };
        self.pending_twin_uses.clear();
        let heaps = self.heap_handles_lean();
        // (Tests: what is kept is what would be found.)
        #[cfg(test)]
        assert_eq!(heaps, self.heap_handles(), "VICTORY_ARGS_LEAN: a draw's heap handles kept are not the ones found");
        let n_stages = p.stages.len();
        let mut stages = std::mem::take(&mut self.stage_args);
        if stages.len() < n_stages {
            stages.resize_with(n_stages, || (RenderStage::Vertex, Vec::new(), Vec::new()));
        }
        let mut ok_stages = true;
        for i in 0..n_stages {
            let stage = match p.stages[i].1 {
                Visibility::Pixel => RenderStage::Fragment,
                Visibility::Mesh => RenderStage::Mesh,
                // The converter's geometry emulation runs the vertex
                // program as an object program.
                _ if p.geometry.is_some() && !self.rect_draw => RenderStage::Object,
                _ => RenderStage::Vertex,
            };
            let entry = &mut stages[i];
            entry.0 = stage;
            // A pulled draw: the compute form's arguments for the mesh
            // stage's (the same resources, from the graphics roots).
            let made = match pull {
                Some(q) if stage == RenderStage::Mesh => self.arguments_into(&q.compute, 0, false, &mut entry.1, &mut entry.2),
                _ => self.arguments_into(p, i, false, &mut entry.1, &mut entry.2),
            };
            if !made {
                ok_stages = false;
                break;
            }
        }
        if !ok_stages {
            self.stage_args = stages;
            return None;
        }
        self.apply_pending_twin_uses();
        if !self.pass() {
            self.stage_args = stages;
            return None;
        }
        // Prepare any expanded rectangle vertex buffers before writing into stream.
        let mut expanded_slots: Vec<(u32, Handle, u32)> = Vec::new();
        if let Some((rects, first)) = expand {
            let Some(m) = crate::metal::metal() else {
                self.stage_args = stages;
                return None;
            };
            for slot in 0..16u32 {
                if p.vertex_slots & (1 << slot) == 0 {
                    continue;
                }
                let elems: Vec<(u32, u32)> = p
                    .rect_inputs
                    .iter()
                    .filter(|&&(s, _, _)| s == slot)
                    .map(|&(_, off, fmt)| (off, fmt))
                    .collect();
                if elems.is_empty() {
                    continue;
                }
                let Some(v) = self.vertex[slot as usize].filter(|v| v.address != 0 && v.stride > 0) else {
                    continue;
                };
                let stride = v.stride as usize;
                let out_bytes = (rects as usize).saturating_mul(6).saturating_mul(stride);
                if out_bytes == 0 {
                    continue;
                }
                let Some(buf) = m.new_buffer_from(out_bytes.next_multiple_of(65536), crate::metal::buffer_sources::Source::Expand) else {
                    self.stage_args = stages;
                    return None;
                };
                let src_va = v.address + u64::from(first) * u64::from(v.stride);
                self.current.rect_expands.push(RectExpand {
                    src_va,
                    dst_ptr: buf.cpu as *mut u8,
                    rects: rects as usize,
                    stride,
                    elements: elems,
                    handle: buf.handle,
                });
                expanded_slots.push((slot, buf.handle, v.stride));
            }
        }
        let s = &mut self.current.stream;
        let handle = match p.rect_vertex {
            Some(h) if self.rect_draw => h,
            _ => pull.map_or(p.handle, |q| q.render),
        };
        if self.pass_rpipe != Some((handle, p.depth)) {
            s.render_pipeline(handle, p.depth);
            self.pass_rpipe = Some((handle, p.depth));
            // mac (`VICTORY_METAL_FENCE_DEPS=check`, log only; one load without it): the signs of the
            // programs the series' draws run (`crate::metal::fence_deps`).
            if crate::metal::fence_deps::check() {
                self.fence_runs.drawn(fence_draw_signs(p));
            }
            // mac (`VICTORY_METAL_FENCE_DEPS=causes`, log only; one load without it): the same, for the journal.
            if crate::metal::fence_causes::on() {
                self.current.journal.push(crate::metal::barrier_journal::Event::Signs(fence_draw_signs(p)));
            }
        }
        let r = p.raster;
        let rkey = (r.cull, r.winding, r.fill, r.bias.map(f32::to_bits), r.clip);
        if self.pass_raster != Some(rkey) {
            s.raster(r.cull, r.winding, r.fill, r.bias, r.clip);
            self.pass_raster = Some(rkey);
        }
        if self.pass_vp_dirty && !self.viewports.is_empty() {
            s.viewports(&self.viewports);
            self.pass_vp_dirty = false;
        }
        if self.pass_sc_dirty && !self.scissors.is_empty() {
            s.scissors(&self.scissors);
            self.pass_sc_dirty = false;
        }
        if self.pass_blend_dirty {
            s.blend_color(self.blend);
            self.pass_blend_dirty = false;
        }
        if self.pass_sref_dirty {
            s.stencil_ref(self.stencil, self.stencil);
            self.pass_sref_dirty = false;
        }
        // An input layout's slots: the title's buffers in title memory; a
        // slot left unbound reads zeros, as on D3D12. Skip re-emitting when
        // all needed slots were already emitted in this open pass and did not change.
        let need_vb = p.vertex_slots != 0
            && (expand.is_some() || (self.pass_vb_valid & p.vertex_slots) != p.vertex_slots);
        if need_vb {
            let zeros = crate::metal::pages::zeros().unwrap_or(0);
            let mut fixes = [(0usize, 0u64, 0u64); 16];
            let mut n_fixes = 0usize;
            let mut buffers = [(0u32, 0 as Handle, 0u64, 0u32); 16];
            let mut n_bufs = 0usize;
            for slot in 0..16u32 {
                if p.vertex_slots & (1 << slot) == 0 {
                    continue;
                }
                let k = n_bufs;
                buffers[n_bufs] = if let Some(&(_, handle, stride)) = expanded_slots.iter().find(|&&(es, _, _)| es == slot) {
                    (slot, handle, 0, stride)
                } else {
                    let v = self.vertex[slot as usize].filter(|v| v.address != 0);
                    let place = v
                        .inspect(|v| crate::metal::pages::name_holding(v.address, u64::from(v.size)))
                        .and_then(|v| Some((self.translate_cached(v.address, u64::from(v.size))?, v.stride)));
                    match (place, v) {
                        (Some((p, stride)), Some(v)) => {
                            fixes[n_fixes] = (k, v.address, u64::from(v.size));
                            n_fixes += 1;
                            (slot, p.handle, p.offset, stride)
                        }
                        _ => (slot, zeros, 0, 0),
                    }
                };
                n_bufs += 1;
            }
            let s = &mut self.current.stream;
            s.vertex_buffers(&buffers[..n_bufs]);
            // Per buffer k: its handle and offset, operands 2 + 4k and 3 + 4k.
            for &(k, va, len) in &fixes[..n_fixes] {
                s.fix_place(2 + 4 * k, 3 + 4 * k, va, len);
            }
            if expand.is_some() {
                self.pass_vb_valid &= !p.vertex_slots;
            } else {
                self.pass_vb_valid |= p.vertex_slots;
            }
        }
        let s = &mut self.current.stream;
        for (stage, args, fixes) in &stages[..n_stages] {
            match pull {
                Some(q) if *stage == RenderStage::Mesh => {
                    let merged = q.merged.as_ref().map_or(0, |m| m.handle);
                    s.pull_args(heaps, args, q.record_at, q.ring_at, q.compute.handle, q.stride, q.compute.threads, merged, q.user, q.names)
                }
                _ => s.args(*stage, heaps, args),
            }
            s.fix_bytes(fixes);
        }
        self.stage_args = stages;
        if crate::ambient_estimate::on()
            && crate::pipeline::ambient_role(self.pipeline as This) & crate::ambient::DRAWS_SKY != 0
            && let Some(Some(sky)) = self.colors.first()
        {
            crate::ambient_estimate::metal_sky_drawn(sky.resource);
        }
        Some((p, pull.is_some()))
    }

    /// Runs `VICTORY_AMBIENT=estimate` passes on Metal right after matching
    /// compute dispatches (matching `draw::State::ambient`).
    fn ambient(&mut self, p: &crate::pipeline::metal::MetalPipeline) {
        use crate::descriptor::View;
        use victory_shader::native::ResourceType;
        if !crate::ambient_estimate::on() {
            return;
        }
        let role = crate::pipeline::ambient_role(self.pipeline as This);
        let estimate = crate::ambient_estimate::roles();
        if role & (crate::ambient::RESOLVES | crate::ambient::ENDS_REFLECTIONS | estimate) == 0 {
            return;
        }
        let Some((shader, _)) = p.stages.first() else { return };
        let Some(translated) = shader.translated() else { return };
        let image = |kind: ResourceType, (slot, offset): (u8, u32)| -> Option<This> {
            translated.used.iter().find(|u| {
                u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            })?;
            let Some(Root::Table(table)) = self.roots[1].get(usize::from(slot)) else {
                return None;
            };
            let pin = crate::descriptor::view(table + u64::from(offset) * 4)?;
            let placed = crate::descriptor::host::placed_texture(&pin);
            let texture = match (placed.as_ref().unwrap_or(&pin), kind) {
                (&View::Unordered(r, ..), ResourceType::Uav) => r,
                (&View::Shader(r, _), ResourceType::Srv) => r,
                _ => 0,
            };
            (texture != 0).then_some(texture as This)
        };
        let s = &mut self.current.stream;
        let k = &mut self.current.keep;
        if role & crate::ambient_estimate::KEEPS != 0 {
            if let Some(radiance) = image(ResourceType::Uav, crate::ambient_estimate::RADIANCE) {
                crate::ambient_estimate::metal_keep(s, k, radiance);
            }
        } else if role & crate::ambient_estimate::LIGHTS_AIR != 0 {
            if let Some(scattered) = image(ResourceType::Uav, crate::ambient_estimate::AIR) {
                crate::ambient_estimate::metal_air(s, k, scattered);
            }
        } else if role & crate::ambient::RESOLVES != 0 {
            if let Some(light) = image(ResourceType::Uav, crate::ambient::LIGHT) {
                let depth = image(ResourceType::Srv, crate::ambient::DEPTH);
                crate::ambient_estimate::metal_raise(s, k, light, depth);
            }
        } else if let Some(reflections) = image(ResourceType::Uav, crate::ambient::REFLECTIONS) {
            crate::ambient_estimate::metal_hold(s, k, reflections);
        }
    }

    /// Clears or scales the 3D ray-traced alpha-light volume right after
    /// `CS_SpatialFilterAlpha` (`VICTORY_ALPHA_LIGHT`, matching `draw::State::alpha_light`).
    /// mac (`VICTORY_METAL_INIT_PROBE_RAYS=1`, off by default): before the
    /// screen probes' EvaluateRayRequests, on a frame whose ActivateRays is
    /// left out (`VICTORY_RAY_SKIP` with activate) and whose builder does not
    /// run, its direction buffer (table 1, byte 416, a uint a ray) is zeroed,
    /// as ActivateRays would leave it: else it holds what the memory last
    /// held (hits of another pass), which it takes for rays, and reflections
    /// get coloured specks. From the WinMac port's #202 (GPL-3.0).
    fn init_probe_rays(&mut self, p: &crate::pipeline::metal::MetalPipeline) {
        use crate::descriptor::View;
        let Some((shader, _)) = p.stages.first() else { return };
        // CS_ScreenProbes_EvaluateRayRequests, without and with ray binning.
        if !matches!(shader.hash.as_str(), "aff1236477734c5c" | "cb6adcc6da2613ff") {
            return;
        }
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let on = *ON.get_or_init(|| {
            let on = crate::switch::on("VICTORY_METAL_INIT_PROBE_RAYS");
            if on {
                tracing::info!(
                    "VICTORY_METAL_INIT_PROBE_RAYS=1: with ActivateRays left out, EvaluateRayRequests' directions are zeroed first"
                );
            }
            on
        });
        if !on
            || crate::ray_skip::parts_at(false) & crate::ray_skip::ACTIVATE == 0
            || crate::pipeline::builder_runs()
        {
            return;
        }
        let Some(&Root::Table(table)) = self.roots[1].get(1) else { return };
        let Some(view) = crate::descriptor::view(table + 416) else { return };
        if !matches!(&*view, View::Unordered(..) | View::Placed(true, ..)) {
            return;
        }
        let Some((va, size)) = crate::descriptor::host::buffer_range(&view) else { return };
        self.clear_probe_directions(va, size);
    }

    /// Zeroes `size` bytes of title memory at `va` on the GPU, between
    /// barriers: 128 directions of 4 bytes a probe, at most 16 MiB, all in
    /// one wrap; else nothing.
    fn clear_probe_directions(&mut self, va: u64, size: u64) {
        if size == 0 || !size.is_multiple_of(128 * 4) || size > 16 << 20 {
            return;
        }
        let Some(place) = self.translate_cached(va, size) else { return };
        if (place.left as u64) < size {
            return;
        }
        let stream = &mut self.current.stream;
        stream.barrier();
        stream.fill(place.handle, place.offset, size, 0);
        stream.fix_place(0, 1, va, size);
        stream.barrier();
        self.current.gpu_writes.push((va as usize, size as usize));
        // mac (`VICTORY_LIGHT_SETS`, log only): our own clear in W.
        if super::light_sets::on() {
            self.light.wrote("clear", &[], &[(va, size, super::light_sets::Access::Written)]);
        }
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::info!(size, "metal: probe ray directions zeroed before EvaluateRayRequests"));
    }

    fn alpha_light(&mut self, p: &crate::pipeline::metal::MetalPipeline) {
        use crate::descriptor::View;
        use victory_shader::native::ResourceType;
        if !crate::pipeline::alpha_light(self.pipeline as This) {
            return;
        }
        let Some(mode) = crate::alpha_light::mode() else { return };
        let Some((shader, _)) = p.stages.first() else { return };
        let Some(translated) = shader.translated() else { return };
        let (slot, offset) = crate::alpha_light::VOLUME;
        let used = translated.used.iter().any(|u| {
            u.kind == ResourceType::Uav && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
        });
        if !used {
            return;
        }
        let Some(Root::Table(table)) = self.roots[1].get(usize::from(slot)) else { return };
        let Some(pin) = crate::descriptor::view(table + u64::from(offset) * 4) else { return };
        let placed = crate::descriptor::host::placed_texture(&pin);
        let volume = match placed.as_ref().unwrap_or(&pin) {
            &View::Unordered(r, ..) if r != 0 => r as This,
            _ => return,
        };
        let Some(t) = crate::metal::texture::texture(volume) else { return };
        if t.kind != crate::metal::texture::kind::THREE || !format::shader_writable(t.format) {
            return;
        }
        let (op_mode, values) = match mode {
            crate::alpha_light_set::Mode::Clear => (7u64, [0u32; 4]),
            crate::alpha_light_set::Mode::Scale(s) => (10u64, [s.to_bits(), 0, 0, 0]),
        };
        self.current.stream.clear_uav(
            op_mode,
            t.handle,
            0,
            u64::from(t.width) | (u64::from(t.height) << 32),
            u64::from(t.depth_or_layers.max(1)),
            values,
        );
        self.current.keep.push(t);
    }
}

/// A render-target or depth record's attachment: its texture (or a view in
/// the record's format), level and slice, with the texture and its level's size.
/// The level, first slice (or 3D depth plane) and slice count a render target
/// view (`depth` false) or depth view description names: `words` as
/// [`RtvRecord::key`] gives them (described flag, then the view).
fn view_subresources(words: &[u32; 7], depth: bool, total_slices: u32) -> (u32, u32, u32) {
    let total = total_slices.max(1);
    if words[0] == 0 {
        return (0, 0, total);
    }
    let count = |raw: u32, first: u32| {
        let avail = total.saturating_sub(first).max(1);
        if raw == 0 || raw == u32::MAX { avail } else { raw.min(avail) }
    };
    if depth {
        // D3D12_DEPTH_STENCIL_VIEW_DESC: format, dimension, flags, then
        // 1D and 2D (mip), 1D and 2D arrays (mip, first slice, slices),
        // 2D multisample (nothing), its array (first slice, slices).
        return match words[2] {
            2 | 4 => (words[4], words[5], count(words[6], words[5])),
            5 => (0, 0, 1),
            6 => (0, words[4], count(words[5], words[4])),
            _ => (words[4], 0, 1),
        };
    }
    // D3D12_RENDER_TARGET_VIEW_DESC: format, dimension, then 1D (mip),
    // 2D (mip, plane), 1D and 2D arrays and 3D (mip, first slice or depth
    // plane, slices), 2D multisample (nothing), its array (first slice, slices).
    match words[2] {
        3 | 5 | 8 => (words[3], words[4], count(words[5], words[4])),
        6 => (0, 0, 1),
        7 => (0, words[3], count(words[4], words[3])),
        _ => (words[3], 0, 1),
    }
}

#[cfg(test)]
fn view_level_and_slice(words: &[u32; 7], depth: bool) -> (u32, u32) {
    let (level, slice, _) = view_subresources(words, depth, 1);
    (level, slice)
}

/// Render target and depth views refused for naming a level or slice their
/// texture has not (a pass with one faults the GPU).
static OUT_OF_RANGE_VIEWS: AtomicU64 = AtomicU64::new(0);

fn attachment(r: &RtvRecord, depth: bool) -> Option<(Attachment, Arc<MetalTexture>, (u32, u32), u32, u64)> {
    let t = crate::metal::texture::texture(r.resource)?;
    let (_, words) = r.key();
    let (described, format) = (words[0] != 0, words[1]);
    // Probe level first so 3D depth-plane count uses that mip's depth.
    let (level_probe, _, _) = view_subresources(&words, depth, 1);
    let slices = if t.kind == crate::metal::texture::kind::THREE {
        (t.depth_or_layers >> level_probe).max(1)
    } else {
        t.depth_or_layers.max(1)
    };
    let (level, slice, slice_count) = view_subresources(&words, depth, slices);
    // Metal renders only into textures made to be rendered into.
    if t.usage & 4 == 0 {
        if OUT_OF_RANGE_VIEWS.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(depth, ?words, usage = t.usage, "metal: a target view of a texture not made for rendering");
        }
        return None;
    }
    if level >= t.mips.max(1) || slice >= slices {
        if OUT_OF_RANGE_VIEWS.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::warn!(depth, ?words, mips = t.mips, slices, "metal: a target view past its texture");
        }
        return None;
    }
    let view_format = if described && format != 0 && !format::has_depth(t.format) {
        format::pixel(crate::resource::pc_format(format))
    } else {
        t.format
    };
    // mac (`VICTORY_METAL_R8_ATOMICS`): the format a target kept wide has.
    let view_format = if t.wide_r8() { crate::metal::wide_r8::view_format(view_format)? } else { view_format };
    let texture = if view_format == t.format {
        t.handle
    } else {
        let view_slices = if t.kind == crate::metal::texture::kind::THREE { 1 } else { t.depth_or_layers.max(1) };
        t.view((view_format, t.kind, 0, t.mips, 0, view_slices, 0))?.handle
    };
    let size = ((t.width >> level).max(1), (t.height >> level).max(1));
    Some((Attachment { texture, level: level as u16, slice: slice as u16, load: 0, store: 0 }, t, size, slice_count, view_format))
}

/// The smaller of two sizes in each dimension, (0, 0) taken as none yet.
fn smallest(a: (u32, u32), b: (u32, u32)) -> (u32, u32) {
    if a == (0, 0) { b } else { (a.0.min(b.0), a.1.min(b.1)) }
}

/// The console's rectangle lists: three corners each, the fourth added by
/// the pipeline's geometry program.
const RECTANGLE_LIST: u32 = 17;

/// `D3D_PRIMITIVE_TOPOLOGY` as `MTLPrimitiveType`. The console's triangle
/// fans, line loops, quads and quad strips are drawn as triangle lists, as
/// the D3D12 path draws them; rectangle lists only through a pipeline with a
/// geometry program ([`Recording::geometry_draw`]).
fn primitive(topology: u32) -> Option<u64> {
    match topology {
        1 => Some(0),
        2 => Some(1),
        3 => Some(2),
        4 | 6 | 18 | 19 | 20 => Some(3),
        5 => Some(4),
        _ => None,
    }
}

fn list_uploads(this: This) -> Vec<Arc<super::Upload>> {
    // SAFETY: called from the list's own methods.
    let list = unsafe { &*this.cast::<List>() };
    list.uploads.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

extern "system" fn close(this: This) -> crate::object::HRESULT {
    // mac (`VICTORY_HOLE_LISTS=1`, log only; one load without it): the calling thread's time here.
    let _ours = crate::metal::hole_lists::inside(crate::metal::hole_lists::Ours::Close);
    // mac: a probe of the frame's path (`VICTORY_DEBUG_DELAY_US`; one load without it).
    crate::debug_delay::here(crate::debug_delay::Place::Close);
    // mac: the threads that close lists (`VICTORY_METAL_FRAME_THREAD=1`, log only).
    crate::metal::frame_thread::closed();
    // mac: and for the write faults' waits by thread (`VICTORY_METAL_DELIVERY_LOG=1`, log only).
    crate::delivery_log::closed_list();
    let uploads = list_uploads(this);
    let mut put_off = false;
    let mut reset_at = None;
    let mut reset_cpu = None;
    with_state(this, |r| {
        put_off = std::mem::take(&mut r.put_off_any);
        reset_at = r.reset_at.take();
        reset_cpu = r.reset_cpu.take();
        // mac (`VICTORY_ARGS_PLAN`, log only): the list's calls made by the plan.
        plan::count(std::mem::take(&mut r.planned));
        // mac (`VICTORY_LIGHT_SETS`, log only): a chain of the light under way ends with the list.
        if crate::list::light_sets::on() {
            r.light.list_closed(&mut r.current.stream);
            r.chain_places.list_closed();
        }
        r.close_with(uploads);
        // mac (`VICTORY_HOLE_LISTS=1`, log only; `None` without it): the list is written now, and its last
        // segment, which nothing else holds yet, says how.
        if let Some(began) = r.began.take()
            && let Some(last) = r.done.last_mut().and_then(Arc::get_mut)
        {
            last.written = Some(began.closed());
        }
    });
    // mac (`VICTORY_METAL_CORE_WAIT=1`, log only): the thread's processor time inside the list.
    if let Some(at_reset) = reset_cpu {
        crate::metal::frame_thread::recorded_processor(at_reset);
    }
    // mac: a slow frame's parts (log only): the list's time by the clock, on this thread.
    if let Some(reset_at) = reset_at {
        // SAFETY: a plain query.
        let thread = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        let took = reset_at.elapsed();
        crate::slow_frame::recorded(thread, took);
        // And for the thread's own line (`VICTORY_METAL_FRAME_THREAD=1`, which is what reads the clock at Reset).
        crate::metal::frame_thread::add(crate::metal::frame_thread::Part::Recording, took);
    }
    // mac: the slots put off are made here when nothing holds them up, outside the list's lock (`VICTORY_MIRROR_PUT_OFF=1`);
    // with `VICTORY_PUT_OFF_CLOSE_LEAVES=1` they are left to the heap sync.
    if put_off {
        if crate::put_off::close_leaves() {
            crate::put_off::left_at_close(crate::put_off::Left::Switch);
        } else {
            let making = crate::metal::frame_thread::on().then(std::time::Instant::now);
            crate::descriptor::sync_put_off_at_close();
            if let Some(making) = making {
                crate::metal::frame_thread::add(crate::metal::frame_thread::Part::CloseSlots, making.elapsed());
            }
        }
    }
    crate::object::S_OK
}

extern "system" fn reset(this: This, _allocator: This, pipeline: This) -> crate::object::HRESULT {
    // Drop the list's upload references; any segments already submitted retain
    // their own `Arc<Upload>` clones until the GPU finishes running them.
    // SAFETY: called from the list's own methods.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    let old = std::mem::take(&mut *uploads.lock().unwrap_or_else(|e| e.into_inner()));
    // mac (`VICTORY_THREAD_PRIORITY=record`): the thread starts a recording; nothing without the switch.
    crate::title_recording();
    // mac (`VICTORY_METAL_CORE_WAIT=1`, log only): the thread's processor time, asked outside the list's lock.
    let reset_cpu = crate::metal::frame_thread::recording_processor();
    // mac (`VICTORY_HOLE_LISTS=1`, log only): and for the GPU's pauses.
    let began = crate::metal::hole_lists::began();
    with_state(this, |r| {
        let arg_buf = std::mem::take(&mut r.arg_buf);
        // mac (`VICTORY_ARGS_LEAN`): and the lean calls' buffers.
        let (lean_values, lean_places) = (std::mem::take(&mut r.lean_values), std::mem::take(&mut r.lean_places));
        let plan_changed = std::mem::take(&mut r.plan_changed);
        let stage_args = std::mem::take(&mut r.stage_args);
        // (The clock is read for the list's time only with `VICTORY_METAL_FRAME_THREAD=1`.)
        let reset_at = crate::metal::frame_thread::on().then(std::time::Instant::now);
        *r = Recording { pipeline: pipeline as usize, arg_buf, stage_args, reset_at, reset_cpu, began, lean_values, lean_places, plan_changed, ..Recording::new_list() };
    });
    // mac: `VICTORY_MASK_COUNT=1` (`crate::mask_count`): the list's mask is
    // full again, as the D3D12 host's reset says (the WinMac port's #77).
    if crate::mask_count::on() {
        crate::mask_count::reset(this, pipeline);
    }
    drop(old);
    crate::object::S_OK
}

extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> crate::object::HRESULT {
    reset(this, allocator, pipeline)
}

extern "system" fn set_pipeline(this: This, pipeline: This) {
    with_state(this, |r| r.pipeline = pipeline as usize);
    if crate::mask_count::on() {
        crate::mask_count::pipeline(this, pipeline);
    }
}

extern "system" fn topology(this: This, topology: u32) {
    with_state(this, |r| r.topology = topology);
}

extern "system" fn viewports(this: This, count: u32, viewports: *const D3D12_VIEWPORT) {
    if viewports.is_null() {
        return;
    }
    // SAFETY: the title passes `count` viewports.
    let v = unsafe { std::slice::from_raw_parts(viewports, count.min(16) as usize) };
    with_state(this, |r| {
        r.viewports.clear();
        r.viewports.extend(v.iter().map(|v| [v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth]));
        r.pass_vp_dirty = true;
    });
}

extern "system" fn scissors(this: This, count: u32, rects: *const RECT) {
    if rects.is_null() {
        return;
    }
    // SAFETY: the title passes `count` rectangles.
    let v = unsafe { std::slice::from_raw_parts(rects, count.min(16) as usize) };
    with_state(this, |r| {
        r.scissors.clear();
        r.scissors.extend(v.iter().map(|s| {
            let (left, top) = (s.left.max(0) as u32, s.top.max(0) as u32);
            [left, top, (s.right.max(0) as u32).saturating_sub(left), (s.bottom.max(0) as u32).saturating_sub(top)]
        }));
        r.pass_sc_dirty = true;
    });
}

extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    // SAFETY: four floats, or null for ones.
    let f = if factor.is_null() { [1.0; 4] } else { unsafe { *factor } };
    with_state(this, |r| {
        r.blend = f;
        r.pass_blend_dirty = true;
    });
}

extern "system" fn stencil_ref(this: This, reference: u32) {
    with_state(this, |r| {
        r.stencil = reference;
        r.pass_sref_dirty = true;
    });
}

extern "system" fn heaps(this: This, count: u32, heaps: *const This) {
    if heaps.is_null() {
        return;
    }
    // SAFETY: the title passes `count` heaps.
    let hs = unsafe { std::slice::from_raw_parts(heaps, count.min(2) as usize) };
    with_state(this, |r| {
        r.heaps = [0; 2];
        r.heap_spans = [None; 2];
        r.lean_heaps = None;
        for &h in hs {
            if h.is_null() {
                continue;
            }
            let heap = crate::descriptor::heap(h);
            let i = usize::from(heap.samplers());
            r.heaps[i] = h as usize;
            r.heap_spans[i] = heap.metal_span();
        }
    });
}

fn set_root(this: This, compute: bool, slot: u32, root: Root) {
    with_state(this, |r| {
        let roots = &mut r.roots[usize::from(compute)];
        if roots.len() <= slot as usize {
            roots.resize(slot as usize + 1, Root::None);
        }
        roots[slot as usize] = root;
    });
}

extern "system" fn compute_table(this: This, slot: u32, handle: u64) {
    set_root(this, true, slot, Root::Table(handle));
}

extern "system" fn graphics_table(this: This, slot: u32, handle: u64) {
    set_root(this, false, slot, Root::Table(handle));
}

fn constants(this: This, compute: bool, slot: u32, values: &[u32], offset: u32) {
    with_state(this, |r| {
        let roots = &mut r.roots[usize::from(compute)];
        if roots.len() <= slot as usize {
            roots.resize(slot as usize + 1, Root::None);
        }
        let mut c = match std::mem::take(&mut roots[slot as usize]) {
            Root::Constants(c) => c,
            _ => Vec::new(),
        };
        let end = offset as usize + values.len();
        if c.len() < end {
            c.resize(end, 0);
        }
        c[offset as usize..end].copy_from_slice(values);
        roots[slot as usize] = Root::Constants(c);
    });
}

extern "system" fn compute_constant(this: This, slot: u32, value: u32, offset: u32) {
    constants(this, true, slot, &[value], offset);
}

extern "system" fn graphics_constant(this: This, slot: u32, value: u32, offset: u32) {
    constants(this, false, slot, &[value], offset);
}

extern "system" fn compute_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    if !values.is_null() {
        // SAFETY: the title passes `count` values.
        constants(this, true, slot, unsafe { std::slice::from_raw_parts(values, count as usize) }, offset);
    }
}

extern "system" fn graphics_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    if !values.is_null() {
        // SAFETY: the title passes `count` values.
        constants(this, false, slot, unsafe { std::slice::from_raw_parts(values, count as usize) }, offset);
    }
}

extern "system" fn compute_view(this: This, slot: u32, address: u64) {
    set_root(this, true, slot, Root::View(address));
}

extern "system" fn graphics_view(this: This, slot: u32, address: u64) {
    set_root(this, false, slot, Root::View(address));
}

extern "system" fn index_buffer(this: This, view: *const IndexView) {
    // SAFETY: an index view or null.
    let v = (!view.is_null()).then(|| unsafe { view.read_unaligned() });
    with_state(this, |r| r.index = v.map(|v| (v.address, v.size, v.format)));
}

extern "system" fn vertex_buffers(this: This, start: u32, count: u32, views: *const VertexView) {
    // Translated vertex programs fetch from memory themselves; pipelines
    // with input layouts read these.
    with_state(this, |r| {
        for i in 0..count {
            let slot = (start + i) as usize;
            if slot < r.vertex.len() {
                // SAFETY: the title passes `count` views, or null to unbind.
                let next = (!views.is_null()).then(|| unsafe { views.add(i as usize).read_unaligned() });
                r.vertex[slot] = next;
                r.pass_vb_valid &= !(1u32 << slot);
            }
        }
    });
}

extern "system" fn targets(this: This, count: u32, handles: *const u64, one_range: i32, depth: *const u64) {
    let mut colors = Vec::with_capacity(count.min(8) as usize);
    for i in 0..count.min(8) as usize {
        let handle = if handles.is_null() {
            0
        } else if one_range != 0 {
            // SAFETY: the first handle; the others follow at the RTV step.
            unsafe { *handles + i as u64 * 128 }
        } else {
            // SAFETY: the title passes `count` handles.
            unsafe { *handles.add(i) }
        };
        colors.push(crate::descriptor::rtv_record(handle));
    }
    // SAFETY: a depth handle or null.
    let depth = (!depth.is_null()).then(|| crate::descriptor::dsv_record(unsafe { *depth })).flatten();
    with_state(this, |r| {
        r.colors = colors;
        r.depth = depth;
    });
}

impl Recording {
    /// Whether a draw of the bound pipeline's rectangle lists that is not
    /// indexed goes through its vertex program for them.
    fn rectangles_by_vertices(&mut self) -> bool {
        self.topology == RECTANGLE_LIST
            && crate::pipeline::metal_pipeline(self.pipeline as This).is_some_and(|p| p.rect_vertex.is_some())
            && self.rects_by_vertices()
    }

    /// Records `draw`, just recorded for the pipeline bound, again at the
    /// parts of a pixel `VICTORY_METAL_LIGHT_TILES` says, if the pipeline is one
    /// of those; the viewports are then as before.
    fn repeat_at_parts(&mut self, draw: impl Fn(&mut crate::metal::Stream)) {
        if self.viewports.is_empty() || !crate::pipeline::metal_pipeline(self.pipeline as This).is_some_and(|p| p.light_tiles) {
            return;
        }
        let s = &mut self.current.stream;
        for [dx, dy] in parts_of_a_pixel(crate::mac_switches::light_tile_steps()) {
            let moved: Vec<[f32; 6]> = self.viewports.iter().map(|v| [v[0] + dx, v[1] + dy, v[2], v[3], v[4], v[5]]).collect();
            s.viewports(&moved);
            draw(s);
        }
        s.viewports(&self.viewports);
    }

    /// DrawInstanced.
    fn draw(&mut self, vertices: u32, instances: u32, first: u32, first_instance: u32) {
        if self.topology == RECTANGLE_LIST
            && crate::pipeline::metal_pipeline(self.pipeline as This).is_some_and(|p| !p.rect_inputs.is_empty())
        {
            let rects = vertices / 3;
            if rects > 0 && instances > 0 && self.bind_draw_rects(Some((rects, first))).is_some() {
                self.current.stream.draw(3, 0, rects * 6, instances, first_instance);
            }
            return;
        }
        let Ok(geometry) = self.geometry_draw() else {
            return;
        };
        let Some(kind) = primitive(self.topology).or(geometry.map(|_| 3)) else {
            return;
        };
        self.rect_draw = geometry.is_some() && self.rectangles_by_vertices();
        let bound_pipeline = self.bind_draw();
        let bound = bound_pipeline.is_some();
        if std::mem::take(&mut self.rect_draw) {
            if bound && vertices >= 3 && instances > 0 {
                self.current.stream.draw(3, 0, vertices / 3 * 6, instances, first_instance);
            }
        } else if bound {
            match geometry {
                Some(sizes) => self.current.stream.draw_geometry(sizes, None, vertices, instances, first, 0, first_instance),
                None => {
                    self.current.stream.draw(kind, first, vertices, instances, first_instance);
                    self.repeat_at_parts(|s| s.draw(kind, first, vertices, instances, first_instance));
                    // mac (`VICTORY_WIRE_OVERLAY`): a wire's draw is kept for after the upscale.
                    if let Some(p) = bound_pipeline {
                        self.capture_wire(p, &|s: &mut crate::metal::Stream| s.draw(kind, first, vertices, instances, first_instance));
                    }
                }
            }
        }
    }

    /// Whether the draw goes through the pipeline's geometry program (its
    /// sizes), the input being triangles: a rectangle list, or a triangle
    /// list for a pipeline that has one. `None` for other draws; a
    /// rectangle list without a geometry program is dropped (counted).
    fn geometry_draw(&self) -> Result<Option<crate::metal::stream::GeometrySizes>, ()> {
        let sizes = crate::pipeline::metal_pipeline(self.pipeline as This).and_then(|p| p.geometry);
        match (self.topology, sizes) {
            (RECTANGLE_LIST, None) => Err(()),
            (RECTANGLE_LIST, Some(s)) => Ok(Some(s)),
            (t, Some(s)) if primitive(t) == Some(3) => Ok(Some(s)),
            _ => Ok(None),
        }
    }
}

extern "system" fn draw(this: This, vertices: u32, instances: u32, first: u32, first_instance: u32) {
    super::count_draw();
    super::count_masked(this);
    with(this, |r| r.draw(vertices, instances, first, first_instance));
}

/// Whether a draw may run as its pipeline's pull variant (`VICTORY_METAL_MESH_PULL`): a mesh draw of
/// the shape the pull takes (`pullable`). mac (`VICTORY_WIRE_OVERLAY=1`): but for a direct draw of a
/// pipeline that has an overlay variant (`wire`: only with that switch): pulled, its arguments would be
/// the compute form's and its vertices would live in the scratch ring for its own pass alone, so it
/// could not be kept and drawn again after the upscale (an owner's run of 22 December: the title's wires
/// are 218 to 278 direct mesh draws a frame of one pipeline, all pulled, none kept). An indirect draw is
/// pulled as ever: none is kept.
fn may_pull(pullable: bool, mesh: bool, direct: bool, wire: bool) -> bool {
    pullable && mesh && !(direct && wire)
}

/// Where in a pixel the draws of `VICTORY_METAL_LIGHT_TILES` are repeated: the
/// `n` x `n` places from edge to edge, without its middle, which the draw
/// itself has.
fn parts_of_a_pixel(n: u32) -> Vec<[f32; 2]> {
    if n < 2 {
        return Vec::new();
    }
    let step = |i: u32| i as f32 / (n - 1) as f32 - 0.5;
    (0..n * n).map(|i| [step(i % n), step(i / n)]).filter(|at| *at != [0.0; 2]).collect()
}

extern "system" fn draw_indexed(this: This, indices: u32, instances: u32, first: u32, base: i32, first_instance: u32) {
    super::count_draw();
    super::count_masked(this);
    with(this, |r| {
        let Ok(geometry) = r.geometry_draw() else {
            return;
        };
        let Some(kind) = primitive(r.topology).or(geometry.map(|_| 3)) else {
            return;
        };
        let Some((address, size, format)) = r.index else { return };
        crate::metal::pages::name_holding(address, u64::from(size));
        // R16_UINT (57) or R32_UINT (42).
        let wide = format == 42;
        let Some(place) = r.translate_cached(address, u64::from(size)) else { return };
        if let Some(bound_pipeline) = r.bind_draw() {
            match geometry {
                // The converter's emulation reads the indices from their
                // start, at the first index.
                Some(sizes) => {
                    let indices_at = crate::metal::stream::GeometryIndices { wide, address: place.gpu };
                    r.current.stream.draw_geometry(sizes, Some(indices_at), indices, instances, first, base, first_instance);
                    r.current.stream.fix_gpu(1, address, u64::from(size));
                }
                None => {
                    let skip = u64::from(first) * if wide { 4 } else { 2 };
                    let offset = place.offset + skip;
                    let draw = |s: &mut crate::metal::Stream| {
                        s.draw_indexed(kind, indices, wide, (place.handle, offset), instances, base, first_instance);
                        s.fix_place(3, 4, address + skip, u64::from(size).saturating_sub(skip).max(1));
                    };
                    draw(&mut r.current.stream);
                    r.repeat_at_parts(draw);
                    // mac (`VICTORY_WIRE_OVERLAY`): a wire's draw is kept for after the upscale.
                    r.capture_wire(bound_pipeline, &draw);
                }
            }
        }
    });
}

extern "system" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
    super::count_draw();
    super::count_masked(this);
    with(this, |r| {
        if let Some((p, pulled)) = r.bind_mesh_direct(y == 1 && z == 1 && x <= 65535).filter(|(p, _)| p.mesh) {
            // mac: a direct draw gets its merged arguments too, so the bridge
            // can run a run of them as one draw (`merge_direct`). Groups in x
            // alone: the merged grid is one-dimensional.
            // (A pulled draw runs through its compute form instead:
            // VICTORY_METAL_MESH_PULL.)
            if y == 1 && z == 1 && !pulled && merge_direct() {
                r.merge_args();
            }
            r.current.stream.draw_mesh([x, y, z], p.threads);
            // mac (`VICTORY_WIRE_OVERLAY`): a wire's mesh draw is kept for after the upscale (not a pulled
            // one: its arguments are its pull variant's; a wire pipeline's direct draw is not pulled,
            // `may_pull`, so the count of those stays 0).
            if !pulled {
                r.capture_wire(p, &|s: &mut crate::metal::Stream| s.draw_mesh([x, y, z], p.threads));
            } else if p.wire.is_some() {
                crate::metal::wire_overlay::pulled();
            }
        }
    });
}

extern "system" fn dispatch_mesh_x(this: This, x: u32, _flags: u64, _indirect: u64, _payload: u64) {
    dispatch_mesh(this, x, 1, 1);
}

/// With `VICTORY_MERGE_DRAWS=1`, whether direct mesh draws (`DispatchMesh`)
/// are merged as indirect ones are: each is recorded with its merged
/// pipeline's arguments, and the bridge runs a run of them (one pipeline,
/// only their user data changing, nothing but arguments between) as one
/// draw whose draw table it fills from the groups in the stream. On unless
/// `VICTORY_MERGE_DIRECT=0`. On an M1 Max a mesh draw costs about 4 us of
/// GPU time by itself (`tools/macos/mesh-probe.sh gap`), and a run of
/// 9 December had 1,560 direct mesh draws a frame in 640 such runs.
fn merge_direct() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::pipeline::merge_draws() && !std::env::var("VICTORY_MERGE_DIRECT").is_ok_and(|v| v.trim() == "0");
        if on {
            tracing::info!("VICTORY_MERGE_DRAWS=1: runs of direct mesh draws run as one draw of the merged pipeline too (VICTORY_MERGE_DIRECT=0 leaves them)");
        }
        on
    })
}

/// Whether a dispatch with title pipeline `pipeline` is held back, as the
/// D3D12 path holds it (`State::execute_indirect`, `State::dispatch`): the
/// acceleration-structure builder's in a frame it does not run whole
/// (`crate::pipeline::held_back`; partial runs leave garbage bounds in title
/// memory), and ray passes with nothing to trace.
fn held_back(pipeline: This) -> bool {
    crate::pipeline::held_back(pipeline) || crate::pipeline::ray_pass_left_out(pipeline, false)
}

fn dispatch_with(this: This, asked: [u32; 3], flags: u32) {
    with(this, |r| r.dispatch(asked, flags));
}

impl Recording {
    /// A dispatch, its size in threads where `flags` has 0x20.
    fn dispatch(&mut self, asked: [u32; 3], flags: u32) {
        let r = self;
        if held_back(r.pipeline as This) {
            return;
        }
        let (mut form, mut groups, mut threads) = (None, asked, [0; 3]);
        // Flag 0x20: counted in threads, not groups (as `draw::State::dispatch_x`).
        if flags & 0x20 != 0 {
            match crate::pipeline::metal_counted(r.pipeline as This) {
                crate::pipeline::MetalCounted::Groups => {}
                crate::pipeline::MetalCounted::Form(p, group) => {
                    form = Some(p);
                    threads = asked;
                    groups = std::array::from_fn(|i| asked[i].div_ceil(group[i]));
                }
                crate::pipeline::MetalCounted::Missing(why) => {
                    crate::pipeline::stop_builder(why);
                    return;
                }
            }
        }
        let Some(p) = crate::metal::metal()
            .and(form.or_else(|| crate::pipeline::metal_pipeline(r.pipeline as This)))
            .filter(|p| p.compute)
        else {
            // mac: counted for the frame line, as a draw is (`bind_draw_with`).
            crate::pipeline::note_left_out(r.pipeline as This);
            return;
        };
        // mac (log only): a dispatch of no groups is recorded as any other; counted, and whether a
        // pass was open that it ends ([`take_empty_dispatches`]).
        if groups.contains(&0) {
            EMPTY_DISPATCHES[0].fetch_add(1, Ordering::Relaxed);
            if r.pass.is_some() {
                EMPTY_DISPATCHES[1].fetch_add(1, Ordering::Relaxed);
            }
        }
        r.note_hair_tables(p);
        r.flush_pending_clears(ClearWhy::Dispatch);
        r.end_pass();
        r.thread_counts = threads;
        r.pending_twin_uses.clear();
        let heaps = r.heap_handles();
        let mut args = std::mem::take(&mut r.arg_buf);
        let mut arg_fixes = std::mem::take(&mut r.arg_fixes);
        let ok = r.arguments_into(p, 0, true, &mut args, &mut arg_fixes);
        r.thread_counts = [0; 3];
        if !ok {
            r.arg_buf = args;
            r.arg_fixes = arg_fixes;
            return;
        }
        // `XboxBvhBuilder.dll` copy/init kernel `c42a31951201f9a0`: copies 16-byte chunks
        // from `src` (words[16..18]) to `dst` (words[18..20]) and resets the root AABB only
        // when `flag` (words[21]) != 0. When `src == dst && flag == 0` it is a pure self-copy
        // no-op that otherwise burns ~13 ms/frame running the page-table loop.
        if p.stages.len() == 1
            && p.stages[0].0.hash == "c42a31951201f9a0"
            && arg_fixes.is_empty()
            && args.len() >= 88
        {
            let w = |i: usize| u32::from_le_bytes(args[i * 4..i * 4 + 4].try_into().unwrap());
            let src_lo = w(16);
            let src_hi = w(17) & 0xffff;
            let dst_lo = w(18);
            let dst_hi = w(19) & 0xffff;
            let flag = w(21);
            if src_lo == dst_lo && src_hi == dst_hi && flag == 0 {
                r.arg_buf = args;
                r.arg_fixes = arg_fixes;
                return;
            }
        }
        r.apply_pending_twin_uses();
        r.wave_dry_dispatch(p, &[]);
        r.init_probe_rays(p);
        r.fence_dispatch(p);
        r.chain_places.placed(r.done.len(), r.current.stream.words(), None);
        r.current.stream.dispatch(p.handle, p.threads, heaps, &args, groups);
        r.current.stream.fix_bytes(&arg_fixes);
        if p.barrier_after {
            r.current.stream.barrier();
        }
        r.arg_buf = args;
        r.arg_fixes = arg_fixes;
        r.ambient(p);
        r.alpha_light(p);
    }
}

/// mac (log only): direct dispatches recorded with a group count of 0 in
/// some dimension, which run nothing, and those of them that found a pass
/// open: each still flushes the clears put off, ends the pass and has the
/// bridge take a compute encoder, and an encoder's boundary costs the GPU
/// some 17 to 27 us of idle. (WinMac's 852a73c leaves such a dispatch out;
/// how many there are a frame was not known. A dispatch from a buffer has
/// its counts on the GPU and is not seen here.)
static EMPTY_DISPATCHES: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The dispatches of no groups recorded since the last call, and those of
/// them that ended an open pass.
pub(crate) fn take_empty_dispatches() -> [u64; 2] {
    std::array::from_fn(|i| EMPTY_DISPATCHES[i].swap(0, Ordering::Relaxed))
}

extern "system" fn dispatch(this: This, x: u32, y: u32, z: u32) {
    super::count_dispatch();
    dispatch_with(this, [x, y, z], 0);
}

extern "system" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    super::count_dispatch();
    dispatch_with(this, [x, y, z], flags);
}

extern "system" fn barrier(this: This, count: u32, barriers: *const super::Barrier) -> u32 {
    barrier_for(this, count, barriers, false)
}

/// [`barrier`]; `groups`: for the enhanced call ([`barrier_groups`]), which
/// gives no list. `why` (log only, `crate::metal::barrier_stats`): the
/// reasons the barrier recorded is one for no resource.
fn barrier_for(this: This, count: u32, barriers: *const super::Barrier, groups: bool) -> u32 {
    use crate::metal::barrier_stats::why as reason;
    let mut syncs: Vec<(Arc<MetalTexture>, bool)> = Vec::new();
    let mut touched: Vec<This> = Vec::new();
    let mut global_barrier = count == 0 || barriers.is_null();
    let mut why = match (global_barrier, groups) {
        (false, _) => 0,
        (true, false) => reason::COUNT_ZERO,
        (true, true) => reason::BARRIER_GROUPS,
    };
    let mut need_barrier = global_barrier;
    if count > 0 && !barriers.is_null() {
        const BEGIN_ONLY: u32 = 1;
        const UAV: u32 = 0x8;
        // Pure texture read-only states (excluding COMMON=0, buffer-only states
        // VERTEX/INDEX/STREAM_OUT/INDIRECT_ARGUMENT, write states, and raytracing AS).
        const TEXTURE_READ_ONLY: u32 = 0x20 | 0x40 | 0x80 | 0x800 | 0x2000;
        let pure_tex_read = |s: u32| s != 0 && (s & !TEXTURE_READ_ONLY) == 0;
        // SAFETY: the title passes `count` barriers.
        let list = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        for b in list {
            if b.flags & BEGIN_ONLY != 0 {
                continue;
            }
            if b.kind != 0 {
                // Aliasing (1) or UAV (2) barrier.
                need_barrier = true;
                if b.kind == 1 || b.first.is_null() {
                    global_barrier = true;
                    why |= if b.kind == 1 { reason::ALIASING } else { reason::UAV_NULL };
                } else {
                    touched.push(b.first);
                }
                continue;
            }
            let before = ((b.second >> 32) as u32) & 0x01ff_ffff;
            let after = (b.last as u32) & 0x01ff_ffff;
            if pure_tex_read(before) && pure_tex_read(after) {
                continue;
            }
            need_barrier = true;
            if b.first.is_null() {
                global_barrier = true;
                why |= reason::TRANSITION_NULL;
                continue;
            }
            touched.push(b.first);
            let before_uav = before & UAV != 0;
            let after_uav = after & UAV != 0;
            if before_uav != after_uav
                && let Some(t) = crate::metal::texture::texture(b.first)
                && format::has_depth(t.format)
                && t.depth_twin().is_some()
            {
                let to_depth = before_uav && !after_uav;
                static LOG_TWIN: AtomicU64 = AtomicU64::new(0);
                if LOG_TWIN.fetch_add(1, Ordering::Relaxed) < 12 {
                    tracing::warn!(
                        to_depth,
                        before = format_args!("{before:#x}"),
                        after = format_args!("{after:#x}"),
                        console = t.console_format,
                        fmt = t.format,
                        w = t.width,
                        h = t.height,
                        "metal: depth twin sync"
                    );
                }
                syncs.push((t, to_depth));
                global_barrier = true;
                why |= reason::DEPTH_TWIN;
            }
        }
    }
    crate::metal::barrier_stats::call(need_barrier, global_barrier, why);
    if !need_barrier && syncs.is_empty() {
        return 0;
    }
    with_state(this, |r| {
        // (Log only: a call without groups has no class of them.)
        if !groups {
            r.current.stream.no_barrier_class();
            // mac (`VICTORY_METAL_FENCE_DEPS=check`, log only): the title's barrier, for the count by
            // runs (a call with groups was told from `barrier_groups`, with what its groups name).
            if crate::metal::fence_deps::check() {
                // (A call of the older kind: a global one names nothing; else its resources, and what
                // their states become is not looked at: taken as into a writing access.)
                let named: Vec<usize> = touched.iter().map(|&res| res as usize).collect();
                let barrier = crate::metal::fence_deps::Barrier { named: &named, unnamed: u32::from(global_barrier), global_not_render: 0, into_write: !named.is_empty() };
                r.fence_runs.barrier(&barrier, fence_place);
            }
            // mac (`VICTORY_METAL_FENCE_DEPS=causes`, log only): it has no syncs, so nothing is told of the work before.
            if crate::metal::fence_causes::on() {
                let named: Vec<usize> = touched.iter().map(|&res| res as usize).collect();
                let mut records = crate::barrier_classes::Records::default();
                records[0][crate::barrier_classes::Before::Unknown as usize] = named.len() as u32;
                records[1][crate::barrier_classes::Before::Unknown as usize] = u32::from(global_barrier);
                r.fence_causes.barrier(&named, &records, fence_place);
                let general = global_barrier.then_some(0);
                r.journal_barrier(named.iter().copied().chain(general).map(|resource| crate::barrier_classes::Raw { resource, ..Default::default() }));
            }
        }
        r.barrier_recorded(global_barrier, need_barrier, &touched, syncs)
    });
    0
}

/// The enhanced barrier call: one barrier, as the call without groups.
/// (A switch that read the groups is gone: +2.75 ms and a GPU fault, closed
/// by the owner 10 December; back from fbb7e8c7.)
///
/// Log only, with `VICTORY_METAL_BARRIER_RUNS=1` (`crate::barrier_classes`):
/// the groups are read for what their accesses say, which is counted and
/// goes with the barrier as its class. What is recorded is the same one
/// barrier.
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    // mac (`VICTORY_METAL_FENCE_DEPS=check`, log only): the groups are read for it too.
    let by_runs = crate::metal::fence_deps::check();
    let causes = crate::metal::fence_causes::on();
    if (crate::barrier_classes::on() || by_runs || causes) && count != 0 && !groups.is_null() {
        let twin = |res: This| crate::metal::texture::texture(res).is_some_and(|t| format::has_depth(t.format) && t.depth_twin().is_some());
        // SAFETY: the title passes `count` groups.
        let call = unsafe { crate::barrier_classes::read(count, groups, twin) };
        with_state(this, |r| {
            if crate::barrier_classes::on() {
                r.barrier_groups_seen(&call);
            }
            if by_runs {
                // (General for the rule: only a record that names no resource. A named one is taken by
                // its name whatever class its accesses give it, a depth texture changing sides too.)
                let named: Vec<usize> = call.named.iter().map(|&res| res as usize).collect();
                let barrier = crate::metal::fence_deps::Barrier {
                    named: &named,
                    unnamed: call.unnamed,
                    global_not_render: call.global_not_render,
                    into_write: call.into_write,
                };
                r.fence_runs.barrier(&barrier, fence_place);
            }
            if causes {
                let named: Vec<usize> = call.named.iter().map(|&res| res as usize).collect();
                r.fence_causes.barrier(&named, &call.before, fence_place);
                r.journal_barrier(call.raw.iter().copied());
            }
        });
    } else if by_runs {
        // (No groups: it names nothing.)
        let barrier = crate::metal::fence_deps::Barrier { unnamed: 1, ..Default::default() };
        with_state(this, |r| r.fence_runs.barrier(&barrier, fence_place));
    } else if causes {
        // (No groups: nothing is told.)
        let mut records = crate::barrier_classes::Records::default();
        records[1][crate::barrier_classes::Before::Unknown as usize] = 1;
        with_state(this, |r| {
            r.fence_causes.barrier(&[], &records, fence_place);
            r.journal_barrier([crate::barrier_classes::Raw::default()].into_iter());
        });
    }
    barrier_for(this, 0, std::ptr::null(), true);
}

/// `VICTORY_METAL_FENCE_DEPS=check` (log only): where the title's resource
/// at `res` is: its Metal texture (0 if none is known: a buffer, a resource
/// with no texture yet), the title memory its texture is laid out in, and
/// whether it is placed in the render targets' pool. Two resources of one
/// texture, or of memory that overlaps, are one target.
fn fence_place(res: usize) -> crate::metal::fence_deps::Place {
    crate::metal::texture::texture(res as This)
        .map_or_else(Default::default, |t| crate::metal::fence_deps::Place { texture: t.handle, memory: t.memory_range(), pooled: t.in_pool() })
}

/// `VICTORY_METAL_FENCE_DEPS` (log only): another command of the title's
/// that orders work is recorded on the list `this` (its method `slot`).
fn fence_command(this: This, slot: u16) {
    if crate::metal::fence_deps::check() {
        with_state(this, |r| r.fence_runs.command(slot));
    }
    if crate::metal::fence_causes::on() {
        with_state(this, |r| {
            r.fence_causes.command();
            r.current.journal.push(crate::metal::barrier_journal::Event::Command);
        });
    }
}

/// `VICTORY_METAL_FENCE_DEPS`: whether a compute program of `p` may write
/// a buffer, by what its translation says alone: view marks, root
/// unordered views, unordered views taken from the heap by index, or an
/// unordered view of a buffer among those it names (a view of 8 dwords is
/// a texture's). A program with no translation may.
fn fence_writes_buffers(p: &crate::pipeline::metal::MetalPipeline) -> bool {
    use victory_shader::ResourceType;
    p.stages.iter().any(|(shader, _)| match shader.translated() {
        None => true,
        Some(t) => {
            t.host.view_marks
                || t.host.heap_writes
                || !t.host.root_uavs.is_empty()
                || t.used.iter().any(|u| matches!(u.kind, ResourceType::Uav) && u.dwords != 8)
        }
    })
}

/// `VICTORY_METAL_FENCE_DEPS`: the signs of a draw's programs
/// (`crate::metal::fence_deps::sign`): one reads title memory by address,
/// takes views from the heap by an index it computes, or indexes a table
/// range; one takes an unordered view (named, a root one, or from the heap
/// by index). A program with no translation has both.
fn fence_draw_signs(p: &crate::pipeline::metal::MetalPipeline) -> u8 {
    use crate::metal::fence_deps::sign;
    use victory_shader::ResourceType;
    let mut signs = 0;
    for (shader, _) in &p.stages {
        match shader.translated() {
            None => signs |= sign::READS_ANYWHERE | sign::UNORDERED,
            Some(t) => {
                if t.host.memory || t.host.heap || t.used.iter().any(|u| matches!(u.root, RootType::Table) && u.stride != 0) {
                    signs |= sign::READS_ANYWHERE;
                }
                if t.host.heap_writes || t.host.view_marks || !t.host.root_uavs.is_empty() || t.used.iter().any(|u| matches!(u.kind, ResourceType::Uav)) {
                    signs |= sign::UNORDERED;
                }
            }
        }
    }
    signs
}

extern "system" fn clear_rtv(this: This, handle: u64, color: *const [f32; 4], count: u32, rects: *const super::Rect) {
    let Some(record) = crate::descriptor::rtv_record(handle) else { return };
    // SAFETY: four floats.
    let colour = if color.is_null() { [0.0; 4] } else { unsafe { *color } };
    // SAFETY: `count` rects when non-null.
    let rects = if count > 0 && !rects.is_null() { unsafe { std::slice::from_raw_parts(rects, count as usize) } } else { &[] };
    with_state(this, |r| {
        // mac (`VICTORY_LIGHT_SETS`, log only): W's clears of targets out of a pass, written (N-560).
        if super::light_sets::on() {
            r.light.wrote("clear", &[(record.resource as usize as u64, super::light_sets::Access::Written)], &[]);
        }
        r.clear_target(&record, colour, rects)
    });
}

extern "system" fn clear_dsv(this: This, handle: u64, flags: u32, depth: f32, stencil: u8, count: u32, rects: *const super::Rect) {
    let Some(record) = crate::descriptor::dsv_record(handle) else { return };
    // SAFETY: `count` rects when non-null.
    let rects = if count > 0 && !rects.is_null() { unsafe { std::slice::from_raw_parts(rects, count as usize) } } else { &[] };
    with_state(this, |r| {
        // mac (`VICTORY_LIGHT_SETS`, log only): W's clears of targets out of a pass, written (N-560).
        if super::light_sets::on() {
            r.light.wrote("clear", &[(record.resource as usize as u64, super::light_sets::Access::Written)], &[]);
        }
        r.end_pass();
        if let Some((a, t, size, slice_count, view_format)) = attachment(&record, true) {
            r.fence_clear(record.resource);
            if !rects.is_empty()
                && !(rects.len() == 1
                    && rects[0].left <= 0
                    && rects[0].top <= 0
                    && rects[0].right >= size.0 as i32
                    && rects[0].bottom >= size.1 as i32)
            {
                static SAID: std::sync::Once = std::sync::Once::new();
                SAID.call_once(|| tracing::warn!(count = rects.len(), ?size, "metal: partial-rect clear_dsv cleared whole target"));
            }
            r.use_depth_twin(&t, crate::metal::texture::DEPTH, true);
            r.flush_kept_beside(record.resource, &a, &t, slice_count);
            let memory = r.clear_memory(record.resource);
            // Merge with an existing pending clear on the exact same DSV subresource
            // (e.g. separate depth clear followed by stencil clear).
            if let Some(prev) = r.pending_clears.iter_mut().find(|c| {
                c.depth && c.a.texture == a.texture && c.a.level == a.level && c.a.slice == a.slice && c.slice_count == slice_count
            }) {
                prev.flags |= flags;
                if flags & 1 != 0 {
                    prev.dval = depth;
                }
                if flags & 2 != 0 {
                    prev.sval = stencil;
                }
            } else {
                r.pending_clears.push(PendingClear {
                    resource: record.resource,
                    a,
                    tex: t,
                    size,
                    slice_count,
                    view_format,
                    depth: true,
                    flags,
                    color: [0.0; 4],
                    dval: depth,
                    sval: stencil,
                    barrier: false,
                    past_pass: false,
                    memory,
                });
            }
        }
    });
}

extern "system" fn copy_buffer_region(this: This, dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64) {
    fence_command(this, 15);
    let (Some((to, _)), Some((from, _))) = (crate::resource::buffer_bytes(dst), crate::resource::buffer_bytes(src)) else {
        return;
    };
    copy_memory(this, to as u64 + dst_offset, from as u64 + src_offset, len, 0);
}

extern "system" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    if len == 0 {
        return;
    }
    fence_command(this, 60);
    with(this, |r| {
        let (to, from) = (crate::metal::memory::translate(dst, len), crate::metal::memory::translate(src, len));
        let (Some(to), Some(from)) = (to, from) else {
            return;
        };
        let bytes = len.min(to.left as u64).min(from.left as u64);
        if bytes == 0 {
            return;
        }
        r.end_pass();
        // Metal blit encoders execute copies strictly in order and automatically
        // synchronize via the bridge fence when switching to/from compute or render
        // encoders, so consecutive buffer copies coalesce into one blit encoder.
        r.current.stream.copy((from.handle, from.offset), (to.handle, to.offset), bytes);
        r.current.stream.fix_place(0, 1, src, bytes);
        r.current.stream.fix_place(2, 3, dst, bytes);
        r.current.gpu_writes.push((dst as usize, bytes as usize));
        // mac (`VICTORY_LIGHT_SETS`, log only): W's copies.
        if super::light_sets::on() {
            use super::light_sets::Access;
            r.light.wrote("copy", &[], &[(dst, bytes, Access::Written), (src, bytes, Access::Read)]);
        }
    });
}

impl Recording {
    /// `ExecuteIndirect` of a signature of one argument (a draw, an indexed
    /// draw, a dispatch or a mesh dispatch, as the D3D12 path runs them),
    /// its records in title memory, clamped on the GPU before they run
    /// (`metal-bridge.sh`, as `crate::indirect` clamps them). False if it
    /// cannot run (counted as an indirect call dropped): other signatures,
    /// records or a count outside the wraps, geometry pipelines.
    fn indirect(&mut self, signature: This, max: u32, records: This, offset: u64, count: This, count_offset: u64) -> bool {
        use crate::metal::stream::Indirect;
        static WHY_LOG: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
        let topo = self.topology;
        let why = |idx: usize, msg: &str| -> bool {
            if WHY_LOG[idx].fetch_add(1, Ordering::Relaxed) < 3 {
                tracing::warn!(idx, msg, max, offset, count_null = count.is_null(), topology = topo, "metal: indirect dropped");
            }
            false
        };
        let Some((stride, [[kind, ..]])) = crate::signature::layout(signature) else {
            return why(0, "multi-arg or missing signature");
        };
        // D3D12's kinds: draw 0, indexed 1, dispatch 2 (105, the console's
        // single dispatch), mesh 10.
        let kind = match *kind {
            0 => 0,
            1 => 1,
            2 | 105 => 2,
            10 => 3,
            _ => return why(1, "unknown kind"),
        };
        if max == 0 {
            return true;
        }
        let len = u64::from(stride) * u64::from(max - 1) + [16, 20, 12, 12][kind];
        let address = |resource: This, offset: u64| crate::resource::buffer_bytes(resource).map(|(base, _)| base as u64 + offset);
        let records_va = address(records, offset).unwrap_or(0);
        let Some(at) = (records_va != 0)
            .then(|| self.translate_cached(records_va, len).filter(|p| p.left as u64 >= len).map(|p| (p.handle, p.offset)))
            .flatten()
        else {
            return why(2, "records outside wrap");
        };
        let count_va = (!count.is_null()).then(|| address(count, count_offset)).flatten();
        let counted = match count.is_null() {
            true => None,
            false => match count_va
                .and_then(|va| self.translate_cached(va, 4).filter(|p| p.left >= 4).map(|p| (p.handle, p.offset)))
            {
                Some(c) => Some(c),
                None => return why(3, "count outside wrap"),
            },
        };
        // Resolved again at submission: the records (operands 1 and 2) and
        // the count (5 and 6).
        let fix_indirect = |s: &mut crate::metal::Stream| {
            s.fix_place(1, 2, records_va, len);
            if let Some(va) = count_va {
                s.fix_place(5, 6, va, 4);
            }
        };
        let widest = crate::indirect::widest();
        if kind == 2 && held_back(self.pipeline as This) {
            return true;
        }
        if kind == 2 {
            let Some(p) = crate::pipeline::metal_pipeline(self.pipeline as This).filter(|p| p.compute) else {
                // mac: counted for the frame line, as a draw is (`bind_draw_with`).
                crate::pipeline::note_left_out(self.pipeline as This);
                return true;
            };
            self.note_hair_tables(p);
            self.flush_pending_clears(ClearWhy::IndirectDispatch);
            self.end_pass();
            // Group counts come from the records: user data reads 0, every lane.
            self.thread_counts = [0; 3];
            self.pending_twin_uses.clear();
            let heaps = self.heap_handles();
            let mut arguments = std::mem::take(&mut self.arg_buf);
            let mut arg_fixes = std::mem::take(&mut self.arg_fixes);
            if !self.arguments_into(p, 0, true, &mut arguments, &mut arg_fixes) {
                self.arg_buf = arguments;
                self.arg_fixes = arg_fixes;
                return true;
            }
            self.apply_pending_twin_uses();
            // (Log only: the dispatch reads its records and its count.)
            let read = [(records_va, len), (count_va.unwrap_or(0), 4)];
            self.wave_dry_dispatch(p, &read[..if count_va.is_some() { 2 } else { 1 }]);
            self.init_probe_rays(p);
            self.fence_dispatch(p);
            // mac (`VICTORY_CHAIN_PLACES`, `VICTORY_FRAME_SEAM`, log only): and what an indirect one reads besides.
            if super::chain_places::on() || super::frame_seam::on() {
                let reads = read.map(|(va, len)| (self.translate_cached(va, len).filter(|p| p.left as u64 >= len).map(|p| p.gpu), len));
                let reads = &reads[..if count_va.is_some() { 2 } else { 1 }];
                self.light.seam.indirect(reads);
                self.chain_places.placed(self.done.len(), self.current.stream.words(), Some(reads));
            }
            let what = Indirect::Dispatch { pipeline: p.handle, threads: p.threads, heaps, arguments: &arguments };
            self.current.stream.indirect(what, at, stride, max, counted, widest);
            fix_indirect(&mut self.current.stream);
            self.current.stream.fix_bytes(&arg_fixes);
            if p.barrier_after {
                self.current.stream.barrier();
            }
            self.arg_buf = arguments;
            self.arg_fixes = arg_fixes;
            self.ambient(p);
            self.alpha_light(p);
            return true;
        }
        // Indirect RECTANGLE_LIST draws (indexed or non-indexed) with a vertex input layout:
        // expand 3-corner rects into 6-vertex triangles on the GPU before the pass.
        if (kind == 0 || kind == 1)
            && max == 1
            && self.topology == RECTANGLE_LIST
            && crate::pipeline::metal_pipeline(self.pipeline as This)
                .is_some_and(|p| !p.compute && p.geometry.is_none() && !p.rect_inputs.is_empty())
        {
            let rect_index = if kind == 1 {
                let Some((address, size, format)) = self.index else {
                    return why(6, "no index buffer");
                };
                let Some(place) = self.translate_cached(address, u64::from(size)) else {
                    return why(5, "index outside wrap");
                };
                let wide = format == 42;
                let avail = u64::from(size).min(place.left as u64);
                let idx_rects = ((avail / if wide { 4 } else { 2 }) / 3).min(u64::from(u32::MAX)) as u32;
                if idx_rects == 0 {
                    return true;
                }
                Some((place.handle, place.offset, wide, idx_rects, address, u64::from(size)))
            } else {
                None
            };
            let Some(p) = self.bind_draw() else { return true };
            let mut expands = Vec::new();
            for slot in 0..16u32 {
                if p.vertex_slots & (1 << slot) == 0 {
                    continue;
                }
                let elems: Vec<u64> = p
                    .rect_inputs
                    .iter()
                    .filter(|&&(s, _, _)| s == slot)
                    .filter_map(|&(_, off, fmt)| {
                        let (n, code) = crate::primitive::rect_element_spec(fmt)?;
                        Some(u64::from(off) | (u64::from(code) << 32) | (u64::from(n) << 40))
                    })
                    .collect();
                if elems.is_empty() {
                    continue;
                }
                let Some(v) = self.vertex[slot as usize].filter(|v| v.address != 0 && v.stride > 0) else {
                    continue;
                };
                let Some(place) = self.translate_cached(v.address, u64::from(v.size)) else {
                    return why(4, "rect vertex outside wrap");
                };
                let avail = u64::from(v.size).min(place.left as u64);
                let src_verts = (avail / u64::from(v.stride)).min(u64::from(u32::MAX)) as u32;
                let max_rects = match rect_index {
                    Some((_, _, _, idx_rects, _, _)) => idx_rects,
                    None => src_verts / 3,
                };
                if src_verts == 0 || max_rects == 0 {
                    continue;
                }
                expands.push((slot, place.handle, place.offset, v.stride, src_verts, max_rects, v.address, u64::from(v.size), elems));
            }
            if !expands.is_empty() {
                for (slot, handle, offset, stride_v, src_verts, max_rects, va, vsize, elems) in expands {
                    self.current.stream.expand_rects_indirect(
                        slot,
                        handle,
                        offset,
                        stride_v,
                        src_verts,
                        max_rects,
                        rect_index.map(|(h, o, w, ..)| (h, o, w)),
                        &elems,
                    );
                    self.current.stream.fix_place(1, 2, va, vsize);
                    if let Some((_, _, _, _, idx_va, idx_len)) = rect_index {
                        self.current.stream.fix_place(6, 7, idx_va, idx_len);
                    }
                }
                let what = match rect_index {
                    Some((ih, io, wide, ..)) => Indirect::Indexed { primitive: 3, wide, index: (ih, io) },
                    None => Indirect::Draw { primitive: 3 },
                };
                self.current.stream.indirect(what, at, stride, max, counted, widest);
                fix_indirect(&mut self.current.stream);
                if let Some((_, _, _, _, idx_va, idx_len)) = rect_index {
                    self.current.stream.fix_place(10, 11, idx_va, idx_len);
                }
                return true;
            }
        }
        let geometry = match kind {
            3 => None,
            _ => match self.geometry_draw() {
                Ok(g) => g,
                Err(()) => return why(4, "geometry draw indirect"),
            },
        };
        let primitive = primitive(self.topology);
        let index = match kind {
            1 => match self.index {
                // R32_UINT (42), else R16_UINT.
                Some((address, size, format)) => match self.translate_cached(address, u64::from(size)) {
                    Some(p) => Some((p.handle, p.offset, p.gpu, format == 42, address, u64::from(size))),
                    None => return why(5, "index outside wrap"),
                },
                None => return why(6, "no index buffer"),
            },
            _ => None,
        };
        self.rect_draw = kind == 0 && geometry.is_some() && self.rectangles_by_vertices();
        let bound = self.bind_mesh(kind == 3 && count.is_null() && max == 1);
        let rects = std::mem::take(&mut self.rect_draw);
        let Some((p, pulled)) = bound else { return true };
        // mac (`VICTORY_WIRE_OVERLAY=1`; no pipeline has an overlay variant without it): an indirect draw
        // of a wire pipeline is not kept, only counted for the line.
        if p.wire.is_some() {
            crate::metal::wire_overlay::indirect(kind == 3 && p.mesh);
        }
        if kind == 3 && p.mesh && count.is_null() && max == 1 && !pulled && crate::pipeline::merge_draws() {
            self.merge_args();
        }
        let what = match (kind, geometry, primitive, index) {
            _ if rects => Indirect::Rectangles,
            (0, Some(sizes), _, _) => Indirect::Geometry { sizes, indices: None },
            (1, Some(sizes), _, Some((_, _, gpu, wide, _, _))) => {
                Indirect::Geometry { sizes, indices: Some(crate::metal::stream::GeometryIndices { wide, address: gpu }) }
            }
            (0, None, Some(primitive), _) => Indirect::Draw { primitive },
            (1, None, Some(primitive), Some((handle, offset, _, wide, _, _))) => {
                Indirect::Indexed { primitive, wide, index: (handle, offset) }
            }
            (3, _, _, _) if p.mesh => Indirect::Mesh { threads: p.threads },
            _ => return why(7, "topology or non-mesh mismatch"),
        };
        self.current.stream.indirect(what, at, stride, max, counted, widest);
        fix_indirect(&mut self.current.stream);
        // An indexed one's index buffer: operands 10 and 11 (plain) or operand 12 (geometry GPU address).
        if let Some((_, _, _, _, va, len)) = index {
            if geometry.is_some() {
                self.current.stream.fix_gpu(12, va, len);
            } else {
                self.current.stream.fix_place(10, 11, va, len);
            }
        }
        if matches!(what, Indirect::Draw { .. } | Indirect::Indexed { .. }) {
            self.repeat_at_parts(|s| {
                s.indirect(what, at, stride, max, counted, widest);
                fix_indirect(s);
                if let Some((_, _, _, _, va, len)) = index {
                    s.fix_place(10, 11, va, len);
                }
            });
        }
        true
    }
}

impl Recording {
    /// `VICTORY_MERGE_DRAWS`: the merged pipeline's arguments for the
    /// indirect mesh draw about to be recorded, each stage's with where its
    /// user data and its draw-table address sit (`Stream::merge_args`), so
    /// the bridge can merge a run of such draws; nothing without a merged
    /// pipeline or where a stage's arguments cannot be made.
    fn merge_args(&mut self) {
        let Some(m) = crate::pipeline::metal_merged(self.pipeline as This) else { return };
        let heaps = self.heap_handles();
        let mut made = Vec::with_capacity(m.stages.len());
        for i in 0..m.stages.len() {
            let stage = match m.stages[i].1 {
                Visibility::Pixel => RenderStage::Fragment,
                Visibility::Mesh => RenderStage::Mesh,
                _ => return,
            };
            let (mut args, mut fixes) = (Vec::new(), Vec::new());
            if !self.arguments_into(m, i, false, &mut args, &mut fixes) {
                return;
            }
            made.push((stage, args, fixes, merged_layout(m, i)));
        }
        let s = &mut self.current.stream;
        for (stage, args, fixes, (user_at, user_dwords, table_at)) in &made {
            s.merge_args(*stage, heaps, args, *user_at, *user_dwords, *table_at, m.handle);
            s.fix_bytes(fixes);
        }
    }
}

/// Where stage `stage`'s root arguments for pipeline `p` hold its user data
/// (byte offset, dwords) and its draw table's address (byte offset,
/// `u64::MAX` for none), as `Recording::arguments_into` lays them out.
fn merged_layout(p: &crate::pipeline::metal::MetalPipeline, stage: usize) -> (u64, u64, u64) {
    let (_, visibility) = &p.stages[stage];
    let binding = &p.layout.stages[stage];
    let seen = |v: Visibility| v == *visibility || v == Visibility::All;
    let (mut off, mut user, mut table) = (0usize, (0u64, 0u64), u64::MAX);
    for (index, param) in p.layout.root.params.iter().enumerate() {
        if !seen(param.visibility) {
            continue;
        }
        let index = index as u32;
        match param.kind {
            ParamKind::Constants { dwords } => {
                if binding.user_data.is_some_and(|(at, _)| at == index) {
                    user = (off as u64, dwords as u64);
                }
                off += dwords as usize * 4;
            }
            _ => {
                off = off.next_multiple_of(8);
                let slot = binding
                    .root_cbvs
                    .iter()
                    .chain(&binding.root_srvs)
                    .chain(&binding.root_uavs)
                    .find(|(_, at)| *at == index)
                    .map(|(slot, _)| *slot);
                if matches!(param.kind, ParamKind::Srv) && slot == Some(victory_shader::emit::DRAW_TABLE) {
                    table = off as u64;
                }
                off += 8;
            }
        }
    }
    (user.0, user.1, table)
}

extern "system" fn execute_indirect(this: This, signature: This, max: u32, records: This, offset: u64, count: This, count_offset: u64) {
    super::count_draw();
    // mac: `VICTORY_MASK_COUNT=1`: an execution of a draw, indexed draw or
    // mesh signature is one draw, however many records it runs (as the
    // D3D12 host counts it).
    if crate::mask_count::on()
        && let Some((_, [[kind, ..]])) = crate::signature::layout(signature)
        && matches!(*kind, 0 | 1 | 10)
    {
        super::count_masked(this);
    }
    with(this, |r| {
        let _ = r.indirect(signature, max, records, offset, count, count_offset);
    });
}

/// Resolves and unordered clears: dropped for now, counted.

/// A copy location's Metal texture, with the level and slice of
/// subresource `index` and the title's format; none for a stencil plane.
fn texture_at(resource: This, index: u32) -> Option<(Arc<MetalTexture>, u32, u32, u32)> {
    let (_, desc) = crate::resource::texture_memory(resource)?;
    let t = crate::metal::texture::texture(resource)?;
    let (mips, layers) = (t.mips.max(1), if t.kind == 7 { 1 } else { t.depth_or_layers.max(1) });
    let (level, slice, plane) = (index % mips, index / mips % layers, index / mips / layers);
    // A level the texture leaves out (`MetalTexture::drop`) cannot be copied.
    if plane == 0 && level < t.drop {
        crate::metal::texture::keep_all_mips(&t);
        // mac (`VICTORY_METAL_TEX_MIP_COPY_REMADE=1`, `crate::metal::mip_keep`):
        // the copy goes to (or from) the texture made again with every level.
        let remade = crate::metal::mip_keep::copy_remade().then(|| remade_whole(resource, &t)).flatten();
        crate::metal::mip_keep::note_copy(remade.is_some());
        static LEFT_OUT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = LEFT_OUT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 16 || n % 1024 == 0 {
            tracing::warn!(n, level, drop = t.drop, width = t.width, height = t.height, format = desc.format, remade = remade.is_some(), "metal: a copy names a mip level that MIP_DROP left out");
        }
        return remade.map(|w| (w, level, slice, desc.format));
    }
    (plane == 0 && level >= t.drop).then_some((t.clone(), level - t.drop, slice, desc.format))
}

/// mac: the texture of `resource` made again with every level after
/// `keep_all_mips` forgot `cut`, none if it is not one (made with levels
/// left out, by another thread before the forgetting, or not made).
fn remade_whole(resource: This, cut: &Arc<MetalTexture>) -> Option<Arc<MetalTexture>> {
    let t = crate::metal::texture::texture(resource)?;
    (t.drop == 0 && !Arc::ptr_eq(&t, cut) && t.mips == cut.mips).then_some(t)
}

/// A level's size in texels (and depth, for a 3D texture).
fn level_size(t: &MetalTexture, level: u32) -> [u32; 3] {
    let level = level + t.drop;
    let depth = if t.kind == 7 { (t.depth_or_layers >> level).max(1) } else { 1 };
    [(t.width >> level).max(1), (t.height >> level).max(1), depth]
}

/// A copy's region: the box's origin and size, else `whole` from 0; cut to
/// what `source` and the destination's `room` from `at` hold.
fn region(source_box: Option<[u32; 6]>, whole: [u32; 3], source: [u32; 3], at: [u32; 3], room: [u32; 3]) -> ([u32; 3], [u32; 3]) {
    let (origin, size) = match source_box {
        Some(b) => ([b[0], b[1], b[2]], [b[3].saturating_sub(b[0]), b[4].saturating_sub(b[1]), b[5].saturating_sub(b[2])]),
        None => ([0; 3], whole),
    };
    let size = std::array::from_fn(|k| size[k].min(source[k].saturating_sub(origin[k])).min(room[k].saturating_sub(at[k])));
    (origin, size)
}

/// Where a footprint's texel `at` is in its buffer, and the bytes a `size`
/// texel region from it spans: (byte offset, bytes, row pitch, image pitch).
fn footprint_span(f: &crate::resource::PlacedFootprint, at: [u32; 3], size: [u32; 3]) -> Option<(u64, u64, u64, u64)> {
    let (element, block) = crate::resource::element(f.format)?;
    let blocks = |t: u32| u64::from(t).div_ceil(block);
    let pitch = u64::from(f.row_pitch);
    let image = pitch * blocks(f.height);
    let offset = f.offset + u64::from(at[2]) * image + u64::from(at[1]) / block * pitch + u64::from(at[0]) / block * element;
    let bytes = u64::from(size[2]).saturating_sub(1) * image + blocks(size[1]).saturating_sub(1) * pitch + blocks(size[0]) * element;
    Some((offset, bytes, pitch, image))
}

/// The `bytes` of title memory at `va` as they are now, in a buffer of the
/// list's own (`VICTORY_HAIR_TABLES`). None if a page of them is not
/// readable, or there is no memory for them.
fn rows_read_now(va: u64, bytes: u64) -> Option<TempBuffer> {
    let len = usize::try_from(bytes).ok().filter(|&n| n > 0)?;
    let buf = crate::metal::metal()?.new_buffer_from(len.next_multiple_of(1 << 16), crate::metal::buffer_sources::Source::Temp)?;
    let rows = TempBuffer(buf.handle);
    // SAFETY: a shared Metal buffer of at least `len` bytes, made just above and named nowhere else.
    let to = unsafe { std::slice::from_raw_parts_mut(buf.cpu as *mut u8, len) };
    crate::host::read_into(va as *const u8, to).then_some(rows)
}

impl Recording {
    /// mac (`VICTORY_HAIR_TABLES=1`): the two textures of colour rows the
    /// hair's resolve has in its first table, if `p` is one
    /// (`crate::hairtables`).
    fn note_hair_tables(&self, p: &crate::pipeline::metal::MetalPipeline) {
        use crate::descriptor::View;
        if !crate::hairtables::on() {
            return;
        }
        let Some((shader, _)) = p.stages.first() else { return };
        crate::hairtables::note(&shader.hash, || {
            let Some(&Root::Table(table)) = self.roots[1].first() else { return [None; 2] };
            crate::hairtables::VIEWS_AT.map(|at| {
                let pin = crate::descriptor::view(table + at)?;
                let placed = crate::descriptor::host::placed_texture(&pin);
                match placed.as_ref().unwrap_or(&pin) {
                    &View::Shader(resource, _) if resource != 0 => Some(resource),
                    _ => None,
                }
            })
        });
    }

    /// Brings copy source `t` up to date with what the title wrote into its
    /// memory, as before a draw reads it (bypassing the once-per-frame check
    /// so reused staging textures updated mid-frame are never copied stale).
    fn fresh(&mut self, t: &MetalTexture) {
        if let Some(staging) = t.refresh_now(crate::frame::current(), &mut self.current.stream) {
            self.current.staging.push(staging);
        }
    }

    /// `CopyTextureRegion` on the GPU: texture to texture, buffer rows to a
    /// texture (title memory, read as the GPU runs the copy) and a texture
    /// to buffer rows (written into title memory, which the title reads
    /// after its fence). False if it cannot be (counted): depth and stencil
    /// textures, formats of different texel sizes, regions past a wrap.
    fn copy_region(&mut self, dst: &super::CopyLocation, at: [u32; 3], src: &super::CopyLocation, source_box: Option<[u32; 6]>) -> bool {
        self.copy_region_inner(dst, at, src, source_box, true)
    }

    fn copy_region_inner(
        &mut self,
        dst: &super::CopyLocation,
        at: [u32; 3],
        src: &super::CopyLocation,
        source_box: Option<[u32; 6]>,
        bracket: bool,
    ) -> bool {
        self.flush_clears_for(src.resource, ClearWhy::Copy);
        self.flush_clears_for(dst.resource, ClearWhy::Copy);
        const FOOTPRINT: u32 = 1;
        let plain = |t: &MetalTexture| !format::has_depth(t.format) && !format::has_stencil(t.format);
        // mac (`VICTORY_METAL_R8_ATOMICS`, `crate::metal::wide_r8`): a copy between texels of 8 and of 32 bits, said and counted.
        let left_out = |t: &MetalTexture, what| {
            crate::metal::wide_r8::note(what, u64::from(t.width), u64::from(t.height));
            false
        };
        match (src.kind == FOOTPRINT, dst.kind == FOOTPRINT) {
            (false, false) => {
                let (Some((from, level, slice, from_format)), Some((to, to_level, to_slice, to_format))) =
                    (texture_at(src.resource, src.footprint.offset as u32), texture_at(dst.resource, dst.footprint.offset as u32))
                else {
                    return false;
                };
                if from.wide_r8() != to.wide_r8() {
                    return left_out(&to, crate::metal::wide_r8::Left::CopyTexture);
                }
                let from_elem = crate::resource::element(from_format);
                let to_elem = crate::resource::element(to_format);
                // Block-size-matched uncompressed <-> BC copy (e.g. RGBA32_UINT -> BC3):
                // Metal forbids direct texture-to-texture copy between uncompressed and
                // block-compressed formats, so bounce through a pooled GPU buffer.
                if let (Some((fe, fb)), Some((te, tb))) = (from_elem, to_elem)
                    && fe == te
                    && ((fb == 1 && tb == 4) || (fb == 4 && tb == 1))
                    && plain(&from)
                    && plain(&to)
                {
                    let whole = level_size(&from, level);
                    let to_lvl = level_size(&to, to_level);
                    let (origin, src_size, dst_size, bw, bh) = if fb == 1 && tb == 4 {
                        let to_blocks = [
                            to_lvl[0].saturating_sub(at[0]).div_ceil(4),
                            to_lvl[1].saturating_sub(at[1]).div_ceil(4),
                            to_lvl[2].saturating_sub(at[2]),
                        ];
                        let (orig, sz) = region(source_box, whole, whole, [0; 3], to_blocks);
                        let dsz = [
                            (sz[0].saturating_mul(4)).min(to_lvl[0].saturating_sub(at[0])),
                            (sz[1].saturating_mul(4)).min(to_lvl[1].saturating_sub(at[1])),
                            sz[2],
                        ];
                        (orig, sz, dsz, sz[0], sz[1])
                    } else {
                        let room_texels = [
                            to_lvl[0].saturating_sub(at[0]).saturating_mul(4),
                            to_lvl[1].saturating_sub(at[1]).saturating_mul(4),
                            to_lvl[2].saturating_sub(at[2]),
                        ];
                        let (orig, sz) = region(source_box, whole, whole, [0; 3], room_texels);
                        let (bw, bh) = (sz[0].div_ceil(4), sz[1].div_ceil(4));
                        let dsz = [
                            bw.min(to_lvl[0].saturating_sub(at[0])),
                            bh.min(to_lvl[1].saturating_sub(at[1])),
                            sz[2],
                        ];
                        (orig, sz, dsz, bw, bh)
                    };
                    if src_size.contains(&0) || dst_size.contains(&0) {
                        return true;
                    }
                    let row = u64::from(bw) * fe;
                    let image = row * u64::from(bh);
                    let bytes = (image * u64::from(src_size[2])) as usize;
                    let Some(buf) = crate::metal::metal().and_then(|m| m.new_buffer_from(bytes.next_multiple_of(1 << 16), crate::metal::buffer_sources::Source::Temp)) else {
                        return false;
                    };
                    self.end_pass();
                    self.fresh(&from);
                    let s = &mut self.current.stream;
                    s.barrier();
                    s.download(from.handle, level, slice, origin, src_size, buf.handle, 0, row, image);
                    s.barrier();
                    s.upload(buf.handle, 0, row, image, to.handle, to_level, to_slice, at, dst_size);
                    s.barrier();
                    to.gpu_wrote();
                    self.current.keep.extend([from, to]);
                    self.current.temp_buffers.push(TempBuffer(buf.handle));
                    return true;
                }
                let whole = level_size(&from, level);
                let (origin, size) = region(source_box, whole, whole, at, level_size(&to, to_level));
                if size.contains(&0) {
                    return true;
                }
                // Formats that differ but hold texels of one size: through a
                // view of the source in the destination's format.
                let source = if from.format == to.format {
                    from.handle
                } else {
                    let same = from_elem.is_some() && from_elem == to_elem;
                    let slices = if from.kind == 7 { 1 } else { from.depth_or_layers };
                    if !plain(&from) || !plain(&to) {
                        return false;
                    }
                    match same.then(|| from.view((to.format, from.kind, 0, from.mips, 0, slices, 0))).flatten() {
                        Some(v) => v.handle,
                        None => {
                            static LOG_C1: AtomicU64 = AtomicU64::new(0);
                            if LOG_C1.fetch_add(1, Ordering::Relaxed) < 5 {
                                tracing::warn!(from_format, to_format, from_mtl = from.format, to_mtl = to.format, from_w = from.width, from_h = from.height, to_w = to.width, to_h = to.height, same, "metal: copy refused (formats)");
                            }
                            return false;
                        }
                    }
                };
                self.end_pass();
                self.fresh(&from);
                self.use_depth_twin(&from, crate::metal::texture::DEPTH, false);
                self.use_depth_twin(&to, crate::metal::texture::DEPTH, true);
                let s = &mut self.current.stream;
                if bracket {
                    s.barrier();
                }
                s.copy_texture((source, level, slice), origin, size, (to.handle, to_level, to_slice), at);
                if bracket {
                    s.barrier();
                }
                to.gpu_wrote();
                self.current.keep.extend([from, to]);
                self.note_texback(dst.resource);
                true
            }
            (true, false) => {
                let Some((to, level, slice, _)) = texture_at(dst.resource, dst.footprint.offset as u32) else { return false };
                if to.wide_r8() {
                    return left_out(&to, crate::metal::wide_r8::Left::CopyFromBuffer);
                }
                let f = &src.footprint;
                let Some((base, _)) = crate::resource::buffer_bytes(src.resource) else { return false };
                let extent = [f.width, f.height, f.depth];
                let (origin, size) = region(source_box, extent, extent, at, level_size(&to, level));
                if size.contains(&0) {
                    return true;
                }
                let Some((offset, bytes, pitch, image)) = footprint_span(f, origin, size) else { return false };
                if !plain(&to) {
                    return false;
                }
                // mac (`VICTORY_HAIR_TABLES=1`): the hair's colour rows, read now
                // and not as the GPU runs the copy.
                if crate::hairtables::read_at_recording(dst.resource as usize) {
                    let rows = rows_read_now(base as u64 + offset, bytes);
                    crate::hairtables::recorded(rows.is_some(), bytes);
                    if let Some(rows) = rows {
                        self.end_pass();
                        let s = &mut self.current.stream;
                        s.barrier();
                        s.upload(rows.0, 0, pitch, image, to.handle, level, slice, at, size);
                        s.barrier();
                        self.current.temp_buffers.push(rows);
                        to.gpu_wrote();
                        self.current.keep.push(to);
                        return true;
                    }
                }
                let place = crate::metal::memory::translate(base as u64 + offset, bytes);
                if let Some(place) = place.filter(|p| p.left as u64 >= bytes) {
                    self.end_pass();
                    let s = &mut self.current.stream;
                    s.barrier();
                    s.upload(place.handle, place.offset, pitch, image, to.handle, level, slice, at, size);
                    s.fix_place(0, 1, base as u64 + offset, bytes);
                    s.barrier();
                } else {
                    let alloc = (bytes as usize).next_multiple_of(65536);
                    let Some(buf) = crate::metal::metal().and_then(|m| m.new_buffer_from(alloc, crate::metal::buffer_sources::Source::Temp)) else {
                        return false;
                    };
                    self.end_pass();
                    let s = &mut self.current.stream;
                    s.barrier();
                    s.upload(buf.handle, 0, pitch, image, to.handle, level, slice, at, size);
                    s.barrier();
                    self.current.buffer_uploads.push(BufferUpload {
                        src_va: base as u64 + offset,
                        dst_ptr: buf.cpu as *mut u8,
                        len: bytes as usize,
                        handle: buf.handle,
                    });
                }
                to.gpu_wrote();
                self.current.keep.push(to);
                true
            }
            (false, true) => {
                let Some((from, level, slice, _)) = texture_at(src.resource, src.footprint.offset as u32) else { return false };
                if from.wide_r8() {
                    return left_out(&from, crate::metal::wide_r8::Left::CopyToBuffer);
                }
                let f = &dst.footprint;
                let Some((base, _)) = crate::resource::buffer_bytes(dst.resource) else { return false };
                let whole = level_size(&from, level);
                let (origin, size) = region(source_box, whole, whole, at, [f.width, f.height, f.depth]);
                if size.contains(&0) {
                    return true;
                }
                let Some((offset, bytes, pitch, image)) = footprint_span(f, at, size) else { return false };
                if !plain(&from) {
                    return false;
                }
                let place = crate::metal::memory::translate(base as u64 + offset, bytes);
                if let Some(place) = place.filter(|p| p.left as u64 >= bytes) {
                    self.end_pass();
                    self.fresh(&from);
                    let s = &mut self.current.stream;
                    s.barrier();
                    s.download(from.handle, level, slice, origin, size, place.handle, place.offset, pitch, image);
                    s.fix_place(9, 10, base as u64 + offset, bytes);
                    self.current.gpu_writes.push(((base as u64 + offset) as usize, bytes as usize));
                    s.barrier();
                    // mac (`VICTORY_LIGHT_SETS`, log only): W's copies into title memory.
                    if super::light_sets::on() {
                        self.light.wrote("copy", &[], &[(base as u64 + offset, bytes, super::light_sets::Access::Written)]);
                    }
                } else {
                    let alloc = (bytes as usize).next_multiple_of(65536);
                    let Some(buf) = crate::metal::metal().and_then(|m| m.new_buffer_from(alloc, crate::metal::buffer_sources::Source::Temp)) else {
                        return false;
                    };
                    self.end_pass();
                    self.fresh(&from);
                    let s = &mut self.current.stream;
                    s.barrier();
                    s.download(from.handle, level, slice, origin, size, buf.handle, 0, pitch, image);
                    s.barrier();
                    self.current.buffer_downloads.push(BufferDownload {
                        dst_va: base as u64 + offset,
                        src_ptr: buf.cpu as *const u8,
                        len: bytes as usize,
                        handle: buf.handle,
                    });
                }
                self.current.keep.push(from);
                true
            }
            (true, true) => false,
        }
    }

    /// `CopyResource` of two textures: every level and slice the two share.
    fn copy_whole(&mut self, dst: This, src: This) -> bool {
        let (Some(from), Some(to)) = (crate::metal::texture::texture(src), crate::metal::texture::texture(dst)) else {
            return false;
        };
        let (mips, layers) = (from.mips.min(to.mips), if from.kind == 7 { 1 } else { from.depth_or_layers.min(to.depth_or_layers) });
        let location = |resource, index| super::CopyLocation {
            resource,
            kind: 0,
            // A subresource index shares the footprint's first dword.
            footprint: crate::resource::PlacedFootprint { offset: u64::from(index), format: 0, width: 0, height: 0, depth: 0, row_pitch: 0 },
        };
        self.flush_clears_for(src, ClearWhy::Copy);
        self.flush_clears_for(dst, ClearWhy::Copy);
        self.end_pass();
        crate::metal::barrier_stats::other(crate::metal::barrier_stats::Other::Copy, 2);
        self.current.stream.barrier();
        let mut all = true;
        for slice in 0..layers {
            for level in 0..mips {
                let (s, d) = (slice * from.mips + level, slice * to.mips + level);
                all &= self.copy_region_inner(&location(dst, d), [0; 3], &location(src, s), None, false);
            }
        }
        self.current.stream.barrier();
        all
    }
}

extern "system" fn copy_texture_region(
    this: This,
    dst: *const super::CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const super::CopyLocation,
    source_box: *const [u32; 6],
) {
    fence_command(this, 16);
    // SAFETY: the title passes both locations (null tolerated) and a box or null.
    let (Some(dst), Some(src), b) = (unsafe { dst.as_ref() }, unsafe { src.as_ref() }, unsafe { source_box.as_ref() }.copied())
    else {
        return;
    };
    with(this, |r| {
        // mac (`VICTORY_LIGHT_SETS`, log only): W's copies, by title resource.
        if super::light_sets::on() {
            use super::light_sets::Access;
            r.light.wrote("copy", &[(dst.resource as usize as u64, Access::Written), (src.resource as usize as u64, Access::Read)], &[]);
        }
        if !r.copy_region(dst, [x, y, z], src, b) {
            // A copy the GPU path cannot make is dropped: counted, and named
            // for the first 16 and every 1024th after.
            static DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = DROPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if n < 16 || n % 1024 == 0 {
                tracing::warn!(n, dst_kind = dst.kind, src_kind = src.kind, "metal: a texture copy was dropped");
            }
        }
    });
}

extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const super::CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const super::CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

extern "system" fn copy_resource(this: This, dst: This, src: This) {
    fence_command(this, 17);
    match (crate::resource::buffer_bytes(dst), crate::resource::buffer_bytes(src)) {
        (Some((_, a)), Some((_, b))) => copy_buffer_region(this, dst, 0, src, 0, a.min(b)),
        _ => with(this, |r| {
            // mac (`VICTORY_LIGHT_SETS`, log only): W's copies, by title resource.
            if super::light_sets::on() {
                use super::light_sets::Access;
                r.light.wrote("copy", &[(dst as usize as u64, Access::Written), (src as usize as u64, Access::Read)], &[]);
            }
            let _ = r.copy_whole(dst, src);
        }),
    }
}

extern "system" fn copy_resource_x(this: This, dst: This, src: This, _flags: u32) {
    copy_resource(this, dst, src);
}

extern "system" fn resolve(this: This, _: This, _: u32, _: This, _: u32, _: u32) {
    // mac (`VICTORY_METAL_FENCE_DEPS=check`, log only): a stub of ours the title may order work by.
    if crate::metal::fence_deps::check() {
        with_state(this, |r| r.fence_runs.stub(19));
    }
}

/// mac (`VICTORY_METAL_FENCE_DEPS=check`, log only): the list's
/// `DriverHintX` (slot 99; the base table's answers 0 and records
/// nothing): as that, and counted where it comes between a series of
/// passes and a run of dispatches (`crate::metal::fence_deps`).
extern "system" fn driver_hint_counted(this: This, _feature: u64, _value: u64) -> u64 {
    if crate::metal::fence_deps::check() {
        with_state(this, |r| r.fence_runs.stub(99));
    }
    0
}

extern "system" fn clear_unordered_uint(
    this: This,
    _gpu: u64,
    cpu: u64,
    _resource: This,
    values: *const [u32; 4],
    count: u32,
    rects: *const RECT,
) {
    // (An unordered clear, slot 53 or 54: told as 53.)
    fence_command(this, 53);
    // mac (`VICTORY_LIGHT_SETS`, log only): W's clears of textures, by title resource.
    if super::light_sets::on() {
        with(this, |r| r.light.wrote("clear", &[(_resource as usize as u64, super::light_sets::Access::Written)], &[]));
    }
    clear_unordered(this, cpu, values, false, count, rects);
}

extern "system" fn clear_unordered_float(
    this: This,
    _gpu: u64,
    cpu: u64,
    _resource: This,
    values: *const [f32; 4],
    count: u32,
    rects: *const RECT,
) {
    // (An unordered clear, slot 53 or 54: told as 53.)
    fence_command(this, 53);
    // mac (`VICTORY_LIGHT_SETS`, log only): W's clears of textures, by title resource.
    if super::light_sets::on() {
        with(this, |r| r.light.wrote("clear", &[(_resource as usize as u64, super::light_sets::Access::Written)], &[]));
    }
    clear_unordered(this, cpu, values.cast(), true, count, rects);
}

/// `ClearUnorderedAccessViewUint`'s values for a texture of Metal format
/// `format` that holds no integers, as the floats whose writing leaves the
/// bits D3D12 does: the low bits of each value are the channel's. A format
/// that is not normalized takes the number itself. (From WinMac #234,
/// ef69b38, GPL-3.0; the 10-10-10-2 one's alpha of two bits as in macbox-gdk
/// #67.)
fn uint_clear_words(format: u64, values: [u32; 4]) -> [u32; 4] {
    use format::mtl::*;
    let unorm = |v: u32, bits: u32| {
        let most = (1u32 << bits) - 1;
        (v & most) as f32 / most as f32
    };
    let snorm = |v: u32, bits: u32| {
        let left = 32 - bits;
        (((v << left) as i32 >> left) as f32 / ((1u32 << (bits - 1)) - 1) as f32).max(-1.0)
    };
    let [r, g, b, a] = values;
    let floats = match format {
        A8_UNORM | R8_UNORM | RG8_UNORM | RGBA8_UNORM | RGBA8_UNORM_SRGB | BGRA8_UNORM | BGRA8_UNORM_SRGB => values.map(|v| unorm(v, 8)),
        R8_SNORM | RG8_SNORM | RGBA8_SNORM => values.map(|v| snorm(v, 8)),
        R16_UNORM | RG16_UNORM | RGBA16_UNORM => values.map(|v| unorm(v, 16)),
        R16_SNORM | RG16_SNORM | RGBA16_SNORM => values.map(|v| snorm(v, 16)),
        RGB10A2_UNORM => [unorm(r, 10), unorm(g, 10), unorm(b, 10), unorm(a, 2)],
        _ => values.map(|v| v as f32),
    };
    floats.map(f32::to_bits)
}

fn clear_unordered(this: This, cpu: u64, values: *const [u32; 4], float: bool, count: u32, rects: *const RECT) {
    // SAFETY: four 32-bit values (null tolerated).
    let Some(&vals) = (unsafe { values.as_ref() }) else { return };
    // SAFETY: `count` rects when non-null.
    let rects = if count > 0 && !rects.is_null() { unsafe { std::slice::from_raw_parts(rects, count as usize) } } else { &[] };
    let Some(view) = crate::descriptor::view(cpu) else { return };
    let (buf_target, tex_target) = match &*view {
        crate::descriptor::View::Unordered(res, _, desc) => match crate::resource::buffer_bytes(*res as This) {
            Some((at, len)) => (Some((at as u64, len, *desc)), None),
            None => (None, Some((*res as This, *desc))),
        },
        crate::descriptor::View::Placed(_, res, desc) if res[0] == 1 => {
            let len = u64::from(res[4]) | (u64::from(res[5]) << 32);
            let at = u64::from(desc[10]) | (u64::from(desc[11]) << 32);
            let words: Option<[u32; 10]> = desc[..10].try_into().ok();
            (Some((at, len, words)), None)
        }
        crate::descriptor::View::Placed(..) => match crate::descriptor::host::placed_texture(&view) {
            Some(crate::descriptor::View::Unordered(res, _, desc)) => (None, Some((res as This, desc))),
            _ => (None, None),
        },
        _ => (None, None),
    };
    with_state(this, |r| {
        if let Some((at, len, desc)) = buf_target {
            let (offset, size) = desc.as_ref().map_or((0, len), |d| crate::descriptor::metal::buffer_range(d, true, len));
            if size == 0 {
                return;
            }
            let va = at.saturating_add(offset);
            let Some(place) = r.translate_cached(va, size) else { return };
            let avail = size.min(place.left as u64);
            if avail == 0 {
                return;
            }
            r.end_pass();
            let channels: u32 = desc.as_ref().map_or(1, |d| {
                if d[1] != 1 || d[8] & 1 != 0 || d[5] != 0 || d[0] == 0 {
                    1
                } else {
                    match crate::resource::element(d[0]).map(|(b, _)| b) {
                        Some(16) => 4,
                        Some(8) => 2,
                        _ => 1,
                    }
                }
            });
            let v0 = vals[0];
            let byte = (v0 & 0xff) as u8;
            let uniform_byte = v0 == u32::from_ne_bytes([byte; 4]);
            if vals == [0; 4] || (channels == 1 && uniform_byte) {
                r.current.stream.fill(place.handle, place.offset, avail, byte);
                r.current.stream.fix_place(0, 1, va, avail);
            } else {
                let dwords = (avail / 4) as u32;
                if dwords > 0 {
                    r.current.stream.clear_uav(
                        0,
                        place.handle,
                        place.offset,
                        u64::from(dwords) | (u64::from(channels) << 32),
                        0,
                        vals,
                    );
                    r.current.stream.fix_place(1, 2, va, avail);
                }
            }
            r.current.gpu_writes.push((va as usize, avail as usize));
            // mac (`VICTORY_LIGHT_SETS`, log only): W's clears.
            if super::light_sets::on() {
                r.light.wrote("clear", &[], &[(va, avail, super::light_sets::Access::Written)]);
            }
            return;
        }
        let Some((resource, desc)) = tex_target else { return };
        let t = match desc.map(|d| d[0]) {
            Some(dxgi) if dxgi != 0 => crate::metal::texture::texture_as(resource, dxgi),
            _ => crate::metal::texture::texture(resource),
        };
        let Some(t) = t else { return };
        r.flush_clears_for(resource, ClearWhy::UavClear);
        r.end_pass();
        crate::metal::texture::note_unordered(&t);
        r.note_texback(resource);
        let all = |n: u32, of: u32| if n == u32::MAX || n == 0 { of } else { n };
        let (dxgi, dim, level, first_slice, slice_count, plane) = match desc {
            Some(d) => {
                let w = &d[2..];
                let pl = match d[1] {
                    4 => w[1] as usize,
                    5 => w[3] as usize,
                    _ => 0,
                };
                let (lvl, sl, sls) = match d[1] {
                    3 | 5 | 8 => (w[0], w[1], all(w[2], t.depth_or_layers.saturating_sub(w[1]))),
                    _ => (w[0], 0, 1),
                };
                (d[0], d[1], lvl, sl, sls, pl)
            }
            None => (0, 4, 0, 0, 1, 0),
        };
        let pc = if dxgi == 0 { 0 } else { crate::resource::pc_format(dxgi) };
        let (dst_tex, view_format, int_kind) = if format::has_depth(t.format) || format::has_stencil(t.format) {
            let Some(twin) = t.depth_twin() else { return };
            let Some(pt) = twin.planes.get(plane) else { return };
            r.use_depth_twin(&t, crate::metal::texture::TWIN, true);
            let vf = if plane == 1 {
                format::mtl::R8_UINT
            } else if twin.is_u16 {
                format::mtl::R16_UINT
            } else {
                format::mtl::R32_UINT
            };
            (pt.clone(), vf, Some(false))
        } else {
            if !format::shader_writable(t.format) {
                return;
            }
            let req = if pc == 0 { format::mtl::INVALID } else { format::pixel(pc) };
            let vf = if req != format::mtl::INVALID && format::shader_writable(req) { req } else { t.format };
            let ik = if pc != 0 {
                crate::descriptor::host::integer_format(pc)
            } else {
                match vf {
                    format::mtl::R8_UINT | format::mtl::R16_UINT | format::mtl::R32_UINT | format::mtl::RG8_UINT
                    | format::mtl::RG16_UINT | format::mtl::RG32_UINT | format::mtl::RGBA8_UINT
                    | format::mtl::RGBA16_UINT | format::mtl::RGBA32_UINT | format::mtl::RGB10A2_UINT => Some(false),
                    format::mtl::R8_SINT | format::mtl::R16_SINT | format::mtl::R32_SINT | format::mtl::RG8_SINT
                    | format::mtl::RG16_SINT | format::mtl::RG32_SINT | format::mtl::RGBA8_SINT
                    | format::mtl::RGBA16_SINT | format::mtl::RGBA32_SINT => Some(true),
                    _ => None,
                }
            };
            (t.clone(), vf, ik)
        };
        let level = level.min(dst_tex.mips.saturating_sub(1));
        let is_3d = dst_tex.kind == crate::metal::texture::kind::THREE;
        let max_slices = if is_3d { (dst_tex.depth_or_layers >> level).max(1) } else { dst_tex.depth_or_layers.max(1) };
        let first_slice = if is_3d { 0 } else { first_slice.min(max_slices.saturating_sub(1)) };
        let avail_slices = max_slices.saturating_sub(first_slice).max(1);
        let view_kind = if is_3d {
            crate::metal::texture::kind::THREE
        } else if matches!(dim, 3 | 5) || slice_count > 1 {
            crate::metal::texture::kind::TWO_ARRAY
        } else {
            crate::metal::texture::kind::TWO
        };
        let view_slices = if view_kind == crate::metal::texture::kind::TWO { 1 } else { slice_count.min(avail_slices).max(1) };
        let (v_sl, v_cnt) = if is_3d { (0, 1) } else { (first_slice, view_slices) };
        let Some(v) = dst_tex.view((view_format, view_kind, level, 1, v_sl, v_cnt, 0)) else { return };
        let mip_w = (dst_tex.width >> level).max(1);
        let mip_h = (dst_tex.height >> level).max(1);
        let base = match view_kind {
            crate::metal::texture::kind::TWO_ARRAY => 4,
            crate::metal::texture::kind::THREE => 7,
            _ => 1,
        };
        let type_off = match int_kind {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        };
        let clear_vals = if !float && int_kind.is_none() && crate::mac_switches::unorm_clears() {
            uint_clear_words(view_format, vals)
        } else if !float && int_kind.is_none() {
            vals.map(|u| (u as f32).to_bits())
        } else if dst_tex.wide_r8() {
            // mac (`VICTORY_METAL_R8_ATOMICS`): what the title's 8 bits would hold.
            crate::metal::wide_r8::clear_words(vals)
        } else {
            vals
        };
        let z = if is_3d { max_slices } else { view_slices };
        if rects.is_empty() {
            r.current.stream.clear_uav(
                base + type_off,
                v.handle,
                0,
                u64::from(mip_w) | (u64::from(mip_h) << 32),
                u64::from(z),
                clear_vals,
            );
        } else {
            for rc in rects {
                let x0 = rc.left.max(0) as u32;
                let y0 = rc.top.max(0) as u32;
                let x1 = (rc.right.max(0) as u32).min(mip_w);
                let y1 = (rc.bottom.max(0) as u32).min(mip_h);
                if x1 > x0 && y1 > y0 {
                    r.current.stream.clear_uav(
                        base + type_off,
                        v.handle,
                        u64::from(x0) | (u64::from(y0) << 32),
                        u64::from(x1 - x0) | (u64::from(y1 - y0) << 32),
                        u64::from(z),
                        clear_vals,
                    );
                }
            }
        }
        r.current.keep.push(dst_tex);
        if !Arc::ptr_eq(&t, r.current.keep.last().unwrap()) {
            r.current.keep.push(t);
        }
    });
}

fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    fence_command(this, 69);
    with_state(this, |r| r.current.after.push((address, what, bytes)));
}

extern "system" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    defer_write(this, address, Written::Value(u64::from(value)), 4);
}

extern "system" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    let what = super::written_kind(value, flags);
    defer_write(this, address, what, 8);
}

fn wait(this: This, wait: ValueWait) {
    fence_command(this, 71);
    let uploads = list_uploads(this);
    with_state(this, |r| {
        // (A barrier owed: its clears and it go before the wait.)
        if !r.current.stream.is_empty() || !r.current.after.is_empty() || r.clears_owed {
            r.close_with(uploads);
        }
        r.current.waits.push(wait);
    });
}

extern "system" fn sync(this: This, _flags: u32, _control: u32, _address: u64, _size: u64) {
    static SYNCS: AtomicU64 = AtomicU64::new(0);
    let n = SYNCS.fetch_add(1, Ordering::Relaxed) + 1;
    if n == 1 || n == 100 || n == 10_000 {
        tracing::info!(n, "metal: console pipeline sync recorded");
    }
    fence_command(this, 129);
    with_state(this, |r| {
        r.flush_pending_clears(ClearWhy::Sync);
        r.end_pass();
        crate::metal::barrier_stats::other(crate::metal::barrier_stats::Other::Sync, 1);
        r.current.stream.barrier();
    });
}

extern "system" fn wait32(this: This, address: u64, comparison: u32, reference: u32, mask: u32, _flags: u32) {
    wait(this, ValueWait { address, bytes: 4, comparison, reference: u64::from(reference), mask: u64::from(mask) });
}

extern "system" fn wait64(this: This, address: u64, comparison: u32, reference: u64, _flags: u32) {
    wait(this, ValueWait { address, bytes: 8, comparison, reference, mask: u64::MAX });
}

extern "system" fn resolve_queries(this: This, _heap: This, kind: u32, _first: u32, count: u32, buffer: This, offset: u64) {
    crate::queries::note(kind, crate::queries::Step::Resolved, u64::from(count));
    let Some((at, len)) = crate::resource::buffer_bytes(buffer) else { return };
    // As the D3D12 path: occlusion counts pass (1 << 20), binary ones 1,
    // timestamps the clock, statistics zero.
    let (what, bytes) = super::query_value(kind);
    for i in 0..u64::from(count) {
        let address = at as u64 + offset + i * bytes;
        // Written 8 bytes at a time, as the D3D12 path does.
        for piece in 0..bytes / 8 {
            if address + (piece + 1) * 8 <= at as u64 + len {
                defer_write(this, address + piece * 8, if piece == 0 { what } else { Written::Value(0) }, 8);
            }
        }
    }
}

/// The Metal method table: [`super::list_table`]'s, with these in their slots.
pub(super) const fn table(newer: bool) -> [*const (); 160] {
    const METHODS: [(usize, *const ()); 44] = [
        (9, close as *const ()),
        (10, reset as *const ()),
        (12, draw as *const ()),
        (13, draw_indexed as *const ()),
        (14, dispatch as *const ()),
        (15, copy_buffer_region as *const ()),
        (16, copy_texture_region as *const ()),
        (17, copy_resource as *const ()),
        (19, resolve as *const ()),
        (20, topology as *const ()),
        (21, viewports as *const ()),
        (22, scissors as *const ()),
        (23, blend_factor as *const ()),
        (24, stencil_ref as *const ()),
        (25, set_pipeline as *const ()),
        (26, barrier as *const ()),
        (30, resolve_queries as *const ()),
        (32, heaps as *const ()),
        (35, compute_table as *const ()),
        (36, graphics_table as *const ()),
        (37, compute_constant as *const ()),
        (38, graphics_constant as *const ()),
        (39, compute_constants as *const ()),
        (40, graphics_constants as *const ()),
        (41, compute_view as *const ()),
        (42, graphics_view as *const ()),
        (43, compute_view as *const ()),
        (44, graphics_view as *const ()),
        (45, compute_view as *const ()),
        (46, graphics_view as *const ()),
        (47, index_buffer as *const ()),
        (48, vertex_buffers as *const ()),
        (50, targets as *const ()),
        (51, clear_dsv as *const ()),
        (52, clear_rtv as *const ()),
        (53, clear_unordered_uint as *const ()),
        (54, clear_unordered_float as *const ()),
        (59, execute_indirect as *const ()),
        (60, copy_memory as *const ()),
        (69, write32 as *const ()),
        (70, write64 as *const ()),
        (71, wait32 as *const ()),
        (72, wait64 as *const ()),
        (78, dispatch_x as *const ()),
    ];
    const MORE: [(usize, *const ()); 9] = [
        // mac: the base table's stub with a count beside it (`VICTORY_METAL_FENCE_DEPS=check`).
        (99, driver_hint_counted as *const ()),
        (83, copy_texture_region_x as *const ()),
        (84, copy_resource_x as *const ()),
        (98, dispatch_mesh_x as *const ()),
        (127, dispatch_mesh as *const ()),
        (129, sync as *const ()),
        (130, sync as *const ()),
        (137, reset_x as *const ()),
        (146, barrier_groups as *const ()),
    ];
    let mut f = list_table(newer);
    let mut i = 0;
    while i < METHODS.len() + MORE.len() {
        let (slot, method) = if i < METHODS.len() { METHODS[i] } else { MORE[i - METHODS.len()] };
        // 146 (enhanced barriers) is a newer list's own slot; the rest move
        // as `newer_slot` says.
        let at = if slot == 146 { slot } else if newer { super::newer_slot(slot) } else { slot };
        if slot != 146 || newer {
            f[at] = method;
        }
        i += 1;
    }
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::CopyLocation;
    use crate::resource::{PlacedFootprint, buffer_bytes, test_buffer, test_texture, texture_memory};

    #[test]
    fn a_fresh_list_blends_with_ones_only_under_the_switch() {
        assert_eq!(first_blend(true), [1.0; 4]);
        assert_eq!(first_blend(false), [0.0; 4]);
        assert_eq!(Recording::default().blend, [0.0; 4], "without the switch, as before");
    }

    /// `VICTORY_WIRE_OVERLAY=1`: a direct mesh draw of a pipeline with an overlay variant is not pulled
    /// (it is kept instead); without a variant (so without the switch) every draw is pulled as before,
    /// and an indirect one is with it too.
    #[test]
    fn a_wire_pipelines_direct_mesh_draw_is_not_pulled() {
        for direct in [false, true] {
            assert!(may_pull(true, true, direct, false), "no overlay variant: as before");
            assert!(!may_pull(false, true, direct, false) && !may_pull(true, false, direct, false), "as before");
            assert!(!may_pull(false, true, direct, true) && !may_pull(true, false, direct, true));
        }
        assert!(!may_pull(true, true, true, true), "a wire pipeline's direct draw");
        assert!(may_pull(true, true, false, true), "its indirect draw: not kept, so pulled as ever");
    }

    /// Texture copies as the recorder records them, run on the GPU (under
    /// Wine with the bridge; else SKIPPED): a box of title texture A into B
    /// at an offset (A brought up to date from its memory first), all of B
    /// into title buffer rows, a box of those rows into texture C at an
    /// offset, and all of C into another buffer; every texel checked.
    #[test]
    fn depth_views_name_their_level_and_slice_after_their_flags() {
        // A read-only (flags 1) 2D depth view of mip 0: level 0, not 1.
        assert_eq!(view_level_and_slice(&[1, 40, 3, 1, 0, 0, 0], true), (0, 0));
        // A 2D array depth view: flags 2, mip 1, first slice 3.
        assert_eq!(view_level_and_slice(&[1, 40, 4, 2, 1, 3, 1], true), (1, 3));
        // Its multisample array: first slice 2.
        assert_eq!(view_level_and_slice(&[1, 40, 6, 0, 2, 1, 0], true), (0, 2));
        // Render target views keep theirs: a 2D array (mip 2, slice 5), 3D (mip 0, plane 7).
        assert_eq!(view_level_and_slice(&[1, 28, 5, 2, 5, 1, 0], false), (2, 5));
        assert_eq!(view_level_and_slice(&[1, 28, 8, 0, 7, 1, 0], false), (0, 7));
        assert_eq!(view_level_and_slice(&[0, 0, 0, 3, 3, 3, 3], true), (0, 0), "no description: the whole");
        assert_eq!(smallest((0, 0), (64, 32)), (64, 32));
        assert_eq!(smallest((1280, 720), (640, 1080)), (640, 720));
    }

    #[test]
    fn texture_copies_run_on_the_gpu_between_textures_and_title_memory() {
        let name = "texture_copies_run_on_the_gpu_between_textures_and_title_memory";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        const RGBA8_UNORM: u32 = 28;
        let [a, b, c] = [(); 3].map(|_| test_texture(64, 64, RGBA8_UNORM, 1));
        let (memory, _) = texture_memory(a).expect("title memory");
        // SAFETY: A's 64 x 64 x 4 bytes, linear.
        let texels = unsafe { std::slice::from_raw_parts_mut(memory.cast_mut(), 64 * 64 * 4) };
        for (i, t) in texels.iter_mut().enumerate() {
            *t = (i * 7 % 251) as u8 | 1;
        }
        let rows = [(); 2].map(|_| test_buffer(1 << 16));
        for &buffer in &rows {
            let (at, len) = buffer_bytes(buffer).expect("buffer memory");
            assert_eq!(at as usize % (1 << 16), 0, "64 KiB aligned, as the wrap needs");
            crate::metal::memory::wrap(at as usize, len as usize);
        }
        let footprint = PlacedFootprint { offset: 0, format: RGBA8_UNORM, width: 64, height: 64, depth: 1, row_pitch: 256 };
        let mut r = Recording::default();
        assert!(r.copy_region(&CopyLocation::whole(b), [16, 0, 0], &CopyLocation::whole(a), Some([8, 8, 0, 40, 40, 1])));
        assert!(r.copy_region(&CopyLocation::placed(rows[0], footprint), [0; 3], &CopyLocation::whole(b), None));
        assert!(r.copy_region(&CopyLocation::whole(c), [32, 32, 0], &CopyLocation::placed(rows[0], footprint), Some([0, 0, 0, 32, 32, 1])));
        assert!(r.copy_region(&CopyLocation::placed(rows[1], footprint), [0; 3], &CopyLocation::whole(c), None));
        r.close();
        for segment in &r.done {
            let serial = m.submit_words(segment.stream.words()).expect("the stream decodes");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
        }
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        let a_at = |x: usize, y: usize| -> [u8; 4] { texels[(y * 64 + x) * 4..][..4].try_into().unwrap() };
        let b_at = |x: usize, y: usize| if (16..48).contains(&x) && y < 32 { a_at(x - 16 + 8, y + 8) } else { [0; 4] };
        let c_at = |x: usize, y: usize| if x >= 32 && y >= 32 { b_at(x - 32, y - 32) } else { [0; 4] };
        for (buffer, want, what) in [(rows[0], &b_at as &dyn Fn(usize, usize) -> [u8; 4], "B"), (rows[1], &c_at, "C")] {
            let (at, _) = buffer_bytes(buffer).unwrap();
            // SAFETY: the buffer's first 64 rows of 256 bytes; the GPU is done.
            let got = unsafe { std::slice::from_raw_parts(at.cast_const(), 64 * 256) };
            let wrong: Vec<(usize, usize)> =
                (0..64 * 64).map(|i| (i % 64, i / 64)).filter(|&(x, y)| got[y * 256 + x * 4..][..4] != want(x, y)).collect();
            assert!(wrong.is_empty(), "{what}: {} texels wrong, the first at {:?}", wrong.len(), wrong.first());
        }
        for &buffer in &rows {
            crate::metal::memory::unwrap(buffer_bytes(buffer).unwrap().0 as usize, 0);
        }
    }

    /// A texture the hair's resolve named takes the rows its source had as
    /// the copy was recorded (`VICTORY_HAIR_TABLES`); any other takes those
    /// it has as the GPU runs the copy, as before.
    #[test]
    fn a_hair_tables_rows_are_the_ones_of_its_recording() {
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED a_hair_tables_rows_are_the_ones_of_its_recording: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        const RGBA8_UNORM: u32 = 28;
        let [table, other] = [(); 2].map(|_| test_texture(64, 64, RGBA8_UNORM, 1));
        let [source, back] = [(); 2].map(|_| test_buffer(1 << 16));
        for &buffer in &[source, back] {
            let (at, len) = buffer_bytes(buffer).expect("buffer memory");
            crate::metal::memory::wrap(at as usize, len as usize);
        }
        // SAFETY: the source buffer's 64 KiB, and the GPU is not running when they are written.
        let rows = unsafe { std::slice::from_raw_parts_mut(buffer_bytes(source).unwrap().0, 1 << 16) };
        rows.fill(0x11);
        let footprint = |offset| PlacedFootprint { offset, format: RGBA8_UNORM, width: 64, height: 64, depth: 1, row_pitch: 256 };
        crate::hairtables::name(table as usize);
        let mut r = Recording::default();
        for (k, texture) in [table, other].into_iter().enumerate() {
            // (Eight rows, a few in from the texture's corner.)
            let rows = Some([0, 0, 0, 64, 8, 1]);
            assert!(r.copy_region(&CopyLocation::whole(texture), [0, 4, 0], &CopyLocation::placed(source, footprint(512)), rows));
            assert!(r.copy_region(&CopyLocation::placed(back, footprint(k as u64 * 64 * 256)), [0; 3], &CopyLocation::whole(texture), None));
        }
        r.close();
        crate::hairtables::unname(table as usize);
        // The title writes its next frame's rows before the list runs.
        rows.fill(0x22);
        for segment in &r.done {
            let serial = m.submit_words(segment.stream.words()).expect("the stream decodes");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
        }
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        // SAFETY: as above; the GPU is done.
        let got = unsafe { std::slice::from_raw_parts(buffer_bytes(back).unwrap().0.cast_const(), 2 * 64 * 256) };
        for (k, want) in [0x11, 0x22].into_iter().enumerate() {
            let texels = &got[k * 64 * 256..][..64 * 256];
            assert!(texels.iter().enumerate().all(|(i, &b)| b == if (4..12).contains(&(i / 256)) { want } else { 0 }), "texture {k}: not {want:#x}");
        }
        for &buffer in &[source, back] {
            crate::metal::memory::unwrap(buffer_bytes(buffer).unwrap().0 as usize, 0);
        }
    }

    /// What a dispatch with two root views costs the CPU to record, with the
    /// process's switches: the four words of user data the recorder works
    /// out for them, the arguments, the dispatch and a barrier into the
    /// stream, 5,000 a sample at changing addresses of two wraps. Nothing is
    /// submitted. Prints the samples' least and median, to compare builds of
    /// one source, and a hash of the offsets worked out, the same in each.
    /// `cargo test --release -p victory-gpu --lib recording_cost -- --ignored --nocapture --test-threads=1`
    #[test]
    #[ignore = "a measurement: run by name"]
    fn recording_cost_of_root_arguments() {
        use std::hash::Hasher;
        use victory_shader::emit::{ROOT_SRV_VIEW, ROOT_UAV_VIEW, ROOT_VIEW_OFFSET};
        let name = "recording_cost_of_root_arguments";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        }
        const DISPATCHES: u64 = 5000;
        let buffers = [(); 2].map(|_| test_buffer(1 << 16));
        let [from, to] = buffers.map(|b| buffer_bytes(b).expect("buffer memory"));
        for (at, len) in [from, to] {
            crate::metal::memory::wrap(at as usize, len as usize);
        }
        let mut r = Recording::default();
        let heaps = r.heap_handles();
        let mut arguments: Vec<u8> = Vec::new();
        let mut samples = Vec::new();
        let mut offsets = std::hash::DefaultHasher::new();
        for sample in 0..25u32 {
            let mut s = Stream::default();
            let began = std::time::Instant::now();
            for k in 0..DISPATCHES {
                let place = k * 7 % 4096 * 16;
                r.roots[1].clear();
                r.roots[1].extend([Root::View(from.0 as u64 + place), Root::View(to.0 as u64 + (place ^ 0x800))]);
                arguments.clear();
                for (slot, dword) in [(0, ROOT_SRV_VIEW), (0, ROOT_VIEW_OFFSET), (1, ROOT_UAV_VIEW), (1, ROOT_VIEW_OFFSET)] {
                    let value = r.user_value(true, slot, RootType::Descriptor, dword).expect("a value");
                    arguments.extend_from_slice(&value.to_le_bytes());
                    if sample == 0 && dword == ROOT_VIEW_OFFSET {
                        offsets.write_u32(value);
                    }
                }
                // (No pipeline: the stream is not submitted.)
                s.dispatch(1, [8, 8, 1], heaps, &arguments, [1, 1, 1]);
                s.barrier();
            }
            let took = began.elapsed();
            assert!(!std::hint::black_box(&s).is_empty());
            r.pending_twin_uses.clear();
            // (The first few warm it up.)
            if sample >= 5 {
                samples.push(took.as_nanos() as f64 / DISPATCHES as f64);
            }
        }
        samples.sort_by(f64::total_cmp);
        println!("{name}: least {:.2} median {:.2} ns a dispatch; offsets {:016x}", samples[0], samples[samples.len() / 2], offsets.finish());
        for (at, _) in [from, to] {
            crate::metal::memory::unwrap(at as usize, 0);
        }
    }

    #[cfg(victory_dxc_metal)]
    const ROOT_VIEW: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-root-view.dxil"));

    /// Root views a shader reads through the heap: the user data the
    /// recorder works out for a root SRV and a root UAV (heap indices of
    /// their wraps' raw views in the view heap twin, and the addresses'
    /// offsets there), given to root-view-test.hlsl, which reads 64 dwords
    /// through one and writes them plus one through the other. A root
    /// address no wrap holds reads 0.
    #[cfg(victory_dxc_metal)]
    #[test]
    fn root_views_read_through_the_heap_find_their_wraps() {
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, with_root_signature};
        use victory_shader::emit::{ROOT_SRV_VIEW, ROOT_UAV_VIEW, ROOT_VIEW_OFFSET};
        let name = "root_views_read_through_the_heap_find_their_wraps";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let container = with_root_signature(ROOT_VIEW, &layout.serialize()).expect("container");
        let pipeline = match m.compute_pipeline(&container) {
            Ok(p) => p,
            Err(e) if e.contains("VICTORY_MSC_LIB") => {
                println!("SKIPPED {name}: {e}");
                return;
            }
            Err(e) => panic!("pipeline: {e}"),
        };
        let [from, to] = [(); 2].map(|_| test_buffer(1 << 16));
        let at = |b: This| buffer_bytes(b).expect("buffer memory");
        for b in [from, to] {
            crate::metal::memory::wrap(at(b).0 as usize, at(b).1 as usize);
        }
        // SAFETY: the source's 64 KiB.
        let source = unsafe { std::slice::from_raw_parts_mut(at(from).0.cast::<u32>(), 1 << 14) };
        for (k, w) in source.iter_mut().enumerate() {
            *w = 5000 + k as u32;
        }
        let run = |read: u64, write: u64| {
            let mut r = Recording::default();
            r.roots[1] = vec![Root::View(read), Root::View(write)];
            let values = [(0, ROOT_SRV_VIEW), (0, ROOT_VIEW_OFFSET), (1, ROOT_UAV_VIEW), (1, ROOT_VIEW_OFFSET)]
                .map(|(slot, dword)| r.user_value(true, slot, RootType::Descriptor, dword).expect("a value"));
            let arguments: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
            let heaps = r.heap_handles();
            assert_ne!(heaps.0, 0, "our view heap twin");
            let mut s = Stream::default();
            s.dispatch(pipeline.handle, pipeline.threads, heaps, &arguments, [1, 1, 1]);
            let serial = m.submit(&mut s).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "the GPU did not finish");
            assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        };
        let (read, write) = (at(from).0 as u64 + 0x1234 * 4, at(to).0 as u64 + 0x100);
        run(read, write);
        // SAFETY: the target's first 64 KiB; the GPU is done.
        let out = unsafe { std::slice::from_raw_parts(at(to).0.cast::<u32>(), 1 << 14) };
        for i in 0..64 {
            assert_eq!(out[0x40 + i], 5000 + 0x1234 + i as u32 + 1, "dword {i} through the root views");
        }
        // A root address in no wrap reads 0 (through the null pair).
        run(0x10, write + 0x400);
        // SAFETY: as above.
        let out = unsafe { std::slice::from_raw_parts(at(to).0.cast::<u32>(), 1 << 14) };
        assert!(out[0x140..0x180].iter().all(|&w| w == 1), "{:?}", &out[0x140..0x148]);
        for b in [from, to] {
            crate::metal::memory::unwrap(at(b).0 as usize, 0);
        }
        m.release(pipeline.handle);
    }

    /// Verifies blit-based depth-twin sync (twin -> depth/stencil -> twin) for
    /// both `Depth16Unorm` and `Depth32Float_Stencil8`, plus `K_CLEAR_UAV` for
    /// buffers and partial-rect 2D textures on real Apple Silicon Metal hardware.
    /// `VICTORY_METAL_CLEAR_PAST_BARRIER`: what a full clear, barriers and
    /// the next work record, with the switch and without (B a barrier, P a
    /// pass, E its end); with it a pass to the cleared target takes the
    /// clear after the barrier, and on the GPU the target is cleared.
    #[test]
    fn clears_wait_past_a_barrier_for_their_pass() {
        let name = "clears_wait_past_a_barrier_for_their_pass";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        use crate::metal::stream::Kind;
        let (a, b) = (crate::resource::test_target(64, 64, 28), crate::resource::test_target(64, 64, 28));
        let red = [1.0, 0.0, 0.0, 1.0];
        let clear = |r: &mut Recording, res| r.clear_target(&RtvRecord::whole(res), red, &[]);
        let global = |r: &mut Recording| r.barrier_recorded(true, true, &[], Vec::new());
        let pass = |r: &mut Recording, res| {
            r.colors = vec![Some(RtvRecord::whole(res))];
            assert!(r.pass());
        };
        let run = |on: bool, f: &dyn Fn(&mut Recording)| {
            let mut r = Recording { past_barrier_test: Some(on), ..Recording::default() };
            f(&mut r);
            let k = r.current.stream.kinds();
            let named: String = k
                .iter()
                .filter_map(|&k| match k {
                    k if k == Kind::Barrier as u64 => Some('B'),
                    k if k == Kind::Pass as u64 => Some('P'),
                    k if k == Kind::EndPass as u64 => Some('E'),
                    _ => None,
                })
                .collect();
            (named, r)
        };
        let both = |f: &dyn Fn(&mut Recording)| (run(true, f).0, run(false, f).0);
        // The pass to the cleared target takes it, after the barrier.
        assert_eq!(both(&|r| { clear(r, a); global(r); pass(r, a); }), ("BP".into(), "PEBP".into()));
        // A second barrier with no resource keeps it.
        assert_eq!(both(&|r| { clear(r, a); global(r); global(r); pass(r, a); }), ("BP".into(), "PEBP".into()));
        // A pass to another target: the clear, the barrier, the pass.
        assert_eq!(both(&|r| { clear(r, a); global(r); pass(r, b); }), ("PEBP".into(), "PEBP".into()));
        // Other work (a dispatch's flush) first: as without the switch.
        assert_eq!(both(&|r| { clear(r, a); global(r); r.flush_pending_clears(ClearWhy::Dispatch); }), ("PEB".into(), "PEB".into()));
        // A barrier that names the cleared resource flushes it.
        let named = |r: &mut Recording| r.barrier_recorded(true, true, &[a], Vec::new());
        assert_eq!(both(&|r| { clear(r, a); named(r); pass(r, a); }), ("PEBP".into(), "PEBP".into()));
        // A barrier with resources settles the one owed first.
        let other = |r: &mut Recording| r.barrier_recorded(false, true, &[b], Vec::new());
        assert_eq!(both(&|r| { clear(r, a); global(r); other(r); pass(r, a); }), ("PEBP".into(), "PEBP".into()));
        // Two targets cleared, one pass draws to one: the other's clear
        // goes before the barrier.
        assert_eq!(both(&|r| { clear(r, a); clear(r, b); global(r); pass(r, a); }).0, "PEBP");

        // On the GPU: the target is red after the pass that took its clear.
        let (_, mut r) = run(true, &|r| { clear(r, a); global(r); pass(r, a); });
        r.end_pass();
        let t = crate::metal::texture::texture(a).expect("target");
        let out = m.new_buffer(65536).expect("readback");
        r.current.stream.barrier();
        r.current.stream.download(t.handle, 0, 0, [0, 0, 0], [64, 64, 1], out.handle, 0, 256, 256 * 64);
        let serial = m.submit(&mut r.current.stream).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
        assert_eq!(m.errors(), 0, "{name}: GPU errors");
        // SAFETY: the GPU finished; 64 rows of 256 bytes.
        let px = unsafe { std::slice::from_raw_parts(out.cpu as *const u8, 256 * 64) };
        for (x, y) in [(0, 0), (63, 0), (17, 40), (63, 63)] {
            let at = y * 256 + x * 4;
            assert_eq!(&px[at..at + 4], &[255, 0, 0, 255], "{name}: texel {x},{y}");
        }
        m.release(out.handle);
    }

    /// `VICTORY_METAL_LIGHT_TILES`: a pixel's corners and the middles of its
    /// edges, not its middle.
    #[test]
    fn the_parts_of_a_pixel_go_round_its_middle() {
        assert!(parts_of_a_pixel(1).is_empty() && parts_of_a_pixel(0).is_empty());
        let three = parts_of_a_pixel(3);
        assert_eq!(three.len(), 8);
        for at in [[-0.5, -0.5], [0.5, 0.5], [0.0, 0.5], [-0.5, 0.0]] {
            assert!(three.contains(&at), "{at:?}");
        }
        assert!(!three.contains(&[0.0, 0.0]));
        assert!(parts_of_a_pixel(5).len() == 24 && parts_of_a_pixel(5).contains(&[-0.25, 0.25]));
    }

    /// `VICTORY_METAL_LIGHT_TILES`: each draw of such a pipeline, indexed or
    /// not and from a buffer, is recorded again once for each other part of a
    /// pixel, with the viewport there, and the viewport is then the title's;
    /// one draw without the switch, and of another pipeline with it.
    #[test]
    #[ignore = "needs VICTORY_TEST_DUMP_DIR, the title's programs; with and without VICTORY_METAL_LIGHT_TILES=3"]
    fn the_light_proxies_draws_are_repeated_at_the_parts_of_a_pixel() {
        use crate::metal::stream::Kind;
        let dir = std::env::var("VICTORY_TEST_DUMP_DIR").expect("the folder");
        let vertex = std::fs::read(std::path::Path::new(&dir).join("30ee260ef303ac7b.vertex.cdxil")).expect("the program");
        let steps = crate::mac_switches::light_tile_steps();
        assert!(!crate::mac_switches::light_tiles("30ee260ef303ac7b"));
        assert_eq!(crate::mac_switches::light_tiles("5ad3a82b1c3cc63a"), steps > 1);
        let records = crate::resource::test_buffer(1 << 16);
        let (at, len) = crate::resource::buffer_bytes(records).expect("a buffer");
        crate::metal::memory::wrap(at as usize, len as usize);
        let signature = crate::signature::test_signature(16, 0);
        for proxies in [true, false] {
            let pipeline = crate::pipeline::pipeline_for_test("vertex", &vertex, Some(3), |p| p.light_tiles = proxies && steps > 1);
            let times = if proxies { (steps * steps) as usize } else { 1 };
            let mut r = Recording { topology: 4, pipeline: pipeline as usize, ..Recording::default() };
            r.depth = Some(RtvRecord::whole(crate::resource::test_texture_depth(64, 64)));
            r.viewports = vec![[8.0, 4.0, 32.0, 16.0, 0.0, 1.0]];
            assert!(r.pass());
            r.draw(36, 5, 0, 9);
            let draws = r.current.stream.operands(Kind::Draw);
            assert_eq!(draws, vec![vec![3, 0, 36, 5, 9]; times]);
            let own = r.current.stream.operands(Kind::Viewports);
            let places = |words: &[u64]| -> (f32, f32) {
                let all: Vec<f32> = words.iter().flat_map(|w| [f32::from_bits(*w as u32), f32::from_bits((*w >> 32) as u32)]).collect();
                let x = all.windows(4).position(|w| w[2..] == [32.0, 16.0]).expect("the viewport");
                (all[x], all[x + 1])
            };
            let seen: Vec<(f32, f32)> = own.iter().map(|w| places(w)).collect();
            assert_eq!(seen.len(), if times > 1 { times + 1 } else { 1 }, "{seen:?}");
            assert!(seen[0] == (8.0, 4.0) && *seen.last().unwrap() == (8.0, 4.0));
            let mut parts = seen[..times].to_vec();
            parts.sort_by(|a, b| a.partial_cmp(b).unwrap());
            parts.dedup();
            assert_eq!(parts.len(), times, "each part once");
            assert!(parts.iter().all(|p| (p.0 - 8.0).abs() <= 0.5 && (p.1 - 4.0).abs() <= 0.5));
            assert!(r.indirect(signature, 2, records, 0, std::ptr::null_mut(), 0));
            assert_eq!(r.current.stream.operands(Kind::Indirect).len(), times, "from a buffer");
            r.end_pass();
        }
        crate::metal::memory::unwrap(at as usize, 0);
    }

    /// `VICTORY_METAL_BARRIER_AFTER_PIPES`: a dispatch of a program it names
    /// is followed by one barrier, direct or from a buffer; of another by none.
    #[test]
    #[ignore = "needs VICTORY_TEST_DUMP_DIR, the title's programs"]
    fn a_named_programs_dispatches_have_a_barrier_after_them() {
        use crate::metal::stream::Kind;
        let dir = std::env::var("VICTORY_TEST_DUMP_DIR").expect("the folder");
        let hash = "d511f57ab09c0a90";
        let named = std::env::var("VICTORY_METAL_BARRIER_AFTER_PIPES").is_ok_and(|v| v.contains(hash));
        assert_eq!(crate::mac_switches::barrier_after(hash), named);
        let program = std::fs::read(std::path::Path::new(&dir).join(format!("{hash}.compute.cdxil"))).expect("the program");
        let records = crate::resource::test_buffer(1 << 16);
        let (at, len) = crate::resource::buffer_bytes(records).expect("a buffer");
        crate::metal::memory::wrap(at as usize, len as usize);
        let signature = crate::signature::test_signature(12, 2);
        for after in [true, false] {
            let pipeline = crate::pipeline::pipeline_for_test("compute", &program, None, |p| p.barrier_after = after);
            let mut r = Recording { pipeline: pipeline as usize, ..Recording::default() };
            r.dispatch([1, 1, 1], 0);
            let (dispatch, barrier) = (Kind::Dispatch as u64, Kind::Barrier as u64);
            let ours = |r: &Recording| -> Vec<u64> { r.current.stream.kinds().into_iter().filter(|k| [dispatch, barrier, Kind::Indirect as u64].contains(k)).collect() };
            assert_eq!(ours(&r), if after { vec![dispatch, barrier] } else { vec![dispatch] });
            r.dispatch([1, 1, 1], 0);
            assert!(r.indirect(signature, 1, records, 0, std::ptr::null_mut(), 0));
            assert_eq!(ours(&r).iter().filter(|k| **k == barrier).count(), if after { 3 } else { 0 });
            assert_eq!(*ours(&r).last().unwrap(), if after { barrier } else { Kind::Indirect as u64 });
        }
        crate::metal::memory::unwrap(at as usize, 0);
    }

    /// Whole numbers cleared into a normalized texture: each channel's bits.
    #[test]
    fn whole_numbers_clear_a_normalized_texture_by_its_channels_bits() {
        use crate::metal::format::mtl;
        let of = |format, values| uint_clear_words(format, values).map(f32::from_bits);
        assert_eq!(of(mtl::RGBA8_UNORM, [0, 1, 255, u32::MAX]), [0.0, 1.0 / 255.0, 1.0, 1.0]);
        assert_eq!(of(mtl::RGBA8_SNORM, [0, 0x7F, 0x80, 0xFF]), [0.0, 1.0, -1.0, -1.0 / 127.0]);
        assert_eq!(of(mtl::RGBA16_UNORM, [0, 1, 0x1_8000, 0xFFFF]), [0.0, 1.0 / 65535.0, 32768.0 / 65535.0, 1.0]);
        assert_eq!(of(mtl::RGBA16_SNORM, [0, 0x7FFF, 0x8000, 0xFFFF]), [0.0, 1.0, -1.0, -1.0 / 32767.0]);
        assert_eq!(of(mtl::RGB10A2_UNORM, [0, 1023, 511, 3]), [0.0, 1.0, 511.0 / 1023.0, 1.0]);
        assert_eq!(of(mtl::RGB10A2_UNORM, [0, 0, 0, 1])[3], 1.0 / 3.0);
        assert_eq!(of(mtl::R32_FLOAT, [0, 2, 5, 10]), [0.0, 2.0, 5.0, 10.0]);
    }

    /// `VICTORY_METAL_RECT_VERTEX`: a rectangle list is drawn by its second
    /// pipeline with twice the vertices where the list is of the half that
    /// does, else through the geometry program; an indexed one always through
    /// that. The program is the title's own.
    #[test]
    #[ignore = "needs VICTORY_METAL_RECT_VERTEX=1 and VICTORY_TEST_DUMP_DIR, the title's programs"]
    fn rectangle_lists_are_drawn_by_either_pipeline() {
        use crate::metal::stream::Kind;
        let dir = std::env::var("VICTORY_TEST_DUMP_DIR").expect("the folder");
        let bytes = std::fs::read(std::path::Path::new(&dir).join("30ee260ef303ac7b.vertex.cdxil")).expect("the program");
        let pipeline = crate::pipeline::rectangles_for_test(&bytes);
        let p = crate::pipeline::metal_pipeline(pipeline).expect("made");
        let (second, sizes) = (p.rect_vertex.expect("a second pipeline"), p.geometry.expect("a geometry program"));
        assert!(second != p.handle);
        let depth = crate::resource::test_texture_depth(64, 64);
        let mut recorded = Vec::new();
        for by_vertices in [true, false] {
            let mut r = Recording { rect_vertex: Some(by_vertices), topology: RECTANGLE_LIST, pipeline: pipeline as usize, ..Recording::default() };
            r.depth = Some(RtvRecord::whole(depth));
            assert!(r.pass());
            for (vertices, instances) in [(3, 1), (7, 5), (2, 1), (6, 0)] {
                r.draw(vertices, instances, 0, 9);
            }
            assert!(!r.rect_draw);
            r.end_pass();
            let of = |kind: Kind| r.current.stream.operands(kind);
            if by_vertices {
                assert_eq!(of(Kind::RenderPipeline).iter().map(|o| o[0]).collect::<Vec<_>>(), [second]);
                assert_eq!(of(Kind::Draw), [[3, 0, 6, 1, 9], [3, 0, 12, 5, 9]]);
                assert!(of(Kind::DrawGeometry).is_empty());
            } else {
                assert_eq!(of(Kind::RenderPipeline).iter().map(|o| o[0]).collect::<Vec<_>>(), [p.handle]);
                assert!(of(Kind::Draw).is_empty());
                let drawn = of(Kind::DrawGeometry);
                assert_eq!(drawn[0][2..], [3, 1, 0, 0, 9, sizes[0], sizes[1], sizes[2]]);
            }
            recorded.push(r);
        }
    }

    /// `VICTORY_METAL_AB=clearpass`: the halves by frames, and the setting.
    #[test]
    fn the_halves_of_a_run_are_blocks_of_frames() {
        const H: u64 = HALF_FRAMES;
        for (from, to) in [(0, 0), (0, H), (0, H + 1), (H - 1, 2 * H + 1), (H + 9, H + 10), (100, 5000), (2 * H - 1, 2 * H), (2 * H, 4 * H)] {
            let b = (from..to).filter(|&f| half_b(f)).count() as u64;
            assert_eq!(frames_by_half(from, to), [to - from - b, b], "{from}..{to}");
        }
        assert!(!half_b(H - 1) && half_b(H) && half_b(2 * H - 1) && !half_b(2 * H));
        use PastPass::{Halves, Off, On};
        for (on, ab, want) in [
            (false, None, Off),
            (false, Some("clearpass"), Off),
            (true, None, On),
            (true, Some("bounds"), On),
            (true, Some("clearpass"), Halves),
        ] {
            assert_eq!(past_pass_rule(on, ab), want, "{on} {ab:?}");
        }
    }

    /// `VICTORY_METAL_CLEAR_PAST_PASS`: what a clear, passes to other
    /// targets and barriers record in every order, with the switch and
    /// without (B a barrier, P a pass, E its end, C the pass clears a
    /// target at its load), and with `VICTORY_METAL_CLEAR_PAST_BARRIER`.
    #[test]
    fn clears_wait_past_passes_to_other_targets_until_a_barrier() {
        let name = "clears_wait_past_passes_to_other_targets_until_a_barrier";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        }
        let [a, b, c] = [(); 3].map(|_| crate::resource::test_target(64, 64, 28));
        let array = crate::resource::test_target_array(64, 64, 28, 4, 2);
        let one = |level, slice| RtvRecord::slices(array, 28, level, slice, 1);
        let clear = |r: &mut Recording, v: RtvRecord| r.clear_target(&v, [1.0, 0.0, 0.0, 1.0], &[]);
        let pass = |r: &mut Recording, v: RtvRecord| {
            r.colors = vec![Some(v)];
            assert!(r.pass());
        };
        let whole = RtvRecord::whole;
        let global = |r: &mut Recording| r.barrier_recorded(true, true, &[], Vec::new());
        let named = |r: &mut Recording, res| r.barrier_recorded(false, true, &[res], Vec::new());
        // With the switch, without it.
        let both = |past_barrier: bool, f: &dyn Fn(&mut Recording)| {
            [true, false].map(|on| {
                let mut r = Recording { past_barrier_test: Some(past_barrier), past_pass: Some(on), ..Recording::default() };
                f(&mut r);
                told(&r)
            })
        };
        // The clear waits for its own pass, past one other or more.
        assert_eq!(both(false, &|r| { clear(r, whole(a)); pass(r, whole(b)); pass(r, whole(a)); }), ["PEPC", "PCEPEP"]);
        assert_eq!(both(false, &|r| { clear(r, whole(a)); pass(r, whole(b)); pass(r, whole(c)); pass(r, whole(a)); }), ["PEPEPC", "PCEPEPEP"]);
        // A barrier between the clear and the other pass: as without it.
        for res in [a, b, c] {
            let [on, off] = both(false, &|r| { clear(r, whole(a)); named(r, res); pass(r, whole(b)); pass(r, whole(a)); });
            assert_eq!(on, off, "a barrier before the pass");
        }
        assert_eq!(both(false, &|r| { clear(r, whole(a)); global(r); pass(r, whole(b)); pass(r, whole(a)); }), ["PCEBPEP"; 2]);
        assert_eq!(both(true, &|r| { clear(r, whole(a)); global(r); pass(r, whole(b)); pass(r, whole(a)); }), ["PCEBPEP"; 2]);
        // A barrier after the other pass: the clear goes before it, or with
        // the other switch past that too.
        assert_eq!(both(false, &|r| { clear(r, whole(a)); pass(r, whole(b)); global(r); pass(r, whole(a)); }), ["PEPCEBP", "PCEPEBP"]);
        assert_eq!(both(true, &|r| { clear(r, whole(a)); pass(r, whole(b)); global(r); pass(r, whole(a)); }), ["PEBPC", "PCEPEBP"]);
        // One that names the cleared target flushes it; one that names
        // another leaves it to the next pass, which flushes it.
        assert_eq!(both(false, &|r| { clear(r, whole(a)); pass(r, whole(b)); named(r, a); }), ["PEPCEB", "PCEPB"]);
        assert_eq!(both(false, &|r| { clear(r, whole(a)); pass(r, whole(b)); named(r, c); pass(r, whole(c)); }), ["PBEPCEP", "PCEPBEP"]);
        // A clear after the barrier is a clear with none since.
        assert_eq!(both(false, &|r| { clear(r, whole(a)); global(r); clear(r, whole(a)); pass(r, whole(b)); pass(r, whole(a)); })[0], "PCEBPEPC");
        // Other work and the close flush it, after the pass it waited past.
        assert_eq!(both(false, &|r| { clear(r, whole(a)); pass(r, whole(b)); r.flush_pending_clears(ClearWhy::Dispatch); r.end_pass(); }), ["PEPCE", "PCEPE"]);
        // Another slice or level is another target; a pass to all of them is not.
        assert_eq!(both(false, &|r| { clear(r, one(0, 0)); pass(r, one(0, 1)); pass(r, one(0, 0)); })[0], "PEPC");
        assert_eq!(both(false, &|r| { clear(r, one(1, 0)); pass(r, one(0, 0)); pass(r, one(1, 0)); })[0], "PEPC");
        let all = RtvRecord::slices(array, 28, 0, 0, 4);
        assert_eq!(both(false, &|r| { clear(r, one(0, 2)); pass(r, all); }), ["PCEP"; 2]);
        assert_eq!(both(false, &|r| { clear(r, all); pass(r, one(0, 2)); }), ["PCEP"; 2]);
        // Two clears of some of the same slices keep their order: neither
        // waits, and a second one flushes the first that did.
        assert_eq!(both(false, &|r| { clear(r, all); clear(r, one(0, 1)); pass(r, whole(b)); }), ["PCEPCEP"; 2]);
        assert_eq!(both(false, &|r| { clear(r, all); pass(r, whole(b)); clear(r, one(0, 1)); pass(r, all); })[0], "PEPCEPCEP");
        // A cleared depth target waits past a colour pass.
        let depth = crate::resource::test_texture_depth(64, 64);
        let depth_clear = |r: &mut Recording| {
            let (a, tex, size, slice_count, view_format) = attachment(&whole(depth), true).expect("a depth target");
            let (color, dval, sval) = ([0.0; 4], 0.5, 0);
            r.pending_clears.push(PendingClear { resource: depth, a, tex, size, slice_count, view_format, depth: true, flags: 1, color, dval, sval, barrier: false, past_pass: false, memory: crate::resource::texture_span(depth).expect("its memory") });
        };
        let to_depth = |r: &mut Recording| {
            r.depth = Some(whole(depth));
            pass(r, whole(b));
        };
        assert_eq!(both(false, &|r| { depth_clear(r); pass(r, whole(b)); to_depth(r); }), ["PEPC", "PCEPEP"]);
    }

    /// Two resources of the title's in one memory are one texture here, and a
    /// third in some of it another: what is done to one finds the clear of
    /// the other that waited past a pass.
    #[test]
    fn a_waiting_clear_is_found_through_every_resource_of_its_memory() {
        let name = "a_waiting_clear_is_found_through_every_resource_of_its_memory";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        }
        // (8 bytes a texel: the third is in the half past 4 bytes a texel.)
        let [a, same, inside] = crate::resource::test_targets_in_one_memory(512, 512, 10);
        let b = crate::resource::test_target(64, 64, 28);
        let whole = RtvRecord::whole;
        let of = |r| crate::metal::texture::texture(r).expect("a target");
        assert!(Arc::ptr_eq(&of(a), &of(same)) && !Arc::ptr_eq(&of(a), &of(inside)), "{name}: one texture, and another");
        let pass = |r: &mut Recording, v: RtvRecord| {
            r.colors = vec![Some(v)];
            assert!(r.pass());
        };
        let red = [1.0, 0.0, 0.0, 1.0];
        let on = |f: &dyn Fn(&mut Recording)| {
            let mut r = Recording { past_barrier_test: Some(false), past_pass: Some(true), ..Recording::default() };
            r.clear_target(&whole(a), red, &[]);
            pass(&mut r, whole(b));
            assert_eq!((r.pending_clears.len(), told(&r).as_str()), (1, "P"), "{name}: it waits past the pass to b");
            f(&mut r);
            told(&r)
        };
        for other in [same, inside] {
            // A barrier on the other, for the open pass or a copy to read it.
            assert_eq!(on(&|r| r.barrier_recorded(false, true, &[other], Vec::new())), "PEPCEB");
            // A copy from it with no barrier at all.
            assert_eq!(on(&|r| r.flush_clears_for(other, ClearWhy::Copy)), "PEPCE");
            // A pass to it. (The same texture: the pass takes the clear.)
            assert_eq!(on(&|r| pass(r, whole(other))), if other == same { "PEPC" } else { "PEPCEP" });
        }
        // A clear through the other resource replaces it, and one of another
        // texture there flushes it first.
        assert_eq!(on(&|r| { r.clear_target(&whole(same), red, &[]); pass(r, whole(a)); }), "PEPC");
        assert_eq!(on(&|r| r.clear_target(&whole(inside), red, &[])), "PEPCE");
        // Beside it: nothing to do with it.
        assert_eq!(on(&|r| r.flush_clears_for(b, ClearWhy::Copy)), "P");
    }

    /// A depth target's clear that waits goes before a copy of what a
    /// program wrote into its twin.
    #[test]
    fn a_waiting_depth_clear_goes_before_a_twin_copy() {
        use crate::metal::stream::Kind;
        use crate::metal::texture::{DEPTH, TWIN};
        let name = "a_waiting_depth_clear_goes_before_a_twin_copy";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        }
        let (depth, b) = (crate::resource::test_texture_depth(64, 64), crate::resource::test_target(64, 64, 28));
        let mut r = Recording { past_pass: Some(true), ..Recording::default() };
        let (a, tex, size, slice_count, view_format) = attachment(&RtvRecord::whole(depth), true).expect("a depth target");
        let t = tex.clone();
        assert!(t.depth_twin().is_some(), "{name}: a twin");
        r.use_depth_twin(&t, DEPTH, true);
        let memory = r.clear_memory(depth);
        r.pending_clears.push(PendingClear {
            resource: depth, a, tex, size, slice_count, view_format, depth: true, flags: 1, color: [0.0; 4], dval: 0.5, sval: 0, barrier: false, past_pass: false, memory,
        });
        r.colors = vec![Some(RtvRecord::whole(b))];
        assert!(r.pass());
        r.use_depth_twin(&t, TWIN, true);
        let kinds = r.current.stream.kinds();
        let sync = kinds.iter().position(|&k| k == Kind::SyncDepth as u64).expect("a copy to the twin");
        assert_eq!(kinds[..sync].iter().filter(|&&k| k == Kind::Pass as u64).count(), 2, "{name}: {kinds:?}");
        assert!(r.pending_clears.is_empty());
    }

    /// The commands of `r` for the table above.
    fn told(r: &Recording) -> String {
        use crate::metal::stream::Kind;
        let mut out = String::new();
        for (kind, o) in commands(r.current.stream.words()) {
            if kind == Kind::Barrier as u64 {
                out.push('B');
            } else if kind == Kind::EndPass as u64 {
                out.push('E');
            } else if kind == Kind::Pass as u64 {
                out.push('P');
                if (0..8).map(|i| 5 * i).chain([40, 44]).any(|i| o[i] != 0 && o[i + 2] & 0xff == 1) {
                    out.push('C');
                }
            }
        }
        out
    }

    fn commands(words: &[u64]) -> impl Iterator<Item = (u64, &[u64])> {
        let mut at = 0;
        std::iter::from_fn(move || {
            let head = *words.get(at)?;
            let len = ((head >> 16) & 0xffff).max(1) as usize;
            let command = (head & 0xffff, &words[at + 1..at + len]);
            at += len;
            Some(command)
        })
    }

    /// Clears, passes, barriers and reads in orders by chance, of three
    /// targets and the slices of a fourth: with `VICTORY_METAL_CLEAR_PAST_PASS`
    /// and `VICTORY_METAL_CLEAR_PAST_BARRIER` in every combination, each draw
    /// and dispatch finds in every target a barrier made readable, and in
    /// those it draws to, what the title's calls say; and so at the end.
    /// What a target holds is followed through the recorded commands: its
    /// last clear and the draws since. (Where the recorder is wrong with
    /// neither switch, the same wrong will do: it may lose the order of two
    /// clears of some of the same slices with nothing between, those of a
    /// slice and of the whole array, as it did before the switch.)
    #[test]
    fn what_is_read_is_the_same_with_clears_that_wait_past_passes() {
        use crate::metal::stream::Kind;
        use std::collections::HashMap;
        let name = "what_is_read_is_the_same_with_clears_that_wait_past_passes";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        }
        let [first, again, _] = crate::resource::test_targets_in_one_memory(128, 128, 28);
        let single = [first, crate::resource::test_target(128, 128, 28), crate::resource::test_target(128, 128, 28)];
        let array = crate::resource::test_target_array(128, 128, 28, 3, 1);
        // Views: each target, each slice of the array, all of the array, and
        // the first target through another resource in its memory.
        // (resource, view, the subresources by number: 0 to 2, then the slices)
        let mut views: Vec<(This, RtvRecord, Vec<usize>)> = single.iter().enumerate().map(|(i, &t)| (t, RtvRecord::whole(t), vec![i])).collect();
        views.extend((0..3).map(|s| (array, RtvRecord::slices(array, 28, 0, s, 1), vec![3 + s as usize])));
        views.push((array, RtvRecord::slices(array, 28, 0, 0, 3), vec![3, 4, 5]));
        views.push((again, RtvRecord::whole(again), vec![0]));
        let place: HashMap<u64, usize> =
            single.iter().chain([&array]).enumerate().map(|(i, &t)| (crate::metal::texture::texture(t).expect("target").handle, i)).collect();
        const READ: u32 = 1;
        #[derive(Clone, Copy, Debug)]
        enum Op {
            Clear(usize),
            /// A pass to a view and a second one, with a draw.
            Draw(usize, usize),
            Global,
            Named(usize),
            Dispatch,
            /// The read of a barriered target by a copy: flushes its clears alone.
            Copy(usize),
        }
        let two = |v: usize, w: usize| views[v].2.len() == 1 && views[w].2.len() == 1 && views[v].2 != views[w].2;
        let record = |ops: &[Op], past_pass: bool, past_barrier: bool| {
            let mut r = Recording { past_barrier_test: Some(past_barrier), past_pass: Some(past_pass), ..Recording::default() };
            for (id, op) in ops.iter().enumerate() {
                match *op {
                    Op::Clear(v) => r.clear_target(&views[v].1, [id as f32, 0.0, 0.0, 1.0], &[]),
                    Op::Draw(v, w) => {
                        r.colors = vec![Some(views[v].1)];
                        if two(v, w) {
                            r.colors.push(Some(views[w].1));
                        }
                        assert!(r.pass());
                        r.current.stream.stencil_ref(id as u32, 0);
                    }
                    Op::Global => r.barrier_recorded(true, true, &[], Vec::new()),
                    Op::Named(v) => r.barrier_recorded(false, true, &[views[v].0], Vec::new()),
                    Op::Dispatch => {
                        r.flush_pending_clears(ClearWhy::Dispatch);
                        r.end_pass();
                        r.current.stream.stencil_ref(id as u32, READ);
                    }
                    Op::Copy(v) => {
                        r.flush_clears_for(views[v].0, ClearWhy::Copy);
                        r.end_pass();
                        r.current.stream.stencil_ref(id as u32, READ);
                    }
                }
            }
            r.flush_pending_clears(ClearWhy::Close);
            r.end_pass();
            r
        };
        // What each subresource holds at each draw or read, and at the end.
        let follow = |r: &Recording| {
            let mut held: [Vec<u64>; 6] = Default::default();
            let mut seen: HashMap<u64, [Vec<u64>; 6]> = HashMap::new();
            let (mut open, mut passes): (Vec<usize>, usize) = (Vec::new(), 0);
            for (kind, o) in commands(r.current.stream.words()) {
                if kind == Kind::Pass as u64 {
                    passes += 1;
                    assert!(open.is_empty(), "a pass in a pass");
                    for c in (0..8).map(|i| &o[5 * i..5 * i + 5]).filter(|c| c[0] != 0) {
                        let (target, slice) = (place[&c[0]], (c[1] >> 16) as usize);
                        let layers = if target == 3 { o[51].max(1) as usize } else { 1 };
                        for s in 0..layers {
                            let at = if target == 3 { 3 + slice + s } else { target };
                            if c[2] & 0xff == 1 {
                                held[at] = vec![1 << 32 | c[3] & 0xffff_ffff];
                            }
                            open.push(at);
                        }
                    }
                } else if kind == Kind::EndPass as u64 {
                    open.clear();
                } else if kind == Kind::StencilRef as u64 {
                    seen.insert(o[0], held.clone());
                    open.iter().for_each(|&at| held[at].push(o[0]));
                }
            }
            seen.insert(u64::MAX, held);
            (seen, passes)
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut chance = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as usize % n
        };
        let (mut passes, mut reads, mut wrong) = ([0usize; 4], 0usize, [0usize; 4]);
        for round in 0..8000 {
            // First with clears of the whole array and no second resource,
            // then the other way round: then the switch must be right alone.
            if round == 4000 {
                println!("{reads} reads; wrong {wrong:?} (for the order of two clears); passes recorded: neither switch {}, past passes {}, past barriers {}, both {}", passes[0], passes[1], passes[2], passes[3]);
                assert!(wrong[1] <= wrong[0] && wrong[0] * 100 < reads, "{wrong:?} of {reads}");
                assert!(passes[1] < passes[0] && passes[3] < passes[2], "{passes:?}");
                (passes, reads, wrong) = ([0; 4], 0, [0; 4]);
            }
            let late = round >= 4000;
            let ops: Vec<Op> = (0..4 + chance(14))
                .map(|_| match chance(16) {
                    0..5 if late => Op::Clear([0, 1, 2, 3, 4, 5, 7][chance(7)]),
                    0..5 => Op::Clear(chance(7)),
                    5..11 => Op::Draw(chance(7 + usize::from(late)), chance(7 + usize::from(late))),
                    11 => Op::Global,
                    12 | 13 => Op::Named(chance(7 + usize::from(late))),
                    14 => Op::Dispatch,
                    _ => Op::Copy(chance(7 + usize::from(late))),
                })
                .collect();
            // What may be looked at, by op: the targets a barrier followed the
            // last write of (the title may read them), and those drawn to.
            let mut written = [false; 6];
            let mut may: HashMap<u64, Vec<usize>> = HashMap::new();
            // And what each holds there by the title's calls.
            let mut right: [Vec<u64>; 6] = Default::default();
            let mut truth: HashMap<u64, [Vec<u64>; 6]> = HashMap::new();
            for (id, op) in ops.iter().enumerate() {
                let drawn = |v: usize, w: usize| {
                    views[v].2.iter().chain(two(v, w).then_some(&views[w].2).into_iter().flatten()).copied().collect::<Vec<_>>()
                };
                truth.insert(id as u64, right.clone());
                match *op {
                    Op::Clear(v) => views[v].2.iter().for_each(|&s| right[s] = vec![1 << 32 | u64::from((id as f32).to_bits())]),
                    Op::Draw(v, w) => drawn(v, w).into_iter().for_each(|s| right[s].push(id as u64)),
                    _ => {}
                }
                let readable = |written: &[bool; 6]| (0..6).filter(|&s| !written[s]).collect::<Vec<_>>();
                match *op {
                    Op::Clear(v) => views[v].2.iter().for_each(|&s| written[s] = true),
                    Op::Draw(v, w) => {
                        let to = drawn(v, w);
                        let mut all = readable(&written);
                        all.extend(&to);
                        to.iter().for_each(|&s| written[s] = true);
                        may.insert(id as u64, all);
                    }
                    Op::Global => written = [false; 6],
                    Op::Named(v) => (0..6).filter(|&s| views.iter().any(|x| x.0 == views[v].0 && x.2.contains(&s))).for_each(|s| written[s] = false),
                    Op::Dispatch => {
                        may.insert(id as u64, readable(&written));
                    }
                    Op::Copy(v) => {
                        may.insert(id as u64, readable(&written).into_iter().filter(|s| views[v].2.contains(s)).collect());
                    }
                }
            }
            may.insert(u64::MAX, (0..6).collect());
            truth.insert(u64::MAX, right);
            let mut first = None;
            for (k, (past_pass, past_barrier)) in [(false, false), (true, false), (false, true), (true, true)].into_iter().enumerate() {
                let (seen, n) = follow(&record(&ops, past_pass, past_barrier));
                passes[k] += n;
                let first = first.get_or_insert_with(|| seen.clone());
                for (id, subs) in &may {
                    for &s in subs {
                        reads += 1;
                        let want = &truth[id][s];
                        if seen[id][s] == *want {
                            continue;
                        }
                        wrong[k] += 1;
                        assert_eq!(seen[id][s], first[id][s], "{want:?} is right; round {round}, at {id}, target {s}, past passes {past_pass}, past barriers {past_barrier}: {ops:?}");
                    }
                }
            }
        }
        println!("with two resources in one memory: {reads} reads; wrong {wrong:?}; passes recorded: {passes:?}");
        assert_eq!((wrong[1], wrong[3]), (0, 0), "with the switch");
        assert!(passes[1] < passes[0] && passes[3] < passes[2], "{passes:?}");
    }

    /// `VICTORY_METAL_CLEAR_PAST_PASS` on the GPU: a target cleared before a
    /// pass to another, and drawn to after it, holds its clear, and the other
    /// its own; the same with a barrier and a flush between.
    #[test]
    fn a_clear_kept_past_a_pass_lands_on_the_gpu() {
        let name = "a_clear_kept_past_a_pass_lands_on_the_gpu";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        let [a, b] = [(); 2].map(|_| crate::resource::test_target(64, 64, 28));
        let [red, blue, green] = [[1.0, 0.0, 0.0, 1.0], [0.0, 0.0, 1.0, 1.0], [0.0, 1.0, 0.0, 1.0]];
        let pass = |r: &mut Recording, res| {
            r.colors = vec![Some(RtvRecord::whole(res))];
            assert!(r.pass());
        };
        for end in 0..3 {
            let mut r = Recording { past_barrier_test: Some(true), past_pass: Some(true), ..Recording::default() };
            for res in [a, b] {
                r.clear_target(&RtvRecord::whole(res), green, &[]);
            }
            r.flush_pending_clears(ClearWhy::Close);
            r.current.stream.barrier();
            r.clear_target(&RtvRecord::whole(a), red, &[]);
            r.clear_target(&RtvRecord::whole(b), blue, &[]);
            pass(&mut r, b);
            assert_eq!(r.pending_clears.len(), 1, "{name}: a's clear waits past the pass to b");
            match end {
                0 => pass(&mut r, a),
                1 => {
                    r.barrier_recorded(true, true, &[], Vec::new());
                    pass(&mut r, a);
                }
                _ => r.flush_pending_clears(ClearWhy::Dispatch),
            }
            r.end_pass();
            let out = [(); 2].map(|_| m.new_buffer(65536).expect("readback"));
            r.current.stream.barrier();
            for (res, out) in [a, b].iter().zip(&out) {
                let t = crate::metal::texture::texture(*res).expect("target");
                r.current.stream.download(t.handle, 0, 0, [0, 0, 0], [64, 64, 1], out.handle, 0, 256, 256 * 64);
            }
            let serial = m.submit(&mut r.current.stream).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
            assert_eq!(m.errors(), 0, "{name}: GPU errors");
            for (out, want) in out.iter().zip([[255, 0, 0, 255], [0, 0, 255, 255]]) {
                // SAFETY: the GPU finished; 64 rows of 256 bytes.
                let px = unsafe { std::slice::from_raw_parts(out.cpu as *const u8, 256 * 64) };
                assert!(px.chunks_exact(4).all(|p| p == want), "{name}: end {end}, {:?} for {want:?}", &px[..4]);
                m.release(out.handle);
            }
        }
    }

    /// With VICTORY_METAL_CLEAR_PAST_PASS=1, VICTORY_METAL_AB=clearpass and
    /// VICTORY_METAL_GPU_TIMES=1: seven seconds of command buffers of one half,
    /// the other, both and neither, for the bridge's "ab clearpass" (or "ab
    /// rects") line.
    #[test]
    #[ignore = "seven seconds, for the bridge's line; needs the switches"]
    fn the_bridge_tells_the_halves_of_passes_apart() {
        let m = crate::metal::metal().expect("the bridge");
        assert!(clear_halves() || rect_halves(), "the switches");
        let [a, b] = [(); 2].map(|_| crate::resource::test_target(512, 512, 28));
        let until = std::time::Instant::now() + std::time::Duration::from_secs(7);
        let mut counts = [0u64; 4];
        while std::time::Instant::now() < until {
            for kind in [0usize, 1, 1, 1, 2, 3] {
                let mut r = Recording { past_pass: Some(true), ..Recording::default() };
                for (i, res) in [a, b].into_iter().enumerate().filter(|_| kind < 3) {
                    r.current.stream.set_half_b(kind == 1 || (kind == 2 && i == 1));
                    r.colors = vec![Some(RtvRecord::whole(res))];
                    assert!(r.pass());
                }
                r.end_pass();
                if kind == 3 {
                    r.current.stream.barrier();
                }
                let serial = m.submit(&mut r.current.stream).expect("submit");
                assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
                counts[kind] += 1;
            }
        }
        println!("command buffers: A {}, B {}, both {}, with no pass {}; two passes each", counts[0], counts[1], counts[2], counts[3]);
    }

    /// `VICTORY_METAL_INIT_PROBE_RAYS`: the zeroing of the probe directions
    /// takes whole probes only, and on the GPU zeroes its range and nothing
    /// beside it (under Wine with the bridge; else SKIPPED).
    #[test]
    fn probe_directions_are_zeroed_in_their_range_alone() {
        let name = "probe_directions_are_zeroed_in_their_range_alone";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        let buffer = test_buffer(1 << 16);
        let (at, len) = buffer_bytes(buffer).expect("buffer memory");
        crate::metal::memory::wrap(at as usize, len as usize);
        // SAFETY: the test buffer is idle until the submission.
        unsafe { std::ptr::write_bytes(at, 0x5a, len as usize) };
        let mut r = Recording::default();
        let start = at as u64 + 512;
        r.clear_probe_directions(start, 508);
        assert!(r.current.gpu_writes.is_empty(), "{name}: not whole probes, nothing");
        r.clear_probe_directions(start, 1024);
        assert_eq!(r.current.gpu_writes, [(start as usize, 1024)]);
        let serial = m.submit(&mut r.current.stream).expect("submit");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "{name}: the GPU did not finish");
        assert_eq!(m.errors(), 0, "{name}: GPU errors");
        // SAFETY: the GPU finished and the wrap is live.
        let bytes = unsafe { std::slice::from_raw_parts(at, len as usize) };
        assert!(bytes[..512].iter().all(|&v| v == 0x5a), "{name}: before the range");
        assert!(bytes[512..1536].iter().all(|&v| v == 0), "{name}: the range");
        assert!(bytes[1536..].iter().all(|&v| v == 0x5a), "{name}: after the range");
        crate::metal::memory::unwrap(at as usize, 0);
    }

    /// mac (`VICTORY_FRAME_SEAM`, `VICTORY_CHAIN_PLACES`, `VICTORY_LIGHT_SETS`):
    /// what a dispatch is said to touch is what the title's records name when
    /// it is recorded, not what our slots were made from before: a slot of a
    /// table, which is made while the dispatch is recorded, and one the
    /// program takes from the heap itself, which is not made before the
    /// submission, each written again between two dispatches of one program.
    #[test]
    fn a_dispatch_touches_what_its_slots_name_when_it_is_recorded() {
        use super::super::light_sets::{Access, Domain};
        use victory_shader::emit::host_slot::CONST;
        use victory_shader::emit::{HeapUse, HostShader};
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let name = "a_dispatch_touches_what_its_slots_name_when_it_is_recorded";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        }
        const STEP: u64 = 32;
        let (in_table, in_heap) = (2u32, 5u32);
        // SAFETY: a fresh allocation of ours, zeros; kept for the run, as the twin that reads it.
        let records = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        assert_ne!(records, 0);
        let twin: &'static crate::descriptor::metal::MetalHeap = Box::leak(Box::new(crate::descriptor::metal::MetalHeap::new(false, 8).expect("a view heap")));
        // A program that reads the first slot of its table and writes heap slot 5.
        let host = HostShader {
            stage: victory_shader::HwStage::Cs,
            dxil: Vec::new(),
            user_data: Vec::new(),
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_srv_bytes: Vec::new(),
            memory: false,
            memory_writes: false,
            view_addresses: false,
            heap: true,
            heap_writes: true,
            uav_writes: true,
            view_marks: false,
            host_reads: Default::default(),
            heap_uses: Arc::new(vec![HeapUse { programs: vec![vec![CONST, in_heap]], unordered: true, written: true, ..HeapUse::default() }]),
        };
        let used = victory_shader::UsedResource {
            kind: victory_shader::ResourceType::Srv,
            root: RootType::Table,
            table_offset_dwords: 0,
            lower_bound: 0,
            stride: 0,
            dwords: 4,
            user_data: 0,
            slot: 0,
        };
        let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
        let shader = crate::pipeline::Shader::for_test("compute", crate::pipeline::Translated { host, used: vec![used], format: false, tables: Default::default() });
        let p = crate::pipeline::metal::MetalPipeline {
            compute: true,
            mesh: false,
            handle: 0,
            threads: [1; 3],
            depth: 0,
            wire: None,
            raster: Default::default(),
            layout,
            stages: vec![(shader, Visibility::All)],
            plans: plan::unplanned(1),
            geometry: None,
            rect_vertex: None,
            barrier_after: false,
            light_tiles: false,
            vertex_slots: 0,
            rect_inputs: Vec::new(),
            static_samplers: vec![0],
        };
        let buffers = [(); 4].map(|_| test_buffer(1 << 16));
        let gpu = buffers.map(|b| {
            let (at, len) = buffer_bytes(b).expect("buffer memory");
            crate::metal::memory::wrap(at as usize, len as usize);
            crate::metal::memory::peek(at as u64).expect("wrapped").0
        });
        struct Off;
        impl Drop for Off {
            fn drop(&mut self) {
                super::super::frame_seam::FORCED.set(0);
            }
        }
        let _off = Off;
        super::super::frame_seam::FORCED.set(1);
        let mut r = Recording::default();
        r.heap_spans[0] = Some((records, records + 8 * STEP, STEP, twin));
        r.roots[1] = vec![Root::Table(records + u64::from(in_table) * STEP)];
        let place = |slot: u32| records + u64::from(slot) * STEP;
        for (k, [read, written]) in [[0usize, 1], [2, 3]].into_iter().enumerate() {
            let title = std::ptr::null();
            crate::descriptor::create_srv(title, buffers[read], std::ptr::null(), place(in_table));
            crate::descriptor::create_uav(title, buffers[written], std::ptr::null(), std::ptr::null(), place(in_heap));
            let heap_slot_made = !twin.needs_mirror(in_heap, place(in_heap));
            assert!(r.arguments_into_as(&p, 0, true, &mut Vec::new(), &mut Vec::new(), false));
            let mut said = r.light.seam.dispatches();
            let d = said.pop().expect("the dispatch is read");
            assert!(said.is_empty());
            let (_, ranges, stops) = d.parts();
            assert_eq!(
                ranges,
                {
                    let mut want = vec![
                        (Domain::Buffer, Access::Read, gpu[read], gpu[read] + (1 << 16)),
                        (Domain::Buffer, Access::Written, gpu[written], gpu[written] + (1 << 16)),
                    ];
                    want.sort_unstable();
                    want
                },
                "{name}: dispatch {k}"
            );
            assert!(stops.is_empty(), "{name}: dispatch {k}: {stops:?}");
            assert_eq!(d.slots.words(), "table:R:1/1/0;heap:W:1/1/0", "{name}: dispatch {k}");
            // Only read: the heap's slot is as it was.
            assert!(!heap_slot_made && twin.needs_mirror(in_heap, place(in_heap)), "{name}: the instrument made a slot");
            if k == 0 {
                // The submission's sync makes it: from now on it holds the first dispatch's.
                twin.sync_ranges(&[(0, 8)], records, STEP);
                assert!(!twin.needs_mirror(in_heap, place(in_heap)));
            }
        }
        for b in buffers {
            crate::metal::memory::unwrap(buffer_bytes(b).unwrap().0 as usize, 0);
        }
    }

    /// mac (`VICTORY_ATOMIC_TEXTURES`): the texture a program does atomic
    /// operations in is the one the title's record of its slot names when the
    /// arguments are made, by its format and size; a slot that names none is
    /// said, not left out; and nothing is made for it.
    #[test]
    fn the_textures_of_atomic_operations_are_said_by_their_records() {
        use super::super::atomic_textures::{READ, Use};
        use victory_shader::emit::{HostShader, UserData};
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let name = "the_textures_of_atomic_operations_are_said_by_their_records";
        if crate::metal::metal().is_none() {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        }
        const STEP: u64 = 32;
        const R8_UINT: u32 = 62;
        const R32_UINT: u32 = 42;
        // SAFETY: a fresh allocation of ours, zeros; kept for the run, as the twin that reads it.
        let records = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64;
        assert_ne!(records, 0);
        let twin: &'static crate::descriptor::metal::MetalHeap = Box::leak(Box::new(crate::descriptor::metal::MetalHeap::new(false, 8).expect("a view heap")));
        // Its user data word 9 is the third dword of the constants at the title's parameter 0.
        let host = HostShader {
            stage: victory_shader::HwStage::Cs,
            dxil: Vec::new(),
            user_data: vec![UserData { index: 9, slot: 0, root: RootType::Constants, dword: 2 }],
            samplers: Vec::new(),
            static_samplers: Vec::new(),
            root_cbvs: Vec::new(),
            root_srvs: Vec::new(),
            root_uavs: Vec::new(),
            root_srv_bytes: Vec::new(),
            memory: false,
            memory_writes: false,
            view_addresses: false,
            heap: true,
            heap_writes: true,
            uav_writes: true,
            view_marks: false,
            host_reads: Default::default(),
            heap_uses: Default::default(),
        };
        let layout = crate::pipeline::layout::layout(&[(&host, Visibility::All)], true, true);
        let shader = crate::pipeline::Shader::for_test("compute", crate::pipeline::Translated { host, used: Vec::new(), format: false, tables: Default::default() });
        let p = crate::pipeline::metal::MetalPipeline {
            compute: true,
            mesh: false,
            handle: 0,
            threads: [1; 3],
            depth: 0,
            wire: None,
            raster: Default::default(),
            layout,
            stages: vec![(shader, Visibility::All)],
            plans: plan::unplanned(1),
            geometry: None,
            rect_vertex: None,
            barrier_after: false,
            light_tiles: false,
            vertex_slots: 0,
            rect_inputs: Vec::new(),
            static_samplers: vec![0],
        };
        let mut r = Recording::default();
        r.heap_spans[0] = Some((records, records + 8 * STEP, STEP, twin));
        // The slots' base is slot 1's byte offset.
        r.roots[1] = vec![Root::Constants(vec![0, 0, STEP as u32])];
        let place = |slot: u32| records + u64::from(slot) * STEP;
        let (title, none) = (std::ptr::null(), std::ptr::null());
        let mask = crate::resource::test_texture_written(320, 180, R8_UINT);
        let words = crate::resource::test_texture_written(320, 720, R32_UINT);
        crate::descriptor::create_uav(title, words, none, std::ptr::null(), place(2));
        crate::descriptor::create_srv(title, mask, std::ptr::null(), place(3));
        let at = |offset, op| Use { word: 9, offset, op };
        // Slot 2 first names the wide texture, then the mask: as the title's records say when they are asked.
        let first = r.atomic_textures(&p, 0, true, &[at(32, "or")]);
        let (found, _) = first[0].1.clone().expect("a texture");
        assert_eq!((found.bits, found.title, found.size), (32, R32_UINT, [320, 720, 1]), "{name}");
        crate::descriptor::create_uav(title, mask, none, std::ptr::null(), place(2));
        let uses = [at(32, "or"), at(64, READ), at(64, "or"), at(96, "or"), at(1 << 20, "or"), Use { word: 8, offset: 0, op: "or" }];
        let said = r.atomic_textures(&p, 0, true, &uses);
        for k in 0..2 {
            let (found, memory) = said[k].1.clone().expect("a texture");
            assert_eq!((found.bits, found.title, found.size, found.levels, found.pool, found.resource), (8, R8_UINT, [320, 180, 1], 1, false, mask as usize as u64), "{name}: {k}");
            assert_ne!(memory, 0, "{name}");
        }
        let why: Vec<_> = said[2..].iter().map(|(_, found)| found.clone().unwrap_err()).collect();
        assert_eq!(why, ["not an unordered view", "an empty slot", "past the heap", "its user data word is not the program's"], "{name}");
        // Only read: our slots are as they were.
        assert!(twin.needs_mirror(2, place(2)) && twin.needs_mirror(3, place(3)), "{name}: the instrument made a slot");
    }

    #[cfg(victory_dxc_metal)]
    const ATOMIC_MARK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-atomic-mark.dxil"));
    #[cfg(victory_dxc_metal)]
    const ATOMIC_READ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/metal-atomic-read.dxil"));

    /// `VICTORY_METAL_R8_ATOMICS=1`: a program's atomic operations on an
    /// R8Uint texture keep every bit, seen through a read-only view of the
    /// title's format, and change none of the textures beside it; the
    /// texture's clears are those of 8 bits, as a target and through an
    /// unordered view; a copy between two such textures is made, one with a
    /// texture or a buffer of 8 bits is left out and counted; a view in
    /// another format there is none. Without the switch the texture is made
    /// as before (what its bits become is said: the GPU's own affair, on an
    /// M1 Max most are lost).
    #[cfg(victory_dxc_metal)]
    #[test]
    fn atomic_operations_on_r8_textures_keep_their_bits_in_wide_ones() {
        use crate::metal::format::mtl;
        use crate::metal::wide_r8::{FORCED, Left, counted};
        use victory_shader::emit::root::{Param, ParamKind, RootLayout, with_root_signature};
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let name = "atomic_operations_on_r8_textures_keep_their_bits_in_wide_ones";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        let layout = RootLayout {
            params: vec![Param { kind: ParamKind::Constants { dwords: 4 }, register: 0, space: 0, visibility: Visibility::All }],
            samplers: Vec::new(),
            flags: RootLayout::flags_for(true),
        };
        let mut made = Vec::new();
        for program in [ATOMIC_MARK, ATOMIC_READ] {
            match m.compute_pipeline(&with_root_signature(program, &layout.serialize()).expect("container")) {
                Ok(p) => made.push(p),
                Err(e) if e.contains("VICTORY_MSC_LIB") => {
                    println!("SKIPPED {name}: {e}");
                    return;
                }
                Err(e) => panic!("pipeline: {e}"),
            }
        }
        const W: u32 = 320;
        const H: u32 = 180;
        const TEXELS: usize = (W * H) as usize;
        const R8_UINT: u32 = 62;
        const R8_UNORM: u32 = 61;
        const R32_UINT: u32 = 42;
        // SAFETY: a fresh allocation of ours, of a heap's first entries.
        let at = unsafe { VirtualAlloc(std::ptr::null(), 1 << 16, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        let heap = m.wrap(at as *const u8, 1 << 16).expect("wrap the heap");
        let out = m.new_buffer((8 * TEXELS * 4).next_multiple_of(1 << 16)).expect("buffer");
        // SAFETY: eight textures of 4 bytes a texel; the GPU is idle when they are looked at.
        let got = unsafe { std::slice::from_raw_parts(out.cpu as *const u32, 8 * TEXELS) };
        // Views of whole textures as arrays of one, which the converter's own flags read a 2D texture as.
        let flags = std::env::var("VICTORY_METAL_MSC_FLAGS").ok().and_then(|v| u64::from_str_radix(v.trim_start_matches("0x"), 16).ok());
        let array = flags.is_none_or(|f| f & 0x200 != 0);
        let written = |format| if array { [format, 5, 0, 0, 1, 0, 0, 0, 0, 0] } else { [format, 4, 0, 0, 0, 0, 0, 0, 0, 0] };
        let read = |format| if array { [format, 5, 0x1688, 0, 0, 1, 0, 1, 0, 0] } else { [format, 4, 0x1688, 0, 0, 1, 0, 0, 0, 0] };
        let entry = |resource, desc: [u32; 10], unordered| crate::descriptor::metal::texture_entry_for_test(resource, &desc, unordered);
        for on in [false, true] {
            FORCED.set(Some(on));
            // Made one after another: 1, 3 and 5 are marked, those around them keep what they were cleared to.
            let masks = [(); 7].map(|_| crate::resource::test_target_written(W.into(), H, R8_UINT));
            let kept = masks.map(|t| crate::metal::texture::texture(t).expect("a texture"));
            let read_out = crate::resource::test_texture_written(W.into(), H, R32_UINT);
            let texels = crate::metal::texture::texture(read_out).expect("a texture");
            assert_eq!(kept.each_ref().map(|t| t.format), [if on { mtl::R32_UINT } else { mtl::R8_UINT }; 7], "{name}: {on}");
            assert!(kept.iter().all(|t| t.wide_r8() == on) && !texels.wide_r8(), "{name}: {on}");
            let set = |slot: usize, e: Option<[u64; 3]>| {
                // SAFETY: a slot of the heap above; the GPU is idle.
                unsafe { (at as *mut [u64; 3]).add(slot).write(e.expect("a view")) }
            };
            for (i, &mask) in masks.iter().enumerate() {
                set(1 + i, entry(mask, written(R8_UINT), true));
                set(11 + i, entry(mask, read(R8_UINT), false));
            }
            set(20, entry(read_out, written(R32_UINT), true));
            let mut r = Recording::default();
            for (i, &mask) in masks.iter().enumerate() {
                r.clear_target(&RtvRecord::whole(mask), if i % 2 == 1 { [0.0, 0.0, 0.0, 1.0] } else { [85.0; 4] }, &[]);
            }
            r.flush_pending_clears(ClearWhy::Close);
            r.end_pass();
            let s = &mut r.current.stream;
            s.barrier();
            let groups = [W.div_ceil(8), H.div_ceil(8), 1];
            let run = |s: &mut Stream, which: usize, ud: [u32; 4]| {
                let arguments: Vec<u8> = ud.iter().flat_map(|v| v.to_le_bytes()).collect();
                s.dispatch(made[which].handle, made[which].threads, (heap.handle, 0), &arguments, groups);
                s.barrier();
            };
            for i in [1, 3, 5] {
                run(s, 0, [1 + i, 0, 0, 0]);
            }
            let (row, image) = (u64::from(W) * 4, TEXELS as u64 * 4);
            for i in 0..7 {
                run(s, 1, [0, 11 + i, 20, 0]);
                s.download(texels.handle, 0, 0, [0; 3], [W, H, 1], out.handle, u64::from(i) * image, row, image);
                s.barrier();
            }
            r.close();
            let submit = |r: &Recording| {
                for segment in &r.done {
                    let serial = m.submit_words(segment.stream.words()).expect("the stream decodes");
                    assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial, "{name}: the GPU did not finish");
                }
                assert_eq!(m.errors(), 0, "{name}: a command buffer ended in an error");
            };
            submit(&r);
            let of = |i: usize| &got[i * TEXELS..][..TEXELS];
            let lost = [1, 3, 5].map(|i| of(i).iter().enumerate().filter(|&(k, &v)| v != 1 << (k as u32 % W % 8)).count());
            let beside = [0, 2, 4, 6].map(|i| of(i).iter().filter(|&&v| v != 85).count());
            println!("{name}: switch {on}: of {TEXELS} texels wrong in the marked textures {lost:?}, changed in those beside them {beside:?}");
            if !on {
                continue;
            }
            assert_eq!((lost, beside), ([0; 3], [0; 4]), "{name}");

            // Clears past 8 bits, as a target and by an unordered view; a copy between two kept wide.
            let mut r = Recording::default();
            r.clear_target(&RtvRecord::whole(masks[0]), [300.0; 4], &[]);
            r.flush_pending_clears(ClearWhy::Close);
            r.end_pass();
            let view = kept[1].view((mtl::R8_UINT, crate::metal::texture::kind::TWO, 0, 1, 0, 1, 0)).expect("a view");
            r.current.stream.clear_uav(2, view.handle, 0, u64::from(W) | u64::from(H) << 32, 1, crate::metal::wide_r8::clear_words([0x1_0007, 0, 0, 0]));
            r.current.stream.barrier();
            assert!(r.copy_region(&CopyLocation::whole(masks[2]), [0; 3], &CopyLocation::whole(masks[3]), None), "{name}: both are kept wide");
            let s = &mut r.current.stream;
            for i in 0..3 {
                run(s, 1, [0, 11 + i, 20, 0]);
                s.download(texels.handle, 0, 0, [0; 3], [W, H, 1], out.handle, u64::from(i) * image, row, image);
                s.barrier();
            }
            r.close();
            submit(&r);
            assert!(of(0).iter().all(|&v| v == 255) && of(1).iter().all(|&v| v == 7), "{name}: clears of 8 bits: {} {}", of(0)[0], of(1)[0]);
            assert!(of(2).iter().enumerate().all(|(k, &v)| v == 1 << (k as u32 % W % 8)), "{name}: the copy");

            // What is not translated: left out and counted, nothing recorded.
            let left = [Left::CopyTexture, Left::CopyFromBuffer, Left::CopyToBuffer, Left::View];
            let before = left.map(counted);
            let mut r = Recording::default();
            let narrow = test_texture(W.into(), H, R8_UINT, 1);
            let rows = CopyLocation::placed(test_buffer(1 << 16), PlacedFootprint { offset: 0, format: R8_UINT, width: W, height: H, depth: 1, row_pitch: 512 });
            assert!(!r.copy_region(&CopyLocation::whole(narrow), [0; 3], &CopyLocation::whole(masks[0]), None));
            assert!(!r.copy_region(&CopyLocation::whole(masks[0]), [0; 3], &CopyLocation::whole(narrow), None));
            assert!(!r.copy_region(&CopyLocation::whole(masks[0]), [0; 3], &rows, None));
            assert!(!r.copy_region(&rows, [0; 3], &CopyLocation::whole(masks[0]), None));
            assert!(r.current.stream.is_empty(), "{name}: something was recorded");
            assert!(entry(masks[0], read(R8_UNORM), false).is_none(), "{name}: a view Metal would stop at");
            let after = left.map(counted);
            assert!(std::array::from_fn::<_, 4, _>(|i| after[i] - before[i]).iter().zip([2, 1, 1, 1]).all(|(&n, least)| n >= least), "{name}: {before:?} {after:?}");
        }
        FORCED.set(None);
        for p in made {
            m.release(p.handle);
        }
        for h in [heap.handle, out.handle] {
            m.release(h);
        }
    }

    #[test]
    fn depth_twin_sync_and_clear_uav_work_on_metal() {
        let name = "depth_twin_sync_and_clear_uav_work_on_metal";
        let Some(m) = crate::metal::metal() else {
            println!("SKIPPED {name}: no Metal bridge (VICTORY_METAL_DLL, WINEDLLPATH)");
            return;
        };
        let test_depth = |dxgi: u32, check_stencil: bool| {
            let res = test_texture(16, 16, dxgi, 1);
            let mt = crate::metal::texture::texture(res).expect("depth metal texture");
            assert_eq!(mt.usage & 2, 0, "depth textures must not request ShaderWrite");
            let twin = mt.depth_twin().expect("depth twin");
            let p0 = &twin.planes[0];
            let (bpp, pattern_u32): (u64, u32) = if twin.is_u16 { (2, 0x7fff) } else { (4, 0.25f32.to_bits()) };
            let bpr = (16 * bpp).next_multiple_of(256);
            let out_d = m.new_buffer((bpr * 16).next_multiple_of(65536) as usize).expect("readback d");
            let out_s = m.new_buffer(65536).expect("readback s");
            let mut s = Stream::default();
            // Fill twin plane 0 (and stencil plane 1) via K_CLEAR_UAV, sync -> depth,
            // zero twin, sync depth -> twin, and download to verify exact round-trip.
            let v0 = p0.view((p0.format, crate::metal::texture::kind::TWO, 0, 1, 0, 1, 0)).expect("v0");
            s.clear_uav(2, v0.handle, 0, 16 | (16 << 32), 1, [pattern_u32, 0, 0, 0]);
            if check_stencil {
                let p1 = &twin.planes[1];
                let v1 = p1.view((p1.format, crate::metal::texture::kind::TWO, 0, 1, 0, 1, 0)).expect("v1");
                s.clear_uav(2, v1.handle, 0, 16 | (16 << 32), 1, [0x5a, 0, 0, 0]);
            }
            s.barrier();
            assert!(mt.record_twin_sync(true, &mut s));
            s.barrier();
            s.clear_uav(2, v0.handle, 0, 16 | (16 << 32), 1, [0, 0, 0, 0]);
            if check_stencil {
                let p1 = &twin.planes[1];
                let v1 = p1.view((p1.format, crate::metal::texture::kind::TWO, 0, 1, 0, 1, 0)).expect("v1");
                s.clear_uav(2, v1.handle, 0, 16 | (16 << 32), 1, [0, 0, 0, 0]);
            }
            s.barrier();
            assert!(mt.record_twin_sync(false, &mut s));
            s.barrier();
            s.download(p0.handle, 0, 0, [0, 0, 0], [16, 16, 1], out_d.handle, 0, bpr, bpr * 16);
            if check_stencil {
                let p1 = &twin.planes[1];
                s.download(p1.handle, 0, 0, [0, 0, 0], [16, 16, 1], out_s.handle, 0, 256, 256 * 16);
            }
            let serial = m.submit(&mut s).expect("submit");
            assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
            assert_eq!(m.errors(), 0, "depth twin sync GPU error for dxgi={dxgi}");
            // SAFETY: GPU finished; read first texel of row 0 and row 15.
            unsafe {
                for row in [0usize, 15] {
                    let row_ptr = (out_d.cpu + row * bpr as usize) as *const u8;
                    if twin.is_u16 {
                        let got = u16::from_le_bytes([*row_ptr, *row_ptr.add(1)]);
                        assert_eq!(got, pattern_u32 as u16, "dxgi={dxgi} row {row}");
                    } else {
                        let got = u32::from_le_bytes([*row_ptr, *row_ptr.add(1), *row_ptr.add(2), *row_ptr.add(3)]);
                        assert_eq!(got, pattern_u32, "dxgi={dxgi} row {row}");
                    }
                    if check_stencil {
                        let sp = (out_s.cpu + row * 256) as *const u8;
                        assert_eq!(*sp, 0x5a, "stencil dxgi={dxgi} row {row}");
                    }
                }
            }
            m.release(out_d.handle);
            m.release(out_s.handle);
        };
        test_depth(55, false); // DXGI_FORMAT_D16_UNORM -> Depth16Unorm
        test_depth(20, true);  // DXGI_FORMAT_D32_FLOAT_S8X24_UINT -> Depth32Float_Stencil8

        // Buffer pattern clear via K_CLEAR_UAV (mode 0, 2-channel pattern).
        let buf = m.new_buffer(65536).expect("clear buf");
        let mut s = Stream::default();
        s.clear_uav(0, buf.handle, 0, 16 | (2 << 32), 0, [0x11223344, 0x55667788, 0, 0]);
        let serial = m.submit(&mut s).expect("submit buf clear");
        assert!(m.wait(serial, std::time::Duration::from_secs(5)) >= serial);
        assert_eq!(m.errors(), 0);
        // SAFETY: GPU finished; 16 dwords written.
        let words = unsafe { std::slice::from_raw_parts(buf.cpu as *const u32, 16) };
        for i in 0..16 {
            assert_eq!(words[i], if i % 2 == 0 { 0x11223344 } else { 0x55667788 }, "word {i}");
        }
        m.release(buf.handle);
    }
}
