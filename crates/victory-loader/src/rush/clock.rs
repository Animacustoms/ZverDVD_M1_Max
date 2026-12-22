// SPDX-License-Identifier: GPL-3.0-or-later
//! mac: the clock the scenario's schedule goes by (`VICTORY_RUSH_CLOCK`).
//!
//! The source's schedule goes by the wall clock: so many seconds after the
//! start the pad is this, the car is to be there. That is right where the
//! title's own time is the wall clock's, as on the machine the scenario was
//! written on. The title advances its game timer by `min(real, 1/15 s)` a
//! frame (`time_step`): at our frame rates, with frames longer than 66.7 ms
//! among them, the game's time falls behind the wall clock (about 0.9 of it
//! in the runs of 22 December) and stands still where the title holds the
//! game. The player and the car move by the game's time and the schedule by
//! the wall clock, so the car is behind the schedule a little more every
//! second: the run of 22 December that got into the car was stopped at 41 s
//! as "diverged" after the title had held the car still for about 2 s.
//!
//! - unset, `wall`: the source's clock. Nothing changes.
//! - `game`: the scenario's seconds are the title's game timer's, read from
//!   the title itself: the whole schedule, the time step the pad's filters
//!   and the driver get, and the marks of the counted part ("rush: measuring
//!   begin/end"), which is then 150 s of the game's time and longer by the
//!   wall clock. The waits before the count (for the world, the car, the
//!   camera) stay by the wall clock, and so do the limits on them. Not tried
//!   in the game yet.
//!
//! The game timer is the title's own, so the step limit in effect
//! (`VICTORY_TIME_STEP_MAX`), the time scale and a pause are in it already;
//! nothing of them is repeated here.
//!
//! Which timer: the frame's timer update (the caller around +0x2226600,
//! `time_step`) advances nine timers. The one at [`GAME_TIMER`] is clamped
//! (r9b = 1), takes the time scale the caller works out from seven of the
//! title's, and is not advanced at all in the state the branch at
//! +0x2226735 tests for (two bytes of the title's and one call: read here
//! as "paused", not proved); the caller's end copies its step and its time,
//! as seconds, into other words of the title's data. Its time word is
//! loaded at 5,887 places of the title's code (plain `mov r32, [rip + …]`
//! loads counted), the next most read timer's at 407: it is the timer the
//! title goes by. That the player's movement and the scripts go by it is
//! read from this, not proved: the once-a-second line gives both clocks, so
//! a run shows it.
//! A timer's fields, as the update (+0x2226040) writes them: +0 the time in
//! ms (u32), +4 the count of updates, +8 the time before the last update,
//! +0xc the last step in seconds (f32), +0x10 the same in ms, +0x14 one
//! over it, +0x18 the part of a ms carried over. Only the word at +0 is
//! read, on the script thread, once a tick.
//!
//! Only offsets and short byte patterns of the build are stored here
//! (docs/asset-policy.md).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// The switch.
pub const SWITCH: &str = "VICTORY_RUSH_CLOCK";

/// The title's game timer (its time in ms is the first word).
pub(crate) const GAME_TIMER: usize = 0x0abb_ef40;
/// The instruction that hands that timer to the timer update, in the
/// frame's caller: `lea rcx, [rip + 0x89987f8]`. Compared before the timer
/// is trusted.
pub(crate) const GAME_TIMER_SITE: (usize, [u8; 7]) = (0x0222_6741, [0x48, 0x8d, 0x0d, 0xf8, 0x87, 0x99, 0x08]);

/// Whether the bytes at [`GAME_TIMER_SITE`] were as expected ([`super::install`]).
static GAME_TIMER_FOUND: AtomicBool = AtomicBool::new(false);

pub(super) fn found(yes: bool) {
    GAME_TIMER_FOUND.store(yes, Ordering::Release);
}

/// What the scenario's seconds are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The wall clock, as the source.
    Wall,
    /// The title's game timer.
    Game,
}

/// The clock the switch's value asks for; `Err` with the value when it is
/// not one.
pub fn wanted(value: Option<&str>) -> Result<Kind, String> {
    match value.map(str::trim) {
        None | Some("" | "wall") => Ok(Kind::Wall),
        Some("game") => Ok(Kind::Game),
        Some(other) => Err(other.to_owned()),
    }
}

/// The clock asked for by the environment (a value that is not a clock:
/// the wall clock here; [`super::at_start`] refuses the scenario for it).
pub fn kind() -> Kind {
    static KIND: std::sync::OnceLock<Kind> = std::sync::OnceLock::new();
    *KIND.get_or_init(|| wanted(std::env::var(SWITCH).ok().as_deref()).unwrap_or(Kind::Wall))
}

/// Seconds from `start` to `now` on a timer of ms that wraps.
fn seconds(start: u32, now: u32) -> f32 {
    now.wrapping_sub(start) as f32 / 1000.
}

/// The scenario's clock, from the moment the run is ready ("Rush hour ready").
#[derive(Clone, Copy)]
pub(super) struct Clock {
    kind: Kind,
    wall: Instant,
    /// Where the title's game timer is, and its time at the start (ms);
    /// `None` where the timer was not found (then only the wall clock).
    game: Option<(usize, u32)>,
    /// How long the schedule was held in all (s): with the game's clock the
    /// scenario's seconds are the timer's less this ([`Clock::hold`]).
    held: f32,
}

/// Both clocks at a tick, in seconds from the start.
#[derive(Clone, Copy)]
pub(super) struct Reading {
    /// The scenario's seconds: by the clock asked for (with the game's, less
    /// what the schedule was held).
    pub(super) elapsed: f32,
    pub(super) wall: f32,
    pub(super) game: Option<f32>,
    /// What the schedule was held so far (s).
    pub(super) held: f32,
}

impl Clock {
    /// `base`: the title's image.
    pub(super) fn start(base: usize) -> Self {
        let at = base + GAME_TIMER;
        // SAFETY: a word of the title's data, inside the image whose build
        // and whose bytes at the timer's update were checked at the start.
        let game = GAME_TIMER_FOUND.load(Ordering::Acquire).then(|| (at, unsafe { (at as *const u32).read_volatile() }));
        Self { kind: kind(), wall: Instant::now(), game, held: 0. }
    }

    /// Whether the scenario's seconds are the title's game timer's.
    pub(super) fn by_the_game(&self) -> bool {
        self.kind == Kind::Game && self.game.is_some()
    }

    /// Holds the schedule for `seconds` more (the game's clock alone): the
    /// scenario's seconds fall that much behind the timer from here on.
    pub(super) fn hold(&mut self, seconds: f32) {
        if self.by_the_game() {
            self.held += seconds.max(0.);
        }
    }

    pub(super) fn read(&self) -> Reading {
        let wall = self.wall.elapsed().as_secs_f32();
        // SAFETY: as in `start`.
        let game = self.game.map(|(at, start)| seconds(start, unsafe { (at as *const u32).read_volatile() }));
        Reading {
            // (`game` without the timer does not come to here: the scenario is not installed then.)
            elapsed: match (self.kind, game) {
                (Kind::Game, Some(game)) => game - self.held,
                _ => wall,
            },
            wall,
            game,
            held: self.held,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_names_a_clock() {
        assert_eq!(wanted(None), Ok(Kind::Wall));
        assert_eq!(wanted(Some("")), Ok(Kind::Wall));
        assert_eq!(wanted(Some(" wall ")), Ok(Kind::Wall));
        assert_eq!(wanted(Some("game")), Ok(Kind::Game));
        assert_eq!(wanted(Some("1")), Err("1".to_owned()));
        assert_eq!(wanted(Some("Game")), Err("Game".to_owned()));
    }

    #[test]
    fn the_site_names_the_timer() {
        // `lea rcx, [rip + disp32]`: the displacement counts from the instruction's end.
        let (at, bytes) = GAME_TIMER_SITE;
        assert_eq!(bytes[..3], [0x48, 0x8d, 0x0d]);
        let disp = u32::from_le_bytes(bytes[3..].try_into().unwrap()) as usize;
        assert_eq!(at + bytes.len() + disp, GAME_TIMER);
    }

    #[test]
    fn seconds_of_a_timer_that_wraps() {
        assert_eq!(seconds(1_000, 1_000), 0.);
        assert_eq!(seconds(1_000, 2_500), 1.5);
        assert_eq!(seconds(u32::MAX - 499, 500), 1.);
    }

    #[test]
    fn the_scenario_goes_by_the_clock_asked_for() {
        // A timer of our own stands in for the title's: 12.5 s of the game.
        let mut timer: u32 = 40_000;
        let at = &raw mut timer as usize;
        let game = Clock { kind: Kind::Game, wall: Instant::now(), game: Some((at, 40_000)), held: 0. };
        let mut wall = Clock { kind: Kind::Wall, ..game };
        let none = Clock { kind: Kind::Game, game: None, ..game };
        // SAFETY: our own word, alive to the end of the test.
        unsafe { (at as *mut u32).write_volatile(52_500) };
        let (g, w, n) = (game.read(), wall.read(), none.read());
        assert_eq!((g.elapsed, g.game), (12.5, Some(12.5)));
        assert!(g.wall < 5.);
        assert_eq!(w.game, Some(12.5));
        assert_eq!(w.elapsed, w.wall);
        assert_eq!((n.elapsed, n.game), (n.wall, None));
        // A hold: the scenario's seconds fall behind the game timer by it;
        // the timer's own reading stays; the wall clock is not held.
        let mut held = game;
        held.hold(1.5);
        held.hold(-3.);
        let h = held.read();
        assert_eq!((h.elapsed, h.game, h.held), (11., Some(12.5), 1.5));
        wall.hold(2.);
        assert_eq!((wall.read().held, wall.by_the_game(), held.by_the_game()), (0., false, true));
    }
}
