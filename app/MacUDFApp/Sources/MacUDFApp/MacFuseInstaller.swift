import CryptoKit
import Foundation

/// Official Apple Developer Team ID for macFUSE (Benjamin Fleischer).
private let officialMacFuseTeamID = "3T5GSNBU6W"
private let macFuseLatestReleaseAPI = URL(string: "https://api.github.com/repos/macfuse/macfuse/releases/latest")!
let macFuseOfficialWebsiteURL = URL(string: "https://macfuse.github.io/")!
private var macUDFUserAgent: String {
    let ver = (Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String) ?? "0.5.0"
    return "MacUDF/\(ver)"
}

enum MacFuseInstallerError: LocalizedError {
    case apiFailed(String)
    case assetNotFound
    case downloadFailed(String)
    case sha256Mismatch(expected: String, actual: String)
    case dmgAttachFailed(String)
    case pkgNotFoundInDmg
    case signatureInvalid(String)
    case userCancelled
    case installerFailed(String)

    var errorDescription: String? {
        switch self {
        case .apiFailed(let msg):
            return "获取 macFUSE 官方最新版本失败（请检查网络，或改用「本地安装包」）：\(msg)"
        case .assetNotFound:
            return "未在 macFUSE 官方 Release 中找到 .dmg 安装包"
        case .downloadFailed(let msg):
            return "下载 macFUSE 安装包失败（可改用「官网」下载后点「本地安装包」）：\(msg)"
        case .sha256Mismatch(let expected, let actual):
            return "macFUSE 安装包 SHA-256 校验不匹配（预期 \(expected.prefix(12))...，实际 \(actual.prefix(12))...），已中止安装"
        case .dmgAttachFailed(let msg):
            return "挂载 macFUSE 镜像失败：\(msg)"
        case .pkgNotFoundInDmg:
            return "未在镜像中找到 macFUSE .pkg 安装包"
        case .signatureInvalid(let detail):
            return "安装包官方数字签名校验未通过（仅允许 Benjamin Fleischer 官方签名）：\(detail)"
        case .userCancelled:
            return "已取消安装 macFUSE 5"
        case .installerFailed(let msg):
            return "macFUSE 5 安装失败：\(msg)"
        }
    }
}

struct MacFuseReleaseInfo: Sendable {
    let versionLabel: String
    let dmgName: String
    let dmgURL: URL
    let dmgSize: UInt64
    let sha256URL: URL?
}

private struct GitHubReleasePayload: Decodable {
    struct Asset: Decodable {
        let name: String
        let size: UInt64
        let browserDownloadURL: String

        enum CodingKeys: String, CodingKey {
            case name, size
            case browserDownloadURL = "browser_download_url"
        }
    }

    let tagName: String
    let name: String?
    let assets: [Asset]

    enum CodingKeys: String, CodingKey {
        case name, assets
        case tagName = "tag_name"
    }
}

/// Bridges URLSessionDownloadTask progress & completion into Swift async/await cleanly under Swift 6.
private final class DownloadBridge: NSObject, URLSessionDownloadDelegate, @unchecked Sendable {
    private let destination: URL
    private let onProgress: @Sendable (UInt64, UInt64) -> Void
    private let lock = NSLock()
    private var continuation: CheckedContinuation<URL, Error>?
    private var finished = false

    init(destination: URL, onProgress: @escaping @Sendable (UInt64, UInt64) -> Void) {
        self.destination = destination
        self.onProgress = onProgress
    }

    func start(url: URL) async throws -> URL {
        try await withCheckedThrowingContinuation { cont in
            lock.lock()
            self.continuation = cont
            lock.unlock()

            let cfg = URLSessionConfiguration.ephemeral
            cfg.timeoutIntervalForRequest = 30
            cfg.timeoutIntervalForResource = 600
            let session = URLSession(configuration: cfg, delegate: self, delegateQueue: nil)
            var req = URLRequest(url: url)
            req.setValue(macUDFUserAgent, forHTTPHeaderField: "User-Agent")
            let task = session.downloadTask(with: req)
            task.resume()
        }
    }

    private func complete(with result: Result<URL, Error>, session: URLSession) {
        lock.lock()
        guard !finished, let cont = continuation else {
            lock.unlock()
            return
        }
        finished = true
        continuation = nil
        lock.unlock()

        session.finishTasksAndInvalidate()
        cont.resume(with: result)
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didWriteData bytesWritten: Int64,
        totalBytesWritten: Int64,
        totalBytesExpectedToWrite: Int64
    ) {
        let done = UInt64(max(0, totalBytesWritten))
        let total = totalBytesExpectedToWrite > 0 ? UInt64(totalBytesExpectedToWrite) : 0
        onProgress(done, total)
    }

    func urlSession(
        _ session: URLSession,
        downloadTask: URLSessionDownloadTask,
        didFinishDownloadingTo location: URL
    ) {
        if let http = downloadTask.response as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
            complete(
                with: .failure(MacFuseInstallerError.downloadFailed("HTTP \(http.statusCode)")),
                session: session
            )
            return
        }
        do {
            let fm = FileManager.default
            if fm.fileExists(atPath: destination.path) {
                try fm.removeItem(at: destination)
            }
            try fm.moveItem(at: location, to: destination)
            complete(with: .success(destination), session: session)
        } catch {
            complete(
                with: .failure(MacFuseInstallerError.downloadFailed(error.localizedDescription)),
                session: session
            )
        }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        if let error {
            complete(
                with: .failure(MacFuseInstallerError.downloadFailed(error.localizedDescription)),
                session: session
            )
        }
    }
}

enum MacFuseInstaller {
    typealias ProgressCallback = @Sendable (_ phase: String, _ done: UInt64, _ total: UInt64) -> Void

    /// Minimum macFUSE 5 version with macOS 26/27 FSKit reclaim & open/close stability fixes.
    static let recommendedMinVersion = "5.5.0"

    /// Read installed macFUSE version from `/Library/Filesystems/macfuse.fs/Contents/Info.plist`.
    static func installedVersion() -> String? {
        let plistPath = "/Library/Filesystems/macfuse.fs/Contents/Info.plist"
        guard let dict = NSDictionary(contentsOfFile: plistPath) as? [String: Any],
              let ver = dict["CFBundleShortVersionString"] as? String,
              !ver.isEmpty
        else {
            return nil
        }
        return ver
    }

    /// Compare dotted numeric version strings (e.g. `"5.2.0"` < `"5.5.0"`).
    static func isVersionOlder(_ version: String, than minimum: String) -> Bool {
        let parse: (String) -> [Int] = { s in
            s.split(separator: ".").map { part in
                Int(part.prefix(while: \.isNumber)) ?? 0
            }
        }
        let lhs = parse(version)
        let rhs = parse(minimum)
        let count = max(lhs.count, rhs.count)
        for i in 0..<count {
            let a = i < lhs.count ? lhs[i] : 0
            let b = i < rhs.count ? rhs[i] : 0
            if a != b { return a < b }
        }
        return false
    }

    /// Fetch latest official macFUSE 5 release metadata, download `.dmg`, verify SHA-256 + Apple Developer signature,
    /// and run the privileged macOS package installer.
    static func installLatestOnline(onProgress: @escaping ProgressCallback) async throws -> String {
        onProgress("正在查询 macFUSE 5 官方最新版本...", 0, 0)
        let release = try await fetchLatestRelease()

        let workDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("macudf-macfuse-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: workDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: workDir) }

        let dmgPath = workDir.appendingPathComponent(release.dmgName)
        let expectedSize = release.dmgSize
        let versionLabel = release.versionLabel
        onProgress("正在下载 \(versionLabel)...", 0, expectedSize)

        let bridge = DownloadBridge(destination: dmgPath) { done, total in
            onProgress("正在下载 \(versionLabel)...", done, total > 0 ? total : expectedSize)
        }
        _ = try await bridge.start(url: release.dmgURL)

        if let shaURL = release.sha256URL {
            onProgress("正在校验 SHA-256 完整性...", 0, 0)
            let expectedHex = try await fetchExpectedSha256(url: shaURL, fileName: release.dmgName)
            let actualHex = try computeFileSha256(url: dmgPath)
            guard actualHex.lowercased() == expectedHex.lowercased() else {
                throw MacFuseInstallerError.sha256Mismatch(expected: expectedHex, actual: actualHex)
            }
        }

        try installFromLocalFile(fileURL: dmgPath, displayLabel: versionLabel, onProgress: onProgress)
        return versionLabel
    }

    /// Install macFUSE 5 from a user-selected or downloaded local `.dmg` or `.pkg` after verifying official signature.
    static func installFromLocalFile(
        fileURL: URL,
        displayLabel: String = "macFUSE 5",
        onProgress: @escaping ProgressCallback
    ) throws {
        let ext = fileURL.pathExtension.lowercased()
        if ext == "dmg" {
            onProgress("正在挂载官方镜像并查找安装包...", 0, 0)
            let mountPoint = try attachDmg(dmgURL: fileURL)
            defer { detachDmg(mountPoint: mountPoint) }

            let pkgURL = try locatePkgInsideDmg(mountPoint: mountPoint)
            try verifyAndRunPkg(pkgURL: pkgURL, displayLabel: displayLabel, onProgress: onProgress)
        } else if ext == "pkg" {
            try verifyAndRunPkg(pkgURL: fileURL, displayLabel: displayLabel, onProgress: onProgress)
        } else {
            throw MacFuseInstallerError.installerFailed("仅支持官方 .dmg 或 .pkg 格式安装包")
        }
    }

    private static func verifyAndRunPkg(
        pkgURL: URL,
        displayLabel: String,
        onProgress: @escaping ProgressCallback
    ) throws {
        onProgress("正在校验官方 Apple 开发者签名...", 0, 0)
        // Pre-verify signature and capture SHA-256 BEFORE prompting for admin privileges.
        // The privileged step copies the pkg into a root-owned 0700 directory and re-verifies
        // both the exact SHA-256 and exact pkgutil certificate chain to eliminate TOCTOU races.
        let expectedPkgSha256 = try computeFileSha256(url: pkgURL)
        try verifyOfficialPkgSignature(pkgURL: pkgURL)

        onProgress("等待输入管理员密码并安装 \(displayLabel)...", 0, 0)
        try runPrivilegedPkgInstall(pkgURL: pkgURL, expectedSha256: expectedPkgSha256)
    }

    private static func fetchLatestRelease() async throws -> MacFuseReleaseInfo {
        var req = URLRequest(url: macFuseLatestReleaseAPI)
        req.timeoutInterval = 15
        req.setValue("application/vnd.github+json", forHTTPHeaderField: "Accept")
        req.setValue(macUDFUserAgent, forHTTPHeaderField: "User-Agent")

        let (data, resp): (Data, URLResponse)
        do {
            (data, resp) = try await URLSession.shared.data(for: req)
        } catch {
            throw MacFuseInstallerError.apiFailed(error.localizedDescription)
        }

        if let http = resp as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
            throw MacFuseInstallerError.apiFailed("GitHub API 返回 HTTP \(http.statusCode)")
        }

        let payload: GitHubReleasePayload
        do {
            payload = try JSONDecoder().decode(GitHubReleasePayload.self, from: data)
        } catch {
            throw MacFuseInstallerError.apiFailed("解析版本信息失败: \(error.localizedDescription)")
        }

        guard let dmgAsset = payload.assets.first(where: {
            let lower = $0.name.lowercased()
            return lower.hasPrefix("macfuse-") && lower.hasSuffix(".dmg") && !lower.contains("debug")
        }), let dmgURL = URL(string: dmgAsset.browserDownloadURL) else {
            throw MacFuseInstallerError.assetNotFound
        }

        let shaURL = payload.assets
            .first(where: { $0.name.lowercased().hasSuffix(".sha256") })
            .flatMap { URL(string: $0.browserDownloadURL) }

        let label = (payload.name?.isEmpty == false) ? payload.name! : payload.tagName
        return MacFuseReleaseInfo(
            versionLabel: label,
            dmgName: dmgAsset.name,
            dmgURL: dmgURL,
            dmgSize: dmgAsset.size,
            sha256URL: shaURL
        )
    }

    private static func fetchExpectedSha256(url: URL, fileName: String) async throws -> String {
        var req = URLRequest(url: url)
        req.timeoutInterval = 15
        req.setValue(macUDFUserAgent, forHTTPHeaderField: "User-Agent")
        let (data, resp) = try await URLSession.shared.data(for: req)
        if let http = resp as? HTTPURLResponse, !(200...299).contains(http.statusCode) {
            throw MacFuseInstallerError.downloadFailed("下载 SHA-256 校验文件失败: HTTP \(http.statusCode)")
        }
        guard let text = String(data: data, encoding: .utf8) else {
            throw MacFuseInstallerError.downloadFailed("SHA-256 校验文件编码无效")
        }
        let isHex64: (Substring) -> Bool = { s in
            s.count == 64 && s.allSatisfy { $0.isHexDigit }
        }
        var singleHashCandidate: String?
        for line in text.split(whereSeparator: \.isNewline) {
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty { continue }
            let parts = trimmed.split(whereSeparator: { $0 == " " || $0 == "\t" })
            if parts.count >= 2 && isHex64(parts[0]) {
                let candidateName = parts[1].hasPrefix("*") ? String(parts[1].dropFirst()) : String(parts[1])
                if candidateName == fileName {
                    return String(parts[0])
                }
            } else if parts.count == 1 && isHex64(parts[0]) {
                singleHashCandidate = String(parts[0])
            }
        }
        if let hash = singleHashCandidate {
            return hash
        }
        throw MacFuseInstallerError.downloadFailed("未在 SHA-256 文件中找到 \(fileName) 对应的有效摘要")
    }

    private static func computeFileSha256(url: URL) throws -> String {
        let handle = try FileHandle(forReadingFrom: url)
        defer { try? handle.close() }
        var hasher = SHA256()
        while true {
            let chunk = try handle.read(upToCount: 256 * 1024) ?? Data()
            if chunk.isEmpty { break }
            hasher.update(data: chunk)
        }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }

    private static func attachDmg(dmgURL: URL) throws -> URL {
        let out = try runSubprocess(
            "/usr/bin/hdiutil",
            args: ["attach", "-nobrowse", "-readonly", "-plist", dmgURL.path]
        )
        guard out.status == 0 else {
            throw MacFuseInstallerError.dmgAttachFailed(out.combinedOutput)
        }
        guard
            let plist = try? PropertyListSerialization.propertyList(
                from: out.stdoutData,
                options: [],
                format: nil
            ) as? [String: Any],
            let entities = plist["system-entities"] as? [[String: Any]]
        else {
            throw MacFuseInstallerError.dmgAttachFailed("无法解析 hdiutil 输出")
        }
        for entity in entities {
            if let mp = entity["mount-point"] as? String, !mp.isEmpty {
                return URL(fileURLWithPath: mp)
            }
        }
        throw MacFuseInstallerError.dmgAttachFailed("未找到镜像挂载点")
    }

    private static func detachDmg(mountPoint: URL) {
        let res = try? runSubprocess("/usr/bin/hdiutil", args: ["detach", mountPoint.path, "-quiet"])
        if res?.status != 0 {
            _ = try? runSubprocess("/usr/bin/hdiutil", args: ["detach", mountPoint.path, "-force", "-quiet"])
        }
    }

    private static func locatePkgInsideDmg(mountPoint: URL) throws -> URL {
        let fm = FileManager.default
        // 1. Prefer top-level .pkg (e.g. "Install macFUSE.pkg" or "macFUSE.pkg")
        if let topItems = try? fm.contentsOfDirectory(
            at: mountPoint,
            includingPropertiesForKeys: nil,
            options: [.skipsHiddenFiles]
        ) {
            let topPkgs = topItems.filter { $0.pathExtension.lowercased() == "pkg" }
            if let match = topPkgs.first(where: { $0.lastPathComponent.lowercased().contains("macfuse") }) ?? topPkgs.first {
                return match
            }
        }
        // 2. Fallback: scan subdirectories (e.g. "Extras/macFUSE.pkg")
        if let en = fm.enumerator(
            at: mountPoint,
            includingPropertiesForKeys: nil,
            options: [.skipsHiddenFiles, .skipsPackageDescendants]
        ) {
            var fallbackPkg: URL?
            for case let url as URL in en {
                if url.pathExtension.lowercased() == "pkg" {
                    if url.lastPathComponent.lowercased().contains("macfuse") {
                        return url
                    }
                    if fallbackPkg == nil {
                        fallbackPkg = url
                    }
                }
            }
            if let fallbackPkg {
                return fallbackPkg
            }
        }
        throw MacFuseInstallerError.pkgNotFoundInDmg
    }

    /// Strictly parse `pkgutil --check-signature` output line-by-line so an attacker-controlled
    /// filename (e.g. `evil_3T5GSNBU6W.pkg`) can NEVER spoof the leaf certificate Team ID check.
    private static func verifyOfficialPkgSignature(pkgURL: URL) throws {
        let out = try runSubprocess("/usr/sbin/pkgutil", args: ["--check-signature", pkgURL.path])
        let text = out.combinedOutput
        guard out.status == 0 else {
            throw MacFuseInstallerError.signatureInvalid(text)
        }
        var hasValidStatus = false
        var inCertChain = false
        var hasValidLeafTeam = false
        for rawLine in text.split(whereSeparator: \.isNewline) {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            if line.hasPrefix("Status:") && line.contains("signed by a developer certificate issued by Apple") {
                hasValidStatus = true
            } else if line == "Certificate Chain:" {
                inCertChain = true
            } else if inCertChain && line.hasPrefix("1. Developer ID Installer:") {
                if line.hasSuffix("(\(officialMacFuseTeamID))") {
                    hasValidLeafTeam = true
                }
                break
            }
        }
        guard hasValidStatus && hasValidLeafTeam else {
            throw MacFuseInstallerError.signatureInvalid("叶证书签发状态或 Team ID 与官方 macFUSE (\(officialMacFuseTeamID)) 不一致")
        }
    }

    private static func shellSingleQuote(_ s: String) -> String {
        "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    private static func appleScriptEscape(_ s: String) -> String {
        s.replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
    }

    private static func runPrivilegedPkgInstall(pkgURL: URL, expectedSha256: String) throws {
        let srcQuoted = shellSingleQuote(pkgURL.path)
        let shaQuoted = shellSingleQuote(expectedSha256.lowercased())
        let shellCmd = """
        set -eu; \
        SAFE_DIR="$(/usr/bin/mktemp -d /private/tmp/macudf-install.XXXXXX)"; \
        trap '/bin/rm -rf "$SAFE_DIR"' EXIT; \
        /bin/chmod 700 "$SAFE_DIR"; \
        /usr/sbin/chown root:wheel "$SAFE_DIR"; \
        SAFE_PKG="$SAFE_DIR/macfuse.pkg"; \
        test -f \(srcQuoted); \
        /bin/cp -f \(srcQuoted) "$SAFE_PKG"; \
        /bin/chmod 600 "$SAFE_PKG"; \
        ACTUAL_SHA="$(/usr/bin/shasum -a 256 "$SAFE_PKG" | /usr/bin/awk '{print $1}')"; \
        if [ "$ACTUAL_SHA" != \(shaQuoted) ]; then echo "安装包在提权前发生变化，已中止安装" >&2; exit 77; fi; \
        SIG_OUT="$(/usr/sbin/pkgutil --check-signature "$SAFE_PKG")"; \
        printf '%s\\n' "$SIG_OUT" | /usr/bin/grep -Eq '^[[:space:]]*Status:.*signed by a developer certificate issued by Apple'; \
        printf '%s\\n' "$SIG_OUT" | /usr/bin/grep -Eq '^[[:space:]]*1\\. Developer ID Installer:.*\\(\(officialMacFuseTeamID)\\)[[:space:]]*$'; \
        /usr/sbin/installer -pkg "$SAFE_PKG" -target /
        """
        let prompt = "MacUDF 需要管理员权限以安装官方 macFUSE 5 文件系统组件。"
        let script = "do shell script \"\(appleScriptEscape(shellCmd))\" with administrator privileges with prompt \"\(appleScriptEscape(prompt))\""

        let out = try runSubprocess("/usr/bin/osascript", args: ["-e", script])
        if out.status == 0 {
            return
        }
        let lower = out.combinedOutput.lowercased()
        if lower.contains("-128") || lower.contains("user canceled") || lower.contains("用户已取消") {
            throw MacFuseInstallerError.userCancelled
        }
        throw MacFuseInstallerError.installerFailed(out.combinedOutput)
    }

    private struct SubprocessResult {
        let status: Int32
        let stdoutData: Data
        let stderrData: Data

        var combinedOutput: String {
            let s1 = String(data: stdoutData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let s2 = String(data: stderrData, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            if s1.isEmpty { return s2 }
            if s2.isEmpty { return s1 }
            return "\(s1)\n\(s2)"
        }
    }

    private static func runSubprocess(_ executable: String, args: [String]) throws -> SubprocessResult {
        let proc = Process()
        proc.executableURL = URL(fileURLWithPath: executable)
        proc.arguments = args
        let outPipe = Pipe()
        let errPipe = Pipe()
        proc.standardOutput = outPipe
        proc.standardError = errPipe
        try proc.run()
        let outData = outPipe.fileHandleForReading.readDataToEndOfFile()
        let errData = errPipe.fileHandleForReading.readDataToEndOfFile()
        proc.waitUntilExit()
        return SubprocessResult(status: proc.terminationStatus, stdoutData: outData, stderrData: errData)
    }
}
