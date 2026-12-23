//! macOS port: the water resolve's fallback searches (`emit::water`,
//! `VICTORY_WATER_FIX=1`), the part of the water's fixes that is made here and
//! not in the console code. From WinMac 54821e1 (GPL-3.0-or-later,
//! `crates/winmac-shader/src/emit/lower.rs`, `water_ray_kept`; TibixDev's fix
//! by its credits).

use super::super::water;
use super::*;

impl Lower<'_> {
    /// A rejected ray leaves its radiance texel unwritten in aliased memory.
    /// For the image load at byte `offset` of the program, where it is one of
    /// the searches': the ray ID at the same level and texel (`args`), from
    /// the same table as the radiance (the program reads it there itself, at
    /// its guided taps), and from it whether the ray was kept. `None` for any
    /// other load, and where the radiance is not where the program has it.
    pub(super) fn water_ray_kept(&mut self, offset: usize, radiance: &Source, args: &[V]) -> Option<V> {
        if !self.x.mac.water_resolve || !water::fallback_load(offset) {
            return None;
        }
        let Source::Loaded { load, first } = *radiance else {
            return None;
        };
        let a = *self.scalar.get(&load)?;
        if a.dynamic.is_some() || self.x.res.waterfall.loads.contains(&load) {
            return None;
        }
        let rp = *self.x.native.layout.get(a.param)?;
        let dword = a.offset / 4 + u32::from(first);
        if rp.root != RootType::Table || (rp.slot, dword) != water::RADIANCE {
            return None;
        }
        let (slot, ray) = water::RAY_ID;
        self.x
            .native
            .used
            .iter()
            .any(|u| {
                u.root == RootType::Table
                    && u.kind == ResourceType::Srv
                    && u.user_data == rp.user_data
                    && (u.slot, u.table_offset_dwords) == (slot, ray)
                    && u.dwords == 8
            })
            .then_some(())?;
        // A handle as [`Lower::handle`] makes one at a fixed address: once,
        // in the entry block, read as the program reads that view (floats
        // whose bits are the IDs).
        let at: EntryAddress = (a.param, 4 * ray);
        let props = (2, 0x409);
        let key = (at, 0, false, props);
        let h = match self.entry_handles.get(&key) {
            Some(&h) => h,
            None => {
                let here = std::mem::replace(&mut self.cur, self.s.entry);
                let index = self.entry_heap_index(at, 0, false);
                let h = self.s.heap_handle(self.cur, index, false, false, props);
                self.cur = here;
                self.entry_handles.insert(key, h);
                h
            }
        };
        let c = self.cur;
        let mut args = args.to_vec();
        args[0] = h;
        let r = self.s.op(c, "textureLoad.f32", Attr::ReadOnly, self.s.t.res_ret, 66, &args);
        let id = self.s.m.extract(c, r, 0);
        let id = self.as_int(id);
        let bit = self.s.m.i32(water::REJECT_BIT);
        let rejected = self.s.m.bin(c, Bin::And, id, bit);
        let zero = self.s.m.i32(0);
        Some(self.s.m.cmp(c, pred::EQ, rejected, zero))
    }

    /// `x`, or black where the texel's ray was rejected: such a texel was
    /// never written, and black is what the search expects there.
    pub(super) fn kept_or_black(&mut self, kept: Option<V>, x: V) -> V {
        let Some(kept) = kept else { return x };
        let black = self.s.m.f32(0);
        self.s.m.select(self.cur, kept, x, black)
    }
}
