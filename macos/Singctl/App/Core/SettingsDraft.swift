import Foundation

/// Pure snapshot and validation rules used by SettingsScreen.
///
/// Local listen ports: the daemon treats `SocksPort: 0` as "use the defaults"
/// — SOCKS 1080 and HTTP 2080 (see internal/singbox/generate.go and
/// internal/app/executor.go SetSocksPort). Any non-zero SOCKS port makes the
/// HTTP proxy follow at SOCKS+1. Because the HTTP port lives at SOCKS+1, an
/// explicit custom SOCKS port is allowed only in 1...65534 (so HTTP stays in
/// range). The UI keeps the wire value `0` for "default ports" instead of
/// writing `1080`, which avoids silently moving HTTP from its real default
/// 2080 to 1081.
enum SettingsDraft {
    static let defaultSocksPort = 1080
    static let defaultHTTPPort = 2080
    /// Largest explicit SOCKS port that still leaves HTTP (= SOCKS+1) valid.
    static let maxCustomSocksPort = 65534

    /// The SOCKS port the daemon actually listens on for a given wire value.
    static func effectiveSocksPort(_ wire: Int) -> Int {
        wire == 0 ? defaultSocksPort : wire
    }

    /// The HTTP proxy port the daemon actually listens on for a given wire
    /// value (HTTP follows SOCKS at +1).
    static func effectiveHTTPPort(_ wire: Int) -> Int {
        wire == 0 ? defaultHTTPPort : wire + 1
    }

    /// True when the wire value means "use the defaults" (0).
    static func usesDefaultPorts(_ wire: Int) -> Bool {
        wire == 0
    }

    static func normalized(_ settings: Settings) -> Settings {
        var result = settings
        result.autostartMode = settings.autostartMode ?? "off"
        result.vpnFailClosed = settings.vpnFailClosed ?? false
        return result
    }

    static func isDirty(draft: Settings, applied: Settings) -> Bool {
        normalized(draft) != normalized(applied)
    }

    /// Legacy whole-port rule (1...65535) retained for any caller that is not
    /// aware of the HTTP=SOCKS+1 constraint.
    static func validPort(_ text: String) -> Bool {
        guard let value = Int(text.trimmingCharacters(in: .whitespaces)) else { return false }
        return (1...65535).contains(value)
    }

    /// Whether an explicit custom SOCKS port is acceptable: a whole number in
    /// 1...65534 so that the HTTP port at +1 stays within 2...65535.
    static func validCustomSocksPort(_ text: String) -> Bool {
        guard let value = Int(text.trimmingCharacters(in: .whitespaces)) else { return false }
        return (1...maxCustomSocksPort).contains(value)
    }

    static func validTolerance(_ text: String) -> Bool {
        guard let value = Int(text.trimmingCharacters(in: .whitespaces)) else { return false }
        return value >= 0
    }

    static func hasPortConflict(socksPort: String, clashEnabled: Bool, clashAddress: String) -> Bool {
        guard let socks = Int(socksPort.trimmingCharacters(in: .whitespaces)), clashEnabled,
              let part = clashAddress.split(separator: ":").last,
              let clash = Int(part) else { return false }
        return socks == clash
    }

    /// Conflict check across the effective SOCKS *and* HTTP (SOCKS+1) ports of
    /// a custom port pair against the Clash API address. Returns the offending
    /// port when either collides, otherwise nil. Parsing is bounded so a very
    /// long text field can never overflow `Int` (which would trap in `+`).
    static func customPortConflict(
        socksPort: String, clashEnabled: Bool, clashAddress: String
    ) -> Int? {
        guard clashEnabled else { return nil }
        let trimmed = socksPort.trimmingCharacters(in: .whitespaces)
        // A valid custom SOCKS port is at most 5 digits; anything longer is
        // not a number we would ever send, so skip conflict detection safely.
        guard !trimmed.isEmpty, trimmed.count <= 5,
              let socks = Int(trimmed), (1...maxCustomSocksPort).contains(socks) else {
            return nil
        }
        guard let part = clashAddress.split(separator: ":").last,
              part.count <= 5, let clash = Int(part) else { return nil }
        if socks == clash { return socks }
        if socks + 1 == clash { return socks + 1 }
        return nil
    }
}
