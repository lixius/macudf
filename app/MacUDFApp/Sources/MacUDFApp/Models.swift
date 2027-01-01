import Foundation

struct DetectedBlankInfo: Codable, Sendable {
    let profile: String
    let freeBytes: UInt64

    enum CodingKeys: String, CodingKey {
        case profile
        case freeBytes = "free_bytes"
    }
}

struct DaemonStatus: Codable, Sendable {
    let ok: Bool
    let error: String?
    let shuttingDown: Bool?
    let shutdownPending: Bool?
    let macfuse5Available: Bool?
    let macfuse5State: String?
    let autoMount: Bool?
    let detectedBlank: DetectedBlankInfo?
    let progressPhase: String?
    let progressDone: UInt64?
    let progressTotal: UInt64?
    let drives: [DriveEntry]?
    let active: ActiveMountInfo?
    let lastError: String?
    let logs: [String]?
    let mountPhase: String?
    let mountPhaseSecs: UInt64?
    let mountInProgress: Bool?
    let mediaNote: MediaNote?
    let logPath: String?
    let preventingSleep: Bool?
    let fastTakeover: Bool?

    enum CodingKeys: String, CodingKey {
        case ok, error, drives, active, logs
        case mountPhase = "mount_phase"
        case mountPhaseSecs = "mount_phase_secs"
        case mountInProgress = "mount_in_progress"
        case mediaNote = "media_note"
        case logPath = "log_path"
        case preventingSleep = "preventing_sleep"
        case fastTakeover = "fast_takeover"
        case shuttingDown = "shutting_down"
        case shutdownPending = "shutdown_pending"
        case macfuse5Available = "macfuse5_available"
        case macfuse5State = "macfuse5_state"
        case autoMount = "auto_mount"
        case detectedBlank = "detected_blank"
        case progressPhase = "progress_phase"
        case progressDone = "progress_done"
        case progressTotal = "progress_total"
        case lastError = "last_error"
    }
}

/// Pages shown inside the menu bar popover.
enum PopoverPage: Sendable {
    case main, logs, settings, onboarding
}

struct MediaNote: Codable, Sendable, Equatable {
    /// `foreign` | `read_error` | `mount_error` | `cancelled`
    let kind: String
    let message: String
}

/// Human readable label for the daemon's `mount_phase`.
func mountPhaseTitle(_ phase: String) -> String {
    switch phase {
    case "waiting_system": return "macOS 正在检查光盘…"
    case "checking": return "正在识别光盘…"
    case "reading": return "正在读取光盘目录结构…"
    case "mounting": return "正在挂载…"
    case "cancelling": return "正在取消读取（光驱完成当前扇区后停止）…"
    default: return "正在处理光盘…"
    }
}

func mountPhaseHint(_ phase: String) -> String? {
    switch phase {
    case "waiting_system", "reading":
        return "遇到难读扇区时可能需要 1–3 分钟，完成后会自动挂载。"
    default:
        return nil
    }
}

/// Translate MMC disc status strings (`Incomplete (Appendable)` …) into Chinese.
func discStatusTitle(_ raw: String) -> String {
    let lower = raw.lowercased()
    if lower.hasPrefix("empty") { return "空白盘" }
    if lower.hasPrefix("incomplete") { return "未封盘，可追加写入" }
    if lower.hasPrefix("complete") { return "已封盘（只读）" }
    if lower.hasPrefix("other") { return "可随机写入（DVD-RAM/BD-RE 等）" }
    if lower.hasPrefix("no media") { return "无光盘" }
    if lower == "unknown" { return "未知" }
    return raw
}

struct DriveEntry: Codable, Identifiable, Sendable {
    let index: Int
    let name: String
    let revision: String
    let bsdName: String?
    let hasMedia: Bool
    let isMounted: Bool
    let exclusiveAvailable: Bool

    var id: Int { index }

    enum CodingKeys: String, CodingKey {
        case index, name, revision
        case bsdName = "bsd_name"
        case hasMedia = "has_media"
        case isMounted = "is_mounted"
        case exclusiveAvailable = "exclusive_available"
    }
}

struct PendingChange: Codable, Identifiable, Sendable {
    let kind: String
    let path: String
    let size: UInt64

    var id: String { "\(kind):\(path)" }
}

struct ActiveMountInfo: Codable, Sendable {
    let driveName: String
    let mediaProfile: String
    let label: String
    let mountpoint: String
    let backend: String
    let fallbackReason: String?
    let readOnly: Bool
    let isVat: Bool
    let numSessions: Int?
    let activeTrack: Int?
    let sessionState: String?
    let totalBytes: UInt64
    let usedBytes: UInt64
    let liveDataBytes: UInt64?
    let overheadBytes: UInt64?
    let freeBytes: UInt64
    let stagedBytes: UInt64
    let dirtyCount: Int
    let recoveredPendingCount: Int?
    let preservedStagingCount: Int?
    let awaitingRecoveryConfirm: Bool?
    let journalMismatch: Bool?
    let canRepairVat: Bool?
    let stagingDir: String?
    let isSyncing: Bool
    let autoSyncPaused: Bool?
    let driveDisconnected: Bool?
    let autoSyncSecs: UInt64
    let vatLba: UInt32?
    let nwa: UInt32
    let changes: [PendingChange]

    enum CodingKeys: String, CodingKey {
        case label, mountpoint, backend, nwa, changes
        case driveName = "drive_name"
        case mediaProfile = "media_profile"
        case fallbackReason = "fallback_reason"
        case readOnly = "read_only"
        case isVat = "is_vat"
        case numSessions = "num_sessions"
        case activeTrack = "active_track"
        case sessionState = "session_state"
        case totalBytes = "total_bytes"
        case usedBytes = "used_bytes"
        case liveDataBytes = "live_data_bytes"
        case overheadBytes = "overhead_bytes"
        case freeBytes = "free_bytes"
        case stagedBytes = "staged_bytes"
        case dirtyCount = "dirty_count"
        case recoveredPendingCount = "recovered_pending_count"
        case preservedStagingCount = "preserved_staging_count"
        case awaitingRecoveryConfirm = "awaiting_recovery_confirm"
        case journalMismatch = "journal_mismatch"
        case canRepairVat = "can_repair_vat"
        case stagingDir = "staging_dir"
        case isSyncing = "is_syncing"
        case autoSyncPaused = "auto_sync_paused"
        case driveDisconnected = "drive_disconnected"
        case autoSyncSecs = "auto_sync_secs"
        case vatLba = "vat_lba"
    }
}

struct ExportStagingResponse: Codable, Sendable {
    let ok: Bool
    let error: String?
    let warning: String?
    let exportedCount: Int?
    let skippedCount: Int?
    let failedCount: Int?

    enum CodingKeys: String, CodingKey {
        case ok, error, warning
        case exportedCount = "exported_count"
        case skippedCount = "skipped_count"
        case failedCount = "failed_count"
    }
}

struct ProbeResponse: Codable, Sendable {
    let ok: Bool
    let error: String?
    let ready: Bool?
    let profile: String?
    let discStatus: String?
    let isBlank: Bool?
    let freeBytes: UInt64?

    enum CodingKeys: String, CodingKey {
        case ok, error, ready, profile
        case discStatus = "disc_status"
        case isBlank = "is_blank"
        case freeBytes = "free_bytes"
    }
}

enum BackendPreference: String, CaseIterable, Identifiable, Sendable {
    case auto = "auto"
    case macfuse = "macfuse"
    case nfs = "nfs"

    var id: String { rawValue }

    var title: String {
        switch self {
        case .auto: return "自动（优先 macFUSE 5）"
        case .macfuse: return "macFUSE 5 (FSKit)"
        case .nfs: return "内置 NFSv3（零依赖）"
        }
    }
}

func formatBytes(_ bytes: UInt64) -> String {
    let b = Double(bytes)
    if bytes >= 1024 * 1024 * 1024 {
        return String(format: "%.2f GiB", b / (1024 * 1024 * 1024))
    } else if bytes >= 1024 * 1024 {
        return String(format: "%.1f MiB", b / (1024 * 1024))
    } else if bytes >= 1024 {
        return String(format: "%.1f KiB", b / 1024)
    } else {
        return "\(bytes) B"
    }
}
