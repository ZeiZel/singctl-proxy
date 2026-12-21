// Card.swift
//
// Solid rounded panel every screen builds on: white/dark surface, 1 pt
// border, 16 pt corners, 24 pt padding, optional title row with accessory.

import SwiftUI

struct Card<Content: View, Accessory: View>: View {
    private let title: String?
    private let accessory: Accessory
    private let content: Content

    init(
        title: String? = nil,
        @ViewBuilder accessory: () -> Accessory,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.accessory = accessory()
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Spacing.md) {
            if title != nil || Accessory.self != EmptyView.self {
                HStack(alignment: .center, spacing: Spacing.md) {
                    if let title {
                        Text(title)
                            .font(.appHeading)
                            .foregroundStyle(Color.sText)
                    }
                    Spacer(minLength: 8)
                    accessory
                }
            }
            content
        }
        .padding(Spacing.cardPad)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Color.sPanel, in: RoundedRectangle(cornerRadius: Radius.card, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: Radius.card, style: .continuous)
                .strokeBorder(Color.sBorder, lineWidth: 1)
        )
    }
}

extension Card where Accessory == EmptyView {
    init(title: String? = nil, @ViewBuilder content: () -> Content) {
        self.init(title: title, accessory: { EmptyView() }, content: content)
    }
}
