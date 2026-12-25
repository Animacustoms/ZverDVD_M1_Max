import AppKit
import ZverCore
import SwiftUI

/// The main window: the logo, the three modes, the settings a run gets, and Play. Its look, order and words are those of
/// the picture the owner approved on 25 December 2026.
struct MainView: View {
    @Bindable var model: LauncherModel
    var openAdvanced: () -> Void
    @State private var foldersOpen = false
    @State private var benchmarkOpen = false
    @Environment(\.accessibilityReduceMotion) private var still

    var body: some View {
        let t = model.t
        VStack(spacing: 0) {
            TitleBar(t: t)
            Logo(moving: model.idles && !still && Snapshot.folder == nil) { [music = model.music] in music.bars() }
            HStack(alignment: .top, spacing: 12) {
                Framed(title: t("main.mode")) { modes(t) }.frame(width: 270)
                Framed(title: t("main.settings")) { settings(t) }
            }
            .fixedSize(horizontal: false, vertical: true)
            .padding(.horizontal, 14).padding(.vertical, 12)
            serial(t)
            buttons(t)
        }
        .font(Look.font(12)).foregroundStyle(Look.text)
        .frame(width: 758)
        .background(Look.back)
        .overlay(Bevel())
        .clipShape(Cut(topRight: 34, bottomLeft: 34))
        .background(WindowFrame { model.windowSeen = $0 })
        .ignoresSafeArea()
        .preferredColorScheme(.dark)
        .environment(\.locale, model.lang.locale)
        .sheet(isPresented: $foldersOpen) { FoldersView(model: model) }
        .sheet(isPresented: $benchmarkOpen) { BenchmarkView(run: model.benchmark) }
        .onChange(of: model.playsMusic, initial: true) { model.music.set(model.playsMusic) }
    }

    // MARK: The modes

    private func modes(_ t: Loc) -> some View {
        VStack(spacing: 7) {
            ForEach(PlayMode.allCases, id: \.self) { m in
                let chosen = model.mode == m
                Button { model.mode = m } label: {
                    VStack(alignment: .leading, spacing: 1) {
                        Text(verbatim: m.title).font(Look.font(13)).foregroundStyle(chosen ? Look.color(0x140300) : Look.text)
                        Text(t("mode.\(m.rawValue).about")).font(Look.font(11)).foregroundStyle(chosen ? Look.color(0x2c0800) : Look.dim)
                    }
                }
                .buttonStyle(ModeButton(chosen: chosen))
                .accessibilityAddTraits(chosen ? .isSelected : [])
                .disabled(model.running || (m == .pro && !model.hasEco))
            }
        }
    }

    // MARK: The settings

    private func settings(_ t: Loc) -> some View {
        let locked = model.settings.playNow
        return VStack(alignment: .leading, spacing: 0) {
            row(t("main.render"), locked) {
                value(model.shownRender, locked) {
                    Button(model.ecoRender.map { t("graphics.output.script", $0) } ?? t("graphics.render.title_default")) { model.settings.renderSize = "" }
                    ForEach(model.renderOptions, id: \.self) { size in Button(size) { model.settings.renderSize = size } }
                }
            }
            .help(locked ? "" : t("graphics.render.experimental"))
            row(t("main.output"), locked) {
                value(model.shownOutput, locked) {
                    ForEach(LauncherModel.modes, id: \.self) { size in Button(size) { model.choose(output: size) } }
                }
            }
            row(t("main.framegen"), locked) {
                Button(t(model.frameGen ? "value.fg.on" : "value.fg.off")) { model.frameGen.toggle() }
                    .buttonStyle(ValueButton(kind: locked ? .locked : .open)).disabled(locked || model.running)
                    .accessibilityLabel(t("main.framegen")).accessibilityValue(t(model.frameGen ? "value.fg.on" : "value.fg.off"))
            }
            HStack {
                Text(verbatim: "HDR")
                Spacer()
                Button(t(model.hdr ? "value.hdr.on" : "value.hdr.off")) { model.hdr.toggle() }
                    .buttonStyle(ValueButton(kind: model.hdr ? .on : .off)).disabled(!model.hdrScreen || model.running)
                    .accessibilityLabel(Text(verbatim: "HDR")).accessibilityValue(t(model.hdr ? "value.hdr.on" : "value.hdr.off"))
            }
            .frame(height: 27)
            note(t)
            Text(lockText(t)).font(Look.font(11)).foregroundStyle(Look.dim).fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, minHeight: 32, alignment: .topLeading).padding(.top, 6)
        }
    }

    private func row(_ name: String, _ locked: Bool, @ViewBuilder _ value: () -> some View) -> some View {
        HStack {
            Text(name).foregroundStyle(locked ? Look.dim : Look.text)
            Spacer()
            value()
        }
        .frame(height: 23)
        .overlay(alignment: .bottom) {
            Line().stroke(Look.line, style: StrokeStyle(lineWidth: 1, dash: [1, 2])).frame(height: 1)
        }
    }

    @ViewBuilder
    private func value(_ shown: String, _ locked: Bool, @ViewBuilder _ choices: () -> some View) -> some View {
        if locked || Snapshot.folder != nil {
            // (A menu is not drawn off screen.)
            Button(shown) {}.buttonStyle(ValueButton(kind: locked ? .locked : .open)).disabled(locked && Snapshot.folder == nil)
        } else {
            Menu(shown, content: choices).menuStyle(.button).menuIndicator(.hidden)
                .buttonStyle(ValueButton(kind: .open)).disabled(model.running)
        }
    }

    /// Of HDR: that this screen has none, that it is off, or that it is recommended.
    private func note(_ t: Loc) -> some View {
        let (key, warns) = if !model.hdrScreen { ("hdr.note.screen", false) }
            else if !model.repo.isEmpty && !model.hasHDR { ("hdr.note.build", true) }
            else if model.settings.playNow && !model.hdr { ("hdr.note.off", true) }
            else { ("hdr.note.on", false) }
        return Text(t(key)).font(Look.font(11)).foregroundStyle(warns ? Look.color(0xffc3b0) : Look.text)
            .fixedSize(horizontal: false, vertical: true)
            .padding(.horizontal, 9).padding(.vertical, 7)
            .frame(maxWidth: .infinity, minHeight: 50, alignment: .topLeading)
            .background(Look.dark)
            .overlay(alignment: .leading) { (warns ? Look.claw : Look.amber).frame(width: 3) }
            .padding(.top, 5)
    }

    private func lockText(_ t: Loc) -> String {
        model.settings.playNow && model.playBase == .pro ? t("mode.play.note.small") : t("mode.\(model.mode.rawValue).note")
    }

    // MARK: The foot

    /// The run's settings in one line; after a run that failed, how it ended.
    private func serial(_ t: Loc) -> some View {
        HStack(spacing: 10) {
            Text(t("main.serial"))
            Text(model.failed ? model.lastExit ?? "" : model.serial)
                .font(Look.font(13)).tracking(model.failed ? 0 : 2).foregroundStyle(model.failed ? Look.claw : Look.amber)
                .lineLimit(1).minimumScaleFactor(0.6).textSelection(.enabled)
                .padding(.horizontal, 8).frame(maxWidth: .infinity).frame(height: 28)
                .background(Look.dark).overlay { Rectangle().strokeBorder(Look.edge) }
        }
        .padding(.horizontal, 14).padding(.bottom, 12)
    }

    private func buttons(_ t: Loc) -> some View {
        HStack(spacing: 8) {
            // While something is missing Play opens Folders, where it is named.
            Button(t(model.running ? "run.stop" : "run.play").uppercased(with: model.lang.locale)) {
                if model.running { model.stop() } else if model.canPlay { model.play() } else { foldersOpen = true }
            }
            .buttonStyle(PlayButton()).keyboardShortcut(model.running ? nil : .defaultAction)
            if !model.settings.playNow { Button(t("main.advanced"), action: openAdvanced) }
            // (Amber while there is something to see to there: a missing file, or a data folder with no saves.)
            Button(t("main.folders")) { foldersOpen = true }
                .buttonStyle(SteelButton(height: 34, mark: model.blockers.isEmpty && (model.saves ?? 0) > 0 ? Look.text : Look.amber))
            Button(t("main.benchmark")) { benchmarkOpen = true }.disabled(model.running)
            Button(t(model.settings.music ? "main.music.on" : "main.music.off")) { model.settings.music.toggle() }
        }
        .buttonStyle(SteelButton(height: 34))
        .padding(.leading, 40).padding(.trailing, 14).padding(.bottom, 14)
    }
}

private struct Line: Shape {
    func path(in r: CGRect) -> Path { Path { $0.move(to: CGPoint(x: r.minX, y: r.midY)); $0.addLine(to: CGPoint(x: r.maxX, y: r.midY)) } }
}

/// The window's own upper line: its buttons at the left, as macOS has them.
private struct TitleBar: View {
    var t: Loc
    @State private var over = false

    var body: some View {
        HStack(spacing: 14) {
            HStack(spacing: 7) {
                button(Look.claw, "xmark", t("window.close")) { $0.close() }
                button(Look.amber, "minus", t("window.minimise")) { $0.miniaturize(nil) }
                Look.color(0x4b5b62).frame(width: 13, height: 13).clipShape(Cut(topRight: 3, bottomLeft: 3)).accessibilityHidden(true)
            }
            .onHover { over = $0 }
            Text(verbatim: "ZverDVD 0.5").foregroundStyle(Look.amber)
            Stripes().fill(Look.claw).opacity(0.55).frame(height: 7).padding(.trailing, 34)
        }
        .padding(.horizontal, 10).frame(height: 24)
        .background(LinearGradient(colors: [Look.color(0x1c272d), Look.color(0x0c1215)], startPoint: .top, endPoint: .bottom))
        .overlay(alignment: .bottom) { Look.shade.frame(height: 1) }
    }

    private func button(_ c: Color, _ symbol: String, _ name: String, _ act: @escaping (NSWindow) -> Void) -> some View {
        Button { if let w = NSApp.windows.first(where: { $0.identifier?.rawValue.hasPrefix("main") == true }) ?? NSApp.keyWindow { act(w) } } label: {
            Image(systemName: symbol).font(.system(size: 8, weight: .bold)).foregroundStyle(over ? Look.color(0x1a0500) : .clear)
                .frame(width: 13, height: 13).background(c).clipShape(Cut(topRight: 3, bottomLeft: 3))
        }
        .buttonStyle(.plain).accessibilityLabel(name).help(name)
    }
}

/// The warning stripes beside the title.
private struct Stripes: Shape {
    func path(in r: CGRect) -> Path {
        Path { p in
            for x in stride(from: r.minX, to: r.maxX - 11, by: 13.4) {
                p.addLines([CGPoint(x: x + 4.9, y: r.minY), CGPoint(x: x + 11, y: r.minY), CGPoint(x: x + 6.1, y: r.maxY), CGPoint(x: x, y: r.maxY)])
                p.closeSubpath()
            }
        }
    }
}
