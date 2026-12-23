import Foundation

/// The profile's flat list, tools/macos/profile-zverdvd.txt: the one place the profile is written down. The
/// launch script (tools/macos/forjavi-play.sh), the launcher, sync-profile.py and the tests all read this file;
/// the launcher shows its values and sets none of them.
///
/// A line is `NAME=value`: the name of capitals, digits and `_`, the value everything after the first `=` as it
/// is. Empty lines and lines that begin with `#` are skipped.
///
/// There are two profiles: zverdvd, the main one, and zverdvd_eco, which is the same with the few lines of
/// tools/macos/profile-zverdvd_eco.txt over it (`over`).
///
/// Besides the list the script has a few rules, which depend on the Mac or on another switch and so are not
/// lines of it (`rules`): the launcher shows them with the list, and a test compares the two with what a dry
/// run of the script really exports.
public struct ScriptProfile: Sendable, Equatable {
    /// The main profile's name: forjavi-play.sh's first argument.
    public static let name = "zverdvd"
    /// The second one's: for Macs with 16 GB, with a simpler picture.
    public static let ecoName = "zverdvd_eco"
    public static let names = [name, ecoName]

    /// What a profile is called in the window, in every language: by Apple's chips it is for. The names above are
    /// the script's and the files', and are not shown (but in the command, which has to be the one that runs).
    public static func title(_ name: String) -> String { name == ecoName ? "Pro" : "Max" }
    /// The size the game is rendered at for `output` with `share` of each side (VICTORY_FFX_SCALE; nil: the game's
    /// own 2/3), as the game has it: each side multiplied in `Float` and cut to a whole number (resolution.rs,
    /// render_size).
    public static func render(output: (Int, Int), share: String?) -> (Int, Int)? {
        guard let s = share.map({ Float($0) }) ?? (2.0 / 3.0) else { return nil }
        return (Int(Float(output.0) * s), Int(Float(output.1) * s))
    }
    /// The key of its description in Localizable.xcstrings: one of its own for each.
    public static func aboutKey(_ name: String) -> String { name == ecoName ? "main.profile.about.pro" : "main.profile.about.max" }
    /// The list's file, from the repository's root.
    public static let listPath = "tools/macos/profile-zverdvd.txt"
    /// The lines zverdvd_eco has over it.
    public static let ecoListPath = "tools/macos/profile-zverdvd_eco.txt"

    /// Whether to say, beside the choice, that zverdvd_eco is there for this Mac: 16 GB or less. Only said:
    /// the launcher never changes the profile by itself.
    public static func suggestsEco(memory: UInt64) -> Bool { memory > 0 && memory <= 17_179_869_184 }

    /// The list's lines that are the Series S profile's alone (the world's plane shown, the subtitles over it).
    public static let seriesSOnly = ["VICTORY_PRESENT_PLANE", "VICTORY_PRESENT_COMPOSITE"]

    /// Whether `root` is a checkout this launcher can run: one that has the profile's list. A folder saved by an
    /// older launcher that has none (an older checkout, or a place that is gone) is not, and is asked for anew.
    public static func isCheckout(_ root: String) -> Bool {
        !root.isEmpty && FileManager.default.fileExists(atPath: (root as NSString).appendingPathComponent(listPath))
    }

    /// The switches in the list's order.
    public var settings: [(name: String, value: String)]
    /// The lines that win over the list and over the script's rules (zverdvd_eco's; none for zverdvd): only what
    /// is set from outside is stronger, as the script takes that list first.
    public var over: [String: String] = [:]

    public static func == (a: ScriptProfile, b: ScriptProfile) -> Bool {
        a.over == b.over && a.settings.count == b.settings.count
            && zip(a.settings, b.settings).allSatisfy { $0.name == $1.name && $0.value == $1.value }
    }

    public init(list text: String) {
        var out: [(name: String, value: String)] = []
        for raw in text.components(separatedBy: "\n") {
            if raw.isEmpty || raw.hasPrefix("#") { continue }
            guard let eq = raw.firstIndex(of: "=") else { continue }
            let name = String(raw[..<eq])
            let plain = name.unicodeScalars.allSatisfy { ($0 >= "A" && $0 <= "Z") || ($0 >= "0" && $0 <= "9") || $0 == "_" }
            guard !name.isEmpty, plain else { continue }
            out.append((name: name, value: String(raw[raw.index(after: eq)...])))
        }
        settings = out
    }

    public static func load(from url: URL) -> ScriptProfile? {
        (try? String(contentsOf: url, encoding: .utf8)).map(ScriptProfile.init(list:))
    }

    /// The profile `name` of the checkout `root`; nil where a list of it is not there (an older checkout has no
    /// zverdvd_eco).
    public static func load(_ name: String, root: String) -> ScriptProfile? {
        let folder = URL(fileURLWithPath: root)
        guard names.contains(name), var p = load(from: folder.appendingPathComponent(listPath)) else { return nil }
        if name == ecoName {
            guard let eco = load(from: folder.appendingPathComponent(ecoListPath)) else { return nil }
            p.over = eco.values
        }
        return p
    }

    /// The list by switch (the first line of a name wins, as in the script, which sets only what is not set).
    public var values: [String: String] {
        var v: [String: String] = [:]
        for s in settings where v[s.name] == nil { v[s.name] = s.value }
        return v
    }

    /// The script's rules for a Mac with `memory` bytes: the switches they add, by name, given what is set from
    /// outside and what the list sets.
    /// - 24 GB or less: VICTORY_METAL_TEX_MIP_DROP=2, before the list (so it wins over the list's line);
    /// - 32 GB or less: VICTORY_METAL_BUDGET_GB, 45% of the memory, one decimal;
    /// - VICTORY_RECORD_THREADS unset or empty: VICTORY_TITLE_ASYNC_COMPUTE=0.
    /// One more rule takes lines out and is in `environment`: VICTORY_PRESENT_PLANE and
    /// VICTORY_PRESENT_COMPOSITE are the Series S profile's, and are not set for series-x.
    public static func rules(memory: UInt64, outside: [String: String], list: [String: String])
        -> (before: [String: String], after: [String: String])
    {
        var before: [String: String] = [:]
        var after: [String: String] = [:]
        if memory > 0, memory <= 25_769_803_776, outside["VICTORY_METAL_TEX_MIP_DROP"] == nil {
            before["VICTORY_METAL_TEX_MIP_DROP"] = "2"
        }
        func value(_ name: String) -> String? { outside[name] ?? before[name] ?? list[name] }
        if value("VICTORY_METAL_BUDGET_GB") == nil, let budget = EnvBuilder.scriptBudget(memoryBytes: memory) {
            after["VICTORY_METAL_BUDGET_GB"] = budget
        }
        if (value("VICTORY_RECORD_THREADS") ?? "").isEmpty, value("VICTORY_TITLE_ASYNC_COMPUTE") == nil {
            after["VICTORY_TITLE_ASYNC_COMPUTE"] = "0"
        }
        return (before, after)
    }

    /// What a run gets from the profile on a Mac with `memory` bytes, for `console`, when `outside` is set
    /// already: the list and the rules, without what `outside` names (the script leaves those as they are).
    /// `output`: the output's size chosen, where it is not in `outside`: zverdvd_eco renders at half of a 1280x720
    /// one (the script's rule; its list's share would make 682x384, a width that is no multiple of 8).
    public func environment(memory: UInt64, outside: [String: String] = [:], console: String = "series-s",
                            output: String? = nil) -> [String: String] {
        var over = over
        if !over.isEmpty, (outside["VICTORY_OUTPUT"] ?? output) == "1280x720" { over["VICTORY_FFX_SCALE"] = "0.5" }
        var list = values
        if console != "series-s" {
            for name in Self.seriesSOnly { list.removeValue(forKey: name) }
        }
        // (To the list and the rules the lines over them are as if set from outside.)
        let own = over.filter { outside[$0.key] == nil }
        let outside = outside.merging(own) { set, _ in set }
        let (before, after) = Self.rules(memory: memory, outside: outside, list: list)
        var v = before.merging(own) { _, line in line }
        for (name, value) in list where outside[name] == nil && v[name] == nil { v[name] = value }
        for (name, value) in after { v[name] = value }
        return v
    }
}
