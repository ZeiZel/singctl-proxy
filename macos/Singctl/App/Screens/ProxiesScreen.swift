// ProxiesScreen.swift
//
// The failover group's live member list via `Backend.proxyGroup()`/
// `proxySelect(_:)`. Search filters by member name or raw tag; the Auto
// control restores automatic urltest selection and clicking a node pins it.

import SwiftUI

struct ProxiesScreen: View {
    @EnvironmentObject private var store: LiveStore
    @Environment(\.backend) private var backend

    @State private var group: ProxyGroup = .empty
    @State private var errorMessage: String?
    @State private var isRefreshing = false
    @State private var pendingTag: String?
    @State private var searchText = ""

    private static let refreshInterval: UInt64 = 4_000_000_000

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.cardGap) {
            SectionHeader(title: "Proxies", subtitle: "Choose a node for your traffic") {
                AppButton(
                    "Refresh", kind: .ghost, icon: "arrow.clockwise",
                    isLoading: isRefreshing, disabled: pendingTag != nil
                ) {
                    refreshNow()
                }
                .keyboardShortcut("r", modifiers: .command)
            }

            if let errorMessage {
                statusError(errorMessage)
            }

            nodeSelectionCard
            nodesCard
        }
        .padding(.horizontal, Spacing.screen)
        .padding(.vertical, Spacing.screen)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color.sCanvas)
        .task { await refreshLoop() }
    }

    private func statusError(_ message: String) -> some View {
        HStack(spacing: Spacing.sm) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(Color.sDanger)
            Text(message)
                .font(.appSecondary)
                .foregroundStyle(Color.sDanger)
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

    // MARK: - Automatic selection

    private var autoBinding: Binding<Bool> {
        Binding(
            get: { group.available && group.auto },
            set: { on in
                guard group.available else { return }
                if on {
                    select("auto")
                } else if let effective = group.members.first(where: { $0.tag == group.selected }) {
                    // Turning Auto off pins the member that is currently effective.
                    select(effective.tag)
                }
            }
        )
    }

    private var nodeSelectionCard: some View {
        Card {
            HStack(alignment: .center, spacing: Spacing.md) {
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: Spacing.sm) {
                        Text("Automatic selection")
                            .font(.appHeading)
                            .foregroundStyle(Color.sText)
                        if group.available, group.auto {
                            Badge(text: "Auto mode", tone: .ok)
                        }
                    }
                    Text(
                        group.available
                            ? (group.auto
                                ? "Active — the lowest-latency reachable node is chosen automatically."
                                : "Automatic selection is off. Turn it on or pick a node below.")
                            : "Single-server mode — no failover group configured."
                    )
                    .font(.appSecondary)
                    .foregroundStyle(Color.sTextDim)
                    .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 12)
                if pendingTag == "auto" {
                    ProgressView().controlSize(.small)
                }
                Toggle("Automatic selection", isOn: autoBinding)
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .tint(Color.sPrimary)
                    .disabled(!group.available || pendingTag != nil)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: - Nodes

    private var filteredMembers: [ProxyGroupMember] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return group.members }
        return group.members.filter {
            $0.name.localizedCaseInsensitiveContains(query)
                || $0.tag.localizedCaseInsensitiveContains(query)
                || "\($0.index)".localizedCaseInsensitiveContains(query)
        }
    }

    private var nodesCard: some View {
        Card(title: "Available nodes") {
            Badge(text: statusBadgeText, tone: .accent)
        } content: {
            if !group.available {
                EmptyState(
                    text: "Single-server mode — no failover group configured.",
                    symbol: "network.slash"
                )
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                VStack(alignment: .leading, spacing: Spacing.md) {
                    SearchField("Filter by name or tag", text: $searchText)
                        .frame(maxWidth: 492)

                    if group.members.isEmpty {
                        EmptyState(
                            text: "No latency data yet. Enable Proxy/VPN mode with the Clash API on.",
                            symbol: "gauge"
                        )
                        .frame(maxWidth: .infinity, maxHeight: .infinity)
                    } else if filteredMembers.isEmpty {
                        EmptyState(text: "No nodes match your search.", symbol: "magnifyingglass")
                            .frame(maxWidth: .infinity, maxHeight: .infinity)
                    } else {
                        List {
                            ForEach(filteredMembers) { member in
                                ProxyMemberRow(
                                    member: member,
                                    isEffective: member.tag == group.selected,
                                    isAuto: group.auto,
                                    isPending: pendingTag == member.tag,
                                    disabled: pendingTag != nil,
                                    maxDelay: maxDelay
                                ) {
                                    select(member.tag)
                                }
                                .listRowBackground(Color.clear)
                                .listRowSeparator(.hidden)
                                .listRowInsets(EdgeInsets(top: 3, leading: 0, bottom: 3, trailing: 0))
                            }
                        }
                        .listStyle(.plain)
                        .scrollContentBackground(.hidden)
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
        }
        .frame(maxHeight: .infinity)
    }

    private var maxDelay: Int {
        max(Self.minScaleMs, group.members.map(\.delay).max() ?? 0)
    }

    private var statusBadgeText: String {
        guard group.available else { return "single-server" }
        let tag = group.selected.isEmpty ? "—" : group.selected
        return group.auto ? "auto · \(tag)" : "pinned · \(tag)"
    }

    private static let minScaleMs = 300

    // MARK: - Actions

    private func refreshLoop() async {
        while !Task.isCancelled {
            guard store.windowVisible else {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
                continue
            }
            await load()
            try? await Task.sleep(nanoseconds: Self.refreshInterval)
        }
    }

    private func load() async {
        do {
            group = try await backend.proxyGroup()
            errorMessage = nil
        } catch {
            errorMessage = error.localizedDescription
        }
    }

    private func refreshNow() {
        guard !isRefreshing, pendingTag == nil else { return }
        isRefreshing = true
        Task {
            defer { isRefreshing = false }
            await load()
        }
    }

    private func select(_ tag: String) {
        guard pendingTag == nil else { return }
        pendingTag = tag
        errorMessage = nil
        Task {
            defer { pendingTag = nil }
            do {
                try await backend.proxySelect(tag)
                await load()
            } catch {
                errorMessage = error.localizedDescription
            }
        }
    }
}

/// One failover-group member. `isEffective` marks the currently selected
/// server; `isAuto` distinguishes automatic urltest selection from a pinned
/// choice.
private struct ProxyMemberRow: View {
    let member: ProxyGroupMember
    let isEffective: Bool
    let isAuto: Bool
    let isPending: Bool
    let disabled: Bool
    let maxDelay: Int
    let onSelect: () -> Void

    var body: some View {
        Button(action: onSelect) {
            HStack(alignment: .center, spacing: Spacing.md) {
                ZStack {
                    Circle()
                        .fill(isEffective ? Color.sPrimary : Color.sBorder)
                        .frame(width: 17, height: 17)
                    if isEffective {
                        Circle()
                            .fill(Color.white)
                            .frame(width: 7, height: 7)
                    }
                }
                .accessibilityHidden(true)

                Text("\(member.index) · \(member.name)")
                    .font(.appBody.weight(.medium))
                    .foregroundStyle(Color.sText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .help(member.tag)

                if isEffective {
                    Badge(text: "Selected", tone: .accent)
                    if !isAuto {
                        Badge(text: "Pinned", tone: .dim)
                    }
                }

                Spacer(minLength: 8)

                if isPending {
                    ProgressView().controlSize(.small)
                }

                HStack(spacing: 7) {
                    Circle()
                        .fill(latencyTone.color)
                        .frame(width: 8, height: 8)
                        .accessibilityHidden(true)
                    Text(delayLabel)
                        .font(.appSecondary.monospacedDigit())
                        .foregroundStyle(latencyTone.color)
                        .lineLimit(1)
                }
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 12)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(
                isEffective ? Color.sSelected : Color.clear,
                in: RoundedRectangle(cornerRadius: 11, style: .continuous)
            )
            .contentShape(RoundedRectangle(cornerRadius: 11, style: .continuous))
        }
        .buttonStyle(.plain)
        .disabled(disabled)
        .opacity(disabled && !isPending ? 0.65 : 1)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(accessibilityLabel)
        .accessibilityAddTraits(isEffective ? .isSelected : [])
    }

    private var delayLabel: String {
        if let error = member.error, !error.isEmpty { return error }
        return member.delay > 0 ? "\(member.delay) ms" : "timeout"
    }

    private var accessibilityLabel: String {
        var parts = ["\(member.index) \(member.name)", delayLabel]
        if isEffective { parts.append(isAuto ? "Selected by auto mode" : "Selected, pinned") }
        return parts.joined(separator: ", ")
    }

    private var gaugeValue: Double {
        Double(Swift.max(0, member.delay))
    }

    private var latencyTone: Tone {
        if let error = member.error, !error.isEmpty { return .danger }
        if member.delay <= 0 { return .warn }
        if member.delay < 150 { return .ok }
        if member.delay < 350 { return .warn }
        return .danger
    }
}
