// SPDX-License-Identifier: GPL-3.0-or-later
//! PengVIn Rush Hour, adapted from pengvin-loader (786830e6) for VODKA.
//! Benchmark-only. The launcher supplies a disposable save and the input hub
//! arms the script after native-resolution gameplay has settled. The script
//! runs only on the title's outer interpreter call, never on the input thread.
//!
//! mac: here from vodka-macos ee7f16f (`crates/larp-loader/src/rush.rs` and
//! `rush/`, GPL-3.0-or-later like this crate), behind `VICTORY_RUSH`, off by
//! default ([`at_start`]):
//!
//! - `check`: every check of the installation and the hook at the
//!   interpreter's entry; the tick says "rush: ready" once, on the title's
//!   script thread, and calls nothing of the title's.
//! - `scene`, `1`: the scene alone, or the whole scenario. They change the
//!   world (the clock, the weather, the player's place, vehicles, weapons, the
//!   wanted level), and the title's autosave would write that into the save:
//!   so only where the data folder holds the file [`COPY_MARK`], which the
//!   launch script puts into the copy of the data folder it makes for the
//!   run. Without the mark: a line, and the game runs as without the switch.
//!
//! A check that fails writes nothing into the image: a line with the reason,
//! and the game runs as without the switch. The bytes at the interpreter's
//! entry are compared after every other patch of the image (the app calls
//! [`at_start`] last).
//!
//! mac: `VICTORY_RUSH_CLOCK=game` makes the schedule go by the title's game
//! timer instead of the wall clock ([`clock`]); unset, the source's clock.
//!
//! mac: while the whole scenario waits to begin, the input side says every
//! 5 s what it waits for, and gives it up 90 s after the interpreter's first
//! pass ([`wait`], [`waiting`], [`give_up`]); the source waits in silence.
pub mod clock;
mod downtown;
mod native;
mod rush_hour;
pub mod wait;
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
/// mac: a stop asked for from outside ([`stop`]). A flag of its own, not a
/// status: the tick writes the status as the run goes (MEASURING every
/// frame of the count), and would write over a stop asked for meanwhile.
static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static HOOK: OnceLock<Hook> = OnceLock::new();

/// mac: the switch.
pub const SWITCH: &str = "VICTORY_RUSH";
/// mac: the file in the data folder's root that says the folder is a copy
/// made for a scenario run (the launch script puts it there).
pub const COPY_MARK: &str = ".victory-rush-copy";
/// mac: the build the addresses here are of (BLAKE3 of the image's file).
const KNOWN: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

/// mac: what the switch asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The installation's checks and the hook; nothing of the title's is called.
    Check,
    /// The clock, the weather and the traffic alone.
    Scene,
    /// The whole scenario.
    Full,
}

const MODE_CHECK: u8 = 1;
const MODE_SCENE: u8 = 2;
const MODE_FULL: u8 = 3;
/// mac: the mode installed (0: none).
static MODE: AtomicU8 = AtomicU8::new(0);
/// mac (`check`): the tick has said its line.
static CHECK_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// mac (`VICTORY_RUSH=1`): the scenario as the input side sees it.
pub enum Phase {
    /// Installed, not begun: the world is not shown yet. The input is the player's.
    Waiting,
    /// It drives: its pad, and whether the counted part runs.
    Running(Pad, bool),
    /// Over, as it should be.
    Complete,
    /// Over, with an error (a line says which).
    Failed,
}

/// mac: [`Phase`], `None` unless the whole scenario is installed (`VICTORY_RUSH=1`).
pub fn phase() -> Option<Phase> {
    if MODE.load(Ordering::Acquire) != MODE_FULL {
        return None;
    }
    Some(match STATUS.load(Ordering::Acquire) {
        WAITING => Phase::Waiting,
        // (A stop asked for: failed for the input side at once; the tick lets go at its next turn.)
        ACTIVE | MEASURING if STOP.load(Ordering::Acquire) => Phase::Failed,
        s @ (ACTIVE | MEASURING) => Phase::Running(rush_hour::driver_pad().unwrap_or_default(), s == MEASURING),
        COMPLETE => Phase::Complete,
        _ => Phase::Failed,
    })
}

/// mac: asks a running scenario to stop (the input side's time limit): the
/// next tick on the title's script thread lets go of what the run holds
/// (as an error of the run does) and the scenario is failed, for `why`.
pub fn stop(why: &str) {
    failed(why);
    STOP.store(true, Ordering::Release);
}

/// mac: what the whole scenario waits for before it begins, for the input
/// side's line "rush: waiting: …" ([`wait`]); `None` unless it is installed
/// (`VICTORY_RUSH=1`) and has not begun.
pub fn waiting() -> Option<wait::Waiting> {
    (MODE.load(Ordering::Acquire) == MODE_FULL && STATUS.load(Ordering::Acquire) == WAITING).then(wait::report)
}

/// mac: the input side gives up a scenario that has not begun (the limit on
/// the wait, [`wait::LIMIT`]): it is failed, for `why`, and the tick does
/// nothing from then on (nothing is prepared before the scenario begins, so
/// there is nothing to let go). `false`: it began meanwhile, and goes on.
pub fn give_up(why: &str) -> bool {
    let gave = STATUS.compare_exchange(WAITING, FAILED, Ordering::AcqRel, Ordering::Acquire).is_ok();
    if gave {
        failed(why);
    }
    gave
}

/// mac: why the scenario failed (the first reason said), kept for the last
/// line before the process ends: a failed scenario is not a crash, and must
/// not look like one.
static FAILURE: Mutex<Option<String>> = Mutex::new(None);

fn failed(why: &str) {
    let mut first = FAILURE.lock().unwrap_or_else(|e| e.into_inner());
    if first.is_none() {
        *first = Some(why.to_owned());
    }
}

/// mac: why the scenario failed; `None` while it has not.
pub fn failure() -> Option<String> {
    FAILURE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// mac: the mode the switch's value asks for: `None` when it asks for
/// nothing (unset, empty, `0`), `Err` with the value when it is not a mode.
pub fn wanted(value: Option<&str>) -> Option<Result<Mode, String>> {
    match value.map(str::trim) {
        None | Some("" | "0") => None,
        Some("check") => Some(Ok(Mode::Check)),
        Some("scene") => Some(Ok(Mode::Scene)),
        Some("1") => Some(Ok(Mode::Full)),
        Some(other) => Some(Err(other.to_owned())),
    }
}

/// mac: the switch at the title's start, after every other patch of the
/// image: the line to print, `None` when the switch asks for nothing.
/// `build`: the BLAKE3 of the image's file; `data_dir`: the data folder
/// (`VICTORY_DATA_DIR`).
///
/// # Safety
/// The image is mapped at `base` with the layout `info` gives, and no title
/// thread has run.
pub unsafe fn at_start(
    value: Option<&str>,
    build: &str,
    base: usize,
    info: &victory_pe::ImageInfo,
    data_dir: &std::path::Path,
) -> Option<String> {
    let mode = match wanted(value)? {
        Ok(mode) => mode,
        Err(other) => return Some(format!("{SWITCH}={other}: unknown (check, scene, 1): off")),
    };
    if build != KNOWN {
        return Some(format!("{SWITCH}: not applied: its addresses are of another build of the title"));
    }
    // mac (`VICTORY_RUSH_CLOCK`): a value that is not a clock stops the
    // scenario before anything is installed (a run by a clock nobody asked
    // for is worse than no run).
    let clock = match clock::wanted(std::env::var(clock::SWITCH).ok().as_deref()) {
        Ok(kind) => kind,
        Err(other) => {
            return Some(format!(
                "{SWITCH}: off: {}={other}: unknown (wall, game); the game runs as without the switch",
                clock::SWITCH
            ));
        }
    };
    if mode != Mode::Check && !data_dir.join(COPY_MARK).is_file() {
        return Some(format!(
            "{SWITCH}: off: the data folder {} has no {COPY_MARK}: a scenario run changes the world the save keeps, and runs only on a copy of the data folder made for it; the game runs as without the switch",
            data_dir.display()
        ));
    }
    // SAFETY: the caller's promise.
    Some(match unsafe { install(base, info) } {
        Ok(handlers) => {
            MODE.store(
                match mode {
                    Mode::Check => MODE_CHECK,
                    Mode::Scene => MODE_SCENE,
                    Mode::Full => MODE_FULL,
                },
                Ordering::Release,
            );
            match mode {
                Mode::Check => format!(
                    "{SWITCH}=check: {handlers} script handlers verified, the interpreter's entry hooked; the tick says \"rush: ready\" once and calls nothing of the title's"
                ),
                Mode::Scene => format!(
                    "{SWITCH}=scene: {handlers} script handlers verified, the interpreter's entry hooked; the clock ({:02}:{:02}), the weather ({BENCHMARK_WEATHER}) and the traffic's density are set once the world is shown; nothing else is touched",
                    BENCHMARK_CLOCK.0, BENCHMARK_CLOCK.1
                ),
                Mode::Full => format!(
                    "{SWITCH}=1: {handlers} script handlers verified, the interpreter's entry hooked; the scenario begins once the world has been shown for 3 s (while it waits, \"rush: waiting: …\" every {} s; {} s after the interpreter's first pass it is given up: \"rush: failed did not arm: …\"); its clock: {}",
                    wait::EVERY.as_secs(),
                    wait::LIMIT.as_secs(),
                    match clock {
                        clock::Kind::Wall => format!("the wall clock ({} unset or wall: as the source)", clock::SWITCH),
                        clock::Kind::Game => format!("the title's game timer ({}=game)", clock::SWITCH),
                    }
                ),
            }
        }
        Err(why) => format!("{SWITCH}: not applied: {why:#}"),
    })
}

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
    /// mac (`scene`): the clock and the weather have been set.
    scene_set: bool,
    /// mac: the counted part's lines said (1: its begin, 2: its end too).
    marks: u8,
    /// mac: both clocks at the counted part's begin, for its end's line.
    counted_from: Option<clock::Reading>,
    /// mac (`VICTORY_RUSH_SETTLE`): the extra wait's line is said.
    settling: bool,
    /// mac: the line of the camera set at the place is said.
    camera_said: bool,
    /// mac: the start's hour, weather and rain are set at the place.
    world_set: bool,
}

/// mac (`VICTORY_RUSH_SETTLE=<seconds>`, 0 to 120; unset: 0, as the source):
/// how much longer the scenario stays at the start, after the title's own
/// signs of a loaded place have held for the source's 3 s, before it
/// prepares anything (the clock, the car). The source waits for the
/// collision around the player and for the screen, not for the models and
/// textures of the place; here the world after a teleport loads slowly, and
/// a run of 22 December began among buildings without their textures. It
/// comes before the warm-up, so the counted part's schedule does not move;
/// the limit on the whole wait (120 s) is longer by as much, and so is the
/// input side's limit on the whole scenario.
pub fn settle() -> Duration {
    static SECONDS: OnceLock<u64> = OnceLock::new();
    Duration::from_secs(*SECONDS.get_or_init(|| {
        let asked = std::env::var("VICTORY_RUSH_SETTLE").ok().and_then(|v| v.trim().parse::<u64>().ok());
        let seconds = asked.map_or(0, |s| s.min(120));
        if seconds != 0 {
            tracing::info!(seconds, "VICTORY_RUSH_SETTLE: the scenario waits this much longer at the start before it prepares");
        }
        seconds
    }))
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

/// mac: gives the number of script handlers verified ([`at_start`] is the way in).
///
/// # Safety
/// The image is mapped with the supplied layout and no title thread has run.
unsafe fn install(base: usize, info: &victory_pe::ImageInfo) -> Result<usize> {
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
    // mac (`VICTORY_RUSH_CLOCK`): the title's game timer is read only where
    // the frame's caller hands that very address to the timer update; with
    // `game` asked for and other bytes there, nothing is installed.
    let (site, expected) = clock::GAME_TIMER_SITE;
    let timer = site >= start
        && text.get(site - start..site - start + expected.len()) == Some(&expected[..])
        && size >= clock::GAME_TIMER + 4;
    ensure!(
        timer || clock::kind() == clock::Kind::Wall,
        "unexpected bytes where the frame updates the game timer ({}=game)",
        clock::SWITCH
    );
    clock::found(timer);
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
    Ok(native::TABLE.len())
}

unsafe extern "C" fn tick(regs: *mut crate::callhook::Regs) {
    // mac (`check`): the same way in, up to the outer entry on the script
    // thread; there one line, once, and nothing of the title's is called.
    let mode = MODE.load(Ordering::Acquire);
    let (checking, scene) = (mode == MODE_CHECK, mode == MODE_SCENE);
    // mac (`1`): while it waits the tick looks whether the scenario may begin
    // (the source's input side armed it), and a stop asked for is done here.
    let status = STATUS.load(Ordering::Acquire);
    if checking {
        if CHECK_SAID.load(Ordering::Acquire) {
            return;
        }
    } else if !scene && !(mode == MODE_FULL && matches!(status, WAITING | ACTIVE | MEASURING)) {
        return;
    }
    let Some(hook) = HOOK.get() else { return };
    // mac: while the whole scenario waits to begin, where a pass ends before
    // the readiness check is counted for the line "rush: waiting" ([`wait`]).
    let waiting = mode == MODE_FULL && status == WAITING;
    let out = move |which: wait::Out, frame: u32| {
        if waiting {
            wait::out(which, frame);
        }
    };
    // SAFETY: checked title frame counter. Most interpreter entries have
    // nothing left to do. Avoid touching TLS and the mutex on this path.
    let frame = unsafe { ((hook.base + FRAME_NUMBER) as *const u32).read_volatile() };
    if hook.completed_frame.load(Ordering::Relaxed) == frame {
        out(wait::Out::SameFrame, frame);
        return;
    }
    // Nested calls must never run the controller or wait for an in-flight tick.
    let Ok(mut state) = hook.state.try_lock() else {
        out(wait::Out::InFlight, frame);
        return;
    };
    static FIRST: std::sync::Once = std::sync::Once::new();
    let block = title_block();
    FIRST.call_once(|| {
        wait::active();
        tracing::info!(frame, tls = block.is_some(), "Rush Hour interpreter active")
    });
    let Some(tls) = block else {
        out(wait::Out::NoBlock, frame);
        return;
    };
    // SAFETY: callhook passes its own register frame. Only the verified
    // interpreter's outer entry with matching TLS owns the VM and player.
    let (thread, playing) = unsafe {
        let thread = (*regs).rcx as usize;
        // mac: the source's one condition, taken apart in its own order (the
        // same reads, each only after the ones before it held), so that the
        // way out can be named.
        let not_it = if thread == 0 {
            Some(wait::Out::NoThread)
        } else if ((tls + 0xf48) as *const u8).read() == 0 {
            Some(wait::Out::Flag)
        } else if ((tls + TLS_SCRIPT_THREAD) as *const usize).read() != thread {
            Some(wait::Out::NotOurs)
        } else if ((thread + 0x60) as *const u32).read() != 1 {
            Some(wait::Out::NotOne)
        } else if ((thread + 8) as *const usize).read() == 0 {
            Some(wait::Out::NoWord)
        } else {
            None
        };
        if let Some(which) = not_it {
            out(which, frame);
            return;
        }
        (
            thread,
            ((hook.base + PLAYER_PED) as *const usize).read_volatile() != 0,
        )
    };
    if checking {
        if !CHECK_SAID.swap(true, Ordering::AcqRel) {
            // (With `VICTORY_TLS_DIRECT` the title reads its block through a
            // key: the block the array gives must be that one.)
            let direct = crate::tls::direct_block_now();
            tracing::info!(
                frame,
                playing,
                tls_block = format_args!("{tls:#x}"),
                by_the_key = ?direct.map(|b| format!("{b:#x}")),
                same_block = direct.is_none_or(|b| b == tls),
                "rush: ready (VICTORY_RUSH=check: the outer entry of the interpreter on the title's script thread; nothing is called)"
            );
        }
        return;
    }
    let n = Natives(hook, thread);
    if scene {
        // mac (`scene`): the clock, the weather and the traffic alone; our
        // code's panic ends it (the hook stays, an empty pass).
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| state.scene(&n, frame, playing)));
        if done.is_err() {
            tracing::error!("rush: scene: our code panicked; nothing more is set");
            MODE.store(0, Ordering::Release);
        }
        hook.completed_frame.store(frame, Ordering::Relaxed);
        return;
    }
    if status == WAITING {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| state.may_begin(&n, frame, playing))) {
            Ok(Ok(true)) => {
                if arm() {
                    tracing::info!(frame, "rush: armed (the world has been shown for 3 s, the gameplay camera drawing, the player on foot)");
                }
            }
            Ok(Ok(false)) => {}
            Ok(Err(reason)) => {
                tracing::error!("rush: failed {reason}");
                failed(&reason);
                STATUS.store(FAILED, Ordering::Release);
            }
            Err(_) => {
                tracing::error!("rush: failed: our code panicked before the scenario began");
                failed("our code panicked before the scenario began");
                STATUS.store(FAILED, Ordering::Release);
            }
        }
        hook.completed_frame.store(frame, Ordering::Relaxed);
        return;
    }
    if STOP.load(Ordering::Acquire) {
        // (Looked at before the run's own turn, which writes the status.
        // What an error of the run does: the run lets go, on this thread.)
        let let_go = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if playing && let Some(run) = &mut state.run {
                run.release(&n);
            }
        }));
        tracing::error!(let_go = let_go.is_ok(), "rush: failed: stopped from the input side");
        failed("stopped from the input side");
        STATUS.store(FAILED, Ordering::Release);
        return;
    }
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
        Ok(Err(reason)) => {
            tracing::error!("Rush Hour interrupted: {reason}");
            tracing::error!(frame, "rush: failed {reason}");
            failed(&reason);
        }
        Err(_) => {
            tracing::error!("Rush Hour controller panicked");
            tracing::error!(frame, "rush: failed our code panicked");
            failed("our code panicked");
        }
    }
    STATUS.store(FAILED, Ordering::Release);
}

/// mac: the line at the counted part's end. As before, "rush: measuring end
/// frame=N"; after it, how long the counted part was by each clock
/// (`wall_s`, `game_s`: with `VICTORY_RUSH_CLOCK=game` it is 150 s of the
/// game's and longer by the wall clock, so windows of runs by different
/// clocks are not to be compared second for second), and `held_s`: how long
/// the schedule waited for the boarding inside it (the game's clock alone;
/// both lengths hold it, the scenario's 150 s do not).
fn say_end(frame: u32, from: Option<clock::Reading>, to: Option<clock::Reading>) {
    let (wall_s, game_s, held_s) = match (from, to) {
        (Some(from), Some(to)) => {
            (Some(to.wall - from.wall), to.game.zip(from.game).map(|(to, from)| to - from), Some(to.held - from.held))
        }
        _ => (None, None, None),
    };
    tracing::info!(wall_s, game_s, held_s, "rush: measuring end frame={frame}");
}

impl State {
    /// mac (`VICTORY_RUSH=scene`): once the player is there and the world
    /// has been shown for 3 s (as a run waits before it prepares), the clock
    /// and the weather of a run, once; from then on the densities of a run,
    /// every frame (the title takes them for one frame). No teleport, no
    /// vehicle, no weapon, no wanted level, no pad: the player drives.
    fn scene(&mut self, n: &Natives<'_>, frame: u32, playing: bool) {
        if self.frame.replace(frame) == Some(frame) || !playing {
            return;
        }
        if !self.scene_set {
            // (The source's own order of asking, `downtown::scene_wait`: the
            // loading screen and the transitions first, the collision around
            // the player only once the world is shown: nothing is asked of
            // the player's surroundings under a loading screen.)
            if downtown::scene_wait(n).is_some() {
                self.stable = None;
                return;
            }
            if self.stable.get_or_insert(Instant::now()).elapsed() < Duration::from_secs(3) {
                return;
            }
            n.set_clock(BENCHMARK_CLOCK.0, BENCHMARK_CLOCK.1);
            n.set_weather(downtown::joaat(BENCHMARK_WEATHER.as_bytes()));
            self.scene_set = true;
            tracing::info!(
                frame,
                "rush: scene set: clock {:02}:{:02}, weather {BENCHMARK_WEATHER}; from here on every frame the densities of a run (vehicles 0.38, the others 1); the rain is not touched (a run wets the streets, the scene alone leaves them dry: not to compare the two)",
                BENCHMARK_CLOCK.0,
                BENCHMARK_CLOCK.1
            );
        }
        rush_hour::traffic(n);
    }

    /// mac (`VICTORY_RUSH=1`): whether the scenario may begin (what the
    /// source's input side asked before it armed the script, by the title's
    /// own functions here): the player is there, the collision around is
    /// loaded and the world has been on the screen with the gameplay camera
    /// drawing (no loading screen, cutscene, character switch or fade) for
    /// 3 s in a row. Once a frame.
    ///
    /// The scenario starts on foot. The source's input side pressed the
    /// button that leaves a vehicle where the save began in one, knowing it
    /// from hooks of its own in the vehicles' code, which are not here: a
    /// save in a vehicle is an error, said at once (the teleport is not asked
    /// for in a state the scenario does not expect). The same call, with the
    /// same arguments, as the run itself makes (`rush_hour`).
    fn may_begin(&mut self, n: &Natives<'_>, frame: u32, playing: bool) -> Result<bool, String> {
        if self.frame.replace(frame) == Some(frame) {
            return Ok(false);
        }
        // (The source's own order of asking, `downtown::scene_wait`: see `scene`.)
        // mac: what is lacking is left for the line "rush: waiting" ([`wait`]).
        let lacking = if playing { downtown::scene_wait(n) } else { Some("the player's ped (the title has none yet)") };
        wait::checked(frame, lacking, self.stable);
        if lacking.is_some() {
            self.stable = None;
            return Ok(false);
        }
        if self.stable.get_or_insert(Instant::now()).elapsed() < Duration::from_secs(3) {
            return Ok(false);
        }
        let [a, b] = n.player();
        let vehicle = n.call(Native::GetVehiclePedIsUsing, &mut cells(&[a, b, 0]), 3, 2);
        if [vehicle.0[0], vehicle.0[1]] != [0, 0] {
            return Err("the seed save is in a vehicle (the scenario starts on foot)".into());
        }
        self.stable = None;
        self.frame = None;
        Ok(true)
    }

    fn update(&mut self, n: &Natives<'_>, frame: u32, playing: bool) -> Result<(), String> {
        let first = self.frame.replace(frame) != Some(frame);
        if let Some(run) = &mut self.run {
            if first {
                match run.tick(n, playing) {
                    Ok(rush_hour::Step::Started) => {
                        tracing::info!("Rush Hour warmup started");
                        // mac: the lines a reader cuts the run's windows by.
                        tracing::info!(frame, "rush: warmup started");
                    }
                    Ok(rush_hour::Step::Playing(t)) if t >= WARMUP + DURATION + COOLDOWN => {
                        if self.marks < 2 {
                            self.marks = 2;
                            say_end(frame, self.counted_from, run.clocks());
                        }
                        run.release(n);
                        STATUS.store(COMPLETE, Ordering::Release);
                        tracing::info!(frame, "rush: complete");
                        return Ok(());
                    }
                    Ok(rush_hour::Step::Playing(t)) if t >= WARMUP => {
                        STATUS.store(MEASURING, Ordering::Release);
                        if self.marks == 0 {
                            self.marks = 1;
                            self.counted_from = run.clocks();
                            tracing::info!("rush: measuring begin frame={frame}");
                        }
                        if self.marks == 1 && t >= WARMUP + DURATION {
                            self.marks = 2;
                            say_end(frame, self.counted_from, run.clocks());
                        }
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
        if self.started.get_or_insert(now).elapsed() > Duration::from_secs(120) + settle() {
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
                // mac: the camera is the scenario's own at its start (behind
                // the player: `rush_hour::start_camera`) from the arrival on,
                // every frame, not only once the scenario prepares. While the
                // place loaded and through the wait of `VICTORY_RUSH_SETTLE`
                // it looked where the save or the teleport had left it, and
                // turned behind the player only some 10 s before the counted
                // part: the frame got slower at that turn (runs of 22
                // December: 22.2 fps and 44.5 ms of GPU before it, 17.5 and
                // 50.2 after), so the place was loaded for another view than
                // the one the count begins with. The player is where the
                // teleport put him, heading as it set him (its line says so).
                rush_hour::start_camera(n);
                // mac: and the hour, the weather and the rain of the scenario's
                // start are set here, once, at the arrival, not only when the
                // scenario prepares: the title changed the time of day at the
                // very start of the test and the first scene's frames were
                // slower for it (the owner, 22 December: set at the arrival
                // only, once, and not again before the test). The title's
                // clock goes on through the wait, and the scenario has no
                // native that reads it or stops it: so the hour is set earlier
                // by what the clock is taken to pass from here to the count
                // (`rush_hour::hour_at_arrival`), to show the scenario's hour
                // about when the count begins. The clock's rate is an
                // assumption, and the line says so.
                if !self.world_set {
                    self.world_set = true;
                    let ahead = rush_hour::ARRIVAL_TO_COUNT + settle().as_secs_f32();
                    let (hour, minute) = rush_hour::start_world(n, ahead);
                    tracing::info!(
                        frame,
                        hour,
                        minute,
                        "rush: the hour, the weather and the rain of the scenario's start are set here, at the arrival, once: the clock to \
                         {hour:02}:{minute:02}, to show {:02}:{:02} about when the count begins, {ahead:.0} s from here (an assumption: a minute \
                         of the title's clock lasts {} s; the title's clock cannot be read from here)",
                        BENCHMARK_CLOCK.0,
                        BENCHMARK_CLOCK.1,
                        rush_hour::SECONDS_A_GAME_MINUTE
                    );
                }
                if !self.camera_said {
                    self.camera_said = true;
                    let heading = n.player_heading();
                    let from_start = (p[0] - target[0]).hypot(p[1] - target[1]);
                    tracing::info!(
                        frame,
                        player = ?p,
                        from_start,
                        heading,
                        camera = ?rendered_camera(n).map(|camera| camera[3]),
                        "rush: the camera is set to the scenario's start (behind the player) from here on, every frame until the scenario prepares"
                    );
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
                } else if self.stable.get_or_insert(now).elapsed() >= Duration::from_secs(3) + settle() {
                    self.run = Some(Box::new(rush_hour::Run::prepare(n)));
                    self.seeking_script = true;
                } else if !self.settling && !settle().is_zero() && self.stable.is_some_and(|s| s.elapsed() >= Duration::from_secs(3)) {
                    self.settling = true;
                    tracing::info!(
                        frame,
                        "rush: arrived and shown; {} s more for the place to load before anything is prepared (VICTORY_RUSH_SETTLE)",
                        settle().as_secs()
                    );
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
