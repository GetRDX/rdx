//! Which pages the home window can show, which tab stands for each, and where the keyboard goes
//! when nothing holds it. The router itself is [`crate::home::Home::show_page`]; these are its
//! decisions, apart from GPUI.

use crate::blocks::NowMark;
use crate::kit::PLATFORM;
use rdx_app_chrome::hub::{HostBlock, Mark, Page, Reading};
use rdx_words::app_shell;

/// The sidebar's tabs, ordered so slots 1 to 4 match Go shortcuts (`Cmd/Ctrl-1..4`) and Settings
/// sits at the foot with `Cmd/Ctrl-,`.
pub const TABS: [Page; 5] = [
    Page::Devices,
    Page::ThisPc,
    Page::GuestLinks,
    Page::Account,
    Page::Settings,
];

/// Whether the home window can show `page`: every tab's page, never the Welcome, which covers
/// the window instead.
pub fn is_reachable(page: Page) -> bool {
    matches!(
        page,
        Page::Devices | Page::ThisPc | Page::GuestLinks | Page::Settings | Page::Account
    )
}

/// What this computer's host does now, over the lead of This PC's and Computers' now block:
/// from the host's own reading, the last good one where a later read failed; none until the host
/// has been read, or where no read ever went well.
pub fn now_mark(host: Reading<HostBlock>) -> Option<NowMark> {
    match host {
        Reading::Got(block)
        | Reading::Failed {
            stale: Some(block), ..
        } => Some(NowMark {
            is_live: block.is_live,
            label: block.label,
        }),
        _ => None,
    }
}

/// The words of a page's tab, which the Go menu names its items by too.
pub fn tab_title(page: Page) -> &'static str {
    match page {
        Page::ThisPc => app_shell::this_computer(PLATFORM),
        other => other.title(),
    }
}

/// The place of `page`'s tab in the sidebar, if it has one.
pub fn tab_of(page: Page) -> Option<usize> {
    TABS.iter().position(|tab| *tab == page)
}

/// Where the keyboard goes when nothing in the window holds it any more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    /// The computer row the focus was in.
    Row,
    /// The search field.
    Search,
    /// The selected page's tab.
    Tab,
}

/// Where the keyboard goes on `page` when it is lost without a key press. The Devices page
/// looks for its row, then its search field; any other page takes its tab, since the search
/// field is not on screen there.
pub fn recovery(page: Page, is_row_listed: bool) -> Recovery {
    match (page, is_row_listed) {
        (Page::Devices, true) => Recovery::Row,
        (Page::Devices, false) => Recovery::Search,
        _ => Recovery::Tab,
    }
}

/// What a tab shows beside its name, with its mark: who is signed in on Account, how many links
/// are live on Guest Links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Aside {
    pub mark: Mark,
    pub words: String,
    /// The tab's accessible name in place of the page's, which then says what `words` count;
    /// None: the name stays the page's and `words` are the tab's description.
    pub name: Option<String>,
}

/// The Account tab's aside for what the hub read of who is signed in.
pub fn account_aside(signed_in: &Reading<Option<String>>) -> Option<Aside> {
    let Reading::Got(who) = signed_in else {
        return None;
    };
    Some(match who {
        Some(email) => Aside {
            mark: Mark::Ok,
            words: email.clone(),
            name: None,
        },
        None => Aside {
            mark: Mark::Idle,
            words: rdx_words::app_shell::NOT_SIGNED_IN.to_owned(),
            name: None,
        },
    })
}

/// The Guest Links tab's aside for how many links the hub read as live: the figure with the ok
/// mark, named "Guest Links, n live", while one or more is; nothing while none is, the list is
/// read or its read failed.
pub fn guest_links_aside(live: &Reading<usize>) -> Option<Aside> {
    match live {
        Reading::Got(count) if *count > 0 => Some(Aside {
            mark: Mark::Ok,
            words: count.to_string(),
            name: Some(rdx_words::interface::guest_links_live(*count)),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_words::app_shell;

    /// The Account tab says who is signed in beside its name, as the status line does: a
    /// signed-in email with the ok mark, no one with the idle mark, and nothing while the
    /// status is read or after a read that failed.
    #[test]
    fn the_account_tab_shows_who_is_signed_in_once_the_status_says_so() {
        let shown = |reading: Reading<Option<String>>| account_aside(&reading);
        assert_eq!(
            shown(Reading::Got(Some("pe•••@example.com".to_owned()))),
            Some(Aside {
                mark: Mark::Ok,
                words: "pe•••@example.com".to_owned(),
                name: None,
            })
        );
        assert_eq!(
            shown(Reading::Got(None)),
            Some(Aside {
                mark: Mark::Idle,
                words: app_shell::NOT_SIGNED_IN.to_owned(),
                name: None,
            })
        );
        for unsaid in [
            Reading::Quiet,
            Reading::Waiting,
            Reading::Still,
            Reading::Failed {
                sentence: "The status could not be read.".to_owned(),
                stale: Some(Some("pe•••@example.com".to_owned())),
            },
        ] {
            assert_eq!(shown(unsaid.clone()), None, "{unsaid:?}");
        }
    }

    /// The Guest Links tab counts the live links beside its name, with the ok mark, and is named
    /// with what the figure counts; it shows nothing while none is live, while the list is read
    /// or after a read that failed.
    #[test]
    fn the_guest_links_tab_counts_live_links_once_the_list_says_so() {
        for count in [1, 3] {
            assert_eq!(
                guest_links_aside(&Reading::Got(count)),
                Some(Aside {
                    mark: Mark::Ok,
                    words: count.to_string(),
                    name: Some(rdx_words::interface::guest_links_live(count)),
                })
            );
        }
        for unsaid in [
            Reading::Got(0),
            Reading::Quiet,
            Reading::Waiting,
            Reading::Still,
            Reading::Failed {
                sentence: "The links could not be read.".to_owned(),
                stale: Some(2),
            },
        ] {
            assert_eq!(guest_links_aside(&unsaid), None, "{unsaid:?}");
        }
    }

    /// Every tab of the sidebar opens its page; none is drawn disabled.
    #[test]
    fn every_tab_opens_its_page() {
        for page in TABS {
            assert!(is_reachable(page), "{page:?}");
        }
    }

    /// The now block's mark is the host's own reading: live or idle with its label, the last
    /// good one under a read that failed, and nothing before a read went well.
    #[test]
    fn the_now_mark_is_the_hosts_last_good_reading() {
        let block = |is_live: bool| HostBlock {
            is_live,
            label: "This Mac · hosting".to_owned(),
            lead: "Others can connect".to_owned(),
            note: "",
            control: rdx_app_chrome::hub::Control::Button {
                act: rdx_app_chrome::hub::Act::StartHosting,
                label: "Start Hosting".to_owned(),
                is_accent: true,
                enabled: true,
                hint: None,
                spoken: None,
            },
        };
        let mark = |is_live| NowMark {
            is_live,
            label: "This Mac · hosting".to_owned(),
        };
        for is_live in [true, false] {
            assert_eq!(now_mark(Reading::Got(block(is_live))), Some(mark(is_live)));
        }
        let stale = Reading::Failed {
            sentence: "The status could not be read.".to_owned(),
            stale: Some(block(true)),
        };
        assert_eq!(now_mark(stale), Some(mark(true)));
        for unread in [
            Reading::Quiet,
            Reading::Waiting,
            Reading::Still,
            Reading::Failed {
                sentence: "The status could not be read.".to_owned(),
                stale: None,
            },
        ] {
            assert_eq!(now_mark(unread.clone()), None, "{unread:?}");
        }
    }

    /// The hidden search field is never where a lost focus lands: off the Devices page the
    /// keyboard goes to the selected tab, whatever the row was.
    #[test]
    fn a_lost_focus_goes_to_the_search_field_only_on_the_devices_page() {
        assert_eq!(recovery(Page::Devices, true), Recovery::Row);
        assert_eq!(recovery(Page::Devices, false), Recovery::Search);
        assert_eq!(recovery(Page::Settings, true), Recovery::Tab);
        assert_eq!(recovery(Page::Settings, false), Recovery::Tab);
    }
}
