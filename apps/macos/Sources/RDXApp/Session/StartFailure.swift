import RDXCore

enum StartFailure {
    /// A fixed word for the step that failed. The error's own text is never shown: it may
    /// carry what the core was given.
    static func word(_ error: StartError) -> String {
        switch error {
        case .InvalidTarget: return "invalid_target"
        case .Runtime: return "runtime"
        }
    }

    /// The word a hand form's set-up failure ends with, or nil when the state is not one: a
    /// session that failed before it ever presented the desktop could not be set up. One that
    /// presented before keeps its card and its Try again.
    static func setupWord(_ state: SessionState, hasPresented: Bool) -> String? {
        guard !hasPresented, case .failed(let reason) = state else { return nil }
        return word(reason)
    }

    /// A fixed word for why a session failed, never the target or what the host said.
    static func word(_ reason: FailReason) -> String {
        switch reason {
        case .attempt: return "attempt"
        case .noPresentation: return "no_presentation"
        case .notPermitted: return "not_permitted"
        case .unauthorized: return "unauthorized"
        case .hostKeyMismatch: return "host_key_mismatch"
        case .hostKeysUnreadable: return "host_keys_unreadable"
        case .hostKeysUnprotected: return "host_keys_unprotected"
        case .directUnavailable: return "direct_unavailable"
        case .busy: return "busy"
        case .unreachable: return "unreachable"
        case .tailscaleUnavailable: return "tailscale_unavailable"
        case .tailscaleNotRunning: return "tailscale_not_running"
        case .`protocol`: return "protocol"
        case .`internal`: return "internal"
        case .noBinding: return "no_binding"
        case .unknownDevice: return "unknown_device"
        case .thisComputer: return "this_computer"
        case .notPaired: return "not_paired"
        case .pairingStore: return "pairing_store"
        case .pairingNotAccepted: return "pairing_not_accepted"
        case .tailscaleNotFound: return "tailscale_not_found"
        case .tailscaleRefused: return "tailscale_refused"
        case .deviceNotOwned: return "device_not_owned"
        case .deviceUnclear: return "device_unclear"
        case .appWindowUnavailable: return "app_window_unavailable"
        }
    }
}
