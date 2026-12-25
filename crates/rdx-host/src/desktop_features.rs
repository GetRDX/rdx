/// Direct-session `clipboard` offer: every host that serves sessions without a WebRTC peer
/// serves the clipboard in them. A Linux host does only when built with `linux-direct-session`
/// (docs/direct.md §23); without it, it serves the clipboard on WebRTC alone.
pub fn offered_clipboard_feature() -> Option<&'static str> {
    cfg!(any(
        all(target_os = "macos", feature = "development-session"),
        all(target_os = "windows", feature = "windows-owned-session"),
        all(target_os = "linux", feature = "linux-direct-session")
    ))
    .then_some("clipboard")
}

/// Direct-session `clipboard-keys` offer, beside `clipboard`: a host whose clipboard has a
/// change mark answers a viewer's `RequestChanged`, so that the viewer can keep the two
/// clipboards in step. X11 has no such mark, so a Linux host offers only `clipboard`.
pub fn offered_clipboard_change_feature() -> Option<&'static str> {
    offered_clipboard_feature()
        .filter(|_| cfg!(any(target_os = "macos", target_os = "windows")))
        // `rdx_session::FEATURE_CLIPBOARD_KEYS`, named here as `clipboard` is above: a host
        // built without a session feature has no session crate.
        .map(|_| "clipboard-keys")
}

/// Direct-session `clipboard-images` offer, beside `clipboard`: a host whose clipboard moves
/// pictures (`rdx_clipboard::PICTURES`, macOS and Windows) sends and takes them as PNG. A
/// Linux host moves text alone for now.
pub fn offered_clipboard_images_feature() -> Option<&'static str> {
    offered_clipboard_feature()
        .filter(|_| cfg!(any(target_os = "macos", target_os = "windows")))
        // `rdx_session::FEATURE_CLIPBOARD_IMAGES`, for the reason given above.
        .map(|_| "clipboard-images")
}

/// Direct-session `stills` offer (the native-screenshot design): a macOS host takes stills
/// with SCScreenshotManager, so it offers them only where that exists, macOS 14 or later, which
/// `can_take_stills` says. Windows and Linux hosts take none yet (docs/parity.md).
pub fn offered_stills_feature(can_take_stills: bool) -> Option<&'static str> {
    cfg!(all(target_os = "macos", feature = "development-session"))
        .then_some(())
        .filter(|_| can_take_stills)
        // `rdx_session::FEATURE_STILLS`, for the reason given above.
        .map(|_| "stills")
}

/// Direct-session `microphone` offer (reverse viewer-to-host microphone forwarding):
/// offered whenever the host build includes `direct-audio`, serves Direct sessions, and
/// `host-mic.json` allows microphone forwarding — even when the virtual microphone driver is not
/// installed yet so the host can immediately send `MIC_STATE::DriverMissing` with `takes_mic`
/// kept false.
pub fn offered_microphone_feature(allows_mic: bool) -> Option<&'static str> {
    offered_clipboard_feature()
        .filter(|_| {
            cfg!(all(
                any(target_os = "macos", target_os = "linux"),
                feature = "direct-audio"
            )) && allows_mic
        })
        // `rdx_session::FEATURE_MICROPHONE`, for the reason given above.
        .map(|_| "microphone")
}

#[cfg(all(test, target_os = "macos", not(feature = "development-session")))]
mod tests {
    use super::offered_clipboard_feature;
    use rdx_session::{
        clipboard::{ClipboardMessage, CHUNK_BYTES, MAX_TEXT_BYTES},
        lan::{
            ExperimentalLanHelper, ExperimentalLanHost, ExperimentalStoreChannel, LanIngress,
            PairingCode,
        },
        peer_name::Sharing,
        AuthenticatedIntent, DesktopRequest, DesktopService, Features, HostInstance, Transport,
        FEATURE_CLIPBOARD,
    };
    use std::{net::Ipv4Addr, os::unix::fs::DirBuilderExt, path::PathBuf, time::Duration};
    use tokio::{net::TcpListener, time::Instant};

    struct Stores(Vec<PathBuf>);

    impl Stores {
        fn new() -> Self {
            let mut stores = Self(Vec::new());
            for end in ["host", "viewer"] {
                let path = PathBuf::from("/private/tmp")
                    .join(format!("rdx-clipboard-offer-{}-{end}", std::process::id()));
                std::fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&path)
                    .unwrap();
                stores.0.push(path);
            }
            stores
        }
    }

    impl Drop for Stores {
        fn drop(&mut self) {
            for path in &self.0 {
                let removed = std::fs::remove_dir_all(path);
                if !std::thread::panicking() {
                    assert!(removed.is_ok(), "the test's owned store was not removed");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_host_build_without_clipboard_service_does_not_settle_clipboard() {
        let stores = Stores::new();
        let until = || Instant::now() + Duration::from_secs(15);
        let channel = ExperimentalStoreChannel::Development;
        let host = ExperimentalLanHost::open(stores.0[0].clone(), channel, until())
            .await
            .unwrap();
        let viewer = ExperimentalLanHelper::open(stores.0[1].clone(), channel, until())
            .await
            .unwrap();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let route = listener.local_addr().unwrap();
        let code = PairingCode::generate().unwrap();
        let typed = PairingCode::parse(&code.expose(|code| *code)).unwrap();
        host.open_invitation(code).await.unwrap();
        let instance: HostInstance = "a".repeat(64).parse().unwrap();
        let offered = Features::new(
            offered_clipboard_feature()
                .into_iter()
                .map(str::to_owned)
                .collect(),
        )
        .unwrap();
        let service = DesktopService::with_direct(offered);
        let accepting = async {
            loop {
                let (connection, _) = listener.accept().await.unwrap();
                let ingress = host.ingress(connection, &instance, until()).await;
                if let Ok(LanIngress::AuthenticatedIntent(AuthenticatedIntent::Desktop(asked))) =
                    ingress
                {
                    break asked.desktop(&service).await.unwrap();
                }
            }
        };
        let joining = async {
            let paired = viewer.pair(route, typed, until()).await.unwrap();
            let request = DesktopRequest {
                transport: Transport::Direct,
                features: Features::new(vec![FEATURE_CLIPBOARD.to_owned()]).unwrap(),
            };
            viewer
                .connect_desktop_with(
                    paired.handle(),
                    route,
                    None,
                    &Sharing::Unavailable,
                    request,
                    until(),
                )
                .await
                .unwrap()
        };
        let (mut host_end, mut viewer_end) = tokio::join!(accepting, joining);
        for session in [&mut host_end, &mut viewer_end] {
            assert_eq!(session.transport(), Transport::Direct);
            assert!(!session.features().contains(FEATURE_CLIPBOARD));
            let message = ClipboardMessage::Available {
                version: 1,
                max_text_bytes: MAX_TEXT_BYTES,
                chunk_bytes: CHUNK_BYTES,
            };
            assert!(session.enqueue_clipboard(message).is_err());
        }
        host_end.close().await.unwrap();
        viewer_end.close().await.unwrap();
        drop(host);
        drop(viewer);
    }
}

#[cfg(test)]
mod names {
    /// The offers name the session crate's features, which a host without a session feature
    /// cannot name through the crate.
    #[test]
    fn the_clipboard_offers_are_the_session_crates_features() {
        if let Some(feature) = super::offered_clipboard_change_feature() {
            assert_eq!(feature, rdx_session::FEATURE_CLIPBOARD_KEYS);
        }
        assert_eq!("clipboard-keys", rdx_session::FEATURE_CLIPBOARD_KEYS);
        if let Some(feature) = super::offered_clipboard_images_feature() {
            assert_eq!(feature, rdx_session::FEATURE_CLIPBOARD_IMAGES);
        }
        assert_eq!("clipboard-images", rdx_session::FEATURE_CLIPBOARD_IMAGES);
    }

    /// A host that cannot take stills (a Mac below 14) never offers them, and a Mac that can
    /// offers the session crate's feature; no other host offers it.
    #[test]
    fn stills_are_offered_only_by_a_mac_that_can_take_them() {
        assert_eq!(super::offered_stills_feature(false), None);
        let offered = cfg!(all(target_os = "macos", feature = "development-session"))
            .then_some(rdx_session::FEATURE_STILLS);
        assert_eq!(super::offered_stills_feature(true), offered);
    }

    /// Reverse microphone forwarding is offered only on macOS and Linux hosts built with
    /// `direct-audio` when `host-mic.json` is on.
    #[test]
    fn microphone_is_offered_only_with_direct_audio_and_host_mic_enabled() {
        assert_eq!(super::offered_microphone_feature(false), None);
        let offered = (super::offered_clipboard_feature().is_some()
            && cfg!(all(
                any(target_os = "macos", target_os = "linux"),
                feature = "direct-audio"
            )))
        .then_some(rdx_session::FEATURE_MICROPHONE);
        assert_eq!(super::offered_microphone_feature(true), offered);
    }
}
