// SPDX-License-Identifier: GPL-3.0-or-later
// Native IDs, ABI and handler validation adapted from the PengVIn contributors'
// pengvin-loader/src/script_hook.rs at 786830e6. Only the Rush Hour subset.
use super::Hook;

macro_rules! handlers {
    ($($name:ident => ($id:expr, $at:expr),)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(usize)]
        pub(super) enum Native { $($name = $at,)* }
        pub(super) const TABLE: &[(Native, u64)] = &[$((Native::$name, $id),)*];
    };
}
handlers! {
    PlayerPedId => (0x6471_F11F_F69D_8A77, 0x450_4480),
    GetEntityCoords => (0x6C66_0BB2_5792_A0F9, 0x3c0_9d00),
    RequestCollisionAtCoord => (0x9D5F_CC36_F5C8_DF0E, 0x446_9e80),
    HasCollisionLoadedAroundEntity => (0xAD46_30A3_414E_9FF6, 0x3c0_ce60),
    SetMaxWantedLevel => (0x11DC_91E6_D75B_42D3, 0x3e9_0b70),
    SetEntityInvincible => (0x3BD9_0347_5A3C_78C9, 0x3c1_4370),
    StartPlayerTeleport => (0xA122_59A4_2077_DD3A, 0x450_9330),
    UpdatePlayerTeleport => (0x8D34_043E_3C62_31B9, 0x450_ac70),
    IsPlayerTeleportActive => (0x787C_014A_F7A1_1514, 0x450_3460),
    StopPlayerTeleport => (0xB99F_E417_F7A7_479E, 0x450_93d0),
    SetClockTime => (0x04D2_1127_C5AD_3A60, 0x3cd_69a0),
    SetCamRelative => (0x9DE5_429C_2D9A_B686, 0x3CC_DBD0),
    GetVehiclePedIsUsing => (0xE5D1_5782_9F6B_52FE, 0x4BF_5050),
    CreateVehicle => (0xE964_9529_58DE_F7B3, 0x4A8_0260),
    SetWeatherType => (0x01F6_A4A5_A6E8_B0E5, 0x3E9_20D0),
    GetHeading => (0x91D0_AAF8_3DCF_226A, 0x3C0_9ED0),
    GetWantedLevel => (0xF674_0262_543A_CD06, 0x3E8_85A0),
    ClearWantedLevel => (0x6D73_8559_B1B4_6693, 0x3E8_3400),
    SetEntityVelocity => (0x9169_2E90_E366_4484, 0x3C1_4F10),
    SetEntityAngularVelocity => (0x6C02_4422_F1CA_C1EA, 0x3C1_2E90),
    IsPedJumping => (0xFF5F_4068_3125_43A6, 0x4BD_0EA0),
    IsScreenFadedIn => (0x0430_B50D_C806_5BD9, 0x3CD_48C0),
    GetIsLoadingScreenActive => (0x6F9A_64F3_8E2B_40A7, 0x3CC_E040),
    IsLoadSceneActive => (0x3888_A0D5_30BA_20AF, 0x445_FA10),
    IsGameplayCamRendering => (0xB7CB_1BED_799F_158E, 0x3CD_4260),
    IsCutscenePlaying => (0x5729_0336_25ED_A6F2, 0x4BF_56C0),
    IsPlayerSwitchInProgress => (0xAD68_86E2_12DF_34E0, 0x445_FE00),
    GetFinalRenderedCamCoord => (0x13D4_BE90_ACAD_1FDA, 0x3CD_2F10),
    GetFinalRenderedCamRot => (0x7A22_D935_9FD9_7A42, 0x3CD_3090),
    SetPedDensityThisFrame => (0x20E1_0293_D13A_DD21, 0x4BD_8960),
    SetScenarioPedDensityThisFrame => (0x5E3F_C767_85AA_9EBC, 0x4BD_B5E0),
    SetVehicleDensityThisFrame => (0x03D8_4ECC_9F9C_8B14, 0x4A9_2990),
    SetRandomVehicleDensityThisFrame => (0x6F1E_15F3_E06E_2BBB, 0x4A9_0FD0),
    SetParkedVehicleDensityThisFrame => (0xC729_E2B5_0120_5689, 0x4A9_08C0),
    ClearArea => (0x1588_2A4E_C477_D569, 0x3E8_2F40),
    DispatchAlways => (0xC62E_B718_0D2D_9B96, 0x3E9_02E0),
    DispatchDelay => (0x4095_C5D4_D9C3_7B64, 0x3E9_0330),
    LastVehicle => (0xF4F4_E615_D069_188D, 0x450_1530),
    PopulationType => (0x4928_47A4_521D_779D, 0x3C0_A5A0),
    PassengerCapacity => (0xEA19_D1F9_563A_A0E3, 0x4A8_4370),
    SeatOccupant => (0x8F49_AC99_44BF_22DD, 0x4A8_5110),
    IsPlayer => (0x7393_4974_EDAC_B3CB, 0x4BC_FB50),
    ExplosionNearby => (0x27D3_446F_29D2_27B9, 0x3C0_E9D0),
    WantedIncident => (0xC608_3B9E_AAA4_6238, 0x3E8_8160),
    DispatchPolice => (0x7042_B9CC_AD69_C9EC, 0x3E9_0440),
    OwnsWeapon => (0x770B_D743_7213_4FD0, 0x4A8_81D0),
    CurrentWeaponId => (0xC498_B5E2_4B6D_E1D7, 0x4A8_28E0),
    ClipAmmo => (0x767F_0AE9_9870_FF7A, 0x4A8_1CC0),
    SetClipAmmo => (0x29A3_4B68_232D_56CB, 0x4A8_E1C0),
    RemoveWeapon => (0x6E7E_EB7A_AE3C_48EA, 0x4A8_D3D0),
    GiveWeapon => (0xF6B9_0B9A_3B4F_8493, 0x4A8_7F20),
    SelectWeapon => (0xAB68_83F3_5209_6D4D, 0x4A8_ECA0),
    CurrentWeapon => (0x465F_E2AB_C578_1BB4, 0x4A8_2950),
    CarryingWeapon => (0x2BD7_4AAD_0D65_E791, 0x4A8_92B0),
    WeaponAmmoType => (0xCD94_608B_8015_2C74, 0x4A8_4FB0),
    SetAmmo => (0xEE18_9281_A02E_1E0F, 0x4A9_0910),
    AmmoCount => (0xAA86_B93E_C62D_DFCE, 0x4A8_4F50),
    IsReloading => (0x739B_A6AE_DB4E_FF39, 0x4BD_1550),
    IsCop => (0xCC53_2654_BF7A_E433, 0x3E8_C080),
    ReportSpotted => (0x0596_3394_3433_08C0, 0x3E8_F3C0),
    OnFire => (0x31DA_83C1_E428_3C8E, 0x3C0_E2C0),
    NearbyPeds => (0x8173_B594_DC07_0A03, 0x4BC_B640),
    IsDead => (0x18AF_B445_82A4_E077, 0x3C0_DDB0),
    InCombat => (0x9959_D871_B7A6_0E03, 0x3CD_46A0),
    MinMove => (0x966C_42A6_58E1_B4E8, 0x4BD_A030),
    ResetMinMove => (0xE15F_C0E5_0D63_2A34, 0x4BC_8200),
    ResetMove => (0xE0B3_2438_927A_18FF, 0x44B_D390),
    Junction => (0x59B3_347D_71B7_FBF2, 0x445_E220),
    Green => (0xC8F7_12EF_9443_56CC, 0x445_D440),
    ResetJunction => (0xC49E_C99C_F953_A24B, 0x445_CE90),
    IsRunning => (0xE890_D75D_3AD7_9003, 0x44C_1430),
    IsSprinting => (0xD3F0_3E97_A81B_A832, 0x44C_14B0),
    PreserveClip => (0x4943_58BE_0455_E1F9, 0x4A9_0C30),
    ClearPedTasks => (0x834C_DF67_555C_B075, 0x44B_D5C0),
    ReleaseEntity => (0xE9D4_698B_B68E_2D07, 0x3C1_3010),
    Impact => (0x9DDC_7D7B_92A7_E980, 0x3C0_8FF0),
    SetEntityCoordsNoOffsetDeferred => (0x8A3B_B2FC_B350_7760, 0x3CD_7220),
    DriverOfVehicle => (0x9C81_75D8_D69C_4A3E, 0x4A8_2E70),
    IsVaulting => (0x0A8C_F4A1_EE83_8F2E, 0x4BD_1CD0),
    SetMoveBlend => (0x8E96_ED3A_E167_D537, 0x44C_3900),
    LockState => (0xF8A2_AA26_6908_7595, 0x4A9_2FE0),
    VehicleNeedsKeys => (0xE0EF_4FFB_6A7C_23C7, 0x4A9_3EA0),
    VehicleNeverUnlocks => (0xEF71_85CF_3B34_C7C6, 0x4A9_3F00),
    EngineRunning => (0xD336_13CF_E552_CF8A, 0x4A8_39C0),
    Rain => (0xD97C_F029_E6C2_03FA, 0x3E9_13F0),
    GetEntityVelocity => (0x2730_6B56_B7FA_2D4E, 0x3C0_AAB0),
    NearbyVehicles => (0x05DE_F27D_3007_9634, 0x4BC_B6A0),
    DoesEntityExist => (0xD1F0_E988_2BD4_2914, 0x3C0_7510),
}

pub(super) fn handler_shape(image: &[u8], start: usize, site: usize) -> bool {
    let Some(head) = start.checked_add(40).and_then(|end| image.get(start..end)) else {
        return false;
    };
    (0..24).any(|k| {
        if head[k..k + 4] != [0x83, 0x79, 0x10, 0x00] {
            return false;
        }
        let j = if head[k + 4] == 0x48 && head[k + 5] == 0x89 && head[k + 6] & 0xF8 == 0xC8 {
            k + 7
        } else {
            k + 4
        };
        let target = match head[j] {
            0x78 => (start + j + 2).wrapping_add_signed(isize::from(head[j + 1] as i8)),
            0x0F if head[j + 1] == 0x88 => {
                let rel = i32::from_le_bytes(head[j + 2..j + 6].try_into().unwrap_or_default());
                (start + j + 6).wrapping_add_signed(rel as isize)
            }
            _ => return false,
        };
        target.checked_add(3) == Some(site)
            && image.get(target..target + 2) == Some(&[0x48, 0x8B][..])
    })
}

#[repr(C)]
pub(super) struct Context {
    pub(super) args: *mut u64,
    pub(super) ret: *mut u64,
    pub(super) argc: i32,
    pub(super) retc: u32,
}

#[repr(C, align(16))]
pub(super) struct Cells(pub(super) [u64; 16]);

pub(super) struct Natives<'a>(pub(super) &'a Hook, pub(super) usize);

impl Natives<'_> {
    pub(super) fn script_thread(&self) -> usize {
        self.1
    }
    pub(super) fn title_base(&self) -> usize {
        self.0.base
    }
    pub(super) fn call(&self, native: Native, args: &mut Cells, argc: usize, retc: usize) -> Cells {
        let mut ret = Cells([0; 16]);
        assert!(argc <= args.0.len() && retc <= ret.0.len());
        let handler = self.0.base + native as usize;
        let mut context = Context {
            args: args.0.as_mut_ptr(),
            ret: if retc == 0 {
                std::ptr::null_mut()
            } else {
                ret.0.as_mut_ptr()
            },
            argc: argc as i32,
            retc: retc as u32,
        };
        // SAFETY: a handler found by its id at install, of the shape `fn(context*)`; the cells
        // are what its body reads (bounded by the validated ABI).
        let f: extern "win64" fn(*mut Context) = unsafe { std::mem::transmute(handler) };
        f(&mut context);
        ret
    }
}
