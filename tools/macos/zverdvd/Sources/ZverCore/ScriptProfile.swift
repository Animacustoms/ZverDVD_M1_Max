import Foundation

/// What tools/macos/forjavi-play.sh itself sets for a profile, read from the script's text: the one place the
/// profiles are written down. The launcher shows these values and sets none of them.
///
/// The script sets a switch with `d NAME value` (only if it is not set yet, so the first one met wins):
/// inside `if [ "$profile" = <name> ]; then … fi` and inside a branch of `case "$profile" in` for that profile
/// alone, anywhere else for every profile. A value worked out by the shell (with `$` in it) is not taken.
public struct ScriptProfile: Sendable, Equatable {
    /// The switches in the order the script sets them, each with the profile it is for (nil: every profile).
    public var settings: [(profile: String?, name: String, value: String)]

    public static func == (a: ScriptProfile, b: ScriptProfile) -> Bool {
        a.settings.count == b.settings.count
            && zip(a.settings, b.settings).allSatisfy { $0.profile == $1.profile && $0.name == $1.name && $0.value == $1.value }
    }

    public init(script text: String) {
        var out: [(String?, String, String)] = []
        var only: String?          // the profile of the `if` block or the `case` branch the line is in
        var inCase = false
        for raw in text.components(separatedBy: "\n") {
            var line = raw.trimmingCharacters(in: .whitespaces)
            if line.hasPrefix("#") { continue }
            if let m = Self.match(line, #"^if \[ "\$profile" = ([a-z-]+) \]; then$"#) {
                only = m
                continue
            }
            if line == "fi", !inCase { only = nil; continue }
            // (A case written whole on one line, as the script's check of the profile's name, opens nothing.)
            if line.hasPrefix(#"case "$profile" in"#) { inCase = !line.contains("esac"); continue }
            if line == "esac" { inCase = false; only = nil; continue }
            if inCase, let m = Self.match(line, #"^([a-z-]+)\)"#) {
                only = m
                line = String(line.drop { $0 != ")" }.dropFirst())
            }
            for part in line.components(separatedBy: ";") {
                let words = part.trimmingCharacters(in: .whitespaces).split(separator: " ", maxSplits: 2).map(String.init)
                guard words.count == 3, words[0] == "d", words[1].hasPrefix("VICTORY_") || words[1].hasPrefix("WINE") else { continue }
                var value = words[2].trimmingCharacters(in: .whitespaces)
                if value.contains("$") { continue }
                if value.count >= 2, value.hasPrefix("'"), value.hasSuffix("'") { value = String(value.dropFirst().dropLast()) }
                out.append((only, words[1], value))
            }
            if inCase, raw.contains(";;") { only = nil }
        }
        settings = out.map { (profile: $0.0, name: $0.1, value: $0.2) }
    }

    public static func load(from url: URL) -> ScriptProfile? {
        (try? String(contentsOf: url, encoding: .utf8)).map(ScriptProfile.init(script:))
    }

    /// What the script gives `profile`, by switch: the first setting that is for it.
    public func values(for profile: String) -> [String: String] {
        var v: [String: String] = [:]
        for s in settings where s.profile == nil || s.profile == profile {
            if v[s.name] == nil { v[s.name] = s.value }
        }
        return v
    }

    /// The profiles the script sets `name` for by name (empty: for every profile, or not at all).
    public func profiles(setting name: String) -> [String] {
        var seen: [String] = []
        for s in settings where s.name == name {
            if let p = s.profile, !seen.contains(p) { seen.append(p) }
        }
        return seen
    }

    private static func match(_ line: String, _ pattern: String) -> String? {
        guard let re = try? NSRegularExpression(pattern: pattern),
              let m = re.firstMatch(in: line, range: NSRange(line.startIndex..., in: line)), m.numberOfRanges > 1,
              let r = Range(m.range(at: 1), in: line) else { return nil }
        return String(line[r])
    }
}
