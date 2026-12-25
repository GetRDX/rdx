// The network path as Network.framework reports it, for `PlatformServices::network_path`.
//
// A monitor keeps the newest path in an atomic word, written on the monitor's own serial
// queue, so a reader never waits for the framework. Network.framework needs neither a run
// loop nor a window session: a process under SSH gets its first update within a
// millisecond. Built with -fblocks (the update handler is a block); see build.rs.
//
// The struct and the three functions are declared again in services/macos.rs: keep the
// two in step.

#include <Network/Network.h>
#include <dispatch/dispatch.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdlib.h>

enum {
    PATH_UPDATED = 1u << 0,
    PATH_SATISFIED = 1u << 1,
    PATH_WIRED = 1u << 2,
    PATH_WIFI = 1u << 3,
    PATH_CELLULAR = 1u << 4,
    PATH_OTHER = 1u << 5,
    PATH_EXPENSIVE = 1u << 6,
    PATH_CONSTRAINED = 1u << 7,
};

typedef struct {
    uint8_t updated;
    uint8_t satisfied;
    uint8_t wired;
    uint8_t wifi;
    uint8_t cellular;
    uint8_t other;
    uint8_t expensive;
    uint8_t constrained;
} rdx_path_reading;

// The Rust side reads this struct as eight bytes (services/macos.rs).
_Static_assert(sizeof(rdx_path_reading) == 8, "rdx_path_reading is eight bytes");

typedef struct rdx_path_monitor {
    nw_path_monitor_t monitor;
    _Atomic uint32_t bits;
} rdx_path_monitor;

static uint32_t bits_of(nw_path_t path) {
    uint32_t bits = PATH_UPDATED;
    if (nw_path_get_status(path) == nw_path_status_satisfied) bits |= PATH_SATISFIED;
    if (nw_path_uses_interface_type(path, nw_interface_type_wired)) bits |= PATH_WIRED;
    if (nw_path_uses_interface_type(path, nw_interface_type_wifi)) bits |= PATH_WIFI;
    if (nw_path_uses_interface_type(path, nw_interface_type_cellular)) bits |= PATH_CELLULAR;
    if (nw_path_uses_interface_type(path, nw_interface_type_other)) bits |= PATH_OTHER;
    if (nw_path_is_expensive(path)) bits |= PATH_EXPENSIVE;
    if (nw_path_is_constrained(path)) bits |= PATH_CONSTRAINED;
    return bits;
}

// Starts a monitor and returns at once; NULL when it could not be made. The first update
// arrives on the monitor's queue; until then a reading has `updated` zero.
rdx_path_monitor *rdx_path_monitor_start(void) {
    rdx_path_monitor *self = calloc(1, sizeof *self);
    if (self == NULL) return NULL;
    self->monitor = nw_path_monitor_create();
    dispatch_queue_t queue = dispatch_queue_create("rdx.network-path", DISPATCH_QUEUE_SERIAL);
    if (self->monitor == NULL || queue == NULL) {
        if (self->monitor != NULL) nw_release(self->monitor);
        if (queue != NULL) dispatch_release(queue);
        free(self);
        return NULL;
    }
    // The monitor holds the queue from here on.
    nw_path_monitor_set_queue(self->monitor, queue);
    dispatch_release(queue);
    nw_path_monitor_set_update_handler(self->monitor, ^(nw_path_t path) {
        atomic_store_explicit(&self->bits, bits_of(path), memory_order_release);
    });
    // The cancel handler runs after the last update handler, so nothing reads `self` after
    // it: this is where it is freed.
    nw_path_monitor_set_cancel_handler(self->monitor, ^{
        free(self);
    });
    nw_path_monitor_start(self->monitor);
    return self;
}

void rdx_path_monitor_read(const rdx_path_monitor *self, rdx_path_reading *reading) {
    uint32_t bits = self == NULL ? 0 : atomic_load_explicit(&self->bits, memory_order_acquire);
    reading->updated = (bits & PATH_UPDATED) != 0;
    reading->satisfied = (bits & PATH_SATISFIED) != 0;
    reading->wired = (bits & PATH_WIRED) != 0;
    reading->wifi = (bits & PATH_WIFI) != 0;
    reading->cellular = (bits & PATH_CELLULAR) != 0;
    reading->other = (bits & PATH_OTHER) != 0;
    reading->expensive = (bits & PATH_EXPENSIVE) != 0;
    reading->constrained = (bits & PATH_CONSTRAINED) != 0;
}

// Ends the monitor. `self` is not valid after this call, and the handlers that are still
// queued finish first.
void rdx_path_monitor_stop(rdx_path_monitor *self) {
    if (self == NULL) return;
    nw_path_monitor_t monitor = self->monitor;
    nw_path_monitor_cancel(monitor);
    nw_release(monitor);
}
