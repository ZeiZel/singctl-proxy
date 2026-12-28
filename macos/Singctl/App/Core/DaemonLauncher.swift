// DaemonLauncher.swift
//
// Starts the singctl LaunchDaemon on demand when `InstanceDiscovery` finds no
// live daemon — previously the app had NO way to do this at all, every call
// just failed with a socket error (`ControlClientError.noDaemon`), and the
// only fix was a terminal (`sudo launchctl bootstrap …`, or `make install`
// again). This restores that path from the UI.
//
// The app runs unprivileged, and `/Library/LaunchDaemons/…` is root-owned, so
// bootstrapping it needs an authorization prompt: `NSAppleScript`'s
// `do shell script … with administrator privileges` is the standard way to
// get macOS's native Touch ID/password prompt for a one-off privileged shell
// command, without embedding a full privileged-helper-tool XPC service for
// this one action. `-128` is AppleScript's own "user canceled" error code,
// surfaced here when the user dismisses that prompt — that's a normal
// outcome (see `DaemonLauncherError.cancelled`), not a failure to report.
//
// Developer-ID build only: the App Store SKU has no root LaunchDaemon — it
// drives a sandboxed `NEPacketTunnelProvider` (see TunnelBackend.swift)
// instead, so "start the daemon" isn't a concept there.

#if !APPSTORE
import Foundation
import AppKit

/// Errors from `DaemonLauncher.start()`.
enum DaemonLauncherError: Error, LocalizedError, Equatable {
    /// The LaunchDaemon plist isn't on disk at all — starting it can never
    /// work, so callers should point at the installer instead of offering a
    /// "Start daemon" action (see `DaemonLauncher.isInstalled()`).
    case notInstalled
    /// The user dismissed the administrator-privileges prompt. Treat this as
    /// a normal, silent outcome — NOT an error banner (explicit task
    /// requirement: cancelling a password prompt isn't a bug).
    case cancelled
    case scriptFailed(String)
    /// launchd accepted the request but no live daemon advertised itself in
    /// time — it is most likely exiting on startup and being restarted by
    /// KeepAlive. Carries a fresh explicit error from this attempt, if any.
    case didNotStart(String?)

    var errorDescription: String? {
        switch self {
        case .notInstalled:
            return "The singctl daemon isn't installed. Run the installer, then try again."
        case .cancelled:
            return "Cancelled."
        case .scriptFailed(let message):
            return message
        case .didNotStart(let logLine?):
            return "The daemon didn't start: \(logLine)"
        case .didNotStart(nil):
            return "The daemon hasn't started yet — macOS may still be starting it. Wait a moment and try again, or see \(DaemonLauncher.logPath) for details."
        }
    }
}

/// Bootstraps `/Library/LaunchDaemons/com.singctl.proxy.plist` under an
/// administrator-privileges prompt. See the file-level doc comment for why
/// `NSAppleScript` rather than a privileged helper tool.
enum DaemonLauncher {
    /// Mirrors packaging/macos/com.singctl.proxy.plist's installed location
    /// (scripts/install-macos.sh / `make install` writes the real, per-user-
    /// filled-in plist here).
    static let plistPath = "/Library/LaunchDaemons/com.singctl.proxy.plist"
    static let label = "com.singctl.proxy"
    /// StandardOutPath/StandardErrorPath of the installed plist.
    static let logPath = "/var/log/singctl.log"
    /// launchd throttles a KeepAlive respawn for 10s, and initial daemon
    /// recovery can take another 10-15s after a macOS update. Wait past both,
    /// while keeping the operation bounded.
    static let startupTimeout: Duration = .seconds(30)
    static let pollInterval: Duration = .milliseconds(250)

    /// A log cursor captured BEFORE the launch attempt. Fresh errors are read
    /// only after this offset (or from zero if the log rotated/truncated).
    struct LogCursor: Equatable {
        let offset: UInt64
        let device: UInt64?
        let inode: UInt64?
        let existed: Bool
        let captured: Bool
    }

    /// Injectable seams for the shell-less fixture. Production uses `.live`.
    struct Dependencies {
        var isInstalled: () -> Bool
        var discoverEndpoint: () -> InstanceDiscovery.Endpoint?
        var readiness: (InstanceDiscovery.Endpoint) async -> Bool
        var runPrivileged: () async throws -> Void
        var snapshotLog: () -> LogCursor
        var freshLogError: (LogCursor) -> String?
        var sleep: (Duration) async throws -> Void
        var now: () -> ContinuousClock.Instant
        var timeout: Duration
        var pollInterval: Duration

        static let live = Dependencies(
            isInstalled: { DaemonLauncher.isInstalled() },
            discoverEndpoint: { InstanceDiscovery.currentEndpoint() },
            readiness: { endpoint in
                await DaemonLauncher.isReady(
                    endpoint,
                    client: ControlClient(endpointProvider: { endpoint })
                )
            },
            runPrivileged: {
                try await Task.detached(priority: .userInitiated) {
                    try DaemonLauncher.runPrivileged()
                }.value
            },
            snapshotLog: { DaemonLauncher.snapshotLog() },
            freshLogError: { DaemonLauncher.freshLogError(since: $0) },
            sleep: { try await Task.sleep(for: $0) },
            now: { ContinuousClock.now },
            timeout: DaemonLauncher.startupTimeout,
            pollInterval: DaemonLauncher.pollInterval
        )
    }

    /// Single-flight coordinator shared by the window sidebar and menu-bar
    /// popover: concurrent clicks await the one in-flight attempt instead of
    /// prompting twice or sending a second launchd command.
    private actor StartCoordinator {
        static let shared = StartCoordinator()
        private var inFlight: Task<Void, Error>?

        func run(_ operation: @escaping () async throws -> Void) async throws {
            if let existing = inFlight {
                try await existing.value
                return
            }
            let task = Task { try await operation() }
            inFlight = task
            do {
                try await task.value
                inFlight = nil
            } catch {
                inFlight = nil
                throw error
            }
        }
    }

    #if SCREENSHOT_HARNESS
    /// Preview harness injects whether the LaunchDaemon is installed so
    /// offline-popover captures and checks never stat the host machine.
    nonisolated(unsafe) static var harnessInstalled: Bool?
    #endif

    /// Whether the LaunchDaemon plist exists at all — distinguishes "not
    /// installed" (point at the installer, offer nothing) from "installed
    /// but not currently running" (offer to start it). Cheap: a single
    /// `stat`, safe to call from a view body on every render.
    static func isInstalled() -> Bool {
        #if SCREENSHOT_HARNESS
        if let harnessInstalled { return harnessInstalled }
        #endif
        return FileManager.default.fileExists(atPath: plistPath)
    }

    /// Idempotent, single-flight startup. If a real STATUS confirms the
    /// advertised pid+startedAt daemon is already healthy, returns without
    /// prompting or touching launchd. Otherwise snapshots the log, performs
    /// one non-killing launchd start, and waits past launchd's KeepAlive
    /// throttle for the daemon to become ready.
    static func start() async throws {
        try await start(dependencies: .live)
    }

    static func start(dependencies: Dependencies) async throws {
        try await StartCoordinator.shared.run {
            try await performStart(dependencies)
        }
    }

    private static func performStart(_ deps: Dependencies) async throws {
        guard deps.isInstalled() else { throw DaemonLauncherError.notInstalled }

        // Never restart a daemon that is already live and matches its
        // advertised STATUS identity.
        if await isDaemonReady(deps) { return }

        let logCursor = deps.snapshotLog()
        try await deps.runPrivileged()

        let deadline = deps.now() + deps.timeout
        while true {
            if await isDaemonReady(deps) { return }
            if deps.now() >= deadline { break }
            try await deps.sleep(deps.pollInterval)
        }
        // One last chance after the final sleep, so a ready daemon is never
        // reported as timed out.
        if await isDaemonReady(deps) { return }
        throw DaemonLauncherError.didNotStart(deps.freshLogError(logCursor))
    }

    private static func isDaemonReady(_ deps: Dependencies) async -> Bool {
        guard let endpoint = deps.discoverEndpoint() else { return false }
        return await deps.readiness(endpoint)
    }

    // A PID may have been reused after reboot; only the same STATUS start
    // token proves the advertised daemon is ready. Transport runs off-main.
    static func isReady(_ endpoint: InstanceDiscovery.Endpoint, client: ControlClient) async -> Bool {
        guard !endpoint.startedAt.isEmpty,
              let status = try? await client.status() else { return false }
        return status.pid == endpoint.pid && status.startedAt == endpoint.startedAt
    }

    // MARK: - Fresh log errors

    private struct FileState {
        let size: UInt64
        let device: UInt64?
        let inode: UInt64?
    }

    private static func fileState(_ path: String) -> FileState? {
        guard let attrs = try? FileManager.default.attributesOfItem(atPath: path) else {
            return nil
        }
        let size = (attrs[.size] as? NSNumber)?.uint64Value ?? 0
        return FileState(
            size: size,
            device: (attrs[.systemNumber] as? NSNumber)?.uint64Value,
            inode: (attrs[.systemFileNumber] as? NSNumber)?.uint64Value
        )
    }

    /// Captures the current log end before an attempt starts.
    static func snapshotLog(path: String = logPath) -> LogCursor {
        guard let state = fileState(path) else {
            let exists = FileManager.default.fileExists(atPath: path)
            return LogCursor(
                offset: 0, device: nil, inode: nil,
                existed: exists, captured: !exists
            )
        }
        return LogCursor(
            offset: state.size,
            device: state.device,
            inode: state.inode,
            existed: true,
            captured: true
        )
    }

    /// Returns only an explicit `error:` line appended after the cursor.
    /// A rotated or truncated log is read from its beginning; historical
    /// lines, arbitrary non-error lines, and stale prior-shutdown errors are
    /// never surfaced as this attempt's failure.
    static func freshLogError(since cursor: LogCursor, path: String = logPath) -> String? {
        guard cursor.captured, let state = fileState(path) else { return nil }

        let sameFile = cursor.existed
            && cursor.device == state.device
            && cursor.inode == state.inode
        let start: UInt64
        if sameFile {
            // A truncated same-inode file restarted from zero.
            start = state.size < cursor.offset ? 0 : cursor.offset
        } else {
            // The log did not exist at snapshot time, or was rotated.
            start = 0
        }
        guard state.size > start,
              let handle = FileHandle(forReadingAtPath: path) else { return nil }
        defer { try? handle.close() }

        let available = state.size - start
        let maxBytes: UInt64 = 64 * 1024
        let readStart = available > maxBytes ? start + available - maxBytes : start
        let readCount = Int(min(available, maxBytes))
        do {
            try handle.seek(toOffset: readStart)
            guard let data = try handle.read(upToCount: readCount) else { return nil }
            let text = String(decoding: data, as: UTF8.self)
            return freshExplicitError(in: text)
        } catch {
            return nil
        }
    }

    /// Extracts the last explicit `error:` line, with no fallback to random
    /// trailing output (which used to show unrelated historical messages).
    static func freshExplicitError(in text: String) -> String? {
        var result: String?
        for rawLine in text.split(whereSeparator: \.isNewline) {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            guard line.hasPrefix("error:") else { continue }
            let message = line.dropFirst("error:".count)
                .trimmingCharacters(in: .whitespaces)
            if !message.isEmpty { result = message }
        }
        return result
    }

    /// Non-killing launchctl command: enable, then either kickstart a loaded
    /// (possibly KeepAlive-throttled/recovering) job without `-k`, or
    /// bootstrap an unloaded one. If launchd races with the unloaded check,
    /// a loaded job after a failed bootstrap is still success.
    static let privilegedShellCommand: String = {
        let target = "system/\(label)"
        return "launchctl enable \(target); "
            + "if launchctl print \(target) >/dev/null 2>&1; then "
            + "launchctl kickstart \(target) || launchctl print \(target) >/dev/null 2>&1; "
            + "else launchctl bootstrap system \(plistPath) || launchctl print \(target) >/dev/null 2>&1; fi"
    }()

    /// `NSAppleScript`'s `do shell script … with administrator privileges` is
    /// the native macOS admin prompt. The shell command never kills a
    /// recovering daemon; see `privilegedShellCommand`.
    private static func runPrivileged() throws {
        let escaped = privilegedShellCommand
            .replacingOccurrences(of: "\"", with: "\\\"")
        let source = "do shell script \"\(escaped)\" with administrator privileges"
        guard let appleScript = NSAppleScript(source: source) else {
            throw DaemonLauncherError.scriptFailed("Couldn't build the privileged start command.")
        }
        var errorInfo: NSDictionary?
        appleScript.executeAndReturnError(&errorInfo)
        guard let errorInfo else { return }
        let code = (errorInfo[NSAppleScript.errorNumber] as? Int) ?? 0
        if code == -128 {
            throw DaemonLauncherError.cancelled
        }
        let message = (errorInfo[NSAppleScript.errorMessage] as? String)
            ?? "Failed to start the daemon (AppleScript error \(code))."
        throw DaemonLauncherError.scriptFailed(message)
    }
}
#endif
