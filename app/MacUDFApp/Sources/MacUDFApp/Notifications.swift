import AppKit
import Foundation
@preconcurrency import UserNotifications

/// Posts macOS user notifications for background events (auto-mount, sync finished/failed,
/// safe-to-remove, unreadable disc) so users notice them without opening the popover.
final class NotificationPresenter: NSObject, UNUserNotificationCenterDelegate, @unchecked Sendable {
    static let shared = NotificationPresenter()

    static let enabledKey = "notificationsEnabled"

    var isEnabled: Bool {
        get { UserDefaults.standard.object(forKey: Self.enabledKey) as? Bool ?? true }
        set { UserDefaults.standard.set(newValue, forKey: Self.enabledKey) }
    }

    /// `requestAuthorization: false` only installs the delegate (first launch asks from onboarding).
    func setup(requestAuthorization: Bool = true) {
        let center = UNUserNotificationCenter.current()
        center.delegate = self
        if requestAuthorization {
            center.requestAuthorization(options: [.alert, .sound]) { _, _ in }
        }
    }

    /// `id` lets repeated events (e.g. the same sync failure) replace instead of stacking up.
    func post(title: String, body: String, id: String? = nil) {
        guard isEnabled else { return }
        let content = UNMutableNotificationContent()
        content.title = title
        content.body = body
        content.sound = .default
        let req = UNNotificationRequest(
            identifier: id ?? UUID().uuidString,
            content: content,
            trigger: nil
        )
        UNUserNotificationCenter.current().add(req) { _ in }
    }

    // Show banners even while MacUDF (a menu bar agent) is the active app.
    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        willPresent notification: UNNotification,
        withCompletionHandler completionHandler: @escaping (UNNotificationPresentationOptions) -> Void
    ) {
        completionHandler([.banner, .sound])
    }

    func userNotificationCenter(
        _ center: UNUserNotificationCenter,
        didReceive response: UNNotificationResponse,
        withCompletionHandler completionHandler: @escaping () -> Void
    ) {
        DispatchQueue.main.async {
            NotificationCenter.default.post(name: .macUDFShowPopover, object: nil)
        }
        completionHandler()
    }
}

extension Notification.Name {
    /// Clicking a MacUDF notification opens the menu bar popover.
    static let macUDFShowPopover = Notification.Name("MacUDFShowPopover")
}

/// Derive user-facing notifications from two consecutive daemon status snapshots.
enum StatusTransitionNotifier {
    static func notify(old: DaemonStatus, new: DaemonStatus) {
        let n = NotificationPresenter.shared
        let oldAct = old.active
        let newAct = new.active

        if oldAct == nil, let act = newAct {
            n.post(
                title: "光盘已挂载",
                body: "「\(act.label)」可以像 U 盘一样在访达中读写了。",
                id: "mounted"
            )
        }

        if let o = oldAct, newAct == nil {
            n.post(
                title: "光盘已卸载",
                body: o.dirtyCount > 0
                    ? "「\(o.label)」已卸载，未刻录的改动保留在本机暂存区。"
                    : "「\(o.label)」的改动已全部写入，现在可以取出光盘。",
                id: "unmounted"
            )
        }

        if let o = oldAct, let a = newAct {
            if o.isSyncing, !a.isSyncing, a.dirtyCount == 0, (new.lastError ?? "").isEmpty {
                n.post(title: "已刻录到光盘", body: "「\(a.label)」的全部改动已写入光盘。", id: "synced")
            }
            if a.autoSyncPaused == true, o.autoSyncPaused != true {
                n.post(
                    title: "自动同步已暂停",
                    body: "连续刻录失败，改动仍保留在本机。请打开 MacUDF 查看原因后手动同步。",
                    id: "sync-paused"
                )
            }
            if a.driveDisconnected == true, o.driveDisconnected != true {
                n.post(
                    title: "光驱已断开",
                    body: "未刻录的改动已安全保留在本机，重新连接光驱后可继续同步。",
                    id: "disconnected"
                )
            }
            if let err = new.lastError, !err.isEmpty, err != old.lastError {
                n.post(title: "MacUDF 操作失败", body: err, id: "error")
            }
        }

        if let note = new.mediaNote, note != old.mediaNote, note.kind != "cancelled" {
            let title: String
            switch note.kind {
            case "read_error": title = "光盘读取失败"
            case "mount_error": title = "光盘挂载失败"
            default: title = "非 MacUDF 光盘"
            }
            n.post(title: title, body: note.message, id: "media-note")
        }
    }
}
