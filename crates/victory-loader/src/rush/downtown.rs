// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright the PengVIn contributors.
//! Adapted from PengVIn's pengvin-loader/src/route/downtown.rs and
//! script_hook.rs (786830e). Only the Rush Hour scene and vehicle tasks.

use super::world::{World, cells, vector};
use super::{Native, Natives, read, title_block};
use std::time::{Duration, Instant};

const PIN: usize = 0x381_A110;
const UNPIN: usize = 0x205_D410;
const VEHICLE_TASK: u64 = 0xB160_382E_3F59_FF92;
const SPAWN_WAIT: Duration = Duration::from_secs(30);

/// Both helpers must be checked against the image before installing the hook.
pub(super) const HELPERS: [(usize, [u8; 13]); 2] = [
    (
        PIN,
        [
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x38,
        ],
    ),
    (
        UNPIN,
        [
            0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x28,
        ],
    ),
];

#[derive(Debug)]
pub(super) struct RouteError(String);
impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
pub(super) type Step<T> = Result<T, RouteError>;

pub(super) struct Entity(pub(super) [u64; 2]);

pub(super) const fn joaat(name: &[u8]) -> u32 {
    let mut h = 0u32;
    let mut i = 0;
    while i < name.len() {
        h = h.wrapping_add(name[i].to_ascii_lowercase() as u32);
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
        i += 1;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

fn flag(n: &Natives<'_>, native: Native) -> bool {
    n.call(native, &mut cells(&[]), 0, 1).0[0] & 0xff != 0
}

pub(super) fn visible(n: &Natives<'_>, gameplay: bool) -> bool {
    !flag(n, Native::GetIsLoadingScreenActive)
        && !flag(n, Native::IsCutscenePlaying)
        && !flag(n, Native::IsPlayerSwitchInProgress)
        && flag(n, Native::IsScreenFadedIn)
        && (!gameplay || flag(n, Native::IsGameplayCamRendering))
}

pub(super) fn scene_wait(n: &Natives<'_>) -> Option<&'static str> {
    if n.player() == [0, 0] {
        Some("the player")
    } else if flag(n, Native::GetIsLoadingScreenActive) || flag(n, Native::IsLoadSceneActive) {
        Some("the world to load")
    } else if flag(n, Native::IsPlayerSwitchInProgress) || flag(n, Native::IsCutscenePlaying) {
        Some("the transition to finish")
    } else if !flag(n, Native::IsScreenFadedIn) {
        Some("the screen to fade in")
    } else if !n.collision_loaded() {
        Some("collision around the player")
    } else if !flag(n, Native::IsGameplayCamRendering) {
        Some("the gameplay camera")
    } else {
        None
    }
}

fn read64(at: u64) -> Option<u64> {
    let mut bytes = [0; 8];
    read(at, &mut bytes).then(|| u64::from_le_bytes(bytes))
}

fn read32(at: u64) -> Option<u32> {
    let mut bytes = [0; 4];
    read(at, &mut bytes).then(|| u32::from_le_bytes(bytes))
}

/// The title's live VM frame. At +3de23a8h the frame builder writes the
/// current frame into thread+48h; +3de23c5h stores its program at frame+8h.
/// These fields are populated before this hook at the outermost interpreter entry.
pub(super) fn current_program(n: &Natives<'_>) -> Step<u64> {
    let at = (n.script_thread() as u64).saturating_add(0x48);
    let frame = read64(at).ok_or_else(|| {
        RouteError(format!(
            "the thread's frame field at {at:#x} is not readable"
        ))
    })?;
    if frame == 0 {
        return Err(RouteError("the thread has no live VM frame".into()));
    }
    let at = frame.saturating_add(8);
    let program = read64(at).ok_or_else(|| {
        RouteError(format!(
            "the live VM frame's program field at {at:#x} is not readable"
        ))
    })?;
    if program == 0 {
        return Err(RouteError("the live VM frame has no script program".into()));
    }
    Ok(program)
}

/// The calling program's token for a task type: its type ranges are 24-byte
/// entries {module, ?, first token, end} at program +0x148 (count at
/// +0x144); a module's 136-byte type records are at [module + 0x30], the
/// type's hash at +0x10 of each.
pub(super) fn vehicle_task_token(program: u64) -> Step<u32> {
    find_token(program, VEHICLE_TASK)
}

fn find_token(program: u64, type_hash: u64) -> Step<u32> {
    let none = || {
        RouteError(format!(
            "no vehicle task type in script program {program:#x}"
        ))
    };
    let table = read64(program.saturating_add(0x148)).ok_or_else(none)?;
    let count = read32(program.saturating_add(0x144)).ok_or_else(none)?;
    let mut records = vec![0u8; 136 * 4096];
    for i in 0..count.min(64) {
        let entry = table.saturating_add(u64::from(i) * 24);
        let (Some(module), Some(first), Some(end)) = (
            read64(entry),
            read32(entry.saturating_add(16)),
            read32(entry.saturating_add(20)),
        ) else {
            continue;
        };
        let Some(recs) = read64(module.saturating_add(0x30)) else {
            continue;
        };
        let mut at = first;
        while at < end {
            let n = (end - at).min(4096);
            let buf = &mut records[..n as usize * 136];
            if !read(recs.saturating_add(u64::from(at - first) * 136), buf) {
                break;
            }
            if let Some(k) = buf
                .as_chunks::<136>()
                .0
                .iter()
                .position(|r| r[0x10..0x18] == type_hash.to_le_bytes())
            {
                return Ok(at + k as u32);
            }
            at += n;
        }
    }
    Err(none())
}

/// Where a strong handle points now (the GC moves objects): [block +
/// 0x1470] -> [+0x1610] + slot * [+0x161C], each slot `object | 1 << 56`.
fn resolve_strong(handle: u32) -> Option<u64> {
    let context = read64((title_block()? as u64).checked_add(0x1470)?)?;
    let slots = read64(context.checked_add(0x1610)?)?;
    let stride = read32(context.checked_add(0x161c)?)?;
    if slots == 0 || stride < 8 {
        return None;
    }
    let offset = u64::from((handle >> 4) & 0xff_ffff) * u64::from(stride);
    let v = read64(slots.checked_add(offset)?)?;
    Some(v & 0x00ff_ffff_ffff_ffff)
}

pub(super) struct Spawning {
    holder: Option<Box<[u64; 4]>>,
    since: Instant,
    /// mac: the 2 s spans of the wait said so far ([`Spawning::says_wait`]).
    said: u64,
}

impl Drop for Spawning {
    fn drop(&mut self) {
        // A task still running stays held. Releasing it corrupts the heap,
        // and the helper may still refer to the holder. Keep both alive
        // until this isolated benchmark process exits.
        if let Some(holder) = self.holder.take() {
            Box::leak(holder);
        }
    }
}

pub(super) fn spawn_vehicle(
    n: &Natives<'_>,
    model: u64,
    [x, y, z]: [f32; 3],
    heading: f32,
    token: u32,
) -> Step<Spawning> {
    // The 96-byte block as the title's own calls fill it: model at +0x00, no
    // setup (-1) at +0x1C, position at +0x20, heading at +0x30, flags
    // 0x10100 at +0x38, -1.0f at +0x54; then the cancel token (0) and the
    // type token.
    let p = vector([x, y, z]);
    let mut args = [0u64; 14];
    args[0] = model;
    args[3] = 0xffff_ffff << 32;
    args[4] = p[0];
    args[5] = p[1];
    args[6] = u64::from(heading.to_bits());
    args[7] = 0x10100;
    args[10] = 0xbf80_0000_0000_0000;
    args[13] = u64::from(token);
    let task = n
        .call(Native::CreateVehicle, &mut cells(&args), args.len(), 1)
        .0[0];
    let mut holder = Box::new([0u64; 4]);
    if !read(task, &mut [0u8; 0x40]) {
        return Err(RouteError("the vehicle create native gave no task".into()));
    }
    // SAFETY: checked helper, live task from the create native, and a holder of ours.
    let pin: extern "win64" fn(*mut u64, u64) =
        unsafe { std::mem::transmute(n.title_base() + PIN) };
    pin(holder.as_mut_ptr(), task);
    if holder[0] as u32 == 0 {
        return Err(RouteError(
            "the vehicle create task could not be held".into(),
        ));
    }
    Ok(Spawning {
        holder: Some(holder),
        since: Instant::now(),
        said: 0,
    })
}

impl Spawning {
    /// mac (the run w5 of 22 December: the second car was asked for and
    /// never made, and nothing said why): a line every 2 s a vehicle is
    /// waited for, with what the wait stands on: whether the asking script
    /// thread is the one that runs now (`same_thread`; the task is asked only
    /// on it), and the task's status byte (5 is done; "none" when the task's
    /// holder no longer leads to a task). The log alone; nothing waits for it.
    pub(super) fn says_wait(&mut self, same_thread: bool) {
        let span = self.since.elapsed().as_secs() / 2;
        if span <= self.said {
            return;
        }
        self.said = span;
        let mut q = [0u8; 64];
        let status = self
            .holder
            .as_ref()
            .and_then(|holder| resolve_strong(holder[0] as u32))
            .filter(|&at| read(at, &mut q))
            .map(|_| q[0x12]);
        tracing::info!(
            waited_s = self.since.elapsed().as_secs_f32(),
            limit_s = SPAWN_WAIT.as_secs(),
            same_thread,
            ?status,
            "Rush hour: creating car: still waited for (the task's status byte, 5 when done; asked only on the script thread that began it)"
        );
    }

    /// The vehicle, once made. Task layout: status byte +0x12 (5 done),
    /// +0x20 error (0 when none), +0x28 the entity reference.
    pub(super) fn poll(&mut self, n: &Natives<'_>) -> Step<Option<Entity>> {
        let mut q = [0u8; 64];
        let done = self
            .holder
            .as_ref()
            .and_then(|holder| resolve_strong(holder[0] as u32))
            .is_some_and(|at| read(at, &mut q) && q[0x12] == 5);
        if !done {
            if self.since.elapsed() > SPAWN_WAIT {
                return Err(RouteError(format!(
                    "the vehicle was not made in {} s",
                    SPAWN_WAIT.as_secs()
                )));
            }
            return Ok(None);
        }
        let Some(mut holder) = self.holder.take() else {
            return Err(RouteError("the vehicle create task lost its holder".into()));
        };
        // SAFETY: checked helper and live holder, and the task's status is done.
        let unpin: extern "win64" fn(*mut u64, u64) =
            unsafe { std::mem::transmute(n.title_base() + UNPIN) };
        unpin(holder.as_mut_ptr(), 0);
        if q[0x20..0x28] != [0; 8] {
            return Err(RouteError("the title refused the vehicle".into()));
        }
        let vehicle = Entity([
            u64::from_le_bytes(q[0x28..0x30].try_into().unwrap()),
            u64::from_le_bytes(q[0x30..0x38].try_into().unwrap()),
        ]);
        if vehicle.0 == [0, 0] {
            return Err(RouteError("the vehicle create gave none".into()));
        }
        Ok(Some(vehicle))
    }
}
