#[cfg(all(feature = "development-catalog", not(target_os = "linux")))]
compile_error!("development catalog requires Linux");

#[cfg(all(feature = "distribution-fixture", not(target_os = "macos")))]
compile_error!("the distribution fixture requires macOS");

#[cfg(all(feature = "linux-app-catalog", not(target_os = "linux")))]
compile_error!("the Linux app catalog requires Linux");

#[cfg(all(feature = "linux-host-catalog", not(target_os = "linux")))]
compile_error!("the Linux host catalog requires Linux");

#[cfg(all(feature = "development-catalog", target_os = "linux"))]
const _: () = match rdx_control::CHANNEL.as_bytes() {
    b"development" => (),
    _ => panic!("development catalog requires development channel"),
};

#[cfg(all(
    feature = "in-app",
    not(any(target_os = "macos", target_os = "windows", target_os = "linux"))
))]
compile_error!("in-app rdx-ops is built for macOS, Windows and Linux only");

/// Shared output write error sentence used by operational commands that write to a stream.
pub const OUTPUT_ERROR: &str = "Could not write output.";

/// The source revision of a development build, so installed builds can be told apart; empty
/// in release builds and when the source had no Git metadata (see `build.rs`).
pub const SOURCE_REVISION: &str = env!("RDX_SOURCE_REVISION");

#[cfg(all(test, target_os = "linux"))]
fn start_waiting_shell(path: &std::path::Path) -> std::io::Result<std::process::Child> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new(path)
        .args(["-c", "printf 1 && read -r line"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut ready = [0];
    if let Err(error) = child.stdout.take().unwrap().read_exact(&mut ready) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    assert_eq!(ready, [b'1']);
    Ok(child)
}

/// Formats the canonical version line (`rdx <version>` or `rdx <version> (development <rev>)`).
pub fn version_line(version: &str, revision: &str) -> String {
    if revision.is_empty() {
        format!("rdx {version}")
    } else {
        format!("rdx {version} (development {revision})")
    }
}

pub mod app_tree;
pub mod auth_cmd;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod component;
#[cfg(target_os = "windows")]
#[path = "component_windows.rs"]
pub mod component;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod component_catalog;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod component_install;
pub mod component_version;
pub mod device_groups_cmd;
pub mod devices;
pub mod discovery;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod doctor_components;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod doctor_host;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod earlier_host;
pub mod hardware_codecs;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod host_access;
pub mod host_audio;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[cfg_attr(
    any(
        target_os = "linux",
        all(target_os = "windows", not(feature = "windows-host-catalog"))
    ),
    allow(dead_code)
)]
pub mod host_banner;
pub mod host_confirm;
pub mod host_guest;
pub mod host_inventory;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod host_invitation;
pub mod host_keys;
pub mod host_lan;
pub mod host_list;
pub mod host_media;
pub mod host_mic;
pub mod host_p2p;
#[cfg(any(
    target_os = "macos",
    target_os = "linux",
    all(target_os = "windows", feature = "windows-host-catalog")
))]
pub mod host_peer;
#[cfg(target_os = "macos")]
pub mod host_permissions;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
#[cfg_attr(
    all(target_os = "windows", not(feature = "windows-host-catalog")),
    allow(dead_code)
)]
pub mod host_qr;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod host_status;
pub mod host_web;
pub mod host_web_password;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod host_words;
pub(crate) mod http;
#[cfg(target_os = "macos")]
pub mod installed;
#[cfg(target_os = "macos")]
pub mod installed_host;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod installed_viewer;
pub mod internal;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod launch_report;
pub mod launcher_owner;
#[cfg(target_os = "linux")]
pub mod linux_host;
#[cfg(target_os = "linux")]
pub mod linux_processes;
#[cfg(target_os = "linux")]
pub mod linux_startup;
pub mod list_text;
pub mod local_facts;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod local_network;
#[cfg(any(
    feature = "agent-mcp",
    target_os = "macos",
    target_os = "linux",
    target_os = "windows"
))]
pub mod local_settings;
pub mod ops;
pub mod ops_client;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod own_host;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod owner_client;
#[cfg(target_os = "windows")]
#[path = "owner_client_windows.rs"]
pub mod owner_client;
pub mod owner_table;
pub mod pairing_limit;
pub mod pairing_names;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod process_chain;
pub mod quality_cmd;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod refusal;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod share_name;
pub mod state_file;
pub mod stream_args;
pub mod tailscale_policy;
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub mod this_computer;
pub mod tracked_devices;
pub mod update;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod viewer_launch;
pub mod viewer_settings_cmd;
#[cfg(target_os = "windows")]
pub mod windows_app_install;
#[cfg(all(target_os = "windows", any(test, feature = "windows-host-catalog")))]
pub mod windows_component;
#[cfg(target_os = "windows")]
pub mod windows_component_archive;
#[cfg(target_os = "windows")]
pub mod windows_component_fetch;
#[cfg(target_os = "windows")]
pub mod windows_component_publish;
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
pub mod windows_firewall;
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
pub mod windows_host;
#[cfg(all(target_os = "windows", feature = "windows-host-catalog"))]
pub mod windows_host_install;
#[cfg(target_os = "windows")]
pub mod windows_startup;
#[cfg(target_os = "windows")]
pub mod windows_task_rights;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_line_formats_with_and_without_revision() {
        assert_eq!(version_line("0.2.0", ""), "rdx 0.2.0");
        assert_eq!(
            version_line("0.2.0", "0123456789ab"),
            "rdx 0.2.0 (development 0123456789ab)"
        );
    }
}
