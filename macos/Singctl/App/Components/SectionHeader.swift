// SectionHeader.swift
//
// The single screen title row: big title, optional secondary subtitle, and
// optional trailing accessory (e.g. a Refresh action).

import SwiftUI

struct SectionHeader<Accessory: View>: View {
    private let title: String
    private let subtitle: String?
    private let accessory: Accessory

    init(title: String, subtitle: String? = nil, @ViewBuilder accessory: () -> Accessory) {
        self.title = title
        self.subtitle = subtitle
        self.accessory = accessory()
    }

    var body: some View {
        HStack(alignment: .center, spacing: Spacing.md) {
            VStack(alignment: .leading, spacing: 5) {
                Text(title)
                    .font(.appTitle)
                    .foregroundStyle(Color.sText)
                if let subtitle {
                    Text(subtitle)
                        .font(.appSecondary)
                        .foregroundStyle(Color.sTextDim)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: 12)
            accessory
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

extension SectionHeader where Accessory == EmptyView {
    init(title: String, subtitle: String? = nil) {
        self.init(title: title, subtitle: subtitle, accessory: { EmptyView() })
    }
}
