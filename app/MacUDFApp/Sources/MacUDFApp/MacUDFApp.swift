import AppKit
import Combine
import SwiftUI

/// Native AppKit menu bar controller using `NSStatusItem` + `NSPopover`.
/// Unlike SwiftUI `MenuBarExtra(.window)` (whose top edge drifts downward when dynamic content shrinks),
/// `NSPopover` anchored to `.minY` of the status bar button always keeps its top edge glued directly
/// beneath the menu bar icon across every expand/collapse transition.
@MainActor
final class MenuBarAppDelegate: NSObject, NSApplicationDelegate {
    let controller = MacUDFController()
    private var statusItem: NSStatusItem!
    private var popover: NSPopover!
    private var cancellables = Set<AnyCancellable>()

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)

        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        if let button = statusItem.button {
            button.target = self
            button.action = #selector(togglePopover(_:))
            button.sendAction(on: [.leftMouseUp, .rightMouseUp])
            updateStatusButton(active: controller.status?.active)
        }

        let pop = NSPopover()
        pop.behavior = .transient
        pop.animates = true
        let rootView = PopoverContentView(controller: controller) { [weak self] newHeight in
            DispatchQueue.main.async {
                self?.updatePopoverHeight(newHeight)
            }
        }
        let hosting = NSHostingController(rootView: rootView)
        hosting.sizingOptions = [.preferredContentSize]
        pop.contentViewController = hosting
        pop.contentSize = NSSize(width: 380, height: 340)
        popover = pop

        controller.$status
            .receive(on: RunLoop.main)
            .sink { [weak self] st in
                self?.updateStatusButton(active: st?.active)
            }
            .store(in: &cancellables)
    }

    func applicationWillTerminate(_ notification: Notification) {
        controller.sendShutdownIfNeeded()
    }

    private func updateStatusButton(active: ActiveMountInfo?) {
        guard let button = statusItem?.button else { return }
        let symbolName: String
        let titleText: String
        if let act = active {
            symbolName = act.isSyncing ? "arrow.triangle.2.circlepath.circle.fill" : "opticaldisc.fill"
            titleText = act.dirtyCount > 0 ? " \(act.dirtyCount)" : ""
        } else {
            symbolName = "opticaldisc"
            titleText = ""
        }
        let cfg = NSImage.SymbolConfiguration(pointSize: 14, weight: .regular)
        let img = NSImage(systemSymbolName: symbolName, accessibilityDescription: "MacUDF")?
            .withSymbolConfiguration(cfg)
        img?.isTemplate = true
        button.image = img
        button.imagePosition = titleText.isEmpty ? .imageOnly : .imageLeading
        button.title = titleText
    }

    private func updatePopoverHeight(_ height: CGFloat) {
        let clamped = max(200, min(ceil(height), 760))
        if abs(popover.contentSize.height - clamped) > 0.5 {
            popover.contentSize = NSSize(width: 380, height: clamped)
        }
    }

    @objc private func togglePopover(_ sender: AnyObject?) {
        guard let button = statusItem.button else { return }
        if popover.isShown {
            popover.performClose(sender)
        } else {
            NSApp.activate(ignoringOtherApps: true)
            popover.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
            popover.contentViewController?.view.window?.makeKey()
            Task { await controller.refreshStatus() }
        }
    }
}

@main
struct MacUDFApp: App {
    @NSApplicationDelegateAdaptor(MenuBarAppDelegate.self) private var appDelegate

    var body: some Scene {
        Settings {
            EmptyView()
        }
    }
}

private struct CardContainer<Content: View>: View {
    let content: Content

    init(@ViewBuilder content: () -> Content) {
        self.content = content()
    }

    var body: some View {
        content
            .padding(12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color(nsColor: .controlBackgroundColor))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
            )
    }
}

struct PopoverContentView: View {
    @ObservedObject var controller: MacUDFController
    var onHeightChange: ((CGFloat) -> Void)? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            // Header
            HStack(spacing: 10) {
                ZStack {
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(controller.status?.active != nil ? Color.accentColor.opacity(0.14) : Color.secondary.opacity(0.12))
                        .frame(width: 34, height: 34)
                    Image(systemName: "opticaldisc.fill")
                        .font(.system(size: 18))
                        .foregroundStyle(controller.status?.active != nil ? Color.accentColor : Color.secondary)
                }

                VStack(alignment: .leading, spacing: 2) {
                    Text("MacUDF 光盘 U 盘模式")
                        .font(.system(size: 14, weight: .semibold))
                        .foregroundStyle(.primary)
                    HStack(spacing: 5) {
                        Circle()
                            .fill(controller.status?.macfuse5Available == true ? Color.green : Color.blue)
                            .frame(width: 6, height: 6)
                        Text(controller.status?.macfuse5Available == true ? "macFUSE 5 (FSKit) 就绪" : "零依赖内置 NFSv3 引擎")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }

                Spacer()

                Button {
                    Task { await controller.refreshStatus() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .font(.system(size: 13, weight: .medium))
                        .foregroundStyle(.secondary)
                        .frame(width: 26, height: 26)
                        .background(Color.primary.opacity(0.06), in: Circle())
                }
                .buttonStyle(.plain)
                .help("刷新状态")
            }

            if let err = controller.errorBanner {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(.red)
                        .font(.caption)
                        .padding(.top, 1)
                    Text(err)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    Button {
                        controller.errorBanner = nil
                    } label: {
                        Image(systemName: "xmark")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                }
                .padding(10)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color.red.opacity(0.08))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.red.opacity(0.2), lineWidth: 1)
                )
            }

            if let info = controller.infoBanner {
                HStack(alignment: .top, spacing: 8) {
                    Image(systemName: "checkmark.circle.fill")
                        .foregroundStyle(.green)
                        .font(.caption)
                        .padding(.top, 1)
                    Text(info)
                        .font(.caption)
                        .foregroundStyle(.primary)
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    Button {
                        controller.infoBanner = nil
                    } label: {
                        Image(systemName: "xmark")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                }
                .padding(10)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color.green.opacity(0.08))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.green.opacity(0.22), lineWidth: 1)
                )
            }

            if let mfState = controller.status?.macfuse5State,
               (mfState == "needs_registration" || mfState == "disabled" || (mfState == "not_installed" && !controller.dismissInstallPrompt)) {
                MacFuseSetupBanner(controller: controller, state: mfState)
            }

            let daemonPhase = controller.status?.progressPhase ?? ""
            let useLocalProg = !controller.localProgressPhase.isEmpty
            let activePhase = useLocalProg ? controller.localProgressPhase : daemonPhase
            let progDone = useLocalProg ? controller.localProgressDone : (controller.status?.progressDone ?? 0)
            let progTotal = useLocalProg ? controller.localProgressTotal : (controller.status?.progressTotal ?? 0)
            let showProgress = controller.isBusy || (controller.status?.active?.isSyncing == true) || !activePhase.isEmpty
            if showProgress {
                VStack(alignment: .leading, spacing: 6) {
                    HStack(spacing: 8) {
                        ProgressView()
                            .controlSize(.small)
                        Text(!activePhase.isEmpty ? activePhase : (controller.busyLabel.isEmpty ? "正在刻录同步..." : controller.busyLabel))
                            .font(.caption.weight(.medium))
                            .foregroundStyle(.primary)
                        Spacer()
                        if progTotal > 0 {
                            let pct = min(100, Int((Double(progDone) / Double(progTotal)) * 100.0))
                            Text("\(pct)%")
                                .font(.caption.monospacedDigit().weight(.semibold))
                                .foregroundStyle(Color.accentColor)
                        }
                    }
                    if progTotal > 0 {
                        let frac = min(1.0, Double(progDone) / Double(progTotal))
                        ProgressView(value: frac)
                            .tint(.accentColor)
                        HStack {
                            Text("\(formatBytes(progDone)) / \(formatBytes(progTotal))")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.secondary)
                            Spacer()
                        }
                    }
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color.accentColor.opacity(0.1))
                )
            }

            if let active = controller.status?.active {
                MountedDiscSection(controller: controller, active: active)
            } else {
                UnmountedDriveSection(controller: controller)
            }

            // Quick preferences row (Auto-Mount & Launch at Login)
            HStack(spacing: 12) {
                Toggle("插盘自动挂载", isOn: Binding(
                    get: { controller.autoMount },
                    set: { controller.setAutoMount($0) }
                ))
                .toggleStyle(.checkbox)
                .font(.caption)

                Toggle("开机自启", isOn: Binding(
                    get: { controller.launchAtLogin },
                    set: { controller.setLaunchAtLogin($0) }
                ))
                .toggleStyle(.checkbox)
                .font(.caption)

                Spacer()
            }

            // Logs disclosure
            DisclosureGroup(isExpanded: $controller.showLogs) {
                ScrollView {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(Array((controller.status?.logs ?? []).suffix(12).enumerated()), id: \.offset) { _, line in
                            Text(line)
                                .font(.system(size: 10.5, design: .monospaced))
                                .foregroundStyle(.secondary)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .textSelection(.enabled)
                        }
                    }
                    .padding(8)
                }
                .frame(height: 92)
                .background(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .fill(Color(nsColor: .textBackgroundColor))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                        .strokeBorder(Color.primary.opacity(0.08), lineWidth: 1)
                )
                .padding(.top, 4)
            } label: {
                Text("运行日志")
                    .font(.caption.weight(.medium))
                    .foregroundStyle(.secondary)
            }

            Divider()

            HStack {
                Text("UDF 2.01 + VAT · 自动过滤 .DS_Store / ._*")
                    .font(.caption2)
                    .foregroundStyle(.tertiary)
                Spacer()
                Button("退出") {
                    controller.shutdownAndQuit()
                }
                .buttonStyle(.plain)
                .font(.caption.weight(.medium))
                .foregroundStyle(.red)
            }
        }
        .padding(16)
        .frame(width: 380)
        .fixedSize(horizontal: false, vertical: true)
        .onGeometryChange(for: CGFloat.self) { proxy in
            proxy.size.height
        } action: { newHeight in
            onHeightChange?(newHeight)
        }
    }
}

struct MacFuseSetupBanner: View {
    @ObservedObject var controller: MacUDFController
    let state: String

    var body: some View {
        CardContainer {
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 6) {
                    Image(systemName: state == "not_installed" ? "arrow.down.circle.fill" : "puzzlepiece.extension.fill")
                        .foregroundStyle(Color.accentColor)
                    Text(titleText)
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.primary)
                    Spacer()
                    if state == "not_installed" {
                        Button {
                            controller.dismissInstallPrompt = true
                        } label: {
                            Image(systemName: "xmark")
                                .font(.caption2)
                                .foregroundStyle(.secondary)
                        }
                        .buttonStyle(.plain)
                        .help("本次暂不提示（内置 NFSv3 仍可正常使用）")
                    }
                }
                Text(subtitleText)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)

                if state == "not_installed" {
                    HStack(spacing: 6) {
                        Button {
                            controller.installMacFuseOnline()
                        } label: {
                            Label("一键安装 macFUSE 5", systemImage: "arrow.down.circle")
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .disabled(controller.isBusy)

                        Button("本地安装包") {
                            controller.installMacFuseFromLocalPicker()
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                        .disabled(controller.isBusy)

                        Button("官网") {
                            controller.openMacFuseWebsite()
                        }
                        .buttonStyle(.plain)
                        .font(.caption2)
                        .foregroundStyle(Color.accentColor)
                    }
                } else {
                    HStack(spacing: 8) {
                        Button {
                            controller.registerMacFuseExtension()
                        } label: {
                            Label(state == "disabled" ? "重新注册" : "一键注册扩展", systemImage: "wand.and.stars")
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                        .disabled(controller.isBusy)

                        Button {
                            controller.openExtensionSettings()
                        } label: {
                            Label("打开扩展设置", systemImage: "gearshape")
                        }
                        .buttonStyle(.bordered)
                        .controlSize(.small)
                    }
                }
            }
        }
    }

    private var titleText: String {
        switch state {
        case "not_installed":
            return "可选增强：安装官方 macFUSE 5 (FSKit)"
        case "disabled":
            return "macFUSE 5 扩展未开启"
        default:
            return "检测到 macFUSE 5（未注册 FSKit 扩展）"
        }
    }

    private var subtitleText: String {
        switch state {
        case "not_installed":
            return "当前内置 NFSv3 已可零依赖读写光盘；一键安装官方签名 macFUSE 5 后可切换原生 FSKit 模式（需管理员密码并重启一次，macFUSE © Benjamin Fleischer）。"
        case "disabled":
            return "请在系统设置「登录项与扩展 → 文件系统扩展」中打开 macFUSE 开关，当前自动使用内置 NFSv3。"
        default:
            return "一键注册后即可启用原生 FSKit 本地卷模式（未注册时自动回退至内置 NFSv3）。"
        }
    }
}

struct SegmentedCapacityBar: View {
    let totalBytes: UInt64
    let liveDataBytes: UInt64
    let overheadBytes: UInt64
    let stagedBytes: UInt64

    var body: some View {
        GeometryReader { geo in
            let w = max(1, geo.size.width)
            let total = Double(max(1, totalBytes))
            let rawLive = liveDataBytes > 0 ? max(3.0, w * (Double(liveDataBytes) / total)) : 0
            let rawOverhead = overheadBytes > 0 ? max(3.0, w * (Double(overheadBytes) / total)) : 0
            let rawStaged = stagedBytes > 0 ? max(3.0, w * (Double(stagedBytes) / total)) : 0
            let sum = rawLive + rawOverhead + rawStaged
            let scale = sum > w ? (w / sum) : 1.0

            ZStack(alignment: .leading) {
                Capsule()
                    .fill(Color.primary.opacity(0.08))
                HStack(spacing: 0) {
                    if rawLive > 0 {
                        Rectangle()
                            .fill(Color.accentColor)
                            .frame(width: rawLive * scale)
                    }
                    if rawOverhead > 0 {
                        Rectangle()
                            .fill(Color.orange)
                            .frame(width: rawOverhead * scale)
                    }
                    if rawStaged > 0 {
                        Rectangle()
                            .fill(Color.green)
                            .frame(width: rawStaged * scale)
                    }
                }
                .clipShape(Capsule())
            }
        }
        .frame(height: 8)
    }
}

struct MountedDiscSection: View {
    @ObservedObject var controller: MacUDFController
    let active: ActiveMountInfo

    var shortBackendLabel: String {
        if active.backend.contains("macFUSE") {
            return "macFUSE 5 (FSKit)"
        }
        return "内置 NFSv3"
    }

    var liveDataBytes: UInt64 {
        active.liveDataBytes ?? active.usedBytes
    }

    var overheadBytes: UInt64 {
        active.overheadBytes ?? 0
    }

    var sessionBadgeInfo: (text: String, color: Color, tooltip: String) {
        let sessions = active.numSessions ?? 1
        let track = active.activeTrack ?? 1
        switch active.sessionState {
        case "finalized":
            return (
                "已封盘只读",
                .red,
                "光盘已终结封盘（共 \(sessions) 个会话），不可再追加写入。"
            )
        case "open":
            return (
                "S\(sessions) 会话开放",
                .orange,
                "当前位于第 \(sessions) 会话（Track #\(track)），会话尚未关闭。可继续零损耗追加；如需拿去 Windows 续写或老设备读取，请使用「兼容弹出（关会话）」。"
            )
        default:
            let closedCount = max(1, sessions - 1)
            return (
                "会话已关 · 可追加",
                .green,
                "已有 \(closedCount) 个会话标准关闭，Windows 与其他 Mac 可直接读写；当前位于空白 Track #\(track)，继续写入将自动开启第 \(sessions) 会话。"
            )
        }
    }

    var body: some View {
        let sess = sessionBadgeInfo
        VStack(alignment: .leading, spacing: 10) {
            // Disc Info & Capacity Card
            CardContainer {
                VStack(alignment: .leading, spacing: 10) {
                    HStack(alignment: .center) {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(active.label)
                                .font(.system(size: 16, weight: .semibold))
                                .foregroundStyle(.primary)
                            Text("\(active.driveName) · \(active.mediaProfile)")
                                .font(.caption)
                                .foregroundStyle(.secondary)
                        }
                        Spacer()
                        Button {
                            controller.openInFinder()
                        } label: {
                            Label("打开访达", systemImage: "folder.fill")
                        }
                        .buttonStyle(.borderedProminent)
                        .controlSize(.small)
                    }

                    // Status chips: Backend + Session state + VAT
                    HStack(spacing: 6) {
                        Text(shortBackendLabel)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .background(Color.primary.opacity(0.06), in: Capsule())

                        Text(sess.text)
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(sess.color)
                            .padding(.horizontal, 7)
                            .padding(.vertical, 3)
                            .background(sess.color.opacity(0.12), in: Capsule())
                            .help(sess.tooltip)

                        Spacer()
                        if let vat = active.vatLba {
                            Text("VAT #\(vat)")
                                .font(.caption2.monospacedDigit())
                                .foregroundStyle(.tertiary)
                        }
                    }

                    if active.fallbackReason != nil {
                        Text("已自动启用零依赖内置 NFSv3（注册 macFUSE 5 并重启后将自动切换原生 FSKit）")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                    }

                    // Multi-segment color-coded capacity bar
                    VStack(alignment: .leading, spacing: 6) {
                        SegmentedCapacityBar(
                            totalBytes: active.totalBytes,
                            liveDataBytes: liveDataBytes,
                            overheadBytes: overheadBytes,
                            stagedBytes: active.stagedBytes
                        )
                        .help("蓝色：当前有效文件占用；橙色：会话引导区间隔、300扇区补齐、UDF 元数据及已删除文件历史扇区；绿色：尚未刻录的暂存文件。")

                        HStack(spacing: 8) {
                            HStack(spacing: 4) {
                                Circle().fill(Color.accentColor).frame(width: 6, height: 6)
                                Text("文件 \(formatBytes(liveDataBytes))")
                                    .foregroundStyle(.secondary)
                            }
                            HStack(spacing: 4) {
                                Circle().fill(Color.orange).frame(width: 6, height: 6)
                                Text("补齐/开销 \(formatBytes(overheadBytes))")
                                    .foregroundStyle(.secondary)
                            }
                            if active.stagedBytes > 0 {
                                HStack(spacing: 4) {
                                    Circle().fill(Color.green).frame(width: 6, height: 6)
                                    Text("待刻录 \(formatBytes(active.stagedBytes))")
                                        .foregroundStyle(.green)
                                        .fontWeight(.medium)
                                }
                            }
                            Spacer(minLength: 0)
                        }
                        .font(.caption2.monospacedDigit())
                        .lineLimit(1)
                        .minimumScaleFactor(0.85)

                        HStack {
                            Text("可用 \(formatBytes(active.freeBytes))")
                                .foregroundStyle(.primary)
                                .fontWeight(.medium)
                            Spacer()
                            Text("共 \(formatBytes(active.totalBytes))")
                                .foregroundStyle(.tertiary)
                        }
                        .font(.caption2.monospacedDigit())
                    }
                }
            }

            // Pending changes & Sync Card
            CardContainer {
                VStack(alignment: .leading, spacing: 8) {
                    HStack {
                        HStack(spacing: 5) {
                            Circle()
                                .fill(active.dirtyCount > 0 ? Color.accentColor : Color.green)
                                .frame(width: 7, height: 7)
                            Text(active.dirtyCount > 0 ? "待刻录变更（\(active.dirtyCount) 项）" : "光盘已同步，无待写变更")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.primary)
                        }
                        Spacer()
                        Picker("自动同步", selection: Binding(
                            get: { controller.autoSyncSecs },
                            set: { controller.updateAutoSync(secs: $0) }
                        )) {
                            Text("仅手动").tag(UInt64(0))
                            Text("5秒自动").tag(UInt64(5))
                            Text("15秒自动").tag(UInt64(15))
                        }
                        .labelsHidden()
                        .controlSize(.small)
                        .frame(width: 92)
                    }

                    if !active.changes.isEmpty {
                        let listHeight = min(CGFloat(active.changes.count) * 22 + 12, 110)
                        ScrollView {
                            VStack(alignment: .leading, spacing: 4) {
                                ForEach(active.changes.prefix(30)) { ch in
                                    HStack(spacing: 6) {
                                        Text(badge(for: ch.kind))
                                            .font(.caption2.weight(.semibold))
                                            .foregroundStyle(color(for: ch.kind))
                                            .padding(.horizontal, 5)
                                            .padding(.vertical, 1)
                                            .background(color(for: ch.kind).opacity(0.12), in: RoundedRectangle(cornerRadius: 4))
                                        Text(ch.path)
                                            .font(.caption)
                                            .foregroundStyle(.primary)
                                            .lineLimit(1)
                                            .truncationMode(.middle)
                                        Spacer()
                                        if ch.size > 0 {
                                            Text(formatBytes(ch.size))
                                                .font(.caption2.monospacedDigit())
                                                .foregroundStyle(.secondary)
                                        }
                                    }
                                }
                            }
                            .padding(6)
                        }
                        .frame(height: listHeight)
                        .background(
                            RoundedRectangle(cornerRadius: 6, style: .continuous)
                                .fill(Color(nsColor: .textBackgroundColor))
                        )
                    }

                    Button {
                        controller.syncNow(confirmRecovery: active.awaitingRecoveryConfirm == true)
                    } label: {
                        Label(
                            active.dirtyCount > 0
                                ? (active.awaitingRecoveryConfirm == true
                                    ? "确认恢复并立即刻录（\(active.dirtyCount) 项）"
                                    : "立即合并刻录同步（\(active.dirtyCount) 项）")
                                : "当前无需同步",
                            systemImage: active.dirtyCount > 0 ? "arrow.up.circle.fill" : "checkmark.circle"
                        )
                        .frame(maxWidth: .infinity)
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.regular)
                    .disabled(active.dirtyCount == 0 || controller.isBusy || active.isSyncing)

                    if active.autoSyncPaused == true {
                        Text("自动同步因连续失败已暂停，请检查光盘状态后手动同步或强制卸载。")
                            .font(.caption2)
                            .foregroundStyle(.orange)
                    }
                }
            }

            if (active.preservedStagingCount ?? 0) > 0 || active.journalMismatch == true || active.canRepairVat == true {
                let preservedCount = active.preservedStagingCount ?? 0
                CardContainer {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 6) {
                            Image(systemName: "externaldrive.badge.exclamationmark")
                                .foregroundStyle(.orange)
                            Text(
                                active.canRepairVat == true
                                    ? "检测到上次刻录中断（已只读保护）"
                                    : "已安全保留 \(preservedCount) 个未刻录暂存文件"
                            )
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.primary)
                        }
                        Text(
                            active.canRepairVat == true
                                ? "已回滚至上一个完整 VAT 快照。可先导出未刻录文件，或确认后「补写 VAT 恢复可写」继续向此光盘追加。"
                                : "上次残留暂存文件已安全保留在本机（弹出光盘也不会被删除），建议先导出到本地文件夹确认。"
                        )
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)

                        HStack(spacing: 6) {
                            if preservedCount > 0 || active.journalMismatch == true {
                                Button {
                                    controller.exportStagingToFolder()
                                } label: {
                                    Label("导出未刻录文件…", systemImage: "square.and.arrow.up")
                                }
                                .buttonStyle(.borderedProminent)
                                .controlSize(.small)
                                .disabled(controller.isBusy)
                            }
                            if active.canRepairVat == true {
                                Button {
                                    controller.repairVatAndUnlock()
                                } label: {
                                    Label("补写 VAT 恢复可写", systemImage: "wrench.and.screwdriver")
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                                .disabled(controller.isBusy)
                            }
                            if preservedCount > 0 || active.journalMismatch == true {
                                Button("清理历史暂存") {
                                    controller.discardRecoveredStaging(scope: "preserved")
                                }
                                .buttonStyle(.plain)
                                .font(.caption2)
                                .foregroundStyle(.red)
                                .disabled(controller.isBusy)
                            }
                        }
                    }
                }
            }

            if (active.recoveredPendingCount ?? 0) > 0 {
                let recCount = active.recoveredPendingCount ?? 0
                CardContainer {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 6) {
                            Image(systemName: "clock.arrow.circlepath")
                                .foregroundStyle(.orange)
                            Text("已从上次中断会话恢复 \(recCount) 项待刻录变更")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.primary)
                        }
                        Text("已锁定自动刻录，必须由您显式确认后才会写入光盘。可先导出备份，或确认后点击刻录/放弃。")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        HStack(spacing: 6) {
                            Button {
                                controller.syncNow(confirmRecovery: true)
                            } label: {
                                Label("确认并立即刻录", systemImage: "checkmark.circle.fill")
                            }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.small)
                            .disabled(controller.isBusy || active.isSyncing)

                            Button {
                                controller.exportStagingToFolder()
                            } label: {
                                Label("导出备份…", systemImage: "square.and.arrow.up")
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(controller.isBusy)

                            Button("放弃恢复") {
                                controller.discardRecoveredStaging(scope: "recovered")
                            }
                            .buttonStyle(.plain)
                            .font(.caption2)
                            .foregroundStyle(.red)
                            .disabled(controller.isBusy)
                        }
                    }
                }
            }

            if active.driveDisconnected == true {
                CardContainer {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack(spacing: 6) {
                            Image(systemName: "cable.connector.slash")
                                .foregroundStyle(.red)
                            Text("外置光驱已断开连接")
                                .font(.caption.weight(.semibold))
                                .foregroundStyle(.red)
                        }
                        Text("可重新插回光驱继续同步，或直接强制卸载（未刻录的暂存文件会安全保留在本机目录中）。")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .fixedSize(horizontal: false, vertical: true)
                        Button {
                            controller.unmount(closeSession: false, eject: false, syncFirst: false)
                        } label: {
                            Label("跳过同步并强制卸载（保留本机暂存）", systemImage: "eject.circle")
                                .frame(maxWidth: .infinity)
                        }
                        .buttonStyle(.borderedProminent)
                        .tint(.red)
                        .controlSize(.small)
                        .disabled(controller.isBusy)
                    }
                }
            }

            // Eject Controls
            if active.awaitingRecoveryConfirm == true {
                Text("存在待确认的恢复变更：带同步的弹出将先被拦截，请先在上方确认刻录/导出/放弃，或点击下方「跳过同步强制卸载」（暂存保留）。")
                    .font(.caption2)
                    .foregroundStyle(.orange)
                    .fixedSize(horizontal: false, vertical: true)
            }

            HStack(spacing: 8) {
                Button {
                    controller.unmount(closeSession: false, eject: true)
                } label: {
                    Label("快速弹出", systemImage: "eject.fill")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.regular)
                .help("同步缓存后弹出，保留会话开放以便继续追加写入")

                Button {
                    controller.unmount(closeSession: true, eject: true)
                } label: {
                    Label("兼容弹出(关会话)", systemImage: "lock.circle")
                        .frame(maxWidth: .infinity)
                }
                .buttonStyle(.bordered)
                .controlSize(.regular)
                .help("同步并关闭会话（补齐300扇区+AVDP+VAT），确保其他 Mac/Windows/老设备可直接读取")
            }

            HStack {
                Button("仅卸载（不弹仓）") {
                    controller.unmount(closeSession: false, eject: false)
                }
                .buttonStyle(.plain)
                .font(.caption)
                .foregroundStyle(.secondary)
                Spacer()
                if (controller.errorBanner != nil || active.awaitingRecoveryConfirm == true)
                    && active.driveDisconnected != true
                {
                    Button("跳过同步强制卸载") {
                        controller.unmount(closeSession: false, eject: false, syncFirst: false)
                    }
                    .buttonStyle(.plain)
                    .font(.caption)
                    .foregroundStyle(.red)
                    .help("不写入光盘直接卸载，本机暂存文件仍将保留")
                }
            }
        }
    }

    private func badge(for kind: String) -> String {
        switch kind {
        case "add": return "新增"
        case "modify": return "修改"
        case "mkdir": return "建夹"
        case "rename": return "移动"
        case "delete": return "删除"
        default: return kind
        }
    }

    private func color(for kind: String) -> Color {
        switch kind {
        case "add", "mkdir": return .green
        case "modify", "rename": return .blue
        case "delete": return .red
        default: return .secondary
        }
    }
}

struct UnmountedDriveSection: View {
    @ObservedObject var controller: MacUDFController

    var body: some View {
        let drives = controller.status?.drives ?? []
        VStack(alignment: .leading, spacing: 10) {
            if drives.isEmpty {
                CardContainer {
                    VStack(spacing: 8) {
                        Image(systemName: "externaldrive.badge.questionmark")
                            .font(.system(size: 28))
                            .foregroundStyle(.secondary)
                        Text("未检测到外置光驱")
                            .font(.subheadline.weight(.medium))
                            .foregroundStyle(.primary)
                        Text("插入 USB 移动光驱并放入 CD-R / DVD-R 后点击右上角刷新")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .multilineTextAlignment(.center)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 10)
                }
            } else {
                ForEach(drives) { drv in
                    CardContainer {
                        VStack(alignment: .leading, spacing: 10) {
                            HStack {
                                Image(systemName: "opticaldiscdrive.fill")
                                    .font(.title3)
                                    .foregroundStyle(Color.accentColor)
                                VStack(alignment: .leading, spacing: 2) {
                                    Text("\(drv.name) (rev \(drv.revision))")
                                        .font(.subheadline.weight(.semibold))
                                        .foregroundStyle(.primary)
                                    Text(drv.hasMedia ? "已检测到光盘 (\(drv.bsdName ?? "未分配"))" : "无光盘")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                }
                                Spacer()
                                Button("探测") {
                                    controller.probeDrive(index: drv.index)
                                }
                                .buttonStyle(.bordered)
                                .controlSize(.small)
                            }

                            if let blank = controller.status?.detectedBlank {
                                VStack(alignment: .leading, spacing: 6) {
                                    Text("检测到空白光盘: \(blank.profile) · 可用 \(formatBytes(blank.freeBytes))")
                                        .font(.caption.weight(.medium))
                                        .foregroundStyle(.primary)
                                    HStack {
                                        TextField("卷标名称", text: $controller.formatLabel)
                                            .textFieldStyle(.roundedBorder)
                                            .controlSize(.small)
                                        Button("初始化 UDF 2.01") {
                                            controller.formatBlankDisc(index: drv.index)
                                        }
                                        .buttonStyle(.borderedProminent)
                                        .controlSize(.small)
                                        .disabled(controller.isBusy)
                                    }
                                }
                                .padding(8)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .fill(Color.accentColor.opacity(0.08))
                                )
                            } else if let probe = controller.probeInfo, probe.ok {
                                VStack(alignment: .leading, spacing: 3) {
                                    Text("介质: \(probe.profile ?? "未知") · 状态: \(probe.discStatus ?? "未知")")
                                        .font(.caption)
                                        .foregroundStyle(.primary)
                                    if let free = probe.freeBytes, free > 0 {
                                        Text("可用空间: \(formatBytes(free))")
                                            .font(.caption)
                                            .foregroundStyle(.secondary)
                                    }
                                }
                                .padding(8)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(
                                    RoundedRectangle(cornerRadius: 6, style: .continuous)
                                        .fill(Color(nsColor: .textBackgroundColor))
                                )
                            }

                            Picker("挂载方式", selection: $controller.backendPref) {
                                ForEach(BackendPreference.allCases) { opt in
                                    Text(opt.title).tag(opt)
                                }
                            }
                            .controlSize(.small)

                            if controller.status?.detectedBlank == nil && controller.probeInfo?.isBlank == true {
                                HStack {
                                    TextField("卷标名称", text: $controller.formatLabel)
                                        .textFieldStyle(.roundedBorder)
                                        .controlSize(.small)
                                    Button("初始化 UDF 2.01") {
                                        controller.formatBlankDisc(index: drv.index)
                                    }
                                    .buttonStyle(.borderedProminent)
                                    .controlSize(.small)
                                    .disabled(controller.isBusy)
                                }
                            }

                            Button {
                                controller.mountDrive(index: drv.index)
                            } label: {
                                Label("挂载为可写 U 盘模式", systemImage: "externaldrive.fill.badge.plus")
                                    .frame(maxWidth: .infinity)
                            }
                            .buttonStyle(.borderedProminent)
                            .disabled(controller.isBusy)
                        }
                    }
                }
            }
        }
    }
}
