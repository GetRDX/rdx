//! In-process guest link lifecycle (`links`, `revoke`, `create`) using an in-process event
//! channel and [`AtomicBool`] stop flag instead of subprocess stdin/stdout pipes.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use rdx_control::app_bridge::{Answer, GuestEvent, GuestLinkRow, GuestLinks};
use rdx_control::guest::{
    refusal_line, report_line, GuestLine, GuestLinkClient, GuestLinkClose, GuestReport, PlanSource,
};
use rdx_guest_link::LinkStatus;
use rdx_words::app_bridge as bridge_words;
use rdx_words::guest as words;

use crate::host_guest::{self, Asking};

const STOP_POLL: Duration = Duration::from_millis(200);
const SIGN_IN: &str = bridge_words::SIGN_IN_PLACE;

/// Live guest link driven on an in-process worker thread. Dropping it turns the link off.
pub struct GuestLink {
    rx: mpsc::Receiver<GuestEvent>,
    stop: Arc<AtomicBool>,
    stopper_taken: bool,
    is_over: bool,
}

impl GuestLink {
    /// Waits for the next [`GuestEvent`]; returns `None` after [`GuestEvent::Ended`].
    pub fn next_event(&mut self) -> Option<GuestEvent> {
        if self.is_over {
            return None;
        }
        let event = self.rx.recv().ok()?;
        if matches!(event, GuestEvent::Ended { .. }) {
            self.is_over = true;
        }
        Some(event)
    }

    /// Returns a non-blocking stopper handle for another thread. Dropping it unused also turns
    /// the guest link off.
    pub fn stopper(&mut self) -> Option<GuestStop> {
        if self.stopper_taken {
            return None;
        }
        self.stopper_taken = true;
        Some(GuestStop {
            stop: Arc::clone(&self.stop),
        })
    }
}

impl Drop for GuestLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Non-blocking handle that turns off an active [`GuestLink`] from another thread.
pub struct GuestStop {
    stop: Arc<AtomicBool>,
}

impl GuestStop {
    pub fn stop(self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl Drop for GuestStop {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Mints a guest link with the signed-in account's plan and streams [`GuestEvent`]s in-process.
pub fn create(seconds: Option<u64>, input: bool, audio: bool, mic: bool) -> GuestLink {
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = Arc::clone(&stop);
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("rdx-ops-guest".into())
        .spawn(move || {
            let ended = follow_link(seconds, input, audio, mic, &worker_stop, &tx);
            let (ok, line) = match ended {
                Ok(line) => (true, line),
                Err(line) => (false, Some(app_sentence(line))),
            };
            let _ = tx.send(GuestEvent::Ended { ok, line });
        });
    GuestLink {
        rx,
        stop,
        stopper_taken: false,
        is_over: false,
    }
}

fn command_words(seconds: Option<u64>, input: bool, audio: bool, mic: bool) -> Vec<String> {
    let mut words = Vec::new();
    if let Some(seconds) = seconds {
        words.push("--seconds".to_owned());
        words.push(seconds.to_string());
    }
    if input {
        words.push("--input".to_owned());
    }
    if audio {
        words.push("--audio".to_owned());
    }
    if mic {
        words.push("--mic".to_owned());
    }
    words
}

fn follow_link(
    seconds: Option<u64>,
    input: bool,
    audio: bool,
    mic: bool,
    stop: &AtomicBool,
    tx: &mpsc::Sender<GuestEvent>,
) -> Result<Option<String>, String> {
    if mic && !input {
        return Err(rdx_words::mic::MIC_GUEST_DISALLOWED.to_owned());
    }
    if mic && !crate::host_mic::IS_SUPPORTED {
        return Err(rdx_words::mic::cli::NO_SETTING.to_owned());
    }
    let words = command_words(seconds, input, audio, mic);
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let command = host_guest::parse(&words).map_err(str::to_owned)?;
    if let PlanSource::Account { .. } = command.plan {
        let email = crate::local_settings::folder()
            .ok()
            .and_then(|dir| rdx_account::signed_in_as(&dir).ok().flatten());
        if let Some(email) = email {
            let _ = tx.send(GuestEvent::Note {
                line: words::getting_plan(&email),
            });
        }
    }
    let plan = host_guest::plan_for(&command, SIGN_IN)?;
    let asking = Asking::start()?;
    let followed = asking
        .ask(&command, &plan.bytes)
        .and_then(|client| follow(client, stop, tx));
    asking.finish();
    followed
}

fn follow(
    mut client: GuestLinkClient,
    stop: &AtomicBool,
    tx: &mpsc::Sender<GuestEvent>,
) -> Result<Option<String>, String> {
    let mut is_turned_off = false;
    let mut has_answered = false;
    loop {
        if !is_turned_off && stop.load(Ordering::Acquire) {
            is_turned_off = true;
            let _ = client.turn_off();
        }
        let line = match client.next(STOP_POLL) {
            Ok(None) => continue,
            Ok(Some(line)) => line,
            Err(error) => return Err(lost(&error, has_answered).into()),
        };
        has_answered = true;
        match line {
            GuestLine::Report { link, report } => {
                let said = report_line(&link, report);
                match report {
                    GuestReport::Closed {
                        close:
                            GuestLinkClose::ScreenFailed
                            | GuestLinkClose::HostStopped
                            | GuestLinkClose::BillingRefused(_),
                    } => return Err(said),
                    GuestReport::Closed { .. } => return Ok(Some(said)),
                    _ => {
                        if tx.send(GuestEvent::Report { report, line: said }).is_err() {
                            let _ = client.turn_off();
                            return Ok(None);
                        }
                    }
                }
            }
            GuestLine::Ready { url, .. } => {
                if tx
                    .send(GuestEvent::Ready {
                        url: url.as_str().to_owned(),
                    })
                    .is_err()
                {
                    let _ = client.turn_off();
                    return Ok(None);
                }
            }
            GuestLine::Refused(refusal) => return Err(refusal_line(refusal)),
            GuestLine::Unregistered => {
                let _ = client.turn_off();
                return Err(words::LINK_UNREGISTERED.into());
            }
        }
    }
}

fn lost(error: &io::Error, has_answered: bool) -> &'static str {
    if error.kind() == io::ErrorKind::UnexpectedEof && !has_answered {
        words::HOST_UNANSWERED
    } else {
        words::HOST_LOST
    }
}

fn app_sentence(sentence: String) -> String {
    match sentence.as_str() {
        words::ACCOUNT_NO_SERVICE | words::NO_SERVICES => {
            bridge_words::GUEST_NO_ACCOUNT_SERVICE.to_owned()
        }
        words::ELEVATED_INPUT => bridge_words::GUEST_ELEVATED_INPUT.to_owned(),
        words::NO_HOST => bridge_words::GUEST_NO_HOST.to_owned(),
        words::ASKER_NOT_RDX_CLI => bridge_words::GUEST_HOST_MISMATCH.to_owned(),
        words::ASKER_UNCHECKED => bridge_words::GUEST_ASKER_UNCHECKED.to_owned(),
        words::HOST_TEAM_UNREADABLE => bridge_words::GUEST_HOST_UNSIGNED.to_owned(),
        words::HOST_NOT_SERVED => bridge_words::GUEST_HOST_NOT_SERVED.to_owned(),
        words::HOST_STOPPING => bridge_words::GUEST_HOST_STOPPING.to_owned(),
        words::ISOLATED => bridge_words::GUEST_ISOLATED.to_owned(),
        words::SCREEN_UNAVAILABLE => screen_unavailable_sentence().to_owned(),
        words::SCREEN_FAILED => screen_failed_sentence().to_owned(),
        words::ACCOUNT_UNCHECKED => bridge_words::PLAN_UNCHECKED.to_owned(),
        rdx_words::mic::cli::GUEST_MIC_NEEDS_INPUT => {
            rdx_words::mic::MIC_GUEST_DISALLOWED.to_owned()
        }
        _ if sentence == words::account_signed_out(SIGN_IN)
            || sentence == words::account_signed_out(crate::auth_cmd::LOGIN) =>
        {
            bridge_words::GUEST_SIGNED_OUT.to_owned()
        }
        _ if sentence == words::account_sign_in_ended(SIGN_IN)
            || sentence == words::account_sign_in_ended(crate::auth_cmd::LOGIN) =>
        {
            bridge_words::GUEST_SIGN_IN_ENDED.to_owned()
        }
        _ => sentence,
    }
}

fn screen_unavailable_sentence() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        bridge_words::GUEST_SCREEN_UNAVAILABLE_MAC
    }
    #[cfg(target_os = "linux")]
    {
        bridge_words::GUEST_SCREEN_UNAVAILABLE_LINUX
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        bridge_words::GUEST_SCREEN_UNAVAILABLE_WINDOWS
    }
}

fn screen_failed_sentence() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        bridge_words::GUEST_SCREEN_FAILED_MAC
    }
    #[cfg(target_os = "linux")]
    {
        bridge_words::GUEST_SCREEN_FAILED_LINUX
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        bridge_words::GUEST_SCREEN_FAILED_WINDOWS
    }
}

/// Lists the account's guest links directly in-process.
pub fn links() -> Answer {
    match host_guest::owned_links() {
        Err(sentence) => Answer::Refused {
            sentence: app_sentence(sentence),
        },
        Ok(links) => {
            let lines = if links.is_empty() {
                vec![words::LINKS_NONE.to_owned()]
            } else {
                Vec::new()
            };
            let now = crate::owner_table::now();
            let links = links
                .into_iter()
                .map(|(link, row)| {
                    let [id, computer, access, made, expires, last_used, status] = row;
                    GuestLinkRow {
                        id,
                        computer,
                        access,
                        made,
                        expires,
                        last_used,
                        status,
                        is_live: matches!(link.status(now), LinkStatus::Active | LinkStatus::InUse),
                    }
                })
                .collect();
            Answer::GuestLinks(GuestLinks { links, lines })
        }
    }
}

/// Revokes one guest link by ID directly in-process.
pub fn revoke(id: &str) -> Answer {
    let Some(id) = super::not_a_flag(id) else {
        return Answer::Refused {
            sentence: bridge_words::UNREADABLE_NAME.to_owned(),
        };
    };
    let parsed = match host_guest::parse_links(&["revoke", id]) {
        Some(Ok(cmd)) => cmd,
        Some(Err(sentence)) => {
            return Answer::Done(rdx_control::app_bridge::Done {
                ok: false,
                lines: vec![sentence.to_owned()],
            });
        }
        None => {
            return Answer::Refused {
                sentence: bridge_words::UNREADABLE_NAME.to_owned(),
            };
        }
    };
    let mut out = Vec::new();
    let res = host_guest::run_links(&parsed, &mut out);
    Answer::Done(super::done_from_run(res, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_mic_without_input_is_refused_in_process() {
        let mut link = create(Some(600), false, false, true);
        assert_eq!(
            link.next_event(),
            Some(GuestEvent::Ended {
                ok: false,
                line: Some(rdx_words::mic::MIC_GUEST_DISALLOWED.to_owned()),
            })
        );
        assert_eq!(link.next_event(), None);
    }
}
