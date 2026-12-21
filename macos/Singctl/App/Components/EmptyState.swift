// EmptyState.swift
//
// Quiet centered placeholder for an empty table/list/chart.

import SwiftUI

struct EmptyState: View {
    let text: String
    var symbol: String?

    init(text: String, symbol: String? = nil) {
        self.text = text
        self.symbol = symbol
    }

    var body: some View {
        VStack(spacing: Spacing.sm) {
            if let symbol {
                Image(systemName: symbol)
                    .font(.system(size: 22, weight: .medium))
                    .foregroundStyle(Color.sTextFaint)
            }
            Text(text)
                .font(.appSecondary)
                .foregroundStyle(Color.sTextDim)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
        }
        .frame(maxWidth: .infinity, minHeight: 84)
        .padding(Spacing.md)
    }
}
