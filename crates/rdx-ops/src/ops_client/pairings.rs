//! In-process saved pairings CRUD (`list`, `rename`, `forget`) for [`super::OpsClient`].

use rdx_control::app_bridge::{Answer, Done, Pairing, Pairings};
use rdx_words::app_bridge as words;

pub fn list() -> Answer {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        use crate::devices::{Relationship, Status as PairingStatus};
        let listed = match crate::devices::saved() {
            Ok(listed) => listed,
            Err(sentence) => return Answer::Refused { sentence },
        };
        let pairings = listed
            .pairings
            .iter()
            .map(|pairing| Pairing {
                id: pairing.id.clone(),
                relationship: match pairing.relationship {
                    Relationship::JoinableHost => "joinable_host",
                    Relationship::ControlsThisComputer => "controls_this_computer",
                }
                .to_owned(),
                status: match pairing.status {
                    PairingStatus::Paired => "paired",
                    PairingStatus::Pending => "pending",
                    PairingStatus::Forgotten => "forgotten",
                }
                .to_owned(),
                label: pairing.list_name(),
                name: pairing.name.clone(),
                is_typed_name: pairing.name.is_some()
                    && pairing.name_kind != Some(crate::pairing_names::Kind::Automatic),
                address: pairing.address.clone(),
            })
            .collect();
        Answer::Pairings(Pairings {
            pairings,
            lines: listed
                .names_warning
                .map(str::to_owned)
                .into_iter()
                .collect(),
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    Answer::Refused {
        sentence: words::NOT_ON_THIS_PLATFORM.to_owned(),
    }
}

pub fn rename(id: &str, name: Option<&str>) -> Answer {
    let Some(id) = super::not_a_flag(id) else {
        return Answer::Refused {
            sentence: words::UNREADABLE_NAME.to_owned(),
        };
    };
    let validated_name = match name {
        Some(name) => match super::not_a_flag(name) {
            Some(valid) => Some(valid),
            None => {
                return Answer::Refused {
                    sentence: words::UNREADABLE_NAME.to_owned(),
                };
            }
        },
        None => None,
    };
    if pairing_is_gone(id, &live_pairings()) {
        return Answer::Done(Done {
            ok: false,
            lines: vec![words::PAIRING_GONE.to_owned()],
        });
    }
    let words: Vec<&str> = match validated_name {
        Some(name) => vec!["name", id, name],
        None => vec!["name", id, "--clear"],
    };
    let cmd = match crate::devices::parse(&words) {
        Ok(cmd) => cmd,
        Err(sentence) => {
            return Answer::Done(Done {
                ok: false,
                lines: vec![sentence.to_owned()],
            });
        }
    };
    let mut out = Vec::new();
    let res = crate::devices::run(cmd, &mut out);
    Answer::Done(super::done_from_run(res, out))
}

pub fn forget(id: &str) -> Answer {
    let Some(id) = super::not_a_flag(id) else {
        return Answer::Refused {
            sentence: words::UNREADABLE_NAME.to_owned(),
        };
    };
    if pairing_is_gone(id, &live_pairings()) {
        return Answer::Done(Done {
            ok: false,
            lines: vec![words::PAIRING_GONE.to_owned()],
        });
    }
    let cmd = match crate::devices::parse(&["forget", id]) {
        Ok(cmd) => cmd,
        Err(sentence) => {
            return Answer::Done(Done {
                ok: false,
                lines: vec![sentence.to_owned()],
            });
        }
    };
    let mut out = Vec::new();
    let res = crate::devices::run(cmd, &mut out);
    Answer::Done(super::done_from_run(res, out))
}

fn live_pairings() -> Option<Vec<String>> {
    #[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
    {
        let listed = crate::devices::saved().ok()?;
        let live = listed
            .pairings
            .iter()
            .filter(|pairing| pairing.status != crate::devices::Status::Forgotten);
        Some(live.map(|pairing| pairing.id.clone()).collect())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    None
}

fn pairing_is_gone(id: &str, live: &Option<Vec<String>>) -> bool {
    live.as_ref()
        .is_some_and(|live| !live.iter().any(|kept| kept == id))
}
