//! The words of `rdx app-bridge`, the hidden command through which the RDX app asks the
//! installed `rdx` for host, account, guest-link and pairing work
//! (`rdx_control::app_bridge`). Everything else the bridge says is the command-line tool's own
//! words for the command it ran.

/// The app sent a request this build does not read.
pub const UNREADABLE_REQUEST: &str =
    "The RDX app asked for something this version of RDX does not understand. Install the latest RDX so that all of it matches.";

/// A name or id the app passed that a command cannot take as one: it reads as a flag, or is
/// not the kind of name the command takes.
pub const UNREADABLE_NAME: &str =
    "RDX could not read that name as a computer or device, so nothing was changed.";

/// The app asked another computer's rdx to update and the name is this computer.
pub const REMOTE_IS_THIS_COMPUTER: &str =
    "That is this computer. Use Check for Updates… to update RDX here.";

/// Hosting was asked to start in the background from outside this computer's desktop: from a
/// remote login, or from an app that one started.
pub const HOST_NEEDS_DESKTOP: &str = "Hosting has to start from this computer's own desktop. Open RDX from the desktop itself, not over a remote connection, and try again.";

/// Hosting was asked to start, and the host this computer has installed is not one this RDX
/// can take or replace.
pub const HOST_NOT_SET_UP: &str =
    "RDX could not set up hosting on this computer. Quit RDX, install it again, and try again.";

/// Hosting did not start, for a reason the app has no sentence of its own for.
pub const HOST_START_FAILED: &str =
    "RDX couldn't start hosting. Try again. If it still doesn't start, restart this computer and try once more.";

/// Hosting started in the background, and macOS waits for the person to allow RDX in Login
/// Items before it also starts at sign-in.
pub const HOST_LOGIN_ITEMS: &str = "macOS is waiting for you to allow RDX in System Settings, General, Login Items. Allow it there, then try again.";

/// Hosting did not stop.
pub const HOST_STOP_FAILED: &str =
    "RDX couldn't stop hosting. Try again. If it keeps running, restart this computer.";

/// Hosting at sign-in was not turned off.
pub const SIGN_IN_OFF_FAILED: &str =
    "RDX couldn't turn off hosting at sign-in. Try again in a moment.";

/// Any other change to hosting did not go through.
pub const HOST_CHANGE_FAILED: &str = "RDX couldn't make that change to hosting. Try again.";

/// Why a hosting change did not go through, as the bridge tells the apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostFault {
    /// Background hosting was asked from outside this computer's desktop.
    NeedsDesktop,
    /// The installed host is not one this RDX can take or replace.
    NotSetUp,
    /// macOS waits for the person to allow RDX in Login Items.
    LoginItems,
    /// Hosting did not start, for no reason of the ones above.
    StartFailed,
    /// Hosting did not stop.
    StopFailed,
    /// Hosting at sign-in was not turned off.
    SignInOffFailed,
    /// Any other change to hosting did not go through.
    ChangeFailed,
}

/// The sentence a hosting change that failed ends in: why, and what to do about it.
pub fn host_fault(fault: HostFault) -> &'static str {
    match fault {
        HostFault::NeedsDesktop => HOST_NEEDS_DESKTOP,
        HostFault::NotSetUp => HOST_NOT_SET_UP,
        HostFault::LoginItems => HOST_LOGIN_ITEMS,
        HostFault::StartFailed => HOST_START_FAILED,
        HostFault::StopFailed => HOST_STOP_FAILED,
        HostFault::SignInOffFailed => SIGN_IN_OFF_FAILED,
        HostFault::ChangeFailed => HOST_CHANGE_FAILED,
    }
}

/// The app's update went through (the app is closed and opened again with the new build, so
/// this is seen only where it stayed open), or a check found no newer build.
pub const UPDATED: &str = "RDX is up to date.";

/// The app's update went through and hosting, which ran before it, runs again with it.
pub const UPDATED_HOSTING_RESTARTED: &str = "RDX is up to date, and hosting restarted with it.";

/// The app's update went through, and hosting did not restart with the new build by itself.
/// Start Hosting stops an older host and replaces it, so that is all there is to do.
pub const UPDATED_HOSTING_NOT_RESTARTED: &str =
    "RDX is up to date. Hosting didn't restart by itself, so press Start Hosting to host again.";

/// The app is in a folder this account cannot change (a disk image, or another account's
/// folder), so it cannot replace itself.
pub const UPDATE_APP_FOLDER_LOCKED: &str = "RDX can't update itself where it is now. Download the new RDX from getrdx.io and put it in your Applications folder.";

/// The app's update went through, and the host, which runs with administrator rights on
/// Windows, keeps the build before until Windows approves its restart.
pub const UPDATED_HOSTING_ELEVATED: &str = "RDX is up to date. Hosting runs with administrator rights, so Windows has to approve its restart: turn Host with administrator rights off and on again in RDX to host with the new version.";

/// The app's update did not go through because the RDX window of the app being replaced did
/// not say it would close (a join it started is pending in it, or no answer came in time) or
/// had not closed in time. Nothing was changed.
pub const UPDATE_WINDOW_BUSY: &str =
    "RDX is busy and couldn't close to update. Try again once it's done.";

/// The app's update did not go through.
pub const UPDATE_FAILED: &str = "RDX couldn't finish the update. Try again in a moment.";

/// `rdx update --repair` for the app went through. No app shows it today: the launch alert's
/// sentence stays the same (`app_shell::LAUNCH_FAILED`).
pub const REPAIRED: &str = "RDX was repaired.";

/// `rdx update --repair` for the app did not go through. No app shows it today.
pub const REPAIR_FAILED: &str = "RDX couldn't repair itself. Try again in a moment.";

/// The app's check for a newer build did not get an answer it can trust: the channel could
/// not be read, or what it published was refused. What `rdx` said of it names files and
/// commands, so the app says this instead.
pub const UPDATE_CHECK_FAILED: &str = "RDX couldn't check for updates. Try again later.";

/// The `rdx` that was found did not start or answered nothing the app can read.
pub const CLI_FAILED: &str =
    "RDX's command-line tool did not answer. Try again, and if it keeps happening, install RDX again.";

/// The pairing code was not shown in time, so the host was not told it was delivered and closes
/// its pairing window.
pub const CODE_NOT_SHOWN: &str =
    "The pairing code was not shown in time, so the host withdrew it. Ask for a new one.";

/// A request that a platform does not offer.
pub const NOT_ON_THIS_PLATFORM: &str = "This is not available on this computer.";

/// A pairing code is asked of a host in a terminal, which shows its own.
pub const TERMINAL_HOST: &str =
    "This host runs in a terminal; its pairing code is shown there. Press Enter in that terminal for a new one, or stop it and start hosting from RDX.";

/// A pairing code is asked while no host runs.
pub const NOT_HOSTING: &str = "Not hosting. Start hosting first.";

/// The host is stopping.
pub const STOPPING: &str = "The host is stopping.";

/// The host did not give a new code.
pub const CODE_UNCHANGED: &str = "The host did not issue a new pairing code.";

/// The host could not be asked for a code.
pub const CODE_FAILED: &str = "The host could not give a pairing code just now. Try again.";

/// A host with administrator rights gives its code only to a program with them too, which the
/// app is not (Windows).
pub const CODE_NEEDS_ADMIN: &str = "Hosting runs with administrator rights, so RDX can't show its pairing code. To pair a device, turn Host with administrator rights off in RDX, pair the device, then turn it back on.";

/// Where a person signs in to the account in RDX, as a guest link's refusal names it.
pub const SIGN_IN_PLACE: &str = "the Account page";

/// A build made without the account service's address or the plan key, said in the app.
pub const GUEST_NO_ACCOUNT_SERVICE: &str =
    "This build of RDX can't reach the RDX account service, so it \
    can't make guest links. A published build of RDX can.";

/// A Windows host with administrator rights refuses guest links with pointer and keyboard
/// control, said in the app without naming CLI flags.
pub const GUEST_ELEVATED_INPUT: &str = "Hosting runs with administrator rights, so a guest link can't let the guest use the pointer and the keyboard. Turn that switch off for a view-only link, or turn Host with administrator rights off in This PC and restart hosting.";

/// No host is running when the app asks to create a guest link.
pub const GUEST_NO_HOST: &str =
    "RDX isn't hosting on this computer. Start hosting in RDX, then try again.";

/// A Mac host refused the guest-link request because the local helper's publisher does not match
/// the running host.
pub const GUEST_HOST_MISMATCH: &str = "The running RDX Host doesn't match this copy of RDX, so it can't create a guest link. Quit RDX, install the latest version so all parts match, and start hosting again.";

/// A Mac host could not check the local helper's code signature (for example right after an
/// update replaced the files on disk).
pub const GUEST_ASKER_UNCHECKED: &str = "RDX Host couldn't verify this copy of RDX, which can happen right after an update. Quit and reopen RDX, then try again.";

/// A Mac host could not read its own signing team (such as an ad-hoc build).
pub const GUEST_HOST_UNSIGNED: &str =
    "This copy of RDX Host isn't signed for guest links. Install a signed build of RDX and restart hosting.";

/// The running host was built without guest link support.
pub const GUEST_HOST_NOT_SERVED: &str =
    "This build of RDX Host doesn't include guest links. Install the latest RDX and restart hosting.";

/// The running host is stopping or restarting when a guest link is requested.
pub const GUEST_HOST_STOPPING: &str = "Hosting is stopping, so no guest link was created. Wait a moment or start hosting again in RDX, then try again.";

/// Guest links are disabled while the app runs against an isolated state folder (`RDX_STATE_DIR`).
pub const GUEST_ISOLATED: &str =
    "Guest links aren't available while RDX runs with a separate state folder. Open RDX normally and try again.";

/// Screen capture could not start for a guest on macOS.
pub const GUEST_SCREEN_UNAVAILABLE_MAC: &str = "This Mac's screen couldn't be captured for a guest. Allow Screen Recording for RDX Host in System Settings > Privacy & Security, then restart hosting.";

/// Screen capture stopped during a guest link on macOS.
pub const GUEST_SCREEN_FAILED_MAC: &str = "This Mac's screen can no longer be captured for a guest. Check Screen Recording for RDX Host in System Settings > Privacy & Security, then restart hosting.";

/// Screen capture could not start for a guest on Linux.
pub const GUEST_SCREEN_UNAVAILABLE_LINUX: &str = "This computer's screen couldn't be captured for a guest. Guest links require an X11 desktop session; sign in to an X11 session and try again.";

/// Screen capture stopped during a guest link on Linux.
pub const GUEST_SCREEN_FAILED_LINUX: &str = "This computer's screen can no longer be captured for a guest. Sign in to an X11 desktop session and try again.";

/// Screen capture could not start for a guest on Windows.
pub const GUEST_SCREEN_UNAVAILABLE_WINDOWS: &str = "This computer's screen couldn't be captured for a guest. Make sure this PC has an active desktop session and try again.";

/// Screen capture stopped during a guest link on Windows.
pub const GUEST_SCREEN_FAILED_WINDOWS: &str = "This computer's screen can no longer be captured for a guest. Restart hosting in This PC and try again.";

/// Not signed in when asking for a guest link or the account's guest links in the app.
pub const GUEST_SIGNED_OUT: &str = "Sign in on the Account page, then try again.";

/// Saved sign-in ended when asking for a guest link or the account's guest links in the app.
pub const GUEST_SIGN_IN_ENDED: &str =
    "Your RDX sign-in on this computer has ended. Sign in again on the Account page, then try again.";

/// The app's Account page / device list when not signed in.
pub const ACCOUNT_SIGNED_OUT: &str =
    "Not signed in to an RDX account. Sign in on the Account page.";

/// The app's Account page / device list when the saved sign-in has ended.
pub const ACCOUNT_SIGN_IN_ENDED: &str =
    "Your RDX sign-in on this computer has ended. Sign in again on the Account page.";

/// The app's plan check when the account service answered in a shape this build could not verify.
pub const PLAN_UNCHECKED: &str =
    "RDX couldn't check your account plan just now. Try again later, or update RDX.";

/// The app named a pairing that is no longer saved, or was already forgotten.
pub const PAIRING_GONE: &str =
    "That pairing is no longer saved on this computer, so there is nothing to change.";
/// The app's Account page, when no account is signed in: the page itself signs in.
pub const PLAN_SIGNED_OUT: &str = "Sign in to see your RDX plan.";

/// The saved sign-in was turned down, or cannot be read.
pub const PLAN_SIGN_IN_ENDED: &str =
    "Your RDX sign-in on this computer has ended. Sign in again to see your plan.";

/// A build made without the account service's address or the plan key.
pub const PLAN_NO_SERVICE: &str =
    "This build of RDX can't check plans. A published build of RDX can.";
