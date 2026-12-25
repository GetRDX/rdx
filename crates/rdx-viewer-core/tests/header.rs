//! include/rdx_frame_sink.h, include/rdx_audio_output.h, and include/rdx_audio_input.h against
//! the Rust side of the frame and audio interfaces: the headers compile as C and C++ with
//! warnings as errors, alone and together, a presenter, audio output, and audio input written
//! against them fit their types, and their struct sizes, field offsets and constants equal the
//! mirrors in `frame_sink`, `audio_port`, and `mic_port`. Skipped, with a note, where no C
//! compiler is on PATH.

use rdx_viewer_core::audio_port::{RDX_AUDIO_CHANNELS, RDX_AUDIO_SAMPLE_RATE};
use rdx_viewer_core::frame_sink::*;
use rdx_viewer_core::mic_port::{RDX_AUDIO_INPUT_CHANNELS, RDX_AUDIO_INPUT_SAMPLE_RATE};
use std::collections::BTreeMap;
use std::mem::{offset_of, size_of};
use std::path::{Path, PathBuf};
use std::process::Command;

macro_rules! fields {
    ($c:literal = $ty:ident: $($field:ident),+ $(,)?) => {
        vec![
            (format!("sizeof {}", $c), size_of::<$ty>()),
            $((format!("offsetof {}.{}", $c, stringify!($field)), offset_of!($ty, $field)),)+
        ]
    };
}

fn rust_layout() -> Vec<(String, usize)> {
    let mut layout = fields!("rdx_frame" = RdxFrame: struct_size, frame_id, flags, layout_gen,
        codec, data, length, has_host_times, clock_error_us, capture_us, encoded_us,
        sent_first_us, sent_last_us, recv_first_us, recv_last_us, complete_us);
    layout.extend(
        fields!("rdx_frame_reports" = RdxFrameReports: struct_size, context, decoded,
        presented, decode_failed, decode_stalled, request_keyframe, display_refresh_hz),
    );
    layout.extend(
        fields!("rdx_frame_sink" = RdxFrameSink: struct_size, sink, frame, sample,
        attached, attempt_began, attempt_presenting, attempt_ended, set_filter, decoders),
    );
    layout
}

fn rust_constants() -> Vec<(&'static str, i64)> {
    vec![
        (
            "RDX_FRAME_SINK_ABI_VERSION",
            RDX_FRAME_SINK_ABI_VERSION.into(),
        ),
        ("RDX_FRAME_KEY", RDX_FRAME_KEY.into()),
        ("RDX_FRAME_RECOVERY", RDX_FRAME_RECOVERY.into()),
        ("RDX_FRAME_FILTER_AUTO", RDX_FRAME_FILTER_AUTO.into()),
        (
            "RDX_FRAME_FILTER_BILINEAR",
            RDX_FRAME_FILTER_BILINEAR.into(),
        ),
        ("RDX_FRAME_FILTER_SHARP", RDX_FRAME_FILTER_SHARP.into()),
        ("RDX_FRAME_CODEC_H264", RDX_FRAME_CODEC_H264.into()),
        ("RDX_FRAME_CODEC_HEVC", RDX_FRAME_CODEC_HEVC.into()),
        ("RDX_FRAME_CODEC_AV1", RDX_FRAME_CODEC_AV1.into()),
        ("RDX_FRAME_CODEC_HEVC_444", RDX_FRAME_CODEC_HEVC_444.into()),
        ("RDX_AUDIO_SAMPLE_RATE", RDX_AUDIO_SAMPLE_RATE.into()),
        ("RDX_AUDIO_CHANNELS", RDX_AUDIO_CHANNELS.into()),
        (
            "RDX_AUDIO_INPUT_SAMPLE_RATE",
            RDX_AUDIO_INPUT_SAMPLE_RATE.into(),
        ),
        ("RDX_AUDIO_INPUT_CHANNELS", RDX_AUDIO_INPUT_CHANNELS.into()),
    ]
}

/// Prints every size, offset and constant; references no function, so it links without
/// the library.
fn printer_program() -> String {
    let mut body = String::new();
    for (name, _) in rust_layout() {
        let expr = match name.split_once(' ') {
            Some(("sizeof", ty)) => format!("sizeof({ty})"),
            Some(("offsetof", path)) => {
                let (ty, field) = path.split_once('.').expect("type.field");
                format!("offsetof({ty}, {field})")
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
        "#include <stddef.h>\n#include <stdio.h>\n#include \"rdx_frame_sink.h\"\n\
         #include \"rdx_audio_output.h\"\n#include \"rdx_audio_input.h\"\n\
         int main(void) {{\n{body}  return 0;\n}}\n"
    )
}

/// A presenter as a shell writes one: every function of a sink and every prototype, with
/// the types the header gives them. Compiled, not linked.
const PRESENTER: &str = r#"#include "rdx_frame_sink.h"
static void on_frame(void *sink, const rdx_frame *frame) { (void)sink; (void)frame; }
static int32_t on_sample(void *sink, uint32_t frame_id, double x0, double y0, double x1, double y1,
    double *luma) {
  (void)sink; (void)frame_id; (void)x0; (void)y0; (void)x1; (void)y1; (void)luma;
  return 1;
}
static void on_attached(void *sink, const rdx_frame_reports *reports) {
  reports->decoded(reports->context, 1, rdx_viewer_now_us(), 0, 1280, 800);
  reports->presented(reports->context, 1, rdx_viewer_now_us(), 0);
  reports->decode_failed(reports->context, 2);
  reports->decode_stalled(reports->context);
  reports->request_keyframe(reports->context, 2, 5);
  reports->display_refresh_hz(reports->context, 120);
  (void)sink;
}
static void on_began(void *sink, uint32_t attempt_id) { (void)sink; (void)attempt_id; }
static void on_presenting(void *sink, uint32_t attempt_id) { (void)sink; (void)attempt_id; }
static void on_ended(void *sink, uint32_t attempt_id, uint32_t reason) {
  (void)sink; (void)attempt_id; (void)reason;
}
static void on_filter(void *sink, uint32_t filter) { (void)sink; (void)filter; }
int32_t attach(rdx_viewer_session *session) {
  rdx_frame_sink sink;
  sink.struct_size = (uint32_t)sizeof sink;
  sink.sink = 0;
  sink.frame = on_frame;
  sink.sample = on_sample;
  sink.attached = on_attached;
  sink.attempt_began = on_began;
  sink.attempt_presenting = on_presenting;
  sink.attempt_ended = on_ended;
  sink.set_filter = on_filter;
  sink.decoders = RDX_FRAME_CODEC_BIT(RDX_FRAME_CODEC_HEVC);
  return rdx_viewer_session_attach_frame_sink(session, &sink);
}
void detach(rdx_viewer_session *session) { rdx_viewer_session_detach_frame_sink(session); }
int32_t release(rdx_viewer_session *session) {
  return rdx_viewer_session_release_presenter_port(session);
}
"#;

/// The audio header alone, as a shell with no presenter includes it: it must not lean on the
/// frame interface's header for its types. Compiled, not linked.
const AUDIO_ALONE: &str = r#"#include "rdx_audio_output.h"
uint32_t render_alone(rdx_viewer_session *session, float *out, uint32_t frames) {
  return rdx_viewer_audio_render(session, out, frames, rdx_viewer_now_us());
}
"#;

/// An output device's callback and shutdown as a shell writes them, with the header included
/// beside the frame interface's, as a shell that has both includes it. Compiled, not linked.
const AUDIO_OUTPUT: &str = r#"#include "rdx_frame_sink.h"
#include "rdx_audio_output.h"
uint32_t render(rdx_viewer_session *session, float *out, uint32_t frames) {
  int64_t played_at = rdx_viewer_now_us();
  return rdx_viewer_audio_render(session, out, frames, played_at);
}
int32_t release(rdx_viewer_session *session) {
  uint32_t samples_per_second = RDX_AUDIO_SAMPLE_RATE * RDX_AUDIO_CHANNELS;
  (void)samples_per_second;
  return rdx_viewer_session_release_audio_port(session);
}
"#;

/// The audio input header alone, as a capture-only translation unit includes it. Compiled, not
/// linked.
const AUDIO_INPUT_ALONE: &str = r#"#include "rdx_audio_input.h"
uint32_t capture_alone(rdx_viewer_session *session, const float *pcm, uint32_t frames) {
  return rdx_viewer_audio_capture(session, pcm, frames, rdx_viewer_now_us());
}
float level_alone(rdx_viewer_session *session) {
  return rdx_viewer_audio_input_level(session);
}
"#;

/// Capture callback and shutdown with all three viewer C headers included together. Compiled,
/// not linked.
const AUDIO_INPUT_COMBINED: &str = r#"#include "rdx_frame_sink.h"
#include "rdx_audio_output.h"
#include "rdx_audio_input.h"
uint32_t capture_combined(rdx_viewer_session *session, const float *pcm, uint32_t frames) {
  uint32_t rate = RDX_AUDIO_INPUT_SAMPLE_RATE * RDX_AUDIO_INPUT_CHANNELS;
  (void)rate;
  return rdx_viewer_audio_capture(session, pcm, frames, rdx_viewer_now_us());
}
int32_t release_input(rdx_viewer_session *session) {
  (void)rdx_viewer_audio_input_level(session);
  return rdx_viewer_session_release_audio_input_port(session);
}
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
    let dir = std::env::temp_dir().join(format!("rdx-frame-sink-header-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch directory");
    dir
}

/// Compiles `source` as C11 or C++17 with warnings as errors; `object_only` stops before
/// linking.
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
fn the_header_matches_the_rust_side_of_the_frame_interface() {
    let Some(cc) = compiler() else {
        eprintln!("header test skipped: no C compiler on PATH");
        return;
    };
    let dir = scratch();
    for (name, source) in [
        ("presenter", PRESENTER),
        ("audio-output", AUDIO_OUTPUT),
        ("audio-alone", AUDIO_ALONE),
        ("audio-input-alone", AUDIO_INPUT_ALONE),
        ("audio-input-combined", AUDIO_INPUT_COMBINED),
    ] {
        let path = dir.join(format!("{name}.c"));
        std::fs::write(&path, source).expect("write the source");
        compile(&cc, &path, &dir.join(format!("{name}-c.o")), false, true);
        compile(&cc, &path, &dir.join(format!("{name}-cpp.o")), true, true);
    }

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
