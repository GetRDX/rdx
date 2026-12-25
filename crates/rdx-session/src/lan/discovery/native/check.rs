//! The Local Network check: what macOS answers this program when it asks to use the local
//! network.
//!
//! macOS has no call that says what was decided for an app. So the check announces a small
//! service of a type of its own ([`super::super::CHECK_SERVICE`]) and browses for it. The
//! browse finds the announcement only where macOS lets the app use the local network; macOS
//! answers the browse or the announcement with its policy error ([`POLICY_DENIED`]) where it
//! refuses the app; and while it has not been answered it holds both back and says nothing,
//! which is the third answer once the check has waited long enough ([`HEARD_WITHIN`] after
//! the registration was answered, [`CHECK_AT_MOST`] in all).
//!
//! What is announced, on every interface, is exactly this: an instance of the type
//! `_rdx-lncheck._tcp` in `local.` named by 32 random hexadecimal digits, whose service record
//! points at port 9 of a host named by another 32 random digits in `local.`, for which no
//! address is registered, and an empty TXT record. Nothing in it names the person, the
//! computer or the session, and the computer's own host name is not used. It is withdrawn as
//! the check ends, within [`CHECK_AT_MOST`] of its start. Asking is also what makes macOS show
//! its question, once, for an app it has not asked yet.
use super::super::{LocalNetwork, CHECK_SERVICE, POLICY_DENIED};
use super::{
    interfaces, string, DNSServiceBrowse, DNSServiceRegister, Reference, Service, ADD, DOMAIN,
};
use std::{
    cell::RefCell,
    ffi::{c_char, c_void, CString},
    ptr,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How long after the system registered the announcement the check waits to hear of it.
/// mDNS probes for the name for about a second before it answers the registration, and a
/// browse on the same computer is told of the announcement soon after that.
const HEARD_WITHIN: Duration = Duration::from_secs(2);
/// The longest a check runs. One whose registration the system never answers, as may be for
/// an app macOS has not answered, is unanswered then.
const CHECK_AT_MOST: Duration = Duration::from_secs(6);
/// The port the announcement names. Nothing listens there: a registration must name a port,
/// and one that names none is a placeholder that no browse lists.
const CHECK_PORT: u16 = 9;
/// How often the check looks at what the system said.
const POLL: Duration = Duration::from_millis(20);

/// What the check's two services were told, in the order the system told it.
#[derive(Default)]
pub(in crate::lan::discovery) struct Probe {
    /// The name the announcement was asked for.
    asked: String,
    /// The name the system registered it under, where that is another: one that was taken
    /// already is renamed.
    registered: Option<String>,
    /// The system answered the registration without an error.
    is_registered: bool,
    /// How long after the check began it was first seen registered.
    registered_after: Option<Duration>,
    /// The browse was told of the announcement.
    is_found: bool,
    /// The first code the system gave for ending either service.
    error: Option<i32>,
}

impl Probe {
    fn named(asked: String) -> Self {
        Self {
            asked,
            ..Self::default()
        }
    }

    fn fail(&mut self, error: i32) {
        self.error.get_or_insert(error);
    }

    fn is_ours(&self, name: &str) -> bool {
        name == self.asked || self.registered.as_deref() == Some(name)
    }

    /// One turn of the check, `elapsed` after it began: what taking each service's results
    /// gave (`Reference::poll`), which may be the system's code for ending it, and then what
    /// the check came to, or None while it waits. The inner None is a check that could not
    /// be made: the system ended it for another reason than its policy, and nothing is said
    /// then of what macOS allows.
    fn took(
        &mut self,
        results: [Result<(), i32>; 2],
        elapsed: Duration,
    ) -> Option<Option<LocalNetwork>> {
        for result in results {
            if let Err(error) = result {
                self.fail(error);
            }
        }
        if self.is_registered {
            self.registered_after.get_or_insert(elapsed);
        }
        let is_heard_by = |at: Duration| elapsed >= at + HEARD_WITHIN;
        let is_over = self.registered_after.is_some_and(is_heard_by) || elapsed >= CHECK_AT_MOST;
        match self.error {
            Some(POLICY_DENIED) => Some(Some(LocalNetwork::Denied)),
            Some(_) => Some(None),
            None if self.is_found => Some(Some(LocalNetwork::Allowed)),
            None if is_over => Some(Some(LocalNetwork::Unanswered)),
            None => None,
        }
    }
}

/// What the check's services are handed: the one probe they both write to.
pub(in crate::lan::discovery) type Context = Rc<RefCell<Probe>>;

/// The announcement was registered, under the name it was given or another, or the system
/// refused it with `error`.
pub(in crate::lan::discovery) unsafe extern "C" fn registered(
    _: Service,
    _: u32,
    error: i32,
    name: *const c_char,
    _: *const c_char,
    _: *const c_char,
    context: *mut c_void,
) {
    let probe = unsafe { &*context.cast::<Context>() };
    let mut probe = probe.borrow_mut();
    if error != 0 {
        probe.fail(error);
        return;
    }
    probe.is_registered = true;
    if let Some(name) = unsafe { string(name, 63) } {
        probe.registered = Some(name);
    }
}

/// The browse was told of an instance of the check's type, or ended with `error`. Only the
/// check's own announcement counts as found: any device on the network can announce one of
/// the type, and hearing of another's would not show that this program's own was let out.
pub(in crate::lan::discovery) unsafe extern "C" fn browsed(
    _: Service,
    flags: u32,
    _: u32,
    error: i32,
    name: *const c_char,
    kind: *const c_char,
    domain: *const c_char,
    context: *mut c_void,
) {
    let probe = unsafe { &*context.cast::<Context>() };
    let mut probe = probe.borrow_mut();
    if error != 0 {
        probe.fail(error);
        return;
    }
    let kind = unsafe { string(kind, 32) };
    let is_kind =
        kind.as_deref().map(|kind| kind.trim_end_matches('.')) == CHECK_SERVICE.to_str().ok();
    let is_local = unsafe { string(domain, 32) }.as_deref() == Some("local.");
    let name = unsafe { string(name, 63) };
    if flags & ADD != 0 && is_kind && is_local && name.is_some_and(|name| probe.is_ours(&name)) {
        probe.is_found = true;
    }
}

/// A check on a thread of its own, from its start until it has an answer.
pub(in crate::lan::discovery) struct Check {
    answer: Arc<Mutex<Option<Option<LocalNetwork>>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Check {
    pub(in crate::lan::discovery) fn start() -> std::io::Result<Self> {
        let answer = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (told, stopped) = (answer.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("rdx-local-network-check".into())
            .spawn(move || {
                let came_to = run(&stopped);
                *told.lock().unwrap_or_else(PoisonError::into_inner) = Some(came_to);
            })?;
        Ok(Self {
            answer,
            stop,
            thread: Some(thread),
        })
    }

    /// What the check came to, or None while it runs.
    pub(in crate::lan::discovery) fn answer(&self) -> Option<Option<LocalNetwork>> {
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for Check {
    /// A check that is let go of ends within a poll, and its announcement with it.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Sixteen random bytes in hexadecimal: a label that says nothing of anybody.
fn random_label() -> Option<String> {
    let mut random = [0; 16];
    getrandom::getrandom(&mut random).ok()?;
    Some(random.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// What the announcement names: its instance, and the host its service record points to.
/// Both are random. With no host named, the system would name this computer's own.
struct Named {
    name: String,
    host: CString,
}

impl Named {
    fn new() -> Option<Self> {
        let host = format!("{}.local.", random_label()?);
        Some(Self {
            name: random_label()?,
            host: CString::new(host).ok()?,
        })
    }
}

/// Announces, browses and waits for an answer, and withdraws the announcement as it returns.
/// None where nothing can be said: this computer is on no local network, or a service could
/// not be made for another reason than macOS's policy.
fn run(stop: &AtomicBool) -> Option<LocalNetwork> {
    // A computer on no network has nothing to announce on, and its silence would read as
    // macOS's.
    if interfaces().is_empty() {
        return None;
    }
    let Named { name, host } = Named::new()?;
    let asked = CString::new(name.as_str()).ok()?;
    let probe = Rc::new(RefCell::new(Probe::named(name)));
    let denied = |error| (error == POLICY_DENIED).then_some(LocalNetwork::Denied);
    let announcement = Reference::create(probe.clone(), |reference, context| unsafe {
        DNSServiceRegister(
            reference,
            0,
            0,
            asked.as_ptr(),
            CHECK_SERVICE.as_ptr(),
            DOMAIN.as_ptr(),
            host.as_ptr(),
            CHECK_PORT.to_be(),
            0,
            ptr::null(),
            Some(registered),
            context,
        )
    })
    .map_err(denied);
    let announcement = match announcement {
        Ok(announcement) => announcement,
        Err(said) => return said,
    };
    let browse = Reference::create(probe.clone(), |reference, context| unsafe {
        DNSServiceBrowse(
            reference,
            0,
            0,
            CHECK_SERVICE.as_ptr(),
            DOMAIN.as_ptr(),
            browsed,
            context,
        )
    })
    .map_err(denied);
    let browse = match browse {
        Ok(browse) => browse,
        Err(said) => return said,
    };
    let started = Instant::now();
    while !stop.load(Ordering::Acquire) {
        // Taken before the probe is: the callbacks that run while they are write to it.
        let results = [announcement.poll(), browse.poll()];
        if let Some(came_to) = probe.borrow_mut().took(results, started.elapsed()) {
            return came_to;
        }
        std::thread::sleep(POLL);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::discovery::native::UNKNOWN;

    const OURS: &str = "0123456789abcdef0123456789abcdef";

    fn probe() -> Context {
        Rc::new(RefCell::new(Probe::named(OURS.to_owned())))
    }

    fn context(probe: &Context) -> *mut c_void {
        (probe as *const Context).cast_mut().cast()
    }

    /// The system tells the browse of an instance of `kind`, or ends it with `error`.
    fn told_browse(probe: &Context, flags: u32, error: i32, name: &str, kind: &str) {
        let (name, kind) = (CString::new(name).unwrap(), CString::new(kind).unwrap());
        unsafe {
            browsed(
                ptr::null_mut(),
                flags,
                4,
                error,
                name.as_ptr(),
                kind.as_ptr(),
                c"local.".as_ptr(),
                context(probe),
            );
        }
    }

    fn told_registration(probe: &Context, error: i32, name: &str) {
        let name = CString::new(name).unwrap();
        let none = ptr::null();
        unsafe {
            registered(
                ptr::null_mut(),
                0,
                error,
                name.as_ptr(),
                none,
                none,
                context(probe),
            )
        };
    }

    /// One turn of the check at `elapsed`, as the check's loop takes it, with the results
    /// `results` gave.
    fn turn(
        probe: &Context,
        results: [Result<(), i32>; 2],
        elapsed: Duration,
    ) -> Option<Option<LocalNetwork>> {
        probe.borrow_mut().took(results, elapsed)
    }

    fn quiet(probe: &Context, elapsed: Duration) -> Option<Option<LocalNetwork>> {
        turn(probe, [Ok(()), Ok(())], elapsed)
    }

    const KIND: &str = "_rdx-lncheck._tcp.";

    /// Allowed: the browse hears of the check's own announcement, which only an app macOS
    /// lets use the local network does, also under the name the system renamed it to.
    #[test]
    fn a_check_that_hears_of_its_own_announcement_is_allowed() {
        for (registered_as, heard) in [(OURS, OURS), ("renamed (2)", "renamed (2)")] {
            let probe = probe();
            told_registration(&probe, 0, registered_as);
            assert_eq!(quiet(&probe, Duration::ZERO), None, "nothing was heard yet");
            told_browse(&probe, ADD, 0, heard, KIND);
            let allowed = Some(Some(LocalNetwork::Allowed));
            assert_eq!(quiet(&probe, Duration::ZERO), allowed, "{heard}");
        }
    }

    /// What is not the check's own announcement shows nothing: another device's instance of
    /// the type, an instance of another type, or the system saying that one went away. The
    /// announcement is heard only after mDNS probed for its name, so a check waits for that
    /// long after its registration was answered, and as long as it may for one that the
    /// system never answers.
    #[test]
    fn a_check_that_hears_of_nothing_of_its_own_is_unanswered_once_its_time_is_over() {
        let unanswered = Some(Some(LocalNetwork::Unanswered));
        let probe = probe();
        told_browse(&probe, ADD, 0, "another device", KIND);
        told_browse(&probe, ADD, 0, OURS, "_rdx._tcp.");
        told_browse(&probe, 0, 0, OURS, KIND);
        let registered = Duration::from_millis(1500);
        assert_eq!(quiet(&probe, registered - Duration::from_millis(1)), None);
        told_registration(&probe, 0, OURS);
        assert_eq!(quiet(&probe, registered), None);
        let heard_by = registered + HEARD_WITHIN;
        assert_eq!(quiet(&probe, heard_by - Duration::from_millis(1)), None);
        assert_eq!(quiet(&probe, heard_by), unanswered);
        let never_registered = self::probe();
        assert_eq!(quiet(&never_registered, Duration::from_secs(5)), None);
        assert_eq!(quiet(&never_registered, CHECK_AT_MOST), unanswered);
    }

    /// Denied: macOS's policy error, given to the browse or to the announcement in its
    /// callback, or where either service's results are taken, whichever macOS uses. It
    /// counts over an announcement that was heard.
    #[test]
    fn a_check_that_macos_refuses_is_denied_wherever_the_refusal_comes() {
        let denied = Some(Some(LocalNetwork::Denied));
        type Judged = Option<Option<LocalNetwork>>;
        let refusals: [&dyn Fn(&Context) -> Judged; 4] = [
            &|probe| {
                told_browse(probe, 0, POLICY_DENIED, "", "");
                quiet(probe, Duration::ZERO)
            },
            &|probe| {
                told_registration(probe, POLICY_DENIED, "");
                quiet(probe, Duration::ZERO)
            },
            &|probe| turn(probe, [Err(POLICY_DENIED), Ok(())], Duration::ZERO),
            &|probe| turn(probe, [Ok(()), Err(POLICY_DENIED)], Duration::ZERO),
        ];
        for refused in refusals {
            let probe = probe();
            told_browse(&probe, ADD, 0, OURS, KIND);
            assert_eq!(refused(&probe), denied);
        }
    }

    /// A service that the system ended for another reason says nothing of what macOS allows:
    /// the check has no answer, and in particular is not taken for one macOS did not answer.
    #[test]
    fn a_check_that_fails_for_another_reason_has_no_answer() {
        let probe = probe();
        told_browse(&probe, 0, UNKNOWN, "", "");
        assert_eq!(quiet(&probe, Duration::ZERO), Some(None));
        let probe = self::probe();
        assert_eq!(
            turn(&probe, [Ok(()), Err(UNKNOWN)], CHECK_AT_MOST),
            Some(None)
        );
    }

    /// The announcement names nothing of this computer: its instance and the host its service
    /// record points to are random, and differ for every check.
    #[test]
    fn the_announcement_names_a_random_instance_on_a_random_host() {
        let is_label =
            |label: &str| label.len() == 32 && label.bytes().all(|byte| byte.is_ascii_hexdigit());
        let (first, second) = (Named::new().unwrap(), Named::new().unwrap());
        for named in [&first, &second] {
            assert!(is_label(&named.name), "{}", named.name);
            let host = named.host.to_str().unwrap();
            let label = host.strip_suffix(".local.").expect("a host in local.");
            assert!(is_label(label) && label != named.name, "{host}");
        }
        assert_ne!((&first.name, &first.host), (&second.name, &second.host));
    }
}
