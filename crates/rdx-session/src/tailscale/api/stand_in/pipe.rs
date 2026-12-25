//! What the stand-in server listens on where there are named pipes: a pipe of a name of its
//! own.

use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use tokio::net::windows::named_pipe::{
    ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions,
};

/// What Windows says of a pipe whose instances are all taken (`ERROR_PIPE_BUSY`).
const PIPE_BUSY: i32 = 231;

/// The client's end of a connection.
pub(super) type Client = NamedPipeClient;

pub(super) struct Listener {
    name: PathBuf,
    /// The instance the next client connects to.
    waiting: NamedPipeServer,
}

impl Listener {
    pub(super) fn bind(name: &Path) -> io::Result<Self> {
        // The first instance makes the pipe, and fails where the name is taken.
        let waiting = ServerOptions::new()
            .first_pipe_instance(true)
            .create(name)?;
        Ok(Self {
            name: name.to_owned(),
            waiting,
        })
    }

    pub(super) async fn accept(&mut self) -> io::Result<NamedPipeServer> {
        self.waiting.connect().await?;
        // Until the next instance is there a client finds the pipe busy, and tries again.
        let next = ServerOptions::new().create(&self.name)?;
        Ok(std::mem::replace(&mut self.waiting, next))
    }
}

/// The name of a pipe of this server's own. There is no folder to make.
pub(super) fn place(name: &str) -> (Option<PathBuf>, PathBuf) {
    (None, PathBuf::from(format!(r"\\.\pipe\{name}")))
}

pub(super) async fn connect(name: &Path) -> io::Result<Client> {
    if GONE.lock().unwrap().contains(name) {
        return Err(io::ErrorKind::NotFound.into());
    }
    loop {
        match ClientOptions::new().open(name) {
            Err(error) if error.raw_os_error() == Some(PIPE_BUSY) => {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            opened => return opened,
        }
    }
}

/// The pipes of servers that were dropped. A pipe goes with its last instance, and Windows
/// lets go of an instance only once its ended wait for a client has come back, which is
/// some time after its server was dropped. The stand-in's own connector is to find a
/// dropped server gone at once, as a removed socket is, so the name is remembered here. No
/// name is used twice.
static GONE: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

pub(super) fn remove(name: &Path, _directory: Option<&Path>) {
    GONE.lock().unwrap().insert(name.to_owned());
}
