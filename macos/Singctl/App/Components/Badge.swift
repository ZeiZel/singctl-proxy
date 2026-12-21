// Badge.swift
//
// Small rounded-pill label for statuses/counts, tinted via `Tone`.

import SwiftUI

struct Badge: View {
    let text: String
    var tone: Tone = .dim
    var dot: Bool = false

    init(text: String, tone: Tone = .dim, dot: Bool = false) {
        self.text = text
        self.tone = tone
        self.dot = dot
    }

    var body: some View {
        HStack(spacing: 6) {
            if dot {
                Circle()
                    .fill(tone.color)
                    .frame(width: 7, height: 7)
                    .accessibilityHidden(true)
            }
            Text(text)
                .font(.appCaption.weight(.medium))
                .lineLimit(1)
        }
        .foregroundStyle(tone.color)
        .padding(.horizontal, 9)
        .padding(.vertical, 4)
        .background(tone.color.opacity(0.12), in: Capsule())
        .overlay(Capsule().strokeBorder(tone.color.opacity(0.22), lineWidth: 1))
        .fixedSize(horizontal: true, vertical: false)
    }
}
