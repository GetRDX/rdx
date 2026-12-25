import SwiftUI

// MARK: The session window

// The session window's chrome floats over the remote desktop's picture, where glass is what
// lets the picture show through: these stay Liquid Glass on macOS 26 and later, and the
// system's materials before it.
extension View {
    /// The surface of a panel over the picture: glass on macOS 26, a material before it.
    @ViewBuilder
    func glassSurface(radius: CGFloat, tint: Color? = nil, interactive: Bool = false) -> some View {
        let shape = RoundedRectangle(cornerRadius: radius, style: .continuous)
        #if compiler(>=6.2)
        if #available(macOS 26, *) {
            self.glassEffect(Self.glass(tint: tint, interactive: interactive), in: shape)
        } else {
            materialSurface(shape: shape, tint: tint)
        }
        #else
        materialSurface(shape: shape, tint: tint)
        #endif
    }

    /// A capsule of glass, for the pill.
    @ViewBuilder
    func glassCapsule(tint: Color? = nil) -> some View {
        #if compiler(>=6.2)
        if #available(macOS 26, *) {
            self.glassEffect(Self.glass(tint: tint, interactive: false), in: Capsule())
        } else {
            materialSurface(shape: Capsule(), tint: tint)
        }
        #else
        materialSurface(shape: Capsule(), tint: tint)
        #endif
    }

    #if compiler(>=6.2)
    @available(macOS 26, *)
    private static func glass(tint: Color?, interactive: Bool) -> SwiftUI.Glass {
        var glass = SwiftUI.Glass.regular
        if let tint { glass = glass.tint(tint.opacity(0.35)) }
        if interactive { glass = glass.interactive() }
        return glass
    }
    #endif

    private func materialSurface<S: InsettableShape>(shape: S, tint: Color?) -> some View {
        background {
            ZStack {
                shape.fill(.regularMaterial)
                if let tint { shape.fill(tint.opacity(0.12)) }
                shape.strokeBorder(.white.opacity(0.18), lineWidth: 0.5)
            }
            .shadow(color: .black.opacity(0.08), radius: 12, y: 4)
        }
    }

    /// Groups glass shapes so that, on macOS 26, near ones blend as they move.
    @ViewBuilder
    func glassGroup(spacing: CGFloat) -> some View {
        #if compiler(>=6.2)
        if #available(macOS 26, *) {
            GlassEffectContainer(spacing: spacing) { self }
        } else {
            self
        }
        #else
        self
        #endif
    }
}
