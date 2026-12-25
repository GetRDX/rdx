#ifndef RDX_PERMISSION_PANE_NAMES_H
#define RDX_PERMISSION_PANE_NAMES_H
/* What System Settings > Privacy & Security calls the pane for the Accessibility service, which lets RDX Host control
   the computer. macOS 27 renamed it; the service, tccutil's name and the settings URL did not change, so only the
   words a person reads use this. Every window of the host that names the permission takes its name from here. */
#import <Foundation/Foundation.h>

/* The pane's name on a macOS that has (isRenamed) or has not renamed it. */
static inline NSString *RDXControlPaneNameWhere(BOOL isRenamed) {
    return isRenamed ? @"Device Control and Data Access" : @"Accessibility";
}

/* The pane's name on the macOS this host runs on. */
static inline NSString *RDXControlPaneName(void) {
    if (@available(macOS 27.0, *)) return RDXControlPaneNameWhere(YES);
    return RDXControlPaneNameWhere(NO);
}

#endif
