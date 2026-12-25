// Interface classes without libwebrtc types: one rule for the media library's network
// monitor, which ranks ICE candidates by it, and for the host, which offers a peerless
// Direct session its own addresses by it.
//
// SystemConfiguration's Ethernet hardware ports (built-in, USB and Thunderbolt adapters)
// are wired and its IEEE 802.11 ports are Wi-Fi. Tailscale is known by address range,
// whatever the port. Everything else is other.
//
// The class values are the class byte of a DM_PATHS entry and the costs its cost byte
// (rdx-direct-media, `v2::PathClass`). The costs are also the network costs libwebrtc
// signals for the adapter types the monitor answers with; the monitor asserts that when
// it is compiled.
//
// Plain C, and no SystemConfiguration either: whoever enumerates the interfaces names
// each hardware port's type with RDX_HARDWARE_PORT_* and asks here for the rest.
#ifndef RDX_INTERFACE_CLASS_H_
#define RDX_INTERFACE_CLASS_H_

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
  RDX_INTERFACE_CLASS_WIRED = 1,
  RDX_INTERFACE_CLASS_WIFI = 2,
  RDX_INTERFACE_CLASS_TAILSCALE = 3,
  RDX_INTERFACE_CLASS_OTHER = 4,
};

enum {
  RDX_INTERFACE_COST_WIRED = 0,
  RDX_INTERFACE_COST_WIFI = 10,
  RDX_INTERFACE_COST_TAILSCALE = 50,
  RDX_INTERFACE_COST_OTHER = 50,
};

// What SystemConfiguration says a hardware port is (SCNetworkInterfaceGetInterfaceType).
// An interface it does not list, and every type but these two, is RDX_HARDWARE_PORT_OTHER.
enum {
  RDX_HARDWARE_PORT_OTHER = 0,
  RDX_HARDWARE_PORT_ETHERNET = 1,
  RDX_HARDWARE_PORT_IEEE80211 = 2,
};

// The class the hardware port alone gives: never RDX_INTERFACE_CLASS_TAILSCALE, which only
// an address shows.
static inline uint8_t rdx_interface_class_for_port(int hardware_port) {
  switch (hardware_port) {
    case RDX_HARDWARE_PORT_ETHERNET:
      return RDX_INTERFACE_CLASS_WIRED;
    case RDX_HARDWARE_PORT_IEEE80211:
      return RDX_INTERFACE_CLASS_WIFI;
    default:
      return RDX_INTERFACE_CLASS_OTHER;
  }
}

// The range predicates take the address's leading parts by value, not a pointer: the
// media library's build refuses raw pointer indexing, and no caller needs more.

// Tailscale's IPv4 range, 100.64/10, from the address's first two bytes.
static inline int rdx_interface_ipv4_is_tailscale(uint8_t first, uint8_t second) {
  return first == 100 && (second & 0xc0) == 64;
}

// Tailscale's unique local /48, from the address's first three 16-bit groups as an
// address's text writes them: (byte[0] << 8) | byte[1] and so on, not `s6_addr16`, which
// holds them in network order.
static inline int rdx_interface_ipv6_is_tailscale(uint16_t first, uint16_t second,
                                                  uint16_t third) {
  return first == 0xfd7a && second == 0x115c && third == 0xa1e0;
}

// The class of one address on an interface. The address decides first: a tailnet address
// is Tailscale on any port, so a tunnel that SystemConfiguration lists as something else
// still costs what Tailscale costs.
static inline uint8_t rdx_interface_class(int hardware_port, int is_tailscale_address) {
  if (is_tailscale_address) return RDX_INTERFACE_CLASS_TAILSCALE;
  return rdx_interface_class_for_port(hardware_port);
}

// The cost byte of a class. Only the four classes above go on the wire (a viewer refuses
// any other class byte); the default keeps a mistaken value from ever being cheap.
static inline uint8_t rdx_interface_cost(uint8_t interface_class) {
  switch (interface_class) {
    case RDX_INTERFACE_CLASS_WIRED:
      return RDX_INTERFACE_COST_WIRED;
    case RDX_INTERFACE_CLASS_WIFI:
      return RDX_INTERFACE_COST_WIFI;
    case RDX_INTERFACE_CLASS_TAILSCALE:
      return RDX_INTERFACE_COST_TAILSCALE;
    default:
      return RDX_INTERFACE_COST_OTHER;
  }
}

#ifdef __cplusplus
}
#endif

#endif  // RDX_INTERFACE_CLASS_H_
