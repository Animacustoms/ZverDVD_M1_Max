import AppKit
import Foundation
import Observation
import ZverCore

/// One benchmark from the window: the copy of the data folder, the run on it, the watch over it, the result.
@Observable
final class BenchmarkRun {
    enum Phase {
        case before
        case running(String)
        case finished(BenchmarkResult)
        case failed(title: String, why: String, needsSave: Bool)
    }

    /// Why the test cannot be started now, and what it would copy.
    struct Ready {
        var blocked: String?
        var plan: BenchmarkCopy.Plan?
        var save: Date?
    }

    private(set) var phase = Phase.before
    private(set) var ready = Ready()

    @ObservationIgnored private unowned let model: LauncherModel
    @ObservationIgnored private var log = BenchmarkLog()
    @ObservationIgnored private var watch = BenchmarkWatch(started: 0)
    @ObservationIgnored private var closed: BenchmarkFailure?
    @ObservationIgnored private var copy: String?
    @ObservationIgnored private var file: FileHandle?
    @ObservationIgnored private var rest = Data()
    @ObservationIgnored private var timer: Timer?
    @ObservationIgnored private var awake: NSObjectProtocol?
    @ObservationIgnored private var quitting: NSObjectProtocol?

    /// The launcher's folder for copies, the clock and the look for a running game: the tests put their own.
    @ObservationIgnored var root = BenchmarkCopy.root
    @ObservationIgnored var clock: () -> Double = { ProcessInfo.processInfo.systemUptime }
    @ObservationIgnored lazy var gameRuns: () -> Bool = { [unowned model] in model.otherRun() != nil }

    init(model: LauncherModel) { self.model = model }

    var isRunning: Bool { if case .running = phase { true } else { false } }

    /// Looks whether the test can start; makes nothing.
    func look() {
        guard !isRunning else { return }
        let t = model.t
        var r = Ready()
        r.save = BenchmarkCopy.newestSave(in: model.dataFolder)
        if let c = model.blockers.first {
            r.blocked = t("run.blocked", c.name, c.detail)
        } else if r.save == nil {
            r.blocked = t("bench.blocked.no_save")
        } else {
            do {
                let plan = try BenchmarkCopy.plan(source: model.dataFolder, root: root)
                r.plan = plan
                if !plan.fits { r.blocked = t("bench.blocked.space", Self.size(plan.needed, t), Self.size(plan.free, t)) }
            } catch BenchmarkCopy.Problem.link(let where_) {
                r.blocked = t("bench.blocked.link", where_)
            } catch BenchmarkCopy.Problem.failed(let why) {
                r.blocked = t("bench.blocked.folder", why)
            } catch {
                r.blocked = t("bench.blocked.folder", "")
            }
            if r.blocked == nil, model.running || gameRuns() { r.blocked = t("bench.blocked.game") }
        }
        ready = r
    }

    func start() {
        look()
        guard !isRunning, ready.blocked == nil, let plan = ready.plan else { return }
        let t = model.t
        phase = .running(t("bench.now.starting"))
        (log, closed, file, rest) = (BenchmarkLog(), nil, nil, Data())
        let (source, root) = (model.dataFolder, root)
        // (No game runs, as just looked: what an earlier test left can go.)
        DispatchQueue.global(qos: .userInitiated).async { [weak self] in
            BenchmarkCopy.leftovers(root: root).forEach { BenchmarkCopy.remove($0, root: root) }
            let made = Result { try BenchmarkCopy.make(source: source, root: root, plan: plan) }
            DispatchQueue.main.async { self?.run(on: made) }
        }
    }

    private func run(on made: Result<String, Error>) {
        let t = model.t
        switch made {
        case .failure(let e):
            var why = "\(e)"
            if case BenchmarkCopy.Problem.failed(let w) = e { why = w }
            phase = .failed(title: t("bench.did_not_start"), why: t("bench.blocked.folder", why), needsSave: false)
        case .success(let path):
            copy = path
            // (Closed meanwhile by the person: nothing was started.)
            guard closed == nil else { finish(exit: 0); return }
            watch = BenchmarkWatch(started: clock())
            awake = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .idleDisplaySleepDisabled], reason: "benchmark")
            quitting = NotificationCenter.default.addObserver(forName: NSApplication.willTerminateNotification, object: nil, queue: .main) { [weak self] _ in
                self?.model.stop()
            }
            model.screens = model.lookAtScreens()
            let env = Benchmark.environment(model.environment, data: Wine.path(path, prefix: model.prefix))
            let shown = EnvBuilder.command(env, profile: model.profile, exe: model.exeWine)
            model.start(env, shown: shown) { [weak self] code in self?.finish(exit: code) }
            guard isRunning else { return }
            let timer = Timer(timeInterval: 1, repeats: true) { [weak self] _ in self?.tick() }
            RunLoop.main.add(timer, forMode: .common)
            self.timer = timer
        }
    }

    /// Closes the game this test started; the end comes by its exit.
    func cancel() { close(.stopped) }

    private func close(_ why: BenchmarkFailure?) {
        guard isRunning else { return }
        if closed == nil { closed = why }
        phase = .running(model.t("bench.now.closing"))
        model.stop()
    }

    private func tick() {
        readLog()
        guard isRunning, closed == nil else { return }
        let t = model.t
        switch watch.step(now: clock(), log: log) {
        case .close(let why): close(why)
        case .closeDone: close(nil)
        case .go:
            let text = if log.complete || log.failure != nil {
                t("bench.now.closing")
            } else if let s = log.second {
                t("bench.now.running", Int(min(max(s, 0), Benchmark.length)), Int(Benchmark.length))
            } else {
                t(log.armed ? "bench.now.preparing" : "bench.now.loading")
            }
            phase = .running(text)
        }
    }

    /// The script says where the run's log is ("ForjaVI (<profile>). Log: <path>"); it is read as it grows.
    private func readLog() {
        if file == nil, let said = model.output.first(where: { $0.hasPrefix("ForjaVI (") }), let r = said.range(of: "). Log: ") {
            file = FileHandle(forReadingAtPath: String(said[r.upperBound...]))
        }
        guard let more = try? file?.readToEnd(), !more.isEmpty else { return }
        rest.append(more)
        guard let end = rest.lastIndex(of: 0x0a) else { return }
        for line in rest[..<end].split(separator: 0x0a) { log.read(String(decoding: line, as: UTF8.self)) }
        rest = Data(rest[rest.index(after: end)...])
    }

    private func finish(exit: Int) {
        readLog()
        timer?.invalidate()
        timer = nil
        try? file?.close()
        file = nil
        if let awake { ProcessInfo.processInfo.endActivity(awake) }
        if let quitting { NotificationCenter.default.removeObserver(quitting) }
        (awake, quitting) = (nil, nil)
        let t = model.t
        // (No log: the script itself refused; its last words say why.)
        if closed == nil, log.commit == nil {
            let words = model.output.last { $0.hasPrefix("forjavi-play:") } ?? ""
            phase = .failed(title: t("bench.did_not_start"), why: t("bench.fail.launch", words), needsSave: false)
        } else {
            show(BenchmarkWatch.outcome(log: log, closed: closed, exit: exit))
        }
        removeCopy(tries: 30)
    }

    func show(_ outcome: Result<BenchmarkResult, BenchmarkFailure>) {
        let t = model.t
        switch outcome {
        case .success(let r): phase = .finished(r)
        case .failure(let f):
            let (title, why): (String, String) = switch f {
            case .notApplied(let words): ("bench.did_not_start", t("bench.fail.not_applied", words))
            case .notStarted: ("bench.did_not_start", t("bench.fail.not_started"))
            case .stalled: ("bench.no_result", t("bench.fail.stalled"))
            case .tooLong: ("bench.no_result", t("bench.fail.too_long"))
            case .scenario(let words): ("bench.no_result", t("bench.fail.scenario", words))
            case .gameEnded(let code): ("bench.no_result", t("bench.fail.ended", code))
            case .stopped: ("bench.no_result", t("bench.fail.stopped"))
            }
            phase = .failed(title: t(title), why: why, needsSave: f == .notStarted)
        }
    }

    /// Removes the copy once the game and its Wine server are gone (a minute at most is waited; else the next test
    /// removes it).
    private func removeCopy(tries: Int) {
        guard let copy, tries > 0, !isRunning else { return }
        if !gameRuns() {
            BenchmarkCopy.remove(copy, root: root)
            self.copy = nil
        } else {
            DispatchQueue.main.asyncAfter(deadline: .now() + 2) { [weak self] in self?.removeCopy(tries: tries - 1) }
        }
    }

    // MARK: The result

    var macInfo: BenchmarkReport.Mac {
        .init(model: model.mac.model, chip: model.mac.chip, memoryGiB: Int(model.mac.memoryBytes / 1_073_741_824), system: model.mac.macOS)
    }
    var version: String { Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? "?" }
    /// What is set by hand over the profile: such a result is not the profile's.
    var own: Int {
        if model.settings.playNow { return 0 }
        return model.settings.flags.count + (model.frameGen && model.settings.frameGen ? 1 : 0) + (model.hdr ? 1 : 0) + (TimeStep.envValue(model.settings.timeStep) == nil ? 0 : 1)
            + [model.settings.renderSize, model.settings.mipDrop].filter { !$0.isEmpty }.count + (model.settings.console == "series-s" ? 0 : 1)
    }

    func lines(_ r: BenchmarkResult) -> [BenchmarkReport.Line] {
        BenchmarkReport.run(r, mac: macInfo, profile: model.mode.title, version: version, own: own, model.t)
    }

    func copyResult(_ r: BenchmarkResult) {
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(BenchmarkReport.text(r, mac: macInfo, profile: model.mode.title,
                                                            version: version, own: own, model.t), forType: .string)
    }

    static func size(_ bytes: Int64, _ t: Loc) -> String { bytes.formatted(.byteCount(style: .file).locale(t.lang.locale)) }

    /// For --snapshot: a state shown without a run.
    func pretend(_ phase: Phase, ready: Ready) { (self.phase, self.ready) = (phase, ready) }
    func again() { if !isRunning { phase = .before; look() } }
    var t: Loc { model.t }
    var lang: Lang { model.lang }
    func openLogs() { model.openLogs() }
}
