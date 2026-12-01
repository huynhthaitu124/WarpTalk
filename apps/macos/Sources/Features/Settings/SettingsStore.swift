import Foundation

/// Native preferences (UserDefaults). Minimal on purpose: the web app owns product settings.
@MainActor
final class SettingsStore: ObservableObject {
    /// Hosted backend that Release builds talk to (nginx serves `/api` and LiveKit `/rtc`; no web UI there).
    static let hostedBackendURL = "https://warptalk.bigin.top"
    /// Local stack: Next.js dev server / web container, and the API port of the Docker stack (deploy/docker) and dev-up.sh.
    static let localWebURL = "http://localhost:3000"
    static let localBackendURL = "http://localhost:8090"
    #if DEBUG
    static let defaultWebURL = localWebURL
    static let defaultBackendURL = localBackendURL
    #else
    /// Release: the web export bundled in the app, proxying `/api` to the hosted backend. Testers need no Docker.
    static let defaultWebURL = WebURLPlan.bundledURL
    static let defaultBackendURL = hostedBackendURL
    #endif
    /// Tried after the configured URL when it is unreachable (the previous Vite dev server).
    static let defaultWebFallbackURLs = ""
    /// Earlier builds defaulted to :8080, which the Docker stack never served (and is often taken by other tools).
    private static let legacyBackendURL = "http://localhost:8080"
    static let defaultMeetingAppBundleId = "com.google.Chrome"
    private static let legacyViteURL = "http://localhost:5173"

    @Published var webURL: String { didSet { d.set(webURL, forKey: "webURL") } }
    /// Newline/comma separated fallback URLs, tried in order when `webURL` does not answer.
    @Published var webFallbackURLs: String { didSet { d.set(webFallbackURLs, forKey: "webFallbackURLs") } }
    @Published var backendURL: String { didSet { d.set(backendURL, forKey: "backendURL") } }
    /// The URL actually loaded in the web view (one of the candidates). The native bridge is only available to this origin.
    @Published private(set) var activeWebURL: String
    /// Default output device UID for dub playback (voice mode). "" = system default.
    @Published var dubOutputDeviceUID: String { didSet { d.set(dubOutputDeviceUID, forKey: "dubOutputDeviceUID") } }
    @Published var overlayClickThrough: Bool { didSet { d.set(overlayClickThrough, forKey: "overlayClickThrough") } }
    @Published var overlayHiddenFromScreenShare: Bool { didSet { d.set(overlayHiddenFromScreenShare, forKey: "overlayHiddenFromScreenShare") } }

    // Copilot (ADR 0001)
    /// Meeting app whose audio becomes the `others` channel when `startCopilotSession` gets no `appBundleId`.
    @Published var meetingAppBundleId: String { didSet { d.set(meetingAppBundleId, forKey: "meetingAppBundleId") } }
    /// Microphone (input device UID) for the `me` channel. "" = system default input.
    @Published var micDeviceUID: String { didSet { d.set(micDeviceUID, forKey: "micDeviceUID") } }
    @Published var overlayPosition: OverlayPosition { didSet { d.set(overlayPosition.rawValue, forKey: "overlayPosition") } }
    /// Show the overlay automatically while a copilot session runs.
    @Published var copilotAutoShowOverlay: Bool { didSet { d.set(copilotAutoShowOverlay, forKey: "copilotAutoShowOverlay") } }
    /// HIDDEN (no UI): use the core's fake STT for demos/offline. `defaults write <bundle id> copilotFakeStt -bool YES`.
    @Published var copilotFakeStt: Bool { didSet { d.set(copilotFakeStt, forKey: "copilotFakeStt") } }

    private let d = UserDefaults.standard

    init() {
        let d = UserDefaults.standard
        var web = d.string(forKey: "webURL") ?? Self.defaultWebURL
        // The old default pointed at Vite (5173), which no longer serves anything; the web app moved
        // to Next.js (port 3000). Always replace it, even if an earlier build already set the flag.
        if web == Self.legacyViteURL { web = Self.defaultWebURL; d.set(web, forKey: "webURL") }
        d.set(true, forKey: "webURLMigratedToNext")
        webFallbackURLs = d.string(forKey: "webFallbackURLs") ?? Self.defaultWebFallbackURLs
        var backend = d.string(forKey: "backendURL") ?? Self.defaultBackendURL
        if backend == Self.legacyBackendURL { backend = Self.defaultBackendURL; d.set(backend, forKey: "backendURL") }
        #if !DEBUG
        // Releases up to 0.2.10 targeted the local Docker stack. Move installs still on those defaults to the hosted
        // backend once; a URL the user typed later (e.g. the local stack again) is kept.
        if !d.bool(forKey: "hostedBackendMigrated") {
            if web == Self.localWebURL { web = Self.defaultWebURL; d.set(web, forKey: "webURL") }
            if backend == Self.localBackendURL { backend = Self.defaultBackendURL; d.set(backend, forKey: "backendURL") }
            d.set(true, forKey: "hostedBackendMigrated")
        }
        #endif
        webURL = web
        backendURL = backend
        activeWebURL = web
        dubOutputDeviceUID = d.string(forKey: "dubOutputDeviceUID") ?? ""
        overlayClickThrough = d.bool(forKey: "overlayClickThrough")
        // Product decision (ADR 0001): transparent meeting assistant, so the overlay is NOT hidden from screen share by default.
        overlayHiddenFromScreenShare = d.bool(forKey: "overlayHiddenFromScreenShare")
        meetingAppBundleId = d.string(forKey: "meetingAppBundleId") ?? Self.defaultMeetingAppBundleId
        micDeviceUID = d.string(forKey: "micDeviceUID") ?? ""
        overlayPosition = d.string(forKey: "overlayPosition").flatMap(OverlayPosition.init(rawValue:)) ?? .bottomCenter
        copilotAutoShowOverlay = d.object(forKey: "copilotAutoShowOverlay") as? Bool ?? true
        copilotFakeStt = d.bool(forKey: "copilotFakeStt")
    }

    func setActiveWebURL(_ url: String) { activeWebURL = url }
}

/// Where the floating overlay sits on the main screen.
enum OverlayPosition: String, CaseIterable, Identifiable {
    case bottomCenter, bottomLeft, bottomRight, topCenter, topLeft, topRight
    var id: String { rawValue }

    var label: String {
        switch self {
        case .bottomCenter: return "Dưới, giữa"
        case .bottomLeft: return "Dưới, trái"
        case .bottomRight: return "Dưới, phải"
        case .topCenter: return "Trên, giữa"
        case .topLeft: return "Trên, trái"
        case .topRight: return "Trên, phải"
        }
    }

    /// Window origin (AppKit coordinates: y grows upwards) for a window of `size` inside `frame` (the screen's visibleFrame).
    func origin(in frame: CGRect, size: CGSize, margin: CGFloat = 40) -> CGPoint {
        let x: CGFloat
        switch self {
        case .bottomCenter, .topCenter: x = frame.midX - size.width / 2
        case .bottomLeft, .topLeft: x = frame.minX + margin
        case .bottomRight, .topRight: x = frame.maxX - size.width - margin
        }
        let y: CGFloat
        switch self {
        case .bottomCenter, .bottomLeft, .bottomRight: y = frame.minY + margin
        case .topCenter, .topLeft, .topRight: y = frame.maxY - size.height - margin
        }
        return CGPoint(x: x, y: y)
    }
}
