// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted for VODKA from PengVIn 786830e6, pengvin-loader/src/route/rush_hour.rs.
// Copyright the PengVIn contributors.

use std::f32::consts::{FRAC_PI_2, PI, TAU};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::downtown::{self, Spawning};
use super::{
    BENCHMARK_CLOCK, BENCHMARK_WEATHER, DRIVE, DURATION, EXIT, GETAWAY, Native, Natives, PAD_A,
    PAD_LEFT_SHOULDER, PAD_Y, Pad, Ped, WARMUP, World, cells, distance, read, rendered_camera,
    vector,
};

mod gear;
mod lane;
mod pursuit;

use pursuit::Pursuit;

pub(super) const START: [f32; 3] = [-736., -6.7, -0.2];
const TEMPESTA: u64 = 0xC5DF_EB18_0225_A12A;
const THRAX: u64 = 0x9861_6824_B640_027A;
const PICKUP: [f32; 3] = [-446.95, -248.2, 2.4];
const APPROACH: f32 = 96.;
const LAUNCH: f32 = GETAWAY as f32;
const FAST_KMH: f32 = 300.;
const FAST_SECONDS: u32 = 12;
const CAR: [f32; 3] = [-792.8, -17.5, 2.15];
const DOOR: [f32; 3] = [-794.45, -17.35, 2.2];
const APPROACH_SPRINT_END: f32 = 12.95;
// A missed first pass or sprint recoil can delay reaching the door until
// 15.02 s. Keep steering and accepting Y until 15.4 s, leaving 2.4 s for
// normal entry without shifting the drive or forcing a seat change.
const BOARDING_CUTOFF: f32 = 15.4;
// mac: how long the entry waits for the title to say the player sprints no
// more (from `APPROACH_SPRINT_END`); then it is pressed as the source does.
const SPRINT_WAIT_END: f32 = 14.2;
// mac: the last sprint (from 11.1 s) ends this far from the driver's door,
// if that comes before its time (`APPROACH_SPRINT_END`). In four runs of
// 22 December the title went on saying "sprinting" for about 1.5 s of the
// game's time after the sprint was let go, 2.9 to 3.3 m from the door: in
// one of them the player, told to stand, ran 2.3 m past the door and ended
// behind the car. 1.5 s at the 4.5 m/s he is moved at is 6.75 m.
const SPRINT_OFF: f32 = 7.;
// mac (`VICTORY_RUSH_CLOCK=game` alone): where the schedule waits for the
// boarding, and for how long at most in all. Before the last moment a press
// is taken while none was made (the player is still on his way to the
// door), and before the drive while he is not in the car yet (the entry is
// playing). The wait is taken out of the scenario's seconds
// (`clock::Clock::hold`) and said, so the counted part stays 150 s of them.
const HOLD_UNPRESSED: f32 = BOARDING_CUTOFF - 0.1;
const HOLD_ENTRY: f32 = DEPARTURE - 0.1;
const HOLD_MOST: f32 = 6.;
// mac: the same before the second car's launch; and the most the schedule
// is held: for the boarding (both cars), and for the C4 charges.
const LAUNCH_HOLD: f32 = LAUNCH - 0.1;
// (And for the pistol and the explosions: `pursuit`.)
// (And for the player on his feet before each of the two bursts, 2 s each:
// an explosion sometimes throws him down; `pursuit::Stance`.)
// (And for the charges at the crossing, 3 s in all, the owner's word of 22
// December: `pursuit::crossing_hold`. One button the title does not count
// takes 2.9 s of it, the repeat's 2.4 s and the count; the charges after it
// then go by the schedule with no wait, and by the times of that day's run
// the third is still counted 1.9 s before the source's check.)
const HOLD_MOST_OF: [f32; 7] = [HOLD_MOST, 8., 1.5, 1.5, 2., 2., 3.];
const HOLD_FOR: [&str; 7] = [
    "the boarding",
    "the C4 charges",
    "the pistol",
    "the first charge's place",
    "the player on his feet before the first burst",
    "the player on his feet before the second burst",
    "the C4 charges at the crossing",
];
const HOLD_WHY: [&str; 7] = [
    "the player is not in the car yet",
    "the title has not counted the C4 charges yet",
    "the pistol is not in the hand with its clip read yet",
    "the player has not come to the first charge's point yet",
    "the player is down (his height is more than 0.5 m under his standing height) before the first burst",
    "the player is down (his height is more than 0.5 m under his standing height) before the second burst",
    "the title has not counted the C4 charges at the crossing yet",
];

/// mac: the moment of the schedule to hold at, at `t`, while the player is
/// not in the car (`pressed`: the entry's button has been pressed).
fn boarding_hold(t: f32, pressed: bool) -> Option<f32> {
    if !pressed && t >= HOLD_UNPRESSED {
        Some(HOLD_UNPRESSED)
    } else if pressed && t >= HOLD_ENTRY {
        Some(HOLD_ENTRY)
    } else {
        None
    }
}

/// mac: the wait of the schedule at a tick that came from `last` to `t`
/// (the scenario's seconds; `t` not yet taken back by a hold): its moment
/// and what it is for. `wait_at` says what is waited for at a moment;
/// `holding`: the moment a hold going on stands at; `moments`: where waits
/// begin.
///
/// Why not `wait_at(t)` alone: a wait's window is from its moment to the
/// action it stands before, 0.05 to 0.1 s for most, and a tick is 0.05 to
/// 0.13 s and more. In a hold every tick ends its length past the moment:
/// one longer than the window ended past the window, the wait was taken for
/// over, and the action's check failed (a run of 22 December: held at
/// 104.9 s for the second car, a tick of 0.105 s, "Missed the driver's
/// seat" at 105.0 with 5.7 of its 6 s unused). And a tick that stepped
/// over the whole window never began the wait. So it is asked at the
/// moment a hold stands at, at every moment the tick stepped over, and at
/// `t`; the earliest wait found is the one.
fn held_at(
    holding: Option<f32>,
    last: f32,
    t: f32,
    moments: impl Iterator<Item = f32>,
    wait_at: impl Fn(f32) -> Option<(f32, usize)>,
) -> Option<(f32, usize)> {
    holding
        .into_iter()
        .chain(moments.filter(|&moment| last < moment && moment <= t))
        .chain([t])
        .filter_map(wait_at)
        .min_by(|a, b| a.0.total_cmp(&b.0))
}

#[test]
fn rush_hour_a_long_tick_neither_ends_a_wait_nor_steps_over_it() {
    // The second car: waited for from 104.9 s, checked at 105.0 s.
    let in_car = std::cell::Cell::new(false);
    let wait_at = |t: f32| ((LAUNCH_HOLD..LAUNCH).contains(&t) && !in_car.get()).then_some((LAUNCH_HOLD, 0));
    let moments = || [LAUNCH_HOLD].into_iter();
    // A tick of 0.13 s over the whole window: the wait begins.
    assert_eq!(held_at(None, LAUNCH - 0.12, LAUNCH + 0.01, moments(), wait_at), Some((LAUNCH_HOLD, 0)));
    // In the hold a tick of 0.13 s ends past the window: the wait goes on (asking at the tick's end alone gives none).
    assert_eq!(wait_at(LAUNCH_HOLD + 0.13), None);
    assert_eq!(held_at(Some(LAUNCH_HOLD), LAUNCH_HOLD, LAUNCH_HOLD + 0.13, moments(), wait_at), Some((LAUNCH_HOLD, 0)));
    // He is in: no wait, whatever the tick.
    in_car.set(true);
    assert_eq!(held_at(Some(LAUNCH_HOLD), LAUNCH_HOLD, LAUNCH_HOLD + 0.13, moments(), wait_at), None);
    assert_eq!(held_at(None, LAUNCH - 0.12, LAUNCH + 0.01, moments(), wait_at), None);
    // Two waits stepped over in one tick: the earlier one.
    let both = |t: f32| if t < 10.05 { Some((10., 1)) } else { Some((10.1, 2)) };
    assert_eq!(held_at(None, 9.9, 10.3, [10.1, 10.].into_iter(), both), Some((10., 1)));
    // Every moment a wait of the charges, the pistol and the bursts begins at is among the moments.
    assert!(pursuit::hold_moments().count() >= 12);
    // The crossing's first charge, not counted: a tick of 0.13 s over its moment begins the wait, and
    // one of 0.13 s in the hold does not end it; counted, the wait is over at once.
    let after = pursuit::CROSSING_FIRST_HOLD;
    let counted = std::cell::Cell::new(0u64);
    let crossing = |t: f32| pursuit::crossing_wait(t, counted.get());
    assert_eq!(held_at(None, after - 0.05, after + 0.08, pursuit::hold_moments(), crossing), Some((after, 6)));
    assert_eq!(held_at(Some(after), after, after + 0.13, pursuit::hold_moments(), crossing), Some((after, 6)));
    counted.set(1);
    assert_eq!(held_at(Some(after), after, after + 0.13, pursuit::hold_moments(), crossing), None);
    // The crossing's wait may take 3 s in all (the owner's word), a limit of its own.
    assert_eq!((HOLD_MOST_OF[6], HOLD_FOR[6]), (3., "the C4 charges at the crossing"));
}

/// mac: where to walk to get to the driver's door from `at`. The car stands
/// nose to the north with the driver's door on its west side; the player
/// comes down that side from the north. Past the door and not out on the
/// driver's side (behind the car, or close along it), the straight way to
/// the door is through the car's corner (a run of 22 December ended there,
/// at the boot): first out to the west of the door's line, then to the door.
fn door_route(at: [f32; 3]) -> [f32; 3] {
    if at[1] < DOOR[1] - 1. && at[0] > DOOR[0] - 0.6 {
        [DOOR[0] - 1.3, at[1].max(DOOR[1] - 2.6), DOOR[2]]
    } else {
        DOOR
    }
}

/// mac: whether `at` is at the driver's door: in the source's reach of it,
/// and not on the car's side of the door's line (the boot is 2.9 m from the
/// door, out of reach; this says it by the side as well).
fn at_the_door(at: [f32; 3]) -> bool {
    distance(at, DOOR) <= 1.35 && at[0] <= DOOR[0] + 0.6
}
const DEPARTURE: f32 = DRIVE as f32 - 0.2;
const PARK: f32 = EXIT as f32 - 0.4;
const STOP: [f32; 3] = [-446.9, -149., 2.2];

static ACTIVE: AtomicBool = AtomicBool::new(false);
static PAD: Mutex<Option<Pad>> = Mutex::new(None);

pub fn driver_pad() -> Option<Pad> {
    if !ACTIVE.load(Ordering::Acquire) {
        return None;
    }
    *PAD.lock().unwrap_or_else(|e| e.into_inner())
}

fn controls(value: Option<Pad>) {
    *PAD.lock().unwrap_or_else(|e| e.into_inner()) = value;
    ACTIVE.store(value.is_some(), Ordering::Release);
}

#[derive(Clone, Copy)]
struct Point {
    time: f32,
    at: [f32; 3],
    velocity: [f32; 2],
}

const fn point(time: f32, x: f32, y: f32, z: f32, vx: f32, vy: f32) -> Point {
    Point {
        time,
        at: [x, y, z],
        velocity: [vx, vy],
    }
}

const ROAD: &[Point] = &[
    point(DEPARTURE, CAR[0], CAR[1], 2.2, 0., 0.),
    point(20., -793.4, -7., 2.2, -0.2, 9.),
    point(23., -793.9, 31., 2.1, 0., 12.),
    point(24.5, -793.9, 48., 2.1, 0., 9.),
    point(26.3, -783., 58.3, 2.1, 10., 0.),
    point(29., -729., 61.2, 2.5, 30., 0.5),
    point(32., -624., 62.6, 2.7, 40., 0.4),
    point(35., -535., 63., 2.6, 20., -0.7),
    point(37.5, -497., 61.1, 2.5, 10., 0.8),
    point(39.2, -486.8, 50., 2.5, 1., -11.),
    point(42., -475., -12., 2.4, 6., -30.),
    point(44., -461.8, -74., 2.2, 6.1, -29.),
    point(46., -451.5, -124., 2.2, 3.9, -19.),
    point(48.68, STOP[0], STOP[1], STOP[2], 0.14, -0.78),
    point(49.1, -446.84, -149.3, 2.1, 0.14, -0.7),
];

const HIGHWAY: &[Point] = &[
    point(LAUNCH, PICKUP[0], PICKUP[1], PICKUP[2], 0., 0.),
    point(106.9, -443.4, -262., 2.5, 1.55, -15.28),
    point(108.32, -442.6, -289., 2.6, 0.47, -19.91),
    point(109.71, -442.75, -312.1, 2.6, -2.03, -11.93),
    point(110.51, -446.1, -319.2, 2.6, -6.62, -6.28),
    point(111.38, -454.3, -322.8, 2.6, -12.08, -2.19),
    point(113.08, -484., -322.9, 2.2, -23.36, 0.77),
    point(113.98, -507., -323.6, 2.4, -26.57, -3.61),
    point(115.02, -535., -329.4, 2.6, -27.83, -4.73),
    point(115.62, -552., -331.2, 2.6, -28.49, -1.65),
    point(116.22, -569., -332.1, 2.7, -28.21, -2.17),
    point(117.34, -601., -336.8, 3.3, -29.44, -5.48),
    point(118.35, -632., -342.1, 6.6, -31.95, -4.28),
    point(119.49, -670., -345.4, 11.9, -34.67, -2.04),
    point(120.41, -703., -347., 15.2, -37.23, -1.41),
    point(121.17, -732., -347., 16.9, -38.77, 2.53),
    point(121.91, -761., -344., 18.8, -39.74, 3.55),
    point(122.58, -788., -341.7, 20.5, -40.81, 5.48),
    point(123.24, -815., -336., 22.5, -40.66, 10.78),
    point(124.2, -853., -325.3, 27.6, -38.29, 10.22),
    point(125.09, -886., -319.2, 31., -36.04, 2.17),
    point(125.78, -910., -320.7, 33.1, -32.94, -6.22),
    point(126.64, -936., -330.1, 33.9, -27.83, -15.67),
    point(127.53, -958.4, -348., 33.8, -22.02, -24.06),
    point(128.49, -975.7, -375., 33.7, -13.95, -32.54),
    point(129.69, -989., -420., 33.2, -10.55, -41.47),
    point(130.85, -1004., -471., 31.6, -15.97, -46.06),
    point(131.97, -1026.8, -524., 30.2, -25.55, -48.19),
    point(132.78, -1050., -564., 29.9, -30.47, -51.43),
    point(134.15, -1091.7, -642., 29.9, -29.42, -63.04),
    point(135.42, -1129., -729., 26.7, -31.13, -73.23),
    point(136.11, -1151.2, -781., 23.3, -32.32, -77.48),
    point(137.77, -1203., -916., 14.3, -30.81, -83.99),
    point(139.16, -1246., -1034., 11.1, -30.93, -85.45),
    point(140.85, -1298.5, -1179., 8.9, -31.52, -86.21),
    point(141.96, -1333.5, -1275., 10.1, -31.04, -86.71),
    point(143.41, -1377.2, -1401., 11.2, -29.62, -87.04),
    point(144.27, -1402.1, -1476., 10.5, -27.7, -87.5),
    point(145.14, -1426.1, -1552., 10.4, -29.21, -86.66),
    point(146.01, -1453.5, -1627., 10.9, -32.71, -86.56),
    point(146.86, -1481.13, -1701., 11.8, -31.95, -86.92),
    point(147.52, -1501.39, -1758., 10.6, -28.9, -85.84),
    point(148.18, -1518.52, -1815., 10.1, -22.43, -87.89),
    point(148.76, -1529.38, -1867., 10.1, -14.94, -90.96),
    point(149.23, -1534.91, -1910., 10.1, -8.56, -91.88),
    point(150.42, -1537.78, -2020., 10.1, 1.67, -92.93),
    point(151.33, -1536., -2105., 11.1, 0.99, -94.02),
    point(152.15, -1536., -2182., 14.1, 0., -93.),
];

fn road(t: f32) -> Point {
    let route = if t >= LAUNCH { HIGHWAY } else { ROAD };
    let k = route
        .partition_point(|p| p.time < t)
        .clamp(1, route.len() - 1);
    let (a, b) = (route[k - 1], route[k]);
    let seconds = b.time - a.time;
    let s = ((t - a.time) / seconds).clamp(0., 1.);
    let mut point = a;
    for i in 0..2 {
        let d = b.at[i] - a.at[i];
        let u = seconds * a.velocity[i];
        let v = seconds * b.velocity[i];
        let c = 3. * d - 2. * u - v;
        let e = u + v - 2. * d;
        point.at[i] += s * (u + s * (c + s * e));
        point.velocity[i] = (u + s * (2. * c + s * 3. * e)) / seconds;
    }
    point.at[2] += s * (b.at[2] - a.at[2]);
    point
}

const fn f(value: f32) -> u64 {
    value.to_bits() as u64
}

fn call(n: &Natives<'_>, native: Native, args: &[u64], results: usize) -> [u64; 2] {
    let result = n.call(native, &mut cells(args), args.len(), results);
    [result.0[0], result.0[1]]
}

fn flag(n: &Natives<'_>, native: Native, args: &[u64]) -> bool {
    call(n, native, args, 1)[0] & 255 != 0
}

fn rain(n: &Natives<'_>, value: f32) {
    call(n, Native::Rain, &[f(value)], 0);
}

/// mac: the seconds of the wall clock one minute of the title's clock is
/// taken to last. An assumption (the usual figure for this title's series):
/// neither our code nor the notes have the rate, and the scenario has no
/// native that reads the title's clock.
pub(super) const SECONDS_A_GAME_MINUTE: f32 = 2.;

/// mac: the seconds from the arrival at the place to the count's begin,
/// without the wait of `VICTORY_RUSH_SETTLE`: 31 s in a run of 22 December
/// with a settle of 15 s (3 s shown, the scenario's own things, its 4.5 s).
pub(super) const ARRIVAL_TO_COUNT: f32 = 16.;

/// mac: the hour the clock is set to at the arrival so that it shows the
/// scenario's hour ([`BENCHMARK_CLOCK`]) about when the count begins,
/// `ahead` seconds later: that many seconds of the title's clock earlier,
/// to the minute.
pub(super) fn hour_at_arrival(ahead: f32) -> (u32, u32) {
    let back = (ahead.max(0.) / SECONDS_A_GAME_MINUTE).round() as u32;
    let minutes = (BENCHMARK_CLOCK.0 * 60 + BENCHMARK_CLOCK.1 + 24 * 60 - back % (24 * 60)) % (24 * 60);
    (minutes / 60, minutes % 60)
}

/// mac: the hour, the weather and the rain of the scenario's start, set
/// once, at the arrival at the place (`super::State`'s wait), and nowhere
/// else: `Run::prepare` set them, after the wait, and the title changed the
/// time of day at the very start of the test (the owner, 22 December: set
/// at the arrival only, not twice). The three calls are the ones `prepare`
/// made. `ahead`: the seconds from here to the count's begin; gives the
/// hour and minute set ([`hour_at_arrival`]).
pub(super) fn start_world(n: &Natives<'_>, ahead: f32) -> (u32, u32) {
    let (hour, minute) = hour_at_arrival(ahead);
    n.set_clock(hour, minute);
    n.set_weather(downtown::joaat(BENCHMARK_WEATHER.as_bytes()));
    rain(n, 0.85);
    (hour, minute)
}

#[test]
fn rush_hour_sets_the_clock_earlier_by_the_wait() {
    // 31 s to the count at 2 s a minute: 16 minutes (15.5, rounded) before 17:45.
    assert_eq!(hour_at_arrival(ARRIVAL_TO_COUNT + 15.), (17, 29));
    // No settle: 8 minutes; no wait at all: the hour itself; over the hour's and the day's edge.
    assert_eq!(hour_at_arrival(ARRIVAL_TO_COUNT), (17, 37));
    assert_eq!(hour_at_arrival(0.), BENCHMARK_CLOCK);
    assert_eq!(hour_at_arrival(120.), (16, 45));
    assert_eq!(hour_at_arrival(2. * 60. * 18.), (23, 45));
}

// (mac: seen by `super` for `VICTORY_RUSH=scene`, which sets the densities each frame as a run does.)
pub(super) fn traffic(n: &Natives<'_>) {
    for native in [
        Native::SetPedDensityThisFrame,
        Native::SetScenarioPedDensityThisFrame,
        Native::SetVehicleDensityThisFrame,
        Native::SetRandomVehicleDensityThisFrame,
        Native::SetParkedVehicleDensityThisFrame,
    ] {
        let density = match native {
            Native::SetRandomVehicleDensityThisFrame | Native::SetVehicleDensityThisFrame => 0.38,
            _ => 1.,
        };
        call(n, native, &[f(density)], 0);
    }
}

fn velocity(n: &Natives<'_>, [a, b]: Ped, x: f32, y: f32) -> f32 {
    let [xy_before, z] = call(n, Native::GetEntityVelocity, &[a, b, u32::MAX as u64], 2);
    let [xy, _] = vector([x, y, 0.]);
    call(n, Native::SetEntityVelocity, &[a, b, xy, z], 0);
    f32::from_bits(xy_before as u32).hypot(f32::from_bits((xy_before >> 32) as u32))
}

/// The camera of the scenario's start: behind the player as the source
/// sets it while it settles (the same call, from one place). mac: also
/// from the arrival at the place on (`super::State`'s wait).
pub(super) fn start_camera(n: &Natives<'_>) {
    n.cam_relative(turn(FRAC_PI_2 - n.player_heading()), -0.06, 0.);
}

fn turn(radians: f32) -> f32 {
    (radians + PI).rem_euclid(TAU) - PI
}

fn nearby(n: &Natives<'_>, ped: Ped, kind: Native, mut visit: impl FnMut(Ped)) {
    let mut result = cells(&[]);
    let address = result.0.as_mut_ptr() as u64;
    let args = [ped[0], ped[1], address, u32::MAX as u64];
    let count = if kind == Native::NearbyPeds { 4 } else { 3 };
    call(n, kind, &args[..count], 0);
    let array = result.0[0];
    let mut header = [0u8; 40];
    if !read(array, &mut header) {
        return;
    }
    let count = u64::from_le_bytes(header[16..24].try_into().unwrap());
    if !(1..=512).contains(&count) {
        return;
    }
    let mut buf = [0u8; 16 * 48];
    let data = &mut buf[..16 * count.min(48) as usize];
    if !read(array.saturating_add(40), data) {
        return;
    }
    for item in data.chunks_exact(16) {
        let entity = [
            u64::from_le_bytes(item[..8].try_into().unwrap()),
            u64::from_le_bytes(item[8..].try_into().unwrap()),
        ];
        if entity != ped
            && entity != [0, 0]
            && call(n, Native::DoesEntityExist, &entity, 1)[0] & 0xff != 0
        {
            visit(entity);
        }
    }
}

struct Signal {
    time: f32,
    center: [f32; 2],
    entrance: [f32; 2],
}

const fn signal(time: f32, x: f32, y: f32, from_x: f32, from_y: f32) -> Signal {
    Signal {
        time,
        center: [x, y],
        entrance: [from_x, from_y],
    }
}

const GARAGE_APPROACH: Signal = signal(DEPARTURE, -795.75, -75.25, -812.59, -75.5);

const SIGNALS: &[Signal] = &[
    signal(20., -796., -8., -796., -24.),
    signal(30.7, -670., 60., -688., 60.),
    signal(38.2, -484., 65., -502., 62.),
    signal(43.1, -465., -47., -471., -22.),
    signal(110.4, -440.2, -320., -440.5, -300.8),
    signal(116.2, -569., -329.5, -551.3, -331.2),
];

#[derive(Default)]
struct Lights {
    next: f32,
    active: [Option<u64>; SIGNALS.len() + 1],
}

impl Lights {
    fn advance(&mut self, n: &Natives<'_>, t: f32) {
        if t < self.next {
            return;
        }
        self.next = t + 0.25;
        let signals = std::iter::once((&GARAGE_APPROACH, DEPARTURE + WARMUP))
            .chain(SIGNALS.iter().map(|signal| (signal, 12.)));
        for ((signal, lead), active) in signals.zip(&mut self.active) {
            let seconds = signal.time - t;
            if seconds < -2.5 {
                if let Some(id) = active.take() {
                    call(n, Native::ResetJunction, &[id], 0);
                }
            } else if seconds < lead && active.is_none() {
                let [x, y] = signal.center;
                let [a, b] = vector([x, y, 2.]);
                let mut id = 0u64;
                if call(n, Native::Junction, &[a, b, (&raw mut id) as u64], 1)[0] & 255 == 0
                    || id == 0
                {
                    continue;
                }
                let [x, y] = signal.entrance;
                let [a, b] = vector([x, y, 2.]);
                if call(
                    n,
                    Native::Green,
                    &[id, a, b, ((seconds + 3.) * 1000.) as u64],
                    1,
                )[0] & 255
                    != 0
                {
                    tracing::info!(t, id, at = signal.time, "Green light");
                    *active = Some(id);
                }
            }
        }
    }
}

#[derive(Default)]
struct Driver {
    speed: f32,
    fast_seconds: f32,
    peak_kmh: f32,
    contact: Option<(f32, f32)>,
}

impl Driver {
    // The entry animation can put the player at the seat at 17.8 s but
    // report the vehicle a few ticks later. Recheck only in the existing
    // 200 ms lead-in. Neither the route clock nor the 18 s drive moves.
    fn ready(
        last: f32,
        t: f32,
        at: [f32; 3],
        using_car: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        if (last < DRIVE as f32 || (last < LAUNCH && t >= LAUNCH)) && !using_car() {
            if (DEPARTURE..DRIVE as f32).contains(&t) {
                return Ok(false);
            }
            return Err(format!("Missed the driver's seat at {t:.1} s near {at:?}"));
        }
        Ok(true)
    }

    fn steer(&mut self, n: &Natives<'_>, car: Ped, t: f32, dt: f32, p: Point) {
        let (before, after) = drive(n, car, t, n.coords(car), p);
        if t >= DURATION {
            return;
        }
        if t >= LAUNCH {
            let kmh = before * 3.6;
            self.peak_kmh = self.peak_kmh.max(kmh);
            if kmh >= FAST_KMH {
                self.fast_seconds += dt.min(0.1);
            }
        }
        let force = f32::from_bits(call(n, Native::Impact, &car, 1)[0] as u32);
        let loss = self.speed - before;
        self.speed = after;
        if self.contact.is_some_and(|(start, _)| t - start > 0.2) {
            self.contact = None;
        }
        if force > 0. && self.contact.is_none() {
            self.contact = Some((t, 0.));
            tracing::info!(t, force, "Rush hour: contact");
        }
        let mut lost_speed = loss;
        if let Some((_, accumulated)) = &mut self.contact {
            *accumulated += loss.max(0.);
            lost_speed = *accumulated;
        }
        if lost_speed > 6. || self.contact.is_some() && lost_speed > 4. {
            // Keep the impact in the timing data and flag the drive for review.
            tracing::warn!(
                t,
                lost_kmh = lost_speed * 3.6,
                "Rush hour: route disturbance"
            );
            self.contact = None;
        }
    }
}

fn drive(n: &Natives<'_>, car: Ped, t: f32, at: [f32; 3], target: Point) -> (f32, f32) {
    let [a, b] = car;
    let [vx, vy] = target.velocity;
    let dx = (target.at[0] - at[0]) * 3.;
    let dy = (target.at[1] - at[1]) * 3.;
    let correction = 1. / (dx.hypot(dy) / 8.).max(1.);
    let [nx, ny] = road(t + 0.12).velocity;
    let heading = f32::from_bits(call(n, Native::GetHeading, &car, 1)[0] as u32);
    let yaw = turn((-nx).atan2(ny) - heading);
    let rotational = (yaw * 9.).clamp(-1.6, 1.6);
    call(
        n,
        Native::SetEntityAngularVelocity,
        &[a, b, 0, f(rotational)],
        0,
    );
    let (x, y) = (vx + dx * correction, vy + dy * correction);
    let before = velocity(n, car, x, y);
    let acceleration = (nx.hypot(ny) - vx.hypot(vy)) / 0.12;
    controls(Some(Pad {
        left_trigger: (-acceleration * 0.085).clamp(0., 0.9),
        right_trigger: (0.28 + acceleration * 0.09).clamp(0., 1.),
        left_x: (-yaw * 2.).clamp(-1., 1.),
        ..Pad::default()
    }));
    (before, x.hypot(y))
}

fn on_foot(t: f32) -> [f32; 3] {
    let stops = [
        (-WARMUP, START),
        (-6.65, [-736.8, -6.7, 0.7]),
        (-3., [-756.5, -6.55, 0.7]),
        (-2., [-759.5, -6.55, 0.7]),
        (0., [-768.8, -6.45, 0.75]),
        (3.35, [-786., -6.6, 2.4]),
        (4.6, [-790., -10., 2.4]),
        (10.9, [-790., -10., 2.4]),
        (12.35, [-794., -13.8, 2.4]),
        (13.95, DOOR),
    ];
    path(&stops, t)
}

fn path(stops: &[(f32, [f32; 3])], t: f32) -> [f32; 3] {
    for pair in stops.windows(2) {
        let ((a, from), (b, to)) = (pair[0], pair[1]);
        if t <= b {
            return std::array::from_fn(|k| {
                from[k] + (to[k] - from[k]) * ((t - a) / (b - a)).clamp(0., 1.)
            });
        }
    }
    stops.last().unwrap().1
}

fn ease(t: f32, start: f32, end: f32) -> f32 {
    let u = ((t - start) / (end - start)).clamp(0., 1.);
    u * u * (3. - 2. * u)
}

fn look(t: f32) -> (f32, f32) {
    let keys = [
        (-WARMUP, FRAC_PI_2, -0.06),
        (1.6, FRAC_PI_2, -0.095),
        (4.8, 2.54, -0.06),
        (6.2, 2.51, -0.036),
        (6.46, 2.52, -0.032),
        (7.72, 3.6, -0.076),
        (8.19, 3.605, -0.07),
        (9.42, 2.44, 0.084),
        (10.46, 2.43, 0.078),
        (12.1, 2.69, -0.19),
        (12.75, 2.76, -0.12),
        (14.6, 4.50, -0.115),
        (16.3, TAU - 0.085, -0.08),
    ];
    for pair in keys.windows(2) {
        let ((a, x, y), (b, u, v)) = (pair[0], pair[1]);
        if t <= b {
            let f = ease(t, a, b);
            return (x + (u - x) * f, y + (v - y) * f);
        }
    }
    (TAU - 0.085, -0.08)
}

#[derive(Default)]
struct LookStick {
    x: f32,
    y: f32,
    vault: Option<f32>,
    boarding: Option<f32>,
    retrying: bool,
    // mac: the last sprint was ended by the distance to the door (`SPRINT_OFF`).
    walking: bool,
}

impl LookStick {
    // Sprint recoil can move the player almost 3 m back from the door
    // after an ignored Y press. Retry only if back outside the entry area
    // and the game hasn't started using the car. Never force a seat change.
    fn recover_boarding(&mut self, t: f32, at: [f32; 3], using_car: impl FnOnce() -> bool) {
        if !self.retrying
            && t < BOARDING_CUTOFF
            && self.boarding.is_some_and(|start| t - start >= 0.6)
            && distance(at, DOOR) > 2.2
            && !using_car()
        {
            self.boarding = None;
            self.retrying = true;
            tracing::info!(t, ?at, "Rush hour: returning to the driver's door");
        }
    }

    // mac: `sprinting` is what the title says of the player at this tick. In
    // a run of 22 December 2026, at 15 frames a second, the title still said
    // "sprinting" on the first in-range tick after the sprint was let go: Y
    // at 13.22 s, 1.19 m from the door, started no entry and the player ran
    // 2 m past; after the one retry (14.87 s) he walked 9 m off at 2.8 m/s.
    // A guess, not a finding: the title takes no entry from a sprinting
    // player (the "ignored Y press" above). Whether the second press chose
    // another vehicle or the forced pace was never let go, that run does not
    // say (the "boarding" lines are there to tell); a repeat without any
    // change got in. So the entry starts on the first in-range tick on which
    // the title says he sprints no more, for a bounded time; the window and
    // the deadline are as they were.
    fn enter_car(&mut self, t: f32, at: [f32; 3], sprinting: bool) -> bool {
        // The sprint can reach the door at 13 s, then carry the player back
        // out of reach before 13.25 s. Start one normal entry on the first
        // in-range tick after releasing sprint. Keep the fixed seat deadline.
        if self.boarding.is_none()
            && !sprinting
            && (APPROACH_SPRINT_END..BOARDING_CUTOFF).contains(&t)
            && at_the_door(at)
        {
            self.boarding = Some(t);
            tracing::info!(t, ?at, "Rush hour: pressing Y at the driver's door");
        }
        self.boarding.is_some_and(|start| t - start < 0.4)
    }

    fn follow(&mut self, t: f32, dt: f32, forward: [f32; 3], pad: &mut Pad) -> f32 {
        let yaw = (-forward[0]).atan2(forward[1]);
        let pitch = forward[2].clamp(-1., 1.).asin();
        let (u, v) = look(t + 0.27);
        let axis = |error: f32, gain: f32| {
            let size = error.abs();
            if size < 0.015 {
                return 0.;
            }
            (0.19 + gain * (size - 0.015)).min(0.94).copysign(error)
        };
        let alpha = 1. - (-dt * 14.).exp();
        self.x += (axis(
            turn(yaw - u),
            if (4.7..11.).contains(&t) { 1.65 } else { 1.12 },
        ) - self.x)
            * alpha;
        self.y += (axis(v - pitch, 1.9) - self.y) * alpha;
        if (1.3..16.8).contains(&t) {
            pad.right_x = self.x;
            pad.right_y = self.y;
        }
        yaw
    }
}

fn reset_movement(n: &Natives<'_>, ped: Ped) {
    call(n, Native::ResetMove, &ped, 0);
    call(n, Native::ResetMinMove, &ped, 0);
}

fn walk(
    n: &Natives<'_>,
    ped: Ped,
    t: f32,
    at: [f32; 3],
    stick: &mut LookStick,
    dt: f32,
    forward: [f32; 3],
) {
    let mut input = Pad::default();
    let yaw = stick.follow(t, dt, forward, &mut input);
    let shots = [6.22, 8.02, 9.8, 10.35];
    let aim = (5.32..6.85).contains(&t) || (7.23..8.6).contains(&t) || (9.06..10.8).contains(&t);
    // mac: asked only in the window an entry may start in, while none has (see
    // `LookStick::enter_car`), and only up to `SPRINT_WAIT_END`: in the run of
    // 22 December the title said "sprinting" from the sprint's end to the
    // drive, so the wait for it to end is bounded; past the bound the button
    // is pressed in range as the source presses it (never worse than it).
    let sprinting = stick.boarding.is_none()
        && (APPROACH_SPRINT_END..SPRINT_WAIT_END).contains(&t)
        && call(n, Native::IsSprinting, &ped, 1)[0] & 255 != 0;
    if at[0] <= -757.7 && t < -0.6 && stick.vault.is_none() {
        stick.vault = Some(t);
        tracing::info!(?at, t, "Vaulting the gate");
    }
    if stick.vault.is_some_and(|start| t - start < 0.23) {
        input.buttons = PAD_A;
    }
    if aim {
        call(n, Native::PreserveClip, &[ped[0], ped[1], 1], 0);
        input.left_trigger = 1.;
        if shots.into_iter().any(|at| (at..at + 0.21).contains(&t)) {
            input.right_trigger = 1.;
        }
    } else if stick.enter_car(t, at, sprinting) {
        input.buttons |= PAD_Y;
    }

    // mac: at the door but still sprinting (see `enter_car`): stand, no stick
    // and no speed, until the title says the sprint is over, so that the
    // player does not run past the door; nothing else is commanded.
    if sprinting && stick.boarding.is_none() && distance(at, DOOR) <= 1.35 {
        if !aim {
            velocity(n, ped, 0., 0.);
        }
    } else if stick.boarding.is_none() && t < BOARDING_CUTOFF {
        // mac: past the door, round the car's corner (`door_route`).
        let to = if t >= APPROACH_SPRINT_END {
            door_route(at)
        } else {
            on_foot(t + 0.35)
        };
        let (dx, dy) = (to[0] - at[0], to[1] - at[1]);
        // mac: the last sprint ends by the distance to the door too (`SPRINT_OFF`).
        if !stick.walking && t >= 11.1 && distance(at, DOOR) <= SPRINT_OFF {
            stick.walking = true;
            if t < APPROACH_SPRINT_END {
                reset_movement(n, ped);
                tracing::info!(t, ?at, from_door = distance(at, DOOR), "Rush hour: the sprint ends by the distance to the door");
            }
        }
        let running = (-6.65..4.1).contains(&t) || ((11.1..APPROACH_SPRINT_END).contains(&t) && !stick.walking);
        let scale = (dx.hypot(dy) / if running { 6. } else { 4.5 })
            .max(0.35)
            .recip();
        let vx = if (-6.6..3.1).contains(&t) {
            (dx * scale).min(-2.)
        } else {
            dx * scale
        };
        let vy = dy * scale;
        let (s, c) = yaw.sin_cos();
        input.left_x = ((vx * c + vy * s) / 3.).clamp(-1., 1.);
        input.left_y = ((-vx * s + vy * c) / 3.).clamp(-1., 1.);
        if running {
            let length = input.left_x.hypot(input.left_y).max(0.01);
            input.left_x /= length;
            input.left_y /= length;
            call(n, Native::MinMove, &[ped[0], ped[1], f(2.1)], 0);
            call(n, Native::SetMoveBlend, &[ped[0], ped[1], f(2.2)], 0);
        }
        if !aim {
            velocity(n, ped, vx, vy);
        }
    }
    controls(Some(input));
}

pub(super) enum Step {
    Loading,
    Settling,
    Started,
    Playing(f32),
}

pub(super) struct Run {
    ped: Ped,
    waiting: Instant,
    checked: std::collections::HashSet<u64>,
    spawn: Option<(usize, Spawning)>,
    spawn_error: Option<String>,
    waiting_for: Option<&'static str>,
    car: Option<Ped>,
    getaway: Option<Ped>,
    // mac (`VICTORY_RUSH_CLOCK`): the scenario's clock from here on is
    // `super::clock::Clock` (the wall clock, as the source's `Instant`, or
    // the title's game timer); `last_wall` is the wall clock at the last
    // tick, for the line about a gap between ticks.
    started: Option<super::clock::Clock>,
    last_wall: f32,
    // mac: where the title's game timer stood while the wall clock went
    // (with either clock): the timer at the last tick, the standing going
    // on (s by the wall clock), and all of them ended (s, how many).
    last_game: Option<f32>,
    stood: f32,
    stood_in_all: (f32, u32),
    // mac (`VICTORY_RUSH_CLOCK=game`): the schedule's holds for the boarding:
    // seconds in all, and the one going on (its moment, the sum before it).
    // (`held`: for the boarding, both cars, and for the C4 charges; the one
    // going on: its moment, that sum before it, and which of the two.)
    held: [f32; 7],
    holding: Option<(f32, f32, usize)>,
    last: f32,
    next_check: f32,
    settled: Option<Instant>,
    driver: Driver,
    lane: lane::Lane,
    stick: LookStick,
    lights: Lights,
    pursuit: Pursuit,
    // mac: the boarding lines: the press they were last said for (its start;
    // NaN: none yet), when, and when the nearest vehicles were last said.
    boarding_said: Option<(f32, f32, f32)>,
}

impl Run {
    pub(super) fn prepare(n: &Natives<'_>) -> Self {
        let ped = n.player();
        // (mac: the hour, the weather and the rain are set at the arrival at
        // the place, once, and not here: `start_world`. The only way here is
        // from that arrival, `super::State`'s wait, after it has set them.)
        n.max_wanted_level(0);
        n.invincible(ped, true);
        n.request_collision(CAR);
        n.clear_area(CAR, 4.);
        for step in 1..=35 {
            n.clear_area(road(DEPARTURE + 0.27 * step as f32).at, 2.5);
        }
        controls(Some(Pad::default()));
        Self {
            ped,
            waiting: Instant::now(),
            checked: Default::default(),
            spawn: None,
            spawn_error: None,
            waiting_for: None,
            car: None,
            getaway: None,
            started: None,
            last_wall: 0.,
            last_game: None,
            stood: 0.,
            stood_in_all: (0., 0),
            held: [0.; 7],
            holding: None,
            last: -WARMUP,
            next_check: -WARMUP,
            settled: None,
            driver: Driver::default(),
            lane: lane::Lane::new(n),
            stick: LookStick::default(),
            lights: Lights {
                next: -WARMUP,
                ..Lights::default()
            },
            pursuit: Pursuit::new(n, ped),
            boarding_said: None,
        }
    }

    // mac: so that a missed seat can be read from the log. From the sprint's
    // end to the drive, about ten times a second: which vehicle the title
    // says the player uses (none, ours, another), his speed, and whether the
    // title says he sprints or runs (the run of 22 December: was the press
    // not taken, the forced pace not let go, or another vehicle chosen?).
    // And at each press of the button that enters, then once a second: the
    // four vehicles nearest to him (how far, where, which is ours); after
    // the press the scenario commands the player nothing, so where he goes
    // then is the title's own choice. Only asks; calls of the kinds the
    // once-a-second line already makes.
    fn say_boarding(&mut self, n: &Natives<'_>, car: Ped, t: f32, at: [f32; 3]) {
        if t < APPROACH_SPRINT_END - 0.05 {
            return;
        }
        let pressed = self.stick.boarding;
        let (of, last, last_near) = self.boarding_said.unwrap_or((f32::NAN, f32::MIN, f32::MIN));
        let new_press = pressed.is_some_and(|start| start != of);
        if !new_press && t - last < 0.1 {
            return;
        }
        let near_due = pressed.is_some() && (new_press || t - last_near >= 1.);
        self.boarding_said = Some((pressed.unwrap_or(f32::NAN), t, if near_due { t } else { last_near }));
        let [a, b] = self.ped;
        let using = call(n, Native::GetVehiclePedIsUsing, &[a, b, 0], 2);
        let [v, _] = call(n, Native::GetEntityVelocity, &[a, b, u32::MAX as u64], 2);
        tracing::info!(
            t,
            since_press = pressed.map(|start| t - start),
            from_door = distance(at, DOOR),
            uses = if using == [0, 0] { "none" } else if using == car { "ours" } else { "another" },
            speed = f32::from_bits(v as u32).hypot(f32::from_bits((v >> 32) as u32)),
            sprinting = call(n, Native::IsSprinting, &self.ped, 1)[0] & 255 != 0,
            running = call(n, Native::IsRunning, &self.ped, 1)[0] & 255 != 0,
            "Rush hour: boarding"
        );
        if near_due {
            let mut near: Vec<(f32, [f32; 3], bool)> = Vec::new();
            nearby(n, self.ped, Native::NearbyVehicles, |other| {
                let p = n.coords(other);
                near.push((distance(p, at), p, other == car));
            });
            near.sort_by(|x, y| x.0.total_cmp(&y.0));
            near.truncate(4);
            tracing::info!(t, ?at, nearest = ?near, "Rush hour: boarding: the nearest vehicles (m, place, ours)");
        }
    }

    fn spawn_car(&mut self, n: &Natives<'_>) -> Result<(), downtown::RouteError> {
        if let Some((thread, task)) = &mut self.spawn {
            // mac: what the wait stands on, every 2 s of it (the log alone).
            task.says_wait(*thread == n.script_thread());
            if *thread == n.script_thread()
                && let Some(car) = task.poll(n)?
            {
                self.spawn = None;
                self.checked.clear();
                if self.car.is_some() {
                    self.getaway = Some(car.0);
                } else {
                    self.car = Some(car.0);
                }
                let [a, b] = car.0;
                call(n, Native::LockState, &[a, b, 1], 0);
                call(n, Native::VehicleNeedsKeys, &[a, b, 0], 0);
                call(n, Native::VehicleNeverUnlocks, &[a, b, 0], 0);
                n.invincible(car.0, true);
                tracing::info!(at=?n.coords(car.0), "Rush hour: car created");
            }
        } else if let Ok(program) = downtown::current_program(n)
            && self.checked.insert(program)
            && let Ok(token) = downtown::vehicle_task_token(program)
        {
            let task = if self.car.is_none() {
                self.pursuit.equip(n, token);
                downtown::spawn_vehicle(n, TEMPESTA, CAR, 0., token)?
            } else {
                n.clear_area(PICKUP, 3.);
                downtown::spawn_vehicle(n, THRAX, PICKUP, PI, token)?
            };
            self.spawn = Some((n.script_thread(), task));
            tracing::info!(program, "Rush hour: creating car");
        }
        Ok(())
    }

    // mac: both clocks now (`None` until the run is ready), for the caller's
    // line at the counted part's end.
    pub(super) fn clocks(&self) -> Option<super::clock::Reading> {
        self.started.map(|clock| clock.read())
    }

    fn needs_car(&self) -> bool {
        self.car.is_none() || self.last >= 65. && self.getaway.is_none()
    }

    pub(super) fn needs_script(&mut self, n: &Natives<'_>) -> bool {
        if self.spawn_error.is_some() || !self.needs_car() {
            return false;
        }
        if let Err(e) = self.spawn_car(n) {
            self.spawn_error = Some(e.to_string());
            return false;
        }
        self.needs_car()
    }

    fn load(&mut self, n: &Natives<'_>) -> Result<Step, String> {
        let resource = if let Some(car) = self.car {
            if let Some(why) = downtown::scene_wait(n) {
                if why == "the gameplay camera" && self.waiting_for != Some(why) {
                    controls(Some(Pad {
                        left_y: 0.5,
                        ..Default::default()
                    }));
                }
                why
            } else if call(n, Native::HasCollisionLoadedAroundEntity, &car, 1)[0] & 0xff == 0 {
                "collision around the car"
            } else {
                let Some(settled) = self.settled else {
                    controls(Some(Pad::default()));
                    self.settled = Some(Instant::now());
                    return Ok(Step::Settling);
                };
                let delay = settled.elapsed().as_secs_f32();
                if (1.35..2.52).contains(&delay) {
                    controls(Some(Pad {
                        buttons: PAD_LEFT_SHOULDER,
                        right_y: 1.,
                        ..Default::default()
                    }));
                } else {
                    controls(Some(Pad::default()));
                    start_camera(n);
                }
                if delay < 4.5 {
                    return Ok(Step::Loading);
                }
                tracing::info!(player=?n.coords(self.ped), car=?n.coords(car), "Rush hour ready");
                rain(n, 0.);
                self.started = Some(super::clock::Clock::start(n.title_base()));
                return Ok(Step::Started);
            }
        } else if self.spawn.is_some() {
            "the car"
        } else {
            "a vehicle script"
        };
        self.settled = None;
        // mac: the camera stays the start's while the scenario's own things load (as from the arrival on).
        start_camera(n);
        if self.waiting_for != Some(resource) {
            self.waiting_for = Some(resource);
            tracing::info!(resource, "Rush hour: waiting");
        }
        if self.waiting.elapsed() > Duration::from_secs(30) {
            return Err(format!("Timed out waiting for {resource}"));
        }
        Ok(Step::Loading)
    }

    pub(super) fn tick(&mut self, n: &Natives<'_>, playing: bool) -> Result<Step, String> {
        if !playing || n.player() != self.ped {
            return Err("The player left gameplay".into());
        }
        if let Some(error) = self.spawn_error.take() {
            return Err(error);
        }
        let Some(started) = self.started else {
            traffic(n);
            return self.load(n);
        };
        // mac (`VICTORY_RUSH_CLOCK`): the seconds of the clock asked for (the
        // wall clock unless `game`); everything below goes by them: the
        // schedule, the step the pad and the driver get, and what the caller
        // cuts the counted part by.
        let now = started.read();
        let (mut elapsed, mut t) = (now.elapsed, now.elapsed - WARMUP);
        traffic(n);
        let first = self.car.expect("the car is ready");
        // mac (`VICTORY_RUSH_CLOCK=game` alone): the schedule waits for the
        // boarding (`boarding_hold`): while the player is not in the car the
        // scenario's seconds stand at the moment, `HOLD_MOST` s in all at
        // most; then the schedule goes on as the source's ("Missed the
        // driver's seat" where he is not in by the drive).
        // The same for the second car (before the launch, while he is not in
        // it; out of the same 6 s), and for the C4 charges, out of 8 s of
        // their own (`Pursuit::waits`: the title counts a charge 1.1 to
        // 1.8 s after its button, and the source's schedule checks the
        // count at fixed moments).
        if started.by_the_game() {
            let [a, b] = self.ped;
            let using = |car: Ped| call(n, Native::GetVehiclePedIsUsing, &[a, b, 0], 2) == car;
            let pressed = self.stick.boarding.is_some();
            // (What the schedule waits for at a moment `t` of its own, within what each wait may take.)
            let wait_at = |t: f32| {
                let wait = if t < DRIVE as f32 {
                    boarding_hold(t, pressed).filter(|_| !using(first)).map(|moment| (moment, 0))
                } else if (PARK..LAUNCH).contains(&t) {
                    self.pursuit.waits(t).or_else(|| {
                        (t >= LAUNCH_HOLD && !self.getaway.is_some_and(using)).then_some((LAUNCH_HOLD, 0))
                    })
                } else {
                    None
                };
                wait.filter(|&(_, which)| self.held[which] < HOLD_MOST_OF[which])
            };
            // mac: asked at the moment a hold going on stands at, and at every
            // moment a wait begins at that this tick stepped over, not at the
            // tick's end alone (`held_at`: a tick longer than a wait's window
            // ended the wait, or never began it).
            let moments = [HOLD_UNPRESSED, HOLD_ENTRY, LAUNCH_HOLD].into_iter().chain(pursuit::hold_moments());
            match held_at(self.holding.map(|(moment, ..)| moment), self.last, t, moments, wait_at) {
                Some((moment, which)) => {
                    let more = (t - moment).clamp(0., HOLD_MOST_OF[which] - self.held[which]);
                    if let Some(clock) = &mut self.started {
                        clock.hold(more);
                    }
                    (elapsed, t) = (elapsed - more, t - more);
                    if self.holding.is_none() {
                        self.holding = Some((moment, self.held[which], which));
                        tracing::info!(
                            t = moment,
                            "rush: schedule held: {} ({} s in all at most; VICTORY_RUSH_CLOCK=game)",
                            HOLD_WHY[which],
                            HOLD_MOST_OF[which]
                        );
                    }
                    self.held[which] += more;
                }
                None => {
                    if let Some((moment, before, which)) = self.holding.take() {
                        tracing::info!(
                            t = moment,
                            seconds = self.held[which] - before,
                            in_all = self.held.iter().sum::<f32>(),
                            "rush: schedule goes on after a hold for {}",
                            HOLD_FOR[which]
                        );
                    }
                }
            }
        }
        let car = if t >= APPROACH {
            self.getaway
                .filter(|id| flag(n, Native::DoesEntityExist, id))
                .ok_or("The getaway car is missing")?
        } else {
            first
        };
        let at = n.coords(self.ped);
        if t >= DURATION && self.last < DURATION {
            self.pursuit.finish()?;
            let seconds = self.driver.fast_seconds;
            tracing::info!(
                seconds,
                peak_kmh = self.driver.peak_kmh,
                "Rush hour: above 300 km/h"
            );
            if seconds < FAST_SECONDS as f32 {
                tracing::warn!(t, fast_seconds = seconds, "Rush hour: route disturbance");
            }
        }
        self.lights.advance(n, t);
        self.lane.reserve(n, self.ped, first, self.getaway, t);
        if (t >= 4.1 && self.last < 4.1)
            || (t >= APPROACH_SPRINT_END && self.last < APPROACH_SPRINT_END)
        {
            reset_movement(n, self.ped);
        }
        if t >= 10.8 && self.last < 10.8 {
            call(n, Native::PreserveClip, &[self.ped[0], self.ped[1], 0], 0);
        }
        let last = self.last;
        let dt = t - last;
        // mac: a gap between ticks is told by the wall clock whatever the
        // scenario's clock is (the game timer steps 1/15 s at most, and
        // would never show one); with the wall clock the line is the
        // source's, `dt` the same number.
        let wall_dt = now.wall - self.last_wall;
        self.last_wall = now.wall;
        if last >= 0. && wall_dt > 0.15 {
            tracing::info!(t, dt = wall_dt, clock_dt = dt, "Rush hour: gap between script ticks");
        }
        // mac: a standing of the title's game timer (it did not move from
        // the last tick to this one; the wall clock did): by the game's
        // clock the schedule stands with it, without a limit of its own and
        // with the once-a-second line silent, so each standing is said when
        // it ends, with its length by the wall clock (one of a quarter of a
        // second or more; shorter ones are in the sum alone), and the sum is
        // said when the run lets go (`release`). With the wall clock the
        // same lines say where the game stood under a schedule that went on.
        if let Some(game) = now.game {
            let stands = self.last_game.is_some_and(|before| game <= before);
            self.last_game = Some(game);
            if stands {
                self.stood += wall_dt;
            } else if self.stood > 0. {
                if self.stood >= 0.25 {
                    tracing::info!(t, seconds = self.stood, "rush: clock stood (the title's game timer, by the wall clock)");
                }
                self.stood_in_all = (self.stood_in_all.0 + self.stood, self.stood_in_all.1 + 1);
                self.stood = 0.;
            }
        }
        self.last = t;
        if last < 42. && t >= 42. {
            n.max_wanted_level(5);
        }
        let target = if t < DEPARTURE {
            let [_, _, _, forward] = rendered_camera(n).ok_or("Missing gameplay camera")?;
            if self.stick.boarding.is_none()
                && t < BOARDING_CUTOFF
                && !self.stick.vault.is_some_and(|start| t - start < 2.4)
                && [Native::IsPedJumping, Native::IsVaulting]
                    .into_iter()
                    .any(|kind| call(n, kind, &self.ped, 1)[0] & 255 != 0)
            {
                return Err(format!("The player jumped at {t:.1} s near {at:?}"));
            }
            let [a, b] = self.ped;
            self.stick.recover_boarding(t, at, || {
                call(n, Native::GetVehiclePedIsUsing, &[a, b, 0], 2) == car
            });
            walk(n, self.ped, t, at, &mut self.stick, dt, forward);
            self.say_boarding(n, car, t, at);
            on_foot(t)
        } else if (PARK..LAUNCH).contains(&t) {
            // mac: with the seconds that do not stand in a hold (the
            // scenario's plus what was held): its presses go by them.
            self.pursuit.tick(n, first, at, last, t, t + self.held.iter().sum::<f32>())?;
            pursuit::target(t)
        } else {
            // Forcing entry during the door animation caused a title write
            // to 0x88 at 17.6 s. Only drive after normal boarding, and reject
            // a missed entry instead of teleporting or shifting the timer.
            let goal = road(t);
            let [a, b] = self.ped;
            if Driver::ready(last, t, at, || {
                call(n, Native::GetVehiclePedIsUsing, &[a, b, 0], 2) == car
            })? {
                if last < LAUNCH && t >= LAUNCH {
                    self.driver = Driver::default();
                }
                self.driver.steer(n, car, t, dt, goal);
            } else {
                controls(Some(Pad::default()));
            }
            goal.at
        };
        if t >= DURATION {
            return Ok(Step::Playing(elapsed));
        }
        if t >= self.next_check {
            self.next_check = t.floor() + 1.;
            let [camera, _, _, forward] =
                rendered_camera(n).ok_or("The gameplay camera is missing")?;
            let mut traffic = 0;
            nearby(n, self.ped, Native::NearbyVehicles, |other| {
                if other != car && !self.lane.cleared.contains(&other) {
                    traffic += 1;
                }
            });
            let [a, b] = self.ped;
            let in_car = call(n, Native::GetVehiclePedIsUsing, &[a, b, 0], 2) == car;
            let driving = (DRIVE as f32..PARK).contains(&t) || t >= LAUNCH;
            tracing::info!(
                t,
                // mac: both clocks on the schedule's scale (seconds from
                // the count's start), whichever the scenario goes by; the
                // game's is absent where its timer was not found.
                wall = now.wall - WARMUP,
                game = now.game.map(|g| g - WARMUP),
                ?at,
                ?target,
                ?camera,
                ?forward,
                ?in_car,
                running = call(n, Native::IsRunning, &self.ped, 1)[0] & 255 != 0,
                sprinting = call(n, Native::IsSprinting, &self.ped, 1)[0] & 255 != 0,
                engine = in_car && call(n, Native::EngineRunning, &car, 1)[0] & 255 != 0,
                kmh = if in_car {
                    let [v, _] = call(
                        n,
                        Native::GetEntityVelocity,
                        &[car[0], car[1], u32::MAX as u64],
                        2,
                    );
                    3.6 * f32::from_bits(v as u32).hypot(f32::from_bits((v >> 32) as u32))
                } else {
                    0.
                },
                nearby = traffic,
                police_engaged = self.pursuit.police_engaged(),
                cleared = self.lane.cleared.len(),
                "Rush hour"
            );
            // A hitch at highway speed can put the car >10 m behind the
            // clock. Let the driver catch up without hiding the lost frames.
            // Invalid world state, a bad camera or the wrong seat still stop us.
            let valid = at
                .into_iter()
                .chain(camera)
                .chain(target)
                .all(|v| v.abs() <= 100_000.)
                && (0.99..=1.01).contains(&distance(forward, [0.; 3]))
                && traffic <= 144
                && distance(at, camera) <= 20.;
            if !valid
                || !downtown::visible(n, true)
                || (driving && !in_car)
                || ((53.0..APPROACH).contains(&t) && in_car)
            {
                return Err(format!(
                    "Gameplay diverged at {t:.1} s: player {at:?}, target {target:?}, camera {camera:?}, driving {in_car}"
                ));
            }
            let distance_m = distance(target, at);
            if distance_m > 10. {
                tracing::warn!(t, distance_m, "Rush hour: route disturbance");
            }
        }
        Ok(Step::Playing(elapsed))
    }

    pub(super) fn release(&mut self, n: &Natives<'_>) {
        // mac: the standings of the title's game timer, in all (one still
        // going on is counted in).
        if self.started.is_some() {
            let going = self.stood > 0.;
            tracing::info!(
                seconds = self.stood_in_all.0 + self.stood,
                times = self.stood_in_all.1 + u32::from(going),
                at = self.last,
                "rush: clock stood in all (the title's game timer, by the wall clock; the scenario's time when let go)"
            );
        }
        controls(None);
        for id in self.lights.active.iter().flatten() {
            call(n, Native::ResetJunction, &[*id], 0);
        }
        rain(n, -1.);
        let [a, b] = self.ped;
        let present = call(n, Native::DoesEntityExist, &self.ped, 1)[0] & 255 != 0;
        if present {
            reset_movement(n, self.ped);
            self.pursuit.restore(n);
            if (5.32..10.8).contains(&self.last) {
                call(n, Native::PreserveClip, &[a, b, 0], 0);
            }
        }
        for mut car in [self.car, self.getaway].into_iter().flatten() {
            if !flag(n, Native::DoesEntityExist, &car) {
                continue;
            }
            if present && call(n, Native::GetVehiclePedIsUsing, &[a, b, 0], 2) == car {
                call(n, Native::ClearPedTasks, &[a, b, 0, 0], 0);
            }
            n.invincible(car, false);
            call(n, Native::ReleaseEntity, &[(&raw mut car) as u64], 0);
        }
    }
}

#[test]
fn rush_hour_boarding_rechecks_until_drive_without_forcing_entry() {
    let seat = [-793.2006, -17.371868, 1.9452028];
    assert!(Driver::ready(17.76, 17.8, seat, || true).unwrap());
    assert!(!Driver::ready(17.76, 17.8, seat, || false).unwrap());
    assert!(!Driver::ready(17.8, 17.91, seat, || false).unwrap());
    assert!(Driver::ready(17.91, 17.96, seat, || true).unwrap());
    assert!(Driver::ready(17.96, 18., seat, || false).is_err());
    assert!(Driver::ready(17.76, 18.04, seat, || false).is_err());
    assert!(Driver::ready(18., 18.04, seat, || panic!("already checked")).unwrap());
    assert!(Driver::ready(LAUNCH - 0.04, LAUNCH, seat, || false).is_err());
}

#[test]
fn rush_hour_boarding_waits_for_the_door_and_presses_once() {
    let mut stick = LookStick::default();
    assert!(!stick.enter_car(12.94, DOOR, false));
    assert!(!stick.enter_car(13.3, START, false));
    assert!(stick.enter_car(13.35, DOOR, false));
    assert!(stick.enter_car(13.6, CAR, false));
    assert!(!stick.enter_car(13.9, DOOR, false));
    assert!(!stick.enter_car(14.1, DOOR, false));
    assert!(!LookStick::default().enter_car(15.4, DOOR, false));
}

// mac: the places of the runs of 22 December. Past the door, close along the
// car or behind it, the way is first out to the west of the door's line; the
// button is pressed at the door alone, never behind the car.
#[test]
fn rush_hour_boarding_goes_round_the_cars_corner_and_presses_at_the_door_alone() {
    // Coming down the driver's side from the north, and at the door: straight to it.
    assert_eq!(door_route([-794.46, -15.18, 2.68]), DOOR);
    assert_eq!(door_route([-794.04, -17.6, 2.65]), DOOR);
    // Run past along the car (t3, 14.0 s) and behind it (t3 at 15.0 s, t4): out to the west first.
    for past in [[-794.47, -19.63, 2.66], [-793.02, -19.86, 2.64], [-793.7, -19.7, 2.6]] {
        let to = door_route(past);
        assert_eq!((to[0], to[1]), (DOOR[0] - 1.3, past[1]), "{past:?}");
        assert!(!at_the_door(past));
        assert!(!LookStick::default().enter_car(14.5, past, false));
    }
    // Once out on the driver's side: to the door.
    assert_eq!(door_route([-795.1, -19.6, 2.66]), DOOR);
    // Far to the south the way out also comes back north.
    assert_eq!(door_route([-794., -23., 2.6])[1], DOOR[1] - 2.6);
    // Where the two runs that got in pressed.
    assert!(at_the_door([-794.04, -17.6, 2.65]) && at_the_door([-794.53, -16.15, 2.67]));
    // In reach by the distance, but on the car's side of the door's line.
    assert!(!at_the_door([DOOR[0] + 0.9, DOOR[1], DOOR[2]]));
}

// mac: the schedule's holds for the boarding: before the last moment a press
// is taken while none was made, before the drive while the entry plays.
#[test]
fn rush_hour_schedule_holds_where_the_boarding_is_late() {
    assert_eq!(boarding_hold(15.2, false), None);
    assert_eq!(boarding_hold(15.31, false), Some(HOLD_UNPRESSED));
    assert_eq!(boarding_hold(15.31, true), None);
    assert_eq!(boarding_hold(17.69, true), None);
    assert_eq!(boarding_hold(17.72, true), Some(HOLD_ENTRY));
    assert!(HOLD_UNPRESSED < BOARDING_CUTOFF && HOLD_ENTRY < DEPARTURE);
}

// mac: no entry starts while the title says the player sprints; it starts on
// the first in-range tick after, once, within the same window (the run of 22
// December 2026: at the door at 13.22 s and still sprinting).
#[test]
fn rush_hour_boarding_waits_for_the_sprint_to_end() {
    let mut stick = LookStick::default();
    assert!(!stick.enter_car(13.22, DOOR, true));
    assert!(!stick.enter_car(13.6, DOOR, true));
    assert!(stick.boarding.is_none());
    assert!(stick.enter_car(13.67, DOOR, false));
    assert_eq!(stick.boarding, Some(13.67));
    // (Once started, what the title says of the sprint is not asked again.)
    assert!(stick.enter_car(13.9, DOOR, true));
    assert!(!stick.enter_car(14.1, DOOR, false));
    let mut late = LookStick::default();
    assert!(!late.enter_car(15.39, DOOR, true));
    assert!(!late.enter_car(15.4, DOOR, false));
}

#[test]
fn rush_hour_boarding_keeps_walking_for_a_late_first_pass() {
    let mut stick = LookStick::default();
    assert!(!stick.enter_car(13.035, [-794.1031, -15.75107, 2.65], false));
    assert!(!stick.enter_car(14.037, [-795.72784, -15.521678, 2.70], false));
    assert!(stick.enter_car(15.025, [-795.3038, -16.793278, 2.68], false));
    assert!(stick.enter_car(15.41, DOOR, false));
    assert!(!stick.enter_car(15.5, DOOR, false));
    assert_eq!(DEPARTURE, 17.8);
}

#[test]
fn rush_hour_boarding_catches_the_first_pass_before_overshoot() {
    // Recorded approach where the old window missed the driver entirely.
    let mut stick = LookStick::default();
    assert!(stick.enter_car(13.03, [-794.0086, -16.162008, 2.6540675], false));
    assert!(stick.enter_car(13.25, DOOR, false));
    assert!(!stick.enter_car(14.0, [-794.3563, -14.589182, 2.6752453], false));
    assert!(!stick.enter_car(14.1, DOOR, false));
}

#[test]
fn rush_hour_boarding_recovers_once_after_recoil() {
    let mut stick = LookStick::default();
    let recoil = [-793.3222, -14.802937, 2.6471198];
    assert!(!stick.enter_car(12.965, [-794.01, -16.03, 2.65], false));
    assert!(stick.enter_car(13.01, DOOR, false));
    stick.recover_boarding(13.47, recoil, || panic!("too early"));
    stick.recover_boarding(13.62, DOOR, || panic!("still at door"));
    stick.recover_boarding(13.63, recoil, || true);
    assert!(stick.boarding.is_some());
    stick.recover_boarding(13.65, recoil, || false);
    assert!(stick.boarding.is_none());
    assert!(!stick.enter_car(13.66, recoil, false));
    assert!(stick.enter_car(13.94, DOOR, false));
    stick.recover_boarding(14.6, recoil, || panic!("already retried"));
    assert!(!stick.enter_car(14.61, DOOR, false));

    let mut late = LookStick::default();
    assert!(late.enter_car(13.0, DOOR, false));
    late.recover_boarding(14.6, recoil, || false);
    assert!(late.enter_car(15.1, DOOR, false));
    late.recover_boarding(15.8, recoil, || panic!("too late"));
}

/// Exercise the same course geometry and timing limits as PengVIn's route check.
#[test]
fn rush_hour_timeline() {
    use super::COOLDOWN;

    if ![ROAD, HIGHWAY]
        .into_iter()
        .all(|points| points.windows(2).all(|p| p[0].time < p[1].time))
        || HIGHWAY.last().unwrap().time < DURATION + COOLDOWN + 0.12
        || distance(pursuit::target(LAUNCH), road(LAUNCH).at) > 1.
        || !SIGNALS.windows(2).all(|p| p[0].time < p[1].time)
        || !pursuit::valid()
        || distance(on_foot(DEPARTURE), CAR) > 2.5
        || distance(road(PARK).at, pursuit::target(PARK)) > 1.
        || road(PARK).velocity[0].hypot(road(PARK).velocity[1]) > 1.5
    {
        panic!("Inconsistent gameplay timeline");
    }
    let mut walked = 0.;
    let mut driven = 0.;
    let mut fastest = 0f32;
    let mut highway_frames = 0;
    for i in 1..=(60. * DURATION) as u32 {
        let time = i as f32 / 60.;
        let previous = (i - 1) as f32 / 60.;
        if time < DEPARTURE {
            walked += distance(on_foot(time), on_foot(previous));
        } else if time > PARK && time <= LAUNCH {
            walked += distance(pursuit::target(time), pursuit::target(previous));
        } else {
            let p = road(time);
            let step = distance(road(previous).at, p.at);
            let speed = p.velocity[0].hypot(p.velocity[1]);
            let valid = if time > LAUNCH {
                highway_frames += u32::from(3.6 * speed >= FAST_KMH);
                step < 1.7 && speed <= 100. && (time < LAUNCH + 1. || speed >= 6.)
            } else {
                step <= 1. && speed <= 45. && (time < 20. || time > 47. || speed >= 5.)
            };
            if !valid {
                panic!("Invalid driving segment at {time:.2} s");
            }
            driven += step;
            fastest = fastest.max(speed);
        }
    }
    let lights = SIGNALS
        .iter()
        .filter(|s| {
            let p = road(s.time);
            let [x, y] = s.center;
            let [a, b] = s.entrance;
            (p.at[0] - x).hypot(p.at[1] - y) < 28.
                && (x - a) * p.velocity[0] + (y - b) * p.velocity[1] > 0.
        })
        .count();
    assert_eq!((WARMUP, DURATION, COOLDOWN), (8., 150., 2.));
    let stages = [0, DRIVE, EXIT, super::COMBAT, super::ESCAPE, GETAWAY];
    assert!(stages.windows(2).all(|p| p[0] < p[1]));
    assert!((115..=165).contains(&(walked.round() as u32)));
    assert!((2800..=3100).contains(&(driven.round() as u32)));
    assert!((320..=360).contains(&((3.6 * fastest).round() as u32)));
    assert!(highway_frames / 60 >= FAST_SECONDS);
    assert_eq!(lights, SIGNALS.len());
    assert_eq!(pursuit::CHARGES, [5, 3]);
    assert!(pursuit::DETONATIONS[0] < pursuit::DETONATIONS[1]);
}
