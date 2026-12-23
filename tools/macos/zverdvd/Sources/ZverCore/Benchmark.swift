import Foundation

/// The benchmark: the game's scenario run without hands (VICTORY_RUSH=1, from vodka-macos, GPL-3.0-or-later), on a
/// copy of the player's data folder.
public enum Benchmark {
    /// What makes a run a benchmark, over everything the window sets otherwise.
    public static let switches: [(String, String)] = [
        ("VICTORY_RUSH", "1"), ("VICTORY_RUSH_EXIT", "1"), ("VICTORY_RUSH_SETTLE", "15"), ("VICTORY_RUSH_CLOCK", "game"),
        ("VICTORY_RUSH_PRESS_HOLD", "1"), ("VICTORY_EXIT_BY_HOST", "1"),
        // The first screens are passed by what they show: the profile's presses at 20, 30 and 40 s come before
        // those screens do on a slow start, and the run then stands there.
        ("VICTORY_KEYS", "menu:Enter"),
    ]

    /// The variables of a benchmark run: those of an ordinary one (`base`), on the copy (`data`, as Wine sees it).
    public static func environment(_ base: [(String, String)], data: String) -> [(String, String)] {
        var env = Dictionary(base, uniquingKeysWith: { $1 })
        for (k, v) in switches { env[k] = v }
        env["VICTORY_DATA_DIR"] = data
        env["FORJA_TAG"] = "benchmark"
        return env.sorted { $0.key < $1.key }
    }

    /// The scenario's length in its own seconds, for the progress shown.
    public static let length = 150.0
}

/// Why a benchmark gave no result.
public enum BenchmarkFailure: Equatable, Sendable {
    /// The game runs without the scenario (the game's own words).
    case notApplied(String)
    /// The scenario did not begin in the time given to it: the save, mostly.
    case notStarted
    /// It began and stood still.
    case stalled
    case tooLong
    /// The scenario itself failed on its way (the game's own words).
    case scenario(String)
    /// The game ended by itself before the scenario did.
    case gameEnded(Int)
    case stopped
}

/// Watches a run and says when to close the game: a benchmark never waits for ever.
public struct BenchmarkWatch: Sendable {
    public static let toBegin = 300.0
    public static let withoutProgress = 120.0
    public static let inAll = 1200.0
    /// The game closes itself some seconds after the scenario; this long is waited for that.
    public static let toClose = 60.0

    private let started: Double
    private var moved: Double?
    private var over: Double?
    private var ticks = 0

    /// - started: the game's start, by a clock that stands while the Mac sleeps.
    public init(started: Double) { self.started = started }

    public enum Step: Equatable, Sendable {
        case go
        /// Close the game, for this reason.
        case close(BenchmarkFailure)
        /// The scenario is over and the game is still there: close it, the log says how the run went.
        case closeDone
    }

    public mutating func step(now: Double, log: BenchmarkLog) -> Step {
        if let why = log.refusal { return .close(.notApplied(why)) }
        if log.complete || log.failure != nil {
            let since = over ?? now
            over = since
            return now - since >= Self.toClose ? .closeDone : .go
        }
        if now - started >= Self.inAll { return .close(.tooLong) }
        guard log.armed else { return now - started >= Self.toBegin ? .close(.notStarted) : .go }
        if moved == nil || log.tickCount != ticks { moved = now; ticks = log.tickCount }
        return now - (moved ?? now) >= Self.withoutProgress ? .close(.stalled) : .go
    }

    /// How a run ended whose game is gone. `closed`: why the launcher closed it (nil: it did not).
    public static func outcome(log: BenchmarkLog, closed: BenchmarkFailure?, exit: Int) -> Result<BenchmarkResult, BenchmarkFailure> {
        if let closed { return .failure(closed) }
        if let result = log.result { return .success(result) }
        if let why = log.failure {
            // (Before it began: not the scenario's fault but the save's or the start's.)
            return .failure(log.armed ? .scenario(why) : .notStarted)
        }
        if let why = log.refusal { return .failure(.notApplied(why)) }
        return .failure(.gameEnded(exit))
    }
}

extension BenchmarkFailure: Error {}

/// The result as text, for "Copy the result": the numbers and the Mac, nothing that names the person (no path, no
/// user or computer name).
public enum BenchmarkReport {
    public struct Mac: Sendable {
        public var model: String, chip: String, memoryGiB: Int, system: String
        public init(model: String, chip: String, memoryGiB: Int, system: String) {
            (self.model, self.chip, self.memoryGiB, self.system) = (model, chip, memoryGiB, system)
        }
    }

    public struct Line: Equatable, Sendable { public var name: String; public var value: String }

    static func fps(_ x: Double?, _ t: Loc, about: Bool = false) -> String {
        guard let x else { return "—" }
        return (about ? "≈" : "") + t("bench.fps", t.number(x, fraction: 1))
    }

    public static func numbers(_ r: BenchmarkResult, _ t: Loc) -> [Line] {
        [Line(name: t("bench.average"), value: fps(r.average, t)),
         Line(name: t("bench.worst"), value: fps(r.worst, t)),
         Line(name: t("bench.best"), value: fps(r.best, t)),
         Line(name: t("bench.low1"), value: fps(r.low1, t, about: true))]
    }

    public static func sections(_ r: BenchmarkResult, _ t: Loc) -> [Line] {
        BenchmarkSection.allCases.map { Line(name: t("bench.section.\($0.rawValue)"), value: fps(r.sections[$0], t)) }
    }

    /// - own: how many switches were set by hand over the profile.
    public static func run(_ r: BenchmarkResult, mac: Mac, profile: String, version: String, own: Int, _ t: Loc) -> [Line] {
        var out = [Line(name: t("bench.mac"), value: "\(mac.model), \(mac.chip), \(t("mac.gib", "\(mac.memoryGiB)")), \(mac.system)"),
                   Line(name: t("bench.profile"), value: own == 0 ? profile : t("bench.profile.own", profile, own)),
                   Line(name: t("bench.picture"), value: t("bench.picture.value", r.output ?? "?", r.render ?? "?")),
                   Line(name: t("bench.version"), value: "ZverDVD \(version)")]
        if let c = r.commit { out[3].value += ", \(c)" }
        if r.refused > 0 {
            out.append(Line(name: t("bench.refused"), value: r.skipped > 0 ? "\(r.refused)" : t("bench.refused.harmless", r.refused)))
        }
        return out
    }

    public static func notes(_ r: BenchmarkResult, _ t: Loc) -> [String] {
        (r.firstRun ? [t("bench.first_run")] : []) + (r.disturbed ? [t("bench.disturbed")] : [])
            + (r.skipped > 0 ? [t("bench.skipped", t.number(r.skipped, fraction: 2))] : [])
    }

    public static func text(_ r: BenchmarkResult, mac: Mac, profile: String, version: String, own: Int, _ t: Loc) -> String {
        let lines = numbers(r, t) + sections(r, t) + run(r, mac: mac, profile: profile, version: version, own: own, t)
        return ([t("bench.title")] + notes(r, t) + lines.map { "\($0.name): \($0.value)" }).joined(separator: "\n")
    }
}
