// SingctlApp.swift — @main entry point.
//
// One regular windowed app (NavigationSplitView: sidebar + detail) that ALSO
// drives a menu-bar status item for quick glance/mode-toggle access. Shared
// state:
//   - `LiveStore` — the 2s poll loop, injected as `.environmentObject` so any
//     screen can `@EnvironmentObject var store: LiveStore`.
//   - `Backend` — status/mode/keys/settings/traffic/latency/connections,
//     injected via the custom `\.backend` environment key (see
//     AppModel.swift) so any kept screen can `@Environment(\.backend) var
//     backend`. One instance is constructed here and shared with `LiveStore`
//     so both see the same underlying `DaemonBackend`/`TunnelBackend`.
//
// The menu-bar presence is a plain AppKit `NSStatusItem` owned by
// `AppDelegate` rather than a `MenuBarExtra` scene, so a right-click can show
// a native `NSMenu` (mode switch + About/Quit) while a left-click keeps the
// exact same SwiftUI `MenuBarContentView` popover as before. `AppDelegate` is
// handed the SAME `store`/`backend` instances constructed below — see
// `init()`.
//
// The sidebar's `Section` cases (Navigation.swift) already differ per build
// flag; `DetailView` below mirrors that with matching `#if APPSTORE` guards
// so the switch stays exhaustive in both builds.

import SwiftUI
import AppKit
import Combine
import os.log

#if !SCREENSHOT_HARNESS
@main
struct SingctlApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var appDelegate
    @StateObject private var store: LiveStore
    @StateObject private var updates: UpdateController
    private let backend: Backend

    init() {
        let backend = SingctlApp.makeBackend()
        self.backend = backend
        let liveStore = LiveStore(backend: backend)
        _store = StateObject(wrappedValue: liveStore)
        // One app-wide updater coordinator; the Developer-ID build talks to
        // the daemon's UPDATE-* verbs, the App Store build is a no-op.
        _updates = StateObject(wrappedValue: UpdateController(service: SingctlApp.makeUpdateService()))
        // Hand the AppDelegate (already constructed by the adaptor above)
        // the SAME instances rather than letting it create its own, so
        // there's exactly one poll loop and one backend for the whole app.
        appDelegate.store = liveStore
        appDelegate.backend = backend
    }

    private static func makeBackend() -> Backend {
        #if APPSTORE
        TunnelBackend()
        #else
        DaemonBackend()
        #endif
    }

    private static func makeUpdateService() -> UpdateService {
        #if APPSTORE
        return UnsupportedUpdateService()
        #else
        return DaemonUpdateService()
        #endif
    }

    var body: some Scene {
        WindowGroup("Singctl", id: "main") {
            RootView()
                .environmentObject(store)
                .environmentObject(updates)
                .environment(\.backend, backend)
                .environment(\.updateController, updates)
                .appTheme()
                .onAppear {
                    // NOTE: store.start()/stop() is intentionally NOT tied to
                    // this window's lifecycle anymore — the poll loop now
                    // runs for the whole app's lifetime (started from
                    // AppDelegate.applicationDidFinishLaunching below) since
                    // it also drives the always-present menu-bar item, which
                    // must keep reflecting/applying mode changes even while
                    // this window is closed. LiveStore.start() is idempotent,
                    // so this is a harmless no-op on the common path where
                    // the window is already open at launch.
                    store.start()
                    // Idempotent: the first .onAppear runs the startup check,
                    // surfaces a pending "What's new" modal and starts the
                    // daily re-check; later window opens are no-ops.
                    updates.start()
                    #if !APPSTORE
                    // Headless/scripted activation: `open -a Singctl --args
                    // --activate-netext` submits the system-extension
                    // activation request without touching the UI (result
                    // still lands in AppsScreen's status card + os_log).
                    if CommandLine.arguments.contains("--activate-netext") {
                        SystemExtensionActivator.shared.activate()
                    }
                    #endif
                }
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: 1120, height: 760)
    }
}

/// App Store build has no GitHub/daemon updater; the UI disables itself.
@MainActor
final class UnsupportedUpdateService: UpdateService {
    func status() async throws -> UpdateStatus { unsupported }
    func check(manual: Bool) async throws -> UpdateStatus { unsupported }
    func install(version: String, token: String) async throws -> UpdateStatus { unsupported }
    func cancel() async throws -> UpdateStatus { unsupported }
    func configure(_ auto: UpdateAutoSettings) async throws -> UpdateStatus { unsupported }
    func later(version: String) async throws -> UpdateStatus { unsupported }
    func skip(version: String) async throws -> UpdateStatus { unsupported }

    private var unsupported: UpdateStatus {
        UpdateStatus(
            supported: false,
            currentVersion: Bundle.main.appVersion,
            limitation: "Updates are delivered through the Mac App Store in this build."
        )
    }
}
#endif

// MARK: - Menu-bar status item

/// Owns the app's `NSStatusItem`. Left-click shows the existing SwiftUI
/// `MenuBarContentView` in an `NSPopover` (identical content/behavior to the
/// former `MenuBarExtra`); right-click shows a native `NSMenu` for a fast
/// mode switch plus About/Quit. `store`/`backend` are set by `SingctlApp`
/// right after this delegate is constructed (see `SingctlApp.init()`) so
/// this never creates its own instances.
@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSPopoverDelegate {
    var store: LiveStore!
    var backend: Backend!

    private var statusItem: NSStatusItem?
    private var popover: NSPopover?
    private var prefsCancellable: AnyCancellable?
    private var appearanceCancellable: AnyCancellable?
    private let log = OSLog(subsystem: "com.singctl.proxy", category: "tray")
    private var windowObservers: [NSObjectProtocol] = []

    func applicationDidFinishLaunching(_ notification: Notification) {
        CrashReporter.shared.start()
        installWindowVisibilityTracking()

        // Observed (not read once): Settings' General group can flip "show
        // menu-bar item" live, and `$showMenuBarItem` emits its current
        // value immediately on subscribe, so this one subscription both
        // creates the item at launch and tears it down/rebuilds it on every
        // later change — no separate one-time creation needed.
        prefsCancellable = AppPreferences.shared.$showMenuBarItem
            .sink { [weak self] show in
                self?.setMenuBarItemVisible(show)
            }

        // Apply System/Light/Dark immediately across the main window and the
        // menu-bar popover (NSApp.appearance covers AppKit + dynamic NSColors;
        // AppTheme also injects SwiftUI's preferredColorScheme when explicit).
        applyAppearance(AppPreferences.shared.appearanceMode)
        appearanceCancellable = AppPreferences.shared.$appearanceMode
            .sink { [weak self] mode in
                self?.applyAppearance(mode)
            }

        // Start the poll loop here (app launch), NOT on the window's
        // .onAppear — the menu-bar item is always present even when the
        // window is closed, and its mode toggle/live status read
        // `store.status`/`store.daemonRunning`, so the loop must keep running
        // for the app's lifetime rather than stopping when the window
        // disappears. LiveStore.start() is idempotent so RootView's own
        // .onAppear calling it too (common case: window open at launch) is
        // harmless.
        store.start()
    }

    private func applyAppearance(_ mode: AppAppearance) {
        switch mode {
        case .system:
            NSApp.appearance = nil
        case .light:
            NSApp.appearance = NSAppearance(named: .aqua)
        case .dark:
            NSApp.appearance = NSAppearance(named: .darkAqua)
        }
    }

    /// macOS hands happ://routing/onadd/<base64> links here. Nothing is sent
    /// to the daemon until the user explicitly confirms the import in a native
    /// alert; the daemon then validates the link and downloads profile/geodata
    /// over bounded public HTTPS only.
    func application(_ application: NSApplication, open urls: [URL]) {
        for url in urls {
            handleRoutingDeepLink(url)
        }
    }

    private func handleRoutingDeepLink(_ url: URL) {
        let raw = url.absoluteString
        guard raw.lowercased().hasPrefix("happ://routing/onadd/") else {
            presentAlert(
                title: "Unsupported Happ routing link",
                message: "Only happ://routing/onadd/<base64> links can be imported. Links that merely add or disable a profile are not applied automatically."
            )
            return
        }
        let alert = NSAlert()
        alert.messageText = "Import Happ routing profile?"
        alert.informativeText = "This enables the routing profile encoded in the link for singctl's proxy and VPN, replacing any active routing profile. The daemon fetches the profile's HTTPS geosite.dat/geoip.dat from public hosts only; a failed import keeps the previous snapshot."
        alert.alertStyle = .warning
        alert.addButton(withTitle: "Import and Enable")
        alert.addButton(withTitle: "Cancel")
        guard alert.runModal() == .alertFirstButtonReturn else { return }
        guard let backend = backend else {
            presentAlert(title: "Daemon unavailable", message: "The singctl backend is not ready; no routing profile was imported.")
            return
        }
        Task { @MainActor in
            do {
                try await backend.routingImport(raw)
                NotificationCenter.default.post(name: .routingDidChange, object: nil)
                presentAlert(title: "Routing profile enabled", message: "The Happ routing profile was validated, compiled and applied to proxy/VPN route generation.")
            } catch {
                presentAlert(title: "Routing import failed", message: error.localizedDescription)
            }
        }
    }

    private func presentAlert(title: String, message: String) {
        let alert = NSAlert()
        alert.messageText = title
        alert.informativeText = message
        alert.addButton(withTitle: "OK")
        alert.runModal()
    }

    /// Creates or tears down the `NSStatusItem` to match the "show menu-bar
    /// item" preference. Idempotent in both directions so the initial
    /// `sink` emission and a later manual toggle behave identically.
    private func setMenuBarItemVisible(_ visible: Bool) {
        guard visible else {
            if let statusItem { NSStatusBar.system.removeStatusItem(statusItem) }
            statusItem = nil
            return
        }
        guard statusItem == nil else { return }
        let item = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        if let button = item.button {
            button.image = NSImage(systemSymbolName: "shield", accessibilityDescription: "singctl")
            button.target = self
            button.action = #selector(statusItemClicked(_:))
            button.sendAction(on: [.leftMouseUp, .rightMouseUp])
        }
        statusItem = item
    }

    @objc private func statusItemClicked(_ sender: NSStatusBarButton) {
        if NSApp.currentEvent?.type == .rightMouseUp {
            showMenu(on: sender)
        } else {
            togglePopover(relativeTo: sender)
        }
    }

    /// Builds the right-click `NSMenu` on demand and shows it immediately by
    /// assigning it to the status item, replaying the click, then clearing
    /// it — so left-clicks keep triggering `statusItemClicked` instead of
    /// always opening a menu.
    private func showMenu(on button: NSStatusBarButton) {
        let presentation = store.modePresentation
        let currentMode: String? = {
            guard case .active(let mode) = presentation else { return nil }
            return mode
        }()

        let menu = NSMenu()
        for (mode, title) in [("off", "Off"), ("proxy", "Proxy"), ("vpn", "VPN")] {
            let item = NSMenuItem(title: title, action: #selector(selectMode(_:)), keyEquivalent: "")
            item.target = self
            item.representedObject = mode
            item.state = (mode == currentMode) ? .on : .off
            item.isEnabled = !presentation.blocksModeChange
            menu.addItem(item)
        }
        if case .offline = presentation {
            let unavailable = NSMenuItem(title: "Mode unavailable — daemon offline", action: nil, keyEquivalent: "")
            unavailable.isEnabled = false
            menu.addItem(unavailable)
        }
        if store.daemonRunning, !store.status.warning.isEmpty {
            let warning = NSMenuItem(title: store.status.warning, action: nil, keyEquivalent: "")
            warning.isEnabled = false
            menu.addItem(warning)
        }

        menu.addItem(.separator())

        let about = NSMenuItem(title: "About singctl", action: #selector(showAbout), keyEquivalent: "")
        about.target = self
        menu.addItem(about)

        let quit = NSMenuItem(title: "Quit singctl", action: #selector(quitApp), keyEquivalent: "q")
        quit.target = self
        menu.addItem(quit)

        statusItem?.menu = menu
        button.performClick(nil)
        statusItem?.menu = nil
    }

    @objc private func selectMode(_ sender: NSMenuItem) {
        guard let mode = sender.representedObject as? String else { return }
        if mode == "vpn", !AppPreferences.shared.confirmVPNSwitch() { return }
        os_log("tray menu: applying mode %{public}@", log: log, type: .info, mode)
        let optimisticChange = store.optimisticallySetMode(mode)
        Task { @MainActor in
            do {
                try await backend.setMode(mode)
                store.confirmOptimisticStatus(optimisticChange)
                store.refreshAfterMutation()
            } catch {
                store.restoreOptimisticStatus(optimisticChange)
                store.refreshAfterMutation()
                os_log(
                    "tray menu: setMode(%{public}@) failed: %{public}@",
                    log: log, type: .error, mode, error.localizedDescription
                )
            }
        }
    }

    @objc private func showAbout() {
        NSApp.activate(ignoringOtherApps: true)
        NSApp.orderFrontStandardAboutPanel(nil)
    }

    @objc private func quitApp() {
        NSApp.terminate(nil)
    }

    private func togglePopover(relativeTo button: NSStatusBarButton) {
        if let popover, popover.isShown {
            popover.performClose(nil)
            return
        }
        let popover = self.popover ?? makePopover()
        self.popover = popover
        popover.show(relativeTo: button.bounds, of: button, preferredEdge: .minY)
    }

    private func makePopover() -> NSPopover {
        let popover = NSPopover()
        popover.behavior = .transient
        popover.delegate = self
        popover.contentViewController = NSHostingController(
            rootView: MenuBarContentView()
                .environmentObject(store!)
                .environment(\.backend, backend)
                .appTheme()
        )
        return popover
    }

    func popoverDidClose(_ notification: Notification) {
        guard let popover = notification.object as? NSPopover, popover === self.popover else { return }
        // Transient popovers can close without passing through togglePopover.
        // Release the hosting controller in both paths so its SwiftUI tree
        // does not remain a second live consumer of LiveStore.
        popover.contentViewController = nil
        self.popover = nil
    }

    private func installWindowVisibilityTracking() {
        let center = NotificationCenter.default
        let names: [Notification.Name] = [
            NSWindow.didChangeOcclusionStateNotification,
            NSWindow.didMiniaturizeNotification,
            NSWindow.didDeminiaturizeNotification,
            NSWindow.didResignKeyNotification,
            NSWindow.didBecomeKeyNotification,
            NSApplication.didHideNotification,
            NSApplication.didUnhideNotification,
        ]
        windowObservers = names.map { name in
            center.addObserver(forName: name, object: nil, queue: .main) { [weak self] _ in
                Task { @MainActor [weak self] in
                    self?.updateWindowVisibility()
                }
            }
        }
        DispatchQueue.main.async { [weak self] in self?.updateWindowVisibility() }
    }

    private func updateWindowVisibility() {
        let visible = NSApp.windows.contains { window in
            window !== popover?.contentViewController?.view.window
                && window.isVisible
                && !window.isMiniaturized
                && window.occlusionState.contains(.visible)
        }
        store?.setWindowVisible(visible)
    }

    deinit {
        for observer in windowObservers { NotificationCenter.default.removeObserver(observer) }
    }
}

// MARK: - Root window content

/// The window's root: sidebar (all `Section`s for this build) + detail pane
/// for the selected one.
struct RootView: View {
    @EnvironmentObject private var store: LiveStore
    @Environment(\.updateController) private var updates
    @StateObject private var navigation: NavigationModel

    init(initialSection: Section = .dashboard) {
        _navigation = StateObject(wrappedValue: NavigationModel(selection: initialSection))
    }

    /// Allows the preview harness (or another host) to drive tab switches on
    /// the same shared navigation model.
    #if SCREENSHOT_HARNESS
    init(navigation: NavigationModel) {
        _navigation = StateObject(wrappedValue: navigation)
    }
    #endif

    var body: some View {
        HStack(spacing: 0) {
            SidebarView(selection: $navigation.selection)
            DetailView(section: navigation.selection ?? .dashboard)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(Color.sCanvas)
        }
        .environmentObject(navigation)
        .environment(\.navigationModel, navigation)
        .background(Color.sCanvas)
        .containerBackground(for: .window) {
            Color.sCanvas
        }
        .overlay(alignment: .bottom) {
            UpdateSurfaceHost(controller: updates, surface: .popup)
                .padding(.trailing, Spacing.lg)
                .padding(.bottom, Spacing.lg)
        }
        .overlay {
            UpdateSurfaceHost(controller: updates, surface: .sheet)
        }
    }
}

/// Observed host for an updater surface. Environment values do not publish, so
/// the optional controller is unwrapped into an `@ObservedObject` child; that
/// child re-renders whenever `showPopup`/`whatsNew` is set asynchronously
/// (startup check, background offer, auto-upgrade confirmation) even if the
/// surface was previously not shown. The popup and the post-update modal never
/// appear together: while the modal is up the popup is suppressed.
private struct UpdateSurfaceHost: View {
    enum Surface { case popup, sheet }
    let controller: UpdateController?
    let surface: Surface

    var body: some View {
        if let controller {
            UpdateSurfaceObserved(controller: controller, surface: surface)
        }
    }
}

private struct UpdateSurfaceObserved: View {
    @ObservedObject var controller: UpdateController
    let surface: UpdateSurfaceHost.Surface

    var body: some View {
        switch surface {
        case .popup:
            if controller.showPopup && controller.whatsNew == nil {
                UpdatePopupCard(controller: controller) {
                    controller.showPopup = false
                }
                .transition(.move(edge: .bottom).combined(with: .opacity))
                .animation(.easeOut(duration: 0.2), value: controller.showPopup)
            }
        case .sheet:
            if let pending = controller.whatsNew {
                // Rendered as an in-window modal (not a system `.sheet`) so the
                // preview harness and the shipping app present it identically
                // and it reliably appears over a plain `NSHostingView` root.
                ZStack {
                    Color.black.opacity(0.35)
                        .ignoresSafeArea()
                        .onTapGesture { controller.dismissWhatsNew() }
                    WhatsNewSheet(pending: pending) {
                        controller.dismissWhatsNew()
                    }
                    .padding(Spacing.lg)
                }
                .transition(.opacity)
                .animation(.easeOut(duration: 0.18), value: controller.whatsNew?.version)
            }
        }
    }
}

/// Custom 218 pt navigation rail: app mark + wordmark, grouped sections,
/// selected tint, daemon status/version footer and the existing offline
/// start-daemon controls.
private struct SidebarView: View {
    @EnvironmentObject private var store: LiveStore
    @Binding var selection: Section?

    #if !APPSTORE
    @State private var isStartingDaemon = false
    @State private var startDaemonMessage: String?
    #endif

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            brandHeader

            VStack(alignment: .leading, spacing: 0) {
                ForEach(Array(Section.sidebarGroups.enumerated()), id: \.element.id) { index, group in
                    Text(group.title)
                        .font(.system(size: 10.5, weight: .semibold))
                        .tracking(1.1)
                        .foregroundStyle(Color.sTextDim)
                        .padding(.horizontal, 24)
                        .padding(.top, index == 0 ? 0 : 30)
                        .padding(.bottom, 8)
                        .accessibilityAddTraits(.isHeader)

                    VStack(spacing: 4) {
                        ForEach(group.sections) { section in
                            sidebarItem(section)
                        }
                    }
                }
            }
            .padding(.bottom, Spacing.md)

            Spacer(minLength: 12)

            Divider()
                .overlay(Color.sBorder)
                .padding(.horizontal, 20)
                .padding(.bottom, 14)

            footer
                .padding(.horizontal, 20)
                .padding(.bottom, 20)
        }
        .frame(width: 218)
        .frame(maxHeight: .infinity, alignment: .topLeading)
        .background(Color.sSidebar)
        .overlay(alignment: .trailing) {
            Rectangle()
                .fill(Color.sBorder)
                .frame(width: 1)
                .accessibilityHidden(true)
        }
        #if !APPSTORE
        .onChange(of: store.daemonRunning) { _, running in
            if running { startDaemonMessage = nil }
        }
        #endif
    }

    private var brandHeader: some View {
        HStack(spacing: 11) {
            ZStack {
                RoundedRectangle(cornerRadius: 10, style: .continuous)
                    .fill(Color.sPrimary)
                Image(systemName: "waveform")
                    .font(.system(size: 17, weight: .semibold))
                    .foregroundStyle(Color.white)
            }
            .frame(width: 34, height: 34)
            .accessibilityHidden(true)

            Text("Singctl")
                .font(.system(size: 18, weight: .semibold))
                .foregroundStyle(Color.sText)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 20)
        .padding(.top, 60)
        .padding(.bottom, 30)
    }

    private func sidebarItem(_ section: Section) -> some View {
        let isSelected = selection == section
        return Button {
            selection = section
        } label: {
            HStack(spacing: 10) {
                Image(systemName: section.symbol)
                    .font(.system(size: 14, weight: .medium))
                    .foregroundStyle(isSelected ? Color.sAccent : Color.sTextDim)
                    .frame(width: 18)
                Text(section.title)
                    .font(.system(size: 14, weight: isSelected ? .semibold : .regular))
                    .foregroundStyle(isSelected ? Color.sAccent : Color.sText)
                    .lineLimit(1)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, 12)
            .frame(height: 38)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                isSelected ? Color.sSelected : Color.clear,
                in: RoundedRectangle(cornerRadius: 10, style: .continuous)
            )
            .contentShape(RoundedRectangle(cornerRadius: 10, style: .continuous))
        }
        .buttonStyle(.plain)
        .padding(.horizontal, 12)
        .accessibilityLabel(section.title)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }

    private var footer: some View {
        HStack(alignment: .top, spacing: 8) {
            StatusDot(on: store.daemonRunning, size: 9)
                .padding(.top, 4)
            VStack(alignment: .leading, spacing: 6) {
                Text(store.daemonRunning ? "Daemon running" : "Daemon offline")
                    .font(.appSecondary.weight(.medium))
                    .foregroundStyle(store.daemonRunning ? Color.sText : Color.sTextDim)
                Text("Version \(Bundle.main.appVersion)")
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextDim)
                #if !APPSTORE
                if !store.daemonRunning {
                    startDaemonControls
                        .padding(.top, 2)
                }
                #endif
            }
        }
    }

    #if !APPSTORE
    @ViewBuilder
    private var startDaemonControls: some View {
        if DaemonLauncher.isInstalled() {
            AppButton("Start daemon", kind: .ghost, icon: "bolt.fill", isLoading: isStartingDaemon) {
                startDaemon()
            }
            .help("macOS will ask for an administrator password to start the daemon.")
        } else {
            Text("Daemon not installed — run the installer (see docs/macos.md).")
                .font(.appCaption)
                .foregroundStyle(Color.sDanger)
                .fixedSize(horizontal: false, vertical: true)
        }
        if let startDaemonMessage {
            Text(startDaemonMessage)
                .font(.appCaption)
                .foregroundStyle(Color.sDanger)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    private func startDaemon() {
        isStartingDaemon = true
        startDaemonMessage = nil
        Task {
            defer { isStartingDaemon = false }
            do {
                try await DaemonLauncher.start()
                startDaemonMessage = nil
                store.refreshAfterMutation()
            } catch DaemonLauncherError.cancelled {
                // User dismissed the password prompt — say nothing.
            } catch {
                if store.daemonRunning {
                    startDaemonMessage = nil
                    store.refreshAfterMutation()
                } else {
                    startDaemonMessage = error.localizedDescription
                }
            }
        }
    }
    #endif
}

/// Routes to the screen for the selected `Section`. The `#if APPSTORE`
/// guards here mirror `Section`'s own conditional cases exactly (see
/// Navigation.swift) so this switch stays exhaustive in both builds.
private struct DetailView: View {
    let section: Section

    var body: some View {
        Group {
            switch section {
            case .dashboard:   DashboardScreen()
            case .proxies:     ProxiesScreen()
            case .sysProxy:    SysProxyScreen()
            case .routing:     RoutingScreen()
            #if !APPSTORE
            case .connections: ConnectionsScreen()
            case .apps:        AppsScreen()
            #endif
            case .keys:        KeysScreen()
            #if !APPSTORE
            case .logs:        LogsScreen()
            #endif
            case .settings:    SettingsScreen()
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }
}

// MARK: - Menu-bar popover

/// Compact `MenuBarExtra` content: running status, a mode toggle, and quick
/// actions ("Open window" / "Stop daemon").
struct MenuBarContentView: View {
    @EnvironmentObject private var store: LiveStore
    @Environment(\.backend) private var backend
    @Environment(\.openWindow) private var openWindow

    @State private var isApplyingMode = false
    @State private var modeError: String?

    #if !APPSTORE
    @State private var isStartingDaemon = false
    @State private var startDaemonMessage: String?
    #endif

    private let log = OSLog(subsystem: "com.singctl.proxy", category: "tray")

    private let modeOptions: [SegmentedOption<String>] = [
        SegmentedOption("off", "Off"),
        SegmentedOption("proxy", "Proxy"),
        SegmentedOption("vpn", "VPN"),
    ]

    private var modeBinding: Binding<String> {
        Binding(
            get: { store.status.mode.isEmpty ? "off" : store.status.mode },
            set: applyMode
        )
    }

    private var presentationTone: Color {
        switch store.modePresentation {
        case .switching, .stopping:
            return .sWarn
        case .protecting, .vpnLost:
            return .sDanger
        case .active(let mode):
            switch mode {
            case "vpn": return .sOk
            case "proxy": return .sAccent
            default: return .sTextDim
            }
        case .offline, .unknown:
            return .sTextDim
        }
    }

    private var presentation: ModePresentation { store.modePresentation }

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.md) {
            VStack(alignment: .leading, spacing: 5) {
                HStack(spacing: Spacing.sm) {
                    StatusDot(on: store.daemonRunning)
                    Text(store.daemonRunning ? "Daemon running" : "Daemon offline")
                        .font(.appSecondary.weight(.medium))
                        .foregroundStyle(Color.sText)
                }
                Text(presentation.title)
                    .font(.appSecondary.weight(.semibold))
                    .foregroundStyle(presentationTone)
                Text(presentation.scope)
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextDim)
                    .fixedSize(horizontal: false, vertical: true)
                if store.daemonRunning, !store.status.warning.isEmpty {
                    Text(store.status.warning)
                        .font(.appCaption.weight(.medium))
                        .foregroundStyle(Color.sDanger)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }

            #if !APPSTORE
            if !store.daemonRunning {
                startDaemonSection
            }
            #endif

            VStack(alignment: .leading, spacing: Spacing.xs) {
                Text("MODE").font(.appCaption).foregroundStyle(Color.sTextDim)
                if case .offline = presentation {
                    Text("Mode unavailable while the daemon is offline.")
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                        .fixedSize(horizontal: false, vertical: true)
                } else {
                    SegmentedControl(
                        options: modeOptions,
                        selection: modeBinding,
                        disabled: isApplyingMode || store.hasPendingModeChange || presentation.blocksModeChange
                    )
                    if store.hasPendingModeChange {
                        Text("Waiting for confirmation…")
                            .font(.appCaption)
                            .foregroundStyle(Color.sWarn)
                    }
                }
                if let modeError {
                    Text(modeError).font(.appCaption).foregroundStyle(Color.sDanger)
                }
            }

            Divider().overlay(Color.sBorder)

            AppButton("Open window", kind: .ghost, icon: "macwindow", fullWidth: true) {
                NSApp.activate(ignoringOtherApps: true)
                openWindow(id: "main")
            }
            AppButton("Stop daemon", kind: .danger, icon: "power", fullWidth: true) {
                Task { try? await backend.stop() }
            }
        }
        .padding(Spacing.md)
        .frame(width: 240)
        .background(Color.sCanvas)
        #if !APPSTORE
        .onChange(of: store.daemonRunning) { _, running in
            if running { startDaemonMessage = nil }
        }
        #endif
    }

    private func applyMode(_ mode: String) {
        guard !isApplyingMode else { return }
        if mode == "vpn", !AppPreferences.shared.confirmVPNSwitch() {
            return
        }
        isApplyingMode = true
        modeError = nil
        os_log("tray popover: applying mode %{public}@", log: log, type: .info, mode)
        let optimisticChange = store.optimisticallySetMode(mode)
        Task { @MainActor in
            defer { isApplyingMode = false }
            do {
                try await backend.setMode(mode)
                store.confirmOptimisticStatus(optimisticChange)
                store.refreshAfterMutation()
            } catch {
                store.restoreOptimisticStatus(optimisticChange)
                store.refreshAfterMutation()
                os_log(
                    "tray popover: setMode(%{public}@) failed: %{public}@",
                    log: log, type: .error, mode, error.localizedDescription
                )
                modeError = error.localizedDescription
            }
        }
    }

    #if !APPSTORE
    /// Mirrors `SidebarView.startDaemonControls` for the menu-bar popover —
    /// same "not installed" vs. "offer to start" split, same administrator-
    /// privileges disclosure. See DaemonLauncher.swift.
    @ViewBuilder
    private var startDaemonSection: some View {
        VStack(alignment: .leading, spacing: Spacing.xs) {
            if DaemonLauncher.isInstalled() {
                AppButton(
                    "Start daemon", kind: .ghost, icon: "bolt.fill",
                    isLoading: isStartingDaemon, fullWidth: true
                ) {
                    startDaemon()
                }
                .help("macOS will ask for an administrator password to start the daemon.")
            } else {
                Text("Daemon not installed — run the installer.")
                    .font(.appCaption)
                    .foregroundStyle(Color.sDanger)
            }
            if let startDaemonMessage {
                Text(startDaemonMessage)
                    .font(.appCaption)
                    .foregroundStyle(Color.sDanger)
            }
        }
    }

    private func startDaemon() {
        isStartingDaemon = true
        startDaemonMessage = nil
        os_log("tray popover: starting daemon", log: log, type: .info)
        Task {
            defer { isStartingDaemon = false }
            do {
                try await DaemonLauncher.start()
                startDaemonMessage = nil
                store.refreshAfterMutation()
            } catch DaemonLauncherError.cancelled {
                os_log("tray popover: start-daemon prompt cancelled", log: log, type: .info)
            } catch {
                if store.daemonRunning {
                    startDaemonMessage = nil
                    store.refreshAfterMutation()
                } else {
                    os_log(
                        "tray popover: start-daemon failed: %{public}@",
                        log: log, type: .error, error.localizedDescription
                    )
                    startDaemonMessage = error.localizedDescription
                }
            }
        }
    }
    #endif
}
