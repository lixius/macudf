import AppKit
@preconcurrency import CoreServices
import Darwin
import Foundation

/// Finder integration for the mount root (`~/MacUDF/Discs`): sidebar favourite + disc folder icon.
///
/// Mounted discs live under `~/MacUDF/Discs/<label>` (FSKit/NFS mounts in the home folder do not
/// show up under Finder's "Locations"), so pinning that folder in the sidebar gives users the
/// familiar "the disc is right there" experience.
enum FinderIntegration {
    static var mountRootURL: URL {
        FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent("MacUDF/Discs", isDirectory: true)
    }

    // LSSharedFileList is deprecated but remains the only way to edit Finder's sidebar favourites.
    @available(macOS, deprecated: 10.11)
    private static func favoritesList() -> LSSharedFileList? {
        LSSharedFileListCreate(nil, kLSSharedFileListFavoriteItems.takeUnretainedValue(), nil)?
            .takeRetainedValue()
    }

    @available(macOS, deprecated: 10.11)
    private static func sidebarItems() -> [(LSSharedFileListItem, URL)] {
        guard let list = favoritesList() else { return [] }
        var seed: UInt32 = 0
        guard let items = LSSharedFileListCopySnapshot(list, &seed)?.takeRetainedValue()
            as? [LSSharedFileListItem] else { return [] }
        return items.compactMap { item in
            guard let url = LSSharedFileListItemCopyResolvedURL(item, 0, nil)?.takeRetainedValue() else {
                return nil
            }
            return (item, url as URL)
        }
    }

    @available(macOS, deprecated: 10.11)
    static func isInSidebar(url: URL = mountRootURL) -> Bool {
        let target = url.standardizedFileURL.path
        return sidebarItems().contains { $0.1.standardizedFileURL.path == target }
    }

    private typealias InsertItemURLFn = @convention(c) (
        UnsafeRawPointer,       // inList
        UnsafeRawPointer?,      // insertAfterThisItem (may be sentinel 0x1 / 0x2!)
        CFString?,              // inDisplayName
        UnsafeRawPointer?,      // inIconRef
        CFURL,                  // inURL
        CFDictionary?,          // inPropertiesToSet
        CFArray?                // inPropertiesToClear
    ) -> UnsafeMutableRawPointer?

    /// Adds `~/MacUDF/Discs` to the Finder sidebar (and gives it a disc icon). Returns success.
    @available(macOS, deprecated: 10.11)
    @discardableResult
    static func addToSidebar() -> Bool {
        try? FileManager.default.createDirectory(at: mountRootURL, withIntermediateDirectories: true)
        applyFolderIcon()
        return insertSidebarItem(url: mountRootURL, displayName: "MacUDF 光盘")
    }

    @available(macOS, deprecated: 10.11)
    @discardableResult
    static func insertSidebarItem(url: URL, displayName: String) -> Bool {
        if isInSidebar(url: url) { return true }
        guard let list = favoritesList(),
              let sym = dlsym(UnsafeMutableRawPointer(bitPattern: -2), "LSSharedFileListInsertItemURL")
        else { return false }
        // `kLSSharedFileListItemLast` is a magic sentinel pointer (`0x2`), NOT a real CF/ObjC
        // object. Calling `.takeUnretainedValue()` bridges it into Swift ARC which calls
        // `objc_retain(0x2)` and crashes with SIGSEGV! Pass its raw opaque pointer directly.
        let insertFn = unsafeBitCast(sym, to: InsertItemURLFn.self)
        let lastSentinel = kLSSharedFileListItemLast.toOpaque()
        let inserted: UnsafeMutableRawPointer? = withExtendedLifetime(list) {
            insertFn(
                Unmanaged.passUnretained(list).toOpaque(),
                lastSentinel,
                displayName as CFString,
                nil,
                url as CFURL,
                nil,
                nil
            )
        }
        if let ptr = inserted {
            Unmanaged<CFTypeRef>.fromOpaque(ptr).release()
            return true
        }
        return false
    }

    @available(macOS, deprecated: 10.11)
    @discardableResult
    static func removeFromSidebar(url targetURL: URL = mountRootURL) -> Bool {
        guard let list = favoritesList() else { return false }
        let target = targetURL.standardizedFileURL.path
        var removed = false
        for (item, url) in sidebarItems() where url.standardizedFileURL.path == target {
            removed = LSSharedFileListItemRemove(list, item) == noErr || removed
        }
        return removed
    }

    /// Give the mount root a recognisable optical-disc folder icon.
    static func applyFolderIcon() {
        let path = mountRootURL.path
        guard FileManager.default.fileExists(atPath: path) else { return }
        let size = NSSize(width: 512, height: 512)
        let folder = NSWorkspace.shared.icon(for: .folder)
        folder.size = size
        let cfg = NSImage.SymbolConfiguration(pointSize: 170, weight: .medium)
        guard let disc = NSImage(systemSymbolName: "opticaldisc.fill", accessibilityDescription: nil)?
            .withSymbolConfiguration(cfg) else { return }
        let composed = NSImage(size: size, flipped: false) { rect in
            folder.draw(in: rect)
            let d = disc.size
            let origin = NSPoint(x: rect.midX - d.width / 2, y: rect.midY - d.height / 2 - 30)
            NSColor.white.withAlphaComponent(0.92).set()
            let tinted = NSImage(size: d, flipped: false) { r in
                disc.draw(in: r)
                NSColor(calibratedWhite: 1, alpha: 0.9).set()
                r.fill(using: .sourceAtop)
                return true
            }
            tinted.draw(at: origin, from: .zero, operation: .sourceOver, fraction: 0.85)
            return true
        }
        NSWorkspace.shared.setIcon(composed, forFile: path, options: [])
    }
}
