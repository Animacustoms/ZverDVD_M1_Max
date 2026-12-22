//! macOS port (`VICTORY_RUSH=1`, off by default): the scenario run's side of
//! the input. A child of `gameinput`.
//!
//! The scenario (`victory_loader::rush`, from vodka-macos ee7f16f) runs on
//! the title's script thread and leaves there, once a frame, the state of
//! the pad it wants. While it drives, that state is the title's first pad
//! and nothing else reaches the title: every host pad is dropped whole, the
//! keyboard's stand-in pad and the keyboard device get nothing, the mouse
//! and scripted keys are not mixed in (`State::poll` asks [`Rush::drive`]
//! in one place, before it forks to `poll_one_pad`: both ways of polling
//! pass it). A touch of a real pad or key would spoil the run: it is not
//! let through, but counted, and the line at the run's end says how many
//! polls saw one (a disturbance: such a run is a measurement of its own,
//! not one to compare). What counts as a touch is [`touched`], with a
//! threshold of its own: a stick that drifts at rest is none, whatever
//! `VICTORY_STICK_DEADZONE` is.
//!
//! Before the scenario begins and after it ends the input is the player's,
//! as without the switch. Without `VICTORY_RUSH=1` nothing here does
//! anything: one load a poll (`victory_loader::rush::phase`).
//!
//! What is not here, of the source's input side (its `benchmark.rs`): the
//! arming (the scenario arms itself on the script thread, by the title's own
//! functions), the press that leaves a vehicle (a save in a vehicle is an
//! error the scenario says), the buttons' rerouting by the title's pad
//! layout (the scenario's buttons go as they are: see below), the
//! render-size and aim requirements.
//!
//! The buttons. The scenario is written for the layout in which the jump is
//! `A`, the sprint the left stick's press and the crouch `B`: the source
//! calls it Standard, and its input side reroutes two buttons (`A` to `X`,
//! `X` to `B`, its `rush_buttons`) only where the title is on its other
//! layout, where `A` sprints and `X` jumps. Here the title is on Standard
//! (`gameinput`'s keyboard table: "the game's jump is A", "the game's
//! sprint is the left stick press"), so nothing is rerouted: the scenario's
//! `Pad` and our `PadState` are the same seven fields and the same bits.
//! In the first two whole runs (22 December 2026) the vault at the gate,
//! pressed as `A`, was a vault both times. (A rerouting was put in for one
//! commit that day, 61be5c97, on a wrong reading of the source's test, and
//! taken out before any run: with it `X` would have gone out at the gate.)
//! The title's layout is not read: on its other layout the scenario would
//! stop at the gate.
//!
//! The time limit, as theirs: 330 s from the scenario's first pad (660 s
//! with `VICTORY_RUSH_CLOCK=game`, where the scenario's seconds are the
//! game's and take longer by the wall clock); past it
//! the scenario is asked to stop (it lets go of what it holds on the script
//! thread) and the run is failed. With `VICTORY_RUSH_EXIT=1` (the launch
//! script sets it) the process ends 5 s after the scenario does, the way a
//! suspended title is ended (the compiled pipelines are kept first): the
//! scenario itself ends 2 s after its counted part, so the frame summaries,
//! one every 5 s, have 7 s to put the count's last window into the log.
//! A scenario that failed is not a crash, and the end must not look like
//! one: its reason is said once more, loud, in the log and on the console,
//! right before the process ends, and the process's exit code is 3 then
//! (0 after a scenario that ran to its end).

use super::PadState;
use victory_loader::rush::Phase;

/// The most a scenario may take, from its first pad (us).
const LIMIT: u64 = 330_000_000;
/// From the scenario's end to the process's, with `VICTORY_RUSH_EXIT=1` (us).
const EXIT_AFTER: u64 = 5_000_000;
/// The process's exit code after a scenario that failed (`VICTORY_RUSH_EXIT=1`).
const FAILED_EXIT: u32 = 3;

/// Whether a host pad shows a touch of the player's: a button, a trigger
/// past a tenth, or a stick past a quarter of its way (a stick at rest may
/// read a few hundredths off the middle).
pub(super) fn touched(pad: &PadState) -> bool {
    pad.buttons != 0
        || pad.left_trigger > 0.1
        || pad.right_trigger > 0.1
        || [pad.left_x, pad.left_y, pad.right_x, pad.right_y].iter().any(|axis| axis.abs() > 0.25)
}

/// The scenario as the input sees it; one in the input's state.
#[derive(Default)]
pub(super) struct Rush {
    /// When the scenario's first pad came (us), while it drives.
    began: Option<u64>,
    /// The scenario is over: its line is said.
    over: bool,
    /// Polls that saw real input while the scenario drove.
    real: u64,
    /// When the process is to end (`VICTORY_RUSH_EXIT=1`).
    exit_at: Option<u64>,
}

/// Whether `VICTORY_RUSH_EXIT=1` asks for the process to end with the scenario.
fn exit_wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_RUSH_EXIT").is_ok_and(|v| v.trim() == "1"))
}

impl Rush {
    /// The pad the title is to see at this poll instead of every real
    /// input, while the scenario drives; `None`: the real input, as
    /// without the switch. `real`: whether any host pad or key shows input
    /// at this poll.
    pub(super) fn drive(&mut self, now: u64, real: bool) -> Option<PadState> {
        if self.over {
            if self.exit_at.is_some_and(|at| now >= at) {
                self.exit_at = None;
                match victory_loader::rush::failure() {
                    Some(why) => {
                        let line = format!(
                            "rush: ==== THE SCENARIO FAILED (this is not a crash of the game): {why}. The process ends now because VICTORY_RUSH_EXIT=1 says so; exit code {FAILED_EXIT} ===="
                        );
                        tracing::error!("{line}");
                        eprintln!("{line}");
                        super::super::lifecycle::end_with(FAILED_EXIT);
                    }
                    None => {
                        tracing::info!("rush: the scenario ran to its end; the process ends (VICTORY_RUSH_EXIT=1)");
                        super::super::lifecycle::end_with(0);
                    }
                }
            }
            return None;
        }
        match victory_loader::rush::phase()? {
            Phase::Waiting => None,
            Phase::Running(pad, _) => {
                let began = *self.began.get_or_insert(now);
                // (Longer by the extra wait at the start, VICTORY_RUSH_SETTLE, which is inside it.
                // And twice as long by the game's clock, VICTORY_RUSH_CLOCK=game: the scenario's
                // 160 s are then the game's, which the wall clock outruns where frames are longer
                // than the title's step limit; the limit itself stays the wall clock's.)
                let by_the_game = victory_loader::rush::clock::kind() == victory_loader::rush::clock::Kind::Game;
                let limit = LIMIT * if by_the_game { 2 } else { 1 } + victory_loader::rush::settle().as_micros() as u64;
                if now.saturating_sub(began) > limit {
                    let why = format!("timed out ({} s from its first pad)", limit / 1_000_000);
                    tracing::error!("rush: failed {why}");
                    victory_loader::rush::stop(&why);
                    self.end(now);
                    return None;
                }
                self.real += u64::from(real);
                Some(PadState {
                    buttons: pad.buttons,
                    left_trigger: pad.left_trigger,
                    right_trigger: pad.right_trigger,
                    left_x: pad.left_x,
                    left_y: pad.left_y,
                    right_x: pad.right_x,
                    right_y: pad.right_y,
                })
            }
            Phase::Complete | Phase::Failed => {
                self.end(now);
                None
            }
        }
    }

    /// The scenario is over (its own line says how): the input's line, and
    /// the process's end if asked for.
    fn end(&mut self, now: u64) {
        self.over = true;
        let drove = self.began.map_or(0.0, |began| now.saturating_sub(began) as f64 / 1e6);
        tracing::info!(
            real_input_polls = self.real,
            "rush: input: the scenario drove the pad for {drove:.1} s; polls that saw real input meanwhile (not let through; above 0 the run was disturbed): {}",
            self.real
        );
        if exit_wanted() {
            self.exit_at = Some(now + EXIT_AFTER);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The scenario's pad and ours are the same seven fields, and the bits
    /// the scenario presses are the title's (GameInput's) for those buttons.
    #[test]
    fn the_scenarios_pad_is_ours_field_for_field() {
        let theirs = victory_loader::rush::Pad { buttons: 0x24, left_trigger: 0.25, right_trigger: 0.5, left_x: -1.0, left_y: 1.0, right_x: 0.125, right_y: -0.5 };
        let ours = PadState {
            buttons: theirs.buttons,
            left_trigger: theirs.left_trigger,
            right_trigger: theirs.right_trigger,
            left_x: theirs.left_x,
            left_y: theirs.left_y,
            right_x: theirs.right_x,
            right_y: theirs.right_y,
        };
        assert_eq!(size_of::<victory_loader::rush::Pad>(), size_of::<PadState>());
        assert_eq!((ours.buttons, ours.left_trigger, ours.right_y), (0x24, 0.25, -0.5));
        // GameInput's gamepad buttons: A 0x4, X 0x10, Y 0x20, D-pad right 0x200, left shoulder 0x400.
        assert_eq!(super::super::A, 1 << 2);
    }

    /// A stick that drifts at rest is no touch; a button, a pulled trigger or
    /// a moved stick is.
    #[test]
    fn a_stick_at_rest_is_no_touch() {
        let rest = PadState { left_x: 0.04, left_y: -0.06, right_x: 0.2, right_trigger: 0.05, ..PadState::default() };
        assert!(!touched(&PadState::default()) && !touched(&rest));
        assert!(touched(&PadState { buttons: super::super::A, ..rest }));
        assert!(touched(&PadState { right_trigger: 0.5, ..rest }));
        assert!(touched(&PadState { left_y: -0.3, ..PadState::default() }));
    }

    /// Without the scenario installed nothing is driven and nothing counted.
    #[test]
    fn without_the_switch_the_input_is_the_players() {
        let mut rush = Rush::default();
        assert!(rush.drive(1_000, true).is_none());
        assert!(rush.drive(2_000, false).is_none());
        assert_eq!((rush.real, rush.over, rush.began), (0, false, None));
    }
}
