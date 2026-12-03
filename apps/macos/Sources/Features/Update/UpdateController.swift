import SwiftUI
import Sparkle

/// In-app updates via Sparkle 2. The feed is `SUFeedURL` in Info.plist (the appcast.xml asset of the latest
/// GitHub release); every update zip is EdDSA-signed by `make release` and checked against `SUPublicEDKey`.
/// Checks on launch and hourly (`SUScheduledCheckInterval`), plus the "Check for Updates…" menu item.
///
/// Updates are off for dev builds (run from an Xcode/`make` build folder), so they never replace a build tree.
/// Testing override: `defaults write <bundle id> WTUpdateFeedURL http://localhost:8765/appcast.xml`.
@MainActor
final class UpdateController: NSObject, ObservableObject {
    @Published private(set) var canCheckForUpdates = false
    let isEnabled: Bool
    private var controller: SPUStandardUpdaterController?
    private var observation: NSKeyValueObservation?

    override init() {
        let bundle = Bundle.main
        let hasKey = !((bundle.object(forInfoDictionaryKey: "SUPublicEDKey") as? String) ?? "").isEmpty
        isEnabled = hasKey && !InstallLocationPolicy.isDevBuild(bundle.bundleURL)
        super.init()
        guard isEnabled else { return }
        let controller = SPUStandardUpdaterController(startingUpdater: false, updaterDelegate: self, userDriverDelegate: nil)
        self.controller = controller
        observation = controller.updater.observe(\.canCheckForUpdates, options: [.initial, .new]) { [weak self] updater, _ in
            let can = updater.canCheckForUpdates
            Task { @MainActor in self?.canCheckForUpdates = can }
        }
        controller.startUpdater()
    }

    func checkForUpdates() { controller?.checkForUpdates(nil) }
}

extension UpdateController: SPUUpdaterDelegate {
    nonisolated func feedURLString(for updater: SPUUpdater) -> String? {
        let override = UserDefaults.standard.string(forKey: "WTUpdateFeedURL")?.trimmingCharacters(in: .whitespaces)
        return (override?.isEmpty ?? true) ? nil : override
    }
}

/// Menu item; its own view so it re-renders when `canCheckForUpdates` changes.
struct CheckForUpdatesButton: View {
    @ObservedObject var updates: UpdateController
    var body: some View {
        if updates.isEnabled {
            Button("Check for Updates…") { updates.checkForUpdates() }
                .disabled(!updates.canCheckForUpdates)
        }
    }
}
