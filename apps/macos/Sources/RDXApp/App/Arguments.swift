import RDXCore

public enum ArgumentTarget: Equatable {
    case tailscale(String)
    /// A LAN address given with `--lan`, which names no pairing.
    case lan(String)

    var core: Target {
        switch self {
        case .tailscale(let value): return .tailscale(device: value)
        case .lan(let value): return .lan(address: value, pairing: nil)
        }
    }
}

public struct WindowSize: Equatable {
    public let width: UInt32
    public let height: UInt32
}

public enum DevelopmentFault: Equatable {
    case decodeError(afterMilliseconds: UInt32)
    case core(String)

    /// The kind a fault is asked for by; a kind asked for twice is a duplicate.
    var kind: Substring {
        switch self {
        case .decodeError: return "decode_error"
        case .core(let spec): return spec.prefix { $0 != ":" }
        }
    }
}

public struct SessionCommand: Equatable {
    public let target: ArgumentTarget
    public let insideTailscale: Bool
    public let printsStats: Bool
    public let window: WindowSize?
    /// `--display`: the place in the host's first list of displays, 1 being the main display.
    /// Nothing when none was given.
    public let display: UInt8?
    /// Every `--fault` given, in order, at most one of each kind.
    public let faults: [DevelopmentFault]
    /// What the quality flags asked for, as the core read them: nothing, when none was given.
    public let quality: QualityFlags
}

extension QualityFlags {
    /// A window that was not started with flags: the host's saved settings apply.
    static let noFlags = QualityFlags(quality: nil, forgetQuality: false)
}

public enum AppArguments: Equatable {
    case run(SessionCommand)
    case help
    case version
    /// No arguments: the app's instance opens the interface, which is the home window.
    case home
    /// `--rdx-public <socket> <nonce>` from the CLI. The instance reads it whole
    /// (`readLaunch`) and nothing here keeps what it holds: the nonce is secret.
    case bootstrap

    private static let commonUsage = """
    usage: RDXMain
           RDXMain [options] [--inside-tailscale] <device>
           RDXMain [options] --lan <address>
           RDXMain --version

    With no arguments the interface opens. The CLI starts the app with --rdx-public.

      --lan <address>      a host with a saved pairing on this computer
      --inside-tailscale   keep media on Tailscale addresses
      --stats              print the session's numbers once a second
      --window <W>x<H>     content size in points, 480-3840 by 320-2160
      --display <1-16>     start on the host's n-th display; 1 is its main display

    Quality (any of --scale, --priority and --preset alone means manual):
      --quality auto|manual     --scale <10-100>   percent of the host's native long edge
      --priority <0-4>          --max-fps <5-240>  --max-bitrate <Mbps>
      --preset sharp-text|smooth-motion|low-bandwidth
      --filter auto|bilinear|sharp   --no-remember
    """

    // The development options exist only in a build made with `RDX_APP_DEVELOPMENT=1`
    // (`Package.swift`). Any other build refuses them as it refuses every unknown option.
    #if RDX_APP_DEVELOPMENT
    public static let usage = commonUsage + "\n  --fault <kind>[:after_ms[:param]]   a development fault"
    #else
    public static let usage = commonUsage
    #endif

    public static func parse(_ arguments: [String]) throws -> Self {
        if arguments.isEmpty { return .home }
        if arguments.first == "--rdx-public" {
            guard arguments.count == 3 else { throw ArgumentError.bootstrap }
            return .bootstrap
        }
        var device: String?
        var lan: String?
        var inside = false
        var stats = false
        var size: WindowSize?
        var display: UInt8?
        // The quality flags, in order, for the core to read: it owns their ranges.
        var qualityArguments: [String] = []
        #if RDX_APP_DEVELOPMENT
        var faults: [DevelopmentFault] = []
        #else
        let faults: [DevelopmentFault] = []
        #endif
        var index = 0
        func value() throws -> String {
            index += 1
            guard index < arguments.count else { throw ArgumentError.missingValue }
            return arguments[index]
        }
        while index < arguments.count {
            switch arguments[index] {
            case "--help", "-h": return .help
            case "--version": return .version
            case "--stats": stats = true
            case "--no-remember": qualityArguments.append(arguments[index])
            case "--quality", "--scale", "--priority", "--max-fps", "--max-bitrate", "--preset", "--filter":
                qualityArguments.append(arguments[index])
                qualityArguments.append(try value())
            case "--inside-tailscale": inside = true
            case "--lan":
                guard lan == nil else { throw ArgumentError.duplicate }
                lan = try value()
            case "--window":
                guard size == nil else { throw ArgumentError.duplicate }
                size = try window(value())
            case "--display":
                guard display == nil else { throw ArgumentError.duplicate }
                display = try displayNumber(value())
            #if RDX_APP_DEVELOPMENT
            case "--fault":
                let fault = try parseFault(value())
                guard !faults.contains(where: { $0.kind == fault.kind }) else { throw ArgumentError.duplicate }
                faults.append(fault)
            #endif
            case let argument:
                guard !argument.hasPrefix("-"), !argument.contains("://") else { throw ArgumentError.unsupported }
                guard device == nil else { throw ArgumentError.target }
                device = argument
            }
            index += 1
        }
        let target: ArgumentTarget
        switch (device, lan) {
        case (.some(let name), nil): target = .tailscale(name)
        case (nil, .some(let address)):
            guard !inside else { throw ArgumentError.lanRoute }
            target = .lan(address)
        case (.some, .some), (nil, nil): throw ArgumentError.target
        }
        let quality: QualityFlags
        do { quality = try parseQualityFlags(arguments: qualityArguments) }
        catch { throw ArgumentError.quality }
        return .run(SessionCommand(target: target, insideTailscale: inside, printsStats: stats, window: size,
                                   display: display, faults: faults, quality: quality))
    }

    private static func window(_ value: String) throws -> WindowSize {
        let edges = value.split(separator: "x", omittingEmptySubsequences: false)
        guard edges.count == 2, let width = UInt32(edges[0]), let height = UInt32(edges[1]),
              (480...3840).contains(width), (320...2160).contains(height) else { throw ArgumentError.window }
        return WindowSize(width: width, height: height)
    }

    /// The host lists at most 16 displays. Plain digits only, and no leading zero: no sign, no
    /// space, no other script.
    private static func displayNumber(_ value: String) throws -> UInt8 {
        guard !value.hasPrefix("0"), value.utf8.allSatisfy({ (UInt8(ascii: "0")...UInt8(ascii: "9")).contains($0) }),
              let number = UInt8(value), (1...16).contains(number) else { throw ArgumentError.display }
        return number
    }

    #if RDX_APP_DEVELOPMENT
    private static func parseFault(_ value: String) throws -> DevelopmentFault {
        let parts = value.split(separator: ":", omittingEmptySubsequences: false)
        if parts.first == "decode_error" {
            guard parts.count <= 2 else { throw ArgumentError.fault }
            let delay: UInt32
            if parts.count == 1 { delay = 0 }
            else if let parsed = UInt32(parts[1]) { delay = parsed }
            else { throw ArgumentError.fault }
            return .decodeError(afterMilliseconds: delay)
        }
        do { try checkFault(fault: value) }
        catch { throw ArgumentError.fault }
        return .core(value)
    }
    #endif
}

public enum ArgumentError: Error, CustomStringConvertible {
    case target, missingValue, duplicate, unsupported, window, display, lanRoute, fault, bootstrap, quality

    public var description: String {
        switch self {
        case .target: return "Name exactly one target."
        case .missingValue: return "An option needs a value."
        case .duplicate: return "An option was given twice."
        case .unsupported: return "Unsupported argument."
        case .window: return "--window takes 480-3840 by 320-2160 points as <width>x<height>."
        case .display: return "--display takes a number from 1 to 16."
        case .lanRoute: return "--inside-tailscale cannot be used with --lan."
        case .fault: return "The development fault was not accepted."
        case .bootstrap: return "--rdx-public takes a socket and nonce."
        case .quality: return "A quality option is repeated, outside its range or not one of the listed values."
        }
    }
}

public enum StartupDecision: Equatable {
    case workerFinished
    case launch(AppArguments)
}

public enum Startup {
    public static func prepare(worker: () -> Bool, arguments: () -> [String]) throws -> StartupDecision {
        if worker() { return .workerFinished }
        return .launch(try AppArguments.parse(arguments()))
    }
}
