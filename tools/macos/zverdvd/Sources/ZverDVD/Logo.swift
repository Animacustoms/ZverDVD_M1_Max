import SwiftUI

/// The logo: letters of our own on a 5 by 7 grid, three claw marks, stars, and the music's bars. Drawn at 379 by 88 and
/// shown twice that size. It moves only while `moving`; else it is one still picture, with the claw marks whole.
struct Logo: View {
    var moving: Bool
    /// The music's bars now (none: no music).
    var bars: () -> [Int]
    @State private var began = Date()

    var body: some View {
        TimelineView(.animation(minimumInterval: 1 / 30, paused: !moving)) { line in
            Canvas(opaque: true) { g, _ in
                g.scaleBy(x: 2, y: 2)
                Self.draw(&g, at: moving ? line.date.timeIntervalSince(began) : nil, bars: moving ? bars() : [])
            }
        }
        .frame(width: CGFloat(Self.width * 2), height: CGFloat(Self.height * 2))
        .overlay(alignment: .bottom) { Look.claw.frame(height: 2) }
        .accessibilityElement().accessibilityLabel(Text(verbatim: "ZverDVD"))
    }

    static let width = 379, height = 88
    private static let cell = 6
    private static let word = Array("ZVERDVD")
    private static let glyphs: [Character: [String]] = [
        "Z": ["11111", "00001", "00010", "00100", "01000", "10000", "11111"],
        "V": ["10001", "10001", "10001", "10001", "01010", "01010", "00100"],
        "E": ["11111", "10000", "10000", "11110", "10000", "10000", "11111"],
        "R": ["11110", "10001", "10001", "11110", "10100", "10010", "10001"],
        "D": ["11110", "10001", "10001", "10001", "10001", "10001", "11110"],
    ]
    private static let rows: [Color] = [0xffffff, 0xd5dfe2, 0x93a5ac, 0x4c5d65, 0xff7a52, 0xff3b14, 0xa81c02].map(Look.color)
    private static let stars: [(x: Double, y: Int, z: Double)] = (0..<110).map { i in
        let x = (Double(i) * 97.3).truncatingRemainder(dividingBy: Double(width))
        let y = (Double(i) * 53.7).truncatingRemainder(dividingBy: Double(height))
        return (x, Int(y), 0.2 + Double(i % 7) / 7)
    }

    /// `at`: seconds since the window opened; nil: standing still.
    private static func draw(_ g: inout GraphicsContext, at: Double?, bars: [Int]) {
        let t = at ?? 0
        func fill(_ x: Int, _ y: Int, _ w: Int, _ h: Int, _ c: Color) {
            g.fill(Path(CGRect(x: x, y: y, width: w, height: h)), with: .color(c))
        }
        fill(0, 0, width, height, Look.color(0x040b0f))
        for s in stars {
            var x = (s.x - t * 30 * s.z).truncatingRemainder(dividingBy: Double(width))
            if x < 0 { x += Double(width) }
            fill(Int(x), s.y, s.z > 0.8 ? 2 : 1, 1, Look.color(s.z > 0.8 ? 0xd8ecf0 : s.z > 0.5 ? 0x5f8995 : 0x234a57))
        }
        // The claws are drawn down once, one after another.
        let p = at == nil ? 1 : min(1, t * 2.4)
        for (x, share) in [(322, p), (346, max(0, p * 1.15 - 0.15)), (370, max(0, p * 1.3 - 0.3))] {
            for i in 0..<min(height, Int((Double(height) * share).rounded(.up))) {
                let swell = 10 * sin(Double.pi * Double(i) / 88), ragged = Double(i * 7 % 5) * 0.5
                let w = max(1, Int((swell + ragged - 1).rounded()))
                let a = Int((Double(x) - Double(i) * 0.55).rounded())
                fill(a, i, w, 1, Look.claw)
                fill(a, i, 1, 1, Look.color(0xffd9cc))
                fill(a + w, i, 2, 1, Look.color(0x6b1202))
            }
        }
        // Now and then one row of the letters slips aside; a light runs over them.
        let beat = t.truncatingRemainder(dividingBy: 3.4)
        let slips = at != nil && t > 1 && beat < 0.16
        let slipped = slips ? Int(beat * 40) % 7 : -1
        let slip = slips ? (Int(beat * 90) % 2 != 0 ? 9 : -7) : 0
        let light = at == nil ? -1000 : (t * 160).truncatingRemainder(dividingBy: Double(width + 260)) - 60
        var left = 24
        for letter in word {
            for (j, row) in (glyphs[letter] ?? []).enumerated() {
                for (i, dot) in row.enumerated() where dot == "1" {
                    let x = left + i * cell + (6 - j) + (j == slipped ? slip : 0), y = 20 + j * cell
                    fill(x + 2, y + 2, cell, cell, Look.color(0x02060a))
                    fill(x, y, cell, cell, abs(Double(x + j * cell) - light) < 9 ? .white : rows[j])
                    fill(x, y, cell, 1, .white.opacity(0.25))
                }
            }
            left += 6 * cell + 3
        }
        for (i, h) in bars.enumerated() where h > 0 { fill(4 + i * 3, height - h, 2, h, Look.amber) }
    }
}
