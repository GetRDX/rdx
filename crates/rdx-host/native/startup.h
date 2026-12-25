#ifndef RDX_STARTUP_H
#define RDX_STARTUP_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    RDX_STARTUP_NOT_REGISTERED = 0,
    RDX_STARTUP_ENABLED = 1,
    RDX_STARTUP_REQUIRES_APPROVAL = 2,
    RDX_STARTUP_NOT_FOUND = 3,
    RDX_STARTUP_UNAVAILABLE = 4,
};

enum {
    RDX_STARTUP_ERROR_NONE = 0,
    RDX_STARTUP_ERROR_INVALID_ARGUMENT = 1,
    RDX_STARTUP_ERROR_INVALID_BUNDLE = 2,
    RDX_STARTUP_ERROR_WRONG_THREAD = 3,
    RDX_STARTUP_ERROR_SERVICE_MANAGEMENT = 4,
    RDX_STARTUP_ERROR_TIMEOUT = 5,
    RDX_STARTUP_ERROR_SYSTEM = 6,
};

typedef struct {
    int32_t status;
    int32_t error_category;
    int64_t error_code;
} rdx_startup_service_result;

typedef struct {
    uint64_t boot_seconds;
    uint32_t boot_microseconds;
    uint32_t audit_session;
} rdx_gui_session_key;

int32_t rdx_startup_status(rdx_startup_service_result *result);
int32_t rdx_startup_register(rdx_startup_service_result *result);
int32_t rdx_startup_unregister(rdx_startup_service_result *result);
int32_t rdx_startup_gui_session_key(rdx_gui_session_key *key);

#ifdef __cplusplus
}
#endif

#endif
