#ifndef RDX_DIRECT_MEDIA_H_
#define RDX_DIRECT_MEDIA_H_
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

#define RDX_DM_ABI_VERSION 1u

typedef struct rdx_dm_viewer rdx_dm_viewer;

enum {
  RDX_DM_OK = 0,
  RDX_DM_INVALID_ARGUMENT = 1,
  RDX_DM_INVALID_STATE = 2,
  RDX_DM_BUFFER_TOO_SMALL = 3,
  RDX_DM_EMPTY = 4,
  RDX_DM_LIMIT = 5,
  RDX_DM_IO = 6,
  RDX_DM_INTERNAL = 7,
};

/* Create flags. */
enum {
  RDX_DM_WANT_INPUT_LANE = 1u,
  /* Harnesses only: accept loopback targets. A viewer never sets it. */
  RDX_DM_ALLOW_LOOPBACK = 2u,
};

enum { RDX_DM_FRAME_KEY = 1u, RDX_DM_FRAME_RECOVERY = 2u };

enum {
  RDX_DM_STATE_IDLE = 0, RDX_DM_STATE_OFFERED = 1, RDX_DM_STATE_VALIDATING = 2,
  RDX_DM_STATE_ACTIVE = 3, RDX_DM_STATE_PRESENTING = 4, RDX_DM_STATE_FAILED = 5,
  RDX_DM_STATE_STOPPED = 6,
};

/* Event kinds. CONTROL: at least one DM message waits in rdx_dm_viewer_take_control (detail 0); no further CONTROL
   event is raised until take_control has returned EMPTY. STATE: detail = state | reason << 8 (docs/direct.md §3.7).
   INPUT: detail = RDX_DM_INPUT_*. Producers coalesce, so a consumer's queue stays small. */
enum { RDX_DM_EVENT_CONTROL = 1u, RDX_DM_EVENT_STATE = 2u, RDX_DM_EVENT_INPUT = 3u };
/* FENCED: DM_HOST_STATE reported input_last_order; rdx_dm_viewer_take_unacked_input is now exact. */
enum { RDX_DM_INPUT_READY = 1u, RDX_DM_INPUT_FAILED = 2u, RDX_DM_INPUT_FENCED = 3u };

/* Development fault kinds for rdx_dm_viewer_set_fault. */
enum { RDX_DM_FAULT_NONE = 0u, RDX_DM_FAULT_DROP_ALL = 1u, RDX_DM_FAULT_DROP_RATIO = 2u, RDX_DM_FAULT_SIZE_CEILING = 3u };

typedef struct {
  uint32_t struct_size;            /* sizeof(rdx_dm_frame) */
  uint32_t frame_id;
  uint32_t flags;                  /* RDX_DM_FRAME_* */
  uint16_t layout_gen;
  uint16_t reserved;
  const uint8_t *data;             /* Annex-B access unit, valid only during the callback */
  size_t length;
  /* Host times on the viewer clock; valid when has_host_times != 0. */
  int32_t has_host_times;
  uint32_t clock_error_us;
  int64_t capture_us;
  int64_t encoded_us;
  int64_t sent_first_us;
  int64_t sent_last_us;
  /* Viewer clock (rdx_dm_now_us). */
  int64_t recv_first_us;
  int64_t recv_last_us;
  int64_t complete_us;
} rdx_dm_frame;

/* A struct tag, not a typedef: the function rdx_dm_viewer_stats has the same name, which C and C++ allow only for a
   tag. Callers write `struct rdx_dm_viewer_stats`. */
struct rdx_dm_viewer_stats {
  uint32_t struct_size;            /* set by the caller to sizeof(struct rdx_dm_viewer_stats) */
  uint32_t state;                  /* RDX_DM_STATE_* */
  uint32_t reason;                 /* §3.7 */
  uint32_t host_reason;            /* from DM_HOST_STATE stopped; 0 when none */
  uint32_t datagram_size;
  uint32_t srtt_us;
  uint32_t min_rtt_us;
  uint32_t rtt_gate_us;            /* 0 until the gate was evaluated */
  int64_t clock_offset_us;         /* host minus viewer; valid when clock_error_us != UINT32_MAX */
  uint32_t clock_error_us;
  uint32_t input_srtt_us;
  uint64_t packets_received;
  uint64_t packets_rejected;       /* failed header, replay or AEAD checks */
  uint64_t frames_complete;
  uint64_t frames_recovered;
  uint64_t loss_events;
  uint64_t frames_dropped_waiting;
  uint64_t recover_requests;
  uint64_t bytes_received;
  uint64_t send_errors;
  uint64_t input_items_sent;
  uint64_t input_retransmits;
  uint64_t input_acked;
  uint64_t input_lane_offs;
  int64_t fault_onset_us;          /* viewer clock; 0 until a fault started */
  int64_t terminal_us;             /* viewer clock when the attempt became FAILED or STOPPED; 0 before */
};

/* Runs on an internal thread, never inside an rdx_dm_* call and never after rdx_dm_viewer_destroy returns.
   Keep it short: copy what is needed and hand off. rdx_dm_viewer_destroy joins the threads that run callbacks,
   and an owner may call it on its main thread (the retired Electron addon did), so a callback must never block on that thread: no
   dispatch_sync or SendMessage to it and no lock it may hold; hand off asynchronously (docs/direct.md §13.5). */
typedef void (*rdx_dm_frame_callback)(void *context, const rdx_dm_frame *frame);
typedef void (*rdx_dm_event_callback)(void *context, uint32_t kind, uint32_t detail);

uint32_t rdx_dm_abi_version(void);
int64_t rdx_dm_now_us(void);

int32_t rdx_dm_viewer_create(uint32_t flags, rdx_dm_frame_callback on_frame, rdx_dm_event_callback on_event,
    void *context, rdx_dm_viewer **out_viewer);
/* Builds DM_OFFER toward the target (family 4 with 4 address bytes, or 6 with 16). ice_rtt_us is the selected ICE
   pair's round-trip time, 0 when unknown (§6.1). Once per viewer. */
int32_t rdx_dm_viewer_offer(rdx_dm_viewer *viewer, uint32_t family, const uint8_t *address, size_t address_length,
    uint32_t ice_rtt_us, uint8_t *out, size_t capacity, size_t *written);
/* A DM_ANSWER or DM_HOST_STATE exactly as received on rdx-control. INVALID_ARGUMENT unless it is an RDXI version 1
   message of kind 0x85 or 0x86 with 12-128 bytes; malformed DM content fails the attempt (invalid_answer), returning OK. */
int32_t rdx_dm_viewer_control(rdx_dm_viewer *viewer, const uint8_t *message, size_t length);
/* Takes the next outbound DM_STATE; EMPTY when none. */
int32_t rdx_dm_viewer_take_control(rdx_dm_viewer *viewer, uint8_t *out, size_t capacity, size_t *written);
/* After each successful decode; hidden != 0 when the renderer's layout hid the layer (§9.3). */
int32_t rdx_dm_viewer_decoded(rdx_dm_viewer *viewer, uint32_t frame_id, int64_t decoded_us, int32_t hidden);
/* From the presented handler; glass_us 0 when unknown (§11.6). */
int32_t rdx_dm_viewer_presented(rdx_dm_viewer *viewer, uint32_t frame_id, int64_t presented_us, int64_t glass_us);
int32_t rdx_dm_viewer_decode_failed(rdx_dm_viewer *viewer, uint32_t frame_id);
/* A decode job got no completion for DECODE_STALL: the attempt fails with decode_failure. */
int32_t rdx_dm_viewer_decode_stalled(rdx_dm_viewer *viewer);
/* Stream error seen by the addon (frame_num gap, missing parameter sets, backlog): resync at the next key frame.
   recover_reason is a RECOVER reason 2-5 (§5.12). */
int32_t rdx_dm_viewer_request_keyframe(rdx_dm_viewer *viewer, uint32_t frame_id, uint32_t recover_reason);
/* One RDXI input packet (30-38 bytes); its class follows from its message type (§5.13). LIMIT when the lane is not
   ready or its queue is full; INVALID_ARGUMENT when the packet fails RDXI framing. */
int32_t rdx_dm_viewer_send_input(rdx_dm_viewer *viewer, const uint8_t *packet, size_t length);
/* After INPUT FENCED: the next held input item the host did not forward (order > input_last_order), oldest first.
   EMPTY when none are left; INVALID_STATE before FENCED. */
int32_t rdx_dm_viewer_take_unacked_input(rdx_dm_viewer *viewer, uint32_t *order, uint8_t *out, size_t capacity,
    size_t *written);
int32_t rdx_dm_viewer_stats(rdx_dm_viewer *viewer, struct rdx_dm_viewer_stats *out);
/* Development fault injection: kind RDX_DM_FAULT_*, starting after_ms after the attempt entered PRESENTING. param is
   the percentage of received datagrams dropped (DROP_RATIO) or the largest datagram passed (SIZE_CEILING). */
int32_t rdx_dm_viewer_set_fault(rdx_dm_viewer *viewer, uint32_t kind, uint32_t after_ms, uint32_t param);
/* Orderly stop: CLOSE and DM_STATE stopped. Idempotent. */
int32_t rdx_dm_viewer_stop(rdx_dm_viewer *viewer, uint32_t reason);
/* Stops, joins threads, zeroizes keys, frees. Accepts NULL. No callback runs after it returns. */
void rdx_dm_viewer_destroy(rdx_dm_viewer *viewer);

#ifdef __cplusplus
}
#endif
#endif
