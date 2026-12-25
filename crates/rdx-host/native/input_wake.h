#ifndef RDX_INPUT_WAKE_H
#define RDX_INPUT_WAKE_H
#import <AppKit/AppKit.h>

/* A main-run-loop source that applies remote input as soon as the media thread queues it,
   instead of on the next 20 ms timer tick. It runs in the timer's modes, so input keeps
   flowing while a modal panel runs. perform runs on the main thread with info.
   Signal from any thread; signals before perform runs coalesce into one call.
   Invalidate on the main thread before info is freed. A signal through a handle retained
   past invalidation is a no-op. Returns a +1 source, or NULL. */
static inline CFRunLoopSourceRef rdx_input_wake_create(void *info, void (*perform)(void *)) {
    CFRunLoopSourceContext context = {0};
    context.info = info;
    context.perform = perform;
    CFRunLoopSourceRef source = CFRunLoopSourceCreate(kCFAllocatorDefault, 0, &context);
    if (!source) return NULL;
    CFRunLoopRef main = CFRunLoopGetMain();
    CFRunLoopAddSource(main, source, kCFRunLoopCommonModes);
    CFRunLoopAddSource(main, source, (__bridge CFStringRef)NSModalPanelRunLoopMode);
    return source;
}

static inline void rdx_input_wake_signal(CFRunLoopSourceRef source) {
    CFRunLoopSourceSignal(source);
    CFRunLoopWakeUp(CFRunLoopGetMain());
}

static inline void rdx_input_wake_invalidate(CFRunLoopSourceRef source) {
    CFRunLoopSourceInvalidate(source);
}
#endif
