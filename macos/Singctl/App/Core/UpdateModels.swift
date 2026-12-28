// UpdateModels.swift
//
// Wire models for the daemon's signed macOS pkg updater (internal/updater,
// UPDATE-* control verbs). All decoding is tolerant of additive fields and
// missing optional keys so the app works against a slightly older/newer daemon.
//
// Kept separate from routing/tray state so updater work merges cleanly.

import Foundation

struct UpdateAutoSettings: Codable, Equatable {
    var enabled: Bool
    var mode: String
    var start: String
    var end: String

    static let defaults = UpdateAutoSettings(enabled: false, mode: "every", start: "00:00", end: "06:00")

    init(enabled: Bool, mode: String, start: String, end: String) {
        self.enabled = enabled
        self.mode = mode
        self.start = start
        self.end = end
    }

    private enum CodingKeys: String, CodingKey { case enabled, mode, start, end }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        enabled = try c.decodeIfPresent(Bool.self, forKey: .enabled) ?? false
        mode = try c.decodeIfPresent(String.self, forKey: .mode) ?? "every"
        start = try c.decodeIfPresent(String.self, forKey: .start) ?? "00:00"
        end = try c.decodeIfPresent(String.self, forKey: .end) ?? "06:00"
    }
}

struct UpdateStatus: Codable, Equatable {
    var supported: Bool
    var currentVersion: String
    var limitation: String
    var latestVersion: String
    var available: Bool
    var releaseName: String
    var releaseNotes: String
    var releaseURL: String
    var publishedAt: String
    var assetName: String
    var assetSize: Int64
    var sha256: String
    var token: String
    var checkedAt: String
    var nextCheckAt: String
    var backoffUntil: String
    var lastError: String
    var checking: Bool
    var deferred: Bool
    var auto: UpdateAutoSettings
    var skippedVersion: String
    var laterVersion: String
    var laterUntil: String
    var installing: Bool
    var stage: String
    var stageMessage: String
    var progress: Double
    var downloaded: Int64
    var total: Int64
    var pendingVersion: String
    var installError: String
    var canCancel: Bool
    /// Post-install confirmation reported by the daemon after an automatic
    /// (no-Click) upgrade. When the app relaunches into `confirmedVersion`
    /// with `upgradeFailed == false`, its notes become the "What's new" modal.
    var confirmedVersion: String
    var confirmedReleaseName: String
    var confirmedReleaseNotes: String
    var confirmedReleaseURL: String
    var upgradePending: Bool
    var upgradeFailed: Bool

    init(
        supported: Bool = true,
        currentVersion: String = "",
        limitation: String = "",
        latestVersion: String = "",
        available: Bool = false,
        releaseName: String = "",
        releaseNotes: String = "",
        releaseURL: String = "",
        publishedAt: String = "",
        assetName: String = "",
        assetSize: Int64 = 0,
        sha256: String = "",
        token: String = "",
        checkedAt: String = "",
        nextCheckAt: String = "",
        backoffUntil: String = "",
        lastError: String = "",
        checking: Bool = false,
        deferred: Bool = false,
        auto: UpdateAutoSettings = .defaults,
        skippedVersion: String = "",
        laterVersion: String = "",
        laterUntil: String = "",
        installing: Bool = false,
        stage: String = "idle",
        stageMessage: String = "",
        progress: Double = 0,
        downloaded: Int64 = 0,
        total: Int64 = 0,
        pendingVersion: String = "",
        installError: String = "",
        canCancel: Bool = false,
        confirmedVersion: String = "",
        confirmedReleaseName: String = "",
        confirmedReleaseNotes: String = "",
        confirmedReleaseURL: String = "",
        upgradePending: Bool = false,
        upgradeFailed: Bool = false
    ) {
        self.supported = supported
        self.currentVersion = currentVersion
        self.limitation = limitation
        self.latestVersion = latestVersion
        self.available = available
        self.releaseName = releaseName
        self.releaseNotes = releaseNotes
        self.releaseURL = releaseURL
        self.publishedAt = publishedAt
        self.assetName = assetName
        self.assetSize = assetSize
        self.sha256 = sha256
        self.token = token
        self.checkedAt = checkedAt
        self.nextCheckAt = nextCheckAt
        self.backoffUntil = backoffUntil
        self.lastError = lastError
        self.checking = checking
        self.deferred = deferred
        self.auto = auto
        self.skippedVersion = skippedVersion
        self.laterVersion = laterVersion
        self.laterUntil = laterUntil
        self.installing = installing
        self.stage = stage
        self.stageMessage = stageMessage
        self.progress = progress
        self.downloaded = downloaded
        self.total = total
        self.pendingVersion = pendingVersion
        self.installError = installError
        self.canCancel = canCancel
        self.confirmedVersion = confirmedVersion
        self.confirmedReleaseName = confirmedReleaseName
        self.confirmedReleaseNotes = confirmedReleaseNotes
        self.confirmedReleaseURL = confirmedReleaseURL
        self.upgradePending = upgradePending
        self.upgradeFailed = upgradeFailed
    }

    private enum CodingKeys: String, CodingKey {
        case supported, limitation, available, token, checking, deferred, auto, installing, stage, progress, downloaded, total
        case currentVersion = "current_version"
        case latestVersion = "latest_version"
        case releaseName = "release_name"
        case releaseNotes = "release_notes"
        case releaseURL = "release_url"
        case publishedAt = "published_at"
        case assetName = "asset_name"
        case assetSize = "asset_size"
        case sha256
        case checkedAt = "checked_at"
        case nextCheckAt = "next_check_at"
        case backoffUntil = "backoff_until"
        case lastError = "last_error"
        case skippedVersion = "skipped_version"
        case laterVersion = "later_version"
        case laterUntil = "later_until"
        case stageMessage = "stage_message"
        case pendingVersion = "pending_version"
        case installError = "install_error"
        case canCancel = "can_cancel"
        case confirmedVersion = "update_confirmed_version"
        case confirmedReleaseName = "confirmed_release_name"
        case confirmedReleaseNotes = "confirmed_release_notes"
        case confirmedReleaseURL = "confirmed_release_url"
        case upgradePending = "upgrade_pending"
        case upgradeFailed = "upgrade_failed"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        supported = try c.decodeIfPresent(Bool.self, forKey: .supported) ?? false
        currentVersion = try c.decodeIfPresent(String.self, forKey: .currentVersion) ?? ""
        limitation = try c.decodeIfPresent(String.self, forKey: .limitation) ?? ""
        latestVersion = try c.decodeIfPresent(String.self, forKey: .latestVersion) ?? ""
        available = try c.decodeIfPresent(Bool.self, forKey: .available) ?? false
        releaseName = try c.decodeIfPresent(String.self, forKey: .releaseName) ?? ""
        releaseNotes = try c.decodeIfPresent(String.self, forKey: .releaseNotes) ?? ""
        releaseURL = try c.decodeIfPresent(String.self, forKey: .releaseURL) ?? ""
        publishedAt = try c.decodeIfPresent(String.self, forKey: .publishedAt) ?? ""
        assetName = try c.decodeIfPresent(String.self, forKey: .assetName) ?? ""
        assetSize = try c.decodeIfPresent(Int64.self, forKey: .assetSize) ?? 0
        sha256 = try c.decodeIfPresent(String.self, forKey: .sha256) ?? ""
        token = try c.decodeIfPresent(String.self, forKey: .token) ?? ""
        checkedAt = try c.decodeIfPresent(String.self, forKey: .checkedAt) ?? ""
        nextCheckAt = try c.decodeIfPresent(String.self, forKey: .nextCheckAt) ?? ""
        backoffUntil = try c.decodeIfPresent(String.self, forKey: .backoffUntil) ?? ""
        lastError = try c.decodeIfPresent(String.self, forKey: .lastError) ?? ""
        checking = try c.decodeIfPresent(Bool.self, forKey: .checking) ?? false
        deferred = try c.decodeIfPresent(Bool.self, forKey: .deferred) ?? false
        auto = try c.decodeIfPresent(UpdateAutoSettings.self, forKey: .auto) ?? .defaults
        skippedVersion = try c.decodeIfPresent(String.self, forKey: .skippedVersion) ?? ""
        laterVersion = try c.decodeIfPresent(String.self, forKey: .laterVersion) ?? ""
        laterUntil = try c.decodeIfPresent(String.self, forKey: .laterUntil) ?? ""
        installing = try c.decodeIfPresent(Bool.self, forKey: .installing) ?? false
        stage = try c.decodeIfPresent(String.self, forKey: .stage) ?? "idle"
        stageMessage = try c.decodeIfPresent(String.self, forKey: .stageMessage) ?? ""
        progress = try c.decodeIfPresent(Double.self, forKey: .progress) ?? 0
        downloaded = try c.decodeIfPresent(Int64.self, forKey: .downloaded) ?? 0
        total = try c.decodeIfPresent(Int64.self, forKey: .total) ?? 0
        pendingVersion = try c.decodeIfPresent(String.self, forKey: .pendingVersion) ?? ""
        installError = try c.decodeIfPresent(String.self, forKey: .installError) ?? ""
        canCancel = try c.decodeIfPresent(Bool.self, forKey: .canCancel) ?? false
        confirmedVersion = try c.decodeIfPresent(String.self, forKey: .confirmedVersion) ?? ""
        confirmedReleaseName = try c.decodeIfPresent(String.self, forKey: .confirmedReleaseName) ?? ""
        confirmedReleaseNotes = try c.decodeIfPresent(String.self, forKey: .confirmedReleaseNotes) ?? ""
        confirmedReleaseURL = try c.decodeIfPresent(String.self, forKey: .confirmedReleaseURL) ?? ""
        upgradePending = try c.decodeIfPresent(Bool.self, forKey: .upgradePending) ?? false
        upgradeFailed = try c.decodeIfPresent(Bool.self, forKey: .upgradeFailed) ?? false
    }
}

struct PendingWhatsNew: Codable, Equatable, Identifiable {
    var version: String
    var releaseName: String
    var notes: String
    var releaseURL: String

    var id: String { version }
}

/// Pure presentation/validation rules, shared by the shipping controller and
/// the preview harness regression checks.
enum UpdatePolicy {
    static let laterInterval: TimeInterval = 24 * 60 * 60
    static let checkInterval: TimeInterval = 24 * 60 * 60

    static func parseISODate(_ raw: String) -> Date? {
        guard !raw.isEmpty else { return nil }
        let f = ISO8601DateFormatter()
        f.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = f.date(from: raw) { return d }
        f.formatOptions = [.withInternetDateTime]
        return f.date(from: raw)
    }

    /// Whether the compact update popup should be visible for this status.
    static func shouldPresentPopup(status: UpdateStatus, now: Date) -> Bool {
        guard status.supported else { return false }
        if status.installing || status.stage == "validating" || status.stage == "downloading"
            || status.stage == "verifying" || status.stage == "staging" || status.stage == "installing"
            || status.stage == "failed" {
            return true
        }
        guard status.available, !status.latestVersion.isEmpty else { return false }
        if status.skippedVersion == status.latestVersion { return false }
        if status.laterVersion == status.latestVersion,
           let until = parseISODate(status.laterUntil), until > now {
            return false
        }
        return true
    }

    /// A skipped release is re-offered by a manual check (which asks the
    /// daemon to clear its skip/later markers), but not by an automatic one.
    static func notificationSuppressed(status: UpdateStatus, now: Date) -> Bool {
        status.skippedVersion == status.latestVersion
            || (status.laterVersion == status.latestVersion
                && (parseISODate(status.laterUntil).map { $0 > now } ?? false))
    }

    static func normalizedTime(_ raw: String) -> String? {
        let parts = raw.split(separator: ":", omittingEmptySubsequences: false)
        guard parts.count == 2, parts[0].count == 2, parts[1].count == 2,
              let h = Int(parts[0]), let m = Int(parts[1]),
              h >= 0, h <= 23, m >= 0, m <= 59 else { return nil }
        return String(format: "%02d:%02d", h, m)
    }

    static func validateAuto(_ cfg: UpdateAutoSettings) -> String? {
        guard cfg.mode == "every" || cfg.mode == "window" else {
            return "Choose every new release or a daily time window."
        }
        guard let start = normalizedTime(cfg.start), let end = normalizedTime(cfg.end) else {
            return "Enter a time as HH:MM (00:00–23:59)."
        }
        if cfg.mode == "window" && start == end {
            return "The start and end of the install window must differ."
        }
        return nil
    }

    /// Bind a pending What's new modal to the version that is actually running.
    static func whatsNewToPresent(pending: PendingWhatsNew?, currentVersion: String) -> PendingWhatsNew? {
        guard let pending, !pending.version.isEmpty, pending.version == currentVersion else { return nil }
        return pending
    }

    /// Safe, restricted release link: only https://github.com/ZeiZel/singctl-proxy.
    static func allowedReleaseURL(_ raw: String) -> URL? {
        guard let url = URL(string: raw), url.scheme == "https",
              url.host?.lowercased() == "github.com",
              url.path.hasPrefix("/ZeiZel/singctl-proxy/releases/"),
              url.user == nil, url.port == nil else { return nil }
        return url
    }
}

// MARK: - Presentation helpers
//
// Pure, view-free formatting shared by the updater popup, the Settings
// section and the post-update "What's new" modal. Everything here is a
// deterministic function of its inputs so the preview harness can assert on
// it without a daemon, a network, or UserDefaults.

enum UpdateStage: Equatable {
    case idle
    case checking
    case validating
    case downloading
    case verifying
    case staging
    case installing
    case failed

    /// Ordered, human "What's happening" label for the in-flight installer.
    var label: String {
        switch self {
        case .idle: return "Idle"
        case .checking: return "Checking for updates…"
        case .validating: return "Validating the signed package…"
        case .downloading: return "Downloading the update…"
        case .verifying: return "Verifying the signature and checksum…"
        case .staging: return "Staging the installer…"
        case .installing: return "Installing the update…"
        case .failed: return "The update could not be installed."
        }
    }

    /// Whether the daemon is actively working (so Cancel is meaningful and
    /// the offer buttons are disabled).
    var isActive: Bool {
        switch self {
        case .validating, .downloading, .verifying, .staging, .installing: return true
        default: return false
        }
    }

    static func from(status: UpdateStatus) -> UpdateStage {
        // Respect the specific in-flight stage first: the daemon keeps
        // `installing == true` through the whole hand-off, so checking it
        // before `stage` would collapse "downloading"/"verifying" into
        // "installing".
        switch status.stage {
        case "downloading": return .downloading
        case "validating": return .validating
        case "verifying": return .verifying
        case "staging": return .staging
        case "installing": return .installing
        case "failed": return .failed
        default: return status.installing ? .installing : .idle
        }
    }
}

/// Status banner copy for the update offer: a short headline plus a tone, so
/// the popup and the Settings card never disagree about the current state.
struct UpdatePresentation: Equatable {
    let headline: String
    let detail: String
    let tone: Tone

    static func make(status: UpdateStatus?, isChecking: Bool) -> UpdatePresentation {
        guard let status else {
            return UpdatePresentation(
                headline: "Update status unavailable",
                detail: "The daemon is offline, so update checks cannot run right now.",
                tone: .dim
            )
        }
        if !status.supported {
            let why = status.limitation.isEmpty
                ? "Updates are managed outside of this build."
                : status.limitation
            return UpdatePresentation(
                headline: "Updates are not available in this build",
                detail: why,
                tone: .dim
            )
        }
        let stage = UpdateStage.from(status: status)
        if stage.isActive {
            let pct = Int((UpdatePolicy.clampProgress(status.progress) * 100).rounded())
            let detail = status.stageMessage.isEmpty
                ? "\(stage.label) \(pct)%"
                : status.stageMessage
            return UpdatePresentation(headline: stage.label, detail: detail, tone: .accent)
        }
        if stage == .failed {
            let reason = status.installError.isEmpty ? status.stageMessage : status.installError
            return UpdatePresentation(
                headline: "Update failed",
                detail: reason.isEmpty ? "Please try again later." : reason,
                tone: .danger
            )
        }
        if isChecking {
            return UpdatePresentation(headline: "Checking for updates…", detail: "", tone: .dim)
        }
        if status.available, !status.latestVersion.isEmpty {
            let name = status.releaseName.isEmpty
                ? "Singctl \(status.latestVersion)"
                : status.releaseName
            return UpdatePresentation(
                headline: "Version \(status.latestVersion) is available",
                detail: "You're running \(currentVersionLabel(status)). \(name)",
                tone: .accent
            )
        }
        if !status.lastError.isEmpty {
            return UpdatePresentation(
                headline: "Couldn't check for updates",
                detail: status.lastError,
                tone: .warn
            )
        }
        return UpdatePresentation(
            headline: "You're up to date",
            detail: status.currentVersion.isEmpty
                ? "Singctl \(status.latestVersion.isEmpty ? "is current" : status.latestVersion)"
                : "Running the latest version (\(status.currentVersion)).",
            tone: .ok
        )
    }

    private static func currentVersionLabel(_ status: UpdateStatus) -> String {
        status.currentVersion.isEmpty ? "an older version" : "Singctl \(status.currentVersion)"
    }
}

extension UpdatePolicy {
    static func clampProgress(_ value: Double) -> Double {
        guard value.isFinite else { return 0 }
        return min(1, max(0, value))
    }

    /// "1.2 MB of 4.8 MB" for the download stage; empty when sizes are unknown.
    static func downloadProgressText(_ status: UpdateStatus) -> String {
        guard status.total > 0 else { return "" }
        return "\(ByteFormat.bytes(status.downloaded)) of \(ByteFormat.bytes(status.total))"
    }

    /// Short label for the auto-install schedule mode.
    static func modeLabel(_ mode: String) -> String {
        mode == "window" ? "Daily window" : "Any time"
    }

    /// Human copy for the auto-install window, e.g. "Every day, 00:00–06:00".
    static func windowLabel(start: String, end: String) -> String {
        let s = normalizedTime(start) ?? "00:00"
        let e = normalizedTime(end) ?? "06:00"
        return "Every day, \(s)–\(e)"
    }

    /// Localized "22 Dec 2026 at 09:00" for an ISO timestamp; nil if unparseable.
    static func displayDate(_ raw: String) -> String? {
        guard let date = parseISODate(raw) else { return nil }
        let style = DateFormatter()
        style.dateStyle = .medium
        style.timeStyle = .short
        return style.string(from: date)
    }

    /// The daemon may restart the app during installation; the popup must not
    /// promise "Install and restart" when it cannot confirm that.
    static func willRestart(status: UpdateStatus) -> Bool {
        status.supported && (status.available || UpdateStage.from(status: status).isActive)
    }

    /// The version a manual (no-Click) installation confirmed, if it is the
    /// version actually running and the upgrade did not fail. Auto updates
    /// install while the window may be closed, so after relaunch the offer is
    /// gone (`available == false`) but the daemon still reports what landed;
    /// this is what feeds the post-update "What's new" modal in that case.
    static func confirmedWhatsNew(
        status: UpdateStatus, currentVersion: String
    ) -> PendingWhatsNew? {
        guard status.supported, !status.upgradeFailed else { return nil }
        let version = status.confirmedVersion
        guard !version.isEmpty, version == currentVersion else { return nil }
        return PendingWhatsNew(
            version: version,
            releaseName: status.confirmedReleaseName,
            notes: status.confirmedReleaseNotes,
            releaseURL: status.confirmedReleaseURL
        )
    }
}

/// Release-notes formatting: the daemon stores the raw GitHub body; we render
/// it as lightweight SwiftUI-friendly lines (headings, bullets, blank spaces)
/// instead of dropping it into a wall of text. Bootstrap-style Markdown
/// emphasis is stripped so the plain notes read cleanly in the app.
enum UpdateNotes {
    struct Line: Equatable {
        enum Kind: Equatable { case heading, bullet, body, spacer }
        let kind: Kind
        let text: String
    }

    /// Strip leading Markdown markers and trailing whitespace; collapse the
    /// `###`/`- `/`* ` prefixes into a structural line kind.
    static func lines(_ raw: String) -> [Line] {
        var result: [Line] = []
        for rawLine in raw.replacingOccurrences(of: "\r\n", with: "\n").split(
            separator: "\n", omittingEmptySubsequences: false
        ) {
            let trimmed = rawLine.trimmingCharacters(in: .whitespaces)
            if trimmed.isEmpty {
                if result.last?.kind != .spacer, !result.isEmpty {
                    result.append(Line(kind: .spacer, text: ""))
                }
            } else if trimmed.hasPrefix("#") {
                let text = trimmed.drop { $0 == "#" }.trimmingCharacters(in: .whitespaces)
                result.append(Line(kind: .heading, text: stripEmphasis(text)))
            } else if trimmed.hasPrefix("- ") || trimmed.hasPrefix("* ") {
                result.append(Line(kind: .bullet, text: stripEmphasis(String(trimmed.dropFirst(2)))))
            } else {
                result.append(Line(kind: .body, text: stripEmphasis(trimmed)))
            }
        }
        while result.last?.kind == .spacer { result.removeLast() }
        return result
    }

    private static func stripEmphasis(_ text: String) -> String {
        var out = text
        for token in ["**", "__", "`"] {
            out = out.replacingOccurrences(of: token, with: "")
        }
        return out
    }

    /// Plain one-line summary for compact contexts (e.g. the post-update
    /// modal header) — first non-empty, non-heading note line.
    static func summary(_ raw: String) -> String {
        lines(raw).first { $0.kind == .bullet || $0.kind == .body }?.text ?? ""
    }
}
