#ifndef RDX_DIRECT_ENCODER_PRIVATE_H
#define RDX_DIRECT_ENCODER_PRIVATE_H
#include "direct_encoder.h"
#ifdef __cplusplus
extern "C" {
#endif
/* The development host user default RDXDirectMediaLowLatencyRC (boolean): 1 on, 0 off, -1 when absent.
   Any thread. */
int32_t rdx_direct_encoder_low_latency_rc_preference(void);
/* The development host user default RDXDirectEncoderCompanion: 1 for the string "1", -1 when absent, 0 for "0"
   and for every other value. Any thread. */
int32_t rdx_direct_encoder_companion_preference(void);
/* The development host user default RDXDirectEncoderCAVLC: 1 for the string "1", 0 for the string "0", -1 when absent
   and for every other value. Any thread. */
int32_t rdx_direct_encoder_cavlc_preference(void);
#if !RDX_RELEASE_HOST
/* Tests only: while hold is nonzero, finished VideoToolbox outputs wait instead of completing, so the frame stays in
   flight; clearing it completes them in order. Holding past the stall watchdog makes it fire. */
uint32_t rdx_direct_encoder_test_hold_outputs(rdx_direct_encoder *encoder, int32_t hold);
/* Tests only: makes this encoder's VideoToolbox presentation clock advance at its applied frame rate. */
uint32_t rdx_direct_encoder_test_use_nominal_pts(rdx_direct_encoder *encoder);
#endif
#ifdef __cplusplus
}
#endif
#endif
