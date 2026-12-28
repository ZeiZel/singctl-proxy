// SettingsScreen.swift
// Card-based native settings: Appearance first, then daemon settings grouped
// clearly, system proxy summary, maintenance, and about.

import SwiftUI
import AppKit

struct SettingsScreen: View {
    @Environment(\.backend) private var backend
    @Environment(\.navigationModel) private var navigation
    @Environment(\.updateController) private var updates
    @ObservedObject private var prefs = AppPreferences.shared

    @State private var isLoading = true
    @State private var loadError: String?
    @State private var appliedSettings: Settings?
    @State private var autostartMode = "off"
    @State private var socksPortText = ""
    /// Mirrors the wire `SocksPort == 0` ("use defaults") sentinel. When on,
    /// the daemon listens on SOCKS 1080 / HTTP 2080; when off, the user gives
    /// an explicit SOCKS port and HTTP follows at +1.
    @State private var useDefaultPorts = true
    @State private var clashEnabled = false
    @State private var clashAddr = ""
    @State private var urlTestURL = ""
    @State private var urlTestInterval = ""
    @State private var urlTestToleranceText = ""
    @State private var saveProfile = false
    @State private var vpnFailClosed = false
    @State private var isApplying = false
    @State private var applyMessage: String?
    @State private var applyIsError = false
    @State private var sysProxyStatus: SysProxyStatus = .empty
    @State private var sysProxyError: String?
    @State private var showResetConfirm = false
    @State private var isResetting = false

    #if SCREENSHOT_HARNESS
    /// Preview-only: when set by the screenshot harness for a settings capture,
    /// the "Software updates" card renders first so the real card is the
    /// subject instead of being scrolled off the bottom. Never set in the app.
    static var previewShowUpdatesFirst = false
    #endif

    #if !APPSTORE
    @State private var isStopping = false
    @State private var showStopConfirm = false
    @State private var stopError: String?
    #else
    @State private var vpnOn = false
    @State private var isTogglingVPN = false
    @State private var vpnError: String?
    #endif

    private let appearanceOptions: [SegmentedOption<AppAppearance>] =
        AppAppearance.allCases.map { SegmentedOption($0, $0.label) }

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            SectionHeader(title: "Settings", subtitle: "Customize Singctl on this Mac")
                .padding(.horizontal, Spacing.screen)
                .padding(.top, Spacing.screen)
                .padding(.bottom, Spacing.cardGap)

            if isLoading {
                ProgressView("Loading settings…")
                    .font(.appSecondary)
                    .foregroundStyle(Color.sTextDim)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ScrollView {
                    VStack(alignment: .leading, spacing: Spacing.cardGap) {
                        if showsUpdatesFirst { updatesCard }
                        appearanceCard
                        generalCard
                        #if !APPSTORE
                        connectionCard
                        #endif
                        routingCard
                        #if !APPSTORE
                        observabilityCard
                        #else
                        appStoreConnectionCard
                        #endif
                        #if !APPSTORE
                        sysProxyCard
                        #endif
                        if !showsUpdatesFirst { updatesCard }
                        maintenanceCard
                        aboutCard
                    }
                    .padding(.horizontal, Spacing.screen)
                    .padding(.bottom, Spacing.screen)
                }
            }
        }
        .background(Color.sCanvas)
        .safeAreaInset(edge: .bottom, spacing: 0) {
            if !isLoading, isDirty {
                actionBar
            } else if let applyMessage {
                HStack(spacing: Spacing.sm) {
                    Label(applyMessage, systemImage: applyIsError ? "xmark.circle.fill" : "checkmark.circle.fill")
                        .font(.appSecondary.weight(.medium))
                    Spacer()
                    AppButton("Dismiss", kind: .ghost) { self.applyMessage = nil }
                }
                .padding(.horizontal, Spacing.screen)
                .padding(.vertical, 12)
                .foregroundStyle(applyIsError ? Color.sDanger : Color.sOk)
                .background(Color.sPanel)
                .overlay(alignment: .top) { Rectangle().fill(Color.sBorder).frame(height: 1) }
            }
        }
        .safeAreaInset(edge: .top, spacing: 0) {
            if let loadError {
                HStack(spacing: Spacing.sm) {
                    Image(systemName: "exclamationmark.triangle.fill")
                    Text(loadError)
                        .font(.appSecondary.weight(.medium))
                        .fixedSize(horizontal: false, vertical: true)
                    Spacer()
                    AppButton("Retry", kind: .ghost) { Task { await load(); await loadSysProxyStatus() } }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(.horizontal, Spacing.screen)
                .padding(.vertical, 12)
                .foregroundStyle(Color.sDanger)
                .background(Color.sPanel)
                .overlay(alignment: .bottom) { Rectangle().fill(Color.sBorder).frame(height: 1) }
            }
        }
        .task { await load(); await loadSysProxyStatus() }
        #if !APPSTORE
        .confirmationDialog("Stop the singctl daemon?", isPresented: $showStopConfirm, titleVisibility: .visible) {
            Button("Stop daemon", role: .destructive) { stopDaemon() }
            Button("Cancel", role: .cancel) {}
        } message: { Text("This disconnects the proxy and stops routing traffic until the daemon is started again.") }
        #endif
        .confirmationDialog("Reset settings to defaults?", isPresented: $showResetConfirm, titleVisibility: .visible) {
            Button("Reset to defaults", role: .destructive) { resetToDefaults() }
            Button("Cancel", role: .cancel) {}
        } message: { Text("This applies default proxy and routing values. Keys and system proxy settings are unchanged.") }
    }

    private var showsUpdatesFirst: Bool {
        #if SCREENSHOT_HARNESS
        return Self.previewShowUpdatesFirst
        #else
        return false
        #endif
    }

    // MARK: - Cards

    private var appearanceBinding: Binding<AppAppearance> {
        Binding(get: { prefs.appearanceMode }, set: { prefs.appearanceMode = $0 })
    }

    private var appearanceCard: some View {
        Card {
            ViewThatFits(in: .horizontal) {
                HStack(alignment: .center, spacing: Spacing.lg) {
                    appearanceCopy
                    Spacer(minLength: 12)
                    SegmentedControl(options: appearanceOptions, selection: appearanceBinding)
                        .frame(width: 294)
                }
                VStack(alignment: .leading, spacing: Spacing.md) {
                    appearanceCopy
                    SegmentedControl(options: appearanceOptions, selection: appearanceBinding)
                        .frame(maxWidth: .infinity)
                }
            }
        }
    }

    private var appearanceCopy: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text("Appearance")
                .font(.appHeading)
                .foregroundStyle(Color.sText)
            Text("Choose a theme or follow macOS.")
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
        }
    }

    private var generalCard: some View {
        Card(title: "General") {
            VStack(alignment: .leading, spacing: 0) {
                HStack(alignment: .center, spacing: Spacing.md) {
                    VStack(alignment: .leading, spacing: 3) {
                        Text("Autostart mode")
                            .font(.appBody.weight(.medium))
                            .foregroundStyle(Color.sText)
                        Text("What the daemon should switch to when it starts.")
                            .font(.appCaption)
                            .foregroundStyle(Color.sTextDim)
                    }
                    Spacer(minLength: 12)
                    Picker("Autostart mode", selection: $autostartMode) {
                        Text("Off").tag("off")
                        Text("Proxy").tag("proxy")
                        Text("VPN").tag("vpn")
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .frame(width: 130)
                    .disabled(appliedSettings == nil || isBusy)
                }
                .padding(.vertical, 10)

                rowDivider
                PillToggle("Launch singctl at login", isOn: launchAtLoginBinding, sub: "Start Singctl when you sign in.")
                    .padding(.vertical, 10)
                rowDivider
                PillToggle("Show menu-bar item", isOn: $prefs.showMenuBarItem, sub: "Switch modes without opening the window.")
                    .padding(.vertical, 10)
                rowDivider
                PillToggle("Confirm before switching to VPN", isOn: $prefs.confirmBeforeVPN, sub: "Ask before routing all system traffic through VPN.")
                    .padding(.vertical, 10)
            }
        }
    }

    #if !APPSTORE
    private var connectionCard: some View {
        Card(title: "Connection") {
            VStack(alignment: .leading, spacing: 0) {
                PillToggle(
                    "Use default ports",
                    isOn: $useDefaultPorts,
                    sub: "Listen on SOCKS \(SettingsDraft.defaultSocksPort) and HTTP \(SettingsDraft.defaultHTTPPort) (the daemon's defaults). Turn off to use a custom SOCKS port; the HTTP proxy follows at SOCKS+1."
                )
                .padding(.vertical, 10)
                rowDivider
                if useDefaultPorts {
                    infoRow("SOCKS port", value: "\(SettingsDraft.defaultSocksPort) (default)")
                    rowDivider
                    infoRow("HTTP port", value: "\(SettingsDraft.defaultHTTPPort) (default)")
                } else {
                    field("SOCKS port", text: $socksPortText, prompt: "\(SettingsDraft.defaultSocksPort)")
                    if let portError { validation(portError) }
                    rowDivider
                    infoRow("HTTP port", value: httpPortPreview, valueTone: portError == nil ? .default : .warn)
                }
                if let portConflictMessage { validation(portConflictMessage) }
                rowDivider
                infoRow("Local listen address", value: "127.0.0.1")
            }
            .disabled(appliedSettings == nil || isApplying || isResetting)
        }
    }

    /// Effective HTTP port shown next to a custom SOCKS entry (SOCKS+1).
    private var httpPortPreview: String {
        guard SettingsDraft.validCustomSocksPort(socksPortText),
              let socks = Int(socksPortText.trimmingCharacters(in: .whitespaces)) else {
            return "—"
        }
        return "\(socks + 1) (SOCKS+1)"
    }
    #endif

    private var routingCard: some View {
        Card(title: "Routing") {
            VStack(alignment: .leading, spacing: 0) {
                field("URL-test URL", text: $urlTestURL, prompt: "https://www.gstatic.com/generate_204")
                rowDivider
                field("URL-test interval", text: $urlTestInterval, prompt: "3m")
                rowDivider
                field("Tolerance (ms)", text: $urlTestToleranceText, prompt: "50")
                if let toleranceError { validation(toleranceError) }
                rowDivider
                PillToggle("Save profile to disk", isOn: $saveProfile, sub: "Persist the generated sing-box profile.")
                    .padding(.vertical, 10)
                #if !APPSTORE
                rowDivider
                PillToggle(
                    "Best-effort blocking if VPN is lost",
                    isOn: $vpnFailClosed,
                    sub: "After detection of an unexpected VPN loss, send packets to an isolated blocking TUN instead of falling back to proxy mode. Only packets reaching it are rejected; no all-traffic/DNS guarantee and no protection if singctl stops."
                )
                .padding(.vertical, 10)
                #endif
            }
            .disabled(appliedSettings == nil || isApplying || isResetting)
        }
    }

    #if !APPSTORE
    private var observabilityCard: some View {
        Card(title: "Observability") {
            VStack(alignment: .leading, spacing: 0) {
                PillToggle("Clash API", isOn: $clashEnabled, sub: "Expose a local metrics and connections API.")
                    .padding(.vertical, 10)
                    .disabled(appliedSettings == nil || isBusy)
                rowDivider
                field("Clash API address", text: $clashAddr, prompt: "127.0.0.1:9090")
                    .disabled(!clashEnabled || appliedSettings == nil || isBusy)
                if let portConflictMessage { validation(portConflictMessage) }
                rowDivider
                HStack(alignment: .center, spacing: Spacing.md) {
                    Text("Default log level filter")
                        .font(.appBody.weight(.medium))
                        .foregroundStyle(Color.sText)
                    Spacer(minLength: 12)
                    Picker("Default log level filter", selection: logLevelFilterBinding) {
                        Text("All levels").tag(Optional<String>.none)
                        ForEach(LogLevel.allCases, id: \.self) { level in
                            Text(level.label).tag(Optional(level.rawValue))
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .frame(width: 150)
                }
                .padding(.vertical, 10)
                rowDivider
                HStack(alignment: .center, spacing: Spacing.md) {
                    Text("Log retention")
                        .font(.appBody.weight(.medium))
                        .foregroundStyle(Color.sText)
                    Spacer(minLength: 12)
                    Picker("Log retention", selection: $prefs.logRetentionLines) {
                        Text("1,000 lines").tag(1_000)
                        Text("4,000 lines").tag(4_000)
                        Text("10,000 lines").tag(10_000)
                        Text("20,000 lines").tag(20_000)
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .frame(width: 150)
                }
                .padding(.vertical, 10)
            }
        }
    }
    #else
    private var appStoreConnectionCard: some View {
        Card(title: "Connection") {
            VStack(alignment: .leading, spacing: Spacing.sm) {
                PillToggle("VPN", isOn: vpnBinding, sub: "System-wide tunnel")
                    .disabled(isTogglingVPN)
                if let vpnError { validation(vpnError) }
            }
        }
    }
    #endif

    #if !APPSTORE
    private var sysProxyCard: some View {
        Card(title: "System proxy") {
            AppButton("Open System proxy settings", kind: .ghost, icon: "arrow.right.circle") {
                navigation?.selection = .sysProxy
            }
            .disabled(navigation == nil)
        } content: {
            VStack(alignment: .leading, spacing: Spacing.sm) {
                if let sysProxyError { validation(sysProxyError) }
                infoRow("Active mode", value: sysProxyModeLabel(sysProxyStatus.mode))
                infoRow(
                    "Saved mode",
                    value: sysProxyModeLabel(sysProxyStatus.desiredMode),
                    valueTone: sysProxyStatus.isDeferredActivation ? .warn : .default
                )
                Text(sysProxySavedExplanation)
                    .font(.appCaption)
                    .foregroundStyle(sysProxyStatus.isDeferredActivation ? Color.sWarn : Color.sTextDim)
                    .fixedSize(horizontal: false, vertical: true)
                rowDivider
                infoRow("Network service", value: sysProxyStatus.service.isEmpty ? "—" : sysProxyStatus.service)
                infoRow("PAC port", value: pacPortLabel)
            }
        }
    }
    #endif

    /// The signed-updater card. Rendered only when a controller is injected
    /// (the shipping app injects one; isolated fixtures omit it, so the card
    /// simply disappears rather than presenting dead controls).
    @ViewBuilder
    private var updatesCard: some View {
        if let updates {
            UpdateSettingsSection(controller: updates)
        }
    }

    private var maintenanceCard: some View {
        Card(title: "Maintenance") {
            VStack(alignment: .leading, spacing: 0) {
                #if !APPSTORE
                maintenanceRow("Config directory", detail: "Open the daemon's config directory in Finder.") {
                    AppButton("Open in Finder", kind: .ghost, icon: "folder") { openConfigDirectory() }
                }
                rowDivider
                #endif
                maintenanceRow("Reset settings", detail: "Restore default proxy and routing values.") {
                    AppButton("Reset…", kind: .danger, icon: "arrow.counterclockwise", disabled: isBusy) {
                        showResetConfirm = true
                    }
                }
                #if !APPSTORE
                rowDivider
                if let stopError { validation(stopError) }
                maintenanceRow("Stop daemon", detail: "Disconnect the proxy and stop routing until started again.") {
                    AppButton(
                        "Stop daemon", kind: .danger, icon: "power",
                        disabled: isStopping || isApplying || isResetting
                    ) {
                        showStopConfirm = true
                    }
                }
                #endif
            }
        }
    }

    private var aboutCard: some View {
        Card(title: "About") {
            VStack(alignment: .leading, spacing: 0) {
                infoRow("Version", value: Bundle.main.appVersion)
                #if !APPSTORE
                rowDivider
                infoRow("Build", value: Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "—")
                #endif
            }
        }
    }

    // MARK: - Row helpers

    private var rowDivider: some View {
        Divider().overlay(Color.sBorder)
    }

    private func field(_ label: String, text: Binding<String>, prompt: String) -> some View {
        HStack(alignment: .center, spacing: Spacing.md) {
            Text(label)
                .font(.appBody.weight(.medium))
                .foregroundStyle(Color.sText)
            Spacer(minLength: 12)
            TextField("", text: text, prompt: Text(prompt).foregroundStyle(Color.sTextDim))
                .textFieldStyle(.plain)
                .font(.appSecondary)
                .foregroundStyle(Color.sText)
                .padding(.horizontal, 10)
                .frame(width: 280, height: 36)
                .softFieldSurface()
                .labelsHidden()
        }
        .padding(.vertical, 10)
    }

    private func infoRow(_ label: String, value: String, valueTone: Tone = .default) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: Spacing.md) {
            Text(label)
                .font(.appBody.weight(.medium))
                .foregroundStyle(Color.sText)
            Spacer(minLength: 12)
            Text(value)
                .font(.appSecondary.monospacedDigit())
                .foregroundStyle(valueTone == .default ? Color.sTextDim : valueTone.color)
                .textSelection(.enabled)
                .multilineTextAlignment(.trailing)
        }
        .padding(.vertical, 10)
    }

    private func maintenanceRow<Accessory: View>(
        _ label: String, detail: String, @ViewBuilder accessory: () -> Accessory
    ) -> some View {
        HStack(alignment: .center, spacing: Spacing.md) {
            VStack(alignment: .leading, spacing: 3) {
                Text(label)
                    .font(.appBody.weight(.medium))
                    .foregroundStyle(Color.sText)
                Text(detail)
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextDim)
            }
            Spacer(minLength: 12)
            accessory()
        }
        .padding(.vertical, 10)
    }

    private func validation(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.triangle.fill")
            .font(.appCaption)
            .foregroundStyle(Color.sDanger)
            .padding(.bottom, 10)
            .fixedSize(horizontal: false, vertical: true)
    }

    private var actionBar: some View {
        HStack(spacing: Spacing.sm) {
            Circle().fill(Color.sAccent).frame(width: 7, height: 7)
            Text("Unsaved daemon settings")
                .font(.appSecondary.weight(.medium))
                .foregroundStyle(Color.sText)
            Spacer()
            if applyIsError, let applyMessage {
                Text(applyMessage).font(.appSecondary).foregroundStyle(Color.sDanger)
            }
            AppButton("Revert", kind: .ghost, disabled: isBusy) { revert() }
            AppButton("Apply changes", kind: .primary, disabled: !isValid || isBusy) { apply() }
        }
        .padding(.horizontal, Spacing.screen)
        .padding(.vertical, 12)
        .background(Color.sPanel)
        .overlay(alignment: .top) { Rectangle().fill(Color.sBorder).frame(height: 1) }
    }

    // MARK: - Bindings and validation

    private var launchAtLoginBinding: Binding<Bool> {
        Binding(get: { prefs.launchAtLogin }, set: { prefs.setLaunchAtLogin($0) })
    }

    private var isBusy: Bool {
        #if !APPSTORE
        return isApplying || isResetting || isStopping
        #else
        return isApplying || isResetting || isTogglingVPN
        #endif
    }

    #if !APPSTORE
    private var portError: String? {
        // Default ports are always valid; only a custom SOCKS port needs a
        // value, and it must leave room for the HTTP port at SOCKS+1.
        if useDefaultPorts { return nil }
        if socksPortText.isEmpty {
            return "Enter a SOCKS port from 1 to \(SettingsDraft.maxCustomSocksPort)."
        }
        guard SettingsDraft.validCustomSocksPort(socksPortText) else {
            return "SOCKS port must be a whole number from 1 to \(SettingsDraft.maxCustomSocksPort) (HTTP uses SOCKS+1)."
        }
        return nil
    }
    #endif

    private var toleranceError: String? {
        guard SettingsDraft.validTolerance(urlTestToleranceText) else {
            return "URL-test tolerance must be a non-negative whole number."
        }
        return nil
    }

    private var portConflictMessage: String? {
        #if !APPSTORE
        // Under defaults the clash address never collides with 1080/2080 via
        // the default clash port (9090), so only custom ports need the check.
        guard !useDefaultPorts else { return nil }
        guard let port = SettingsDraft.customPortConflict(
            socksPort: socksPortText, clashEnabled: clashEnabled, clashAddress: clashAddr
        ) else { return nil }
        return "SOCKS/HTTP port and Clash API address use the same port (\(port)). Choose another port before applying."
        #else
        return nil
        #endif
    }

    private var isValid: Bool {
        #if !APPSTORE
        return portError == nil && toleranceError == nil && portConflictMessage == nil
        #else
        return toleranceError == nil
        #endif
    }

    private var isDirty: Bool {
        guard let appliedSettings, let draft = buildSettings() else { return appliedSettings != nil }
        return SettingsDraft.isDirty(draft: draft, applied: appliedSettings)
    }

    private var logLevelFilterBinding: Binding<String?> {
        Binding(get: { prefs.defaultLogLevelFilter }, set: { prefs.defaultLogLevelFilter = $0 })
    }

    private func sysProxyModeLabel(_ mode: String) -> String {
        switch mode {
        case "off": return "Off"
        case "exclude": return "Exclude"
        case "include": return "Include"
        default: return mode.isEmpty ? "—" : mode
        }
    }

    private var sysProxySavedExplanation: String {
        if sysProxyStatus.isDeferredActivation {
            return "The proxy is stopped (active mode: Off). Saved mode \(sysProxyModeLabel(sysProxyStatus.desiredMode)) will apply automatically when the proxy starts."
        }
        return "Saved mode \(sysProxyModeLabel(sysProxyStatus.desiredMode)) matches the active system proxy mode; change or apply it on the System proxy screen."
    }

    private var pacPortLabel: String {
        guard let url = URL(string: sysProxyStatus.pacURL), let port = url.port else { return "—" }
        return String(port)
    }

    // MARK: - Load / apply

    private func load() async {
        isLoading = true
        defer { isLoading = false }
        do {
            let settings = try await backend.settingsGet()
            appliedSettings = SettingsDraft.normalized(settings)
            populate(from: appliedSettings!)
            loadError = nil
        } catch {
            appliedSettings = nil
            loadError = error.localizedDescription
        }
        #if APPSTORE
        if let status = try? await backend.status() { vpnOn = !status.mode.isEmpty && status.mode != "off" }
        #endif
    }

    private func loadSysProxyStatus() async {
        #if !APPSTORE
        do {
            sysProxyStatus = try await backend.sysProxyStatus()
            sysProxyError = nil
        } catch {
            sysProxyStatus = .empty
            sysProxyError = error.localizedDescription
        }
        #endif
    }

    private func populate(from settings: Settings) {
        autostartMode = settings.autostartMode ?? "off"
        // Wire 0 means "daemon defaults" → show the defaults toggle on and
        // keep the custom field pre-filled with the effective SOCKS port so
        // turning the toggle off starts from a sensible value and never
        // marks the form dirty on load.
        useDefaultPorts = SettingsDraft.usesDefaultPorts(settings.socksPort)
        socksPortText = String(SettingsDraft.effectiveSocksPort(settings.socksPort))
        clashEnabled = settings.clashEnabled
        clashAddr = settings.clashAddr
        urlTestURL = settings.urlTestURL
        urlTestInterval = settings.urlTestInterval
        urlTestToleranceText = String(settings.urlTestTolerance)
        saveProfile = settings.saveProfile
        vpnFailClosed = settings.vpnFailClosed ?? false
    }

    private func buildSettings() -> Settings? {
        guard let tolerance = Int(urlTestToleranceText.trimmingCharacters(in: .whitespaces)) else { return nil }
        #if !APPSTORE
        let socks: Int
        if useDefaultPorts {
            // Preserve the wire sentinel so HTTP stays at its real default
            // (2080) instead of drifting to 1081.
            socks = 0
        } else {
            guard SettingsDraft.validCustomSocksPort(socksPortText),
                  let value = Int(socksPortText.trimmingCharacters(in: .whitespaces)) else { return nil }
            socks = value
        }
        #else
        let socks = Int(socksPortText.trimmingCharacters(in: .whitespaces)) ?? appliedSettings?.socksPort ?? 0
        #endif
        return Settings(
            socksPort: socks, clashEnabled: clashEnabled, clashAddr: clashAddr,
            urlTestURL: urlTestURL, urlTestInterval: urlTestInterval,
            urlTestTolerance: tolerance, saveProfile: saveProfile, autostartMode: autostartMode,
            vpnFailClosed: vpnFailClosed
        )
    }

    private func revert() {
        guard let appliedSettings else { return }
        populate(from: appliedSettings)
        applyMessage = nil
    }

    private func apply() {
        guard !isBusy, isValid, let settings = buildSettings() else { return }
        isApplying = true
        applyMessage = nil
        Task {
            defer { isApplying = false }
            do {
                try await backend.settingsSet(settings)
                appliedSettings = SettingsDraft.normalized(settings)
                applyIsError = false
                applyMessage = "Applied."
            } catch {
                applyIsError = true
                applyMessage = error.localizedDescription
            }
        }
    }

    private func resetToDefaults() {
        guard !isBusy else { return }
        autostartMode = "off"
        useDefaultPorts = true
        socksPortText = String(SettingsDraft.defaultSocksPort)
        clashEnabled = false
        clashAddr = "127.0.0.1:9090"
        urlTestURL = "https://www.gstatic.com/generate_204"
        urlTestInterval = "3m"
        urlTestToleranceText = "50"
        saveProfile = false
        vpnFailClosed = false
        isResetting = true
        Task {
            defer { isResetting = false }
            guard let defaults = buildSettings() else { return }
            do {
                try await backend.settingsSet(defaults)
                appliedSettings = SettingsDraft.normalized(defaults)
                applyIsError = false
                applyMessage = "Reset to defaults."
            } catch {
                applyIsError = true
                applyMessage = error.localizedDescription
            }
        }
    }

    #if !APPSTORE
    private func openConfigDirectory() {
        NSWorkspace.shared.selectFile(nil, inFileViewerRootedAtPath: InstanceDiscovery.configDir)
    }

    private func stopDaemon() {
        guard !isBusy else { return }
        isStopping = true
        stopError = nil
        Task {
            defer { isStopping = false }
            do { try await backend.stop() } catch { stopError = error.localizedDescription }
        }
    }
    #else
    private var vpnBinding: Binding<Bool> {
        Binding(get: { vpnOn }, set: { toggleVPN($0) })
    }

    private func toggleVPN(_ on: Bool) {
        if on, !AppPreferences.shared.confirmVPNSwitch() { return }
        isTogglingVPN = true
        vpnError = nil
        Task {
            defer { isTogglingVPN = false }
            do {
                if on { try await backend.setMode("vpn") } else { try await backend.stop() }
                vpnOn = on
            } catch {
                vpnError = error.localizedDescription
            }
        }
    }
    #endif
}
