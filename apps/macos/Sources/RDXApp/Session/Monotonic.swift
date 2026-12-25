import Dispatch

/// The monotonic milliseconds every timed call of the pill's machine is given.
enum Monotonic {
    static func nowMs() -> UInt64 {
        DispatchTime.now().uptimeNanoseconds / 1_000_000
    }
}
