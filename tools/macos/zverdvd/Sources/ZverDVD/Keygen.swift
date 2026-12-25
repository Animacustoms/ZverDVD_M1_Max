import AppKit
import SwiftUI

/// The windows' look: that of the key generators of the 2000s. Colours, shapes and styles only.
enum Look {
    static let back = color(0x080c0f), steel = color(0x141d22), edge = color(0x33464f), dark = color(0x030506)
    static let amber = color(0xffb52e), claw = color(0xff3b14), text = color(0xe3ecee), dim = color(0x8a9ba2)
    static let line = color(0x26343b), shade = color(0x020709)

    static func color(_ rgb: UInt32) -> Color {
        Color(.sRGB, red: Double(rgb >> 16 & 255) / 255, green: Double(rgb >> 8 & 255) / 255, blue: Double(rgb & 255) / 255)
    }

    /// Monaco comes with macOS (nothing of it is in the app) and has the Cyrillic letters.
    static func font(_ size: CGFloat) -> Font { .custom("Monaco", fixedSize: size) }
}

/// A rectangle with corners cut off.
struct Cut: Shape {
    var topLeft: CGFloat = 0, topRight: CGFloat = 0, bottomRight: CGFloat = 0, bottomLeft: CGFloat = 0

    func path(in r: CGRect) -> Path {
        Path { p in
            p.addLines([
                CGPoint(x: r.minX + topLeft, y: r.minY), CGPoint(x: r.maxX - topRight, y: r.minY),
                CGPoint(x: r.maxX, y: r.minY + topRight), CGPoint(x: r.maxX, y: r.maxY - bottomRight),
                CGPoint(x: r.maxX - bottomRight, y: r.maxY), CGPoint(x: r.minX + bottomLeft, y: r.maxY),
                CGPoint(x: r.minX, y: r.maxY - bottomLeft), CGPoint(x: r.minX, y: r.minY + topLeft),
            ])
            p.closeSubpath()
        }
    }
}

/// The Play button's shape.
struct Slant: Shape {
    func path(in r: CGRect) -> Path {
        Path { p in
            p.addLines([CGPoint(x: r.minX + 14, y: r.minY), CGPoint(x: r.maxX, y: r.minY),
                        CGPoint(x: r.maxX - 14, y: r.maxY), CGPoint(x: r.minX, y: r.maxY)])
            p.closeSubpath()
        }
    }
}

/// The light along a raised piece's upper and left edge.
struct Bevel: View {
    var light: Color = Look.edge

    var body: some View {
        ZStack(alignment: .topLeading) {
            light.frame(height: 1).frame(maxHeight: .infinity, alignment: .top)
            light.frame(width: 1).frame(maxWidth: .infinity, alignment: .leading)
        }
        .allowsHitTesting(false)
    }
}

/// A button's answer to the pointer and to a press; dimmed while it cannot be pressed, unless its own look says so.
private struct Pressed: ViewModifier {
    var down: Bool
    var dims = true
    @State private var over = false
    @Environment(\.isEnabled) private var enabled

    func body(content: Content) -> some View {
        content
            .brightness(over && enabled ? 0.08 : 0)
            .offset(x: down ? 1 : 0, y: down ? 1 : 0)
            .opacity(enabled || !dims ? 1 : 0.45)
            .onHover { over = $0 }
    }
}

struct SteelButton: ButtonStyle {
    var height: CGFloat = 26
    var mark: Color = Look.text

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Look.font(12)).foregroundStyle(mark).lineLimit(1)
            .padding(.horizontal, 14).frame(height: height)
            .background(Look.steel).overlay(Bevel().padding(1)).border(Look.shade)
            .contentShape(Rectangle())
            .modifier(Pressed(down: configuration.isPressed))
    }
}

struct PlayButton: ButtonStyle {
    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Look.font(15)).tracking(6).foregroundStyle(.white).lineLimit(1).minimumScaleFactor(0.6)
            .padding(.horizontal, 18).frame(maxWidth: .infinity).frame(height: 34)
            .background(LinearGradient(colors: [Look.color(0xff5a2e), Look.color(0xc42404)], startPoint: .top, endPoint: .bottom))
            .overlay(alignment: .top) { Look.color(0xffb48f).frame(height: 1) }
            .clipShape(Slant()).contentShape(Slant())
            .modifier(Pressed(down: configuration.isPressed))
    }
}

struct ModeButton: ButtonStyle {
    var chosen: Bool

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .padding(.horizontal, 9).padding(.vertical, 7)
            .frame(maxWidth: .infinity, minHeight: 48, alignment: .leading)
            .background(chosen ? Look.claw : Look.steel)
            .overlay(Bevel(light: chosen ? Look.color(0xff9a80) : Look.edge).padding(1)).border(Look.shade)
            .clipShape(Cut(topRight: 11)).contentShape(Rectangle())
            .modifier(Pressed(down: configuration.isPressed))
    }
}

/// A value in the settings' right column.
struct ValueButton: ButtonStyle {
    enum Kind { case open, locked, on, off }
    var kind: Kind

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(Look.font(12)).lineLimit(1).minimumScaleFactor(0.7)
            .foregroundStyle(kind == .on ? Look.color(0x1a0f00) : kind == .off ? Look.amber : kind == .locked ? Look.dim : Look.text)
            .padding(.horizontal, 8).frame(width: 132, height: 19)
            .background(kind == .on ? Look.amber : kind == .locked ? .clear : Look.dark)
            .overlay {
                Rectangle().strokeBorder(kind == .on || kind == .off ? Look.amber : Look.line,
                                         style: StrokeStyle(lineWidth: 1, dash: kind == .locked ? [3, 3] : []))
            }
            .contentShape(Rectangle())
            .modifier(Pressed(down: configuration.isPressed, dims: kind != .locked))
    }
}

/// A frame with its title in the upper line ("// Mode").
struct Framed<Content: View>: View {
    var title: String
    @ViewBuilder var content: Content

    var body: some View {
        content
            .padding(.horizontal, 10).padding(.top, 14).padding(.bottom, 10)
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .overlay { Rectangle().strokeBorder(Look.edge) }
            .overlay(alignment: .topLeading) {
                Text(verbatim: "// " + title).font(Look.font(12)).foregroundStyle(Look.claw)
                    .padding(.horizontal, 6).background(Look.back).offset(x: 10, y: -8)
                    .accessibilityAddTraits(.isHeader)
            }
            .padding(.top, 8)
    }
}

/// The boxes of Advanced, Folders and Extra flags in the same frame.
struct FramedBox: GroupBoxStyle {
    func makeBody(configuration: Configuration) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            configuration.label.foregroundStyle(Look.claw)
            configuration.content
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .overlay { Rectangle().strokeBorder(Look.edge) }
    }
}

extension View {
    /// The look for a window or a sheet other than the main one.
    func keygen() -> some View {
        self.font(Look.font(12)).foregroundStyle(Look.text).tint(Look.claw)
            .groupBoxStyle(FramedBox()).buttonStyle(SteelButton(height: 22))
            .background(Look.back)
            .preferredColorScheme(.dark)
    }
}

/// The main window itself: no system frame, only what is drawn, and moved by any place of it that is no control. Tells
/// whether it can be seen.
struct WindowFrame: NSViewRepresentable {
    var seen: (Bool) -> Void

    final class Probe: NSView {
        var seen: (Bool) -> Void = { _ in }
        private var watches: [NSObjectProtocol] = []

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            watches.forEach(NotificationCenter.default.removeObserver)
            watches = []
            guard let window, Snapshot.folder == nil else { return }
            window.styleMask.insert(.fullSizeContentView)
            window.styleMask.remove(.resizable)
            window.titlebarAppearsTransparent = true
            window.titleVisibility = .hidden
            for b in [NSWindow.ButtonType.closeButton, .miniaturizeButton, .zoomButton] { window.standardWindowButton(b)?.isHidden = true }
            window.isOpaque = false
            window.backgroundColor = .clear
            window.isMovableByWindowBackground = true
            window.collectionBehavior.insert(.fullScreenNone)
            let tell = { [weak self, weak window] in
                guard let self, let window else { return }
                self.seen(window.occlusionState.contains(.visible) && !window.isMiniaturized)
            }
            for name in [NSWindow.didChangeOcclusionStateNotification, NSWindow.didMiniaturizeNotification, NSWindow.didDeminiaturizeNotification] {
                watches.append(NotificationCenter.default.addObserver(forName: name, object: window, queue: .main) { _ in tell() })
            }
        }

        deinit { watches.forEach(NotificationCenter.default.removeObserver) }
    }

    func makeNSView(context: Context) -> Probe {
        let v = Probe()
        v.seen = seen
        return v
    }

    func updateNSView(_ v: Probe, context: Context) { v.seen = seen }
}
