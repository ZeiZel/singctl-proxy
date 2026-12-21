// StatTile.swift
//
// A compact label / value / optional sub-line stat used by summary cards.

import SwiftUI

struct StatTile: View {
    let label: String
    let value: String
    var sub: String?
    var tone: Tone = .default

    init(label: String, value: String, sub: String? = nil, tone: Tone = .default) {
        self.label = label
        self.value = value
        self.sub = sub
        self.tone = tone
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 5) {
            Text(label)
                .font(.appCaption)
                .foregroundStyle(Color.sTextDim)
            Text(value)
                .font(.appValue)
                .foregroundStyle(tone == .default ? Color.sText : tone.color)
                .monospacedDigit()
                .lineLimit(2)
                .fixedSize(horizontal: false, vertical: true)
            if let sub {
                Text(sub)
                    .font(.appCaption)
                    .foregroundStyle(Color.sTextFaint)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}
