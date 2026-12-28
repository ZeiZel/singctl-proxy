// AppButton.swift
//
// Consistent solid rounded action buttons: primary blue, soft secondary
// (ghost), and danger. Loading keeps the label and shows a compact spinner.

import SwiftUI

struct AppButton: View {
    enum Kind { case primary, danger, ghost }

    let title: String
    var kind: Kind = .primary
    var icon: String?
    var isLoading: Bool = false
    var disabled: Bool = false
    var fullWidth: Bool = false
    let action: () -> Void

    init(
        _ title: String, kind: Kind = .primary, icon: String? = nil,
        isLoading: Bool = false, disabled: Bool = false, fullWidth: Bool = false,
        action: @escaping () -> Void
    ) {
        self.title = title
        self.kind = kind
        self.icon = icon
        self.isLoading = isLoading
        self.disabled = disabled
        self.fullWidth = fullWidth
        self.action = action
    }

    private var isDisabled: Bool { disabled || isLoading }

    var body: some View {
        Button(role: kind == .danger ? .destructive : nil, action: action) {
            labelContent
        }
        .buttonStyle(AppButtonStyle(kind: kind, fullWidth: fullWidth))
        .disabled(isDisabled)
        .opacity(isDisabled ? 0.55 : 1)
        .help(title)
    }

    @ViewBuilder
    private var labelContent: some View {
        if isLoading {
            HStack(spacing: Spacing.sm) {
                ProgressView().controlSize(.small).tint(foreground)
                Text(title).font(.appSecondary.weight(.medium))
            }
        } else if let icon {
            Label(title, systemImage: icon)
                .font(.appSecondary.weight(.medium))
                .labelStyle(.titleAndIcon)
        } else {
            Text(title).font(.appSecondary.weight(.medium))
        }
    }

    private var foreground: Color {
        switch kind {
        case .primary: return .white
        case .ghost: return .sAccent
        case .danger: return .sDanger
        }
    }
}

private struct AppButtonStyle: ButtonStyle {
    let kind: AppButton.Kind
    let fullWidth: Bool
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .foregroundStyle(foreground)
            .padding(.horizontal, 12)
            .frame(maxWidth: fullWidth ? .infinity : nil, minHeight: 34)
            .background(background.opacity(configuration.isPressed ? 0.78 : 1),
                        in: RoundedRectangle(cornerRadius: Radius.action, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: Radius.action, style: .continuous)
                    .strokeBorder(border.opacity(isEnabled ? 1 : 0.6), lineWidth: 1)
            )
            .contentShape(RoundedRectangle(cornerRadius: Radius.action, style: .continuous))
    }

    private var foreground: Color {
        switch kind {
        case .primary: return .white
        case .ghost: return .sAccent
        case .danger: return .sDanger
        }
    }

    private var background: Color {
        switch kind {
        case .primary: return .sPrimary
        case .ghost: return .sSoft
        case .danger: return Color.sDanger.opacity(0.10)
        }
    }

    private var border: Color {
        switch kind {
        case .primary: return .clear
        case .ghost: return .sBorder
        case .danger: return Color.sDanger.opacity(0.25)
        }
    }
}
