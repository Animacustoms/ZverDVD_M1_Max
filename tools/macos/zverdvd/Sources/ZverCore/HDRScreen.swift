import CoreGraphics
import Foundation

/// A screen, as far as HDR goes: whether the game may be asked for HDR10 on it (VICTORY_HDR=1).
public struct HDRScreen: Equatable, Sendable {
    /// Its place, as NSScreen gives it (up from the lower left corner of the first screen).
    public var frame: CGRect
    /// NSScreen's maximumPotentialExtendedDynamicRangeColorComponentValue: how many times brighter than SDR white the
    /// screen can go at all. (Not the value of now: that falls with the brightness, and is 1 until HDR is shown.)
    public var potential: Double

    public init(frame: CGRect, potential: Double) { (self.frame, self.potential) = (frame, potential) }

    /// From here on a screen is an HDR one. "More than 1" would not do: by Apple (WWDC21, "Explore HDR rendering with
    /// EDR") an ordinary backlit screen, a MacBook Air's among them, has up to 2, an external HDR10 display about 5, an
    /// XDR panel 16. The game asks the same of the screen itself (HDR_LEAST_ROOM in tools/macos/metal-bridge.sh).
    public static let least = 2.5

    public var isHDR: Bool { potential >= Self.least }

    /// The screen the game's window opens on: the first one (with the menu bar), or the one `secondary`
    /// (VICTORY_WINDOW_SECONDARY) names: "1" the only other one, "x,y" the one that holds that point, counted down from
    /// the first screen's upper left corner. The same rule as `hdr_screen_of` in the bridge.
    public static func ofTheGame(_ screens: [HDRScreen], secondary: String? = nil) -> HDRScreen? {
        guard let first = screens.first else { return nil }
        if secondary == "1" { return screens.count == 2 ? screens[1] : nil }
        let point = (secondary ?? "").split(separator: ",", omittingEmptySubsequences: false).map { Double($0.trimmingCharacters(in: .whitespaces)) }
        guard point.count == 2, let x = point[0], let y = point[1] else { return first }
        return screens.first {
            let top = first.frame.height - $0.frame.maxY
            return x >= $0.frame.minX && x < $0.frame.maxX && y >= top && y < top + $0.frame.height
        }
    }
}
