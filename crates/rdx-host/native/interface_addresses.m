/* The host's own interface addresses with the class of each, for the address list of a session without a
   WebRTC peer (the standalone Direct session design, "Media path without ICE"). The class rule is the media
   library's network monitor's, shared through rdx_interface_class.h; that monitor is built on libwebrtc types
   and exports nothing, so the host enumerates the interfaces itself. */
#import <SystemConfiguration/SystemConfiguration.h>
#include <ifaddrs.h>
#include <net/if.h>
#include <netinet/in.h>
#include <string.h>

#include "rdx_interface_class.h"
#include "interface_addresses.h"

/* What SystemConfiguration says the hardware port of the interface named `name` is. An interface it does not
   list, a tunnel among them, is RDX_HARDWARE_PORT_OTHER. */
static uint8_t rdx_hardware_port(CFArrayRef interfaces, const char *name) {
    if (!interfaces) return RDX_HARDWARE_PORT_OTHER;
    CFStringRef wanted = CFStringCreateWithCString(kCFAllocatorDefault, name, kCFStringEncodingUTF8);
    if (!wanted) return RDX_HARDWARE_PORT_OTHER;
    uint8_t port = RDX_HARDWARE_PORT_OTHER;
    for (CFIndex index = 0; index < CFArrayGetCount(interfaces); index++) {
        SCNetworkInterfaceRef interface = (SCNetworkInterfaceRef)CFArrayGetValueAtIndex(interfaces, index);
        CFStringRef bsd = SCNetworkInterfaceGetBSDName(interface);
        if (!bsd || !CFEqual(bsd, wanted)) continue;
        CFStringRef type = SCNetworkInterfaceGetInterfaceType(interface);
        if (type && CFEqual(type, kSCNetworkInterfaceTypeEthernet)) port = RDX_HARDWARE_PORT_ETHERNET;
        else if (type && CFEqual(type, kSCNetworkInterfaceTypeIEEE80211)) port = RDX_HARDWARE_PORT_IEEE80211;
        break;
    }
    CFRelease(wanted);
    return port;
}

/* Copies the address of `entry` into `out`; NO for a family that is neither IPv4 nor IPv6. */
static BOOL rdx_copy_address(const struct ifaddrs *entry, rdx_host_interface_address *out) {
    memset(out, 0, sizeof(*out));
    if (entry->ifa_addr->sa_family == AF_INET) {
        const struct sockaddr_in *v4 = (const struct sockaddr_in *)(const void *)entry->ifa_addr;
        out->family = 4;
        memcpy(out->address, &v4->sin_addr, 4);
        return YES;
    }
    if (entry->ifa_addr->sa_family == AF_INET6) {
        const struct sockaddr_in6 *v6 = (const struct sockaddr_in6 *)(const void *)entry->ifa_addr;
        out->family = 6;
        memcpy(out->address, &v6->sin6_addr, 16);
        return YES;
    }
    return NO;
}

int32_t rdx_host_interface_addresses(rdx_host_interface_address *out, size_t capacity) {
    if (!out) return -1;
    struct ifaddrs *first = NULL;
    if (getifaddrs(&first) != 0) return -1;
    CFArrayRef interfaces = SCNetworkInterfaceCopyAll();
    int32_t count = 0;
    for (const struct ifaddrs *entry = first; entry && (size_t)count < capacity; entry = entry->ifa_next) {
        const unsigned int wanted = IFF_UP | IFF_RUNNING;
        if (!entry->ifa_addr || !entry->ifa_name) continue;
        if ((entry->ifa_flags & wanted) != wanted || (entry->ifa_flags & IFF_LOOPBACK)) continue;
        if (!rdx_copy_address(entry, &out[count])) continue;
        out[count].hardware_port = rdx_hardware_port(interfaces, entry->ifa_name);
        count++;
    }
    if (interfaces) CFRelease(interfaces);
    freeifaddrs(first);
    return count;
}

uint8_t rdx_host_interface_class(uint8_t hardware_port, uint8_t family, const uint8_t *address) {
    if (!address) return RDX_INTERFACE_CLASS_OTHER;
    int tailscale = 0;
    if (family == 4) {
        tailscale = rdx_interface_ipv4_is_tailscale(address[0], address[1]);
    } else if (family == 6) {
        /* The groups as the address's text writes them, not s6_addr16, which holds them in network order. */
        tailscale = rdx_interface_ipv6_is_tailscale((uint16_t)((address[0] << 8) | address[1]),
            (uint16_t)((address[2] << 8) | address[3]), (uint16_t)((address[4] << 8) | address[5]));
    }
    return rdx_interface_class(hardware_port, tailscale);
}
