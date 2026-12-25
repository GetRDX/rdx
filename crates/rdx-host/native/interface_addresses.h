#ifndef RDX_INTERFACE_ADDRESSES_H
#define RDX_INTERFACE_ADDRESSES_H

#include <stddef.h>
#include <stdint.h>

/* One address of an interface of this computer that is up, with what SystemConfiguration says its hardware
   port is: RDX_HARDWARE_PORT_* of native/webrtc/rdx_interface_class.h. */
typedef struct {
    uint8_t family;        /* 4 or 6 */
    uint8_t hardware_port; /* RDX_HARDWARE_PORT_* */
    uint8_t address[16];   /* an IPv4 address in the first four bytes, the rest zero */
} rdx_host_interface_address;

/* Writes up to `capacity` addresses of the interfaces that are up and running, loopback interfaces left out,
   and returns how many it wrote. -1 when the interfaces could not be read. The addresses are for the list a
   session without a WebRTC peer is offered (docs/direct.md) and go to no log. Any thread. */
int32_t rdx_host_interface_addresses(rdx_host_interface_address *out, size_t capacity);

/* The class (RDX_INTERFACE_CLASS_*) the rule the media library's network monitor goes by gives `address` on
   a hardware port: the one rule of rdx_interface_class.h, asked with an address as its bytes. */
uint8_t rdx_host_interface_class(uint8_t hardware_port, uint8_t family, const uint8_t *address);

#endif
