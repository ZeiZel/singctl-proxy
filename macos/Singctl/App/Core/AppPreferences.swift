// AppPreferences.swift
//
// Local, per-machine UI preferences — deliberately NOT part of the daemon's
// `Settings` model (SETTINGS-GET/SET, see Models.swift): launch-at-login,
// menu-bar visibility, "confirm before switching to VPN", and the app
// appearance are choices about how THIS app behaves on THIS Mac, not
// something the daemon needs to know. Persisted via `UserDefaults` (the
// preview harness uses its own fixture suite, never the production domain).

import SwiftUI
import AppKit
import ServiceManagement

/// User-selectable app appearance. System follows macOS and is the default.
enum AppAppearance: String, CaseIterable, Identifiable {
    case system, light, dark

    var id: String { rawValue }

    var label: String {
        switch self {
        case .system: return "System"
        case .light: return "Light"
        case .dark: return "Dark"
        }
    }

    var colorScheme: ColorScheme? {
        switch self {
        case .system: return nil
        case .light: return .light
        case .dark: return .dark
        }
    }
}

@MainActor
final class AppPreferences: ObservableObject {
    static let appearanceDefaultsKey = "pref.appearanceMode"

    static let shared: AppPreferences = {
        #if SCREENSHOT_HARNESS
        // The preview renderer must neither read the shipping app's defaults
        // nor ask ServiceManagement about a real login item. Its suite belongs
        // only to the command-line fixture process.
        let suite = "com.singctl.preview.fixture"
        let defaults = UserDefaults(suiteName: suite)!
        defaults.removePersistentDomain(forName: suite)
        return AppPreferences(defaults: defaults, readsLoginItemStatus: false)
        #else
        return AppPreferences()
        #endif
    }()

    private enum Keys {
        static let launchAtLogin = "pref.launchAtLogin"
        static let showMenuBarItem = "pref.showMenuBarItem"
        static let confirmBeforeVPN = "pref.confirmBeforeVPN"
        static let defaultLogLevelFilter = "pref.defaultLogLevelFilter"
        static let logRetentionLines = "pref.logRetentionLines"
    }

    private let defaults: UserDefaults

    @Published private(set) var launchAtLogin: Bool

    /// Whether the `NSStatusItem` menu-bar presence should exist.
    @Published var showMenuBarItem: Bool {
        didSet { defaults.set(showMenuBarItem, forKey: Keys.showMenuBarItem) }
    }

    /// Whether switching the mode to "vpn" should ask for confirmation first.
    @Published var confirmBeforeVPN: Bool {
        didSet { defaults.set(confirmBeforeVPN, forKey: Keys.confirmBeforeVPN) }
    }

    /// System (default), Light, or Dark. Persisted and observed live by
    /// `AppTheme` on both the main window and the menu-bar popover.
    @Published var appearanceMode: AppAppearance {
        didSet { defaults.set(appearanceMode.rawValue, forKey: Self.appearanceDefaultsKey) }
    }

    var preferredColorScheme: ColorScheme? { appearanceMode.colorScheme }

    /// A `LogLevel.rawValue`, or `nil` for "All levels".
    @Published var defaultLogLevelFilter: String? {
        didSet { defaults.set(defaultLogLevelFilter, forKey: Keys.defaultLogLevelFilter) }
    }

    /// How many lines `LogsModel` keeps in memory before trimming.
    @Published var logRetentionLines: Int {
        didSet { defaults.set(logRetentionLines, forKey: Keys.logRetentionLines) }
    }

    init(defaults: UserDefaults = .standard, readsLoginItemStatus: Bool = true) {
        self.defaults = defaults
        self.launchAtLogin = readsLoginItemStatus && SMAppService.mainApp.status == .enabled
        self.showMenuBarItem = defaults.object(forKey: Keys.showMenuBarItem) as? Bool ?? true
        self.confirmBeforeVPN = defaults.object(forKey: Keys.confirmBeforeVPN) as? Bool ?? true
        let rawAppearance = defaults.string(forKey: Self.appearanceDefaultsKey)
        self.appearanceMode = rawAppearance.flatMap(AppAppearance.init(rawValue:)) ?? .system
        self.defaultLogLevelFilter = defaults.string(forKey: Keys.defaultLogLevelFilter)
        self.logRetentionLines = defaults.object(forKey: Keys.logRetentionLines) as? Int ?? 4_000
    }

    /// Registers/unregisters the app as a login item.
    func setLaunchAtLogin(_ on: Bool) {
        #if SCREENSHOT_HARNESS
        // Captures never register or unregister a real login item.
        launchAtLogin = on
        return
        #else
        do {
            if on {
                try SMAppService.mainApp.register()
            } else {
                try SMAppService.mainApp.unregister()
            }
            launchAtLogin = on
        } catch {
            launchAtLogin = SMAppService.mainApp.status == .enabled
        }
        #endif
    }

    /// Presents a confirmation alert before switching to VPN mode, unless
    /// the user has turned that off.
    func confirmVPNSwitch() -> Bool {
        guard confirmBeforeVPN else { return true }
        let alert = NSAlert()
        alert.messageText = "Switch to VPN mode?"
        alert.informativeText = "VPN mode reroutes all system traffic through singctl, not just apps pointed at the proxy. You can turn this confirmation off in Settings → General."
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Switch to VPN")
        alert.addButton(withTitle: "Cancel")
        return alert.runModal() == .alertFirstButtonReturn
    }
}
