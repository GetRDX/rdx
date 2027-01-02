use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rdx_direct_media::host::TailscaleRoute;
use rdx_session::{GrantedPolicy, LocalTailscale, PeerPath, Route, Session, TailscaleBackend};

pub const TAILNET_CLI_REFRESH_INTERVAL: Duration = Duration::from_secs(3);
pub const TAILNET_LIVE_REFRESH_BACKSTOP: Duration = Duration::from_secs(30);
pub const TAILNET_REFRESH_TIMEOUT: Duration = Duration::from_millis(4500);

pub const DISCO_PING_TIMEOUT: Duration = Duration::from_secs(3);
pub const DISCO_PING_COOLDOWN: Duration = Duration::from_secs(30);
const DISCO_PING_MAX_ENTRIES: usize = 16;

pub const fn tailnet_refresh_interval(has_live_changes: bool) -> Duration {
    if has_live_changes {
        TAILNET_LIVE_REFRESH_BACKSTOP
    } else {
        TAILNET_CLI_REFRESH_INTERVAL
    }
}

pub fn map_peer_path(path: Option<&PeerPath>) -> Option<TailscaleRoute> {
    let path = path?;
    Some(match &path.route {
        Route::Direct => TailscaleRoute::Direct,
        Route::PeerRelay => TailscaleRoute::PeerRelay,
        Route::Relayed { .. } => TailscaleRoute::Relayed,
        Route::Unknown => TailscaleRoute::Unknown,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionPolicy {
    pub allow_view: bool,
    pub allow_control: bool,
    pub allow_clipboard: bool,
    pub allow_audio: bool,
    pub allow_mic: bool,
    pub allow_mcp: bool,
}

impl SessionPolicy {
    pub const fn unrestricted() -> Self {
        Self {
            allow_view: true,
            allow_control: true,
            allow_clipboard: true,
            allow_audio: true,
            allow_mic: true,
            allow_mcp: true,
        }
    }

    pub const fn from_granted(policy: Option<GrantedPolicy>) -> Self {
        match policy {
            Some(policy) => Self {
                allow_view: policy.allow_view,
                allow_control: policy.allow_control,
                allow_clipboard: policy.allow_clipboard,
                allow_audio: policy.allow_audio,
                allow_mic: policy.allow_mic,
                allow_mcp: policy.allow_mcp,
            },
            None => Self::unrestricted(),
        }
    }

    pub fn for_session(session: &Session) -> Self {
        Self::from_granted(session.granted_policy())
    }

    pub const fn is_view_only(self) -> bool {
        !self.allow_control
    }

    pub const fn allows_input(self) -> bool {
        self.allow_control
    }

    pub const fn allows_clipboard(self) -> bool {
        self.allow_clipboard
    }

    pub const fn allows_audio(self) -> bool {
        self.allow_audio
    }

    pub const fn allows_mic(self) -> bool {
        self.allow_mic
    }

    pub const fn allows_mcp(self) -> bool {
        self.allow_mcp
    }

    pub const fn should_send_grant(self, grant: Option<[u8; 24]>) -> Option<[u8; 24]> {
        if self.allow_control {
            grant
        } else {
            None
        }
    }

    pub const fn should_enable_clipboard(self, negotiated: bool) -> bool {
        negotiated && self.allow_clipboard
    }

    pub const fn should_enable_audio(self, negotiated: bool) -> bool {
        negotiated && self.allow_audio
    }

    pub const fn should_enable_mic(self, negotiated: bool) -> bool {
        negotiated && self.allow_mic
    }

    pub const fn should_enable_stills(self, negotiated: bool) -> bool {
        negotiated && self.allow_mcp
    }
}

pub struct DiscoPingLimiter {
    cooldown: Duration,
    recent: Mutex<VecDeque<(IpAddr, Instant)>>,
}

impl Default for DiscoPingLimiter {
    fn default() -> Self {
        Self::new(DISCO_PING_COOLDOWN)
    }
}

impl DiscoPingLimiter {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            recent: Mutex::new(VecDeque::with_capacity(DISCO_PING_MAX_ENTRIES)),
        }
    }

    pub fn allow(&self, peer_ip: IpAddr, now: Instant) -> bool {
        let mut recent = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
        recent.retain(|(_, at)| now.saturating_duration_since(*at) < self.cooldown);
        if recent.iter().any(|(ip, _)| *ip == peer_ip) {
            return false;
        }
        if recent.len() >= DISCO_PING_MAX_ENTRIES {
            recent.pop_front();
        }
        recent.push_back((peer_ip, now));
        true
    }
}

fn global_disco_limiter() -> &'static DiscoPingLimiter {
    static LIMITER: OnceLock<DiscoPingLimiter> = OnceLock::new();
    LIMITER.get_or_init(DiscoPingLimiter::default)
}

pub fn spawn_disco_ping(peer_ip: IpAddr) {
    if !global_disco_limiter().allow(peer_ip, Instant::now()) {
        return;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    handle.spawn(async move {
        let lookup = tokio::time::timeout(
            DISCO_PING_TIMEOUT,
            tokio::task::spawn_blocking(rdx_session::find_local_tailscale),
        )
        .await;
        let Ok(Ok(Ok(TailscaleBackend::Api(api)))) = lookup else {
            return;
        };
        let _ = tokio::time::timeout(DISCO_PING_TIMEOUT, api.ping(peer_ip)).await;
    });
}

pub fn spawn_disco_ping_with(
    local: Arc<dyn LocalTailscale>,
    peer_ip: IpAddr,
    limiter: &DiscoPingLimiter,
) -> bool {
    if !limiter.allow(peer_ip, Instant::now()) {
        return false;
    }
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    handle.spawn(async move {
        let _ = tokio::time::timeout(DISCO_PING_TIMEOUT, local.ping(peer_ip)).await;
    });
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::{
        Answer, Asked, Changes, NoAnswer, Peers, PingReport, Proto, RelayRegion, Subject,
    };
    use std::net::{Ipv4Addr, Ipv6Addr};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn peer_path_maps_all_routes_to_host_tailscale_route() {
        assert_eq!(map_peer_path(None), None);

        let direct = PeerPath {
            route: Route::Direct,
            last_handshake: None,
            online: true,
        };
        assert_eq!(map_peer_path(Some(&direct)), Some(TailscaleRoute::Direct));

        let peer_relay = PeerPath {
            route: Route::PeerRelay,
            last_handshake: None,
            online: true,
        };
        assert_eq!(
            map_peer_path(Some(&peer_relay)),
            Some(TailscaleRoute::PeerRelay)
        );

        let relayed_no_region = PeerPath {
            route: Route::Relayed { region: None },
            last_handshake: None,
            online: true,
        };
        assert_eq!(
            map_peer_path(Some(&relayed_no_region)),
            Some(TailscaleRoute::Relayed)
        );

        let relayed_region = PeerPath {
            route: Route::Relayed {
                region: RelayRegion::new("nyc"),
            },
            last_handshake: None,
            online: true,
        };
        assert_eq!(
            map_peer_path(Some(&relayed_region)),
            Some(TailscaleRoute::Relayed)
        );

        let unknown = PeerPath {
            route: Route::Unknown,
            last_handshake: None,
            online: false,
        };
        assert_eq!(map_peer_path(Some(&unknown)), Some(TailscaleRoute::Unknown));
    }

    #[test]
    fn live_changes_selects_30s_backstop_vs_3s_cli_poll_and_timeout_exceeds_deadline() {
        assert_eq!(tailnet_refresh_interval(true), Duration::from_secs(30));
        assert_eq!(tailnet_refresh_interval(false), Duration::from_secs(3));
        assert!(TAILNET_REFRESH_TIMEOUT >= Duration::from_secs(4));
    }

    #[test]
    fn session_policy_enforces_view_only_and_feature_gates() {
        let unrestricted = SessionPolicy::from_granted(None);
        assert!(!unrestricted.is_view_only());
        assert!(unrestricted.allows_input());
        assert!(unrestricted.should_enable_clipboard(true));
        assert!(unrestricted.should_enable_audio(true));
        assert!(unrestricted.should_enable_mic(true));
        assert!(unrestricted.should_enable_stills(true));
        assert_eq!(
            unrestricted.should_send_grant(Some([7u8; 24])),
            Some([7u8; 24])
        );

        let legacy = SessionPolicy::from_granted(Some(GrantedPolicy::legacy_owner_full()));
        assert!(!legacy.is_view_only());
        assert!(legacy.allows_input());
        assert!(legacy.should_enable_clipboard(true));
        assert!(legacy.should_enable_audio(true));
        assert!(legacy.should_enable_mic(true));
        assert!(legacy.should_enable_stills(true));

        let view_only = SessionPolicy::from_granted(Some(GrantedPolicy {
            allow_view: true,
            allow_control: false,
            allow_clipboard: false,
            allow_audio: false,
            allow_mic: false,
            allow_mcp: false,
            delegated: true,
        }));
        assert!(view_only.is_view_only());
        assert!(!view_only.allows_input());
        assert_eq!(view_only.should_send_grant(Some([9u8; 24])), None);
        assert!(!view_only.should_enable_clipboard(true));
        assert!(!view_only.should_enable_audio(true));
        assert!(!view_only.should_enable_mic(true));
        assert!(!view_only.should_enable_stills(true));

        let mixed = SessionPolicy::from_granted(Some(GrantedPolicy {
            allow_view: true,
            allow_control: true,
            allow_clipboard: false,
            allow_audio: true,
            allow_mic: false,
            allow_mcp: false,
            delegated: false,
        }));
        assert!(!mixed.is_view_only());
        assert!(mixed.allows_input());
        assert_eq!(mixed.should_send_grant(Some([3u8; 24])), Some([3u8; 24]));
        assert!(!mixed.should_enable_clipboard(true));
        assert!(mixed.should_enable_audio(true));
        assert!(!mixed.should_enable_audio(false));
        assert!(!mixed.should_enable_mic(true));
        assert!(!mixed.should_enable_stills(true));
    }

    #[test]
    fn disco_ping_limiter_enforces_cooldown_and_bounds_entries() {
        let limiter = DiscoPingLimiter::new(Duration::from_secs(30));
        let start = Instant::now();
        let peer_a = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        let peer_b = IpAddr::V6(Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1));

        assert!(limiter.allow(peer_a, start));
        assert!(!limiter.allow(peer_a, start + Duration::from_secs(5)));
        assert!(limiter.allow(peer_b, start + Duration::from_secs(5)));
        assert!(limiter.allow(peer_a, start + Duration::from_secs(30)));

        for index in 0..32u8 {
            let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10 + index));
            assert!(limiter.allow(ip, start + Duration::from_secs(31)));
        }
        assert!(limiter.recent.lock().unwrap().len() <= DISCO_PING_MAX_ENTRIES);
    }

    struct StubTailscale {
        pings: Arc<AtomicUsize>,
        fail: bool,
    }

    impl LocalTailscale for StubTailscale {
        fn status(&self, _peers: Peers) -> Asked<'_, Answer> {
            Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
        }

        fn whois(&self, _proto: Proto, _subject: Subject) -> Asked<'_, Answer> {
            Box::pin(async { Err(NoAnswer::DaemonUnavailable) })
        }

        fn changes(&self) -> Changes {
            Changes::none()
        }

        fn ping(&self, _ip: IpAddr) -> Asked<'_, PingReport> {
            self.pings.fetch_add(1, Ordering::SeqCst);
            let fail = self.fail;
            Box::pin(async move {
                if fail {
                    Err(NoAnswer::DaemonUnavailable)
                } else {
                    Ok(PingReport::default())
                }
            })
        }
    }

    #[tokio::test]
    async fn spawn_disco_ping_fires_once_per_cooldown_and_ignores_errors() {
        let pings = Arc::new(AtomicUsize::new(0));
        let stub: Arc<dyn LocalTailscale> = Arc::new(StubTailscale {
            pings: Arc::clone(&pings),
            fail: true,
        });
        let limiter = DiscoPingLimiter::new(Duration::from_secs(30));
        let peer = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 42));

        assert!(spawn_disco_ping_with(Arc::clone(&stub), peer, &limiter));
        assert!(!spawn_disco_ping_with(Arc::clone(&stub), peer, &limiter));

        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(pings.load(Ordering::SeqCst), 1);
    }
}
