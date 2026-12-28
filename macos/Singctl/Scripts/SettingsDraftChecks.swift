import Foundation

@main
struct SettingsDraftChecks {
    static func main() {
        let baseline = Settings(socksPort: 1080, clashEnabled: false, clashAddr: "127.0.0.1:9090",
                                urlTestURL: "https://example.test", urlTestInterval: "3m",
                                urlTestTolerance: 50, saveProfile: false, autostartMode: nil)
        let normalized = SettingsDraft.normalized(baseline)
        precondition(normalized.autostartMode == "off")
        precondition(normalized.vpnFailClosed == false)
        precondition(!SettingsDraft.isDirty(draft: normalized, applied: baseline))
        precondition(SettingsDraft.validPort("1") && SettingsDraft.validPort("65535"))
        precondition(!SettingsDraft.validPort("0") && !SettingsDraft.validPort("65536") && !SettingsDraft.validPort("nope"))
        precondition(SettingsDraft.validTolerance("0") && SettingsDraft.validTolerance("50"))
        precondition(!SettingsDraft.validTolerance("-1") && !SettingsDraft.validTolerance("bad"))
        precondition(SettingsDraft.hasPortConflict(socksPort: "9090", clashEnabled: true, clashAddress: "127.0.0.1:9090"))
        precondition(!SettingsDraft.hasPortConflict(socksPort: "1080", clashEnabled: true, clashAddress: "127.0.0.1:9090"))
        var changed = normalized
        changed.socksPort = 1081
        precondition(SettingsDraft.isDirty(draft: changed, applied: normalized))
        changed = normalized
        precondition(!SettingsDraft.isDirty(draft: changed, applied: normalized))
        changed.vpnFailClosed = true
        precondition(SettingsDraft.isDirty(draft: changed, applied: normalized))

        // Default-port sentinel: wire 0 means SOCKS 1080 / HTTP 2080.
        precondition(SettingsDraft.usesDefaultPorts(0))
        precondition(!SettingsDraft.usesDefaultPorts(1080))
        precondition(SettingsDraft.effectiveSocksPort(0) == 1080)
        precondition(SettingsDraft.effectiveHTTPPort(0) == 2080)
        precondition(SettingsDraft.effectiveSocksPort(1090) == 1090)
        precondition(SettingsDraft.effectiveHTTPPort(1090) == 1091)

        // Custom SOCKS is 1...65534 so HTTP (=SOCKS+1) stays valid.
        precondition(SettingsDraft.validCustomSocksPort("1"))
        precondition(SettingsDraft.validCustomSocksPort("65534"))
        precondition(!SettingsDraft.validCustomSocksPort("65535"))
        precondition(!SettingsDraft.validCustomSocksPort("0"))
        precondition(!SettingsDraft.validCustomSocksPort("-5"))
        precondition(!SettingsDraft.validCustomSocksPort("nope"))

        // Default-port "on" state must not look dirty against a wire-0 daemon.
        let defaultWire = Settings(socksPort: 0, clashEnabled: false, clashAddr: "127.0.0.1:9090",
                                   urlTestURL: "https://example.test", urlTestInterval: "3m",
                                   urlTestTolerance: 50, saveProfile: false, autostartMode: "off")
        precondition(!SettingsDraft.isDirty(draft: defaultWire, applied: defaultWire))
        // The common historical bug: 1080 written for "default" moved HTTP to
        // 2081. 0 and 1080 are different wire values, so this stays dirty.
        var drifted = defaultWire
        drifted.socksPort = 1080
        precondition(SettingsDraft.isDirty(draft: drifted, applied: defaultWire))

        // Conflict detection covers both the SOCKS port and HTTP (SOCKS+1).
        precondition(SettingsDraft.customPortConflict(socksPort: "9090", clashEnabled: true,
                                                      clashAddress: "127.0.0.1:9090") == 9090)
        precondition(SettingsDraft.customPortConflict(socksPort: "9089", clashEnabled: true,
                                                      clashAddress: "127.0.0.1:9090") == 9090)
        precondition(SettingsDraft.customPortConflict(socksPort: "1090", clashEnabled: true,
                                                      clashAddress: "127.0.0.1:9090") == nil)
        precondition(SettingsDraft.customPortConflict(socksPort: "9090", clashEnabled: false,
                                                      clashAddress: "127.0.0.1:9090") == nil)

        print("SettingsDraft checks passed")
    }
}
