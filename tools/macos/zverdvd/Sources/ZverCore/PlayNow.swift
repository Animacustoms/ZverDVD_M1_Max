import Foundation

/// The window's three modes.
public enum PlayMode: String, CaseIterable, Sendable {
    /// Everything is set already; only HDR can be turned off.
    case play
    /// The profile zverdvd, with what the person sets.
    case max
    /// The profile zverdvd_eco, the same way.
    case pro

    /// Its name in the window, the same in every language.
    public var title: String {
        switch self {
        case .play: "i just want to play now"
        case .max: ScriptProfile.title(ScriptProfile.name)
        case .pro: ScriptProfile.title(ScriptProfile.ecoName)
        }
    }

    /// The launch script's profile.
    public var profile: String { self == .pro ? ScriptProfile.ecoName : ScriptProfile.name }

    var letters: String {
        switch self {
        case .play: "PLAY"
        case .max: "MAXX"
        case .pro: "PROO"
        }
    }
}

/// "i just want to play now": the zverdvd profile with the lines of tools/macos/zverdvd/play-now.txt over it (on a Mac
/// with little memory another set, where `onSmallMacs` says so), and nothing of what the person has set under Max or
/// Pro but the folders. Those settings stay as they are, for the way back.
public enum PlayNow {
    /// What this mode is on a Mac with 24 GB or less: `.pro`, the profile zverdvd_eco with `smallSet` over it; `.max`
    /// would be the same as on every other. HDR is the one switch either way. The owner's decision of 25 December 2026.
    public static let onSmallMacs = PlayMode.pro

    /// The mode whose profile a run has here.
    public static func base(memory: UInt64, hasEco: Bool, onSmallMacs: PlayMode = onSmallMacs) -> PlayMode {
        hasEco && memory > 0 && memory <= 25_769_803_776 ? onSmallMacs : .max
    }

    /// The sizes there. The one drawn is named as a size: Pro's own share (0.533334) of this output would be 887x499.
    /// Not seen in the game yet, with generated frames or without, nor has Pro been run with HDR on record.
    static let smallSizes = ["VICTORY_OUTPUT": "1664x936", "VICTORY_UI_SIZE": "1664x936", "VICTORY_FFX_SCALE": "1024x576"]

    /// All that is passed over zverdvd_eco there: the sizes, and the list's lines for generated frames, for the pad and
    /// for how the picture is put on the screen (its pixels, its shape).
    static func smallSet(_ list: [String: String]) -> [String: String] {
        let named = Set(EnvBuilder.dualSense.map(\.0) + ["VICTORY_PRESENT_SCALE", "VICTORY_PRESENT_FIT"])
        return smallSizes.merging(list.filter { $0.key.hasPrefix("VICTORY_FRAMEGEN") || named.contains($0.key) }) { size, _ in size }
    }

    /// What this mode passes over the profile of `base`; nil: no list was found.
    public static func set(base: PlayMode, list: [String: String]?) -> [String: String]? { base == .pro ? list.map(smallSet) : list }

    /// The list, from the repository's root.
    public static let listPath = "tools/macos/zverdvd/play-now.txt"

    /// Counters, logs and pictures of a run: never in the list (they cost time, and are for looking into a fault).
    public static let instruments: Set<String> = [
        "VICTORY_MEMORY_COUNT", "VICTORY_MEMORY_LEDGER", "VICTORY_METAL_ALIAS_REPORT", "VICTORY_METAL_UPSCALER_CLAMP_COUNT", "VICTORY_METAL_SHOT",
        "VICTORY_METAL_MEMLOG",
    ]

    /// The list of the checkout `root`, else the copy in the app; nil where neither is there or it names no size.
    public static func load(root: String, bundled: URL?) -> [String: String]? {
        let own = root.isEmpty ? nil : URL(fileURLWithPath: root).appendingPathComponent(listPath)
        for url in [own, bundled].compactMap({ $0 }) {
            if let list = ScriptProfile.load(from: url)?.values, list["VICTORY_OUTPUT"] != nil { return list }
        }
        return nil
    }

    /// What a run in this mode is given: the list, HDR where it is on and the screen has it, and the folders.
    public static func environment(_ s: Settings, list: [String: String], prefix: String, hdrScreen: Bool) -> [(String, String)] {
        var own = Settings()
        own.flags = list
        own.flags.removeValue(forKey: "VICTORY_HDR")
        own.hdr = s.playHDR
        (own.dataDir, own.cacheDir, own.metalCacheDir, own.winePrefix) = (s.dataDir, s.cacheDir, s.metalCacheDir, s.winePrefix)
        (own.logDir, own.tag) = (s.logDir, s.tag)
        return EnvBuilder.build(own, prefix: prefix, numeric: [], renderSizeOK: false, hdrScreen: hdrScreen)
    }

    /// The list's lines about generated frames: the switch in Max and Pro sets the same.
    public static func frameGeneration(_ list: [String: String]?) -> [String: String] {
        (list ?? [:]).filter { $0.key.hasPrefix("VICTORY_FRAMEGEN") }
    }

    /// The size drawn for `output`: `scale` is VICTORY_FFX_SCALE, a size or a share of each side (none: the game's 2/3).
    public static func render(output: String, scale: String?) -> String? {
        if let scale, size(scale) != nil { return scale }
        guard let o = size(output), let (w, h) = ScriptProfile.render(output: o, share: scale) else { return nil }
        return "\(w)x\(h)"
    }

    static func size(_ s: String) -> (Int, Int)? {
        let parts = s.lowercased().split(separator: "x")
        guard parts.count == 2, let w = Int(parts[0]), let h = Int(parts[1]) else { return nil }
        return (w, h)
    }

    /// The line at the window's foot: the version, the mode, the output's height, generated frames, HDR.
    public static func serial(_ mode: PlayMode, output: String, frameGeneration: Bool, hdr: Bool) -> String {
        let height = size(output).map { String(format: "%04d", $0.1) } ?? "AUTO"
        return ["ZV05", mode.letters, height, frameGeneration ? "FGEN" : "NOFG", hdr ? "HDR1" : "HDR0"].joined(separator: "-")
    }
}
