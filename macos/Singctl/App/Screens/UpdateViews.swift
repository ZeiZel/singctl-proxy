// UpdateViews.swift
//
// The native SwiftUI surface for the signed GitHub updater. Everything here is
// presentation: it reads an injected `UpdateController` (App/Core) and calls
// its verbs. No URL, file, network, or UserDefaults access happens in a view —
// the daemon owns release metadata, verification and installation.
//
// Three pieces:
//   - `UpdatePopupCard`  — the compact offer/progress sheet shown over the
//                          window (Later 24h / Skip / Update and restart).
//   - `UpdateSettingsSection` — the "Software updates" card on Settings:
//                          status, manual check, and the auto-install opt-in
//                          (OFF by default) with an immediate or scheduled
//                          window (e.g. midnight–6am).
//   - `WhatsNewSheet`    — the one-time post-update modal that shows the
//                          release notes actually installed.
//
// All user-facing labels are English, matching the rest of the app.

import SwiftUI
import AppKit

// MARK: - Popup

/// The compact update popup. Two faces share one card: an *offer* (a verified
/// release is available) and an *install* face (active progress / failure).
struct UpdatePopupCard: View {
    @ObservedObject var controller: UpdateController
    /// Called when the user dismisses the popup without choosing an action
    /// (the ✕ button or Escape). Keeps it dismissed for the session only.
    var onDismiss: () -> Void = {}

    private var status: UpdateStatus? { controller.status }
    private var stage: UpdateStage { status.map(UpdateStage.from) ?? .idle }
    private var presentation: UpdatePresentation {
        UpdatePresentation.make(status: status, isChecking: controller.isChecking)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.md) {
            header
            content
            if let error = controller.actionError, !error.isEmpty {
                inlineError(error)
            }
        }
        .padding(Spacing.cardPad)
        .frame(width: 380, alignment: .leading)
        .background(Color.sPanel, in: RoundedRectangle(cornerRadius: Radius.card, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Radius.card, style: .continuous)
                .strokeBorder(Color.sBorder, lineWidth: 1)
        )
        .shadow(color: Color.black.opacity(0.22), radius: 22, y: 10)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Software update")
    }

    private var header: some View {
        HStack(alignment: .top, spacing: Spacing.sm) {
            Image(systemName: headerSymbol)
                .font(.system(size: 18, weight: .semibold))
                .foregroundStyle(presentation.tone.color)
                .frame(width: 22)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: 3) {
                Text(presentation.headline)
                    .font(.appHeadline)
                    .foregroundStyle(Color.sText)
                    .fixedSize(horizontal: false, vertical: true)
                if !presentation.detail.isEmpty {
                    Text(presentation.detail)
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 8)
            if !stage.isActive {
                Button(action: onDismiss) {
                    Image(systemName: "xmark")
                        .font(.system(size: 11, weight: .bold))
                        .foregroundStyle(Color.sTextDim)
                        .frame(width: 22, height: 22)
                        .background(Color.sSoft, in: Circle())
                }
                .buttonStyle(.plain)
                .help("Dismiss")
                .accessibilityLabel("Dismiss update notice")
            }
        }
    }

    private var headerSymbol: String {
        switch stage {
        case .failed: return "exclamationmark.triangle.fill"
        default:
            if stage.isActive { return "arrow.down.circle.fill" }
            return "sparkles"
        }
    }

    @ViewBuilder
    @ViewBuilder
    private var content: some View {
        if let status {
            if stage.isActive {
                progressFace(status)
            } else if stage == .failed {
                failedFace(status)
            } else if status.available {
                offerFace(status)
            } else {
                upToDateFace(status)
            }
        } else {
            ProgressView()
                .controlSize(.small)
                .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // Offer: version/size/meta + Later / Skip / Update and restart.
    private func offerFace(_ status: UpdateStatus) -> some View {
        VStack(alignment: .leading, spacing: Spacing.md) {
            if !status.releaseNotes.isEmpty {
                CollapsibleNotes(notes: status.releaseNotes, collapsedLines: 4)
            }
            HStack(spacing: Spacing.sm) {
                if status.assetSize > 0 {
                    Badge(text: ByteFormat.bytes(status.assetSize), tone: .dim, dot: false)
                }
                if let published = UpdatePolicy.displayDate(status.publishedAt) {
                    Badge(text: published, tone: .dim)
                }
                if status.auto.enabled {
                    Badge(text: "Auto-install on", tone: .accent, dot: true)
                }
                Spacer(minLength: 0)
            }
            if let url = UpdatePolicy.allowedReleaseURL(status.releaseURL) {
                Link(destination: url) {
                    Label("Release notes on GitHub", systemImage: "arrow.up.right.square")
                        .font(.appCaption.weight(.medium))
                }
                .foregroundStyle(Color.sAccent)
            }
            HStack(spacing: Spacing.sm) {
                Spacer()
                AppButton("Later", kind: .ghost, disabled: controller.isStartingInstall) {
                    Task { await controller.later() }
                }
                .help("Remind me again in 24 hours")
                AppButton("Skip", kind: .ghost, disabled: controller.isStartingInstall) {
                    Task { await controller.skip() }
                }
                .help("Skip this version; a manual check will still offer it")
                AppButton(
                    "Update and restart", kind: .primary, icon: "arrow.down.circle",
                    isLoading: controller.isStartingInstall
                ) {
                    Task { await controller.installNow() }
                }
                .help("Downloads, verifies, installs and relaunches Singctl")
            }
        }
    }

    private func progressFace(_ status: UpdateStatus) -> some View {
        VStack(alignment: .leading, spacing: Spacing.sm) {
            ProgressView(value: UpdatePolicy.clampProgress(status.progress))
                .progressViewStyle(.linear)
                .tint(Color.sAccent)
            HStack(spacing: Spacing.sm) {
                if controller.isStartingInstall || status.progress == 0 {
                    ProgressView().controlSize(.small)
                }
                Text(detailLine(status, stage: UpdateStage.from(status: status)))
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextDim)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Spacer(minLength: 8)
                if status.canCancel, stage != .installing {
                    AppButton("Cancel", kind: .ghost) {
                        Task { await controller.cancelInstall() }
                    }
                }
            }
            Text("Singctl will relaunch automatically once the update is installed.")
                .font(.appCaption)
                .foregroundStyle(Color.sTextFaint)
        }
    }

    private func detailLine(_ status: UpdateStatus, stage: UpdateStage) -> String {
        if !status.stageMessage.isEmpty { return status.stageMessage }
        let pct = Int((UpdatePolicy.clampProgress(status.progress) * 100).rounded())
        var parts = ["\(stage.label) \(pct)%"]
        let sizes = UpdatePolicy.downloadProgressText(status)
        if !sizes.isEmpty { parts.append(sizes) }
        return parts.joined(separator: " · ")
    }

    private func failedFace(_ status: UpdateStatus) -> some View {
        VStack(alignment: .leading, spacing: Spacing.md) {
            let reason = status.installError.isEmpty ? status.stageMessage : status.installError
            if !reason.isEmpty {
                Text(reason)
                    .font(.appSecondary)
                    .foregroundStyle(Color.sDanger)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: Spacing.sm) {
                Spacer()
                AppButton("Later", kind: .ghost) {
                    Task { await controller.later() }
                }
                AppButton("Try again", kind: .primary, icon: "arrow.clockwise") {
                    Task { await controller.checkNow() }
                }
                .disabled(controller.isChecking)
            }
        }
    }

    private func upToDateFace(_ status: UpdateStatus) -> some View {
        HStack(spacing: Spacing.sm) {
            Spacer()
            AppButton("Check again", kind: .ghost, icon: "arrow.clockwise", isLoading: controller.isChecking) {
                Task { await controller.checkNow() }
            }
            AppButton("Done", kind: .primary) { onDismiss() }
        }
    }

    private func inlineError(_ text: String) -> some View {
        Label(text, systemImage: "exclamationmark.circle.fill")
            .font(.appCaption)
            .foregroundStyle(Color.sDanger)
            .fixedSize(horizontal: false, vertical: true)
    }
}

/// Release notes body used by both the popup and the post-update modal.
struct UpdateNotesView: View {
    let notes: String
    var body: some View {
        let lines = UpdateNotes.lines(notes)
        if lines.isEmpty {
            Text("No release notes were provided for this version.")
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
        } else {
            VStack(alignment: .leading, spacing: 5) {
                ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                    switch line.kind {
                    case .heading:
                        Text(line.text)
                            .font(.appSecondary.weight(.semibold))
                            .foregroundStyle(Color.sText)
                            .padding(.top, 2)
                    case .bullet:
                        HStack(alignment: .firstTextBaseline, spacing: 7) {
                            Circle()
                                .fill(Color.sAccent)
                                .frame(width: 5, height: 5)
                                .padding(.top, 5)
                                .accessibilityHidden(true)
                            Text(line.text)
                                .font(.appSecondary)
                                .foregroundStyle(Color.sTextDim)
                                .fixedSize(horizontal: false, vertical: true)
                        }
                    case .body:
                        Text(line.text)
                            .font(.appSecondary)
                            .foregroundStyle(Color.sTextDim)
                            .fixedSize(horizontal: false, vertical: true)
                    case .spacer:
                        Spacer().frame(height: 3)
                    }
                }
            }
        }
    }
}

/// Notes preview inside the compact popup: show up to `collapsedLines` then a
/// "Show more" toggle so a long body never pushes the buttons off-screen.
private struct CollapsibleNotes: View {
    let notes: String
    var collapsedLines: Int = 4
    @State private var expanded = false

    private var totalLines: Int { UpdateNotes.lines(notes).count }

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.xs) {
            Group {
                if expanded {
                    ScrollView { UpdateNotesView(notes: notes) }
                        .frame(maxHeight: 180)
                } else {
                    UpdateNotesView(notes: notes)
                        .frame(maxHeight: CGFloat(collapsedLines) * 22, alignment: .top)
                        .clipped()
                        .mask(
                            LinearGradient(
                                stops: [
                                    .init(color: .black, location: 0),
                                    .init(color: .black, location: 0.80),
                                    .init(color: .clear, location: 1),
                                ],
                                startPoint: .top, endPoint: .bottom
                            )
                        )
                }
            }
            if totalLines > collapsedLines {
                Button(expanded ? "Show less" : "Show more") {
                    expanded.toggle()
                }
                .buttonStyle(.plain)
                .font(.appCaption.weight(.medium))
                .foregroundStyle(Color.sAccent)
            }
        }
    }
}

// MARK: - Post-update "What's new"

/// One-time modal after the app restarts into the version that was installed.
/// Driven by `controller.whatsNew`; the controller clears the pending marker
/// the moment it is shown, so this can never appear twice for one version.
struct WhatsNewSheet: View {
    let pending: PendingWhatsNew
    var onClose: () -> Void = {}

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.md) {
            HStack(alignment: .top, spacing: Spacing.sm) {
                Image(systemName: "sparkles")
                    .font(.system(size: 18, weight: .semibold))
                    .foregroundStyle(Color.sAccent)
                    .frame(width: 22)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: 3) {
                    Text("What's new")
                        .font(.appHeadline)
                        .foregroundStyle(Color.sText)
                    Text(pending.releaseName.isEmpty ? "Singctl \(pending.version)" : pending.releaseName)
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                }
                Spacer(minLength: 8)
            }
            ScrollView {
                UpdateNotesView(notes: pending.notes)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
            .frame(maxHeight: 260)
            HStack(spacing: Spacing.sm) {
                if let url = UpdatePolicy.allowedReleaseURL(pending.releaseURL) {
                    Link(destination: url) {
                        Label("Release notes on GitHub", systemImage: "arrow.up.right.square")
                            .font(.appCaption.weight(.medium))
                    }
                    .foregroundStyle(Color.sAccent)
                }
                Spacer()
                AppButton("Continue", kind: .primary) { onClose() }
            }
        }
        .padding(Spacing.cardPad)
        .frame(width: 460, alignment: .leading)
        .background(Color.sPanel, in: RoundedRectangle(cornerRadius: Radius.card, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Radius.card, style: .continuous)
                .strokeBorder(Color.sBorder, lineWidth: 1)
        )
        .shadow(color: Color.black.opacity(0.22), radius: 22, y: 10)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("What's new in Singctl \(pending.version)")
    }
}

// MARK: - Settings section

/// The "Software updates" card on Settings. Status + manual check always show;
/// auto-install is an explicit opt-in, OFF by default.
struct UpdateSettingsSection: View {
    @ObservedObject var controller: UpdateController
    @Environment(\.navigationModel) private var navigation

    private var status: UpdateStatus? { controller.status }
    private var presentation: UpdatePresentation {
        UpdatePresentation.make(status: status, isChecking: controller.isChecking)
    }

    var body: some View {
        Card(title: "Software updates") {
            VStack(alignment: .leading, spacing: 0) {
                statusRow
                rowDivider
                autoInstallRow
                if controller.autoSettings.enabled {
                    rowDivider
                    windowRows
                }
                rowDivider
                statusDetailRow
            }
        }
    }

    // Header row: status dot + headline, trailing "Check now".
    private var statusRow: some View {
        HStack(alignment: .center, spacing: Spacing.md) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(spacing: Spacing.sm) {
                    Circle()
                        .fill(presentation.tone.color)
                        .frame(width: 8, height: 8)
                        .accessibilityHidden(true)
                    Text(presentation.headline)
                        .font(.appBody.weight(.medium))
                        .foregroundStyle(Color.sText)
                        .fixedSize(horizontal: false, vertical: true)
                }
                if !presentation.detail.isEmpty {
                    Text(presentation.detail)
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 12)
            if status?.available == true, !(status.map { UpdateStage.from(status: $0).isActive } ?? false) {
                AppButton("View update", kind: .ghost, icon: "arrow.down.circle") {
                    controller.showPopup = true
                    controller.evaluatePopup()
                }
            }
            AppButton(
                "Check now", kind: .ghost, icon: "arrow.clockwise",
                isLoading: controller.isChecking,
                disabled: controller.isChecking
            ) {
                Task { await controller.checkNow() }
            }
        }
        .padding(.vertical, 10)
    }

    private var autoInstallRow: some View {
        VStack(alignment: .leading, spacing: 0) {
            PillToggle(
                "Install updates automatically",
                isOn: autoEnabledBinding,
                sub: "Off by default. When on, Singctl downloads, verifies and installs signed releases on your schedule."
            )
            .padding(.vertical, 10)
            if let autoError = controller.autoError, !autoError.isEmpty {
                Label(autoError, systemImage: "exclamationmark.triangle.fill")
                    .font(.appCaption)
                    .foregroundStyle(Color.sDanger)
                    .padding(.bottom, 10)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    @ViewBuilder
    private var windowRows: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .center, spacing: Spacing.md) {
                Text("When to install")
                    .font(.appBody.weight(.medium))
                    .foregroundStyle(Color.sText)
                Spacer(minLength: 12)
                Picker("When to install", selection: autoModeBinding) {
                    Text("As soon as it's available").tag("every")
                    Text("During a daily window").tag("window")
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .frame(width: 220)
            }
            .padding(.vertical, 10)

            if controller.autoSettings.mode == "window" {
                rowDivider
                HStack(alignment: .center, spacing: Spacing.md) {
                    VStack(alignment: .leading, spacing: 3) {
                        Text("Install window")
                            .font(.appBody.weight(.medium))
                            .foregroundStyle(Color.sText)
                        Text(UpdatePolicy.windowLabel(
                            start: controller.autoSettings.start,
                            end: controller.autoSettings.end
                        ))
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                    }
                    Spacer(minLength: 12)
                    WindowTimeField(label: "Start", value: timeBinding(\.start))
                    Text("to").font(.appCaption).foregroundStyle(Color.sTextDim)
                    WindowTimeField(label: "End", value: timeBinding(\.end))
                }
                .padding(.vertical, 10)
                rowDivider
                Text("Updates install only between these times, so a restart never interrupts you at midnight. Overnight windows such as 22:00–06:00 are supported.")
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextFaint)
                    .padding(.vertical, 10)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    @ViewBuilder
    private var statusDetailRow: some View {
        if let status {
            VStack(alignment: .leading, spacing: 0) {
                infoRow("Current version", value: status.currentVersion.isEmpty ? "—" : status.currentVersion)
                if let checked = UpdatePolicy.displayDate(status.checkedAt) {
                    rowDivider
                    infoRow("Last checked", value: checked)
                }
                if status.auto.enabled, controller.autoSettings.mode == "every",
                   let next = UpdatePolicy.displayDate(status.nextCheckAt) {
                    rowDivider
                    infoRow("Next check", value: next)
                }
                if let until = UpdatePolicy.displayDate(status.laterUntil), !status.laterUntil.isEmpty {
                    rowDivider
                    infoRow("Snoozed until", value: until, valueTone: .warn)
                }
                if !status.skippedVersion.isEmpty {
                    rowDivider
                    infoRow("Skipped version", value: status.skippedVersion, valueTone: .dim)
                }
            }
        }
    }

    // MARK: Bindings

    private var autoEnabledBinding: Binding<Bool> {
        Binding(
            get: { controller.autoSettings.enabled },
            set: { on in
                var next = controller.autoSettings
                next.enabled = on
                controller.setAutoSettings(next)
            }
        )
    }

    private var autoModeBinding: Binding<String> {
        Binding(
            get: { controller.autoSettings.mode },
            set: { mode in
                var next = controller.autoSettings
                next.mode = mode
                controller.setAutoSettings(next)
            }
        )
    }

    private func timeBinding(_ keyPath: WritableKeyPath<UpdateAutoSettings, String>) -> Binding<String> {
        Binding(
            get: { controller.autoSettings[keyPath: keyPath] },
            set: { value in
                guard let normalized = UpdatePolicy.normalizedTime(value) else { return }
                var next = controller.autoSettings
                next[keyPath: keyPath] = normalized
                controller.setAutoSettings(next)
            }
        )
    }

    // MARK: Row chrome

    private var rowDivider: some View {
        Divider().overlay(Color.sBorder)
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
}

/// A 24h HH:MM editor that shows a native clock but validates through the
/// shared `UpdatePolicy.normalizedTime` rule, so a malformed value never
/// reaches the daemon.
private struct WindowTimeField: View {
    let label: String
    @Binding var value: String

    private var hour: Int { Int(value.split(separator: ":").first ?? "0") ?? 0 }
    private var minute: Int { Int(value.split(separator: ":").last ?? "0") ?? 0 }

    private var dateBinding: Binding<Date> {
        Binding(
            get: {
                var comps = DateComponents()
                comps.hour = hour
                comps.minute = minute
                return Calendar.current.date(from: comps) ?? Date()
            },
            set: { date in
                let comps = Calendar.current.dateComponents([.hour, .minute], from: date)
                let formatted = String(format: "%02d:%02d", comps.hour ?? 0, comps.minute ?? 0)
                if UpdatePolicy.normalizedTime(formatted) != nil { value = formatted }
            }
        )
    }

    var body: some View {
        HStack(spacing: 6) {
            Text(label)
                .font(.appCaption)
                .foregroundStyle(Color.sTextDim)
            DatePicker(
                label,
                selection: dateBinding,
                displayedComponents: .hourAndMinute
            )
            .labelsHidden()
            .datePickerStyle(.field)
            .frame(width: 92)
            .accessibilityLabel(label)
        }
    }
}
