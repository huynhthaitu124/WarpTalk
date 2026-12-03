import AppKit

/// Pure rules for where WarpTalk.app should live (unit-tested).
enum InstallLocationPolicy {
    static let applicationsDir = URL(fileURLWithPath: "/Applications", isDirectory: true)

    /// A build product of Xcode / `make` (DerivedData, apps/macos/build incl. the `make release` staging copy in
    /// build/dist): never moved, updated or trashed.
    static func isDevBuild(_ url: URL) -> Bool {
        let p = url.standardizedFileURL.path
        return p.contains("/Build/Products/") || p.contains("/DerivedData/") || p.contains("/build/dist/")
    }

    /// Opened from a quarantined download: macOS runs it from a random read-only path.
    static func isTranslocated(_ url: URL) -> Bool { url.path.contains("/AppTranslocation/") }

    static func isInApplications(_ url: URL) -> Bool {
        url.standardizedFileURL.deletingLastPathComponent().path == applicationsDir.path
    }

    /// Other installed copies that should go: not this one, not dev builds, not already in a Trash.
    static func duplicates(of current: URL, among candidates: [URL]) -> [URL] {
        let me = current.standardizedFileURL.resolvingSymlinksInPath().path
        var seen = Set<String>()
        return candidates.filter { url in
            let p = url.standardizedFileURL.resolvingSymlinksInPath().path
            guard p != me, seen.insert(p).inserted else { return false }
            return !isDevBuild(url) && !isTranslocated(url) && !p.contains("/.Trash/")
        }
    }
}

/// Keeps exactly one WarpTalk.app, in /Applications, so updates and macOS permission grants
/// always apply to the copy the tester actually opens.
/// 1. Running from anywhere else (Downloads, a translocated path): offer to move into /Applications.
/// 2. Running from /Applications: offer to move other copies (same bundle id) to the Trash.
@MainActor
enum InstallLocation {
    private static let ignoredKey = "WTIgnoredDuplicateApps"

    static func checkOnLaunch() {
        let me = Bundle.main.bundleURL
        guard !InstallLocationPolicy.isDevBuild(me) else { return }
        if !InstallLocationPolicy.isInApplications(me) {
            offerMoveToApplications(me)
        } else {
            offerTrashDuplicates(me)
        }
    }

    private static func offerMoveToApplications(_ me: URL) {
        let alert = NSAlert()
        alert.messageText = "Chuyển WarpTalk vào thư mục Applications?"
        alert.informativeText = "WarpTalk chỉ tự cập nhật và giữ quyền Micro / Ghi âm hệ thống khi chạy từ /Applications. "
            + "Bản WarpTalk cũ trong /Applications (nếu có) sẽ được chuyển vào Thùng rác."
        alert.addButton(withTitle: "Chuyển vào Applications")
        alert.addButton(withTitle: "Để sau")
        NSApp.activate(ignoringOtherApps: true)
        guard alert.runModal() == .alertFirstButtonReturn else { return }

        let dest = InstallLocationPolicy.applicationsDir.appendingPathComponent(me.lastPathComponent)
        let fm = FileManager.default
        do {
            if fm.fileExists(atPath: dest.path) { try fm.trashItem(at: dest, resultingItemURL: nil) }
            try fm.copyItem(at: me, to: dest)
        } catch {
            let fail = NSAlert()
            fail.messageText = "Không chuyển được WarpTalk"
            fail.informativeText = "Hãy kéo WarpTalk.app vào thư mục Applications bằng Finder.\n\n\(error.localizedDescription)"
            fail.runModal()
            return
        }
        // The copy we leave behind would be a duplicate; a translocated path is read-only (the original stays in Downloads).
        if !InstallLocationPolicy.isTranslocated(me) { try? fm.trashItem(at: me, resultingItemURL: nil) }
        relaunch(dest)
    }

    private static func offerTrashDuplicates(_ me: URL) {
        guard let id = Bundle.main.bundleIdentifier else { return }
        let ignored = Set(UserDefaults.standard.stringArray(forKey: ignoredKey) ?? [])
        let dups = InstallLocationPolicy.duplicates(of: me, among: NSWorkspace.shared.urlsForApplications(withBundleIdentifier: id))
            .filter { !ignored.contains($0.path) }
        guard !dups.isEmpty else { return }

        let alert = NSAlert()
        alert.messageText = "Có \(dups.count) bản WarpTalk khác trên máy"
        alert.informativeText = "Nhiều bản cùng lúc làm macOS cấp quyền nhầm bản và mở nhầm phiên bản cũ. "
            + "Chuyển các bản này vào Thùng rác?\n\n" + dups.map(\.path).joined(separator: "\n")
        alert.addButton(withTitle: "Chuyển vào Thùng rác")
        alert.addButton(withTitle: "Giữ lại")
        NSApp.activate(ignoringOtherApps: true)
        if alert.runModal() == .alertFirstButtonReturn {
            for url in dups { try? FileManager.default.trashItem(at: url, resultingItemURL: nil) }
        } else {
            UserDefaults.standard.set(Array(ignored.union(dups.map(\.path))), forKey: ignoredKey)
        }
    }

    private static func relaunch(_ app: URL) {
        let cfg = NSWorkspace.OpenConfiguration()
        cfg.createsNewApplicationInstance = true
        NSWorkspace.shared.openApplication(at: app, configuration: cfg) { _, _ in
            DispatchQueue.main.async { NSApp.terminate(nil) }
        }
    }
}
