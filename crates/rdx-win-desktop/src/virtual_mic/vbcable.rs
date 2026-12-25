//! User-installed VB-Cable endpoint pairing, default-render refusal guard, and Windows virtual
//! microphone availability selection (pure Rust, unit-tested on all platforms).
//!
//! VB-Cable is strictly an **interim, opt-in BYO fallback** (`ThirdPartyAvailable`); RDX never
//! bundles or redistributes VB-Cable and refuses to inject into `CABLE Input` if the user
//! accidentally set `CABLE Input` as any default render endpoint.

use super::abi::RDX_VIRTMIC_ENDPOINT_NAME;
use super::journal::AudioRole;
use super::{VirtualMicAvailability, VirtualMicKind};

/// Active Windows Core Audio endpoint descriptor returned by read-only `IMMDeviceEnumerator`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointInfo {
    pub id: String,
    pub friendly_name: String,
}

/// Snapshot of the default render endpoints across all three Windows audio roles.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DefaultRenderRoles {
    pub console: Option<String>,
    pub multimedia: Option<String>,
    pub comms: Option<String>,
}

impl DefaultRenderRoles {
    /// Returns every role whose default render endpoint equals `endpoint_id`.
    pub fn roles_matching(&self, endpoint_id: &str) -> Vec<AudioRole> {
        let mut matched = Vec::new();
        if self.console.as_deref() == Some(endpoint_id) {
            matched.push(AudioRole::Console);
        }
        if self.multimedia.as_deref() == Some(endpoint_id) {
            matched.push(AudioRole::Multimedia);
        }
        if self.comms.as_deref() == Some(endpoint_id) {
            matched.push(AudioRole::Communications);
        }
        matched
    }
}

/// Matched active VB-Cable render (`CABLE Input`) + capture (`CABLE Output`) pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VbCablePair {
    pub render_input_id: String,
    pub render_input_name: String,
    pub capture_output_id: String,
    pub capture_output_name: String,
}

/// Result of inspecting active Windows endpoints for user-installed VB-Cable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VbCableProbe {
    Absent,
    Ready(VbCablePair),
    /// VB-Cable is installed, but `CABLE Input` is configured as a default render endpoint
    /// (which would silence the host's speakers or risk misrouted audio); injection is refused.
    RefusedDefaultRender {
        render_input_name: String,
        roles: Vec<AudioRole>,
    },
}

fn is_cable_input_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("cable input") && (lower.contains("vb-audio") || lower.trim() == "cable input")
}

fn is_cable_output_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("cable output") && (lower.contains("vb-audio") || lower.trim() == "cable output")
}

/// Pairs an active `CABLE Input` (`eRender`) endpoint with an active `CABLE Output` (`eCapture`)
/// endpoint and enforces that `CABLE Input` is NOT the system default render endpoint for any role.
pub fn probe_vbcable_endpoints(
    render_endpoints: &[EndpointInfo],
    capture_endpoints: &[EndpointInfo],
    default_render: &DefaultRenderRoles,
) -> VbCableProbe {
    let Some(render_ep) = render_endpoints
        .iter()
        .find(|ep| !ep.id.is_empty() && is_cable_input_name(&ep.friendly_name))
    else {
        return VbCableProbe::Absent;
    };
    let Some(capture_ep) = capture_endpoints
        .iter()
        .find(|ep| !ep.id.is_empty() && is_cable_output_name(&ep.friendly_name))
    else {
        return VbCableProbe::Absent;
    };

    let conflicting_roles = default_render.roles_matching(&render_ep.id);
    if !conflicting_roles.is_empty() {
        return VbCableProbe::RefusedDefaultRender {
            render_input_name: render_ep.friendly_name.clone(),
            roles: conflicting_roles,
        };
    }

    VbCableProbe::Ready(VbCablePair {
        render_input_id: render_ep.id.clone(),
        render_input_name: render_ep.friendly_name.clone(),
        capture_output_id: capture_ep.id.clone(),
        capture_output_name: capture_ep.friendly_name.clone(),
    })
}

/// Locates the active ACX capture endpoint (`"RDX Microphone"`) among `eCapture` endpoints.
pub fn find_acx_capture_endpoint(capture_endpoints: &[EndpointInfo]) -> Option<&EndpointInfo> {
    capture_endpoints.iter().find(|ep| {
        !ep.id.is_empty()
            && (ep
                .friendly_name
                .eq_ignore_ascii_case(RDX_VIRTMIC_ENDPOINT_NAME)
                || ep
                    .friendly_name
                    .to_ascii_lowercase()
                    .contains(&RDX_VIRTMIC_ENDPOINT_NAME.to_ascii_lowercase()))
    })
}

/// Read-only availability classifier combining ACX device-interface presence (`CM_Get_Device_Interface_ListW`)
/// and optional user-installed VB-Cable detection.
pub fn classify_windows_availability(
    acx_interface_present: bool,
    vbcable: &VbCableProbe,
) -> VirtualMicAvailability {
    if acx_interface_present {
        return VirtualMicAvailability::Available {
            kind: VirtualMicKind::WindowsAcx,
            device_name: RDX_VIRTMIC_ENDPOINT_NAME.into(),
        };
    }
    match vbcable {
        VbCableProbe::Ready(pair) => VirtualMicAvailability::ThirdPartyAvailable {
            kind: VirtualMicKind::WindowsWasapiCable,
            device_name: pair.capture_output_name.clone(),
        },
        VbCableProbe::RefusedDefaultRender { .. } => VirtualMicAvailability::DriverUnusable {
            reason: "VB-Cable Input is currently set as the Windows default playback device",
        },
        VbCableProbe::Absent => VirtualMicAvailability::DriverMissing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(id: &str, name: &str) -> EndpointInfo {
        EndpointInfo {
            id: id.into(),
            friendly_name: name.into(),
        }
    }

    /// Protects VB-Cable pairing (both `CABLE Input` and `CABLE Output` required), default-render
    /// refusal across all three roles, and strict opt-in `ThirdPartyAvailable` vs primary ACX.
    #[test]
    fn vbcable_pairs_both_endpoints_refuses_default_render_and_never_shadows_acx() {
        let render = vec![
            ep("{0.0.0}.{speakers}", "Speakers (Realtek Audio)"),
            ep("{0.0.0}.{cable-in}", "CABLE Input (VB-Audio Virtual Cable)"),
        ];
        let capture = vec![
            ep("{0.0.1}.{real-mic}", "Microphone (USB Audio)"),
            ep(
                "{0.0.1}.{cable-out}",
                "CABLE Output (VB-Audio Virtual Cable)",
            ),
        ];
        let safe_defaults = DefaultRenderRoles {
            console: Some("{0.0.0}.{speakers}".into()),
            multimedia: Some("{0.0.0}.{speakers}".into()),
            comms: Some("{0.0.0}.{speakers}".into()),
        };

        // Valid pair when default render is speakers.
        let probed = probe_vbcable_endpoints(&render, &capture, &safe_defaults);
        assert_eq!(
            probed,
            VbCableProbe::Ready(VbCablePair {
                render_input_id: "{0.0.0}.{cable-in}".into(),
                render_input_name: "CABLE Input (VB-Audio Virtual Cable)".into(),
                capture_output_id: "{0.0.1}.{cable-out}".into(),
                capture_output_name: "CABLE Output (VB-Audio Virtual Cable)".into(),
            })
        );

        // Missing capture half -> Absent.
        assert_eq!(
            probe_vbcable_endpoints(&render, &capture[..1], &safe_defaults),
            VbCableProbe::Absent
        );
        // Missing render half -> Absent.
        assert_eq!(
            probe_vbcable_endpoints(&render[..1], &capture, &safe_defaults),
            VbCableProbe::Absent
        );

        // If CABLE Input is default render on ANY role (Console, Multimedia, or Communications),
        // injection MUST be refused.
        for (role, bad_defaults) in [
            (
                AudioRole::Console,
                DefaultRenderRoles {
                    console: Some("{0.0.0}.{cable-in}".into()),
                    ..safe_defaults.clone()
                },
            ),
            (
                AudioRole::Multimedia,
                DefaultRenderRoles {
                    multimedia: Some("{0.0.0}.{cable-in}".into()),
                    ..safe_defaults.clone()
                },
            ),
            (
                AudioRole::Communications,
                DefaultRenderRoles {
                    comms: Some("{0.0.0}.{cable-in}".into()),
                    ..safe_defaults.clone()
                },
            ),
        ] {
            let refused = probe_vbcable_endpoints(&render, &capture, &bad_defaults);
            assert_eq!(
                refused,
                VbCableProbe::RefusedDefaultRender {
                    render_input_name: "CABLE Input (VB-Audio Virtual Cable)".into(),
                    roles: vec![role],
                }
            );
            assert!(matches!(
                classify_windows_availability(false, &refused),
                VirtualMicAvailability::DriverUnusable { .. }
            ));
        }

        // ACX primary wins over VB-Cable; VB-Cable alone reports ThirdPartyAvailable (opt-in).
        assert_eq!(
            classify_windows_availability(true, &probed),
            VirtualMicAvailability::Available {
                kind: VirtualMicKind::WindowsAcx,
                device_name: RDX_VIRTMIC_ENDPOINT_NAME.into(),
            }
        );
        assert_eq!(
            classify_windows_availability(false, &probed),
            VirtualMicAvailability::ThirdPartyAvailable {
                kind: VirtualMicKind::WindowsWasapiCable,
                device_name: "CABLE Output (VB-Audio Virtual Cable)".into(),
            }
        );
        assert_eq!(
            classify_windows_availability(false, &VbCableProbe::Absent),
            VirtualMicAvailability::DriverMissing
        );
    }
}
