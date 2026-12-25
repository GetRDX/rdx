//! The words of the notice a host shows on its own screen while that screen is viewed through
//! RDX: an owner's device, a browser through Web Connect or a guest through a link. The notice
//! is the host's own (RDX Host on a Mac, the host process on Windows and Linux), so it shows
//! whether or not the RDX app is open. It can be minimized to a small pill, never hidden.

/// Who views the screen, as the host itself knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    /// One of the owner's devices, over Tailscale.
    Tailnet,
    /// A device paired with this computer on the local network.
    Lan,
    /// A browser, through the owner's RDX account (Web Connect).
    Web,
    /// A guest through a link the owner shared, and whether its link lets it use the keyboard
    /// and mouse.
    Guest { input: bool },
}

impl Viewer {
    /// Every viewer, in the order a host passes their lines to a shell that picks one itself.
    pub const ALL: [Viewer; 5] = [
        Viewer::Tailnet,
        Viewer::Lan,
        Viewer::Web,
        Viewer::Guest { input: false },
        Viewer::Guest { input: true },
    ];

    /// Whether the person at this computer can end this viewer's session from the notice.
    /// Only an owner's own device is: a guest or a browser is ended where its link or Web
    /// Connect is turned off.
    pub fn can_disconnect(self) -> bool {
        matches!(self, Viewer::Tailnet | Viewer::Lan)
    }
}

/// The notice's heading.
pub const TITLE: &str = "Your screen is being viewed through RDX";

/// The notice's heading while a remote viewer's microphone is also live on this computer.
pub const TITLE_WITH_MIC: &str =
    "Your screen is being viewed and a remote microphone is active through RDX";

/// The minimized notice, a small pill that opens the notice again when clicked.
pub const PILL: &str = "Viewed through RDX";

/// The minimized notice pill while a remote viewer's microphone is live on this computer.
pub const PILL_WITH_MIC: &str = "Viewed · Mic live";

/// Short badge text indicating an active remote microphone inside the notice or host menu.
pub const MIC_ACTIVE_BADGE: &str = "Mic live";

/// Caption line for an active remote microphone (without a period, matching [`detail`]).
pub const MIC_ACTIVE_DETAIL: &str = "Remote microphone is active";

/// The button that minimizes the notice to its pill.
pub const MINIMIZE: &str = "Minimize";

/// The button that ends an owner's device's session; hosting goes on.
pub const DISCONNECT: &str = "Disconnect";

/// The notice heading for the current remote microphone state.
pub const fn title(mic_active: bool) -> &'static str {
    if mic_active {
        TITLE_WITH_MIC
    } else {
        TITLE
    }
}

/// The minimized pill text for the current remote microphone state.
pub const fn pill(mic_active: bool) -> &'static str {
    if mic_active {
        PILL_WITH_MIC
    } else {
        PILL
    }
}

/// The notice's second line: who views the screen. A caption, so it ends without a period.
pub fn detail(viewer: Viewer) -> &'static str {
    match viewer {
        Viewer::Tailnet => "One of your devices on your tailnet is connected",
        Viewer::Lan => "A device paired on this network is connected",
        Viewer::Web => "A browser is connected through your RDX account",
        Viewer::Guest { input: false } => "A guest with your link can see this screen",
        Viewer::Guest { input: true } => {
            "A guest with your link can see this screen and use the keyboard and mouse"
        }
    }
}

/// The notice's second line when a remote microphone may also be live. Returns [`detail`]
/// unchanged while `mic_active` is false.
pub fn detail_with_mic(viewer: Viewer, mic_active: bool) -> &'static str {
    if !mic_active {
        return detail(viewer);
    }
    match viewer {
        Viewer::Tailnet => "One of your devices on your tailnet is connected with its microphone live",
        Viewer::Lan => "A device paired on this network is connected with its microphone live",
        Viewer::Web => "A browser is connected through your RDX account with its microphone live",
        Viewer::Guest { input: false } => "A guest with your link is connected with its microphone live",
        Viewer::Guest { input: true } => {
            "A guest with your link can see this screen, use the keyboard and mouse, and its microphone is live"
        }
    }
}

/// Who the notice names when more than one views at once: the owner's device wins the screen,
/// then a browser, then a guest, as the host's own menu says it.
pub fn shown(owner: Option<Viewer>, web: bool, guest: Option<bool>) -> Option<Viewer> {
    owner
        .or(web.then_some(Viewer::Web))
        .or(guest.map(|input| Viewer::Guest { input }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owner_comes_before_a_browser_and_a_browser_before_a_guest() {
        assert_eq!(shown(None, false, None), None);
        assert_eq!(
            shown(None, false, Some(true)),
            Some(Viewer::Guest { input: true })
        );
        assert_eq!(shown(None, true, Some(false)), Some(Viewer::Web));
        assert_eq!(
            shown(Some(Viewer::Lan), true, Some(true)),
            Some(Viewer::Lan)
        );
    }

    #[test]
    fn only_an_owner_device_can_be_disconnected_from_the_notice() {
        let can: Vec<bool> = Viewer::ALL
            .iter()
            .map(|viewer| viewer.can_disconnect())
            .collect();
        assert_eq!(can, [true, true, false, false, false]);
    }

    #[test]
    fn every_viewer_has_its_own_line() {
        let lines: std::collections::HashSet<&str> =
            Viewer::ALL.iter().map(|viewer| detail(*viewer)).collect();
        assert_eq!(lines.len(), Viewer::ALL.len());
    }

    #[test]
    fn active_mic_notice_uses_distinct_title_pill_and_viewer_details() {
        assert_eq!(title(false), TITLE);
        assert_eq!(title(true), TITLE_WITH_MIC);
        assert_ne!(title(false), title(true));

        assert_eq!(pill(false), PILL);
        assert_eq!(pill(true), PILL_WITH_MIC);
        assert_ne!(pill(false), pill(true));

        let mut active_lines = std::collections::HashSet::new();
        for viewer in Viewer::ALL {
            assert_eq!(detail_with_mic(viewer, false), detail(viewer));
            let active = detail_with_mic(viewer, true);
            assert_ne!(active, detail(viewer));
            assert!(active_lines.insert(active), "duplicate line: {active}");
        }
        assert_eq!(active_lines.len(), Viewer::ALL.len());
    }
}
