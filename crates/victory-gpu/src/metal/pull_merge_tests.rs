//! `VICTORY_METAL_PULL_MERGE` on the GPU, through the bridge as the title's
//! streams go: the same pulled draws run one by one and in runs write the
//! same bytes to the scratch ring, and draw the same picture. Needs the
//! bridge (`tests.rs`), which reads its switches once, from the shell.

use std::time::Duration;

use victory_shader::emit::root::{Param, ParamKind, RootLayout, Visibility, with_root_signature};
use victory_shader::emit::{self, HostShader, Options, test_programs};

#[cfg(victory_dxc_metal)]
use super::bridge::PullRepeats;
use super::stream::{Attachment, Indirect};
use super::*;
use crate::pipeline::layout::layout;

const THREADS: u64 = test_programs::MESH_THREADS as u64;
/// [`test_programs::mesh`]'s vertex in the ring: a position and an attribute.
const STRIDE: u64 = 32;
/// The bytes a draw of `groups` takes of the ring (`pull_prep`'s `need_of`).
pub(crate) fn need(groups: u64) -> u64 {
    if groups == 0 { 0 } else { groups * THREADS * (STRIDE + 12) + STRIDE }
}

/// A compute form as the pull variant has it, and where its root arguments
/// hold the user data, the record's address and the ring's.
struct Form {
    pipeline: Handle,
    threads: [u64; 3],
    vertex: Vec<u8>,
    bytes: usize,
    user_at: usize,
    record_at: usize,
    ring_at: usize,
}

/// The options of the runtime's Metal translation that bear on a compute
/// form: no view marks; `merged` for the form for a run.
fn form(m: &Metal, z: f32, merged: bool) -> Form {
    let (form, stride) = form_with(m, test_programs::mesh, z, Options { mesh_pull: true, mesh_pull_merged: merged, ..Options::default() });
    assert_eq!(stride, STRIDE);
    form
}

/// A mesh program as [`form`]'s.
type MeshProgram = fn(f32, Options) -> Result<HostShader, victory_shader::ShaderError>;

/// [`form`] of `program` as `options` say, with the bytes of its vertex in
/// the ring.
fn form_with(m: &Metal, program: MeshProgram, z: f32, options: Options) -> (Form, u64) {
    let host: HostShader = program(z, options).expect("translated");
    let (stride, vertex, dxil) = emit::pull_parts(&host.dxil).expect("a compute form");
    let layout = layout(&[(&host, Visibility::All)], true, true);
    let container = with_root_signature(&dxil, &layout.root.for_stage(Visibility::All).serialize()).expect("root signature");
    let p = m.compute_pipeline(&container).expect("compute pipeline");
    assert_eq!(p.threads, [THREADS, 1, 1]);
    let (mut off, mut user_at, mut record_at, mut ring_at) = (0usize, None, None, None);
    for (index, param) in layout.root.params.iter().enumerate() {
        match param.kind {
            ParamKind::Constants { dwords } => {
                assert_eq!((layout.stages[0].user_data, dwords), (Some((index as u32, 4)), 4));
                user_at = Some(off);
                off += 16;
            }
            kind => {
                off = off.next_multiple_of(8);
                match kind {
                    ParamKind::Srv => record_at = Some(off),
                    ParamKind::Uav => ring_at = Some(off),
                    _ => panic!("{kind:?}"),
                }
                off += 8;
            }
        }
    }
    let form = Form {
        pipeline: p.handle,
        threads: p.threads,
        vertex,
        bytes: off,
        user_at: user_at.expect("user data"),
        record_at: record_at.expect("the record"),
        ring_at: ring_at.expect("the ring"),
    };
    (form, u64::from(stride))
}

/// [`need`] for a vertex of `stride` bytes.
fn need_with(groups: u64, stride: u64) -> u64 {
    if groups == 0 { 0 } else { groups * THREADS * (stride + 12) + stride }
}

/// The render pipeline of a pull variant: vertex program `vertex` (a
/// form's, which reads the ring) with pixel program `pixel`.
fn render_of(m: &Metal, vertex: &[u8], pixel: &[u8]) -> Handle {
    let ring = Param {
        kind: ParamKind::Srv,
        register: u32::from(emit::PULL_RING),
        space: emit::ROOT_CBV_SPACE,
        visibility: Visibility::Vertex,
    };
    let vertex_root = RootLayout { params: vec![ring], samplers: Vec::new(), flags: RootLayout::flags_for(false) };
    let pixel_root = RootLayout { params: Vec::new(), samplers: Vec::new(), flags: RootLayout::flags_for(false) };
    let vertex = with_root_signature(vertex, &vertex_root.serialize()).expect("vertex program");
    let pixel = with_root_signature(pixel, &pixel_root.serialize()).expect("pixel program");
    let mut targets = RenderTargets { samples: 1, topology: 3, ..Default::default() };
    targets.colors[0] = RGBA32_FLOAT;
    targets.blend[0] = blend_word(false, [1, 0, 0], [1, 0, 0], 15);
    m.render_pipeline(Program::Vertex(&vertex), Some(&pixel), &targets, &[]).expect("render pipeline").handle
}

#[derive(Clone, Copy)]
struct Draw {
    groups: u32,
    /// Groups in the stream, not in a buffer.
    direct: bool,
    /// Which of two pipelines of one program.
    pipe: usize,
    /// Arguments outside the user data.
    other: u64,
    /// Not 0: an indirect draw whose record is (`n00`, 0, 0) ([`n00`]).
    n00: u32,
    /// Whose user data it has ([`user`]); none: its own number's.
    user: Option<usize>,
    /// The compute form it is said to run as (`VICTORY_METAL_PULL_REPEATS`);
    /// none: its pipeline's.
    form: Option<u64>,
    /// The mesh program it is said to be, for the same switch, in the
    /// bridge's own ring; 0: 7, as every other.
    program: u64,
}

const fn d(groups: u32) -> Draw {
    Draw { groups, direct: false, pipe: 0, other: 0, n00: 0, user: None, form: None, program: 0 }
}

/// Whether the bridge runs an indirect mesh record (n, 0, 0) as (n, 1, 1):
/// `VICTORY_METAL_MESH_N00=1` in the shell's environment (the bridge reads
/// that one).
fn mesh_n00() -> bool {
    std::env::var("VICTORY_METAL_MESH_N00").is_ok_and(|v| v == "1")
}

/// An indirect draw whose record is (`n`, 0, 0): `n` groups with
/// `VICTORY_METAL_MESH_N00=1`, none without.
fn n00(n: u32) -> Draw {
    Draw { n00: n, ..d(if mesh_n00() { n } else { 0 }) }
}

const fn direct(groups: u32) -> Draw {
    Draw { direct: true, ..d(groups) }
}

/// Draw `i`'s user data: numbers whose sums and products are exact.
fn user(i: usize) -> [f32; 4] {
    [0.25, (i % 7) as f32 * 0.25 - 1.0, (i % 5) as f32 * 0.25 - 1.0, i as f32 + 1.0]
}

const RGBA32_FLOAT: u64 = 125;
const SIDE: u32 = 64;

struct Bench {
    m: &'static Metal,
    plain: [Form; 2],
    /// The merged form of the same program, and of one with another z,
    /// which tells where it ran.
    merged: Form,
    marked: Form,
    render: Handle,
    /// Stands in for the ring in the kernels' arguments.
    ring: SharedBuffer,
    args: SharedBuffer,
    target: Object,
    texels: SharedBuffer,
    /// The raster state (cull, winding, fill) and the viewport of
    /// [`Bench::run_form_with`]'s pass: none culled and the whole target,
    /// unless a test says otherwise.
    state: ([u64; 3], [f32; 6]),
    /// Where the ring is taken next.
    cursor: std::sync::MutexGuard<'static, u64>,
}

/// Where the bridge's scratch ring is taken next, for who pulls draws in a
/// test: held while it does, and moved on by [`need`] of each draw.
pub(crate) fn ring_cursor() -> std::sync::MutexGuard<'static, u64> {
    static CURSOR: std::sync::Mutex<u64> = std::sync::Mutex::new(0);
    CURSOR.lock().unwrap_or_else(|e| e.into_inner())
}

const RING: u64 = 448 << 20;
const PLAIN_Z: f32 = 0.5;
const MARK_Z: f32 = 0.25;

/// A program's name no other draw has, for a draw into a ring of ours: the
/// bridge's stays unwritten where it gave the draw a place, and
/// `VICTORY_METAL_PULL_REPEATS=2` compares there: such a draw is a repeat of none.
fn ones_own() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1 << 63);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl Bench {
    fn new(m: &'static Metal) -> Bench {
        let plain = [form(m, PLAIN_Z, false), form(m, PLAIN_Z, false)];
        assert_ne!(plain[0].pipeline, plain[1].pipeline);
        let (merged, marked) = (form(m, PLAIN_Z, true), form(m, MARK_Z, true));
        for f in [&merged, &marked] {
            // The plain form's arguments fit it.
            assert_eq!(
                (f.bytes, f.user_at, f.record_at, f.ring_at, f.threads),
                (plain[0].bytes, plain[0].user_at, plain[0].record_at, plain[0].ring_at, plain[0].threads)
            );
        }
        let ring = Param {
            kind: ParamKind::Srv,
            register: u32::from(emit::PULL_RING),
            space: emit::ROOT_CBV_SPACE,
            visibility: Visibility::Vertex,
        };
        let vertex_root = RootLayout { params: vec![ring], samplers: Vec::new(), flags: RootLayout::flags_for(false) };
        let pixel_root = RootLayout { params: Vec::new(), samplers: Vec::new(), flags: RootLayout::flags_for(false) };
        let vertex = with_root_signature(&plain[0].vertex, &vertex_root.serialize()).expect("vertex program");
        let pixel = with_root_signature(&test_programs::pixel(), &pixel_root.serialize()).expect("pixel program");
        let mut targets = RenderTargets { samples: 1, topology: 3, ..Default::default() };
        targets.colors[0] = RGBA32_FLOAT;
        targets.blend[0] = blend_word(false, [1, 0, 0], [1, 0, 0], 15);
        let render = m.render_pipeline(Program::Vertex(&vertex), Some(&pixel), &targets, &[]).expect("render pipeline").handle;
        let target = m
            .texture(TextureArgs {
                kind: 2,
                format: RGBA32_FLOAT,
                width: u64::from(SIDE),
                height: u64::from(SIDE),
                usage: 1 | 4,
                storage: 0,
                ..Default::default()
            })
            .expect("target");
        Bench {
            m,
            plain,
            merged,
            marked,
            render,
            ring: m.new_buffer(RING as usize).expect("ring"),
            args: m.new_buffer(1 << 16).expect("arguments"),
            target,
            texels: m.new_buffer(1 << 16).expect("texels"),
            state: ([0; 3], [0.0, 0.0, SIDE as f32, SIDE as f32, 0.0, 1.0]),
            cursor: ring_cursor(),
        }
    }

    /// One pass of `draws` into `s` (`run`).
    fn record(&self, s: &mut Stream, draws: &[Draw], merged: Handle, own_ring: bool) {
        self.record_from(s, draws, merged, own_ring, 0, true);
    }

    /// [`Bench::record`], the draws numbered from `base` (their user data and
    /// records), the pass clearing the target or (`clear` false) loading it.
    fn record_from(&self, s: &mut Stream, draws: &[Draw], merged: Handle, own_ring: bool, base: usize, clear: bool) {
        let args = self.args.cpu as *mut [u32; 4];
        let attachment = Attachment { texture: self.target.handle, load: u8::from(clear), ..Default::default() };
        s.pass(&[(attachment, [0.0; 4])], None, None, (SIDE, SIDE), 1, 1);
        s.render_pipeline(self.render, 0);
        s.raster(0, 0, 0, [0.0; 3], 0);
        s.viewports(&[[0.0, 0.0, SIDE as f32, SIDE as f32, 0.0, 1.0]]);
        s.scissors(&[[0, 0, SIDE, SIDE]]);
        for (i, draw) in draws.iter().enumerate() {
            let i = base + i;
            let user = |_: usize| user(draw.user.unwrap_or(i));
            let f = &self.plain[draw.pipe];
            // The form's arguments, then a place for the ring's address
            // (where it is not to reach the program) and `other`.
            let mut bytes = vec![0u8; f.bytes + 16];
            for (k, v) in user(i).iter().enumerate() {
                bytes[f.user_at + 4 * k..][..4].copy_from_slice(&v.to_le_bytes());
            }
            let mut ring_at = f.ring_at;
            if !own_ring {
                bytes[f.ring_at..][..8].copy_from_slice(&self.ring.gpu.to_le_bytes());
                ring_at = f.bytes;
            }
            bytes[f.bytes + 8..].copy_from_slice(&draw.other.to_le_bytes());
            // (The two pipelines are, to `VICTORY_METAL_PULL_REPEATS`, two forms of one program.)
            let program = if !own_ring {
                ones_own()
            } else if draw.program != 0 {
                draw.program
            } else {
                7
            };
            let names = (program, draw.form.unwrap_or(draw.pipe as u64 + 1));
            s.pull_args((0, 0), &bytes, f.record_at as u64, ring_at as u64, f.pipeline, STRIDE, f.threads, merged, (f.user_at as u64, 4), names);
            if draw.direct {
                s.draw_mesh([draw.groups, 1, 1], f.threads);
            } else {
                // An empty draw's are (5, 0, 1): no group whatever x says;
                // with `VICTORY_METAL_MESH_N00=1`, where x says, (0, 5, 1).
                let record = if draw.n00 != 0 {
                    [draw.n00, 0, 0, 0]
                } else if draw.groups != 0 {
                    [draw.groups, 1, 1, 0]
                } else if mesh_n00() {
                    [0, 5, 1, 0]
                } else {
                    [5, 0, 1, 0]
                };
                // SAFETY: the GPU is idle; the buffer holds 4096 records.
                unsafe { args.add(i).write(record) };
                s.indirect(Indirect::Mesh { threads: f.threads }, (self.args.handle, 16 * i as u64), 16, 1, None, 1 << 20);
            }
        }
        s.end_pass();
    }

    /// [`Bench::run`] for `groups` thread groups in each of `draws` indirect
    /// draws of compute form `f`, whose vertex is `stride` bytes, drawn by
    /// `render`. The first byte taken.
    fn run_form(&mut self, draws: usize, groups: u32, f: &Form, stride: u64, render: Handle, own_ring: bool) -> u64 {
        self.run_form_with(user, draws, groups, f, stride, render, own_ring)
    }

    /// [`Bench::run_form`] with draw `i`'s user data `user(i)`.
    #[allow(clippy::too_many_arguments)]
    fn run_form_with(
        &mut self,
        user: fn(usize) -> [f32; 4],
        draws: usize,
        groups: u32,
        f: &Form,
        stride: u64,
        render: Handle,
        own_ring: bool,
    ) -> u64 {
        let args = self.args.cpu as *mut [u32; 4];
        let attachment = Attachment { texture: self.target.handle, load: 1, ..Default::default() };
        let mut s = Stream::default();
        s.pass(&[(attachment, [0.0; 4])], None, None, (SIDE, SIDE), 1, 1);
        s.render_pipeline(render, 0);
        let ([cull, winding, fill], viewport) = self.state;
        s.raster(cull, winding, fill, [0.0; 3], 0);
        s.viewports(&[viewport]);
        s.scissors(&[[0, 0, SIDE, SIDE]]);
        for i in 0..draws {
            let mut bytes = vec![0u8; f.bytes + 16];
            for (k, v) in user(i).iter().enumerate() {
                bytes[f.user_at + 4 * k..][..4].copy_from_slice(&v.to_le_bytes());
            }
            let mut ring_at = f.ring_at;
            if !own_ring {
                bytes[f.ring_at..][..8].copy_from_slice(&self.ring.gpu.to_le_bytes());
                ring_at = f.bytes;
            }
            let names = (if own_ring { f.pipeline } else { ones_own() }, f.pipeline);
            s.pull_args((0, 0), &bytes, f.record_at as u64, ring_at as u64, f.pipeline, stride, f.threads, 0, (f.user_at as u64, 4), names);
            // SAFETY: the GPU is idle; the buffer holds 4096 records.
            unsafe { args.add(i).write([groups, 1, 1, 0]) };
            s.indirect(Indirect::Mesh { threads: f.threads }, (self.args.handle, 16 * i as u64), 16, 1, None, 1 << 20);
        }
        s.end_pass();
        s.download(
            self.target.handle,
            0,
            0,
            [0; 3],
            [SIDE, SIDE, 1],
            self.texels.handle,
            0,
            u64::from(SIDE) * 16,
            u64::from(SIDE * SIDE) * 16,
        );
        let total = draws as u64 * need_with(u64::from(groups), stride);
        let from = *self.cursor;
        assert!(from + total <= RING, "the test's draws fit the ring without starting again");
        *self.cursor += total;
        // SAFETY: the GPU is idle; the range is the buffer's.
        unsafe { std::ptr::write_bytes((self.ring.cpu + from as usize) as *mut u8, 0x5a, total as usize) };
        let serial = self.m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(self.m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
        assert_eq!(self.m.errors(), 0, "a command buffer ended in an error");
        from
    }

    /// The target as [`Bench::run_form`] left it.
    fn texels(&self) -> Vec<[u32; 4]> {
        // SAFETY: the GPU finished; the buffer holds the texels.
        unsafe { std::slice::from_raw_parts(self.texels.cpu as *const [u32; 4], (SIDE * SIDE) as usize) }.to_vec()
    }

    /// Runs `draws` in one pass, each pulled, with `merged` as the pipeline
    /// for runs (0: none). `own_ring`: the kernels write to the bridge's
    /// ring and the pass draws them; else they write to `self.ring`. The
    /// first byte taken.
    fn run(&mut self, draws: &[Draw], merged: Handle, own_ring: bool) -> u64 {
        let mut s = Stream::default();
        self.record(&mut s, draws, merged, own_ring);
        s.download(
            self.target.handle,
            0,
            0,
            [0; 3],
            [SIDE, SIDE, 1],
            self.texels.handle,
            0,
            u64::from(SIDE) * 16,
            u64::from(SIDE * SIDE) * 16,
        );
        let total = draws.iter().map(|d| need(u64::from(d.groups))).sum::<u64>();
        let from = *self.cursor;
        assert!(from + total <= RING, "the test's draws fit the ring without starting again");
        *self.cursor += total;
        // SAFETY: the GPU is idle; the range is the buffer's.
        unsafe { std::ptr::write_bytes((self.ring.cpu + from as usize) as *mut u8, 0x5a, total as usize) };
        let serial = self.m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(self.m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
        assert_eq!(self.m.errors(), 0, "a command buffer ended in an error");
        from
    }

    /// The dwords `draws` took of the ring at `from`, indices counted from
    /// that place instead of the ring's start.
    fn taken(&self, draws: &[Draw], from: u64) -> Vec<u32> {
        let total = draws.iter().map(|d| need(u64::from(d.groups))).sum::<u64>();
        // SAFETY: the GPU finished; the range is the buffer's.
        let mut words = unsafe { std::slice::from_raw_parts((self.ring.cpu + from as usize) as *const u32, total as usize / 4) }.to_vec();
        assert_eq!(from % STRIDE, 0);
        let mut at = 0u64;
        for draw in draws {
            let slots = u64::from(draw.groups) * THREADS;
            let indices = (at + slots * STRIDE) as usize / 4;
            for w in &mut words[indices..][..3 * slots as usize] {
                *w = w.wrapping_sub((from / STRIDE) as u32);
            }
            at += need(u64::from(draw.groups));
        }
        words
    }

    /// What `draws` are to write, with `z` per draw (untouched: 0x5a bytes).
    fn model(draws: &[Draw], z: impl Fn(usize) -> f32) -> Vec<u32> {
        let mut out = Vec::new();
        for (i, draw) in draws.iter().enumerate().filter(|(_, d)| d.groups != 0) {
            let first = (out.len() * 4) as u32 / STRIDE as u32;
            let [size, x, y, tint] = user(i);
            for g in 0..draw.groups {
                for t in 0..THREADS as u32 {
                    let v = [x + size * (t & 1) as f32, y + size * (t & 2) as f32, z(i), 1.0, tint, g as f32, t as f32, size];
                    out.extend(v.map(f32::to_bits));
                }
            }
            for g in 0..draw.groups {
                let first = first + g * THREADS as u32;
                for t in 0..THREADS as u32 {
                    out.extend([first + t, first + 1, first + 2]);
                }
            }
            out.extend([0x5a5a_5a5a; STRIDE as usize / 4]);
        }
        out
    }

    /// `draws` one by one, in runs, and in runs of the marked program:
    /// the first two write the model's bytes; the third shows that the
    /// draws in runs are those of `in_runs`.
    fn check(&mut self, name: &str, draws: &[Draw], in_runs: &[bool]) {
        assert_eq!(draws.len(), in_runs.len(), "{name}");
        let same = |got: &[u32], want: &[u32], what: &str| {
            assert_eq!(got.len(), want.len(), "{name}: {what}");
            if let Some(k) = (0..got.len()).find(|&k| got[k] != want[k]) {
                panic!("{name}: {what}: dword {k} of {} is {:#x}, not {:#x}", got.len(), got[k], want[k]);
            }
        };
        let want = Self::model(draws, |_| PLAIN_Z);
        let from = self.run(draws, 0, false);
        let plain = self.taken(draws, from);
        same(&plain, &want, "one by one");
        let from = self.run(draws, self.merged.pipeline, false);
        same(&self.taken(draws, from), &plain, "in runs");
        if want.len() < 1 << 22 {
            let from = self.run(draws, self.marked.pipeline, false);
            let marked = Self::model(draws, |i| if in_runs[i] { MARK_Z } else { PLAIN_Z });
            same(&self.taken(draws, from), &marked, "which draws ran in runs");
        }
    }

    /// The GPU's time for `passes` passes of `draws` in one command buffer,
    /// in ms (the bridge's ring).
    fn frame(&mut self, draws: &[Draw], passes: usize, merged: Handle) -> f64 {
        let mut s = Stream::default();
        for _ in 0..passes {
            self.record(&mut s, draws, merged, true);
        }
        let before = GPU_NS.load(Ordering::Relaxed);
        let serial = self.m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(self.m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
        // (The time is added by the buffer's handler, which may come after the event.)
        let start = std::time::Instant::now();
        while GPU_NS.load(Ordering::Relaxed) == before && start.elapsed() < Duration::from_secs(1) {
            std::thread::yield_now();
        }
        (GPU_NS.load(Ordering::Relaxed) - before) as f64 * 1e-6
    }

    fn picture(&mut self, draws: &[Draw], merged: Handle) -> Vec<[f32; 4]> {
        self.run(draws, merged, true);
        // SAFETY: the GPU finished; the buffer holds the texels.
        unsafe { std::slice::from_raw_parts(self.texels.cpu as *const [f32; 4], (SIDE * SIDE) as usize) }.to_vec()
    }
}

/// The draws' kernels run in runs where the switch (and the window of
/// `VICTORY_METAL_AB`) says, and write what they write one by one.
fn cases(merging: bool) {
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let all = |n: usize| vec![merging; n];
    b.check("two draws", &[d(1), d(1)], &all(2));
    b.check("one draw", &[d(3)], &[false]);
    b.check("empty first, between and last", &[d(0), d(2), d(0), d(0), d(3), d(1), d(0)], &all(7));
    b.check("empty ones alone", &[d(0), d(0), d(0)], &all(3));
    b.check("direct and indirect", &[direct(2), d(3), direct(0), direct(1), d(0), d(2)], &all(6));
    let other = |pipe| Draw { pipe, ..d(2) };
    b.check(
        "two pipelines",
        &[d(1), d(2), other(1), other(1), other(1), d(4), other(1), d(1), d(1)],
        &[merging, merging, merging, merging, merging, false, false, merging, merging],
    );
    let args = |other| Draw { other, ..d(2) };
    b.check("other arguments", &[args(1), args(1), args(2), args(3), args(3)], &[merging, merging, false, merging, merging]);
    // Two pipelines in turns: with `VICTORY_METAL_MESH_PULL_SORT=1` their kernels
    // run by pipeline, each draw's bytes where they were.
    let turns: Vec<Draw> = (0..6).map(|i| Draw { pipe: i % 2, ..d([2, 1, 3][i % 3]) }).collect();
    b.check("pipelines in turns", &turns, &[false; 6]);
    let many: Vec<Draw> = (0..128).map(|i| d([1, 0, 3, 2, 0, 7][i % 6])).collect();
    b.check("128 draws", &many, &all(128));
    let many: Vec<Draw> = (0..129).map(|i| d([2, 0, 1][i % 3])).collect();
    let mut runs = all(129);
    runs[128] = false;
    b.check("129 draws", &many, &runs);
    let many: Vec<Draw> = (0..300).map(|i| d([0, 1, 5, 0][i % 4])).collect();
    b.check("300 draws", &many, &all(300));
    // More than 65535 groups in a run (`merge_runs` cuts its sum there).
    b.check("a long grid", &[d(30_000), d(0), d(30_000), d(6_001)], &all(4));
    let draws: Vec<Draw> = (0..40).map(|i| d([1, 0, 2][i % 3])).collect();
    let (alone, runs) = (b.picture(&draws, 0), b.picture(&draws, b.merged.pipeline));
    let drawn = alone.iter().filter(|t| t[0] != 0.0).count();
    assert!(drawn > 500, "{drawn} texels drawn");
    assert!(alone == runs, "the pictures differ");
}

/// With `VICTORY_METAL_PULL_MERGE=1` in the shell's environment (the bridge
/// reads that one: what a process sets for its child does not reach it), runs
/// are merged; without it, or in the first window of `VICTORY_METAL_AB=merge`,
/// none is. Run it with the switch, also beside
/// `VICTORY_METAL_MESH_PULL_AHEAD=1` and `VICTORY_METAL_MESH_PULL_SORT=1`.
#[test]
fn pulled_draws_in_runs_write_what_they_write_one_by_one() {
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED pulled_draws_in_runs_write_what_they_write_one_by_one: no Metal bridge or converter");
        return;
    }
    let is = |name: &str, value: &str| std::env::var(name).is_ok_and(|v| v == value);
    let merging = is("VICTORY_METAL_PULL_MERGE", "1") && !is("VICTORY_METAL_AB", "merge");
    println!("pulled draws: runs merged: {merging}");
    cases(merging);
}

/// `VICTORY_METAL_MESH_N00`: an indirect mesh draw whose record is (2, 0, 0)
/// draws what one of (2, 1, 1) draws with the switch in the shell's
/// environment, and nothing without it; between two other draws it leaves
/// theirs where they were. A record of (0, 5, 1) draws nothing either way
/// (`d(0)` with the switch). Run it with and without the switch, and each
/// with and without the mesh pull, which has the kernel of its own for a
/// record's groups (without it the clamp's kernel works them out).
#[test]
fn a_mesh_record_of_n_0_0_draws_only_with_the_switch() {
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED a_mesh_record_of_n_0_0_draws_only_with_the_switch: no Metal bridge or converter");
        return;
    }
    let on = mesh_n00();
    println!("mesh records (n, 0, 0): run as (n, 1, 1): {on}");
    let mut b = Bench::new(metal().expect("the bridge"));
    let drawn = |p: &[[f32; 4]]| p.iter().filter(|t| t[0] != 0.0).count();
    let (whole, empty, record) = (b.picture(&[d(2)], 0), b.picture(&[d(0)], 0), b.picture(&[n00(2)], 0));
    assert!(drawn(&whole) > 0, "a record of (2, 1, 1) draws");
    assert_eq!(drawn(&empty), 0, "an empty record draws nothing");
    assert!(record == if on { whole } else { empty }, "a record of (2, 0, 0) alone: {} texels drawn, switch {on}", drawn(&record));
    let (with, without, between) =
        (b.picture(&[d(1), d(2), d(3)], 0), b.picture(&[d(1), d(0), d(3)], 0), b.picture(&[d(1), n00(2), d(3)], 0));
    assert!(with != without, "the draw in the middle shows");
    assert!(between == if on { with } else { without }, "a record of (2, 0, 0) between two draws, switch {on}");
}

/// `VICTORY_METAL_PULL_CULL`: a compute form that culls
/// (`Options::mesh_pull_cull`) draws, texel for texel, the picture of the
/// plain form, whatever face the pass culls, whichever way its front winds,
/// filled or in lines, in the whole target and in viewports inside it (a square one and one that is not),
/// with triangles outside the clip volume and across its sides. Without
/// the switch in the shell's environment (the bridge reads that one) its
/// indices in the ring are the plain form's; with it, where the pass culls
/// a face, the eight triangles of a group that face away are the group's
/// first vertex thrice (of a group's 32 the test program's wind eight one
/// way, eight the other, and sixteen have no area, which are kept), and so
/// is every triangle of a draw outside the clip volume. Run it with and
/// without the switch.
#[test]
fn a_form_that_culls_draws_the_plain_forms_picture() {
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED a_form_that_culls_draws_the_plain_forms_picture: no Metal bridge or converter");
        return;
    }
    let on = std::env::var("VICTORY_METAL_PULL_CULL").is_ok_and(|v| v == "1" || v == "count");
    println!("pull cull: the bridge says how a draw culls: {on}");
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let (cull, stride) = form_with(m, test_programs::mesh, PLAIN_Z, Options { mesh_pull: true, mesh_pull_cull: 1, ..Options::default() });
    let (plain, _) = form_with(m, test_programs::mesh, PLAIN_Z, Options { mesh_pull: true, ..Options::default() });
    assert_eq!(stride, STRIDE);
    assert_eq!(
        (cull.bytes, cull.user_at, cull.record_at, cull.ring_at, cull.threads, &cull.vertex),
        (plain.bytes, plain.user_at, plain.record_at, plain.ring_at, plain.threads, &plain.vertex),
        "the plain form's arguments and vertex program fit it"
    );
    assert_ne!(cull.pipeline, plain.pipeline);
    let render = b.render;
    const GROUPS: u32 = 2;
    const DRAWS: usize = 8;
    // A draw in four: outside on the left, across the left side, inside,
    // outside on the right (a group is 0.25 wide and 0.5 high from x, y).
    fn sides(i: usize) -> [f32; 4] {
        [0.25, [-1.75, -1.125, 0.0, 1.25][i % 4], (i % 5) as f32 * 0.25 - 1.0, i as f32 + 1.0]
    }
    // The triangles of each draw whose indices are not one vertex thrice.
    let whole = |b: &Bench, from: u64| -> Vec<usize> {
        let slots = u64::from(GROUPS) * THREADS;
        (0..DRAWS as u64)
            .map(|i| {
                let first = (from + i * need(u64::from(GROUPS))).div_ceil(STRIDE);
                let at = b.ring.cpu + ((first + slots) * STRIDE) as usize;
                // SAFETY: the GPU finished; the range is the draw's indices in the buffer.
                let indices = unsafe { std::slice::from_raw_parts(at as *const [u32; 3], slots as usize) };
                indices.iter().filter(|t| t[0] != t[1] || t[1] != t[2]).count()
            })
            .collect()
    };
    let all = (GROUPS * THREADS as u32) as usize;
    // (The third is not square, as the title's are: the form's margin for nearly flat triangles is in pixels of
    // each axis. the review of b6d0d8a8.)
    let viewports =
        [[0.0, 0.0, SIDE as f32, SIDE as f32, 0.0, 1.0], [8.0, 16.0, 32.0, 32.0, 0.0, 1.0], [0.0, 16.0, SIDE as f32, 32.0, 0.0, 1.0]];
    let mut seen = 0;
    for (cull_mode, winding, fill, viewport) in
        (0..3u64).flat_map(|c| (0..2u64).flat_map(move |w| (0..2u64).flat_map(move |f| viewports.map(move |v| (c, w, f, v)))))
    {
        let name = format!("cull {cull_mode}, winding {winding}, fill {fill}, viewport {viewport:?}");
        b.state = ([cull_mode, winding, fill], viewport);
        for (what, data) in [("inside", user as fn(usize) -> [f32; 4]), ("the sides", sides)] {
            // 1. The pictures, from the bridge's ring.
            b.run_form_with(data, DRAWS, GROUPS, &plain, STRIDE, render, true);
            let want = b.texels();
            b.run_form_with(data, DRAWS, GROUPS, &cull, STRIDE, render, true);
            let got = b.texels();
            let drawn = want.iter().filter(|t| t[0] != 0).count();
            seen += drawn;
            if let Some(k) = (0..want.len()).find(|&k| want[k] != got[k]) {
                panic!("{name}, {what}: texel {k} of {} drawn is {:x?}, not {:x?}", drawn, got[k], want[k]);
            }
            // 2. The indices, in a ring of ours.
            let from = b.run_form_with(data, DRAWS, GROUPS, &plain, STRIDE, render, false);
            assert_eq!(whole(&b, from), vec![all; DRAWS], "{name}, {what}: the plain form's triangles");
            let from = b.run_form_with(data, DRAWS, GROUPS, &cull, STRIDE, render, false);
            // A face is culled by the form only for filled triangles.
            let faces = on && cull_mode != 0 && fill == 0;
            let left: Vec<usize> = (0..DRAWS)
                .map(|i| match (on, what, i % 4) {
                    (true, "the sides", 0 | 3) => 0,
                    _ if faces => all - 8 * GROUPS as usize,
                    _ => all,
                })
                .collect();
            assert_eq!(whole(&b, from), left, "{name}, {what}: the triangles the form that culls leaves (switch {on})");
        }
    }
    assert!(seen > 1000, "{seen} texels drawn in all");
    b.state = ([0; 3], viewports[0]);
}

/// `VICTORY_METAL_PULL_ONCE`: the compute form that writes each primitive
/// once (`Options::mesh_pull_once`) leaves in the ring, byte for byte, what
/// the plain form does, and draws its picture, for programs whose threads
/// all export one, whose odd threads branch past the export or stand
/// outside EXEC at it (theirs is the group's first vertex thrice) or have an
/// export of their own, with a loop before it and with it in a loop. (The
/// ring is filled with other bytes before each run, so a primitive no way
/// writes would show.)
#[test]
fn a_form_that_writes_each_primitive_once_leaves_the_plain_forms_ring() {
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED a_form_that_writes_each_primitive_once_leaves_the_plain_forms_ring: no Metal bridge or converter");
        return;
    }
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let render = b.render;
    const GROUPS: u32 = 3;
    const DRAWS: usize = 8;
    let slots = u64::from(GROUPS) * THREADS;
    // Of each draw: the first vertex's number in the ring, the vertices'
    // bits less it, and the indices less it.
    let ring = |b: &Bench, from: u64| -> Vec<(Vec<u32>, Vec<[u32; 3]>)> {
        (0..DRAWS as u64)
            .map(|i| {
                let first = (from + i * need(u64::from(GROUPS))).div_ceil(STRIDE);
                let vertices = b.ring.cpu + (first * STRIDE) as usize;
                let indices = b.ring.cpu + ((first + slots) * STRIDE) as usize;
                // SAFETY: the GPU finished; the ranges are the draw's vertices and indices in the buffer.
                let (vertices, indices) = unsafe {
                    (
                        std::slice::from_raw_parts(vertices as *const u32, (slots * STRIDE / 4) as usize),
                        std::slice::from_raw_parts(indices as *const [u32; 3], slots as usize),
                    )
                };
                (vertices.to_vec(), indices.iter().map(|t| t.map(|k| k.wrapping_sub(first as u32))).collect())
            })
            .collect()
    };
    // With the odd threads' last two indices; none: they export nothing.
    for (name, program, odd) in [
        ("all", test_programs::mesh as MeshProgram, Some([1, 2])),
        ("a branch", test_programs::mesh_branching_past_the_primitive, None),
        ("a guard", test_programs::mesh_guarding_the_primitive, None),
        ("either side", test_programs::mesh_with_a_primitive_on_either_side, Some([2, 1])),
        ("a far branch", test_programs::mesh_branching_far_past_the_primitive, None),
        ("after a loop", test_programs::mesh_looping_before_the_primitive, Some([1, 2])),
        ("in a loop", test_programs::mesh_looping_over_the_primitive, Some([1, 2])),
    ] {
        let plain_options = Options { mesh_pull: true, ..Options::default() };
        let (plain, stride) = form_with(m, program, PLAIN_Z, plain_options);
        let (once, _) = form_with(m, program, PLAIN_Z, Options { mesh_pull_once: true, ..plain_options });
        assert_eq!(stride, STRIDE, "{name}");
        assert_eq!(
            (once.bytes, once.user_at, once.record_at, once.ring_at, once.threads, &once.vertex),
            (plain.bytes, plain.user_at, plain.record_at, plain.ring_at, plain.threads, &plain.vertex),
            "{name}: the plain form's arguments and vertex program fit it"
        );
        // 1. The pictures, from the bridge's ring.
        b.run_form(DRAWS, GROUPS, &plain, STRIDE, render, true);
        let want = b.texels();
        b.run_form(DRAWS, GROUPS, &once, STRIDE, render, true);
        assert!(want == b.texels(), "{name}: the picture");
        assert!(want.iter().filter(|t| t[0] != 0).count() > 100, "{name}: something is drawn");
        // 2. The bytes, in a ring of ours.
        let from = b.run_form(DRAWS, GROUPS, &plain, STRIDE, render, false);
        let want = ring(&b, from);
        let from = b.run_form(DRAWS, GROUPS, &once, STRIDE, render, false);
        let got = ring(&b, from);
        for (i, (want, got)) in want.iter().zip(&got).enumerate() {
            assert!(want.0 == got.0, "{name}, draw {i}: the vertices");
            for (t, (want, got)) in want.1.iter().zip(&got.1).enumerate() {
                let group = (t as u64 / THREADS * THREADS) as u32;
                let says = match if t % 2 == 1 { odd } else { Some([1, 2]) } {
                    Some([b, c]) => [group + t as u32 % THREADS as u32, group + b, group + c],
                    None => [group; 3],
                };
                assert_eq!((want, got), (&says, &says), "{name}, draw {i}, thread {t}: plain and once");
            }
        }
    }
}

/// Copies beside compute work and pulled draws, one after another in one
/// stream: each pass's records are copied into the one place all of them read
/// theirs from, just before it, and what its kernels wrote is copied out just
/// after it; every fourth pass follows another at once with the same records,
/// so that its prep opens its own encoder (where a copy left one open before a
/// pass, the prep goes there and the kernels have one of their own). Run it
/// with `VICTORY_METAL_PULL_ONE_ENC=1` and
/// `VICTORY_METAL_COPIES_IN_COMPUTE=1` together, each alone, and without: both
/// move the encoders' boundaries the order hangs on. And with the second and
/// `VICTORY_METAL_PULL_IN_TITLE=1`: the pass's kernels go into the encoder the
/// clear or the dispatch before it opened, behind the copy of their records.
#[cfg(victory_dxc_metal)]
#[test]
fn copies_between_pulled_passes_keep_their_order() {
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED copies_between_pulled_passes_keep_their_order: no Metal bridge or converter");
        return;
    }
    const PASSES: usize = 24;
    const DRAWS: usize = 12;
    let m = metal().expect("the bridge");
    let b = &mut Bench::new(m);
    let (staged, kept, marks) = (m.new_buffer(1 << 16).expect("a buffer"), m.new_buffer(64 << 20).expect("a buffer"), m.new_buffer(1 << 16).expect("a buffer"));
    let count = {
        let params = vec![Param { kind: ParamKind::Uav, register: 0, space: 0, visibility: Visibility::All }];
        let layout = RootLayout { params, samplers: Vec::new(), flags: RootLayout::flags_for(false) };
        m.compute_pipeline(&with_root_signature(super::tests::COUNT, &layout.serialize()).expect("container")).expect("a pipeline")
    };
    // (Its lines say which path was taken after five seconds: 600 rounds.)
    let rounds = std::env::var("VICTORY_TEST_ROUNDS").ok().and_then(|v| v.parse().ok()).unwrap_or(6);
    for round in 0..rounds {
        let merged = if round % 2 == 0 { 0 } else { b.merged.pipeline };
        // (The fourth of each four draws what the third does.)
        let again = |p: usize| p % 4 == 3;
        let passes: Vec<Vec<Draw>> = (0..PASSES).map(|p| if again(p) { p - 1 } else { p }).map(|p| (0..DRAWS).map(|i| d([1, 0, 3, 2, 5][(i * (p + 1) + round) % 5])).collect()).collect();
        let total = |draws: &[Draw]| draws.iter().map(|d| need(u64::from(d.groups))).sum::<u64>();
        // (The ring starts again where the bridge's does: `pull_prep`.)
        let first = *b.cursor;
        if first + passes.iter().map(|p| total(p)).sum::<u64>() > RING {
            break;
        }
        let mut s = Stream::default();
        let (mut from, mut at) = (first, 0);
        let mut places = Vec::new();
        for (p, draws) in passes.iter().enumerate() {
            for (i, draw) in draws.iter().enumerate() {
                // SAFETY: the GPU is idle; inside the 64 KiB.
                unsafe { (staged.cpu as *mut [u32; 4]).add(p * DRAWS + i).write([draw.groups, 1, 1, 0]) };
            }
            if !again(p) {
                // (A dispatch of the bridge's own, or one of a pipeline as the title's: an open compute encoder.)
                if p % 4 == 1 {
                    s.dispatch(count.handle, count.threads, (0, 0), &(marks.gpu + 8192).to_le_bytes(), [1, 1, 1]);
                } else {
                    s.clear_uav(0, marks.handle, 4 * p as u64, 1 | 1 << 32, 0, [p as u32 + 1, 0, 0, 0]);
                }
                s.barrier();
                s.copy((staged.handle, (16 * DRAWS * p) as u64), (b.args.handle, 0), (16 * DRAWS) as u64);
                if p % 3 == 0 {
                    s.barrier();
                }
            }
            b.record(&mut s, draws, merged, false);
            let bytes = total(draws);
            places.push((from, at, bytes));
            (from, at) = (from + bytes, at + bytes);
            if p + 1 < PASSES && again(p + 1) {
                continue;
            }
            if p % 3 != 1 {
                s.barrier();
            }
            if p % 2 == 0 {
                s.clear_uav(0, marks.handle, 4096 + 4 * p as u64, 1 | 1 << 32, 0, [p as u32 + 1, 0, 0, 0]);
                s.barrier();
            }
            for &(from, at, bytes) in &places[if again(p) { p - 1 } else { p }..] {
                s.copy((b.ring.handle, from), (kept.handle, at), bytes);
            }
        }
        assert!(from <= RING && at <= 64 << 20);
        *b.cursor = from;
        // SAFETY: the GPU is idle; the buffers' ranges. The records the passes
        // read are there once copied alone.
        unsafe {
            std::ptr::write_bytes(b.args.cpu as *mut u8, 0, 16 * DRAWS);
            std::ptr::write_bytes((b.ring.cpu + first as usize) as *mut u8, 0x5a, (from - first) as usize);
            std::ptr::write_bytes(kept.cpu as *mut u8, 0x77, at as usize);
        }
        let serial = m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        for (p, (draws, (from, at, bytes))) in passes.iter().zip(places).enumerate() {
            // SAFETY: the GPU is done; what was copied there.
            let mut got = unsafe { std::slice::from_raw_parts((kept.cpu + at as usize) as *const u32, bytes as usize / 4) }.to_vec();
            let mut place = 0;
            for draw in draws {
                let slots = u64::from(draw.groups) * THREADS;
                for w in &mut got[(place + slots * STRIDE) as usize / 4..][..3 * slots as usize] {
                    *w = w.wrapping_sub((from / STRIDE) as u32);
                }
                place += need(u64::from(draw.groups));
            }
            let want = Bench::model(draws, |_| PLAIN_Z);
            assert_eq!(got.len(), want.len());
            if let Some(k) = (0..got.len()).find(|&k| got[k] != want[k]) {
                panic!("round {round}, pass {p}: dword {k} of {} is {:#x}, not {:#x}", got.len(), got[k], want[k]);
            }
        }
    }
    for h in [staged, kept, marks] {
        m.release(h.handle);
    }
}

/// `VICTORY_METAL_AB=merge` over its windows (`pull_say`, five seconds
/// each): every pass runs wholly one by one or wholly in runs, with the
/// right bytes in the ring, and both halves come, A first, in turn.
#[test]
#[ignore = "22 seconds; needs VICTORY_METAL_PULL_MERGE=1 VICTORY_METAL_AB=merge"]
fn the_halves_of_an_ab_run_take_turns() {
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let draws = [d(0), d(2), direct(1), d(0), d(3), d(1), direct(2), d(0)];
    let [alone, runs] = [PLAIN_Z, MARK_Z].map(|z| Bench::model(&draws, |_| z));
    let (mut halves, mut steps) = (Vec::new(), 0u32);
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(22) {
        let from = b.run(&draws, b.marked.pipeline, false);
        let took = b.taken(&draws, from);
        let half = if took == alone {
            'A'
        } else {
            assert!(took == runs, "step {steps}: neither half's bytes");
            'B'
        };
        if halves.last().is_none_or(|&(h, _)| h != half) {
            halves.push((half, start.elapsed().as_millis()));
        }
        steps += 1;
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("{steps} steps; halves from (ms): {halves:?}");
    assert!(halves.len() >= 3 && halves[0].0 == 'A', "both changes came");
}

/// The bridge's "ab frames" line for a switch whose halves are blocks of 64
/// presents: each half's frame time, frames of over 100 ms and the longest.
/// Nothing is checked here (the line goes to the bridge's stderr): the first
/// line after 5 s is to say, for 192 presents with a pulled draw each, A
/// frames 128 with 1 over 100 ms, the longest about 150 ms, and B frames 64
/// with 2 over 100 ms, the longest about 250 ms. With
/// `VICTORY_METAL_AB2=pull_title` and `VICTORY_METAL_PULL_IN_TITLE=1` too, "ab
/// pairs" says 39 frames of each pair, and in each as many stretches as
/// command buffers timed.
#[test]
#[ignore = "6 seconds, read by eye; needs VICTORY_METAL_AB=sort (or another of the bridge's by frames); alone, with --nocapture"]
fn the_ab_frames_line_has_each_halfs_slow_frames() {
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let marks = m.new_buffer(1 << 16).expect("a buffer");
    let start = std::time::Instant::now();
    for i in 0..192 {
        // Presents 0..64 and 128..192 are of half A, 64..128 of half B.
        let slow = match i {
            10 => 150,
            70 => 250,
            90 => 120,
            _ => 0,
        };
        std::thread::sleep(Duration::from_millis(slow));
        // (No window here: the bridge counts the frame and turns the half.)
        let mut shown = PresentArgs::default();
        // SAFETY: the entry's struct.
        unsafe { m.bridge.call(Call::Present, &mut shown) };
        // (Behind a clear of the title's, whose encoder the kernels may go into.)
        let mut s = Stream::default();
        s.clear_uav(0, marks.handle, 0, 1 | 1 << 32, 0, [1, 0, 0, 0]);
        s.barrier();
        b.record(&mut s, &[d(1)], 0, false);
        *b.cursor += need(1);
        let serial = m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
    }
    println!("192 presents in {:.1} s", start.elapsed().as_secs_f64());
    // The command buffer whose completed handler says the line.
    std::thread::sleep(Duration::from_millis(5200).saturating_sub(start.elapsed()));
    b.run(&[d(1)], 0, false);
    std::thread::sleep(Duration::from_millis(200));
}

/// `VICTORY_METAL_PULL_LEAN=reads` (`Options::pull_keep`) on the GPU: for
/// pixel programs that read a part of the mesh program's attribute (its
/// middle, an end, channels apart, none) the lean compute form writes to the
/// ring the position and the run of channels kept, and not a byte besides
/// (the ring is 0x5a bytes before); and the picture drawn from the bridge's
/// ring by the lean vertex program is, bit for bit, the one the plain form
/// and vertex program draw with the same pixel program. A pixel program that
/// reads every channel has no lean form; a pipeline without one keeps the
/// position alone.
#[test]
fn a_lean_form_writes_what_is_read_and_draws_the_same_picture() {
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED a_lean_form_writes_what_is_read_and_draws_the_same_picture: no Metal bridge or converter");
        return;
    }
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let plain_vertex = b.plain[0].vertex.clone();
    assert_eq!(
        emit::pull_keep(&plain_vertex, Some(&test_programs::pixel_reading(0b1111))),
        emit::PullKept::Whole,
        "every channel read: no lean form"
    );
    const GROUPS: u32 = 2;
    let slots = u64::from(GROUPS) * THREADS;
    // What a pixel program reads (none: no pixel program), then the first
    // channel kept and how many.
    let cases: [(&str, Option<u8>, (usize, usize)); 6] = [
        ("the middle two", Some(0b0110), (1, 2)),
        ("two apart", Some(0b1010), (1, 3)),
        ("the first", Some(0b0001), (0, 1)),
        ("the last", Some(0b1000), (3, 1)),
        ("none", Some(0), (0, 0)),
        ("no pixel program", None, (0, 0)),
    ];
    for (name, read, (first, cols)) in cases {
        let pixel = read.map(test_programs::pixel_reading);
        let keep = emit::pull_keep(&plain_vertex, pixel.as_deref()).lean().unwrap_or_else(|| panic!("{name}: less than every channel"));
        let (lean, stride) = form_with(m, test_programs::mesh, PLAIN_Z, Options { mesh_pull: true, pull_keep: Some(keep), ..Options::default() });
        assert_eq!(stride, 16 + 4 * cols as u64, "{name}: the position and the channels kept");
        let plain = &b.plain[0];
        assert_eq!(
            (lean.bytes, lean.user_at, lean.record_at, lean.ring_at, lean.threads),
            (plain.bytes, plain.user_at, plain.record_at, plain.ring_at, plain.threads),
            "{name}: the plain form's arguments fit it"
        );
        let (plain_pipeline, plain_form_vertex) = (plain.pipeline, plain.vertex.clone());
        // Draws enough for the ring's next place to be a whole number of
        // the other tests' vertices again.
        let draws = (32 / gcd(stride, 32)) as usize;
        // The picture's pixel program: the case's, or for a pipeline
        // without one any (the ring's bytes are all that is looked at).
        let shown = pixel.clone().unwrap_or_else(|| test_programs::pixel_reading(0));
        let lean_render = render_of(m, &lean.vertex, &shown);
        // 1. The bytes, in a ring of ours.
        let from = b.run_form(draws, GROUPS, &lean, stride, lean_render, false);
        let total = draws as u64 * need_with(u64::from(GROUPS), stride);
        let mut want = vec![0x5a5a_5a5au32; (from + total).div_ceil(4) as usize - (from / 4) as usize];
        let base = from / 4 * 4;
        let mut put = |at: u64, word: u32| want[((at - base) / 4) as usize] = word;
        let mut start = from;
        for i in 0..draws {
            let [size, x, y, tint] = user(i);
            let first_vertex = start.div_ceil(stride);
            let (vertices_at, indices_at) = (first_vertex * stride, first_vertex * stride + slots * stride);
            for g in 0..GROUPS {
                for t in 0..THREADS as u32 {
                    let slot = u64::from(g) * THREADS + u64::from(t);
                    let position = [x + size * (t & 1) as f32, y + size * (t & 2) as f32, PLAIN_Z, 1.0];
                    let attribute = [tint, g as f32, t as f32, size];
                    let vertex = position.iter().chain(&attribute[first..first + cols]);
                    for (k, v) in vertex.enumerate() {
                        put(vertices_at + slot * stride + 4 * k as u64, v.to_bits());
                    }
                    let group_first = (first_vertex + u64::from(g) * THREADS) as u32;
                    for (k, index) in [group_first + t, group_first + 1, group_first + 2].into_iter().enumerate() {
                        put(indices_at + slot * 12 + 4 * k as u64, index);
                    }
                }
            }
            start += need_with(u64::from(GROUPS), stride);
        }
        assert_eq!(from % 4, 0, "{name}: the ring is taken in dwords");
        // SAFETY: the GPU finished; the range is the buffer's.
        let got = unsafe { std::slice::from_raw_parts((b.ring.cpu + from as usize) as *const u32, want.len()) };
        if let Some(k) = (0..want.len()).find(|&k| got[k] != want[k]) {
            panic!("{name}: dword {k} of {} in the ring is {:#x}, not {:#x} (a vertex is {stride} bytes)", want.len(), got[k], want[k]);
        }
        // 2. The picture, from the bridge's ring: the plain form's, then
        // the lean one's.
        let Some(pixel) = pixel else { continue };
        let plain_render = render_of(m, &plain_form_vertex, &pixel);
        let plain_form = Form {
            pipeline: plain_pipeline,
            threads: lean.threads,
            vertex: Vec::new(),
            bytes: lean.bytes,
            user_at: lean.user_at,
            record_at: lean.record_at,
            ring_at: lean.ring_at,
        };
        b.run_form(draws, GROUPS, &plain_form, STRIDE, plain_render, true);
        let plain_picture = b.texels();
        b.run_form(draws, GROUPS, &lean, stride, lean_render, true);
        let lean_picture = b.texels();
        let lit = plain_picture.iter().filter(|t| t.iter().any(|&c| c != 0)).count();
        println!("{name}: a vertex of {stride} bytes for {STRIDE}; {lit} texels of {} not black", plain_picture.len());
        if read != Some(0) {
            assert!(lit > 0, "{name}: the plain form draws something");
        }
        if let Some(k) = (0..plain_picture.len()).find(|&k| plain_picture[k] != lean_picture[k]) {
            panic!("{name}: texel {k} is {:x?} with the lean form, {:x?} with the plain one", lean_picture[k], plain_picture[k]);
        }
        m.release(plain_render);
        m.release(lean_render);
    }
}

/// f16 widened exactly to f32 (`None` for a NaN, whose payload the GPU may
/// keep or quiet).
fn widened_exactly(h: u32) -> Option<u32> {
    let (sign, e, m) = ((h >> 15 & 1) << 31, h >> 10 & 31, h & 0x3FF);
    Some(match (e, m) {
        (0, 0) => sign,
        // A denormal, m * 2^-24: exact in f32.
        (0, m) => sign | (m as f32 * f32::from_bits(0x3380_0000)).to_bits(),
        (31, 0) => sign | 0x7F80_0000,
        (31, _) => return None,
        (e, m) => sign | (e + 112) << 23 | m << 13,
    })
}

/// `VICTORY_METAL_PULL_LEAN=f16` (MM2; the review of 18 December, test 5):
/// a 16-bit value the console exports is widened to f32 by the vertex
/// program of a form with `half` to the bits the compute form gave it
/// before, for each of the 65,536 values. The compute form's: the plain form
/// of [`test_programs::mesh_of_halves`], a draw a value in the low half of
/// its tint (0xAAAA in the high half, which is no part of it), the
/// attribute's first channel read from the ring. The vertex program's: the
/// lean form's with `half`, drawing from a ring of ours with every value in
/// it, a triangle a pixel, read by a pixel program that takes the attribute
/// flat into a float target. And the lean form's kernel writes each
/// value's 16 bits where its vertex program reads them, its position the
/// plain form's bits. Prints how many agree with an exact widening.
#[test]
fn a_16_bit_value_is_widened_by_the_vertex_program_to_the_bits_the_compute_form_gave() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let name = "a_16_bit_value_is_widened_by_the_vertex_program_to_the_bits_the_compute_form_gave";
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED {name}: no Metal bridge or converter");
        return;
    }
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    // Draw `i` of a batch from `BASE`: value BASE + i.
    static BASE: AtomicU32 = AtomicU32::new(0);
    fn of_value(i: usize) -> [f32; 4] {
        let v = (BASE.load(Ordering::Relaxed) + i as u32) & 0xFFFF;
        [0.25, -1.0, -1.0, f32::from_bits(0xAAAA_0000 | v)]
    }
    let (plain, plain_stride) = form_with(m, test_programs::mesh_of_halves, PLAIN_Z, Options { mesh_pull: true, ..Options::default() });
    assert_eq!(plain_stride, 32, "the plain form widens: a position and four f32");
    let mut keep = emit::PullKeep { count: 2, masks: [0; 32], half: true };
    keep.masks[..2].copy_from_slice(&[0b1111, 0b1111]);
    let (lean, lean_stride) = form_with(m, test_programs::mesh_of_halves, PLAIN_Z, Options { mesh_pull: true, pull_keep: Some(keep), ..Options::default() });
    assert_eq!(lean_stride, 24, "the lean form packs: a position and two dwords of four halves");
    let unread = render_of(m, &plain.vertex, &test_programs::pixel_reading(0));
    let lean_unread = render_of(m, &lean.vertex, &test_programs::pixel_reading(0));
    // 1. The compute form's widening, a value a draw, in batches of 4,096 draws.
    const BATCH: usize = 4096;
    let mut by_compute = vec![0u32; 1 << 16];
    for batch in 0..16u32 {
        BASE.store(batch * BATCH as u32, Ordering::Relaxed);
        let from = b.run_form_with(of_value, BATCH, 1, &plain, 32, unread, false);
        for i in 0..BATCH {
            let start = from + i as u64 * need_with(1, 32);
            let first_vertex = start.div_ceil(32);
            // SAFETY: the GPU finished; the range is the buffer's.
            by_compute[batch as usize * BATCH + i] = unsafe { *((b.ring.cpu + (first_vertex * 32 + 16) as usize) as *const u32) };
        }
    }
    // 2. The lean form's kernel: a value's 16 bits where its vertex program reads them, the position the plain form's.
    BASE.store(0x3C00, Ordering::Relaxed);
    let plain_from = b.run_form_with(of_value, 8, 1, &plain, 32, unread, false);
    let lean_from = b.run_form_with(of_value, 8, 1, &lean, 24, lean_unread, false);
    for i in 0..8u64 {
        let at = |from: u64, stride: u64| (from + i * need_with(1, stride)).div_ceil(stride) * stride;
        // SAFETY: as above.
        let (p, l) = unsafe {
            (
                std::slice::from_raw_parts((b.ring.cpu + at(plain_from, 32) as usize) as *const u32, 8).to_vec(),
                std::slice::from_raw_parts((b.ring.cpu + at(lean_from, 24) as usize) as *const u32, 6).to_vec(),
            )
        };
        let v = 0x3C00 + i as u32;
        assert_eq!(p[..4], l[..4], "draw {i}: the position's bits");
        // The channels: the tint's low half; f32(group 0) and f32(thread 0) and 0.25, whose low halves are 0.
        assert_eq!(l[4..], [v, 0], "draw {i}: the packed attribute (the compute form's widening of it {:#x})", p[4]);
    }
    // 2b. The same draws' picture through the bridge's ring: the plain form's, then the lean one's, bit for bit.
    let read_all = test_programs::pixel_reading(0b1111);
    let (plain_render, lean_render) = (render_of(m, &plain.vertex, &read_all), render_of(m, &lean.vertex, &read_all));
    b.run_form_with(of_value, 8, 1, &plain, 32, plain_render, true);
    let plain_picture = b.texels();
    b.run_form_with(of_value, 8, 1, &lean, 24, lean_render, true);
    let lean_picture = b.texels();
    let lit = plain_picture.iter().filter(|t| t.iter().any(|&c| c != 0)).count();
    assert!(lit > 0, "the plain form draws something");
    if let Some(k) = (0..plain_picture.len()).find(|&k| plain_picture[k] != lean_picture[k]) {
        panic!("texel {k} is {:x?} with the packed form, {:x?} with the plain one", lean_picture[k], plain_picture[k]);
    }
    println!("{name}: the picture of 8 draws through the bridge's ring: {lit} texels lit, the same bits");
    // 3. The vertex program's widening: every value in our ring, four a pixel, a triangle a pixel.
    let render = render_of(m, &lean.vertex, &test_programs::pixel_reading_flat(0b1111));
    let pixels = (SIDE * SIDE) as usize;
    let ring = m.new_buffer(3 * pixels * 24).expect("a ring of ours");
    let mut by_vertex = vec![0u32; 1 << 16];
    for batch in 0..4u32 {
        let value = |p: usize, c: u32| batch * 16384 + c * 4096 + p as u32;
        // SAFETY: ours, the GPU idle.
        let words = unsafe { std::slice::from_raw_parts_mut(ring.cpu as *mut u32, 3 * pixels * 6) };
        for p in 0..pixels {
            let (cx, cy) = ((p as u32 % SIDE) as f32 + 0.5, (p as u32 / SIDE) as f32 + 0.5);
            for (k, (dx, dy)) in [(-0.3f32, -0.3f32), (0.6, -0.3), (-0.3, 0.6)].into_iter().enumerate() {
                let half = SIDE as f32 / 2.0;
                let x = (cx + dx) / half - 1.0;
                let y = 1.0 - (cy + dy) / half;
                let vertex = &mut words[(3 * p + k) * 6..][..6];
                vertex[..4].copy_from_slice(&[x.to_bits(), y.to_bits(), PLAIN_Z.to_bits(), 1.0f32.to_bits()]);
                vertex[4] = value(p, 0) | value(p, 1) << 16;
                vertex[5] = value(p, 2) | value(p, 3) << 16;
            }
        }
        let attachment = Attachment { texture: b.target.handle, load: 1, ..Default::default() };
        let mut s = Stream::default();
        s.pass(&[(attachment, [0.0; 4])], None, None, (SIDE, SIDE), 1, 1);
        s.render_pipeline(render, 0);
        s.raster(0, 0, 0, [0.0; 3], 0);
        s.viewports(&[[0.0, 0.0, SIDE as f32, SIDE as f32, 0.0, 1.0]]);
        s.scissors(&[[0, 0, SIDE, SIDE]]);
        s.args(super::stream::RenderStage::Vertex, (0, 0), &ring.gpu.to_le_bytes());
        const TRIANGLES: u64 = 3;
        s.draw(TRIANGLES, 0, 3 * pixels as u32, 1, 0);
        s.end_pass();
        s.download(b.target.handle, 0, 0, [0; 3], [SIDE, SIDE, 1], b.texels.handle, 0, u64::from(SIDE) * 16, u64::from(SIDE * SIDE) * 16);
        let serial = m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        for (p, texel) in b.texels().into_iter().enumerate() {
            for (c, bits) in texel.into_iter().enumerate() {
                by_vertex[value(p, c as u32) as usize] = bits;
            }
        }
    }
    // The two, value by value; and against an exact widening.
    let differ: Vec<usize> = (0..1 << 16).filter(|&v| by_compute[v] != by_vertex[v]).collect();
    let inexact = |of: &[u32]| (0..1u32 << 16).filter(|&v| widened_exactly(v).is_some_and(|w| w != of[v as usize])).count();
    let nans = (0..1u32 << 16).filter(|&v| widened_exactly(v).is_none()).count();
    println!(
        "{name}: of 65536 values the two differ in {}; not the exact widening: by the compute form {}, by the vertex program {} \
         (NaNs, not judged: {nans}); 0x0001 {:#x}/{:#x}, 0x7c01 {:#x}/{:#x}, 0x7e00 {:#x}/{:#x}",
        differ.len(),
        inexact(&by_compute),
        inexact(&by_vertex),
        by_compute[1],
        by_vertex[1],
        by_compute[0x7c01],
        by_vertex[0x7c01],
        by_compute[0x7e00],
        by_vertex[0x7e00],
    );
    let shown: Vec<String> = differ.iter().take(8).map(|&v| format!("{v:#06x}: {:#x} by the compute form, {:#x} by the vertex program", by_compute[v], by_vertex[v])).collect();
    assert!(differ.is_empty(), "{} values widened otherwise: {}", differ.len(), shown.join("; "));
    for h in [unread, lean_unread, plain_render, lean_render, render, ring.handle] {
        m.release(h);
    }
}

/// The position is the same bits whichever channels a form leaves out
/// (review of 18 December). One geometry is drawn by different compute
/// forms now: a pass without a pixel program by the form that writes the
/// position alone, the main pass by the plain form or by another lean one,
/// and a depth test for equality between them needs the same bits. In
/// [`test_programs::mesh_sharing_a_product`] the position's `y + size * t`
/// and an attribute channel take one product: a form that leaves that
/// channel out has the product for the add alone, which is where a compiler
/// that fuses a multiply and its add would. With user data whose products
/// are not exact, every form's position in the ring is the plain form's,
/// bit for bit, and is the one with each operation rounded.
#[test]
fn the_position_is_the_same_bits_whichever_channels_a_form_leaves_out() {
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED the_position_is_the_same_bits_whichever_channels_a_form_leaves_out: no Metal bridge or converter");
        return;
    }
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let program: MeshProgram = test_programs::mesh_sharing_a_product;
    // (size, x, y, tint): sizes and places no product or sum of which is exact.
    fn inexact(i: usize) -> [f32; 4] {
        [0.1 + i as f32 * 0.013, 0.3 - i as f32 * 0.07, 1.0 / 3.0 + i as f32 * 0.11, 0.7]
    }
    const GROUPS: u32 = 2;
    const DRAWS: usize = 8;
    let slots = u64::from(GROUPS) * THREADS;
    // The positions' bits of each draw's vertices, from a ring of ours.
    let mut positions = |name: &str, options: Options| -> (u64, Vec<[u32; 4]>) {
        let (form, stride) = form_with(m, program, PLAIN_Z, options);
        let render = render_of(m, &form.vertex, &test_programs::pixel_reading(0));
        let from = b.run_form_with(inexact, DRAWS, GROUPS, &form, stride, render, false);
        let (mut start, mut out) = (from, Vec::new());
        for _ in 0..DRAWS {
            let vertices_at = start.div_ceil(stride) * stride;
            for slot in 0..slots {
                // SAFETY: the GPU finished; the vertex is in the buffer.
                out.push(unsafe { ((b.ring.cpu as u64 + vertices_at + slot * stride) as *const [u32; 4]).read_unaligned() });
            }
            start += need_with(u64::from(GROUPS), stride);
        }
        m.release(render);
        println!("{name}: a vertex of {stride} bytes");
        (stride, out)
    };
    let pull = Options { mesh_pull: true, ..Options::default() };
    let (plain_stride, plain) = positions("every channel", pull);
    assert_eq!(plain_stride, STRIDE);
    // What each operation rounded gives, and that fusing would show here.
    let (mut fused_differs, mut k) = (0, 0);
    for i in 0..DRAWS {
        let [size, x, y, _] = inexact(i);
        for _ in 0..GROUPS {
            for t in 0..THREADS as u32 {
                let rounded = [x + size * (t & 1) as f32, y + size * t as f32, PLAIN_Z, 1.0].map(f32::to_bits);
                assert_eq!(plain[k], rounded, "draw {i} thread {t}: the plain form rounds each operation");
                fused_differs += u32::from(size.mul_add(t as f32, y).to_bits() != rounded[1]);
                k += 1;
            }
        }
    }
    assert!(fused_differs > 50, "a fused multiply and add would differ in {fused_differs} of {k} vertices: too few to show");
    println!("a fused multiply and add would differ in {fused_differs} of {k} vertices");
    let vertex = form_with(m, program, PLAIN_Z, pull).0.vertex;
    // The whole attribute left out; the product's channel left out, another
    // kept; the product's channel kept, another left out.
    let mut total = STRIDE * 2;
    for (name, pixel, bytes) in [
        ("no pixel program", None, 16),
        ("no channel read", Some(0u8), 16),
        ("the first channel", Some(0b0001), 20),
        ("the product's channel and the next", Some(0b0110), 24),
        ("the last channel", Some(0b1000), 20),
    ] {
        let pixel = pixel.map(test_programs::pixel_reading);
        let keep = emit::pull_keep(&vertex, pixel.as_deref()).lean().unwrap_or_else(|| panic!("{name}: less than every channel"));
        let (stride, lean) = positions(name, Options { pull_keep: Some(keep), ..pull });
        assert_eq!(stride, bytes, "{name}");
        total += stride;
        if let Some(k) = (0..plain.len()).find(|&k| plain[k] != lean[k]) {
            panic!("{name}: the position of vertex {k} is {:x?}, the plain form's {:x?}", lean[k], plain[k]);
        }
    }
    // The ring's next place is a whole number of the other tests' vertices
    // again: 8 draws of each form, and the forms' vertices are 128 bytes in all.
    assert_eq!(total * DRAWS as u64 % STRIDE, 0);
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// A pulled draw a step, for other tests that need the bridge's mesh pull
/// windows to go on (`pull_say`).
pub(crate) struct Pulled(Bench);

impl Pulled {
    pub(crate) fn new(m: &'static Metal) -> Pulled {
        Pulled(Bench::new(m))
    }

    pub(crate) fn step(&mut self) {
        self.0.run(&[d(1)], 0, false);
    }
}

/// What the runs save out of the game: a frame's worth of passes (40 of 110
/// draws, a third of them of no group, the pipeline changing every few
/// draws), one by one and in runs in turn. Says the medians of the time from
/// the submission to its end, with `groups` in a draw that has any.
#[test]
#[ignore = "a measurement"]
fn what_runs_save() {
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    for (groups, run) in [(1u32, 6usize), (4, 6), (16, 6), (4, 2), (4, 1), (4, 110)] {
        let draws: Vec<Draw> =
            (0..110).map(|i| Draw { pipe: i / run % 2, ..d(if i % 3 == 1 { 0 } else { groups }) }).collect();
        let mut took = [Vec::new(), Vec::new()];
        for round in 0..60 {
            for half in [round % 2, 1 - round % 2] {
                let ms = b.frame(&draws, 40, if half == 1 { b.merged.pipeline } else { 0 });
                if round >= 10 {
                    took[half].push(ms);
                }
            }
        }
        let [alone, runs] = took.map(|mut v| {
            v.sort_by(f64::total_cmp);
            v[v.len() / 2]
        });
        println!("groups {groups}, {run} draws a pipeline: one by one {alone:.3} ms, in runs {runs:.3} ms ({:+.3}) a frame of 4400 draws", runs - alone);
    }
}

/// `VICTORY_METAL_PASS_HOIST` with pulled draws (series 6, C3): 36 draws in
/// one pass, and the same in three passes on the target, the first clearing
/// it, the bridge's ring: the pictures are the same (no blending: the draws'
/// order shows). With the switch acting (`=1` or `=2`, with
/// `VICTORY_METAL_MERGE_PASSES`, `VICTORY_METAL_RR_FRAG_WAIT=3`, no
/// `VICTORY_MERGE_DRAWS`, `VICTORY_METAL_AB` not `hoist`), the three passes
/// are one group: one prep and one kernels' encoder for the three, the two
/// after the first in its render encoder (the counts since the start). Its
/// limit is the ring less the run's largest pass: after another test's
/// larger passes (the whole suite) the group may end after its first pass,
/// so then one pass with prep in a group is what is asserted.
#[test]
fn pulled_passes_in_a_group_draw_as_one_pass_does() {
    let name = "pulled_passes_in_a_group_draw_as_one_pass_does";
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED {name}: no Metal bridge or converter");
        return;
    }
    let env = |k: &str| std::env::var(k).ok().map(|v| v.trim().to_string());
    let acts = matches!(env("VICTORY_METAL_PASS_HOIST").as_deref(), Some("1" | "2"))
        && matches!(env("VICTORY_METAL_MERGE_PASSES").as_deref(), Some("1" | "2"))
        && env("VICTORY_METAL_RR_FRAG_WAIT").is_some_and(|v| v.parse::<i32>().is_ok_and(|n| n >= 3))
        && env("VICTORY_MERGE_DRAWS").as_deref() != Some("1")
        && env("VICTORY_METAL_AB").as_deref() != Some("hoist");
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    let draws: Vec<Draw> = (0..36).map(|i| Draw { pipe: i % 2, ..d([1, 0, 2, 3][i % 4]) }).collect();
    // One pass: as the base draws them (and the GPU's largest pass is known after it).
    let one = b.picture(&draws, 0);
    let drawn = one.iter().filter(|t| t[0] != 0.0).count();
    assert!(drawn > 500, "{name}: {drawn} texels drawn");
    let mut s = Stream::default();
    for (p, part) in draws.chunks(12).enumerate() {
        b.record_from(&mut s, part, 0, true, 12 * p, p == 0);
    }
    // The bridge's ring is taken for these as for `run`'s: the tests after
    // this one find their draws where the cursor says.
    *b.cursor += draws.iter().map(|d| need(u64::from(d.groups))).sum::<u64>();
    s.download(b.target.handle, 0, 0, [0; 3], [SIDE, SIDE, 1], b.texels.handle, 0, u64::from(SIDE) * 16, u64::from(SIDE * SIDE) * 16);
    let before = m.bridge.ph_counts();
    let serial = m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
    assert!(m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
    assert_eq!(m.errors(), 0, "a command buffer ended in an error");
    let after = m.bridge.ph_counts();
    let counts: Vec<u64> = after.iter().zip(before).map(|(a, b)| a - b).collect();
    // SAFETY: the GPU finished; the buffer holds the texels.
    let three = unsafe { std::slice::from_raw_parts(b.texels.cpu as *const [f32; 4], (SIDE * SIDE) as usize) }.to_vec();
    let differ = one.iter().zip(&three).filter(|(a, b)| a != b).count();
    println!("{name}: acting {acts}; groups, passes after the first, with prep, taken into the encoder {counts:?}; texels drawn {drawn}, differing {differ}");
    assert_eq!(differ, 0, "{name}: the pictures differ");
    let alone = std::env::var_os("VICTORY_TEST_ALONE").is_some();
    let want: &[&[u64]] = match (acts, alone) {
        (false, _) => &[&[0; 4]],
        (true, true) => &[&[1, 2, 2, 2]],
        (true, false) => &[&[1, 2, 2, 2], &[1, 1, 1, 1]],
    };
    assert!(want.contains(&counts.as_slice()), "{name}: the group's counts {counts:?}, not one of {want:?}");
}

/// The lines and the cost of `VICTORY_METAL_PULL_REPEATS` at about the
/// title's numbers: frames of 14 command buffers, 42 passes and 5,376 pulled
/// draws, a third of them empty, 2,000 different ones. Read by eye (the lines
/// go to the bridge's stderr).
#[test]
#[ignore = "12 seconds, read by eye; needs VICTORY_METAL_PULL_REPEATS=1 or 2 and VICTORY_METAL_GPU_TIMES=1; alone, with --nocapture"]
fn the_pull_repeats_lines_at_the_titles_numbers() {
    let m = metal().expect("the bridge");
    let b = Bench::new(m);
    let start = std::time::Instant::now();
    let (mut frames, mut submitting) = (0u32, Duration::ZERO);
    while start.elapsed() < Duration::from_secs(12) {
        let mut shown = PresentArgs::default();
        // SAFETY: the entry's struct.
        unsafe { m.bridge.call(Call::Present, &mut shown) };
        let mut last = 0;
        for c in 0..14usize {
            let mut s = Stream::default();
            for p in 0..3 {
                // (The last eight of a pass are its first eight again.)
                let of = |i: usize| (c * 3 + p) * 128 + i % 120;
                let draws: Vec<Draw> =
                    (0..128).map(|i| Draw { user: Some(of(i) % 2000), ..d([4, 0, 12][of(i) % 2000 % 3]) }).collect();
                b.record_from(&mut s, &draws, 0, true, 128 * p, p == 0);
            }
            let began = std::time::Instant::now();
            last = m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
            submitting += began.elapsed();
        }
        assert!(m.wait(last, Duration::from_secs(20)) >= last, "the GPU did not finish");
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        frames += 1;
    }
    println!("{frames} frames; submitting {:.3} ms a frame", submitting.as_secs_f64() * 1e3 / f64::from(frames));
}

/// What `submit` costs the thread that calls it, for a frame of 14 command
/// buffers sealed beforehand: in each two passes of 64 pulled draws of two
/// compute forms, two passes of 96 plain draws (every eighth changes the
/// pipeline, each its arguments, and in turn the raster state), and between
/// the passes dispatches of two pipelines, fills and barriers. The bridge
/// encodes and commits within the call; the wait for the GPU is outside it.
/// Most of the time is Metal's own. To compare builds of the bridge.
#[cfg(victory_dxc_metal)]
#[test]
#[ignore = "a measurement of some seconds, read by eye; alone, with --nocapture"]
fn submit_cost_of_a_frame() {
    const FRAMES: usize = 120;
    const FIRST: usize = 20;
    const BUFFERS: usize = 14;
    const TRIANGLES: u64 = 3;
    let m = metal().expect("the bridge");
    let b = Bench::new(m);
    let renders = [b.render, render_of(m, &b.plain[0].vertex, &test_programs::pixel())];
    let counting = || {
        let params = vec![Param { kind: ParamKind::Uav, register: 0, space: 0, visibility: Visibility::All }];
        let layout = RootLayout { params, samplers: Vec::new(), flags: RootLayout::flags_for(false) };
        m.compute_pipeline(&with_root_signature(super::tests::COUNT, &layout.serialize()).expect("container")).expect("a pipeline")
    };
    let counts = [counting(), counting()];
    assert!(renders[0] != renders[1] && counts[0].handle != counts[1].handle, "pipelines of their own");
    let marks = m.new_buffer(1 << 16).expect("a buffer");
    let mut streams: Vec<Stream> = (0..BUFFERS)
        .map(|c| {
            let mut s = Stream::default();
            for p in 0..2usize {
                let base = (c * 2 + p) * 64;
                let draws: Vec<Draw> = (0..64).map(|i| Draw { pipe: i / 8 % 2, ..d([4, 0, 12][i % 3]) }).collect();
                b.record_from(&mut s, &draws, 0, true, base, p == 0);
                for i in 0..12usize {
                    let count = &counts[i / 3 % 2];
                    s.dispatch(count.handle, count.threads, (0, 0), &(marks.gpu + 256 * i as u64).to_le_bytes(), [1, 1, 1]);
                    if i % 3 == 2 {
                        s.barrier();
                    }
                }
                s.fill(marks.handle, 32768 + 256 * p as u64, 256, 0);
                s.barrier();
                let attachment = Attachment { texture: b.target.handle, load: 0, ..Default::default() };
                s.pass(&[(attachment, [0.0; 4])], None, None, (SIDE, SIDE), 1, 1);
                s.viewports(&[[0.0, 0.0, SIDE as f32, SIDE as f32, 0.0, 1.0]]);
                s.scissors(&[[0, 0, SIDE, SIDE]]);
                for i in 0..96usize {
                    if i % 8 == 0 {
                        s.render_pipeline(renders[i / 8 % 2], 0);
                        s.raster((i / 16 % 2) as u64, 0, 0, [0.0; 3], 0);
                    }
                    s.args(super::stream::RenderStage::Vertex, (0, 0), &(b.ring.gpu + 4096 * i as u64).to_le_bytes());
                    s.args(super::stream::RenderStage::Fragment, (0, 0), &[i as u8; 16]);
                    s.draw(TRIANGLES, 0, 3, 1, 0);
                }
                s.end_pass();
                s.barrier();
            }
            s
        })
        .collect();
    let commands: usize = streams.iter().map(Stream::commands).sum();
    let mut times = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let mut shown = PresentArgs::default();
        // SAFETY: the entry's struct.
        unsafe { m.bridge.call(Call::Present, &mut shown) };
        let (mut last, mut spent) = (0, Duration::ZERO);
        for s in &mut streams {
            let words = s.sealed();
            let began = std::time::Instant::now();
            let sent = m.submit_words(words);
            spent += began.elapsed();
            last = sent.unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        }
        assert!(m.wait(last, Duration::from_secs(20)) >= last, "the GPU did not finish");
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        times.push(spent.as_secs_f64() * 1e3);
    }
    let mut times = times.split_off(FIRST);
    times.sort_by(f64::total_cmp);
    println!("submit_cost_of_a_frame: least {:.4} median {:.4} ms a frame of {BUFFERS} submits, {commands} commands", times[0], times[times.len() / 2]);
}

/// `VICTORY_METAL_PULL_REPEATS`: pulled draws that prepare what the frame has
/// already, told by what they repeat (the same draw, the same in another
/// compute form, the same user data with other root views) and by what the
/// stream has between the two (the same pass, nothing, a dispatch, a copy, a
/// clear, an upload, several); a draw of other groups and an empty one repeat
/// nothing, direct and indirect draws of the same groups are the same, and a
/// present ends the frame. With `=2` the vertices of equal draws are the same,
/// and of two draws said to be equal whose programs write another z they are
/// found different. The ring is private but for `=2` and `=3`. Run it without
/// the switch in the shell's environment (the bridge reads that one), with
/// `=1`, `=2` and `=3`; and with them the tests above, whose bytes and
/// pictures stay.
#[cfg(victory_dxc_metal)]
#[test]
fn pulled_draws_that_repeat_are_counted() {
    let name = "pulled_draws_that_repeat_are_counted";
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED {name}: no Metal bridge or converter");
        return;
    }
    let on = match std::env::var("VICTORY_METAL_PULL_REPEATS").as_deref() {
        Ok("1") => 1,
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 0u64,
    };
    println!("{name}: VICTORY_METAL_PULL_REPEATS: {on}");
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    // The second pipeline's program writes another z.
    b.plain[1] = form(m, MARK_Z, false);
    let count = {
        let params = vec![Param { kind: ParamKind::Uav, register: 0, space: 0, visibility: Visibility::All }];
        let layout = RootLayout { params, samplers: Vec::new(), flags: RootLayout::flags_for(false) };
        m.compute_pipeline(&with_root_signature(super::tests::COUNT, &layout.serialize()).expect("container")).expect("a pipeline")
    };
    let (marks, staged) = (m.new_buffer(1 << 16).expect("a buffer"), m.new_buffer(1 << 16).expect("a buffer"));
    let present = || {
        let mut shown = PresentArgs::default();
        // SAFETY: the entry's struct.
        unsafe { m.bridge.call(Call::Present, &mut shown) };
    };
    // The counts, once `draws` draws more than `before` are in them.
    let after = |before: PullRepeats, draws: u64| {
        let seen = |c: &PullRepeats| c.empty + c.draws.iter().flatten().sum::<u64>();
        let start = std::time::Instant::now();
        loop {
            let now = m.bridge.pull_repeats();
            if on == 0 || seen(&now) >= seen(&before) + draws {
                return now;
            }
            assert!(start.elapsed() < Duration::from_secs(5), "{name}: {} of {draws} draws counted", seen(&now) - seen(&before));
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let submit = |s: &mut Stream| {
        let serial = m.submit(s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
    };
    // Model `u` in `groups` groups.
    let model = |u: usize, groups: u32| Draw { user: Some(u), ..d(groups) };
    let a = model(0, 2);

    // A frame of one draw after what the earlier tests drew, which is counted by then (its handlers ran).
    present();
    b.run(&[d(1)], 0, true);
    std::thread::sleep(Duration::from_millis(300));
    present();
    let before = m.bridge.pull_repeats();
    let passes: [(&[Draw], bool); 11] = [
        // New, new, the same, empty, another form, other root views.
        (&[a, model(1, 3), a, d(0), Draw { form: Some(9), ..a }, Draw { other: 5, ..a }], true),
        // Nothing between: the same, and other groups (new).
        (&[a, model(1, 4)], false),
        (&[a], false),                         // a copy between
        (&[a], false),                         // a fill
        (&[a], false),                         // a dispatch
        (&[a], false),                         // an upload
        (&[a], false),                         // a copy and a fill
        (&[a], false),                         // a copy and a dispatch
        (&[Draw { direct: true, ..a }], false), // nothing: a direct draw of the same groups
        (&[d(0), d(0)], false),                // empty draws alone
        (&[d(0)], true),                       // the same, on a target it clears
    ];
    let (mut s, mut base) = (Stream::default(), 0);
    let copy = |s: &mut Stream| s.copy((staged.handle, 0), (marks.handle, 4096), 16);
    let fill = |s: &mut Stream| s.fill(marks.handle, 8192, 16, 3);
    let dispatch = |s: &mut Stream| s.dispatch(count.handle, count.threads, (0, 0), &marks.gpu.to_le_bytes(), [1, 1, 1]);
    for (p, &(draws, clear)) in passes.iter().enumerate() {
        s.barrier();
        match p {
            2 => copy(&mut s),
            3 => fill(&mut s),
            4 => dispatch(&mut s),
            5 => s.upload(staged.handle, 0, 16, 16, b.target.handle, 0, 0, [0; 3], [1, 1, 1]),
            6 => {
                copy(&mut s);
                fill(&mut s);
            }
            7 => {
                copy(&mut s);
                dispatch(&mut s);
            }
            _ => {}
        }
        b.record_from(&mut s, draws, 0, true, base, clear);
        base += draws.len();
        *b.cursor += draws.iter().map(|d| need(u64::from(d.groups))).sum::<u64>();
    }
    submit(&mut s);
    let got = after(before, base as u64);
    let less = |now: PullRepeats, was: PullRepeats| {
        let mut draws = now.draws;
        for (n, w) in draws.iter_mut().flatten().zip(was.draws.iter().flatten()) {
            *n -= w;
        }
        // (`=3` has counts of its own there: the test below.)
        let mut check = if on == 3 { was.check } else { now.check };
        for (n, w) in check.iter_mut().flatten().zip(was.check.iter().flatten()) {
            *n -= w;
        }
        let passes = [now.passes - was.passes, now.empty_passes - was.empty_passes, now.alone_passes - was.alone_passes, now.idle_passes - was.idle_passes];
        (draws, now.empty - was.empty, passes, check)
    };
    assert_eq!(got.on, on, "{name}: the bridge's switch");
    assert_eq!(got.ring, if on >= 2 { 1 } else { 3 }, "{name}: the ring's storage: shared for =2 and =3 alone");
    // (Every "as it is" repeat compared, and the same, whatever was between.)
    let all_same = if on == 2 { [1, 2, 1, 1, 1, 1, 1, 1].map(|n| [n, 0, 0, 0]) } else { [[0; 4]; 8] };
    let want = if on == 0 {
        ([[0; 8]; 4], 0, [0; 4], [[0; 4]; 8])
    } else {
        // (The same pass; nothing, a dispatch, a copy, a fill, an upload between; several with a dispatch, without.)
        ([[1, 2, 1, 1, 1, 1, 1, 1], [1, 0, 0, 0, 0, 0, 0, 0], [1, 0, 0, 0, 0, 0, 0, 0], [3, 0, 0, 0, 0, 0, 0, 0]], 4, [11, 2, 2, 1], all_same)
    };
    assert_eq!(less(got, before), want, "{name}: the first frame");

    // Another frame: nothing there is a repeat of the one before; and two draws said to be the same whose vertices
    // are not (in one pass, in the next, and in one after a dispatch).
    present();
    let wrong = Draw { pipe: 1, form: Some(1), ..a };
    let mut s = Stream::default();
    b.record_from(&mut s, &[a, wrong], 0, true, 0, true);
    b.record_from(&mut s, &[a], 0, true, 2, false);
    s.barrier();
    dispatch(&mut s);
    b.record_from(&mut s, &[wrong], 0, true, 3, false);
    *b.cursor += 4 * need(2);
    submit(&mut s);
    let next = after(got, 4);
    let differ = if on == 2 { [1, 1, 1, 0, 0, 0, 0, 0].map(|n| [0, n, 0, 0]) } else { [[0; 4]; 8] };
    let want = if on == 0 {
        want
    } else {
        ([[1, 1, 1, 0, 0, 0, 0, 0], [0; 8], [0; 8], [1, 0, 0, 0, 0, 0, 0, 0]], 0, [3, 0, 0, 0], differ)
    };
    assert_eq!(less(next, got), want, "{name}: the second frame");
    assert_eq!(next.unplaced, before.unplaced, "{name}: the table has room");

    for h in [marks.handle, staged.handle, count.handle] {
        m.release(h);
    }
}

/// `VICTORY_METAL_PULL_REPEATS=3`: in one frame of eight, draws are told by
/// the vertices they wrote, whatever their arguments were: the same at
/// another "address" (a dword outside the user data) and in another form are
/// found; another model, and the same arguments in a program that writes
/// another z, are not; the same positions by another mesh program are apart.
/// The dwords that differ are counted for both kinds of pairs. Nothing
/// without `=3` in the shell's environment.
#[cfg(victory_dxc_metal)]
#[test]
fn pulled_draws_are_told_by_what_they_wrote() {
    let name = "pulled_draws_are_told_by_what_they_wrote";
    if metal().is_none() || std::env::var_os("VICTORY_MSC_LIB").is_none() {
        println!("SKIPPED {name}: no Metal bridge or converter");
        return;
    }
    if std::env::var("VICTORY_METAL_PULL_REPEATS").as_deref() != Ok("3") {
        println!("SKIPPED {name}: VICTORY_METAL_PULL_REPEATS is not 3");
        return;
    }
    let m = metal().expect("the bridge");
    let mut b = Bench::new(m);
    b.plain[1] = form(m, MARK_Z, false);
    let present = || {
        let mut shown = PresentArgs::default();
        // SAFETY: the entry's struct.
        unsafe { m.bridge.call(Call::Present, &mut shown) };
    };
    let seen = |c: &PullRepeats| c.empty + c.draws.iter().flatten().sum::<u64>();
    // (What the tests before drew is counted by then.)
    std::thread::sleep(Duration::from_millis(300));
    let before = m.bridge.pull_repeats();
    assert_eq!((before.on, before.ring), (3, 1), "{name}: the switch, and the ring's storage");
    let a = Draw { user: Some(0), ..d(2) };
    let draws = [
        a,
        Draw { user: Some(1), ..a },
        Draw { other: 5, ..a },
        d(0),
        Draw { form: Some(9), ..a },
        Draw { pipe: 1, ..a },
        Draw { program: 8, ..a },
    ];
    for frame in 1..=8u64 {
        present();
        let mut s = Stream::default();
        b.record_from(&mut s, &draws[..4], 0, true, 0, true);
        b.record_from(&mut s, &draws[4..], 0, true, 4, false);
        *b.cursor += draws.iter().map(|d| need(u64::from(d.groups))).sum::<u64>();
        let serial = m.submit(&mut s).unwrap_or_else(|bad| panic!("the stream stopped at word {bad}"));
        assert!(m.wait(serial, Duration::from_secs(20)) >= serial, "the GPU did not finish");
        assert_eq!(m.errors(), 0, "a command buffer ended in an error");
        let start = std::time::Instant::now();
        while seen(&m.bridge.pull_repeats()) < seen(&before) + frame * draws.len() as u64 {
            assert!(start.elapsed() < Duration::from_secs(5), "{name}: frame {frame} is not counted");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    let now = m.bridge.pull_repeats();
    let got: [[u64; 4]; 3] = std::array::from_fn(|r| std::array::from_fn(|k| now.check[r][k] - before.check[r][k]));
    // The same vertices: at another address, and in another form. By another program: the last. New: the first, the
    // other model, the other z.
    assert_eq!(got[0], [2, 0, 1, 3], "{name}: the same vertices, the same first four dwords by the program, by another, neither");
    assert_eq!(got[1], [0, 0, 1, 0], "{name}: no triangle, not read, frames looked at");
    // Pairs with the same vertices: the dword outside the user data, there and back. With other vertices: the other
    // model (three dwords of user data), from it to the third draw (those and the one outside), the other z (none).
    assert_eq!(got[2], [2, 2, 3, 7], "{name}: pairs of the same vertices, their dwords, pairs of others, theirs");
}
