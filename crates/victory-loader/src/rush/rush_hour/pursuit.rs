// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted for VODKA from PengVIn 786830e6, pengvin-loader/src/route/rush_hour/pursuit.rs.
// Copyright the PengVIn contributors.

use super::super::{COMBAT, ESCAPE, EXIT, PAD_DPAD_RIGHT, PAD_X, PAD_Y, Pad};

use super::{
    LAUNCH, LookStick, Native, Natives, PARK, PICKUP, Ped, STOP, World, call, controls, distance,
    f, flag, nearby, path, rendered_camera, reset_movement, turn, vector,
};

use super::gear::{C4, PISTOL, Weapon, current, select};

const BOARD: f32 = 100.85;
const PLANT: f32 = 52.8;
const DROPS: [f32; 4] = [PLANT, 54.5, 56.2, 57.9];
const TOSS: f32 = 60.5;
const DRAW: f32 = COMBAT as f32 + 1.0;
const VOLLEY: f32 = 63.55;
const CLIP: u32 = 15;
const DETONATE: f32 = 70.55;
const FLEE: f32 = ESCAPE as f32;
// At 20–25 FPS the second press could arrive during the previous animation.
// Leave recovery time between presses and retry a missed edge only when the
// game's inventory still shows an unused charge. Keep both detonations fixed.
const CROSSING: [f32; 3] = [78.08, 80.0, 81.92];
// (mac: the source's one more button; kept for the checks of the schedule's order.)
#[cfg(test)]
const RETRY: f32 = 83.84;
const REDRAW: f32 = 85.6;
const SECOND: f32 = 87.9;
const BURSTS: [(f32, f32, f32); 2] = [(73.7, 74.1, FLEE), (89.25, 89.55, 92.)];
pub(super) const CHARGES: [usize; 2] = [DROPS.len() + 1, CROSSING.len()];
// mac: the charges by the car, by what the title counts. In two runs of
// 22 December (one by each clock) the title counted a charge 1.1 to 1.8 s
// after its button, and the source's buttons, 1.7 s apart, came while the
// throw before was still playing: 3 of 5 were placed both times (counted at
// 54.6, 59.0 and 61.9 s). So a charge's button is pressed only once the
// title has counted the one before (and `SETTLE_AFTER` more), or `GIVE_UP`
// after a button that it never counted; never more buttons than the
// schedule has asked for by then.
const PRESS: f32 = 0.53;
const SETTLE_AFTER: f32 = 0.3;
const GIVE_UP: f32 = 2.4;
// mac (`VICTORY_RUSH_CLOCK=game` alone): where the schedule waits for the
// charges (`Pursuit::waits`): `HOLD_AFTER` after each dropped one's moment
// while the title has not counted it (so the player, who moves by the
// schedule, drops each where the source does and not all at the end), and
// in the aim of the thrown one, after the throw, while that is not counted.
const HOLD_AFTER: f32 = 0.6;
const TOSS_BY: f32 = TOSS + 0.6;
// mac: a charge's button waits until the title has said for this long that
// the weapon in the player's hand is the C4. The owner saw on the screen
// (22 December) that at the first button, 1.1 s after the weapon was
// selected, the charge was not in the hand yet: that button was lost in
// every run. (Whether the charge's model is shown the scenario cannot ask;
// this is the nearest it can.)
const IN_HAND_FOR: f32 = 0.5;
// mac (`VICTORY_RUSH_CLOCK=game` alone): where the schedule waits for the
// pistol and the explosions (`Pursuit::waits`), each a check of the source's
// "by this moment". Before the volley while the pistol is not in the hand
// with its clip read (in a run of 22 December it was not, 1.55 s after it
// was selected: "pistol loaded clip=None", the clip was not set to 15, the
// volley did not empty it and "The pistol did not reload before detonation"
// ended the run); before the detonation while the title has not begun the
// reload; before the source gives up on the car's fire and on the second
// explosion.
// mac: and for the place of the first charge: just before its moment, while
// the source's walk to its point is on and the player is not within
// `PLANT_NEAR` of that point (in a run of 22 December he was 0.95 m short
// of it when the schedule stopped him, and the charge landed on the car's
// door).
// (A charge's button waited for the camera to be on the source's look as
// well, 1 s at most: taken out again. The source's look changes at the very
// moment it presses the first charge's button, to a point a quarter turn
// away, so its camera is never on that look at the press, and the wait only
// put the first charge off by its whole second in every run. Whether the
// camera is within `LOOK_WITHIN` of the look stays in the button's line.)
const PLANT_HOLD: f32 = PLANT - 0.05;
const PLANT_POINT: [f32; 2] = [-445., -149.6];
const PLANT_NEAR: f32 = 0.5;
const LOOK_WITHIN: f32 = 0.12;
const VOLLEY_HOLD: f32 = VOLLEY - 0.05;

// mac (`VICTORY_RUSH_CLOCK=game` alone): where the schedule waits for the
// player to be on his feet (`Pursuit::waits`): just before each burst's aim,
// `UP_MOST` s at most each (the limit is the caller's). An explosion
// sometimes throws him down: in a run of 22 December his height fell from
// 2.44 to 1.64 m at 73.0 s and he was up by 75.0 s, the burst's 73.7 to 74.1
// s passed with no shot and "No pistol shots" ended the run; another run had
// the same at 89 to 91 s. The checks of the shots are the source's.
const BURST_HOLDS: [f32; 2] = [BURSTS[0].0 - 0.05, BURSTS[1].0 - 0.05];

/// mac: the moments [`Pursuit::waits`] begins a wait at (for the caller,
/// which asks at each one a tick steps over: `rush_hour::held_at`).
pub(super) fn hold_moments() -> impl Iterator<Item = f32> {
    [PLANT_HOLD, TOSS_BY, VOLLEY_HOLD]
        .into_iter()
        .chain(DROPS.into_iter().map(|start| start + HOLD_AFTER))
        .chain(BURST_HOLDS)
        .chain(CROSSING.into_iter().map(|start| start + HOLD_AFTER))
}

/// mac (`VICTORY_RUSH_CLOCK=game` alone): the moment the schedule waits at
/// for the charges at the crossing, at `t`, with `used` of them counted by
/// the title: `HOLD_AFTER` after the moment of the first one not counted
/// yet, from then until the source's check at `REDRAW` (the caller gives
/// the wait 4 s in all), as for the charges by the car.
///
/// Why (a run of 22 December): the first button at 78.10 s reached the
/// title and no charge was counted; its repeat was counted at 81.62 s, the
/// second charge at 83.91 s, and the third, pressed at 84.87 s, was not
/// counted by the check at 85.6 s: "Placed 2 of 3 C4 charges". The
/// schedule had gone on while the title was a charge behind. Held after
/// each charge's moment, the player stands where the source drops that
/// charge until the title has counted it (he moves by the schedule: its
/// seconds stand, so does his target), and the check comes when the three
/// are counted or the wait's limit is out. The buttons are `charge_button`'s
/// as before: never more than the schedule has asked for by then.
fn crossing_hold(t: f32, used: u64) -> Option<f32> {
    CROSSING.get(used as usize).map(|start| start + HOLD_AFTER).filter(|&moment| (moment..REDRAW).contains(&t))
}

/// Tests of the caller: [`crossing_hold`] as a wait (its moment and kind),
/// and the first charge's moment.
#[cfg(test)]
pub(super) fn crossing_wait(t: f32, used: u64) -> Option<(f32, usize)> {
    crossing_hold(t, used).map(|moment| (moment, 6))
}
#[cfg(test)]
pub(super) const CROSSING_FIRST_HOLD: f32 = CROSSING[0] + HOLD_AFTER;

/// mac: whether the player is on his feet, by his height alone (the
/// scenario has no native of the title's that says he lies or falls).
///
/// `up` is his height as last seen standing. A change of height that the
/// ground explains moves it too: no more than `SLOPE` of the way he went
/// across it (a fall is a drop with little way across; and a tick's drop in
/// a fall is no more than a tick's on a slope, so the size of a drop alone
/// does not tell them apart). A height above it is the new one. He is down
/// while his height is more than `DOWN` under it, and up again within
/// `UP_AGAIN` of it. Two ways back from a height taken wrongly: he has moved
/// faster than `MOVING` for half a second (he runs: he stands); and, not
/// down, his height has stood still for a second (a step down taken slowly).
#[derive(Default)]
struct Stance {
    up: Option<f32>,
    last: Option<([f32; 3], f32)>,
    moving: f32,
    steady: f32,
    down: bool,
}

const SLOPE: f32 = 0.35;
const DOWN: f32 = 0.5;
const UP_AGAIN: f32 = 0.25;
const MOVING: f32 = 2.;

impl Stance {
    /// The player is at `at` at `now` (seconds that do not stand in a hold).
    /// Gives whether he is down.
    fn note(&mut self, at: [f32; 3], now: f32) -> bool {
        let z = at[2];
        let mut up = self.up.unwrap_or(z);
        if let Some((was, then)) = self.last {
            let dt = (now - then).max(0.);
            let across = (at[0] - was[0]).hypot(at[1] - was[1]);
            self.moving = if dt > 0. && across / dt > MOVING { self.moving + dt } else { 0. };
            let dz = z - was[2];
            self.steady = if dz.abs() < 0.03 { self.steady + dt } else { 0. };
            if dz.abs() <= SLOPE * across + 0.01 {
                up += dz;
            }
        }
        self.last = Some((at, now));
        up = up.max(z);
        if self.moving >= 0.5 || (!self.down && self.steady >= 1.) {
            up = z;
        }
        let under = up - z;
        if under > DOWN {
            self.down = true;
        } else if under <= UP_AGAIN {
            self.down = false;
        }
        self.up = Some(up);
        self.down
    }
}

/// mac: what the button of a charge does at a tick. `owed`: the charges the
/// schedule has asked for by now; `used`: those the title has counted;
/// `press`: the last button's start and the count then; `counted`: when the
/// count last grew; `now`: seconds that do not stand in a hold. Gives
/// whether the button is down, and the press to keep.
fn charge_button(owed: u64, used: u64, press: Option<(f32, u64)>, counted: f32, now: f32) -> (bool, Option<(f32, u64)>) {
    if let Some((start, then)) = press {
        if now - start < PRESS {
            return (true, press);
        }
        let waits = if used > then { now - counted < SETTLE_AFTER } else { now - start < GIVE_UP };
        if waits {
            return (false, press);
        }
    }
    if used < owed { (true, Some((now, used))) } else { (false, None) }
}
pub(super) const DETONATIONS: [f32; 2] = [DETONATE, SECOND];

const TRAIL: &[(f32, [f32; 3])] = &[
    (PARK, STOP),
    (51.65, [-445.5, -148., 2.4]),
    (53.3, [-445., -149.6, 2.4]),
    (54.5, [-445., -149.6, 2.4]),
    (56.6, [-441.7, -152., 2.4]),
    (59.1, [-443.5, -164., 2.4]),
    (DRAW, [-446.4, -167., 2.4]),
    (VOLLEY, [-446.6, -166., 2.4]),
    (68.8, [-447.4, -167., 2.4]),
    (DETONATE, [-448.5, -169., 2.4]),
    (72.65, [-448.5, -169., 2.4]),
    (FLEE, [-449.5, -175., 2.4]),
    (78.75, [-449.2, -178., 2.4]),
    (80., [-449., -183., 2.5]),
    (83., [-448.5, -200., 2.5]),
    (86.4, [-447., -207., 2.5]),
    (92., [-447., -214., 2.6]),
    (93.65, [-447., -217., 2.6]),
    (95., [-449.1, -222., 2.7]),
    (96., [-450.15, -227., 2.7]),
    (98.45, [-449.25, -239.2, 2.8]),
    (99.85, [-445.4, -244., 2.8]),
    (BOARD, [-445.2, -248., 2.8]),
    (LAUNCH, PICKUP),
];

pub(super) fn target(t: f32) -> [f32; 3] {
    path(TRAIL, t)
}

#[cfg(test)]
pub(super) fn valid() -> bool {
    TRAIL.windows(2).all(|pair| {
        let ((a, from), (b, to)) = (pair[0], pair[1]);
        b > a && distance(from, to) <= 6. * (b - a)
    }) && distance(target(PLANT), STOP) < 3.
        && distance(target(DETONATE), STOP) > 16.
        && DROPS
            .windows(2)
            .chain(CROSSING.windows(2))
            .all(|pair| pair[1] - pair[0] > 1.5)
        && DROPS[3] + 1.5 < TOSS
        && TOSS < DRAW
        && DRAW < VOLLEY
        && VOLLEY < DETONATE
        && DETONATE < FLEE
        && FLEE < CROSSING[0]
        && CROSSING[2] + 1.5 < RETRY
        && RETRY + 1.5 < REDRAW
        && REDRAW < SECOND
        && SECOND < BOARD
        && BOARD + 3. < LAUNCH
}

#[derive(Default)]
struct Police {
    focus: Option<Ped>,
    next_scan: f32,
    engaged: bool,
    wanted: bool,
}

impl Police {
    fn track(
        &mut self,
        n: &Natives<'_>,
        ped: Ped,
        t: f32,
        camera: [f32; 3],
        ahead: [f32; 3],
    ) -> Option<[f32; 3]> {
        let bearing = |p: [f32; 3]| (camera[0] - p[0]).atan2(p[1] - camera[1]);
        let angle = |p| turn(bearing(p) - bearing(ahead)).abs();
        let band = 46f32.to_radians();
        self.focus = self
            .focus
            .filter(|p| flag(n, Native::DoesEntityExist, p) && !flag(n, Native::IsDead, p));
        if t >= self.next_scan {
            self.next_scan = t + 0.16;
            self.focus = self.focus.filter(|&p| angle(n.coords(p)) < band + 0.08);
            let mut best = if self.focus.is_some() { 0. } else { band };
            nearby(n, ped, Native::NearbyPeds, |p| {
                if !flag(n, Native::IsCop, &p) || flag(n, Native::IsDead, &p) {
                    return;
                }
                if !self.engaged && flag(n, Native::InCombat, &[p[0], p[1], ped[0], ped[1]]) {
                    self.engaged = true;
                    tracing::info!(t, "Rush hour: police engaged");
                }
                let pos = n.coords(p);
                let error = angle(pos);
                if error < best && (7.0..53.).contains(&distance(pos, camera)) {
                    best = error;
                    self.focus = Some(p);
                }
            });
        }
        self.focus.map(|p| {
            let mut pos = n.coords(p);
            pos[2] += 0.28;
            pos
        })
    }
}

pub(super) struct Pursuit {
    ped: Ped,
    original: u64,
    pistol: Weapon,
    c4: Weapon,
    crossing_fire: bool,
    stick: LookStick,
    police: Police,
    charges: u64,
    used: u64,
    rounds_before_burst: Option<u64>,
    reloaded: bool,
    exploded: bool,
    // mac (`charge_button`): the last charge's button (its start, the count
    // then), the count at the last tick and when it last grew.
    press: Option<(f32, u64)>,
    seen: u64,
    counted: f32,
    // mac (`IN_HAND_FOR`): since when the C4 is the weapon in hand; and the
    // line about a button that waits for it is said.
    in_hand: Option<f32>,
    said_waiting: bool,
    // mac (`PLANT_NEAR`, `LOOK_WITHIN`): at the last tick the player was at
    // the first charge's point, and the camera on the source's look (for
    // the button's line alone); the clip's last line.
    near: bool,
    aligned: bool,
    clip_said: f32,
    last_now: f32,
    // mac (`Stance`): whether the player is on his feet, and since when he is not.
    stance: Stance,
    down_since: Option<f32>,
}

impl Pursuit {
    /// mac: the moment the schedule is to wait at, at `t`, for the charges
    /// by the car (the game's clock alone; the caller holds it).
    /// With what it waits for: 1 the C4 charges, 2 the pistol and the
    /// explosions, 3 the place of the first charge, 4 and 5 the player on
    /// his feet before the first burst and the second, 6 the C4 charges at
    /// the crossing.
    pub(super) fn waits(&self, t: f32) -> Option<(f32, usize)> {
        for (i, hold) in BURST_HOLDS.into_iter().enumerate() {
            if (hold..BURSTS[i].0).contains(&t) && self.stance.down {
                return Some((hold, 4 + i));
            }
        }
        // (The first dropped one not counted yet, once its moment is past.)
        let dropped = DROPS.get(self.used as usize).map(|start| start + HOLD_AFTER);
        if (PLANT_HOLD..PLANT).contains(&t) && !self.near {
            Some((PLANT_HOLD, 3))
        } else if let Some(moment) = dropped.filter(|&moment| (moment..TOSS).contains(&t)) {
            Some((moment, 1))
        } else if (TOSS_BY..DRAW).contains(&t) && self.used < CHARGES[0] as u64 {
            Some((TOSS_BY, 1))
        } else if (VOLLEY_HOLD..VOLLEY).contains(&t) && !self.pistol.in_hand() {
            Some((VOLLEY_HOLD, 2))
        } else {
            // (6: the charges at the crossing; `used` counts them from the moment they are taken, `FLEE`.)
            crossing_hold(t, self.used).map(|moment| (moment, 6))
        }
    }

    pub(super) fn new(n: &Natives<'_>, ped: Ped) -> Self {
        Self {
            ped,
            original: current(n, ped),
            pistol: Weapon::new(n, ped, PISTOL),
            c4: Weapon::new(n, ped, C4),
            crossing_fire: false,
            stick: LookStick::default(),
            police: Police::default(),
            charges: 0,
            used: 0,
            rounds_before_burst: None,
            reloaded: false,
            exploded: false,
            press: None,
            seen: 0,
            counted: 0.,
            in_hand: None,
            said_waiting: false,
            near: false,
            aligned: false,
            clip_said: 0.,
            last_now: 0.,
            stance: Stance::default(),
            down_since: None,
        }
    }

    pub(super) fn equip(&mut self, n: &Natives<'_>, token: u32) {
        self.pistol.equip(n, self.ped, token);
        self.c4.equip(n, self.ped, token);
    }

    pub(super) fn restore(&mut self, n: &Natives<'_>) {
        call(n, Native::ClearWantedLevel, &self.ped, 0);
        self.c4.restore(n, self.ped);
        self.pistol.restore(n, self.ped);
        if self.original != 0 {
            select(n, self.ped, self.original);
        }
    }

    pub(super) fn police_engaged(&self) -> bool {
        self.police.engaged
    }

    pub(super) fn finish(&self) -> Result<(), String> {
        if !self.exploded || !self.crossing_fire {
            return Err("The two C4 detonations were not confirmed".into());
        }
        if !self.police.wanted {
            return Err("The police search did not start".into());
        }
        Ok(())
    }

    fn actions(
        &mut self,
        n: &Natives<'_>,
        car: Ped,
        at: [f32; 3],
        last: f32,
        t: f32,
    ) -> Result<(), String> {
        let crossed = |s| last < s && t >= s;
        if crossed(50.) {
            n.invincible(car, false);
        }
        for (aim, _, end) in BURSTS {
            if crossed(aim) {
                self.rounds_before_burst = self.pistol.count(n, self.ped);
            }
            if crossed(end) {
                let shots = self
                    .rounds_before_burst
                    .take()
                    .zip(self.pistol.count(n, self.ped))
                    .map_or(0, |(before, after)| before.saturating_sub(after));
                if shots == 0 {
                    return Err(format!("No pistol shots after the explosion at {aim:.1} s"));
                }
                tracing::info!(
                    t,
                    shots,
                    police_engaged = self.police.engaged,
                    "Rush hour: burst"
                );
            }
        }
        let crossing_stock = CROSSING.len() as u64 + self.c4.reserve();
        if crossed(51.65) || crossed(FLEE) {
            let needed = if t < FLEE {
                CHARGES[0] as u64
            } else {
                crossing_stock
            };
            self.charges = self.c4.refill(n, self.ped, needed)?;
            select(n, self.ped, C4);
            self.used = 0;
            // mac (`charge_button`): a new count, a new hand.
            (self.press, self.seen, self.in_hand, self.said_waiting) = (None, 0, None, false);
            tracing::info!(t, stock = self.charges, "Rush hour: armed");
        }
        if (51.65..63.).contains(&t) || (FLEE..REDRAW + 0.25).contains(&t) {
            self.c4.remember(n, self.ped);
            let stock = self.c4.count(n, self.ped).ok_or("Missing C4 ammunition")?;
            let spent = self.charges.saturating_sub(stock);
            if self.used != spent {
                self.used = spent;
                tracing::info!(t, spent, ?at, "Rush hour: C4");
            }
        }
        if crossed(60.) {
            self.charges = self.used + self.c4.refill(n, self.ped, crossing_stock + 1)?;
        }
        if [57.3, VOLLEY, DETONATE, FLEE, SECOND]
            .into_iter()
            .any(crossed)
        {
            let wanted = call(n, Native::GetWantedLevel, &self.ped, 1)[0] as u32;
            tracing::info!(t, wanted, "Rush hour: sighting");
            if wanted > 0 {
                self.police.wanted = true;
                let [a, b] = self.ped;
                let incident = call(n, Native::WantedIncident, &[a, b, 0, 0], 1)[0] as i32;
                if incident >= 0 {
                    let id = incident as u64;
                    call(n, Native::DispatchAlways, &[id, 1], 0);
                    call(n, Native::DispatchDelay, &[id, f(0.)], 0);
                    call(n, Native::DispatchPolice, &[id, 1], 0);
                }
                call(n, Native::ReportSpotted, &[a, b, 0], 0);
            }
        }
        if crossed(DRAW) || crossed(REDRAW) {
            let expected = CHARGES[usize::from(t >= FLEE)];
            if self.used != expected as u64 {
                return Err(format!("Placed {} of {expected} C4 charges", self.used));
            }
            self.pistol
                .refill(n, self.ped, if t < FLEE { 60 } else { 8 })?;
            select(n, self.ped, PISTOL);
        }
        if (DRAW..VOLLEY).contains(&t) {
            self.pistol.remember(n, self.ped);
        }
        if crossed(VOLLEY) {
            let clip = self.pistol.load(n, self.ped, CLIP);
            tracing::info!(t, ?clip, "Rush hour: pistol loaded");
        }
        if (SECOND..SECOND + 2.).contains(&t) && !self.crossing_fire {
            let [a, b] = vector([-449., -188., 2.4]);
            if flag(n, Native::ExplosionNearby, &[u32::MAX as u64, a, b, f(15.)]) {
                self.crossing_fire = true;
                tracing::info!(t, "Rush hour: crossing explosion");
            }
        }
        if (VOLLEY..DETONATE).contains(&t)
            && !self.reloaded
            && flag(n, Native::IsReloading, &self.ped)
        {
            self.reloaded = true;
            tracing::info!(t, "Rush hour: reloading");
        }
        if crossed(DETONATE) && !self.reloaded {
            return Err("The pistol did not reload before detonation".into());
        }
        if t >= DETONATE && !self.exploded {
            if flag(n, Native::DoesEntityExist, &car) && flag(n, Native::OnFire, &car) {
                self.exploded = true;
                tracing::info!(t, "Rush hour: car on fire");
            } else if t > 72.65 {
                return Err("The C4 did not ignite the car".into());
            }
        }
        Ok(())
    }

    pub(super) fn tick(
        &mut self,
        n: &Natives<'_>,
        car: Ped,
        at: [f32; 3],
        last: f32,
        t: f32,
        now: f32,
    ) -> Result<(), String> {
        self.actions(n, car, at, last, t)?;
        // mac (`PLANT_NEAR`): whether the player is at the first charge's point.
        self.near = (at[0] - PLANT_POINT[0]).hypot(at[1] - PLANT_POINT[1]) <= PLANT_NEAR;
        // mac (`Stance`): whether he is on his feet, from the first charge on; said when it changes.
        if t >= PLANT {
            let down = self.stance.note(at, now);
            match (down, self.down_since) {
                (true, None) => {
                    self.down_since = Some(now);
                    tracing::info!(t, height = at[2], standing = ?self.stance.up, "Rush hour: the player is down");
                }
                (false, Some(since)) => {
                    self.down_since = None;
                    tracing::info!(t, height = at[2], seconds = now - since, "Rush hour: the player is up again");
                }
                _ => {}
            }
        }
        // mac: the clip as the volley goes, once a second.
        if (VOLLEY..68.8).contains(&t) && t - self.clip_said >= 1. {
            self.clip_said = t;
            tracing::info!(t, clip = ?self.pistol.clip_now(n, self.ped), "Rush hour: clip");
        }
        // mac (`charge_button`): the charges by the car, by the title's count.
        if self.used != self.seen {
            (self.seen, self.counted) = (self.used, now);
        }
        // mac: and the charges at the crossing, the same way (`CROSSING`): the
        // source's three buttons 1.92 s apart and its one more at `RETRY`
        // left one of three or two of three unplaced in runs of 22 December.
        // (The schedule waits for the title's count there too, since a later
        // run of that day: `crossing_hold`. The source's check at `REDRAW`
        // stands as it is.)
        let crossing = (CROSSING[0]..REDRAW).contains(&t);
        let moments: Option<&[f32]> =
            if crossing { Some(&CROSSING[..]) } else { (PLANT..TOSS).contains(&t).then_some(&DROPS[..]) };
        // (At the crossing the hand is looked at from the moment the charges
        // are taken, so the first button does not wait for it at its moment.)
        if (FLEE..CROSSING[0]).contains(&t) {
            self.in_hand = (current(n, self.ped) == C4).then(|| self.in_hand.unwrap_or(now));
        }
        let charge = if let Some(moments) = moments {
            let asked = moments.iter().filter(|&&start| t >= start).count() as u64;
            // (`IN_HAND_FOR`: no button while the charge is not in the hand.)
            self.in_hand = (current(n, self.ped) == C4).then(|| self.in_hand.unwrap_or(now));
            let in_hand = self.in_hand.is_some_and(|since| now - since >= IN_HAND_FOR);
            let ready = in_hand;
            if !ready && asked > self.used && self.press.is_none() && !self.said_waiting {
                self.said_waiting = true;
                tracing::info!(t, "Rush hour: C4 button waits: the charge is not in the hand yet");
            }
            let owed = if ready { asked } else { self.used.min(asked) };
            let (down, press) = charge_button(owed, self.used, self.press, self.counted, now);
            if press.is_some_and(|new| self.press != Some(new)) {
                let car = flag(n, Native::DoesEntityExist, &car).then(|| n.coords(car));
                let forward = rendered_camera(n).map(|camera| camera[3]);
                // (What may keep the title from taking the button: the hand, a
                // reload, a sprint, a long tick. Whether the player lies the
                // scenario cannot ask: no such native is among its own.)
                tracing::info!(
                    t,
                    counted = self.used,
                    owed,
                    ?at,
                    ?car,
                    ?forward,
                    aligned = self.aligned,
                    crossing,
                    weapon = current(n, self.ped),
                    in_hand_s = ?self.in_hand.map(|since| now - since),
                    reloading = flag(n, Native::IsReloading, &self.ped),
                    sprinting = flag(n, Native::IsSprinting, &self.ped),
                    running = flag(n, Native::IsRunning, &self.ped),
                    tick_s = t - last,
                    "Rush hour: C4 button"
                );
            }
            self.press = press;
            down
        } else {
            false
        };
        // (The thrown one: the source's press, and in a hold after it, while
        // the title has not counted it, once more every `GIVE_UP`.)
        let toss = if (TOSS..TOSS + 0.52).contains(&t) {
            if self.press.is_none_or(|(_, then)| then < DROPS.len() as u64) {
                self.press = Some((now, self.used.max(DROPS.len() as u64)));
            }
            true
        } else if (TOSS_BY..DRAW).contains(&t) && self.used < CHARGES[0] as u64 {
            match self.press {
                Some((start, _)) if now - start < 0.52 => true,
                Some((start, _)) if now - start < GIVE_UP => false,
                _ => {
                    tracing::info!(t, counted = self.used, "Rush hour: C4 thrown once more");
                    self.press = Some((now, DROPS.len() as u64));
                    true
                }
            }
        } else {
            false
        };
        let [camera, _, _, forward] = rendered_camera(n).ok_or("Missing gameplay camera")?;
        let yaw = (-forward[0]).atan2(forward[1]);
        let pitch = forward[2].clamp(-1., 1.).asin();
        let mut pad = Pad::default();
        if t >= BOARD {
            if last < BOARD {
                reset_movement(n, self.ped);
            }
            if t < BOARD + 0.4 {
                pad.buttons = PAD_Y;
            }
            controls(Some(pad));
            return Ok(());
        }
        if t < EXIT as f32 + 0.15 {
            pad.left_trigger = 0.5;
        } else if t < 49.61 {
            pad.buttons = PAD_Y;
        } else if charge {
            pad.buttons = PAD_X;
        } else if DETONATIONS
            .into_iter()
            .any(|start| (last < start && t >= start) || (start..start + 0.09).contains(&t))
        {
            pad.buttons = PAD_DPAD_RIGHT;
            // mac: every tick the detonation's button is down: what the title
            // says is in the hand and whether it reloads (a run of
            // 22 December ignited the car, two with the same schedule did not).
            tracing::info!(
                t,
                tick_s = t - last,
                weapon = current(n, self.ped),
                c4_in_hand = current(n, self.ped) == C4,
                reloading = flag(n, Native::IsReloading, &self.ped),
                "Rush hour: detonation button down"
            );
        }
        let Some((movement, mut look)) = direction(t, at) else {
            controls(Some(pad));
            return Ok(());
        };
        // mac (`crossing_hold`): while the schedule stands at the crossing the
        // player stands too. There he runs to a point, not by the clock: left
        // to run through a wait he would be further down the road than the
        // schedule has him, and the next charge would be dropped past its
        // place. (By the car his targets are the moments' own: he stands by
        // himself.)
        // (The schedule stands: its seconds went on by less than any tick's length.)
        let movement = if crossing && t - last < 0.005 { Movement::Stop } else { movement };
        if toss {
            pad.right_trigger = 1.;
        }
        let burst = BURSTS
            .into_iter()
            .find(|&(aim, _, end)| (aim..end).contains(&t));
        let aim = (60.0..61.35).contains(&t) || (62.15..69.6).contains(&t) || burst.is_some();
        if (DRAW..73.7).contains(&t) && flag(n, Native::DoesEntityExist, &car) {
            look = n.coords(car);
            look[2] += if t < DETONATE {
                0.12
            } else if t < 72.65 {
                0.16
            } else {
                0.4
            };
        }
        if (86.4..89.25).contains(&t) {
            look = [-448., -189., 0.42];
        }
        if (VOLLEY..92.).contains(&t) {
            let officer = self.police.track(n, self.ped, t, camera, look);
            if let Some((_, start, _)) = burst {
                look = officer.unwrap_or(look);
                if t >= start && (t - start) % 0.49 < 0.14 {
                    pad.right_trigger = 1.;
                }
            }
        }
        if aim {
            pad.left_trigger = 1.;
            if (VOLLEY..68.8).contains(&t) && (t - VOLLEY) % 0.316 < 0.14 {
                pad.right_trigger = 1.;
            }
        }
        let [a, b] = self.ped;
        if let Movement::Sprint(..) = movement {
            call(n, Native::MinMove, &[a, b, f(2.1)], 0);
            call(n, Native::SetMoveBlend, &[a, b, f(2.2)], 0);
        } else {
            reset_movement(n, self.ped);
        }
        let (x, y, strength) = match movement {
            Movement::Walk(x, y, strength) => (x, y, strength),
            Movement::Sprint(x, y) => (x, y, 1.),
            Movement::Stop => (at[0], at[1], 0.),
        };
        let (dx, dy) = (x - at[0], y - at[1]);
        let scale = strength / dx.hypot(dy).max(1.45);
        let (s, c) = yaw.sin_cos();
        pad.left_x = (dx * c + dy * s) * scale;
        pad.left_y = (-dx * s + dy * c) * scale;
        let [dx, dy, dz] = std::array::from_fn(|i| look[i] - camera[i]);
        let axis = |error: f32, gain: f32| {
            if error.abs() < 0.009 {
                0.
            } else {
                (0.21 + gain * (error.abs() - 0.009))
                    .min(0.94)
                    .copysign(error)
            }
        };
        // mac (`LOOK_WITHIN`): whether the camera is on the look, for the next tick's button.
        self.aligned = turn(yaw - (-dx).atan2(dy)).abs() <= LOOK_WITHIN;
        // mac: in a hold the scenario's seconds stand; the sticks' filter goes by the others.
        let alpha = 1. - (-(t - last).max(now - self.last_now) * 16.).exp();
        self.last_now = now;
        let horizontal = axis(turn(yaw - (-dx).atan2(dy)), if aim { 3.2 } else { 1.5 });
        let vertical = axis(dz.atan2(dx.hypot(dy)) - pitch, 2.1);
        self.stick.x += (horizontal - self.stick.x) * alpha;
        self.stick.y += (vertical - self.stick.y) * alpha;
        pad.right_x = self.stick.x;
        pad.right_y = self.stick.y;
        controls(Some(pad));
        Ok(())
    }
}

// mac: the charges at the crossing go by the title's count too (the
// source's `crossing_press`, three buttons at `CROSSING` and one more at
// `RETRY` while one was missing, is gone). By the times the title took on
// 22 December to count a charge after its button, 1.1 to 1.8 s: with none
// lost the third is counted by 84.1 s at the latest, 1.5 s before the
// source's check at `REDRAW`; with one button lost (`GIVE_UP` in place of a
// count) by 84.4 s where the title counts in 1.1 s, and by 86.5 s, after the
// check, where it counts in 1.8 s: one loss is covered while a count takes
// less than 1.5 s (the third is counted 3.0 s and three counts after the
// first button: 81.08 s + 3 counts).
#[test]
fn rush_hour_crossing_charges_fit_before_the_check() {
    // (The buttons of three charges, each counted `count` after its button;
    // `lost`: the first button is never counted. Gives when the third is.)
    let third = |count: f32, lost: bool| {
        let (mut press, mut used, mut counted, mut done) = (None, 0u64, 0f32, None);
        let mut pending: Option<f32> = None;
        let mut first = lost;
        let mut t = CROSSING[0];
        while t < REDRAW + 2. && done.is_none() {
            let asked = CROSSING.iter().filter(|&&start| t >= start).count() as u64;
            if pending.is_some_and(|at| t >= at) {
                (pending, used, counted) = (None, used + 1, t);
                if used == 3 {
                    done = Some(t);
                }
            }
            let (_, next) = charge_button(asked, used, press, counted, t);
            if next.is_some_and(|new| press != Some(new)) {
                // (A new button: counted `count` later, unless it is the lost one.)
                if first {
                    first = false;
                } else {
                    pending = Some(t + count);
                }
            }
            press = next;
            t += 0.02;
        }
        done.unwrap_or(f32::INFINITY)
    };
    assert!(third(1.1, false) < REDRAW - 2.5 && third(1.8, false) < REDRAW - 1.4);
    assert!(third(1.1, true) < REDRAW - 1.0 && third(1.4, true) < REDRAW);
    assert!(third(1.8, true) > REDRAW);
    // (The source's one more button stood before the check, as ours do.)
    assert!(RETRY < REDRAW);
}

// mac (`crossing_hold`): the schedule waits after each charge of the
// crossing while the title has not counted it, up to the source's check;
// what is counted is not waited for; and before the charges are taken
// (the count is the car's then) and from the check on there is no wait.
#[test]
fn rush_hour_crossing_waits_for_the_titles_count() {
    let after = |i: usize| CROSSING[i] + HOLD_AFTER;
    assert_eq!(crossing_hold(after(0) - 0.01, 0), None);
    assert_eq!(crossing_hold(after(0), 0), Some(after(0)));
    assert_eq!(crossing_hold(REDRAW - 0.01, 0), Some(after(0)), "until the check");
    assert_eq!(crossing_hold(REDRAW, 0), None, "the check is the source's");
    // The first counted: nothing until the second's moment; all three counted: nothing.
    assert_eq!(crossing_hold(after(0) + 0.2, 1), None);
    assert_eq!(crossing_hold(after(1), 1), Some(after(1)));
    assert_eq!(crossing_hold(after(2) + 1., 2), Some(after(2)));
    assert_eq!(crossing_hold(after(2) + 1., 3), None);
    // By the car (before `FLEE`) the count is the car's five: no moment of the crossing is in reach.
    assert!((0..=5).all(|used| crossing_hold(TOSS, used).is_none()));
    // Every moment is one the caller asks at when a tick steps over it, and the button is held less long than the wait begins after.
    assert!((0..3).all(|i| hold_moments().any(|moment| moment == after(i))));
    assert!(HOLD_AFTER > PRESS && after(2) < REDRAW);
}

// mac (`Stance`): the fall of 22 December (2.44 to 1.64 m in a third of a
// second, up again two seconds later) is "down" and then "up"; a run down a
// slope, a step taken slowly and a run after a drop are not.
#[test]
fn rush_hour_knows_the_player_down_by_his_height() {
    let mut stance = Stance::default();
    let mut now = 0f32;
    let mut at = [0f32, 0., 2.44];
    let mut step = |stance: &mut Stance, dx: f32, dz: f32, ticks: usize| {
        let mut down = false;
        for _ in 0..ticks {
            now += 0.05;
            at[0] += dx;
            at[2] += dz;
            down = stance.note(at, now);
        }
        down
    };
    // Standing, then a run down a slope of one in five at 7 m/s: on his feet.
    assert!(!step(&mut stance, 0., 0., 10));
    assert!(!step(&mut stance, 0.35, -0.07, 40));
    assert!(!step(&mut stance, 0., 0., 20));
    // The fall: 0.8 m in 0.3 s, lying for 1.5 s.
    assert!(step(&mut stance, 0.02, -0.8 / 6., 6));
    assert!(step(&mut stance, 0., 0., 30));
    // Up again: within a quarter of a metre of the standing height.
    assert!(step(&mut stance, 0., 0.1, 5));
    assert!(!step(&mut stance, 0., 0.1, 3));
    // A step of 0.3 m down taken slowly, then standing: not down, and the height is taken after a second.
    assert!(!step(&mut stance, 0.02, -0.1, 3));
    assert!(!step(&mut stance, 0., 0., 25));
    assert!(!step(&mut stance, 0.02, -0.1, 3));
    // Thrown 0.7 m lower and running on from there: down, then on his feet after half a second of the run.
    assert!(step(&mut stance, 0.05, -0.35, 2));
    assert!(step(&mut stance, 0.35, 0., 9));
    assert!(!step(&mut stance, 0.35, 0., 3));
    assert!(BURST_HOLDS[0] > DETONATE && BURST_HOLDS[1] > SECOND && BURST_HOLDS[0] < BURSTS[0].0);
}

// mac: a charge's button waits for the title's count of the one before. The
// times are the run's of 22 December (u1): counted 1.8 s after the first
// button.
#[test]
fn rush_hour_charges_go_by_the_titles_count() {
    // The first one the schedule asks for: pressed, and held for `PRESS`.
    let (down, press) = charge_button(1, 0, None, 0., 52.8);
    assert_eq!((down, press), (true, Some((52.8, 0))));
    assert!(charge_button(1, 0, press, 0., 53.3).0);
    assert_eq!(charge_button(1, 0, press, 0., 53.4), (false, press));
    // The schedule asks for the second (54.5 s) while the first is not counted: no button.
    assert_eq!(charge_button(2, 0, press, 0., 54.55), (false, press));
    // Counted at 54.61: not at once, then the second.
    assert_eq!(charge_button(2, 1, press, 54.61, 54.7), (false, press));
    assert_eq!(charge_button(2, 1, press, 54.61, 54.95), (true, Some((54.95, 1))));
    // Never counted: once more after `GIVE_UP`, not before.
    assert!(!charge_button(1, 0, press, 0., 55.1).0);
    assert_eq!(charge_button(1, 0, press, 0., 55.25), (true, Some((55.25, 0))));
    // All the schedule asked for are counted: nothing more.
    assert_eq!(charge_button(2, 2, Some((54.95, 1)), 56.3, 57.), (false, None));
    assert!(HOLD_AFTER > PRESS && DROPS[3] + HOLD_AFTER < TOSS - 0.5 && TOSS_BY < DRAW && TOSS_BY < 61.35);
}

enum Movement {
    Stop,
    Walk(f32, f32, f32),
    Sprint(f32, f32),
}

fn direction(t: f32, at: [f32; 3]) -> Option<(Movement, [f32; 3])> {
    use Movement::*;
    Some(match t {
        ..51.65 => return None,
        ..PLANT => (Walk(-445., -149.6, 0.66), [-444., -172., 0.]),
        ..54.5 => (Stop, [-459., -160., 0.]),
        ..56.6 => (Walk(-440., -154., 1.), [-435., -175., 1.]),
        ..59.1 => (Sprint(-444., -166.), [-445., -201., 1.]),
        ..59.95 => (Walk(-446., -167., 1.), [-464., -156., 1.]),
        ..DRAW => (Walk(-446.4, -167., 0.94), [-438., -146., 0.]),
        ..62.15 => (Walk(-446.4, -167., 0.94), STOP),
        ..VOLLEY => (Walk(-446.6, -165., 0.78), STOP),
        ..68.8 => (Walk(-447.4, -167., 0.68), STOP),
        ..69.6 => (Walk(-448.2, -168., 0.85), STOP),
        ..DETONATE => (Walk(-448.5, -169., 0.9), STOP),
        ..72.65 => (Stop, STOP),
        ..73.7 => (Walk(-450., -173., 1.), STOP),
        ..74.1 => (Walk(-449.7, -173.5, 0.86), [-445., -143., 2.]),
        ..FLEE => (Walk(-449.5, -175., 0.86), [-445., -143., 2.]),
        ..78.75 => (Walk(-449., -182., 1.), [-480., -180., 1.]),
        ..84.8 => {
            let pace = if at[1] > -200. {
                Sprint(-448., -209.)
            } else {
                Walk(-447., -209., 1.)
            };
            (pace, [-446., -221., 0.])
        }
        ..86.4 => (Walk(-447., -209., 1.), [-481., -206., 0.]),
        ..88. => (Walk(-447., -209., 0.74), [-444., -173., 2.]),
        ..88.85 => (Walk(-447., -212., 0.66), [-444., -170., 2.]),
        ..92. => (Walk(-447., -216., 0.7), [-444., -170., 2.]),
        ..93.65 => (Walk(-447., -219., 1.), [-480., -225., 1.]),
        ..98.45 => {
            let x = if at[1] > -227. { -450.15 } else { -449.25 };
            let y = at[1] - 4.5;
            let pace = if at[1] >= target(t)[1] - 1. {
                Sprint(x, y)
            } else {
                Walk(x, y, 1.)
            };
            (pace, [x, -265., 0.])
        }
        ..99.85 => (Sprint(-444.2, -244.8), [-444., -254., 1.]),
        _ => (Walk(-445.15, -248.35, 1.), [-446., -257., 1.]),
    })
}
