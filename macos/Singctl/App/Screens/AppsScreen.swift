// AppsScreen.swift
//
// Per-app routing: system-extension activation state (clearly separated from
// daemon-reported availability and actual traffic capture), launch command,
// installed-app launcher, running applications, currently proxied apps, and
// the shared 4s refresh. Harness injection swaps `ControlClient` and
// `InstalledApps` for in-memory fixtures.

import SwiftUI

struct AppsScreen: View {
    @EnvironmentObject private var store: LiveStore
    @Environment(\.controlClient) private var control
    @ObservedObject private var activator = SystemExtensionActivator.shared

    // MARK: - "Launch app through proxy" (arbitrary command)

    @State private var launchCommand = ""
    @State private var isLaunchingCommand = false
    @State private var launchCommandError: String?

    // MARK: - "Launch an app in proxy" (installed .app bundles)

    @State private var installedApps: [InstalledApp] = []
    @State private var installedSearch = ""
    @State private var installedSort = [KeyPathComparator(\InstalledApp.name)]
    @State private var isLoadingInstalled = false
    @State private var installedError: String?
    @State private var launchingBundleID: String?

    // MARK: - Applications / Currently proxied (shared 4s refresh)

    @State private var runningApps: [Application] = []
    @State private var routedBundleIDs: Set<String> = []
    @State private var proxiedApps: [ProxiedApp] = []
    @State private var appsSort = [KeyPathComparator(\Application.name)]
    @State private var proxiedSort = [KeyPathComparator(\ProxiedApp.name)]
    @State private var listsError: String?
    @State private var mutatingBundleIDs: Set<String> = []

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Spacing.cardGap) {
                SectionHeader(title: "Apps", subtitle: "Route individual apps through the proxy")

                extensionCard
                launchCommandCard
                installedAppsCard

                if let listsError {
                    statusError(listsError)
                }

                managementTables
            }
            .padding(.horizontal, Spacing.screen)
            .padding(.vertical, Spacing.screen)
        }
        .background(Color.sCanvas)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .task { await loadInstalledAppsWhenVisible() }
        .task { await refreshLoop() }
    }

    private func statusError(_ message: String) -> some View {
        HStack(spacing: Spacing.sm) {
            Image(systemName: "exclamationmark.triangle.fill").foregroundStyle(Color.sDanger)
            Text(message).font(.appSecondary).foregroundStyle(Color.sDanger)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .background(Color.sDanger.opacity(0.08), in: RoundedRectangle(cornerRadius: Radius.md, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Radius.md, style: .continuous)
                .strokeBorder(Color.sDanger.opacity(0.22), lineWidth: 1)
        )
    }

    // MARK: - System extension status / activation

    private var extensionCard: some View {
        Card(title: "System extension") {
            statusBadge
        } content: {
            VStack(alignment: .leading, spacing: Spacing.md) {
                Text("Per-app routing uses the ProxyExtension system extension. Activation alone does not confirm traffic capture or that VPN is online.")
                    .font(.appSecondary)
                    .foregroundStyle(Color.sTextDim)
                    .fixedSize(horizontal: false, vertical: true)

                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .top, spacing: Spacing.md) {
                        osActivationPanel
                        daemonNetextPanel
                    }
                    VStack(alignment: .leading, spacing: Spacing.md) {
                        osActivationPanel
                        daemonNetextPanel
                    }
                }

                HStack(spacing: Spacing.sm) {
                    if activator.status == .needsUserApproval {
                        AppButton("Open System Settings", kind: .primary, icon: "gearshape") {
                            openExtensionSettings()
                        }
                    } else {
                        AppButton(
                            activator.status == .requesting ? "Requesting…" : "Install extension",
                            kind: .primary,
                            icon: "puzzlepiece.extension"
                        ) {
                            activator.activate()
                        }
                        .disabled(activator.status == .requesting)
                    }
                }

                if case .failed(let message) = activator.status {
                    Text(message)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sDanger)
                        .textSelection(.enabled)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }

    private func openExtensionSettings() {
        NSWorkspace.shared.open(
            URL(string: "x-apple.systempreferences:com.apple.LoginItems-Settings.extension")!
        )
    }

    private var osActivationPanel: some View {
        statusPanel(
            caption: "macOS activation",
            value: activator.status.label,
            tone: activatorTone,
            detail: activatorDetail
        )
    }

    private var daemonNetextPanel: some View {
        let info = daemonNetextInfo
        return statusPanel(caption: "Daemon network extension", value: info.label, tone: info.tone, detail: info.detail)
    }

    private func statusPanel(caption: String, value: String, tone: Tone, detail: String) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(caption)
                .font(.appCaption)
                .foregroundStyle(Color.sTextDim)
            HStack(spacing: 7) {
                Circle().fill(tone.color).frame(width: 8, height: 8).accessibilityHidden(true)
                Text(value)
                    .font(.appBody.weight(.semibold))
                    .foregroundStyle(tone == .default ? Color.sText : tone.color)
                    .fixedSize(horizontal: false, vertical: true)
            }
            Text(detail)
                .font(.appCaption)
                .foregroundStyle(Color.sTextDim)
                .fixedSize(horizontal: false, vertical: true)
        }
        .padding(14)
        .frame(maxWidth: .infinity, minHeight: 90, alignment: .topLeading)
        .background(Color.sSoft, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 12, style: .continuous)
                .strokeBorder(Color.sBorder, lineWidth: 1)
        )
    }

    private var activatorTone: Tone {
        switch activator.status {
        case .activated: return .ok
        case .activatedPendingReboot, .needsUserApproval, .requesting: return .warn
        case .failed: return .danger
        case .idle: return .dim
        }
    }

    private var activatorDetail: String {
        switch activator.status {
        case .idle:
            return "Not requested in this session; installation state is unknown."
        case .requesting:
            return "Waiting for macOS to respond."
        case .needsUserApproval:
            return "Approve ProxyExtension in System Settings → General → Login Items & Extensions."
        case .activated:
            return "Activated in macOS; routing requires Proxy or VPN mode."
        case .activatedPendingReboot:
            return "Restart required to finish activation."
        case .failed(let message):
            return message
        }
    }

    private var daemonNetextInfo: (label: String, tone: Tone, detail: String) {
        let status = store.status
        if !store.daemonRunning {
            return ("Daemon offline", .dim, "Status unavailable while offline.")
        }
        if !status.netextSupported {
            return ("Not supported by daemon", .dim, "This daemon does not support network-extension routing.")
        }
        if status.netextAvailable {
            return (
                "Supported · available",
                .ok,
                "Available for routing while Proxy or VPN mode is active. Availability does not mean VPN is online."
            )
        }
        return (
            "Supported · not available",
            .warn,
            "Supported by the daemon but not currently available for routing."
        )
    }

    private var statusBadge: Badge {
        switch activator.status {
        case .activated:
            return Badge(text: activator.status.label, tone: .ok, dot: true)
        case .activatedPendingReboot, .needsUserApproval, .requesting:
            return Badge(text: activator.status.label, tone: .warn, dot: true)
        case .failed:
            return Badge(text: "Activation failed", tone: .danger, dot: true)
        case .idle:
            return Badge(text: activator.status.label, tone: .dim)
        }
    }

    // MARK: - Launch app through proxy

    private var launchCommandCard: some View {
        Card(title: "Launch app through proxy") {
            VStack(alignment: .leading, spacing: Spacing.sm) {
                Text("Runs a command with its arguments routed through the proxy, e.g. \"/usr/bin/curl -v https://example.com\".")
                    .font(.appSecondary)
                    .foregroundStyle(Color.sTextDim)
                HStack(spacing: Spacing.sm) {
                    TextField("Command and arguments…", text: $launchCommand)
                        .textFieldStyle(.plain)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sText)
                        .padding(.horizontal, 10)
                        .frame(height: 36)
                        .softFieldSurface()
                        .disabled(isLaunchingCommand)
                        .onSubmit { submitLaunchCommand() }
                    AppButton(
                        "Launch", icon: "play.fill",
                        isLoading: isLaunchingCommand,
                        disabled: launchCommandArgv.isEmpty
                    ) {
                        submitLaunchCommand()
                    }
                }
                if let launchCommandError {
                    Text(launchCommandError).font(.appSecondary).foregroundStyle(Color.sDanger)
                }
            }
        }
    }

    private var launchCommandArgv: [String] {
        launchCommand.split(whereSeparator: \.isWhitespace).map(String.init)
    }

    private func submitLaunchCommand() {
        let argv = launchCommandArgv
        guard !argv.isEmpty, !isLaunchingCommand else { return }
        launchCommandError = nil
        isLaunchingCommand = true
        Task {
            defer { isLaunchingCommand = false }
            do {
                _ = try await control.procLaunch(argv: argv)
                launchCommand = ""
            } catch {
                launchCommandError = error.localizedDescription
            }
        }
    }

    // MARK: - Launch an app in proxy (installed apps)

    private var filteredInstalledApps: [InstalledApp] {
        let base = installedSearch.isEmpty
            ? installedApps
            : installedApps.filter {
                $0.name.localizedCaseInsensitiveContains(installedSearch)
                    || $0.bundleID.localizedCaseInsensitiveContains(installedSearch)
            }
        return base.sorted(using: installedSort)
    }

    private var installedAppsCard: some View {
        Card(title: "Installed apps") {
            AppButton("Refresh list", kind: .ghost, icon: "arrow.clockwise", isLoading: isLoadingInstalled) {
                Task { await loadInstalledApps() }
            }
            .keyboardShortcut("r", modifiers: .command)
        } content: {
            VStack(alignment: .leading, spacing: Spacing.md) {
                if let installedError {
                    Text(installedError).font(.appSecondary).foregroundStyle(Color.sDanger)
                }
                SearchField("Filter installed apps", text: $installedSearch)
                    .frame(maxWidth: 492)
                if filteredInstalledApps.isEmpty {
                    EmptyState(
                        text: installedSearch.isEmpty ? "No installed applications found." : "No apps match your search.",
                        symbol: "app.dashed"
                    )
                } else {
                    List {
                        ForEach(filteredInstalledApps) { app in
                            HStack(spacing: 14) {
                                Text(String(app.name.prefix(1)).uppercased())
                                    .font(.system(size: 14, weight: .semibold))
                                    .foregroundStyle(Color.sAccent)
                                    .frame(width: 40, height: 40)
                                    .background(Color.sSoft, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                                    .accessibilityHidden(true)
                                VStack(alignment: .leading, spacing: 3) {
                                    Text(app.name)
                                        .font(.appBody.weight(.medium))
                                        .foregroundStyle(Color.sText)
                                    Text(app.bundleID)
                                        .font(.system(size: 12, design: .monospaced))
                                        .foregroundStyle(Color.sTextDim)
                                        .lineLimit(1)
                                }
                                Spacer()
                                AppButton(
                                    "Launch in proxy", icon: "bolt.fill",
                                    isLoading: launchingBundleID == app.bundleID,
                                    disabled: launchingBundleID != nil
                                ) {
                                    launchInstalled(app)
                                }
                            }
                            .padding(.vertical, 8)
                            .listRowBackground(Color.clear)
                            .listRowSeparator(.hidden)
                            .listRowInsets(EdgeInsets(top: 0, leading: 0, bottom: 0, trailing: 0))
                        }
                    }
                    .listStyle(.plain)
                    .scrollContentBackground(.hidden)
                    .frame(height: min(CGFloat(max(filteredInstalledApps.count, 1)) * 58, 330))
                }
            }
        }
    }

    private func loadInstalledApps() async {
        isLoadingInstalled = true
        installedError = nil
        installedApps = await InstalledApps.scan()
        isLoadingInstalled = false
    }

    private func loadInstalledAppsWhenVisible() async {
        while !Task.isCancelled && !store.windowVisible {
            try? await Task.sleep(nanoseconds: 1_000_000_000)
        }
        guard !Task.isCancelled else { return }
        await loadInstalledApps()
    }

    private func launchInstalled(_ app: InstalledApp) {
        guard launchingBundleID == nil else { return }
        installedError = nil
        launchingBundleID = app.bundleID
        Task {
            defer { launchingBundleID = nil }
            do {
                _ = try await control.appLaunch(path: app.path)
                await refreshLists()
            } catch {
                installedError = error.localizedDescription
            }
        }
    }

    // MARK: - Applications + Currently proxied (adaptive layout)

    private var managementTables: some View {
        ViewThatFits(in: .horizontal) {
            HStack(alignment: .top, spacing: Spacing.cardGap) {
                applicationsCard.frame(minWidth: 360)
                proxiedCard.frame(minWidth: 360)
            }
            VStack(spacing: Spacing.cardGap) {
                applicationsCard
                proxiedCard
            }
        }
    }

    // MARK: - Applications (running, routable)

    private var sortedRunningApps: [Application] { runningApps.sorted(using: appsSort) }

    private var applicationsCard: some View {
        Card(title: "Applications") {
            Badge(text: "\(runningApps.count)", tone: .accent)
        } content: {
            if runningApps.isEmpty {
                EmptyState(text: "No running applications.", symbol: "app.badge")
            } else {
                Table(sortedRunningApps, sortOrder: $appsSort) {
                    TableColumn("App", value: \.name) { app in
                        VStack(alignment: .leading, spacing: 3) {
                            Text(app.name).font(.appBody.weight(.medium)).foregroundStyle(Color.sText)
                            Text(app.bundleID)
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(Color.sTextDim)
                                .lineLimit(1)
                            Text(app.running ? "Running" : "Not running")
                                .font(.appCaption)
                                .foregroundStyle(app.running ? Color.sOk : Color.sTextDim)
                        }
                    }
                    .width(min: 150, ideal: 190)

                    TableColumn("PIDs") { app in
                        Text(app.pids.map(String.init).joined(separator: ", "))
                            .font(.appSecondary.monospacedDigit())
                            .foregroundStyle(Color.sTextDim)
                    }
                    .width(min: 60, ideal: 80)

                    TableColumn("") { app in
                        let isMutating = mutatingBundleIDs.contains(app.bundleID)
                        if routedBundleIDs.contains(app.bundleID) {
                            AppButton(
                                "Unroute", kind: .danger, icon: "minus.circle",
                                isLoading: isMutating, disabled: isMutating
                            ) {
                                unroute(app.bundleID)
                            }
                        } else {
                            AppButton(
                                "Route", icon: "arrow.triangle.branch",
                                isLoading: isMutating, disabled: isMutating
                            ) {
                                route(app.bundleID)
                            }
                        }
                    }
                    .width(min: 108, ideal: 120, max: 140)
                }
                .tableStyle(.inset(alternatesRowBackgrounds: false))
                .scrollContentBackground(.hidden)
                .background(.clear)
                .frame(height: 250)
            }
        }
        .frame(maxWidth: .infinity)
    }

    private func route(_ bundleID: String) {
        guard !mutatingBundleIDs.contains(bundleID) else { return }
        listsError = nil
        mutatingBundleIDs.insert(bundleID)
        Task {
            defer { mutatingBundleIDs.remove(bundleID) }
            do {
                try await control.appRoute(bundleID)
                await refreshLists()
            } catch {
                listsError = error.localizedDescription
            }
        }
    }

    private func unroute(_ bundleID: String) {
        guard !mutatingBundleIDs.contains(bundleID) else { return }
        listsError = nil
        mutatingBundleIDs.insert(bundleID)
        Task {
            defer { mutatingBundleIDs.remove(bundleID) }
            do {
                try await control.appUnroute(bundleID)
                await refreshLists()
            } catch {
                listsError = error.localizedDescription
            }
        }
    }

    // MARK: - Currently proxied (persistent store)

    private var sortedProxiedApps: [ProxiedApp] { proxiedApps.sorted(using: proxiedSort) }

    private var proxiedCard: some View {
        Card(title: "Currently proxied") {
            Badge(text: "\(proxiedApps.count)", tone: .accent)
        } content: {
            if proxiedApps.isEmpty {
                EmptyState(text: "No proxied apps yet.", symbol: "app.dashed")
            } else {
                Table(sortedProxiedApps, sortOrder: $proxiedSort) {
                    TableColumn("App", value: \.name) { app in
                        VStack(alignment: .leading, spacing: 3) {
                            Text(app.name).font(.appBody.weight(.medium)).foregroundStyle(Color.sText)
                            Text(app.bundleID)
                                .font(.system(size: 12, design: .monospaced))
                                .foregroundStyle(Color.sTextDim)
                                .lineLimit(1)
                        }
                    }
                    .width(min: 150, ideal: 190)

                    TableColumn("Enabled") { app in
                        Toggle("", isOn: enabledBinding(for: app))
                            .labelsHidden()
                            .toggleStyle(.switch)
                            .tint(Color.sPrimary)
                            .disabled(mutatingBundleIDs.contains(app.bundleID))
                    }
                    .width(min: 56, ideal: 64, max: 76)

                    TableColumn("") { app in
                        let isMutating = mutatingBundleIDs.contains(app.bundleID)
                        AppButton(
                            "Remove", kind: .danger, icon: "trash",
                            isLoading: isMutating, disabled: isMutating
                        ) {
                            removeProxied(app.bundleID)
                        }
                    }
                    .width(min: 104, ideal: 112, max: 130)
                }
                .tableStyle(.inset(alternatesRowBackgrounds: false))
                .scrollContentBackground(.hidden)
                .background(.clear)
                .frame(height: 250)
            }
        }
        .frame(maxWidth: .infinity)
    }

    private func enabledBinding(for app: ProxiedApp) -> Binding<Bool> {
        Binding(
            get: { app.enabled },
            set: { setEnabled(app.bundleID, $0) }
        )
    }

    private func setEnabled(_ bundleID: String, _ enabled: Bool) {
        guard !mutatingBundleIDs.contains(bundleID) else { return }
        listsError = nil
        mutatingBundleIDs.insert(bundleID)
        if let idx = proxiedApps.firstIndex(where: { $0.bundleID == bundleID }) {
            proxiedApps[idx].enabled = enabled
        }
        Task {
            defer { mutatingBundleIDs.remove(bundleID) }
            do {
                try await control.appSetEnabled(bundleID: bundleID, enabled: enabled)
                await refreshLists()
            } catch {
                listsError = error.localizedDescription
                await refreshLists()
            }
        }
    }

    private func removeProxied(_ bundleID: String) {
        guard !mutatingBundleIDs.contains(bundleID) else { return }
        listsError = nil
        mutatingBundleIDs.insert(bundleID)
        Task {
            defer { mutatingBundleIDs.remove(bundleID) }
            do {
                try await control.appRemove(bundleID)
                await refreshLists()
            } catch {
                listsError = error.localizedDescription
            }
        }
    }

    // MARK: - Shared 4s refresh

    private func refreshLoop() async {
        while !Task.isCancelled {
            guard store.windowVisible else {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
                continue
            }
            await refreshLists()
            try? await Task.sleep(nanoseconds: 4_000_000_000)
        }
    }

    private func refreshLists() async {
        async let appsResult: [Application]? = try? control.appList()
        async let routedResult: [String]? = try? control.appListRouted()
        async let proxiedResult: [ProxiedApp]? = try? control.appListProxied()
        let (apps, routed, proxied) = await (appsResult, routedResult, proxiedResult)
        if let apps { runningApps = apps }
        if let routed { routedBundleIDs = Set(routed) }
        if let proxied { proxiedApps = proxied }
    }
}
