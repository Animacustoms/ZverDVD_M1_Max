// SPDX-License-Identifier: GPL-3.0-or-later
//! PengVIn Rush Hour, adapted from pengvin-loader (786830e6) for VODKA.
//! Benchmark-only. The launcher supplies a disposable save and the input hub
//! arms the script after native-resolution gameplay has settled. The script
//! runs only on the title's outer interpreter call, never on the input thread.
mod downtown;
mod native;
mod rush_hour;
mod world;

use anyhow::{Result, ensure};
use native::{Cells, Native, Natives};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicU8, AtomicU32, Ordering},
};
use std::time::{Duration, Instant};
use world::{Ped, World, cells, vector};

const WARMUP: f32 = 8.;
const DURATION: f32 = 150.;
const COOLDOWN: f32 = 2.;
const DRIVE: u32 = 18;
const EXIT: u32 = 49;
const COMBAT: u32 = 61;
const ESCAPE: u32 = 77;
const GETAWAY: u32 = 105;
const BENCHMARK_CLOCK: (u32, u32) = (17, 45);
const BENCHMARK_WEATHER: &str = "sunny";

const PAD_A: u32 = 1 << 2;
const PAD_X: u32 = 1 << 4;
const PAD_Y: u32 = 1 << 5;
const PAD_DPAD_RIGHT: u32 = 1 << 9;
const PAD_LEFT_SHOULDER: u32 = 1 << 10;

#[derive(Default, Clone, Copy)]
pub struct Pad {
    pub buttons: u32,
    pub left_trigger: f32,
    pub right_trigger: f32,
    pub left_x: f32,
    pub left_y: f32,
    pub right_x: f32,
    pub right_y: f32,
}

const WAITING: u8 = 0;
const ACTIVE: u8 = 1;
const MEASURING: u8 = 2;
const COMPLETE: u8 = 3;
const FAILED: u8 = 4;
static STATUS: AtomicU8 = AtomicU8::new(WAITING);
static HOOK: OnceLock<Hook> = OnceLock::new();

pub fn arm() -> bool {
    HOOK.get().is_some()
        && STATUS
            .compare_exchange(WAITING, ACTIVE, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
}

pub enum Sample {
    Running(Pad, bool),
    Done(bool),
}

pub fn sample() -> Sample {
    match STATUS.load(Ordering::Acquire) {
        s @ (ACTIVE | MEASURING) => {
            Sample::Running(rush_hour::driver_pad().unwrap_or_default(), s == MEASURING)
        }
        other => Sample::Done(other == COMPLETE),
    }
}

struct Hook {
    base: usize,
    completed_frame: AtomicU32,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    frame: Option<u32>,
    seeking_script: bool,
    started: Option<Instant>,
    sent: Option<u32>,
    arrived: bool,
    stable: Option<Instant>,
    run: Option<Box<rush_hour::Run>>,
}

fn distance(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1]).hypot(a[2] - b[2])
}

fn read(at: u64, out: &mut [u8]) -> bool {
    use windows_sys::Win32::System::{
        Diagnostics::Debug::ReadProcessMemory, Threading::GetCurrentProcess,
    };
    let mut count = 0;
    if at < 0x10000 || at.checked_add(out.len() as u64).is_none() {
        return false;
    }
    // SAFETY: let the OS reject stale entity data without dereferencing title
    // pointers in Rust. The destination is exactly out.len() writable bytes.
    unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            at as _,
            out.as_mut_ptr().cast(),
            out.len(),
            &mut count,
        ) != 0
            && count == out.len()
    }
}

fn title_block() -> Option<usize> {
    let slot = crate::tls::title_tls_index()?;
    let table: usize;
    // SAFETY: the slot assigned when the executable was loaded, on a title thread.
    unsafe {
        std::arch::asm!("mov {}, gs:[0x58]", out(reg) table, options(nostack, readonly, preserves_flags));
        if table == 0 {
            return None;
        }
        let block = (table as *const usize).add(slot as usize).read();
        (block != 0).then_some(block)
    }
}
fn rendered_camera(n: &Natives<'_>) -> Option<[[f32; 3]; 4]> {
    let v3 = |c: Cells| {
        [
            f32::from_bits(c.0[0] as u32),
            f32::from_bits((c.0[0] >> 32) as u32),
            f32::from_bits(c.0[1] as u32),
        ]
    };
    let at = v3(n.call(Native::GetFinalRenderedCamCoord, &mut cells(&[]), 0, 2));
    let rot = v3(n.call(Native::GetFinalRenderedCamRot, &mut cells(&[2]), 1, 2));
    let [up, right, forward] = axes(rot);
    let camera = [at, up, right, forward];
    camera
        .as_flattened()
        .iter()
        .all(|v| v.is_finite())
        .then_some(camera)
}

fn axes([pitch, roll, heading]: [f32; 3]) -> [[f32; 3]; 3] {
    let ((sp, cp), (sr, cr), (sh, ch)) = (pitch.sin_cos(), roll.sin_cos(), heading.sin_cos());
    let forward = [-sh * cp, ch * cp, sp];
    let right = [ch * cr - sh * sp * sr, sh * cr + ch * sp * sr, -cp * sr];
    let up = [ch * sr + sh * sp * cr, sh * sr - ch * sp * cr, cp * cr];
    [up, right, forward]
}

const SCRIPT_INTERPRET: usize = 0x3de_2550;
const SCRIPT_INTERPRET_HEAD: [u8; 19] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xEC, 0xD8,
    0x04, 0x00, 0x00,
];
const FRAME_NUMBER: usize = 0xa94_37ac;
const PLAYER_PED: usize = 0xab5_6e38;
const FOCUS_STATE: usize = 0xab5_6f20;
const TLS_SCRIPT_THREAD: usize = 0x1478;

/// # Safety
/// The image is mapped with the supplied layout and no title thread has run.
pub(crate) unsafe fn install(base: usize, info: &larp_pe::ImageInfo) -> Result<()> {
    let size = info.size_of_image as usize;
    ensure!(
        info.timestamp == 1_794_606_036 && size >= FOCUS_STATE + 4 && info.tls.is_some(),
        "Rush Hour requires the supported 1.0.2.1 image"
    );
    let section = |name: &str| -> Result<(usize, &[u8])> {
        let s = info
            .sections
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| anyhow::anyhow!("missing {name}"))?;
        let start = s.rva as usize;
        let len = s.virtual_size as usize;
        ensure!(
            start + len <= size && s.characteristics & 0x40000000 != 0,
            "invalid {name}"
        );
        // SAFETY: the checked section belongs to the mapped title.
        Ok((start, unsafe {
            std::slice::from_raw_parts((base + start) as *const u8, len)
        }))
    };
    let (start, text) = section(".text")?;
    let (_, unwind) = section(".pdata")?;
    let mut functions = unwind
        .chunks_exact(12)
        .map(|entry| {
            let rva = |i| u32::from_le_bytes(entry[i..i + 4].try_into().unwrap()) as usize;
            (rva(0), rva(4))
        })
        .filter(|&(b, e)| b >= start && b < e && e <= start + text.len())
        .collect::<Vec<_>>();
    functions.sort_unstable();
    let body = |rva| -> Result<&[u8]> {
        let i = functions
            .binary_search_by_key(&rva, |f| f.0)
            .map_err(|_| anyhow::anyhow!("no function at {rva:#x}"))?;
        Ok(&text[rva - start..functions[i].1 - start])
    };
    ensure!(
        body(SCRIPT_INTERPRET)?.starts_with(&SCRIPT_INTERPRET_HEAD),
        "unexpected interpreter"
    );
    for (at, signature) in downtown::HELPERS {
        ensure!(
            body(at)?.starts_with(&signature),
            "unexpected vehicle helper at {at:#x}"
        );
    }
    // Resolve only fixed, allow-listed ABI calls. Every expected ID must occur
    // in the registration branch of the correct unwind-delimited handler.
    for &(native, id) in native::TABLE {
        let code = body(native as usize)?;
        ensure!(
            code.windows(10)
                .enumerate()
                .any(|(i, w)| w[..2] == [0x48, 0xb9]
                    && w[2..] == id.to_le_bytes()
                    && native::handler_shape(code, 0, i)),
            "mismatched Rush Hour handler {native:?}"
        );
    }
    ensure!(
        HOOK.set(Hook {
            base,
            completed_frame: AtomicU32::new(u32::MAX),
            state: Mutex::new(State::default())
        })
        .is_ok(),
        "Rush Hour already installed"
    );
    // SAFETY: verified a position-independent prologue of whole instructions.
    unsafe { crate::callhook::hook_entry(base + SCRIPT_INTERPRET, &SCRIPT_INTERPRET_HEAD, tick) }?;
    tracing::info!("Rush Hour verified {} script handlers", native::TABLE.len());
    Ok(())
}

unsafe extern "C" fn tick(regs: *mut crate::callhook::Regs) {
    if !matches!(STATUS.load(Ordering::Acquire), ACTIVE | MEASURING) {
        return;
    }
    let Some(hook) = HOOK.get() else { return };
    // SAFETY: checked title frame counter. Most interpreter entries have
    // nothing left to do. Avoid touching TLS and the mutex on this path.
    let frame = unsafe { ((hook.base + FRAME_NUMBER) as *const u32).read_volatile() };
    if hook.completed_frame.load(Ordering::Relaxed) == frame {
        return;
    }
    // Nested calls must never run the controller or wait for an in-flight tick.
    let Ok(mut state) = hook.state.try_lock() else {
        return;
    };
    static FIRST: std::sync::Once = std::sync::Once::new();
    let block = title_block();
    FIRST
        .call_once(|| tracing::info!(frame, tls = block.is_some(), "Rush Hour interpreter active"));
    let Some(tls) = block else { return };
    // SAFETY: callhook passes its own register frame. Only the verified
    // interpreter's outer entry with matching TLS owns the VM and player.
    let (thread, playing) = unsafe {
        let thread = (*regs).rcx as usize;
        if thread == 0
            || ((tls + 0xf48) as *const u8).read() == 0
            || ((tls + TLS_SCRIPT_THREAD) as *const usize).read() != thread
            || ((thread + 0x60) as *const u32).read() != 1
            || ((thread + 8) as *const usize).read() == 0
        {
            return;
        }
        (
            thread,
            ((hook.base + PLAYER_PED) as *const usize).read_volatile() != 0,
        )
    };
    let n = Natives(hook, thread);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        state.update(&n, frame, playing)
    }));
    match result {
        Ok(Ok(())) => {
            if !state.seeking_script {
                hook.completed_frame.store(frame, Ordering::Relaxed);
            }
            return;
        }
        Ok(Err(reason)) => tracing::error!("Rush Hour interrupted: {reason}"),
        Err(_) => tracing::error!("Rush Hour controller panicked"),
    }
    STATUS.store(FAILED, Ordering::Release);
}

impl State {
    fn update(&mut self, n: &Natives<'_>, frame: u32, playing: bool) -> Result<(), String> {
        let first = self.frame.replace(frame) != Some(frame);
        if let Some(run) = &mut self.run {
            if first {
                match run.tick(n, playing) {
                    Ok(rush_hour::Step::Started) => tracing::info!("Rush Hour warmup started"),
                    Ok(rush_hour::Step::Playing(t)) if t >= WARMUP + DURATION + COOLDOWN => {
                        run.release(n);
                        STATUS.store(COMPLETE, Ordering::Release);
                        return Ok(());
                    }
                    Ok(rush_hour::Step::Playing(t)) if t >= WARMUP => {
                        STATUS.store(MEASURING, Ordering::Release)
                    }
                    Err(e) => {
                        if playing {
                            run.release(n);
                        }
                        return Err(e);
                    }
                    _ => {}
                }
            }
            // Vehicle creation needs a script with the right token, then
            // the SAME script must poll its task. It may be later this frame.
            self.seeking_script = playing && run.needs_script(n);
            return Ok(());
        }
        if !playing {
            self.stable = None;
            return Ok(());
        }
        if !first {
            return Ok(());
        }
        let now = Instant::now();
        if self.started.is_none() {
            tracing::info!(frame,player=?n.player(),"Rush Hour player ready");
        }
        if self.started.get_or_insert(now).elapsed() > Duration::from_secs(120) {
            if n.teleport_active() {
                n.stop_teleport();
            }
            return Err("spawn timed out".into());
        }
        let target = rush_hour::START;
        if let Some(sent) = self.sent {
            let ticks = frame.wrapping_sub(sent);
            if ticks < 3 || n.teleport_active() || n.player() == [0; 2] {
                self.stable = None;
                return Ok(());
            }
            let p = n.coords(n.player());
            if (p[0] - target[0]).hypot(p[1] - target[1]) <= 5. {
                if !self.arrived {
                    n.teleport_done();
                    n.request_collision(target);
                    tracing::info!(?p, "Rush Hour arrived");
                    self.arrived = true;
                }
                // SAFETY: checked 1.0.2.1 streaming focus word. Wait for
                // the save's scripted transition to release streaming.
                let focus =
                    unsafe { ((n.title_base() + FOCUS_STATE) as *const u32).read_volatile() };
                if focus != 0
                    || !n.collision_loaded()
                    || !downtown::visible(n, false)
                    || n.call(Native::IsLoadSceneActive, &mut cells(&[]), 0, 1).0[0] & 255 != 0
                {
                    self.stable = None;
                } else if self.stable.get_or_insert(now).elapsed() >= Duration::from_secs(3) {
                    self.run = Some(Box::new(rush_hour::Run::prepare(n)));
                    self.seeking_script = true;
                }
                return Ok(());
            }
            self.stable = None;
            if ticks < 60 {
                return Ok(());
            }
        } else {
            // A parked car may already have switched to its idle camera.
            // The teleport task needs stable player collision, not a camera.
            if !n.collision_loaded() {
                self.stable = None;
                return Ok(());
            }
            if self.stable.get_or_insert(now).elapsed() < Duration::from_secs(5) {
                return Ok(());
            }
            self.stable = None;
        }
        tracing::info!("Rush Hour loading start");
        self.sent = Some(frame);
        self.arrived = false;
        n.start_teleport(target, std::f32::consts::FRAC_PI_2);
        Ok(())
    }
}
