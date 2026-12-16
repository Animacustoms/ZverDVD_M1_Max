//! Hand-assembled programs for the tests of other crates (feature
//! `test-programs`; in no build of the runtime).

use super::bitcode::{Attr, Term};
use super::container::{self, SigElement};
use super::shader::Shader;
use super::{HostShader, Options, emit_with};
use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, MeshIo, NativeProgram, RootParam, RootType, StageIo, Usage, VsOutput};
use crate::{ShaderError, io, ir, resource, structure};

/// The threads of [`mesh`]'s group, each with a vertex and a primitive.
pub const MESH_THREADS: u32 = 32;

fn element(name: &str, kind: u8, interp: u8, row: u32) -> SigElement {
    SigElement { name: name.into(), index: 0, kind, comp: 9, interp, row: Some(row), col: 0, cols: 4, usage: 0xF, half: false }
}

/// A mesh program of groups of [`MESH_THREADS`] that shows all a thread is
/// given. Its user data are four floats `(size, x, y, tint)`: thread `t` of
/// group `g` writes the vertex `(x + size * (t & 1), y + size * (t & 2), z,
/// 1)` with the attribute `(tint, g, t, size)`, and the primitive `(t, 1, 2)`.
pub fn mesh(z: f32, options: Options) -> Result<HostShader, ShaderError> {
    let words = [
        0xD765_0001u32, // v_mbcnt_lo_u32_b32 v1, -1, 0
        0x0001_00C1,
        0x7E04_0505, // v_readfirstlane_b32 s2, v5: the group times the stride
        0x9002_8502, // s_lshr_b32 s2, s2, 5
        0x3604_0281, // v_and_b32 v2, 1, v1
        0x3606_0282, // v_and_b32 v3, 2, v1
        0x7E04_0D02, // v_cvt_f32_u32 v2, v2
        0x7E06_0D03, // v_cvt_f32_u32 v3, v3
        0x1008_0408, // v_mul_f32 v4, s8, v2
        0x0608_0809, // v_add_f32 v4, s9, v4
        0x1010_0608, // v_mul_f32 v8, s8, v3
        0x0610_100A, // v_add_f32 v8, s10, v8
        0x7E0C_02FF, // v_mov_b32 v6, z
        z.to_bits(),
        0x7E0E_02F2, // v_mov_b32 v7, 1.0
        0x7E14_0C02, // v_cvt_f32_u32 v10, s2
        0x7E16_0D01, // v_cvt_f32_u32 v11, v1
        0x7E18_020B, // v_mov_b32 v12, s11
        0x7E1A_0208, // v_mov_b32 v13, s8
        0x3812_02FF, // v_or_b32 v9, 1 << 10 | 2 << 20, v1
        0x0020_0400,
        0xF800_020F, // exp param0 v12, v10, v11, v13
        0x0D0B_0A0C,
        0xF800_0941, // exp prim v9, off, off, off done
        0x0000_0009,
        0xF800_08CF, // exp pos0 v4, v8, v6, v7 done
        0x0706_0804,
        0xBF81_0000, // s_endpgm
    ];
    let native = NativeProgram {
        stage: HwStage::Ms,
        wave64: false,
        vgprs: 16,
        layout: vec![RootParam { root: RootType::Constants, table_offset_dwords: 0, sgprs: 4, base_register: 0, user_data: 0, slot: 0 }],
        used: vec![],
        io: StageIo::Ms(MeshIo {
            outputs: vec![VsOutput { usage: Usage::Generic, row: 1, param: 0, fp16: false, pack2: false }],
            clip_cntl: 0,
            threads: MESH_THREADS,
            max_vertices: MESH_THREADS,
            max_primitives: MESH_THREADS,
            topology: 2,
            lds_bytes: 0,
        }),
        code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
    };
    let osg1 = container::signature(&[element("SV_Position", 3, 0, 0), element("TEXCOORD", 0, 0, 1)], false);
    let bytes = crate::dxbc::build(&[(FourCC::OSG1, &osg1)]);
    let c = Container::parse(&bytes)?;
    let p = ir::build(&native.patched_code(), native.wave64, native.vgprs)?;
    let st = structure::structure(&p)?;
    let res = resource::track(&p, &native.layout, native.stage, Some(&st))?;
    let io = io::raise(&p, &native)?;
    emit_with(&c, &native, &p, &st, &io, &res, options)
}

/// The container of a pixel program whose colour is [`mesh`]'s attribute.
pub fn pixel() -> Vec<u8> {
    let mut s = Shader::new(true);
    s.inputs.push(element("TEXCOORD", 0, 2, 1));
    s.outputs.push(element("SV_Target", 16, 0, 0));
    let b = s.entry;
    for c in 0..4u8 {
        let args = [s.m.i32(0), s.m.i32(0), s.m.i8(c), s.m.undef(s.t.i32)];
        let v = s.op(b, "loadInput.f32", Attr::ReadNone, s.t.f32, 4, &args);
        let args = [s.m.i32(0), s.m.i32(0), s.m.i8(c), v];
        s.op(b, "storeOutput.f32", Attr::NoUnwind, s.t.void, 5, &args);
    }
    s.m.terminate(b, Term::Ret);
    s.finish()
}
