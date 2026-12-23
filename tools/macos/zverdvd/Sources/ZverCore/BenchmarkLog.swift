import Foundation

/// What a benchmark run's log says, read line by line as the game writes it: how far the scenario has come, why it
/// did not run or failed, and the frames the result is counted from. The lines are the game's own ("rush: …",
/// "Rush hour t=", "metal frame summary", "pipeline archive"), written without any diagnostic switch.
public struct BenchmarkLog: Sendable {
    /// A "metal frame summary" line: one every 5 s.
    struct Summary: Sendable {
        var at: Double
        var frame: Int
        var worst: Double
        /// Draws and dispatches a frame left out because their shader or pipeline was refused (skipped_refused).
        var skipped: Double
        /// Frames by their time, as in the line's frame_hist: the bucket's upper edge in ms (nil: the last, open one).
        var hist: [(edge: Double?, count: Int)]
    }
    struct Mark: Sendable, Equatable { var at: Double; var frame: Int }

    var summaries: [Summary] = []
    /// "Rush hour t=…": the scenario's second and when it was said (once a second).
    var ticks: [(at: Double, t: Double)] = []
    var begin: Mark?
    var end: Mark?
    /// The scenario is installed, and it has begun (the player taken over).
    public private(set) var installed = false
    public private(set) var armed = false
    public private(set) var complete = false
    /// Why the game runs without the scenario (another build of the game, no mark in the data folder…).
    public private(set) var refusal: String?
    /// Why the scenario failed, in the game's words.
    public private(set) var failure: String?
    /// Shader programs translated anew, and pipelines the archive did not hold: a run after an update has thousands.
    var translated = 0
    var misses = 0
    var realInput = 0
    /// Pipelines the Metal side refused ("metal: render pipeline refused"). Many are made ahead, from the runs
    /// before: whether anything was left out of the picture, only `Summary.skipped` says.
    var refused = 0
    var render: String?
    var output: String?
    public private(set) var commit: String?

    public init() {}

    /// The scenario's last second said (nil before the first).
    public var second: Double? { ticks.last?.t }
    public var tickCount: Int { ticks.count }

    /// Reads one line; one that says nothing of the above is passed over.
    public mutating func read(_ raw: String) {
        let line = Self.plain(raw)
        // (Before the "rush: failed" below: the line of the installation quotes those words.)
        if line.hasPrefix("scenario run") {
            if line.contains(": not applied") || line.contains(": off") || line.contains(": unknown") {
                refusal = line.dropFirst("scenario run".count).trimmingCharacters(in: .whitespaces)
            } else {
                installed = true
            }
        } else if line.contains("metal frame summary") {
            guard let at = Self.time(line), let frame = Self.number(after: "frame=", in: line) else { return }
            summaries.append(Summary(at: at, frame: Int(frame), worst: Self.number(after: "worst_ms=", in: line) ?? 0,
                                     skipped: Self.number(after: "skipped_refused=", in: line) ?? 0,
                                     hist: Self.hist(line)))
        } else if line.contains("Rush hour t=") {
            guard let at = Self.time(line), let t = Self.number(after: "Rush hour t=", in: line) else { return }
            ticks.append((at, t))
        } else if line.contains("shader translated") {
            if line.contains("cached=false") { translated += 1 }
        } else if line.contains("pipeline archive: loaded") {
            if let n = Self.number(after: "misses ", in: line) { misses = max(misses, Int(n)) }
        } else if line.contains("metal: render pipeline refused") || line.contains("metal: compute pipeline refused") {
            // (Not "mesh pull: … refused": such a draw goes the way it went before.)
            refused += 1
        } else if line.contains("rush: ") {
            scenario(line)
        } else if line.hasPrefix("resolution: ") {
            // (The last of them holds: the title's own share first, then the one asked.)
            if let m = line.firstMatch(of: #/(\d+x\d+) render for the (\d+x\d+) output/#) { render = String(m.1); output = String(m.2) }
        } else if line.contains("first upscaling recorded"), let r = line.range(of: "textures=[[") {
            // What was really upscaled: the colour texture's size, and the output's (the last).
            let numbers = line[r.upperBound...].prefix { $0 != "s" }.split { !$0.isNumber }.compactMap { Int($0) }
            if numbers.count >= 15 { render = "\(numbers[1])x\(numbers[2])"; output = "\(numbers[13])x\(numbers[14])" }
        } else if commit == nil, line.hasPrefix("forjavi-play: commit ") {
            commit = String(line.dropFirst("forjavi-play: commit ".count))
        }
    }

    private mutating func scenario(_ line: String) {
        if line.contains("rush: armed") {
            armed = true
        } else if line.contains("rush: measuring begin"), let m = Self.mark(line) {
            begin = m
        } else if line.contains("rush: measuring end"), let m = Self.mark(line) {
            end = m
        } else if line.contains("rush: complete") {
            complete = true
        } else if failure == nil, let r = line.range(of: "rush: failed") {
            var why = line[r.upperBound...].drop { $0 == ":" || $0 == " " }
            if let f = why.range(of: #" frame=\d+$"#, options: .regularExpression) { why = why[..<f.lowerBound] }
            failure = String(why)
        } else if let n = Self.number(after: "real_input_polls=", in: line) {
            realInput = Int(n)
        }
    }

    // MARK: Lines

    /// The line without its colours.
    static func plain(_ s: String) -> String {
        guard s.utf8.contains(0x1b) else { return s }
        var out = "", inside = false
        for c in s.unicodeScalars {
            if inside { if c == "m" { inside = false } } else if c == "\u{1b}" { inside = true } else { out.unicodeScalars.append(c) }
        }
        return out
    }

    /// Seconds of the line's own time ("2026-12-22T23:33:08.907361Z  INFO …").
    static func time(_ line: String) -> Double? {
        guard let z = line.prefix(40).firstIndex(of: "Z") else { return nil }
        let p = line[..<z].split { "-T:".contains($0) }.map { Double($0) }
        guard p.count == 6, !p.contains(nil) else { return nil }
        var c = DateComponents()
        (c.year, c.month, c.day, c.hour, c.minute) = (Int(p[0]!), Int(p[1]!), Int(p[2]!), Int(p[3]!), Int(p[4]!))
        guard let minute = utc.date(from: c) else { return nil }
        return minute.timeIntervalSince1970 + p[5]!
    }

    private static let utc: Calendar = {
        var c = Calendar(identifier: .gregorian)
        c.timeZone = TimeZone(identifier: "UTC")!
        return c
    }()

    static func number(after key: String, in line: String) -> Double? {
        guard let r = line.range(of: key) else { return nil }
        return Double(line[r.upperBound...].prefix { $0.isNumber || $0 == "." || $0 == "-" })
    }

    private static func mark(_ line: String) -> Mark? {
        guard let at = time(line), let frame = number(after: "frame=", in: line) else { return nil }
        return Mark(at: at, frame: Int(frame))
    }

    private static func hist(_ line: String) -> [(edge: Double?, count: Int)] {
        guard let r = line.range(of: "frame_hist=") else { return [] }
        return line[r.upperBound...].prefix { $0 != " " }.split(separator: ",").compactMap {
            let p = $0.split(separator: ":")
            guard p.count == 2, let n = Int(p[1]) else { return nil }
            return (Double(p[0]), n)
        }
    }

}

/// The parts of the scenario the result is given by, by its own seconds.
public enum BenchmarkSection: String, CaseIterable, Sendable {
    case onFoot, city, fight, highway

    public var seconds: ClosedRange<Double> {
        switch self {
        case .onFoot: 0...32
        case .city: 32...50
        case .fight: 50...105
        case .highway: 105...150
        }
    }
}

/// A finished run's numbers.
public struct BenchmarkResult: Equatable, Sendable {
    /// Frames counted over the time from "measuring begin" to "measuring end".
    public var average: Double
    /// The best and the worst of the 5 s reports inside the count.
    public var best: Double
    public var worst: Double
    /// The rate 99% of the frames reach, from the reports' counts of frames by their time: about, by the counts' steps.
    public var low1: Double?
    public var sections: [BenchmarkSection: Double]
    /// Shaders were being built: a first run after an update, whose numbers say little.
    public var firstRun: Bool
    /// A key, a button or a stick was moved during the run.
    public var disturbed: Bool
    /// Pipelines refused, in the whole run.
    public var refused = 0
    /// The most draws and dispatches a frame left out for that in a report inside the count: over 0, the numbers are
    /// not to be compared.
    public var skipped = 0.0
    public var render: String?
    public var output: String?
    public var commit: String?
}

extension BenchmarkLog {
    /// From how many programs translated or pipelines built anew a run is a first one. The runs of 20 to 22
    /// December 2026: 90 at most in the ordinary ones, 403 to 5149 in those after a change.
    static let firstRunFrom = 200

    /// The numbers of a scenario that ran to its end; nil for any other.
    public var result: BenchmarkResult? {
        guard complete, failure == nil, let begin, let end, end.at > begin.at, end.frame > begin.frame else { return nil }
        let counted = reports(from: begin.at, to: end.at)
        let rates = counted.map { Double($0.frames) / $0.seconds }
        guard let best = rates.max(), let worst = rates.min() else { return nil }
        var sections: [BenchmarkSection: Double] = [:]
        for s in BenchmarkSection.allCases { sections[s] = rate(s.seconds) }
        return BenchmarkResult(average: Double(end.frame - begin.frame) / (end.at - begin.at), best: best, worst: worst,
                               low1: low1(counted.map(\.report)), sections: sections,
                               firstRun: translated + misses >= Self.firstRunFrom, disturbed: realInput > 0, refused: refused,
                               skipped: counted.map(\.report.skipped).max() ?? 0,
                               render: render, output: output, commit: commit)
    }

    /// The reports that lie wholly between two times, each with its frames and its length.
    private func reports(from: Double, to: Double) -> [(report: Summary, frames: Int, seconds: Double)] {
        zip(summaries, summaries.dropFirst()).compactMap { before, r in
            guard before.at >= from, r.at <= to, r.at > before.at else { return nil }
            return (r, r.frame - before.frame, r.at - before.at)
        }
    }

    /// The frame rate over the reports inside these seconds of the scenario (nil: none is).
    func rate(_ seconds: ClosedRange<Double>) -> Double? {
        let inside = ticks.filter { seconds.contains($0.t) }
        guard let first = inside.first, let last = inside.last else { return nil }
        let r = reports(from: first.at, to: last.at)
        let time = r.reduce(0) { $0 + $1.seconds }
        return time > 0 ? Double(r.reduce(0) { $0 + $1.frames }) / time : nil
    }

    /// The rate of the frame time 99% of the frames stay under, evenly spread inside its bucket.
    private func low1(_ reports: [Summary]) -> Double? {
        var counts: [Double: Int] = [:]
        var over = 0, longest = 0.0
        for r in reports {
            longest = max(longest, r.worst)
            for (edge, n) in r.hist { if let edge { counts[edge, default: 0] += n } else { over += n } }
        }
        let all = counts.values.reduce(over, +)
        guard all > 0 else { return nil }
        let wanted = 0.99 * Double(all)
        var passed = 0.0, lower = 0.0
        for (edge, n) in counts.sorted(by: { $0.key < $1.key }) {
            if n > 0, passed + Double(n) >= wanted {
                return 1000 / (lower + (min(edge, max(longest, lower)) - lower) * (wanted - passed) / Double(n))
            }
            passed += Double(n)
            lower = edge
        }
        return 1000 / max(longest, lower)
    }
}
