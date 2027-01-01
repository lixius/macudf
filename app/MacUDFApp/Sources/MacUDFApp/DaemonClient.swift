import AppKit
import Darwin
import Foundation
import ServiceManagement
import UniformTypeIdentifiers

/// Low-level POSIX Unix Domain Socket request/response transport to `macudf daemon`.
enum UnixSocketRPC {
    static func encodeCommand(_ fields: [String: Any]) throws -> String {
        let data = try JSONSerialization.data(withJSONObject: fields, options: [])
        guard let line = String(data: data, encoding: .utf8) else {
            throw NSError(domain: "MacUDF", code: -3, userInfo: [
                NSLocalizedDescriptionKey: "无法生成发送给后台引擎的请求"
            ])
        }
        return line
    }

    /// Extract the first newline-delimited JSON frame from a raw socket buffer.
    static func firstLine(of data: Data) -> Data {
        if let nl = data.firstIndex(of: 0x0A) {
            return data[data.startIndex..<nl]
        }
        return data
    }

    /// Decode a daemon reply, turning opaque Foundation decoding errors
    /// ("未能读取数据，因为它的格式不正确") into a message that shows what was actually received.
    static func decode<T: Decodable>(_ type: T.Type, from data: Data) throws -> T {
        do {
            return try JSONDecoder().decode(type, from: data)
        } catch {
            let raw = String(decoding: data.prefix(300), as: UTF8.self)
                .trimmingCharacters(in: .whitespacesAndNewlines)
            let detail: String
            switch error {
            case DecodingError.keyNotFound(let key, _):
                detail = "缺少字段 \(key.stringValue)"
            case DecodingError.typeMismatch(_, let ctx), DecodingError.valueNotFound(_, let ctx):
                detail = "字段类型不符 \(ctx.codingPath.map(\.stringValue).joined(separator: "."))"
            case DecodingError.dataCorrupted(let ctx):
                detail = ctx.debugDescription.isEmpty ? "非法 JSON" : "非法 JSON（\(ctx.debugDescription)）"
            default:
                detail = "非法 JSON"
            }
            throw NSError(domain: "MacUDF", code: -4, userInfo: [
                NSLocalizedDescriptionKey: "后台引擎响应无法解析（\(detail)）：\(raw.isEmpty ? "<空>" : raw)"
            ])
        }
    }

    static func send(socketPath: String, command: [String: Any], timeoutSecs: Int = 600) throws -> Data {
        let line = try encodeCommand(command)
        return try send(socketPath: socketPath, jsonLine: line, timeoutSecs: timeoutSecs)
    }

    static func send(socketPath: String, jsonLine: String, timeoutSecs: Int = 600) throws -> Data {
        let fd = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else {
            throw NSError(domain: "MacUDF", code: Int(errno), userInfo: [
                NSLocalizedDescriptionKey: "无法连接后台引擎（socket 错误 \(errno)）"
            ])
        }
        defer { Darwin.close(fd) }

        var tv = timeval(tv_sec: timeoutSecs, tv_usec: 0)
        setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))
        setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, socklen_t(MemoryLayout<timeval>.size))

        var addr = sockaddr_un()
        addr.sun_family = sa_family_t(AF_UNIX)
        let maxLen = MemoryLayout.size(ofValue: addr.sun_path)
        let bytes = Array(socketPath.utf8)
        guard bytes.count < maxLen else {
            throw NSError(domain: "MacUDF", code: -1, userInfo: [
                NSLocalizedDescriptionKey: "后台引擎通信路径过长"
            ])
        }
        withUnsafeMutableBytes(of: &addr.sun_path) { raw in
            for (i, b) in bytes.enumerated() {
                raw[i] = b
            }
            raw[bytes.count] = 0
        }

        let rc = withUnsafePointer(to: &addr) { ptr in
            ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sockPtr in
                Darwin.connect(fd, sockPtr, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard rc == 0 else {
            throw NSError(domain: "MacUDF", code: Int(errno), userInfo: [
                NSLocalizedDescriptionKey: "无法连接后台引擎，正在自动重启，请稍候再试"
            ])
        }

        let payload = (jsonLine + "\n").data(using: .utf8)!
        try payload.withUnsafeBytes { rawBuf in
            var sent = 0
            while sent < rawBuf.count {
                let n = Darwin.write(fd, rawBuf.baseAddress!.advanced(by: sent), rawBuf.count - sent)
                if n <= 0 {
                    throw NSError(domain: "MacUDF", code: Int(errno), userInfo: [
                        NSLocalizedDescriptionKey: "向后台引擎发送请求失败"
                    ])
                }
                sent += n
            }
        }

        var response = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)
        while true {
            let n = Darwin.read(fd, &chunk, chunk.count)
            if n < 0 {
                let err = errno
                let desc = String(cString: strerror(err))
                throw NSError(domain: "MacUDF", code: Int(err), userInfo: [
                    NSLocalizedDescriptionKey: "读取后台引擎响应失败（\(desc)）"
                ])
            }
            if n == 0 { break }
            if let nl = chunk[0..<n].firstIndex(of: 0x0A) {
                response.append(chunk, count: nl)
                break
            }
            response.append(chunk, count: n)
        }
        if response.isEmpty {
            throw NSError(domain: "MacUDF", code: -2, userInfo: [
                NSLocalizedDescriptionKey: "后台引擎连接中断，请重试（若持续发生请查看运行日志）"
            ])
        }
        return response
    }
}

@MainActor
final class MacUDFController: ObservableObject {
    @Published var status: DaemonStatus?
    @Published var probeInfo: ProbeResponse?
    @Published var isBusy: Bool = false
    @Published var busyLabel: String = ""
    @Published var localProgressPhase: String = ""
    @Published var localProgressDone: UInt64 = 0
    @Published var localProgressTotal: UInt64 = 0
    @Published var dismissInstallPrompt: Bool = false
    @Published var errorBanner: String? {
        didSet {
            if errorBanner != oldValue {
                errorBannerTime = errorBanner == nil ? nil : Date()
                showMacFuseDownloadFallback = false
            }
        }
    }
    /// When the current error banner appeared (shown next to the message, included in "copy").
    @Published var errorBannerTime: Date?
    /// True when the active error banner came from an online macFUSE download/API failure,
    /// surfacing direct "前往官网下载" and "选择本地安装包…" buttons right inside the banner.
    @Published var showMacFuseDownloadFallback: Bool = false
    @Published var notificationsEnabled: Bool = NotificationPresenter.shared.isEnabled {
        didSet { NotificationPresenter.shared.isEnabled = notificationsEnabled }
    }
    @Published var infoBanner: String?
    @Published var backendPref: BackendPreference = BackendPreference(
        rawValue: UserDefaults.standard.string(forKey: "backendPref") ?? ""
    ) ?? .auto {
        didSet { UserDefaults.standard.set(backendPref.rawValue, forKey: "backendPref") }
    }
    /// Auto-sync interval of the currently mounted disc (mirrors the daemon).
    @Published var autoSyncSecs: UInt64 = 15
    /// Auto-sync interval applied to every newly mounted disc (Settings).
    @Published var defaultAutoSyncSecs: UInt64 = {
        let v = UserDefaults.standard.object(forKey: "defaultAutoSyncSecs") as? Int ?? 15
        return [0, 5, 15].contains(v) ? UInt64(v) : 15
    }() {
        didSet { UserDefaults.standard.set(Int(defaultAutoSyncSecs), forKey: "defaultAutoSyncSecs") }
    }
    /// User preference (persisted); pushed to the daemon, which always starts with auto-mount on.
    @Published var autoMount: Bool = UserDefaults.standard.object(forKey: "autoMount") as? Bool ?? true
    @Published var revealOnMount: Bool = UserDefaults.standard.object(forKey: "revealOnMount") as? Bool ?? true {
        didSet { UserDefaults.standard.set(revealOnMount, forKey: "revealOnMount") }
    }
    @Published var launchAtLogin: Bool = false
    @Published var formatLabel: String = UserDefaults.standard.string(forKey: "formatLabel") ?? "MACUDF_DISC" {
        didSet { UserDefaults.standard.set(formatLabel, forKey: "formatLabel") }
    }
    @Published var showLogs: Bool = false
    @Published var page: PopoverPage =
        UserDefaults.standard.bool(forKey: "onboardingDone") ? .main : .onboarding
    /// Experimental: grab newly inserted discs before the macOS filesystem probe (daemon default off).
    @Published var fastTakeover: Bool = UserDefaults.standard.bool(forKey: "fastTakeover")
    @Published var inFinderSidebar: Bool = false
    @Published var onboardingStep: Int = 0

    let socketPath: String = MacUDFController.defaultSocketPath()
    private var daemonProcess: Process?
    private var pollTimer: Timer?
    private var lastKnownMountpoint: String?
    private var consecutivePollFailures: Int = 0
    private var isRefreshingStatus: Bool = false
    private var isStartingDaemon: Bool = false
    private var didSendShutdown: Bool = false
    /// Last daemon `last_error` copied into the banner, so a dismissed error is not re-shown on
    /// every 0.6 s poll (it only reappears if the daemon reports a *different* error).
    private var lastAppliedDaemonError: String?
    private var lastAutoMountPush: Date = .distantPast
    private var lastFastTakeoverPush: Date = .distantPast
    private var lastStatusRefresh: Date = .distantPast
    /// Set by the menu bar delegate; the popover being open switches polling to the fast rate.
    var isPopoverVisible = false

    private static func defaultSocketPath() -> String {
        let home = FileManager.default.homeDirectoryForCurrentUser.path
        let candidate = (home as NSString).appendingPathComponent("Library/Caches/MacUDF/daemon.sock")
        if candidate.utf8.count <= 96 {
            return candidate
        }
        return "/tmp/macudf-\(getuid()).sock"
    }

    init() {
        launchAtLogin = (SMAppService.mainApp.status == .enabled)
        NotificationPresenter.shared.setup(
            requestAuthorization: UserDefaults.standard.bool(forKey: "onboardingDone")
        )
        refreshFinderSidebarState()
        Task { [weak self] in
            await self?.startDaemonIfNeededAsync()
            self?.startPolling()
        }
    }

    /// Safely reveal a mounted disc directory in Finder without letting LaunchServices
    /// interpret a crafted directory name as an executable bundle.
    private func revealMountInFinder(path: String) {
        let url = URL(fileURLWithPath: path)
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }

    private func locateDaemonBinary() -> URL? {
        let fm = FileManager.default
        // 1. Inside MacUDF.app/Contents/MacOS/macudf (bundled helper)
        if let exeDir = Bundle.main.executableURL?.deletingLastPathComponent() {
            let bundled = exeDir.appendingPathComponent("macudf")
            if fm.isExecutableFile(atPath: bundled.path) {
                return bundled
            }
        }
        // 2. Development workspace fallback (release then debug)
        let cwd = URL(fileURLWithPath: fm.currentDirectoryPath)
        let candidates = [
            cwd.appendingPathComponent("target/release/macudf"),
            cwd.appendingPathComponent("target/debug/macudf"),
            cwd.deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("target/release/macudf"),
            cwd.deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("target/debug/macudf"),
        ]
        for url in candidates {
            if fm.isExecutableFile(atPath: url.path) {
                return url
            }
        }
        return nil
    }

    func startDaemonIfNeededAsync() async {
        guard !isStartingDaemon else { return }
        isStartingDaemon = true
        defer { isStartingDaemon = false }

        let sock = socketPath
        let reachable = await Task.detached { () -> Bool in
            (try? UnixSocketRPC.send(socketPath: sock, jsonLine: #"{"cmd":"status"}"#, timeoutSecs: 2)) != nil
        }.value
        if reachable {
            return
        }
        guard let bin = locateDaemonBinary() else {
            errorBanner = "找不到 macudf 后台引擎可执行文件，请先运行 scripts/build_app.sh"
            return
        }
        let proc = Process()
        proc.executableURL = bin
        proc.arguments = ["daemon", "--socket", socketPath]
        do {
            try proc.run()
            daemonProcess = proc
        } catch {
            errorBanner = "启动 macudf 引擎失败: \(error.localizedDescription)"
        }
    }

    private func startPolling() {
        pollTimer?.invalidate()
        pollTimer = Timer.scheduledTimer(withTimeInterval: 0.6, repeats: true) { [weak self] _ in
            Task { @MainActor [weak self] in
                await self?.refreshStatusIfDue()
            }
        }
        Task { await refreshStatus() }
    }

    /// Poll fast (0.6 s) only while something is happening or the popover is open; otherwise every
    /// 4 s. Keeps the menu bar icon and notifications timely without hammering the daemon / IOKit.
    private func refreshStatusIfDue() async {
        let st = status
        let hot = isPopoverVisible
            || isBusy
            || st == nil
            || st?.mountInProgress == true
            || st?.mountPhase != nil
            || st?.active?.isSyncing == true
            || !(st?.progressPhase ?? "").isEmpty
            || consecutivePollFailures > 0
        let interval: TimeInterval = hot ? 0.5 : 4.0
        guard Date().timeIntervalSince(lastStatusRefresh) >= interval else { return }
        await refreshStatus()
    }

    func refreshStatus() async {
        // Single-flight guard: never pile up overlapping blocking socket reads in the cooperative pool!
        guard !isRefreshingStatus else { return }
        isRefreshingStatus = true
        lastStatusRefresh = Date()
        defer { isRefreshingStatus = false }

        let sock = socketPath
        let result = await Task.detached { () -> Result<DaemonStatus, Error> in
            do {
                let data = try UnixSocketRPC.send(
                    socketPath: sock,
                    jsonLine: #"{"cmd":"status"}"#,
                    timeoutSecs: 5
                )
                let decoded = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
                return .success(decoded)
            } catch {
                return .failure(error)
            }
        }.value

        switch result {
        case .success(let st):
            consecutivePollFailures = 0
            let prevMount = lastKnownMountpoint
            if let old = status {
                StatusTransitionNotifier.notify(old: old, new: st)
            }
            status = st
            // The daemon always boots with auto-mount on: re-apply the persisted preference.
            if let am = st.autoMount, am != autoMount,
               Date().timeIntervalSince(lastAutoMountPush) > 3
            {
                lastAutoMountPush = Date()
                pushAutoMount(autoMount)
            }
            if let ft = st.fastTakeover, ft != fastTakeover,
               Date().timeIntervalSince(lastFastTakeoverPush) > 3
            {
                lastFastTakeoverPush = Date()
                pushFastTakeover(fastTakeover)
            }
            if let act = st.active {
                lastKnownMountpoint = act.mountpoint
                let s = act.autoSyncSecs
                if s == 0 || s == 5 || s == 15 {
                    autoSyncSecs = s
                } else {
                    autoSyncSecs = s < 10 ? 5 : 15
                }
                if prevMount == nil {
                    // Auto-mounted discs start at the daemon default (15 s): apply the user's default.
                    if act.autoSyncSecs != defaultAutoSyncSecs {
                        updateAutoSync(secs: defaultAutoSyncSecs)
                    }
                    if !isBusy {
                        // A successful (auto-)mount supersedes any stale error from earlier attempts.
                        errorBanner = nil
                        if revealOnMount {
                            revealMountInFinder(path: act.mountpoint)
                        }
                    }
                }
            } else {
                lastKnownMountpoint = nil
            }
            if let err = st.lastError, !err.isEmpty {
                if err != lastAppliedDaemonError {
                    lastAppliedDaemonError = err
                    errorBanner = err
                }
            } else {
                lastAppliedDaemonError = nil
            }
        case .failure:
            // Auto-restart daemon if it unexpectedly exited while the menu bar app stays alive
            consecutivePollFailures += 1
            if consecutivePollFailures >= 4 && !isBusy {
                consecutivePollFailures = 0
                await startDaemonIfNeededAsync()
            }
        }
    }

    func cancelMount() {
        let sock = socketPath
        Task {
            let result = await Task.detached { () -> Result<DaemonStatus, Error> in
                do {
                    let data = try UnixSocketRPC.send(
                        socketPath: sock,
                        command: ["cmd": "cancel_mount"],
                        timeoutSecs: 10
                    )
                    return .success(try UnixSocketRPC.decode(DaemonStatus.self, from: data))
                } catch {
                    return .failure(error)
                }
            }.value
            switch result {
            case .success(let resp):
                if resp.ok {
                    self.status = resp
                } else if let e = resp.error {
                    self.errorBanner = e
                }
            case .failure(let err):
                self.errorBanner = err.localizedDescription
            }
        }
    }

    /// Full daemon log (`~/Library/Logs/MacUDF/daemon.log`) in Console.app / default viewer.
    func openFullLog() {
        let path = status?.logPath
            ?? (FileManager.default.homeDirectoryForCurrentUser.path as NSString)
                .appendingPathComponent("Library/Logs/MacUDF/daemon.log")
        let url = URL(fileURLWithPath: path)
        if FileManager.default.fileExists(atPath: path) {
            NSWorkspace.shared.open(url)
        } else {
            errorBanner = "还没有生成完整日志（\(path)）"
        }
    }

    /// Copy the current error with timestamp, context and recent daemon logs for bug reports.
    func copyErrorDetails() {
        var lines: [String] = []
        if let err = errorBanner {
            let time = errorBannerTime.map {
                DateFormatter.localizedString(from: $0, dateStyle: .short, timeStyle: .medium)
            } ?? "-"
            lines.append("[\(time)] \(err)")
        }
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "?"
        lines.append("MacUDF \(version) · macOS \(ProcessInfo.processInfo.operatingSystemVersionString)")
        if let act = status?.active {
            lines.append("已挂载: \(act.label) · \(act.mediaProfile) · \(act.backend)")
        } else if let drv = status?.drives?.first {
            lines.append("光驱: \(drv.name) · 有盘: \(drv.hasMedia)")
        }
        if let logs = status?.logs, !logs.isEmpty {
            lines.append("--- 最近日志 ---")
            lines.append(contentsOf: logs.suffix(20))
        }
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(lines.joined(separator: "\n"), forType: .string)
        infoBanner = "错误详情已复制到剪贴板"
    }

    func ejectDrive(index: Int = 0) {
        // While a (manual) mount is still reading the disc, `isBusy` is set: eject must still work,
        // the daemon cancels the read first, so bypass the single-action guard in that case.
        if isBusy {
            guard status?.mountInProgress == true else { return }
            let sock = socketPath
            infoBanner = "正在取消读取并弹出光盘…"
            Task {
                let result = await Task.detached { () -> Result<DaemonStatus, Error> in
                    do {
                        let data = try UnixSocketRPC.send(
                            socketPath: sock,
                            command: ["cmd": "eject_drive", "drive_index": index],
                            timeoutSecs: 200
                        )
                        return .success(try UnixSocketRPC.decode(DaemonStatus.self, from: data))
                    } catch {
                        return .failure(error)
                    }
                }.value
                self.infoBanner = nil
                switch result {
                case .success(let resp):
                    if resp.ok {
                        self.status = resp
                        self.probeInfo = nil
                        self.errorBanner = nil
                    } else {
                        self.errorBanner = resp.error ?? "弹出失败"
                    }
                case .failure(let err):
                    self.errorBanner = err.localizedDescription
                }
            }
            return
        }
        runAction("正在弹出光盘...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "eject_drive", "drive_index": index],
                timeoutSecs: 200
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if resp.ok {
                    self.status = resp
                    self.probeInfo = nil
                    self.errorBanner = nil
                } else {
                    self.errorBanner = resp.error ?? "弹出失败"
                }
            }
        }
    }

    func probeDrive(index: Int = 0) {
        runAction("正在探测光盘...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "probe_drive", "drive_index": index]
            )
            let resp = try UnixSocketRPC.decode(ProbeResponse.self, from: data)
            await MainActor.run {
                self.probeInfo = resp
                if !resp.ok {
                    self.errorBanner = resp.error ?? "探测光盘失败"
                }
            }
        }
    }

    func formatBlankDisc(index: Int = 0) {
        let trimmed = formatLabel.trimmingCharacters(in: .whitespacesAndNewlines)
        let label = trimmed.isEmpty ? "MACUDF_DISC" : trimmed
        runAction("正在格式化空白盘为 UDF 2.01...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "format", "drive_index": index, "label": label]
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if !resp.ok {
                    self.errorBanner = resp.error ?? "格式化失败"
                } else {
                    self.probeInfo = nil
                }
            }
            await self.refreshStatus()
        }
    }

    func mountDrive(index: Int = 0) {
        let backend = backendPref.rawValue
        let syncSecs = defaultAutoSyncSecs
        runAction("正在挂载光盘...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: [
                    "cmd": "mount",
                    "drive_index": index,
                    "backend": backend,
                    "auto_sync_secs": syncSecs,
                ]
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if resp.ok {
                    self.status = resp
                    self.errorBanner = nil
                    if let mp = resp.active?.mountpoint {
                        self.revealMountInFinder(path: mp)
                    }
                } else {
                    self.errorBanner = resp.error ?? "挂载失败"
                }
            }
        }
    }

    func syncNow(confirmRecovery: Bool = false) {
        if confirmRecovery, let active = status?.active, active.awaitingRecoveryConfirm == true {
            let recCount = active.recoveredPendingCount ?? active.dirtyCount
            let confirmed = confirmAction(
                title: "确认将恢复的待刻录变更写入光盘？",
                message: "将把上次中断会话恢复的 \(recCount) 项变更（当前待刻录共 \(active.dirtyCount) 项）永久刻录到一次写入光盘，写入后无法撤销。如尚未核对内容，建议先点「导出备份…」。",
                confirmButton: "确认并开始刻录",
                destructive: false
            )
            guard confirmed else { return }
        }
        runAction("正在刻录同步到光盘...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "sync", "confirm_recovery": confirmRecovery]
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if resp.ok {
                    self.status = resp
                    self.errorBanner = nil
                } else {
                    self.errorBanner = resp.error ?? "刻录同步失败"
                }
            }
        }
    }

    func updateAutoSync(secs: UInt64) {
        autoSyncSecs = secs
        guard status?.active != nil else { return }
        let sock = socketPath
        Task.detached {
            _ = try? UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "set_auto_sync", "secs": secs]
            )
        }
    }

    func setAutoMount(_ enabled: Bool) {
        autoMount = enabled
        UserDefaults.standard.set(enabled, forKey: "autoMount")
        pushAutoMount(enabled)
    }

    func setFastTakeover(_ enabled: Bool) {
        fastTakeover = enabled
        UserDefaults.standard.set(enabled, forKey: "fastTakeover")
        pushFastTakeover(enabled)
    }

    private func pushFastTakeover(_ enabled: Bool) {
        let sock = socketPath
        Task.detached {
            _ = try? UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "set_fast_takeover", "enabled": enabled]
            )
        }
    }

    func refreshFinderSidebarState() {
        inFinderSidebar = FinderIntegration.isInSidebar()
    }

    func setFinderSidebar(_ on: Bool) {
        if on {
            if !FinderIntegration.addToSidebar() {
                errorBanner = "无法添加到访达侧边栏，可手动把 ~/MacUDF/Discs 拖到侧边栏"
            }
        } else {
            FinderIntegration.removeFromSidebar()
        }
        refreshFinderSidebarState()
    }

    func finishOnboarding() {
        UserDefaults.standard.set(true, forKey: "onboardingDone")
        onboardingStep = 0
        page = .main
    }

    func requestNotificationPermission() {
        NotificationPresenter.shared.setup()
        notificationsEnabled = true
    }

    private func pushAutoMount(_ enabled: Bool) {
        let sock = socketPath
        Task.detached {
            _ = try? UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "set_auto_mount", "enabled": enabled]
            )
        }
    }

    /// Diagnostics bundle for bug reports (Settings → 诊断).
    func copyDiagnostics() {
        let version = Bundle.main.object(forInfoDictionaryKey: "CFBundleShortVersionString") as? String ?? "?"
        let build = Bundle.main.object(forInfoDictionaryKey: "CFBundleVersion") as? String ?? "?"
        let mfVer = MacFuseInstaller.installedVersion() ?? "未安装"
        var lines = [
            "MacUDF \(version) (\(build)) · macOS \(ProcessInfo.processInfo.operatingSystemVersionString)",
            "macFUSE: \(status?.macfuse5State ?? "?")（v\(mfVer)） · 自动挂载: \(autoMount) · 挂载方式: \(backendPref.rawValue)",
        ]
        if let act = status?.active {
            lines.append("已挂载: \(act.label) · \(act.mediaProfile) · \(act.backend) · 会话: \(act.sessionState ?? "?")")
        }
        for d in status?.drives ?? [] {
            lines.append("光驱: \(d.name) rev \(d.revision) · 有盘: \(d.hasMedia) · \(d.bsdName ?? "-")")
        }
        if let note = status?.mediaNote { lines.append("光盘结论: [\(note.kind)] \(note.message)") }
        if let err = errorBanner { lines.append("当前错误: \(err)") }
        lines.append("--- 最近日志 ---")
        lines.append(contentsOf: (status?.logs ?? []).suffix(30))
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(lines.joined(separator: "\n"), forType: .string)
        infoBanner = "诊断信息已复制到剪贴板"
    }

    func openMountRootInFinder() {
        let root = (FileManager.default.homeDirectoryForCurrentUser.path as NSString)
            .appendingPathComponent("MacUDF/Discs")
        try? FileManager.default.createDirectory(atPath: root, withIntermediateDirectories: true)
        NSWorkspace.shared.open(URL(fileURLWithPath: root))
    }

    func setLaunchAtLogin(_ enabled: Bool) {
        do {
            if enabled {
                try SMAppService.mainApp.register()
            } else {
                try SMAppService.mainApp.unregister()
            }
            launchAtLogin = (SMAppService.mainApp.status == .enabled)
            errorBanner = nil
        } catch {
            launchAtLogin = (SMAppService.mainApp.status == .enabled)
            errorBanner = "开机自启设置失败（请确保应用位于 /Applications 目录中）: \(error.localizedDescription)"
        }
    }

    func unmount(closeSession: Bool, eject: Bool, syncFirst: Bool = true) {
        if closeSession {
            guard confirmAction(
                title: "弹出并关闭会话？",
                message: "关闭会话后，Windows、其他 Mac 和老设备都能直接读取这张光盘。\n\n代价：会额外占用约 10–25 MB 光盘空间（会话引导区），且无法撤销。之后仍可继续追加写入（会开启新会话）。\n\n只在 Mac 上用 MacUDF 继续写入的话，选「弹出」即可。",
                confirmButton: "关闭会话并弹出",
                destructive: false
            ) else { return }
        }
        if !syncFirst, let dirty = status?.active?.dirtyCount, dirty > 0 {
            guard confirmAction(
                title: "跳过同步并强制卸载？",
                message: "还有 \(dirty) 项改动没有刻录到光盘。强制卸载后这些改动不会写入光盘，但会保留在本机暂存区，下次插入这张光盘时可以恢复或导出。",
                confirmButton: "强制卸载",
                destructive: true
            ) else { return }
        }
        let label: String
        if !syncFirst {
            label = "正在强制卸载（保留本机暂存）..."
        } else if closeSession {
            label = "正在同步并关闭会话弹出..."
        } else if eject {
            label = "正在同步并弹出光盘..."
        } else {
            label = "正在同步并卸载..."
        }
        runAction(label) { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: [
                    "cmd": "unmount",
                    "sync_first": syncFirst,
                    "close_session": closeSession,
                    "finalize": false,
                    "eject": eject,
                ]
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if resp.ok {
                    self.status = resp
                    self.probeInfo = nil
                    self.errorBanner = nil
                } else {
                    self.errorBanner = resp.error ?? "卸载失败"
                }
            }
            await self.refreshStatus()
        }
    }

    func openInFinder() {
        if let mp = status?.active?.mountpoint {
            revealMountInFinder(path: mp)
        }
    }

    func exportStagingToFolder() {
        guard !isBusy else { return }
        NSApp.activate(ignoringOtherApps: true)
        let panel = NSOpenPanel()
        panel.title = "选择导出未刻录暂存文件的目标文件夹"
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.canCreateDirectories = true
        panel.allowsMultipleSelection = false
        guard panel.runModal() == .OK, let destURL = panel.url else {
            return
        }
        let destPath = destURL.path
        runAction("正在导出未刻录暂存文件...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "export_staging", "dest_dir": destPath]
            )
            let resp = try UnixSocketRPC.decode(ExportStagingResponse.self, from: data)
            await MainActor.run {
                if resp.ok {
                    let count = resp.exportedCount ?? 0
                    let skipped = resp.skippedCount ?? 0
                    let failed = resp.failedCount ?? 0
                    if failed > 0 {
                        self.errorBanner = resp.warning ?? "已导出 \(count) 个未刻录文件，但有 \(failed) 个文件导出失败。"
                        self.infoBanner = nil
                    } else if skipped > 0 {
                        self.errorBanner = nil
                        self.infoBanner = "已导出 \(count) 个未刻录文件至「\(destURL.lastPathComponent)」（另有 \(skipped) 个文件已随同步刻录并跳过）。"
                    } else {
                        self.errorBanner = nil
                        self.infoBanner = "已导出 \(count) 个未刻录文件至「\(destURL.lastPathComponent)」。"
                    }
                    self.revealMountInFinder(path: destPath)
                } else {
                    self.errorBanner = resp.error ?? "导出暂存文件失败"
                }
            }
            await self.refreshStatus()
        }
    }

    private func confirmAction(
        title: String,
        message: String,
        confirmButton: String,
        destructive: Bool = true
    ) -> Bool {
        NSApp.activate(ignoringOtherApps: true)
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = title
        alert.informativeText = message
        let confirm = alert.addButton(withTitle: confirmButton)
        if destructive, #available(macOS 11.0, *) {
            confirm.hasDestructiveAction = true
        }
        alert.addButton(withTitle: "取消")
        return alert.runModal() == .alertFirstButtonReturn
    }

    func discardRecoveredStaging(scope: String = "recovered") {
        let confirmed: Bool
        if scope == "preserved" {
            confirmed = confirmAction(
                title: "确认永久删除保留的历史暂存文件？",
                message: "删除后无法恢复这些未刻录文件。仅清理上次中断遗留的历史归档，不会影响本次会话新写入的文件。建议先点「导出未刻录文件…」。",
                confirmButton: "确认删除历史暂存",
                destructive: true
            )
        } else {
            confirmed = confirmAction(
                title: "确认放弃从上次中断会话恢复的变更？",
                message: "将丢弃这些未刻录的恢复变更并恢复为光盘当前已刻录内容（若本次会话已写入新文件则会被保护阻止）。建议先点「导出备份…」。",
                confirmButton: "确认放弃恢复",
                destructive: true
            )
        }
        guard confirmed else { return }

        let label = scope == "preserved" ? "正在清理保留的历史暂存..." : "正在放弃恢复的待刻录变更..."
        runAction(label) { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "discard_staging", "scope": scope]
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if resp.ok {
                    self.status = resp
                    self.errorBanner = nil
                    self.infoBanner = scope == "preserved"
                        ? "已清理保留的历史未刻录暂存文件。"
                        : "已放弃恢复的待刻录变更。"
                } else {
                    self.errorBanner = resp.error ?? "清理暂存失败"
                }
            }
        }
    }

    func repairVatAndUnlock() {
        let confirmed = confirmAction(
            title: "确认在光盘 NWA 处补写修复 VAT？",
            message: "此操作会在一次写入光盘当前 NWA 处追加写入一个新的 VAT 扇区以恢复可写状态，写入不可撤销。如有需要请先导出未刻录文件。",
            confirmButton: "确认补写 VAT",
            destructive: true
        )
        guard confirmed else { return }

        runAction("正在 NWA 处补写修复 VAT 并恢复可写...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                command: ["cmd": "repair_vat"]
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if resp.ok {
                    self.status = resp
                    self.errorBanner = nil
                    self.infoBanner = "已在光盘 NWA 处补写修复 VAT，光盘已恢复读写。"
                } else {
                    self.errorBanner = resp.error ?? "修复 VAT 失败"
                }
            }
        }
    }

    func registerMacFuseExtension() {
        runAction("正在注册 macFUSE 5 FSKit 扩展...") { sock in
            let data = try UnixSocketRPC.send(
                socketPath: sock,
                jsonLine: #"{"cmd":"register_macfuse"}"#
            )
            let resp = try UnixSocketRPC.decode(DaemonStatus.self, from: data)
            await MainActor.run {
                if resp.ok {
                    self.status = resp
                    self.errorBanner = nil
                    if resp.macfuse5State == "ready" {
                        self.infoBanner = "macFUSE 5 FSKit 扩展已就绪！建议到「系统设置 → 登录项与扩展 → 文件系统扩展」确认开关已开启。"
                    } else {
                        self.infoBanner = "注册命令已执行。请点「打开扩展设置」开启 macFUSE 开关；若仍未出现，请重启一次 Mac 即可生效。"
                    }
                } else {
                    self.errorBanner = resp.error ?? "注册 macFUSE 5 扩展失败"
                }
            }
        }
    }

    func openExtensionSettings() {
        let urls = [
            "x-apple.systempreferences:com.apple.LoginItems-Settings.extension",
            "x-apple.systempreferences:com.apple.ExtensionsPreferences",
        ]
        for u in urls {
            if let url = URL(string: u), NSWorkspace.shared.open(url) {
                return
            }
        }
    }

    func openMacFuseWebsite() {
        NSWorkspace.shared.open(macFuseOfficialWebsiteURL)
    }

    func installMacFuseOnline() {
        guard !isBusy else { return }
        page = .main
        isBusy = true
        busyLabel = "正在准备安装 macFUSE 5..."
        localProgressPhase = "正在查询 macFUSE 5 官方最新版本..."
        localProgressDone = 0
        localProgressTotal = 0
        errorBanner = nil
        infoBanner = nil

        let sock = socketPath
        let reportProgress: @Sendable (String, UInt64, UInt64) -> Void = { [weak self] phase, done, total in
            let target = self
            Task { @MainActor in
                target?.localProgressPhase = phase
                target?.localProgressDone = done
                target?.localProgressTotal = total
            }
        }
        Task { [weak self] in
            let result: Result<String, Error> = await Task.detached { () -> Result<String, Error> in
                do {
                    let installedVersion = try await MacFuseInstaller.installLatestOnline(onProgress: reportProgress)
                    reportProgress("正在注册 macFUSE 5 FSKit 扩展...", 0, 0)
                    _ = try? UnixSocketRPC.send(socketPath: sock, jsonLine: #"{"cmd":"register_macfuse"}"#)
                    _ = try? UnixSocketRPC.send(socketPath: sock, jsonLine: #"{"cmd":"refresh_macfuse"}"#)
                    return .success(installedVersion)
                } catch {
                    return .failure(error)
                }
            }.value

            guard let self else { return }
            self.localProgressPhase = ""
            self.localProgressDone = 0
            self.localProgressTotal = 0
            self.isBusy = false
            self.busyLabel = ""

            switch result {
            case .success(let ver):
                self.infoBanner = "\(ver) 安装并注册完成！重启一次 Mac 后即可自动启用原生 FSKit 模式（重启前可继续使用内置 NFSv3）。"
                await self.refreshStatus()
            case .failure(let err):
                self.errorBanner = err.localizedDescription
                if case MacFuseInstallerError.userCancelled = err {
                    self.showMacFuseDownloadFallback = false
                } else {
                    self.showMacFuseDownloadFallback = true
                }
            }
        }
    }

    func installMacFuseFromLocalPicker() {
        guard !isBusy else { return }
        NSApp.activate(ignoringOtherApps: true)
        let panel = NSOpenPanel()
        panel.title = "选择已下载的 macFUSE 5 官方安装包（.dmg 或 .pkg）"
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        var types: [UTType] = []
        if let dmg = UTType(filenameExtension: "dmg") { types.append(dmg) }
        if let pkg = UTType(filenameExtension: "pkg") { types.append(pkg) }
        panel.allowedContentTypes = types

        guard panel.runModal() == .OK, let selectedURL = panel.url else {
            return
        }

        page = .main
        isBusy = true
        busyLabel = "正在校验并安装本地 macFUSE 5 安装包..."
        localProgressPhase = "正在校验官方 Apple 开发者签名..."
        localProgressDone = 0
        localProgressTotal = 0
        errorBanner = nil
        infoBanner = nil

        let sock = socketPath
        let reportProgress: @Sendable (String, UInt64, UInt64) -> Void = { [weak self] phase, done, total in
            let target = self
            Task { @MainActor in
                target?.localProgressPhase = phase
                target?.localProgressDone = done
                target?.localProgressTotal = total
            }
        }
        Task { [weak self] in
            let outcome: Error? = await Task.detached { () -> Error? in
                do {
                    try MacFuseInstaller.installFromLocalFile(fileURL: selectedURL, onProgress: reportProgress)
                    reportProgress("正在注册 macFUSE 5 FSKit 扩展...", 0, 0)
                    _ = try? UnixSocketRPC.send(socketPath: sock, jsonLine: #"{"cmd":"register_macfuse"}"#)
                    _ = try? UnixSocketRPC.send(socketPath: sock, jsonLine: #"{"cmd":"refresh_macfuse"}"#)
                    return nil
                } catch {
                    return error
                }
            }.value

            guard let self else { return }
            self.localProgressPhase = ""
            self.localProgressDone = 0
            self.localProgressTotal = 0
            self.isBusy = false
            self.busyLabel = ""

            if let err = outcome {
                self.errorBanner = err.localizedDescription
            } else {
                self.infoBanner = "macFUSE 5 安装并注册完成！重启一次 Mac 后即可自动启用原生 FSKit 模式（重启前可继续使用内置 NFSv3）。"
                await self.refreshStatus()
            }
        }
    }

    func sendShutdownIfNeeded() {
        guard !didSendShutdown else { return }
        didSendShutdown = true
        pollTimer?.invalidate()
        pollTimer = nil
        let sock = socketPath
        // System-triggered app termination (logout/reboot/Cmd+Q) must pass `force: true` so the
        // daemon never refuses and becomes orphaned; daemon still skips burning half-copied files!
        _ = try? UnixSocketRPC.send(
            socketPath: sock,
            command: ["cmd": "shutdown", "force": true],
            timeoutSecs: 25
        )
    }

    func shutdownAndQuit() {
        guard !isBusy else { return }
        isBusy = true
        busyLabel = "正在等待刻录完成并安全退出..."
        didSendShutdown = true
        pollTimer?.invalidate()
        pollTimer = nil
        let sock = socketPath
        let proc = daemonProcess
        Task {
            enum QuitOutcome: Sendable {
                case cleanExit
                case refused(String)
                case stillBurning
                case forceTerminate
            }
            let outcome = await Task.detached { () -> QuitOutcome in
                if let data = try? UnixSocketRPC.send(
                    socketPath: sock,
                    command: ["cmd": "shutdown"],
                    timeoutSecs: 600
                ) {
                    if let resp = try? JSONDecoder().decode(DaemonStatus.self, from: data), !resp.ok {
                        return .refused(resp.error ?? "当前有拷贝或刻录正在进行，暂无法退出")
                    }
                    return .cleanExit
                }
                // RPC timed out or disconnected: probe status before ever calling terminate()
                // so an active DVD burn or shutdown flush is NEVER killed mid-laser!
                if let stData = try? UnixSocketRPC.send(
                    socketPath: sock,
                    command: ["cmd": "status"],
                    timeoutSecs: 5
                ), let st = try? JSONDecoder().decode(DaemonStatus.self, from: stData),
                   (st.shuttingDown == true || st.shutdownPending == true || st.active?.isSyncing == true) {
                    return .stillBurning
                }
                return .forceTerminate
            }.value

            switch outcome {
            case .cleanExit:
                NSApplication.shared.terminate(nil)
            case .forceTerminate:
                proc?.terminate()
                NSApplication.shared.terminate(nil)
            case .refused(let msg):
                self.didSendShutdown = false
                self.isBusy = false
                self.busyLabel = ""
                self.errorBanner = msg
                self.startPolling()
            case .stillBurning:
                // Keep waiting-to-quit state and poll status every 2s so progress stays visible
                // until the daemon finishes burning and exits cleanly, then exit the app too!
                // If the daemon stays alive but unresponsive for ~60s (30 consecutive polls),
                // offer the user a manual escape hatch to force-quit or keep waiting.
                self.didSendShutdown = true
                self.isBusy = true
                self.busyLabel = "后台刻录收尾中，完成后将自动退出..."
                self.errorBanner = nil
                self.infoBanner = "后台光盘刻录仍在进行中，为防报废光盘将继续等待刻录完成后自动安全退出。"
                var consecutiveFailures = 0
                while true {
                    try? await Task.sleep(nanoseconds: 2_000_000_000)
                    if let p = proc, !p.isRunning {
                        NSApplication.shared.terminate(nil)
                        return
                    }
                    let st: DaemonStatus? = await Task.detached {
                        guard let data = try? UnixSocketRPC.send(
                            socketPath: sock,
                            command: ["cmd": "status"],
                            timeoutSecs: 4
                        ) else {
                            return nil
                        }
                        return try? JSONDecoder().decode(DaemonStatus.self, from: data)
                    }.value
                    if let st {
                        consecutiveFailures = 0
                        self.status = st
                        if st.shuttingDown != true
                            && st.shutdownPending != true
                            && st.active?.isSyncing != true
                        {
                            self.didSendShutdown = false
                            self.isBusy = false
                            self.busyLabel = ""
                            self.infoBanner = nil
                            self.startPolling()
                            return
                        }
                    } else {
                        consecutiveFailures += 1
                        if proc == nil {
                            if consecutiveFailures >= 3 {
                                NSApplication.shared.terminate(nil)
                                return
                            }
                        } else if consecutiveFailures >= 30 {
                            let forceQuit = self.confirmAction(
                                title: "后台守护进程长时间无响应",
                                message: "后台进程已连续超过 60 秒无法响应状态查询，可能正在超长刻录或已卡死。如光驱指示灯已停止闪烁，可选择强制退出；如仍在刻录请点「取消」继续等待。",
                                confirmButton: "强制退出",
                                destructive: true
                            )
                            if forceQuit {
                                proc?.terminate()
                                NSApplication.shared.terminate(nil)
                                return
                            }
                            consecutiveFailures = 0
                        }
                    }
                }
            }
        }
    }

    private func runAction(_ label: String, work: @escaping @Sendable (String) async throws -> Void) {
        guard !isBusy else { return }
        isBusy = true
        busyLabel = label
        errorBanner = nil
        let sock = socketPath
        Task {
            let outcome: Error? = await Task.detached { () -> Error? in
                do {
                    try await work(sock)
                    return nil
                } catch {
                    return error
                }
            }.value
            if let error = outcome {
                errorBanner = error.localizedDescription
            }
            isBusy = false
            busyLabel = ""
        }
    }
}
