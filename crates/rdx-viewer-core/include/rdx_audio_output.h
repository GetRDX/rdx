/* The audio output interface between the RDX viewer core and a shell's output device.
 *
 * The core receives, buffers and decodes a session's sound; the shell owns the device. The
 * device's real-time callback pulls samples from the core with rdx_viewer_audio_render, and
 * samples cross no other boundary: they never pass through the core's facade. The shell
 * says where its output stands through the facade (ViewerSession::audio_output), and takes
 * the session's port with ViewerSession::audio_port, a number that is the session as the
 * functions below name it and holds a reference of its own. A guest session's sound is
 * pulled the same way, through GuestSession::audio_output and GuestSession::audio_port.
 *
 * Shutdown, in this order: stop the output unit, so that no render call is running or will
 * start; dispose of it; then rdx_viewer_session_release_audio_port gives the port back.
 *
 * A session that has no sound (it did not ask for it, or its host did not answer it) and a
 * port that names no session render silence. Two outputs that render one session at the
 * same moment are not supported: the second call is given silence. */
#ifndef RDX_AUDIO_OUTPUT_H_
#define RDX_AUDIO_OUTPUT_H_
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

/* A session of the viewer core, as its facade hands it out (as in rdx_frame_sink.h). */
typedef struct rdx_viewer_session rdx_viewer_session;

/* 48 kHz, two channels, interleaved 32-bit float: the format of every render. The shell or
   the OS converts it to the device's rate. */
enum { RDX_AUDIO_SAMPLE_RATE = 48000u, RDX_AUDIO_CHANNELS = 2u };

/* The viewer core's clock in microseconds (as in rdx_frame_sink.h). */
int64_t rdx_viewer_now_us(void);

/* Fills `frames` frames, frames * RDX_AUDIO_CHANNELS floats, of `out` and returns `frames`:
   it always fills all of them, with silence when it has nothing to play. `output_time_us`
   is when the first of them reaches the device, on rdx_viewer_now_us's clock. Called from
   the device's real-time callback: it takes no lock, allocates and frees nothing and never
   waits, and takes any number of frames. `session` is a port of ViewerSession::audio_port
   that is not released while the call runs. A NULL `out` fills nothing and returns 0. */
uint32_t rdx_viewer_audio_render(rdx_viewer_session *session, float *out, uint32_t frames,
    int64_t output_time_us);

/* Gives back a port of ViewerSession::audio_port, once: 0 when it was released, nonzero
   for a port that is unknown or was released already, which changes nothing. */
int32_t rdx_viewer_session_release_audio_port(rdx_viewer_session *session);

#ifdef __cplusplus
}
#endif
#endif
