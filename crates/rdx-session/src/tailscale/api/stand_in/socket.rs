//! What the stand-in server listens on where there are unix sockets: a socket in a folder of
//! its own that only this account can enter.

use std::{
    io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use tokio::net::{UnixListener, UnixStream};

/// The client's end of a connection.
pub(super) type Client = UnixStream;

pub(super) struct Listener(UnixListener);

impl Listener {
    pub(super) fn bind(socket: &Path) -> io::Result<Self> {
        UnixListener::bind(socket).map(Self)
    }

    pub(super) async fn accept(&mut self) -> io::Result<UnixStream> {
        let (stream, _) = self.0.accept().await?;
        Ok(stream)
    }
}

/// A folder named `name` that only this account can enter, and the socket's place in it.
pub(super) fn place(name: &str) -> (Option<PathBuf>, PathBuf) {
    let directory = std::env::temp_dir().join(name);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&directory)
        .unwrap();
    let socket = directory.join("s");
    (Some(directory), socket)
}

pub(super) async fn connect(socket: &Path) -> io::Result<Client> {
    UnixStream::connect(socket).await
}

/// Removes what a server left: its socket, and the folder where the server made one.
pub(super) fn remove(socket: &Path, directory: Option<&Path>) {
    let _ = std::fs::remove_file(socket);
    if let Some(directory) = directory {
        let _ = std::fs::remove_dir(directory);
    }
}
