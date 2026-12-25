import ZverCore
import SwiftUI

/// "Folders": the checkout, the game and its data, what a run still lacks, and the run itself (its command, its log).
struct FoldersView: View {
    @Bindable var model: LauncherModel
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        let t = model.t
        VStack(alignment: .leading, spacing: 12) {
            GroupBox(t("main.folders")) { paths(t) }
            GroupBox(t("run.title")) { run(t) }
            HStack {
                Button(t("run.open_logs")) { model.openLogs() }
                Button(t("run.copy_command")) { model.copyCommand() }
                Spacer()
                Button(t("bench.close")) { dismiss() }.keyboardShortcut(.defaultAction)
            }
        }
        .padding(16)
        .frame(width: 730)
        .keygen()
        .environment(\.locale, model.lang.locale)
    }

    private func paths(_ t: Loc) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            PathRow(t: t, title: t("main.repo"), path: Binding(get: { model.settings.repoRoot }, set: { model.settings.repoRoot = $0; model.reloadCatalog() }),
                    wine: "", placeholder: t("main.repo.placeholder")) {
                model.choose(file: false, start: model.settings.repoRoot)
            }
            PathRow(t: t, title: t("main.game"), path: $model.settings.exePath, wine: model.exeWine, placeholder: t("paths.exe.placeholder")) {
                model.choose(file: true, start: model.settings.exePath, types: ["exe"])
            }
            // The data folder (the saves), with the folder a run would really use and the saves found there, so that a
            // run does not start the game from its beginning unnoticed.
            PathRow(t: t, title: t("main.data"), path: $model.settings.dataDir,
                    wine: model.settings.dataDir.isEmpty ? "" : Wine.path(model.settings.dataDir, prefix: model.prefix),
                    placeholder: t("paths.data.placeholder")) {
                model.choose(file: false, start: model.settings.dataDir)
            }
            if let n = model.saves, n > 0 {
                Text(t("main.data.note", model.dataFolder, n)).font(.caption).foregroundStyle(Look.dim).fixedSize(horizontal: false, vertical: true)
            } else {
                Text(t("main.data.none", model.dataFolder)).font(.caption).foregroundStyle(Look.amber).fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func run(_ t: Loc) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(model.checks) { c in
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Image(systemName: c.ok ? "checkmark.circle.fill" : (c.warning ? "exclamationmark.triangle.fill" : "xmark.circle.fill"))
                        .foregroundStyle(c.ok ? .green : (c.warning ? Look.amber : Look.claw))
                    Text(c.name).frame(width: 190, alignment: .leading)
                    Text(c.detail).foregroundStyle(c.ok ? Look.dim : Look.text).lineLimit(c.ok ? 1 : 3).truncationMode(.middle)
                }
            }
            if let e = model.lastExit { Text(e).foregroundStyle(model.failed ? Look.claw : Look.dim) }
            Text(t("main.profile.note", ScriptProfile.title(model.profile), model.scriptValues.count))
                .font(.caption).foregroundStyle(Look.dim).fixedSize(horizontal: false, vertical: true)
            // (Only said: the mode is never changed for anyone.)
            if model.hasEco, model.mode != .pro, ScriptProfile.suggestsEco(memory: model.mac.memoryBytes) {
                Text(t("main.profile.suggest", Int(model.mac.memoryBytes / 1_073_741_824)))
                    .font(.caption).foregroundStyle(Look.amber).fixedSize(horizontal: false, vertical: true)
            }
            ScrollView {
                Text(model.command).font(.system(.caption, design: .monospaced)).textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true).frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(height: 76).padding(6).background(Look.dark)
            if !model.output.isEmpty { log }
        }
    }

    /// The run's output.
    private var log: some View {
        ScrollViewReader { proxy in
            ScrollView {
                Text(model.output.suffix(200).joined(separator: "\n"))
                    .font(.system(.caption2, design: .monospaced)).textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                Color.clear.frame(height: 1).id("end")
            }
            .frame(height: 110).padding(6).background(Look.dark)
            .onChange(of: model.output.count) { proxy.scrollTo("end") }
        }
    }
}
