//! The applications a Tailscale host can open for a session of one application's window
//! (`rdx stream`), for a shell's app browser: the same question `rdx stream <target>` asks
//! before it opens anything, asked as the host's status is. A host over the local network is
//! not asked; a session there names the application by its identifier.

use std::panic::{catch_unwind, AssertUnwindSafe};

use rdx_session::{AppsAnswer, HostApp};

/// One application the host lists: running ones come first, in the host's order.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAppEntry {
    /// What the session names it by ([`SessionOptions::app`](super::SessionOptions)).
    pub id: String,
    pub name: String,
    pub is_running: bool,
}

/// What a host answered: its applications, or why there are none to show.
#[cfg_attr(feature = "bindings", derive(uniffi::Record))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostAppList {
    pub apps: Vec<HostAppEntry>,
    /// The host has more than it sent.
    pub has_more: bool,
    /// Why the list is empty or could not be had, in the core's words. None for a list.
    pub sentence: Option<String>,
}

/// Asks the Tailscale host `device` for its applications. Blocks while the host is looked up
/// and asked, so a shell calls it away from its main thread.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn host_apps(device: String) -> HostAppList {
    let asked = catch_unwind(AssertUnwindSafe(|| {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?;
        Some(runtime.block_on(crate::connect::apps_over_tailscale(&device)))
    }));
    match asked {
        Ok(Some(Ok(answer))) => listed(answer),
        Ok(Some(Err(refusal))) => refused(
            refusal
                .told
                .or_else(|| crate::told::failed(refusal.reason, false)),
        ),
        Ok(None) | Err(_) => refused(None),
    }
}

/// Whether `text` can name an application to a host as typed: a bundle identifier, or a
/// Windows program's file name. A host that has it opens it, though its list may not hold it.
#[cfg_attr(feature = "bindings", uniffi::export)]
pub fn is_app_identifier(text: String) -> bool {
    rdx_input::app_window::is_bundle_identifier(text.trim())
}

/// The list of an answer.
pub(crate) fn listed(answer: AppsAnswer) -> HostAppList {
    match answer {
        AppsAnswer::Listed { apps, has_more } => HostAppList {
            sentence: apps
                .is_empty()
                .then(|| rdx_words::stream::NO_APPS.to_owned()),
            apps: apps.into_iter().map(entry).collect(),
            has_more,
        },
        AppsAnswer::Unsupported => refused(Some(rdx_words::stream::UNSUPPORTED.to_owned())),
    }
}

fn entry(app: HostApp) -> HostAppEntry {
    HostAppEntry {
        id: app.id,
        name: app.name,
        is_running: app.is_running,
    }
}

fn refused(sentence: Option<String>) -> HostAppList {
    HostAppList {
        apps: Vec::new(),
        has_more: false,
        sentence: Some(sentence.unwrap_or_else(|| rdx_words::stream::APPS_NOT_ASKED.to_owned())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(id: &str, running: bool) -> HostApp {
        HostApp {
            id: id.into(),
            name: id.rsplit('.').next().unwrap_or(id).into(),
            is_running: running,
        }
    }

    /// The host's order is kept; an empty list and a host that lists none say why.
    #[test]
    fn a_list_keeps_the_hosts_order_and_an_empty_one_says_why() {
        let apps = vec![
            app("com.example.Notes", true),
            app("com.example.Maps", false),
        ];
        let list = listed(AppsAnswer::Listed {
            apps,
            has_more: true,
        });
        assert_eq!(
            list.apps
                .iter()
                .map(|app| (app.id.as_str(), app.is_running))
                .collect::<Vec<_>>(),
            [("com.example.Notes", true), ("com.example.Maps", false)]
        );
        assert!(list.has_more && list.sentence.is_none());
        let empty = listed(AppsAnswer::Listed {
            apps: Vec::new(),
            has_more: false,
        });
        assert_eq!(empty.sentence.as_deref(), Some(rdx_words::stream::NO_APPS));
        let none = listed(AppsAnswer::Unsupported);
        assert!(none.apps.is_empty());
        assert_eq!(
            none.sentence.as_deref(),
            Some(rdx_words::stream::UNSUPPORTED)
        );
    }
}
