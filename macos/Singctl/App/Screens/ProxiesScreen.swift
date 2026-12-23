// ProxiesScreen.swift
//
// The failover group's live member list via `Backend.proxyGroup()`/
// `proxySelect(_:)`. Search filters by member name or raw tag; the Auto
// control restores automatic urltest selection and clicking a node pins it.
//
// Layout is deliberately bounded: the member list lives in its own scroll
// viewport with an explicit ideal/min height, and every node/diagnostic label
// truncates in one line (full detail stays in `.help` and the accessibility
// label). The number of nodes or length of a label/error must never
// contribute to the window's minimum or ideal size.

import SwiftUI

/// State/operation coordinator for `ProxiesScreen`.
///
/// Polls and manual selection are ordered by a monotonic token. A poll that
/// started before a manual pin, or finishes while that pin is still awaiting
/// confirmation, is discarded instead of overwriting the confirmed group or
/// clearing an action error.
@MainActor
final class ProxiesModel: ObservableObject {
    @Published private(set) var group: ProxyGroup = .empty
    @Published private(set) var errorMessage: String?
    @Published private(set) var pendingTag: String?
    @Published private(set) var isRefreshing = false

    private static let refreshInterval: UInt64 = 4_000_000_000
    private static let hiddenRetryInterval: UInt64 = 1_000_000_000

    private var nextToken = 0
    /// Token of the newest state we have applied or the newest action that
    /// invalidated older in-flight reads.
    private var appliedToken = 0

    var effectiveMember: ProxyGroupMember? { group.effectiveMember }

    /// Backend warning shown whenever present, independent of `available`
    /// and preserved across in-flight polls/pending pins until the daemon
    /// publishes a newer snapshot.
    var displayedWarning: String? {
        let warning = group.warning.trimmingCharacters(in: .whitespacesAndNewlines)
        return warning.isEmpty ? nil : warning
    }

    private func allocateToken() -> Int {
        nextToken += 1
        return nextToken
    }

    /// Tag to send for a user toggle of Automatic selection. Turning it on
    /// restores `auto`; turning it off pins the currently effective member.
    /// Returns nil in single-server mode and when turning it off with no
    /// resolvable effective member, so the UI never invents a pin.
    func autoToggleTarget(on: Bool) -> String? {
        guard group.available else { return nil }
        if on { return "auto" }
        return effectiveMember?.tag
    }

    /// One read-only poll. Skipped while a mutation is pending; results older
    /// than the last applied state/action are ignored.
    func load(backend: Backend) async {
        guard pendingTag == nil else { return }
        let token = allocateToken()
        do {
            let updated = try await backend.proxyGroup()
            guard token > appliedToken, pendingTag == nil else { return }
            appliedToken = token
            group = updated
            errorMessage = nil
        } catch {
            guard token > appliedToken, pendingTag == nil else { return }
            appliedToken = token
            errorMessage = error.localizedDescription
        }
    }

    /// Manual refresh button action. Keeps existing data visible until the
    /// new snapshot arrives, and shares the same stale-result rules as polls.
    func refreshNow(backend: Backend) {
        guard !isRefreshing, pendingTag == nil else { return }
        isRefreshing = true
        Task { [weak self] in
            guard let self else { return }
            await self.load(backend: backend)
            self.isRefreshing = false
        }
    }

    /// Pins `tag` (or restores automatic selection with `"auto"`). All polls
    /// started earlier are invalidated; the group is refreshed only after the
    /// daemon acknowledges the selection, while the pending state still
    /// guards the read.
    func select(_ tag: String, backend: Backend) {
        guard pendingTag == nil else { return }
        let actionToken = allocateToken()
        appliedToken = max(appliedToken, actionToken)
        pendingTag = tag
        errorMessage = nil

        Task { [weak self] in
            guard let self else { return }
            do {
                try await backend.proxySelect(tag)
            } catch {
                if self.pendingTag == tag {
                    self.errorMessage = error.localizedDescription
                    self.pendingTag = nil
                }
                return
            }

            let refreshToken = self.allocateToken()
            do {
                let updated = try await backend.proxyGroup()
                if self.pendingTag == tag, refreshToken > self.appliedToken {
                    self.appliedToken = refreshToken
                    self.group = updated
                    self.errorMessage = nil
                }
            } catch {
                if self.pendingTag == tag, refreshToken > self.appliedToken {
                    self.appliedToken = refreshToken
                    self.errorMessage = error.localizedDescription
                }
            }
            if self.pendingTag == tag { self.pendingTag = nil }
        }
    }

    /// Polls only while the main window is visible, matching the original
    /// screen cadence without blocking selection refreshes.
    func runRefreshLoop(backend: Backend, store: LiveStore) async {
        while !Task.isCancelled {
            guard store.windowVisible else {
                try? await Task.sleep(nanoseconds: Self.hiddenRetryInterval)
                continue
            }
            if pendingTag == nil, !isRefreshing {
                await load(backend: backend)
            }
            try? await Task.sleep(nanoseconds: Self.refreshInterval)
        }
    }
}

struct ProxiesScreen: View {
    @EnvironmentObject private var store: LiveStore
    @Environment(\.backend) private var backend
    @StateObject private var model = ProxiesModel()
    @State private var searchText = ""

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.cardGap) {
            header

            if let errorMessage = model.errorMessage {
                statusBanner(
                    errorMessage, tone: .danger,
                    symbol: "exclamationmark.triangle.fill"
                )
            }

            if let warning = model.displayedWarning {
                warningBanner(warning)
            }

            nodeSelectionCard
            nodesCard
        }
        .padding(.horizontal, Spacing.screen)
        .padding(.vertical, Spacing.screen)
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
        .background(Color.sCanvas)
        .task { await model.runRefreshLoop(backend: backend, store: store) }
    }

    /// Local copy of the shared header layout without `fixedSize(vertical:)`:
    /// that modifier makes the minimum size pass wrap the subtitle at zero
    /// width, inflating this screen's window minimum height to several
    /// hundred points.
    private var header: some View {
        HStack(alignment: .center, spacing: Spacing.md) {
            VStack(alignment: .leading, spacing: 5) {
                Text("Proxies")
                    .font(.appTitle)
                    .foregroundStyle(Color.sText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Text("Choose a node for your traffic")
                    .font(.appSecondary)
                    .foregroundStyle(Color.sTextDim)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
            .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)

            AppButton(
                "Refresh", kind: .ghost, icon: "arrow.clockwise",
                isLoading: model.isRefreshing, disabled: model.pendingTag != nil
            ) {
                model.refreshNow(backend: backend)
            }
            .keyboardShortcut("r", modifiers: .command)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    /// Local empty placeholder that keeps the shared look but caps its text
    /// lines instead of using a fixed vertical size that can inflate the
    /// window minimum during layout.
    private func emptyPlaceholder(text: String, symbol: String) -> some View {
        VStack(spacing: Spacing.sm) {
            Image(systemName: symbol)
                .font(.system(size: 22, weight: .medium))
                .foregroundStyle(Color.sTextFaint)
                .accessibilityHidden(true)
            Text(text)
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
                .multilineTextAlignment(.center)
                .lineLimit(2)
                .truncationMode(.tail)
                .help(text)
                .accessibilityLabel(text)
        }
        .frame(maxWidth: .infinity, minHeight: 84, maxHeight: .infinity)
        .padding(Spacing.md)
    }

    /// Full text stays available through hover help and VoiceOver; the
    /// visible banner is capped at two lines so a long error cannot grow the
    /// window's minimum height.
    private func statusBanner(_ message: String, tone: Tone, symbol: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: Spacing.sm) {
            Image(systemName: symbol)
                .foregroundStyle(tone.color)
                .accessibilityHidden(true)
            Text(message)
                .font(.appSecondary)
                .foregroundStyle(tone.color)
                .lineLimit(2)
                .truncationMode(.tail)
                .frame(minWidth: 0, idealWidth: 320, maxWidth: .infinity, alignment: .leading)
                .help(message)
                .accessibilityLabel(message)
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            tone.color.opacity(0.08),
            in: RoundedRectangle(cornerRadius: Radius.md, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: Radius.md, style: .continuous)
                .strokeBorder(tone.color.opacity(0.22), lineWidth: 1)
        )
    }

    // MARK: - Automatic selection

    /// Prominent but bounded notice for a daemon warning (the pinned server
    /// disappeared and traffic moved to automatic selection). The message,
    /// effective node line and full detail stay fixed to at most a title +
    /// two-line message + one-line node name, with full text in help/AX.
    private func warningBanner(_ warning: String) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline, spacing: Spacing.sm) {
                Image(systemName: "exclamationmark.triangle.fill")
                    .foregroundStyle(Color.sWarn)
                    .accessibilityHidden(true)
                Text("Automatic selection changed")
                    .font(.appSecondary.weight(.semibold))
                    .foregroundStyle(Color.sWarn)
                    .lineLimit(1)
                    .truncationMode(.tail)
            }
            Text(warning)
                .font(.appSecondary)
                .foregroundStyle(Color.sText)
                .lineLimit(2)
                .truncationMode(.tail)
                .frame(minWidth: 0, idealWidth: 320, maxWidth: .infinity, alignment: .leading)
                .help(warning)
                .accessibilityLabel(warning)
            if let effective = model.effectiveMember {
                Text("Now using \(effective.name) · \(effective.tag)")
                    .font(.appCaption.weight(.medium))
                    .foregroundStyle(Color.sText)
                    .lineLimit(1)
                    .truncationMode(.tail)
                    .frame(minWidth: 0, idealWidth: 260, maxWidth: .infinity, alignment: .leading)
                    .help("Automatic selection is using \(effective.name) (tag \(effective.tag))")
                    .accessibilityLabel(
                        "Automatic selection is using \(effective.name), tag \(effective.tag)"
                    )
            }
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 12)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            Color.sWarn.opacity(0.10),
            in: RoundedRectangle(cornerRadius: Radius.md, style: .continuous)
        )
        .overlay(
            RoundedRectangle(cornerRadius: Radius.md, style: .continuous)
                .strokeBorder(Color.sWarn.opacity(0.28), lineWidth: 1)
        )
    }

    private var autoBinding: Binding<Bool> {
        Binding(
            get: { model.group.auto },
            set: { on in
                guard let target = model.autoToggleTarget(on: on) else { return }
                model.select(target, backend: backend)
            }
        )
    }

    private var autoDescription: String {
        let group = model.group
        if group.auto {
            return "Active — the lowest-latency reachable node is chosen automatically."
        }
        guard group.available else {
            return "Single-server mode — no failover group configured."
        }
        return "Automatic selection is off. Turn it on or pick a node below."
    }

    private var nodeSelectionCard: some View {
        Card {
            HStack(alignment: .center, spacing: Spacing.md) {
                VStack(alignment: .leading, spacing: 5) {
                    HStack(spacing: Spacing.sm) {
                        Text("Automatic selection")
                            .font(.appHeading)
                            .foregroundStyle(Color.sText)
                        if model.group.auto {
                            Badge(text: "Auto mode", tone: .ok)
                        }
                    }
                    Text(autoDescription)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sTextDim)
                        .lineLimit(2)
                        .truncationMode(.tail)
                        .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
                        .help(autoDescription)
                }
                Spacer(minLength: 12)
                if model.pendingTag == "auto" {
                    ProgressView().controlSize(.small)
                }
                Toggle("Automatic selection", isOn: autoBinding)
                    .labelsHidden()
                    .toggleStyle(.switch)
                    .tint(Color.sPrimary)
                    .disabled(!model.group.available || model.pendingTag != nil)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: - Nodes

    private var filteredMembers: [ProxyGroupMember] {
        let query = searchText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !query.isEmpty else { return model.group.members }
        return model.group.members.filter {
            $0.name.localizedCaseInsensitiveContains(query)
                || $0.tag.localizedCaseInsensitiveContains(query)
                || "\($0.index)".localizedCaseInsensitiveContains(query)
        }
    }

    private var nodesCard: some View {
        Card(title: "Available nodes") {
            Badge(text: statusBadgeText, tone: statusBadgeTone)
                .help(statusBadgeHelp)
                .accessibilityLabel(statusBadgeHelp)
        } content: {
            if !model.group.available {
                emptyPlaceholder(
                    text: "Single-server mode — no failover group configured.",
                    symbol: "network.slash"
                )
            } else {
                VStack(alignment: .leading, spacing: Spacing.md) {
                    SearchField("Filter by name or tag", text: $searchText)
                        .frame(maxWidth: 492)

                    nodesContent
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    @ViewBuilder
    private var nodesContent: some View {
        if model.group.members.isEmpty {
            emptyPlaceholder(
                text: "No latency data yet. Enable Proxy/VPN mode with the Clash API on.",
                symbol: "gauge"
            )
        } else if filteredMembers.isEmpty {
            emptyPlaceholder(text: "No nodes match your search.", symbol: "magnifyingglass")
        } else {
            // GeometryReader bounds the scroll viewport to the height the
            // layout allots it. Without it, the ScrollView propagates its
            // document's minimum height into the window's content minimum.
            GeometryReader { proxy in
                ScrollView(.vertical) {
                    LazyVStack(alignment: .leading, spacing: 6) {
                        ForEach(filteredMembers) { member in
                            ProxyMemberRow(
                                member: member,
                                isEffective: model.effectiveMember?.tag == member.tag,
                                isAuto: model.group.auto,
                                isPending: model.pendingTag == member.tag,
                                disabled: model.pendingTag != nil
                            ) {
                                model.select(member.tag, backend: backend)
                            }
                        }
                    }
                    .padding(.vertical, 2)
                    .frame(maxWidth: .infinity, alignment: .leading)
                }
                .frame(width: proxy.size.width, height: proxy.size.height)
                .clipped()
                .accessibilityLabel("Available nodes")
            }
            // Fixed ideal/min sizes keep the viewport independent of row
            // count and keep Auto/search visible at compact window heights.
            .frame(
                minWidth: 0, idealWidth: 480,
                maxWidth: .infinity,
                minHeight: 72, idealHeight: 180,
                maxHeight: .infinity
            )
        }
    }

    private var statusBadgeText: String {
        if model.group.auto { return "auto" }
        if model.group.available { return "pinned" }
        return "single-server"
    }

    private var statusBadgeTone: Tone {
        .accent
    }

    /// Concise visible badge, full detail in hover help/VoiceOver.
    private var statusBadgeHelp: String {
        let group = model.group
        if let effective = model.effectiveMember {
            return group.auto
                ? "Automatic selection active, currently \(effective.name) (tag \(effective.tag))"
                : "Pinned to \(effective.name) (tag \(effective.tag))"
        }
        if group.auto {
            return group.warning.isEmpty
                ? "Automatic selection active"
                : "Automatic selection active. \(group.warning)"
        }
        if !group.available {
            return "Single-server mode — no failover group configured."
        }
        return group.warning.isEmpty
            ? "Automatic selection is off; no effective node is resolved."
            : group.warning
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
    let onSelect: () -> Void

    var body: some View {
        Button(action: onSelect) {
            HStack(alignment: .center, spacing: Spacing.sm) {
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
                    .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
                    .layoutPriority(0)

                if isEffective {
                    Badge(text: "Selected", tone: .accent)
                    if !isAuto {
                        Badge(text: "Pinned", tone: .dim)
                    }
                }

                if isPending {
                    ProgressView().controlSize(.small)
                }

                HStack(spacing: 5) {
                    Circle()
                        .fill(latencyTone.color)
                        .frame(width: 8, height: 8)
                        .accessibilityHidden(true)
                    Text(conciseDelayLabel)
                        .font(.appSecondary.monospacedDigit())
                        .foregroundStyle(latencyTone.color)
                        .lineLimit(1)
                        .truncationMode(.tail)
                }
                .frame(maxWidth: 92, alignment: .trailing)
                .layoutPriority(1)
            }
            .padding(.horizontal, 14)
            .padding(.vertical, 10)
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
        .help(fullHelp)
        .accessibilityElement(children: .combine)
        .accessibilityLabel(accessibilityLabel)
        .accessibilityAddTraits(isEffective ? .isSelected : [])
    }

    /// Short visible status; full daemon diagnostics stay in help/AX so a
    /// long error can never widen a row or force the window wider.
    private var conciseDelayLabel: String {
        if let error = member.error, !error.isEmpty { return "error" }
        return member.delay > 0 ? "\(member.delay) ms" : "timeout"
    }

    private var fullDiagnostic: String {
        if let error = member.error, !error.isEmpty {
            return "error: \(error)"
        }
        return member.delay > 0 ? "\(member.delay) ms" : "timeout"
    }

    private var fullHelp: String {
        var lines = [
            "\(member.index) · \(member.name)",
            "Tag: \(member.tag)",
            fullDiagnostic,
        ]
        if isEffective {
            lines.append(isAuto ? "Selected by auto mode" : "Selected, pinned")
        }
        return lines.joined(separator: "\n")
    }

    private var accessibilityLabel: String {
        var parts = ["\(member.index) \(member.name)", "tag \(member.tag)", fullDiagnostic]
        if isEffective { parts.append(isAuto ? "Selected by auto mode" : "Selected, pinned") }
        return parts.joined(separator: ", ")
    }

    private var latencyTone: Tone {
        if let error = member.error, !error.isEmpty { return .danger }
        if member.delay <= 0 { return .warn }
        if member.delay < 150 { return .ok }
        if member.delay < 350 { return .warn }
        return .danger
    }
}
