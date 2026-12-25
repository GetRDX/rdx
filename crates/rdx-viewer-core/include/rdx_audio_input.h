/* The audio input interface between the RDX viewer core and a shell's capture device.
 *
 * The shell owns the microphone capture device (iOS VoiceProcessingIO, macOS VoiceProcessingIO,
 * Windows WASAPI, Linux PipeWire/PulseAudio); the core buffers, optionally runs software echo
 * cancellation on its encoder thread, encodes mono Opus, and sends packets to the host. The
 * capture device's real-time callback pushes 48 kHz mono float samples with
 * rdx_viewer_audio_capture, and samples cross no other boundary: they never pass through the
 * core's facade or logs.
 *
 * Take a port with ViewerSession::mic_port_handle (or GuestSession::mic_port_handle), a number
 * that names the session to the functions below and holds a reference of its own.
 *
 * Shutdown, in this order: stop the capture unit so that no capture call is running or will
 * start; dispose of it; then rdx_viewer_session_release_audio_input_port gives the port back.
 *
 * A port that names no session, a NULL `pcm` pointer, or 0 frames pushes nothing and returns 0. */
#ifndef RDX_AUDIO_INPUT_H_
#define RDX_AUDIO_INPUT_H_
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

/* A session of the viewer core, as its facade hands it out (as in rdx_frame_sink.h). */
typedef struct rdx_viewer_session rdx_viewer_session;

/* 48 kHz, one channel (mono), 32-bit float in [-1.0, 1.0]: the format of every capture push. */
enum { RDX_AUDIO_INPUT_SAMPLE_RATE = 48000u, RDX_AUDIO_INPUT_CHANNELS = 1u };

/* The viewer core's clock in microseconds (as in rdx_frame_sink.h). */
int64_t rdx_viewer_now_us(void);

/* Pushes `frames` mono float samples (`frames * RDX_AUDIO_INPUT_CHANNELS` floats) from `pcm`
   into the session's bounded lock-free capture ring and updates its atomic input meter level,
   returning the number of frames accepted. `capture_time_us` is when the first sample was
   captured on rdx_viewer_now_us's clock (or 0 if unavailable). Called from the device's
   real-time callback: it takes no lock, allocates and frees nothing, makes no syscalls, and
   never waits. `session` is a port of ViewerSession::mic_port_handle (or
   GuestSession::mic_port_handle) that is not released while the call runs. */
uint32_t rdx_viewer_audio_capture(rdx_viewer_session *session, const float *pcm, uint32_t frames,
    int64_t capture_time_us);

/* Smoothed input meter level in [0.0, 1.0] for UI meters (non-RT; synchronized against port
   release so it may be polled safely from UI threads). Returns 0.0f for an unknown or released
   port. */
float rdx_viewer_audio_input_level(rdx_viewer_session *session);

/* Gives back a port of ViewerSession::mic_port_handle (or GuestSession::mic_port_handle),
   once: 0 when it was released, nonzero for a port that is unknown or was released already,
   which changes nothing. */
int32_t rdx_viewer_session_release_audio_input_port(rdx_viewer_session *session);

#ifdef __cplusplus
}
#endif
#endif
