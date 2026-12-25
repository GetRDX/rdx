//! What `rdx mcp`, the MCP server an agent operates a remote machine through, says.

/// What `rdx mcp` answers in a build that does not carry the server: one without the
/// `agent-mcp` feature.
pub const MCP_NOT_BUILT: &str = "This build of RDX does not include the agent MCP server.";

/// What an agent is told of a join refused by a key this computer saved for a Tailscale host,
/// or by saved keys it cannot use, in place of the words `rdx join` says: those name the
/// host's address and the command that clears a saved key, which would believe whatever
/// answers next, so an agent is sent to the owner and told not to change the keys.
pub const HOST_KEY_REFUSED: &str = "The host did not prove to be the one whose key this \
    computer saved, or this computer's saved host keys cannot be used, so rdx mcp did not \
    join it. Do not try to change the saved keys: the owner joins the host in the RDX app or \
    with rdx join in a terminal, which says why and what to do.";

/// What an agent is told of an application it named by a name over the local network, where
/// the host cannot be asked for its applications: it names no command line and no address,
/// which `rdx stream`'s sentence for a person does.
pub const APP_NEEDS_IDENTIFIER_ON_LAN: &str = "Over the local network, name the app by its \
    identifier: its bundle identifier on a Mac (such as com.apple.dt.Devices), its program's \
    file name on a Windows PC (such as notepad.exe).";

/// What an agent is told of an application it named that the host does not list: it names
/// list_apps, where `rdx stream`'s sentence names a command line.
pub fn no_such_app(typed: &str) -> String {
    format!("The host lists no app called {typed}. Call list_apps to see the apps it lists.")
}

/// What `connect` says of a session it could not make: the agent's own sentences in place of
/// the core's where the core's would say more of the host, or less, than the session saw,
/// and what to do about each kind an agent could otherwise retry wrongly.
pub mod connect {
    /// A join whose handshake deadline passed without the host's answer, where the core says
    /// the host did not answer.
    pub const SLOW: &str = "The host took the connection but did not finish answering in time.";

    /// The same, where `connect`'s own wait of `secs` seconds ran out while the session was
    /// joining the host again.
    pub fn slow_within(secs: u64) -> String {
        format!("The host took the connection but did not finish answering within {secs} seconds.")
    }

    /// `connect`'s wait ran out while no join had reached the host.
    pub fn no_answer_within(secs: u64) -> String {
        format!("The host did not answer within {secs} seconds.")
    }

    /// `connect`'s wait ran out after the host admitted the session.
    pub fn no_picture_within(secs: u64) -> String {
        format!("The host answered but showed no picture to act on within {secs} seconds.")
    }

    /// `connect`'s wait ran out while this computer's Tailscale gave no answer.
    pub const TAILSCALE_UNASKED: &str = "This computer's Tailscale could not be asked.";

    /// What to do about a `busy` connect.
    pub const BUSY: &str = "The host may be under heavy load, or the network dropping packets: \
        connect again in a few seconds.";

    /// What to do about an `in_use` connect.
    pub const IN_USE: &str = "Its session may be this server's own last one, which the host \
        holds until it notices it was lost: connect again in a few seconds; if it stays in use, \
        another session holds it, so do not keep trying.";

    /// What to do about an `unreachable` connect.
    pub const UNREACHABLE: &str = "No connection to the host was answered: check that the \
        computer is on, awake and online and that rdx host runs there before connecting again; \
        list_hosts shows each host's status.";

    /// What to do about a `blocked` connect.
    pub const BLOCKED: &str = "Connecting again will not help until that changes: tell the owner.";
}

/// Agent control: the owner's switch for `rdx mcp`, saved by `rdx mcp on|off` and by the
/// Settings card of `rdx tui`. `rdx mcp` reads it as it starts and before every tool call.
pub mod control {
    /// What `rdx mcp` answers, as it starts and to an agent's call, while agent control is off.
    /// An agent's client may show it to the agent, so it names no way to turn control on.
    pub const OFF: &str = "The owner turned agent control off on this computer, so rdx mcp \
        serves no agent and has closed any session it held. Do not try to turn it back on: \
        only the owner does that.";

    /// The same where the saved setting cannot be read, which counts as off.
    pub fn unreadable(reason: &str) -> String {
        format!(
            "The agent control setting cannot be read, so it counts as off: rdx mcp serves no \
             agent and has closed any session it held ({reason}). Do not try to change it: \
             only the owner does that."
        )
    }

    /// `rdx mcp status` where the saved setting cannot be read.
    pub fn status_unreadable(reason: &str) -> String {
        format!(
            "The agent control setting cannot be read, so it counts as off ({reason}). \
             rdx mcp on, run in a terminal, saves it again."
        )
    }

    /// `rdx mcp status` while agent control is on.
    pub const STATUS_ON: &str = "Agent control is on: rdx mcp serves agents, each only the \
        hosts agent-mcp.json lists.";

    /// `rdx mcp status` while agent control is off.
    pub const STATUS_OFF: &str = "Agent control is off: rdx mcp serves no agent, and one \
        that runs refuses the agent's next call. Turn it on with rdx mcp on in a terminal, or \
        in the Settings card of rdx tui (press ,).";

    /// The second line of `rdx mcp status`: the folder it read the setting from, which
    /// `RDX_STATE_DIR` moves. No full stop, so the path copies cleanly.
    pub fn status_folder(folder: &str) -> String {
        format!("Settings folder: {folder}")
    }

    /// The third line of `rdx mcp status`: the file that lists the hosts an agent may
    /// connect to, as `rdx mcp` reads it. No full stop, so the path copies cleanly.
    pub fn status_allowlist(path: &str) -> String {
        format!("Allowlist: {path}")
    }

    /// What saving `on` says.
    pub const SAVED_ON: &str = "Saved: agent control is on. rdx mcp serves agents again, one \
        that runs from the agent's next call.";

    /// What saving `off` says.
    pub const SAVED_OFF: &str = "Saved: agent control is off. rdx mcp serves no agent, and \
        one that runs refuses the agent's next call and closes its session.";

    /// `rdx mcp on` run without a terminal, as from an agent's shell: it saves nothing, so an
    /// agent cannot turn itself back on.
    pub const ON_NEEDS_A_TERMINAL: &str = "rdx mcp on turns agent control on only when it is \
        run in a terminal. Run it in one, or use the Settings card of rdx tui (press ,).";

    /// A save that failed.
    pub fn not_saved(reason: &str) -> String {
        format!("Could not save the agent control setting: {reason}.")
    }
}

/// What `rdx mcp` tells the agent of the session's input while it does not reach the host:
/// what stopped it and what brings it back. The viewer does not know which of the host's
/// reasons it was, so a sentence says "while", never "because". No sentence names an
/// address, a path or a command of this computer: the agent's words reach the action log.
pub mod input {
    /// The session's own switch of the host's display holds input back.
    pub const SWITCHING: &str = "Input waits while the host switches displays: try again \
        once select_display has returned.";

    /// The session shows the host and the host grants no input.
    pub const HOST_NOT_TAKING: &str = "The host is not taking input from this session right \
        now. A host stops taking input while its screen is locked or shows a sign-in or \
        administrator prompt, and while it restarts its screen capture, as after a display or \
        resolution change or a full-screen game switching modes; it takes input again by \
        itself once that is over. Take a screenshot to see the host's screen, wait a few \
        seconds and try again; if input stays paused, disconnect and connect again.";

    /// The session is joining the host again.
    pub const RECONNECTING: &str = "The session is reconnecting: input comes back by itself \
        with the picture. Call session_info until its state is presenting, then try again.";

    pub const VIEW_ONLY: &str = "The host lets this device watch but not control.";

    pub const RELEASED: &str = "This session gave input up: disconnect, then connect again.";

    pub const NOT_YET_KNOWN: &str =
        "The host has not said yet whether this session may send input: try again in a moment.";

    pub const OVER: &str = "The session is over: connect again.";

    /// Input reaches the host again by the time an action that lost it answers.
    pub const TAKING_AGAIN: &str = "The host takes input again now: take a screenshot to see \
        what arrived, and repeat what did not.";

    /// An action refused before it sent anything, with what keeps input from the host.
    pub fn nothing_sent(note: &str) -> String {
        format!("Nothing was sent to the host. {note}")
    }

    /// An action during which the host stopped taking input, with where input stands now.
    pub fn stopped_during(note: &str) -> String {
        format!(
            "The host stopped taking input during this action, so some or all of it may not \
             have reached the host. {note}"
        )
    }
}

/// What `rdx mcp --headed` tells the agent, which drives a window the RDX app has open.
pub mod headed {
    /// No viewer owner serves this computer's account: the app is not running, or it keeps
    /// no session window open.
    pub const APP_NOT_RUNNING: &str = "The RDX app is not running, or has no session window \
        open: open the host in the RDX app first, then connect.";

    /// The viewer that runs now turned the agent's request down: the WebRTC viewer, or an
    /// app built without agent support.
    pub const APP_SERVES_NO_AGENT: &str = "The viewer running now does not serve agents: \
        headed mode needs a development build of the RDX app with agent support.";

    /// The app's connection closed, which lets go of the window the agent drove.
    pub const APP_CONNECTION_CLOSED: &str = "The connection to the RDX app closed, so the \
        agent no longer drives its window: connect again.";

    pub const APP_NOT_ANSWERING: &str = "The RDX app did not answer in time.";

    pub const APP_BUSY: &str = "The RDX app is busy with another request: try again.";

    /// The agent asked for one application's window, which the app's windows are not: the
    /// app seats a session of a host's desktop.
    pub const NO_APP_WINDOW: &str = "Headed mode drives a window of the RDX app that shows a \
        host's desktop, and opens no single app's window: use rdx mcp without --headed for \
        that.";

    /// The agent asked for a native screenshot, which the host takes for a session of this
    /// process and the app's window does not carry.
    pub const NO_NATIVE_SCREENSHOT: &str = "Headed mode drives a window of the RDX app, which \
        takes no native screenshots: use rdx mcp without --headed for that, or screenshot \
        here.";

    pub const NOT_ATTACHED: &str = "No RDX app window is attached: connect first.";

    pub const WINDOW_CLOSED: &str =
        "The window this agent drove is closed or shows no session: connect again.";

    pub const WINDOW_TAKEN: &str = "Another agent drives that window.";

    pub const ALREADY_ATTACHED: &str = "This agent drives a window already: disconnect first.";

    /// The window's owner used it: the agent waits for them.
    pub const PAUSED_BY_OWNER: &str = "The owner took over this window: the agent's input \
        waits until they press Resume in the window.";

    pub const NOT_PRESENTING: &str =
        "The window's session is not showing the host now, so nothing would reach it.";

    pub const NO_INPUT: &str = "The window does not hold input, or the host gives this device \
        none: nothing would reach the host.";

    pub const NO_CLIPBOARD: &str = "The host does not share its clipboard in this session.";

    pub const CLIPBOARD_BUSY: &str = "A clipboard action is already under way in the window.";

    pub const NO_TEXT: &str = "The host's clipboard holds no text.";

    /// A clipboard text that the app's connection does not carry.
    pub const TEXT_TOO_LARGE: &str =
        "The text is too large for headed mode, which carries 12 KiB of text at most.";

    pub const CLIPBOARD_TIMED_OUT: &str = "The clipboard action did not end in time.";

    pub const CLIPBOARD_FAILED: &str = "The clipboard action did not succeed.";

    pub const NO_DISPLAY_CHOICE: &str = "The host offers no choice of displays.";

    pub const UNKNOWN_DISPLAY: &str = "The host has no display with that id.";

    pub const NOT_SELECTABLE: &str = "That display cannot be selected.";

    pub const DISPLAY_NOT_SWITCHED: &str = "The host did not switch to that display.";

    pub const DISPLAY_SWITCH_TIMED_OUT: &str = "The host did not switch displays in time.";

    /// The window's owner pressed Stop in its pill: the window takes no agent again for the
    /// rest of its session, also after the session reconnects by itself. Only a session the
    /// owner opens anew takes an agent.
    pub const STOPPED_BY_OWNER: &str = "The owner stopped agents in this window: no agent can \
        drive it again, also after it reconnects, until the owner opens a new session.";

    /// The window still grabs a picture an earlier request asked for.
    pub const SCREENSHOT_BUSY: &str = "The window is still taking an earlier screenshot: try \
        again.";

    /// The window showed no new picture within the app's wait, or cannot hand one over now.
    pub const NO_PICTURE: &str = "The window showed no picture in time, or cannot hand one \
        over now: try again once it shows the host.";

    /// A screenshot's parts came out of order, too long or too short.
    pub const SCREENSHOT_BROKEN: &str = "The RDX app's screenshot did not arrive whole, so its \
        connection was closed: connect again.";

    /// No window of the app shows the host the agent named.
    pub fn no_window_for(host: &str) -> String {
        format!(
            "No RDX app window shows {host}: open it in the app first, or name it as \
             list_hosts shows it."
        )
    }

    /// The app's connection failed in a way none of the sentences above says.
    pub fn app_unreachable(error: &str) -> String {
        format!("The RDX app could not be reached: {error}")
    }
}

/// What the pill of a window says while the headed agent drives it.
pub const AGENT_CONTROLLING: &str = "Agent controlling";

/// The pill's press that lets the agent go: it detaches the agent from the window.
pub const AGENT_STOP: &str = "Stop";

/// What the pill says once the window's owner used the window and the agent waits.
pub const AGENT_PAUSED: &str = "Paused";

/// The pill's press that hands the window back to the paused agent.
pub const AGENT_RESUME: &str = "Resume";
