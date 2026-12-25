import AppKit
import XCTest
import ZverCore
@testable import ZverDVD

/// The HDR switch's side of the model, and the modes', with made-up screens and a made-up checkout.
final class HDRSwitchTests: XCTestCase {
    private var base = ""
    private var model: LauncherModel!
    private let xdr = HDRScreen(frame: CGRect(x: 0, y: 0, width: 1728, height: 1117), potential: 16)
    private let office = HDRScreen(frame: CGRect(x: 1728, y: 0, width: 1920, height: 1080), potential: 1)

    override func setUpWithError() throws {
        base = (FileManager.default.temporaryDirectory.path as NSString).resolvingSymlinksInPath + "/zverdvd-hdr-\(UUID().uuidString)"
        try FileManager.default.createDirectory(atPath: base + "/crates/victory-gpu/src", withIntermediateDirectories: true)
        try "".write(toFile: base + "/crates/victory-gpu/src/hdr.rs", atomically: true, encoding: .utf8)
        model = LauncherModel(snapshot: true)
        model.settings.repoRoot = base
        model.settings.exePath = "/game.exe"
        model.settings.playNow = false
    }

    override func tearDown() {
        guard base.contains("/zverdvd-hdr-") else { return }
        try? FileManager.default.removeItem(atPath: base)
    }

    private func change(to screens: [HDRScreen]) {
        model.lookAtScreens = { screens }
        NotificationCenter.default.post(name: NSApplication.didChangeScreenParametersNotification, object: nil)
    }

    /// A monitor connected or changed is seen at once; the choice outlives a screen without HDR.
    func testTheScreenDecidesAndTheChoiceStays() {
        change(to: [xdr])
        XCTAssertTrue(model.hdrScreen)
        XCTAssertFalse(model.hdr, "off until chosen")
        let plain = model.command
        XCTAssertFalse(plain.contains("VICTORY_HDR"))
        model.hdr = true
        XCTAssertEqual(model.command.replacingOccurrences(of: "VICTORY_HDR=1 ", with: ""), plain)
        XCTAssertNotEqual(model.command, plain)
        // The game now opens on the office screen, the first one.
        change(to: [office, xdr])
        XCTAssertFalse(model.hdrScreen)
        XCTAssertFalse(model.hdr)
        XCTAssertEqual(model.command, plain)
        model.hdr = false
        XCTAssertTrue(model.settings.hdr, "an inactive switch changes nothing")
        // And back; the second screen's kind does not matter.
        change(to: [xdr, office])
        XCTAssertTrue(model.hdr)
        XCTAssertTrue(model.command.contains("VICTORY_HDR=1 "))
        model.hdr = false
        XCTAssertFalse(model.settings.hdr)
        XCTAssertEqual(model.command, plain)
    }

    /// "i just want to play now": HDR is on by itself, a choice of its own; the way back finds the other as it was.
    func testTheFirstModesOwnChoice() throws {
        try FileManager.default.createDirectory(atPath: base + "/tools/macos/zverdvd", withIntermediateDirectories: true)
        try "VICTORY_OUTPUT=1664x936\nVICTORY_FFX_SCALE=1280x720\nVICTORY_FRAMEGEN=mvfg\n".write(toFile: base + "/" + PlayNow.listPath, atomically: true, encoding: .utf8)
        model.reloadCatalog()
        change(to: [xdr])
        model.asSmallMac = false
        model.settings.flags = ["VICTORY_LOD_SCALE": "0.1"]
        let max = model.command
        model.mode = .play
        XCTAssertTrue(model.hdr && model.frameGen)
        XCTAssertEqual([model.shownRender, model.shownOutput, model.serial], ["1280x720", "1664x936", "ZV05-PLAY-0936-FGEN-HDR1"])
        XCTAssertTrue(model.command.contains("VICTORY_HDR=1 ") && !model.command.contains("VICTORY_LOD_SCALE"))
        model.hdr = false
        model.frameGen = false
        XCTAssertFalse(model.command.contains("VICTORY_HDR"))
        XCTAssertTrue(model.frameGen, "locked")
        // A screen without HDR: off, not to be turned on, and the choice stays.
        model.hdr = true
        change(to: [office])
        XCTAssertFalse(model.hdr || model.command.contains("VICTORY_HDR"))
        XCTAssertTrue(model.settings.playHDR)
        change(to: [xdr])
        model.mode = .max
        XCTAssertFalse(model.hdr)
        XCTAssertEqual(model.command, max)
        model.frameGen = true
        XCTAssertTrue(model.command.contains("VICTORY_FRAMEGEN=mvfg "))
    }

    /// The first mode on a Mac with 24 GB or less: Pro's profile, the sizes and generated frames that are run are the ones
    /// shown; what was chosen in Max (another size, another console) touches neither.
    func testTheFirstModeOnASmallMac() throws {
        try FileManager.default.createDirectory(atPath: base + "/tools/macos/zverdvd", withIntermediateDirectories: true)
        for (path, text) in [(ScriptProfile.listPath, "VICTORY_OUTPUT=1920x1080\n"), (ScriptProfile.ecoListPath, "VICTORY_FFX_SCALE=0.533334\n"),
                             (PlayNow.listPath, "VICTORY_OUTPUT=1664x936\nVICTORY_FFX_SCALE=1280x720\nVICTORY_FRAMEGEN=mvfg\n")] {
            try text.write(toFile: base + "/" + path, atomically: true, encoding: .utf8)
        }
        model.reloadCatalog()
        change(to: [xdr])
        (model.settings.output, model.settings.uiSize, model.settings.console) = ("1280x720", "1280x720", "series-x")
        model.mode = .play
        model.asSmallMac = true
        XCTAssertEqual([model.shownRender, model.shownOutput, model.serial], ["1024x576", "1664x936", "ZV05-PLAY-0936-FGEN-HDR1"])
        XCTAssertTrue(model.frameGen)
        XCTAssertEqual(model.profile, ScriptProfile.ecoName)
        for part in ["VICTORY_OUTPUT=1664x936 ", "VICTORY_UI_SIZE=1664x936 ", "VICTORY_FFX_SCALE=1024x576 ", "VICTORY_FRAMEGEN=mvfg ", "VICTORY_HDR=1 "] {
            XCTAssertTrue(model.command.contains(part), part)
        }
        XCTAssertFalse(model.command.contains("VICTORY_CONSOLE"))
        // The mode Pro itself is as it was.
        model.mode = .pro
        (model.settings.output, model.settings.uiSize) = ("", "")
        XCTAssertEqual([model.shownRender, model.shownOutput], ["1024x576", "1920x1080"])
        XCTAssertFalse(model.frameGen || model.command.contains("VICTORY_FFX_SCALE"))
        model.mode = .play
        XCTAssertEqual(model.mode, .play)
        model.asSmallMac = false
        XCTAssertEqual(model.shownRender, "1280x720")
    }

    /// Without its list the first mode does not start, and says what is missing.
    func testWithoutTheList() {
        model.mode = .play
        XCTAssertNil(model.playList)
        XCTAssertFalse(model.canPlay)
    }

    func testNoScreenAtAll() {
        model.settings.hdr = true
        change(to: [])
        XCTAssertFalse(model.hdr)
        XCTAssertFalse(model.command.contains("VICTORY_HDR"))
    }

    /// Both profiles get the same one variable.
    func testBothProfiles() {
        change(to: [xdr])
        model.settings.hdr = true
        for name in ScriptProfile.names {
            model.settings.profile = name
            XCTAssertEqual(model.environment.filter { $0.0.contains("HDR") }.map { $0.1 }, ["1"], name)
        }
    }

    /// A checkout whose game knows no HDR: no switch, and nothing passed.
    func testAnOlderCheckout() throws {
        change(to: [xdr])
        model.settings.hdr = true
        try FileManager.default.removeItem(atPath: base + "/crates/victory-gpu/src/hdr.rs")
        XCTAssertFalse(model.hasHDR)
        XCTAssertFalse(model.command.contains("VICTORY_HDR"))
    }
}
