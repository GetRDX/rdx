//! What the agent's `list_apps` and `connect` with `app` ask of this computer: the
//! applications a host can show alone, and the identifier a name the agent typed stands for.
//! Names settle as `rdx stream` settles them (`installed_viewer::open_named`), but a name the
//! host does not list is refused in a sentence of the agent's own (`rdx_words::agent`), and a
//! name on the local network in another. Neither names a command line, a path, an address of
//! this computer or `forget-key`. The refusals of the code `rdx stream` shares keep its
//! words: an apps request that ended in a session error (fixed words, none of which names a
//! path or `forget-key`), and a host that cannot be resolved (`installed_viewer::join_error`,
//! whose Tailscale reasons end in a hint that names `rdx join` and `rdx devices`).

use serde_json::Value;

use rdx_agent::Target;
use rdx_session::AppsAnswer;

/// The applications `host` can show alone, as `list_apps` answers.
pub(super) fn apps(host: &str) -> Result<Value, String> {
    apps_with(
        host,
        &super::resolve,
        &crate::installed_viewer::listing_for_agent,
    )
}

/// The identifier `connect` names to `host` for the `typed` text of the agent.
pub(super) fn app_to_open(host: &str, typed: &str) -> Result<String, String> {
    app_to_open_with(
        host,
        typed,
        &super::resolve,
        &crate::installed_viewer::listing_for_agent,
    )
}

/// What the host the agent named lists, asked of the Tailscale device it resolves to. None
/// for a host on the local network, which cannot be asked.
fn listing_of(
    host: &str,
    resolve: &dyn Fn(&str) -> Result<Target, String>,
    listing: &dyn Fn(&str) -> Result<Option<AppsAnswer>, String>,
) -> Result<Option<AppsAnswer>, String> {
    match resolve(host)? {
        Target::Tailscale { device } => listing(&device),
        Target::Lan { .. } => Ok(None),
    }
}

fn apps_with(
    host: &str,
    resolve: &dyn Fn(&str) -> Result<Target, String>,
    listing: &dyn Fn(&str) -> Result<Option<AppsAnswer>, String>,
) -> Result<Value, String> {
    match listing_of(host, resolve, listing)? {
        Some(AppsAnswer::Listed { apps, has_more }) => {
            Ok(serde_json::json!({ "apps": apps, "has_more": has_more }))
        }
        Some(AppsAnswer::Unsupported) => Err(rdx_words::stream::UNSUPPORTED.into()),
        None => Err(rdx_words::agent::APP_NEEDS_IDENTIFIER_ON_LAN.into()),
    }
}

fn app_to_open_with(
    host: &str,
    typed: &str,
    resolve: &dyn Fn(&str) -> Result<Target, String>,
    listing: &dyn Fn(&str) -> Result<Option<AppsAnswer>, String>,
) -> Result<String, String> {
    let listing = listing_of(host, resolve, listing)?;
    let is_on_lan = listing.is_none();
    match crate::installed_viewer::open_named(listing, typed, rdx_words::agent::no_such_app) {
        Ok(id) => Ok(id),
        // `rdx stream`'s sentence names command lines.
        Err(_) if is_on_lan => Err(rdx_words::agent::APP_NEEDS_IDENTIFIER_ON_LAN.into()),
        Err(refused) => Err(refused.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_session::HostApp;
    use rdx_words::stream as words;

    fn app(id: &str, name: &str) -> HostApp {
        HostApp {
            id: id.to_owned(),
            name: name.to_owned(),
            is_running: id.ends_with("Devices"),
        }
    }

    fn listed(apps: Vec<HostApp>) -> Result<Option<AppsAnswer>, String> {
        Ok(Some(AppsAnswer::Listed {
            apps,
            has_more: false,
        }))
    }

    /// The host `desk` is the Tailscale device `desk-node`; `dock` is on the local network.
    fn resolve(host: &str) -> Result<Target, String> {
        match host {
            "desk" => Ok(Target::Tailscale {
                device: "desk-node".to_owned(),
            }),
            "dock" => Ok(Target::lan("192.0.2.7")),
            other => Err(format!("{other} names no host")),
        }
    }

    fn open(
        host: &str,
        typed: &str,
        listing: Result<Option<AppsAnswer>, String>,
    ) -> Result<String, String> {
        app_to_open_with(host, typed, &resolve, &|device| {
            assert_eq!(device, "desk-node", "only a Tailscale device is asked");
            listing.clone()
        })
    }

    /// A name is settled by the list of the Tailscale host as `rdx stream` settles it, and an
    /// identifier the list lacks goes to the host as typed; what is neither is refused in the
    /// agent's words.
    #[test]
    fn a_name_is_settled_by_the_hosts_list_as_rdx_stream_settles_it() {
        let list = || {
            listed(vec![
                app("com.apple.dt.Devices", "Devices"),
                app("com.apple.TextEdit", "TextEdit"),
            ])
        };
        assert_eq!(
            open("desk", "DEVICES", list()),
            Ok("com.apple.dt.Devices".into())
        );
        assert_eq!(
            open("desk", "com.example.Other", list()),
            Ok("com.example.Other".into())
        );
        assert_eq!(
            open("desk", "Pages", list()),
            Err(rdx_words::agent::no_such_app("Pages"))
        );
        let twice = listed(vec![app("a.Notes", "Notes"), app("b.notes", "Notes")]);
        assert_eq!(
            open("desk", "notes", twice),
            Err(words::ambiguous("notes", &["a.Notes", "b.notes"]))
        );
        let unsupported = Ok(Some(AppsAnswer::Unsupported));
        assert_eq!(
            open("desk", "Devices", unsupported),
            Err(words::UNSUPPORTED.into())
        );
    }

    /// Over the local network the host cannot be asked: an identifier goes as typed and a
    /// name is refused in a sentence that names no command line.
    #[test]
    fn over_the_local_network_only_an_identifier_is_opened() {
        let never =
            |_: &str| -> Result<Option<AppsAnswer>, String> { panic!("a LAN host is not asked") };
        let on_dock = |typed| app_to_open_with("dock", typed, &resolve, &never);
        assert_eq!(
            on_dock("com.apple.dt.Devices"),
            Ok("com.apple.dt.Devices".into())
        );
        assert_eq!(on_dock("notepad.exe"), Ok("notepad.exe".into()));
        assert_eq!(
            on_dock("Devices"),
            Err(rdx_words::agent::APP_NEEDS_IDENTIFIER_ON_LAN.into())
        );
    }

    /// The list is the host's, as `list_apps` shows it; a host that lists nothing, one on the
    /// local network, and a host that cannot be asked each say why in their own words.
    #[test]
    fn list_apps_shows_the_hosts_list_and_says_why_it_has_none() {
        let shown = apps_with("desk", &resolve, &|_| {
            listed(vec![app("com.apple.dt.Devices", "Devices")])
        });
        let expected = serde_json::json!({"apps": [{"id": "com.apple.dt.Devices",
            "name": "Devices", "running": true}], "has_more": false});
        assert_eq!(shown, Ok(expected));
        let unsupported = apps_with("desk", &resolve, &|_| Ok(Some(AppsAnswer::Unsupported)));
        assert_eq!(unsupported, Err(words::UNSUPPORTED.into()));
        let on_lan = apps_with("dock", &resolve, &|_| panic!("a LAN host is not asked"));
        assert_eq!(
            on_lan,
            Err(rdx_words::agent::APP_NEEDS_IDENTIFIER_ON_LAN.into())
        );
        let refused = apps_with("desk", &resolve, &|_| Err("not allowed".into()));
        assert_eq!(refused, Err("not allowed".into()));
        assert_eq!(
            apps_with("lab", &resolve, &|_| unreachable!()),
            Err("lab names no host".into())
        );
    }
}
