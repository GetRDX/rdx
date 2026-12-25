import Foundation
import RDXCore

public struct ScrollDelta: Equatable {
    public let x: Double
    public let y: Double
}

public enum InputMapping {
    public static func scroll(deltaX: Double, deltaY: Double) -> ScrollDelta {
        ScrollDelta(x: -deltaX, y: -deltaY)
    }

    public static func keyTransition(isDown: Bool, isRepeat: Bool) -> KeyTransition {
        if !isDown { return .up }
        return isRepeat ? .repeat : .down
    }
}

struct WheelAccumulator {
    private var remainder = ScrollDelta(x: 0, y: 0)

    mutating func steps(deltaX: Double, deltaY: Double, precise: Bool) -> (Int16, Int16)? {
        guard deltaX.isFinite, deltaY.isFinite else { return nil }
        let delta = InputMapping.scroll(deltaX: deltaX, deltaY: deltaY)
        let unit = precise ? 1.0 : 40.0
        let x = min(4096, max(-4096, delta.x * unit + remainder.x))
        let y = min(4096, max(-4096, delta.y * unit + remainder.y))
        let wholeX = x.rounded(.towardZero)
        let wholeY = y.rounded(.towardZero)
        remainder = ScrollDelta(x: x - wholeX, y: y - wholeY)
        return wholeX == 0 && wholeY == 0 ? nil : (Int16(wholeX), Int16(wholeY))
    }
}
