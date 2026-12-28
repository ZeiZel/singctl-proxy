// Hermetic transport fixture for ControlClient endpoint/lifecycle behavior.
// Compile this file with -D CONTROL_CLIENT_FIXTURE alongside Models.swift,
// InstanceDiscovery.swift, and ControlClient.swift. It never opens a socket.
#if CONTROL_CLIENT_FIXTURE
import Foundation

@main
struct ControlClientFixture {
    static func main() async throws {
        let a = InstanceDiscovery.Endpoint(controlSocket: "/tmp/a", clashAPIAddr: "",
            clashSecret: "", pid: 7, mode: "off", startedAt: "a")
        let b = InstanceDiscovery.Endpoint(controlSocket: "/tmp/b", clashAPIAddr: "",
            clashSecret: "", pid: 7, mode: "off", startedAt: "b")
        let status = #"{"pid":7,"mode":"off","started_at":"b"}"#
        var endpoints: [InstanceDiscovery.Endpoint?] = [a, b]
        var calls = 0
        let client = ControlClient(endpointProvider: {
            defer { if !endpoints.isEmpty { endpoints.removeFirst() } }
            return endpoints.isEmpty ? b : endpoints[0]
        }, transportOverride: { endpoint, verb, _ in
            calls += 1
            if calls == 1 { throw ControlClientError.connectFailed("rotated") }
            precondition(endpoint.controlSocket == "/tmp/b" && verb == "STATUS")
            return status
        })
        let fetched = try await client.status()
        precondition(fetched.pid == 7)
        precondition(calls == 2)

        var available = false
        let reconnect = ControlClient(endpointProvider: {
            defer { available = true }
            return available ? b : nil
        }, transportOverride: { _, verb, _ in
            precondition(verb == "STATUS")
            return status
        })
        do { _ = try await reconnect.status(); preconditionFailure("offline status unexpectedly succeeded") }
        catch { }
        let recovered = try await reconnect.status()
        precondition(recovered.pid == 7)

        var mutationCalls = 0
        var mutationEndpointCalls = 0
        let mutation = ControlClient(endpointProvider: {
            mutationEndpointCalls += 1
            return mutationEndpointCalls == 1 ? a : b
        }, transportOverride: { _, _, _ in
            mutationCalls += 1
            throw ControlClientError.connectFailed("lost reply")
        })
        do { try await mutation.setMode("proxy"); preconditionFailure("mutation unexpectedly succeeded") }
        catch { }
        precondition(mutationCalls == 1 && mutationEndpointCalls == 1)
        // A live reused PID or a successful reply from a different daemon
        // must not complete the launcher's readiness poll.
        for (reply, expected) in [
            (#"{"pid":7,"mode":"off","started_at":"b"}"#, true),
            (#"{"pid":7,"mode":"off","started_at":"old"}"#, false),
            (#"{"pid":8,"mode":"off","started_at":"b"}"#, false)
        ] {
            let probe = ControlClient(endpointProvider: { b }, transportOverride: { _, _, _ in reply })
            let ready = await DaemonLauncher.isReady(b, client: probe)
            precondition(ready == expected)
        }
        let refused = ControlClient(endpointProvider: { b }, transportOverride: { _, _, _ in
            throw ControlClientError.connectFailed("fixture refusal")
        })
        let ready = await DaemonLauncher.isReady(b, client: refused)
        precondition(!ready)

        try testFreshLogErrors()
        await testTimeoutUsesFreshLogOnly(endpoint: b)
        await testSlowStartWaitsPastOldTimeout(endpoint: b)
        await testHealthyStartSkipsPrivileged(endpoint: b)
        await testConcurrentStartIsSingleFlight(endpoint: b)
        await testCancelledStartKeepsError(endpoint: b)
        testPrivilegedCommandIsNonKilling()

        let pausedStatus = try JSONDecoder().decode(SysProxyStatus.self, from: Data(
            #"{"mode":"off","saved_mode":"exclude","service":"Wi-Fi","pac_server_up":false,"domain_count":0}"#.utf8))
        precondition(pausedStatus.mode == "off" && pausedStatus.savedMode == "exclude")
        precondition(pausedStatus.desiredMode == "exclude" && pausedStatus.isDeferredActivation)
        precondition(pausedStatus.pacURL.isEmpty && !pausedStatus.pacServerUp)

        let legacyStatus = try JSONDecoder().decode(SysProxyStatus.self, from: Data(
            #"{"mode":"include","service":"Wi-Fi","pac_server_up":true,"pac_url":"http://127.0.0.1:49152/proxy.pac","domain_count":2}"#.utf8))
        precondition(legacyStatus.mode == "include" && legacyStatus.savedMode == "include")
        precondition(legacyStatus.desiredMode == "include" && !legacyStatus.isDeferredActivation)

        let routing = try JSONDecoder().decode(RoutingStatus.self, from: Data(
            #"{"active":true,"name":"RoscomVPN","source_kind":"preset","source":"https://example.test/DEFAULT.JSON","snapshot_id":"snap-20261228t120000z-abcdef","added_at":"2026-12-28T12:00:00Z","last_attempt":"2026-12-28T12:00:00Z","last_success":"2026-12-28T12:00:00Z","last_error":"","next_refresh":"2026-12-29T12:00:00Z","fresh":true,"domain_strategy":"IPIfNonMatch","route_order":"block-proxy-direct","default_outbound":"proxy","summary":{"geosite_groups":20,"geoip_groups":2,"rule_sets":22,"dns_hosts":2,"pac_overrides":2029}}"#.utf8))
        precondition(routing.active && routing.fresh && routing.name == "RoscomVPN")
        precondition(routing.summary.ruleSets == 22 && routing.summary.pacOverrides == 2029 && routing.summary.dnsHosts == 2)
        precondition(routing.lastSuccess != nil && routing.nextRefresh != nil)
        let inactiveRouting = try JSONDecoder().decode(RoutingStatus.self, from: Data(
            #"{"active":false,"fresh":false,"summary":{}}"#.utf8))
        precondition(!inactiveRouting.active && !inactiveRouting.fresh && inactiveRouting.summary == .empty)

        testInstanceDiscoveryResolution()

        print("ControlClient fixture passed")
    }

    // MARK: - Daemon start regressions (fixture-only, no real launchd/admin)

    final class FixtureClock: @unchecked Sendable {
        private let lock = NSLock()
        private var current = ContinuousClock.now
        private var sleepCount = 0

        var now: ContinuousClock.Instant {
            lock.lock(); defer { lock.unlock() }
            return current
        }

        var sleeps: Int {
            lock.lock(); defer { lock.unlock() }
            return sleepCount
        }

        func sleep(_ duration: Duration) async throws {
            advance(by: duration)
        }

        private func advance(by duration: Duration) {
            lock.lock(); defer { lock.unlock() }
            current = current.advanced(by: duration)
            sleepCount += 1
        }
    }

    final class FixtureState: @unchecked Sendable {
        private let lock = NSLock()
        private var privilegedCalls = 0
        private var ready = false

        var privilegedCount: Int {
            lock.lock(); defer { lock.unlock() }
            return privilegedCalls
        }

        var isReady: Bool {
            lock.lock(); defer { lock.unlock() }
            return ready
        }

        func notePrivileged() {
            lock.lock(); defer { lock.unlock() }
            privilegedCalls += 1
        }

        func setReady() {
            lock.lock(); defer { lock.unlock() }
            ready = true
        }
    }

    static func appendLog(_ text: String, to path: String) {
        guard let handle = FileHandle(forWritingAtPath: path) else { return }
        defer { try? handle.close() }
        _ = try? handle.seekToEnd()
        try? handle.write(contentsOf: Data(text.utf8))
    }

    static func makeDependencies(
        endpoint: InstanceDiscovery.Endpoint?,
        readiness: @escaping (InstanceDiscovery.Endpoint) async -> Bool,
        runPrivileged: @escaping () async throws -> Void,
        snapshotLog: @escaping () -> DaemonLauncher.LogCursor = {
            DaemonLauncher.snapshotLog(path: "/nonexistent/fixture/singctl.log")
        },
        freshLogError: @escaping (DaemonLauncher.LogCursor) -> String? = { _ in nil },
        sleep: @escaping (Duration) async throws -> Void = { try await Task.sleep(for: $0) },
        now: @escaping () -> ContinuousClock.Instant = { ContinuousClock.now },
        timeout: Duration = .seconds(1),
        pollInterval: Duration = .milliseconds(5)
    ) -> DaemonLauncher.Dependencies {
        DaemonLauncher.Dependencies(
            isInstalled: { true },
            discoverEndpoint: { endpoint },
            readiness: readiness,
            runPrivileged: runPrivileged,
            snapshotLog: snapshotLog,
            freshLogError: freshLogError,
            sleep: sleep,
            now: now,
            timeout: timeout,
            pollInterval: pollInterval
        )
    }

    static func testFreshLogErrors() throws {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("singctl-log-fixture-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let log = dir.appendingPathComponent("singctl.log").path

        // Stale prior-shutdown error is outside the snapshot cursor.
        try "error: sysproxy: restore settings on Wi-Fi failed (2002)\n"
            .write(toFile: log, atomically: true, encoding: .utf8)
        let cursor = DaemonLauncher.snapshotLog(path: log)
        precondition(DaemonLauncher.freshLogError(since: cursor, path: log) == nil)

        // Fresh non-error/random lines never become an error message.
        appendLog("info: unrelated line\n", to: log)
        precondition(DaemonLauncher.freshLogError(since: cursor, path: log) == nil)
        appendLog("random trailing line\n", to: log)
        precondition(DaemonLauncher.freshLogError(since: cursor, path: log) == nil)

        // Only an explicit fresh error is returned, even with random tail.
        appendLog("error: fresh startup failure\nrandom tail\n", to: log)
        precondition(DaemonLauncher.freshLogError(since: cursor, path: log) == "fresh startup failure")

        // Rotation: read the new file from zero, never the old stale error.
        try FileManager.default.moveItem(atPath: log, toPath: log + ".1")
        try "info: rotated new file\n".write(toFile: log, atomically: true, encoding: .utf8)
        precondition(DaemonLauncher.freshLogError(since: cursor, path: log) == nil)
        try "error: rotated fresh failure\n".write(toFile: log, atomically: true, encoding: .utf8)
        precondition(DaemonLauncher.freshLogError(since: cursor, path: log) == "rotated fresh failure")

        // Truncation of the same inode also restarts reading from zero.
        let truncated = dir.appendingPathComponent("truncated.log").path
        try "error: old stale error\nfiller line\n".write(toFile: truncated, atomically: true, encoding: .utf8)
        let truncatedCursor = DaemonLauncher.snapshotLog(path: truncated)
        let handle = try FileHandle(forWritingTo: URL(fileURLWithPath: truncated))
        try handle.truncate(atOffset: 0)
        try handle.write(contentsOf: Data("error: after truncate\n".utf8))
        try handle.close()
        precondition(
            DaemonLauncher.freshLogError(since: truncatedCursor, path: truncated) == "after truncate"
        )
    }

    static func testTimeoutUsesFreshLogOnly(endpoint: InstanceDiscovery.Endpoint) async {
        let dir = FileManager.default.temporaryDirectory
            .appendingPathComponent("singctl-timeout-fixture-\(UUID().uuidString)")
        try! FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let log = dir.appendingPathComponent("singctl.log").path
        try! "error: sysproxy: restore settings on Wi-Fi failed (2002)\n"
            .write(toFile: log, atomically: true, encoding: .utf8)

        let staleClock = FixtureClock()
        let staleState = FixtureState()
        let staleDeps = makeDependencies(
            endpoint: endpoint,
            readiness: { _ in false },
            runPrivileged: {
                staleState.notePrivileged()
                appendLog("info: daemon still recovering\n", to: log)
            },
            snapshotLog: { DaemonLauncher.snapshotLog(path: log) },
            freshLogError: { DaemonLauncher.freshLogError(since: $0, path: log) },
            sleep: { try await staleClock.sleep($0) },
            now: { staleClock.now },
            timeout: .milliseconds(30),
            pollInterval: .milliseconds(10)
        )
        do {
            try await DaemonLauncher.start(dependencies: staleDeps)
            preconditionFailure("timeout unexpectedly succeeded")
        } catch let DaemonLauncherError.didNotStart(line) {
            precondition(line == nil, "Stale/random log line leaked: \(line ?? "")")
        } catch {
            preconditionFailure("unexpected timeout error: \(error)")
        }
        precondition(staleState.privilegedCount == 1)
        let timeoutMessage = DaemonLauncherError.didNotStart(nil).localizedDescription
        precondition(!timeoutMessage.contains("sysproxy") && !timeoutMessage.contains("2002"))

        // Same stale history, but a fresh explicit error during the attempt.
        let freshClock = FixtureClock()
        let freshState = FixtureState()
        let freshDeps = makeDependencies(
            endpoint: endpoint,
            readiness: { _ in false },
            runPrivileged: {
                freshState.notePrivileged()
                appendLog("error: fresh daemon bind failed\n", to: log)
            },
            snapshotLog: { DaemonLauncher.snapshotLog(path: log) },
            freshLogError: { DaemonLauncher.freshLogError(since: $0, path: log) },
            sleep: { try await freshClock.sleep($0) },
            now: { freshClock.now },
            timeout: .milliseconds(30),
            pollInterval: .milliseconds(10)
        )
        do {
            try await DaemonLauncher.start(dependencies: freshDeps)
            preconditionFailure("fresh-error timeout unexpectedly succeeded")
        } catch let DaemonLauncherError.didNotStart(line) {
            precondition(line == "fresh daemon bind failed", "Unexpected fresh log line: \(line ?? "")")
        } catch {
            preconditionFailure("unexpected fresh timeout error: \(error)")
        }
        precondition(freshState.privilegedCount == 1)
    }

    static func testSlowStartWaitsPastOldTimeout(endpoint: InstanceDiscovery.Endpoint) async {
        precondition(DaemonLauncher.startupTimeout > .seconds(25))
        precondition(DaemonLauncher.startupTimeout <= .seconds(60))
        let clock = FixtureClock()
        let started = clock.now
        let state = FixtureState()
        let deps = makeDependencies(
            endpoint: endpoint,
            readiness: { _ in clock.now - started >= .seconds(12) },
            runPrivileged: { state.notePrivileged() },
            sleep: { try await clock.sleep($0) },
            now: { clock.now },
            timeout: DaemonLauncher.startupTimeout,
            pollInterval: .milliseconds(250)
        )
        try! await DaemonLauncher.start(dependencies: deps)
        precondition(state.privilegedCount == 1)
        precondition(clock.sleeps >= 48, "Stopped waiting before the 12s recovery window")
        precondition(clock.sleeps <= 120, "Wait exceeded the bounded 30s window")
    }

    static func testHealthyStartSkipsPrivileged(endpoint: InstanceDiscovery.Endpoint) async {
        let deps = makeDependencies(
            endpoint: endpoint,
            readiness: { _ in true },
            runPrivileged: { preconditionFailure("healthy daemon must not be restarted") },
            snapshotLog: { preconditionFailure("healthy start must not begin an attempt") }
        )
        try! await DaemonLauncher.start(dependencies: deps)
    }

    static func testConcurrentStartIsSingleFlight(endpoint: InstanceDiscovery.Endpoint) async {
        let state = FixtureState()
        let deps = makeDependencies(
            endpoint: endpoint,
            readiness: { _ in state.isReady },
            runPrivileged: {
                state.notePrivileged()
                try await Task.sleep(for: .milliseconds(150))
                state.setReady()
            },
            timeout: .seconds(2),
            pollInterval: .milliseconds(10)
        )
        let first = Task { try await DaemonLauncher.start(dependencies: deps) }
        try? await Task.sleep(for: .milliseconds(30))
        let second = Task { try await DaemonLauncher.start(dependencies: deps) }
        try! await first.value
        try! await second.value
        precondition(state.privilegedCount == 1, "Concurrent starts launched twice")
    }

    static func testCancelledStartKeepsError(endpoint: InstanceDiscovery.Endpoint) async {
        let deps = makeDependencies(
            endpoint: endpoint,
            readiness: { _ in false },
            runPrivileged: { throw DaemonLauncherError.cancelled }
        )
        do {
            try await DaemonLauncher.start(dependencies: deps)
            preconditionFailure("cancelled start unexpectedly succeeded")
        } catch DaemonLauncherError.cancelled {
            // Expected: UI suppresses this and does not show an error banner.
        } catch {
            preconditionFailure("unexpected cancelled error: \(error)")
        }
    }

    static func testInstanceDiscoveryResolution() {
        // Fake account/installer homes only: never inspect the live account DB.
        precondition(
            InstanceDiscovery.configDir(
                accountHome: "/Users/fixture-login",
                fallbackHome: "/var/root"
            ) == "/Users/fixture-login/.config/singctl"
        )
        precondition(
            InstanceDiscovery.configDir(
                accountHome: "/Users/fixture-login",
                fallbackHome: "/Users/fixture-installer"
            ) == "/Users/fixture-login/.config/singctl"
        )
        precondition(
            InstanceDiscovery.resolveHome(
                accountHome: "",
                fallbackHome: "/Users/fixture-fallback"
            ) == "/Users/fixture-fallback"
        )
        precondition(
            InstanceDiscovery.resolveHome(
                accountHome: "/var/root",
                fallbackHome: "/Users/fixture-fallback"
            ) == "/Users/fixture-fallback"
        )

        let payload = #"{"pid":7,"mode":"off","log_path":"/tmp/singctl.log","control_socket":"/tmp/control.sock","started_at":"fixture-start"}"#
        let omitted = try! JSONDecoder().decode(SingctlInstance.self, from: Data(payload.utf8))
        precondition(omitted.clashAPIAddr.isEmpty && omitted.clashSecret.isEmpty)
        precondition(omitted.pid == 7 && omitted.controlSocket == "/tmp/control.sock")
        precondition(omitted.startedAt == "fixture-start")
        let memberwise = SingctlInstance(
            pid: 7, mode: "off", logPath: "/tmp/singctl.log",
            controlSocket: "/tmp/control.sock", clashAPIAddr: "", clashSecret: "",
            startedAt: "fixture-start"
        )
        precondition(memberwise == omitted)

        for key in ["pid", "control_socket", "started_at"] {
            let fields = [
                "pid": "7",
                "mode": "\"off\"",
                "log_path": "\"/tmp/singctl.log\"",
                "control_socket": "\"/tmp/control.sock\"",
                "started_at": "\"fixture-start\""
            ].filter { $0.key != key }.map { "\"\($0.key)\":\($0.value)" }.joined(separator: ",")
            let invalid = Data("{\(fields)}".utf8)
            precondition((try? JSONDecoder().decode(SingctlInstance.self, from: invalid)) == nil)
        }
    }

    static func testPrivilegedCommandIsNonKilling() {
        let command = DaemonLauncher.privilegedShellCommand
        precondition(!command.contains("kickstart -k"))
        precondition(command.contains("launchctl kickstart system/com.singctl.proxy"))
        precondition(command.contains("launchctl bootstrap system \(DaemonLauncher.plistPath)"))
        precondition(command.contains("launchctl print system/com.singctl.proxy"))
    }
}
#endif
