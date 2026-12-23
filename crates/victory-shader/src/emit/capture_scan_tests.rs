//! Read-only capture scan, the first check for any shader-fix port: runs our
//! own front end (`range::build` + `resource::track`) over every shader
//! container (`*.cdxil`) in `CAPTURE_SCAN_DIR` and counts the constructs a
//! fix changes; one line per shader goes to `CAPTURE_SCAN_OUT`. Ignored by
//! default and does nothing without `CAPTURE_SCAN_DIR`. It reads game shaders
//! in place (frame recordings under state/<folder>/captures/, CLAUDE.md rule 3):
//! never point CAPTURE_SCAN_OUT into the repository.
//! First use (28 Nov): upstream #3715 (an inverted immediate-sampler LOD
//! range) and #3716 (texel coordinates with explicit gradients;
//! FORCE_UNNORMALIZED immediate samplers): 0 cases in 19,108 containers.
//! Usage: CAPTURE_SCAN_DIR=<captures>/containers CAPTURE_SCAN_OUT=<file outside git>
//!   cargo test -p victory-shader --lib capture_scan -- --ignored --nocapture
use crate::gfx10::Fields;
use crate::native::HwStage;
use crate::resource::{Role, Source};
use std::collections::BTreeMap;
use std::io::Write;
use std::panic::{AssertUnwindSafe, catch_unwind};

#[derive(Default)]
struct Tally {
    hits: BTreeMap<&'static str, (usize, usize)>,
}

impl Tally {
    fn add(&mut self, what: &'static str, n: usize) {
        if n > 0 {
            let e = self.hits.entry(what).or_default();
            e.0 += 1;
            e.1 += n;
        }
    }
}

#[test]
#[ignore]
fn capture_scan() {
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::env::var("CAPTURE_SCAN_OUT").unwrap();
    let mut per = std::fs::File::create(&out).unwrap();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
        .collect();
    files.sort();
    let mut t = Tally::default();
    let (mut built, mut tracked, mut failed) = (0usize, 0usize, 0usize);
    let mut names = BTreeMap::<&'static str, usize>::new();
    for path in &files {
        let hash = path.file_stem().unwrap().to_string_lossy().to_string();
        let bytes = std::fs::read(path).unwrap();
        let r = catch_unwind(AssertUnwindSafe(|| scan_one(&bytes)));
        let Ok(Some(one)) = r else {
            failed += 1;
            continue;
        };
        built += 1;
        if one.tracked {
            tracked += 1;
        }
        for (n, k) in &one.names {
            *names.entry(n).or_default() += k;
        }
        let mut line = Vec::new();
        for (what, n) in &one.hits {
            t.add(what, *n);
            if *n > 0 {
                line.push(format!("{what}={n}"));
            }
        }
        if !line.is_empty() {
            writeln!(per, "{hash} {:?} tracked={} {}", one.stage, one.tracked, line.join(" "))
                .unwrap();
        }
    }
    println!(
        "containers {} built {built} tracked {tracked} unreadable {failed}",
        files.len()
    );
    for (what, (shaders, sites)) in &t.hits {
        println!("{what}: {shaders} shaders, {sites} sites");
    }
    for (n, k) in &names {
        println!("op {n}: {k}");
    }
}

struct One {
    stage: HwStage,
    tracked: bool,
    hits: Vec<(&'static str, usize)>,
    names: BTreeMap<&'static str, usize>,
}

fn scan_one(container: &[u8]) -> Option<One> {
    let c = crate::dxbc::Container::parse(container).ok()?;
    let dxil = c.part(crate::FourCC::DXIL).or(c.part(crate::FourCC::ACCC))?;
    let native = crate::native_programs(dxil.data)
        .ok()?
        .into_iter()
        .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms))?;
    let (p, st) = crate::range::build(&native.patched_code(), native.wave64, native.vgprs).ok()?;
    let mut h = BTreeMap::<&'static str, usize>::new();
    let mut names = BTreeMap::<&'static str, usize>::new();
    // Raw ISA, no descriptor tracing: every image instruction.
    for b in &p.blocks {
        for inst in &b.insts {
            if let Fields::Image { unorm, .. } = &inst.fields {
                let n = inst.name();
                *names.entry(n).or_default() += 1;
                if *unorm {
                    *h.entry("isa_unorm_any").or_default() += 1;
                    if n.starts_with("image_sample") || n.starts_with("image_gather") {
                        *h.entry("isa_unorm_sample").or_default() += 1;
                    }
                    if matches!(n, "image_sample_d" | "image_sample_d_cl") {
                        *h.entry("isa_unorm_sample_d").or_default() += 1;
                    }
                }
                if matches!(n, "image_sample_d" | "image_sample_d_cl") {
                    *h.entry("isa_sample_d").or_default() += 1;
                }
            }
        }
    }
    let res = crate::resource::track(&p, &native.layout, native.stage, st.as_ref().ok());
    let tracked = res.is_ok();
    if let Ok(res) = res {
        for d in res.descriptors.iter().filter(|d| d.role == Role::Sampler) {
            let inst = &p.blocks[d.site.0].insts[d.site.1];
            let name = inst.name();
            let unorm = matches!(inst.fields, Fields::Image { unorm: true, .. });
            let leaves = d.source.leaves();
            let consts: Vec<&Vec<u32>> = leaves
                .iter()
                .filter_map(|s| match s {
                    Source::Constant(w) => Some(w),
                    _ => None,
                })
                .collect();
            if consts.is_empty() {
                *h.entry("sampler_from_memory").or_default() += 1;
                continue;
            }
            *h.entry("sampler_immediate").or_default() += 1;
            let bits = |w: u32, at: u32, n: u32| w >> at & ((1 << n) - 1);
            let mut force = Vec::new();
            for w in &consts {
                if w.len() < 3 {
                    continue;
                }
                let mip = bits(w[2], 26, 2);
                let (lo, hi) = (bits(w[1], 0, 12), bits(w[1], 12, 12));
                if mip != 0 && lo > hi {
                    *h.entry("3715_inverted_lod_immediate").or_default() += 1;
                }
                if mip == 0 && lo > 0 {
                    *h.entry("info_mipnone_minlod_gt0_immediate").or_default() += 1;
                }
                force.push(w[0] & 0x8000 != 0);
            }
            let any_force = force.iter().any(|&f| f);
            if force.len() > 1 && force.iter().any(|&f| f != force[0]) {
                *h.entry("3716_mixed_force_phi_new_refusal").or_default() += 1;
            }
            if any_force {
                *h.entry("3716_force_unnormalized_immediate").or_default() += 1;
                if !unorm {
                    *h.entry("3716_force_without_inst_unorm").or_default() += 1;
                }
            }
            if matches!(name, "image_sample_d" | "image_sample_d_cl") && (unorm || any_force) {
                *h.entry("3716_unnormalized_sample_d").or_default() += 1;
            }
        }
    }
    Some(One {
        stage: native.stage,
        tracked,
        hits: h.into_iter().collect(),
        names,
    })
}

/// The translation options of a run with `shared/play.sh`'s defaults under
/// Wine (D3DMetal, 32-lane waves), for [`halves_scan`]; `hash` names the
/// container (its file name) for the per-program lists.
pub(super) fn run_options(hash: &str) -> crate::emit::Options {
    const WHOLE_WAVE_LDS: [&str; 7] = [
        "03e3e26783a5799b",
        "fd8393c7f4e0e3da",
        "7168dd781ca7efb9",
        "d2b169b82f67ec5b",
        "edb8e66237fc38e6",
        "049459e0c78e0d50",
        "11276d0c8bbe180a",
    ];
    crate::emit::Options {
        view_marks: true,
        atomic_locks: true,
        atomic_lock_rounds: true,
        bias_as_gradients: true,
        host_wave32: true,
        narrow_waves: true,
        halves_local: true,
        halves_shared_lds: true,
        early_depth: true,
        atomic_lock_helpers: true,
        atomic_lock_keys: true,
        halves_exchange: true,
        uav_size_level0: hash == "07f451a14b13fecb",
        halves_walk: true,
        wide_loads: true,
        lds_rounds: true,
        descriptor_as_data: true,
        halves_whole_wave: true,
        halves_whole_wave_no_lds: !WHOLE_WAVE_LDS.contains(&hash),
        ..Default::default()
    }
}

/// [`run_options`] as the Mac line's launcher sets a run on native Metal
/// (`tools/macos`, the switches a run's log lists), for
/// [`site_slots_scan`]. `SITE_SLOTS_SET` (`name=0|1,...`) sets a named
/// option another way, to match a run whose translations are at hand
/// without building again.
fn metal_run_options(hash: &str) -> crate::emit::Options {
    let mut o = crate::emit::Options {
        view_marks: false,
        halves_group_skip: true,
        halves_fast_first: true,
        f16_host: true,
        quad_swap: true,
        host_daz: true,
        fast_minmax: true,
        plain_legacy_mul: true,
        ..run_options(hash)
    };
    for set in std::env::var("SITE_SLOTS_SET").unwrap_or_default().split(',') {
        let Some((name, value)) = set.split_once('=') else { continue };
        let on = value.trim() == "1";
        let field = match name.trim() {
            "view_marks" => &mut o.view_marks,
            "atomic_locks" => &mut o.atomic_locks,
            "atomic_lock_rounds" => &mut o.atomic_lock_rounds,
            "atomic_umax" => &mut o.atomic_umax,
            "bias_as_gradients" => &mut o.bias_as_gradients,
            "narrow_waves" => &mut o.narrow_waves,
            "early_depth" => &mut o.early_depth,
            "lds_order" => &mut o.lds_order,
            "halves_across" => &mut o.halves_across,
            "wide_loads" => &mut o.wide_loads,
            "typed_gap" => &mut o.typed_gap,
            "bvh_miss" => &mut o.bvh_miss,
            "lds_rounds" => &mut o.lds_rounds,
            "halves_whole_wave_no_lds" => &mut o.halves_whole_wave_no_lds,
            "code_table_loads" => &mut o.code_table_loads,
            "cross_page_reads" => &mut o.cross_page_reads,
            "memory_quiet" => &mut o.memory_quiet,
            "memory_reuse" => &mut o.memory_reuse,
            "memory_guard" => &mut o.memory_guard,
            "fast_math" => &mut o.fast_math,
            "fast_flush" => &mut o.fast_flush,
            "no_read_marks" => &mut o.no_read_marks,
            "no_write_marks" => &mut o.no_write_marks,
            "host_read_marks" => &mut o.host_read_marks,
            "f16_host" => &mut o.f16_host,
            "quad_swap" => &mut o.quad_swap,
            "host_daz" => &mut o.host_daz,
            "fast_minmax" => &mut o.fast_minmax,
            "plain_legacy_mul" => &mut o.plain_legacy_mul,
            "halves_group_skip" => &mut o.halves_group_skip,
            "halves_fast_first" => &mut o.halves_fast_first,
            other => panic!("SITE_SLOTS_SET: no option {other:?}"),
        };
        *field = on;
    }
    o
}

/// Mac (`Options::halves_site_slots`, from macbox-gdk a7b3583): the
/// programs in `SITE_SLOTS_DIR` (console containers, the first 16
/// characters of a file's name its hash) translated as a run on Metal
/// translates them ([`metal_run_options`]) and again with a lockstep
/// branch's own slots, both written to `SITE_SLOTS_OUT` (outside the
/// repository: game-derived) as `<hash>.base.dxil` and `<hash>.sited.dxil`,
/// for a count of their group barriers and a comparison of the first with
/// the run's own translation. Ignored by default and does nothing without
/// `SITE_SLOTS_DIR`.
/// Usage: SITE_SLOTS_DIR=<folder> SITE_SLOTS_OUT=<folder outside git>
///   cargo test -p victory-shader --lib site_slots_scan -- --ignored --nocapture
#[test]
#[ignore]
fn site_slots_scan() {
    let Ok(dir) = std::env::var("SITE_SLOTS_DIR") else {
        return;
    };
    let out = std::path::PathBuf::from(std::env::var("SITE_SLOTS_OUT").unwrap());
    std::fs::create_dir_all(&out).unwrap();
    let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok().map(|e| e.path())).collect();
    files.sort();
    // On a thread with the stack `shader_clean_scan` gives its own: the
    // title's largest programs are among these.
    std::thread::scope(|sc| {
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn_scoped(sc, || site_slots_scan_files(&files, &out))
            .unwrap();
    });
}

fn site_slots_scan_files(files: &[std::path::PathBuf], out: &std::path::Path) {
    for path in files {
        let name = path.file_stem().unwrap().to_string_lossy().to_string();
        let Some(hash) = name.get(..16) else { continue };
        let bytes = std::fs::read(path).unwrap();
        let run = metal_run_options(hash);
        let made = catch_unwind(AssertUnwindSafe(|| {
            let base = crate::emit::translate_with(&bytes, run);
            let sited = crate::emit::translate_with(&bytes, crate::emit::Options { halves_site_slots: true, ..run });
            (base, sited)
        }));
        let Ok((base, sited)) = made else {
            println!("{hash} panicked");
            continue;
        };
        let how = compare(&base, &sited);
        let size = |r: &Result<crate::emit::HostShader, crate::ShaderError>| match r {
            Ok(s) => s.dxil.len().to_string(),
            Err(e) => format!("refused: {e}"),
        };
        println!("{hash} base {} sited {} {how}", size(&base), size(&sited));
        for (label, r) in [("base", &base), ("sited", &sited)] {
            if let Ok(s) = r {
                std::fs::write(out.join(format!("{hash}.{label}.dxil")), &s.dxil).unwrap();
            }
        }
    }
}

/// How a translation with one switch on compares with the run's.
fn compare(
    base: &Result<crate::emit::HostShader, crate::ShaderError>,
    with: &Result<crate::emit::HostShader, crate::ShaderError>,
) -> &'static str {
    match (base, with) {
        (Ok(a), Ok(b)) if a.dxil == b.dxil => "same",
        (Ok(_), Ok(_)) => "changed",
        (Ok(_), Err(_)) => "now_refused",
        (Err(_), Ok(_)) => "now_translated",
        (Err(a), Err(b)) if a.to_string() == b.to_string() => "same",
        (Err(_), Err(_)) => "refused_otherwise",
    }
}

/// trustno1 #2389 (`Options::halves_uniform_strict`) and #2421
/// (`lower::uav_order`) over the recorded wave64 compute programs: which
/// translations the strict analysis changes, and which programs have the
/// UAV order pattern (barriers that would order it, divergent sites no
/// barrier can). One line per program with either to `CAPTURE_SCAN_OUT`.
/// Usage as [`capture_scan`], with `capture_scan::halves_scan`.
#[test]
#[ignore]
fn halves_scan() {
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::env::var("CAPTURE_SCAN_OUT").unwrap();
    let mut per = std::fs::File::create(&out).unwrap();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
        .collect();
    files.sort();
    let mut tally = BTreeMap::<String, usize>::new();
    let mut add = |what: String| *tally.entry(what).or_default() += 1;
    for path in &files {
        let hash = path.file_stem().unwrap().to_string_lossy().to_string();
        let bytes = std::fs::read(path).unwrap();
        let wave64_cs = || {
            let c = crate::dxbc::Container::parse(&bytes).ok()?;
            let dxil = c.part(crate::FourCC::DXIL).or(c.part(crate::FourCC::ACCC))?;
            let native = crate::native_programs(dxil.data).ok()?.into_iter().find(|p| {
                matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms)
            })?;
            match native.io {
                crate::native::StageIo::Cs(cs) if native.wave64 => {
                    Some(cs.threads.iter().product::<u32>())
                }
                _ => None,
            }
        };
        let Some(threads) = wave64_cs() else {
            continue;
        };
        add(format!("wave64 compute, groups over 32: {}", threads > 32));
        let run = run_options(&hash);
        let r = catch_unwind(AssertUnwindSafe(|| {
            let _ = crate::emit::halves_order_sites();
            let base = crate::emit::translate_with(&bytes, run);
            let order = crate::emit::halves_order_sites();
            let strict = crate::emit::translate_with(
                &bytes,
                crate::emit::Options {
                    halves_uniform_strict: true,
                    ..run
                },
            );
            let ordered = crate::emit::translate_with(
                &bytes,
                crate::emit::Options {
                    halves_order: true,
                    ..run
                },
            );
            (base.is_ok(), order, compare(&base, &strict), compare(&base, &ordered))
        }));
        let Ok((translated, order, strict, ordered)) = r else {
            add("panicked".into());
            continue;
        };
        add(format!("translated: {translated}"));
        add(format!("#2389 strict: {strict}"));
        add(format!("#2421 VICTORY_HALVES_ORDER=1: {ordered}"));
        let mut line = Vec::new();
        if strict != "same" {
            line.push(format!("strict={strict}"));
        }
        if let Some([barriers, unordered]) = order {
            add(format!("#2421 pattern (translated: {translated})"));
            if barriers > 0 {
                add("#2421 with barriers".into());
            }
            if unordered > 0 {
                add("#2421 with unordered sites".into());
            }
            line.push(format!("order barriers={barriers} unordered={unordered} ordered={ordered}"));
        }
        if !line.is_empty() {
            writeln!(per, "{hash} threads={threads} translated={translated} {}", line.join(" ")).unwrap();
        }
    }
    println!("containers {}", files.len());
    for (what, n) in &tally {
        println!("{what}: {n}");
    }
}

/// Mac (prep110): the clean-up passes (`Options::shader_clean`, from
/// notmytempo's `emit/bitcode/opt.rs`) over the recorded containers. Each is
/// translated with the run's options and every pass; for the module it
/// keeps, `bitcode::opt::check` gives the written instructions (joins
/// included), blocks and conditional branches and the bitcode's bytes
/// without and with the passes, whether the module is in SSA form, and
/// whether it does what it did on made-up inputs. One line per program to
/// `CAPTURE_SCAN_OUT`; totals by stage printed. Usage as [`capture_scan`],
/// with `capture_scan::shader_clean_scan`; `CAPTURE_SCAN_THREADS` (default 4).
#[test]
#[ignore]
fn shader_clean_scan() {
    use super::bitcode::opt::check;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::env::var("CAPTURE_SCAN_OUT").unwrap();
    let threads: usize = std::env::var("CAPTURE_SCAN_THREADS")
        .ok()
        .and_then(|t| t.parse().ok())
        .unwrap_or(4);
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
        .collect();
    files.sort();
    let next = AtomicUsize::new(0);
    let lines = Mutex::new(Vec::<(String, String)>::new());
    let tally = Mutex::new(BTreeMap::<String, [usize; 8]>::new());
    let add = |key: String, v: [usize; 8]| {
        let mut t = tally.lock().unwrap();
        let e = t.entry(key).or_default();
        for (a, b) in e.iter_mut().zip(v) {
            *a += b;
        }
    };
    std::thread::scope(|sc| {
        for _ in 0..threads {
            std::thread::Builder::new()
                .stack_size(256 << 20)
                .spawn_scoped(sc, || {
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = files.get(k) else { break };
                        let hash = path.file_stem().unwrap().to_string_lossy().to_string();
                        let bytes = std::fs::read(path).unwrap();
                        let r = catch_unwind(AssertUnwindSafe(|| {
                            check::arm(true);
                            let options = crate::emit::Options {
                                shader_clean: crate::emit::clean::ALL,
                                ..run_options(&hash)
                            };
                            let t = crate::emit::translate_with(&bytes, options);
                            let found = t.as_ref().ok().map(|s| (s.stage, check::take(&s.dxil)));
                            check::arm(false);
                            found
                        }));
                        let line = match r {
                            Err(_) => {
                                add("panicked".into(), [1, 0, 0, 0, 0, 0, 0, 0]);
                                "panicked".to_string()
                            }
                            Ok(None) => {
                                add("refused".into(), [1, 0, 0, 0, 0, 0, 0, 0]);
                                continue;
                            }
                            Ok(Some((stage, None))) => {
                                add(format!("{stage:?} no report"), [1, 0, 0, 0, 0, 0, 0, 0]);
                                format!("{stage:?} no report")
                            }
                            Ok(Some((stage, Some(rep)))) => {
                                let (b, a) = (rep.before, rep.after);
                                let v = [1, b.1, a.1, b.0, a.0, b.2, a.2, 0];
                                add(format!("{stage:?}"), v);
                                add("all".into(), [1, b.1, a.1, b.0, a.0, b.2, a.2, 0]);
                                add("all bytes".into(), [1, rep.bytes_before, rep.bitcode.0, 0, 0, 0, 0, 0]);
                                let mut flags = Vec::new();
                                if let Some(d) = &rep.differs {
                                    add("differs".into(), [1, 0, 0, 0, 0, 0, 0, 0]);
                                    flags.push(format!("DIFFERS {d}"));
                                }
                                if let Some(e) = &rep.ssa_before {
                                    add("ssa before".into(), [1, 0, 0, 0, 0, 0, 0, 0]);
                                    flags.push(format!("ssa_before {e}"));
                                }
                                if let Some(e) = &rep.ssa_after {
                                    add("ssa after".into(), [1, 0, 0, 0, 0, 0, 0, 0]);
                                    flags.push(format!("SSA_AFTER {e}"));
                                }
                                if rep.cut {
                                    add("cut".into(), [1, 0, 0, 0, 0, 0, 0, 0]);
                                    flags.push("cut".into());
                                }
                                format!(
                                    "{stage:?} insts {} {} blocks {} {} branches {} {} bytes {} {} {}",
                                    b.1, a.1, b.0, a.0, b.2, a.2, rep.bytes_before, rep.bitcode.0,
                                    flags.join(" ")
                                )
                            }
                        };
                        lines.lock().unwrap().push((hash, line));
                    }
                })
                .unwrap();
        }
    });
    let mut lines = lines.into_inner().unwrap();
    lines.sort();
    let mut per = std::fs::File::create(&out).unwrap();
    writeln!(per, "hash stage insts_before insts_after blocks_before blocks_after branches_before branches_after bytes_before bytes_after flags").unwrap();
    for (hash, line) in &lines {
        writeln!(per, "{hash} {line}").unwrap();
    }
    println!("containers {}", files.len());
    for (what, v) in tally.into_inner().unwrap() {
        if what == "all bytes" {
            let cut = 100.0 * (v[1] as f64 - v[2] as f64) / v[1].max(1) as f64;
            println!("bitcode bytes: {} -> {} (-{cut:.1} %)", v[1], v[2]);
        } else if v[1] > 0 {
            let pct = |x: usize, y: usize| 100.0 * (x as f64 - y as f64) / x.max(1) as f64;
            println!(
                "{what}: {} programs, instructions {} -> {} (-{:.1} %), blocks {} -> {} (-{:.1} %), branches {} -> {} (-{:.1} %)",
                v[0], v[1], v[2], pct(v[1], v[2]), v[3], v[4], pct(v[3], v[4]), v[5], v[6], pct(v[5], v[6])
            );
        } else {
            println!("{what}: {}", v[0]);
        }
    }
}

/// notmytempo's shader speed-ups as ported (`Options::fast_math`,
/// `fast_flush`, `halves_fast_first`) over every recorded program: per
/// switch, which translations change, the DXIL bytes saved, and whether any
/// translation is now refused (none should be). Run on four threads (each
/// lowering's thread-local state stays on its thread). One line per changed
/// program to `CAPTURE_SCAN_OUT`. Usage as [`capture_scan`], with
/// `capture_scan::fast_scan`; `CAPTURE_SCAN_EVERY=n` takes every n-th file.
#[test]
#[ignore]
fn fast_scan() {
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::env::var("CAPTURE_SCAN_OUT").unwrap();
    let every: usize = std::env::var("CAPTURE_SCAN_EVERY").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
        .collect();
    files.sort();
    let files: Vec<_> = files.into_iter().step_by(every.max(1)).collect();
    type Switch = (&'static str, fn(crate::emit::Options) -> crate::emit::Options);
    const SWITCHES: [Switch; 4] = [
        ("VICTORY_FAST_MATH=1", |o| crate::emit::Options { fast_math: true, ..o }),
        ("VICTORY_FAST_FLUSH=1", |o| crate::emit::Options { fast_flush: true, ..o }),
        ("VICTORY_HALVES_FAST_FIRST=1", |o| crate::emit::Options { halves_fast_first: true, ..o }),
        ("all three", |o| crate::emit::Options {
            fast_math: true,
            fast_flush: true,
            halves_fast_first: true,
            ..o
        }),
    ];
    let next = std::sync::atomic::AtomicUsize::new(0);
    let lines = std::sync::Mutex::new(Vec::<String>::new());
    // per switch: (changed, bytes before, bytes after, now refused); and per
    // stage of the changed ones
    let tally = std::sync::Mutex::new((BTreeMap::<String, (usize, i64, i64, usize)>::new(), 0usize, 0usize));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let hash = path.file_stem().unwrap().to_string_lossy().to_string();
                    let bytes = std::fs::read(path).unwrap();
                    let run = run_options(&hash);
                    let r = catch_unwind(AssertUnwindSafe(|| {
                        let base = crate::emit::translate_with(&bytes, run);
                        let with: Vec<_> = SWITCHES
                            .iter()
                            .map(|(_, on)| crate::emit::translate_with(&bytes, on(run)))
                            .collect();
                        (base, with)
                    }));
                    let mut t = tally.lock().unwrap();
                    t.1 += 1;
                    let Ok((base, with)) = r else {
                        t.2 += 1;
                        continue;
                    };
                    let mut line = Vec::new();
                    for ((name, _), w) in SWITCHES.iter().zip(&with) {
                        let e = t.0.entry((*name).to_string()).or_default();
                        match (&base, w) {
                            (Ok(a), Ok(b)) if a.dxil != b.dxil => {
                                e.0 += 1;
                                e.1 += a.dxil.len() as i64;
                                e.2 += b.dxil.len() as i64;
                                line.push(format!("{name}:{:?}:{}->{}", a.stage, a.dxil.len(), b.dxil.len()));
                                let k = format!("{name} changed, {:?}", a.stage);
                                t.0.entry(k).or_default().0 += 1;
                            }
                            (Ok(_), Err(_)) => {
                                e.3 += 1;
                                line.push(format!("{name}:now_refused"));
                            }
                            _ => {}
                        }
                    }
                    if base.is_ok() {
                        t.0.entry("translated".into()).or_default().0 += 1;
                    }
                    drop(t);
                    if !line.is_empty() {
                        lines.lock().unwrap().push(format!("{hash} {}", line.join(" ")));
                    }
                }
            });
        }
    });
    let mut per = std::fs::File::create(&out).unwrap();
    let mut lines = lines.into_inner().unwrap();
    lines.sort();
    for l in &lines {
        writeln!(per, "{l}").unwrap();
    }
    let (t, n, panicked) = tally.into_inner().unwrap();
    println!("containers {n} panicked {panicked}");
    for (what, (changed, before, after, refused)) in &t {
        if *before > 0 {
            println!(
                "{what}: changed {changed}, DXIL {before} -> {after} bytes ({:+.2}%), now refused {refused}",
                100.0 * (*after - *before) as f64 / *before as f64
            );
        } else {
            println!("{what}: {changed} (now refused {refused})");
        }
    }
}

/// mac #805 (GDemay): a lane mask in the high word of a scalar pair read as a
/// number. One line per recorded wave64 compute program to
/// `CAPTURE_SCAN_OUT`: its hash, group size, and a hash of its translation
/// under [`run_options`] (or the refusal), so that two builds' outputs diff
/// into the programs a translator change touches. Usage as [`capture_scan`],
/// with `capture_scan::translation_hashes`.
#[test]
#[ignore]
fn translation_hashes() {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::env::var("CAPTURE_SCAN_OUT").unwrap();
    let mut per = std::fs::File::create(&out).unwrap();
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
        .collect();
    files.sort();
    let (mut programs, mut refused) = (0usize, 0usize);
    for path in &files {
        let hash = path.file_stem().unwrap().to_string_lossy().to_string();
        let bytes = std::fs::read(path).unwrap();
        let wave64_cs = || {
            let c = crate::dxbc::Container::parse(&bytes).ok()?;
            let dxil = c.part(crate::FourCC::DXIL).or(c.part(crate::FourCC::ACCC))?;
            let native = crate::native_programs(dxil.data).ok()?.into_iter().find(|p| {
                matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms)
            })?;
            match native.io {
                crate::native::StageIo::Cs(cs) if native.wave64 => {
                    Some(cs.threads.iter().product::<u32>())
                }
                _ => None,
            }
        };
        let Some(threads) = wave64_cs() else {
            continue;
        };
        programs += 1;
        let r = catch_unwind(AssertUnwindSafe(|| {
            match crate::emit::translate_with(&bytes, run_options(&hash)) {
                Ok(s) => {
                    let mut h = DefaultHasher::new();
                    s.dxil.hash(&mut h);
                    format!("{:016x}", h.finish())
                }
                Err(e) => format!("refused: {e}"),
            }
        }));
        let what = r.unwrap_or_else(|_| "panicked".into());
        if what.starts_with("refused") {
            refused += 1;
        }
        writeln!(per, "{hash} threads={threads} {what}").unwrap();
    }
    println!("containers {} wave64 compute {programs} refused {refused}", files.len());
}

/// Our translations of chosen recorded programs, written out for a
/// comparison with another translator's (`notes/shader-compare.md`): for
/// each container named in `COMPARE_LIST` (one hash a line; `CAPTURE_SCAN_EVERY=n`
/// with no list takes every n-th file), the run's translation
/// ([`run_options`]) as `<hash>.dxil` in `COMPARE_OUT` (outside the
/// repository: game-derived), and one line to `COMPARE_OUT/ours.tsv`: hash,
/// stage, console wave64, VGPRs, console instructions, DXIL bytes or the
/// refusal. `COMPARE_NO_MARKS=1` leaves out the write and read marks
/// (`Options::view_marks`). Usage as [`capture_scan`], with
/// `capture_scan::compare_dump`.
#[test]
#[ignore]
fn compare_dump() {
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::path::PathBuf::from(std::env::var("COMPARE_OUT").unwrap());
    std::fs::create_dir_all(&out).unwrap();
    let hashes: Vec<String> = match std::env::var("COMPARE_LIST") {
        Ok(list) => std::fs::read_to_string(list)
            .unwrap()
            .lines()
            .map(|l| l.split_whitespace().next().unwrap_or("").to_string())
            .filter(|h| h.len() == 16)
            .collect(),
        Err(_) => {
            let every: usize =
                std::env::var("CAPTURE_SCAN_EVERY").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
            let mut files: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
                .map(|p| p.file_stem().unwrap().to_string_lossy().to_string())
                .collect();
            files.sort();
            files.into_iter().step_by(every.max(1)).collect()
        }
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let lines = std::sync::Mutex::new(Vec::<String>::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(hash) = hashes.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let Ok(bytes) = std::fs::read(std::path::Path::new(&dir).join(format!("{hash}.cdxil"))) else {
                        lines.lock().unwrap().push(format!("{hash}\t-\t-\t-\t-\tmissing"));
                        continue;
                    };
                    let native = catch_unwind(AssertUnwindSafe(|| {
                        let c = crate::dxbc::Container::parse(&bytes).ok()?;
                        let dxil = c.part(crate::FourCC::DXIL).or(c.part(crate::FourCC::ACCC))?;
                        let n = crate::native_programs(dxil.data).ok()?.into_iter().find(|p| {
                            matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms)
                        })?;
                        let insts = crate::range::build(&n.patched_code(), n.wave64, n.vgprs)
                            .ok()
                            .map(|(p, _)| p.blocks.iter().map(|b| b.insts.len()).sum::<usize>());
                        Some((format!("{:?}", n.stage), n.wave64, n.vgprs, insts))
                    }))
                    .ok()
                    .flatten();
                    let mut run = run_options(hash);
                    // COMPARE_NO_MARKS=1: the same without write and read marks (what they cost in code).
                    if std::env::var("COMPARE_NO_MARKS").is_ok_and(|v| v == "1") {
                        run.view_marks = false;
                    }
                    let made = catch_unwind(AssertUnwindSafe(|| crate::emit::translate_with(&bytes, run)));
                    let (stage, w64, vgprs, insts) = native
                        .map(|(s, w, v, i)| (s, w.to_string(), v.to_string(), i.map_or("-".into(), |i| i.to_string())))
                        .unwrap_or(("-".into(), "-".into(), "-".into(), "-".into()));
                    let what = match made {
                        Ok(Ok(h)) => {
                            std::fs::write(out.join(format!("{hash}.dxil")), &h.dxil).unwrap();
                            h.dxil.len().to_string()
                        }
                        Ok(Err(e)) => format!("refused: {e}").replace(['\t', '\n'], " "),
                        Err(_) => "panicked".into(),
                    };
                    lines.lock().unwrap().push(format!("{hash}\t{stage}\t{w64}\t{vgprs}\t{insts}\t{what}"));
                }
            });
        }
    });
    let mut lines = lines.into_inner().unwrap();
    lines.sort();
    let mut f = std::fs::File::create(out.join("ours.tsv")).unwrap();
    for l in &lines {
        writeln!(f, "{l}").unwrap();
    }
    println!("programs {}", lines.len());
}

/// The console instructions of the programs in `COMPARE_LIST`, by name: one
/// line a program and name to `COMPARE_OUT/ops.tsv` (hash, name, count).
/// Usage as [`compare_dump`], with `capture_scan::compare_ops`.
#[test]
#[ignore]
fn compare_ops() {
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::path::PathBuf::from(std::env::var("COMPARE_OUT").unwrap());
    std::fs::create_dir_all(&out).unwrap();
    let list = std::fs::read_to_string(std::env::var("COMPARE_LIST").unwrap()).unwrap();
    let mut f = std::fs::File::create(out.join("ops.tsv")).unwrap();
    for hash in list.lines().filter_map(|l| l.split_whitespace().next()).filter(|h| h.len() == 16) {
        let Ok(bytes) = std::fs::read(std::path::Path::new(&dir).join(format!("{hash}.cdxil"))) else {
            continue;
        };
        let names = catch_unwind(AssertUnwindSafe(|| {
            let c = crate::dxbc::Container::parse(&bytes).ok()?;
            let dxil = c.part(crate::FourCC::DXIL).or(c.part(crate::FourCC::ACCC))?;
            let n = crate::native_programs(dxil.data)
                .ok()?
                .into_iter()
                .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms))?;
            let (p, _) = crate::range::build(&n.patched_code(), n.wave64, n.vgprs).ok()?;
            let mut m = BTreeMap::<&'static str, usize>::new();
            for b in &p.blocks {
                for i in &b.insts {
                    *m.entry(i.name()).or_default() += 1;
                }
            }
            Some(m)
        }))
        .ok()
        .flatten();
        for (name, n) in names.unwrap_or_default() {
            writeln!(f, "{hash}\t{name}\t{n}").unwrap();
        }
    }
}

/// Mac (prep115, the marks census): what the read marks of the programs in
/// `COMPARE_LIST` (or every n-th container, as [`compare_dump`]) index by,
/// translated with the run's options ([`run_options`]): one line a program
/// to `COMPARE_OUT/marks.tsv`: hash, stage, the read marks whose heap index
/// is made of constants, of user data, of constant-buffer dwords and of
/// anything else ([`crate::emit::bitcode::MadeOf`]), the write marks,
/// whether the program binds the bitmap (marks or 64-bit atomic locks) and
/// takes descriptors from the heap itself, the read marks left out as set
/// already and those left to the host (both with `MARKS_CENSUS_HOST=1`),
/// or the refusal. Game-derived
/// counts only (no code); keep `COMPARE_OUT` outside the repository. Usage
/// as [`capture_scan`], with `capture_scan::marks_census`.
#[test]
#[ignore]
fn marks_census() {
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::path::PathBuf::from(std::env::var("COMPARE_OUT").unwrap());
    std::fs::create_dir_all(&out).unwrap();
    let hashes: Vec<String> = match std::env::var("COMPARE_LIST") {
        Ok(list) => std::fs::read_to_string(list)
            .unwrap()
            .lines()
            .map(|l| l.split_whitespace().next().unwrap_or("").to_string())
            .filter(|h| h.len() == 16)
            .collect(),
        Err(_) => {
            let every: usize =
                std::env::var("CAPTURE_SCAN_EVERY").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
            let mut files: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
                .map(|p| p.file_stem().unwrap().to_string_lossy().to_string())
                .collect();
            files.sort();
            files.into_iter().step_by(every.max(1)).collect()
        }
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let lines = std::sync::Mutex::new(Vec::<String>::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(hash) = hashes.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let Ok(bytes) = std::fs::read(std::path::Path::new(&dir).join(format!("{hash}.cdxil"))) else {
                        lines.lock().unwrap().push(format!("{hash}\t-\tmissing"));
                        continue;
                    };
                    let _ = crate::emit::lower::take_mark_sites();
                    let mut options = run_options(hash);
                    // MARKS_CENSUS_HOST=1: with read marks left to the host
                    // (and repeated ones left out).
                    options.host_read_marks = std::env::var("MARKS_CENSUS_HOST").is_ok_and(|v| v == "1");
                    let made = catch_unwind(AssertUnwindSafe(|| crate::emit::translate_with(&bytes, options)));
                    let sites = crate::emit::lower::take_mark_sites();
                    let line = match made {
                        Ok(Ok(h)) => format!(
                            "{hash}\t{:?}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                            h.stage,
                            sites[0],
                            sites[1],
                            sites[2],
                            sites[3],
                            sites[4],
                            u8::from(h.view_marks),
                            u8::from(h.heap),
                            sites[5],
                            sites[6]
                        ),
                        Ok(Err(e)) => format!("{hash}\t-\trefused: {e}").replace('\n', " "),
                        Err(_) => format!("{hash}\t-\tpanicked"),
                    };
                    lines.lock().unwrap().push(line);
                }
            });
        }
    });
    let mut lines = lines.into_inner().unwrap();
    lines.sort();
    let mut f = std::fs::File::create(out.join("marks.tsv")).unwrap();
    for l in &lines {
        writeln!(f, "{l}").unwrap();
    }
    println!("programs {}", lines.len());
}

/// Mac (`Options::fast_minmax`, from macbox-gdk a7b3583) over the recorded
/// containers, on a host that reads denormals as zeros
/// (`Options::host_daz`), with and without `Options::fast_math`: which
/// translations change, the instructions written without and with the
/// switch (counted by `bitcode::opt::check` before any clean-up pass),
/// whether a translation is now refused or panics (none should), and
/// whether the changed module is still in SSA form (the exact form's bits
/// are made where they are read). One line per changed program to
/// `CAPTURE_SCAN_OUT`. Usage as [`capture_scan`], with
/// `capture_scan::minmax_scan`; `CAPTURE_SCAN_EVERY=n` takes every n-th
/// file, `CAPTURE_SCAN_THREADS` (default 4).
#[test]
#[ignore]
fn minmax_scan() {
    use super::bitcode::opt::check;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let Ok(dir) = std::env::var("CAPTURE_SCAN_DIR") else {
        return;
    };
    let out = std::env::var("CAPTURE_SCAN_OUT").unwrap();
    let every: usize = std::env::var("CAPTURE_SCAN_EVERY").ok().and_then(|n| n.parse().ok()).unwrap_or(1);
    let threads: usize = std::env::var("CAPTURE_SCAN_THREADS").ok().and_then(|t| t.parse().ok()).unwrap_or(4);
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "cdxil"))
        .collect();
    files.sort();
    let files: Vec<_> = files.into_iter().step_by(every.max(1)).collect();
    // The instructions `check` counts in a translation before the passes,
    // and what it says of the module's SSA form.
    let counted = |bytes: &[u8], options: crate::emit::Options| {
        check::arm(true);
        let t = crate::emit::translate_with(bytes, crate::emit::Options { shader_clean: crate::emit::clean::DEAD, ..options });
        let found = t.ok().and_then(|s| check::take(&s.dxil)).map(|rep| (rep.before.1, rep.ssa_before));
        check::arm(false);
        found
    };
    let next = AtomicUsize::new(0);
    let lines = Mutex::new(Vec::<String>::new());
    let tally = Mutex::new(BTreeMap::<String, [usize; 3]>::new());
    let add = |key: String, v: [usize; 3]| {
        let mut t = tally.lock().unwrap();
        let e = t.entry(key).or_default();
        for (a, b) in e.iter_mut().zip(v) {
            *a += b;
        }
    };
    std::thread::scope(|sc| {
        for _ in 0..threads {
            std::thread::Builder::new()
                .stack_size(256 << 20)
                .spawn_scoped(sc, || {
                    while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let hash = path.file_stem().unwrap().to_string_lossy().to_string();
                        let bytes = std::fs::read(path).unwrap();
                        let run = crate::emit::Options { host_daz: true, ..run_options(&hash) };
                        for (name, base) in [("host_daz", run), ("host_daz + fast_math", crate::emit::Options { fast_math: true, ..run })] {
                            let with = crate::emit::Options { fast_minmax: true, ..base };
                            let r = catch_unwind(AssertUnwindSafe(|| {
                                let (a, b) = (crate::emit::translate_with(&bytes, base), crate::emit::translate_with(&bytes, with));
                                let what = compare(&a, &b);
                                let stage = a.as_ref().ok().map(|s| format!("{:?}", s.stage));
                                let counts = (what == "changed").then(|| (counted(&bytes, base), counted(&bytes, with)));
                                (what, stage, counts)
                            }));
                            let Ok((what, stage, counts)) = r else {
                                add(format!("{name}: panicked"), [1, 0, 0]);
                                lines.lock().unwrap().push(format!("{hash} {name} panicked"));
                                continue;
                            };
                            add(format!("{name}: {what}"), [1, 0, 0]);
                            let Some((Some((before, _)), Some((after, ssa)))) = counts else {
                                if what != "same" {
                                    lines.lock().unwrap().push(format!("{hash} {name} {what}"));
                                }
                                continue;
                            };
                            let stage = stage.unwrap_or_default();
                            add(format!("{name}: changed, {stage}"), [1, before, after]);
                            add(format!("{name}: changed, all"), [1, before, after]);
                            if after > before {
                                add(format!("{name}: longer"), [1, before, after]);
                            }
                            let flag = match &ssa {
                                Some(e) => {
                                    add(format!("{name}: NOT SSA"), [1, 0, 0]);
                                    format!(" NOT_SSA {e}")
                                }
                                None => String::new(),
                            };
                            lines.lock().unwrap().push(format!("{hash} {name} {stage} insts {before} {after}{flag}"));
                        }
                    }
                })
                .unwrap();
        }
    });
    let mut per = std::fs::File::create(&out).unwrap();
    let mut lines = lines.into_inner().unwrap();
    lines.sort();
    for l in &lines {
        writeln!(per, "{l}").unwrap();
    }
    println!("containers {}", files.len());
    for (what, v) in tally.into_inner().unwrap() {
        if v[1] > 0 {
            println!("{what}: {} programs, instructions {} -> {} ({:+.2} %)", v[0], v[1], v[2], 100.0 * (v[2] as f64 - v[1] as f64) / v[1] as f64);
        } else {
            println!("{what}: {}", v[0]);
        }
    }
}

/// Mac (`Options::mesh_pull`): every mesh program in `PULL_HASH_DIR`
/// (`*.mesh.cdxil`, the first 16 characters of a file's name its hash)
/// translated as a run on Metal translates it, as its compute form, as that
/// with clip distances and as a run's form, and one number for the lot: two
/// builds whose numbers are the same make the same forms, byte for byte.
/// Ignored by default and does nothing without `PULL_HASH_DIR`. With
/// `PULL_ONCE_OUT=<folder>` it writes there, for a converter outside, the
/// compute programs of the forms that write each primitive once and of
/// those they are to be compared with (`<hash>_<0, or 1 a run's>_<form>.dxil`).
/// Usage: PULL_HASH_DIR=<folder>
///   cargo test -p victory-shader --lib pull_forms_hash -- --ignored --nocapture
#[test]
#[ignore]
fn pull_forms_hash() {
    let Ok(dir) = std::env::var("PULL_HASH_DIR") else {
        return;
    };
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.to_string_lossy().ends_with(".mesh.cdxil"))
        .collect();
    files.sort();
    std::thread::scope(|sc| {
        std::thread::Builder::new().stack_size(256 << 20).spawn_scoped(sc, || pull_forms_hash_files(&files)).unwrap();
    });
}

fn pull_forms_hash_files(files: &[std::path::PathBuf]) {
    use std::hash::Hasher;
    let mut all = std::collections::hash_map::DefaultHasher::new();
    // By form: translated, refused, bytes.
    let mut counts = [[0u64; 3]; 4];
    // With each primitive written once: applies, keeps the form, refused.
    let mut once = [[0u64; 3]; 2];
    // By the stores such a form has: how many have so many.
    let mut once_stores = std::collections::BTreeMap::new();
    for path in files {
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        let Some(hash) = name.get(..16) else { continue };
        let bytes = std::fs::read(path).unwrap();
        let run = metal_run_options(hash);
        let pull = crate::emit::Options { mesh_pull: true, ..run };
        let forms = [
            run,
            pull,
            crate::emit::Options { mesh_pull_clip: true, ..pull },
            crate::emit::Options { mesh_pull_merged: true, ..pull },
        ];
        for (k, options) in forms.into_iter().enumerate() {
            all.write(hash.as_bytes());
            all.write_usize(k);
            match catch_unwind(AssertUnwindSafe(|| crate::emit::translate_with(&bytes, options))) {
                Ok(Ok(s)) => {
                    counts[k][0] += 1;
                    counts[k][2] += s.dxil.len() as u64;
                    all.write(&s.dxil);
                }
                Ok(Err(e)) => {
                    counts[k][1] += 1;
                    all.write(e.to_string().as_bytes());
                }
                Err(_) => {
                    counts[k][1] += 1;
                    all.write(b"panicked");
                }
            }
        }
        // `Options::mesh_pull_once`, beside the hash (which is to compare
        // with a tree before it): another program than the plain form where
        // it applies.
        for (k, plain) in [(0, forms[2]), (1, crate::emit::Options { mesh_pull_merged: true, ..forms[2] })] {
            let make = |options| catch_unwind(AssertUnwindSafe(|| crate::emit::translate_with(&bytes, options)));
            let Ok(Ok(before)) = make(plain) else { continue };
            match make(crate::emit::Options { mesh_pull_once: true, ..plain }) {
                Ok(Ok(s)) if s.dxil == before.dxil => once[k][1] += 1,
                Ok(Ok(s)) => {
                    once[k][0] += 1;
                    *once_stores.entry(crate::emit::lower::pull_once_stores()).or_insert(0u64) += 1;
                    if let Ok(dir) = std::env::var("PULL_ONCE_OUT") {
                        for (form, dxil) in [("plain", &before.dxil), ("once", &s.dxil)] {
                            let (_, _, compute) = crate::emit::pull_parts(dxil).unwrap();
                            std::fs::write(format!("{dir}/{hash}_{k}_{form}.dxil"), compute).unwrap();
                        }
                    }
                }
                _ => {
                    once[k][2] += 1;
                    println!("pull_forms_hash: {hash}: refused with each primitive written once");
                }
            }
        }
    }
    for (name, [made, refused, bytes]) in ["mesh", "pull", "pull with clip", "pull for a run"].into_iter().zip(counts) {
        println!("pull_forms_hash: {name}: translated {made}, refused {refused}, {bytes} bytes");
    }
    for (name, [applies, as_plain, refused]) in ["pull with clip", "the same for a run"].into_iter().zip(once) {
        println!("pull_forms_hash: each primitive once, {name}: applies to {applies}, {as_plain} keep their form, {refused} refused");
    }
    println!("pull_forms_hash: each primitive once: forms by the stores they have (stores: forms) {once_stores:?}");
    println!("pull_forms_hash: {} programs, the lot {:016x}", files.len(), all.finish());
}

/// Mac (`Options::pull_keep`): what `VICTORY_METAL_PULL_LEAN=reads` does to
/// the pairs a run made pull variants of, out of the game. `PULL_PAIRS` is a
/// file with a pair a line, the mesh program's hash and, after a comma, the
/// pixel program's (none: a pipeline without one), as a run's "metal render
/// pipeline ... kind=\"mesh pull\"" lines give them; the programs are
/// `<hash>.mesh.cdxil` and `<hash>.pixel.cdxil` in `PULL_HASH_DIR`. Says how
/// many pairs get a lean form, how many read every channel, how many are
/// refused and why, the different forms, and the bytes of a vertex before
/// and after. Ignored by default and does nothing without `PULL_PAIRS`.
/// Usage: PULL_HASH_DIR=<folder> PULL_PAIRS=<file>
///   cargo test -p victory-shader --lib pull_lean_pairs -- --ignored --nocapture
#[test]
#[ignore]
fn pull_lean_pairs() {
    let (Ok(dir), Ok(pairs)) = (std::env::var("PULL_HASH_DIR"), std::env::var("PULL_PAIRS")) else {
        return;
    };
    let pairs = std::fs::read_to_string(pairs).unwrap();
    std::thread::scope(|sc| {
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn_scoped(sc, || pull_lean_pairs_of(std::path::Path::new(&dir), &pairs))
            .unwrap();
    });
}

fn pull_lean_pairs_of(dir: &std::path::Path, pairs: &str) {
    use crate::emit::{Options, PullKeep, PullKept, pull_keep, pull_parts, translate_with};
    use std::collections::{BTreeMap, HashMap, HashSet};
    let translated = |hash: &str, stage: &str, options: Options| -> Option<Vec<u8>> {
        let bytes = std::fs::read(dir.join(format!("{hash}.{stage}.cdxil"))).ok()?;
        catch_unwind(AssertUnwindSafe(|| translate_with(&bytes, options))).ok()?.ok().map(|s| s.dxil)
    };
    // A mesh program's plain form: the options it took, its vertex program
    // and the bytes of its vertex; none where it has no form.
    let mut plains: HashMap<String, Option<(Options, Vec<u8>, u32)>> = HashMap::new();
    let mut pixels: HashMap<String, Option<Vec<u8>>> = HashMap::new();
    let mut leans: HashMap<(String, PullKeep), Option<u32>> = HashMap::new();
    let (mut whole, mut lean, mut no_form, mut no_pixel, mut absent) = (0u64, 0u64, 0u64, 0u64, [0u64; 2]);
    let there = |hash: &str, stage: &str| dir.join(format!("{hash}.{stage}.cdxil")).exists();
    let mut refused: BTreeMap<&'static str, u64> = BTreeMap::new();
    // Bytes of a vertex: of the pairs with a lean form before and after,
    // and of every pair with a form before.
    let (mut before, mut after, mut all) = (0u64, 0u64, 0u64);
    // Of the pairs without a pixel program: looked at, with a lean form,
    // a vertex's bytes before and after.
    let mut alone = [0u64; 4];
    let mut forms: HashSet<String> = HashSet::new();
    let mut total = 0u64;
    // `half` (`VICTORY_METAL_PULL_LEAN=f16`, MM2; the review of 18
    // December, test 4): the lean forms that have a 16-bit float to pack
    // (`emit::pull_packs`), made with it: packed, a vertex's bytes with
    // `reads` alone and packed, not translated with it.
    let mut halves: HashMap<(String, PullKeep), Option<u32>> = HashMap::new();
    let mut f16 = [0u64; 4];
    for line in pairs.lines().map(str::trim).filter(|l| !l.is_empty()) {
        total += 1;
        let (mesh, pixel) = match line.split_once(',') {
            Some((m, p)) => (m.trim(), Some(p.trim())),
            None => (line, None),
        };
        // (A folder of another day's programs has not all of a run's.)
        if !there(mesh, "mesh") {
            absent[0] += 1;
            continue;
        }
        if pixel.is_some_and(|p| !there(p, "pixel")) {
            absent[1] += 1;
            continue;
        }
        let plain = plains.entry(mesh.to_owned()).or_insert_with(|| {
            let pull = Options { mesh_pull: true, ..metal_run_options(mesh) };
            // (With clip distances only where the program has no form without.)
            [pull, Options { mesh_pull_clip: true, ..pull }].into_iter().find_map(|options| {
                let (stride, vertex, _) = pull_parts(&translated(mesh, "mesh", options)?)?;
                Some((options, vertex, stride))
            })
        });
        let Some((options, vertex, stride)) = plain.clone() else {
            no_form += 1;
            continue;
        };
        forms.insert(mesh.to_owned());
        all += u64::from(stride);
        let without_pixel = pixel.is_none();
        alone[0] += u64::from(without_pixel);
        let pixel = match pixel {
            Some(hash) => {
                let made = pixels.entry(hash.to_owned()).or_insert_with(|| translated(hash, "pixel", metal_run_options(hash)));
                let Some(made) = made.clone() else {
                    no_pixel += 1;
                    continue;
                };
                Some(made)
            }
            None => None,
        };
        match pull_keep(&vertex, pixel.as_deref()) {
            PullKept::Whole => whole += 1,
            PullKept::Refused(why) => *refused.entry(why).or_default() += 1,
            PullKept::Lean(keep) => {
                let made = leans.entry((mesh.to_owned(), keep)).or_insert_with(|| {
                    let dxil = translated(mesh, "mesh", Options { pull_keep: Some(keep), ..options })?;
                    Some(pull_parts(&dxil)?.0)
                });
                match *made {
                    Some(bytes) if bytes < stride => {
                        lean += 1;
                        before += u64::from(stride);
                        after += u64::from(bytes);
                        if without_pixel {
                            alone[1] += 1;
                            alone[2] += u64::from(stride);
                            alone[3] += u64::from(bytes);
                        }
                    }
                    Some(_) => *refused.entry("its vertex is no shorter").or_default() += 1,
                    None => *refused.entry("it is not translated").or_default() += 1,
                }
                let lean_bytes = leans.get(&(mesh.to_owned(), keep)).copied().flatten().filter(|&b| b < stride);
                let console = std::fs::read(dir.join(format!("{mesh}.mesh.cdxil"))).unwrap_or_default();
                if let Some(lean_bytes) = lean_bytes.filter(|_| crate::emit::pull_packs(&console, &keep)) {
                    let half = PullKeep { half: true, ..keep };
                    let made = halves.entry((mesh.to_owned(), keep)).or_insert_with(|| {
                        let dxil = translated(mesh, "mesh", Options { pull_keep: Some(half), ..options })?;
                        Some(pull_parts(&dxil)?.0)
                    });
                    match *made {
                        Some(bytes) => {
                            f16[0] += 1;
                            f16[1] += u64::from(lean_bytes);
                            f16[2] += u64::from(bytes);
                        }
                        None => f16[3] += 1,
                    }
                }
            }
        }
    }
    let looked = total - absent[0] - absent[1];
    println!(
        "pull_lean_pairs: {total} pairs, {looked} looked at (not in the folder: the mesh program of {}, the pixel program of {}); \
         no pull form {no_form}, pixel program not translated {no_pixel}",
        absent[0], absent[1]
    );
    println!("pull_lean_pairs: a lean form {lean}, every channel read {whole}, refused {}", refused.values().sum::<u64>());
    for (why, n) in &refused {
        println!("pull_lean_pairs:   refused, {why}: {n}");
    }
    let per = |bytes: u64, n: u64| if n == 0 { 0.0 } else { bytes as f64 / n as f64 };
    println!(
        "pull_lean_pairs: a vertex of the pairs with a lean form: {:.1} bytes, {:.1} before ({:.1}% less); of every pair with a form: {:.1} before",
        per(after, lean),
        per(before, lean),
        if before == 0 { 0.0 } else { 100.0 * (before - after) as f64 / before as f64 },
        per(all, looked - no_form)
    );
    println!(
        "pull_lean_pairs: of them pairs without a pixel program: {} looked at, a lean form {}, a vertex {:.1} bytes, {:.1} before; \
         pairs with one: a lean form {}, a vertex {:.1} bytes, {:.1} before",
        alone[0],
        alone[1],
        per(alone[3], alone[1]),
        per(alone[2], alone[1]),
        lean - alone[1],
        per(after - alone[3], lean - alone[1]),
        per(before - alone[2], lean - alone[1])
    );
    println!(
        "pull_lean_pairs: plain forms {}, lean forms {} (different sets of channels of a program)",
        forms.len(),
        leans.values().filter(|l| l.is_some()).count()
    );
    println!(
        "pull_lean_pairs: f16: pairs whose lean form keeps a 16-bit float {}: packed {} (a vertex {:.1} bytes, {:.1} with reads alone), \
         not translated with it {} (they keep the reads form); different packed forms {}",
        f16[0] + f16[3],
        f16[0],
        per(f16[2], f16[0]),
        per(f16[1], f16[0]),
        f16[3],
        halves.values().filter(|h| h.is_some()).count()
    );
}
