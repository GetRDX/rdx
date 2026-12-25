#ifndef RDX_PERMISSION_DRAG_PANEL_H
#define RDX_PERMISSION_DRAG_PANEL_H
/* A small floating panel beside System Settings with the host's icon to drag into the Screen Recording or
   Accessibility list (permission_drag_rules.h decides where it stands). One at a time, on the main thread only:
   showing it for another service updates the one there is. Each takes an rdx_drag_service; RDX_DRAG_SERVICE_NONE
   does nothing. */
#include <stdbool.h>
#include <stdint.h>

/* Shows or updates the panel now, as when the guide has opened the service's pane. */
void rdx_permission_drag_panel_show(uint32_t service);
/* Shows it once System Settings next becomes the active app, as after Allow, which only raises the macOS prompt. */
void rdx_permission_drag_panel_arm(uint32_t service);
/* Whether this process has shown the panel for the service, which it does whenever it opens the service's pane. */
bool rdx_permission_drag_panel_has_offered(uint32_t service);
/* Closes the panel, or disarms it, once the permission it helps with works. */
void rdx_permission_drag_panel_refresh(void);
/* Closes and disarms it. */
void rdx_permission_drag_panel_close(void);
#endif
