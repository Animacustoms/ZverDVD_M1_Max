import Foundation

/// The window's music: four bars of our own, made here from plain waves (no recording and no one else's tune).
public enum Chiptune {
    public static let rate = 44_100.0
    /// 140 beats a minute, four steps a beat, 64 steps.
    static let step = 60.0 / 140 / 4
    static let steps = 64
    /// The loop's length in samples.
    public static let length = Int((step * Double(steps) * rate).rounded())

    private static let chords = [[57, 60, 64], [53, 57, 60], [48, 52, 55], [55, 59, 62]]
    private static let lead = [76, 0, 74, 72, 0, 74, 76, 0, 77, 0, 76, 74, 0, 72, 69, 0,
                               72, 0, 74, 76, 0, 79, 76, 0, 74, 0, 71, 74, 0, 79, 78, 0]

    private enum Wave { case square, triangle, saw }

    /// One turn of the loop; what sounds on past its end is at its beginning.
    public static func samples() -> [Float] {
        var out = [Float](repeating: 0, count: length)
        func note(_ midi: Int, at: Double, for seconds: Double, _ wave: Wave, _ volume: Double) {
            let start = Int(at * rate), n = Int(seconds * rate)
            guard n > 0 else { return }
            let turn = 440 * pow(2, Double(midi - 69) / 12) / rate
            let fade = pow(0.0008 / volume, 1 / Double(n))
            var (phase, gain) = (0.0, volume)
            for i in 0..<n {
                let x: Double = switch wave {
                case .square: phase < 0.5 ? 1 : -1
                case .triangle: 1 - 4 * abs(phase - 0.5)
                case .saw: 2 * phase - 1
                }
                out[(start + i) % length] += Float(x * gain)
                gain *= fade
                phase += turn
                if phase >= 1 { phase -= phase.rounded(.down) }
            }
        }
        for s in 0..<steps {
            let (at, chord) = (Double(s) * step, chords[s / 16])
            note(chord[s % 3] + 12, at: at, for: step * 0.95, .square, 0.035)
            if s % 4 == 0 { note(chord[0] - 12, at: at, for: step * 3, .triangle, 0.16) }
            if s % 4 == 2 { note(chord[0], at: at, for: step * 1.2, .triangle, 0.08) }
            if s % 2 == 0, lead[s / 2] != 0 { note(lead[s / 2], at: at, for: step * 2.4, .square, 0.045) }
            if s % 8 == 4 { note(100, at: at, for: 0.03, .saw, 0.05) }
        }
        return out
    }

    /// The bars under the logo: how loud 32 bands are at sample `at`, 0 to 14.
    public static func bars(_ samples: [Float], at: Int) -> [Int] {
        guard !samples.isEmpty, at >= 0 else { return [] }
        return (0..<32).map { bar in
            var (re, im) = (0.0, 0.0)
            for i in 0..<window.count {
                let x = Double(samples[(at + i) % samples.count]) * window[i]
                let turn = 2 * bar * i % window.count
                re += x * cosine[turn]
                im += x * cosine[(turn + window.count / 4) % window.count]
            }
            let loud = 20 * log10(max((re * re + im * im).squareRoot() / Double(window.count), 1e-9))
            return Int(min(max((loud + 100) / 70, 0), 1) * 14)
        }
    }

    private static let window: [Double] = (0..<256).map {
        let a = 2 * Double.pi * Double($0) / 256
        return 0.42 - 0.5 * cos(a) + 0.08 * cos(2 * a)
    }
    private static let cosine: [Double] = (0..<256).map { cos(2 * Double.pi * Double($0) / 256) }
}
