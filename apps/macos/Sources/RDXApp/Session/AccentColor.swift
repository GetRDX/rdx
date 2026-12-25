import AppKit
import RDXCore
import SwiftUI

extension Color {
    /// RDX's accent, the look palette's own whatever accent the system has: the colour of a
    /// session toast's action. It follows the system's light or dark appearance.
    static let rdxAccent: Color = {
        let light = palette(dark: false).accent
        let dark = palette(dark: true).accent
        return Color(nsColor: NSColor(name: nil) { appearance in
            let isDark = appearance.bestMatch(from: [.aqua, .darkAqua]) == .darkAqua
            let rgb = isDark ? dark : light
            return NSColor(
                srgbRed: CGFloat((rgb >> 16) & 0xFF) / 255,
                green: CGFloat((rgb >> 8) & 0xFF) / 255,
                blue: CGFloat(rgb & 0xFF) / 255,
                alpha: 1
            )
        })
    }()

    /// High-contrast accent link colour for always-dark translucent session overlays (toasts).
    static let rdxAccentOnDark: Color = {
        let rgb = palette(dark: true).accentText
        return Color(
            red: Double((rgb >> 16) & 0xFF) / 255,
            green: Double((rgb >> 8) & 0xFF) / 255,
            blue: Double(rgb & 0xFF) / 255
        )
    }()
}
