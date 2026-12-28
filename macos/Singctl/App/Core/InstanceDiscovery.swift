// InstanceDiscovery.swift
//
// Mirrors internal/control/instance.go: a running singctl daemon advertises
// itself in ~/.config/singctl/instance.json. Clients (this app included) read
// that file to find the control socket and Clash API address/secret. The file
// is re-read on every call because a daemon restart changes the socket path
// and Clash secret.

import Foundation

/// Mirrors control.Instance (internal/control/instance.go) — the JSON shape a
/// running singctl daemon writes to instance.json.
struct SingctlInstance: Codable, Equatable {
    var pid: Int
    var mode: String
    var logPath: String
    var controlSocket: String
    var clashAPIAddr: String
    var clashSecret: String
    var startedAt: String

    init(
        pid: Int,
        mode: String,
        logPath: String,
        controlSocket: String,
        clashAPIAddr: String,
        clashSecret: String,
        startedAt: String
    ) {
        self.pid = pid
        self.mode = mode
        self.logPath = logPath
        self.controlSocket = controlSocket
        self.clashAPIAddr = clashAPIAddr
        self.clashSecret = clashSecret
        self.startedAt = startedAt
    }

    private enum CodingKeys: String, CodingKey {
        case pid
        case mode
        case logPath = "log_path"
        case controlSocket = "control_socket"
        case clashAPIAddr = "clash_api_addr"
        case clashSecret = "clash_secret"
        case startedAt = "started_at"
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        pid = try container.decode(Int.self, forKey: .pid)
        mode = try container.decode(String.self, forKey: .mode)
        logPath = try container.decode(String.self, forKey: .logPath)
        controlSocket = try container.decode(String.self, forKey: .controlSocket)
        clashAPIAddr = try container.decodeIfPresent(String.self, forKey: .clashAPIAddr) ?? ""
        clashSecret = try container.decodeIfPresent(String.self, forKey: .clashSecret) ?? ""
        startedAt = try container.decode(String.self, forKey: .startedAt)
    }
}

/// Reads and interprets ~/.config/singctl/instance.json, mirroring
/// gui/bridge/daemon.go's Daemon.resolve()/socket(). Every method re-reads the
/// file from disk so a daemon restart (new socket, new Clash secret) is picked
/// up immediately without caching.
enum InstanceDiscovery {

    /// Resolves the current account home from the system account database
    /// without consulting the inherited HOME environment. Installer-launched
    /// apps can inherit a root or installer HOME; getpwuid_r(getuid()) is
    /// thread-safe and independent of that environment.
    private static func accountHome(for uid: uid_t) -> String? {
        var bufferSize = sysconf(_SC_GETPW_R_SIZE_MAX)
        if bufferSize <= 0 { bufferSize = 4096 }
        var buffer = [CChar](repeating: 0, count: Int(bufferSize))
        var pwd = passwd()
        var result: UnsafeMutablePointer<passwd>?
        let home: String? = buffer.withUnsafeMutableBufferPointer { buf -> String? in
            let rc = getpwuid_r(uid, &pwd, buf.baseAddress, buf.count, &result)
            guard rc == 0, result != nil, let dir = pwd.pw_dir else { return nil }
            let value = String(cString: dir)
            return value.isEmpty ? nil : value
        }
        return home
    }

    /// Chooses a non-empty non-root account home, falling back to the user
    /// home supplied by FileManager in production. Splitting this from the
    /// account lookup keeps resolution testable without live user state.
    static func resolveHome(accountHome: String?, fallbackHome: String) -> String {
        if let accountHome, !accountHome.isEmpty, accountHome != "/var/root" {
            return accountHome
        }
        if !fallbackHome.isEmpty, fallbackHome != "/var/root" {
            return fallbackHome
        }
        return FileManager.default.homeDirectoryForCurrentUser.path
    }

    static func configDir(accountHome: String?, fallbackHome: String) -> String {
        let home = resolveHome(accountHome: accountHome, fallbackHome: fallbackHome)
        return (home as NSString).appendingPathComponent(".config/singctl")
    }

    /// ~/.config/singctl — the daemon's config dir. Matches configDir() in
    /// gui/bridge/daemon.go exactly (HOME-relative, no XDG_CONFIG_HOME override,
    /// since the daemon itself pins HOME for the LaunchDaemon). The GUI resolves
    /// this from the current account and ignores any installer-inherited HOME.
    static let configDir: String = configDir(
        accountHome: accountHome(for: getuid()),
        fallbackHome: FileManager.default.homeDirectoryForCurrentUser.path
    )

    private static var instancePath: String {
        (configDir as NSString).appendingPathComponent("instance.json")
    }

    /// Reads instance.json fresh from disk. Returns nil if absent/unparseable.
    static func readInstance() -> SingctlInstance? {
        guard let data = FileManager.default.contents(atPath: instancePath) else {
            return nil
        }
        return try? JSONDecoder().decode(SingctlInstance.self, from: data)
    }

    /// Probes whether `pid` is a live process, mirroring control.IsAlive: a
    /// signal-0 probe where EPERM (process alive but owned by another user —
    /// the common case for a root LaunchDaemon probed by the per-user app)
    /// still counts as alive; only ESRCH means truly gone.
    static func isAlive(_ pid: Int) -> Bool {
        guard pid > 0 else { return false }
        if kill(pid_t(pid), 0) == 0 {
            return true
        }
        return errno == EPERM
    }

    /// Re-reads instance.json and verifies the advertised PID is still alive.
    /// Returns nil when there is no live daemon (mirrors Daemon.resolve()).
    static func liveInstance() -> SingctlInstance? {
        guard let inst = readInstance(), inst.pid != 0, isAlive(inst.pid) else {
            return nil
        }
        return inst
    }

    /// Convenience bundle of everything a client needs to talk to the daemon
    /// right now: control-socket path plus Clash API address/secret. Returns
    /// nil when no live daemon is found. Always re-resolves from disk.
    struct Endpoint {
        let controlSocket: String
        let clashAPIAddr: String
        let clashSecret: String
        let pid: Int
        let mode: String
        let startedAt: String

        var clashEnabled: Bool { !clashAPIAddr.isEmpty }

        /// Identifies the advertised daemon instance independently of the
        /// socket details. A reinstall can replace the socket while the old
        /// PID is still observable during launchd hand-off, so PID alone is
        /// not a sufficient cache key.
        func isSameDaemon(as other: Endpoint) -> Bool {
            pid == other.pid && startedAt == other.startedAt
        }
    }

    static func currentEndpoint() -> Endpoint? {
        guard let inst = liveInstance(), !inst.controlSocket.isEmpty else {
            return nil
        }
        return Endpoint(
            controlSocket: inst.controlSocket,
            clashAPIAddr: inst.clashAPIAddr,
            clashSecret: inst.clashSecret,
            pid: inst.pid,
            mode: inst.mode,
            startedAt: inst.startedAt
        )
    }
}
