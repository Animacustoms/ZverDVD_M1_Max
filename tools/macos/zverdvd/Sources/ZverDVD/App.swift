import AppKit
import ZverCore
import SwiftUI

@main
struct ZverDVDApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) var delegate
    @State private var model: LauncherModel

    init() {
        // First of all, before anything asks for a localised text: the menu bar and the file dialog in the
        // app's language (the settings are read the way the model reads them, the update's resets included).
        let snapshot = Snapshot.folder != nil
        Lang.applyToSystemParts(((snapshot ? nil : ZverCore.Settings.load()) ?? ZverCore.Settings()).language)
        _model = State(initialValue: LauncherModel(snapshot: snapshot))
    }

    var body: some Scene {
        Window("ZverDVD", id: "main") {
            MainWithWindows(model: model)
        }
        .windowStyle(.hiddenTitleBar)
        .windowResizability(.contentSize)
        Window(Text(model.t("main.advanced")), id: "advanced") {
            AdvancedWithFlags(model: model)
        }
        .windowResizability(.contentSize)
        Window(Text(model.t("flags.window")), id: "flags") {
            FlagsView(model: model).disabled(model.settings.playNow)
        }
        .defaultSize(width: 1040, height: 780)
        Settings {
            AppSettingsView(model: model)
        }
    }
}

/// The app's settings (⌘,): the interface language, apart from the system's.
struct AppSettingsView: View {
    @Bindable var model: LauncherModel

    var body: some View {
        let t = model.t
        Form {
            Picker(t("settings.language"), selection: $model.settings.language) {
                Text(t("settings.language.system", Self.name(Lang.system()))).tag("system")
                ForEach(Lang.allCases, id: \.rawValue) { Text(Self.name($0)).tag($0.rawValue) }
            }
            Text(t("settings.language.note")).font(.caption).foregroundStyle(.secondary)
            // An app outside the checkout (a downloaded release in /Applications) cannot find the scripts by itself.
            LabeledContent(t("settings.repo")) {
                HStack {
                    Text(model.settings.repoRoot.isEmpty ? "—" : model.settings.repoRoot)
                        .font(.system(.caption, design: .monospaced)).lineLimit(1).truncationMode(.middle)
                    Button(t("paths.choose")) {
                        if let p = model.choose(file: false, start: model.settings.repoRoot) {
                            model.settings.repoRoot = p
                            model.reloadCatalog()
                        }
                    }
                }
            }
            Text(t("settings.repo.note")).font(.caption).foregroundStyle(.secondary)
        }
        .padding(20)
        .frame(width: 460)
    }

    /// Each language by its own name.
    static func name(_ l: Lang) -> String {
        switch l {
        case .ru: "Русский"
        case .ptBR: "Português (Brasil)"
        case .enGB: "English (UK)"
        }
    }
}

struct AdvancedWithFlags: View {
    var model: LauncherModel
    @Environment(\.openWindow) private var openWindow

    var body: some View { AdvancedView(model: model) { openWindow(id: "flags") } }
}

struct MainWithWindows: View {
    var model: LauncherModel
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        MainView(model: model) { openWindow(id: "advanced") }
            .task {
                if let dir = Snapshot.folder { await Snapshot.take(model: model, into: dir) }
            }
    }
}

final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        // Drawing pictures (--snapshot) must not take the keyboard from whoever is at the Mac: what they typed
        // went into the window's first field.
        guard Snapshot.folder == nil else {
            NSApp.setActivationPolicy(.prohibited)
            return
        }
        NSApp.setActivationPolicy(.regular)
        NSApp.activate(ignoringOtherApps: true)
    }

    /// The main window closed: the app ends, whether Advanced or Extra flags is still open or not.
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool { true }
}

/// `--snapshot <folder>`: draws the windows into PNGs there, in each language, and quits. It draws the views
/// offscreen (no screen recording permission needed) and saves no settings.
enum Snapshot {
    static func argument(_ name: String) -> String? {
        let args = CommandLine.arguments
        guard let i = args.firstIndex(of: name), i + 1 < args.count else { return nil }
        return args[i + 1]
    }

    static var folder: String? { argument("--snapshot") }
    /// `--snapshot-exe <path>` fills the exe field for the picture.
    static var exe: String? { argument("--snapshot-exe") }

    @MainActor
    static func take(model: LauncherModel, into dir: String) async {
        if let exe { model.settings.exePath = exe }
        try? FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
        try? await Task.sleep(for: .milliseconds(400))
        // "i just want to play now" first, with its command (compare-play-now.sh); then Max.
        for lang in Lang.allCases {
            model.settings.language = lang.rawValue
            render(MainView(model: model) {}, to: dir + "/main_\(lang.rawValue)_play.png")
            render(FoldersView(model: model), to: dir + "/folders_\(lang.rawValue).png")
        }
        try? (model.command + "\n").write(toFile: dir + "/command-play.txt", atomically: true, encoding: .utf8)
        let states = states(model: model, into: dir)
        model.mode = .max
        // What "Copy the command" gives for the default (Recommended) settings, to check against a dry run.
        try? (model.command + "\n").write(toFile: dir + "/command.txt", atomically: true, encoding: .utf8)
        var written = Lang.allCases.flatMap { ["main_\($0.rawValue)_play", "folders_\($0.rawValue)"] } + states
        for lang in Lang.allCases {
            model.settings.language = lang.rawValue
            let tag = lang.rawValue
            render(MainView(model: model) {}, to: dir + "/main_\(tag).png")
            render(AdvancedView(model: model) {}.frame(width: 1080), to: dir + "/advanced_\(tag).png")
            render(TimeStepHelp(model: model), to: dir + "/time-help_\(tag).png")
            render(FlagsView(model: model).frame(width: 1060, height: 1500), to: dir + "/extra-flags_\(tag).png")
            if let f = model.catalog?.flag("VICTORY_METAL_MESH_PULL") {
                render(FlagInfo(flag: f, model: model), to: dir + "/flag-info_\(tag).png")
            }
            written += ["main_\(tag)", "advanced_\(tag)", "time-help_\(tag)", "extra-flags_\(tag)", "flag-info_\(tag)"]
        }
        // Russian with a decimal comma typed in: the command still gets points.
        model.settings.language = Lang.ru.rawValue
        model.settings.timeStep = "0.1"
        model.settings.console = "series-x"
        model.set("VICTORY_METAL_BUDGET_GB", "14,4")
        render(AdvancedView(model: model) {}.frame(width: 1080), to: dir + "/advanced_ru_step-0.1_series-x.png")
        written.append("advanced_ru_step-0.1_series-x")
        // The second profile chosen, with what Copy the command gives for it.
        var plain = ZverCore.Settings()
        plain.repoRoot = model.settings.repoRoot
        model.settings = plain
        model.mode = .pro
        for lang in Lang.allCases {
            model.settings.language = lang.rawValue
            render(MainView(model: model) {}, to: dir + "/main_\(lang.rawValue)_pro.png")
            written.append("main_\(lang.rawValue)_pro")
        }
        model.settings.language = Lang.ru.rawValue
        model.resolution = "720p"
        render(MainView(model: model) {}, to: dir + "/main_ru_pro_720p.png")
        written.append("main_ru_pro_720p")
        model.resolution = "1080p"
        try? (model.command + "\n").write(toFile: dir + "/command-pro.txt", atomically: true, encoding: .utf8)
        model.settings.profile = ScriptProfile.name
        written += benchmark(model: model, into: dir)
        print("snapshot: wrote \(written.count) pictures to \(dir)")
        NSApp.terminate(nil)
    }

    /// The first mode, in Russian, in the states a person can meet: ready, the game running, a file missing, a run that
    /// ended with an error, HDR turned off, a screen without HDR, a Mac with 24 GB or less; and Advanced as that mode locks it. Made up, all of
    /// it: nothing is started, and the model is as it was afterwards.
    @MainActor
    static func states(model: LauncherModel, into dir: String) -> [String] {
        let (settings, screens, running, lastExit, failed) = (model.settings, model.screens, model.running, model.lastExit, model.failed)
        var written: [String] = []
        func draw(_ name: String, _ view: some View) {
            render(view, to: dir + "/state-\(name)_ru.png")
            written.append("state-\(name)_ru")
        }
        func reset() {
            (model.settings, model.running, model.lastExit, model.failed) = (settings, false, nil, false)
            model.settings.language = Lang.ru.rawValue
            model.settings.playNow = true
            model.settings.playHDR = true
            model.asSmallMac = false
            model.screens = [HDRScreen(frame: CGRect(x: 0, y: 0, width: 1728, height: 1117), potential: 16)]
        }
        reset()
        draw("ready", MainView(model: model) {})
        model.running = true
        draw("running", MainView(model: model) {})
        reset()
        model.settings.exePath = "/no/such/folder/game.exe"
        draw("missing", MainView(model: model) {})
        draw("missing-folders", FoldersView(model: model))
        reset()
        (model.lastExit, model.failed) = (model.t("run.exit", 1), true)
        draw("failed", MainView(model: model) {})
        reset()
        model.settings.playHDR = false
        draw("hdr-off", MainView(model: model) {})
        reset()
        model.screens = [HDRScreen(frame: CGRect(x: 0, y: 0, width: 1920, height: 1080), potential: 1)]
        draw("no-hdr-screen", MainView(model: model) {})
        reset()
        model.asSmallMac = true
        draw("small-mac", MainView(model: model) {})
        reset()
        draw("advanced-locked", AdvancedView(model: model) {}.frame(width: 1080))
        model.asSmallMac = nil
        (model.settings, model.screens, model.running, model.lastExit, model.failed) = (settings, screens, running, lastExit, failed)
        return written
    }

    /// The performance test's screens. `--snapshot-bench <log>`: the numbers are those of this finished run's log;
    /// without it the two screens with numbers are not drawn.
    @MainActor
    static func benchmark(model: LauncherModel, into dir: String) -> [String] {
        let run = model.benchmark
        model.settings.profile = ScriptProfile.name
        let ready = BenchmarkRun.Ready(plan: .init(bytes: 3_400_000, clones: true, free: 100 << 30), save: Date(timeIntervalSince1970: 1_797_908_279))
        var log = BenchmarkLog()
        if let file = argument("--snapshot-bench"), let data = FileManager.default.contents(atPath: file) {
            for line in data.split(separator: 0x0a) { log.read(String(decoding: line, as: UTF8.self)) }
        }
        var written: [String] = []
        for lang in Lang.allCases {
            model.settings.language = lang.rawValue
            func draw(_ name: String) {
                render(BenchmarkView(run: run), to: dir + "/bench-\(name)_\(lang.rawValue).png")
                written.append("bench-\(name)_\(lang.rawValue)")
            }
            run.pretend(.before, ready: ready)
            draw("before")
            run.pretend(.before, ready: .init(blocked: model.t("bench.blocked.no_save")))
            draw("no-save")
            run.pretend(.running(model.t("bench.now.running", 64, 150)), ready: ready)
            draw("running")
            run.show(.failure(.notStarted))
            draw("not-started")
            guard var r = log.result else { continue }
            run.show(.success(r))
            draw("after")
            r.firstRun = true
            run.show(.success(r))
            draw("first-run")
            try? BenchmarkReport.text(r, mac: run.macInfo, profile: "Max", version: run.version, own: 0, model.t)
                .write(toFile: dir + "/bench-text_\(lang.rawValue).txt", atomically: true, encoding: .utf8)
        }
        return written
    }

    @MainActor
    static func render<V: View>(_ view: V, to path: String) {
        let host = NSHostingView(rootView: view.background(Color(nsColor: .windowBackgroundColor)))
        let size = host.fittingSize
        host.frame = NSRect(origin: .zero, size: size)
        let window = NSWindow(contentRect: host.frame, styleMask: [.borderless], backing: .buffered, defer: false)
        window.contentView = host
        host.layoutSubtreeIfNeeded()
        host.display()
        guard let rep = host.bitmapImageRepForCachingDisplay(in: host.bounds) else { return }
        host.cacheDisplay(in: host.bounds, to: rep)
        if let png = rep.representation(using: .png, properties: [:]) {
            try? png.write(to: URL(fileURLWithPath: path))
        }
    }
}
