// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright the PengVIn contributors.
//! Adapted from PengVIn's pengvin-loader/src/route/tour.rs (786830e).
//! Use the title's teleport task so collision and streaming follow the player.
//! Moving the player directly from the script tick can hang the title.

use super::{Cells, Native, Natives};

pub(super) type Ped = [u64; 2];

pub(super) trait World {
    fn player(&self) -> Ped;
    fn coords(&self, ped: Ped) -> [f32; 3];
    fn request_collision(&self, at: [f32; 3]);
    fn max_wanted_level(&self, level: i32);
    fn invincible(&self, ped: Ped, on: bool);
    fn start_teleport(&self, at: [f32; 3], radians: f32);
    fn teleport_active(&self) -> bool;
    fn teleport_done(&self) -> bool;
    fn stop_teleport(&self);
    fn set_clock(&self, h: u32, m: u32);
    fn set_weather(&self, name: u32);
    fn collision_loaded(&self) -> bool;
    fn clear_area(&self, at: [f32; 3], radius: f32);
    fn player_heading(&self) -> f32;
    fn cam_relative(&self, heading: f32, pitch: f32, rate: f32);
}

pub(super) fn vector(at: [f32; 3]) -> [u64; 2] {
    [
        u64::from(at[0].to_bits()) | u64::from(at[1].to_bits()) << 32,
        u64::from(at[2].to_bits()),
    ]
}

pub(super) fn cells(values: &[u64]) -> Cells {
    let mut c = Cells([0; 16]);
    c.0[..values.len()].copy_from_slice(values);
    c
}

impl World for Natives<'_> {
    fn player(&self) -> Ped {
        let r = self.call(Native::PlayerPedId, &mut cells(&[]), 0, 2);
        [r.0[0], r.0[1]]
    }
    fn coords(&self, ped: Ped) -> [f32; 3] {
        let r = self.call(
            Native::GetEntityCoords,
            &mut cells(&[ped[0], ped[1], 1]),
            3,
            2,
        );
        [
            f32::from_bits(r.0[0] as u32),
            f32::from_bits((r.0[0] >> 32) as u32),
            f32::from_bits(r.0[1] as u32),
        ]
    }
    fn request_collision(&self, at: [f32; 3]) {
        let v = vector(at);
        self.call(Native::RequestCollisionAtCoord, &mut cells(&v), 2, 0);
    }
    fn max_wanted_level(&self, level: i32) {
        self.call(
            Native::SetMaxWantedLevel,
            &mut cells(&[u64::from(level as u32)]),
            1,
            0,
        );
    }
    fn invincible(&self, ped: Ped, on: bool) {
        self.call(
            Native::SetEntityInvincible,
            &mut cells(&[ped[0], ped[1], u64::from(on)]),
            3,
            0,
        );
    }
    /// The player (a byte: 0 is the player's ped, +0x4b0330) at +0, a vector at +8, the heading
    /// in radians at +18h (the title wraps it by 2 pi), five flags (dwords) at +20h..+40h.
    fn start_teleport(&self, at: [f32; 3], radians: f32) {
        let v = vector(at);
        let args = [0, v[0], v[1], u64::from(radians.to_bits()), 0, 0, 0, 0, 0];
        self.call(Native::StartPlayerTeleport, &mut cells(&args), 9, 0);
    }
    fn teleport_active(&self) -> bool {
        self.call(Native::IsPlayerTeleportActive, &mut cells(&[]), 0, 1)
            .0[0]
            & 0xFF
            != 0
    }
    fn teleport_done(&self) -> bool {
        self.call(Native::UpdatePlayerTeleport, &mut cells(&[0]), 1, 1)
            .0[0]
            & 0xFF
            != 0
    }
    fn stop_teleport(&self) {
        self.call(Native::StopPlayerTeleport, &mut cells(&[]), 0, 0);
    }
    fn set_clock(&self, h: u32, m: u32) {
        self.call(
            Native::SetClockTime,
            &mut cells(&[u64::from(h), u64::from(m), 0, 0]),
            4,
            0,
        );
    }
    fn set_weather(&self, name: u32) {
        self.call(
            Native::SetWeatherType,
            &mut cells(&[u64::from(name), 1, 1, 0, 0, 0, 0]),
            7,
            0,
        );
    }
    fn collision_loaded(&self) -> bool {
        let ped = self.player();
        ped != [0, 0]
            && self
                .call(
                    Native::HasCollisionLoadedAroundEntity,
                    &mut cells(&ped),
                    2,
                    1,
                )
                .0[0]
                & 0xff
                != 0
    }
    /// The vector in two cells, then the radius and the flag (`0x0B5C0583`, the one seen to clear vehicles).
    fn clear_area(&self, at: [f32; 3], radius: f32) {
        let v = vector(at);
        self.call(
            Native::ClearArea,
            &mut cells(&[v[0], v[1], u64::from(radius.to_bits()), 0x0B5C_0583]),
            4,
            0,
        );
    }
    fn player_heading(&self) -> f32 {
        f32::from_bits(
            self.call(Native::GetHeading, &mut cells(&self.player()), 2, 1)
                .0[0] as u32,
        )
    }
    fn cam_relative(&self, heading: f32, pitch: f32, rate: f32) {
        self.call(
            Native::SetCamRelative,
            &mut cells(&[
                u64::from(heading.to_bits()),
                u64::from(pitch.to_bits()),
                u64::from(rate.to_bits()),
            ]),
            3,
            0,
        );
    }
}
