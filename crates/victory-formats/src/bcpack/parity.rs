//! The fast decoder against ours ([`super::super::decode`]), byte for byte:
//! whole streams, cut ones, ones with a bit turned, and noise. From WinMac
//! #263 (5f2e861, GPL-3.0).
//!
//! The two differ where a lane's fragment ends short, its last zero bytes left
//! out by the encoder: there ours lacks a cycle of the hardware's (the
//! library's is generated from the published Verilog), takes a byte that is
//! another lane's, and mostly refuses the stream, or gives its last block
//! wrong. Of synthetic streams cut into fragments of 16 symbols that was near
//! half, of 256 one in 24, of 1024 and more none. No read of the title's
//! failed in any log to 17 December 2026 (23,328 windows of five seconds).

use super::super as reference;
use super::*;
use fast_bcpack::encode::{self, Fragment, Rng};

const MODES: [Mode; 6] = [
    Mode::Bc1,
    Mode::Bc3,
    Mode::Bc4,
    Mode::Bc5,
    Mode::Bc6h,
    Mode::Bc7,
];

struct Pair {
    fast: Tables,
    original: reference::Tables,
}

impl Pair {
    fn new() -> Self {
        Self { fast: Tables::builtin().unwrap(), original: reference::Tables::builtin().unwrap() }
    }

    /// Whether the library and ours take `src` as `len` bytes; what both take
    /// is the same, and neither writes outside (a byte on either side, so that
    /// the destination is on no word's edge).
    fn both(&self, bc: u8, src: &[u8], len: usize) -> [bool; 2] {
        let mut expected = vec![0xa5; len + 2];
        let mut actual = expected.clone();
        let got = decode(bc, src, &mut actual[1..=len], &self.fast).is_ok();
        let want = reference::decode(bc, src, &mut expected[1..=len], &self.original).is_ok();
        for out in [&expected, &actual] {
            assert_eq!((out[0], out[len + 1]), (0xa5, 0xa5), "BC{bc}: written outside");
        }
        // (The last block may be ours' wrong one: the module notes.)
        let block = if matches!(bc, 1 | 4) { 8 } else { 16 };
        if got && want && let Some(at) = actual.iter().zip(&expected).position(|(a, b)| a != b) {
            assert!(at > len - block, "BC{bc}, {} -> {len} bytes, first difference at {at}: {} vs {}", src.len(), actual[at], expected[at]);
        }
        [got, want]
    }

    /// [`Pair::both`] of streams both are to take, or neither.
    fn check(&self, bc: u8, src: &[u8], len: usize) -> bool {
        let [got, want] = self.both(bc, src, len);
        assert_eq!(got, want, "BC{bc}, {} -> {len} bytes", src.len());
        got
    }
}

#[test]
fn the_librarys_version_and_tables_are_those_compared() {
    assert_eq!(fast_bcpack::TABLES_SIZE, reference::TABLES_SIZE);
    assert_eq!(fast_bcpack::VERSION, "0.2.0");
}

#[test]
fn empty_misaligned_and_unsupported() {
    let pair = Pair::new();
    for bc in 0..=u8::MAX {
        for len in 0..=33 {
            assert!(!pair.check(bc, &[], len));
            assert!(!pair.check(bc, &[0; 128], len));
        }
    }
}

#[test]
fn history_boundaries_and_long_fragments() {
    let pair = Pair::new();
    for mode in MODES {
        let bc = mode.codec() / 4;
        for blocks in (1..=33).chain([63, 64, 65, 127, 128, 129, 254, 255, 256, 257, 511, 512, 513, 4096]) {
            let bytes = blocks * mode.block_bytes();
            for frag in [1, 7, 64, 1024] {
                let (src, _) = encode::synthetic(mode, (blocks * 17 + frag) as u64, blocks, frag, &pair.fast.0);
                assert!(!pair.both(bc, &src[..src.len() - 1], bytes)[0], "cut short");
                assert!(pair.both(bc, &src, bytes)[0], "BC{bc}, {blocks} blocks by {frag}");
            }
        }
        // Whole textures' worth, in fragments as long as a packer makes them.
        for (seed, blocks) in [(1, 4096), (2, 16384), (3, 65536), (4, 5461)] {
            for frag in [1024, 4096, 60_000] {
                let (mut src, _) = encode::synthetic(mode, seed, blocks, frag, &pair.fast.0);
                src.extend([0; 256]);
                let len = blocks * mode.block_bytes();
                let (mut fast, mut ours) = (vec![0; len], vec![0; len]);
                decode(bc, &src, &mut fast, &pair.fast).unwrap();
                reference::decode(bc, &src, &mut ours, &pair.original).unwrap();
                assert!(fast == ours, "BC{bc}, {blocks} blocks by {frag}");
            }
        }
    }
}

#[test]
fn what_both_take_of_damaged_streams_is_the_same() {
    let pair = Pair::new();
    let mut rng = Rng(0xcafe_1855_f00d_0470);
    // Streams taken by neither, by ours alone, by the library alone, by both.
    let mut seen = [0u32; 4];
    let mut see = |[fast, ours]: [bool; 2]| seen[usize::from(ours) + 2 * usize::from(fast)] += 1;
    for mode in MODES {
        let bc = mode.codec() / 4;
        let len = mode.block_bytes() * 3;
        let (mut src, _) = encode::synthetic(mode, rng.next_u64(), 3, 17, &pair.fast.0);
        for i in 0..src.len() {
            see(pair.both(bc, &src[..i], len));
        }
        src.extend([0; 64]);
        for i in 0..src.len() - 64 {
            for bit in 0..8 {
                src[i] ^= 1 << bit;
                see(pair.both(bc, &src, len));
                src[i] ^= 1 << bit;
            }
        }
        for n in 0..512 {
            let junk: Vec<_> = (0..n).map(|_| rng.next_u64() as u8).collect();
            see(pair.both(bc, &junk, mode.block_bytes() * (1 + n % 19)));
        }
    }
    println!("neither, ours alone, the library alone, both: {seen:?}");
    assert!(seen[3] > 0);
}

#[test]
fn all_control_pairs_including_reserved_bits_and_invalid_prefixes() {
    let pair = Pair::new();
    for mode in [Mode::Bc6h, Mode::Bc7] {
        let bc = mode.codec() / 4;
        let mut lanes = vec![
            vec![Fragment {
                symbols: vec![0; 6],
                q: 7,
                z: 0,
            }];
            16
        ];
        let first = if bc == 6 {
            0
        } else {
            pair.fast
                .0
                .bc7
                .control
                .iter()
                .position(Option::is_some)
                .unwrap() as u16
        };
        for code in 0..1024u16 {
            lanes[15][0].symbols = vec![
                first & 31,
                first >> 5,
                code & 31,
                code >> 5,
                first & 31,
                first >> 5,
            ];
            let src = encode::encode_lanes(mode.alphabet_bits(), &lanes).unwrap();
            let valid = if bc == 6 {
                code & 31 < 14
            } else {
                pair.fast.0.bc7.control[usize::from(code & 511)].is_some()
            };
            assert_eq!(pair.check(bc, &src, 48), valid, "control {code}");
        }
    }
}

#[test]
fn large_bc7_exceeds_retained_scratch_then_decodes_a_small_request() {
    let pair = Pair::new();
    for blocks in [262_145, 7] {
        let (src, _) = encode::synthetic(Mode::Bc7, 0xbca7, blocks, 1024, &pair.fast.0);
        assert!(pair.check(7, &src, blocks * 16));
    }
}

#[test]
fn gdk_blocks_and_truncated_requests() {
    let pair = Pair::new();
    for case in GDK_CASES {
        let mut packed = unhex(case.packed);
        let mut out = vec![0; case.size];
        decode(case.bc, &packed, &mut out, &pair.fast).expect(case.name);
        assert_eq!(fnv(&out), case.hash, "{}", case.name);
        assert!(pair.check(case.bc, &packed, case.size));
        for cut in 0..packed.len() {
            assert!(
                !pair.check(case.bc, &packed[..cut], case.size),
                "{} at {cut}",
                case.name
            );
        }
        packed.extend([0, 1, 0xff, 0x10]);
        assert!(pair.check(case.bc, &packed, case.size));
    }
}

// Regression fixtures covered by `NOTICE`'s note on earlier GPL-3.0-or-later projects.
fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

struct Case {
    bc: u8,
    name: &'static str,
    size: usize,
    hash: u64,
    packed: &'static str,
}

/// Synthetic BCPack regression streams (covered by `NOTICE`'s note on earlier
/// GPL-3.0-or-later projects), each with the
/// length and FNV-1a hash of GDK `BCPackDecompress` output.
const GDK_CASES: &[Case] = &[
    Case {
        bc: 3,
        name: "bc3-ep1-ix92",
        size: 16,
        hash: 0x6959c6af874abaa5,
        packed: concat!(
            "101010101010101004040404040404040101011010101004000002080808080170e0000000000000",
            "c0200309090909020000021111111105101010100404040410040101080102020000000009020303",
            "11050202",
        ),
    },
    Case {
        bc: 3,
        name: "bc3-gdk-roundtrip-4",
        size: 4112,
        hash: 0x6de54e5a044a2261,
        packed: concat!(
            "dbdbdedddddddddc0303030303030303010101010101010104044810101010080c0ceb8d8d8d8d26",
            "2626a2e2e2e2e2aedddcdede0303030301010101100848488d26ebebe2aea2a2",
        ),
    },
    Case {
        bc: 3,
        name: "bc3-request",
        size: 1024,
        hash: 0x5de0ab2efdefac25,
        packed: concat!(
            "1f1f1f1f1f1f1f1f03830303030303030101010101010101083fa622222222101dff2e0a0a0a0a7c",
            "20f180c0c0c0c060131f1f1f1fe203030303010101012210a6a60a7c2e2ec060808013d213c213b2",
            "13a2139213821372136213521342133213221312130212f212e212d212c212b212a2129212821272",
            "126212521242123212221212120211f211e211d211c211b211a21192118211721162115211421132",
            "11221112110210f210e210d210c210b210a210921082107210621052104210321022101210021001",
        ),
    },
    Case {
        bc: 5,
        name: "bc5-ep1-ix92",
        size: 16,
        hash: 0x6d9df9ccaf4ea152,
        packed: concat!(
            "101010101010101004040404040404040101010110101010000002020808080870e0000000000000",
            "c0200303090909090000020211111111101010100404040410101010080808080000000009090909",
            "11111111",
        ),
    },
    Case {
        bc: 5,
        name: "bc5-gdk-roundtrip-1",
        size: 1024,
        hash: 0x8dd45b4f75066d25,
        packed: concat!(
            "90dbdededddddddd03030303030303030401010101010101000110100404040480007c7c06060606",
            "00826060a0a0a0a0ddddddddd003030303120101010180040404042d0606060601a0a0a0a0cfa1a1",
            "a1a1a1a1a1a1a1a1a1a01ff31e",
        ),
    },
    Case {
        bc: 5,
        name: "bc5-request",
        size: 1024,
        hash: 0x2d402e6ba5d6aea5,
        packed: concat!(
            "1f1f1f1f1f1f1f1f03830303030303030101010101010101083fa6a6222222221dff2e2e0a0a0a0a",
            "20f18080c0c0c0c0131f1f1f1fe20303030301010101222222220a0a0a0ac0c0c0c013d213c213b2",
            "13a2139213821372136213521342133213221312130212f212e212d212c212b212a2129212821272",
            "126212521242123212221212120211f211e211d211c211b211a21192118211721162115211421132",
            "11221112110210f210e210d210c210b210a210921082107210621052104210321022101210021001",
        ),
    },
    Case {
        bc: 6,
        name: "bc6-ep1-ix92",
        size: 16,
        hash: 0x0ea79b2452348c89,
        packed: concat!(
            "101010101010101004040404040404040101010101040404000002020201010170e0000000000000",
            "c0200303030202020000020202050505101010101010101004040404040404041010100101010104",
            "0808080202020201000000000000000009090903030303021111110202020205",
        ),
    },
    Case {
        bc: 6,
        name: "bc6-gdk-roundtrip-0",
        size: 512,
        hash: 0x5f48fa889a752ea5,
        packed: concat!(
            "1c11dedededcdcdc060303030303030344fe010101010101232e080808010101ffdb1d1d1d000000",
            "f835404040444444ffdddddddede9fdeec030303030305030101010101010111020202080810082a",
            "0101011d1dff1d165050504040ea40bb39187fb297276fd00a402c84237eaa2098847e5e8afad82f",
            "7e0c355329f27a82e4d89df1ba68702b5da49f5025d596e92060acc67e6c6f231a",
        ),
    },
    Case {
        bc: 6,
        name: "bc6-request",
        size: 1024,
        hash: 0x1f1924f92f74a325,
        packed: concat!(
            "1f1f1f1f1f1f1f1f03830303030303030101010101010101083fa6a6a61010101dff2e2e2e7c7c7c",
            "20f1808080606060131f1f1f1f1f1f1fe203030303030303010101010101011f222222a6a6a6a603",
            "0a0a0a2e2e2e2e01c0c0c080808080107c6013d213c213b213a21392138213721362135213421332",
            "13221312130212f212e212d212c212b212a2129212821272126212521242123212221212120211f2",
            "11e211d211c211b211a2119211821172116211521142113211221112110210f210e210d210c210b2",
            "10a210921082107210621052104210321022101210021001",
        ),
    },
    Case {
        bc: 6,
        name: "bc6-mode1-partition1",
        size: 16,
        hash: 0xdb8765aac1b58ce8,
        packed: concat!(
            "101010101010101004040404040404040101010101040404000002020201010102e0000000000000",
            "01200303030202020200020202050505101010101010101004040404040404041010100101010104",
            "0808080202020200000000000000000409090903030303091111110202020200",
        ),
    },
    Case {
        bc: 6,
        name: "bc6-mode11-partition0",
        size: 16,
        hash: 0x7f13062333c576ce,
        packed: concat!(
            "1010101010101010040404040404040401010101010404040000020202010101c050000000000000",
            "50100303030202020000020202050505101010101010101004040404040404041010100101010104",
            "0808080202020200000000000000005409090903030303001111110202020205",
        ),
    },
    Case {
        bc: 7,
        name: "bc7-ep1-ix92",
        size: 16,
        hash: 0x294124880dfc9244,
        packed: concat!(
            "101010101010101004040404040404040101010101010140000002020202024070e0000000000000",
            "c0200303030303410000020202020241101010101010101004040404040404044004100101010104",
            "4001080202020201000000000000000041020903030303024105110202020205",
        ),
    },
    Case {
        bc: 7,
        name: "bc7-gdk-roundtrip-0",
        size: 512,
        hash: 0xf645543ef6cbd325,
        packed: concat!(
            "1c10dededededede060303030303030301100101010101010c00080808080804ffc01d1d1d1d1d06",
            "f900404040404080fcdedcdddededede50d00303030303030a010101010101038004010208080801",
            "590600011d1d1d08848044504040401d23405023010077a7a7277ea7a7a7a77ea7a7a7a77ea7a7a7",
            "a77aa7a7a7a7baa7a7a7a79fa7a7a7a720a7a7a7a7a0a000",
        ),
    },
    Case {
        bc: 7,
        name: "bc7-request",
        size: 1024,
        hash: 0x774fba5eb1b54b25,
        packed: concat!(
            "1e1e1e1e1e1e1e1e03830a0a0a0a0a040101101010101070083f67676767671e1dff222222222248",
            "20f10e0e0e0e0ea2130202020202051ee2041e1e1e1e1e1e7003030a0a0a0a1e1e01021010101003",
            "4810256767676701a27c0322222222100560840e0e0e0e7c020202026013d213c213b213a2e3e3e3",
            "e3e3e3e313e3e3921382137213621352134213321322134d4d4d4d4d4d4d4d124d130212f212e212",
            "d212c212b212a2129229292929292929122929821272126212521242123212221212121f1f1f1f1f",
            "1f1f1f021f11f211e211d211c211b211a211921182a4a4a4a4a4a4a411a4a4721162115211421132",
            "112211121102109d9d9d9d9d9d9d9df29d10e210d210c210b210a210921082107210621052104210",
            "321022101210021001",
        ),
    },
    Case {
        bc: 7,
        name: "bc7-control100",
        size: 16,
        hash: 0x4d52b523c970c4f6,
        packed: concat!(
            "1010101010101010040404040404040401010101010101400000020202020240e070000000000000",
            "40900303030303410000020202020241101010101010101004040404040404044004100101010104",
            "4001080202020200000000000000002041020903030303184105110202020200",
        ),
    },
];

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    })
}
