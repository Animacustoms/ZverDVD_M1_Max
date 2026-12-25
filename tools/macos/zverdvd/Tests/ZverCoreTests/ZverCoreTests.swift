import Foundation
import XCTest
@testable import ZverCore

/// The ZverDVD folder (tools/macos/zverdvd), found from this file.
private let launcher = URL(fileURLWithPath: #filePath)
    .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()

/// The compiled Localizable.xcstrings in a temporary folder (as build.sh puts it into the app), or nil.
let compiledStrings: URL? = {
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
                                             profile: ScriptProfile.name, exe: "C:\\g.exe")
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
        let sources = launcher.appendingPathComponent("Sources")
        var used = Set<String>()
        for file in try FileManager.default.subpathsOfDirectory(atPath: sources.path) where file.hasSuffix(".swift") {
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

    /// The two profiles in the window: each has a name and a description of its own in every language, and the
    /// text changes with the choice, both ways.
    func testTheProfilesHaveNamesAndDescriptionsOfTheirOwn() throws {
        let res = try XCTUnwrap(compiledStrings, "xcstringstool not available")
        XCTAssertEqual(ScriptProfile.names.map(ScriptProfile.title), ["Max", "Pro"])
        XCTAssertEqual(ScriptProfile.title(Settings().profile), "Max")
        for lang in Lang.allCases {
            let t = Loc(lang, resources: res)
            var s = Settings()
            let about = { (s: Settings) in t(ScriptProfile.aboutKey(s.profile)) }
            let max = about(s)
            s.profile = ScriptProfile.ecoName
            let pro = about(s)
            XCTAssertNotEqual(max, pro, lang.rawValue)
            for text in [max, pro] { XCTAssertFalse(text.contains("main.profile"), "\(lang.rawValue): no text: \(text)") }
            s.profile = ScriptProfile.name
            XCTAssertEqual(about(s), max, lang.rawValue)
        }
        let en = Loc(.enGB, resources: res)
        XCTAssertEqual(en(ScriptProfile.aboutKey(ScriptProfile.name)), "For Max chips. Full picture.")
        XCTAssertEqual(en(ScriptProfile.aboutKey(ScriptProfile.ecoName)),
                       "For Pro and base M chips and 16 GB Macs. Simpler picture: shorter view distance, lower resolution, fewer people and cars.")
        let ru = Loc(.ru, resources: res)
        XCTAssertEqual(ru(ScriptProfile.aboutKey(ScriptProfile.name)), "Для чипов Max. Полная картинка.")
        XCTAssertEqual(ru(ScriptProfile.aboutKey(ScriptProfile.ecoName)),
                       "Для чипов Pro, обычных M и Mac с 16 ГБ. Картинка проще: мир виден ближе, разрешение ниже, людей и машин меньше.")
    }

    /// Pro renders less than Max for either size of the picture.
    func testProRendersLessThanMaxAt1080pAnd720p() throws {
        let root = launcher.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent().path
        let share = { (name: String, output: (Int, Int)) in
            try XCTUnwrap(ScriptProfile.load(name, root: root))
                .environment(memory: 17_179_869_184, output: "\(output.0)x\(output.1)")["VICTORY_FFX_SCALE"]
        }
        for (output, max, pro) in [((1920, 1080), (1280, 720), (1024, 576)), ((1280, 720), (853, 480), (640, 360))] {
            XCTAssertNil(try share(ScriptProfile.name, output), "Max: the game's own 2/3")
            let m = try XCTUnwrap(ScriptProfile.render(output: output, share: try share(ScriptProfile.name, output)))
            let p = try XCTUnwrap(ScriptProfile.render(output: output, share: try share(ScriptProfile.ecoName, output)))
            XCTAssertTrue(m == max && p == pro, "\(output): Max \(m), Pro \(p)")
            XCTAssertLessThan(p.0 * p.1, m.0 * m.1)
        }
    }

    /// The profiles' working names (the script's and the files') are in no text of the window or the catalogue.
    func testNoWorkingNameIsShown() throws {
        for file in ["Localizable.xcstrings", "flags.json"] {
            var texts: [String] = []
            func walk(_ o: Any) {
                if let d = o as? [String: Any] { d.values.forEach(walk) }
                if let a = o as? [Any] { a.forEach(walk) }
                if let s = o as? String { texts.append(s) }
            }
            walk(try JSONSerialization.jsonObject(with: Data(contentsOf: launcher.appendingPathComponent(file))))
            XCTAssertGreaterThan(texts.count, 100)
            for s in texts { XCTAssertNil(s.firstMatch(of: #/zverdvd|\bEco\b/#), "\(file): \(s)") }
        }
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
        // (Whichever of the four of before an older launcher saved, it is zverdvd; zverdvd_eco, once chosen, stays.)
        XCTAssertEqual(s.profile, "zverdvd")
        XCTAssertEqual(Settings().profile, "zverdvd")
        var eco = Settings()
        eco.profile = "zverdvd_eco"
        XCTAssertEqual(try JSONDecoder().decode(Settings.self, from: JSONEncoder().encode(eco)).profile, "zverdvd_eco")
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
        XCTAssertEqual(s.language, "en-GB")
        XCTAssertEqual(s.timeStep, TimeStep.defaultID)
        XCTAssertEqual(s.console, "series-s")
    }

    /// The defaults a new user gets: English whatever the system's language is, and Xbox Series S (the console
    /// the profile is measured on). "As the system" is a choice, not the default.
    func testTheDefaultsAreEnglishAndSeriesS() {
        let s = Settings()
        XCTAssertEqual(s.language, "en-GB")
        for preferred in [["ru-RU"], ["pt-BR"], ["de-DE"], []] {
            XCTAssertEqual(Lang.resolve(s.language, preferred: preferred), .enGB, "\(preferred)")
        }
        XCTAssertEqual(Lang.resolve("system", preferred: ["ru-RU"]), .ru)
        XCTAssertEqual(s.console, "series-s")
        // Nothing is passed for the console then: the script names series-s itself.
        XCTAssertNil(Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true))["VICTORY_CONSOLE"])
    }

    /// The system's own parts follow the app's language through the arguments' domain of the defaults (this
    /// process only, nothing stored); "system" leaves them to the system.
    func testTheSystemsPartsFollowTheAppsLanguage() {
        let d = UserDefaults.standard
        let before = d.volatileDomain(forName: UserDefaults.argumentDomain)
        defer { d.setVolatileDomain(before, forName: UserDefaults.argumentDomain) }
        Lang.applyToSystemParts(Settings().language)
        XCTAssertEqual(d.volatileDomain(forName: UserDefaults.argumentDomain)["AppleLanguages"] as? [String], ["en-GB"])
        XCTAssertEqual(d.stringArray(forKey: "AppleLanguages"), ["en-GB"])
        Lang.applyToSystemParts("ru")
        XCTAssertEqual(d.stringArray(forKey: "AppleLanguages"), ["ru"])
        Lang.applyToSystemParts("system")
        XCTAssertNil(d.volatileDomain(forName: UserDefaults.argumentDomain)["AppleLanguages"])
    }

    /// One who updates gets the same defaults as a new user: settings of 0.3.0 and older (version 3, 2 or none)
    /// lose a saved Series X and a language that followed the system; a language chosen by name, the paths and
    /// what was set by hand in 0.2.0 and 0.3.0 stay. Settings of this version are kept as they are.
    func testAnUpdateBringsTheConsoleAndTheLanguageBack() throws {
        let saved = #"{"repoRoot":"/r","exePath":"/g/game.exe","console":"series-x","language":"system","dualSense":true,"flags":{"VICTORY_HOST_DAZ":"0"},"settingsVersion":3}"#
        let s = try JSONDecoder().decode(Settings.self, from: Data(saved.utf8))
        XCTAssertEqual([s.console, s.language], ["series-s", "en-GB"])
        XCTAssertEqual([s.repoRoot, s.exePath], ["/r", "/g/game.exe"])
        XCTAssertTrue(s.dualSense)
        XCTAssertEqual(s.flags, ["VICTORY_HOST_DAZ": "0"])
        XCTAssertEqual(s.settingsVersion, 4)
        let older = #"{"repoRoot":"/r","console":"series-x","language":"ru"}"#
        let o = try JSONDecoder().decode(Settings.self, from: Data(older.utf8))
        XCTAssertEqual([o.console, o.language], ["series-s", "ru"])
        // Chosen anew in this version: kept.
        var mine = Settings()
        mine.console = "series-x"
        mine.language = "system"
        let again = try JSONDecoder().decode(Settings.self, from: JSONEncoder().encode(mine))
        XCTAssertEqual([again.console, again.language], ["series-x", "system"])
    }

    /// A saved folder is a checkout to run only if it has the profile's list.
    func testAFolderWithoutTheProfilesListIsNoCheckout() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent("zverdvd-checkout-\(getpid())-\(UInt32.random(in: 0 ..< UInt32.max))")
        defer { try? FileManager.default.removeItem(at: root) }
        try FileManager.default.createDirectory(at: root.appendingPathComponent("tools/macos"), withIntermediateDirectories: true)
        XCTAssertFalse(ScriptProfile.isCheckout(""))
        XCTAssertFalse(ScriptProfile.isCheckout(root.path), "an older checkout: no list")
        XCTAssertFalse(ScriptProfile.isCheckout(root.path + "-gone"))
        try "VICTORY_GPU=metal\n".write(to: root.appendingPathComponent(ScriptProfile.listPath), atomically: true, encoding: .utf8)
        XCTAssertTrue(ScriptProfile.isCheckout(root.path))
        // (This repository's own.)
        XCTAssertTrue(ScriptProfile.isCheckout(launcher.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent().path))
    }
}

/// The profile is written down in one place, tools/macos/profile-zverdvd.txt: the launch script, the launcher and
/// sync-profile.py read that file, and the launcher sets none of its switches itself.
final class ScriptProfileTests: XCTestCase {
    private var scriptURL: URL { launcher.deletingLastPathComponent().appendingPathComponent("forjavi-play.sh") }
    private var listURL: URL { launcher.deletingLastPathComponent().appendingPathComponent("profile-zverdvd.txt") }

    /// The list's form: NAME=value a line, the value everything after the first `=`; comments and empty lines
    /// are skipped, a line that is not of the form too; the first line of a name wins.
    func testReadsTheListsForm() {
        let p = ScriptProfile(list: """
        # a comment
        VICTORY_OUTPUT=1920x1080

        VICTORY_LIST=a,b=c
        WINEMSYNC=1
        not a line
        victory_lower=1
        VICTORY_OUTPUT=1280x720
        """)
        XCTAssertEqual(p.settings.map(\.name), ["VICTORY_OUTPUT", "VICTORY_LIST", "WINEMSYNC", "VICTORY_OUTPUT"])
        XCTAssertEqual(p.values, ["VICTORY_OUTPUT": "1920x1080", "VICTORY_LIST": "a,b=c", "WINEMSYNC": "1"])
    }

    /// The script's rules, as the launcher repeats them: the mip drop on 24 GB and less (not where it is set
    /// from outside), the budget on 32 GB and less, the title's compute queues off without the recording
    /// threads, and the Series S line not set for Series X.
    func testTheRulesBesideTheList() {
        let p = ScriptProfile(list: "VICTORY_METAL_TEX_MIP_DROP=0\nVICTORY_RECORD_THREADS=6\nVICTORY_PRESENT_PLANE=0\nVICTORY_PRESENT_COMPOSITE=1\n")
        let gib: UInt64 = 1_073_741_824
        XCTAssertEqual(p.environment(memory: 64 * gib), ["VICTORY_METAL_TEX_MIP_DROP": "0", "VICTORY_RECORD_THREADS": "6", "VICTORY_PRESENT_PLANE": "0",
                                                        "VICTORY_PRESENT_COMPOSITE": "1"])
        XCTAssertEqual(p.environment(memory: 32 * gib)["VICTORY_METAL_BUDGET_GB"], "14.4")
        XCTAssertEqual(p.environment(memory: 32 * gib)["VICTORY_METAL_TEX_MIP_DROP"], "0")
        XCTAssertEqual(p.environment(memory: 24 * gib)["VICTORY_METAL_TEX_MIP_DROP"], "2")
        XCTAssertNil(p.environment(memory: 24 * gib, outside: ["VICTORY_METAL_TEX_MIP_DROP": "1"])["VICTORY_METAL_TEX_MIP_DROP"])
        XCTAssertNil(p.environment(memory: 64 * gib)["VICTORY_TITLE_ASYNC_COMPUTE"])
        XCTAssertEqual(p.environment(memory: 64 * gib, outside: ["VICTORY_RECORD_THREADS": ""])["VICTORY_TITLE_ASYNC_COMPUTE"], "0")
        XCTAssertEqual(p.environment(memory: 64 * gib, console: "series-x"), ["VICTORY_METAL_TEX_MIP_DROP": "0", "VICTORY_RECORD_THREADS": "6"])
    }

    /// The repository's list: the set of 22 December 2026, whole; a pad's switches and what the script works
    /// out are not lines of it; and the switches that need another one have it.
    func testTheRepositorysProfile() throws {
        let p = try XCTUnwrap(ScriptProfile.load(from: listURL))
        let v = p.values
        XCTAssertEqual(v.count, p.settings.count, "a name twice")
        XCTAssertGreaterThanOrEqual(v.count, 130)
        XCTAssertEqual([v["VICTORY_GPU"], v["VICTORY_OUTPUT"], v["VICTORY_UI_SIZE"], v["WINEMSYNC"]], ["metal", "1920x1080", "1920x1080", "1"])
        // (The pad itself is the launcher's switch; the input switches a pad wants are lines of the list.)
        for name in ["VICTORY_DUALSENSE", "VICTORY_DS_TRIGGERS", "VICTORY_DS_RUMBLE", "VICTORY_DS_HAPTICS"] { XCTAssertNil(v[name], name) }
        XCTAssertEqual([v["VICTORY_KEYS"], v["VICTORY_PAD_RUMBLE"]], ["20:Enter,30:Enter,40:Enter", "0"])
        for name in ["VICTORY_METAL_BUDGET_GB", "VICTORY_TITLE_ASYNC_COMPUTE", "VICTORY_METAL_DLL", "VICTORY_MSC_LIB", "VICTORY_CONSOLE",
                     "VICTORY_DATA_DIR", "VICTORY_METAL_CACHE", "VICTORY_HELPER_DXC"] { XCTAssertNil(v[name], name) }
        XCTAssertEqual(v["VICTORY_METAL_TEX_MIP_DROP"], "0")
        // What needs what.
        if v["VICTORY_ARGS_LEAN"] == "3" { XCTAssertEqual(v["VICTORY_METAL_ROOT_KEEP"], "2") }
        if v["VICTORY_METAL_BG_NO_WAIT"] == "1" { XCTAssertEqual(v["VICTORY_METAL_BG_REFRESH"], "1") }
        if v["VICTORY_METAL_NOBOUNDS_ALL"] == "1" { XCTAssertEqual(v["VICTORY_METAL_NULL_GUARD"], "1") }
        // (The runtime refuses the arena without these two, and the wraps by portions without these three.)
        if v["VICTORY_PAGER_ARENA"] == "1" {
            XCTAssertEqual(v["VICTORY_MIPS_ON_CARD"], "1")
            XCTAssertGreaterThan(Int(v["VICTORY_METAL_RESIDENCY_KEEP"] ?? "") ?? 0, 0)
        }
        if v["VICTORY_XMEM_WRAPS"] == "1" {
            XCTAssertEqual([v["VICTORY_XMEM_BATCH"], v["VICTORY_UNWRAP_BATCH"], v["VICTORY_MIRROR_VIEW_NOLOCK"]], ["1", "1", "1"])
        }
        if v["VICTORY_DSTORAGE_BATCH"] == "oldest" { XCTAssertEqual(v["VICTORY_DSTORAGE_ORDER"], "1") }
    }

    /// An ordinary screen (up to 2 times SDR white by Apple) is no HDR one; an external HDR10 display (about 5) and an
    /// XDR panel (16) are. The numbers of the bridge's own test, so that both read a screen the same way.
    func testWhichScreensAreHDR() {
        let screen = { HDRScreen(frame: .zero, potential: $0) }
        XCTAssertEqual([0, 1, 1.25, 2, 2.5, 5, 16].map { screen($0).isHDR }, [false, false, false, false, true, true, true])
        XCTAssertFalse(screen(.nan).isHDR)
    }

    /// The screen the game opens on decides: the first, or the one VICTORY_WINDOW_SECONDARY names (`hdr_screen_of`).
    func testTheScreenOfTheGame() {
        let a = HDRScreen(frame: CGRect(x: 0, y: 0, width: 1728, height: 1117), potential: 16)
        let b = HDRScreen(frame: CGRect(x: 1728, y: 100, width: 1920, height: 1080), potential: 1)
        let c = HDRScreen(frame: CGRect(x: -1000, y: 0, width: 1000, height: 800), potential: 5)
        XCTAssertNil(HDRScreen.ofTheGame([]))
        XCTAssertEqual([[a], [a, b], [b, a], [a, b, c]].map { HDRScreen.ofTheGame($0) }, [a, a, b, a])
        XCTAssertEqual([[a], [a, b], [a, b, c]].map { HDRScreen.ofTheGame($0, secondary: "1") }, [nil, b, nil])
        XCTAssertEqual(["1800,-60", "1800,1016", "1800,1018", "-5,400", "10,10", "left"].map { HDRScreen.ofTheGame([a, b, c], secondary: $0) }, [b, b, nil, c, a, a])
    }

    /// The HDR switch: off by default, one variable when on, none on a screen without HDR though the choice is kept.
    func testTheHDRSwitch() throws {
        let build = { (s: Settings, hdr: Bool) in EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true, hdrScreen: hdr).map { "\($0.0)=\($0.1)" } }
        var s = Settings()
        XCTAssertFalse(s.hdr)
        let plain = build(s, false)
        XCTAssertEqual(build(s, true), plain, "off: the command is as before")
        s.hdr = true
        XCTAssertEqual(build(s, false), plain, "no HDR screen: not passed")
        XCTAssertEqual(build(s, true).filter { !plain.contains($0) }, ["VICTORY_HDR=1"])
        XCTAssertEqual(build(s, true).count, plain.count + 1)
        s.flags["VICTORY_HDR"] = "0"
        XCTAssertTrue(build(s, true).contains("VICTORY_HDR=0"), "set by hand it wins")
        // Kept in the file; settings of before it load as off.
        s = Settings()
        s.hdr = true
        XCTAssertTrue(try JSONDecoder().decode(Settings.self, from: JSONEncoder().encode(s)).hdr)
        XCTAssertFalse(try JSONDecoder().decode(Settings.self, from: Data(#"{"dualSense":true}"#.utf8)).hdr)
    }

    /// With nothing chosen the launcher passes the two sizes and nothing else (both always, for 1080p and for
    /// 720p: the size is never left to a default of the scripts): the run is the script's profile. The DualSense
    /// switch adds its four; a switch set by hand wins over the profile.
    func testTheLauncherAddsOnlyWhatIsChosen() {
        var s = Settings()
        let build = { (s: Settings) in EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true) }
        // (And the launcher's own Metal cache folder, where none is chosen: without one the bridge keeps nothing.)
        let sizes = ["VICTORY_OUTPUT": "1920x1080", "VICTORY_UI_SIZE": "1920x1080", "VICTORY_METAL_CACHE": EnvBuilder.metalCacheDefault]
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: build(s)), sizes)
        s.dualSense = true
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: build(s)), sizes.merging(Dictionary(uniqueKeysWithValues: EnvBuilder.dualSense)) { a, _ in a })
        s.flags["VICTORY_MOUSE"] = "1"
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: build(s))["VICTORY_MOUSE"], "1")
        s = Settings()
        s.output = "1280x720"
        s.uiSize = "1280x720"
        XCTAssertEqual(build(s).map { "\($0.0)=\($0.1)" },
                       ["VICTORY_METAL_CACHE=\(EnvBuilder.metalCacheDefault)", "VICTORY_OUTPUT=1280x720", "VICTORY_UI_SIZE=1280x720"])
        // (A size set by hand among the flags wins.)
        s.flags["VICTORY_OUTPUT"] = "2560x1440"
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: build(s))["VICTORY_OUTPUT"], "2560x1440")
    }

    /// What the script works out by itself and the launcher does not show with the profile: paths of the
    /// checkout, the console named, and Wine's own variables but WINEMSYNC (a line of the list, as rayon's is).
    private static let workedOut: Set<String> = ["VICTORY_CONSOLE", "VICTORY_METAL_DLL", "VICTORY_MSC_LIB", "VICTORY_HELPER_DXC"]
    private static func ofTheProfile(_ env: [String: String]) -> [String: String] {
        env.filter { ($0.key.hasPrefix("VICTORY_") && !workedOut.contains($0.key)) || $0.key == "WINEMSYNC" || $0.key == "RAYON_NUM_THREADS" }
    }

    /// Both ways: what Advanced shows as the profile (the list and the rules, for this Mac's memory and the
    /// console chosen) is exactly what the script, run dry with an empty environment, gives the game, switch
    /// for switch and value for value, on a Mac of 16, 24, 32 and 64 GB and for either console; and with what
    /// the launcher passes for the DualSense switch and 720p the game gets the same and those, nothing else
    /// differing. Skipped where the script cannot run dry (no built checkout).
    func testWhatIsShownIsWhatRuns() throws {
        let p = try XCTUnwrap(ScriptProfile.load(from: listURL))
        let bin = try fakeSysctl()
        defer { try? FileManager.default.removeItem(at: bin) }
        var s = Settings()
        s.dualSense = true
        s.output = "1280x720"
        s.uiSize = "1280x720"
        let chosen = Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true))
        for gib in [16, 24, 32, 48, 64] {
            let memory = UInt64(gib) * 1_073_741_824
            for console in ["series-s", "series-x"] {
                for outside in [[:], chosen] {
                    var extra = outside
                    extra["ZVERDVD_TEST_MEM"] = String(memory)
                    guard let ran = dryRun(extra, pathFirst: bin.path, console: console) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
                    var shown = p.environment(memory: memory, outside: outside, console: console)
                    for (k, v) in outside { shown[k] = v }
                    XCTAssertEqual(Self.ofTheProfile(ran), shown, "\(gib) GB, \(console), \(outside.count) from outside")
                    XCTAssertEqual(ran["VICTORY_CONSOLE"], console)
                }
            }
        }
    }

    /// zverdvd_eco (Pro in the window) is spoken of on a Mac with 16 GB or less, and on no other; an older
    /// checkout has none to choose.
    func testEcoIsOfferedByMemory() throws {
        for (gib, said) in [(0, false), (8, true), (16, true), (18, false), (24, false), (32, false)] as [(UInt64, Bool)] {
            XCTAssertEqual(ScriptProfile.suggestsEco(memory: gib * 1_073_741_824), said, "\(gib) GB")
        }
        let old = FileManager.default.temporaryDirectory.appendingPathComponent("zverdvd-no-eco-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: old) }
        try FileManager.default.createDirectory(at: old.appendingPathComponent("tools/macos"), withIntermediateDirectories: true)
        try "VICTORY_GPU=metal\n".write(to: old.appendingPathComponent(ScriptProfile.listPath), atomically: true, encoding: .utf8)
        XCTAssertNotNil(ScriptProfile.load("zverdvd", root: old.path))
        XCTAssertNil(ScriptProfile.load("zverdvd_eco", root: old.path))
        XCTAssertNil(ScriptProfile.load("baja", root: old.path))
    }

    /// The second profile, zverdvd_eco: what the game gets is
    /// zverdvd's environment with the lines of profile-zverdvd_eco.txt over it, those and nothing else, on a Mac of
    /// any memory and for either console; a switch set from outside wins over its line; its list repeats no line
    /// of the main one and holds no instrument.
    func testEcoIsTheProfileWithItsOwnLinesOverIt() throws {
        let main = try XCTUnwrap(ScriptProfile.load(from: listURL)).values
        let list = listURL.deletingLastPathComponent().appendingPathComponent("profile-zverdvd_eco.txt")
        let eco = try XCTUnwrap(ScriptProfile.load(from: list))
        XCTAssertFalse(eco.settings.isEmpty)
        XCTAssertEqual(eco.values.count, eco.settings.count, "a name twice")
        for s in eco.settings {
            // (The mip drop is there to win over the script's rule for 24 GB or less, not over the main list. The
            // title's hang watchdog off is in the inventory of instruments; here it is for slow loads.)
            if s.name != "VICTORY_METAL_TEX_MIP_DROP" { XCTAssertNotEqual(main[s.name], s.value, "\(s.name): the main list has it") }
            if s.name != "VICTORY_NO_HANG_WATCHDOG" { XCTAssertNil(Self.whyNotInTheProfile(s.name, s.value), "\(s.name)=\(s.value)") }
        }
        // The arena, what it needs and the rest of the streaming set come from the main list.
        for name in ["VICTORY_PAGER_ARENA", "VICTORY_MIPS_ON_CARD", "VICTORY_METAL_RESIDENCY_KEEP"] { XCTAssertNil(eco.values[name], name) }
        XCTAssertEqual(eco.values["VICTORY_DSTORAGE_UNPACK"], "0")
        // What the launcher shows for it, compared below with what runs.
        let root = listURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent().path
        let shown = try XCTUnwrap(ScriptProfile.load("zverdvd_eco", root: root))
        let bin = try fakeSysctl()
        defer { try? FileManager.default.removeItem(at: bin) }
        for gib in [16, 24, 32, 64] {
            for console in ["series-s", "series-x"] {
                for outside in [[:], ["VICTORY_KEPT_MIPS_MB": "512", "VICTORY_LOD_SCALE": ""], ["VICTORY_OUTPUT": "1280x720"],
                                ["VICTORY_OUTPUT": "1280x720", "VICTORY_FFX_SCALE": "0.6"]] {
                    var extra = outside
                    extra["ZVERDVD_TEST_MEM"] = String(gib * 1_073_741_824)
                    guard let base = dryRun(extra, pathFirst: bin.path, console: console),
                          let ran = dryRun(extra, pathFirst: bin.path, console: console, profile: "zverdvd_eco")
                    else { throw XCTSkip("forjavi-play.sh does not run dry here") }
                    var own = eco.values.filter { outside[$0.key] == nil }
                    // (The script's rule for the 720p output: half of it.)
                    if outside["VICTORY_OUTPUT"] != nil, outside["VICTORY_FFX_SCALE"] == nil { own["VICTORY_FFX_SCALE"] = "0.5" }
                    XCTAssertEqual(ran, base.merging(own) { _, new in new }, "\(gib) GB, \(console), \(outside.count) from outside")
                    let window = shown.environment(memory: UInt64(gib) * 1_073_741_824, outside: outside, console: console)
                    XCTAssertEqual(Self.ofTheProfile(ran), window.merging(outside) { _, set in set },
                                   "shown: \(gib) GB, \(console), \(outside.count) from outside")
                }
            }
        }
    }

    /// The data folder chosen in the window is the game's: VICTORY_DATA_DIR of the launcher's environment is that
    /// folder as Wine names it, and the script, run dry with that environment, gives the game the same value;
    /// with the field empty the switch is not passed at all (the game then keeps its data in the prefix).
    func testTheDataFolderChosenReachesTheGame() throws {
        let folder = "/Users/someone/game data"
        var s = Settings()
        s.dataDir = folder
        let chosen = Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true))
        XCTAssertEqual(chosen["VICTORY_DATA_DIR"], "Z:\\Users\\someone\\game data")
        XCTAssertNil(Dictionary(uniqueKeysWithValues: EnvBuilder.build(Settings(), prefix: "/p", numeric: [], renderSizeOK: true))["VICTORY_DATA_DIR"])
        // (Inside the prefix it is named by drive C.)
        s.dataDir = "/p/drive_c/data"
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true))["VICTORY_DATA_DIR"], "C:\\data")
        guard let ran = dryRun(chosen), let bare = dryRun([:]) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
        XCTAssertEqual(ran["VICTORY_DATA_DIR"], chosen["VICTORY_DATA_DIR"])
        XCTAssertNil(bare["VICTORY_DATA_DIR"])
    }

    /// The Wine prefix and the Metal cache folder chosen under Advanced are the run's: WINEPREFIX and
    /// VICTORY_METAL_CACHE of the launcher's environment are those folders, the script run dry with it names the
    /// same two, and paths inside the chosen prefix are named by drive C. With the fields empty neither is
    /// passed: the prefix is the scripts' own in the repository and the bridge gets no Metal cache folder.
    func testThePrefixAndTheMetalCacheChosenReachTheRun() throws {
        var s = Settings()
        XCTAssertEqual(EnvBuilder.prefix(of: s, repo: "/r"), "/r/target/wineprefix-play")
        let none = Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: EnvBuilder.prefix(of: s, repo: "/r"), numeric: [], renderSizeOK: true))
        XCTAssertNil(none["WINEPREFIX"])
        // No Metal cache folder chosen: the launcher's own, so that Metal shaders are not compiled at every run.
        XCTAssertTrue(EnvBuilder.metalCacheDefault.hasSuffix("/Library/Caches/ZverDVD/metal"))
        XCTAssertEqual(none["VICTORY_METAL_CACHE"], EnvBuilder.metalCacheDefault)
        guard let byDefault = dryRun(none) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
        XCTAssertEqual(byDefault["VICTORY_METAL_CACHE"], EnvBuilder.metalCacheDefault)
        // A cache folder outside the prefix: the bridge keeps its Metal cache there, nothing is passed. One
        // inside the prefix goes as C:\…, which the bridge cannot use: the launcher's own folder again.
        var caches = s
        caches.cacheDir = "/Users/someone/caches"
        XCTAssertNil(Dictionary(uniqueKeysWithValues: EnvBuilder.build(caches, prefix: "/r/p", numeric: [], renderSizeOK: true))["VICTORY_METAL_CACHE"])
        caches.cacheDir = "/r/p/drive_c/caches"
        let inside = Dictionary(uniqueKeysWithValues: EnvBuilder.build(caches, prefix: "/r/p", numeric: [], renderSizeOK: true))
        XCTAssertEqual([inside["VICTORY_CACHE_DIR"], inside["VICTORY_METAL_CACHE"]], ["C:\\caches", EnvBuilder.metalCacheDefault])
        s.winePrefix = "/Users/someone/my prefix/"
        s.metalCacheDir = "/Users/someone/metal cache"
        s.dataDir = "/Users/someone/my prefix/drive_c/data"
        let prefix = EnvBuilder.prefix(of: s, repo: "/r")
        XCTAssertEqual(prefix, "/Users/someone/my prefix")
        let built = EnvBuilder.build(s, prefix: prefix, numeric: [], renderSizeOK: true)
        let chosen = Dictionary(uniqueKeysWithValues: built)
        XCTAssertEqual(chosen["WINEPREFIX"], "/Users/someone/my prefix")
        XCTAssertEqual(chosen["VICTORY_METAL_CACHE"], "/Users/someone/metal cache")
        XCTAssertEqual(chosen["VICTORY_DATA_DIR"], "C:\\data")
        // (The command shown quotes them for a shell.)
        XCTAssertTrue(EnvBuilder.command(built, profile: ScriptProfile.name, exe: "C:\\g.exe").hasPrefix("WINEPREFIX='/Users/someone/my prefix' "))
        // (Set by hand among the flags, the Metal cache wins over the field.)
        var hand = s
        hand.flags["VICTORY_METAL_CACHE"] = "/elsewhere"
        XCTAssertEqual(Dictionary(uniqueKeysWithValues: EnvBuilder.build(hand, prefix: prefix, numeric: [], renderSizeOK: true))["VICTORY_METAL_CACHE"], "/elsewhere")
        guard let ran = dryRun(chosen), let bare = dryRun([:]) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
        XCTAssertEqual(ran["WINEPREFIX"], "/Users/someone/my prefix")
        XCTAssertEqual(ran["VICTORY_METAL_CACHE"], "/Users/someone/metal cache")
        XCTAssertNil(bare["VICTORY_METAL_CACHE"])
        XCTAssertTrue(bare["WINEPREFIX"]?.hasSuffix("/target/wineprefix-play") ?? false, bare["WINEPREFIX"] ?? "none")
        // Settings saved before the fields existed load with both empty.
        let old = try JSONDecoder().decode(Settings.self, from: Data(#"{"repoRoot":"/r","settingsVersion":4}"#.utf8))
        XCTAssertEqual([old.winePrefix, old.metalCacheDir], ["", ""])
    }

    /// A rule of the catalogue is shown only where it is about a switch the user set by hand: one that holds by
    /// the profile's own switches is the profile's property (the window nobody touched showed one in red).
    func testARuleOfTheProfileAloneIsNoWarning() throws {
        let c = try Catalog.load(from: launcher.appendingPathComponent("flags.json"))
        let serial = try XCTUnwrap(c.rules.first { $0.names.contains("VICTORY_METAL_CONCURRENT_PIPES") })
        XCTAssertEqual(serial.names, ["VICTORY_METAL_SERIAL_COMPUTE", "VICTORY_METAL_CONCURRENT_PIPES", "VICTORY_METAL_CONCURRENT_RUN", "VICTORY_METAL_SERIAL_NO_BARRIER"])
        XCTAssertFalse(serial.concerns(setByHand: []))
        XCTAssertFalse(serial.concerns(setByHand: ["VICTORY_MOUSE"]))
        XCTAssertTrue(serial.concerns(setByHand: ["VICTORY_METAL_CONCURRENT_RUN"]))
        for r in c.rules { XCTAssertFalse(r.names.isEmpty) }
        // The preset's caption carries no date.
        let text = try XCTUnwrap(c.preset("recommended")).description
        for lang in Lang.allCases { XCTAssertNil(text(lang).range(of: "2026"), text(lang)) }
    }

    /// Save files are counted, not folders: a data folder the game has only just made (saves/<user id>/, empty)
    /// has none, and a folder with no saves folder at all is told apart from it.
    func testSavesAreCountedAsFiles() throws {
        let fm = FileManager.default
        let base = fm.temporaryDirectory.appendingPathComponent("zverdvd-data-\(getpid())-\(UInt32.random(in: 0 ..< UInt32.max))")
        defer { try? fm.removeItem(at: base) }
        XCTAssertNil(DataFolder.saves(in: base.path), "not there")
        try fm.createDirectory(at: base.appendingPathComponent("0000AAAA/storage"), withIntermediateDirectories: true)
        XCTAssertNil(DataFolder.saves(in: base.path), "no saves folder")
        let user = base.appendingPathComponent("0000AAAA/saves/0009000000000001")
        try fm.createDirectory(at: user, withIntermediateDirectories: true)
        XCTAssertEqual(DataFolder.saves(in: base.path), 0, "as the game leaves it at its first start")
        try fm.createDirectory(at: user.appendingPathComponent("slot"), withIntermediateDirectories: true)
        for name in ["a", "slot/b", ".DS_Store"] { try Data([1]).write(to: user.appendingPathComponent(name)) }
        try fm.createDirectory(at: base.appendingPathComponent("0000BBBB/saves"), withIntermediateDirectories: true)
        try Data([1]).write(to: base.appendingPathComponent("0000BBBB/saves/c"))
        XCTAssertEqual(DataFolder.saves(in: base.path), 3)
    }

    /// The four profiles of before are refused, with words that name the two there are.
    func testTheOldProfilesAreRefused() throws {
        for old in ["recomendado", "balanceado", "baja", "ultra-calidad"] {
            let p = Process()
            p.executableURL = URL(fileURLWithPath: "/bin/sh")
            p.arguments = [scriptURL.path, old, "C:\\dry.exe"]
            p.environment = ["HOME": NSHomeDirectory(), "PATH": "/usr/bin:/bin:/usr/sbin:/sbin", "FORJAVI_DRY_RUN": "1"]
            let err = Pipe()
            p.standardError = err
            p.standardOutput = FileHandle.nullDevice
            try p.run()
            let said = String(decoding: err.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
            p.waitUntilExit()
            XCTAssertEqual(p.terminationStatus, 2, old)
            XCTAssertTrue(said.contains("the profiles are zverdvd and zverdvd_eco"), said)
        }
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


    /// The owner's rule for the profile (22 December 2026): only switches that matter to the game, no instrument
    /// and no diagnostic. These names, whatever they are set to; names of these shapes; and the values an
    /// instrument's mode has.
    private static let notInTheProfile: [String] = [
        "METAL_CPU_TIMES", "METAL_GPU_TIMES", "METAL_CORE_WAIT", "METAL_MEMLOG", "METAL_QUEUE_STATS", "METAL_FRAME_THREAD",
        "METAL_DELIVERY_LOG", "DSTORAGE_STATS", "INPUT_WATCH", "MAPDATA_WATCH", "CPU_LOAD", "ENV_READS", "ARGS_STATS", "METAL_AB",
        "METAL_TIMELINE", "METAL_LABELS", "METAL_ERROR_DETAIL", "METAL_SPLIT_FNV", "METAL_GPU_BY_PASS", "METAL_WRAP_CHECK",
        "METAL_N00_COUNT", "METAL_SHOT", "METAL_MEMORY_LEDGER", "METAL_WIRED_WATCH", "MIRROR_COVER", "EXCEPTION_STATS", "FPS_OVERLAY",
        "HEAP_SYNC_CACHE_CHECK",
        // (Since: the scenario run, the fences' count and the wires' overlay are for runs that ask for them.)
        "RUSH", "RUSH_EXIT", "METAL_FENCE_DEPS", "WIRE_OVERLAY",
    ].map { "VICTORY_" + $0 }
    private static let notInTheProfileShapes = [
        "_STATS$", "_TIMES$", "_WATCH$", "_LOG$", "_COUNT$", "_CHECK$", "_DUMP", "MEMLOG", "LEDGER", "^VICTORY_PROFILE", "^VICTORY_TRACE_",
        "BARRIER_RUNS", "CAPTURE", "PEEK",
    ]

    /// Why `name=value` may not be in the profile; nil if it may.
    static func whyNotInTheProfile(_ name: String, _ value: String) -> String? {
        if notInTheProfile.contains(name) { return "an instrument's name" }
        if let shape = notInTheProfileShapes.first(where: { name.range(of: $0, options: .regularExpression) != nil }) { return "a name like \(shape)" }
        if value == "check" || value == "count" || value.hasSuffix("_check") { return "an instrument's value" }
        if value.isEmpty { return "an empty value" }
        return isInstrument(name) ? "an instrument by the inventory of 21 December" : nil
    }

    /// No instrument is in what Play runs: the list itself, and the game's whole environment from a dry run on
    /// a Mac of 16, 24, 32 and 64 GB (the script branches by the memory), with what the launcher adds for the
    /// DualSense switch and 720p, hold none: not by name, not by the shape of a name, not by value, and no value
    /// is empty. Skipped where the script cannot run dry.
    func testTheProfileHasNoInstrument() throws {
        XCTAssertTrue(Self.isInstrument("VICTORY_METAL_MEMLOG") && Self.isInstrument("VICTORY_INPUT_WATCH") && Self.isInstrument("VICTORY_PROFILE_TOP"))
        XCTAssertFalse(Self.isInstrument("VICTORY_WATCH_RUNS") || Self.isInstrument("VICTORY_CENSUS_FAST") || Self.isInstrument("VICTORY_METAL_INIT_PROBE_RAYS"))
        XCTAssertNotNil(Self.whyNotInTheProfile("VICTORY_ARGS_LEAN", "check"))
        XCTAssertNotNil(Self.whyNotInTheProfile("VICTORY_METAL_WRAP_CACHE", "ring_check"))
        XCTAssertNotNil(Self.whyNotInTheProfile("VICTORY_METAL_FENCE_DEPS", "count"))
        XCTAssertNotNil(Self.whyNotInTheProfile("VICTORY_METAL_N00_COUNT", "1"))
        XCTAssertNil(Self.whyNotInTheProfile("VICTORY_ARGS_LEAN", "3"))
        XCTAssertNil(Self.whyNotInTheProfile("VICTORY_WATCH_RUNS", "1"))
        let p = try XCTUnwrap(ScriptProfile.load(from: listURL))
        for s in p.settings { XCTAssertNil(Self.whyNotInTheProfile(s.name, s.value), "\(s.name)=\(s.value)") }
        var s = Settings()
        s.dualSense = true
        s.output = "1280x720"
        s.uiSize = "1280x720"
        let passed = Dictionary(uniqueKeysWithValues: EnvBuilder.build(s, prefix: "/p", numeric: [], renderSizeOK: true))
        XCTAssertEqual(passed.keys.filter(Self.isInstrument), [])
        let bin = try fakeSysctl()
        defer { try? FileManager.default.removeItem(at: bin) }
        var budgets: [String] = []
        var drops: [String] = []
        for gib in [16, 24, 32, 48, 64] {
            var extra = passed
            extra["ZVERDVD_TEST_MEM"] = String(gib * 1_073_741_824)
            guard let env = dryRun(extra, pathFirst: bin.path) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
            for (name, value) in env where name.hasPrefix("VICTORY_") {
                XCTAssertNil(Self.whyNotInTheProfile(name, value), "\(gib) GB: \(name)=\(value)")
            }
            budgets.append(env["VICTORY_METAL_BUDGET_GB"] ?? "-")
            drops.append(env["VICTORY_METAL_TEX_MIP_DROP"] ?? "-")
        }
        // (The memory asked was the test's: the budget is 45 % of it up to 32 GB, none above; the 2 finest mip
        // levels are left out up to 24 GB, where the rule stands before the list's own line, 0, and wins.)
        XCTAssertEqual(budgets, ["7.2", "10.8", "14.4", "-", "-"])
        XCTAssertEqual(drops, ["2", "2", "0", "0", "0"])
    }

    /// A folder with a sysctl of the test's own, which answers the script's question about the memory with
    /// ZVERDVD_TEST_MEM; the caller removes it.
    private func fakeSysctl() throws -> URL {
        let bin = FileManager.default.temporaryDirectory.appendingPathComponent("zverdvd-sysctl-\(getpid())-\(UInt32.random(in: 0 ..< UInt32.max))")
        try FileManager.default.createDirectory(at: bin, withIntermediateDirectories: true)
        let fake = bin.appendingPathComponent("sysctl")
        let script = """
        #!/bin/sh
        if [ "$1 $2" = "-n hw.memsize" ]; then echo "$ZVERDVD_TEST_MEM"; else exec /usr/sbin/sysctl "$@"; fi

        """
        try script.write(to: fake, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: fake.path)
        return bin
    }

    /// The variables the script's dry run prints for the game, given `extra` from outside (`pathFirst`: a
    /// folder put first in its PATH).
    private func dryRun(_ extra: [String: String], pathFirst: String? = nil, console: String = "series-s",
                        profile: String = ScriptProfile.name) -> [String: String]? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = [scriptURL.path, profile, "C:\\dry.exe", console]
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
        for line in String(decoding: data, as: UTF8.self).split(separator: "\n") where line.hasPrefix("VICTORY_") || line.hasPrefix("WINE") || line.hasPrefix("RAYON_") {
            let parts = line.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
            if parts.count == 2 { out[String(parts[0])] = String(parts[1]) }
        }
        return out.count > 50 ? out : nil
    }

    /// "i just want to play now" through the launch script, on Macs of every size: each switch the mode passes reaches the
    /// game as it is (the script's rules for little memory change none), and all the rest is the profile's.
    func testThePlayModeReachesTheGame() throws {
        let root = scriptURL.deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent().path
        let list = try XCTUnwrap(PlayNow.load(root: root, bundled: nil))
        let bin = try fakeSysctl()
        defer { try? FileManager.default.removeItem(at: bin) }
        for (gib, name) in [(16, ScriptProfile.ecoName), (24, ScriptProfile.ecoName), (32, ScriptProfile.name), (64, ScriptProfile.name)] {
            let memory = UInt64(gib) * 1_073_741_824
            let base = PlayNow.base(memory: memory, hasEco: true)
            XCTAssertEqual(base.profile, name)
            let set = try XCTUnwrap(PlayNow.set(base: base, list: list))
            let given = Dictionary(uniqueKeysWithValues: PlayNow.environment(Settings(), list: set, prefix: "/p", hdrScreen: true))
            var extra = given
            extra["ZVERDVD_TEST_MEM"] = String(memory)
            guard let ran = dryRun(extra, pathFirst: bin.path, profile: name) else { throw XCTSkip("forjavi-play.sh does not run dry here") }
            for (k, v) in given { XCTAssertEqual(ran[k], v, "\(gib) GB: \(k)") }
            var shown = try XCTUnwrap(ScriptProfile.load(name, root: root)).environment(memory: memory, outside: given)
            shown.merge(given) { $1 }
            XCTAssertEqual(Self.ofTheProfile(ran), shown, "\(gib) GB")
        }
    }

    /// flags.json repeats, for the switches it describes, what the list sets: the two agree
    /// (tools/macos/zverdvd/sync-profile.py brings them in line), and a switch the list does not name has no
    /// script default; no switch is for some profiles only any more.
    func testTheCatalogueSaysWhatTheListSets() throws {
        let v = try XCTUnwrap(ScriptProfile.load(from: listURL)).values
        let c = try Catalog.load(from: launcher.appendingPathComponent("flags.json"))
        for f in c.flags {
            XCTAssertEqual(f.scriptDefault, v[f.name], "\(f.name): run sync-profile.py")
            XCTAssertNil(f.scriptProfiles, "\(f.name): run sync-profile.py")
        }
        // And the recommended preset sets nothing of its own.
        let r = c.resolved("recommended")
        XCTAssertTrue(r.values.isEmpty)
        XCTAssertEqual(Set(r.graphics.values), [""])
    }
}
