// DashboardScreen.swift
//
// The flagship screen: routing mode card (active mode, scope, mode switch,
// selected node) + traffic card (four live stats, two-tone chart) + quick
// links. Live state comes from `LiveStore`/`Backend`; all values are real.

import SwiftUI
import Charts

struct DashboardScreen: View {
    @EnvironmentObject private var store: LiveStore
    @Environment(\.backend) private var backend
    @Environment(\.navigationModel) private var navigation

    @State private var isApplyingMode = false
    @State private var modeError: String?
    @State private var isRefreshing = false

    /// Independently polled from the same CONNECTIONS verb ConnectionsScreen
    /// reads, so the traffic empty state can never contradict Settings.
    @State private var connectionsState: ConnectionsPayload = .empty
    @State private var connectionsStateError: String?

    private let modeOptions: [SegmentedOption<String>] = [
        SegmentedOption("off", "Off"),
        SegmentedOption("proxy", "Proxy"),
        SegmentedOption("vpn", "VPN"),
    ]

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Spacing.cardGap) {
                SectionHeader(title: "Dashboard", subtitle: "Routing and live traffic") {
                    HStack(spacing: Spacing.sm) {
                        if store.status.protectionActive {
                            Badge(text: "Blocking (best effort)", tone: .danger, dot: true)
                        }
                        if store.status.ciscoActive {
                            Badge(text: "Cisco active", tone: .warn, dot: true)
                        }
                        if !store.daemonRunning {
                            Badge(text: "Offline", tone: .danger, dot: true)
                        }
                        AppButton(
                            "Refresh", kind: .ghost, icon: "arrow.clockwise",
                            isLoading: isRefreshing
                        ) {
                            refreshNow()
                        }
                        .keyboardShortcut("r", modifiers: .command)
                    }
                }

                if !store.daemonRunning {
                    offlineBanner
                }
                if store.daemonRunning, !store.status.warning.isEmpty {
                    safetyWarningBanner(store.status.warning)
                }

                routingCard
                trafficCard
                quickLinks
            }
            .padding(.horizontal, Spacing.screen)
            .padding(.vertical, Spacing.screen)
        }
        .background(Color.sCanvas)
        .task { await connectionsStatePollLoop() }
    }

    private var offlineBanner: some View {
        HStack(spacing: Spacing.sm) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(Color.sWarn)
            Text("The singctl daemon is not running. Start it, then this dashboard connects automatically.")
                .font(.appSecondary)
                .foregroundStyle(Color.sWarn)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 14)
        .background(Color.sPanel, in: RoundedRectangle(cornerRadius: Radius.card, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Radius.card, style: .continuous)
                .strokeBorder(Color.sBorder, lineWidth: 1)
        )
    }

    private func safetyWarningBanner(_ warning: String) -> some View {
        HStack(alignment: .top, spacing: Spacing.sm) {
            Image(systemName: store.status.protectionActive
                  ? "exclamationmark.shield.fill" : "exclamationmark.triangle.fill")
                .foregroundStyle(Color.sDanger)
            Text(warning)
                .font(.appSecondary.weight(.medium))
                .foregroundStyle(Color.sDanger)
                .fixedSize(horizontal: false, vertical: true)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 20)
        .padding(.vertical, 14)
        .background(Color.sPanel, in: RoundedRectangle(cornerRadius: Radius.card, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Radius.card, style: .continuous)
                .strokeBorder(Color.sDanger.opacity(0.45), lineWidth: 1)
        )
    }

    // MARK: - Routing mode card

    private var routingCard: some View {
        Card {
            VStack(alignment: .leading, spacing: 0) {
                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .center, spacing: Spacing.md) {
                        modeSummary
                        Spacer(minLength: 12)
                        modeControl.frame(width: 294)
                    }
                    VStack(alignment: .leading, spacing: Spacing.md) {
                        modeSummary
                        modeControl.frame(maxWidth: .infinity)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)

                if let modeError {
                    Text(modeError)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sDanger)
                        .padding(.top, Spacing.sm)
                        .fixedSize(horizontal: false, vertical: true)
                }

                Divider()
                    .overlay(Color.sBorder)
                    .padding(.vertical, Spacing.md)

                selectedNodeRow
            }
        }
    }

    @ViewBuilder
    private var modeControl: some View {
        if case .offline = modePresentation {
            HStack(spacing: Spacing.sm) {
                Image(systemName: "wifi.slash")
                    .font(.system(size: 13, weight: .medium))
                    .foregroundStyle(Color.sTextDim)
                Text("Mode unavailable while the daemon is offline")
                    .font(.appSecondary.weight(.medium))
                    .foregroundStyle(Color.sTextDim)
            }
            .padding(.horizontal, 14)
            .frame(maxWidth: .infinity, minHeight: 43)
            .background(Color.sSoft, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 12, style: .continuous)
                    .strokeBorder(Color.sBorder, lineWidth: 1)
            )
        } else {
            SegmentedControl(
                options: modeOptions,
                selection: modeBinding,
                disabled: isApplyingMode || store.hasPendingModeChange || modePresentation.blocksModeChange
            )
        }
    }

    private var modeSummary: some View {
        HStack(spacing: Spacing.md) {
            ZStack {
                RoundedRectangle(cornerRadius: 15, style: .continuous)
                    .fill(modeTint.opacity(0.14))
                Image(systemName: modeSymbol)
                    .font(.system(size: 21, weight: .semibold))
                    .foregroundStyle(modeTint)
            }
            .frame(width: 54, height: 54)

            VStack(alignment: .leading, spacing: 4) {
                Text(modeTitle)
                    .font(.appHeading)
                    .foregroundStyle(Color.sText)
                Text(modeScope)
                    .font(.appSecondary)
                    .foregroundStyle(Color.sTextDim)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private var modeValue: String {
        store.status.mode.isEmpty ? "off" : store.status.mode
    }

    private var modePresentation: ModePresentation { store.modePresentation }

    private var modeTitle: String { modePresentation.title }

    private var modeScope: String { modePresentation.scope }

    private var modeSymbol: String {
        switch modePresentation {
        case .offline:
            return "wifi.slash"
        case .switching:
            return "arrow.triangle.2.circlepath"
        case .stopping:
            return "arrow.triangle.2.circlepath"
        case .protecting:
            return "exclamationmark.shield.fill"
        case .vpnLost:
            return "exclamationmark.triangle.fill"
        case .unknown:
            return "questionmark.circle"
        case .active(let mode):
            switch mode {
            case "vpn": return "shield.lefthalf.filled"
            case "proxy": return "bolt.horizontal.fill"
            default: return "power"
            }
        }
    }

    private var modeTint: Color {
        switch modePresentation {
        case .offline, .unknown:
            return .sTextDim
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
        }
    }

    private var modeBinding: Binding<String> {
        Binding(
            get: { modeValue },
            set: applyMode
        )
    }

    private func applyMode(_ mode: String) {
        guard !isApplyingMode else { return }
        // VPN mode reroutes ALL system traffic, not just proxy-aware apps.
        if mode == "vpn", !AppPreferences.shared.confirmVPNSwitch() {
            return
        }
        isApplyingMode = true
        modeError = nil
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
                modeError = error.localizedDescription
            }
        }
    }

    private var selectedNodeRow: some View {
        HStack(alignment: .center, spacing: Spacing.sm) {
            Text("Selected node")
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
            Text(selectedNodeName)
                .font(.appBody.weight(.semibold))
                .foregroundStyle(Color.sText)
                .lineLimit(1)
            if let nodeStatus = selectedNodeStatus {
                Circle()
                    .fill(nodeStatus.tone.color)
                    .frame(width: 7, height: 7)
                    .accessibilityHidden(true)
                Text(nodeStatus.text)
                    .font(.appSecondary)
                    .foregroundStyle(nodeStatus.tone.color)
                    .lineLimit(1)
            }
            Spacer(minLength: 8)
            Button {
                navigation?.selection = .proxies
            } label: {
                HStack(spacing: 4) {
                    Text("Change node")
                    Image(systemName: "chevron.right").font(.system(size: 10, weight: .semibold))
                }
                .font(.appSecondary.weight(.medium))
                .foregroundStyle(Color.sAccent)
                .padding(.vertical, 4)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(navigation == nil)
            .accessibilityLabel("Change node")
        }
    }

    private var selectedLatencyRow: LatencyRow? {
        store.latency.rows.first(where: { $0.selected })
    }

    private var selectedNodeName: String {
        guard let row = store.latency.rows.first(where: { $0.selected }) else {
            return store.latency.selected.isEmpty ? "—" : store.latency.selected
        }
        return row.tag
    }

    /// Node latency is only presented as current while the daemon is online
    /// and no mode change is awaiting confirmation.
    private var selectedNodeStatus: (text: String, tone: Tone)? {
        switch modePresentation {
        case .offline:
            return ("Unavailable", .dim)
        case .switching:
            return ("Updating…", .warn)
        case .stopping:
            return ("Stopping…", .warn)
        case .protecting, .vpnLost, .unknown:
            return ("Unavailable", .dim)
        case .active:
            guard let row = selectedLatencyRow else { return nil }
            if let error = row.error, !error.isEmpty { return (error, .danger) }
            if row.delay <= 0 { return ("timeout", .warn) }
            let tone: Tone = row.delay < 150 ? .ok : (row.delay < 350 ? .warn : .danger)
            return ("\(row.delay) ms", tone)
        }
    }

    // MARK: - Traffic card

    private var connectionsTarget: Section? {
        #if APPSTORE
        return nil
        #else
        return .connections
        #endif
    }

    private var telemetryBadge: (text: String, tone: Tone)? {
        switch modePresentation {
        case .offline:
            return ("Stale · offline", .dim)
        case .switching:
            return ("Updating…", .warn)
        case .stopping:
            return ("Stopping…", .warn)
        case .protecting, .vpnLost, .unknown:
            return ("Stale", .dim)
        case .active:
            return nil
        }
    }

    private var lastSample: (up: Double, down: Double)? { store.trafficSamples.last }

    private var trafficCard: some View {
        Card {
            VStack(alignment: .leading, spacing: 0) {
                HStack(alignment: .firstTextBaseline, spacing: Spacing.sm) {
                    Text("Traffic")
                        .font(.appHeading)
                        .foregroundStyle(Color.sText)
                    if let telemetryBadge {
                        Badge(text: telemetryBadge.text, tone: telemetryBadge.tone)
                    }
                    Spacer()
                    Button {
                        if let target = connectionsTarget {
                            navigation?.selection = target
                        }
                    } label: {
                        HStack(spacing: 4) {
                            Text("View connections")
                            Image(systemName: "chevron.right").font(.system(size: 10, weight: .semibold))
                        }
                        .font(.appSecondary.weight(.medium))
                        .foregroundStyle(Color.sAccent)
                        .padding(.vertical, 3)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .disabled(navigation == nil || connectionsTarget == nil)
                }

                statsRow
                    .padding(.top, 18)
                    .opacity(store.telemetryIsStale ? 0.55 : 1)

                if store.trafficSamples.isEmpty {
                    trafficEmptyState
                        .padding(.top, 12)
                } else {
                    TrafficChart(samples: store.trafficSamples, isStale: store.telemetryIsStale)
                        .padding(.top, 14)
                        .opacity(store.telemetryIsStale ? 0.55 : 1)
                }
            }
        }
    }

    private var statsRow: some View {
        ViewThatFits(in: .horizontal) {
            HStack(alignment: .top, spacing: Spacing.md) {
                trafficStat("Download", ByteFormat.rate(lastSample?.down ?? 0), tone: .ok)
                statDivider
                trafficStat("Upload", ByteFormat.rate(lastSample?.up ?? 0), tone: .upload)
                statDivider
                trafficStat("Total down", ByteFormat.bytes(store.totalDown), tone: .default)
                statDivider
                trafficStat("Total up", ByteFormat.bytes(store.totalUp), tone: .default)
            }
            Grid(alignment: .topLeading, horizontalSpacing: Spacing.xl, verticalSpacing: Spacing.md) {
                GridRow {
                    trafficStat("Download", ByteFormat.rate(lastSample?.down ?? 0), tone: .ok)
                    trafficStat("Upload", ByteFormat.rate(lastSample?.up ?? 0), tone: .upload)
                }
                GridRow {
                    trafficStat("Total down", ByteFormat.bytes(store.totalDown), tone: .default)
                    trafficStat("Total up", ByteFormat.bytes(store.totalUp), tone: .default)
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func trafficStat(_ label: String, _ value: String, tone: Tone) -> some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(label)
                .font(.appCaption)
                .foregroundStyle(Color.sTextDim)
            Text(value)
                .font(.appValue)
                .foregroundStyle(tone == .default ? Color.sText : tone.color)
                .monospacedDigit()
                .lineLimit(1)
                .minimumScaleFactor(0.75)
        }
        .frame(minWidth: 118, maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }

    private var statDivider: some View {
        Rectangle()
            .fill(Color.sBorder)
            .frame(width: 1, height: 50)
            .accessibilityHidden(true)
    }

    @ViewBuilder
    private var trafficEmptyState: some View {
        if let connectionsStateError {
            EmptyState(text: "Live traffic diagnosis isn't available in this build: \(connectionsStateError)")
        } else {
            switch connectionsState.state {
            case .noMode:
                EmptyState(text: "No mode is running. Switch Mode above to Proxy or VPN to start routing traffic.", symbol: "chart.line.uptrend.xyaxis")
            case .apiDisabled:
                EmptyState(text: "The Clash API is disabled. Enable it in Settings → General to see live traffic here.", symbol: "chart.line.uptrend.xyaxis")
            case .apiUnreachable:
                let detail = (connectionsState.detail?.isEmpty == false) ? connectionsState.detail! : "unknown error"
                EmptyState(text: "The Clash API is unreachable (\(detail)). Check the address in Settings → General, or restart the daemon.", symbol: "wifi.exclamationmark")
            case .idle:
                EmptyState(text: "The proxy is up and the Clash API is reachable — there is simply no traffic right now.", symbol: "chart.line.uptrend.xyaxis")
            case .active:
                EmptyState(text: "Traffic is flowing; the chart will populate shortly.", symbol: "chart.line.uptrend.xyaxis")
            }
        }
    }

    // MARK: - Quick links

    private var quickLinks: some View {
        ViewThatFits(in: .horizontal) {
            HStack(alignment: .top, spacing: Spacing.md) {
                systemProxyLink
                #if !APPSTORE
                appsLink
                logsLink
                #endif
            }
            VStack(spacing: Spacing.md) {
                #if !APPSTORE
                HStack(alignment: .top, spacing: Spacing.md) {
                    systemProxyLink
                    appsLink
                }
                HStack(alignment: .top, spacing: Spacing.md) {
                    logsLink
                    Color.clear.frame(maxWidth: .infinity, maxHeight: 1).accessibilityHidden(true)
                }
                #else
                systemProxyLink
                #endif
            }
            VStack(spacing: Spacing.md) {
                systemProxyLink
                #if !APPSTORE
                appsLink
                logsLink
                #endif
            }
        }
    }

    private var systemProxyLink: some View {
        QuickLinkCard(title: "System proxy", subtitle: "Review PAC rules", symbol: "network") {
            navigation?.selection = .sysProxy
        }
        .disabled(navigation == nil)
        .frame(minWidth: 190, maxWidth: .infinity)
    }

    #if !APPSTORE
    private var appsLink: some View {
        QuickLinkCard(title: "Apps", subtitle: "Per-app routing", symbol: "app.badge") {
            navigation?.selection = .apps
        }
        .disabled(navigation == nil)
        .frame(minWidth: 190, maxWidth: .infinity)
    }

    private var logsLink: some View {
        QuickLinkCard(title: "Logs", subtitle: "Inspect activity", symbol: "doc.text.magnifyingglass") {
            navigation?.selection = .logs
        }
        .disabled(navigation == nil)
        .frame(minWidth: 190, maxWidth: .infinity)
    }
    #endif

    // MARK: - Refresh

    private func refreshNow() {
        guard !isRefreshing else { return }
        isRefreshing = true
        Task { @MainActor in
            defer { isRefreshing = false }
            store.refreshAfterMutation()
            do {
                connectionsState = try await backend.connectionsDetail()
                connectionsStateError = nil
            } catch {
                connectionsStateError = error.localizedDescription
            }
        }
    }

    private func connectionsStatePollLoop() async {
        while !Task.isCancelled {
            guard store.windowVisible else {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
                continue
            }
            if !store.trafficSamples.isEmpty {
                try? await Task.sleep(nanoseconds: 15_000_000_000)
                continue
            }
            do {
                connectionsState = try await backend.connectionsDetail()
                connectionsStateError = nil
            } catch {
                connectionsStateError = error.localizedDescription
            }
            try? await Task.sleep(nanoseconds: 5_000_000_000)
        }
    }
}

private struct QuickLinkCard: View {
    let title: String
    let subtitle: String
    let symbol: String
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            HStack(spacing: Spacing.md) {
                Image(systemName: symbol)
                    .font(.system(size: 19, weight: .medium))
                    .foregroundStyle(Color.sAccent)
                    .frame(width: 28)
                VStack(alignment: .leading, spacing: 4) {
                    Text(title)
                        .font(.appBody.weight(.semibold))
                        .foregroundStyle(Color.sText)
                    Text(subtitle)
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                }
                Spacer(minLength: 8)
                Image(systemName: "chevron.right")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(Color.sTextDim)
            }
            .padding(.horizontal, 20)
            .frame(maxWidth: .infinity, minHeight: 84, alignment: .leading)
            .background(Color.sPanel, in: RoundedRectangle(cornerRadius: 14, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: 14, style: .continuous)
                    .strokeBorder(Color.sBorder, lineWidth: 1)
            )
            .contentShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
        }
        .buttonStyle(.plain)
    }
}

/// Dual-line chart: download (green) with a flat translucent area + upload
/// (blue) line. Flat fills avoid heavy gradients while keeping both series
/// legible in Light and Dark.
private struct TrafficChart: View {
    let samples: [(up: Double, down: Double)]
    var isStale: Bool = false

    private struct Point: Identifiable {
        let id: Int
        let up: Double
        let down: Double
    }

    private var points: [Point] {
        samples.enumerated().map { Point(id: $0.offset, up: $0.element.up, down: $0.element.down) }
    }

    private var latest: (up: Double, down: Double)? { samples.last }

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.sm) {
            Chart(points) { point in
                AreaMark(
                    x: .value("Sample", point.id),
                    yStart: .value("Zero", 0.0),
                    yEnd: .value("Download", point.down)
                )
                .foregroundStyle(Color.sOk.opacity(0.16))
                .interpolationMethod(.catmullRom)

                LineMark(
                    x: .value("Sample", point.id),
                    y: .value("Rate", point.down),
                    series: .value("Series", "Download")
                )
                .foregroundStyle(Color.sOk)
                .lineStyle(StrokeStyle(lineWidth: 2.4, lineCap: .round, lineJoin: .round))
                .interpolationMethod(.catmullRom)

                LineMark(
                    x: .value("Sample", point.id),
                    y: .value("Rate", point.up),
                    series: .value("Series", "Upload")
                )
                .foregroundStyle(Color.sUpload)
                .lineStyle(StrokeStyle(lineWidth: 2.4, lineCap: .round, lineJoin: .round))
                .interpolationMethod(.catmullRom)
            }
            .chartYScale(domain: .automatic(includesZero: true))
            .chartXAxis(.hidden)
            .chartYAxis {
                AxisMarks(position: .leading) { value in
                    AxisGridLine().foregroundStyle(Color.sBorder)
                    if let bytes = value.as(Double.self) {
                        AxisValueLabel(ByteFormat.rate(bytes))
                            .font(.appCaption)
                            .foregroundStyle(Color.sTextFaint)
                    }
                }
            }
            .frame(height: 150)
            .accessibilityElement(children: .ignore)
            .accessibilityLabel("Traffic history chart")
            .accessibilityValue(chartAccessibilityValue)

            HStack(spacing: Spacing.md) {
                legendEntry(color: .sOk, label: "Download")
                legendEntry(color: .sUpload, label: "Upload")
                Spacer()
                Text("Earlier").font(.appCaption).foregroundStyle(Color.sTextFaint)
                Text("Now").font(.appCaption).foregroundStyle(Color.sTextFaint)
            }
        }
    }

    private var chartAccessibilityValue: String {
        let down = ByteFormat.rate(latest?.down ?? 0)
        let up = ByteFormat.rate(latest?.up ?? 0)
        let prefix = isStale ? "Stale. " : ""
        return "\(prefix)Download \(down), upload \(up), \(samples.count) samples"
    }

    private func legendEntry(color: Color, label: String) -> some View {
        HStack(spacing: 6) {
            Circle().fill(color).frame(width: 8, height: 8).accessibilityHidden(true)
            Text(label)
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
        }
    }
}
