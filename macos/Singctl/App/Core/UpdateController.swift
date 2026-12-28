// UpdateController.swift
//
// App-side coordinator for the signed macOS pkg updater. All release metadata,
// download, verification, auto-install policy and installation run inside the
// root daemon (internal/updater); this controller only invokes the narrow
// UPDATE-* control verbs, remembers the release notes for the post-update
// "What's new" modal, and drives the popup/settings UI. Kept separate from
// routing and tray code.

import SwiftUI
import AppKit

@MainActor
protocol UpdateService {
    func status() async throws -> UpdateStatus
    func check(manual: Bool) async throws -> UpdateStatus
    func install(version: String, token: String) async throws -> UpdateStatus
    func cancel() async throws -> UpdateStatus
    func configure(_ auto: UpdateAutoSettings) async throws -> UpdateStatus
    func later(version: String) async throws -> UpdateStatus
    func skip(version: String) async throws -> UpdateStatus
}

@MainActor
final class DaemonUpdateService: UpdateService {
    private let client: ControlClient

    init(client: ControlClient = ControlClient()) {
        self.client = client
    }

    func status() async throws -> UpdateStatus { try await client.updateStatus() }
    func check(manual: Bool) async throws -> UpdateStatus { try await client.updateCheck(manual: manual) }
    func install(version: String, token: String) async throws -> UpdateStatus {
        try await client.updateInstall(version: version, token: token)
    }
    func cancel() async throws -> UpdateStatus { try await client.updateCancel() }
    func configure(_ auto: UpdateAutoSettings) async throws -> UpdateStatus {
        try await client.updateConfigure(auto)
    }
    func later(version: String) async throws -> UpdateStatus { try await client.updateLater(version: version) }
    func skip(version: String) async throws -> UpdateStatus { try await client.updateSkip(version: version) }
}

@MainActor
final class UpdateController: ObservableObject {
    static let pendingWhatsNewKey = "update.pendingWhatsNew"
    static let shownWhatsNewKey = "update.lastShownWhatsNewVersion"
    static let lastCheckKey = "update.lastCheckAttempt"

    @Published private(set) var status: UpdateStatus?
    @Published var autoSettings: UpdateAutoSettings = .defaults
    @Published var autoError: String?
    @Published var actionError: String?
    @Published private(set) var isChecking = false
    @Published private(set) var isStartingInstall = false
    /// Settable so Settings' "View update" can reveal the popup on demand;
    /// automatic presentation goes through `evaluatePopup()`.
    @Published var showPopup = false
    @Published var whatsNew: PendingWhatsNew?
    @Published private(set) var popupDismissedForSession = false

    private let service: UpdateService
    private let defaults: UserDefaults
    private let now: () -> Date
    var currentVersionProvider: () -> String

    private var started = false
    private var forcePopup = false
    private var statusPollTask: Task<Void, Never>?
    private var checkTimerTask: Task<Void, Never>?
    private var jitterProvider: () -> TimeInterval
    private var autoApplyInFlight = 0
    /// Non-zero right after a scheduled/manual check: keeps the status poll
    /// loop alive for a few ticks so a background offer that the daemon
    /// surfaces only via a follow-up `status()` (not the check reply itself)
    /// is still detected and popped even when `available` starts false.
    private var postCheckPollTicks = 0

    init(
        service: UpdateService,
        defaults: UserDefaults = .standard,
        currentVersion: @escaping () -> String = { Bundle.main.appVersion },
        now: @escaping () -> Date = Date.init,
        jitter: @escaping () -> TimeInterval = {
            TimeInterval(Int.random(in: -1800...1800))
        }
    ) {
        self.service = service
        self.defaults = defaults
        self.currentVersionProvider = currentVersion
        self.now = now
        self.jitterProvider = jitter
    }

    // MARK: - Pending What's new

    static func loadPendingWhatsNew(from defaults: UserDefaults) -> PendingWhatsNew? {
        guard let data = defaults.data(forKey: pendingWhatsNewKey) else { return nil }
        return try? JSONDecoder().decode(PendingWhatsNew.self, from: data)
    }

    static func savePendingWhatsNew(_ pending: PendingWhatsNew, to defaults: UserDefaults) {
        if let data = try? JSONEncoder().encode(pending) {
            defaults.set(data, forKey: pendingWhatsNewKey)
            defaults.synchronize()
        }
    }

    static func clearPendingWhatsNew(from defaults: UserDefaults) {
        defaults.removeObject(forKey: pendingWhatsNewKey)
    }

    /// One-time "What's new" after an *automatic* upgrade: the daemon confirmed
    /// a version that is now the running build. Deduped with the same
    /// `update.lastShownWhatsNewVersion` marker as the click-install path, so
    /// an auto upgrade never shows the notes twice. Safe to call on every
    /// status refresh: it is a no-op once the version has been shown.
    func presentConfirmedWhatsNewIfNeeded(status st: UpdateStatus) {
        let current = currentVersionProvider()
        guard let pending = UpdatePolicy.confirmedWhatsNew(status: st, currentVersion: current) else {
            return
        }
        guard defaults.string(forKey: Self.shownWhatsNewKey) != current else { return }
        defaults.set(current, forKey: Self.shownWhatsNewKey)
        // A click-install that already queued the identical version must not
        // produce a second modal; drop the pending marker when it matches.
        if Self.loadPendingWhatsNew(from: defaults)?.version == current {
            Self.clearPendingWhatsNew(from: defaults)
        }
        // Prefer richer notes from an earlier pending payload when present.
        if let richer = whatsNew, richer.version == current { return }
        whatsNew = pending
    }

    /// Shows the What's new modal once after the app actually restarted into
    /// the version that was pending installation. A marker records the shown
    /// version and the pending payload is removed immediately so it cannot be
    /// shown twice.
    func presentPendingWhatsNewIfNeeded() {
        guard let pending = Self.loadPendingWhatsNew(from: defaults) else { return }
        let current = currentVersionProvider()
        guard pending.version == current else {
            // If the running app is already newer than the pending release, the
            // stale marker can never match; drop it. Keep it while still older
            // (installation may be pending a relaunch).
            if Self.isVersion(current, newerThan: pending.version) {
                Self.clearPendingWhatsNew(from: defaults)
            }
            return
        }
        let shown = defaults.string(forKey: Self.shownWhatsNewKey)
        Self.clearPendingWhatsNew(from: defaults)
        if shown == current { return }
        defaults.set(current, forKey: Self.shownWhatsNewKey)
        whatsNew = pending
    }

    static func isVersion(_ a: String, newerThan b: String) -> Bool {
        func parts(_ s: String) -> [Int] {
            let clean = s.hasPrefix("v") || s.hasPrefix("V") ? String(s.dropFirst()) : s
            return clean.split(separator: ".").map { Int($0) ?? 0 }
        }
        let pa = parts(a), pb = parts(b)
        for i in 0..<max(pa.count, pb.count) {
            let va = i < pa.count ? pa[i] : 0
            let vb = i < pb.count ? pb[i] : 0
            if va != vb { return va > vb }
        }
        return false
    }

    func dismissWhatsNew() {
        whatsNew = nil
    }

    // MARK: - Lifecycle / scheduling

    func start() {
        guard !started else { return }
        started = true
        presentPendingWhatsNewIfNeeded()
        Task { @MainActor in
            await refreshStatus(preserveAutoDraft: false)
            await performStartupCheckIfDue()
            startStatusPolling()
        }
    }

    func stop() {
        started = false
        statusPollTask?.cancel()
        statusPollTask = nil
        checkTimerTask?.cancel()
        checkTimerTask = nil
    }

    private func performStartupCheckIfDue() async {
        let last = defaults.object(forKey: Self.lastCheckKey) as? Date
        if let last, now().timeIntervalSince(last) < UpdatePolicy.checkInterval + jitterProvider() {
            if status?.available == true { evaluatePopup() }
            scheduleNextCheck()
            return
        }
        await runCheck(manual: false, forceShow: false)
        scheduleNextCheck()
    }

    private func scheduleNextCheck() {
        checkTimerTask?.cancel()
        let interval = max(60, UpdatePolicy.checkInterval + jitterProvider())
        checkTimerTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                let nanos = UInt64(interval * 1_000_000_000)
                try? await Task.sleep(nanoseconds: nanos)
                if Task.isCancelled { return }
                guard let self, self.started else { return }
                await self.runCheck(manual: false, forceShow: false)
            }
        }
    }

    private func startStatusPolling() {
        statusPollTask?.cancel()
        statusPollTask = Task { @MainActor [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 1_500_000_000)
                if Task.isCancelled { return }
                guard let self, self.started else { return }
                let interesting = self.status?.installing == true
                    || self.status?.available == true
                    || (self.status?.auto.enabled ?? false)
                    || self.postCheckPollTicks > 0
                    || self.isChecking
                guard interesting else { continue }
                if self.postCheckPollTicks > 0 { self.postCheckPollTicks -= 1 }
                await self.refreshStatus(preserveAutoDraft: true)
                self.evaluatePopup()
            }
        }
    }

    // MARK: - Commands

    func refreshStatus(preserveAutoDraft: Bool = true) async {
        do {
            let st = try await service.status()
            apply(status: st, preserveAutoDraft: preserveAutoDraft)
        } catch {
            // Daemon offline: keep the last snapshot for display but never
            // pretend an update is available from a stale cache.
            if status != nil {
                actionError = error.localizedDescription
            }
        }
    }

    /// Manual "Check now": daemon clears skip/later and performs an ETag
    /// revalidation even if a release was previously skipped.
    func checkNow() async {
        guard !isChecking else { return }
        actionError = nil
        forcePopup = true
        await runCheck(manual: true, forceShow: true, clearActionErrorOnStart: true)
    }

    private func runCheck(manual: Bool, forceShow: Bool, clearActionErrorOnStart: Bool = true) async {
        if clearActionErrorOnStart { actionError = nil }
        isChecking = true
        defer { isChecking = false }
        defaults.set(now(), forKey: Self.lastCheckKey)
        // Keep the poll loop warm for a few ticks after any check so a
        // background offer surfaced by a follow-up status() refresh is caught
        // even though available was false in the check reply.
        postCheckPollTicks = max(postCheckPollTicks, 4)
        do {
            let st = try await service.check(manual: manual)
            apply(status: st, preserveAutoDraft: false)
            if manual {
                if !st.lastError.isEmpty {
                    actionError = st.lastError
                } else if st.available {
                    forcePopup = true
                }
                // Even a manual check can fail offline; status.lastError carries
                // the reason without clearing any cached verified offer.
                if !st.lastError.isEmpty && st.available {
                    forcePopup = true
                }
            }
            // Automatic and manual checks both re-evaluate: a background offer
            // may have appeared even when this reply's available is false.
            evaluatePopup()
            if forceShow { evaluatePopup() }
        } catch {
            if manual { actionError = error.localizedDescription }
            await refreshStatus(preserveAutoDraft: false)
        }
    }

    func later() async {
        guard let st = status, st.available, !st.latestVersion.isEmpty else {
            showPopup = false
            popupDismissedForSession = true
            return
        }
        let version = st.latestVersion
        actionError = nil
        do {
            let st = try await service.later(version: version)
            apply(status: st, preserveAutoDraft: true)
            showPopup = false
            forcePopup = false
            popupDismissedForSession = true
        } catch {
            actionError = error.localizedDescription
        }
    }

    func skip() async {
        guard let st = status, st.available, !st.latestVersion.isEmpty else {
            showPopup = false
            popupDismissedForSession = true
            return
        }
        let version = st.latestVersion
        actionError = nil
        do {
            let st = try await service.skip(version: version)
            apply(status: st, preserveAutoDraft: true)
            showPopup = false
            forcePopup = false
            popupDismissedForSession = true
        } catch {
            actionError = error.localizedDescription
        }
    }

    /// Primary consent action: binds the install to the exact version/token
    /// shown and persists the release notes for the post-restart What's new.
    func installNow() async {
        guard let st = status, st.available, !isStartingInstall else { return }
        let version = st.latestVersion, token = st.token
        guard !version.isEmpty, !token.isEmpty else { return }
        actionError = nil
        isStartingInstall = true
        defer { isStartingInstall = false }
        let pending = PendingWhatsNew(
            version: version,
            releaseName: st.releaseName.isEmpty ? "Singctl \(version)" : st.releaseName,
            notes: st.releaseNotes,
            releaseURL: st.releaseURL
        )
        Self.savePendingWhatsNew(pending, to: defaults)
        do {
            let next = try await service.install(version: version, token: token)
            apply(status: next, preserveAutoDraft: true)
            popupDismissedForSession = false
            evaluatePopup()
        } catch {
            // The daemon rejected the request before starting (e.g. changed
            // release or stale token); do not leave a stale What's new marker.
            if Self.loadPendingWhatsNew(from: defaults) == pending {
                Self.clearPendingWhatsNew(from: defaults)
            }
            actionError = error.localizedDescription
            await refreshStatus(preserveAutoDraft: true)
            evaluatePopup()
        }
    }

    func cancelInstall() async {
        actionError = nil
        do {
            let st = try await service.cancel()
            apply(status: st, preserveAutoDraft: true)
            evaluatePopup()
        } catch {
            actionError = error.localizedDescription
        }
    }

    // MARK: - Auto-install settings

    func setAutoSettings(_ candidate: UpdateAutoSettings) {
        if let error = UpdatePolicy.validateAuto(candidate) {
            autoError = error
            return
        }
        let previous = autoSettings
        autoSettings = candidate
        autoError = nil
        autoApplyInFlight += 1
        Task { @MainActor in
            defer { self.autoApplyInFlight = max(0, self.autoApplyInFlight - 1) }
            do {
                let st = try await service.configure(candidate)
                // Only apply the server's echo when no newer local edit is in flight.
                if self.autoApplyInFlight <= 1 {
                    self.autoSettings = st.auto
                }
                self.apply(status: st, preserveAutoDraft: true)
                self.autoError = nil
            } catch {
                self.autoSettings = previous
                self.autoError = error.localizedDescription
            }
        }
    }

    // MARK: - Presentation

    private func apply(status st: UpdateStatus, preserveAutoDraft: Bool) {
        status = st
        if !preserveAutoDraft || autoApplyInFlight == 0 {
            autoSettings = st.auto
        }
        // Auto (no-Click) upgrades install while the app may be closed; once we
        // observe a status where the running build equals the confirmed version
        // its notes feed the one-time post-update modal.
        presentConfirmedWhatsNewIfNeeded(status: st)
        evaluatePopup()
    }

    func evaluatePopup() {
        guard let st = status else {
            showPopup = false
            return
        }
        if st.stage == "failed" && !st.installing {
            showPopup = forcePopup || !popupDismissedForSession
            return
        }
        let active = st.installing || ["validating", "downloading", "verifying", "staging", "installing"].contains(st.stage)
        if active {
            showPopup = true
            return
        }
        if popupDismissedForSession && !forcePopup {
            showPopup = false
            return
        }
        if forcePopup && st.available {
            showPopup = true
            forcePopup = false
            popupDismissedForSession = false
            return
        }
        showPopup = UpdatePolicy.shouldPresentPopup(status: st, now: now())
    }

    #if SCREENSHOT_HARNESS
    /// Seeds a fixed snapshot for deterministic screenshots/checks without a
    /// daemon. Preview-only; never compiled into the shipping app.
    func setStatusForHarness(_ st: UpdateStatus) {
        apply(status: st, preserveAutoDraft: false)
    }
    #endif
}
