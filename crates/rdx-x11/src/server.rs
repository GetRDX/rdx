#[cfg(target_os = "linux")]
use crate::CaptureError;
use crate::Geometry;
use serde::{Deserialize, Serialize};
#[cfg(target_os = "linux")]
use std::{fs::File, io::Read, os::fd::RawFd};
#[cfg(target_os = "linux")]
use x11rb::{
    connection::Connection,
    protocol::{
        randr::{self, ConnectionExt as _},
        xproto::ConnectionExt as _,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServerIdentity {
    pub pid: u32,
    pub uid: u32,
    pub gid: u32,
    pub started: u64,
}
#[cfg(target_os = "linux")]
impl ServerIdentity {
    pub fn from_fd(fd: RawFd) -> Result<Self, CaptureError> {
        let mut peer: libc::ucred = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of_val(&peer) as libc::socklen_t;
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut peer as *mut libc::ucred).cast(),
                &mut size,
            )
        } != 0
            || size as usize != std::mem::size_of_val(&peer)
            || peer.pid <= 0
        {
            return Err(CaptureError::Unavailable);
        }
        if !may_serve(peer.uid, unsafe { libc::geteuid() }) {
            return Err(CaptureError::ServerOwner);
        }
        let mut stat = Vec::new();
        File::open(format!("/proc/{}/stat", peer.pid))
            .map_err(|_| CaptureError::Unavailable)?
            .take(4097)
            .read_to_end(&mut stat)
            .map_err(|_| CaptureError::Unavailable)?;
        if stat.len() > 4096 {
            return Err(CaptureError::Unavailable);
        }
        let end = stat
            .iter()
            .rposition(|byte| *byte == b')')
            .ok_or(CaptureError::Unavailable)?;
        let started = std::str::from_utf8(&stat[end + 1..])
            .map_err(|_| CaptureError::Unavailable)?
            .split_ascii_whitespace()
            .nth(19)
            .and_then(|value| value.parse().ok())
            .ok_or(CaptureError::Unavailable)?;
        Ok(Self {
            pid: peer.pid as u32,
            uid: peer.uid,
            gid: peer.gid,
            started,
        })
    }
}

/// Whether an X server running as `server_uid` may receive this host's authorization cookie:
/// only one run by root (a system Xorg) or by the host's own effective user (a rootless Xorg,
/// Xvfb or another X server of this session). Any other account could have bound the display's
/// socket name to collect the cookie and replay it against the real server.
#[cfg(any(target_os = "linux", test))]
fn may_serve(server_uid: u32, host_euid: u32) -> bool {
    server_uid == 0 || server_uid == host_euid
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Observation {
    pub geometry: Geometry,
    pub root: u32,
    pub screen: u32,
    pub server: ServerIdentity,
    pub config_timestamp: u32,
    pub resources_timestamp: u32,
    pub output_timestamp: u32,
    pub crtc_timestamp: u32,
    pub mode: u32,
    pub depth: u8,
}

#[cfg(target_os = "linux")]
pub(crate) fn snapshot<C: Connection>(
    connection: &C,
    screen: usize,
    server: ServerIdentity,
) -> Result<Observation, CaptureError> {
    let root = connection.setup().roots[screen].root;
    let resources = connection
        .randr_get_screen_resources_current(root)
        .map_err(|_| CaptureError::Unavailable)?
        .reply()
        .map_err(|_| CaptureError::Unavailable)?;
    if resources.outputs.len() > 64 {
        return Err(CaptureError::Unavailable);
    }
    let primary = connection
        .randr_get_output_primary(root)
        .map_err(|_| CaptureError::Unavailable)?
        .reply()
        .map_err(|_| CaptureError::Unavailable)?
        .output;
    let mut active = Vec::new();
    for output in &resources.outputs {
        let info = connection
            .randr_get_output_info(*output, resources.config_timestamp)
            .map_err(|_| CaptureError::Unavailable)?
            .reply()
            .map_err(|_| CaptureError::Unavailable)?;
        if info.status != randr::SetConfig::SUCCESS {
            return Err(CaptureError::Invalidated);
        }
        if info.connection == randr::Connection::CONNECTED && info.crtc != 0 {
            active.push((*output, info));
        }
    }
    let selected = if primary != 0 {
        active.into_iter().find(|(output, _)| *output == primary)
    } else if active.len() == 1 {
        active.pop()
    } else {
        None
    };
    let (output, info) = selected.ok_or(CaptureError::Unavailable)?;
    let crtc = connection
        .randr_get_crtc_info(info.crtc, resources.config_timestamp)
        .map_err(|_| CaptureError::Unavailable)?
        .reply()
        .map_err(|_| CaptureError::Unavailable)?;
    if crtc.status != randr::SetConfig::SUCCESS || crtc.mode == 0 || !crtc.outputs.contains(&output)
    {
        return Err(CaptureError::Invalidated);
    }
    let root_geometry = connection
        .get_geometry(root)
        .map_err(|_| CaptureError::Unavailable)?
        .reply()
        .map_err(|_| CaptureError::Unavailable)?;
    let geometry = Geometry {
        output,
        crtc: info.crtc,
        x: crtc.x,
        y: crtc.y,
        width: crtc.width,
        height: crtc.height,
        rotation: crtc.rotation.into(),
        root_width: root_geometry.width,
        root_height: root_geometry.height,
    };
    geometry.byte_len()?;
    Ok(Observation {
        root,
        screen: screen as u32,
        server,
        geometry,
        config_timestamp: resources.config_timestamp,
        resources_timestamp: resources.timestamp,
        output_timestamp: info.timestamp,
        crtc_timestamp: crtc.timestamp,
        mode: crtc.mode,
        depth: root_geometry.depth,
    })
}

#[cfg(test)]
mod tests {
    use super::may_serve;

    #[test]
    fn only_root_or_the_hosts_own_user_may_serve_the_display() {
        assert!(may_serve(0, 1000));
        assert!(may_serve(1000, 1000));
        assert!(may_serve(0, 0));
        assert!(!may_serve(1001, 1000));
        assert!(!may_serve(1000, 0));
        assert!(!may_serve(u32::MAX, 1000));
    }
}
