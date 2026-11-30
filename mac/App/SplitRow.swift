// SPDX-License-Identifier: GPL-2.0-or-later
import SwiftUI

/// Two views side by side that share the width in a fixed ratio, each as tall as the taller.
///
/// A `Grid` whose cells span several of twelve columns cannot do this for cards: a card takes
/// all the width it is offered, the grid then has no column to measure, and it grows wider than
/// the window, with every card's words pushed off its edges.
struct SplitRow: Layout {
    /// The part of the width the first view gets, between 0 and 1.
    var leadingShare: CGFloat
    var spacing: CGFloat = 16

    private func widths(in width: CGFloat) -> [CGFloat] {
        let room = max(0, width - spacing)
        return [room * leadingShare, room * (1 - leadingShare)]
    }

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        // Asked for its own width, it is as wide as the two as they would like to be.
        let width = proposal.width ?? subviews.map { $0.sizeThatFits(.unspecified).width }.reduce(spacing, +)
        let heights = zip(subviews, widths(in: width)).map { subview, width in
            subview.sizeThatFits(ProposedViewSize(width: width, height: nil)).height
        }
        return CGSize(width: width, height: heights.max() ?? 0)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        var x = bounds.minX
        for (subview, width) in zip(subviews, widths(in: bounds.width)) {
            subview.place(
                at: CGPoint(x: x, y: bounds.minY),
                proposal: ProposedViewSize(width: width, height: bounds.height))
            x += width + spacing
        }
    }
}
