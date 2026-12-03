import AppKit
import AVFoundation
import Foundation
import WebKit

/// Native side of `window.warptalkNative` (see apps/macos/BRIDGE.md).
/// Uses `WKScriptMessageHandlerWithReply`, so JS `postMessage` returns a Promise.
@MainActor
final class NativeBridge: NSObject, WKScriptMessageHandlerWithReply {
    static let handlerName = "warptalk"
    weak var webView: WKWebView?

    private let capture: NativeCaptureController
    private let copilot: CopilotSessionController
    private let overlay: OverlayController
    private let overlayModel: OverlayModel
    private let overlayWeb: OverlayWebController
    private let permissions: PermissionsManager
    private let settings: SettingsStore
    private let context: ProjectContextController

    init(capture: NativeCaptureController, copilot: CopilotSessionController, overlay: OverlayController, overlayModel: OverlayModel,
         overlayWeb: OverlayWebController, permissions: PermissionsManager, settings: SettingsStore,
         context: ProjectContextController? = nil) {
        self.capture = capture; self.copilot = copilot; self.overlay = overlay; self.overlayModel = overlayModel; self.overlayWeb = overlayWeb
        self.permissions = permissions; self.settings = settings
        let context = context ?? ProjectContextController()
        self.context = context
        super.init()
        context.emit = { [weak self] type, payload in self?.dispatch(type, payload) }
        overlayWeb.onClosed = { [weak self] in self?.dispatch("overlay-command", ["command": "closed"]) }
        capture.emit = { [weak self] type, payload in self?.dispatch(type, payload) }
        copilot.emit = { [weak self] type, payload in self?.dispatch(type, payload) }
        // Copilot mode of the overlay follows the session; the web app drives suggestions (pushOverlaySuggestion).
        copilot.onOverlayEvent = { [overlayModel] ev in overlayModel.applyCopilot(ev) }
        copilot.onSessionActive = { [overlay, overlayModel, settings] active, req in
            if active {
                overlayModel.enterCopilotMode(meName: req?.meName, othersName: req?.othersName)
                if settings.copilotAutoShowOverlay { overlay.show() }
            } else {
                overlayModel.exitCopilotMode()
            }
        }
        // Opt-in (`nativeOverlayCaptions`): the native listener's own `captions` packets drive the overlay.
        capture.onCaption = { [overlayModel] u in
            overlayModel.push(speaker: u.speaker, text: u.text, translation: u.translation, segmentId: u.segmentId, isFinal: u.isFinal)
        }
    }

    // MARK: WKScriptMessageHandlerWithReply

    func userContentController(_ ucc: WKUserContentController, didReceive message: WKScriptMessage,
                               replyHandler: @escaping (Any?, String?) -> Void) {
        // Signature: WKScriptMessageHandlerWithReply.h:90 (macOS 11+): replyHandler(Any?, String?), at most once; a non-nil
        // second argument rejects the JS promise, so errors travel inside the `{ok:false,error}` payload instead.
        let origin = message.frameInfo.securityOrigin
        guard message.frameInfo.isMainFrame,
              OriginPolicy.isTrusted(scheme: origin.protocol, host: origin.host, port: origin.port, allowed: settings.activeWebURL) else {
            replyHandler(BridgeReply.fail("FORBIDDEN_ORIGIN", "Origin không được phép dùng native bridge."), nil)
            return
        }
        guard let req = BridgeRequest(message.body) else {
            replyHandler(BridgeReply.fail("INVALID_ARGUMENT", "Yêu cầu bridge không hợp lệ."), nil)
            return
        }
        Task { @MainActor in
            do { replyHandler(BridgeReply.ok(try await self.handle(req)), nil) }
            catch {
                let e = NativeCaptureController.map(error)
                replyHandler(BridgeReply.fail(e.code, e.message), nil)
            }
        }
    }

    // MARK: Methods

    private func handle(_ r: BridgeRequest) async throws -> Any {
        switch r.method {
        case "getCapabilities": return capabilities()
        case "listAudioApps": return listAudioApps()
        case "startExternalCapture":
            let mode = r.optString("mode") ?? "text"
            guard mode == "text" || mode == "voice" else { throw BridgeError(code: "INVALID_ARGUMENT", message: "mode phải là 'text' hoặc 'voice'.") }
            let backend = r.optString("captureBackend") ?? "auto"
            guard ["auto", "processTap", "screenCaptureKit"].contains(backend) else {
                throw BridgeError(code: "INVALID_ARGUMENT", message: "captureBackend không hợp lệ.")
            }
            try await capture.start(StartCaptureParams(
                appBundleId: try r.string("appBundleId"), roomId: try r.string("roomId"), mode: mode,
                accessToken: try r.string("accessToken"), backendUrl: r.optString("backendUrl"),
                heartbeatIntervalSeconds: r.optDouble("heartbeatIntervalSeconds") ?? 15,
                listenLanguage: r.optString("listenLanguage"), dubOutputDeviceUid: r.optString("dubOutputDeviceUid"),
                captureBackend: backend, nativeOverlayCaptions: r.optBool("nativeOverlayCaptions") ?? false,
                deviceId: r.optString("deviceId")))
            return capture.status()
        case "stopExternalCapture":
            await capture.stop()
            return capture.status()
        case "captureStatus": return capture.status()
        case "updateAuth":
            let token = try r.string("accessToken")
            capture.updateToken(token)
            copilot.updateBearer(token)
            return ["updated": true]
        case "startCopilotSession":
            return try await copilot.startCopilotSession(try CopilotStartRequest.parse(r))
        case "stopCopilotSession": return await copilot.stopCopilotSession()
        case "copilotStatus": return copilot.copilotStatus()
        case "pushOverlaySuggestion":
            overlayModel.upsertSuggestion(try OverlaySuggestion.parse(r))
            return NSNull()
        case "clearOverlaySuggestion":
            overlayModel.removeSuggestion(id: try r.string("id"))
            return NSNull()
        case "showOverlay":
            guard let v = r.optBool("visible") else { throw BridgeError(code: "INVALID_ARGUMENT", message: "Thiếu 'visible' (bool).") }
            overlay.setVisible(v)
            return ["visible": overlay.isVisible]
        case "pushOverlayCaption":
            overlayModel.push(speaker: r.optString("speaker") ?? "", text: try r.string("text"),
                              translation: r.optString("translation"), segmentId: r.optString("segmentId"),
                              isFinal: r.optBool("isFinal") ?? true)
            return NSNull()
        case "clearOverlay": overlayModel.clear(); return NSNull()
        case "openOverlayWindow":
            overlayWeb.open(bridge: self)
            return ["visible": overlayWeb.isVisible]
        case "closeOverlayWindow":
            overlayWeb.close()
            return ["visible": false]
        case "pushOverlayState":
            guard let state = r.params["state"] as? [String: Any], JSONSerialization.isValidJSONObject(state),
                  let data = try? JSONSerialization.data(withJSONObject: state),
                  let json = String(data: data, encoding: .utf8) else {
                throw BridgeError(code: "INVALID_ARGUMENT", message: "Thiếu 'state' (object).")
            }
            overlayWeb.push(json: json)
            return NSNull()
        case "overlayCommand":
            let command = try r.string("command")
            if command == "expand" || command == "collapse" {     // window layout only, handled here
                overlayWeb.setExpanded(command == "expand")
                return NSNull()
            }
            if command == "hide" { overlayWeb.hide(); return NSNull() }
            if command == "glass" { overlayWeb.setGlass(r.optString("value") ?? ""); return NSNull() }
            if command == "drag" { overlayWeb.drag(r.optString("value") ?? ""); return NSNull() }
            if command == "hitrect" { overlayWeb.setHitRect(r.optString("value") ?? ""); return NSNull() }
            if command == "resize" {                                     // value "WxH" in points
                let parts = (r.optString("value") ?? "").split(separator: "x").compactMap { Double($0) }
                if parts.count == 2 { overlayWeb.resizeCard(width: parts[0], height: parts[1]) }
                return NSNull()
            }
            var payload: [String: Any] = ["command": command]
            if let v = r.optString("value") { payload["value"] = v }
            dispatch("overlay-command", payload)
            return NSNull()
        case "setOverlayOptions":
            if let b = r.optBool("clickThrough") { settings.overlayClickThrough = b }
            if let b = r.optBool("hideFromScreenShare") { settings.overlayHiddenFromScreenShare = b; overlayWeb.applySharing() }
            return ["clickThrough": settings.overlayClickThrough, "hideFromScreenShare": settings.overlayHiddenFromScreenShare]
        case "permissions": return permissions.snapshot()
        // Project folders as meeting context (docs/architecture/local-folder-context.md).
        case "contextFolders": return context.list()
        case "addContextFolder": return try await context.add()
        case "removeContextFolder": return try await context.remove(id: try r.string("id"))
        case "contextStatus": return try await context.status(id: try r.string("id"))
        case "attachContext": return try await context.attach(id: r.optString("id"))
        case "attachedContext": return context.attached()
        case "contextSearch":
            let k = Int(r.optDouble("k") ?? 4)
            return try await context.search(text: try r.string("text"), k: k)
        case "requestPermission":
            switch try r.string("kind") {
            case "microphone": await permissions.requestMicrophone()
            case "screenRecording": permissions.requestScreenRecording()
            case "audioCapture":
                throw BridgeError(code: "NOT_REQUESTABLE", message: "Quyền audioCapture chỉ hiện hộp thoại khi bắt đầu capture lần đầu; dùng openSystemSettings('audioCapture') để chỉnh.")
            default: throw BridgeError(code: "INVALID_ARGUMENT", message: "kind không hợp lệ.")
            }
            return permissions.snapshot()
        case "openSystemSettings":
            guard let pane = PermissionsManager.Pane.from(wire: try r.string("pane")) else {
                throw BridgeError(code: "INVALID_ARGUMENT", message: "pane không hợp lệ.")
            }
            permissions.open(pane)
            return NSNull()
        default:
            throw BridgeError(code: "UNKNOWN_METHOD", message: "Không có method '\(r.method)'.")
        }
    }

    private func capabilities() -> [String: Any] {
        let os = ProcessInfo.processInfo.operatingSystemVersion
        let outs = DeviceManager.outputDevices()
        return [
            "version": 1,
            "platform": "macos",
            "osVersion": "\(os.majorVersion).\(os.minorVersion).\(os.patchVersion)",
            "processTap": ProcessInfo.processInfo.isOperatingSystemAtLeast(OperatingSystemVersion(majorVersion: 14, minorVersion: 2, patchVersion: 0)),
            "screenCaptureKit": true,
            "voiceMode": true,
            "overlay": true,
            "overlayWindow": true,
            "copilot": CopilotEngines.isAvailable,   // false: built without `make core`, startCopilotSession fails ENGINE_UNAVAILABLE
            "projectContext": ProjectContextController.isAvailable,   // contextFolders / contextSearch (same build requirement)
            "inputDevices": DeviceManager.inputDevices().map { ["uid": $0.uid, "name": $0.name] },
            "supportedApps": MeetingAppSpec.all.map { ["name": $0.name, "bundleIds": $0.bundleIDs] },
            "outputDevices": outs.map { ["uid": $0.uid, "name": $0.name, "isVirtual": DeviceManager.isVirtual($0)] },
            "blackHoleInstalled": outs.contains { $0.name.lowercased().contains("blackhole") },
            // Every language in System Settings > Language & Region (the web view only sees the
            // first), plus the region: people often run macOS in English but speak another language.
            "preferredLanguages": Locale.preferredLanguages,
            "region": Locale.current.region?.identifier ?? "",
        ]
    }

    private func listAudioApps() -> [[String: Any]] {
        let processes = DeviceManager.audioProcesses()
        return RunningMeetingApps.current().map { t in
            let ids = Set(DeviceManager.processObjects(for: t))
            let mine = processes.filter { ids.contains($0.objectID) }
            let producing = mine.contains { $0.isRunningOutput }
            let usingMic = mine.contains { $0.isRunningInput }
            var row: [String: Any] = ["bundleId": t.bundleID, "name": t.name, "pid": Int(t.pid), "producingAudio": producing, "usingMic": usingMic]
            let titles = CallWindows.titles(pid: t.pid)
            // Browser tab URLs (Automation prompt once): without Screen Recording permission, or when the browser
            // holds the mic but its visible (active) tabs show no call, e.g. the user switched away from the call tab.
            let tabs = CallWindows.needsTabURLs(titles: titles, usingMic: usingMic) ? BrowserTabs.tabs(bundleID: t.bundleID) : nil
            let call = CallWindows.detect(bundleID: t.bundleID, titles: titles, tabURLs: tabs?.map(\.url),
                                          tabTitles: tabs?.map(\.title), usingMic: usingMic)
            if let open = call.open { row["callOpen"] = open }
            if let code = call.code { row["callCode"] = code }
            if let provider = call.provider { row["callProvider"] = provider }
            return row
        }
    }

    // MARK: Events -> window 'warptalk-native'

    func dispatch(_ type: String, _ payload: [String: Any]) {
        var detail = payload
        detail["type"] = type
        detail["ts"] = APIDates.string(Date())
        guard JSONSerialization.isValidJSONObject(detail),
              let data = try? JSONSerialization.data(withJSONObject: detail),
              let json = String(data: data, encoding: .utf8) else { return }
        webView?.evaluateJavaScript("window.dispatchEvent(new CustomEvent('warptalk-native',{detail:\(json)}))", completionHandler: nil)
    }
}

/// Whether a meeting app is in a call, from window titles ("Meet - abc-defg-hij", "Zoom Meeting"),
/// browser tab URLs and, for Microsoft Teams, whether it holds the microphone (Teams keeps the mic
/// open for the whole call, muted or not, and releases it when the call ends; its window titles
/// alone cannot tell a meeting from a chat named "... meeting"). `open == nil` when nothing can be
/// read (no Screen Recording permission and no other signal): the caller must then not infer anything.
enum CallWindows {
    struct Call: Equatable {
        var open: Bool?
        /// Google Meet code, so the copilot can be offered for that call.
        var code: String?
        /// "google_meet" | "teams" while `open == true`.
        var provider: String?
    }

    /// Titles of the app's normal windows; `nil` when none is readable (no Screen Recording permission).
    static func titles(pid: pid_t) -> [String]? {
        guard let info = CGWindowListCopyWindowInfo([.optionAll, .excludeDesktopElements], kCGNullWindowID)
            as? [[String: Any]] else { return nil }
        let titles = info.compactMap { w -> String? in
            guard (w[kCGWindowOwnerPID as String] as? Int).map(pid_t.init) == pid,
                  (w[kCGWindowLayer as String] as? Int) == 0 else { return nil }
            return w[kCGWindowName as String] as? String
        }
        return titles.contains(where: { !$0.isEmpty }) ? titles : nil
    }

    /// Tabs are read whenever the visible titles show no call: the call tab may sit behind another tab
    /// (a YouTube tab in front of a muted Meet call looks like "no call" from window titles alone).
    static func needsTabURLs(titles: [String]?, usingMic: Bool) -> Bool {
        guard let titles else { return true }
        return meetCode(titles: titles) == nil && !(usingMic && titles.contains(where: isTeamsWebTitle))
    }

    static func isTeamsApp(_ bundleID: String) -> Bool { bundleID.lowercased().hasPrefix("com.microsoft.teams") }

    /// Pure decision from what could be read, so it is unit-tested.
    /// - titles: the app's window titles (`nil` = unreadable). For a browser only the active tab of each window shows.
    /// - tabURLs: every tab URL of a browser, read via Apple Events when titles are unreadable (`nil` = unknown).
    /// - tabTitles: every tab title of a browser (`nil` = unknown). A tab still titled "Meet - <code>" is in
    ///   the call even when it is not the active tab and the mic is muted.
    static func detect(bundleID: String, titles: [String]?, tabURLs: [String]?, tabTitles: [String]? = nil,
                       usingMic: Bool) -> Call {
        let id = bundleID.lowercased()
        if isTeamsApp(id) {
            // Desktop Teams ("Microsoft Teams" / MSTeams): the mic is the call. A meeting window title helps while
            // Teams has not opened the mic yet (joined without audio); titles of chats/tabs never count.
            let open = usingMic || (titles?.contains(where: isTeamsDesktopCallTitle) ?? false)
            return Call(open: open, code: nil, provider: open ? "teams" : nil)
        }
        if id.contains("zoom") {
            guard let titles else { return Call() }
            return Call(open: titles.contains { $0.range(of: "zoom (meeting|webinar)", options: [.regularExpression, .caseInsensitive]) != nil })
        }
        // Browsers: Google Meet titles its call tab "Meet - <code>" (only the active tab of each window is
        // visible, so a switched tab reads as "no call": callers debounce). Teams on the web keeps the same URL
        // in and out of a call (teams.microsoft.com/v2/), so a Teams tab + the browser holding the mic is the call.
        // A Meet URL alone may be a "you left the meeting" page: count it only while titles are unreadable or the mic is held.
        let urlMeet = titles == nil || usingMic ? tabURLs.flatMap { BrowserTabs.codesIn($0.joined(separator: "\n")).first } : nil
        let meetCode = meetCode(titles: titles) ?? meetCode(titles: tabTitles) ?? urlMeet
        let teamsTab = (titles?.contains(where: isTeamsWebTitle) ?? false) || (tabURLs?.contains(where: isTeamsWebURL) ?? false)
        let teamsCall = teamsTab && usingMic
        if let meetCode { return Call(open: true, code: meetCode, provider: "google_meet") }
        if teamsCall { return Call(open: true, code: nil, provider: "teams") }
        if titles == nil && tabURLs == nil { return Call() }
        return Call(open: false)
    }

    /// Main-window sections of desktop Teams ("Chat | Name | Microsoft Teams", "Calendar | ..."):
    /// never a call, even when the chat is named after a meeting.
    private static let teamsSections = ["activity", "chat", "teams", "calendar", "calls", "files", "apps", "onedrive",
                                        "copilot", "community", "communities", "help", "settings", "search",
                                        "hoạt động", "trò chuyện", "lịch", "cuộc gọi", "tệp"]

    static func isTeamsDesktopCallTitle(_ title: String) -> Bool {
        let t = title.trimmingCharacters(in: .whitespaces).lowercased()
        guard !t.isEmpty else { return false }
        if let first = t.components(separatedBy: " | ").first, t.contains(" | "), teamsSections.contains(first) { return false }
        // "Meeting with ...", "Meeting in \"General\"", "Call with ...", "Meet now", "Cuộc họp ..."; not "Calls"/"Calendar".
        return t.range(of: #"\b(meeting|meet now|call|cuộc họp|cuộc gọi với)\b"#, options: .regularExpression) != nil
    }

    static func isTeamsWebTitle(_ title: String) -> Bool {
        title.range(of: "microsoft teams", options: .caseInsensitive) != nil
    }

    static func isTeamsWebURL(_ url: String) -> Bool {
        url.range(of: #"^https?://(teams\.microsoft\.com|teams\.live\.com|teams\.cloud\.microsoft)(/|$)"#,
                  options: [.regularExpression, .caseInsensitive]) != nil
    }

    /// Google Meet code ("abc-defg-hij") of a call window, so the app can offer the copilot for it.
    static func meetCode(titles: [String]?) -> String? {
        titles?.lazy.compactMap { meetCode(title: $0) }.first
    }

    static func meetCode(title: String) -> String? {
        guard let r = title.range(of: "^Meet [-–] [a-z]{3}-[a-z]{4}-[a-z]{3}", options: .regularExpression) else { return nil }
        return String(title[r].suffix(12))
    }
}

/// URLs of the open tabs of a running browser, read via Apple Events (`osascript`), so call detection
/// (Meet codes, Teams tabs) works without Screen Recording permission. macOS asks the user once
/// ("WarpTalk wants to control Google Chrome"). Runs off the main thread (the consent dialog would block
/// it) and is cached: callers poll, the first call returns `nil` and later ones the latest result.
enum BrowserTabs {
    struct Tab: Equatable {
        var url: String
        var title: String
    }

    /// One "URL<TAB>title" line per tab (Safari calls the title `name`).
    private static func script(_ bundleID: String, title: String) -> String {
        """
        set sep to ASCII character 9
        set out to ""
        tell application id "\(bundleID)"
            repeat with w in windows
                repeat with t in tabs of w
                    set out to out & (URL of t as text) & sep & (\(title) of t as text) & linefeed
                end repeat
            end repeat
        end tell
        return out
        """
    }

    private static let scripts: [String: String] = [
        "com.google.Chrome": script("com.google.Chrome", title: "title"),
        "com.microsoft.edgemac": script("com.microsoft.edgemac", title: "title"),
        "com.apple.Safari": script("com.apple.Safari", title: "name"),
    ]
    private static let queue = DispatchQueue(label: "warptalk.browser-tabs")
    private static let lock = NSLock()
    private static var cache: [String: (tabs: [Tab]?, at: Date)] = [:]
    private static var running: Set<String> = []

    /// `nil` = unknown (not a supported browser, no result yet, or Automation denied).
    static func tabs(bundleID: String) -> [Tab]? {
        guard let script = scripts[bundleID] else { return nil }
        lock.lock()
        let hit = cache[bundleID]
        let start = (hit.map { Date().timeIntervalSince($0.at) > 2 } ?? true) && !running.contains(bundleID)
        if start { running.insert(bundleID) }
        lock.unlock()
        if start {
            queue.async {
                let tabs = run(script).map(parseTabs)
                lock.lock()
                cache[bundleID] = (tabs, Date())
                running.remove(bundleID)
                lock.unlock()
            }
        }
        return hit?.tabs
    }

    static func parseTabs(_ text: String) -> [Tab] {
        text.components(separatedBy: CharacterSet.newlines).compactMap { line in
            let parts = line.split(separator: "\t", maxSplits: 1, omittingEmptySubsequences: false)
            let url = parts.first.map { $0.trimmingCharacters(in: .whitespaces) } ?? ""
            guard !url.isEmpty, url != "missing value" else { return nil }
            let title = parts.count > 1 ? String(parts[1]).trimmingCharacters(in: .whitespaces) : ""
            return Tab(url: url, title: title == "missing value" ? "" : title)
        }
    }

    static func codesIn(_ text: String) -> [String] {
        let re = try? NSRegularExpression(pattern: "meet\\.google\\.com/([a-z]{3}-[a-z]{4}-[a-z]{3})(?![a-z])")
        let ns = text as NSString
        var out: [String] = []
        for m in re?.matches(in: text, range: NSRange(location: 0, length: ns.length)) ?? [] {
            let c = ns.substring(with: m.range(at: 1))
            if !out.contains(c) { out.append(c) }
        }
        return out
    }

    /// stdout of `osascript -e script`, `nil` on failure (denied, browser busy, timeout).
    private static func run(_ script: String) -> String? {
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/osascript")
        p.arguments = ["-e", script]
        let out = Pipe()
        p.standardOutput = out
        p.standardError = FileHandle.nullDevice
        do { try p.run() } catch { return nil }
        // The first run waits for the user's consent click; give up after a minute.
        DispatchQueue.global().asyncAfter(deadline: .now() + 60) { if p.isRunning { p.terminate() } }
        let data = out.fileHandleForReading.readDataToEndOfFile() // drains the pipe, so large outputs never block
        p.waitUntilExit()
        return p.terminationStatus == 0 ? String(data: data, encoding: .utf8) : nil
    }
}
