import AppKit
import XCTest
import ZverCore
@testable import ZverDVD

/// The HDR switch's side of the model (the window does not offer it now: `offersHDR`), with made-up screens and a
/// made-up checkout.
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
        model.offersHDR = true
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

    /// As the app is now: a choice saved by a build that had the switch does not reach the game; one typed by hand does.
    func testNotOfferedNow() {
        XCTAssertFalse(LauncherModel(snapshot: true).offersHDR)
        model.offersHDR = false
        change(to: [xdr])
        let plain = model.command
        model.settings.hdr = true
        XCTAssertFalse(model.hasHDR)
        XCTAssertEqual(model.command, plain)
        XCTAssertFalse(plain.contains("VICTORY_HDR"))
        model.settings.flags["VICTORY_HDR"] = "1"
        XCTAssertTrue(model.command.contains("VICTORY_HDR=1 "))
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
