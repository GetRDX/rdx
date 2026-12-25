//! include/rdx_direct_media.h against the Rust ABI (docs/direct.md §13.2): the header compiles as C and C++ with
//! warnings as errors, and its struct sizes, field offsets and constants equal the Rust side. Skipped, with a
//! note, where no C compiler is on PATH.

use std::collections::BTreeMap;
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::Command;

use rdx_direct_media::ffi::*;

macro_rules! fields {
    ($ty:ident: $($field:ident),+ $(,)?) => {
        vec![
            (format!("sizeof {}", stringify!($ty)), size_of::<$ty>()),
            $((format!("offsetof {}.{}", stringify!($ty), stringify!($field)), offset_of!($ty, $field)),)+
        ]
    };
}

fn rust_layout() -> Vec<(String, usize)> {
    let mut layout = fields!(rdx_dm_frame: struct_size, frame_id, flags, layout_gen, reserved, data, length,
        has_host_times, clock_error_us, capture_us, encoded_us, sent_first_us, sent_last_us, recv_first_us,
        recv_last_us, complete_us);
    layout.extend(fields!(rdx_dm_viewer_stats: struct_size, state, reason, host_reason, datagram_size, srtt_us,
        min_rtt_us, rtt_gate_us, clock_offset_us, clock_error_us, input_srtt_us, packets_received, packets_rejected,
        frames_complete, frames_recovered, loss_events, frames_dropped_waiting, recover_requests, bytes_received,
        send_errors, input_items_sent, input_retransmits, input_acked, input_lane_offs, fault_onset_us,
        terminal_us));
    layout
}

/// Constants as the Rust side defines them; the values the header must carry.
fn rust_constants() -> Vec<(&'static str, i64)> {
    use rdx_direct_media::viewer::{ALLOW_LOOPBACK, WANT_INPUT_LANE};
    vec![
        ("RDX_DM_ABI_VERSION", RDX_DM_ABI_VERSION.into()),
        ("RDX_DM_OK", RDX_DM_OK.into()),
        ("RDX_DM_INVALID_ARGUMENT", RDX_DM_INVALID_ARGUMENT.into()),
        ("RDX_DM_INVALID_STATE", RDX_DM_INVALID_STATE.into()),
        ("RDX_DM_BUFFER_TOO_SMALL", RDX_DM_BUFFER_TOO_SMALL.into()),
        ("RDX_DM_EMPTY", RDX_DM_EMPTY.into()),
        ("RDX_DM_LIMIT", RDX_DM_LIMIT.into()),
        ("RDX_DM_IO", RDX_DM_IO.into()),
        ("RDX_DM_INTERNAL", RDX_DM_INTERNAL.into()),
        ("RDX_DM_WANT_INPUT_LANE", WANT_INPUT_LANE.into()),
        ("RDX_DM_ALLOW_LOOPBACK", ALLOW_LOOPBACK.into()),
        ("RDX_DM_FRAME_KEY", RDX_DM_FRAME_KEY.into()),
        ("RDX_DM_FRAME_RECOVERY", RDX_DM_FRAME_RECOVERY.into()),
        ("RDX_DM_STATE_IDLE", 0),
        ("RDX_DM_STATE_OFFERED", 1),
        ("RDX_DM_STATE_VALIDATING", 2),
        ("RDX_DM_STATE_ACTIVE", 3),
        ("RDX_DM_STATE_PRESENTING", 4),
        ("RDX_DM_STATE_FAILED", 5),
        ("RDX_DM_STATE_STOPPED", 6),
        ("RDX_DM_EVENT_CONTROL", 1),
        ("RDX_DM_EVENT_STATE", 2),
        ("RDX_DM_EVENT_INPUT", 3),
        ("RDX_DM_INPUT_READY", 1),
        ("RDX_DM_INPUT_FAILED", 2),
        ("RDX_DM_INPUT_FENCED", 3),
        ("RDX_DM_FAULT_NONE", 0),
        ("RDX_DM_FAULT_DROP_ALL", 1),
        ("RDX_DM_FAULT_DROP_RATIO", 2),
        ("RDX_DM_FAULT_SIZE_CEILING", 3),
    ]
}

/// The stats type is a struct tag, because a function shares its name (§13.2).
fn c_type(rust_name: &str) -> String {
    match rust_name {
        "rdx_dm_viewer_stats" => "struct rdx_dm_viewer_stats".into(),
        other => other.into(),
    }
}

/// Prints every size, offset and constant; references no function, so it links without the library.
fn printer_program() -> String {
    let mut body = String::new();
    for (name, _) in rust_layout() {
        let expr = match name.split_once(' ') {
            Some(("sizeof", ty)) => format!("sizeof({})", c_type(ty)),
            Some(("offsetof", path)) => {
                let (ty, field) = path.split_once('.').expect("type.field");
                format!("offsetof({}, {field})", c_type(ty))
            }
            _ => unreachable!("layout names are sizeof or offsetof"),
        };
        body.push_str(&format!("  printf(\"{name}=%zu\\n\", (size_t){expr});\n"));
    }
    for (name, _) in rust_constants() {
        body.push_str(&format!(
            "  printf(\"{name}=%lld\\n\", (long long){name});\n"
        ));
    }
    format!(
        "#include <stddef.h>\n#include <stdio.h>\n#include \"rdx_direct_media.h\"\n\
         int main(void) {{\n{body}  return 0;\n}}\n"
    )
}

/// Takes the address of every prototype and assigns the callback types; compiled, not linked.
const PROTOTYPES: &str = r#"#include "rdx_direct_media.h"
static void on_frame(void *context, const rdx_dm_frame *frame) { (void)context; (void)frame; }
static void on_event(void *context, uint32_t kind, uint32_t detail) { (void)context; (void)kind; (void)detail; }
uint32_t (*abi_version)(void) = rdx_dm_abi_version;
int64_t (*now_us)(void) = rdx_dm_now_us;
int32_t (*create)(uint32_t, rdx_dm_frame_callback, rdx_dm_event_callback, void *, rdx_dm_viewer **) =
    rdx_dm_viewer_create;
int32_t (*offer)(rdx_dm_viewer *, uint32_t, const uint8_t *, size_t, uint32_t, uint8_t *, size_t, size_t *) =
    rdx_dm_viewer_offer;
int32_t (*control)(rdx_dm_viewer *, const uint8_t *, size_t) = rdx_dm_viewer_control;
int32_t (*take_control)(rdx_dm_viewer *, uint8_t *, size_t, size_t *) = rdx_dm_viewer_take_control;
int32_t (*decoded)(rdx_dm_viewer *, uint32_t, int64_t, int32_t) = rdx_dm_viewer_decoded;
int32_t (*presented)(rdx_dm_viewer *, uint32_t, int64_t, int64_t) = rdx_dm_viewer_presented;
int32_t (*decode_failed)(rdx_dm_viewer *, uint32_t) = rdx_dm_viewer_decode_failed;
int32_t (*decode_stalled)(rdx_dm_viewer *) = rdx_dm_viewer_decode_stalled;
int32_t (*request_keyframe)(rdx_dm_viewer *, uint32_t, uint32_t) = rdx_dm_viewer_request_keyframe;
int32_t (*send_input)(rdx_dm_viewer *, const uint8_t *, size_t) = rdx_dm_viewer_send_input;
int32_t (*take_unacked)(rdx_dm_viewer *, uint32_t *, uint8_t *, size_t, size_t *) =
    rdx_dm_viewer_take_unacked_input;
int32_t (*stats)(rdx_dm_viewer *, struct rdx_dm_viewer_stats *) = rdx_dm_viewer_stats;
int32_t (*set_fault)(rdx_dm_viewer *, uint32_t, uint32_t, uint32_t) = rdx_dm_viewer_set_fault;
int32_t (*stop)(rdx_dm_viewer *, uint32_t) = rdx_dm_viewer_stop;
void (*destroy)(rdx_dm_viewer *) = rdx_dm_viewer_destroy;
rdx_dm_frame_callback frame_callback = on_frame;
rdx_dm_event_callback event_callback = on_event;
"#;

fn compiler() -> Option<String> {
    let candidates = [
        std::env::var("CC").ok(),
        Some("cc".into()),
        Some("clang".into()),
        Some("gcc".into()),
    ];
    candidates.into_iter().flatten().find(|cc| {
        Command::new(cc)
            .arg("--version")
            .output()
            .is_ok_and(|out| out.status.success())
    })
}

fn scratch() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rdx-dm-header-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// Compiles `source` as C11 or C++17 with warnings as errors; `object_only` stops before linking.
fn compile(cc: &str, source: &Path, output: &Path, cplusplus: bool, object_only: bool) {
    let include = Path::new(env!("CARGO_MANIFEST_DIR")).join("include");
    let mut command = Command::new(cc);
    let language = if cplusplus {
        ["-x", "c++", "-std=c++17"]
    } else {
        ["-x", "c", "-std=c11"]
    };
    command
        .args(language)
        .args(["-Wall", "-Wextra", "-Werror", "-pedantic"])
        .arg("-I")
        .arg(&include)
        .arg(source);
    if object_only {
        command.arg("-c");
    }
    let result = command
        .arg("-o")
        .arg(output)
        .output()
        .expect("run the C compiler");
    assert!(
        result.status.success(),
        "{} compile of {} failed:\n{}",
        if cplusplus { "C++" } else { "C" },
        source.display(),
        String::from_utf8_lossy(&result.stderr)
    );
}

fn parse(output: &str) -> BTreeMap<String, i64> {
    output
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(name, value)| (name.to_string(), value.parse().expect("integer")))
        .collect()
}

#[test]
fn header_layout_and_constants_match_the_rust_abi() {
    let Some(cc) = compiler() else {
        eprintln!("header test skipped: no C compiler on PATH");
        return;
    };
    let dir = scratch();
    let prototypes = dir.join("prototypes.c");
    std::fs::write(&prototypes, PROTOTYPES).expect("write the prototype check");
    compile(&cc, &prototypes, &dir.join("prototypes-c.o"), false, true);
    compile(&cc, &prototypes, &dir.join("prototypes-cpp.o"), true, true);

    let printer = dir.join("printer.c");
    std::fs::write(&printer, printer_program()).expect("write the printer");
    let executable = dir.join("printer");
    compile(&cc, &printer, &executable, false, false);
    let run = Command::new(&executable).output().expect("run the printer");
    assert!(run.status.success());
    let from_c = parse(&String::from_utf8_lossy(&run.stdout));

    let expected = rust_layout()
        .into_iter()
        .map(|(name, value)| (name, value as i64))
        .chain(
            rust_constants()
                .into_iter()
                .map(|(name, value)| (name.to_string(), value)),
        );
    let mut compared = 0;
    for (name, value) in expected {
        assert_eq!(from_c.get(&name), Some(&value), "{name}: C vs Rust");
        compared += 1;
    }
    assert_eq!(compared, from_c.len(), "every printed value was compared");
    std::fs::remove_dir_all(&dir).ok();
}

/// The shipped header is the specification's code block, byte for byte (docs/direct.md §13.2).
#[test]
fn header_is_the_specification_block() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let spec = std::fs::read_to_string(root.join("../../docs/direct.md")).expect("docs/direct.md");
    let start = spec
        .find("#ifndef RDX_DIRECT_MEDIA_H_")
        .expect("header block in the spec");
    let end = start + spec[start..].find("\n```").expect("end of the block");
    let header = std::fs::read_to_string(root.join("include/rdx_direct_media.h")).expect("header");
    assert_eq!(header.trim_end(), spec[start..end].trim_end());
}
