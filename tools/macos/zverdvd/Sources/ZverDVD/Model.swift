import AppKit
import ZverCore
import Foundation
import Observation
import UniformTypeIdentifiers

struct Check: Identifiable {
    var id: String { name }
    var name: String
    var ok: Bool
    var detail: String
    /// A failed check that does not stop the run.
    var warning: Bool = false
}

struct Warning: Identifiable, Hashable {
    var id: String { message }
    var message: String
    var info: Bool = false
}

@Observable
final class LauncherModel {
    var settings: Settings { didSet { if !snapshotMode, settings != oldValue { settings.save() } } }
    let mac = MacInfo.collect()
    var catalog: Catalog?
    var catalogURL: URL?
    var catalogError: String?
    /// The profiles of the checkout by name, from the lists the launch script reads too
    /// (tools/macos/profile-zverdvd.txt and profile-zverdvd_eco.txt).
    var scripts: [String: ScriptProfile] = [:]
    /// The profile a run gets: the one chosen, or zverdvd where the checkout has no zverdvd_eco (the window shows
    /// this one, so what is shown is what runs).
    var profile: String {
        if settings.playNow { return playBase.profile }
        return settings.profile == ScriptProfile.ecoName && hasEco ? ScriptProfile.ecoName : ScriptProfile.name
    }
    /// The mode shown and run. Choosing one changes nothing of what is set in another.
    var mode: PlayMode {
        get { settings.playNow ? .play : (isEco ? .pro : .max) }
        set {
            settings.playNow = newValue == .play
            if newValue != .play { settings.profile = newValue.profile }
        }
    }
    /// The list of "i just want to play now" (`PlayNow.listPath`); nil: none was found.
    var playList: [String: String]?
    /// Whose profile that mode has on this Mac (`PlayNow.onSmallMacs`), and what it passes over it; nil: it cannot start.
    var playBase: PlayMode { hasEco && asSmallMac == true ? .pro : asSmallMac == false ? .max : PlayNow.base(memory: mac.memoryBytes, hasEco: hasEco) }
    var playSet: [String: String]? { PlayNow.set(base: playBase, list: playList) }
    /// For the pictures and the tests: as on a Mac with little memory, or with much; nil: as on this one.
    var asSmallMac: Bool?
    var hasEco: Bool { scripts[ScriptProfile.ecoName] != nil }
    var isEco: Bool { profile == ScriptProfile.ecoName }
    var script: ScriptProfile? { scripts[profile] }
    /// The Mac's screens as they are now: looked at again whenever one is connected, taken away or changed, and before
    /// a run.
    var screens: [HDRScreen] = []
    @ObservationIgnored var lookAtScreens: () -> [HDRScreen] = {
        NSScreen.screens.map { HDRScreen(frame: $0.frame, potential: $0.maximumPotentialExtendedDynamicRangeColorComponentValue) }
    }
    @ObservationIgnored private var screensChanged: NSObjectProtocol?
    var running = false
    var output: [String] = []
    @ObservationIgnored private(set) lazy var benchmark = BenchmarkRun(model: self)
    var lastExit: String?
    /// The last run ended with an error (its words are `lastExit`).
    var failed = false
    /// Whether the main window can be seen: the stars and the music stand still while it cannot, and while the game runs.
    var windowSeen = true
    var idles: Bool { windowSeen && !running }
    var playsMusic: Bool { settings.music && idles && !snapshotMode }
    @ObservationIgnored let music = Music()
    var snapshotMode = false

    @ObservationIgnored private var process: Process?
    @ObservationIgnored private var stopping = false
    @ObservationIgnored private var pending = ""
    @ObservationIgnored private var locs: [Lang: Loc] = [:]

    static let modes = ["1280x720", "1664x936", "1920x1080", "2560x1440", "3840x2160"]
    /// Sizes of the modes' 16:9 shape offered for the render size (each checked against the output below).
    static let renderSizes = ["960x540", "1024x576", "1152x648", "1280x720", "1440x810", "1600x900", "1664x936",
                              "1920x1080", "2240x1260", "2560x1440", "2880x1620", "3200x1800", "3840x2160"]

    init(snapshot: Bool = false) {
        snapshotMode = snapshot
        // (Pictures are of the defaults, unless settings were named for them.)
        settings = (snapshot && !Settings.areNamed ? nil : Settings.load()) ?? Settings()
        // A saved folder that is not a checkout of the one profile (an older checkout, a place that is gone) is
        // dropped, so that the folder is found or asked for anew instead of failing at Play.
        if !snapshot, !settings.repoRoot.isEmpty, !ScriptProfile.isCheckout(settings.repoRoot) { settings.repoRoot = "" }
        if settings.repoRoot.isEmpty, let found = LauncherModel.findRepo() { settings.repoRoot = found }
        reloadCatalog()
        screens = lookAtScreens()
        screensChanged = NotificationCenter.default.addObserver(forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main) { [weak self] _ in
            guard let self else { return }
            self.screens = self.lookAtScreens()
        }
        if Settings.load() == nil || snapshot, let catalog, settings.flags.isEmpty {
            apply(preset: "recommended", catalog: catalog)
        }
    }

    // MARK: - Language

    /// The interface language: the app's own setting (English unless another is chosen; "system" follows the
    /// system where it is one of the three, else en-GB).
    var lang: Lang { Lang.resolve(settings.language) }

    /// The strings of the interface language (the compiled Localizable.xcstrings in the app's Resources).
    var t: Loc {
        let l = lang
        if let loc = locs[l] { return loc }
        let loc = Loc(l, resources: LauncherModel.stringsFolder)
        locs[l] = loc
        return loc
    }

    /// Where the <lang>.lproj folders are: the app's Resources, else those of a build next to the sources.
    static var stringsFolder: URL? {
        if let r = Bundle.main.resourceURL, FileManager.default.fileExists(atPath: r.appendingPathComponent("en-GB.lproj").path) {
            return r
        }
        if let repo = findRepo() {
            let built = URL(fileURLWithPath: repo).appendingPathComponent("tools/macos/zverdvd/build/ZverDVD.app/Contents/Resources")
            if FileManager.default.fileExists(atPath: built.appendingPathComponent("en-GB.lproj").path) { return built }
        }
        return nil
    }

    // MARK: - Repository and files

    /// The checkout the app was built in: up from the app bundle (or the binary) to tools/macos/forjavi-play.sh.
    static func findRepo() -> String? {
        var url = Bundle.main.bundleURL
        for _ in 0..<8 {
            url = url.deletingLastPathComponent()
            if FileManager.default.fileExists(atPath: url.appendingPathComponent("tools/macos/forjavi-play.sh").path) {
                return url.path
            }
        }
        return nil
    }

    var repo: String { settings.repoRoot }
    func inRepo(_ rel: String) -> String { (repo as NSString).appendingPathComponent(rel) }
    /// The Wine prefix a run uses: the one chosen under Advanced, else target/wineprefix-play of the repository.
    var prefix: String { EnvBuilder.prefix(of: settings, repo: repo) }
    /// Whether it is there already (else Wine makes a new, empty one at the first run).
    var prefixExists: Bool { FileManager.default.fileExists(atPath: (prefix as NSString).appendingPathComponent("drive_c")) }
    var scriptPath: String { inRepo("tools/macos/forjavi-play.sh") }
    var logFolder: String { settings.logDir.isEmpty ? inRepo("runs") : settings.logDir }

    var wine: String? {
        let own = inRepo("target/wine-cx/bin/wine")
        return FileManager.default.isExecutableFile(atPath: own) ? own : nil
    }

    /// Where the game keeps saves and caches when the fields are empty: %LOCALAPPDATA%\victory in the prefix.
    var defaultLocalAppData: String {
        let users = (prefix as NSString).appendingPathComponent("drive_c/users")
        let names = (try? FileManager.default.contentsOfDirectory(atPath: users))?.filter { $0 != "Public" && !$0.hasPrefix(".") } ?? []
        let user = names.contains("crossover") ? "crossover" : (names.first ?? "crossover")
        return (users as NSString).appendingPathComponent("\(user)/AppData/Local/victory")
    }

    /// The data folder a run would use: the one chosen, else the game's own in the launcher's prefix.
    var dataFolder: String {
        settings.dataDir.isEmpty ? (defaultLocalAppData as NSString).appendingPathComponent("data") : settings.dataDir
    }

    /// The save files in it (nil: no saves folder there).
    var saves: Int? { DataFolder.saves(in: dataFolder) }

    func reloadCatalog() {
        scripts = [:]
        playList = PlayNow.load(root: repo, bundled: Bundle.main.url(forResource: "play-now", withExtension: "txt"))
        if !repo.isEmpty {
            for name in ScriptProfile.names { scripts[name] = ScriptProfile.load(name, root: repo) }
        }
        let candidates = [repo.isEmpty ? nil : inRepo("tools/macos/zverdvd/flags.json"),
                          Bundle.main.url(forResource: "flags", withExtension: "json")?.path].compactMap { $0 }
        for path in candidates where FileManager.default.fileExists(atPath: path) {
            do {
                catalog = try Catalog.load(from: URL(fileURLWithPath: path))
                catalogURL = URL(fileURLWithPath: path)
                catalogError = nil
                return
            } catch {
                catalogError = "\(path): \(error)"
            }
        }
        if catalogError == nil { catalogError = "flags.json?" }
    }

    // MARK: - Switch values

    /// What the launch script sets by itself on this Mac when nothing is set from outside: the profile's list
    /// and the script's rules (empty without a repository). What Advanced shows; a test compares it with a dry
    /// run of the script.
    var scriptValues: [String: String] {
        if settings.playNow {
            return script?.environment(memory: ProcessInfo.processInfo.physicalMemory, output: playSet?["VICTORY_OUTPUT"]) ?? [:]
        }
        return script?.environment(memory: ProcessInfo.processInfo.physicalMemory, console: settings.console,
                                   output: settings.output.isEmpty ? nil : settings.output) ?? [:]
    }

    func profileSetsIt(_ f: Catalog.Flag) -> Bool {
        if script != nil { return scriptValues[f.name] != nil }
        // (Without a repository the catalogue's own record of the list stands in.)
        return f.scriptDefault != nil
    }

    /// The value the scripts give a switch the launcher leaves alone (nil: not set at all).
    func scriptValue(_ f: Catalog.Flag) -> String? {
        if let v = scriptValues[f.name] { return v }
        guard profileSetsIt(f), let v = f.scriptDefault else { return nil }
        if f.name == "VICTORY_METAL_BUDGET_GB" { return EnvBuilder.scriptBudget(memoryBytes: mac.memoryBytes) }
        return v
    }

    /// The value the run gets: the launcher's, else the scripts', else the parent switch's, else none.
    func effective(_ name: String) -> String? {
        if let v = settings.flags[name] { return v }
        guard let f = catalog?.flag(name) else { return nil }
        if let s = scriptValue(f) { return s }
        if let parent = f.inherits, isActive(parent) { return f.on ?? "1" }
        return nil
    }

    /// The value as the program reads it, with the program's own default for none.
    func programValue(_ name: String) -> String {
        if let v = effective(name) { return v }
        return catalog?.flag(name)?.defaultValue ?? ""
    }

    func isActive(_ name: String) -> Bool {
        guard let f = catalog?.flag(name) else { return false }
        guard let v = effective(name) else { return !f.defaultValue.isEmpty && f.defaultValue != "0" && f.type == "bool" }
        if f.offIsNull { return true }
        if let off = f.off, v == off { return false }
        return !v.isEmpty && v != "0"
    }

    /// Sets a switch; a number is kept as the environment takes it (a point, whatever was typed).
    func set(_ name: String, _ value: String?) {
        guard let value else { settings.flags.removeValue(forKey: name); return }
        let numeric = catalog?.flag(name)?.isNumeric ?? false
        settings.flags[name] = numeric ? EnvNumber.normalize(value) : value
    }

    /// Turns a switch on or off: off is "0" (or its off value) where the scripts set it, else not setting it.
    func toggle(_ f: Catalog.Flag, on: Bool) {
        if on {
            set(f.name, f.on ?? "1")
            return
        }
        if f.offIsNull {
            set(f.name, nil)
        } else if profileSetsIt(f) || (f.inherits.map(isActive) ?? false) || f.defaultValue == (f.on ?? "1") {
            set(f.name, f.off ?? "0")
        } else {
            set(f.name, nil)
        }
    }

    /// A group with a master: the master and its members that are not empty or dead, on or off together.
    func toggle(group: Catalog.Group, on: Bool) {
        guard let catalog else { return }
        for f in catalog.flags where f.group == group.id && !["empty", "dead"].contains(f.status) && f.inherits == nil {
            toggle(f, on: on)
        }
    }

    // MARK: - Presets

    func apply(preset id: String, catalog: Catalog? = nil) {
        guard let catalog = catalog ?? self.catalog else { return }
        settings.preset = id
        if id == "custom" { return }
        let r = catalog.resolved(id)
        settings.flags = r.values
        if let o = r.graphics["VICTORY_OUTPUT"] { settings.output = o }
        if let u = r.graphics["VICTORY_UI_SIZE"] { settings.uiSize = u }
        if let m = r.graphics["VICTORY_METAL_TEX_MIP_DROP"] { settings.mipDrop = m }
        if !settings.renderSize.isEmpty, !renderOptions.contains(settings.renderSize) { settings.renderSize = "" }
    }

    /// The preset the current values are, or "custom".
    var currentPreset: String {
        guard let catalog else { return "custom" }
        for p in catalog.presets where p.id != "custom" {
            let r = catalog.resolved(p.id)
            if r.values == settings.flags,
               (r.graphics["VICTORY_OUTPUT"] ?? settings.output) == settings.output,
               (r.graphics["VICTORY_UI_SIZE"] ?? settings.uiSize) == settings.uiSize,
               (r.graphics["VICTORY_METAL_TEX_MIP_DROP"] ?? settings.mipDrop) == settings.mipDrop {
                if settings.preset == p.id { return p.id }
                if catalog.resolved(settings.preset).values == r.values, settings.preset != "custom" { return settings.preset }
                return p.id
            }
        }
        return "custom"
    }

    // MARK: - Graphics

    /// The output the run gets (the scripts' when the field is empty).
    var effectiveOutput: String {
        if !settings.output.isEmpty { return settings.output }
        return scriptOutput
    }

    /// The output the profile gives (1920x1080 where the list is not at hand).
    var scriptOutput: String { scriptValues["VICTORY_OUTPUT"] ?? "1920x1080" }
    var scriptMipDrop: String { scriptValues["VICTORY_METAL_TEX_MIP_DROP"] ?? "0" }

    /// The main screen's size switch. Both sizes are always passed. "1080p": the output and the interface's
    /// layout are 1920x1080, as the profile's list has them. "720p": the output and the interface's layout are both 1280x720, the only
    /// two switches of the set that name a size (the render size follows the output by the title's 2/3; the
    /// textures' and the memory's switches do not go by it). "other": a size set in Advanced.
    var resolution: String {
        get {
            let sizes = [settings.output, settings.uiSize].map { $0.isEmpty ? EnvBuilder.defaultSize : $0 }
            if sizes == ["1920x1080", "1920x1080"] { return "1080p" }
            if sizes == ["1280x720", "1280x720"] { return "720p" }
            return "other"
        }
        set {
            switch newValue {
            case "720p": settings.output = "1280x720"; settings.uiSize = "1280x720"
            case "1080p": settings.output = "1920x1080"; settings.uiSize = "1920x1080"
            default: break
            }
            if !settings.renderSize.isEmpty, !renderOptions.contains(settings.renderSize) { settings.renderSize = "" }
        }
    }

    /// The render size zverdvd_eco gives for the output chosen (its VICTORY_FFX_SCALE of each side), to be seen.
    var ecoRender: String? {
        guard isEco, let share = scriptValues["VICTORY_FFX_SCALE"], let output = Self.size(effectiveOutput),
              let (w, h) = ScriptProfile.render(output: output, share: share) else { return nil }
        return "\(w)x\(h)"
    }

    static func size(_ s: String) -> (Int, Int)? {
        let parts = s.lowercased().split(separator: "x")
        guard parts.count == 2, let w = Int(parts[0]), let h = Int(parts[1]) else { return nil }
        return (w, h)
    }

    /// The sizes VICTORY_RENDER_SIZE takes for the output: the output's shape exactly, 0.5 to 2.0 of it, at most
    /// 3840x2160 (resolution.rs parse_render_size, with its f32 truncation).
    var renderOptions: [String] {
        guard let (ow, oh) = Self.size(effectiveOutput) else { return [] }
        return Self.renderSizes.filter { spec in
            guard let (w, h) = Self.size(spec), w <= 3840, h <= 2160 else { return false }
            let first: Float = Float(w) / Float(ow)
            let candidates: [Float] = [first, first.nextUp]
            return candidates.contains { (s: Float) -> Bool in
                Self.renders(ow, oh, s, w, h)
            }
        }
    }

    private static func renders(_ ow: Int, _ oh: Int, _ s: Float, _ w: Int, _ h: Int) -> Bool {
        guard s >= 0.5, s <= 2.0 else { return false }
        let rw: Float = Float(ow) * s
        let rh: Float = Float(oh) * s
        return Int(rw) == w && Int(rh) == h
    }

    // MARK: - Environment and command

    /// The variables the launcher gives the script, sorted, as the terminal runs set them.
    var environment: [(String, String)] {
        if settings.playNow {
            return PlayNow.environment(settings, list: playSet ?? [:], prefix: prefix, hdrScreen: hasHDR && hdrScreen)
        }
        return EnvBuilder.build(settings, prefix: prefix, numeric: catalog?.numericNames ?? [],
                                renderSizeOK: renderOptions.contains(settings.renderSize), hdrScreen: hasHDR && hdrScreen,
                                frameGeneration: PlayNow.frameGeneration(playList))
    }

    /// Whether the checkout's game knows HDR at all (an older one would take no notice of the switch).
    var hasHDR: Bool { !repo.isEmpty && FileManager.default.fileExists(atPath: inRepo("crates/victory-gpu/src/hdr.rs")) }

    /// Whether the screen the game opens on is an HDR one.
    var hdrScreen: Bool {
        // (Only what the launcher passes: a VICTORY_ variable of its own environment does not reach the game.)
        let secondary = settings.playNow ? playSet?["VICTORY_WINDOW_SECONDARY"] : settings.flags["VICTORY_WINDOW_SECONDARY"]
        return HDRScreen.ofTheGame(screens, secondary: secondary)?.isHDR ?? false
    }

    /// The switch as shown: off where the screen is no HDR one, whatever was chosen; the choice stays.
    var hdr: Bool {
        get { hdrScreen && (settings.playNow ? settings.playHDR : settings.hdr) }
        set {
            guard hdrScreen else { return }
            if settings.playNow { settings.playHDR = newValue } else { settings.hdr = newValue }
        }
    }

    /// The switch for generated frames as shown: in the first mode the list's; else the one chosen, or a value set by
    /// hand among the flags, which wins.
    var frameGen: Bool {
        get {
            let of = settings.playNow ? playSet?["VICTORY_FRAMEGEN"] : settings.flags["VICTORY_FRAMEGEN"]
            if settings.playNow || of != nil { return !["", "0"].contains(of ?? "") }
            return settings.frameGen
        }
        set {
            guard !settings.playNow else { return }
            settings.flags.removeValue(forKey: "VICTORY_FRAMEGEN")
            settings.frameGen = newValue
        }
    }

    /// The sizes the main screen shows, those of the run.
    var shownOutput: String {
        settings.playNow ? playSet?["VICTORY_OUTPUT"] ?? "?" : settings.flags["VICTORY_OUTPUT"] ?? effectiveOutput
    }
    var shownRender: String {
        if settings.playNow { return PlayNow.render(output: shownOutput, scale: playSet?["VICTORY_FFX_SCALE"] ?? scriptValues["VICTORY_FFX_SCALE"]) ?? "?" }
        if !settings.renderSize.isEmpty, renderOptions.contains(settings.renderSize) { return settings.renderSize }
        return PlayNow.render(output: shownOutput, scale: settings.flags["VICTORY_FFX_SCALE"] ?? scriptValues["VICTORY_FFX_SCALE"]) ?? "?"
    }
    /// The output and the interface's layout, always together from the main screen.
    func choose(output: String) {
        settings.flags.removeValue(forKey: "VICTORY_OUTPUT")
        settings.flags.removeValue(forKey: "VICTORY_UI_SIZE")
        (settings.output, settings.uiSize) = (output, output)
        if !settings.renderSize.isEmpty, !renderOptions.contains(settings.renderSize) { settings.renderSize = "" }
    }

    var serial: String { PlayNow.serial(mode, output: shownOutput, frameGeneration: frameGen, hdr: hdr) }

    var exeWine: String { settings.exePath.isEmpty ? "" : Wine.path(settings.exePath, prefix: prefix) }

    /// The command for a terminal in the repository root, in the form the A/B runs are started with.
    var command: String {
        EnvBuilder.command(environment, profile: profile, exe: exeWine.isEmpty ? t("command.exe_placeholder") : exeWine)
    }

    // MARK: - Checks

    var checks: [Check] {
        let fm = FileManager.default
        var out: [Check] = []
        let repoOK = !repo.isEmpty && fm.fileExists(atPath: scriptPath)
        out.append(Check(name: t("check.repo"), ok: repoOK, detail: repoOK ? repo : t("check.repo.missing")))
        guard repoOK else { return out }
        out.append(Check(name: "Wine", ok: wine != nil,
                         detail: wine != nil ? "target/wine-cx/bin/wine" : t("check.wine.missing")))
        let msc = "target/wine-cx/lib/external/D3DMetal.framework/Versions/A/Resources/libmetalirconverter.dylib"
        let mscOK = fm.fileExists(atPath: inRepo(msc))
        out.append(Check(name: "Metal Shader Converter", ok: mscOK, detail: mscOK ? "libmetalirconverter.dylib" : t("check.msc.missing", msc)))
        let dll = "target/metal-forja/x86_64-windows/victory_metal.dll"
        let so = "target/metal-forja/x86_64-unix/victory_metal.so"
        let bridgeOK = fm.fileExists(atPath: inRepo(dll)) && fm.fileExists(atPath: inRepo(so))
        out.append(Check(name: "victory_metal.dll", ok: bridgeOK,
                         detail: bridgeOK ? t("check.built", modified(inRepo(dll))) : t("check.bridge.missing", dll, so)))
        let vexe = "target/x86_64-pc-windows-gnullvm/release/victory.exe"
        let vexeOK = fm.fileExists(atPath: inRepo(vexe))
        out.append(Check(name: "victory.exe", ok: vexeOK, detail: vexeOK ? t("check.built", modified(inRepo(vexe))) : t("check.missing_file", vexe)))
        if settings.playNow, playSet == nil {
            out.append(Check(name: PlayMode.play.title, ok: false, detail: t("check.missing_file", PlayNow.listPath)))
        }
        if settings.exePath.isEmpty {
            out.append(Check(name: t("check.exe"), ok: false, detail: t("check.exe.none")))
        } else {
            let ok = fm.fileExists(atPath: settings.exePath)
            out.append(Check(name: t("check.exe"), ok: ok, detail: ok ? exeWine : t("check.missing_file", settings.exePath)))
        }
        for (label, path) in [(t("check.data_dir"), settings.dataDir), (t("check.cache_dir"), settings.cacheDir)] where !path.isEmpty {
            var dir: ObjCBool = false
            let ok = fm.fileExists(atPath: path, isDirectory: &dir) && dir.boolValue
            out.append(Check(name: label, ok: ok, detail: ok ? Wine.path(path, prefix: prefix) : t("check.missing_dir", path)))
        }
        if !running, let others = otherRun() {
            out.append(Check(name: t("check.previous"), ok: false, detail: t("check.previous.alive", others), warning: true))
        }
        return out
    }

    var blockers: [Check] { checks.filter { !$0.ok && !$0.warning } }
    var canPlay: Bool { !running && blockers.isEmpty }

    private func modified(_ path: String) -> String {
        guard let d = (try? FileManager.default.attributesOfItem(atPath: path))?[.modificationDate] as? Date else { return "?" }
        let f = DateFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        f.dateFormat = "yyyy-MM-dd HH:mm"
        return f.string(from: d)
    }

    /// The pids of a victory.exe run or Wine server still alive (as forjavi-play.sh looks for them).
    func otherRun() -> String? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/pgrep")
        p.arguments = ["-f", #"victory\.exe run |wine-cx/.*bin/wineserver|wine-app-[0-9]+/bin/wineserver|/target/[^/]*\.app/.*bin/wineserver"#]
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = FileHandle.nullDevice
        guard (try? p.run()) != nil else { return nil }
        p.waitUntilExit()
        let s = String(decoding: pipe.fileHandleForReading.readDataToEndOfFile(), as: UTF8.self)
            .split(separator: "\n").joined(separator: " ")
        return s.isEmpty ? nil : s
    }

    // MARK: - Warnings

    var warnings: [Warning] {
        guard let catalog, !settings.playNow else { return [] }
        var out: [Warning] = []
        let byHand = Set(settings.flags.filter { !$0.value.isEmpty }.keys)
        for rule in catalog.rules where rule.concerns(setByHand: byHand) && rule.when.allSatisfy(holds) {
            out.append(Warning(message: rule.message(lang), info: rule.level == "info"))
        }
        for f in catalog.flags where isActive(f.name) && !["dead", "empty"].contains(f.status) {
            for r in f.requires {
                if let wv = r.whenValue, effective(f.name) != wv { continue }
                let v = programValue(r.flag)
                let ok = r.isValue.map { v == $0 } ?? r.notValue.map { v != $0 } ?? true
                if !ok {
                    let need = r.isValue.map { "=\($0)" } ?? r.notValue.map { " ≠ \($0)" } ?? ""
                    let short = catalog.flag(r.flag)?.shortName ?? r.flag
                    out.append(Warning(message: t("warning.requires", f.shortName, short + need, r.why(lang))))
                }
            }
        }
        if !settings.cacheDir.isEmpty { out.append(Warning(message: t("warning.cache_dir"))) }
        if settings.console == "series-x" { out.append(Warning(message: t("warning.series_x"), info: true)) }
        return out
    }

    private func holds(_ c: Catalog.Condition) -> Bool {
        if let any = c.anyActive { return any.contains(where: isActive) }
        guard let name = c.flag else { return true }
        let v = programValue(name)
        if let isV = c.isValue { return v == isV }
        if let notV = c.notValue { return v != notV }
        return true
    }

    // MARK: - Run

    func play() {
        guard canPlay else { return }
        screens = lookAtScreens()
        start(environment, shown: command)
    }

    /// Starts the launch script with these variables. `done`: its exit code, when it has ended.
    func start(_ variables: [(String, String)], shown: String, done: ((Int) -> Void)? = nil) {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/bin/sh")
        p.arguments = [scriptPath, profile, exeWine]
        p.currentDirectoryURL = URL(fileURLWithPath: repo)
        var env = ProcessInfo.processInfo.environment.filter { !$0.key.hasPrefix("VICTORY_") && !$0.key.hasPrefix("FORJA_") }
        env["PATH"] = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
        for (k, v) in variables { env[k] = v }
        // Always the prefix the window shows: a WINEPREFIX of the launcher's own environment (the app started
        // from a terminal) would else reach the scripts while the window showed another prefix's saves.
        env["WINEPREFIX"] = prefix
        p.environment = env
        let pipe = Pipe()
        p.standardOutput = pipe
        p.standardError = pipe
        output = ["$ " + shown]
        (lastExit, failed) = (nil, false)
        pipe.fileHandleForReading.readabilityHandler = { [weak self] h in
            let data = h.availableData
            guard !data.isEmpty else { return }
            let text = String(decoding: data, as: UTF8.self)
            DispatchQueue.main.async { self?.append(text) }
        }
        p.terminationHandler = { [weak self] proc in
            DispatchQueue.main.async {
                pipe.fileHandleForReading.readabilityHandler = nil
                guard let self else { return }
                self.running = false
                self.process = nil
                self.lastExit = self.t("run.exit", Int(proc.terminationStatus))
                self.failed = proc.terminationStatus != 0 && !self.stopping
                self.stopping = false
                self.append("\n[exit \(proc.terminationStatus)]\n")
                done?(Int(proc.terminationStatus))
            }
        }
        do {
            try p.run()
            process = p
            running = true
        } catch {
            output.append(t("run.failed", "\(error)"))
            (lastExit, failed) = (t("run.failed", "\(error)"), true)
            done?(-1)
        }
    }

    private func append(_ text: String) {
        pending += text
        var lines = pending.components(separatedBy: "\n")
        pending = lines.removeLast()
        output.append(contentsOf: lines)
        if output.count > 400 { output.removeFirst(output.count - 400) }
    }

    /// Stops the run: tells the prefix's Wine server to end (that ends victory.exe and the game), then the script.
    /// Only a run of this window's own: with none going on there is nothing here to stop.
    func stop() {
        guard let process, process.isRunning else { return }
        stopping = true
        let server = inRepo("target/wine-cx/bin/wineserver")
        if FileManager.default.isExecutableFile(atPath: server) {
            let k = Process()
            k.executableURL = URL(fileURLWithPath: server)
            k.arguments = ["-k"]
            var env = ProcessInfo.processInfo.environment
            env["WINEPREFIX"] = prefix
            k.environment = env
            try? k.run()
        }
        process.terminate()
        append("\n[wineserver -k: \(prefix)]\n")
    }

    func openLogs() {
        try? FileManager.default.createDirectory(atPath: logFolder, withIntermediateDirectories: true)
        NSWorkspace.shared.open(URL(fileURLWithPath: logFolder))
    }

    func copyCommand() {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(command, forType: .string)
    }

    func choose(file: Bool, start: String, types: [String] = []) -> String? {
        let panel = NSOpenPanel()
        panel.canChooseFiles = file
        panel.canChooseDirectories = !file
        panel.allowsMultipleSelection = false
        panel.canCreateDirectories = !file
        if !start.isEmpty { panel.directoryURL = URL(fileURLWithPath: start).deletingLastPathComponent() }
        if file, !types.isEmpty { panel.allowedContentTypes = types.compactMap { .init(filenameExtension: $0) } }
        return panel.runModal() == .OK ? panel.url?.path : nil
    }
}
