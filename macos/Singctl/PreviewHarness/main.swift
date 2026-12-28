// Deterministic, standalone renderer for README and visual-QA captures.
// It is a command-line target, not a launch mode of Singctl.app. The target
// compiles the real App sources with SCREENSHOT_HARNESS, which excludes the
// shipping @main entry point. Nothing here instantiates DaemonBackend, opens a
// control socket, reads logs/files/app bundles, touches proxy settings, starts
// the installed service, or enumerates real applications.

import AppKit
import QuartzCore
import SwiftUI

@main
struct SingctlPreviewMain {
    static func main() {
        if CommandLine.arguments.contains("--mode-switch-checks") {
            runModeSwitchChecks()
            return
        }
        if CommandLine.arguments.contains("--energy-checks") {
            runEnergyChecks()
            return
        }
        if CommandLine.arguments.contains("--theme-checks") {
            runThemeChecks()
            return
        }
        if CommandLine.arguments.contains("--screen-checks") {
            runScreenChecks()
            return
        }
        if CommandLine.arguments.contains("--proxies-checks") {
            runProxyChecks()
            return
        }
        if CommandLine.arguments.contains("--tray-checks") {
            runTrayChecks()
            return
        }
        if CommandLine.arguments.contains("--update-checks") {
            runUpdateChecks()
            return
        }
        let options = CaptureOptions(arguments: Array(CommandLine.arguments.dropFirst()))
        let controlState = PreviewControlState()
        let control = ControlClient(
            endpointProvider: { Self.fixtureEndpoint },
            transportOverride: { _, verb, _ in
                controlState.mark(verb)
                return Self.fixtureReply(for: verb)
            }
        )
        InstalledApps.harnessApps = [
            InstalledApp(name: "Safari", bundleID: "com.apple.Safari", path: "/Applications/Safari.app"),
            InstalledApp(name: "Mail", bundleID: "com.apple.mail", path: "/Applications/Mail.app"),
            InstalledApp(name: "Terminal", bundleID: "com.apple.Terminal", path: "/Applications/Terminal.app"),
            InstalledApp(name: "Notes", bundleID: "com.apple.Notes", path: "/Applications/Notes.app"),
        ]
        MainActor.assumeIsolated {
            SystemExtensionActivator.shared.setStatusForHarness(.needsUserApproval)
        }
        let backend = DemoBackend(appsReady: {
            controlState.hasAll(["APP-LIST", "APP-LIST-ROUTED", "APP-LIST-PROXIED"])
        })
        let store = LiveStore.previewSnapshot(
            backend: backend,
            status: DemoBackend.status,
            trafficSamples: DemoBackend.trafficSamples,
            totalUp: 4_821_540_864,
            totalDown: 18_704_842_752,
            connections: DemoBackend.connections.connRows,
            latency: DemoBackend.latency
        )

        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)

        // Deterministic updater coordinator backed by the in-memory fixture
        // service. It never touches the control socket or UserDefaults: the
        // popup and the post-update modal are forced open by the capture
        // options so `--update offer|postinstall` render on demand.
        let updateService = FixtureUpdateService(preset: options.updatePreset)
        let updateController = UpdateController(
            service: updateService,
            defaults: UpdateController.fixtureDefaults(),
            currentVersion: { updateService.currentVersion }
        )
        updateController.setStatusForHarness(updateService.presetStatus)
        updateController.autoSettings = updateService.presetStatus.auto
        switch options.updateScreen {
        case .offer:
            updateController.showPopup = true
        case .postinstall:
            updateController.whatsNew = updateService.previewWhatsNew
        case .none where options.updateArgPresent:
            // Progress and failure captures render the real popup in that
            // stage; settings/scheduled keep the popup hidden so the Settings
            // card is the subject.
            switch options.updatePreset {
            case .downloading, .failed:
                updateController.showPopup = true
            default:
                updateController.showPopup = false
            }
        case .none:
            updateController.showPopup = false
        }
        // Settings captures promote the update card to the top and keep the
        // surface popup-free so the real UpdateSettingsSection is the subject.
        SettingsScreen.previewShowUpdatesFirst = options.showsUpdateSettings

        let content: AnyView
        if options.isTray {
            content = AnyView(
                TrayPreviewPresentation {
                    MenuBarContentView()
                        .environmentObject(store)
                        .environment(\.backend, backend)
                        .appTheme()
                        .environment(\.controlActiveState, .key)
                }
                .preferredColorScheme(options.colorScheme)
            )
        } else {
            content = AnyView(
                PreviewPresentation {
                    RootView(initialSection: options.section)
                        .environmentObject(store)
                        .environment(\.backend, backend)
                        .environment(\.controlClient, control)
                        .environment(\.updateController, updateController)
                        .appTheme()
                        .environment(\.controlActiveState, .key)
                }
                .preferredColorScheme(options.colorScheme)
            )
        }

        let hosting = NSHostingView(rootView: content)
        let window = PreviewWindow(
            contentRect: NSRect(origin: .zero, size: options.canvasSize),
            styleMask: [.borderless], backing: .buffered, defer: false
        )
        window.appearance = NSAppearance(named: options.colorScheme == .dark ? .darkAqua : .aqua)
        window.isReleasedWhenClosed = false
        window.contentView = hosting
        window.makeKeyAndOrderFront(nil)
        app.activate(ignoringOtherApps: true)
        window.layoutIfNeeded()
        hosting.wantsLayer = true
        hosting.layer?.contentsScale = 2
        hosting.layoutSubtreeIfNeeded()

        // Wait for the selected screen's normal, read-only loading tasks to
        // consume their fixed fixture values, then let SwiftUI publish them.
        let deadline = Date(timeIntervalSinceNow: 2)
        while !backend.isReady(for: options.section), Date() < deadline {
            RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.01))
        }
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.08))
        window.displayIfNeeded()
        CATransaction.flush()
        RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.03))
        window.displayIfNeeded()
        CATransaction.flush()
        hosting.layoutSubtreeIfNeeded()

        do {
            try FileManager.default.createDirectory(
                at: options.output.deletingLastPathComponent(),
                withIntermediateDirectories: true
            )
            try WindowCapture.png(window: window, output: options.output)
            print(options.output.path)
        } catch {
            fputs("SingctlPreview: \(error.localizedDescription)\n", stderr)
            exit(1)
        }
    }

    private static var fixtureEndpoint: InstanceDiscovery.Endpoint {
        InstanceDiscovery.Endpoint(
            controlSocket: "/tmp/singctl-preview-fixture.sock",
            clashAPIAddr: "", clashSecret: "", pid: 0,
            mode: "off", startedAt: "preview"
        )
    }

    private static func fixtureReply(for verb: String) -> String {
        switch verb {
        case "APP-LIST":
            return #"[{"name":"Safari","bundleID":"com.apple.Safari","running":true,"pids":[501]},{"name":"Mail","bundleID":"com.apple.mail","running":true,"pids":[612]}]"#
        case "APP-LIST-ROUTED":
            return #"["com.apple.Safari"]"#
        case "APP-LIST-PROXIED":
            return #"[{"bundleID":"com.apple.Safari","name":"Safari","enabled":true,"running":true},{"bundleID":"com.apple.mail","name":"Mail","enabled":true,"running":true}]"#
        case "PROC-LAUNCH", "APP-LAUNCH":
            return "4321"
        default:
            return "OK"
        }
    }

    /// Exercise the first Dashboard action in a real hosting view on the
    /// main run loop. All mode requests stay in this process.
    @MainActor
    private static func runModeSwitchChecks() {
        // A re-entrant layout can trap the main thread inside AppKit, even
        // preventing a test timeout on the main run loop from firing.
        DispatchQueue.global().asyncAfter(deadline: .now() + 10) {
            fputs("Dashboard mode switch checks stalled\n", stderr)
            exit(1)
        }
        let backend = DemoBackend()
        backend.currentStatus.mode = "off"
        var modeRequests: [String] = []
        var pendingMode: CheckedContinuation<Void, Error>?
        backend.onSetMode = { mode in
            modeRequests.append(mode)
            try await withCheckedThrowingContinuation { pendingMode = $0 }
        }
        let store = LiveStore(backend: backend, consoleProvider: { _ in [] })
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        let hosting = NSHostingView(rootView: RootView(initialSection: .dashboard)
            .environmentObject(store)
            .environment(\.backend, backend))
        let window = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1000, height: 800),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentView = hosting
        window.layoutIfNeeded()

        func modeControl(in view: NSView) -> NSSegmentedControl? {
            if let picker = view as? NSSegmentedControl,
               picker.segmentCount == 3, picker.label(forSegment: 1) == "Proxy" { return picker }
            return view.subviews.lazy.compactMap { modeControl(in: $0) }.first
        }
        func waitUntil(_ condition: () -> Bool) {
            let deadline = Date(timeIntervalSinceNow: 4)
            while !condition() && Date() < deadline {
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01))
                window.layoutIfNeeded()
            }
            precondition(condition(), "Timed out waiting for Dashboard")
        }

        Task { await store.pollOnceForHarness() }
        waitUntil { store.daemonRunning && store.status.mode == "off" && modeControl(in: hosting) != nil }
        let picker = modeControl(in: hosting)!
        precondition(picker.selectedSegment == 0 && window.makeFirstResponder(picker))
        func choose(_ index: Int) {
            picker.selectedSegment = index
            precondition(picker.sendAction(picker.action, to: picker.target))
        }
        choose(1)
        waitUntil { pendingMode != nil && store.status.mode == "proxy" && !picker.isEnabled(forSegment: 0) }
        precondition(picker.isEnabled, "Disabling the focused picker enters AppKit focus traversal")
        precondition(picker.isEnabled(forSegment: 1) && !picker.isEnabled(forSegment: 2))
        // While awaiting confirmation the derived presentation must say
        // switching, not assert the optimistic target as active.
        precondition(store.hasPendingModeChange)
        precondition(store.modePresentation == .switching(target: "proxy"))
        precondition(store.modePresentation.title == "Switching to Proxy…")
        precondition(!store.modePresentation.isAssertingActiveRouting)
        precondition(store.telemetryIsStale)
        choose(0) // Simulate a second action while the mode request is suspended.
        pendingMode!.resume()
        pendingMode = nil
        waitUntil { backend.currentStatus.mode == "proxy" && picker.selectedSegment == 1 && picker.isEnabled(forSegment: 0) }
        precondition(modeRequests == ["proxy"])
        precondition(!store.hasPendingModeChange)
        precondition(store.modePresentation == .active(mode: "proxy"))
        precondition(!store.telemetryIsStale)

        choose(0)
        waitUntil { pendingMode != nil && store.status.mode == "off" }
        let statusCallsBeforeStaleRefresh = backend.statusCalls
        backend.currentStatus.ciscoActive = true
        store.refreshAfterMutation()
        waitUntil {
            backend.statusCalls > statusCallsBeforeStaleRefresh
                && store.status.ciscoActive
                && store.status.mode == "off"
        }
        pendingMode!.resume(throwing: CocoaError(.userCancelled))
        pendingMode = nil
        waitUntil { store.status.mode == "proxy" && store.status.ciscoActive && picker.selectedSegment == 1 }
        precondition(modeRequests == ["proxy", "off"])
        backend.currentStatus.mode = "off"
        store.resetDueTimesForHarness()
        Task { await store.pollOnceForHarness() }
        waitUntil { store.status.mode == "off" && picker.selectedSegment == 0 }

        let unchanged = Binding(get: { "off" }, set: { _ in })
        let rejected = SegmentedControl(options: [.init("off", "Off"), .init("vpn", "VPN")], selection: unchanged)
        let native = NSSegmentedControl(labels: ["Off", "VPN"], trackingMode: .selectOne, target: nil, action: nil)
        native.selectedSegment = 1
        rejected.makeCoordinator().choose(native)
        precondition(native.selectedSegment == 0)

        // Offline after last active: LiveStore keeps the last snapshot's mode
        // internally, but the derived presentation must be unavailable and
        // telemetry must be marked stale.
        backend.currentStatus.mode = "vpn"
        store.resetDueTimesForHarness()
        Task { await store.pollOnceForHarness() }
        waitUntil {
            backend.currentStatus.mode == "vpn"
                && store.daemonRunning
                && store.modePresentation == .active(mode: "vpn")
        }
        precondition(store.modePresentation.isAssertingActiveRouting)
        backend.failStatus = true
        Task { await store.pollOnceForHarness() }
        waitUntil { !store.daemonRunning }
        precondition(store.status.mode == "vpn", "Store keeps the last STATUS snapshot while offline")
        precondition(store.modePresentation == .offline)
        precondition(store.modePresentation.title == "Unavailable")
        precondition(!store.modePresentation.title.contains("VPN active"))
        precondition(!store.modePresentation.isAssertingActiveRouting)
        precondition(store.telemetryIsStale)
        precondition(store.modePresentation.scope.contains("not confirmed"))

        // Acknowledgement must publish the derived change (switching -> active),
        // and rollback must restore the previous confirmed mode.
        let ackStore = LiveStore.previewSnapshot(
            backend: DemoBackend(),
            status: DaemonStatus(
                pid: 1, mode: "proxy", startedAt: "2026-12-21T10:00:00Z",
                ciscoActive: false, proxyBypass: false, physIface: "en0",
                netextSupported: true, netextAvailable: false
            ),
            trafficSamples: [], totalUp: 0, totalDown: 0, connections: [], latency: .empty
        )
        precondition(ackStore.modePresentation == .active(mode: "proxy"))
        var ackNotifications = 0
        let ackCancellable = ackStore.objectWillChange.sink { ackNotifications += 1 }
        let change = ackStore.optimisticallySetMode("vpn")
        precondition(ackNotifications > 0)
        precondition(ackStore.modePresentation == .switching(target: "vpn"))
        precondition(ackStore.modePresentation.title == "Switching to VPN…")
        precondition(!ackStore.modePresentation.isAssertingActiveRouting)
        let beforeAck = ackNotifications
        ackStore.confirmOptimisticStatus(change)
        precondition(ackNotifications > beforeAck, "Acknowledgement must publish the derived presentation change")
        precondition(!ackStore.hasPendingModeChange)
        precondition(ackStore.modePresentation == .active(mode: "vpn"))
        precondition(ackStore.modePresentation.isAssertingActiveRouting)
        let rollback = ackStore.optimisticallySetMode("off")
        precondition(ackStore.modePresentation == .switching(target: "off"))
        precondition(ackStore.modePresentation.title == "Switching to Off…")
        ackStore.restoreOptimisticStatus(rollback)
        precondition(ackStore.modePresentation == .active(mode: "vpn"))
        _ = ackCancellable

        // Safety states: stopping/protecting/lost must never present as active
        // VPN, and warnings/protection flags from STATUS must round-trip.
        for mode in ["stopping", "protecting", "vpn-lost"] {
            let status = DaemonStatus(
                pid: 2, mode: mode, startedAt: "2026-12-21T10:00:00Z",
                ciscoActive: false, proxyBypass: false, physIface: "en0",
                netextSupported: true, netextAvailable: false,
                warning: "VPN tunnel lost", protectionActive: mode == "protecting",
                vpnFailClosed: true
            )
            let safetyStore = LiveStore.previewSnapshot(
                backend: DemoBackend(), status: status,
                trafficSamples: [], totalUp: 0, totalDown: 0,
                connections: [], latency: .empty
            )
            precondition(safetyStore.status.warning == "VPN tunnel lost")
            precondition(safetyStore.status.protectionActive == (mode == "protecting"))
            precondition(safetyStore.status.vpnFailClosed)
            precondition(!safetyStore.modePresentation.isAssertingActiveRouting)
            precondition(safetyStore.telemetryIsStale)
            precondition(safetyStore.modePresentation != .active(mode: "vpn"))
            precondition(safetyStore.modePresentation.title != "VPN active")
            if mode == "stopping" {
                precondition(safetyStore.modePresentation == .stopping)
                precondition(safetyStore.modePresentation.blocksModeChange)
            } else if mode == "protecting" {
                precondition(safetyStore.modePresentation == .protecting)
                precondition(!safetyStore.modePresentation.blocksModeChange)
            } else {
                precondition(safetyStore.modePresentation == .vpnLost)
            }
        }
        precondition(LivePollingCadence.forDaemon(running: true, mode: "protecting").status == 3)
        let decodedLegacy = try! JSONDecoder().decode(
            DaemonStatus.self,
            from: Data(#"{"pid":1,"mode":"proxy"}"#.utf8)
        )
        precondition(decodedLegacy.warning.isEmpty && !decodedLegacy.protectionActive && !decodedLegacy.vpnFailClosed)
        let decodedSafety = try! JSONDecoder().decode(
            DaemonStatus.self,
            from: Data(#"{"pid":1,"mode":"protecting","warning":"VPN lost","protection_active":true,"vpn_fail_closed":true}"#.utf8)
        )
        precondition(decodedSafety.protectionActive && decodedSafety.vpnFailClosed && decodedSafety.warning == "VPN lost")

        print("Dashboard mode switch checks passed")
    }

    @MainActor
    private static func runEnergyChecks() {
        let endpoint = InstanceDiscovery.Endpoint(
            controlSocket: "/tmp/singctl-old.sock", clashAPIAddr: "127.0.0.1:9090",
            clashSecret: "old", pid: 42, mode: "proxy", startedAt: "2026-10-07T10:00:00Z"
        )
        let replacement = InstanceDiscovery.Endpoint(
            controlSocket: "/tmp/singctl-new.sock", clashAPIAddr: "127.0.0.1:9091",
            clashSecret: "new", pid: 42, mode: "proxy", startedAt: "2026-10-07T10:00:01Z"
        )
        precondition(!endpoint.isSameDaemon(as: replacement))
        precondition(LivePollingCadence.forDaemon(running: false, mode: "off").status == 3)

        let backend = DemoBackend()
        var consoleBatchNumber = 2
        let store = LiveStore(backend: backend, consoleProvider: { _ in
            defer { consoleBatchNumber += 1 }
            guard consoleBatchNumber < 2 else { return [] }
            let firstID = consoleBatchNumber == 0 ? 1 : 2_002
            let count = consoleBatchNumber == 0 ? 2_001 : 1
            return (0..<count).map { offset in
                let id = firstID + offset
                return ConsoleLine(id: id, pid: 7, app: "fake", stream: "stdout", text: "line \(id)")
            }
        })
        var notifications = 0
        let cancellable = store.objectWillChange.sink { notifications += 1 }
        store.setWindowVisible(false)
        store.resetDueTimesForHarness()
        Task { @MainActor in
            await store.pollOnceForHarness()
            precondition(backend.trafficCalls == 0 && backend.connectionsCalls == 0)

            backend.suspendLatency = true
            store.setWindowVisible(true)
            store.resetDueTimesForHarness()
            let visibleBaselineNotifications = notifications
            let pending = Task { @MainActor in await store.pollOnceForHarness() }
            while backend.latencyCalls == 0 || backend.trafficCalls == 0 { await Task.yield() }
            precondition(notifications > visibleBaselineNotifications && store.totalUp > 0)
            backend.resumeLatency()
            await pending.value
            await Task.yield()

            backend.suspendLatency = false
            store.setWindowVisible(false)
            store.setWindowVisible(true)
            store.resetDueTimesForHarness()
            await store.pollOnceForHarness()
            let sampleCount = store.trafficSamples.count
            store.resetDueTimesForHarness()
            await store.pollOnceForHarness()
            precondition(store.trafficSamples.count == sampleCount + 1)
            precondition(store.trafficSamples.last?.up == 0 && store.trafficSamples.last?.down == 0)

            store.setWindowVisible(false)
            consoleBatchNumber = 0
            let logs = LogsModel()
            logs.attachForHarness(store: store)
            store.resetDueTimesForHarness()
            await store.pollOnceForHarness()
            logs.drainStoreConsoleForHarness()
            precondition(logs.lineCountForHarness == 0)
            store.setWindowVisible(true)
            store.resetDueTimesForHarness()
            await store.pollOnceForHarness()
            logs.drainStoreConsoleForHarness()
            precondition(logs.lineCountForHarness == 2_002)
            logs.drainStoreConsoleForHarness()
            precondition(logs.lineCountForHarness == 2_002)

            let restartBackend = DemoBackend()
            var restartSince: [Int] = []
            var restartBatch = 0
            let restartStore = LiveStore(backend: restartBackend, consoleProvider: { since in
                restartSince.append(since)
                restartBatch += 1
                return restartBatch == 1
                    ? [ConsoleLine(id: 2_002, pid: 7, app: "old", stream: "stdout", text: "old session")]
                    : [ConsoleLine(id: 1, pid: 8, app: "new", stream: "stdout", text: "new session")]
            })
            let restartLogs = LogsModel()
            restartLogs.attachForHarness(store: restartStore)
            restartStore.resetDueTimesForHarness()
            await restartStore.pollOnceForHarness()
            restartLogs.drainStoreConsoleForHarness()
            precondition(restartLogs.lineCountForHarness == 1)
            restartBackend.currentStatus = DaemonStatus(
                pid: 8, mode: "proxy", startedAt: "2026-09-21T09:00:00Z",
                ciscoActive: false, proxyBypass: false, physIface: "en0",
                netextSupported: true, netextAvailable: true
            )
            restartStore.resetDueTimesForHarness()
            await restartStore.pollOnceForHarness()
            restartLogs.drainStoreConsoleForHarness()
            precondition(restartLogs.lineCountForHarness == 2)
            precondition(restartSince == [0, 0])

            _ = cancellable
            print("Energy semantic checks passed")
            exit(0)
        }
        RunLoop.main.run()
    }

    /// Lays out every screen with the same in-memory fixtures used for
    /// captures, without opening a visible window or invoking screencapture.
    @MainActor
    private static func runScreenChecks() {
        DispatchQueue.global().asyncAfter(deadline: .now() + 20) {
            fputs("Screen fixture checks stalled\n", stderr)
            exit(1)
        }
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        InstalledApps.harnessApps = [
            InstalledApp(name: "Safari", bundleID: "com.apple.Safari", path: "/Applications/Safari.app"),
            InstalledApp(name: "Mail", bundleID: "com.apple.mail", path: "/Applications/Mail.app"),
            InstalledApp(name: "Terminal", bundleID: "com.apple.Terminal", path: "/Applications/Terminal.app"),
            InstalledApp(name: "Notes", bundleID: "com.apple.Notes", path: "/Applications/Notes.app"),
        ]
        SystemExtensionActivator.shared.setStatusForHarness(.needsUserApproval)
        let requiredAppVerbs: Set<String> = ["APP-LIST", "APP-LIST-ROUTED", "APP-LIST-PROXIED"]

        for section in Section.allCases {
            let controlState = PreviewControlState()
            let control = ControlClient(
                endpointProvider: { Self.fixtureEndpoint },
                transportOverride: { _, verb, _ in
                    controlState.mark(verb)
                    return Self.fixtureReply(for: verb)
                }
            )
            let backend = DemoBackend(appsReady: { controlState.hasAll(requiredAppVerbs) })
            let store = LiveStore.previewSnapshot(
                backend: backend, status: DemoBackend.status,
                trafficSamples: DemoBackend.trafficSamples,
                totalUp: 4_821_540_864, totalDown: 18_704_842_752,
                connections: DemoBackend.connections.connRows,
                latency: DemoBackend.latency
            )
            let content = RootView(initialSection: section)
                .environmentObject(store)
                .environment(\.backend, backend)
                .environment(\.controlClient, control)
                .appTheme()
                .environment(\.controlActiveState, .key)
            let hosting = NSHostingView(rootView: content)
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 1120, height: 760),
                styleMask: [.borderless], backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = hosting
            window.layoutIfNeeded()

            let deadline = Date(timeIntervalSinceNow: 4)
            while Date() < deadline {
                let ready = backend.isReady(for: section)
                    && (section != .apps || controlState.hasAll(requiredAppVerbs))
                if ready { break }
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01))
                window.layoutIfNeeded()
            }
            precondition(backend.isReady(for: section), "Fixture did not load for \(section.rawValue)")
            if section == .apps {
                precondition(controlState.hasAll(requiredAppVerbs), "App fixture control verbs did not load")
            }
            if section == .logs {
                let probe = LogsModel()
                probe.start(store: store)
                precondition(probe.lineCountForHarness == 8, "Logs fixture did not seed in-memory lines")
                probe.stop()
            }
            RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.08))
            hosting.layoutSubtreeIfNeeded()
            window.contentView = nil
        }
        print("Screen fixture checks passed for \(Section.allCases.count) screens")
        exit(0)
    }

    /// Exercises the real menu-bar popover in running and offline states:
    /// action buttons must span the 208 pt content width (inside 16 pt
    /// padding), paint background/border across that width, and accept clicks
    /// at both ends of the styled area. Also keeps regular AppButtons compact.
    @MainActor
    private static func runTrayChecks() {
        DispatchQueue.global().asyncAfter(deadline: .now() + 20) {
            fputs("Tray popover checks stalled\n", stderr)
            exit(1)
        }
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        DaemonLauncher.harnessInstalled = true

        func waitUntil(_ what: String, timeout: TimeInterval = 4, _ condition: () -> Bool) {
            let deadline = Date(timeIntervalSinceNow: timeout)
            while !condition() && Date() < deadline {
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01))
            }
            precondition(condition(), "Timed out waiting for \(what)")
        }

        func host<Content: View>(_ content: Content) -> (NSWindow, NSHostingView<Content>) {
            let hosting = NSHostingView(rootView: content)
            let window = NSWindow(
                contentRect: NSRect(x: 0, y: 0, width: 240, height: 300),
                styleMask: [.borderless], backing: .buffered, defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = hosting
            window.layoutIfNeeded()
            hosting.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.1))
            window.appearance = NSAppearance(named: .darkAqua)
            hosting.appearance = NSAppearance(named: .darkAqua)
            window.layoutIfNeeded()
            hosting.layoutSubtreeIfNeeded()
            RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.05))
            return (window, hosting)
        }

        func trayButtons(in hosting: NSView) -> [NSRect] {
            descendants(of: hosting)
                .filter { String(describing: type(of: $0)) == "_FocusRingView" }
                .map(\.frame)
                .sorted { $0.minY < $1.minY }
        }

        func snapshot(_ hosting: NSView) -> NSBitmapImageRep {
            let width = Int(hosting.bounds.width.rounded())
            let height = Int(hosting.bounds.height.rounded())
            guard let rep = NSBitmapImageRep(
                bitmapDataPlanes: nil, pixelsWide: width, pixelsHigh: height,
                bitsPerSample: 8, samplesPerPixel: 4, hasAlpha: true, isPlanar: false,
                colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0
            ) else { preconditionFailure("Could not allocate tray snapshot") }
            rep.size = hosting.bounds.size
            hosting.cacheDisplay(in: hosting.bounds, to: rep)
            return rep
        }

        func rgb(_ rep: NSBitmapImageRep, _ x: Int, _ y: Int) -> Int {
            guard x >= 0, y >= 0, x < rep.pixelsWide, y < rep.pixelsHigh,
                  let color = rep.colorAt(x: x, y: y)?.usingColorSpace(.sRGB) else {
                preconditionFailure("Tray snapshot sample out of bounds: \(x),\(y)")
            }
            let r = Int((color.redComponent * 255).rounded())
            let g = Int((color.greenComponent * 255).rounded())
            let b = Int((color.blueComponent * 255).rounded())
            return (r << 16) | (g << 8) | b
        }

        func verifyFullWidthButton(_ hosting: NSView, frame: NSRect, label: String) {
            precondition(
                abs(frame.minX - 16) <= 0.5 && abs(frame.maxX - 224) <= 0.5
                    && abs(frame.height - 34) <= 0.5,
                "\(label) button frame is not full content width: \(frame)"
            )
            let rep = snapshot(hosting)
            let canvas = rgb(rep, 2, 2)
            let xs = Int(frame.minX.rounded())..<Int(frame.maxX.rounded())
            let midY = Int(frame.midY.rounded())
            let row = xs.map { rgb(rep, $0, midY) }
            let leftFill = rgb(rep, xs.lowerBound + 4, midY)
            let rightFill = rgb(rep, xs.upperBound - 5, midY)
            precondition(leftFill != canvas && rightFill != canvas && leftFill == rightFill,
                         "\(label) background does not fill the content width")
            precondition(row.first != canvas && row.first != leftFill
                            && row.last != canvas && row.last != leftFill,
                         "\(label) border does not span the content width")
        }

        func click(_ host: NSHostingView<some View>, _ window: NSWindow, at point: NSPoint) {
            let windowPoint = host.convert(point, to: nil)
            for type in [NSEvent.EventType.leftMouseDown, NSEvent.EventType.leftMouseUp] {
                guard let event = NSEvent.mouseEvent(
                    with: type, location: windowPoint, modifierFlags: [],
                    timestamp: ProcessInfo.processInfo.systemUptime,
                    windowNumber: window.windowNumber, context: nil,
                    eventNumber: 1, clickCount: 1, pressure: 1
                ) else { preconditionFailure("Could not create tray click event") }
                window.sendEvent(event)
            }
        }

        // Running state: Open window (ghost) + Stop daemon (danger).
        let runningBackend = DemoBackend()
        let runningStore = LiveStore.previewSnapshot(
            backend: runningBackend,
            status: DemoBackend.status,
            trafficSamples: DemoBackend.trafficSamples,
            totalUp: 0, totalDown: 0, connections: [], latency: .empty
        )
        let (runningWindow, runningHost) = host(
            MenuBarContentView()
                .environmentObject(runningStore)
                .environment(\.backend, runningBackend)
                .appTheme()
        )
        let runningFrames = trayButtons(in: runningHost)
        precondition(runningFrames.count == 2, "Expected Open window and Stop daemon, got \(runningFrames)")
        verifyFullWidthButton(runningHost, frame: runningFrames[0], label: "Open window")
        verifyFullWidthButton(runningHost, frame: runningFrames[1], label: "Stop daemon")

        // Entire click target: both far edges of Stop daemon must trigger it,
        // while padding just outside the styled button must not. Keep the test
        // window off-screen so no UI appears.
        let stopFrame = runningFrames[1]
        runningWindow.setFrameOrigin(NSPoint(x: -10000, y: -10000))
        runningWindow.makeKeyAndOrderFront(nil)
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.05))
        click(runningHost, runningWindow, at: NSPoint(x: stopFrame.maxX - 3, y: stopFrame.midY))
        waitUntil("Stop daemon right-edge click") { runningBackend.stopCalls == 1 }
        click(runningHost, runningWindow, at: NSPoint(x: stopFrame.minX + 3, y: stopFrame.midY))
        waitUntil("Stop daemon left-edge click") { runningBackend.stopCalls == 2 }
        click(runningHost, runningWindow, at: NSPoint(x: stopFrame.maxX + 4, y: stopFrame.midY))
        RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.08))
        precondition(runningBackend.stopCalls == 2, "Click outside the button must not trigger Stop daemon")
        runningWindow.orderOut(nil)
        runningWindow.contentView = nil
        runningWindow.close()

        // Offline installed state: Start daemon (loading-capable ghost) joins
        // Open window and Stop daemon, all spanning the same content width.
        let offlineBackend = DemoBackend()
        let offlineStore = LiveStore(backend: offlineBackend, consoleProvider: { _ in [] })
        let (offlineWindow, offlineHost) = host(
            MenuBarContentView()
                .environmentObject(offlineStore)
                .environment(\.backend, offlineBackend)
                .appTheme()
        )
        let offlineFrames = trayButtons(in: offlineHost)
        precondition(offlineFrames.count == 3, "Expected Start daemon, Open window and Stop daemon, got \(offlineFrames)")
        for (index, frame) in offlineFrames.enumerated() {
            verifyFullWidthButton(offlineHost, frame: frame, label: "Offline tray button \(index)")
        }
        offlineWindow.contentView = nil
        offlineWindow.close()

        // Loading/disabled states keep full-width geometry, while a regular
        // AppButton without fullWidth stays compact for unrelated screens.
        let stateFixture = VStack(spacing: 8) {
            AppButton("Open window", kind: .ghost, icon: "macwindow", fullWidth: true) {}
            AppButton(
                "Stop daemon", kind: .danger, icon: "power",
                isLoading: true, fullWidth: true
            ) {}
            AppButton(
                "Stop daemon", kind: .danger, icon: "power",
                disabled: true, fullWidth: true
            ) {}
            AppButton("Open window", kind: .ghost, icon: "macwindow") {}
        }
        .padding(16)
        .frame(width: 240)
        .background(Color.sCanvas)
        let (stateWindow, stateHost) = host(stateFixture)
        let stateFrames = trayButtons(in: stateHost)
        precondition(stateFrames.count == 4, "Expected four AppButton fixtures, got \(stateFrames)")
        for (index, name) in ["ghost", "danger loading", "danger disabled"].enumerated() {
            verifyFullWidthButton(stateHost, frame: stateFrames[index], label: name)
        }
        precondition(
            stateFrames[3].width < 208,
            "Non-fullWidth AppButton must keep its intrinsic width: \(stateFrames[3])"
        )
        stateWindow.contentView = nil
        stateWindow.close()

        DaemonLauncher.harnessInstalled = nil
        print("Tray popover checks passed")
        exit(0)
    }

    /// Local persistence checks using a disposable preview suite — never
    /// production UserDefaults. Also checks the fixture singleton writes only
    /// to its own suite and that System is the default (so `--appearance` is
    /// not overridden by a stored preference).
    @MainActor
    private static func runThemeChecks() {
        let suite = "com.singctl.preview.theme-checks"
        guard let defaults = UserDefaults(suiteName: suite) else {
            fputs("Could not open preview theme suite\n", stderr)
            exit(1)
        }
        defaults.removePersistentDomain(forName: suite)
        defer {
            defaults.removePersistentDomain(forName: suite)
            UserDefaults(suiteName: "com.singctl.preview.fixture")?
                .removePersistentDomain(forName: "com.singctl.preview.fixture")
        }

        let prefs = AppPreferences(defaults: defaults, readsLoginItemStatus: false)
        precondition(prefs.appearanceMode == .system, "System must be the default appearance")
        precondition(prefs.preferredColorScheme == nil, "System must not inject a color scheme")

        prefs.appearanceMode = .light
        precondition(prefs.preferredColorScheme == .light)
        let reloadedLight = AppPreferences(defaults: defaults, readsLoginItemStatus: false)
        precondition(reloadedLight.appearanceMode == .light, "Light selection must persist")

        reloadedLight.appearanceMode = .dark
        let reloadedDark = AppPreferences(defaults: defaults, readsLoginItemStatus: false)
        precondition(reloadedDark.appearanceMode == .dark, "Dark selection must persist")
        precondition(reloadedDark.preferredColorScheme == .dark)

        defaults.set("not-a-theme", forKey: AppPreferences.appearanceDefaultsKey)
        let invalidFallback = AppPreferences(defaults: defaults, readsLoginItemStatus: false)
        precondition(invalidFallback.appearanceMode == .system, "Invalid stored value must fall back to System")

        // Fixture singleton must use the preview suite, never production defaults.
        let standardBefore = UserDefaults.standard.string(forKey: AppPreferences.appearanceDefaultsKey)
        let fixture = AppPreferences.shared
        precondition(fixture.appearanceMode == .system)
        fixture.appearanceMode = .dark
        let fixtureReloaded = AppPreferences.shared
        precondition(fixtureReloaded.appearanceMode == .dark)
        precondition(UserDefaults.standard.string(forKey: AppPreferences.appearanceDefaultsKey) == standardBefore,
                     "Preview fixture must not write production defaults")
        fixture.appearanceMode = .system

        print("Theme persistence checks passed")
    }

    // MARK: - Proxy selection and window-size regression checks

    /// Exercises the real Proxies screen against an in-memory backend only:
    /// additive ProxyGroup warning, warned automatic selection, stale
    /// poll/selection ordering, automatic selection off -> effective pin, and
    /// window frame stability while switching/resizing with 12 or many nodes.
    @MainActor
    private static func runProxyChecks() {
        DispatchQueue.global().asyncAfter(deadline: .now() + 25) {
            fputs("Proxy selection checks stalled\n", stderr)
            exit(1)
        }
        let app = NSApplication.shared
        app.setActivationPolicy(.prohibited)
        InstalledApps.harnessApps = []
        SystemExtensionActivator.shared.setStatusForHarness(.needsUserApproval)

        let legacy = try! JSONDecoder().decode(
            ProxyGroup.self,
            from: Data(#"{"available":true,"auto":false,"selected":"proxy-0","members":[{"tag":"proxy-0","index":0,"name":"Legacy node","delay":42}]}"#.utf8)
        )
        precondition(legacy.warning.isEmpty)
        precondition(legacy.effectiveMember?.tag == "proxy-0")

        let additive = try! JSONDecoder().decode(
            ProxyGroup.self,
            from: Data(#"{"available":true,"auto":true,"selected":"proxy-1","members":[{"tag":"proxy-0","index":0,"name":"Old pin","delay":42},{"tag":"proxy-1","index":1,"name":"Effective auto node","delay":31}],"warning":"Pinned server removed; switched to automatic selection"}"#.utf8)
        )
        precondition(additive.auto && additive.warning == "Pinned server removed; switched to automatic selection")
        precondition(additive.effectiveMember?.tag == "proxy-1", "warned auto mode must expose the new effective node")

        let singleWarning = try! JSONDecoder().decode(
            ProxyGroup.self,
            from: Data(#"{"available":false,"auto":true,"selected":"proxy-0","members":[{"tag":"proxy-0","index":0,"name":"Only node","delay":55}],"warning":"Pinned server removed with one remaining node"}"#.utf8)
        )
        precondition(!singleWarning.available && singleWarning.auto)
        precondition(!singleWarning.warning.isEmpty)
        precondition(singleWarning.effectiveMember?.tag == "proxy-0")

        Task { @MainActor in
            await runProxyModelChecks()
            await runProxyLayoutChecks()
            print("Proxy selection checks passed")
            exit(0)
        }
        RunLoop.main.run()
    }

    @MainActor
    private static func waitForProxyCondition(
        timeout: TimeInterval = 5,
        _ condition: @MainActor () -> Bool
    ) async {
        let deadline = Date(timeIntervalSinceNow: timeout)
        while !condition() && Date() < deadline {
            try? await Task.sleep(nanoseconds: 10_000_000)
        }
        precondition(condition(), "Timed out waiting for proxy fixture state")
    }

    @MainActor
    private static func settleProxyHost(
        window: NSWindow, hosting: NSHostingView<some View>, ticks: Int = 8
    ) async {
        for _ in 0..<ticks {
            window.layoutIfNeeded()
            hosting.layoutSubtreeIfNeeded()
            try? await Task.sleep(nanoseconds: 12_000_000)
        }
        window.layoutIfNeeded()
        hosting.layoutSubtreeIfNeeded()
    }

    @MainActor
    private static func runProxyModelChecks() async {
        // Auto-off pins the currently effective member and never calls a
        // mutation during read-only loads.
        let backend = DemoBackend()
        let autoGroup = ProxyGroup(
            available: true, auto: true, selected: "proxy-1",
            members: [
                ProxyGroupMember(tag: "proxy-0", index: 0, name: "Alpha edge", delay: 48),
                ProxyGroupMember(tag: "proxy-1", index: 1, name: "Beta edge", delay: 31),
            ]
        )
        backend.setProxyGroupForHarness(autoGroup)
        let model = ProxiesModel()
        await model.load(backend: backend)
        precondition(model.effectiveMember?.tag == "proxy-1")
        precondition(model.autoToggleTarget(on: false) == "proxy-1")
        precondition(model.autoToggleTarget(on: true) == "auto")
        precondition(backend.proxySelectCalls == 0, "Polling must not change selection")
        await model.load(backend: backend)
        precondition(model.group.auto && model.group.selected == "proxy-1")
        precondition(backend.proxySelectCalls == 0, "Background loads must not switch auto state")

        let pinnedTarget = model.autoToggleTarget(on: false)!
        model.select(pinnedTarget, backend: backend)
        await waitForProxyCondition { model.pendingTag == nil && !model.group.auto && model.group.selected == "proxy-1" }
        precondition(backend.proxySelectTags == ["proxy-1"])
        precondition(model.errorMessage == nil)

        // Warned automatic switch: Auto stays on, the new effective member is
        // displayed, and polling alone never mutates selection or hides the
        // warning; a disabled single-member snapshot still surfaces both.
        let warnedAuto = ProxyGroup(
            available: true, auto: true, selected: "proxy-1",
            members: [
                ProxyGroupMember(tag: "proxy-0", index: 0, name: "Alpha edge", delay: 48),
                ProxyGroupMember(tag: "proxy-1", index: 1, name: "Beta edge", delay: 31),
            ],
            warning: "Pinned server removed; traffic moved to automatic selection"
        )
        backend.setProxyGroupForHarness(warnedAuto)
        await model.load(backend: backend)
        precondition(model.group.auto && model.effectiveMember?.tag == "proxy-1")
        precondition(model.displayedWarning == warnedAuto.warning)
        precondition(model.autoToggleTarget(on: false) == "proxy-1")
        precondition(model.autoToggleTarget(on: true) == "auto")
        precondition(backend.proxySelectCalls == 1, "Loading the warned snapshot must not mutate selection")

        let singleMember = ProxyGroup(
            available: false, auto: true, selected: "proxy-0",
            members: [ProxyGroupMember(tag: "proxy-0", index: 0, name: "Only edge", delay: 55)],
            warning: "Pinned server removed; automatic selection kept the only remaining node"
        )
        backend.setProxyGroupForHarness(singleMember)
        await model.load(backend: backend)
        precondition(model.displayedWarning == singleMember.warning)
        precondition(model.effectiveMember?.tag == "proxy-0" && model.group.auto)
        precondition(model.autoToggleTarget(on: false) == nil, "Unavailable single-member group must not mutate")

        // A poll in flight must leave the warning and effective node visible.
        let warningPollGate = SuspendedProxyGroupCall()
        backend.onProxyGroup = { try await warningPollGate.wait() }
        let warningPoll = Task { @MainActor in await model.load(backend: backend) }
        await waitForProxyCondition { warningPollGate.started }
        precondition(model.displayedWarning == singleMember.warning)
        precondition(model.effectiveMember?.tag == "proxy-0" && model.group.auto)
        warningPollGate.resume(singleMember)
        await warningPoll.value
        precondition(model.displayedWarning == singleMember.warning)
        backend.onProxyGroup = nil

        // Explicit new node from the warned Auto state clears the warning and
        // selects that node, matching the daemon's new snapshot.
        backend.setProxyGroupForHarness(warnedAuto)
        await model.load(backend: backend)
        precondition(model.group.auto && model.displayedWarning != nil)
        model.select("proxy-0", backend: backend)
        await waitForProxyCondition {
            model.pendingTag == nil && !model.group.auto
                && model.group.selected == "proxy-0"
                && model.effectiveMember?.tag == "proxy-0"
                && model.group.warning.isEmpty
        }
        let autoBefore = backend.proxySelectCalls
        await model.load(backend: backend)
        precondition(backend.proxySelectCalls == autoBefore, "Polling must not change selection after warning")

        // Stale poll returning during a pending pin is ignored.
        let staleBackend = DemoBackend()
        let oldGroup = ProxyGroup(
            available: true, auto: true, selected: "proxy-0",
            members: [
                ProxyGroupMember(tag: "proxy-0", index: 0, name: "Old primary", delay: 42),
                ProxyGroupMember(tag: "proxy-1", index: 1, name: "New primary", delay: 24),
            ]
        )
        staleBackend.setProxyGroupForHarness(oldGroup)
        let staleModel = ProxiesModel()
        await staleModel.load(backend: staleBackend)

        let staleDuringPin = SuspendedProxyGroupCall()
        let pendingSelect = SuspendedProxySelectCall()
        var groupCalls = 0
        staleBackend.onProxyGroup = {
            groupCalls += 1
            if groupCalls == 1 { return try await staleDuringPin.wait() }
            return staleBackend.proxyGroupSnapshotForHarness()
        }
        staleBackend.onProxySelect = { _ in try await pendingSelect.wait() }
        let stalePoll = Task { @MainActor in await staleModel.load(backend: staleBackend) }
        await waitForProxyCondition { staleDuringPin.started }
        staleModel.select("proxy-1", backend: staleBackend)
        await waitForProxyCondition { pendingSelect.started && staleModel.pendingTag == "proxy-1" }
        staleDuringPin.resume(oldGroup)
        await stalePoll.value
        precondition(staleModel.group.auto && staleModel.group.selected == "proxy-0", "Stale poll overwrote pending pin")
        precondition(staleModel.pendingTag == "proxy-1")
        pendingSelect.resume()
        await waitForProxyCondition {
            staleModel.pendingTag == nil && !staleModel.group.auto && staleModel.group.selected == "proxy-1"
        }
        precondition(staleModel.errorMessage == nil)

        // Stale success after a later pin confirmed cannot overwrite it.
        staleBackend.onProxySelect = nil
        let lateStale = SuspendedProxyGroupCall()
        groupCalls = 0
        staleBackend.onProxyGroup = {
            groupCalls += 1
            if groupCalls == 1 { return try await lateStale.wait() }
            return staleBackend.proxyGroupSnapshotForHarness()
        }
        let latePoll = Task { @MainActor in await staleModel.load(backend: staleBackend) }
        await waitForProxyCondition { lateStale.started }
        staleModel.select("proxy-0", backend: staleBackend)
        await waitForProxyCondition {
            staleModel.pendingTag == nil && staleModel.group.selected == "proxy-0" && !staleModel.group.auto
        }
        lateStale.resume(oldGroup)
        await latePoll.value
        precondition(staleModel.group.selected == "proxy-0" && !staleModel.group.auto,
                     "Late stale poll reverted confirmed pin")

        // A stale success must not clear a newer selection error.
        staleBackend.onProxyGroup = nil
        staleBackend.onProxySelect = nil
        let errorBackend = DemoBackend()
        errorBackend.setProxyGroupForHarness(oldGroup)
        let errorModel = ProxiesModel()
        await errorModel.load(backend: errorBackend)
        let staleBeforeError = SuspendedProxyGroupCall()
        let failingSelect = SuspendedProxySelectCall()
        var errorGroupCalls = 0
        errorBackend.onProxyGroup = {
            errorGroupCalls += 1
            if errorGroupCalls == 1 { return try await staleBeforeError.wait() }
            return errorBackend.proxyGroupSnapshotForHarness()
        }
        errorBackend.onProxySelect = { _ in try await failingSelect.wait() }
        let staleErrorPoll = Task { @MainActor in await errorModel.load(backend: errorBackend) }
        await waitForProxyCondition { staleBeforeError.started }
        errorModel.select("proxy-1", backend: errorBackend)
        await waitForProxyCondition { failingSelect.started && errorModel.pendingTag == "proxy-1" }
        failingSelect.resume(throwing: CocoaError(.userCancelled))
        await waitForProxyCondition { errorModel.pendingTag == nil && errorModel.errorMessage != nil }
        let preservedError = errorModel.errorMessage
        precondition(preservedError == CocoaError(.userCancelled).localizedDescription)
        staleBeforeError.resume(oldGroup)
        await staleErrorPoll.value
        precondition(errorModel.errorMessage == preservedError, "Stale success cleared selection error")
        precondition(
            errorModel.group.selected == "proxy-0" && errorModel.group.auto,
            "Failed pin must keep previous confirmed group"
        )
    }

    @MainActor
    private static func runProxyLayoutChecks() async {
        let pins: [(String, ProxyGroup)] = [
            ("12-pinned", proxyFixtureGroup(nodeCount: 12)),
            ("many-pinned", proxyFixtureGroup(nodeCount: 80)),
            ("12-auto-warning", proxyFixtureGroup(nodeCount: 12, warning: true)),
            ("1-auto-warning-single", proxyFixtureGroup(nodeCount: 1, warning: true, available: false)),
        ]
        let sizes: [(String, CGSize)] = [
            ("ordinary", CGSize(width: 1120, height: 760)),
            ("compact", CGSize(width: 720, height: 680)),
        ]
        let requiredAppVerbs: Set<String> = ["APP-LIST", "APP-LIST-ROUTED", "APP-LIST-PROXIED"]

        var baselineFitting: [String: CGSize] = [:]
        for (fixtureName, group) in pins {
            for (sizeName, size) in sizes {
                let controlState = PreviewControlState()
                let control = ControlClient(
                    endpointProvider: { Self.fixtureEndpoint },
                    transportOverride: { _, verb, _ in
                        controlState.mark(verb)
                        return Self.fixtureReply(for: verb)
                    }
                )
                let backend = DemoBackend(appsReady: { controlState.hasAll(requiredAppVerbs) })
                backend.setProxyGroupForHarness(group)
                let store = LiveStore.previewSnapshot(
                    backend: backend,
                    status: DemoBackend.status,
                    trafficSamples: DemoBackend.trafficSamples,
                    totalUp: 4_821_540_864,
                    totalDown: 18_704_842_752,
                    connections: DemoBackend.connections.connRows,
                    latency: DemoBackend.latency
                )
                let navigation = NavigationModel(selection: .proxies)
                let content = RootView(navigation: navigation)
                    .environmentObject(store)
                    .environment(\.backend, backend)
                    .environment(\.controlClient, control)
                    .appTheme()
                    .environment(\.controlActiveState, .key)
                let hosting = NSHostingView(rootView: content)
                let window = NSWindow(
                    contentRect: NSRect(origin: .zero, size: size),
                    styleMask: [.titled, .resizable, .closable, .miniaturizable],
                    backing: .buffered,
                    defer: false
                )
                window.isReleasedWhenClosed = false
                window.contentView = hosting
                window.setContentSize(size)
                await settleProxyHost(window: window, hosting: hosting)
                await waitForProxyCondition { backend.proxyGroupCalls > 0 }
                await settleProxyHost(window: window, hosting: hosting)

                // Requested content size must be honored exactly at both
                // ordinary and compact sizes, regardless of node count.
                var actual = window.contentView?.bounds.size ?? .zero
                precondition(
                    abs(actual.width - size.width) <= 1 && abs(actual.height - size.height) <= 1,
                    "\(fixtureName)/\(sizeName) content size \(actual) != \(size)"
                )
                let fitting = hosting.fittingSize
                precondition(
                    fitting.width <= 1400 && fitting.height <= 1100,
                    "\(fixtureName)/\(sizeName) unbounded fittingSize \(fitting)"
                )
                precondition(
                    window.contentMinSize.width <= 650 && window.contentMinSize.height <= 700,
                    "\(fixtureName)/\(sizeName) inflated content minimum \(window.contentMinSize)"
                )
                if let base = baselineFitting[fixtureName] {
                    precondition(
                        abs(base.width - fitting.width) <= 2 && abs(base.height - fitting.height) <= 2,
                        "\(fixtureName) fitting size varies with window size: \(base) vs \(fitting)"
                    )
                } else {
                    baselineFitting[fixtureName] = fitting
                }

                let views = descendants(of: hosting)
                let switches = views.compactMap { $0 as? NSSwitch }
                precondition(!switches.isEmpty, "\(fixtureName)/\(sizeName): Auto switch missing")
                precondition(
                    switches[0].state == (group.auto ? .on : .off),
                    "\(fixtureName)/\(sizeName): Auto control does not reflect group.auto"
                )
                let editableFields = views.compactMap { $0 as? NSTextField }.filter { $0.isEditable }
                let scrollViews = views.compactMap { $0 as? NSScrollView }
                var controls: [NSView] = [switches[0]]
                var listScroll: NSScrollView?
                if group.available {
                    precondition(!editableFields.isEmpty, "\(fixtureName)/\(sizeName): search field missing")
                    precondition(!scrollViews.isEmpty, "\(fixtureName)/\(sizeName): node scroll view missing")
                    let scroll = scrollViews.max { lhs, rhs in
                        lhs.frame.width * lhs.frame.height < rhs.frame.width * rhs.frame.height
                    }!
                    listScroll = scroll
                    controls.append(contentsOf: [editableFields[0], scroll])
                }
                for control in controls {
                    let rect = control.convert(control.bounds, to: hosting)
                    precondition(
                        rect.width > 1 && rect.height > 1
                            && rect.minX >= -1 && rect.minY >= -1
                            && rect.maxX <= hosting.bounds.width + 1
                            && rect.maxY <= hosting.bounds.height + 1,
                        "\(fixtureName)/\(sizeName): control \(type(of: control)) not visible in bounds \(hosting.bounds): \(rect)"
                    )
                }
                if fixtureName == "many-pinned", let listScroll {
                    let documentHeight = listScroll.documentView?.bounds.height ?? 0
                    let viewportHeight = listScroll.contentView.bounds.height
                    precondition(
                        documentHeight > viewportHeight + 8,
                        "many-pinned/\(sizeName): node list is not independently scrollable (\(documentHeight) <= \(viewportHeight))"
                    )
                }

                // Switching tabs must not alter the window frame.
                let frameBeforeSwitch = window.frame
                navigation.selection = .dashboard
                await settleProxyHost(window: window, hosting: hosting)
                precondition(
                    abs(window.frame.width - frameBeforeSwitch.width) <= 0.5
                        && abs(window.frame.height - frameBeforeSwitch.height) <= 0.5,
                    "\(fixtureName)/\(sizeName): frame changed for Dashboard \(window.frame) vs \(frameBeforeSwitch)"
                )
                navigation.selection = .proxies
                await settleProxyHost(window: window, hosting: hosting)
                precondition(
                    abs(window.frame.width - frameBeforeSwitch.width) <= 0.5
                        && abs(window.frame.height - frameBeforeSwitch.height) <= 0.5,
                    "\(fixtureName)/\(sizeName): frame changed returning to Proxies"
                )
                actual = window.contentView?.bounds.size ?? .zero
                precondition(
                    abs(actual.width - size.width) <= 1 && abs(actual.height - size.height) <= 1,
                    "\(fixtureName)/\(sizeName): Proxies frame changed after tab return \(actual)"
                )

                // Shrink/grow through the reverse size while staying on the
                // Proxies tab, then restore the target frame.
                let alternate = sizeName == "compact"
                    ? CGSize(width: 1120, height: 760)
                    : CGSize(width: 720, height: 680)
                window.setContentSize(alternate)
                await settleProxyHost(window: window, hosting: hosting)
                let alternateActual = window.contentView?.bounds.size ?? .zero
                precondition(
                    abs(alternateActual.width - alternate.width) <= 1
                        && abs(alternateActual.height - alternate.height) <= 1,
                    "\(fixtureName)/\(sizeName): reverse resize to \(alternate) got \(alternateActual)"
                )
                window.contentView = nil
                window.close()
            }
        }

        // The shared sidebar currently has its own (pre-existing) 671 pt
        // minimum height, so additionally exercise the Proxies screen alone at
        // a tight 720x520 viewport to prove the screen itself does not demand
        // a tall window or hide its header/search/Auto controls.
        let tightSize = CGSize(width: 720, height: 520)
        for (fixtureName, group) in pins {
            let backend = DemoBackend()
            backend.setProxyGroupForHarness(group)
            let store = LiveStore.previewSnapshot(
                backend: backend,
                status: DemoBackend.status,
                trafficSamples: DemoBackend.trafficSamples,
                totalUp: 0, totalDown: 0, connections: [], latency: .empty
            )
            let content = ProxiesScreen()
                .environmentObject(store)
                .environment(\.backend, backend)
                .appTheme()
            let hosting = NSHostingView(rootView: content)
            let window = NSWindow(
                contentRect: NSRect(origin: .zero, size: tightSize),
                styleMask: [.titled, .resizable, .closable, .miniaturizable],
                backing: .buffered,
                defer: false
            )
            window.isReleasedWhenClosed = false
            window.contentView = hosting
            window.setContentSize(tightSize)
            await settleProxyHost(window: window, hosting: hosting)
            await waitForProxyCondition { backend.proxyGroupCalls > 0 }
            await settleProxyHost(window: window, hosting: hosting)
            let actual = window.contentView?.bounds.size ?? .zero
            precondition(
                abs(actual.width - tightSize.width) <= 1 && abs(actual.height - tightSize.height) <= 1,
                "\(fixtureName)/tight content size \(actual) != \(tightSize)"
            )
            let views = descendants(of: hosting)
            let switches = views.compactMap { $0 as? NSSwitch }
            precondition(!switches.isEmpty, "\(fixtureName)/tight Auto switch missing")
            precondition(
                switches[0].state == (group.auto ? .on : .off),
                "\(fixtureName)/tight Auto control does not reflect group.auto"
            )
            var controls: [NSView] = [switches[0]]
            if group.available {
                let editableFields = views.compactMap { $0 as? NSTextField }.filter { $0.isEditable }
                let scrollViews = views.compactMap { $0 as? NSScrollView }
                precondition(!editableFields.isEmpty && !scrollViews.isEmpty,
                             "\(fixtureName)/tight missing search field or scroll view")
                let listScroll = scrollViews.max {
                    $0.frame.width * $0.frame.height < $1.frame.width * $1.frame.height
                }!
                controls.append(contentsOf: [editableFields[0], listScroll])
                if fixtureName == "many-pinned" {
                    precondition(
                        (listScroll.documentView?.bounds.height ?? 0) > listScroll.contentView.bounds.height + 8,
                        "many-pinned/tight node list is not independently scrollable"
                    )
                }
            }
            for control in controls {
                let rect = control.convert(control.bounds, to: hosting)
                precondition(
                    rect.width > 1 && rect.height > 1
                        && rect.minX >= -1 && rect.minY >= -1
                        && rect.maxX <= hosting.bounds.width + 1
                        && rect.maxY <= hosting.bounds.height + 1,
                    "\(fixtureName)/tight control outside viewport: \(type(of: control)) \(rect) in \(hosting.bounds)"
                )
            }
            window.contentView = nil
            window.close()
        }

        if let pinned = baselineFitting["12-pinned"],
           let many = baselineFitting["many-pinned"],
           let warned = baselineFitting["12-auto-warning"],
           let singleWarned = baselineFitting["1-auto-warning-single"] {
            precondition(
                abs(pinned.width - many.width) <= 2 && abs(pinned.height - many.height) <= 2,
                "Node count changed fitting size: 12=\(pinned), many=\(many)"
            )
            for (label, fitting) in [("12-auto-warning", warned), ("1-auto-warning-single", singleWarned)] {
                precondition(
                    fitting.width <= pinned.width + 160 && fitting.height <= pinned.height + 80,
                    "\(label) warning inflated fitting size: pinned=\(pinned), warned=\(fitting)"
                )
            }
        } else {
            preconditionFailure("Missing proxy layout fitting baselines")
        }
    }

    private static func proxyFixtureGroup(
        nodeCount: Int,
        warning: Bool = false,
        available: Bool = true
    ) -> ProxyGroup {
        let longName = "Zürich edge " + String(repeating: "primary-segment-", count: 18) + "endpoint"
        let longError = "dial tcp 198.51.100.23:443: i/o timeout "
            + String(repeating: "reality-handshake-diagnostic ", count: 14)
        var members: [ProxyGroupMember] = []
        for index in 0..<nodeCount {
            let long = index == 1 || index == nodeCount - 1
            let name = long ? "\(longName) #\(index)" : "Region \(index + 1) — edge node"
            let hasError = nodeCount > 1 && (index == 2 || index == nodeCount - 1)
            members.append(
                ProxyGroupMember(
                    tag: "proxy-\(index)",
                    index: index,
                    name: name,
                    delay: hasError ? 0 : 24 + (index * 17) % 280,
                    error: hasError ? "\(longError) row \(index)" : nil
                )
            )
        }
        if warning {
            let selected = members[min(1, members.count - 1)].tag
            return ProxyGroup(
                available: available,
                auto: true,
                selected: selected,
                members: members,
                warning: "Pinned server proxy-removed is no longer configured; traffic moved to automatic selection. "
                    + String(repeating: "Choose another node if you want a fixed server. ", count: 12)
            )
        }
        return ProxyGroup(
            available: true, auto: false, selected: "proxy-1", members: members
        )
    }

    private static func descendants(of view: NSView) -> [NSView] {
        view.subviews + view.subviews.flatMap { descendants(of: $0) }
    }
}

/// Suspends one synthetic proxyGroup fetch until the test resumes it.
@MainActor
private final class SuspendedProxyGroupCall {
    private(set) var started = false
    private var continuation: CheckedContinuation<ProxyGroup, Error>?

    func wait() async throws -> ProxyGroup {
        started = true
        return try await withCheckedThrowingContinuation { continuation = $0 }
    }

    func resume(_ group: ProxyGroup) {
        continuation?.resume(returning: group)
        continuation = nil
    }
}

/// Suspends one synthetic proxySelect mutation until the test resumes it.
@MainActor
private final class SuspendedProxySelectCall {
    private(set) var started = false
    private var continuation: CheckedContinuation<Void, Error>?

    func wait() async throws {
        started = true
        try await withCheckedThrowingContinuation { continuation = $0 }
    }

    func resume() {
        continuation?.resume()
        continuation = nil
    }

    func resume(throwing error: Error) {
        continuation?.resume(throwing: error)
        continuation = nil
    }
}

/// A borderless screenshot canvas has no title bar to make it key by default.
private final class PreviewWindow: NSWindow {
    override var canBecomeKey: Bool { true }
}

private struct CaptureOptions {
    let section: Section
    let isTray: Bool
    let colorScheme: ColorScheme
    let canvasSize: CGSize
    let output: URL
    /// Which updater surface to force open for the capture.
    let updateScreen: UpdateCapture
    /// Deterministic updater fixture flavor for `--update`.
    let updatePreset: UpdateFixture

    enum UpdateCapture { case none, offer, postinstall }

    init(arguments: [String]) {
        func value(after flag: String) -> String? {
            guard let i = arguments.firstIndex(of: flag), arguments.indices.contains(i + 1) else { return nil }
            return arguments[i + 1]
        }
        // `--update offer|postinstall|settings` is sugar for an update
        // capture: it forces the relevant screen and opens the surface.
        let updateArg = value(after: "--update")
        self.isTray = value(after: "--screen") == "tray"
        let parsedSection: Section
        switch value(after: "--screen") {
        case "dashboard": parsedSection = .dashboard
        case "proxies": parsedSection = .proxies
        case "sysproxy", "sys-proxy", "system-proxy", "sysProxy", "systemproxy": parsedSection = .sysProxy
        case "routing": parsedSection = .routing
        #if !APPSTORE
        case "connections": parsedSection = .connections
        case "apps": parsedSection = .apps
        #endif
        case "keys": parsedSection = .keys
        #if !APPSTORE
        case "logs": parsedSection = .logs
        #endif
        case "settings": parsedSection = .settings
        case "update", "updates": parsedSection = .settings
        default: parsedSection = .dashboard
        }
        // Update captures imply Settings; the popup overlays whatever screen
        // is underneath but the notes/settings context stays the anchor.
        section = updateArg != nil ? .settings : parsedSection
        switch updateArg {
        case "offer": updateScreen = .offer
        case "postinstall", "notes", "whatsnew": updateScreen = .postinstall
        default: updateScreen = .none
        }
        switch updateArg {
        case "progress", "downloading": updatePreset = .downloading
        case "failed", "error": updatePreset = .failed
        case "scheduled", "window": updatePreset = .scheduled
        case "settings", "settings-up-to-date", "uptodate": updatePreset = .settings
        default: updatePreset = .available
        }
        // Dark is the representative README appearance. Light remains an
        // explicit opt-in for alternate visual QA captures.
        colorScheme = value(after: "--appearance") == "light" ? .light : .dark
        let narrow = value(after: "--width") == "narrow"
        canvasSize = narrow
            ? CGSize(width: 980, height: 860)
            : (isTray ? CGSize(width: 340, height: 360) : CGSize(width: 1400, height: 920))
        let defaultName: String
        if isTray {
            defaultName = "docs/images/singctl-tray-popover.png"
        } else if updateScreen == .none {
            defaultName = "docs/images/singctl-swiftui-dashboard.png"
        } else {
            defaultName = "docs/images/singctl-swiftui-update-\(updateArg ?? "offer").png"
        }
        output = URL(fileURLWithPath: value(after: "--output") ?? defaultName)
    }

    /// Settings/scheduled captures show the real `UpdateSettingsSection` card
    /// (no popup, no notes); the harness scrolls it into view so the card is
    /// visible even though it sits low in the Settings list.
    var showsUpdateSettings: Bool {
        guard updateArgPresent else { return false }
        return updateScreen == .none
    }

    /// Whether any `--update` argument was supplied at all.
    var updateArgPresent: Bool {
        CommandLine.arguments.contains("--update")
    }
}

/// Presentation-only backdrop around the actual RootView.
private struct PreviewPresentation<Content: View>: View {
    @Environment(\.colorScheme) private var colorScheme
    private let content: Content

    init(@ViewBuilder content: () -> Content) { self.content = content() }

    var body: some View {
        GeometryReader { proxy in
            ZStack {
                LinearGradient(
                    colors: colorScheme == .dark
                        ? [Color(red: 0.07, green: 0.09, blue: 0.15), Color(red: 0.12, green: 0.16, blue: 0.27)]
                        : [Color(red: 0.92, green: 0.94, blue: 1.0), Color(red: 0.82, green: 0.87, blue: 0.98)],
                    startPoint: .topLeading, endPoint: .bottomTrailing
                )
                Circle()
                    .fill((colorScheme == .dark ? Color.sAccent : Color.white).opacity(0.24))
                    .frame(width: proxy.size.width * 0.62)
                    .blur(radius: 46)
                    .offset(x: -proxy.size.width * 0.28, y: -proxy.size.height * 0.32)
                Circle()
                    .fill(Color.sAccent.opacity(colorScheme == .dark ? 0.26 : 0.19))
                    .frame(width: proxy.size.width * 0.56)
                    .blur(radius: 54)
                    .offset(x: proxy.size.width * 0.30, y: proxy.size.height * 0.34)

                content
                    .frame(width: proxy.size.width - 144, height: proxy.size.height - 144)
                    .background(Color.sCanvas)
                    .clipShape(RoundedRectangle(cornerRadius: 18, style: .continuous))
                    .overlay {
                        RoundedRectangle(cornerRadius: 18, style: .continuous)
                            .strokeBorder(
                                Color.white.opacity(colorScheme == .dark ? 0.18 : 0.55),
                                lineWidth: 1
                            )
                    }
                    .shadow(color: Color.black.opacity(0.18), radius: 28, y: 14)
            }
        }
    }
}

/// Presentation-only backdrop around the real menu-bar popover content.
private struct TrayPreviewPresentation<Content: View>: View {
    @Environment(\.colorScheme) private var colorScheme
    private let content: Content

    init(@ViewBuilder content: () -> Content) { self.content = content() }

    var body: some View {
        ZStack {
            LinearGradient(
                colors: colorScheme == .dark
                    ? [Color(red: 0.07, green: 0.09, blue: 0.15), Color(red: 0.12, green: 0.16, blue: 0.27)]
                    : [Color(red: 0.92, green: 0.94, blue: 1.0), Color(red: 0.82, green: 0.87, blue: 0.98)],
                startPoint: .topLeading, endPoint: .bottomTrailing
            )

            content
                .clipShape(RoundedRectangle(cornerRadius: 14, style: .continuous))
                .overlay {
                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                        .strokeBorder(
                            Color.white.opacity(colorScheme == .dark ? 0.18 : 0.55),
                            lineWidth: 1
                        )
                }
                .shadow(color: Color.black.opacity(0.24), radius: 18, y: 8)
        }
    }
}

private enum WindowCapture {
    static func png(window: NSWindow, output: URL) throws {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/sbin/screencapture")
        process.arguments = ["-x", "-l", String(window.windowNumber), output.path]
        try process.run()
        process.waitUntilExit()
        guard process.terminationStatus == 0 else {
            throw CaptureError.windowServerUnavailable(process.terminationStatus)
        }
    }

    enum CaptureError: LocalizedError {
        case windowServerUnavailable(Int32)

        var errorDescription: String? {
            switch self {
            case let .windowServerUnavailable(status):
                return "Window capture failed (screencapture exit \(status))."
            }
        }
    }
}

/// Tracks which fixture control verbs have answered; thread-safe because
/// ControlClient invokes its transport off the main actor.
private final class PreviewControlState: @unchecked Sendable {
    private let lock = NSLock()
    private var verbs = Set<String>()

    func mark(_ verb: String) {
        lock.lock()
        verbs.insert(verb)
        lock.unlock()
    }

    func hasAll(_ required: Set<String>) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return required.isSubset(of: verbs)
    }
}

// MARK: - Fixture model initializers

extension ConnectionRow {
    init(
        id: String, app: String, process: String, host: String, port: String,
        network: String, rule: String, chain: [String], upload: Int64,
        download: Int64, start: String
    ) {
        self.id = id
        self.app = app
        self.process = process
        self.host = host
        self.port = port
        self.network = network
        self.rule = rule
        self.chain = chain
        self.upload = upload
        self.download = download
        self.start = start
    }
}

extension Subscription {
    init(
        url: String, title: String, addedAtRaw: String, lastUpdateRaw: String,
        lastError: String, links: [String], meta: SubscriptionMeta
    ) {
        self.url = url
        self.title = title
        self.addedAtRaw = addedAtRaw
        self.lastUpdateRaw = lastUpdateRaw
        self.lastError = lastError
        self.links = links
        self.meta = meta
    }
}

/// Fixed, in-memory data for every Backend requirement. Methods are async so
/// the genuine screens exercise their normal read paths, but none performs IO.
@MainActor
private final class DemoBackend: Backend {
    private let appsReady: () -> Bool
    private var didReadSettings = false
    private var didReadSystemProxy = false
    private var didReadSystemProxyConfig = false
    private var didReadRouting = false
    private var currentRoutingStatus = RoutingStatus(
        active: true,
        name: "RoscomVPN",
        sourceKind: "preset",
        source: "https://raw.githubusercontent.com/hydraponique/roscomvpn-routing/main/HAPP/DEFAULT.JSON",
        snapshotID: "snap-20261228t120000z-preview",
        addedAtRaw: "2026-12-28T12:00:00Z",
        lastAttemptRaw: "2026-12-28T12:00:00Z",
        lastSuccessRaw: "2026-12-28T12:00:00Z",
        nextRefreshRaw: "2026-12-29T12:00:00Z",
        fresh: true,
        domainStrategy: "IPIfNonMatch",
        routeOrder: "block-proxy-direct",
        defaultOutbound: "proxy",
        summary: RoutingSummary(
            directSites: 12, proxySites: 5, blockSites: 3, directIP: 2,
            geositeGroups: 20, geoIPGroups: 2, ruleSets: 22,
            directDomains: 1029, proxyDomains: 265, blockDomains: 743,
            directCIDRs: 36641, dnsHosts: 2, pacOverrides: 2029
        )
    )
    private(set) var proxyGroupCalls = 0
    private(set) var proxySelectCalls = 0
    private(set) var proxySelectTags: [String] = []
    var onProxyGroup: (@MainActor () async throws -> ProxyGroup)?
    var onProxySelect: (@MainActor (String) async throws -> Void)?
    private(set) var keysGetCalls = 0
    private(set) var subListCalls = 0
    private(set) var connectionsDetailCalls = 0
    private(set) var firewallListCalls = 0

    init(appsReady: @escaping () -> Bool = { true }) {
        self.appsReady = appsReady
    }

    static let status = DaemonStatus(
        pid: 4242, mode: "proxy", startedAt: "2026-09-20T09:00:00Z",
        ciscoActive: false, proxyBypass: false, physIface: "en0",
        netextSupported: true, netextAvailable: false
    )
    var currentStatus: DaemonStatus = DemoBackend.status

    static let latency = Latency(selected: "Stockholm", rows: [
        LatencyRow(tag: "Stockholm", delay: 42, selected: true),
        LatencyRow(tag: "Helsinki", delay: 56, selected: false),
        LatencyRow(tag: "Frankfurt", delay: 73, selected: false),
    ])

    static let connections = ClashConnections(
        downloadTotal: 18_704_842_752, uploadTotal: 4_821_540_864,
        connections: [
            ClashConn(
                id: "demo-1",
                metadata: ClashMetadata(network: "tcp", sourceIP: "127.0.0.1", destinationIP: "104.18.32.47", sourcePort: "52511", destinationPort: "443", host: "api.github.com", process: "Safari", processPath: "/Applications/Safari.app"),
                upload: 1_220_000, download: 6_430_000, chains: ["Stockholm"], rule: "MATCH"
            ),
        ]
    )

    static let trafficSamples: [(up: Double, down: Double)] = [
        (80_000, 420_000), (120_000, 710_000), (95_000, 610_000), (180_000, 1_020_000),
        (160_000, 840_000), (240_000, 1_320_000), (210_000, 1_080_000), (190_000, 970_000),
    ]

    private var settings = Settings(
        socksPort: 0, clashEnabled: true, clashAddr: "127.0.0.1:9090",
        urlTestURL: "https://www.gstatic.com/generate_204", urlTestInterval: "3m",
        urlTestTolerance: 50, saveProfile: true, autostartMode: "proxy",
        vpnFailClosed: true
    )

    private var currentProxyGroup = ProxyGroup(
        available: true, auto: false, selected: "Stockholm", members: [
            ProxyGroupMember(tag: "Stockholm", index: 1, name: "Stockholm 01", delay: 42),
            ProxyGroupMember(tag: "Helsinki", index: 2, name: "Helsinki 02", delay: 56),
            ProxyGroupMember(tag: "Frankfurt", index: 3, name: "Frankfurt 03", delay: 73),
            ProxyGroupMember(tag: "Amsterdam", index: 4, name: "Amsterdam 04", delay: 68),
            ProxyGroupMember(tag: "London", index: 5, name: "London 05", delay: 0, error: "timeout"),
        ]
    )

    private static let subscriptionOwnedLink =
        "vless://22222222-2222-4222-8222-222222222222@london.example.net:443#London 05"
    private var keys: [String] = [
        "vless://11111111-1111-4111-8111-111111111111@stockholm.example.net:443#Stockholm 01",
        "trojan://secret@helsinki.example.net:443#Helsinki 02",
        "[Interface]\nPrivateKey = placeholder\nAddress = 10.0.0.2/32\n[Peer]\nEndpoint = wg.example.net:51820",
        DemoBackend.subscriptionOwnedLink,
    ]
    private var subscriptions: [Subscription] = [
        Subscription(
            url: "https://sub.example.net/feed", title: "Example subscription",
            addedAtRaw: "", lastUpdateRaw: "2026-12-20T09:00:00Z", lastError: "",
            links: [DemoBackend.subscriptionOwnedLink],
            meta: SubscriptionMeta(
                title: "Example", updateIntervalNanos: 0, upload: 0, download: 0,
                total: 0, expireRaw: ""
            )
        ),
    ]

    private var currentSysProxyStatus = SysProxyStatus(
        mode: "off", pacServerUp: false, service: "Wi-Fi", pacURL: "", domains: 0,
        savedMode: "exclude"
    )

    private var firewallRules: [FirewallRule] = [
        FirewallRule(id: "fw-1", action: "block", domain: "ads.example.com", cidr: nil, process: nil),
    ]

    private let previewConnections = ConnectionsPayload(
        state: .active,
        rows: [
            ConnectionRow(
                id: "conn-1", app: "Safari", process: "Safari", host: "example.com", port: "443",
                network: "TCP", rule: "MATCH", chain: ["Stockholm"], upload: 32_000,
                download: 1_200_000, start: "2026-12-21T10:20:00Z"
            ),
            ConnectionRow(
                id: "conn-2", app: "Mail", process: "Mail", host: "mail.example.org", port: "443",
                network: "TCP", rule: "MATCH", chain: ["Stockholm"], upload: 20_000,
                download: 258_000, start: "2026-12-21T10:21:00Z"
            ),
            ConnectionRow(
                id: "conn-3", app: "Notes", process: "Notes", host: "sync.example.net", port: "443",
                network: "TCP", rule: "MATCH", chain: ["Stockholm"], upload: 16_000,
                download: 162_000, start: "2026-12-21T10:22:00Z"
            ),
        ],
        apps: [
            ConnectionAppTotal(app: "Safari", upload: 32_000, download: 1_200_000, count: 1),
            ConnectionAppTotal(app: "Mail", upload: 20_000, download: 258_000, count: 1),
            ConnectionAppTotal(app: "Notes", upload: 16_000, download: 162_000, count: 1),
        ],
        dests: [
            ConnectionDestTotal(host: "example.com", upload: 32_000, download: 1_200_000, count: 1),
            ConnectionDestTotal(host: "mail.example.org", upload: 20_000, download: 258_000, count: 1),
            ConnectionDestTotal(host: "sync.example.net", upload: 16_000, download: 162_000, count: 1),
        ],
        detail: nil
    )

    private(set) var trafficCalls = 0
    private(set) var statusCalls = 0
    private(set) var connectionsCalls = 0
    private(set) var latencyCalls = 0
    private(set) var stopCalls = 0
    var suspendLatency = false
    var failStatus = false
    private var latencyContinuation: CheckedContinuation<Latency, Never>?

    func status() async throws -> DaemonStatus {
        statusCalls += 1
        if failStatus { throw ControlClientError.noDaemon }
        return currentStatus
    }
    var onSetMode: ((String) async throws -> Void)?
    func setMode(_ mode: String) async throws {
        try await onSetMode?(mode)
        currentStatus.mode = mode
    }
    func stop() async throws { stopCalls += 1 }
    func traffic() async throws -> Traffic {
        trafficCalls += 1
        return Traffic(up: 4_821_540_864, down: 18_704_842_752)
    }
    func latency() async throws -> Latency {
        latencyCalls += 1
        if suspendLatency {
            return await withCheckedContinuation { latencyContinuation = $0 }
        }
        return Self.latency
    }
    func resumeLatency() {
        latencyContinuation?.resume(returning: Self.latency)
        latencyContinuation = nil
    }
    func connections() async throws -> ClashConnections {
        connectionsCalls += 1
        return Self.connections
    }
    func connectionsDetail() async throws -> ConnectionsPayload {
        connectionsDetailCalls += 1
        return previewConnections
    }
    func closeConnection(_ id: String) async throws {}
    func setProxyGroupForHarness(_ group: ProxyGroup) {
        currentProxyGroup = group
    }

    func proxyGroupSnapshotForHarness() -> ProxyGroup {
        currentProxyGroup
    }

    func proxyGroup() async throws -> ProxyGroup {
        proxyGroupCalls += 1
        if let onProxyGroup { return try await onProxyGroup() }
        return currentProxyGroup
    }
    func proxySelect(_ tag: String) async throws {
        proxySelectCalls += 1
        proxySelectTags.append(tag)
        if let onProxySelect { try await onProxySelect(tag) }
        if tag == "auto" {
            currentProxyGroup.auto = true
            currentProxyGroup.warning = ""
            if currentProxyGroup.selected.isEmpty
                || !currentProxyGroup.members.contains(where: { $0.tag == currentProxyGroup.selected }) {
                currentProxyGroup.selected = currentProxyGroup.members.first?.tag ?? ""
            }
        } else if currentProxyGroup.members.contains(where: { $0.tag == tag }) {
            currentProxyGroup.auto = false
            currentProxyGroup.selected = tag
            currentProxyGroup.warning = ""
        }
    }
    func keysGet() async throws -> [String] {
        keysGetCalls += 1
        return keys
    }
    func keysAdd(_ link: String) async throws { keys.append(link) }
    func keysAddConfig(_ config: String) async throws { keys.append(config) }
    func keysRemove(_ index: Int) async throws {
        if keys.indices.contains(index) { keys.remove(at: index) }
    }
    func keysRename(_ index: Int, _ name: String) async throws {
        guard keys.indices.contains(index) else { return }
        if keys[index].contains("[Interface]") { return }
        if let hash = keys[index].firstIndex(of: "#") {
            keys[index] = String(keys[index][..<hash]) + "#" + name
        } else {
            keys[index] += "#" + name
        }
    }
    func subList() async throws -> [Subscription] {
        subListCalls += 1
        return subscriptions
    }
    func subAdd(_ url: String) async throws {}
    func subRemove(_ url: String) async throws { subscriptions.removeAll { $0.url == url } }
    func subUpdate() async throws -> Int { 0 }
    func settingsGet() async throws -> Settings {
        didReadSettings = true
        return settings
    }
    func settingsSet(_ settings: Settings) async throws { self.settings = settings }
    func sysProxyStatus() async throws -> SysProxyStatus {
        didReadSystemProxy = true
        return currentSysProxyStatus
    }
    func sysProxyConfig() async throws -> String {
        didReadSystemProxyConfig = true
        return "[settings]\nmode = exclude\n\n[proxy]\nlocalhost = 127.0.0.1:1080\n"
    }
    func sysProxySet(mode: String) async throws {
        currentSysProxyStatus.mode = mode
        currentSysProxyStatus.savedMode = mode
        currentSysProxyStatus.pacServerUp = mode != "off"
        currentSysProxyStatus.pacURL = mode == "off" ? "" : "http://127.0.0.1:21080/proxy.pac"
    }
    func sysProxyImport(_ text: String) async throws {}
    func routingStatus() async throws -> RoutingStatus {
        didReadRouting = true
        return currentRoutingStatus
    }
    func routingImport(_ source: String) async throws {
        currentRoutingStatus.active = true
        currentRoutingStatus.source = source
        currentRoutingStatus.fresh = true
        currentRoutingStatus.lastError = ""
    }
    func routingRefresh() async throws {
        currentRoutingStatus.fresh = true
        currentRoutingStatus.lastError = ""
    }
    func routingRemove() async throws {
        currentRoutingStatus = .empty
    }
    func firewallList() async throws -> [FirewallRule] {
        firewallListCalls += 1
        return firewallRules
    }
    func firewallAdd(_ rule: FirewallRule) async throws -> FirewallRule {
        var added = rule
        if added.id.isEmpty { added.id = "fw-\(firewallRules.count + 1)" }
        firewallRules.append(added)
        return added
    }
    func firewallRemove(_ id: String) async throws {
        firewallRules.removeAll { $0.id == id }
    }

    func isReady(for section: Section) -> Bool {
        switch section {
        case .dashboard:
            return true
        case .proxies:
            return proxyGroupCalls > 0
        case .sysProxy:
            return didReadSystemProxy && didReadSystemProxyConfig
        case .routing:
            return didReadRouting
        #if !APPSTORE
        case .connections:
            return connectionsDetailCalls > 0 && firewallListCalls > 0
        case .apps:
            return appsReady()
        #endif
        case .keys:
            return keysGetCalls > 0 && subListCalls > 0
        #if !APPSTORE
        case .logs:
            return true
        #endif
        case .settings:
            return didReadSettings && didReadSystemProxy
        }
    }
}

// MARK: - Updater fixtures (deterministic, no live touch)

/// One of a handful of fixed updater states a capture or check can request.
private enum UpdateFixture {
    case available      // a verified release is on offer (popup)
    case downloading    // mid-install progress
    case failed         // installation failed
    case scheduled      // auto-install opted in with a daily window (settings)
    case settings       // up-to-date status, no popup (settings card)
}

/// In-memory `UpdateService`.
///
/// Never opens the control socket: it starts from a fixed `UpdateStatus` and
/// returns it (or a deterministic next step) for each verb. `configure`/
/// `later`/`skip` echo a mutated status so the UI can be driven end to end
/// without a daemon. It also has no UserDefaults side effects by itself; the
/// controller is instantiated with `UpdateController.fixtureDefaults()`.
///
/// The running build is 1.17.4 so the tray/popup offer is the next release,
/// 1.17.5, exactly like a freshly updated app would see.
@MainActor
private final class FixtureUpdateService: UpdateService {
    let currentVersion = "1.17.4"
    private(set) var presetStatus: UpdateStatus
    private(set) var verbs: [String] = []

    var previewWhatsNew: PendingWhatsNew { FixtureUpdateService.previewWhatsNew5 }

    /// Post-update modal on offer: represents the app having just relaunched
    /// into 1.17.5, so the capture shows the 1.17.5 notes and URL.
    static let previewWhatsNew5 = PendingWhatsNew(
        version: "1.17.5",
        releaseName: "Singctl 1.17.5",
        notes: offerNotes,
        releaseURL: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.17.5"
    )

    /// Notes shown after an *automatic* upgrade into 1.17.4. The body starts
    /// at the bullets (no `## What's new` heading) so the modal does not
    /// repeat its own title.
    static let whatsNew = PendingWhatsNew(
        version: "1.17.4",
        releaseName: "Singctl 1.17.4",
        notes: """
        - The tray "Open window", "Stop daemon" and "Start daemon" rows fill the popover and are clickable across the whole row.
        - Signed GitHub updates install from inside the app; Choose Later or Skip stays per release.
        """,
        releaseURL: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.17.4"
    )

    static let notes = whatsNew.notes

    /// The 1.17.5 offer body. Deliberately a little longer than the collapsed
    /// preview so a capture proves the third line is readable and the "Show
    /// more" affordance appears instead of a hard fade-out mid-sentence.
    static let offerNotes = """
    - The tray "Open window", "Stop daemon" and "Start daemon" rows now fill the popover and are clickable across the whole row.
    - Signed GitHub updates install from inside the app, and Choose Later or Skip stays per release.
    - Opt in to automatic installs, immediately or in a daily window.
    - The app relaunches itself and shows these notes once after updating.
    """

    init(preset: UpdateFixture) {
        switch preset {
        case .available:
            presetStatus = FixtureUpdateService.available
        case .downloading:
            presetStatus = FixtureUpdateService.downloading
        case .failed:
            presetStatus = FixtureUpdateService.failed
        case .scheduled:
            presetStatus = FixtureUpdateService.scheduled
        case .settings:
            presetStatus = FixtureUpdateService.upToDate
        }
    }

    private static let available = UpdateStatus(
        supported: true,
        currentVersion: "1.17.4",
        latestVersion: "1.17.5",
        available: true,
        releaseName: "Singctl 1.17.5",
        releaseNotes: offerNotes,
        releaseURL: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.17.5",
        publishedAt: "2026-12-27T18:00:00Z",
        assetName: "Singctl-1.17.5.pkg",
        assetSize: 18_940_000,
        token: "fixture-token",
        checkedAt: "2026-12-28T09:00:00Z",
        nextCheckAt: "2026-12-29T09:00:00Z",
        auto: .defaults
    )

    private static let upToDate = UpdateStatus(
        supported: true,
        currentVersion: "1.17.4",
        latestVersion: "1.17.4",
        available: false,
        releaseName: "Singctl 1.17.4",
        token: "fixture-token",
        checkedAt: "2026-12-28T09:00:00Z",
        nextCheckAt: "2026-12-29T09:00:00Z",
        auto: .defaults
    )

    private static let downloading = UpdateStatus(
        supported: true,
        currentVersion: "1.17.4",
        latestVersion: "1.17.5",
        available: true,
        releaseName: "Singctl 1.17.5",
        releaseNotes: notes,
        releaseURL: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.17.5",
        assetSize: 18_940_000,
        token: "fixture-token",
        checkedAt: "2026-12-28T09:00:00Z",
        installing: true,
        stage: "downloading",
        stageMessage: "Downloading the update… 62%",
        progress: 0.62,
        downloaded: 11_742_800,
        total: 18_940_000,
        canCancel: true
    )

    private static let failed = UpdateStatus(
        supported: true,
        currentVersion: "1.17.4",
        latestVersion: "1.17.5",
        available: true,
        releaseName: "Singctl 1.17.5",
        token: "fixture-token",
        checkedAt: "2026-12-28T09:00:00Z",
        stage: "failed",
        stageMessage: "The package signature could not be verified.",
        installError: "The package signature could not be verified."
    )

    private static let scheduled: UpdateStatus = {
        var s = upToDate
        s.auto = UpdateAutoSettings(enabled: true, mode: "window", start: "00:00", end: "06:00")
        return s
    }()

    func status() async throws -> UpdateStatus { record("UPDATE-STATUS"); return presetStatus }
    func check(manual: Bool) async throws -> UpdateStatus { record("UPDATE-CHECK"); return presetStatus }
    func install(version: String, token: String) async throws -> UpdateStatus {
        record("UPDATE-INSTALL"); return FixtureUpdateService.downloading
    }
    func cancel() async throws -> UpdateStatus {
        record("UPDATE-CANCEL")
        var s = presetStatus
        s.installing = false; s.stage = "idle"; s.progress = 0; s.canCancel = false; s.stageMessage = ""
        presetStatus = s
        return s
    }
    func configure(_ auto: UpdateAutoSettings) async throws -> UpdateStatus {
        record("UPDATE-CONFIGURE")
        var s = presetStatus; s.auto = auto; presetStatus = s; return s
    }
    func later(version: String) async throws -> UpdateStatus {
        record("UPDATE-LATER")
        var s = presetStatus
        s.laterVersion = version; s.laterUntil = "2026-12-29T09:00:00Z"; presetStatus = s
        return s
    }
    func skip(version: String) async throws -> UpdateStatus {
        record("UPDATE-SKIP")
        var s = presetStatus; s.skippedVersion = version; presetStatus = s; return s
    }

    private func record(_ verb: String) { verbs.append(verb) }
}

extension UpdateController {
    /// A disposable suite so the preview harness never writes production
    /// `update.*` keys (pending What's new, last check, shown marker).
    static func fixtureDefaults() -> UserDefaults {
        let suite = "com.singctl.preview.updates-checks"
        let defaults = UserDefaults(suiteName: suite) ?? .standard
        defaults.removePersistentDomain(forName: suite)
        return defaults
    }
}

extension SingctlPreviewMain {
    /// Pure, in-memory checks for the updater presentation rules and the
    /// controller's Later/Skip/install/What's-new flow. No daemon, socket,
    /// network or production defaults are touched.
    @MainActor
    static func runUpdateChecks() {
        // Presentation: available -> accent offer, OFF by default.
        let available = UpdateStatus(
            supported: true, currentVersion: "1.17.3", latestVersion: "1.17.4", available: true,
            releaseName: "Singctl 1.17.4", releaseNotes: "- a\n## b\n- c",
            releaseURL: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.17.4",
            publishedAt: "2026-12-27T18:00:00Z", assetSize: 18_940_000, token: "tok",
            auto: .defaults
        )
        precondition(UpdateAutoSettings.defaults.enabled == false, "Auto-install must default OFF")
        let offer = UpdatePresentation.make(status: available, isChecking: false)
        precondition(offer.headline == "Version 1.17.4 is available")
        precondition(offer.tone == .accent)

        // Progress clamps and formatting.
        var downloading = available
        downloading.installing = true
        downloading.stage = "downloading"
        downloading.progress = 1.4
        downloading.downloaded = 5_000_000
        downloading.total = 10_000_000
        precondition(UpdatePolicy.clampProgress(downloading.progress) == 1)
        precondition(UpdatePolicy.downloadProgressText(downloading) == "4.8 MB of 9.5 MB")
        precondition(UpdateStage.from(status: downloading) == .downloading)
        precondition(UpdateStage.from(status: downloading).isActive)

        // Failed stage surfaces the error and danger tone.
        var failed = available
        failed.stage = "failed"
        failed.installError = "signature mismatch"
        let failedPresentation = UpdatePresentation.make(status: failed, isChecking: false)
        precondition(failedPresentation.headline == "Update failed" && failedPresentation.tone == .danger)
        precondition(failedPresentation.detail == "signature mismatch")

        // Up-to-date tone is ok, not accent.
        var current = available
        current.available = false
        let upToDate = UpdatePresentation.make(status: current, isChecking: false)
        precondition(upToDate.tone == .ok)

        // Window labels + validation.
        precondition(UpdatePolicy.windowLabel(start: "0:0", end: "6:0") == "Every day, 00:00–06:00")
        precondition(UpdatePolicy.validateAuto(UpdateAutoSettings(enabled: true, mode: "window", start: "00:00", end: "00:00")) != nil)
        precondition(UpdatePolicy.validateAuto(UpdateAutoSettings(enabled: true, mode: "window", start: "22:00", end: "06:00")) == nil)
        precondition(UpdatePolicy.validateAuto(UpdateAutoSettings(enabled: true, mode: "every", start: "00:00", end: "06:00")) == nil)

        // Notes render as structured lines, markers stripped.
        let notes = UpdateNotes.lines("- one\n## Two\n**bold** body\n\n- three")
        precondition(notes.first?.kind == .bullet && notes.first?.text == "one")
        precondition(notes.contains { $0.kind == .heading && $0.text == "Two" })
        precondition(notes.contains { $0.kind == .body && $0.text == "bold body" })
        precondition(UpdateNotes.lines("- one\n\n\n").last?.kind != .spacer)

        // Popup gating: skipped/later suppressed by policy, available shown.
        let now = Date(timeIntervalSince1970: 1_766_000_000)
        precondition(UpdatePolicy.shouldPresentPopup(status: available, now: now))
        var skipped = available; skipped.skippedVersion = "1.17.4"
        precondition(!UpdatePolicy.shouldPresentPopup(status: skipped, now: now))
        var later = available
        later.laterVersion = "1.17.4"
        later.laterUntil = ISO8601DateFormatter().string(from: now.addingTimeInterval(3600))
        precondition(!UpdatePolicy.shouldPresentPopup(status: later, now: now))

        // Restricted release link only accepts the project's GitHub /releases/.
        precondition(UpdatePolicy.allowedReleaseURL(available.releaseURL) != nil)
        precondition(UpdatePolicy.allowedReleaseURL("https://evil.example/repo/releases/x") == nil)
        precondition(UpdatePolicy.allowedReleaseURL("http://github.com/ZeiZel/singctl-proxy/releases/x") == nil)

        // Controller flow through the in-memory service.
        runUpdateControllerChecks()
        print("Update presentation and controller checks passed")
    }

    @MainActor
    private static func runUpdateControllerChecks() {
        let suite = "com.singctl.preview.updates-checks"
        let defaults = UpdateController.fixtureDefaults()
        defer { defaults.removePersistentDomain(forName: suite) }

        // Drive one async controller step on the main run loop without
        // deadlocking: schedule the work, then pump the loop until done.
        func run(_ start: @escaping @MainActor () async -> Void) {
            var done = false
            Task { @MainActor in
                await start()
                done = true
            }
            let deadline = Date(timeIntervalSinceNow: 3)
            while !done, Date() < deadline {
                RunLoop.main.run(until: Date(timeIntervalSinceNow: 0.01))
            }
            precondition(done, "update controller step did not complete")
        }

        let running = FixtureUpdateService(preset: .available).currentVersion  // 1.17.4

        // Later -> popup dismissed for the session, service saw UPDATE-LATER.
        let laterService = FixtureUpdateService(preset: .available)
        let laterController = UpdateController(
            service: laterService, defaults: defaults, currentVersion: { running }
        )
        laterController.setStatusForHarness(laterService.presetStatus)
        run { await laterController.later() }
        precondition(laterService.verbs.contains("UPDATE-LATER"))
        precondition(!laterController.showPopup)

        // Skip -> service saw UPDATE-SKIP.
        let skipService = FixtureUpdateService(preset: .available)
        let skipController = UpdateController(service: skipService, defaults: defaults, currentVersion: { running })
        skipController.setStatusForHarness(skipService.presetStatus)
        run { await skipController.skip() }
        precondition(skipService.verbs.contains("UPDATE-SKIP"))

        // installNow -> UPDATE-INSTALL and a pending What's new marker for the
        // offered release (1.17.5) written to the fixture suite only.
        defaults.removeObject(forKey: UpdateController.shownWhatsNewKey)
        let installService = FixtureUpdateService(preset: .available)
        let installController = UpdateController(service: installService, defaults: defaults, currentVersion: { running })
        installController.setStatusForHarness(installService.presetStatus)
        run { await installController.installNow() }
        precondition(installService.verbs.contains("UPDATE-INSTALL"))
        precondition(UpdateController.loadPendingWhatsNew(from: defaults)?.version == "1.17.5")

        // After the app restarts into 1.17.5, the pending notes are shown once.
        let whatsNewController = UpdateController(
            service: FixtureUpdateService(preset: .available), defaults: defaults,
            currentVersion: { "1.17.5" }
        )
        whatsNewController.presentPendingWhatsNewIfNeeded()
        precondition(whatsNewController.whatsNew?.version == "1.17.5")
        let shownTwice = UpdateController(
            service: FixtureUpdateService(preset: .available), defaults: defaults,
            currentVersion: { "1.17.5" }
        )
        shownTwice.presentPendingWhatsNewIfNeeded()
        precondition(shownTwice.whatsNew == nil, "What's new must show only once per version")

        // Auto-install OFF by default; configure echoes a scheduled window.
        let autoService = FixtureUpdateService(preset: .available)
        let autoController = UpdateController(service: autoService, defaults: defaults, currentVersion: { running })
        autoController.setStatusForHarness(autoService.presetStatus)
        precondition(autoController.autoSettings.enabled == false)
        run {
            autoController.setAutoSettings(
                UpdateAutoSettings(enabled: true, mode: "window", start: "00:00", end: "06:00")
            )
            // Give the in-flight configure Task a tick to apply.
            var spins = 0
            while !autoService.verbs.contains("UPDATE-CONFIGURE"), spins < 80 {
                try? await Task.sleep(nanoseconds: 5_000_000)
                spins += 1
            }
        }
        precondition(autoService.verbs.contains("UPDATE-CONFIGURE"))
        precondition(autoController.autoSettings.mode == "window")

        // Auto (no-Click) upgrade: the offer is gone (available false) but the
        // daemon confirms 1.17.4 was installed. The modal must appear once,
        // deduped by the shared shown-version marker, on the very first status.
        defaults.removeObject(forKey: UpdateController.shownWhatsNewKey)
        let confirmedStatus = UpdateStatus(
            supported: true, currentVersion: "1.17.4", latestVersion: "1.17.4",
            available: false, confirmedVersion: "1.17.4",
            confirmedReleaseName: "Singctl 1.17.4",
            confirmedReleaseNotes: "- auto upgrade landed",
            confirmedReleaseURL: "https://github.com/ZeiZel/singctl-proxy/releases/tag/v1.17.4",
            upgradePending: false, upgradeFailed: false
        )
        let autoConfirm = UpdateController(
            service: FixtureUpdateService(preset: .available), defaults: defaults,
            currentVersion: { "1.17.4" }
        )
        autoConfirm.setStatusForHarness(confirmedStatus)
        precondition(autoConfirm.whatsNew?.version == "1.17.4",
                    "Auto upgrade must show What's new once after restart")
        autoConfirm.dismissWhatsNew()
        autoConfirm.setStatusForHarness(confirmedStatus)
        precondition(autoConfirm.whatsNew == nil, "Auto upgrade notes must not reappear")

        // A failed auto upgrade never shows notes.
        var failedConfirm = confirmedStatus
        failedConfirm.upgradeFailed = true
        let failController = UpdateController(
            service: FixtureUpdateService(preset: .available), defaults: defaults,
            currentVersion: { "1.17.4" }
        )
        failController.setStatusForHarness(failedConfirm)
        precondition(failController.whatsNew == nil)

        // Confirmed version that is not the running build (still pending a
        // relaunch) must not show notes yet.
        let pendingController = UpdateController(
            service: FixtureUpdateService(preset: .available), defaults: defaults,
            currentVersion: { "1.17.3" }
        )
        pendingController.setStatusForHarness(confirmedStatus)
        precondition(pendingController.whatsNew == nil)
    }
}
