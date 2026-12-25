//! What `rdx auth`, the interface's account card and the app plan gate say
//! (`docs/app-plans.md`). App streaming comes with an RDX account's Standard or Unlimited
//! subscription; a guest pass does not unlock it. The agent server is free.
//!
//! Where a sentence names the command that signs in, the caller puts in its own spelling:
//! `rdx auth login` in a terminal, `/auth login` in the interface.

/// What a locked feature is called in the owner's sentences.
pub const APP_STREAMING: &str = "App streaming";

/// No account is signed in on this computer.
pub fn signed_out(feature: &str, sign_in: &str) -> String {
    format!("{feature} comes with RDX Standard and Unlimited. Run {sign_in} to use your plan.")
}

/// The saved sign-in was turned down, or cannot be read: it has to be made again.
pub fn sign_in_ended(feature: &str, sign_in: &str) -> String {
    format!(
        "{feature} comes with RDX Standard and Unlimited, and your RDX sign-in on this computer \
         has ended. Run {sign_in} again to use your plan."
    )
}

/// The account is signed in and has no Standard or Unlimited subscription.
pub const NO_PLAN: &str = "Your RDX account doesn't have Standard or Unlimited yet. You can \
    pick a plan on the pricing page.";

/// The plan could not be asked for, or the answer did not come.
pub const UNREACHABLE: &str =
    "RDX couldn't check your plan just now. Check your connection and try again.";

/// An answer came that this build does not accept as a plan.
pub const UNCHECKED: &str = "RDX couldn't check your plan: the answer it got isn't one this \
    build accepts. Try again later, or update rdx.";

/// A build made without the account service's address or the plan key.
pub fn no_service(feature: &str) -> String {
    format!("This build of RDX can't check plans, so {feature} isn't available in it.")
}

/// `rdx auth login` and the interface's card.
pub mod sign_in {
    pub const EMAIL_PROMPT: &str = "Email for your RDX account: ";
    pub const CODE_PROMPT: &str = "Code from the email: ";
    pub fn code_sent(email: &str) -> String {
        format!("RDX sent a sign-in code to {email}. It is in the email, under the sign-in link.")
    }
    pub const NOTHING_TYPED: &str = "Nothing was typed, so RDX didn't sign in.";
    pub const NOT_AN_EMAIL: &str = "That isn't an email address.";
    pub const NOT_A_CODE: &str = "The code is the 6 to 10 digits in the email.";
    pub const NOT_SENT: &str = "RDX couldn't send a code to that address. Check the address and \
        try again.";
    pub const WRONG_CODE: &str = "That code didn't work. Check the latest email from RDX, or \
        ask for a new code.";
    pub const JUST_SENT: &str = "A code was sent to this address a moment ago. Use the code \
        in that email, or ask for a new one in a minute.";
    pub const TOO_MANY: &str = "RDX was asked for codes too often. Wait a few minutes and try \
        again.";
    pub const UNREACHABLE: &str = "RDX couldn't be reached. Check your connection and try again.";
    pub const NOT_SAVED: &str = "You're signed in, but this computer couldn't save the sign-in.";
    pub const NO_SERVICE: &str = "This build of RDX can't sign in to an RDX account.";
    pub const NO_TERMINAL: &str = "rdx auth login asks for the code from the email, so \
        it runs only in a terminal.";
}

/// `rdx auth status` and `rdx auth logout`.
pub mod status {
    pub fn signed_out(sign_in: &str) -> String {
        format!("Not signed in to an RDX account. Run {sign_in} to sign in.")
    }
    pub fn signed_in(email: &str) -> String {
        format!("Signed in as {email}.")
    }
    /// The plan, and the end of the copy of it this computer holds, which is asked for again
    /// after that.
    pub fn plan(tier: &str, until: &str) -> String {
        format!("Plan: RDX {tier}, confirmed until {until}.")
    }
    /// The guest link data this period, and when its count starts again.
    pub fn guest_usage(usage: &str, resets: &str) -> String {
        format!("Guest link data this period: {usage}. {resets}.")
    }
    pub fn no_plan(why: &str) -> String {
        format!("Plan: none. {why}")
    }
    pub fn sign_in_ended(sign_in: &str) -> String {
        format!("Your RDX sign-in on this computer has ended. Run {sign_in} again.")
    }
    pub const NO_SERVICE: &str = "This build of RDX can't check plans.";
    pub const UNREADABLE: &str = "The saved RDX sign-in can't be read.";
    pub const SIGNED_OUT: &str = "Signed out: this computer no longer holds your RDX sign-in.";
    pub const WAS_SIGNED_OUT: &str = "No RDX account was signed in on this computer.";
    pub fn not_signed_out(reason: &str) -> String {
        format!("Couldn't sign out: {reason}.")
    }
    pub const STANDARD: &str = "Standard";
    pub const UNLIMITED: &str = "Unlimited";
}

/// `rdx auth devices` and `rdx auth revoke`: the computers and browsers signed in to the
/// account. The commands are named as a terminal types them; the interface puts in its own.
pub mod devices {
    /// Beside the device the list was asked from.
    pub const THIS_COMPUTER: &str = "(this computer)";
    pub const NONE: &str = "No devices are signed in to your RDX account.";
    /// Under the list, where another device is signed in.
    pub const HINT: &str = "Sign one out with rdx auth revoke <id>, or all the others with rdx \
        auth revoke --others.";
    /// Said by the CLI and the interface alike, so it names neither's command.
    pub const BAD_ID: &str = "That isn't a device ID. List your signed-in devices to find it; \
        the first 8 characters of an ID are enough.";
    pub const REVOKED: &str = "Signed out that device. It will need to sign in again.";
    pub fn missing(id: &str) -> String {
        format!("No signed-in device {id} on your account.")
    }
    pub fn ambiguous(id: &str) -> String {
        format!(
            "More than one signed-in device has an ID that starts with {id}. Type more of the ID."
        )
    }
    pub const THIS_ONE: &str = "That's this computer. Use rdx auth logout to sign it out.";
    pub fn others_revoked(count: u64) -> String {
        match count {
            0 => "No other devices were signed in.".to_owned(),
            1 => "Signed out 1 other device.".to_owned(),
            count => format!("Signed out {count} other devices."),
        }
    }
    pub const UNREACHABLE: &str = "RDX couldn't reach your signed-in devices just now. Check \
        your connection and try again.";
}
