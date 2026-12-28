// RoutingScreen.swift
//
// Happ-compatible routing profile: one-click RoscomVPN preset, similar public
// HTTPS Happ profiles, and happ://routing/onadd/<base64> links. Opening this
// screen only reads ROUTING-STATUS; every mutation (import, manual refresh,
// remove) requires an explicit click. A failed refresh keeps the last good
// snapshot and surfaces LastError + freshness here.

import SwiftUI
import AppKit

extension Notification.Name {
    /// Posted after a confirmed URL-handler import so an open Routing screen
    /// reloads its status immediately.
    static let routingDidChange = Notification.Name("singctl.routingDidChange")
}

struct RoutingScreen: View {
    @Environment(\.backend) private var backend

    @State private var status: RoutingStatus = .empty
    @State private var isLoading = true
    @State private var loadError: String?

    @State private var importSource = ""
    @State private var isImporting = false
    @State private var isRefreshing = false
    @State private var isRemoving = false
    @State private var actionError: String?
    @State private var actionMessage: String?
    @State private var showRemoveConfirm = false

    private var isBusy: Bool { isImporting || isRefreshing || isRemoving }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Spacing.cardGap) {
                SectionHeader(title: "Routing", subtitle: "Happ routing profile for proxy and VPN")
                statusCard
                presetCard
                importCard
                if status.active {
                    manageCard
                }
            }
            .padding(.horizontal, Spacing.screen)
            .padding(.vertical, Spacing.screen)
        }
        .background(Color.sCanvas)
        .task { await loadStatus() }
        .onReceive(NotificationCenter.default.publisher(for: .routingDidChange)) { _ in
            Task { await loadStatus() }
        }
        .confirmationDialog(
            "Remove routing profile \"\(status.name)\"?",
            isPresented: $showRemoveConfirm,
            titleVisibility: .visible
        ) {
            Button("Remove", role: .destructive) { removeProfile() }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This deletes the saved source, compiled snapshot and PAC overrides. Proxy and VPN return to local rules only.")
        }
    }

    // MARK: - Status

    private var statusCard: some View {
        Card(title: "Current profile") {
            Badge(
                text: status.active ? (status.fresh ? "Active · fresh" : "Active · stale") : "Inactive",
                tone: status.active ? (status.fresh ? .ok : .warn) : .dim,
                dot: true
            )
            AppButton("Refresh", kind: .ghost, icon: "arrow.clockwise", isLoading: isLoading) {
                Task { await loadStatus() }
            }
        } content: {
            VStack(alignment: .leading, spacing: Spacing.md) {
                if let loadError {
                    Text(loadError)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sDanger)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if !status.active {
                    EmptyState(
                        text: "No routing profile is active. Local firewall and ru/private rules remain unchanged.",
                        symbol: "arrow.triangle.branch"
                    )
                } else {
                    Grid(alignment: .topLeading, horizontalSpacing: Spacing.xl, verticalSpacing: Spacing.md) {
                        GridRow {
                            StatTile(label: "Profile", value: status.name)
                            StatTile(label: "Source", value: sourceLabel)
                            StatTile(label: "Snapshot", value: shortSnapshot)
                        }
                        GridRow {
                            StatTile(label: "Last success", value: formatDate(status.lastSuccess))
                            StatTile(
                                label: "Next automatic refresh",
                                value: formatDate(status.nextRefresh)
                            )
                            StatTile(
                                label: "Last attempt",
                                value: formatDate(status.lastAttempt),
                                tone: status.lastError.isEmpty ? .default : .warn
                            )
                        }
                    }
                    if !status.lastError.isEmpty {
                        HStack(alignment: .top, spacing: Spacing.sm) {
                            Image(systemName: "exclamationmark.triangle.fill")
                                .foregroundStyle(Color.sWarn)
                            VStack(alignment: .leading, spacing: 2) {
                                Text("Last refresh failed — the last good snapshot is still active.")
                                    .font(.appSecondary.weight(.medium))
                                    .foregroundStyle(Color.sText)
                                Text(status.lastError)
                                    .font(.appCaption)
                                    .foregroundStyle(Color.sTextDim)
                                    .textSelection(.enabled)
                                    .fixedSize(horizontal: false, vertical: true)
                            }
                        }
                        .padding(Spacing.md)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(Color.sWarn.opacity(0.08), in: RoundedRectangle(cornerRadius: Radius.md, style: .continuous))
                    }
                    Grid(alignment: .topLeading, horizontalSpacing: Spacing.xl, verticalSpacing: Spacing.md) {
                        GridRow {
                            StatTile(label: "Block domain rules", value: "\(status.summary.blockDomains)", sub: "\(status.summary.blockCIDRs) CIDRs")
                            StatTile(label: "Proxy domain rules", value: "\(status.summary.proxyDomains)", sub: "\(status.summary.proxyCIDRs) CIDRs")
                            StatTile(label: "Direct domain rules", value: "\(status.summary.directDomains)", sub: "\(status.summary.directCIDRs) CIDRs")
                        }
                        GridRow {
                            StatTile(label: "Geo groups", value: "\(status.summary.geositeGroups + status.summary.geoIPGroups)", sub: "\(status.summary.ruleSets) local rule-sets")
                            StatTile(label: "DNS host pins", value: "\(status.summary.dnsHosts)")
                            StatTile(label: "PAC domain overrides", value: "\(status.summary.pacOverrides)", sub: "no GeoIP in PAC")
                        }
                    }
                    Text("Strategy \(status.domainStrategy) · order \(status.routeOrder) · default \(status.defaultOutbound) · firewall/local rules preserved")
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                        .fixedSize(horizontal: false, vertical: true)
                    Text(status.source)
                        .font(.system(size: 12, design: .monospaced))
                        .foregroundStyle(Color.sTextDim)
                        .textSelection(.enabled)
                        .lineLimit(2)
                        .truncationMode(.middle)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: - One-click preset

    private var presetCard: some View {
        Card(title: "RoscomVPN preset") {
            AppButton(
                "Enable preset", icon: "bolt.fill", isLoading: isImporting,
                disabled: isBusy && !isImporting
            ) {
                performImport("preset")
            }
        } content: {
            VStack(alignment: .leading, spacing: Spacing.sm) {
                Text("Imports HAPP/DEFAULT.JSON from hydraponique/roscomvpn-routing: all block-proxy-direct groups, custom geosite.dat/geoip.dat, DNS host pins and IPIfNonMatch with default proxy.")
                    .font(.appSecondary)
                    .foregroundStyle(Color.sTextDim)
                    .fixedSize(horizontal: false, vertical: true)
                Text("https://raw.githubusercontent.com/hydraponique/roscomvpn-routing/main/HAPP/DEFAULT.JSON")
                    .font(.system(size: 12, design: .monospaced))
                    .foregroundStyle(Color.sTextDim)
                    .textSelection(.enabled)
                Text("The preset is fetched from public HTTPS only, validated, compiled into local rule-sets and refreshed daily. A failed download keeps the last good snapshot active.")
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextFaint)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    // MARK: - Similar HTTPS / Happ link import

    private var importCard: some View {
        Card(title: "Import Happ profile") {
            VStack(alignment: .leading, spacing: Spacing.sm) {
                HStack(spacing: Spacing.sm) {
                    TextField("https://… Happ profile or happ://routing/onadd/…", text: $importSource)
                        .textFieldStyle(.plain)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sText)
                        .padding(.horizontal, 10)
                        .frame(height: 36)
                        .softFieldSurface()
                        .disabled(isBusy)
                        .onSubmit { importEntered() }
                    AppButton(
                        "Import", icon: "square.and.arrow.down", isLoading: isImporting,
                        disabled: isBusy || importSource.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    ) {
                        importEntered()
                    }
                }
                if let actionError {
                    Text(actionError)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sDanger)
                        .fixedSize(horizontal: false, vertical: true)
                } else if let actionMessage {
                    Text(actionMessage)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sOk)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Text("Only public HTTPS profile URLs (port 443) and happ://routing/onadd/<base64> links are accepted. file://, localhost, private network addresses and redirects to them are rejected. macOS deep links ask for confirmation before import.")
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextDim)
                    .fixedSize(horizontal: false, vertical: true)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: - Manual manage

    private var manageCard: some View {
        Card(title: "Manage active profile") {
            HStack(spacing: Spacing.sm) {
                AppButton("Refresh now", icon: "arrow.clockwise", isLoading: isRefreshing, disabled: isBusy && !isRefreshing) {
                    refreshNow()
                }
                AppButton("Remove", kind: .danger, icon: "trash", isLoading: isRemoving, disabled: isBusy && !isRemoving) {
                    showRemoveConfirm = true
                }
            }
        } content: {
            Text("Manual refresh immediately refetches the profile and custom geodata. If anything fails, the previous snapshot and its rule-sets stay active and the error appears above.")
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
                .fixedSize(horizontal: false, vertical: true)
        }
    }

    // MARK: - Actions

    private func loadStatus() async {
        isLoading = true
        defer { isLoading = false }
        do {
            status = try await backend.routingStatus()
            loadError = nil
        } catch {
            loadError = error.localizedDescription
        }
    }

    private func importEntered() {
        let source = importSource.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !source.isEmpty else { return }
        performImport(source)
    }

    private func performImport(_ source: String) {
        guard !isBusy else { return }
        isImporting = true
        actionError = nil
        actionMessage = nil
        Task {
            defer { isImporting = false }
            do {
                try await backend.routingImport(source)
                importSource = ""
                actionMessage = "Routing profile enabled."
                await loadStatus()
            } catch {
                actionError = error.localizedDescription
                await loadStatus()
            }
        }
    }

    private func refreshNow() {
        guard !isBusy else { return }
        isRefreshing = true
        actionError = nil
        actionMessage = nil
        Task {
            defer { isRefreshing = false }
            do {
                try await backend.routingRefresh()
                actionMessage = "Routing profile refreshed."
            } catch {
                actionError = "Refresh failed — last good snapshot retained: \(error.localizedDescription)"
            }
            await loadStatus()
        }
    }

    private func removeProfile() {
        guard !isBusy else { return }
        isRemoving = true
        actionError = nil
        actionMessage = nil
        Task {
            defer { isRemoving = false }
            do {
                try await backend.routingRemove()
                actionMessage = "Routing profile removed."
            } catch {
                actionError = error.localizedDescription
            }
            await loadStatus()
        }
    }

    // MARK: - Formatting

    private var sourceLabel: String {
        switch status.sourceKind {
        case "preset": return "Preset"
        case "https": return "HTTPS URL"
        case "happ": return "Happ link"
        default: return status.sourceKind.isEmpty ? "—" : status.sourceKind
        }
    }

    private var shortSnapshot: String {
        guard !status.snapshotID.isEmpty else { return "—" }
        return String(status.snapshotID.suffix(18))
    }

    private static let dateFormatter: DateFormatter = {
        let f = DateFormatter()
        f.dateStyle = .medium
        f.timeStyle = .short
        return f
    }()

    private func formatDate(_ date: Date?) -> String {
        guard let date else { return "—" }
        return Self.dateFormatter.string(from: date)
    }
}
