#ifndef RDX_CLIPBOARD_WORKER_H
#define RDX_CLIPBOARD_WORKER_H
#include <stddef.h>
#include <stdint.h>
uint64_t rdx_clipboard_now_ns(void);
int64_t rdx_clipboard_change_count(void);
int rdx_clipboard_operation(int operation, uint64_t deadline, const uint8_t *input,
                            size_t input_length, uint8_t *output, size_t capacity,
                            size_t *output_length);
void *rdx_clipboard_setup_start(void);
int32_t rdx_clipboard_setup_poll(void *worker);
void rdx_clipboard_setup_cancel(void *worker);
#endif
