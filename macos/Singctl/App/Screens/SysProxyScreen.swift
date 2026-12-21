// SysProxyScreen.swift
//
// The macOS system proxy (generated PAC + `networksetup`). Opening this
// screen only READS state; nothing is applied without an explicit
// "Apply mode" or "Import" click. Clearly separates the active applied mode
// from the saved/configured mode that applies when the proxy next starts.

import SwiftUI
import AppKit
import UniformTypeIdentifiers

struct SysProxyScreen: View {
    @Environment(\.backend) private var backend

    // MARK: - Status (read-only)

    @State private var status: SysProxyStatus = .empty
    @State private var isLoadingStatus = true
    @State private var statusError: String?

    // MARK: - Current config (read-only, for display/copy)

    @State private var currentConfigText = ""
    @State private var isLoadingConfig = false
    @State private var configError: String?

    // MARK: - Mode (mutating — requires an explicit "Apply mode" click)

    private let modeOptions: [SegmentedOption<String>] = [
        SegmentedOption("off", "Off"),
        SegmentedOption("exclude", "Exclude"),
        SegmentedOption("include", "Include"),
    ]
    /// Deliberately NOT bound straight to `status.mode`: seeded from
    /// `status.desiredMode` once status loads and re-seeded after apply.
    @State private var selectedMode = "off"
    @State private var isApplyingMode = false
    @State private var applyError: String?
    @State private var applyMessage: String?

    // MARK: - Import (mutating — requires an explicit "Import" click)

    @State private var importText = ""
    @State private var isImporting = false
    @State private var isImportingFile = false
    @State private var importError: String?
    @State private var importMessage: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Spacing.cardGap) {
                SectionHeader(title: "System proxy", subtitle: "Route apps through a local PAC file")
                statusCard
                modeCard
                importCard
                configCard
            }
            .padding(.horizontal, Spacing.screen)
            .padding(.vertical, Spacing.screen)
        }
        .background(Color.sCanvas)
        .task {
            // Read-only on open: SYSPROXY-STATUS + SYSPROXY-CONFIG only.
            await loadStatus()
            await loadConfig()
        }
    }

    // MARK: - Status

    private var statusCard: some View {
        Card(title: "Current state") {
            AppButton("Refresh", kind: .ghost, icon: "arrow.clockwise", isLoading: isLoadingStatus) {
                Task { await loadStatus() }
            }
            .keyboardShortcut("r", modifiers: .command)
        } content: {
            VStack(alignment: .leading, spacing: Spacing.md) {
                if let statusError {
                    Text(statusError)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sDanger)
                        .fixedSize(horizontal: false, vertical: true)
                }

                HStack(spacing: Spacing.sm) {
                    Text("Active mode")
                        .font(.appSecondary)
                        .foregroundStyle(Color.sTextDim)
                    Spacer()
                    Badge(
                        text: modeLabel(status.mode),
                        tone: status.mode == "off" || status.mode.isEmpty ? .dim : .ok,
                        dot: true
                    )
                }

                Grid(alignment: .topLeading, horizontalSpacing: Spacing.xl, verticalSpacing: Spacing.md) {
                    GridRow {
                        StatTile(label: "Network service", value: status.service.isEmpty ? "—" : status.service)
                        StatTile(
                            label: "PAC server",
                            value: status.pacServerUp ? "Up" : "Down",
                            tone: status.pacServerUp ? .ok : .dim
                        )
                        StatTile(label: "Active domains", value: "\(status.domains)")
                    }
                    GridRow {
                        StatTile(
                            label: "Saved mode",
                            value: modeLabel(status.desiredMode),
                            tone: status.isDeferredActivation ? .warn : .default
                        )
                        StatTile(
                            label: "Saved mode state",
                            value: status.isDeferredActivation ? "Applies on next start" : "Matches active mode"
                        )
                    }
                }

                if !status.pacURL.isEmpty {
                    Text(status.pacURL)
                        .font(.system(size: 13, design: .monospaced))
                        .foregroundStyle(Color.sTextDim)
                        .textSelection(.enabled)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: - Mode

    private var modeCard: some View {
        Card(title: "Saved mode") {
            Badge(
                text: "Active now: \(modeLabel(status.mode))",
                tone: status.mode == "off" || status.mode.isEmpty ? .dim : .ok
            )
        } content: {
            VStack(alignment: .leading, spacing: Spacing.md) {
                SegmentedControl(options: modeOptions, selection: $selectedMode, disabled: isApplyingMode)
                    .frame(maxWidth: 330)
                if status.isDeferredActivation {
                    Text(
                        "The proxy is stopped. Saved mode \(modeLabel(status.desiredMode)) " +
                        "will be applied automatically when the proxy starts."
                    )
                    .font(.appSecondary)
                    .foregroundStyle(Color.sWarn)
                    .fixedSize(horizontal: false, vertical: true)
                }
                Text(
                    "Off disables the system proxy. Exclude routes everything except " +
                    "corporate/Russian/local traffic through singctl. Include routes only the " +
                    "domain list below. Selecting a mode does not apply it — click Apply mode."
                )
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
                .fixedSize(horizontal: false, vertical: true)
                HStack(spacing: Spacing.md) {
                    AppButton("Apply mode", icon: "checkmark.circle", isLoading: isApplyingMode) {
                        applyMode()
                    }
                    if let applyError {
                        Text(applyError).font(.appSecondary).foregroundStyle(Color.sDanger)
                    } else if let applyMessage {
                        Text(applyMessage).font(.appSecondary).foregroundStyle(Color.sOk)
                    }
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    // MARK: - Import

    private var importCard: some View {
        Card(title: "Import rules") {
            VStack(alignment: .leading, spacing: Spacing.sm) {
                TextEditor(text: $importText)
                    .font(.system(size: 14, design: .monospaced))
                    .foregroundStyle(Color.sText)
                    .scrollContentBackground(.hidden)
                    .frame(minHeight: 110, maxHeight: 200)
                    .disabled(isImporting)
                    .padding(Spacing.sm)
                    .background(Color.sSoft, in: RoundedRectangle(cornerRadius: Radius.md, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: Radius.md, style: .continuous)
                            .strokeBorder(Color.sBorder, lineWidth: 1)
                    )
                    .overlay(alignment: .topLeading) {
                        if importText.isEmpty {
                            Text("Paste INI, YAML or one domain per line…")
                                .font(.appSecondary)
                                .foregroundStyle(Color.sTextDim)
                                .padding(.horizontal, 9)
                                .padding(.vertical, 10)
                                .allowsHitTesting(false)
                        }
                    }
                HStack(spacing: Spacing.sm) {
                    AppButton(
                        "Import file…", kind: .ghost, icon: "doc.badge.plus",
                        isLoading: isImportingFile, disabled: isImporting
                    ) {
                        importFile()
                    }
                    Spacer()
                    AppButton(
                        "Import", icon: "square.and.arrow.down", isLoading: isImporting,
                        disabled: importText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    ) {
                        importPasted()
                    }
                }
                if let importError {
                    Text(importError).font(.appSecondary).foregroundStyle(Color.sDanger)
                } else if let importMessage {
                    Text(importMessage).font(.appSecondary).foregroundStyle(Color.sOk)
                }
                Text(
                    "Paste an INI rules file ([settings]/[proxy]/[direct]), a YAML config, " +
                    "or a plain newline-separated domain list. " +
                    "\"Import file…\" only loads a file into this box — nothing is sent to the " +
                    "daemon until you click Import."
                )
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
                .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    // MARK: - Current config

    private var configCard: some View {
        Card(title: "Applied config") {
            HStack(spacing: Spacing.sm) {
                AppButton("Copy", kind: .ghost, icon: "doc.on.doc", disabled: currentConfigText.isEmpty) {
                    copyConfig()
                }
                AppButton("Refresh", kind: .ghost, icon: "arrow.clockwise", isLoading: isLoadingConfig) {
                    Task { await loadConfig() }
                }
            }
        } content: {
            if let configError {
                Text(configError).font(.appSecondary).foregroundStyle(Color.sDanger)
            } else if currentConfigText.isEmpty {
                EmptyState(
                    text: isLoadingConfig ? "Loading config…" : "No config applied.",
                    symbol: "doc.text"
                )
                .frame(maxWidth: .infinity, alignment: .leading)
            } else {
                ScrollView {
                    Text(currentConfigText)
                        .font(.system(size: 13, design: .monospaced))
                        .foregroundStyle(Color.sTextDim)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                .padding(Spacing.md)
                .frame(maxHeight: 200)
                .background(Color.sSoft, in: RoundedRectangle(cornerRadius: Radius.md, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: Radius.md, style: .continuous)
                        .strokeBorder(Color.sBorder, lineWidth: 1)
                )
            }
        }
    }

    // MARK: - Status / config actions (read-only)

    private func loadStatus() async {
        isLoadingStatus = true
        defer { isLoadingStatus = false }
        do {
            let fetched = try await backend.sysProxyStatus()
            status = fetched
            selectedMode = fetched.desiredMode.isEmpty ? "off" : fetched.desiredMode
            statusError = nil
        } catch {
            statusError = error.localizedDescription
        }
    }

    private func loadConfig() async {
        isLoadingConfig = true
        defer { isLoadingConfig = false }
        do {
            currentConfigText = try await backend.sysProxyConfig()
            configError = nil
        } catch {
            configError = error.localizedDescription
        }
    }

    // MARK: - Mode action (mutating)

    private func applyMode() {
        isApplyingMode = true
        applyError = nil
        applyMessage = nil
        Task {
            defer { isApplyingMode = false }
            do {
                try await backend.sysProxySet(mode: selectedMode)
                applyMessage = "Applied."
                await loadStatus()
                await loadConfig()
            } catch {
                applyError = error.localizedDescription
            }
        }
    }

    // MARK: - Import actions (mutating)

    private func importPasted() {
        let text = importText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !text.isEmpty else { return }
        isImporting = true
        importError = nil
        importMessage = nil
        Task {
            defer { isImporting = false }
            do {
                try await backend.sysProxyImport(text)
                importMessage = "Imported."
                importText = ""
                await loadStatus()
                await loadConfig()
            } catch {
                importError = error.localizedDescription
            }
        }
    }

    private func importFile() {
        let panel = NSOpenPanel()
        panel.title = "Import system proxy config"
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        var allowedTypes: [UTType] = [.plainText, .text, .data]
        if let iniType = UTType(filenameExtension: "ini") { allowedTypes.append(iniType) }
        if let confType = UTType(filenameExtension: "conf") { allowedTypes.append(confType) }
        if let yamlType = UTType(filenameExtension: "yaml") { allowedTypes.append(yamlType) }
        if let ymlType = UTType(filenameExtension: "yml") { allowedTypes.append(ymlType) }
        if let txtType = UTType(filenameExtension: "txt") { allowedTypes.append(txtType) }
        panel.allowedContentTypes = allowedTypes
        guard panel.runModal() == .OK, let url = panel.url else { return }

        isImportingFile = true
        importError = nil
        importMessage = nil
        Task {
            defer { isImportingFile = false }
            do {
                let text = try await Task.detached(priority: .userInitiated) {
                    try String(contentsOf: url, encoding: .utf8)
                }.value
                importText = text
            } catch {
                importError = "Couldn't read \(url.lastPathComponent): \(error.localizedDescription)"
            }
        }
    }

    private func copyConfig() {
        let pasteboard = NSPasteboard.general
        pasteboard.clearContents()
        pasteboard.setString(currentConfigText, forType: .string)
    }

    // MARK: - Formatting

    private func modeLabel(_ mode: String) -> String {
        switch mode {
        case "off": return "Off"
        case "exclude": return "Exclude"
        case "include": return "Include"
        default: return mode.isEmpty ? "—" : mode
        }
    }
}
