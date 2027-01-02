use super::{ApiEndpoint, EndpointRefusal};
use crate::tailscale::{
    api::{self, ApiTailscale, Connected, Connecting, Connector, Credentials, NoConnection},
    lookup::{self, Reason, Walk},
};
use std::{
    ffi::c_void,
    fs,
    io::{self, Read},
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
    ptr,
    sync::Arc,
};
use tokio::net::{TcpStream, UnixStream};

const SOCKET: &str = "/var/run/tailscaled.socket";
const PORT_LINK: &str = "/Library/Tailscale/ipnport";
const ROOT: u32 = 0;
const DAEMON_GID: u32 = 1;
const SYSTEM_GROUPS: [u32; 2] = [lookup::ADMIN_GID, DAEMON_GID];
const MAX_TOKEN_BYTES: u64 = 1024;

const XINPGEN_LEN: usize = 24;
const XTCPCB64_MIN_LEN: usize = 256;
const OFF_FPORT: usize = 20;
const OFF_LPORT: usize = 22;
const OFF_VFLAG: usize = 96;
const OFF_FADDR4: usize = 112;
const OFF_LADDR4: usize = 128;
const OFF_PROTOCOL: usize = 176;
const OFF_SO_UID: usize = 252;
const INP_IPV4: u8 = 0x1;
const IPPROTO_TCP: i32 = 6;

const PROC_UID_ONLY: u32 = 3;
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

const APP_STORE_REQUIREMENT: &str = concat!(
    "identifier \"io.tailscale.ipn.macos.network-extension\" ",
    "and anchor apple generic ",
    "and certificate leaf[subject.OU] = \"W5364U7YZB\""
);
const STRICT_VALIDATE: u32 = 1 << 4;
const DYNAMIC_INFORMATION: u32 = 1 << 3;
const CS_RUNTIME: u32 = 0x0001_0000;
const CF_UTF8: u32 = 0x0800_0100;
const CF_NUMBER_SINT32: isize = 3;
const CF_NUMBER_SINT64: isize = 4;

type CfRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: CfRef);
    fn CFGetTypeID(value: CfRef) -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberCreate(allocator: CfRef, kind: isize, value: *const c_void) -> CfRef;
    fn CFNumberGetValue(number: CfRef, kind: isize, value: *mut c_void) -> u8;
    fn CFDictionaryCreate(
        allocator: CfRef,
        keys: *const CfRef,
        values: *const CfRef,
        count: isize,
        key_callbacks: CfRef,
        value_callbacks: CfRef,
    ) -> CfRef;
    fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
    fn CFStringCreateWithBytes(
        allocator: CfRef,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external: u8,
    ) -> CfRef;
}

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributePid: CfRef;
    static kSecCodeInfoFlags: CfRef;
    static kSecCodeInfoStatus: CfRef;
    fn SecCodeCopyGuestWithAttributes(
        host: CfRef,
        attributes: CfRef,
        flags: u32,
        guest: *mut CfRef,
    ) -> i32;
    fn SecRequirementCreateWithString(text: CfRef, flags: u32, requirement: *mut CfRef) -> i32;
    fn SecCodeCheckValidity(code: CfRef, flags: u32, requirement: CfRef) -> i32;
    fn SecCodeCopySigningInformation(code: CfRef, flags: u32, information: *mut CfRef) -> i32;
}

#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

const _: () = assert!(std::mem::size_of::<VnodeFdInfoWithPath>() == 1200);

struct CfOwned(CfRef);

impl CfOwned {
    fn new(value: CfRef) -> Option<Self> {
        (!value.is_null()).then_some(Self(value))
    }

    fn copy(call: impl FnOnce(*mut CfRef) -> i32) -> Option<Self> {
        let mut value = ptr::null();
        if call(&mut value) != 0 {
            return None;
        }
        Self::new(value)
    }
}

impl Drop for CfOwned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

pub(super) fn api_endpoint() -> ApiEndpoint {
    Rule::system().endpoint()
}

#[derive(Clone)]
struct Rule {
    socket: PathBuf,
    app: Vec<PathBuf>,
    port_link: PathBuf,
    account: u32,
    socket_owner: u32,
    server: u32,
    app_store_enabled: bool,
}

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
            app_store_enabled: true,
        }
    }

    fn endpoint(&self) -> ApiEndpoint {
        if let Err(Some(refused)) = self.trusted_socket() {
            return ApiEndpoint::Refused(refused);
        }
        if self.has_app() {
            if self.app_store_enabled {
                if let ApiEndpoint::Selected(api) = self.app_store_endpoint() {
                    return ApiEndpoint::Selected(api);
                }
            }
            match self.standalone_endpoint() {
                ApiEndpoint::Selected(api) => return ApiEndpoint::Selected(api),
                ApiEndpoint::Refused(refused) => return ApiEndpoint::Refused(refused),
                ApiEndpoint::NotSelected => return ApiEndpoint::NotSelected,
            }
        }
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

    fn has_leftover_port(&self) -> bool {
        let is_published =
            fs::symlink_metadata(&self.port_link).is_ok_and(|found| found.file_type().is_symlink());
        is_published && !self.has_app()
    }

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
            Some(Ok(true)) => ApiEndpoint::Selected(Arc::new(ApiTailscale::new(self.clone()))),
            Some(Err(Some(refused))) => ApiEndpoint::Refused(refused),
            Some(Ok(false) | Err(None)) | None => ApiEndpoint::NotSelected,
        }
    }

    fn standalone_endpoint(&self) -> ApiEndpoint {
        let connector = StandaloneConnector {
            port_link: self.port_link.clone(),
            account: self.account,
            owner: self.socket_owner,
            server: self.server,
        };
        let probe = connector.clone();
        let asked = api::at_lookup(api::LOOKUP_WAIT, async move {
            let verified = probe.verified().await?;
            Ok::<bool, Unused>(api::answers(verified, api::LOOKUP_WAIT).await)
        });
        match asked {
            Some(Ok(true)) => ApiEndpoint::Selected(Arc::new(ApiTailscale::new(connector))),
            Some(Err(Some(refused))) => ApiEndpoint::Refused(refused),
            Some(Ok(false) | Err(None)) | None => ApiEndpoint::NotSelected,
        }
    }

    fn app_store_endpoint(&self) -> ApiEndpoint {
        let connector = AppStoreConnector { uid: self.account };
        let probe = connector.clone();
        let asked = api::at_lookup(api::LOOKUP_WAIT, async move {
            let verified = probe.verified().await.ok_or(None)?;
            Ok::<bool, Unused>(api::answers(verified, api::LOOKUP_WAIT).await)
        });
        match asked {
            Some(Ok(true)) => ApiEndpoint::Selected(Arc::new(ApiTailscale::new(connector))),
            _ => ApiEndpoint::NotSelected,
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

#[derive(Clone)]
struct StandaloneConnector {
    port_link: PathBuf,
    account: u32,
    owner: u32,
    server: u32,
}

impl StandaloneConnector {
    fn trusted_port(&self) -> Result<(PathBuf, u16), Unused> {
        let meta = match fs::symlink_metadata(&self.port_link) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(None),
            Err(_) => return Err(Some(EndpointRefusal::Unchecked)),
        };
        if !meta.file_type().is_symlink() {
            return Err(None);
        }
        let parent = self
            .port_link
            .parent()
            .ok_or(Some(EndpointRefusal::Unchecked))?;
        let resolved_parent = match Walk::reach(parent, self.account, &SYSTEM_GROUPS) {
            Err((resolved, Reason::NotAProgram)) => resolved,
            Err((_, reason)) => return Err(unused_for(reason)),
            Ok(_) => return Err(Some(EndpointRefusal::Unchecked)),
        };
        if meta.uid() != self.owner {
            return Err(Some(EndpointRefusal::Owner));
        }
        let target = fs::read_link(&self.port_link).map_err(|_| None)?;
        let port = target
            .to_str()
            .and_then(|text| text.trim().parse::<u16>().ok())
            .filter(|port| *port > 0)
            .ok_or(None)?;
        Ok((resolved_parent, port))
    }

    fn read_token(&self, dir: &Path, port: u16) -> Result<Credentials, Unused> {
        let names = [
            format!("sameuserproof-{port}"),
            format!("sameuserproof-ro-{port}"),
        ];
        for name in names {
            let candidate = dir.join(name);
            let is_missing = fs::symlink_metadata(&candidate)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
            if is_missing {
                continue;
            }
            let (_, file_path, found) = Walk::reach(&candidate, self.account, &SYSTEM_GROUPS)
                .map_err(|(_, reason)| unused_for(reason))?;
            if !found.is_file() {
                continue;
            }
            if found.uid() != self.owner {
                return Err(Some(EndpointRefusal::Owner));
            }
            let Ok(file) = fs::File::open(&file_path) else {
                continue;
            };
            let mut raw = Vec::new();
            if file
                .take(MAX_TOKEN_BYTES + 1)
                .read_to_end(&mut raw)
                .is_err()
                || raw.len() as u64 > MAX_TOKEN_BYTES
            {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&raw) else {
                continue;
            };
            let token = text.trim();
            if !token.is_empty() && !token.contains(['\r', '\n']) {
                return Ok(Credentials::token(token.to_owned()));
            }
        }
        Err(None)
    }

    async fn verified(&self) -> Result<Connected<TcpStream>, Unused> {
        let (dir, port) = self.trusted_port()?;
        let table = read_pcblist64().map_err(|_| Some(EndpointRefusal::Unchecked))?;
        let listener_uid = listener_uid_in_pcblist64(&table, port).map_err(Some)?;
        let Some(listener_uid) = listener_uid else {
            return Err(None);
        };
        if listener_uid != self.server {
            return Err(Some(EndpointRefusal::Server));
        }
        let credentials = self.read_token(&dir, port)?;
        let stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|_| None)?;
        let client_port = stream.local_addr().map_err(|_| None)?.port();
        let after_table = read_pcblist64().map_err(|_| Some(EndpointRefusal::Unchecked))?;
        let peer_uid = peer_uid_in_pcblist64(&after_table, client_port, port).map_err(Some)?;
        match peer_uid {
            Some(uid) if uid == self.server => {
                Ok(Connected::new(stream).with_credentials(&credentials))
            }
            Some(_) => Err(Some(EndpointRefusal::Server)),
            None => Err(Some(EndpointRefusal::Unchecked)),
        }
    }
}

impl Connector for StandaloneConnector {
    type Stream = TcpStream;

    fn connect(&self) -> Connecting<'_, TcpStream> {
        Box::pin(async { self.verified().await.map_err(|_| NoConnection) })
    }
}

#[derive(Clone)]
struct AppStoreConnector {
    uid: u32,
}

impl AppStoreConnector {
    async fn verified(&self) -> Option<Connected<TcpStream>> {
        let uid = self.uid;
        let (pid, port, token) = tokio::task::spawn_blocking(move || discover_app_store(uid))
            .await
            .ok()??;
        let table = read_pcblist64().ok()?;
        let listener_uid = listener_uid_in_pcblist64(&table, port).ok()??;
        if listener_uid != uid {
            return None;
        }
        let stream = TcpStream::connect(("127.0.0.1", port)).await.ok()?;
        let client_port = stream.local_addr().ok()?.port();
        let after_table = read_pcblist64().ok()?;
        let peer_uid = peer_uid_in_pcblist64(&after_table, client_port, port).ok()??;
        if peer_uid != uid {
            return None;
        }
        let still_valid = tokio::task::spawn_blocking(move || verify_app_store_pid(pid))
            .await
            .ok()?;
        if !still_valid {
            return None;
        }
        Some(Connected::new(stream).with_credentials(&Credentials::token(token)))
    }
}

impl Connector for AppStoreConnector {
    type Stream = TcpStream;

    fn connect(&self) -> Connecting<'_, TcpStream> {
        Box::pin(async { self.verified().await.ok_or(NoConnection) })
    }
}

fn discover_app_store(uid: u32) -> Option<(libc::pid_t, u16, String)> {
    let pids = list_uid_pids(uid)?;
    for pid in pids {
        let Some((port, token, has_socket)) = find_proof_fd(pid) else {
            continue;
        };
        if !has_socket {
            continue;
        }
        if verify_app_store_pid(pid) {
            return Some((pid, port, token));
        }
    }
    None
}

fn list_uid_pids(uid: u32) -> Option<Vec<libc::pid_t>> {
    let mut pids = vec![0 as libc::pid_t; 1024];
    let count = loop {
        let bytes = unsafe {
            libc::proc_listpids(
                PROC_UID_ONLY,
                uid,
                pids.as_mut_ptr().cast(),
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if bytes <= 0 {
            return None;
        }
        let count = bytes as usize / std::mem::size_of::<libc::pid_t>();
        if count < pids.len() || pids.len() >= 16_384 {
            break count;
        }
        pids.resize(pids.len() * 2, 0);
    };
    Some(
        pids[..count]
            .iter()
            .copied()
            .filter(|pid| *pid > 0)
            .collect(),
    )
}

fn find_proof_fd(pid: libc::pid_t) -> Option<(u16, String, bool)> {
    let size = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, ptr::null_mut(), 0) };
    if size <= 0 {
        return None;
    }
    let entry_size = std::mem::size_of::<libc::proc_fdinfo>();
    let capacity = ((size as usize / entry_size) + 32).min(4096);
    let mut fds = vec![
        libc::proc_fdinfo {
            proc_fd: 0,
            proc_fdtype: 0,
        };
        capacity
    ];
    let wrote = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDLISTFDS,
            0,
            fds.as_mut_ptr().cast(),
            (fds.len() * entry_size) as libc::c_int,
        )
    };
    if wrote <= 0 {
        return None;
    }
    let count = (wrote as usize / entry_size).min(fds.len());
    let mut found: Option<(u16, String)> = None;
    let mut has_socket = false;
    for fd in &fds[..count] {
        if fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32 {
            has_socket = true;
            continue;
        }
        if fd.proc_fdtype != libc::PROX_FDTYPE_VNODE as u32 || found.is_some() {
            continue;
        }
        let mut info: VnodeFdInfoWithPath = unsafe { std::mem::zeroed() };
        let expected = std::mem::size_of::<VnodeFdInfoWithPath>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDVNODEPATHINFO,
                (&mut info as *mut VnodeFdInfoWithPath).cast(),
                expected,
            )
        };
        if got != expected {
            continue;
        }
        let Some(path) = vnode_path_str(&info.pvip.vip_path) else {
            continue;
        };
        let Some(file_name) = Path::new(&path).file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some(parsed) = parse_app_store_proof_name(file_name) {
            found = Some(parsed);
        }
    }
    found.map(|(port, token)| (port, token, has_socket))
}

fn vnode_path_str(vip_path: &[[libc::c_char; 32]; 32]) -> Option<String> {
    let mut bytes = Vec::with_capacity(256);
    for chunk in vip_path {
        for &ch in chunk {
            if ch == 0 {
                return String::from_utf8(bytes).ok();
            }
            bytes.push(ch as u8);
        }
    }
    String::from_utf8(bytes).ok()
}

fn parse_app_store_proof_name(name: &str) -> Option<(u16, String)> {
    let rest = name.strip_prefix("sameuserproof-")?;
    let (port_str, token) = rest.split_once('-')?;
    let port = port_str.parse::<u16>().ok().filter(|port| *port > 0)?;
    if token.is_empty()
        || token.len() > MAX_TOKEN_BYTES as usize
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return None;
    }
    Some((port, token.to_owned()))
}

fn verify_app_store_pid(pid: libc::pid_t) -> bool {
    let Some(pid_num) = CfOwned::new(unsafe {
        CFNumberCreate(
            ptr::null(),
            CF_NUMBER_SINT32,
            (&pid as *const libc::pid_t).cast(),
        )
    }) else {
        return false;
    };
    let Some(attributes) = CfOwned::new(unsafe {
        CFDictionaryCreate(
            ptr::null(),
            &kSecGuestAttributePid,
            &pid_num.0,
            1,
            ptr::null(),
            ptr::null(),
        )
    }) else {
        return false;
    };
    let Some(guest) = CfOwned::copy(|out| unsafe {
        SecCodeCopyGuestWithAttributes(ptr::null(), attributes.0, 0, out)
    }) else {
        return false;
    };
    let Some(req_str) = CfOwned::new(unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            APP_STORE_REQUIREMENT.as_ptr(),
            APP_STORE_REQUIREMENT.len() as isize,
            CF_UTF8,
            0,
        )
    }) else {
        return false;
    };
    let Some(requirement) =
        CfOwned::copy(|out| unsafe { SecRequirementCreateWithString(req_str.0, 0, out) })
    else {
        return false;
    };
    if unsafe { SecCodeCheckValidity(guest.0, STRICT_VALIDATE, requirement.0) } != 0 {
        return false;
    }
    let Some(info) = CfOwned::copy(|out| unsafe {
        SecCodeCopySigningInformation(guest.0, DYNAMIC_INFORMATION, out)
    }) else {
        return false;
    };
    let has_static_runtime =
        dict_u32(info.0, unsafe { kSecCodeInfoFlags }).is_some_and(|flags| flags & CS_RUNTIME != 0);
    let has_dynamic_runtime = dict_u32(info.0, unsafe { kSecCodeInfoStatus })
        .is_some_and(|status| status & CS_RUNTIME != 0);
    has_static_runtime && has_dynamic_runtime
}

fn dict_u32(dict: CfRef, key: CfRef) -> Option<u32> {
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() || unsafe { CFGetTypeID(val) != CFNumberGetTypeID() } {
        return None;
    }
    let mut wide = 0i64;
    if unsafe { CFNumberGetValue(val, CF_NUMBER_SINT64, (&mut wide as *mut i64).cast()) } == 0 {
        return None;
    }
    u32::try_from(wide).ok()
}

fn read_pcblist64() -> io::Result<Vec<u8>> {
    let name = c"net.inet.tcp.pcblist64";
    for _ in 0..3 {
        let mut size = 0usize;
        if unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                ptr::null_mut(),
                &mut size,
                ptr::null_mut(),
                0,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let capacity = size.saturating_add(size / 4).saturating_add(4096);
        let mut buf = vec![0u8; capacity];
        let mut written = capacity;
        if unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut written,
                ptr::null_mut(),
                0,
            )
        } == 0
        {
            buf.truncate(written);
            return Ok(buf);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ENOMEM) {
            return Err(error);
        }
    }
    Err(io::Error::other("pcblist64 grew past buffer"))
}

fn listener_uid_in_pcblist64(buf: &[u8], port: u16) -> Result<Option<u32>, EndpointRefusal> {
    scan_pcblist64(buf, |rec| {
        let is_loopback_or_any = rec.laddr == [127, 0, 0, 1] || rec.laddr == [0, 0, 0, 0];
        rec.lport == port && rec.fport == 0 && rec.faddr == [0, 0, 0, 0] && is_loopback_or_any
    })
}

fn peer_uid_in_pcblist64(
    buf: &[u8],
    client_port: u16,
    server_port: u16,
) -> Result<Option<u32>, EndpointRefusal> {
    scan_pcblist64(buf, |rec| {
        rec.lport == server_port
            && rec.fport == client_port
            && rec.laddr == [127, 0, 0, 1]
            && rec.faddr == [127, 0, 0, 1]
    })
}

struct PcbRecord {
    laddr: [u8; 4],
    faddr: [u8; 4],
    lport: u16,
    fport: u16,
    uid: u32,
}

fn scan_pcblist64(
    buf: &[u8],
    matches: impl Fn(&PcbRecord) -> bool,
) -> Result<Option<u32>, EndpointRefusal> {
    if buf.len() < XINPGEN_LEN {
        return Err(EndpointRefusal::Unchecked);
    }
    let head_len = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
    if head_len < XINPGEN_LEN || head_len > buf.len() {
        return Err(EndpointRefusal::Unchecked);
    }
    let mut pos = head_len;
    let mut matched_uid: Option<u32> = None;
    while pos + 4 <= buf.len() {
        let rec_len = u32::from_ne_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
        if rec_len <= XINPGEN_LEN {
            break;
        }
        if pos + rec_len > buf.len() || rec_len < XTCPCB64_MIN_LEN {
            return Err(EndpointRefusal::Unchecked);
        }
        let rec = &buf[pos..pos + rec_len];
        pos += rec_len;
        let proto = i32::from_ne_bytes(rec[OFF_PROTOCOL..OFF_PROTOCOL + 4].try_into().unwrap());
        if proto != IPPROTO_TCP || (rec[OFF_VFLAG] & INP_IPV4) == 0 {
            continue;
        }
        let parsed = PcbRecord {
            fport: u16::from_be_bytes([rec[OFF_FPORT], rec[OFF_FPORT + 1]]),
            lport: u16::from_be_bytes([rec[OFF_LPORT], rec[OFF_LPORT + 1]]),
            faddr: rec[OFF_FADDR4..OFF_FADDR4 + 4].try_into().unwrap(),
            laddr: rec[OFF_LADDR4..OFF_LADDR4 + 4].try_into().unwrap(),
            uid: u32::from_ne_bytes(rec[OFF_SO_UID..OFF_SO_UID + 4].try_into().unwrap()),
        };
        if matches(&parsed) {
            match matched_uid {
                None => matched_uid = Some(parsed.uid),
                Some(existing) if existing == parsed.uid => {}
                Some(_) => return Err(EndpointRefusal::Unchecked),
            }
        }
    }
    Ok(matched_uid)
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
#[path = "macos_tests.rs"]
mod tests;
