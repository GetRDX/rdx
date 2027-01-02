//! Who this computer's host lets in over Tailscale, for the RDX app's bridge
//! (`Request::AccessList`): what `rdx host access` reads, as data the app words itself. No
//! sentence, command, Tailscale node, address or path goes into it; the device names are its
//! only text.
use super::rule::{self, Standing};
use super::view::{self, Grant, Row, View};
use crate::discovery::{self, NoProgram, Unread};
use rdx_control::app_bridge::{AccessDevice, AccessGrant, AccessList, AccessRule, TailscaleUnread};
use rdx_session::access::HostLookup;

/// Reads what `rdx host access` shows, as it reads it: the running host and its report once,
/// then the devices. An isolated run reads neither the host nor the devices it refused.
pub fn for_app() -> AccessList {
    let is_isolated = discovery::state_dir_override().is_some();
    let rule = if is_isolated {
        AccessRule::Isolated
    } else {
        let running = super::running_host();
        let (standing, report) = Standing::read_with_report(&running);
        rule_of(standing, rule::host_lookup(&running, &report).as_ref())
    };
    list_of(rule, &view::load(!is_isolated))
}

/// What is known of the host. A confirmed host whose own report says it found no Tailscale to
/// ask lets nobody in, whatever the grants below say.
fn rule_of(standing: Standing, host_lookup: Option<&HostLookup>) -> AccessRule {
    match (standing, host_lookup) {
        (Standing::NoHost, _) => AccessRule::NoHost,
        (Standing::Confirmed, None) => AccessRule::GrantedOnly,
        (Standing::Confirmed, Some(_)) => AccessRule::Nobody,
        (Standing::Older, _) => AccessRule::Older,
        (Standing::Unchecked, _) => AccessRule::Unchecked,
    }
}

fn list_of(rule: AccessRule, view: &View) -> AccessList {
    AccessList {
        rule,
        devices: view.rows.iter().map(device_of).collect(),
        unread: view.unread.as_ref().map(unread_of),
        refused_unreadable: view.is_asked_unreadable,
    }
}

/// A row as the app shows it: its own name, grant and time. Its node, and the command's
/// placeholder for a device with no name, are not sent.
fn device_of(row: &Row) -> AccessDevice {
    AccessDevice {
        name: row.own_name.clone(),
        grant: match row.grant {
            Grant::Granted | Grant::Structured(_) => AccessGrant::Granted,
            Grant::NotGranted => AccessGrant::NotGranted,
            Grant::NotUnderstood => AccessGrant::NotUnderstood,
            Grant::Unknown => AccessGrant::Unknown,
        },
        refused_secs_ago: row.tried,
    }
}

/// Why Tailscale was not read, without the lookup's line, which names a path.
fn unread_of(unread: &Unread) -> TailscaleUnread {
    match unread {
        Unread::NoProgram(NoProgram::NotFound) => TailscaleUnread::NotFound,
        Unread::NoProgram(NoProgram::Refused(_) | NoProgram::Endpoint(_)) => {
            TailscaleUnread::Refused
        }
        Unread::Failed(_) => TailscaleUnread::NoAnswer,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The app is told what the command judges of the host, never more: only a confirmed host
    /// or none has the rule stated as its own, and a confirmed host whose report says it asks
    /// no Tailscale is said to let nobody in.
    #[test]
    fn the_rule_is_what_the_command_judges_of_the_running_host() {
        let refused = HostLookup::Refused {
            line: "RDX does not use /usr/local/bin/tailscale.".into(),
        };
        for (standing, lookup, expected) in [
            (Standing::NoHost, None, AccessRule::NoHost),
            (Standing::Confirmed, None, AccessRule::GrantedOnly),
            (
                Standing::Confirmed,
                Some(&HostLookup::NotFound),
                AccessRule::Nobody,
            ),
            (Standing::Confirmed, Some(&refused), AccessRule::Nobody),
            (Standing::Older, None, AccessRule::Older),
            (Standing::Unchecked, None, AccessRule::Unchecked),
        ] {
            assert_eq!(rule_of(standing, lookup), expected, "{standing:?}");
        }
    }

    /// The answer holds the device names and the bridge's words for the rest: not the rows'
    /// Tailscale nodes, nor the lookup's line with its path, nor any sentence or command the
    /// command prints beside them.
    #[test]
    fn the_list_carries_names_grants_and_times_and_no_node_path_or_sentence() {
        let row = |name: &str, own: Option<&str>, node: Option<&str>, grant, tried| Row {
            name: name.into(),
            own_name: own.map(str::to_owned),
            node: node.map(str::to_owned),
            grant,
            tried,
        };
        let view = View {
            rows: vec![
                row("Den", Some("Den"), Some("node-den"), Grant::NotGranted, Some(300)),
                row("Loft", Some("Loft"), None, Grant::NotUnderstood, None),
                row("studio (Studio)", Some("studio (Studio)"), Some("node-studio"), Grant::Granted, None),
                row("(unnamed)", None, None, Grant::Unknown, Some(9_000)),
                row("garden ((unnamed))", Some("garden"), Some("node-garden"), Grant::Unknown, None),
            ],
            unread: Some(Unread::NoProgram(NoProgram::Refused(
                "RDX does not use /usr/local/bin/tailscale: the program belongs to another account.".into(),
            ))),
            is_asked_unreadable: true,
        };
        let list = list_of(
            rule_of(Standing::Confirmed, Some(&HostLookup::NotFound)),
            &view,
        );
        assert_eq!(
            serde_json::to_string(&list).unwrap(),
            r#"{"rule":"nobody","devices":[{"name":"Den","grant":"not_granted","refused_secs_ago":300},{"name":"Loft","grant":"not_understood","refused_secs_ago":null},{"name":"studio (Studio)","grant":"granted","refused_secs_ago":null},{"name":null,"grant":"unknown","refused_secs_ago":9000},{"name":"garden","grant":"unknown","refused_secs_ago":null}],"unread":"refused","refused_unreadable":true}"#
        );
        for (unread, expected) in [
            (
                Unread::NoProgram(NoProgram::NotFound),
                TailscaleUnread::NotFound,
            ),
            (
                Unread::NoProgram(NoProgram::Endpoint("RDX does not use the endpoint.".into())),
                TailscaleUnread::Refused,
            ),
            (
                Unread::Failed(rdx_words::TAILSCALE_NOT_RUNNING),
                TailscaleUnread::NoAnswer,
            ),
        ] {
            assert_eq!(unread_of(&unread), expected, "{unread:?}");
        }
    }
}
