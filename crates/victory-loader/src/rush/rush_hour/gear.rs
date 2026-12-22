// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted for VODKA from PengVIn 786830e6, pengvin-loader/src/route/rush_hour/gear.rs.
// Copyright the PengVIn contributors.

use super::super::Cells;
use super::{Native, Natives, Ped, call, cells, flag};

pub(super) const PISTOL: u64 = 0x362C_337E;
pub(super) const C4: u64 = 0x25EA_E03C;

pub(super) fn current(n: &Natives<'_>, [a, b]: Ped) -> u64 {
    let mut weapon = cells(&[]);
    call(
        n,
        Native::CurrentWeapon,
        &[a, b, weapon.0.as_mut_ptr() as u64, 0, 0],
        1,
    );
    weapon.0[0] & 0xffff_ffff
}

pub(super) fn select(n: &Natives<'_>, [a, b]: Ped, weapon: u64) {
    call(n, Native::SelectWeapon, &[a, b, weapon, 1, 0, 0, 0, 0], 0);
}

struct Ammo {
    kind: u64,
    original: u64,
}

impl Ammo {
    fn read(n: &Natives<'_>, [a, b]: Ped, weapon: u64) -> Option<Self> {
        let kind = call(n, Native::WeaponAmmoType, &[a, b, weapon], 1)[0] & 0xffff_ffff;
        if kind == 0 {
            return None;
        }
        let original = call(n, Native::AmmoCount, &[a, b, kind], 1)[0] & 0xffff_ffff;
        Some(Self { kind, original })
    }

    fn count(&self, n: &Natives<'_>, [a, b]: Ped) -> u64 {
        call(n, Native::AmmoCount, &[a, b, self.kind], 1)[0] & 0xffff_ffff
    }

    fn set(&self, n: &Natives<'_>, [a, b]: Ped, count: u64) {
        call(n, Native::SetAmmo, &[a, b, self.kind, count, 0], 0);
    }
}

pub(super) struct Weapon {
    hash: u64,
    added: bool,
    id: Option<Cells>,
    clip: Option<u32>,
    ammo: Option<Ammo>,
}

impl Weapon {
    pub(super) fn new(n: &Natives<'_>, ped: Ped, hash: u64) -> Self {
        Self {
            hash,
            added: false,
            id: None,
            clip: None,
            ammo: Ammo::read(n, ped, hash),
        }
    }

    fn carried(&self, n: &Natives<'_>, [a, b]: Ped) -> bool {
        flag(n, Native::CarryingWeapon, &[a, b, self.hash])
    }

    pub(super) fn equip(&mut self, n: &Natives<'_>, ped: Ped, token: u32) {
        if self.carried(n, ped) {
            return;
        }
        let [a, b] = ped;
        let one = 0xffff_ffff_0000_0001;
        let reason = 0xe4df_46d5_0000_0000;
        self.added = !flag(n, Native::OwnsWeapon, &[a, b, self.hash, 0, 0]);
        call(
            n,
            Native::GiveWeapon,
            &[a, b, 0, 0, self.hash, one, reason, 0, 0, u64::from(token)],
            1,
        );
    }

    pub(super) fn remember(&mut self, n: &Natives<'_>, ped: Ped) {
        let found = self.id.is_none() && self.identify(n, ped);
        let read = self.hash == PISTOL && self.clip.is_none() && {
            self.clip = self.clip_ammo(n, ped);
            self.clip.is_some()
        };
        if found || read {
            tracing::info!(weapon=self.hash,temporary=self.added,clip=?self.clip,"Rush hour: equipment");
        }
    }

    fn identify(&mut self, n: &Natives<'_>, ped: Ped) -> bool {
        if current(n, ped) != self.hash {
            return false;
        }
        let [a, b] = ped;
        let mut id = cells(&[]);
        let ptr = id.0.as_mut_ptr() as u64;
        if !flag(n, Native::CurrentWeaponId, &[a, b, ptr]) || id.0[..2] == [0, 0] {
            return false;
        }
        self.id = Some(id);
        true
    }

    fn clip_ammo(&mut self, n: &Natives<'_>, [a, b]: Ped) -> Option<u32> {
        let ptr = self.id.as_mut()?.0.as_mut_ptr() as u64;
        let mut clip = 0u32;
        flag(n, Native::ClipAmmo, &[a, b, (&raw mut clip) as u64, ptr]).then_some(clip)
    }

    // mac: the title has had this weapon in the player's hand and its clip
    // was read (`remember`): what `load` needs.
    pub(super) fn in_hand(&self) -> bool {
        self.id.is_some() && self.clip.is_some()
    }

    // mac: the rounds in the clip now, for a log line.
    pub(super) fn clip_now(&mut self, n: &Natives<'_>, ped: Ped) -> Option<u32> {
        self.clip_ammo(n, ped)
    }

    pub(super) fn load(&mut self, n: &Natives<'_>, ped: Ped, rounds: u32) -> Option<u32> {
        self.remember(n, ped);
        self.clip?;
        let [a, b] = ped;
        let ptr = self.id.as_mut()?.0.as_mut_ptr() as u64;
        call(n, Native::SetClipAmmo, &[a, b, ptr, rounds.into()], 1);
        self.clip_ammo(n, ped)
    }

    pub(super) fn reserve(&self) -> u64 {
        u64::from(!self.added || self.ammo.as_ref().is_some_and(|ammo| ammo.original > 0))
    }

    pub(super) fn refill(&mut self, n: &Natives<'_>, ped: Ped, rounds: u64) -> Result<u64, String> {
        let name = if self.hash == C4 { "C4" } else { "pistol" };
        if !self.carried(n, ped) {
            return Err(format!("The player is missing the {name}"));
        }
        if self.ammo.is_none() {
            self.ammo = Ammo::read(n, ped, self.hash);
            if self.added
                && let Some(ammo) = &mut self.ammo
            {
                ammo.original = 0;
            }
        }
        let ammo = self
            .ammo
            .as_ref()
            .ok_or_else(|| format!("Missing ammunition for the {name}"))?;
        if ammo.count(n, ped) < rounds {
            ammo.set(n, ped, rounds);
        }
        let count = ammo.count(n, ped);
        if count < rounds {
            return Err(format!("Not enough ammunition for the {name}"));
        }
        Ok(count)
    }

    pub(super) fn count(&self, n: &Natives<'_>, ped: Ped) -> Option<u64> {
        self.ammo.as_ref().map(|ammo| ammo.count(n, ped))
    }

    pub(super) fn restore(&mut self, n: &Natives<'_>, ped: Ped) {
        let [a, b] = ped;
        if self.added && self.id.is_none() && self.carried(n, ped) {
            select(n, ped, self.hash);
            self.remember(n, ped);
        }
        if let Some(ammo) = &self.ammo
            && ammo.count(n, ped) != ammo.original
        {
            ammo.set(n, ped, ammo.original);
        }
        if let Some(mut id) = self.id.take() {
            let ptr = id.0.as_mut_ptr() as u64;
            if self.added && self.carried(n, ped) {
                call(n, Native::RemoveWeapon, &[a, b, ptr, 0], 1);
            } else if let Some(rounds) = self.clip {
                call(n, Native::SetClipAmmo, &[a, b, ptr, rounds.into()], 1);
            }
        }
        tracing::info!(
            weapon = self.hash,
            temporary = self.added,
            carried = self.carried(n, ped),
            original = ?self.ammo.as_ref().map(|a| a.original),
            ammo = ?self.count(n, ped),
            "Rush hour: restored"
        );
    }
}
