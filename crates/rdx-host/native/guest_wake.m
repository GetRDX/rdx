#import "input_wake.h"

/* The main-run-loop source that hands a guest's begin, pointers and end to the main thread
   as soon as the guest's desktop thread posts them (guest_mac.rs). It is the input wake's
   source: it runs in the timer's modes and in modal panels. */

/* Main thread. A +1 source whose perform calls perform(info), or NULL. */
void *rdx_guest_wake_create(void *info, void (*perform)(void *)) {
    if (![NSThread isMainThread] || !info || !perform) return NULL;
    return (void *)rdx_input_wake_create(info, perform);
}

/* Any thread, through a handle of its own (rdx_guest_wake_retain). A no-op once invalidated. */
void rdx_guest_wake_signal(void *wake) {
    if (wake) rdx_input_wake_signal((CFRunLoopSourceRef)wake);
}

/* Any thread: another +1 handle of the same source. */
void *rdx_guest_wake_retain(void *wake) {
    return wake ? (void *)CFRetain(wake) : NULL;
}

/* Main thread, before info is freed. Signals after this do nothing. */
void rdx_guest_wake_invalidate(void *wake) {
    if (wake) rdx_input_wake_invalidate((CFRunLoopSourceRef)wake);
}

/* Any thread: lets one handle go. */
void rdx_guest_wake_release(void *wake) {
    if (wake) CFRelease(wake);
}
