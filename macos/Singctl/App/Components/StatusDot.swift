// StatusDot.swift
//
// The small status dot used in the sidebar footer and popover.

import SwiftUI

struct StatusDot: View {
    let on: Bool
    var size: CGFloat = 8

    init(on: Bool, size: CGFloat = 8) {
        self.on = on
        self.size = size
    }

    var body: some View {
        Circle()
            .fill(on ? Color.sOk : Color.sTextFaint)
            .frame(width: size, height: size)
            .accessibilityHidden(true)
    }
}
