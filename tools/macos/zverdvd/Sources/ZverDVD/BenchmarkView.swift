import SwiftUI
import ZverCore

/// The performance test's sheet: what will happen, the run, and what came of it.
struct BenchmarkView: View {
    var run: BenchmarkRun
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        let t = run.t
        VStack(alignment: .leading, spacing: 14) {
            switch run.phase {
            case .before: before(t)
            case .running(let now): running(t, now)
            case .finished(let r): finished(t, r)
            case .failed(let title, let why, let needsSave): failed(t, title, why, needsSave)
            }
        }
        .padding(20)
        .frame(width: 600, alignment: .leading)
        .keygen()
        .environment(\.locale, run.lang.locale)
        .interactiveDismissDisabled(run.isRunning)
        .task {
            // What stands in the way (a game still closing, a missing file) is looked at again while the sheet waits.
            while !Task.isCancelled {
                if case .before = run.phase, Snapshot.folder == nil { run.look() }
                try? await Task.sleep(for: .seconds(3))
            }
        }
    }

    private func note(_ text: String, _ icon: String, _ color: Color = .secondary) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Image(systemName: icon).foregroundStyle(color).frame(width: 18)
            Text(text).fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: Before

    @ViewBuilder
    private func before(_ t: Loc) -> some View {
        Text(t("bench.title")).font(.title2.bold())
        Text(t("bench.what")).fixedSize(horizontal: false, vertical: true)
        note(t("bench.need_save"), "exclamationmark.triangle.fill", .orange)
        if let d = run.ready.save {
            note(t("bench.last_save", d.formatted(Date.FormatStyle(date: .abbreviated, time: .shortened, locale: run.lang.locale))), "square.and.arrow.down")
        }
        note(t("bench.how_long"), "clock")
        note(t("bench.first_note"), "exclamationmark.triangle.fill", .orange)
        note([t("bench.safe"), run.ready.plan.map { t($0.clones ? "bench.copy.clone" : "bench.copy.full", BenchmarkRun.size($0.bytes, t)) }]
            .compactMap { $0 }.joined(separator: " "), "lock")
        if let why = run.ready.blocked {
            Text(why).font(.callout).foregroundStyle(.red).fixedSize(horizontal: false, vertical: true)
        }
        HStack {
            Spacer()
            Button(t("bench.close")) { dismiss() }.keyboardShortcut(.cancelAction)
            Button(t("bench.start")) { run.start() }.keyboardShortcut(.defaultAction)
                .disabled(run.ready.blocked != nil || run.ready.plan == nil)
        }
    }

    // MARK: Running

    @ViewBuilder
    private func running(_ t: Loc, _ now: String) -> some View {
        Text(t("bench.title")).font(.title2.bold())
        HStack(spacing: 10) {
            ProgressView().controlSize(.small)
            Text(now)
        }
        note(t("bench.how_long"), "clock")
        HStack {
            Spacer()
            Button(t("bench.cancel")) { run.cancel() }
        }
    }

    // MARK: After

    @ViewBuilder
    private func finished(_ t: Loc, _ r: BenchmarkResult) -> some View {
        Text(t("bench.result")).font(.title2.bold())
        ForEach(BenchmarkReport.notes(r, t), id: \.self) { note($0, "exclamationmark.triangle.fill", .orange) }
        let numbers = BenchmarkReport.numbers(r, t)
        // The average and the worst 5 s are exact, and large; the best, and the 1% low, which is about, beside them.
        HStack(alignment: .lastTextBaseline, spacing: 28) {
            ForEach(Array(numbers.enumerated()), id: \.offset) { i, l in
                VStack(alignment: .leading, spacing: 2) {
                    Text(l.value).font(i < 2 ? .title.bold() : .title3).monospacedDigit()
                    Text(l.name).font(.callout).foregroundStyle(.secondary)
                }
            }
        }
        Divider()
        table(BenchmarkReport.sections(r, t))
        Divider()
        table(run.lines(r))
        HStack {
            Button(t("bench.copy_result")) { run.copyResult(r) }
            Spacer()
            Button(t("bench.again")) { run.again() }
            Button(t("bench.close")) { run.again(); dismiss() }.keyboardShortcut(.cancelAction)
        }
    }

    private func table(_ lines: [BenchmarkReport.Line]) -> some View {
        Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 4) {
            ForEach(lines, id: \.name) { l in
                GridRow {
                    Text(l.name).foregroundStyle(.secondary)
                    Text(l.value).monospacedDigit().fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }

    @ViewBuilder
    private func failed(_ t: Loc, _ title: String, _ why: String, _ needsSave: Bool) -> some View {
        Text(title).font(.title2.bold())
        Text(why).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
        if needsSave { note(t("bench.need_save"), "exclamationmark.triangle.fill", .orange) }
        HStack {
            Button(t("bench.open_log")) { run.openLogs() }
            Spacer()
            Button(t("bench.again")) { run.again() }
            Button(t("bench.close")) { run.again(); dismiss() }.keyboardShortcut(.cancelAction)
        }
    }
}
