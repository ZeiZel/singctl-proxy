// PillToggle.swift
//
// A labeled switch row: label (+ optional caption) leading, switch pinned to
// the trailing edge. The switch uses explicit design-palette fills so its on
// and off states stay clearly distinguishable in both Light and Dark themes.

import SwiftUI

struct PillToggle: View {
    let label: String
    var sub: String?
    @Binding var isOn: Bool

    init(_ label: String, isOn: Binding<Bool>, sub: String? = nil) {
        self.label = label
        self._isOn = isOn
        self.sub = sub
    }

    var body: some View {
        Toggle(isOn: $isOn) {
            VStack(alignment: .leading, spacing: 3) {
                Text(label)
                    .font(.appBody.weight(.medium))
                    .foregroundStyle(Color.sText)
                if let sub {
                    Text(sub)
                        .font(.appCaption)
                        .foregroundStyle(Color.sTextDim)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .toggleStyle(TrailingSwitchToggleStyle(label: label, hint: sub))
    }
}

private struct TrailingSwitchToggleStyle: ToggleStyle {
    let label: String
    let hint: String?
    @Environment(\.isEnabled) private var isEnabled

    func makeBody(configuration: Configuration) -> some View {
        HStack(alignment: .center, spacing: Spacing.md) {
            configuration.label
                .accessibilityHidden(true)
            Spacer(minLength: 12)
            Button {
                configuration.isOn.toggle()
            } label: {
                ZStack(alignment: configuration.isOn ? .trailing : .leading) {
                    Capsule(style: .continuous)
                        .fill(configuration.isOn ? Color.sPrimary : Color.sTextDim.opacity(0.38))
                        .frame(width: 44, height: 25)
                        .overlay(
                            Capsule(style: .continuous)
                                .strokeBorder(
                                    configuration.isOn ? Color.sPrimary : Color.sBorder,
                                    lineWidth: 1
                                )
                        )
                    Circle()
                        .fill(Color.white)
                        .frame(width: 19, height: 19)
                        .padding(3)
                        .shadow(color: Color.black.opacity(0.12), radius: 1, y: 1)
                }
                .frame(width: 44, height: 25)
                .contentShape(Capsule())
                .animation(.easeInOut(duration: 0.15), value: configuration.isOn)
            }
            .buttonStyle(.plain)
            .disabled(!isEnabled)
            .opacity(isEnabled ? 1 : 0.55)
            .accessibilityHidden(true)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityRepresentation {
            Toggle(isOn: configuration.$isOn) {
                Text(label)
            }
            .accessibilityHint(Text(hint ?? ""))
        }
    }
}
