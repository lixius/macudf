import Foundation
import Testing

@testable import MacUDFApp

struct ModelsTests {
    @Test func decodesStatusWithNewFields() throws {
        let json = """
        {"ok":true,"auto_mount":true,"drives":[{"index":0,"name":"DVD RW","revision":"1.00","bsd_name":"disk4",
        "has_media":true,"is_mounted":false,"exclusive_available":true}],"active":null,"last_error":null,
        "mount_phase":"reading","mount_phase_secs":12,"mount_in_progress":true,
        "media_note":{"kind":"read_error","message":"坏扇区"},"log_path":"/tmp/daemon.log",
        "preventing_sleep":true,"fast_takeover":false,"logs":["16:00:00 hi"]}
        """
        let st = try UnixSocketRPC.decode(DaemonStatus.self, from: Data(json.utf8))
        #expect(st.mountPhase == "reading")
        #expect(st.mountPhaseSecs == 12)
        #expect(st.mediaNote == MediaNote(kind: "read_error", message: "坏扇区"))
        #expect(st.preventingSleep == true)
        #expect(st.fastTakeover == false)
        #expect(st.drives?.first?.bsdName == "disk4")
    }

    @Test func decodesMinimalErrorReply() throws {
        let st = try UnixSocketRPC.decode(DaemonStatus.self, from: Data(#"{"ok":false,"error":"busy"}"#.utf8))
        #expect(!st.ok)
        #expect(st.error == "busy")
        #expect(st.mountPhase == nil)
    }

    @Test func decodeErrorShowsRawReply() {
        do {
            _ = try UnixSocketRPC.decode(DaemonStatus.self, from: Data("not json".utf8))
            Issue.record("expected decode failure")
        } catch {
            let msg = (error as NSError).localizedDescription
            #expect(msg.contains("后台引擎响应无法解析"))
            #expect(msg.contains("not json"))
        }
    }

    @Test func discStatusTranslation() {
        #expect(discStatusTitle("Empty (Blank)") == "空白盘")
        #expect(discStatusTitle("Incomplete (Appendable)") == "未封盘，可追加写入")
        #expect(discStatusTitle("Complete (Finalized)") == "已封盘（只读）")
        #expect(discStatusTitle("No Media") == "无光盘")
        #expect(discStatusTitle("weird") == "weird")
    }

    @Test func mountPhaseTitles() {
        #expect(mountPhaseTitle("waiting_system").contains("macOS"))
        #expect(mountPhaseTitle("reading").contains("读取"))
        #expect(mountPhaseHint("reading") != nil)
        #expect(mountPhaseHint("mounting") == nil)
    }

    @Test func formatBytesIsHumanReadable() {
        #expect(formatBytes(512) == "512 B")
        #expect(formatBytes(1536) == "1.5 KiB")
        #expect(formatBytes(700 * 1024 * 1024) == "700.0 MiB")
    }

    @Test func firstLineStripsTrailingSecondLine() throws {
        let combined = #"{"ok":true,"mount_phase":null}"# + "\n" + #"{"ok":false,"error":"trailing"}"# + "\n"
        let frame = UnixSocketRPC.firstLine(of: Data(combined.utf8))
        let st = try UnixSocketRPC.decode(DaemonStatus.self, from: frame)
        #expect(st.ok == true)
    }

    @Test func macfuseVersionComparison() {
        #expect(MacFuseInstaller.isVersionOlder("5.2.0", than: "5.5.0"))
        #expect(MacFuseInstaller.isVersionOlder("5.4.9", than: "5.5.0"))
        #expect(!MacFuseInstaller.isVersionOlder("5.5.0", than: "5.5.0"))
        #expect(!MacFuseInstaller.isVersionOlder("5.5.1", than: "5.5.0"))
        #expect(!MacFuseInstaller.isVersionOlder("5.10.0", than: "5.5.0"))
    }

    @Test func finderSidebarInsertAndRemoveDoesNotCrash() throws {
        let tmp = FileManager.default.temporaryDirectory
            .appendingPathComponent("macudf-sidebar-test-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmp, withIntermediateDirectories: true)
        defer {
            FinderIntegration.removeFromSidebar(url: tmp)
            try? FileManager.default.removeItem(at: tmp)
        }
        #expect(!FinderIntegration.isInSidebar(url: tmp))
        #expect(FinderIntegration.insertSidebarItem(url: tmp, displayName: "MacUDF Test"))
        #expect(FinderIntegration.isInSidebar(url: tmp))
        #expect(FinderIntegration.removeFromSidebar(url: tmp))
        #expect(!FinderIntegration.isInSidebar(url: tmp))
    }
}
