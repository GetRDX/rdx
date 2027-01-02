use super::{ApiEndpoint, EndpointRefusal};
use crate::tailscale::api::{
    self, ApiTailscale, Connected, Connecting, Connector, NoConnection, ProbeReply,
};
use std::{
    io, os::windows::io::AsRawHandle, path::PathBuf, ptr::null_mut, sync::Arc, time::Duration,
};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE},
    Security::{
        CreateWellKnownSid, EqualSid, GetTokenInformation, IsValidSid, TokenUser,
        WinBuiltinAdministratorsSid, WinLocalSystemSid, PSID, TOKEN_QUERY, TOKEN_USER,
    },
    Storage::FileSystem::{SECURITY_IMPERSONATION, SECURITY_SQOS_PRESENT},
    System::{
        Pipes::{GetNamedPipeServerProcessId, PeekNamedPipe},
        Threading::{
            GetProcessId, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        },
    },
};

const PIPE: &str = r"\\.\pipe\ProtectedPrefix\Administrators\Tailscale\tailscaled";
const ERROR_PIPE_BUSY: i32 = 231;
const ERROR_ACCESS_DENIED: i32 = 5;
const PIPE_BUSY_WAIT: Duration = Duration::from_millis(5);

pub(super) fn api_endpoint() -> ApiEndpoint {
    let Some(rule) = Rule::system() else {
        return ApiEndpoint::NotSelected;
    };
    rule.endpoint()
}

#[derive(Clone)]
struct Rule {
    pipe: PathBuf,
    trusted_sids: Vec<Vec<u8>>,
}

type Unused = Option<EndpointRefusal>;

impl Rule {
    fn system() -> Option<Self> {
        let local_system = well_known_sid(WinLocalSystemSid).ok()?;
        let administrators = well_known_sid(WinBuiltinAdministratorsSid).ok()?;
        Some(Self {
            pipe: PathBuf::from(PIPE),
            trusted_sids: vec![local_system, administrators],
        })
    }

    fn endpoint(&self) -> ApiEndpoint {
        let rule = self.clone();
        let asked = api::at_lookup(api::LOOKUP_WAIT, async move {
            let client = rule.verified().await?;
            Ok::<ProbeReply, Unused>(
                api::probe_answers(Connected::new(client), api::LOOKUP_WAIT).await,
            )
        });
        match asked {
            Some(Ok(ProbeReply::Answered)) => {
                ApiEndpoint::Selected(Arc::new(ApiTailscale::new(self.clone())))
            }
            Some(Ok(ProbeReply::Unauthorized)) => {
                ApiEndpoint::Refused(EndpointRefusal::InUseByAnotherUser)
            }
            Some(Err(Some(refused))) => ApiEndpoint::Refused(refused),
            Some(Ok(ProbeReply::Unavailable) | Err(None)) | None => ApiEndpoint::NotSelected,
        }
    }

    async fn open_pipe(&self) -> Result<NamedPipeClient, Unused> {
        loop {
            match ClientOptions::new()
                .security_qos_flags(SECURITY_SQOS_PRESENT | SECURITY_IMPERSONATION)
                .open(&self.pipe)
            {
                Ok(client) => return Ok(client),
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(PIPE_BUSY_WAIT).await;
                }
                Err(_) => return Err(None),
            }
        }
    }

    async fn verified(&self) -> Result<NamedPipeClient, Unused> {
        let client = self.open_pipe().await?;
        self.verify_server(&client)?;
        Ok(client)
    }

    fn verify_server(&self, client: &NamedPipeClient) -> Result<(), Unused> {
        let handle = client.as_raw_handle() as HANDLE;
        let pid = server_process_id(handle).ok_or(Some(EndpointRefusal::Unchecked))?;
        let process_handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        let process = match OwnedHandle::new(process_handle) {
            Some(process) => process,
            None => {
                if io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED) {
                    return Err(None);
                }
                return Err(Some(EndpointRefusal::Unchecked));
            }
        };
        if unsafe { GetProcessId(process.0) } != pid {
            return Err(Some(EndpointRefusal::Unchecked));
        }
        let mut raw_token: HANDLE = null_mut();
        if unsafe { OpenProcessToken(process.0, TOKEN_QUERY, &mut raw_token) } == 0 {
            if io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED) {
                return Err(None);
            }
            return Err(Some(EndpointRefusal::Unchecked));
        }
        let token = OwnedHandle::new(raw_token).ok_or(Some(EndpointRefusal::Unchecked))?;
        let user_storage =
            token_user_storage(token.0).map_err(|_| Some(EndpointRefusal::Unchecked))?;
        let sid = unsafe { (*(user_storage.as_ptr() as *const TOKEN_USER)).User.Sid };
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            return Err(Some(EndpointRefusal::Unchecked));
        }
        if !self.trusts(sid) {
            return Err(Some(EndpointRefusal::Server));
        }
        let is_open =
            unsafe { PeekNamedPipe(handle, null_mut(), 0, null_mut(), null_mut(), null_mut()) }
                != 0;
        if !is_open || server_process_id(handle) != Some(pid) {
            return Err(Some(EndpointRefusal::Unchecked));
        }
        Ok(())
    }

    fn trusts(&self, sid: PSID) -> bool {
        self.trusted_sids
            .iter()
            .any(|trusted| unsafe { EqualSid(sid, trusted.as_ptr() as PSID) } != 0)
    }
}

impl Connector for Rule {
    type Stream = NamedPipeClient;

    fn connect(&self) -> Connecting<'_, NamedPipeClient> {
        Box::pin(async {
            let verified = self.verified().await;
            verified.map(Connected::new).map_err(|_| NoConnection)
        })
    }
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

fn server_process_id(handle: HANDLE) -> Option<u32> {
    let mut pid = 0u32;
    let ok = unsafe { GetNamedPipeServerProcessId(handle, &mut pid) } != 0;
    (ok && pid != 0).then_some(pid)
}

fn token_user_storage(token: HANDLE) -> io::Result<Vec<usize>> {
    let mut size = 0u32;
    unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut size) };
    if (size as usize) < size_of::<TOKEN_USER>() || size > 4096 {
        return Err(io::Error::other("token user unreadable"));
    }
    let mut storage = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let buffer = storage.as_mut_ptr().cast();
    if unsafe { GetTokenInformation(token, TokenUser, buffer, size, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(storage)
}

fn well_known_sid(kind: i32) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0u8; 68];
    let mut size = bytes.len() as u32;
    let sid = bytes.as_mut_ptr() as PSID;
    if unsafe { CreateWellKnownSid(kind, null_mut(), sid, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    bytes.truncate(size as usize);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::{token_user_storage, well_known_sid, OwnedHandle, Rule};
    use crate::tailscale::{
        api::stand_in::{ok, refusal, StandIn, Step},
        local::{
            choose, EndpointRefusal, LocalTailscale, NoLocalTailscale, Peers, TailscaleSource,
        },
        TailscaleProgram,
    };
    use std::{cell::Cell, path::PathBuf, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::HANDLE,
        Security::{GetLengthSid, IsValidSid, WinLocalSystemSid, TOKEN_QUERY, TOKEN_USER},
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    const STATUS: &[u8] = br#"{"BackendState":"Running","Self":{"ID":"host-fixture","UserID":7,"TailscaleIPs":["192.0.2.1"]}}"#;

    fn current_user_sid() -> Vec<u8> {
        let mut raw_token: HANDLE = null_mut();
        assert_ne!(
            unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token) },
            0
        );
        let token = OwnedHandle::new(raw_token).unwrap();
        let storage = token_user_storage(token.0).unwrap();
        let sid = unsafe { (*(storage.as_ptr() as *const TOKEN_USER)).User.Sid };
        assert_ne!(unsafe { IsValidSid(sid) }, 0);
        let len = unsafe { GetLengthSid(sid) } as usize;
        unsafe { std::slice::from_raw_parts(sid as *const u8, len) }.to_vec()
    }

    fn random_pipe() -> PathBuf {
        let mut random = [0u8; 8];
        getrandom::getrandom(&mut random).unwrap();
        PathBuf::from(format!(
            r"\\.\pipe\rdx-win-rule-{:x}",
            u64::from_ne_bytes(random)
        ))
    }

    #[tokio::test]
    async fn windows_pipe_selects_verified_server_and_rejects_untrusted_or_locked_out() {
        let pipe = random_pipe();
        let _server = StandIn::start_at(&pipe, |_| vec![Step::Send(ok(STATUS))]);
        let rule = Rule {
            pipe: pipe.clone(),
            trusted_sids: vec![current_user_sid()],
        };
        let looked = Cell::new(false);
        let found = choose(
            tokio::task::spawn_blocking(move || rule.endpoint())
                .await
                .unwrap(),
            || {
                looked.set(true);
                Ok(TailscaleProgram(PathBuf::from(r"C:\tailscale.exe")))
            },
        )
        .unwrap();
        assert_eq!(found.source(), TailscaleSource::Api);
        assert!(!looked.get());
        let local = found.into_local();
        let answer = local.status(Peers::Omitted).await.unwrap();
        assert_eq!(answer.as_bytes(), STATUS);

        let untrusted = Rule {
            pipe: pipe.clone(),
            trusted_sids: vec![well_known_sid(WinLocalSystemSid).unwrap()],
        };
        let refused = choose(
            tokio::task::spawn_blocking(move || untrusted.endpoint())
                .await
                .unwrap(),
            || Ok(TailscaleProgram(PathBuf::from(r"C:\tailscale.exe"))),
        )
        .err();
        assert_eq!(
            refused,
            Some(NoLocalTailscale::Endpoint(EndpointRefusal::Server))
        );

        let locked_pipe = random_pipe();
        let _locked = StandIn::start_at(&locked_pipe, |_| {
            vec![Step::Send(refusal(401, "Unauthorized"))]
        });
        let locked_rule = Rule {
            pipe: locked_pipe,
            trusted_sids: vec![current_user_sid()],
        };
        let lockout = choose(
            tokio::task::spawn_blocking(move || locked_rule.endpoint())
                .await
                .unwrap(),
            || Ok(TailscaleProgram(PathBuf::from(r"C:\tailscale.exe"))),
        )
        .err();
        assert_eq!(
            lockout,
            Some(NoLocalTailscale::Endpoint(
                EndpointRefusal::InUseByAnotherUser
            ))
        );

        let missing_rule = Rule {
            pipe: random_pipe(),
            trusted_sids: vec![current_user_sid()],
        };
        let fallback = choose(
            tokio::task::spawn_blocking(move || missing_rule.endpoint())
                .await
                .unwrap(),
            || Ok(TailscaleProgram(PathBuf::from(r"C:\tailscale.exe"))),
        )
        .unwrap();
        assert_eq!(fallback.source(), TailscaleSource::Cli);
    }
}
