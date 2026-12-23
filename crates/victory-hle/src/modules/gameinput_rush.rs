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
//! as without the switch, but for one thing: with no pad in the first slot
//! the keyboard's stand-in is the first pad, not a device of its own
//! ([`Rush::pad_first`]). Without `VICTORY_RUSH=1` nothing here does
//! anything: two loads a poll (`victory_loader::rush::phase`).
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
//! The wait before the scenario begins (ours; the source waits in silence):
//! every 5 s the line "rush: waiting: …" says what the scenario waits for,
//! as its side left it (`victory_loader::rush::wait`: what the last
//! readiness check lacked, or that the title's scripts do not run, with
//! where the interpreter's entries ended), and 90 s after the interpreter's
//! first pass the scenario is given up ("rush: failed did not arm in 90 s
//! …: <what it waited for>"), which ends like any failed scenario (below).
//! It is said from here because the input is polled whether the title's
//! scripts run or not.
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
    /// While the scenario waits to begin: when its next line is due (us).
    wait_line_at: Option<u64>,
    /// The scenario's short presses going on, one a watched control ([`WATCHED`]).
    presses: [Option<Press>; 3],
    /// `VICTORY_RUSH_PRESS_HOLD=1`: the presses kept down for the title's reading.
    held: Held,
    /// A test's: as with the scenario installed ([`Rush::pad_first`]).
    #[cfg(test)]
    first_in_a_test: bool,
}

/// The controls whose presses are short in the scenario: the D-pad's right
/// (the detonation: one script tick) and the right trigger (a shot: 0.14 s).
/// And X, a C4 charge's button (about half a second): two charges at the
/// crossing were not placed in a run of 22 December, and whether the title
/// had their buttons in its readings was not in the log.
const WATCHED: [&str; 3] = ["D-pad right", "right trigger", "X (a C4 charge)"];
const DPAD_RIGHT: u32 = 1 << 9;
const PAD_X: u32 = 1 << 4;
/// Presses longer than this are not said (us): they are not the ones at
/// risk. (A charge's button is said whatever its length.)
const SHORT: u64 = 400_000;

/// A press of the scenario's as the input side and the title saw it.
///
/// Why: the scenario leaves its pad in one cell, the latest value, once a
/// script tick. Our poll takes the cell every 8 ms and makes a reading of
/// it; the title takes the newest reading once a frame. The source hands
/// its pad to the title's read itself. Between the tick and the title's
/// read stands our poll: a press one tick long can fall out whole (the
/// title reads before our poll has it, and in the next frame after our
/// poll has seen it let go). A player's pad has `VICTORY_INPUT_LATCH` for
/// this; the scenario's pad does not go through it. Whether that happens,
/// the count of the title's readings that carried the press says: none is
/// a press our port lost.
#[derive(Clone, Copy, Default)]
struct Press {
    /// When our poll first saw it (us), how many polls saw it.
    began: u64,
    polls: u32,
    /// The title's gamepad readings taken while it was down, and when the first was (us).
    reads: u32,
    first_read: Option<u64>,
}

/// What a poll does while the scenario waits to begin.
#[derive(Debug, PartialEq)]
enum Wait {
    /// Nothing: no line is due.
    Quiet,
    /// The line "rush: waiting: …".
    Say(String),
    /// The limit on the wait is past: the scenario is given up, for this.
    GiveUp(String),
}

/// `VICTORY_RUSH_INPUT=read` (off by default): whether the title's gamepad
/// reading is to take the scenario's pad itself, now (the scenario drives).
///
/// The source hands the scenario's pad to the title's read. Here the pad
/// goes cell, our poll every 8 ms, reading, the title's read once a frame,
/// and a press one script tick long can fall between (see [`Press`]). With
/// the switch a gamepad reading of the title's, while the scenario drives,
/// polls first: the newest reading is then made of the cell as it is at
/// that moment, as the source's. The press is as long as the scenario made
/// it: nothing is held longer. Unset: as before.
///
/// Not taken: the other way, the player's latch (`VICTORY_INPUT_LATCH`)
/// over the scenario's pad, which shows a press in the reading after it
/// ended: it changes when the title sees the press and for how long.
pub(super) fn at_the_read() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ON.get_or_init(|| {
        let value = std::env::var("VICTORY_RUSH_INPUT").ok();
        let on = value.as_deref().map(str::trim) == Some("read");
        match (on, value.as_deref().map(str::trim)) {
            (true, _) => tracing::info!("VICTORY_RUSH_INPUT=read: while the scenario drives, the title's gamepad reading takes the scenario's pad at that moment (a poll at the read)"),
            (false, None | Some("" | "0")) => {}
            (false, Some(other)) => tracing::warn!("VICTORY_RUSH_INPUT={other}: unknown (read): off"),
        }
        on
    });
    on && matches!(victory_loader::rush::phase(), Some(Phase::Running(..)))
}

/// The line of a press that ended at `now`; `None` for a long one.
fn said(what: &str, press: Press, now: u64) -> Option<String> {
    let held = now.saturating_sub(press.began);
    (held <= SHORT || what == WATCHED[2]).then(|| {
        let first = match press.first_read {
            Some(at) => format!("the first {:.1} ms after our poll saw it", at.saturating_sub(press.began) as f64 / 1e3),
            None => "NONE: the title did not see this press".to_owned(),
        };
        format!(
            "rush: input: a press of {what} for {:.0} ms by our polls ({} of them): the title's gamepad readings that carried it: {} ({first})",
            held as f64 / 1e3,
            press.polls,
            press.reads
        )
    })
}

/// `VICTORY_RUSH_PRESS_HOLD=1` (off unless set): a press of the scenario's
/// that the scenario lets go before any gamepad reading of the title's
/// carried it stays down till one does, at most [`Held::LIMIT`] from the
/// press's begin. One rule for every button and both triggers.
///
/// Why (the run w6 of 22 December): the detonation's press was 44 ms long
/// with frames of 62 ms; the title takes a reading once a frame, read the
/// press 0 times, and the charges did not go off. The scenario's presses
/// are as long as its script ticks make them, and the source's title read
/// them at frames a third as long.
///
/// Nothing else of the scenario changes: what is pressed, when and in what
/// order is its own; a press the title has read is let go when the scenario
/// lets it go.
#[derive(Default)]
struct Held {
    /// What the last poll gave the title as down: the buttons' bits, and the triggers as bits 30 (left) and 31 (right).
    out: u32,
    /// Of those, the ones a reading of the title's has carried since they went down.
    read: u32,
    /// When each went down (us).
    since: [u64; 32],
    /// Presses kept down past the scenario's letting go, so far.
    kept: u64,
    /// The ones kept down at the last poll.
    keeping: u32,
}

impl Held {
    /// The longest a press stays down from its begin when no reading carried it (us).
    const LIMIT: u64 = 200_000;
    const LEFT_TRIGGER: u32 = 1 << 30;
    const RIGHT_TRIGGER: u32 = 1 << 31;

    fn on() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("VICTORY_RUSH_PRESS_HOLD").is_ok_and(|v| v.trim() == "1"))
    }

    /// What is down at this poll: `want` (the scenario's) and what of the
    /// last poll's is kept: let go by the scenario, not yet carried by a
    /// reading, and less than the limit from its begin.
    fn poll(&mut self, now: u64, want: u32) -> u32 {
        let mut kept = 0;
        for bit in 0..32 {
            let mask = 1u32 << bit;
            if want & mask != 0 {
                if self.out & mask == 0 {
                    self.since[bit] = now;
                    self.read &= !mask;
                }
            } else if self.out & mask != 0 && self.read & mask == 0 && now.saturating_sub(self.since[bit]) < Self::LIMIT {
                kept |= mask;
            }
        }
        let newly = kept & !self.keeping;
        self.keeping = kept;
        if newly != 0 {
            self.kept += u64::from(newly.count_ones());
            tracing::info!(
                "rush: input: a press the scenario let go before any reading of the title's carried it stays down till one does, {} ms from its begin at most (VICTORY_RUSH_PRESS_HOLD=1): controls {newly:#x} (bits of the pad's buttons; 30 and 31 the triggers); {} so far",
                Self::LIMIT / 1000,
                self.kept
            );
        }
        self.out = want | kept;
        self.read &= self.out;
        self.out
    }

    /// A gamepad reading of the title's: it carries what the last poll gave as down.
    fn title_read(&mut self) {
        self.read |= self.out;
    }
}

/// Whether `VICTORY_RUSH_EXIT=1` asks for the process to end with the scenario.
fn exit_wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_RUSH_EXIT").is_ok_and(|v| v.trim() == "1"))
}

impl Rush {
    /// Whether the title is to see the first pad from the start to the end
    /// (`VICTORY_RUSH=1`), whoever moves it. The scenario drives the first
    /// pad; with no pad on the Mac the title had the keyboard's stand-in, a
    /// device of its own, until then. When the scenario began the one came
    /// and the other went, and the title stopped at its "pad disconnected"
    /// screen (the run r1 of 23 December).
    pub(super) fn pad_first(&self) -> bool {
        #[cfg(test)]
        if self.first_in_a_test {
            return true;
        }
        victory_loader::rush::phase().is_some()
    }

    #[cfg(test)]
    pub(super) fn pad_first_in_a_test(&mut self) {
        self.first_in_a_test = true;
    }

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
            Phase::Waiting => {
                match self.waiting(now, victory_loader::rush::waiting) {
                    Wait::Quiet => {}
                    Wait::Say(what) => tracing::info!("rush: waiting: {what}"),
                    // (`false`: it began at this very moment, and goes on.)
                    Wait::GiveUp(why) => {
                        if victory_loader::rush::give_up(&why) {
                            tracing::error!("rush: failed {why}");
                            self.end(now);
                        }
                    }
                }
                None
            }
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
                // mac (`VICTORY_RUSH_PRESS_HOLD=1`; without it the pad is the scenario's as it is):
                // a press let go before the title read it stays down till it does ([`Held`]).
                let (mut buttons, mut left_trigger, mut right_trigger) = (pad.buttons, pad.left_trigger, pad.right_trigger);
                if Held::on() {
                    let triggers = Held::LEFT_TRIGGER | Held::RIGHT_TRIGGER;
                    let want = pad.buttons & !triggers
                        | if pad.left_trigger > 0.5 { Held::LEFT_TRIGGER } else { 0 }
                        | if pad.right_trigger > 0.5 { Held::RIGHT_TRIGGER } else { 0 };
                    let kept = self.held.poll(now, want) & !want;
                    buttons |= kept & !triggers;
                    if kept & Held::LEFT_TRIGGER != 0 {
                        left_trigger = 1.;
                    }
                    if kept & Held::RIGHT_TRIGGER != 0 {
                        right_trigger = 1.;
                    }
                }
                self.watch(now, [buttons & DPAD_RIGHT != 0, right_trigger > 0.5, buttons & PAD_X != 0]);
                Some(PadState {
                    buttons,
                    left_trigger,
                    right_trigger,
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

    /// While the scenario waits to begin (the source waits in silence): every
    /// 5 s a line with what it waits for, as the scenario's side left it
    /// (`victory_loader::rush::wait`; `seen` is asked only when a line is
    /// due: other polls cost one comparison), and at the limit on the wait,
    /// 90 s from the interpreter's first pass, the scenario is given up. The
    /// first line comes 5 s after the first poll; the last check falls on
    /// the limit itself. Before the interpreter's first pass there is no
    /// limit here (the launch script's own watch is for that).
    fn waiting(&mut self, now: u64, seen: impl FnOnce() -> Option<victory_loader::rush::wait::Waiting>) -> Wait {
        use victory_loader::rush::wait::{EVERY, LIMIT};
        let every = EVERY.as_micros() as u64;
        let Some(due) = self.wait_line_at else {
            self.wait_line_at = Some(now + every);
            return Wait::Quiet;
        };
        if now < due {
            return Wait::Quiet;
        }
        self.wait_line_at = Some(now + every);
        let Some(seen) = seen() else { return Wait::Quiet };
        match seen.waited {
            Some(waited) if waited >= LIMIT => Wait::GiveUp(format!(
                "did not arm in {} s from the interpreter's first pass: {}",
                LIMIT.as_secs(),
                seen.what
            )),
            Some(waited) => {
                let left = (LIMIT - waited).as_micros() as u64;
                self.wait_line_at = Some(now + left.clamp(1, every));
                Wait::Say(format!(
                    "{} ({:.0} s of the {} s it may wait from the interpreter's first pass)",
                    seen.what,
                    waited.as_secs_f32(),
                    LIMIT.as_secs()
                ))
            }
            None => Wait::Say(seen.what),
        }
    }

    /// A poll of ours while the scenario drives: which watched controls are
    /// down. A press that ends is said, if it was short.
    fn watch(&mut self, now: u64, down: [bool; 3]) {
        for (i, down) in down.into_iter().enumerate() {
            match (&mut self.presses[i], down) {
                (Some(press), true) => press.polls += 1,
                (None, true) => self.presses[i] = Some(Press { began: now, polls: 1, ..Press::default() }),
                (Some(press), false) => {
                    if let Some(line) = said(WATCHED[i], *press, now) {
                        tracing::info!("{line}");
                    }
                    self.presses[i] = None;
                }
                (None, false) => {}
            }
        }
    }

    /// The title takes a gamepad reading (`current_reading`): counted for
    /// the presses that are down in the newest reading of ours.
    pub(super) fn title_read(&mut self, now: u64) {
        self.held.title_read();
        for press in self.presses.iter_mut().flatten() {
            press.reads += 1;
            press.first_read.get_or_insert(now);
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

    /// While the scenario waits: no line for the first 5 s, then one every
    /// 5 s with the time waited; the last check falls on the limit, and there
    /// the scenario is given up with what it still waited for. What it waits
    /// for is asked only when a line is due.
    #[test]
    fn a_waiting_scenario_says_for_what_and_is_given_up_at_the_limit() {
        use std::time::Duration;
        use victory_loader::rush::wait::Waiting;
        let seen = |what: &str, waited: Option<f32>| {
            let (what, waited) = (what.to_owned(), waited.map(Duration::from_secs_f32));
            move || Some(Waiting { what, waited })
        };
        let never = || -> Option<Waiting> { panic!("asked when no line was due") };
        let s = 1_000_000;
        let mut rush = Rush::default();
        assert_eq!(rush.waiting(10 * s, never), Wait::Quiet);
        assert_eq!(rush.waiting(14 * s, never), Wait::Quiet);
        // (Before the interpreter's first pass: the line alone, no limit.)
        assert_eq!(rush.waiting(15 * s, seen("for the interpreter", None)), Wait::Say("for the interpreter".into()));
        assert_eq!(rush.waiting(19 * s, never), Wait::Quiet);
        assert_eq!(
            rush.waiting(20 * s, seen("for the world to load", Some(3.0))),
            Wait::Say("for the world to load (3 s of the 90 s it may wait from the interpreter's first pass)".into())
        );
        // (88 s waited: the next check is 2 s on, at the limit, not 5 s on.)
        assert!(matches!(rush.waiting(105 * s, seen("for the gameplay camera", Some(88.0))), Wait::Say(_)));
        assert_eq!(rush.waiting(106 * s, never), Wait::Quiet);
        assert_eq!(
            rush.waiting(107 * s, seen("for the gameplay camera", Some(90.0))),
            Wait::GiveUp("did not arm in 90 s from the interpreter's first pass: for the gameplay camera".into())
        );
        // (Not installed, or begun meanwhile: nothing.)
        assert_eq!(rush.waiting(200 * s, || None), Wait::Quiet);
    }

    /// A short press of the scenario's: our polls that saw it and the
    /// title's readings that carried it; one the title never read says so;
    /// a long press is not said.
    #[test]
    fn a_short_press_says_whether_the_title_read_it() {
        let mut rush = Rush::default();
        let ms = 1_000;
        rush.watch(100 * ms, [true, false, false]);
        rush.title_read(103 * ms);
        rush.watch(108 * ms, [true, false, false]);
        rush.title_read(170 * ms);
        let press = rush.presses[0].expect("down");
        assert_eq!((press.polls, press.reads, press.first_read), (2, 2, Some(103 * ms)));
        assert_eq!(
            said(WATCHED[0], press, 180 * ms).as_deref(),
            Some("rush: input: a press of D-pad right for 80 ms by our polls (2 of them): the title's gamepad readings that carried it: 2 (the first 3.0 ms after our poll saw it)")
        );
        rush.watch(180 * ms, [false, true, true]);
        assert!(rush.presses[0].is_none() && rush.presses[1].is_some());
        // The trigger's press ends with no reading of the title's in it.
        let lost = rush.presses[1].expect("down");
        assert!(said(WATCHED[1], lost, 250 * ms).unwrap().ends_with("that carried it: 0 (NONE: the title did not see this press)"));
        // A reading while nothing is down counts for nothing; a long press is not said.
        // A charge's button is said however long it was held, with the readings that carried it.
        rush.title_read(240 * ms);
        let charge = rush.presses[2].expect("down");
        assert_eq!(
            said(WATCHED[2], charge, 180 * ms + SHORT + 130 * ms).as_deref(),
            Some("rush: input: a press of X (a C4 charge) for 530 ms by our polls (1 of them): the title's gamepad readings that carried it: 1 (the first 60.0 ms after our poll saw it)")
        );
        rush.watch(250 * ms, [false, false, false]);
        rush.title_read(260 * ms);
        assert!(rush.presses.iter().all(Option::is_none));
        assert_eq!(said(WATCHED[0], press, 100 * ms + SHORT + 1), None);
    }

    /// The run w6 of 22 December: a press 44 ms long between two readings
    /// of the title's 62 ms apart. It stays down till a reading carries it,
    /// then goes; one no reading carries goes at the limit; one the title
    /// read while the scenario held it goes when the scenario lets go.
    #[test]
    fn a_press_let_go_unread_stays_down_till_the_title_reads_it() {
        let ms = 1_000;
        let (right, trigger) = (DPAD_RIGHT, Held::RIGHT_TRIGGER);
        let mut held = Held::default();
        held.title_read();
        assert_eq!(held.poll(10 * ms, right), right);
        assert_eq!(held.poll(50 * ms, right), right);
        // Let go at 54 ms, unread: kept.
        assert_eq!(held.poll(58 * ms, 0), right);
        assert_eq!(held.poll(66 * ms, 0), right);
        held.title_read();
        // Read: gone at the next poll, and not back.
        assert_eq!(held.poll(74 * ms, 0), 0);
        assert_eq!(held.poll(82 * ms, 0), 0);
        assert_eq!(held.kept, 1);
        // No reading at all: gone 200 ms from its begin.
        assert_eq!(held.poll(300 * ms, trigger), trigger);
        assert_eq!(held.poll(308 * ms, 0), trigger);
        assert_eq!(held.poll(499 * ms, 0), trigger);
        assert_eq!(held.poll(500 * ms, 0), 0);
        // Read while the scenario held it: gone when let go; another control beside it is its own.
        assert_eq!(held.poll(600 * ms, right | PAD_X), right | PAD_X);
        held.title_read();
        assert_eq!(held.poll(608 * ms, PAD_X), PAD_X);
        assert_eq!(held.poll(616 * ms, 0), 0);
        // Pressed again after a kept press: a new press, unread.
        assert_eq!(held.poll(700 * ms, right), right);
        assert_eq!(held.poll(708 * ms, 0), right);
        assert_eq!(held.poll(716 * ms, right), right);
        held.title_read();
        assert_eq!(held.poll(724 * ms, 0), 0);
        assert_eq!(held.kept, 3);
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
