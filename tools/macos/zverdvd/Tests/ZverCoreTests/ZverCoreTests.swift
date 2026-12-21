import Foundation
import XCTest
@testable import ZverCore

/// The ZverDVD folder (tools/macos/zverdvd), found from this file.
private let launcher = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()

/// The compiled Localizable.xcstrings in a temporary folder (as build.sh puts it into the app), or nil.
private let compiledStrings: URL? = {
    let out = FileManager.default.temporaryDirectory.appendingPathComponent("zverdvd-tests-\(getpid())")
    try? FileManager.default.createDirectory(at: out, withIntermediateDirectories: true)
    let p = Process()
    p.executableURL = URL(fileURLWithPath: "/usr/bin/xcrun")
    p.arguments = ["xcstringstool", "compile", launcher.appendingPathComponent("Localizable.xcstrings").path, "--output-directory", out.path]
    guard (try? p.run()) != nil else { return nil }
    p.waitUntilExit()
    return p.terminationStatus == 0 ? out : nil
}()

final class EnvNumberTests: XCTestCase {
    /// Numbers for the environment always have a point, even with the process in a Russian C locale
    /// (what made play-main-mac.sh write METAL_BUDGET_GB=14,4).
    func testEnvNumbersAlwaysUseAPoint() {
        let old = String(cString: setlocale(LC_ALL, nil))
        defer { setlocale(LC_ALL, old) }
        for loc in ["ru_RU.UTF-8", "pt_BR.UTF-8", "en_GB.UTF-8", "C"] {
            setlocale(LC_ALL, loc)
            XCTAssertEqual(EnvNumber.string(14.4), "14.4", loc)
            XCTAssertEqual(EnvNumber.string(0.1), "0.1", loc)
            XCTAssertEqual(EnvNumber.string(0.25), "0.25", loc)
            XCTAssertEqual(EnvNumber.string(2), "2", loc)
            XCTAssertEqual(EnvBuilder.scriptBudget(memoryBytes: 34_359_738_368), "14.4", loc)
        }
    }

    func testNormalizeTurnsACommaIntoAPoint() {
        XCTAssertEqual(EnvNumber.normalize("14,4"), "14.4")
        XCTAssertEqual(EnvNumber.normalize(" 14.4 "), "14.4")
        XCTAssertEqual(EnvNumber.normalize("5"), "5")
        XCTAssertEqual(EnvNumber.normalize("0x487"), "0x487")
        XCTAssertEqual(EnvNumber.normalize("1,2,3"), "1,2,3")
        XCTAssertTrue(EnvNumber.hasDecimalComma("14,4"))
        XCTAssertFalse(EnvNumber.hasDecimalComma("14.4"))
    }

    /// The interface writes numbers its own way (a comma in ru and pt-BR) and reads them back either way.
    func testInterfaceNumbersFollowTheLanguage() {
        XCTAssertEqual(Loc(.ru, resources: nil).number(14.4, fraction: 1), "14,4")
        XCTAssertEqual(Loc(.ptBR, resources: nil).number(14.4, fraction: 1), "14,4")
        XCTAssertEqual(Loc(.enGB, resources: nil).number(14.4, fraction: 1), "14.4")
        for lang in Lang.allCases {
            let t = Loc(lang, resources: nil)
            XCTAssertEqual(t.parse(t.number(14.4, fraction: 1)), 14.4, lang.rawValue)
            XCTAssertEqual(t.parse("12,5"), 12.5)
            XCTAssertEqual(t.parse("12.5"), 12.5)
        }
    }

    /// Whatever the interface language, a number typed or shown its way reaches the game with a point.
    func testEnvironmentHasNoDecimalCommaInAnyLanguage() {
        let numeric: Set = ["VICTORY_METAL_BUDGET_GB", "VICTORY_PIPELINE_WAIT_MS"]
        for lang in Lang.allCases {
            let t = Loc(lang, resources: nil)
            for step in ["0.1", "0.2", "0.25", "console"] {
                var s = Settings()
                s.language = lang.rawValue
                s.timeStep = step
                s.flags["VICTORY_METAL_BUDGET_GB"] = t.number(14.4, fraction: 1)
                s.flags["VICTORY_PIPELINE_WAIT_MS"] = t.number(7.5, fraction: 1)
                s.flags["VICTORY_TIME_STEP_MAX"] = t.number(0.05, fraction: 2)
                let env = Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: numeric, renderSizeOK: true))
                XCTAssertEqual(env["VICTORY_METAL_BUDGET_GB"], "14.4", lang.rawValue)
                XCTAssertEqual(env["VICTORY_PIPELINE_WAIT_MS"], "7.5", lang.rawValue)
                XCTAssertEqual(env["VICTORY_TIME_STEP_MAX"], TimeStep.envValue(step), "\(lang.rawValue) \(step)")
                for (k, v) in env {
                    XCTAssertFalse(EnvNumber.hasDecimalComma(v), "\(lang.rawValue): \(k)=\(v)")
                }
                let cmd = EnvBuilder.command(EnvBuilder.build(s, prefix: "/p", numeric: numeric, renderSizeOK: true),
                                             profile: "recomendado", exe: "C:\\g.exe")
                XCTAssertNil(cmd.range(of: #"=\d+,\d"#, options: .regularExpression), cmd)
            }
        }
    }
}

final class TimeStepTests: XCTestCase {
    func testSpeedAtTenFps() {
        let at10 = TimeStep.stops.map { TimeStep.speed(step: $0.seconds, fps: 10) }
        XCTAssertEqual(at10[0], 2.0 / 3.0, accuracy: 1e-9)
        XCTAssertEqual(Array(at10.dropFirst()), [1, 1, 1])
        XCTAssertEqual(Loc(.enGB, resources: nil).percent(at10[0]), "67%")
        XCTAssertEqual(TimeStep.speed(step: 0.1, fps: 5), 0.5, accuracy: 1e-9)
        XCTAssertEqual(TimeStep.speed(step: 0.25, fps: 3), 0.75, accuracy: 1e-9)
        XCTAssertEqual(TimeStep.slowsBelow(step: 0.2), 5, accuracy: 1e-9)
    }

    /// "As on the console" (1/15 s, the title's own limit) is the default and is not passed; no launcher sets
    /// the switch any more (play-main-mac.sh set 0.25 until 12 December 2026), so 0.25 is passed when chosen.
    func testWhatIsPassed() {
        XCTAssertEqual(TimeStep.defaultID, "console")
        XCTAssertNil(TimeStep.envValue("console"))
        XCTAssertTrue(TimeStep.stop("console").available)
        XCTAssertEqual(TimeStep.envValue("0.1"), "0.1")
        XCTAssertEqual(TimeStep.envValue("0.2"), "0.2")
        XCTAssertEqual(TimeStep.envValue("0.25"), "0.25")
        XCTAssertEqual(TimeStep.stop("unknown").id, TimeStep.defaultID)
        for s in TimeStep.stops where s.passed { XCTAssertGreaterThan(s.seconds, 1.0 / 15.0) }
        XCTAssertEqual(Settings().timeStep, TimeStep.defaultID)
    }

    /// Settings saved before version 2 with "0.25" (then the default, not passed) load as the new default;
    /// a 0.25 chosen in version 2 stays.
    func testOldDefaultBecomesTheConsole() throws {
        let old = #"{"repoRoot":"/r","timeStep":"0.25"}"#
        XCTAssertEqual(try JSONDecoder().decode(Settings.self, from: Data(old.utf8)).timeStep, TimeStep.defaultID)
        let old01 = #"{"repoRoot":"/r","timeStep":"0.1"}"#
        XCTAssertEqual(try JSONDecoder().decode(Settings.self, from: Data(old01.utf8)).timeStep, "0.1")
        var s = Settings()
        s.timeStep = "0.25"
        let again = try JSONDecoder().decode(Settings.self, from: JSONEncoder().encode(s))
        XCTAssertEqual(again.timeStep, "0.25")
    }

    /// Only Series X is passed: Series S is the scripts' default, so the A/B command does not change.
    func testConsole() {
        var s = Settings()
        XCTAssertFalse(EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true).contains { $0.0 == "VICTORY_CONSOLE" })
        s.console = "series-x"
        XCTAssertTrue(EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true).contains { $0 == ("VICTORY_CONSOLE", "series-x") })
    }
}

final class LanguageTests: XCTestCase {
    func testSystemLanguage() {
        XCTAssertEqual(Lang.system(["ru-RU", "en-US"]), .ru)
        XCTAssertEqual(Lang.system(["pt-BR"]), .ptBR)
        XCTAssertEqual(Lang.system(["pt-PT"]), .ptBR)
        XCTAssertEqual(Lang.system(["en-US"]), .enGB)
        XCTAssertEqual(Lang.system(["de-DE", "ru-RU"]), .enGB)
        XCTAssertEqual(Lang.system([]), .enGB)
        XCTAssertEqual(Lang.resolve("system", preferred: ["ru"]), .ru)
        XCTAssertEqual(Lang.resolve("pt-BR", preferred: ["ru"]), .ptBR)
        XCTAssertEqual(Lang.resolve("xx", preferred: ["fr"]), .enGB)
    }

    /// Every string of the catalog is in all three languages, and every key the app asks for is there.
    func testStringCatalogIsComplete() throws {
        let data = try Data(contentsOf: launcher.appendingPathComponent("Localizable.xcstrings"))
        let root = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        let strings = try XCTUnwrap(root["strings"] as? [String: [String: Any]])
        for (key, entry) in strings {
            let locs = entry["localizations"] as? [String: [String: Any]] ?? [:]
            for lang in Lang.allCases {
                let value = (locs[lang.rawValue]?["stringUnit"] as? [String: Any])?["value"] as? String ?? ""
                XCTAssertFalse(value.isEmpty, "\(key) has no \(lang.rawValue)")
            }
        }
        let sources = launcher.appendingPathComponent("Sources/ZverDVD")
        var used = Set<String>()
        for file in try FileManager.default.contentsOfDirectory(atPath: sources.path) where file.hasSuffix(".swift") {
            let text = try String(contentsOf: sources.appendingPathComponent(file), encoding: .utf8)
            for m in text.matches(of: #/\bt\("([a-z0-9_.]+)"/#) { used.insert(String(m.1)) }
        }
        XCTAssertGreaterThan(used.count, 50)
        XCTAssertEqual(used.subtracting(strings.keys), [], "keys used in the app but missing in Localizable.xcstrings")
    }

    /// The compiled strings load per language, and %-arguments are filled in.
    func testCompiledStrings() throws {
        let res = try XCTUnwrap(compiledStrings, "xcstringstool not available")
        XCTAssertEqual(Loc(.ru, resources: res)("run.play"), "Играть")
        XCTAssertEqual(Loc(.ptBR, resources: res)("run.play"), "Jogar")
        XCTAssertEqual(Loc(.enGB, resources: res)("run.play"), "Play")
        XCTAssertEqual(Loc(.ru, resources: res)("preset.count", 3), "задано флагов: 3")
        let ru = Loc(.ru, resources: res)
        XCTAssertEqual(ru("time.stop.console"), "Как на консоли (1/15 с, по умолчанию)")
        XCTAssertEqual(ru("time.stop.seconds", ru.number(0.25, fraction: 2)), "0,25 с")
        XCTAssertEqual(ru("mac.cpu", 10, 8, 2), "CPU 10 ядер (8 произв. + 2 энергоэфф.)")
    }

    /// British spelling in en-GB.
    func testBritishSpelling() throws {
        var en: [String] = []
        let catalog = try Catalog.load(from: launcher.appendingPathComponent("flags.json"))
        en += catalog.flags.flatMap { f -> [String] in let x = f.text(.enGB); return [x.title, x.what, x.gives, x.notGives, x.risks] }
        let xc = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: launcher.appendingPathComponent("Localizable.xcstrings"))) as? [String: Any])
        for (_, e) in xc["strings"] as? [String: [String: Any]] ?? [:] {
            if let v = ((e["localizations"] as? [String: [String: Any]])?["en-GB"]?["stringUnit"] as? [String: Any])?["value"] as? String { en.append(v) }
        }
        let american = #/\b(color|optimiz\w*|behavior|license|catalog|gray|center|analyz\w*|initializ\w*)\b/#.ignoresCase()
        for s in en { XCTAssertNil(s.firstMatch(of: american), s) }
    }
}

final class CatalogTests: XCTestCase {
    /// flags.json: every flag and every text in all three languages; the time step is not a flag any more.
    func testCatalogIsCompleteInThreeLanguages() throws {
        let c = try Catalog.load(from: launcher.appendingPathComponent("flags.json"))
        XCTAssertNil(c.flag("VICTORY_TIME_STEP_MAX"))
        XCTAssertGreaterThan(c.flags.count, 50)
        XCTAssertTrue(c.provisionalNote.isComplete)
        for f in c.flags {
            for lang in Lang.allCases {
                XCTAssertTrue(f.texts[lang.rawValue]?.isComplete ?? false, "\(f.name) \(lang.rawValue)")
            }
            for o in f.values ?? [] { XCTAssertTrue(o.label.isComplete, "\(f.name) option \(o.value)") }
            for r in f.requires { XCTAssertTrue(r.why.isComplete, "\(f.name) requires \(r.flag)") }
        }
        for x in c.categories { XCTAssertTrue(x.title.isComplete, x.id) }
        for x in c.statuses { XCTAssertTrue(x.title.isComplete, x.id) }
        for g in c.groups { XCTAssertTrue(g.title.isComplete && g.note.isComplete, g.id) }
        for r in c.rules { XCTAssertTrue(r.message.isComplete) }
        for p in c.presets { XCTAssertTrue(p.title.isComplete && p.description.isComplete, p.id) }
        for p in c.presets {
            for name in c.resolved(p.id).values.keys { XCTAssertNotNil(c.flag(name), "\(p.id): \(name)") }
        }
    }

    /// The numbers of the presets are written with a point.
    func testPresetNumbersUseAPoint() throws {
        let c = try Catalog.load(from: launcher.appendingPathComponent("flags.json"))
        for p in c.presets {
            for (k, v) in c.resolved(p.id).values { XCTAssertFalse(EnvNumber.hasDecimalComma(v), "\(p.id): \(k)=\(v)") }
        }
    }

    /// Old settings still load. Those of a launcher before 0.2.0 carried the set themselves (the preset's
    /// switches, the output, the mip drop): they are dropped, so that the script's profile is what runs; the
    /// paths and the rest stay. Settings of 0.2.0 keep what was set by hand.
    func testOldSettingsLoad() throws {
        let old = #"{"repoRoot":"/r","exePath":"/g/game.exe","profile":"recomendado","output":"1920x1080","mipDrop":"1","flags":{"VICTORY_TIME_STEP_MAX":"0.1","VICTORY_HOST_DAZ":"1"}}"#
        let s = try JSONDecoder().decode(Settings.self, from: Data(old.utf8))
        XCTAssertEqual(s.flags, [:])
        XCTAssertEqual([s.output, s.uiSize, s.mipDrop], ["", "", ""])
        XCTAssertEqual([s.repoRoot, s.exePath], ["/r", "/g/game.exe"])
        XCTAssertFalse(s.dualSense)
        let pad = #"{"repoRoot":"/r","flags":{"VICTORY_DUALSENSE":"1","VICTORY_DS_HAPTICS":"1"}}"#
        let withPad = try JSONDecoder().decode(Settings.self, from: Data(pad.utf8))
        XCTAssertTrue(withPad.dualSense)
        XCTAssertEqual(withPad.flags, [:])
        var mine = Settings()
        mine.flags = ["VICTORY_HOST_DAZ": "0"]
        mine.output = "1280x720"
        let again = try JSONDecoder().decode(Settings.self, from: JSONEncoder().encode(mine))
        XCTAssertEqual(again, mine)
        XCTAssertEqual(s.language, "system")
        XCTAssertEqual(s.timeStep, TimeStep.defaultID)
        XCTAssertEqual(s.console, "series-s")
    }
}

/// The launch script is where the profiles are written down: the launcher reads them from it and sets none of
/// their switches itself.
final class ScriptProfileTests: XCTestCase {
    private var scriptURL: URL { launcher.deletingLastPathComponent().appendingPathComponent("forjavi-play.sh") }

    /// The script's forms: a block for one profile, the common settings, the branches of the case; the first
    /// setting met wins, as `d` sets a switch only when it is not set; values the shell works out are left.
    func testReadsTheScriptsForms() {
        let p = ScriptProfile(script: """
        case "$profile" in recomendado|baja) ;; *) echo "unknown profile: $profile"; exit 2 ;; esac
        d() { eval "..." || export "$1=$2"; }
        # d VICTORY_COMMENTED 1
        if [ "$profile" = recomendado ]; then
            d VICTORY_OUTPUT '1920x1080'
            d VICTORY_LIST 'a,b'
        fi
        d WINEMSYNC 1
        d VICTORY_OUTPUT 1280x720;            d VICTORY_TWO 2
        d VICTORY_METAL_DLL "Z:$(pwd)"
        case "$profile" in
          recomendado)   d VICTORY_PIPES c5,e0
                         d VICTORY_WAKE 1 ;;
          baja)          d VICTORY_RENDER_SCALE 0.5;          d VICTORY_LOD_SCALE 0.5 ;;
        esac
        d VICTORY_AFTER 1
        """)
        XCTAssertEqual(p.values(for: "recomendado"), [
            "VICTORY_OUTPUT": "1920x1080", "VICTORY_LIST": "a,b", "WINEMSYNC": "1", "VICTORY_TWO": "2",
            "VICTORY_PIPES": "c5,e0", "VICTORY_WAKE": "1", "VICTORY_AFTER": "1",
        ])
        XCTAssertEqual(p.values(for: "baja"), [
            "VICTORY_OUTPUT": "1280x720", "WINEMSYNC": "1", "VICTORY_TWO": "2", "VICTORY_RENDER_SCALE": "0.5",
            "VICTORY_LOD_SCALE": "0.5", "VICTORY_AFTER": "1",
        ])
        XCTAssertEqual(p.profiles(setting: "VICTORY_PIPES"), ["recomendado"])
        XCTAssertEqual(p.profiles(setting: "VICTORY_TWO"), [])
    }

    /// The repository's script: the recommended profile's set is read whole (the measured set of 21 December
    /// 2026 and its companions), and a pad's switches are not in it.
    func testTheRepositorysRecommendedProfile() throws {
        let p = try XCTUnwrap(ScriptProfile.load(from: scriptURL))
        let v = p.values(for: "recomendado")
        XCTAssertGreaterThanOrEqual(v.count, 90)
        XCTAssertEqual(v["VICTORY_OUTPUT"], "1920x1080")
        XCTAssertEqual(v["VICTORY_UI_SIZE"], "1920x1080")
        XCTAssertEqual(v["VICTORY_THREAD_PRIORITY"], "record_all")
        XCTAssertEqual(p.values(for: "baja")["VICTORY_OUTPUT"], "1280x720")
        // The common defaults are every profile's (the script checks the profile's name in a case of one line).
        XCTAssertEqual(p.values(for: "baja")["VICTORY_PIPELINE_WAIT_MS"], "50")
        XCTAssertEqual(v["VICTORY_PIPELINE_WAIT_MS"], "5")
        XCTAssertEqual(p.values(for: "baja")["WINEMSYNC"], "1")
        for (name, _) in EnvBuilder.dualSense { XCTAssertNil(v[name], name) }
    }

    /// With nothing chosen the launcher passes no switch at all: the run is the script's profile. The DualSense
    /// switch adds its eight and nothing else; 720p is the output and the interface's size; a switch set by
    /// hand wins over the DualSense switch.
    func testTheLauncherAddsOnlyWhatIsChosen() {
        var s = Settings()
        let build = { (s: Settings) in EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true) }
        XCTAssertTrue(build(s).isEmpty, "\(build(s))")
        s.dualSense = true
        XCTAssertEqual(build(s).map(\.0), EnvBuilder.dualSense.map(\.0).sorted())
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: build(s)), Dictionary(uniqueKeysWithValues: EnvBuilder.dualSense))
        s.flags["VICTORY_MOUSE"] = "1"
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: build(s))["VICTORY_MOUSE"], "1")
        s = Settings()
        s.output = "1280x720"
        s.uiSize = "1280x720"
        XCTAssertEqual(build(s).map { "\($0.0)=\($0.1)" }, ["VICTORY_OUTPUT=1280x720", "VICTORY_UI_SIZE=1280x720"])
    }

    /// The script itself, run dry with an empty environment, gets what was read from its text; and run with
    /// what the launcher passes for the DualSense switch it gets the same and those eight, nothing else differing.
    /// Skipped where the script cannot run dry (no built checkout).
    func testPlayRunsTheScriptsProfile() throws {
        let read = try XCTUnwrap(ScriptProfile.load(from: scriptURL)).values(for: "recomendado")
        guard let alone = dryRun([:]) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
        for (k, v) in read { XCTAssertEqual(alone[k], v, k) }
        var s = Settings()
        s.dualSense = true
        let passed = Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true))
        let with = try XCTUnwrap(dryRun(passed))
        var want = alone
        for (k, v) in EnvBuilder.dualSense { want[k] = v }
        XCTAssertEqual(with, want)
    }

    /// The instruments: switches that only log, count, dump or check (each without its VICTORY_ prefix), as
    /// the inventory of 21 December 2026 lists them; and what an instrument's name ends or begins with.
    private static let instruments: Set<String> = Set([
        "AB", "ALIAS_VERIFY_CHECKS", "AMBIENT_PROBE", "ARGS_STATS", "BVH_MISS", "COPY_BACK_RACE_COUNT",
        "COPY_BACK_SPANS", "CPU_LOAD", "D3D12_DEBUG", "DEBUG_DELAY_US", "DEPTH_TOUCH_LOG", "DSTORAGE_STATS",
        "DSTORAGE_STORE_CHECK", "DUMP_REGISTRY", "DUMP_TARGETS", "DUMP_WRITERS", "EMIT_DUMP", "EXCEPTION_STATS",
        "FLICKER_WATCH", "FLIGHTS", "FRAME_SLEEP_TIMES", "FRAMEGEN_PACE", "HEAP_REPORTS", "HEAP_REPORTS_COPIES",
        "HEAP_REPORTS_EVERY", "HEAP_SYNC_CACHE_CHECK", "HEAP_SYNC_REPORT", "HEAP_SYNC_STATS", "HLE_PROBE",
        "INPUT_WATCH", "KEPT_CHECK", "LIGHT_SETS", "LOG", "MAPDATA_WATCH", "MASK_COUNT", "MEMORY_LEDGER",
        "MESH_PROBE_DRAW", "MESH_PROBE_LOG", "MESH_PROBE_OUT", "MESH_PROBE_SIGS", "MESH_PROBE_WAIT_MS",
        "MESH_SIZE_LOG", "METAL_AB", "METAL_BARRIER_FREE_CHECK", "METAL_BARRIER_RUNS", "METAL_BARRIER_RUNS_OF",
        "METAL_CENSUS", "METAL_CORE_WAIT", "METAL_CPU_TIMES", "METAL_DELIVERY_LOG", "METAL_DIRTY_WHY", "METAL_DUMP",
        "METAL_ERROR_DETAIL", "METAL_EVICT_WATCH", "METAL_FRAME_THREAD", "METAL_GPU_TIMES", "METAL_MEMLOG",
        "METAL_MSC_COHERENT", "METAL_N00_COUNT", "METAL_QUEUE_STATS", "METAL_SEND_REPORT", "METAL_TEX_MIP_CENSUS",
        "METAL_UPLOAD_REPEATS", "METAL_VIEW_LOG", "METAL_WAVE_DRY_RUN", "METAL_WIRED_WATCH", "METAL_WRAP_CHECK",
        "MIRROR_COVER", "NMT_COPIES", "NO_HANG_WATCHDOG", "PIPELINE_LOG", "PRESENT_GAPS", "PROFILE", "PROFILE_AFTER",
        "PROFILE_DEPTH", "PROFILE_FOR", "PROFILE_IDLE", "PROFILE_MACH", "PROFILE_MS", "PROFILE_QUIET_MS",
        "PROFILE_RISK", "PROFILE_STACK_KB", "PROFILE_THREADS", "PROFILE_TOP", "PROFILE_WRITE", "READ_STATS",
        "RENDER_SIZE_LOG", "SCREEN_PASS_WAIT", "SEMANTICS_REPORT", "SKIP_CPU_CHECK", "STREAM_WATCH",
        "STREAMED_FINAL", "SYNC_CENSUS", "TEST_CRASH_LOG", "TEST_DUMP_DIR", "TEST_DUMP_LIST", "TEST_DUMP_SKIP",
        "TEST_DUMP_STAGE", "TEST_DUMP_WHICH", "TRACE_READS", "TRACE_SHADERS", "TRAP_LOG", "WAIT_PROBE", "WATCH",
        "XG_REPORT", "XMA_DUMP",
    ].map { "VICTORY_" + $0 })
    private static let instrumentEndings = ["_STATS", "_TIMES", "_LOG", "_WATCH", "_REPORT", "_CENSUS", "_CHECK", "_MEMLOG", "_CORE_WAIT", "_ENV_READS"]

    static func isInstrument(_ name: String) -> Bool {
        instruments.contains(name) || name.hasPrefix("VICTORY_PROFILE") || instrumentEndings.contains { name.hasSuffix($0) }
    }

    /// No instrument is on in what Play runs: the launch scripts' own defaults for the recommended profile, on
    /// a Mac of 16, 24, 32 and 64 GB (the scripts branch by the memory), hold none; nor does what the launcher
    /// adds with the DualSense switch or 720p. Skipped where the script cannot run dry.
    func testNoInstrumentIsOnByDefault() throws {
        XCTAssertTrue(Self.isInstrument("VICTORY_METAL_MEMLOG") && Self.isInstrument("VICTORY_INPUT_WATCH") && Self.isInstrument("VICTORY_PROFILE_TOP"))
        XCTAssertFalse(Self.isInstrument("VICTORY_WATCH_RUNS") || Self.isInstrument("VICTORY_CENSUS_FAST") || Self.isInstrument("VICTORY_METAL_INIT_PROBE_RAYS"))
        var s = Settings()
        s.dualSense = true
        s.output = "1280x720"
        s.uiSize = "1280x720"
        let passed = Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true))
        XCTAssertEqual(passed.keys.filter(Self.isInstrument), [])
        // A sysctl of the test's own answers the scripts' question about the memory.
        let bin = FileManager.default.temporaryDirectory.appendingPathComponent("zverdvd-sysctl-\(getpid())")
        try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
        let fake = bin.appendingPathComponent("sysctl")
        let script = """
        #!/bin/sh
        if [ "$1 $2" = "-n hw.memsize" ]; then echo "$ZVERDVD_TEST_MEM"; else exec /usr/sbin/sysctl "$@"; fi

        """
        try script.write(to: fake, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fake.path)
        defer { try? FileManager.default.removeItem(at: bin) }
        var budgets: [String] = []
        for gib in [16, 24, 32, 64] {
            var extra = passed
            extra["ZVERDVD_TEST_MEM"] = String(gib * 1_073_741_824)
            guard let env = dryRun(extra, pathFirst: bin.path) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
            XCTAssertEqual(env.keys.filter(Self.isInstrument).sorted(), [], "\(gib) GB")
            budgets.append(env["VICTORY_METAL_BUDGET_GB"] ?? "-")
        }
        // (The memory asked was the test's: the budget is 45 % of it up to 32 GB, none above.)
        XCTAssertEqual(budgets, ["7.2", "10.8", "14.4", "-"])
    }

    /// The switches the script's dry run prints for the recommended profile, given `extra` from outside
    /// (`pathFirst`: a folder put first in its PATH).
    private func dryRun(_ extra: [String: String], pathFirst: String? = nil) -> [String: String]? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = [scriptURL.path, "recomendado", "C:\\dry.exe"]
        p.currentDirectoryURL = scriptURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let path = (pathFirst.map { $0 + ":" } ?? "") + "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin"
        var env = ["HOME": NSHomeDirectory(), "PATH": path, "FORJAVI_DRY_RUN": "1", "ZV_ALLOW_STALE": "1"]
        env.merge(extra) { _, new in new }
        p.environment = env
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = FileHandle.nullDevice
        guard (try? p.run()) != nil else { return nil }
        let data = pipe.fileHandleForReading.readDataToEndOfFile()
        p.waitUntilExit()
        var out: [String: String] = [:]
        for line in String(decoding: data, as: UTF8.self).split(separator: "\n") where line.hasPrefix("VICTORY_") || line.hasPrefix("WINE") {
            let parts = line.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            if parts.count == 2 { out[String(parts[0])] = String(parts[1]) }
        }
        return out.count > 50 ? out : nil
    }

    /// flags.json repeats, for the switches it describes, what the script sets: the two agree
    /// (tools/macos/zverdvd/sync-profile.py brings them in line).
    func testTheCatalogueSaysWhatTheScriptSets() throws {
        let p = try XCTUnwrap(ScriptProfile.load(from: scriptURL))
        let c = try Catalog.load(from: launcher.appendingPathComponent("flags.json"))
        let recommended = p.values(for: "recomendado")
        for f in c.flags {
            guard let v = recommended[f.name] else { continue }
            XCTAssertEqual(f.scriptDefault, v, "\(f.name): run sync-profile.py")
            let only = p.settings.contains { $0.name == f.name && $0.profile == nil } ? nil : p.profiles(setting: f.name).sorted()
            XCTAssertEqual(f.scriptProfiles, only, "\(f.name): run sync-profile.py")
        }
        // And the recommended preset sets nothing of its own.
        let r = c.resolved("recommended")
        XCTAssertTrue(r.values.isEmpty)
        XCTAssertEqual(Set(r.graphics.values), [""])
    }
}
