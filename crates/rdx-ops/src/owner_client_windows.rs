use rdx_control::{
    client_owner::{wire, OwnerInstance, WindowsTerminalClient},
    viewer, Bootstrap,
};
use std::{
    io,
    path::Path,
    process::Stdio,
    time::{Duration, Instant},
};

const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an owner that serves its pipe has to take a connection: it runs already.
#[cfg(feature = "agent-mcp")]
const RUNNING_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Connection {
    pub owner: OwnerInstance,
    client: Option<WindowsTerminalClient>,
}

/// Where a running viewer owner can be reached again. It holds no connection, so another thread
/// can open its own short-lived one, which is how a status listing avoids the discovery
/// connection that an active watch keeps busy.
#[derive(Clone)]
pub struct OwnerEndpoint {
    owner: OwnerInstance,
}

impl OwnerEndpoint {
    pub fn connect(&self, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Connection> {
        let client =
            WindowsTerminalClient::connect(self.owner, Instant::now() + ATTACH_TIMEOUT, check)?;
        Ok(Connection {
            owner: self.owner,
            client: Some(client),
        })
    }
}

impl Connection {
    pub fn launch(path: &Path, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        check()?;
        let bootstrap = Bootstrap::new()?;
        let mut child = rdx_windows_lifetime::windowless_command(path)
            .arg("--rdx-public")
            .arg(&bootstrap.path)
            .arg(&bootstrap.nonce)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + ATTACH_TIMEOUT;
        let nonce = bootstrap.nonce.clone();
        let (mut stream, owner) = bootstrap.accept_viewer_child(&child, deadline)?;
        check()?;
        let client = WindowsTerminalClient::connect(owner, deadline, check)?;
        viewer::write(&mut stream, viewer::Message::ViewerAttached { nonce })?;
        let _ = child.try_wait();
        Ok(Self {
            owner,
            client: Some(client),
        })
    }

    /// The owner that serves the pipe now, whichever instance it is: for the headed agent,
    /// which has no owner to expect. `NotFound` where no owner serves it.
    #[cfg(feature = "agent-mcp")]
    pub fn running(check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        if !rdx_control::viewer_owner_served()? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "No viewer owner is running.",
            ));
        }
        let deadline = Instant::now() + RUNNING_TIMEOUT;
        let client = WindowsTerminalClient::connect_running(deadline, check)?;
        Ok(Self {
            owner: client.owner(),
            client: Some(client),
        })
    }

    pub fn endpoint(&self) -> OwnerEndpoint {
        OwnerEndpoint { owner: self.owner }
    }

    pub fn reconnect(&self, check: &mut impl FnMut() -> io::Result<()>) -> io::Result<Self> {
        let client =
            WindowsTerminalClient::connect(self.owner, Instant::now() + ATTACH_TIMEOUT, check)?;
        Ok(Self {
            owner: self.owner,
            client: Some(client),
        })
    }

    pub fn send(
        &mut self,
        message: &wire::TerminalCommand,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<()> {
        self.client_mut()?.send(message, check)
    }

    pub fn poll(&mut self) -> io::Result<Option<wire::TerminalEvent>> {
        self.client_mut()?.poll()
    }

    pub fn wait(
        &mut self,
        deadline: Instant,
        check: &mut impl FnMut() -> io::Result<()>,
    ) -> io::Result<wire::TerminalEvent> {
        self.client_mut()?.wait(deadline, check)
    }

    pub fn close(&mut self) {
        self.client = None;
    }

    fn client_mut(&mut self) -> io::Result<&mut WindowsTerminalClient> {
        self.client.as_mut().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "Viewer owner connection is closed.",
            )
        })
    }
}
