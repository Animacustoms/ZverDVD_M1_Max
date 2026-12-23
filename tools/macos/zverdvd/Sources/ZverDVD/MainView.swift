import ZverCore
import SwiftUI

struct MainView: View {
    @Bindable var model: LauncherModel
    var openFlags: () -> Void
    @State private var benchmarkOpen = false

    var body: some View {
        let t = model.t
        VStack(alignment: .leading, spacing: 12) {
            MacHeader(mac: model.mac, t: t)
            simpleBox(t)
            runBox(t)
            // Everything else: closed unless opened, and what it holds overrides the profile only where set.
            DisclosureGroup(t("main.advanced"), isExpanded: $model.settings.advancedOpen) {
                VStack(alignment: .leading, spacing: 12) {
                    HStack(alignment: .top, spacing: 12) {
                        VStack(alignment: .leading, spacing: 12) {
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
                    logBox(t)
                }
                .padding(.top, 8)
            }
        }
        .padding(16)
        .frame(minWidth: 1000)
        .environment(\.locale, model.lang.locale)
        .sheet(isPresented: $benchmarkOpen) { BenchmarkView(run: model.benchmark) }
    }

    // MARK: The simple screen

    /// The two folders, the picture's size and the pad: all a run needs.
    private func simpleBox(_ t: Loc) -> some View {
        GroupBox {
            VStack(alignment: .leading, spacing: 8) {
                PathRow(t: t, title: t("main.repo"), path: Binding(get: { model.settings.repoRoot }, set: { model.settings.repoRoot = $0; model.reloadCatalog() }),
                        wine: "", placeholder: t("main.repo.placeholder")) {
                    model.choose(file: false, start: model.settings.repoRoot)
                }
                PathRow(t: t, title: t("main.game"), path: $model.settings.exePath, wine: model.exeWine,
                        placeholder: t("paths.exe.placeholder")) {
                    model.choose(file: true, start: model.settings.exePath, types: ["exe"])
                }
                // The data folder (the saves): on the main screen, with the folder a run would really use and the
                // saves found there, so that a run does not start the game from its beginning unnoticed.
                PathRow(t: t, title: t("main.data"), path: $model.settings.dataDir,
                        wine: model.settings.dataDir.isEmpty ? "" : Wine.path(model.settings.dataDir, prefix: model.prefix),
                        placeholder: t("paths.data.placeholder")) {
                    model.choose(file: false, start: model.settings.dataDir)
                }
                if let n = model.saves, n > 0 {
                    Text(t("main.data.note", model.dataFolder, n))
                        .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                } else {
                    Text(t("main.data.none", model.dataFolder))
                        .font(.caption).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
                }
                if model.hasEco { profileChoice(t) }
                HStack(spacing: 16) {
                    Picker(t("main.resolution"), selection: Binding(get: { model.resolution }, set: { model.resolution = $0 })) {
                        Text("1080p").tag("1080p")
                        Text("720p").tag("720p")
                        if model.resolution == "other" { Text(model.effectiveOutput).tag("other") }
                    }
                    .pickerStyle(.segmented)
                    .frame(width: 300)
                    Toggle("DualSense", isOn: $model.settings.dualSense)
                        .help(t("main.dualsense.help"))
                    if model.hasHDR {
                        Toggle("HDR", isOn: Binding(get: { model.hdr }, set: { model.hdr = $0 }))
                            .disabled(!model.hdrScreen)
                            .help(t("main.hdr.help"))
                        if !model.hdrScreen {
                            Text(t("main.hdr.none")).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    Spacer()
                }
                Text(model.isEco ? t("main.resolution.note.eco", model.effectiveOutput, model.ecoRender ?? "?")
                    : t(model.resolution == "720p" ? "main.resolution.note.720" : "main.resolution.note.1080"))
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
                Text(t("main.profile.note", ScriptProfile.title(model.profile), model.scriptValues.count))
                    .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    /// Max (zverdvd) or Pro (zverdvd_eco), with the description of the one chosen under it: Max until the other is
    /// chosen, on every Mac. One with 16 GB or less is told of Pro; nothing is switched for it.
    @ViewBuilder
    private func profileChoice(_ t: Loc) -> some View {
        Picker(t("main.profile"), selection: Binding(get: { model.profile }, set: { model.settings.profile = $0 })) {
            ForEach(ScriptProfile.names, id: \.self) { Text(ScriptProfile.title($0)).tag($0) }
        }
        .pickerStyle(.segmented)
        .frame(width: 300)
        .help(t("main.profile.help"))
        Text(t(ScriptProfile.aboutKey(model.profile)))
            .font(.caption).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
        if !model.isEco, ScriptProfile.suggestsEco(memory: model.mac.memoryBytes) {
            Text(t("main.profile.suggest", Int(model.mac.memoryBytes / 1_073_741_824)))
                .font(.caption).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
        }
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
                    .font(.caption).foregroundStyle(model.settings.console == "series-x" ? .orange : .secondary)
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
                        .font(.caption).foregroundStyle(.orange).fixedSize(horizontal: false, vertical: true)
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
                    .font(.caption).foregroundStyle(model.prefixExists ? Color.secondary : Color.orange)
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
                            .font(.caption).foregroundStyle(.orange)
                    }
                }
                ForEach(model.warnings.filter { !$0.info }.prefix(3)) { w in
                    Label(w.message, systemImage: "exclamationmark.octagon").font(.caption).foregroundStyle(.red)
                        .fixedSize(horizontal: false, vertical: true)
                }
                ForEach(model.warnings.filter { $0.info && $0.message == t("warning.series_x") }) { w in
                    Label(w.message, systemImage: "info.circle").font(.caption).foregroundStyle(.orange)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if let err = model.catalogError { Text(err).font(.caption).foregroundStyle(.red) }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: Run

    private func runBox(_ t: Loc) -> some View {
        GroupBox(t("run.title")) {
            VStack(alignment: .leading, spacing: 8) {
                HStack(alignment: .top, spacing: 16) {
                    VStack(alignment: .leading, spacing: 2) {
                        ForEach(model.checks) { c in
                            HStack(alignment: .firstTextBaseline, spacing: 6) {
                                Image(systemName: c.ok ? "checkmark.circle.fill" : (c.warning ? "exclamationmark.triangle.fill" : "xmark.circle.fill"))
                                    .foregroundStyle(c.ok ? .green : (c.warning ? .orange : .red))
                                Text(c.name).frame(width: 190, alignment: .leading)
                                Text(c.detail).foregroundStyle(.secondary).lineLimit(1).truncationMode(.middle)
                            }
                            .font(.callout)
                        }
                    }
                    Spacer()
                    VStack(alignment: .trailing, spacing: 6) {
                        HStack {
                            Button(model.running ? t("run.running") : t("run.play")) { model.play() }
                                .keyboardShortcut(.defaultAction)
                                .disabled(!model.canPlay)
                            Button(t("run.stop")) { model.stop() }.disabled(!model.running)
                        }
                        Button(t("bench.button")) { benchmarkOpen = true }.disabled(model.running)
                        HStack {
                            Button(t("run.open_logs")) { model.openLogs() }
                            Button(t("run.copy_command")) { model.copyCommand() }
                        }
                        if let reason = model.blockers.first, !model.running {
                            Text(t("run.blocked", reason.name, reason.detail)).font(.caption).foregroundStyle(.red)
                                .frame(maxWidth: 340, alignment: .trailing).multilineTextAlignment(.trailing)
                        }
                        if let e = model.lastExit { Text(e).font(.caption).foregroundStyle(.secondary) }
                    }
                }
                Text(model.command)
                    .font(.system(.caption, design: .monospaced))
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(6)
                    .background(Color(nsColor: .textBackgroundColor))
                    .clipShape(RoundedRectangle(cornerRadius: 4))
            }
        }
    }

    /// The run's output, in Advanced.
    @ViewBuilder
    private func logBox(_ t: Loc) -> some View {
        if !model.output.isEmpty {
            ScrollViewReader { proxy in
                ScrollView {
                    Text(model.output.suffix(200).joined(separator: "\n"))
                        .font(.system(.caption2, design: .monospaced))
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                    Color.clear.frame(height: 1).id("end")
                }
                .frame(height: 110)
                .onChange(of: model.output.count) { proxy.scrollTo("end") }
            }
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
                Text(mac.model).font(.title2.bold())
                    .help("IORegistry product-name: «\(mac.modelRaw)», \(mac.identifier)")
                Text(line1).font(.callout)
                Text(line2).font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding(10)
        .background(.quaternary.opacity(0.5))
        .clipShape(RoundedRectangle(cornerRadius: 8))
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
