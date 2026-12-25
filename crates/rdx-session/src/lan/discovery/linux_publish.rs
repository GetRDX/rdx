use super::{
    policy,
    publication::{service_name, Desired},
    Publication, PublicationState,
};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::Receiver,
        Arc,
    },
    time::{Duration, Instant},
};
use zbus::{connection::Builder, zvariant::OwnedObjectPath, Connection};

const NAME: &str = "org.freedesktop.Avahi";
const SERVER: &str = "org.freedesktop.Avahi.Server";
const GROUP: &str = "org.freedesktop.Avahi.EntryGroup";
const CALL_TIMEOUT: Duration = Duration::from_secs(1);
const BUILD_TIMEOUT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(2);

type Result<T> = std::result::Result<T, ()>;
async fn bounded<T>(future: impl Future<Output = zbus::Result<T>>) -> Result<T> {
    tokio::time::timeout(CALL_TIMEOUT, future)
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

async fn call(
    connection: &Connection,
    owner: &str,
    path: &str,
    interface: &str,
    method: &str,
    body: &(impl serde::ser::Serialize + zbus::zvariant::DynamicType),
) -> Result<zbus::Message> {
    bounded(connection.call_method(Some(owner), path, Some(interface), method, body)).await
}

/// `AVAHI_PUBLISH_NO_REVERSE`: the address's reverse name stays the computer's own.
const NO_REVERSE: u32 = 16;

/// The arguments of `AddAddress` for `host` at `address` (interface, protocol, flags, name,
/// address). The address is one of this computer's, whose reverse name Avahi already
/// publishes for the computer itself, so a second one is refused as a local name collision
/// (seen on a Raspberry Pi) unless the record leaves the reverse name alone.
fn address_entry<'a>(
    interface: i32,
    host: &'a str,
    address: &'a str,
) -> (i32, i32, u32, &'a str, &'a str) {
    (interface, 0, NO_REVERSE, host, address)
}

struct Registration {
    connection: Connection,
    owner: String,
    path: OwnedObjectPath,
}

impl Registration {
    async fn start(desired: Desired) -> std::result::Result<Self, bool> {
        let builder = Builder::address("unix:path=/run/dbus/system_bus_socket")
            .map_err(|_| true)?
            .method_timeout(CALL_TIMEOUT);
        let connection = bounded(builder.build()).await.map_err(|_| true)?;
        let result = tokio::time::timeout(BUILD_TIMEOUT, async {
            let bus = call(
                &connection,
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "GetNameOwner",
                &(NAME,),
            )
            .await?;
            let owner: String = bus.body().deserialize().map_err(|_| ())?;
            zbus::names::UniqueName::try_from(owner.as_str()).map_err(|_| ())?;
            let group = call(&connection, &owner, "/", SERVER, "EntryGroupNew", &()).await?;
            let path: OwnedObjectPath = group.body().deserialize().map_err(|_| ())?;
            for endpoint in &desired.endpoints {
                let interface = i32::try_from(endpoint.interface).map_err(|_| ())?;
                let service = service_name(endpoint, &desired.hint);
                let host = format!("{}.local", service.to_ascii_lowercase());
                let address = endpoint.address.to_string();
                call(
                    &connection,
                    &owner,
                    path.as_str(),
                    GROUP,
                    "AddAddress",
                    &address_entry(interface, &host, &address),
                )
                .await?;
                let txt = vec![
                    b"v=1".to_vec(),
                    format!("key={}", desired.hint).into_bytes(),
                ];
                call(
                    &connection,
                    &owner,
                    path.as_str(),
                    GROUP,
                    "AddService",
                    &(
                        interface,
                        0_i32,
                        0_u32,
                        service.as_str(),
                        "_rdx._tcp",
                        "local",
                        host.as_str(),
                        endpoint.port,
                        txt,
                    ),
                )
                .await?;
            }
            call(&connection, &owner, path.as_str(), GROUP, "Commit", &()).await?;
            Ok::<_, ()>((owner, path))
        })
        .await
        .unwrap_or(Err(()));
        match result {
            Ok((owner, path)) => Ok(Self {
                connection,
                owner,
                path,
            }),
            Err(()) => {
                let closed = tokio::time::timeout(Duration::from_millis(250), connection.close())
                    .await
                    .is_ok_and(|result| result.is_ok());
                Err(closed)
            }
        }
    }

    async fn state(&self) -> Result<PublicationState> {
        let reply = call(
            &self.connection,
            &self.owner,
            self.path.as_str(),
            GROUP,
            "GetState",
            &(),
        )
        .await?;
        let state: i32 = reply.body().deserialize().map_err(|_| ())?;
        Ok(match state {
            2 => PublicationState::Available,
            0 | 1 => PublicationState::Pending,
            _ => PublicationState::Unavailable,
        })
    }

    async fn withdraw(self) -> bool {
        let freed = call(
            &self.connection,
            &self.owner,
            self.path.as_str(),
            GROUP,
            "Free",
            &(),
        )
        .await
        .is_ok();
        let closed = tokio::time::timeout(Duration::from_millis(250), self.connection.close())
            .await
            .is_ok_and(|result| result.is_ok());
        freed || closed
    }
}

pub(super) fn publish(receive: Receiver<Publication>, stop: Arc<AtomicBool>) -> bool {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    let mut current: Option<Registration> = None;
    let mut previous: Option<Desired> = None;
    let mut retry_at = Instant::now();
    let mut clean = true;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Ok(command) = receive.recv() else {
            break;
        };
        let interfaces: Vec<_> = policy::interfaces()
            .into_iter()
            .map(|interface| (interface.index, interface.ip))
            .collect();
        let desired = Desired::parse(&command, &interfaces);
        let state = match desired {
            Ok(desired) => {
                let mut withdrawn = true;
                if previous.as_ref() != Some(&desired) {
                    if let Some(registration) = current.take() {
                        withdrawn = runtime.block_on(registration.withdraw());
                        clean &= withdrawn;
                    }
                    previous = Some(desired.clone());
                    retry_at = Instant::now();
                }
                if desired.endpoints.is_empty() {
                    if withdrawn && clean {
                        PublicationState::Available
                    } else {
                        PublicationState::Unavailable
                    }
                } else {
                    let state = current
                        .as_ref()
                        .map(|registration| runtime.block_on(registration.state()));
                    if state.as_ref().is_some_and(|result| {
                        !matches!(
                            result,
                            Ok(PublicationState::Available | PublicationState::Pending)
                        )
                    }) {
                        if let Some(registration) = current.take() {
                            clean &= runtime.block_on(registration.withdraw());
                        }
                        retry_at = Instant::now() + RETRY;
                    }
                    if current.is_none() && Instant::now() >= retry_at {
                        match runtime.block_on(Registration::start(desired)) {
                            Ok(registration) => current = Some(registration),
                            Err(closed) => {
                                clean &= closed;
                                retry_at = Instant::now() + RETRY;
                            }
                        }
                    }
                    let state =
                        current
                            .as_ref()
                            .map_or(PublicationState::Unavailable, |registration| {
                                runtime
                                    .block_on(registration.state())
                                    .unwrap_or(PublicationState::Unavailable)
                            });
                    if clean {
                        state
                    } else {
                        PublicationState::Unavailable
                    }
                }
            }
            Err(()) => {
                if let Some(registration) = current.take() {
                    clean &= runtime.block_on(registration.withdraw());
                }
                previous = None;
                PublicationState::Unavailable
            }
        };
        let _ = command.done.send(state);
    }
    if let Some(registration) = current {
        clean &= runtime.block_on(registration.withdraw());
    }
    clean
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::SocketAddr, sync::mpsc};

    fn command(routes: &[SocketAddr], key_hint: &str) -> Publication {
        let (done, _) = mpsc::sync_channel(1);
        Publication {
            endpoints: routes.to_vec(),
            key_hint: key_hint.into(),
            done,
        }
    }

    /// An address record leaves the reverse name to the computer's own, as Avahi refuses a
    /// second one for an address it already publishes.
    #[test]
    fn an_address_record_leaves_the_reverse_name_alone() {
        let (interface, protocol, flags, host, address) =
            address_entry(2, "rdx-fixture.local", "192.0.2.1");
        assert_eq!(
            (interface, protocol, host, address),
            (2, 0, "rdx-fixture.local", "192.0.2.1")
        );
        assert_eq!(flags & NO_REVERSE, NO_REVERSE);
    }

    #[test]
    fn publication_capacity_keeps_a_deterministic_subset() {
        let mut routes: Vec<SocketAddr> = (1..=9)
            .rev()
            .map(|suffix| format!("192.0.2.{suffix}:49379").parse().unwrap())
            .collect();
        routes.push(routes[0]);
        let (bounded, truncated) = super::super::bounded_endpoints(&routes);
        assert!(truncated);
        assert_eq!(bounded.len(), 8);
        assert_eq!(bounded[0], "192.0.2.1:49379".parse().unwrap());
        assert_eq!(bounded[7], "192.0.2.8:49379".parse().unwrap());
    }

    #[test]
    fn publisher_starts_without_contacting_avahi() {
        let mut publisher = super::super::Publisher::start().unwrap();
        assert_eq!(publisher.reconcile(&[], &[]), PublicationState::Available);
        assert!(publisher.shutdown());
    }

    #[test]
    fn shutdown_joins_even_when_an_expired_command_fills_the_queue() {
        let (send, receive) = mpsc::sync_channel(1);
        let (entered, started) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let thread = std::thread::spawn(move || {
            receive.recv().unwrap();
            entered.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(50));
            stopped.load(Ordering::Acquire)
        });
        let mut publisher = super::super::Publisher {
            send,
            thread: Some(thread),
            stop,
        };
        assert!(publisher.send.try_send(command(&[], "")).is_ok());
        started.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(publisher.send.try_send(command(&[], "")).is_ok());
        assert!(publisher.shutdown());
    }

    #[test]
    #[ignore = "Requires Avahi and publishes a discovery-only fixture on a private interface"]
    fn native_avahi_publication_and_withdrawal() {
        let interface = policy::interfaces().into_iter().next().unwrap();
        let route = SocketAddr::new(interface.ip.into(), crate::PUBLIC_PORT);
        let mut key = [0_u8; 32];
        getrandom::getrandom(&mut key).unwrap();
        let hint = super::super::key_digest(&key);
        let browser = super::super::Browser::start().unwrap();
        let mut publisher = super::super::Publisher::start().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while publisher.reconcile(&[route], &key) != PublicationState::Available {
            assert!(
                Instant::now() < deadline,
                "Avahi publication did not become available"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        while !browser.snapshot().records.iter().any(|record| {
            record.key_hint.as_deref() == Some(hint.as_str()) && record.routes.contains(&route)
        }) {
            assert!(
                Instant::now() < deadline,
                "browser did not resolve the published route"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(publisher.shutdown());
        let deadline = Instant::now() + Duration::from_secs(5);
        while browser
            .snapshot()
            .records
            .iter()
            .any(|record| record.key_hint.as_deref() == Some(hint.as_str()))
        {
            assert!(
                Instant::now() < deadline,
                "withdrawn service remained visible"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}
