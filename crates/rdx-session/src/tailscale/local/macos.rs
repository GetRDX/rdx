//! The local-API endpoint of Tailscale on macOS (the Tailscale integration design, §4.2
//! and §4.3).
//!
//! Tailscale comes to a Mac in three forms, and only one has an endpoint RDX can verify:
//!
//! - **The open-source `tailscaled`** listens on the unix socket `/var/run/tailscaled.socket`.
//!   It is used once the way to it is one that only the system can change, the socket is
//!   root's, and the kernel says of the connection RDX opened that root is at its other end.
//!   The kernel's word is the proof; the path is judged so that nothing else can come to
//!   stand at the name. This is checked again for every connection.
//! - **The standalone Tailscale.app** listens on a loopback TCP port and publishes the port
//!   and a token in files under `/Library/Tailscale`. Those files outlive the daemon, so a
//!   program that listens on a stale port would be sent the token and could answer as it
//!   likes: the server has to be proven root's before anything is sent. A loopback TCP
//!   connection carries no credentials of its peer. The kernel's socket table can be read
//!   without privilege (`sysctl net.inet.tcp.pcblist64`) and gives each socket the account
//!   of the credential it was made with, which an accepted connection takes from its
//!   listener (XNU's `sonewconn` and `sotoxsocket64`), so the proof looks possible. It is
//!   not made yet: it would read kernel structures by a layout declared here, and it has not
//!   been tried against a real daemon of this variant. A check that wrongly refused would
//!   take Tailscale away from the most common install, and one that wrongly passed would
//!   hand over the token. Until it is proven on hardware the endpoint is never selected, its
//!   files are not read and the token never is: this variant is asked through the
//!   command-line program inside the app, as before.
//! - **The App Store Tailscale.app** has a port and a token that are found only by listing
//!   the open files of its extension, which runs as the signed-in account, so nothing tells
//!   it from another program of that account. It is asked through the command-line program
//!   inside the app.
//!
//! Where Tailscale.app is installed the command-line program inside it is asked, also when
//! a `tailscaled` socket is there: the app is the Tailscale that is asked today, Tailscale's
//! own program puts it first, and a second daemon beside it can be signed in to another
//! tailnet. A socket that fails its check refuses Tailscale all the same.
//!
//! Where Tailscale.app is not installed and no verified daemon was selected, the
//! command-line program is what would be asked, and Tailscale's own program looks for the
//! standalone app's published port first: it reads the port link and the token, dials the
//! port only to see that something listens, and then sends its questions and the token
//! there (`readMacsysSameUserProof` in `safesocket/safesocket_darwin.go`, `defaultDialer`
//! and `doLocalRequest` in `client/local/local.go`). The files outlive the app, so after an
//! uninstall any local program on the stale port could answer `whois`. A Mac in that state
//! is refused Tailscale: the port link is there, and that is all that is looked at. Its
//! target is not read, and the token file is never touched.

use super::{ApiEndpoint, EndpointRefusal};
use crate::tailscale::{
    api::{self, ApiTailscale, Connected, Connecting, Connector, NoConnection},
    lookup::{self, Reason, Walk},
};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
    sync::Arc,
};
use tokio::net::UnixStream;

/// Where `tailscaled` listens on a Mac (`paths.DefaultTailscaledSocket` in Tailscale's
/// source).
const SOCKET: &str = "/var/run/tailscaled.socket";
/// The link whose target is the port the standalone Tailscale.app published
/// (`readMacsysSameUserProof` in Tailscale's source). Only whether it is there is looked at.
const PORT_LINK: &str = "/Library/Tailscale/ipnport";
const ROOT: u32 = 0;
/// The `daemon` group of macOS, which may write to `/var/run`: that is how macOS makes the
/// folder (`root:daemon`, mode 775), so a walk that stopped there would refuse every Mac.
/// The group has no member but root. A system account that runs with it could put a socket
/// of its own at the name, and that is refused twice over: the socket would not be root's,
/// and neither would what answers on it.
const DAEMON_GID: u32 = 1;
/// The groups whose write bit the walk to the socket lets through.
const SYSTEM_GROUPS: [u32; 2] = [lookup::ADMIN_GID, DAEMON_GID];

pub(super) fn api_endpoint() -> ApiEndpoint {
    Rule::system().endpoint()
}

/// The rule for the socket, with the accounts it trusts. Only [`Rule::system`] is used
/// outside tests: an ordinary account cannot make a socket of root's or run a server as
/// root, so the tests name the accounts they can be.
#[derive(Clone)]
struct Rule {
    socket: PathBuf,
    /// Where Tailscale.app's program is, when the app is installed.
    app: Vec<PathBuf>,
    /// Where the standalone app's port link is, when the app left one.
    port_link: PathBuf,
    /// Whose folders and links are trusted on the way besides root's: this account's, by
    /// the rule the program lookup walks with.
    account: u32,
    /// Who must own the socket.
    socket_owner: u32,
    /// Who must be at the other end of a connection.
    server: u32,
}

/// Why a rule gives no connection: the refusal where the endpoint failed its check, and
/// nothing where there is no endpoint or nothing answers at it.
type Unused = Option<EndpointRefusal>;

impl Rule {
    fn system() -> Self {
        Self {
            socket: PathBuf::from(SOCKET),
            app: lookup::APP.iter().map(PathBuf::from).collect(),
            port_link: PathBuf::from(PORT_LINK),
            account: lookup::this_account(),
            socket_owner: ROOT,
            server: ROOT,
        }
    }

    /// What the lookup makes of this Mac's endpoints (§4.3): the daemon's socket, and where
    /// that leaves the command to be asked, whether the command could be led to a port
    /// nobody answers for.
    fn endpoint(&self) -> ApiEndpoint {
        match self.socket_endpoint() {
            ApiEndpoint::NotSelected if self.has_leftover_port() => {
                ApiEndpoint::Refused(EndpointRefusal::Leftover)
            }
            endpoint => endpoint,
        }
    }

    fn has_app(&self) -> bool {
        self.app.iter().any(|program| program.is_file())
    }

    /// Whether the standalone app's port link is there with no Tailscale.app beside it. The
    /// link itself is looked at and nothing more: where it leads is not read.
    fn has_leftover_port(&self) -> bool {
        let is_published =
            fs::symlink_metadata(&self.port_link).is_ok_and(|found| found.file_type().is_symlink());
        is_published && !self.has_app()
    }

    /// What the lookup makes of the daemon's socket.
    fn socket_endpoint(&self) -> ApiEndpoint {
        if let Err(unused) = self.trusted_socket() {
            return unused.map_or(ApiEndpoint::NotSelected, ApiEndpoint::Refused);
        }
        if self.has_app() {
            return ApiEndpoint::NotSelected;
        }
        let rule = self.clone();
        let asked = api::at_lookup(api::LOOKUP_WAIT, async move {
            let server = rule.verified().await?;
            Ok::<bool, Unused>(api::answers(Connected::new(server), api::LOOKUP_WAIT).await)
        });
        match asked {
            // The client opens its own connections, each through the rule.
            Some(Ok(true)) => ApiEndpoint::Selected(Arc::new(ApiTailscale::new(self.clone()))),
            Some(Err(Some(refused))) => ApiEndpoint::Refused(refused),
            Some(Ok(false) | Err(None)) | None => ApiEndpoint::NotSelected,
        }
    }

    /// The socket the name leads to, once nobody but the system could have put another
    /// there.
    fn trusted_socket(&self) -> Result<PathBuf, Unused> {
        // Looked at before the walk, so that a Mac without the daemon is never refused for
        // a folder on the way to a socket it does not have.
        let is_missing = fs::symlink_metadata(&self.socket)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
        if is_missing {
            return Err(None);
        }
        let (_, socket, found) = Walk::reach(&self.socket, self.account, &SYSTEM_GROUPS)
            .map_err(|(_, reason)| unused_for(reason))?;
        // Anything else at the name is nothing a daemon answers on.
        if !found.file_type().is_socket() {
            return Err(None);
        }
        // The socket's mode is not judged: everyone may connect, which is how the daemon is
        // meant to be reached.
        if found.uid() != self.socket_owner {
            return Err(Some(EndpointRefusal::Owner));
        }
        Ok(socket)
    }

    /// One connection to the daemon, verified: the path as it is now, and then the account
    /// at the other end as the kernel gives it for this very connection.
    async fn verified(&self) -> Result<UnixStream, Unused> {
        let socket = self.trusted_socket()?;
        // A socket that nothing listens on is left behind by a daemon that stopped.
        let stream = UnixStream::connect(&socket).await.map_err(|_| None)?;
        // Where the kernel gives no account, nothing is known of who answers. The command
        // would talk to this same server, so it is not left to it, and nothing is said of
        // the server that was not seen.
        let server = stream
            .peer_cred()
            .map_err(|_| Some(EndpointRefusal::Unchecked))?;
        if server.uid() != self.server {
            return Err(Some(EndpointRefusal::Server));
        }
        Ok(stream)
    }
}

/// What a walk that stopped says of the endpoint. A way that leads to nothing is no
/// endpoint. One that leads on and could not be followed refuses it: the command would be
/// led the same way, to a socket nobody judged.
fn unused_for(reason: Reason) -> Unused {
    match reason {
        Reason::Owner(_) => Some(EndpointRefusal::Owner),
        Reason::Group(_) | Reason::Everyone(_) | Reason::Acl(_) => Some(EndpointRefusal::Writable),
        Reason::TooManyLinks | Reason::Unreadable => Some(EndpointRefusal::Unchecked),
        Reason::Dangling | Reason::NotAProgram => None,
    }
}

/// The rule is the connector: the client asks it for every new connection, so every one is
/// verified, and one that is not is no connection. The question that needed it then has no
/// answer, and nothing is asked of the command-line program in its place.
impl Connector for Rule {
    type Stream = UnixStream;

    fn connect(&self) -> Connecting<'_, UnixStream> {
        Box::pin(async {
            let verified = self.verified().await;
            verified.map(Connected::new).map_err(|_| NoConnection)
        })
    }
}

#[cfg(test)]
#[path = "macos_tests.rs"]
mod tests;
