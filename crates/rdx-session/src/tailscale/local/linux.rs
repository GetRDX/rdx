use super::{ApiEndpoint, EndpointRefusal};
use crate::tailscale::{
    api::{self, ApiTailscale, Connected, Connecting, Connector, NoConnection},
    lookup::{Reason, Walk},
};
use std::{
    fs, io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::PathBuf,
    sync::Arc,
};
use tokio::net::UnixStream;

const PRIMARY_SOCKET: &str = "/run/tailscale/tailscaled.sock";
const FALLBACK_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
const ROOT: u32 = 0;
const SYSTEM_GROUPS: [u32; 0] = [];

pub(super) fn api_endpoint() -> ApiEndpoint {
    Lookup::system().endpoint()
}

type Unused = Option<EndpointRefusal>;

#[derive(Clone)]
struct Lookup {
    candidates: Vec<PathBuf>,
    account: u32,
    socket_owner: u32,
    server: u32,
}

impl Lookup {
    fn system() -> Self {
        Self {
            candidates: vec![
                PathBuf::from(PRIMARY_SOCKET),
                PathBuf::from(FALLBACK_SOCKET),
            ],
            account: ROOT,
            socket_owner: ROOT,
            server: ROOT,
        }
    }

    fn endpoint(&self) -> ApiEndpoint {
        let mut tried = Vec::new();
        for candidate in &self.candidates {
            let rule = Rule {
                socket: candidate.clone(),
                account: self.account,
                socket_owner: self.socket_owner,
                server: self.server,
            };
            let canonical = match rule.trusted_socket() {
                Ok(canonical) => canonical,
                Err(Some(refused)) => return ApiEndpoint::Refused(refused),
                Err(None) => continue,
            };
            if tried.contains(&canonical) {
                continue;
            }
            tried.push(canonical);
            match rule.probe() {
                ApiEndpoint::NotSelected => continue,
                endpoint => return endpoint,
            }
        }
        ApiEndpoint::NotSelected
    }
}

#[derive(Clone)]
struct Rule {
    socket: PathBuf,
    account: u32,
    socket_owner: u32,
    server: u32,
}

impl Rule {
    fn probe(&self) -> ApiEndpoint {
        let rule = self.clone();
        let asked = api::at_lookup(api::LOOKUP_WAIT, async move {
            let server = rule.verified().await?;
            Ok::<bool, Unused>(api::answers(Connected::new(server), api::LOOKUP_WAIT).await)
        });
        match asked {
            Some(Ok(true)) => ApiEndpoint::Selected(Arc::new(ApiTailscale::new(self.clone()))),
            Some(Err(Some(refused))) => ApiEndpoint::Refused(refused),
            Some(Ok(false) | Err(None)) | None => ApiEndpoint::NotSelected,
        }
    }

    fn trusted_socket(&self) -> Result<PathBuf, Unused> {
        let is_missing = fs::symlink_metadata(&self.socket)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
        if is_missing {
            return Err(None);
        }
        let (_, socket, found) = Walk::reach(&self.socket, self.account, &SYSTEM_GROUPS)
            .map_err(|(_, reason)| unused_for(reason))?;
        if !found.file_type().is_socket() {
            return Err(None);
        }
        if found.uid() != self.socket_owner {
            return Err(Some(EndpointRefusal::Owner));
        }
        Ok(socket)
    }

    async fn verified(&self) -> Result<UnixStream, Unused> {
        let socket = self.trusted_socket()?;
        let stream = UnixStream::connect(&socket).await.map_err(|_| None)?;
        let server = stream
            .peer_cred()
            .map_err(|_| Some(EndpointRefusal::Unchecked))?;
        if server.uid() != self.server {
            return Err(Some(EndpointRefusal::Server));
        }
        Ok(stream)
    }
}

fn unused_for(reason: Reason) -> Unused {
    match reason {
        Reason::Owner(_) => Some(EndpointRefusal::Owner),
        Reason::Group(_) | Reason::Everyone(_) | Reason::Acl(_) => Some(EndpointRefusal::Writable),
        Reason::TooManyLinks | Reason::Unreadable => Some(EndpointRefusal::Unchecked),
        Reason::Dangling | Reason::NotAProgram => None,
    }
}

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
#[path = "linux_tests.rs"]
mod tests;
