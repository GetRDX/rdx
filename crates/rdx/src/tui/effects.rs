//! Background work. Each kind of load has one long-lived thread that turns requests into
//! messages for the event loop, so a slow discovery pass never blocks drawing or input.
use super::access::{Asked, Unasked};
use super::app::{Effect, Msg};
use super::commands::{self, CommandOutcome};
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
use super::foreground::ForegroundHandle;
use super::host_access;
use super::host_audio;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
use super::host_code;
use super::host_mic;
use super::host_p2p;
use super::host_status;
use super::listen_worker::ProbeHandle;
use super::local_time;
use super::media_route;
use super::model::{
    DeviceList, DoctorData, PairingList, TailnetRows, TailscaleView, Trackable, TrackingSaved,
};
use super::pairing_watch::{AutomaticName, SnapshotRequest};
use super::session::{OwnerListing, SessionCommand, SessionHandle};
use super::settings::{PrivacyChange, PrivacyRead, ViewerChange, ViewerRead};
use super::tailnet_watch;
use super::target;
use crate::host_access::snippet::{Refusal, Snippet, Source};
use crate::own_host::SignIn;
use crate::tracked_devices::{self, Change, Tracked};
use crate::{devices, discovery, local_settings, pairing_names, refusal};
use std::any::Any;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Sender};
use std::thread;
use std::time::Duration;

/// How long a forget waits before its second try when the viewer's owner process still holds
/// the pairing store. That process exits about 5 s after its connection closes, and the first
/// try already waited 2 s, so the second one starts ~8 s after discovery was paused.
const STORE_RELEASE_WAIT: Duration = Duration::from_secs(6);

/// Work for the thread that watches for new pairings and names them.
enum NamesJob {
    Read(SnapshotRequest),
    Name { id: String, name: AutomaticName },
}

/// Work for the thread that reads and saves the settings file.
enum SettingsJob {
    Read,
    Save(local_settings::Change),
    /// The RDX app's settings, through `rdx viewer`.
    ReadViewer,
    /// Which groups of the device list are hidden.
    ReadDeviceGroups,
    SaveViewer(ViewerChange),
    /// Name sharing and the default quality, through the commands that save them.
    ReadPrivacy,
    SavePrivacy(PrivacyChange),
}

/// One CLI command for the command worker.
struct CommandRequest {
    argv: Vec<String>,
    /// Discovery was paused for this command, so the viewer's store hold may still be ending.
    retries_while_store_held: bool,
}

pub struct Workers {
    devices: Sender<u64>,
    pairings: Sender<u64>,
    doctor: Sender<u64>,
    tailscale: Sender<u64>,
    host: Sender<u64>,
    /// Tells the host loader to read sign-in startup again at its next read.
    sign_in_stale: host_status::SignInStale,
    /// Reads Tailscale and the tracked machines for the track card.
    trackable: Sender<u64>,
    /// Reads the status for a change of the local Tailscale, with the machines the list
    /// shows offline, which are asked for their RDX status if the status shows them online.
    tailnet: Sender<(u64, Vec<String>)>,
    /// Reads, for the access card, what the owner's devices hold toward this computer.
    access: Sender<u64>,
    /// Makes, for the access card, the lines that grant access to whom a request names.
    snippet: Sender<(u64, Source)>,
    /// Reads, for the access card's wait, what the local Tailscale shows one device holds.
    wait: Sender<(u64, String)>,
    /// Saves changes to the tracked machines, one at a time and in the order they were made.
    tracking: Sender<Change>,
    /// Reads and saves the settings file, one job at a time and in the order they were asked.
    settings: Sender<SettingsJob>,
    /// Reads the saved pairings for a watch, and gives a new pairing its automatic name.
    names: Sender<NamesJob>,
    commands: Sender<CommandRequest>,
    session: SessionHandle,
    probe: ProbeHandle,
    /// The host this interface starts and keeps alive.
    #[cfg(any(
        target_os = "macos",
        target_os = "linux",
        all(target_os = "windows", feature = "windows-host-catalog")
    ))]
    foreground: ForegroundHandle,
    /// The one guest-link host this interface holds, and its links.
    guest: super::guest::GuestHandle,
    /// The hosts the device list and listening leave unasked, as the reducer last said.
    unasked: Unasked,
    /// For the one-off threads: one that asks the host for a pairing code, and one that asks
    /// a host whether it refuses this device.
    messages: Sender<Msg>,
}

impl Workers {
    pub fn spawn(messages: &Sender<Msg>) -> Self {
        let listing = OwnerListing::default();
        let device_listing = listing.clone();
        let unasked = Unasked::default();
        let unasked_devices = unasked.clone();
        let unasked_tailnet = unasked.clone();
        #[cfg(any(
            target_os = "macos",
            target_os = "linux",
            all(target_os = "windows", feature = "windows-host-catalog")
        ))]
        let foreground = ForegroundHandle::new(messages);
        tailnet_watch::spawn(messages);
        let sign_in_stale = host_status::SignInStale::default();
        Self {
            devices: spawn_loader(
                messages,
                move || {
                    load_devices(
                        &discovery::InstalledInventory,
                        &device_listing,
                        &unasked_devices,
                    )
                },
                |seq, result| Msg::Devices { seq, result },
            ),
            pairings: spawn_loader(messages, load_pairings, |seq, result| Msg::Pairings {
                seq,
                result,
            }),
            doctor: spawn_loader(messages, load_doctor, |seq, data| Msg::Doctor { seq, data }),
            tailscale: spawn_loader(messages, check_tailscale, |seq, (state, computer)| {
                Msg::Tailscale {
                    seq,
                    state,
                    computer,
                }
            }),
            #[cfg(not(all(target_os = "windows", feature = "windows-host-catalog")))]
            host: spawn_host_loader(
                messages,
                host_status::with_sign_in(host_status::poll, sign_in_stale.clone()),
            ),
            #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
            host: {
                let poll = host_status::Poll::new(foreground.owned());
                let poll = move || poll.status();
                spawn_host_loader(
                    messages,
                    host_status::with_sign_in(poll, sign_in_stale.clone()),
                )
            },
            trackable: spawn_loader(messages, load_trackable, |seq, read| Msg::Trackable {
                seq,
                read,
            }),
            tailnet: spawn_request_loader(
                messages,
                move |(_, was_offline): &(u64, Vec<String>)| {
                    load_tailnet(was_offline, &unasked_tailnet)
                },
                |(seq, _), result| Msg::Tailnet { seq, result },
            ),
            access: spawn_loader(messages, load_access_view, |seq, view| Msg::AccessView {
                seq,
                view,
            }),
            snippet: spawn_request_loader(messages, load_snippet, |(seq, _), snippet| {
                Msg::AccessSnippet { seq, snippet }
            }),
            wait: spawn_request_loader(
                messages,
                |(_, node): &(u64, String)| crate::host_access::wait::grant_of(node),
                |(seq, _), grant| Msg::AccessWait { seq, grant },
            ),
            tracking: spawn_tracking_worker(messages),
            settings: spawn_settings_worker(messages),
            names: spawn_names_worker(messages),
            commands: spawn_command_worker(messages, commands::execute, STORE_RELEASE_WAIT),
            session: SessionHandle::spawn(messages, listing),
            probe: ProbeHandle::spawn(messages, unasked.clone()),
            #[cfg(any(
                target_os = "macos",
                target_os = "linux",
                all(target_os = "windows", feature = "windows-host-catalog")
            ))]
            foreground,
            guest: super::guest::GuestHandle::spawn(messages),
            unasked,
            sign_in_stale,
            messages: messages.clone(),
        }
    }

    pub fn run(&self, effects: Vec<Effect>) {
        for effect in effects {
            let (worker, seq) = match effect {
                Effect::LoadDevices { seq } => (&self.devices, seq),
                Effect::LoadPairings { seq } => (&self.pairings, seq),
                Effect::LoadDoctor { seq } => (&self.doctor, seq),
                Effect::CheckTailscale { seq } => (&self.tailscale, seq),
                Effect::LoadHost {
                    seq,
                    rereads_sign_in,
                } => {
                    if rereads_sign_in {
                        self.sign_in_stale.mark();
                    }
                    (&self.host, seq)
                }
                Effect::LoadTrackable { seq } => (&self.trackable, seq),
                Effect::LoadAccessView { seq } => (&self.access, seq),
                Effect::LoadSnippet { seq, source } => {
                    let _ = self.snippet.send((seq, source));
                    continue;
                }
                Effect::WaitGrant { seq, node } => {
                    let _ = self.wait.send((seq, node));
                    continue;
                }
                Effect::SaveTracking(change) => {
                    let _ = self.tracking.send(change);
                    continue;
                }
                Effect::LoadSettings => {
                    let _ = self.settings.send(SettingsJob::Read);
                    continue;
                }
                Effect::LoadViewerSettings => {
                    let _ = self.settings.send(SettingsJob::ReadViewer);
                    continue;
                }
                Effect::LoadDeviceGroups => {
                    let _ = self.settings.send(SettingsJob::ReadDeviceGroups);
                    continue;
                }
                Effect::SaveViewerSetting(change) => {
                    let _ = self.settings.send(SettingsJob::SaveViewer(change));
                    continue;
                }
                Effect::LoadPrivacySettings => {
                    let _ = self.settings.send(SettingsJob::ReadPrivacy);
                    continue;
                }
                Effect::SavePrivacySetting(change) => {
                    let _ = self.settings.send(SettingsJob::SavePrivacy(change));
                    continue;
                }
                Effect::SaveSetting(change) => {
                    let _ = self.settings.send(SettingsJob::Save(change));
                    continue;
                }
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                Effect::ListApps { seq, value } => {
                    // One question to one host on a thread of its own, which ends with the
                    // answer; the host's deadline bounds it.
                    spawn_request(&self.messages, move || Some(stream_apps(seq, &value)));
                    continue;
                }
                // Each request to the account service is a thread of its own that ends with
                // its answer, within the service's limits; nothing waits for it.
                Effect::SendAccountCode { email } => {
                    spawn_request(&self.messages, move || {
                        let result = crate::auth_cmd::send_code(&email);
                        Some(Msg::AccountCodeSent { email, result })
                    });
                    continue;
                }
                Effect::SignInAccount { email, code } => {
                    spawn_request(&self.messages, move || {
                        let sign_in = super::account::LOGIN;
                        let result = crate::auth_cmd::sign_in(&email, &code.0, sign_in);
                        Some(Msg::AccountSignedIn { email, result })
                    });
                    continue;
                }
                // The password's hash runs on a thread of its own, which ends with the answer.
                Effect::SaveWebPassword(password) => {
                    spawn_request(&self.messages, move || {
                        let result = crate::host_web_password::save(&password.0);
                        Some(Msg::WebPasswordSaved(result))
                    });
                    continue;
                }
                Effect::ReadPairings(request) => {
                    let _ = self.names.send(NamesJob::Read(request));
                    continue;
                }
                Effect::NameAutomatically { id, name } => {
                    let _ = self.names.send(NamesJob::Name { id, name });
                    continue;
                }
                Effect::RunCommand { argv } => {
                    let request = CommandRequest {
                        argv,
                        retries_while_store_held: false,
                    };
                    let _ = self.commands.send(request);
                    continue;
                }
                Effect::RunReleasingStore { argv } => {
                    self.session.send(SessionCommand::ReleaseDiscovery);
                    let request = CommandRequest {
                        argv,
                        retries_while_store_held: true,
                    };
                    let _ = self.commands.send(request);
                    continue;
                }
                // Each question to another computer's host is a thread of its own that ends
                // with its answer, within the waits of its question; nothing waits for it.
                Effect::AskRemoteUpdate { machine, is_check } => {
                    spawn_request(&self.messages, move || {
                        let (outcome, following) =
                            ask_remote_update(&machine, is_check, STORE_RELEASE_WAIT);
                        Some(Msg::RemoteUpdateAnswered { outcome, following })
                    });
                    continue;
                }
                Effect::LookRemoteUpdate { following } => {
                    spawn_request(&self.messages, move || {
                        let seen = look_remote_update(&following, STORE_RELEASE_WAIT);
                        Some(Msg::RemoteUpdateLooked(seen))
                    });
                    continue;
                }
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                Effect::RequestHostCode { instance } => {
                    spawn_host_code(&self.messages, self.foreground.owned(), instance, false);
                    continue;
                }
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                Effect::RenewHostCode { instance } => {
                    spawn_host_code(&self.messages, self.foreground.owned(), instance, true);
                    continue;
                }
                #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
                Effect::RequestHostCode { instance } => {
                    spawn_owned_host_code(&self.messages, self.foreground.owned(), instance, false);
                    continue;
                }
                #[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
                Effect::RenewHostCode { instance } => {
                    spawn_owned_host_code(&self.messages, self.foreground.owned(), instance, true);
                    continue;
                }
                // The reducer offers a code request only where a host can be asked.
                #[cfg(not(any(
                    target_os = "macos",
                    target_os = "linux",
                    all(target_os = "windows", feature = "windows-host-catalog")
                )))]
                Effect::RequestHostCode { .. } | Effect::RenewHostCode { .. } => continue,
                #[cfg(any(
                    target_os = "macos",
                    target_os = "linux",
                    all(target_os = "windows", feature = "windows-host-catalog")
                ))]
                Effect::ShowHostQr { instance } => {
                    spawn_request(&self.messages, move || {
                        Some(Msg::HostQr(super::tailscale_qr::read(&instance)))
                    });
                    continue;
                }
                // The reducer offers the code-free QR code only where a host can be read.
                #[cfg(not(any(
                    target_os = "macos",
                    target_os = "linux",
                    all(target_os = "windows", feature = "windows-host-catalog")
                )))]
                Effect::ShowHostQr { .. } => continue,
                #[cfg(any(
                    target_os = "macos",
                    target_os = "linux",
                    all(target_os = "windows", feature = "windows-host-catalog")
                ))]
                Effect::Foreground(command) => {
                    self.foreground.send(command);
                    continue;
                }
                // The reducer starts a host only where this build can, and nothing is stopped
                // that was not started.
                #[cfg(not(any(
                    target_os = "macos",
                    target_os = "linux",
                    all(target_os = "windows", feature = "windows-host-catalog")
                )))]
                Effect::Foreground(_) => continue,
                Effect::Session(command) => {
                    self.session.send(command);
                    continue;
                }
                Effect::Guest(job) => {
                    self.guest.send(job);
                    continue;
                }
                Effect::Listen(command) => {
                    self.probe.send(command);
                    continue;
                }
                Effect::CheckAccess { check, host } => {
                    // One message when the host answered, or did not in time.
                    spawn_request(&self.messages, move || {
                        let (is_refused, version, key_changed) = check_host(&host);
                        Some(Msg::AccessChecked {
                            check,
                            is_refused,
                            version,
                            key_changed,
                        })
                    });
                    continue;
                }
                Effect::LeaveUnasked(nodes) => {
                    self.unasked.set(nodes);
                    continue;
                }
                Effect::ReadTailnet { seq, was_offline } => {
                    let _ = self.tailnet.send((seq, was_offline));
                    continue;
                }
                #[cfg(target_os = "macos")]
                Effect::OpenLocalNetworkSettings => {
                    spawn_request(&self.messages, open_local_network_settings);
                    continue;
                }
            };
            // A worker only stops when the event loop has already gone.
            let _ = worker.send(seq);
        }
    }
}

/// Runs one command at a time, in request order. The reducer refuses a second request while one
/// runs, so the queue never holds more than one. A panic is reported like any other worker's,
/// because the terminal is restored by then and the interface cannot carry on.
fn spawn_command_worker<J>(
    messages: &Sender<Msg>,
    job: J,
    store_wait: Duration,
) -> Sender<CommandRequest>
where
    J: Fn(&[String]) -> CommandOutcome + Send + 'static,
{
    let (requests, queue) = mpsc::channel::<CommandRequest>();
    let messages = messages.clone();
    thread::spawn(move || {
        while let Ok(request) = queue.recv() {
            let run = || run_request(&job, &request, store_wait);
            let message = match catch_unwind(AssertUnwindSafe(run)) {
                Ok(outcome) => Msg::CommandDone(outcome),
                Err(payload) => {
                    let _ = messages.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
                    break;
                }
            };
            if messages.send(message).is_err() {
                break;
            }
        }
    });
    requests
}

/// Runs the request, and for one that paused discovery tries again once, after `store_wait`,
/// when the first try found the store still held by the viewer. Both tries' output is kept.
fn run_request<J>(job: &J, request: &CommandRequest, store_wait: Duration) -> CommandOutcome
where
    J: Fn(&[String]) -> CommandOutcome,
{
    if !request.retries_while_store_held {
        return job(&request.argv);
    }
    retried_while_store_held(|| (job(&request.argv), ()), store_wait).0
}

/// Runs `job`, and once more after `store_wait` where its first run found the saved pairings
/// still held by the viewer. Both runs' output is kept.
fn retried_while_store_held<T>(
    job: impl Fn() -> (CommandOutcome, T),
    store_wait: Duration,
) -> (CommandOutcome, T) {
    let (first, value) = job();
    if !first.error.as_deref().is_some_and(is_store_held) {
        return (first, value);
    }
    thread::sleep(store_wait);
    let (mut second, value) = job();
    let mut lines = first.lines;
    lines.append(&mut second.lines);
    second.lines = lines;
    second.was_redacted |= first.was_redacted;
    (second, value)
}

/// Whether `error` says that the viewer still holds the saved pairings: the words of a
/// command that reads them, and those of a question to a host on this network.
fn is_store_held(error: &str) -> bool {
    error == devices::in_use_message(devices::Relationship::JoinableHost)
        || error == rdx_words::update::PAIRINGS_BUSY
}

/// `/update <machine> [--check]`: asks the host, and asks once more after `store_wait` where
/// the viewer still held the saved pairings, which happens before anything is asked of the
/// host. The update the host began, where it began one.
fn ask_remote_update(
    machine: &str,
    is_check: bool,
    store_wait: Duration,
) -> (CommandOutcome, Option<crate::update::Following>) {
    let ask = || {
        let mut output = commands::OutputBuffer::new();
        let result = crate::update::begin_remote(machine, is_check, &mut output);
        let following = result.as_ref().ok().cloned().flatten();
        (
            CommandOutcome::capture(output, result.map(|_| ())),
            following,
        )
    };
    retried_while_store_held(ask, store_wait)
}

/// One look at the build report of the host that began `following`: how the update ended, or
/// None for nothing yet, which a host that could not be asked also is. A look that found the
/// saved pairings still held looks once more after `store_wait`.
fn look_remote_update(
    following: &crate::update::Following,
    store_wait: Duration,
) -> Option<CommandOutcome> {
    use crate::update::Look;
    let look = || {
        let mut output = commands::OutputBuffer::new();
        let look = crate::update::look(following, &mut output);
        (look, output)
    };
    let (mut seen, mut output) = look();
    if matches!(&seen, Look::Unasked(error) if is_store_held(error)) {
        thread::sleep(store_wait);
        (seen, output) = look();
    }
    match seen {
        Look::Ended(result) => Some(CommandOutcome::capture(output, result)),
        Look::Waiting | Look::Unasked(_) => None,
    }
}

/// Saves each change to the tracked machines in the order it was made, off the interface's
/// thread, and answers each with what the file then holds. Nothing of it goes to the activity
/// log: machine names stay out of it. A panic is reported like any other worker's.
fn spawn_tracking_worker(messages: &Sender<Msg>) -> Sender<Change> {
    let (requests, queue) = mpsc::channel::<Change>();
    let messages = messages.clone();
    thread::spawn(move || {
        while let Ok(change) = queue.recv() {
            let save = || save_tracking(&change);
            let message = match catch_unwind(AssertUnwindSafe(save)) {
                Ok(saved) => Msg::TrackingSaved(saved),
                Err(payload) => {
                    let _ = messages.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
                    break;
                }
            };
            if messages.send(message).is_err() {
                break;
            }
        }
    });
    requests
}

/// Reads and saves the settings file off the interface's thread, every job in the order it
/// was asked, so that a save reads what the save before it wrote. A panic is reported like
/// any other worker's.
fn spawn_settings_worker(messages: &Sender<Msg>) -> Sender<SettingsJob> {
    let (jobs, queue) = mpsc::channel::<SettingsJob>();
    let messages = messages.clone();
    thread::spawn(move || {
        while let Ok(job) = queue.recv() {
            let message = match catch_unwind(AssertUnwindSafe(|| run_settings_job(job))) {
                Ok(message) => message,
                Err(payload) => {
                    let _ = messages.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
                    break;
                }
            };
            if messages.send(message).is_err() {
                break;
            }
        }
    });
    jobs
}

fn run_settings_job(job: SettingsJob) -> Msg {
    let folder = local_settings::folder();
    match job {
        SettingsJob::Read => Msg::SettingsRead(match folder {
            Ok(folder) => local_settings::read(&folder),
            Err(reason) => local_settings::Read::Unreadable(reason),
        }),
        SettingsJob::Save(change) => {
            let result = folder.and_then(|folder| {
                local_settings::save(&folder, &change).map_err(|error| error.to_string())
            });
            Msg::SettingSaved { change, result }
        }
        SettingsJob::ReadViewer => Msg::ViewerSettingsRead(read_viewer()),
        SettingsJob::ReadDeviceGroups => Msg::DeviceGroupsRead(crate::device_groups_cmd::read()),
        SettingsJob::SaveViewer(change) => {
            let mut said = Vec::new();
            let result = crate::viewer_settings_cmd::run(change.command(), &mut said)
                .map(|()| String::from_utf8_lossy(&said).trim_end().to_owned());
            Msg::ViewerSettingSaved {
                result,
                read: read_viewer(),
            }
        }
        SettingsJob::ReadPrivacy => Msg::PrivacySettingsRead(read_privacy()),
        SettingsJob::SavePrivacy(change) => {
            let mut said = Vec::new();
            let result = change
                .save(&mut said)
                .map(|()| String::from_utf8_lossy(&said).trim_end().to_owned());
            Msg::PrivacySettingSaved {
                result,
                read: read_privacy(),
            }
        }
    }
}

fn read_viewer() -> ViewerRead {
    match crate::viewer_settings_cmd::read() {
        Ok((settings, decodable)) => ViewerRead::Read {
            settings,
            decodable,
        },
        Err(reason) => ViewerRead::Refused(reason),
    }
}

/// Each setting is read through the module of its command, which turns it away on its own
/// terms, so each answers for itself.
fn read_privacy() -> PrivacyRead {
    PrivacyRead::Read {
        name_sharing: crate::share_name::read(),
        default_quality: crate::quality_cmd::read_default(),
    }
}

/// Answers every job in the order it was asked, off the interface's thread: a watch compares
/// one read of the saved pairings with the next, so none may be dropped for a newer one, as
/// the loaders do. Nothing of it goes to the activity log: names stay out of it. A panic is
/// reported like any other worker's.
fn spawn_names_worker(messages: &Sender<Msg>) -> Sender<NamesJob> {
    let (jobs, queue) = mpsc::channel::<NamesJob>();
    let messages = messages.clone();
    thread::spawn(move || {
        while let Ok(job) = queue.recv() {
            let message = match catch_unwind(AssertUnwindSafe(|| run_names_job(job))) {
                Ok(message) => message,
                Err(payload) => {
                    let _ = messages.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
                    break;
                }
            };
            if messages.send(message).is_err() {
                break;
            }
        }
    });
    jobs
}

fn run_names_job(job: NamesJob) -> Msg {
    match job {
        NamesJob::Read(request) => Msg::PairingSnapshot {
            request,
            result: devices::saved().map(|listed| listed.pairings),
        },
        NamesJob::Name { id, name } => {
            let result = name_automatically(&id, name);
            Msg::NamedAutomatically { id, result }
        }
    }
}

fn name_automatically(id: &str, name: AutomaticName) -> Result<(), String> {
    let dir = pairing_names::dir()?;
    save_automatic_name(&dir, id, name)
}

/// Saves the automatic name of a pairing. What its computer announces takes the place of an
/// older automatic name; the time it paired is only for a pairing without any name, and that
/// time is read here, on the worker: the reducer has no clock that knows the day. A name a
/// person typed meanwhile stays either way, and then nothing is written. The name is checked
/// here, where it is written: the file is refused whole if it holds one name that is not as
/// `clean` leaves it.
fn save_automatic_name(dir: &std::path::Path, id: &str, name: AutomaticName) -> Result<(), String> {
    let (name, is_announced) = match name {
        AutomaticName::Announced(name) => (name, true),
        AutomaticName::PairedNow => (local_time::viewer_paired_now(), false),
    };
    let name = pairing_names::clean(&name)?;
    let saved = pairing_names::update(dir, |names| {
        let has_changed = if is_announced {
            names.set_announced(id, &name)?
        } else {
            names.set_automatic(id, &name)?
        };
        Ok(((), has_changed))
    });
    saved.map_err(|refused| match refused {
        pairing_names::Refused::Reason(reason) => reason.to_owned(),
        pairing_names::Refused::Save(error) => format!("{error}."),
    })
}

fn save_tracking(change: &Change) -> TrackingSaved {
    let saved = discovery::state_dir().and_then(|dir| tracked_devices::change(&dir, change));
    match saved {
        Ok(tracked) => TrackingSaved {
            tracked: Some(tracked),
            error: None,
        },
        Err(reason) => TrackingSaved {
            tracked: read_tracked().ok(),
            error: Some(reason.to_owned()),
        },
    }
}

/// The tracked machines as saved, or why they cannot be read.
pub(super) fn read_tracked() -> Result<Tracked, &'static str> {
    discovery::state_dir().and_then(|dir| tracked_devices::read(&dir))
}

/// This owner's Tailscale machines from the local daemon's status, which asks no machine for
/// anything, and the tracked machines as saved.
fn load_trackable() -> Trackable {
    Trackable {
        machines: discovery::tailscale_machines(),
        tracked: read_tracked().ok(),
    }
}

/// Asks the host for a pairing code on a thread of its own, because the host may take ~20 s to
/// answer and the reply is one message. Only one request is ever outstanding: the reducer
/// refuses a second while the first is unanswered. A panic is reported like any other worker's.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn spawn_host_code(
    messages: &Sender<Msg>,
    owned: std::sync::Arc<std::sync::Mutex<super::foreground::Owned>>,
    instance: String,
    is_renewal: bool,
) {
    let asker = messages.clone();
    spawn_request(messages, move || {
        let issue = || host_code::issue(&owned, &instance, &asker);
        if is_renewal {
            host_code::renew(&instance, issue)
        } else {
            issue()
        }
    });
}

/// The saved LAN hosting setting, and what the host that runs does about it.
type LanRead = (Option<bool>, crate::host_lan::Answer);

#[cfg(any(target_os = "macos", target_os = "linux"))]
type MicCache = rdx_ops::doctor_components::VirtualMicCache;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
struct MicCache {}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn new_mic_cache() -> MicCache {
    MicCache::default()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn new_mic_cache() -> MicCache {
    MicCache {}
}

/// The saved LAN hosting setting, the saved choice to keep media inside Tailscale, the saved
/// choice to share this computer's sound, and the saved choice to allow direct peer-to-peer
/// upgrades, each with what the host that `status` found does about it, by one read of that
/// host's own report. Reading them opens no pairing storage.
fn read_settings(
    status: &host_status::HostStatus,
    mic_cache: &mut MicCache,
) -> (
    LanRead,
    media_route::Read,
    host_audio::Read,
    host_mic::Read,
    host_p2p::Read,
) {
    use rdx_session::access::media;
    let running = host_access::running(status);
    let report = rdx_session::access::report();
    let lan = lan_read(&running, &report);
    let media = media_route::Read {
        saved: media::installed(),
        running: crate::host_media::Answer::of(&running, &report),
    };
    (
        lan,
        media,
        audio_read(&running, &report),
        mic_read(&running, &report, mic_cache),
        p2p_read(&running, &report),
    )
}

/// The saved LAN hosting setting, with what the host does about it by its own report. A
/// setting that cannot be read is none.
fn lan_read(
    running: &crate::host_access::rule::Running,
    report: &rdx_session::access::Report,
) -> LanRead {
    use rdx_session::lan::hosting::{installed, LanHosting};
    let saved = match installed() {
        LanHosting::Enabled => Some(true),
        LanHosting::Disabled => Some(false),
        LanHosting::Unreadable(_) | LanHosting::Invalid(_) => None,
    };
    (saved, crate::host_lan::Answer::of(running, report))
}

/// The saved choice to share this computer's sound, with what the host does about it by its
/// own report.
fn audio_read(
    running: &crate::host_access::rule::Running,
    report: &rdx_session::access::Report,
) -> host_audio::Read {
    host_audio::Read {
        saved: rdx_session::access::audio::installed(),
        running: crate::host_audio::Answer::of(running, report),
    }
}

/// The saved choice to allow viewer microphone forwarding, what the running host reported, and
/// read-only virtual mic driver readiness. Windows has no host microphone forwarding yet.
fn mic_read(
    running: &crate::host_access::rule::Running,
    report: &rdx_session::access::Report,
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "linux")),
        allow(unused_variables)
    )]
    mic_cache: &mut MicCache,
) -> host_mic::Read {
    if !host_mic::IS_SUPPORTED {
        return host_mic::Read::off_without_host();
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let driver = mic_cache.inspect().doctor_state();
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let driver = rdx_words::mic::doctor::DoctorState::Unsupported;
    host_mic::Read {
        saved: rdx_session::access::mic::installed(),
        running: crate::host_mic::Answer::of(running, report),
        driver,
    }
}

/// The saved choice to allow direct peer-to-peer upgrades for Web Connect and guest links,
/// with what the host does about it by its own report. Linux has no host P2P setting yet.
fn p2p_read(
    running: &crate::host_access::rule::Running,
    report: &rdx_session::access::Report,
) -> host_p2p::Read {
    if !host_p2p::IS_SUPPORTED {
        return host_p2p::Read::off_without_host();
    }
    host_p2p::Read {
        saved: rdx_session::access::guest_p2p::installed(),
        running: host_p2p::Answer::of(running, report),
    }
}

/// What the access card lists. Nothing of it goes to the activity log: it names the owner's
/// own devices. An isolated run leaves the list the installed host keeps unread.
fn load_access_view() -> crate::host_access::view::View {
    let reads_host = discovery::state_dir_override().is_none();
    crate::host_access::view::load(reads_host)
}

/// The lines that grant access to whom the request names, from one read of the local
/// Tailscale's status. Nothing of it goes to the activity log either.
fn load_snippet((_, source): &(u64, Source)) -> Result<Snippet, Refusal> {
    crate::host_access::read_snippet(source)
}

/// The same for the host this interface started, which answers only the holder of its lease.
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
fn spawn_owned_host_code(
    messages: &Sender<Msg>,
    owned: std::sync::Arc<std::sync::Mutex<crate::windows_host::Owned>>,
    instance: String,
    is_renewal: bool,
) {
    let asker = messages.clone();
    spawn_request(messages, move || {
        let issue = || host_code::issue_owned(&owned, &instance, &asker);
        if is_renewal {
            host_code::renew(&instance, issue)
        } else {
            issue()
        }
    });
}

/// Asks the host a join was sent to for its status once, and says whether it answered that
/// it does not allow this device. Where that ended the way a host of another build ends it,
/// the host is asked which build it runs, and what it says of the two builds comes with it.
/// Blocks for at most the time a held join waits for this (`access::report_budget`), and for
/// a typed target for the Tailscale lookup before it. A target that cannot be looked up, and
/// a host that does not answer, did not refuse. The last says the host did not prove to hold
/// the key this computer saved for it.
fn check_host(
    host: &Asked,
) -> (
    bool,
    Option<crate::update::Finding>,
    Option<rdx_session::pins::Kept>,
) {
    let began = std::time::Instant::now();
    let budget = super::access::report_budget();
    let mut goes_on = || began.elapsed() < budget;
    let target = match host {
        Asked::Observed(target) => target.clone(),
        Asked::Typed(value) => {
            let never = AtomicBool::new(false);
            let this = crate::this_computer::tailscale();
            match target::resolve(value, this, &never, &mut || {}) {
                Ok(target) => target,
                Err(_) => return (false, None, None),
            }
        }
    };
    let found = refusal::ask(&target, &mut goes_on);
    if found.is_refusal() {
        return (true, None, None);
    }
    let is_key_changed = found == refusal::Found::Failed(rdx_session::Error::TargetMismatch);
    // What keeps the saved keys is read only for a host refused as another.
    let key_changed = is_key_changed.then(rdx_session::pins::kept);
    let version = refusal::may_be_other_build(found)
        .then(|| {
            let machine = crate::installed_viewer::Machine::Tailscale(target);
            crate::update::explain_failed_join(&machine, &mut goes_on)
        })
        .flatten();
    (false, version, key_changed)
}

/// Runs one request on its own thread and posts what it returns.
/// Opens System Settings at Privacy & Security > Local Network through LaunchServices, and
/// says so only where that could not be done. `open` ends once the page is asked for.
#[cfg(target_os = "macos")]
fn open_local_network_settings() -> Option<Msg> {
    let opened = std::process::Command::new("/usr/bin/open")
        .arg(rdx_words::LOCAL_NETWORK_SETTINGS_URL)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let is_opened = opened.is_ok_and(|status| status.success());
    (!is_opened).then_some(Msg::LocalNetworkSettingsUnopened)
}

/// `/stream`'s list of the applications of the host `value` names. The plan is asked first, as
/// `rdx stream` asks it, so a locked feature asks no host anything. Blocks.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn stream_apps(seq: u64, value: &str) -> Msg {
    let feature = rdx_account::Feature::AppStreaming;
    let result = crate::auth_cmd::gate(feature, super::account::LOGIN).and_then(|_| {
        crate::installed_viewer::listing_of(value).map_err(|error| error.to_string())
    });
    Msg::StreamApps { seq, result }
}

fn spawn_request(messages: &Sender<Msg>, request: impl FnOnce() -> Option<Msg> + Send + 'static) {
    let messages = messages.clone();
    thread::spawn(move || {
        let message = match catch_unwind(AssertUnwindSafe(request)) {
            Ok(None) => return,
            Ok(Some(message)) => message,
            Err(payload) => Msg::WorkerFailed(panic_text(payload.as_ref())),
        };
        // A closed channel means the interface already left.
        let _ = messages.send(message);
    });
}

/// Reads the host with `poll`, which also says whether the installed host starts at sign-in
/// when that was read again and posts it ahead of the read, and, for the host it found, the
/// saved LAN hosting setting with what that host does about it, and who that host lets in
/// over Tailscale, which the Host tab shows beside it. With the Windows catalog that can host, the read keeps what it
/// learned between polls, so it runs on the one thread that owns it; that thread also makes
/// the Task Scheduler connection the read needs.
fn spawn_host_loader(
    messages: &Sender<Msg>,
    poll: impl Fn() -> (host_status::HostStatus, Option<SignIn>) + Send + 'static,
) -> Sender<u64> {
    let own_node = host_access::OwnNode::default();
    let mut mic_cache = new_mic_cache();
    let sign_in_to = messages.clone();
    let read = move || {
        let (status, sign_in) = poll();
        if let Some(sign_in) = sign_in {
            // Ahead of the read it belongs to. A closed channel means the interface left.
            let _ = sign_in_to.send(Msg::HostSignIn(sign_in));
        }
        let (lan, media, audio, mic, p2p) = read_settings(&status, &mut mic_cache);
        let access = host_access::read(&status, &own_node);
        (status, lan, media, audio, mic, p2p, access)
    };
    spawn_loader(
        messages,
        read,
        |seq, (status, lan, media, audio, mic, p2p, access)| Msg::Host {
            seq,
            status,
            lan_hosting: lan.0,
            lan_running: lan.1,
            media,
            audio,
            mic,
            p2p,
            access,
        },
    )
}

/// Runs `job` for the newest queued request and posts one message. Requests that arrive while a
/// job runs collapse into a single follow-up, so presses of `r` never pile up probes.
fn spawn_loader<T, J, W>(messages: &Sender<Msg>, mut job: J, wrap: W) -> Sender<u64>
where
    T: Send + 'static,
    J: FnMut() -> T + Send + 'static,
    W: Fn(u64, T) -> Msg + Send + 'static,
{
    spawn_request_loader(messages, move |_: &u64| job(), wrap)
}

/// The same for a load whose request says what to load: `job` is given the newest queued
/// request, and the ones it replaced are never run.
fn spawn_request_loader<R, T, J, W>(messages: &Sender<Msg>, mut job: J, wrap: W) -> Sender<R>
where
    R: Send + 'static,
    T: Send + 'static,
    J: FnMut(&R) -> T + Send + 'static,
    W: Fn(R, T) -> Msg + Send + 'static,
{
    let (requests, queue) = mpsc::channel::<R>();
    let messages = messages.clone();
    thread::spawn(move || {
        while let Ok(mut request) = queue.recv() {
            while let Ok(newer) = queue.try_recv() {
                request = newer;
            }
            let message = match catch_unwind(AssertUnwindSafe(|| job(&request))) {
                Ok(value) => wrap(request, value),
                Err(payload) => {
                    let _ = messages.send(Msg::WorkerFailed(panic_text(payload.as_ref())));
                    break;
                }
            };
            if messages.send(message).is_err() {
                break;
            }
        }
    });
    requests
}

/// The message a panic carried, which is a `&str` or a `String` for `panic!` with text.
pub(super) fn panic_text(payload: &(dyn Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a background task panicked".into())
}

/// Blocks for up to ~25 s while Tailscale and each host are probed: only the tracked machines
/// when any is tracked, and every machine when none is or they cannot be read, which the list
/// then says first. While the interface's own viewer is up it holds the saved LAN pairings, so
/// they are read from it rather than by opening the store here, which would wait and then warn
/// that the store is in use.
fn load_devices(
    inventory: &impl discovery::Inventory,
    listing: &OwnerListing,
    unasked: &Unasked,
) -> Result<DeviceList, String> {
    let tracked = inventory
        .state_directory()
        .and_then(|dir| tracked_devices::read(&dir));
    let scope = tracked.clone().unwrap_or_default();
    // A host that refused this device a short while ago is listed without being asked.
    let unasked = unasked.get();
    let report = match listing.get() {
        Some(endpoint) => discovery::list_via_owner(inventory, &endpoint, &scope, &unasked),
        None => discovery::list(inventory, &scope, &unasked),
    };
    let mut report = report.map_err(str::to_string)?;
    if let Err(reason) = tracked {
        report.warnings.insert(0, reason.to_owned());
    }
    Ok(DeviceList::from_report(&report, tracked.ok()))
}

/// One status read for a change of the local Tailscale: the machines of the list as it shows
/// them now, narrowed as a pass is, and the hosts of those in `was_offline` that came online
/// asked for their RDX status, unless they are left unasked. Blocks for as long as a pass
/// would, and nothing but the machines is read: the pairing store is not opened.
fn load_tailnet(was_offline: &[String], unasked: &Unasked) -> Result<TailnetRows, String> {
    let scope = read_tracked().unwrap_or_default();
    let was_offline = was_offline.iter().cloned().collect();
    let update = discovery::tailnet_update(&scope, &unasked.get(), &was_offline);
    update
        .map(|update| TailnetRows::from_update(&update))
        .map_err(|unread| unread.to_string())
}

/// The saved pairings and their nicknames, both read from disk without opening the store.
fn load_pairings() -> Result<PairingList, String> {
    let mut list = devices::saved().map(|listed| PairingList::from_listed(&listed))?;
    let names = discovery::names_directory();
    let names = names.and_then(|dir| rdx_devices::device_names::read(&dir).ok());
    list.machine_names = names.unwrap_or_default();
    Ok(list)
}

/// Read-only: `doctor` and `inspect` never prompt and never launch a component.
fn load_doctor() -> DoctorData {
    let mut report = crate::doctor();
    crate::inspect(&mut report);
    DoctorData::from_report(&report)
}

/// Whether Tailscale runs and what it calls this computer, from one read of its status.
fn check_tailscale() -> (TailscaleView, Option<String>) {
    let local = discovery::tailscale_local();
    (TailscaleView::from_state(&local.state), local.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering;

    #[test]
    fn cli_and_tui_use_the_same_library_list_snapshot() {
        use crate::discovery::{Inventory, NoProgram};
        use rdx_control::client_owner::wire::{SavedDevice, SavedDeviceState};
        use rdx_devices::rows::{group_of, Group};
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::path::PathBuf;
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        struct Fixture {
            state: crate::state_file::test_support::TempDir,
            route: SocketAddr,
            reads: AtomicUsize,
        }

        impl Inventory for Fixture {
            fn state_directory(&self) -> Result<PathBuf, &'static str> {
                Ok(self.state.0.clone())
            }

            fn local_tailscale(&self) -> Result<Arc<dyn rdx_session::LocalTailscale>, NoProgram> {
                Err(NoProgram::NotFound)
            }

            fn own_addresses(&self) -> Vec<IpAddr> {
                Vec::new()
            }

            fn seen_directory(&self) -> Option<PathBuf> {
                None
            }

            fn is_isolated(&self) -> bool {
                false
            }

            fn saved_lan(
                &self,
                _own: &[IpAddr],
            ) -> std::io::Result<discovery::saved_lan::SavedLan> {
                self.reads.fetch_add(1, Ordering::SeqCst);
                let snapshot = rdx_control::HostSnapshot {
                    listener: "listening".into(),
                    screen_capture: "granted".into(),
                    accessibility: "granted".into(),
                    desktop: "verification_pending".into(),
                    ..Default::default()
                };
                Ok(discovery::saved_lan::SavedLan {
                    devices: vec![
                        SavedDevice {
                            handle: [1; 16],
                            route: self.route.to_string(),
                            state: SavedDeviceState::Authenticated {
                                instance: "a".repeat(64).parse().unwrap(),
                                snapshot: Box::new(snapshot),
                            },
                        },
                        SavedDevice {
                            handle: [2; 16],
                            route: self.route.to_string(),
                            state: SavedDeviceState::Unreachable {},
                        },
                    ],
                    partial: false,
                })
            }
        }

        let inventory = Fixture {
            state: crate::state_file::test_support::TempDir::new(),
            route: SocketAddr::from((Ipv4Addr::new(10, 0, 0, 1), rdx_session::PUBLIC_PORT)),
            reads: AtomicUsize::new(0),
        };
        let report = discovery::list(&inventory, &Tracked::default(), &[]).unwrap();
        let tui = load_devices(&inventory, &OwnerListing::default(), &Unasked::default()).unwrap();
        assert_eq!(inventory.reads.load(Ordering::SeqCst), 2);
        assert_eq!(report.devices.len(), 2);
        assert_eq!(tui.rows.len(), 2);
        assert_eq!(tui.warnings, report.warnings);
        for (device, row) in report.devices.iter().zip(&tui.rows) {
            assert_eq!(row.id, device.id);
            assert_eq!(row.name, device.name);
            assert_eq!(row.status_label, device.status.label());
            assert_eq!(row.join_target, device.join_target);
        }
        assert_eq!(tui.rows[0].status_label, "Available");
        assert_eq!(group_of(&tui.rows[0]), Group::Local);
        assert_eq!(tui.rows[1].status_label, "Unknown");
        assert_eq!(group_of(&tui.rows[1]), Group::Offline);
        assert!(report.devices[0].status_observed_at.is_some());
        assert_eq!(
            report.devices[0].host_status.as_ref().unwrap().desktop,
            "verification_pending"
        );
        let mut output = Vec::new();
        crate::write_device_list_rows(&mut output, report).unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("Available"));
        assert!(output.contains("Unknown"));
        assert!(!output.to_lowercase().contains("checked just now"));
    }

    /// A build that checks no plan (as every test build is) answers `/stream` with the
    /// sentence that says so, and asks no host for its applications.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn stream_apps_is_refused_while_the_plan_is_locked() {
        assert!(
            rdx_account::Service::built_in().is_err(),
            "a build with no service"
        );
        let sentence =
            rdx_words::account::no_service(&rdx_words::account::APP_STREAMING.to_lowercase());
        match stream_apps(4, "studio") {
            Msg::StreamApps { seq, result } => {
                assert_eq!(seq, 4);
                assert_eq!(result.map(|_| ()), Err(sentence));
            }
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn a_panicking_job_reports_failure_instead_of_vanishing() {
        let (messages, inbox) = mpsc::channel();
        let requests = spawn_loader(
            &messages,
            || -> u8 { panic!("synthetic job failure") },
            |seq, _| Msg::Tick(std::time::Instant::now() + Duration::from_secs(seq)),
        );
        requests.send(1).unwrap();
        match inbox.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::WorkerFailed(reason) => assert_eq!(reason, "synthetic job failure"),
            other => panic!("unexpected message {other:?}"),
        }
    }

    /// A key that reads is pressed faster than a read ends, and a held key repeats. Of the
    /// requests that wait for the read under way only the newest is read, as it asked.
    #[test]
    fn a_loader_reads_only_the_newest_of_the_requests_that_waited_and_what_that_one_asked_for() {
        const WAIT: Duration = Duration::from_secs(5);
        let (messages, inbox) = mpsc::channel();
        let (started, has_started) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let read = move |(seq, device): &(u64, Option<String>)| {
            let _ = started.send(*seq);
            let _ = gate.recv();
            Err(Refusal::Plain(device.clone().unwrap_or_default()))
        };
        let requests = spawn_request_loader(&messages, read, |(seq, _), snippet| {
            Msg::AccessSnippet { seq, snippet }
        });
        let ask = |seq: u64, device: &str| requests.send((seq, Some(device.into()))).unwrap();
        let answered = || match inbox.recv_timeout(WAIT).unwrap() {
            Msg::AccessSnippet { seq, snippet } => (seq, snippet),
            other => panic!("unexpected message {other:?}"),
        };
        ask(1, "Studio");
        assert_eq!(has_started.recv_timeout(WAIT), Ok(1));
        ask(2, "Den");
        ask(3, "Loft");
        for _ in 0..2 {
            release.send(()).unwrap();
        }
        let refused = |device: &str| Err(Refusal::Plain(device.into()));
        assert_eq!(answered(), (1, refused("Studio")));
        assert_eq!(answered(), (3, refused("Loft")));
        assert_eq!(has_started.try_iter().collect::<Vec<_>>(), [3]);
    }

    #[test]
    fn an_announced_name_replaces_the_time_of_pairing_and_neither_replaces_a_typed_name() {
        let state = crate::state_file::test_support::TempDir::new();
        let dir = &state.0;
        let (viewer, host) = ("77aa88bb99cc", "0f0f0f0f0f0f");
        let saved = |id: &str| {
            let names = pairing_names::read(dir).unwrap();
            names.get(id).map(|name| (name.to_owned(), names.kind(id)))
        };
        let automatic = Some(pairing_names::Kind::Automatic);
        let announced = |name: &str| AutomaticName::Announced(name.into());

        save_automatic_name(dir, viewer, AutomaticName::PairedNow).unwrap();
        let (timed, kind) = saved(viewer).unwrap();
        assert!(timed.starts_with("Viewer paired"), "{timed}");
        assert_eq!(kind, automatic);
        // The same computer is then joined as a host, which says what it is called.
        save_automatic_name(dir, viewer, announced("Synthetic studio")).unwrap();
        let known = Some(("Synthetic studio".to_owned(), automatic));
        assert_eq!(saved(viewer), known);
        // Pairing the other way round afterwards does not put a time over that name.
        save_automatic_name(dir, viewer, AutomaticName::PairedNow).unwrap();
        assert_eq!(saved(viewer), known);

        pairing_names::update(dir, |names| names.set(host, "Den").map(|()| ((), true))).unwrap();
        for name in [announced("Synthetic den"), AutomaticName::PairedNow] {
            save_automatic_name(dir, host, name).unwrap();
        }
        let typed = Some(pairing_names::Kind::Typed);
        assert_eq!(saved(host), Some(("Den".to_owned(), typed)));

        // A name the file could not be read back with is refused, and the file is as it was.
        for unreadable in ["--clear", "esc\u{1b}[31m", ""] {
            let refused = save_automatic_name(dir, viewer, announced(unreadable));
            assert_eq!(refused, Err(pairing_names::INVALID_NAME.to_owned()));
        }
        assert_eq!(saved(viewer), known);
    }

    fn request(word: &str, retries_while_store_held: bool) -> CommandRequest {
        CommandRequest {
            argv: vec![word.to_string()],
            retries_while_store_held,
        }
    }

    fn outcome(line: &str, error: Option<&str>) -> CommandOutcome {
        CommandOutcome {
            lines: vec![line.to_string()],
            error: error.map(str::to_string),
            was_redacted: false,
        }
    }

    fn done(inbox: &mpsc::Receiver<Msg>) -> CommandOutcome {
        match inbox.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::CommandDone(outcome) => outcome,
            other => panic!("unexpected message {other:?}"),
        }
    }

    #[test]
    fn a_failed_command_is_reported_and_the_worker_takes_the_next_one() {
        let (messages, inbox) = mpsc::channel();
        let requests = spawn_command_worker(
            &messages,
            |argv| outcome("", (argv[0] == "fail").then_some("synthetic failure")),
            Duration::ZERO,
        );
        for (word, failed) in [("fail", true), ("pass", false)] {
            requests.send(request(word, false)).unwrap();
            assert_eq!(done(&inbox).error.is_some(), failed);
        }
    }

    #[test]
    fn a_panicking_command_is_reported_instead_of_vanishing() {
        let (messages, inbox) = mpsc::channel();
        let requests = spawn_command_worker(
            &messages,
            |_| -> CommandOutcome { panic!("synthetic command panic") },
            Duration::ZERO,
        );
        requests.send(request("any", false)).unwrap();
        match inbox.recv_timeout(Duration::from_secs(5)).unwrap() {
            Msg::WorkerFailed(reason) => assert_eq!(reason, "synthetic command panic"),
            other => panic!("unexpected message {other:?}"),
        }
    }

    /// A job that finds the store held on its first call and free on its second.
    fn held_then_free() -> impl Fn(&[String]) -> CommandOutcome + Send + 'static {
        held_then_free_saying(devices::in_use_message(devices::Relationship::JoinableHost))
    }

    fn held_then_free_saying(
        held: &'static str,
    ) -> impl Fn(&[String]) -> CommandOutcome + Send + 'static {
        let calls = std::sync::atomic::AtomicUsize::new(0);
        move |_| match calls.fetch_add(1, Ordering::SeqCst) {
            0 => outcome("first", Some(held)),
            _ => outcome("second", None),
        }
    }

    /// A command that paused discovery and found the saved pairings still held, in the words
    /// of a command that reads them or of a question to a host on this network, is tried once
    /// more, and keeps both outputs.
    #[test]
    fn a_command_that_found_the_store_held_is_tried_once_more_and_keeps_both_outputs() {
        let held = [
            devices::in_use_message(devices::Relationship::JoinableHost),
            rdx_words::update::PAIRINGS_BUSY,
        ];
        for held in held {
            let (messages, inbox) = mpsc::channel();
            let job = held_then_free_saying(held);
            let requests = spawn_command_worker(&messages, job, Duration::ZERO);
            requests.send(request("forget", true)).unwrap();
            let result = done(&inbox);
            assert_eq!(result.error, None, "{held}");
            assert_eq!(result.lines, ["first", "second"], "{held}");
        }
    }

    #[test]
    fn a_command_that_did_not_pause_discovery_is_never_retried() {
        let (messages, inbox) = mpsc::channel();
        let requests = spawn_command_worker(&messages, held_then_free(), Duration::ZERO);
        requests.send(request("forget", false)).unwrap();
        let result = done(&inbox);
        assert_eq!(result.lines, ["first"]);
        assert!(result.error.is_some());
    }

    #[test]
    fn another_failure_is_not_retried_and_a_second_failure_is_the_result() {
        let (messages, inbox) = mpsc::channel();
        let other = spawn_command_worker(
            &messages,
            |_| outcome("only", Some("No saved pairing matches 1234.")),
            Duration::ZERO,
        );
        other.send(request("forget", true)).unwrap();
        assert_eq!(done(&inbox).lines, ["only"]);

        let held = devices::in_use_message(devices::Relationship::JoinableHost);
        let still_held = spawn_command_worker(
            &messages,
            move |_| outcome("again", Some(held)),
            Duration::ZERO,
        );
        still_held.send(request("forget", true)).unwrap();
        let result = done(&inbox);
        assert_eq!(result.lines, ["again", "again"]);
        assert_eq!(result.error.as_deref(), Some(held));
    }
}
