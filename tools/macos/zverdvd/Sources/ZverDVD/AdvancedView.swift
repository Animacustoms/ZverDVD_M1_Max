import ZverCore
import SwiftUI

/// Everything beside the main screen, for Max and Pro: the pad, the console, the sizes, the folders of the caches and of
/// Wine, the presets and the profile's list. "i just want to play now" takes none of it, and the window is then locked.
struct AdvancedView: View {
    @Bindable var model: LauncherModel
    var openFlags: () -> Void

    var body: some View {
        let t = model.t
        VStack(alignment: .leading, spacing: 12) {
            MacHeader(mac: model.mac, t: t)
            if model.settings.playNow {
                Text(t("advanced.locked", PlayMode.play.title)).foregroundStyle(Look.amber).fixedSize(horizontal: false, vertical: true)
            }
            HStack(alignment: .top, spacing: 12) {
                VStack(alignment: .leading, spacing: 12) {
                    GroupBox("DualSense") {
                        Toggle(t("advanced.dualsense"), isOn: $model.settings.dualSense).help(t("main.dualsense.help"))
                            .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    consoleBox(t)
                    graphicsBox(t)
                    TimeStepBox(model: model)
                }
                .frame(width: 450)
                VStack(alignment: .leading, spacing: 12) {
                    pathsBox(t)
                    presetBox(t)
                    profileBox(t)
                }
            }
            .disabled(model.settings.playNow)
        }
        .padding(16)
        .frame(minWidth: 1000)
        .keygen()
        .environment(\.locale, model.lang.locale)
    }

    /// What the script sets by itself on this Mac: the profile's list (the file the script reads) and the
    /// script's rules, every switch with its value, to be seen. A test compares it with a dry run of the script.
    private func profileBox(_ t: Loc) -> some View {
        GroupBox(t("main.profile.title", ScriptProfile.title(model.profile), model.scriptValues.count)) {
            ScrollView {
                Text(model.scriptValues.sorted { $0.key < $1.key }.map { "\($0.key)=\($0.value)" }.joined(separator: "\n"))
                    .font(.system(.caption2, design: .monospaced))
                    .textSelection(.enabled)
                    .lineLimit(nil)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(height: 150)
        }
    }

    // MARK: Console

    private func consoleBox(_ t: Loc) -> some View {
        GroupBox(t("console.title")) {
            VStack(alignment: .leading, spacing: 6) {
                Picker("", selection: $model.settings.console) {
                    Text("Xbox Series S").tag("series-s")
                    Text("Xbox Series X").tag("series-x")
                }
                .pickerStyle(.radioGroup)
                .horizontalRadioGroupLayout()
                .labelsHidden()
                Text(t(model.settings.console == "series-x" ? "console.note.x" : "console.note.s"))
                    .font(.caption).foregroundStyle(model.settings.console == "series-x" ? Look.amber : Look.dim)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: Graphics

    private func graphicsBox(_ t: Loc) -> some View {
        GroupBox(t("graphics.title")) {
            Grid(alignment: .leading, horizontalSpacing: 8, verticalSpacing: 6) {
                GridRow {
                    Text(t("graphics.output"))
                    Picker("", selection: $model.settings.output) {
                        Text(t("graphics.output.script", model.scriptOutput)).tag("")
                        ForEach(LauncherModel.modes, id: \.self) { Text($0).tag($0) }
                    }
                    .labelsHidden()
                    .help(t("graphics.output.help"))
                }
                GridRow {
                    Text(t("graphics.ui"))
                    Picker("", selection: $model.settings.uiSize) {
                        Text(model.scriptValues["VICTORY_UI_SIZE"].map { t("graphics.output.script", $0) } ?? t("graphics.ui.unset")).tag("")
                        ForEach(LauncherModel.modes, id: \.self) { Text($0).tag($0) }
                    }
                    .labelsHidden()
                    .help(t("graphics.ui.help"))
                }
                GridRow {
                    Text(t("graphics.render"))
                    Picker("", selection: $model.settings.renderSize) {
                        Text(model.ecoRender.map { t("graphics.output.script", $0) } ?? t("graphics.render.title_default")).tag("")
                        ForEach(model.renderOptions, id: \.self) { Text($0).tag($0) }
                    }
                    .labelsHidden()
                    .help(t("graphics.render.help"))
                }
                GridRow {
                    Color.clear.frame(width: 1, height: 1)
                    Text(t("graphics.render.experimental"))
                        .font(.caption).foregroundStyle(Look.amber).fixedSize(horizontal: false, vertical: true)
                }
                GridRow {
                    Text(t("graphics.textures"))
                    Picker("", selection: $model.settings.mipDrop) {
                        Text(t("graphics.output.script", model.scriptMipDrop)).tag("")
                        Text(t("graphics.textures.0")).tag("0")
                        Text(t("graphics.textures.1")).tag("1")
                        Text(t("graphics.textures.2")).tag("2")
                        Text(t("graphics.textures.3")).tag("3")
                    }
                    .labelsHidden()
                    .help(t("graphics.textures.help"))
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: Paths

    private func pathsBox(_ t: Loc) -> some View {
        GroupBox(t("paths.title")) {
            VStack(alignment: .leading, spacing: 8) {
                PathRow(t: t, title: t("paths.cache"), path: $model.settings.cacheDir,
                        wine: model.settings.cacheDir.isEmpty ? "" : Wine.path(model.settings.cacheDir, prefix: model.prefix),
                        placeholder: t("paths.cache.placeholder")) {
                    model.choose(file: false, start: model.settings.cacheDir)
                }
                Text(t("paths.cache.note")).font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                // The Metal cache of the bridge (VICTORY_METAL_CACHE): a folder kept between runs.
                PathRow(t: t, title: t("paths.metal_cache"), path: $model.settings.metalCacheDir, wine: "",
                        placeholder: t("paths.metal_cache.placeholder")) {
                    model.choose(file: false, start: model.settings.metalCacheDir)
                }
                Text(metalCacheNote(t)).font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                // The Wine prefix: the one a run uses is named, and whether it is there yet.
                PathRow(t: t, title: t("paths.prefix"), path: $model.settings.winePrefix, wine: "",
                        placeholder: t("paths.prefix.placeholder")) {
                    model.choose(file: false, start: model.settings.winePrefix)
                }
                Text(t(model.prefixExists ? "paths.prefix.note" : "paths.prefix.new", model.prefix))
                    .font(.caption).foregroundStyle(model.prefixExists ? Look.dim : Look.amber)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    /// Where the bridge's Metal cache is: the folder chosen, the launcher's own, or the cache folder above.
    private func metalCacheNote(_ t: Loc) -> String {
        if !model.settings.metalCacheDir.isEmpty { return t("paths.metal_cache.note") }
        return EnvBuilder.bridgeUsesCaches(of: model.settings, prefix: model.prefix)
            ? t("paths.metal_cache.in_caches") : t("paths.metal_cache.default", EnvBuilder.metalCacheDefault)
    }

    // MARK: Preset

    private func presetBox(_ t: Loc) -> some View {
        GroupBox(t("preset.title")) {
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Picker("", selection: Binding(get: { model.currentPreset }, set: { model.apply(preset: $0) })) {
                        ForEach(model.catalog?.presets ?? [], id: \.id) { Text($0.title(model.lang)).tag($0.id) }
                    }
                    .labelsHidden()
                    .frame(width: 220)
                    Button(t("preset.extra_flags"), action: openFlags)
                    Spacer()
                    Text(t("preset.count", model.settings.flags.count)).font(.caption).foregroundStyle(.secondary)
                }
                if let p = model.catalog?.preset(model.currentPreset) {
                    Text(p.description(model.lang)).font(.caption).fixedSize(horizontal: false, vertical: true)
                    if p.provisional {
                        Label(t("preset.provisional"), systemImage: "exclamationmark.triangle")
                            .font(.caption).foregroundStyle(Look.amber)
                    }
                }
                ForEach(model.warnings.filter { !$0.info }.prefix(3)) { w in
                    Label(w.message, systemImage: "exclamationmark.octagon").font(.caption).foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                }
                ForEach(model.warnings.filter { $0.info && $0.message == t("warning.series_x") }) { w in
                    Label(w.message, systemImage: "info.circle").font(.caption).foregroundStyle(Look.amber)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let err = model.catalogError { Text(err).font(.caption).foregroundStyle(.red) }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }
}

struct PathRow: View {
    var t: Loc
    var title: String
    @Binding var path: String
    var wine: String
    var placeholder: String
    var choose: () -> String?

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack {
                Text(title).frame(width: 100, alignment: .leading)
                TextField(placeholder, text: $path).textFieldStyle(.roundedBorder)
                Button(t("paths.choose")) { if let p = choose() { path = p } }
                Button { path = "" } label: { Image(systemName: "xmark.circle") }
                    .buttonStyle(.borderless).disabled(path.isEmpty).help(t("paths.clear"))
            }
            if !wine.isEmpty {
                Text("Wine: \(wine)").font(.system(.caption, design: .monospaced)).foregroundStyle(.secondary)
                    .padding(.leading, 108).lineLimit(1).truncationMode(.middle)
            }
        }
    }
}

struct MacHeader: View {
    var mac: MacInfo
    var t: Loc

    var body: some View {
        HStack(alignment: .center, spacing: 14) {
            Image(systemName: "laptopcomputer").font(.system(size: 34)).foregroundStyle(.secondary)
            VStack(alignment: .leading, spacing: 3) {
                Text(mac.model).font(Look.font(16))
                    .help("IORegistry product-name: «\(mac.modelRaw)», \(mac.identifier)")
                Text(line1).font(.callout)
                Text(line2).font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding(10)
        .background(Look.steel)
    }

    private func gib(_ bytes: UInt64) -> String { t("mac.gib", t.number(Double(bytes) / 1_073_741_824, fraction: 1)) }

    private var line1: String {
        let cpu: String
        if let p = mac.performanceCores, let e = mac.efficiencyCores {
            cpu = t("mac.cpu", p + e, p, e)
        } else {
            cpu = "CPU"
        }
        let gpu = mac.gpuCores.map { t("mac.gpu", $0) } ?? t("mac.gpu.unknown")
        return [mac.chip, cpu, gpu, t("mac.memory", gib(mac.memoryBytes)), mac.macOS].joined(separator: " · ")
    }

    private var line2: String {
        t("mac.metal", mac.metalName, mac.workingSetBytes.map(gib) ?? "?")
    }
}
