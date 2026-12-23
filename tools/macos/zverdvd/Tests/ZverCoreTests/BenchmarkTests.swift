import Foundation
import XCTest
@testable import ZverCore

/// A made-up run in the form the game writes its log in: `fps` by the scenario's second.
private func madeUpLog(fps: (Double) -> Double = { _ in 20 }, to last: Double = 150, skipped: String = "0.00", extra: [String] = [], finish: Bool = true) -> [String] {
    func stamp(_ s: Double) -> String { String(format: "2026-12-22T10:%02d:%09.6fZ", Int(s) / 60, s.truncatingRemainder(dividingBy: 60)) }
    var out = ["forjavi-play: commit 0123abcd",
               "resolution: render scale the title's own 2/3: 1280x720 render for the 1920x1080 output",
               "scenario run   VICTORY_RUSH=1: 88 script handlers verified; given up after 90 s: \"rush: failed did not arm: …\"",
               "\u{1b}[2m\(stamp(1))\u{1b}[0m  INFO victory_loader::rush: rush: armed (the world has been shown for 3 s) frame=10"] + extra
    var frame = 100.0
    out.append("\(stamp(60))  INFO victory_loader::rush: rush: measuring begin frame=100")
    var s = 0.0
    while s <= last {
        if s.truncatingRemainder(dividingBy: 5) == 0 {
            let n = Int(fps(max(0, s - 1)) * 5)
            out.append("\u{1b}[2m\(stamp(60 + s))\u{1b}[0m \u{1b}[32m INFO\u{1b}[0m victory_gpu::metal: metal frame summary \u{1b}[3mframe\u{1b}[0m\u{1b}[2m=\u{1b}[0m\(Int(frame)) fps=1.0 skipped_unmade=0.00 skipped_refused=\(skipped) worst_ms=80 frame_hist=20:0,50:0,55:\(n - 1),75:0,80:0,90:1,100:0,+:0 waits=none")
        }
        out.append("\(stamp(60 + s))  INFO victory_loader::rush::rush_hour: Rush hour t=\(s) wall=\(s)")
        frame += fps(s)
        s += 1
    }
    if finish {
        out.append("\(stamp(60 + last + 1))  INFO victory_loader::rush: rush: measuring end frame=\(Int(frame)) wall_s=151")
        out.append("\(stamp(60 + last + 5))  INFO victory_loader::rush: rush: complete frame=\(Int(frame) + 100)")
        out.append("\(stamp(60 + last + 5))  INFO gameinput::rush: rush: input: the scenario drove the pad real_input_polls=0")
    }
    return out
}

private func read(_ lines: [String]) -> BenchmarkLog {
    var log = BenchmarkLog()
    for l in lines { log.read(l) }
    return log
}

final class BenchmarkLogTests: XCTestCase {
    func testTheNumbersOfAWholeRun() throws {
        let r = try XCTUnwrap(read(madeUpLog(fps: { $0 < 50 ? 20 : $0 < 105 ? 10 : 30 })).result)
        XCTAssertEqual(r.sections[.onFoot] ?? 0, 20, accuracy: 0.01)
        XCTAssertEqual(r.sections[.city] ?? 0, 20, accuracy: 0.01)
        XCTAssertEqual(r.sections[.fight] ?? 0, 10, accuracy: 0.01)
        XCTAssertEqual(r.sections[.highway] ?? 0, 30, accuracy: 0.01)
        XCTAssertEqual(r.worst, 10, accuracy: 0.01)
        XCTAssertEqual(r.best, 30, accuracy: 0.01)
        XCTAssertEqual(r.average, (50 * 20 + 55 * 10 + 46 * 30) / 151, accuracy: 0.01)
        XCTAssertEqual([r.render, r.output, r.commit], ["1280x720", "1920x1080", "0123abcd"])
        XCTAssertFalse(r.firstRun || r.disturbed)
    }

    /// Refused pipelines are counted (a refused mesh pull variant is none), but only draws left out make a warning: a
    /// pipeline made ahead and refused may be one the scene never asks for, and a draw may be left out without the line.
    func testOnlyDrawsLeftOutAreAWarning() throws {
        let line = { (what: String) in "\u{1b}[2m2026-12-22T10:00:03.000000Z\u{1b}[0m \u{1b}[33m WARN\u{1b}[0m victory_gpu::pipeline::metal: metal: \(what) pipeline refused error=dlopen" }
        let r = try XCTUnwrap(read(madeUpLog(extra: [line("render"), line("compute"), line("mesh pull: compute")])).result)
        let t = Loc(.enGB, resources: nil)
        let mac = BenchmarkReport.Mac(model: "M", chip: "C", memoryGiB: 32, system: "S")
        let rows = { (r: BenchmarkResult) in BenchmarkReport.run(r, mac: mac, profile: "Max", version: "1", own: 0, t).filter { $0.name == "bench.refused" }.map(\.value) }
        XCTAssertEqual([Double(r.refused), r.skipped], [2, 0])
        XCTAssertEqual(BenchmarkReport.notes(r, t), [])
        XCTAssertEqual(rows(r), ["bench.refused.harmless"])
        let left = try XCTUnwrap(read(madeUpLog(skipped: "2.50")).result)
        XCTAssertEqual([Double(left.refused), left.skipped], [0, 2.5])
        XCTAssertEqual(BenchmarkReport.notes(left, t), ["bench.skipped"])
        XCTAssertEqual(rows(left), [])
    }

    /// Of 100 frames one is of 80 to 90 ms, the rest of 50 to 55: the 99% end at 55 ms. Of 50, one is 2%: the 1% low
    /// is then among the slow ones, and no slower than the longest frame seen (80 ms).
    func testTheOnePercentLowComesFromTheCounts() throws {
        let r = try XCTUnwrap(read(madeUpLog()).result)
        XCTAssertEqual(try XCTUnwrap(r.low1), 1000 / 55, accuracy: 0.01)
        let slower = try XCTUnwrap(try XCTUnwrap(read(madeUpLog(fps: { _ in 10 })).result).low1)
        XCTAssertEqual(slower, 1000 / 80, accuracy: 0.01)
    }

    func testAFirstRunIsToldByWhatWasBuilt() throws {
        let built = { (n: Int) in Array(repeating: "x  INFO victory_gpu::pipeline: shader translated stage=\"pixel\" cached=false ms=3", count: n) }
        XCTAssertFalse(try XCTUnwrap(read(madeUpLog(extra: built(90))).result).firstRun)
        XCTAssertTrue(try XCTUnwrap(read(madeUpLog(extra: built(400))).result).firstRun)
        let archive = "victory_metal: pipeline archive: loaded 44 (1.0 MB), this run's 1; hits 9, misses 1869; added 1864"
        XCTAssertTrue(try XCTUnwrap(read(madeUpLog(extra: [archive])).result).firstRun)
    }

    func testAnUnfinishedOrFailedRunHasNoNumbers() {
        XCTAssertNil(read(madeUpLog(finish: false)).result)
        let failed = read(madeUpLog(to: 73, finish: false)
            + ["2026-12-22T10:03:00.000000Z ERROR victory_loader::rush: rush: failed No shots at 73.7 s frame=4162"])
        XCTAssertNil(failed.result)
        XCTAssertEqual(failed.failure, "No shots at 73.7 s")
        XCTAssertEqual(BenchmarkWatch.outcome(log: failed, closed: nil, exit: 3), .failure(.scenario("No shots at 73.7 s")))
        XCTAssertEqual(BenchmarkWatch.outcome(log: read(madeUpLog(finish: false)), closed: nil, exit: 5), .failure(.gameEnded(5)))
    }

    /// The line of the installation quotes "rush: failed": it is no failure. The refusals are told apart from it.
    func testTheInstallationsLine() {
        let ok = read(madeUpLog())
        XCTAssertTrue(ok.installed)
        XCTAssertNil(ok.failure)
        XCTAssertNil(ok.refusal)
        for why in ["VICTORY_RUSH: not applied: its addresses are of another build of the title",
                    "VICTORY_RUSH: off: the data folder has no mark"] {
            let l = read(["scenario run   " + why])
            XCTAssertEqual(l.refusal, why)
            XCTAssertFalse(l.installed)
        }
        // The switches as the game lists them are no refusal.
        XCTAssertNil(read(["switch         VICTORY_RUSH=1"]).refusal)
    }

    /// Finished logs of real runs, outside the repository: ZVER_BENCH_LOGS=<file>:<file>… prints what the launcher
    /// would show for each, to be held against the script the runs were read with.
    func testRealLogs() throws {
        guard let list = ProcessInfo.processInfo.environment["ZVER_BENCH_LOGS"] else { throw XCTSkip("no logs given") }
        let f = { (x: Double?) in String(format: "%.2f", x ?? -1) }
        for file in list.split(separator: ":") {
            let text = String(decoding: try Data(contentsOf: URL(fileURLWithPath: String(file))), as: UTF8.self)
            let log = read(text.components(separatedBy: "\n"))
            let r = try XCTUnwrap(log.result, "\(file): \(log.failure ?? "no result")")
            let parts: [ClosedRange<Double>] = [0...32, 32...50, 50...70, 70...85, 105...127, 127...150, 0...85, 50...105, 105...150]
            print("BENCH", (file as NSString).lastPathComponent)
            print("BENCH   average \(f(r.average)) worst \(f(r.worst)) best \(f(r.best)) low1 \(f(r.low1))")
            print("BENCH   by the script's parts:", parts.map { f(log.rate($0)) }.joined(separator: " "))
            print("BENCH   shown:", BenchmarkSection.allCases.map { f(r.sections[$0]) }.joined(separator: " "),
                  r.render ?? "-", r.output ?? "-", r.commit ?? "-", "first run \(r.firstRun) (\(log.translated), \(log.misses)) input \(r.disturbed)")
        }
    }
}

final class BenchmarkWatchTests: XCTestCase {
    private let begun = ["2026-12-22T10:00:00.000000Z  INFO victory_loader::rush: rush: armed frame=10"]

    func testItClosesAGameThatDoesNotBegin() {
        var w = BenchmarkWatch(started: 1000)
        XCTAssertEqual(w.step(now: 1299, log: BenchmarkLog()), .go)
        XCTAssertEqual(w.step(now: 1300, log: BenchmarkLog()), .close(.notStarted))
    }

    func testItClosesAScenarioThatStandsStill() {
        var w = BenchmarkWatch(started: 0)
        var log = read(begun)
        XCTAssertEqual(w.step(now: 290, log: log), .go)
        XCTAssertEqual(w.step(now: 409, log: log), .go)
        log.read("2026-12-22T10:00:01.000000Z  INFO x: Rush hour t=1.0 wall=1")
        XCTAssertEqual(w.step(now: 409.5, log: log), .go)
        XCTAssertEqual(w.step(now: 529, log: log), .go)
        XCTAssertEqual(w.step(now: 529.5, log: log), .close(.stalled))
    }

    /// A slow Mac whose scenario moves on goes over 11 minutes, and not over 20.
    func testASlowRunThatMovesHasTwentyMinutes() {
        var w = BenchmarkWatch(started: 0)
        var log = read(begun)
        for s in stride(from: 100.0, to: 1200, by: 60) {
            log.read("2026-12-22T10:00:01.000000Z  INFO x: Rush hour t=\(s / 10) wall=1")
            XCTAssertEqual(w.step(now: s, log: log), .go)
        }
        XCTAssertEqual(w.step(now: 1200, log: log), .close(.tooLong))
    }

    func testAGameWithoutTheScenarioIsClosedAtOnce() {
        var w = BenchmarkWatch(started: 0)
        XCTAssertEqual(w.step(now: 5, log: read(["scenario run   VICTORY_RUSH: not applied: another build"])),
                       .close(.notApplied("VICTORY_RUSH: not applied: another build")))
    }

    /// Over, the game has a minute to close itself; then it is closed, and the result stands.
    func testAGameThatStaysAfterTheEnd() {
        var w = BenchmarkWatch(started: 0)
        let log = read(madeUpLog())
        XCTAssertEqual(w.step(now: 300, log: log), .go)
        XCTAssertEqual(w.step(now: 359, log: log), .go)
        XCTAssertEqual(w.step(now: 360, log: log), .closeDone)
        guard case .success = BenchmarkWatch.outcome(log: log, closed: nil, exit: 15) else { return XCTFail("no result") }
    }

    /// The game's own words for a scenario that did not begin mean the save's note, not a failed scene.
    func testGivenUpByTheGame() {
        let log = read(["2026-12-22T10:00:00.000000Z ERROR x: rush: failed did not arm in 90 s from the interpreter's first pass: the world to load"])
        XCTAssertEqual(BenchmarkWatch.outcome(log: log, closed: nil, exit: 3), .failure(.notStarted))
    }

    func testTheRunsVariables() {
        let env = Dictionary(uniqueKeysWithValues: Benchmark.environment(
            [("VICTORY_DATA_DIR", "Z:\\own"), ("VICTORY_RUSH", "0"), ("VICTORY_KEYS", ""), ("VICTORY_OUTPUT", "1280x720")], data: "Z:\\copy"))
        XCTAssertEqual(env["VICTORY_DATA_DIR"], "Z:\\copy")
        XCTAssertEqual(env["VICTORY_OUTPUT"], "1280x720")
        XCTAssertEqual(env["VICTORY_KEYS"], "menu:Enter")
        for (k, v) in Benchmark.switches { XCTAssertEqual(env[k], v) }
    }
}

/// Everything here is made by the test in a new folder of its own under the system's temporary one. Which paths may
/// be removed is asked of `isOurs`, which only looks; `remove` is called on copies the test made, and on nothing else.
final class BenchmarkCopyTests: XCTestCase {
    private let fm = FileManager.default
    private var base = "", source = "", root = ""

    override func setUpWithError() throws {
        base = (fm.temporaryDirectory.path as NSString).resolvingSymlinksInPath + "/zverdvd-bench-\(UUID().uuidString)"
        source = base + "/player"
        root = base + "/launcher/benchmark"
        for (file, size) in [("AAAA/saves/u/slot/v3/manifest", 10), ("AAAA/saves/u/slot/v3/0", 100_000), ("AAAA/saves/u/progress/v1/0", 2000),
                             ("AAAA/storage/settings.xml", 30), ("AAAA/temp/cache.dat", 5), ("AAAA/temp/a.dmp", 9000), ("AAAA/temp/x.crash.log", 9),
                             ("AAAA/crashes.log", 9), ("AAAA/saves.bak.1/old", 9), ("AAAA/storage/settings.xml.bak", 9), ("notes.txt", 3)] {
            try write(source + "/" + file, size)
        }
        try fm.setAttributes([.modificationDate: Date(timeIntervalSince1970: 1_700_000_000)], ofItemAtPath: source + "/AAAA/saves/u/slot/v3/0")
    }

    override func tearDown() {
        guard base.contains("/zverdvd-bench-") else { return }
        try? fm.setAttributes([.posixPermissions: 0o755], ofItemAtPath: source + "/AAAA/storage")
        try? fm.removeItem(atPath: base)
    }

    private func write(_ path: String, _ size: Int) throws {
        try fm.createDirectory(atPath: (path as NSString).deletingLastPathComponent, withIntermediateDirectories: true)
        try Data(repeating: 7, count: size).write(to: URL(fileURLWithPath: path))
    }

    /// Every file under a folder with its size, time, mode and kind.
    private func state(_ folder: String) throws -> [String: String] {
        var out: [String: String] = [:]
        for case let rel as String in try XCTUnwrap(fm.enumerator(atPath: folder)) {
            let a = try fm.attributesOfItem(atPath: folder + "/" + rel)
            out[rel] = "\(a[.size] ?? 0) \(a[.modificationDate] ?? 0) \(a[.posixPermissions] ?? 0) \(a[.type] ?? "")"
        }
        return out
    }

    func testTheCopyHoldsWhatTheGameReadsAndThePlayersFolderStays() throws {
        try fm.setAttributes([.posixPermissions: 0o444], ofItemAtPath: source + "/AAAA/storage/settings.xml")
        try fm.setAttributes([.posixPermissions: 0o555], ofItemAtPath: source + "/AAAA/storage")
        let before = try state(source)
        let plan = try BenchmarkCopy.plan(source: source, root: root)
        XCTAssertFalse(fm.fileExists(atPath: root), "looking makes nothing")
        XCTAssertEqual(plan.bytes, 10 + 100_000 + 2000 + 30 + 5)
        let copy = try BenchmarkCopy.make(source: source, root: root, plan: plan)
        XCTAssertTrue(copy.hasPrefix(root + "/copy-"))
        let files = try state(copy).filter { !$0.value.contains("Directory") }
        XCTAssertEqual(Set(files.keys), [".victory-rush-copy", "AAAA/saves/u/slot/v3/manifest", "AAAA/saves/u/slot/v3/0",
                                         "AAAA/saves/u/progress/v1/0", "AAAA/storage/settings.xml", "AAAA/temp/cache.dat"])
        let date = try fm.attributesOfItem(atPath: copy + "/AAAA/saves/u/slot/v3/0")[.modificationDate] as? Date
        XCTAssertEqual(date, Date(timeIntervalSince1970: 1_700_000_000), "the game is told a save's time by its file's")
        // What the game writes in the copy is not seen in the player's folder.
        try Data([1]).write(to: URL(fileURLWithPath: copy + "/AAAA/storage/settings.xml"))
        let h = try XCTUnwrap(FileHandle(forWritingAtPath: copy + "/AAAA/saves/u/slot/v3/0"))
        h.write(Data([9, 9, 9]))
        try h.close()
        XCTAssertEqual(try state(source), before)
        XCTAssertTrue(BenchmarkCopy.remove(copy, root: root))
        XCTAssertFalse(fm.fileExists(atPath: copy))
        XCTAssertEqual(try state(source), before)
    }

    /// Nothing but a marked copy in the launcher's own folder, by its real path, may be removed. Only asked.
    func testNothingElseIsOurs() throws {
        let copy = try BenchmarkCopy.make(source: source, root: root, plan: BenchmarkCopy.plan(source: source, root: root), name: "one")
        // Another path in its place, a folder of another name, one elsewhere, one without the mark…
        try write(source + "/" + BenchmarkCopy.mark, 0)
        try write(root + "/other/" + BenchmarkCopy.mark, 0)
        try write(base + "/copy-elsewhere/" + BenchmarkCopy.mark, 0)
        try fm.createDirectory(atPath: root + "/copy-nomark", withIntermediateDirectories: true)
        // …a link in place of the folder, and one in place of the mark.
        try fm.createSymbolicLink(atPath: root + "/copy-link", withDestinationPath: source)
        try fm.createDirectory(atPath: root + "/copy-linkedmark", withIntermediateDirectories: true)
        try fm.createSymbolicLink(atPath: root + "/copy-linkedmark/" + BenchmarkCopy.mark, withDestinationPath: source + "/" + BenchmarkCopy.mark)
        for path in [source, root, base, root + "/other", root + "/copy-nomark", base + "/copy-elsewhere", root + "/copy-link",
                     root + "/copy-linkedmark", root + "/copy-one/../../../player", root + "/copy-one/AAAA", root + "/copy-one/",
                     root + "/./copy-one", "copy-one", "", "/"] {
            XCTAssertFalse(BenchmarkCopy.isOurs(path, root: root), path)
        }
        XCTAssertFalse(BenchmarkCopy.isOurs("/copy-one", root: "/"))
        XCTAssertTrue(BenchmarkCopy.isOurs(copy, root: root))
        XCTAssertEqual(BenchmarkCopy.leftovers(root: root), [copy])
    }

    /// A link that came to be inside a copy goes with it; what it leads to stays.
    func testALinkInsideACopyIsNotFollowed() throws {
        let copy = try BenchmarkCopy.make(source: source, root: root, plan: BenchmarkCopy.plan(source: source, root: root))
        try fm.createSymbolicLink(atPath: copy + "/AAAA/own", withDestinationPath: source)
        let before = try state(source)
        XCTAssertTrue(BenchmarkCopy.remove(copy, root: root))
        XCTAssertEqual(try state(source), before)
    }

    func testFoldersNoSafeCopyCanBeMadeOf() throws {
        XCTAssertThrowsError(try BenchmarkCopy.plan(source: base + "/none", root: root)) { XCTAssertEqual($0 as? BenchmarkCopy.Problem, .noFolder) }
        XCTAssertThrowsError(try BenchmarkCopy.plan(source: base, root: root)) { XCTAssertEqual($0 as? BenchmarkCopy.Problem, .overlaps) }
        try fm.createSymbolicLink(atPath: source + "/AAAA/saves/u/linked", withDestinationPath: base)
        XCTAssertThrowsError(try BenchmarkCopy.plan(source: source, root: root)) {
            XCTAssertEqual($0 as? BenchmarkCopy.Problem, .link("AAAA/saves/u/linked"))
        }
    }

    /// The folder chosen may itself be a link: the copy is of what it leads to.
    func testAFolderChosenThroughALink() throws {
        try fm.createSymbolicLink(atPath: base + "/link", withDestinationPath: source)
        XCTAssertEqual(try BenchmarkCopy.plan(source: base + "/link", root: root).files, try BenchmarkCopy.plan(source: source, root: root).files)
    }

    func testTheRoomNeeded() {
        var p = BenchmarkCopy.Plan(files: [], bytes: 5 << 30, clones: true, free: 3 << 30)
        XCTAssertTrue(p.fits)
        p.clones = false
        XCTAssertEqual(p.needed, 7 << 30)
        XCTAssertFalse(p.fits)
    }

    /// The settings and the progress the game writes at its first start are no save to begin from.
    func testTheNewestGameSave() throws {
        XCTAssertEqual(BenchmarkCopy.newestSave(in: source), Date(timeIntervalSince1970: 1_700_000_000))
        try write(base + "/fresh/AAAA/saves/u/progress/v1/0", 2000)
        XCTAssertNil(BenchmarkCopy.newestSave(in: base + "/fresh"))
        XCTAssertEqual(DataFolder.saves(in: base + "/fresh"), 1)
    }
}

final class BenchmarkReportTests: XCTestCase {
    /// What "Copy the result" gives names no person and no place, in any language, and lacks no text.
    func testTheTextNamesNobody() throws {
        let res = try XCTUnwrap(compiledStrings, "xcstringstool not available")
        var r = try XCTUnwrap(read(madeUpLog()).result)
        r.firstRun = true
        let mac = BenchmarkReport.Mac(model: "MacBook Pro", chip: "Apple M1 Max", memoryGiB: 32, system: "macOS 27.3")
        for lang in Lang.allCases {
            let text = BenchmarkReport.text(r, mac: mac, profile: "Max", version: "0.4.0", own: 2, Loc(lang, resources: res))
            for word in [NSUserName(), NSFullUserName(), "/Users", "Z:\\", "bench.", "%@", "%d", "$@"] where !word.isEmpty {
                XCTAssertFalse(text.contains(word), "\(lang.rawValue): \(word): \(text)")
            }
            XCTAssertTrue(text.contains("Apple M1 Max") && text.contains("1280x720") && text.contains("0123abcd"), text)
        }
        let ru = BenchmarkReport.text(r, mac: mac, profile: "Max", version: "0.4.0", own: 0, Loc(.ru, resources: res))
        XCTAssertTrue(ru.contains("Худшие 5 секунд: 20,0 к/с"), ru)
        XCTAssertTrue(ru.contains("1 % низких: ≈18,2 к/с"), ru)
    }
}
