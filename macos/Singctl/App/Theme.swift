// Theme.swift
//
// The design system's tokens: palette, spacing/radius scale, typography, and
// small formatting helpers shared by every screen. The semantic `s*` colors
// resolve from the Light/Dark hex pairs below using the effective appearance,
// so the app follows the user's System/Light/Dark selection without relying
// on system accent/background colors.

import SwiftUI
import AppKit

extension NSColor {
    convenience init(hex: Int) {
        let r = CGFloat((hex >> 16) & 0xFF) / 255
        let g = CGFloat((hex >> 8) & 0xFF) / 255
        let b = CGFloat(hex & 0xFF) / 255
        self.init(srgbRed: r, green: g, blue: b, alpha: 1)
    }
}

extension Color {

    init(hex: String) {
        var s = hex.trimmingCharacters(in: .whitespacesAndNewlines)
        s.removeAll { $0 == "#" }
        var v: UInt64 = 0
        Scanner(string: s).scanHexInt64(&v)
        let r, g, b, a: UInt64
        switch s.count {
        case 8:
            (r, g, b, a) = ((v >> 24) & 0xFF, (v >> 16) & 0xFF, (v >> 8) & 0xFF, v & 0xFF)
        default:
            (r, g, b, a) = ((v >> 16) & 0xFF, (v >> 8) & 0xFF, v & 0xFF, 0xFF)
        }
        self.init(
            .sRGB,
            red: Double(r) / 255, green: Double(g) / 255, blue: Double(b) / 255,
            opacity: Double(a) / 255
        )
    }

    /// Builds an appearance-adaptive color from light/dark hex values.
    static func dyn(light: Int, dark: Int) -> Color {
        Color(nsColor: NSColor(name: nil) { appearance in
            appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
                ? NSColor(hex: dark)
                : NSColor(hex: light)
        })
    }

    // MARK: - Design 1.17.0 palette

    static let sCanvas = Color.dyn(light: 0xF5F7FB, dark: 0x10141B)
    static let sBg = sCanvas
    static let sSidebar = Color.dyn(light: 0xECF0F6, dark: 0x151B24)
    static let sPanel = Color.dyn(light: 0xFFFFFF, dark: 0x1A222E)
    static let sPanelRaised = sPanel
    static let sSoft = Color.dyn(light: 0xEDF2F8, dark: 0x222E3D)
    static let sBgSoft = sSoft
    static let sBorder = Color.dyn(light: 0xDFE5ED, dark: 0x2B3746)
    static let sText = Color.dyn(light: 0x172239, dark: 0xF2F6FA)
    static let sTextDim = Color.dyn(light: 0x53647B, dark: 0xA2B2C4)
    static let sTextFaint = Color.dyn(light: 0x7B899D, dark: 0x7E8DA2)

    static let sAccent = Color.dyn(light: 0x225BC1, dark: 0x87B4FF)
    static let sAccentSoft = sAccent.opacity(0.14)
    static let sSelected = Color.dyn(light: 0xD6E5FF, dark: 0x233D60)
    static let sPrimary = Color.dyn(light: 0x295FCD, dark: 0x396BD5)

    static let sOk = Color.dyn(light: 0x007F70, dark: 0x48D4B1)
    static let sUpload = Color.dyn(light: 0x386DDE, dark: 0x80ABFF)
    static let sWarn = Color.dyn(light: 0x935207, dark: 0xE7B36A)
    static let sDanger = Color.dyn(light: 0xB73338, dark: 0xF08A8F)
}

// MARK: - Tone

enum Tone {
    case `default`, dim, accent, ok, warn, danger, upload

    var color: Color {
        switch self {
        case .default: return .sText
        case .dim: return .sTextDim
        case .accent: return .sAccent
        case .ok: return .sOk
        case .warn: return .sWarn
        case .danger: return .sDanger
        case .upload: return .sUpload
        }
    }
}

// MARK: - Metrics

enum Spacing {
    static let xs: CGFloat = 4
    static let sm: CGFloat = 8
    static let md: CGFloat = 16
    static let lg: CGFloat = 24
    static let xl: CGFloat = 32
    static let xxl: CGFloat = 48
    /// Inner padding of `Card` (between the card edge and its content).
    static let cardPad: CGFloat = 24
    /// Standard screen gutter and card-to-card gap.
    static let screen: CGFloat = 30
    static let cardGap: CGFloat = 18
}

enum Radius {
    static let sm: CGFloat = 8
    static let md: CGFloat = 9
    static let card: CGFloat = 16
    static let action: CGFloat = 9
}

// MARK: - Typography

extension Font {
    static let appTitle = Font.system(size: 26, weight: .semibold)
    static let appHeading = Font.system(size: 18, weight: .semibold)
    static let appHeadline = Font.system(size: 15, weight: .semibold)
    static let appValue = Font.system(size: 18, weight: .semibold).monospacedDigit()
    static let appBody = Font.system(size: 14)
    static let appSecondary = Font.system(size: 13)
    static let appCaption = Font.system(size: 12)
}

// MARK: - Scene modifier

/// Root-level hook for app-wide tint and the user's System/Light/Dark choice.
/// System passes `nil`, which keeps an outer `preferredColorScheme` (the
/// preview harness's `--appearance`) in control.
struct AppTheme: ViewModifier {
    @ObservedObject private var prefs = AppPreferences.shared

    func body(content: Content) -> some View {
        // Single modifier chain: branching on the optional scheme would give
        // the root a different structural identity when toggling System ↔
        // explicit appearance and drop unsaved state/navigation. An outer
        // `preferredColorScheme` (PreviewHarness --appearance) still wins.
        content
            .tint(Color.sAccent)
            .preferredColorScheme(prefs.preferredColorScheme)
    }
}

extension View {
    func appTheme() -> some View { modifier(AppTheme()) }
}

// MARK: - Control styling helpers

extension View {
    /// Solid rounded input surface used by text fields and editors.
    func softFieldSurface(cornerRadius: CGFloat = Radius.md) -> some View {
        self
            .background(Color.sSoft, in: RoundedRectangle(cornerRadius: cornerRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(Color.sBorder, lineWidth: 1)
            )
    }
}

// MARK: - Formatting helpers

enum ByteFormat {
    private static let units = ["B", "KB", "MB", "GB", "TB", "PB"]

    static func bytes(_ value: Int64) -> String {
        var v = Double(value)
        var unitIndex = 0
        while v >= 1024, unitIndex < units.count - 1 {
            v /= 1024
            unitIndex += 1
        }
        let decimals = (unitIndex == 0) ? 0 : 1
        return String(format: "%.\(decimals)f %@", v, units[unitIndex])
    }

    static func rate(_ value: Double) -> String {
        bytes(Int64(value.rounded())) + "/s"
    }
}

enum DurationFormat {
    static func short(_ seconds: TimeInterval) -> String {
        guard seconds.isFinite, seconds >= 0 else { return "—" }
        let total = Int(seconds)
        let h = total / 3600
        let m = (total % 3600) / 60
        let s = total % 60
        if h > 0 { return String(format: "%dh %02dm", h, m) }
        if m > 0 { return String(format: "%dm %02ds", m, s) }
        return "\(s)s"
    }
}

// MARK: - App version

extension Bundle {
    /// The app's marketing version (CFBundleShortVersionString), shown in the
    /// sidebar footer and Settings → About.
    var appVersion: String {
        #if SCREENSHOT_HARNESS
        // Keep the command-line fixture legible without a shipping app bundle.
        // This matches App/Info.plist and project.yml (MARKETING_VERSION).
        return "1.17.3"
        #else
        infoDictionary?["CFBundleShortVersionString"] as? String ?? "—"
        #endif
    }
}
