import AppKit
import SwiftUI

/// Tails `~/Library/Logs/MacUDF/daemon.log` for the in-app log page (polls while visible).
@MainActor
final class LogStore: ObservableObject {
    struct Line: Identifiable, Equatable {
        let id: Int
        let text: String
        let level: Level
    }

    enum Level { case info, warning, error }

    @Published private(set) var lines: [Line] = []
    @Published private(set) var fileSize: UInt64 = 0
    // View state lives here: this toolchain has no SwiftUI macro plugin for `@State`.
    @Published var query = ""
    @Published var problemsOnly = false
    @Published var follow = true
    @Published var copied = false

    private var timer: Timer?
    private var lastSignature: (UInt64, Date?) = (0, nil)
    private let maxLines = 3000
    private let maxBytes = 1_500_000

    var path: String {
        (FileManager.default.homeDirectoryForCurrentUser.path as NSString)
            .appendingPathComponent("Library/Logs/MacUDF/daemon.log")
    }

    func start() {
        reload(force: true)
        timer?.invalidate()
        timer = Timer.scheduledTimer(withTimeInterval: 1.5, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in self?.reload(force: false) }
        }
    }

    func stop() {
        timer?.invalidate()
        timer = nil
    }

    func reload(force: Bool) {
        let p = path
        let attrs = try? FileManager.default.attributesOfItem(atPath: p)
        let size = (attrs?[.size] as? NSNumber)?.uint64Value ?? 0
        let mtime = attrs?[.modificationDate] as? Date
        if !force, lastSignature.0 == size, lastSignature.1 == mtime { return }
        lastSignature = (size, mtime)
        fileSize = size

        let maxBytes = self.maxBytes
        let maxLines = self.maxLines
        Task.detached(priority: .utility) {
            let parsed = LogStore.readTail(path: p, maxBytes: maxBytes, maxLines: maxLines)
            await MainActor.run { [weak self] in
                guard let self else { return }
                if parsed != self.lines { self.lines = parsed }
            }
        }
    }

    nonisolated private static func readTail(path: String, maxBytes: Int, maxLines: Int) -> [Line] {
        guard let fh = FileHandle(forReadingAtPath: path) else { return [] }
        defer { try? fh.close() }
        let end = (try? fh.seekToEnd()) ?? 0
        let start = end > UInt64(maxBytes) ? end - UInt64(maxBytes) : 0
        try? fh.seek(toOffset: start)
        let data = (try? fh.readToEnd()) ?? Data()
        var text = String(decoding: data, as: UTF8.self)
        if start > 0, let nl = text.firstIndex(of: "\n") {
            text = String(text[text.index(after: nl)...]) // drop partial first line
        }
        let raw = text.split(separator: "\n", omittingEmptySubsequences: true).suffix(maxLines)
        return raw.enumerated().map { idx, s in
            let str = String(s)
            return Line(id: idx, text: str, level: level(of: str))
        }
    }

    nonisolated private static func level(of s: String) -> Level {
        let lower = s.lowercased()
        if s.contains("失败") || s.contains("错误") || s.contains("CRITICAL") || lower.contains("error")
            || lower.contains("failed")
        {
            return .error
        }
        if s.contains("警告") || s.contains("取消") || lower.contains("warning") || lower.contains("fallback") {
            return .warning
        }
        return .info
    }

    func revealInFinder() {
        let url = URL(fileURLWithPath: path)
        if FileManager.default.fileExists(atPath: path) {
            NSWorkspace.shared.activateFileViewerSelecting([url])
        } else {
            NSWorkspace.shared.open(url.deletingLastPathComponent())
        }
    }
}

struct LogViewerPage: View {
    @ObservedObject var controller: MacUDFController
    @StateObject private var store = LogStore()

    private var filtered: [LogStore.Line] {
        store.lines.filter { line in
            (!store.problemsOnly || line.level != .info)
                && (store.query.isEmpty || line.text.localizedCaseInsensitiveContains(store.query))
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                HStack(spacing: 4) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(.secondary)
                        .font(.caption)
                    TextField("搜索日志", text: $store.query)
                        .textFieldStyle(.plain)
                        .font(.caption)
                    if !store.query.isEmpty {
                        Button {
                            store.query = ""
                        } label: {
                            Image(systemName: "xmark.circle.fill")
                                .foregroundStyle(.tertiary)
                                .font(.caption)
                        }
                        .buttonStyle(.plain)
                        .accessibilityLabel("清除搜索")
                    }
                }
                .padding(.horizontal, 7)
                .padding(.vertical, 4)
                .background(Color.primary.opacity(0.06), in: RoundedRectangle(cornerRadius: 6))

                Toggle("仅问题", isOn: $store.problemsOnly)
                    .toggleStyle(.checkbox)
                    .font(.caption)
                    .help("只显示错误、警告和取消记录")
            }

            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 2) {
                        if filtered.isEmpty {
                            Text(store.lines.isEmpty ? "还没有日志。" : "没有匹配的日志。")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                                .padding(.vertical, 20)
                                .frame(maxWidth: .infinity)
                        }
                        ForEach(filtered) { line in
                            Text(line.text)
                                .font(.system(size: 10.5, design: .monospaced))
                                .foregroundStyle(color(for: line.level))
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .textSelection(.enabled)
                                .id(line.id)
                        }
                    }
                    .padding(8)
                }
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: .textBackgroundColor))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
                )
                .onChange(of: filtered.last?.id) { _, last in
                    if store.follow, let last { proxy.scrollTo(last, anchor: .bottom) }
                }
                .onChange(of: store.follow) { _, on in
                    if on, let last = filtered.last?.id { proxy.scrollTo(last, anchor: .bottom) }
                }
                .onAppear {
                    if let last = filtered.last?.id { proxy.scrollTo(last, anchor: .bottom) }
                }
            }
            .frame(height: 380)

            HStack(spacing: 10) {
                Toggle("跟随最新", isOn: $store.follow)
                    .toggleStyle(.checkbox)
                    .font(.caption)
                Text("\(filtered.count) 行 · \(formatBytes(store.fileSize))")
                    .font(.caption2.monospacedDigit())
                    .foregroundStyle(.tertiary)
                Spacer()
                Button {
                    let text = filtered.map(\.text).joined(separator: "\n")
                    NSPasteboard.general.clearContents()
                    NSPasteboard.general.setString(text, forType: .string)
                    store.copied = true
                    DispatchQueue.main.asyncAfter(deadline: .now() + 1.5) { store.copied = false }
                } label: {
                    Label(store.copied ? "已复制" : "复制", systemImage: store.copied ? "checkmark" : "doc.on.doc")
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .disabled(filtered.isEmpty)
                .help("复制当前筛选出的日志")
                Button {
                    store.revealInFinder()
                } label: {
                    Image(systemName: "folder")
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
                .help("在访达中显示日志文件（~/Library/Logs/MacUDF）")
                .accessibilityLabel("在访达中显示日志文件")
            }
        }
        .onAppear { store.start() }
        .onDisappear { store.stop() }
    }

    private func color(for level: LogStore.Level) -> Color {
        switch level {
        case .error: return .red
        case .warning: return .orange
        case .info: return .secondary
        }
    }
}
