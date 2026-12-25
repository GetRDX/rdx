//! The viewer C ABI (docs/direct.md §13.2, `include/rdx_direct_media.h`) over `viewer::ViewerEndpoint`.
#![allow(non_camel_case_types)]

use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::panic::{catch_unwind, AssertUnwindSafe};

use crate::reason::Reason;
use crate::viewer::{DmError, DmFrame, ViewerEndpoint};

pub const RDX_DM_ABI_VERSION: u32 = 1;
pub const RDX_DM_OK: i32 = 0;
pub const RDX_DM_INVALID_ARGUMENT: i32 = DmError::InvalidArgument as i32;
pub const RDX_DM_INVALID_STATE: i32 = DmError::InvalidState as i32;
pub const RDX_DM_BUFFER_TOO_SMALL: i32 = DmError::BufferTooSmall as i32;
pub const RDX_DM_EMPTY: i32 = DmError::Empty as i32;
pub const RDX_DM_LIMIT: i32 = DmError::Limit as i32;
pub const RDX_DM_IO: i32 = DmError::Io as i32;
pub const RDX_DM_INTERNAL: i32 = DmError::Internal as i32;
pub const RDX_DM_FRAME_KEY: u32 = 1;
pub const RDX_DM_FRAME_RECOVERY: u32 = 2;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct rdx_dm_frame {
    pub struct_size: u32,
    pub frame_id: u32,
    pub flags: u32,
    pub layout_gen: u16,
    pub reserved: u16,
    pub data: *const u8,
    pub length: usize,
    pub has_host_times: i32,
    pub clock_error_us: u32,
    pub capture_us: i64,
    pub encoded_us: i64,
    pub sent_first_us: i64,
    pub sent_last_us: i64,
    pub recv_first_us: i64,
    pub recv_last_us: i64,
    pub complete_us: i64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct rdx_dm_viewer_stats {
    pub struct_size: u32,
    pub state: u32,
    pub reason: u32,
    pub host_reason: u32,
    pub datagram_size: u32,
    pub srtt_us: u32,
    pub min_rtt_us: u32,
    pub rtt_gate_us: u32,
    pub clock_offset_us: i64,
    pub clock_error_us: u32,
    pub input_srtt_us: u32,
    pub packets_received: u64,
    pub packets_rejected: u64,
    pub frames_complete: u64,
    pub frames_recovered: u64,
    pub loss_events: u64,
    pub frames_dropped_waiting: u64,
    pub recover_requests: u64,
    pub bytes_received: u64,
    pub send_errors: u64,
    pub input_items_sent: u64,
    pub input_retransmits: u64,
    pub input_acked: u64,
    pub input_lane_offs: u64,
    pub fault_onset_us: i64,
    pub terminal_us: i64,
}

pub type rdx_dm_frame_callback =
    Option<unsafe extern "C" fn(context: *mut c_void, frame: *const rdx_dm_frame)>;
pub type rdx_dm_event_callback =
    Option<unsafe extern "C" fn(context: *mut c_void, kind: u32, detail: u32)>;

/// The opaque viewer handle.
pub struct rdx_dm_viewer {
    endpoint: ViewerEndpoint,
}

/// The caller's context pointer; the caller guarantees it may be used from the receive thread (§13.2).
#[derive(Clone, Copy)]
struct Context(*mut c_void);

// SAFETY: the C contract hands the context to callbacks on an internal thread; the caller owns its thread-safety.
unsafe impl Send for Context {}

fn guard(body: impl FnOnce() -> i32) -> i32 {
    catch_unwind(AssertUnwindSafe(body)).unwrap_or(RDX_DM_INTERNAL)
}

fn code(result: Result<(), DmError>) -> i32 {
    match result {
        Ok(()) => RDX_DM_OK,
        Err(error) => error as i32,
    }
}

fn to_c_frame(frame: &DmFrame<'_>) -> rdx_dm_frame {
    let times = frame.host_times;
    let mut flags = 0;
    if frame.key {
        flags |= RDX_DM_FRAME_KEY;
    }
    if frame.recovery {
        flags |= RDX_DM_FRAME_RECOVERY;
    }
    rdx_dm_frame {
        struct_size: std::mem::size_of::<rdx_dm_frame>() as u32,
        frame_id: frame.frame_id,
        flags,
        layout_gen: frame.layout_gen,
        reserved: 0,
        data: frame.data.as_ptr(),
        length: frame.data.len(),
        has_host_times: i32::from(times.is_some()),
        clock_error_us: times.map_or(u32::MAX, |times| times.clock_error_us),
        capture_us: times.map_or(0, |times| times.capture_us),
        encoded_us: times.map_or(0, |times| times.encoded_us),
        sent_first_us: times.map_or(0, |times| times.sent_first_us),
        sent_last_us: times.map_or(0, |times| times.sent_last_us),
        recv_first_us: frame.recv_first_us,
        recv_last_us: frame.recv_last_us,
        complete_us: frame.complete_us,
    }
}

#[no_mangle]
pub extern "C" fn rdx_dm_abi_version() -> u32 {
    RDX_DM_ABI_VERSION
}

#[no_mangle]
pub extern "C" fn rdx_dm_now_us() -> i64 {
    crate::now_us()
}

/// # Safety
/// `out_viewer` must be valid for one write; the callbacks and context must stay valid until destroy returns.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_create(
    flags: u32,
    on_frame: rdx_dm_frame_callback,
    on_event: rdx_dm_event_callback,
    context: *mut c_void,
    out_viewer: *mut *mut rdx_dm_viewer,
) -> i32 {
    guard(|| {
        if out_viewer.is_null() {
            return RDX_DM_INVALID_ARGUMENT;
        }
        let frame_context = Context(context);
        let event_context = Context(context);
        let frame_callback = Box::new(move |frame: &DmFrame<'_>| {
            let context = frame_context;
            if let Some(callback) = on_frame {
                let c_frame = to_c_frame(frame);
                // SAFETY: the caller's callback with its own context and a frame valid for this call.
                unsafe { callback(context.0, &c_frame) };
            }
        });
        let event_callback = Box::new(move |kind: u32, detail: u32| {
            let context = event_context;
            if let Some(callback) = on_event {
                // SAFETY: the caller's callback with its own context.
                unsafe { callback(context.0, kind, detail) };
            }
        });
        match ViewerEndpoint::new(flags, frame_callback, event_callback) {
            Ok(endpoint) => {
                // SAFETY: checked non-null above.
                unsafe { *out_viewer = Box::into_raw(Box::new(rdx_dm_viewer { endpoint })) };
                RDX_DM_OK
            }
            Err(error) if error.kind() == std::io::ErrorKind::InvalidInput => {
                RDX_DM_INVALID_ARGUMENT
            }
            Err(_) => RDX_DM_IO,
        }
    })
}

/// # Safety
/// `viewer` must come from `rdx_dm_viewer_create` and not be destroyed.
unsafe fn viewer_ref<'a>(viewer: *mut rdx_dm_viewer) -> Option<&'a rdx_dm_viewer> {
    // SAFETY: per the caller's contract.
    unsafe { viewer.as_ref() }
}

/// # Safety
/// `data` must be valid for `length` bytes when non-null.
unsafe fn bytes<'a>(data: *const u8, length: usize) -> Option<&'a [u8]> {
    if data.is_null() {
        return None;
    }
    // SAFETY: per the caller's contract.
    Some(unsafe { std::slice::from_raw_parts(data, length) })
}

/// Copies `source` into `out` of `capacity` bytes and stores the length.
///
/// # Safety
/// `out` valid for `capacity` bytes, `written` valid for one write.
unsafe fn write_out(source: &[u8], out: *mut u8, capacity: usize, written: *mut usize) -> i32 {
    if source.len() > capacity {
        return RDX_DM_BUFFER_TOO_SMALL;
    }
    // SAFETY: per the caller's contract; the length fits the capacity.
    unsafe {
        std::ptr::copy_nonoverlapping(source.as_ptr(), out, source.len());
        *written = source.len();
    }
    RDX_DM_OK
}

/// # Safety
/// `viewer` from create; `address` valid for `address_length` bytes; `out` for `capacity`; `written` for one write.
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn rdx_dm_viewer_offer(
    viewer: *mut rdx_dm_viewer,
    family: u32,
    address: *const u8,
    address_length: usize,
    ice_rtt_us: u32,
    out: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> i32 {
    guard(|| {
        // SAFETY: per the function contract.
        let (Some(viewer), Some(address)) = (unsafe { viewer_ref(viewer) }, unsafe {
            bytes(address, address_length)
        }) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        if out.is_null() || written.is_null() {
            return RDX_DM_INVALID_ARGUMENT;
        }
        let target = match (family, address.len()) {
            (4, 4) => IpAddr::V4(Ipv4Addr::new(
                address[0], address[1], address[2], address[3],
            )),
            (6, 16) => IpAddr::V6(Ipv6Addr::from(
                <[u8; 16]>::try_from(address).expect("16 bytes"),
            )),
            _ => return RDX_DM_INVALID_ARGUMENT,
        };
        if capacity < crate::consts::DM_OFFER_LEN {
            return RDX_DM_BUFFER_TOO_SMALL;
        }
        match viewer.endpoint.offer(target, ice_rtt_us) {
            // SAFETY: per the function contract.
            Ok(offer) => unsafe { write_out(&offer, out, capacity, written) },
            Err(error) => error as i32,
        }
    })
}

/// # Safety
/// `viewer` from create; `message` valid for `length` bytes.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_control(
    viewer: *mut rdx_dm_viewer,
    message: *const u8,
    length: usize,
) -> i32 {
    guard(|| {
        // SAFETY: per the function contract.
        let (Some(viewer), Some(message)) = (unsafe { viewer_ref(viewer) }, unsafe {
            bytes(message, length)
        }) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        code(viewer.endpoint.control(message))
    })
}

/// # Safety
/// `viewer` from create; `out` valid for `capacity` bytes; `written` for one write.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_take_control(
    viewer: *mut rdx_dm_viewer,
    out: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> i32 {
    guard(|| {
        // SAFETY: per the function contract.
        let Some(viewer) = (unsafe { viewer_ref(viewer) }) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        if out.is_null() || written.is_null() {
            return RDX_DM_INVALID_ARGUMENT;
        }
        match viewer.endpoint.take_control_bounded(capacity) {
            // SAFETY: per the function contract.
            Ok(message) => unsafe { write_out(&message, out, capacity, written) },
            Err(error) => error as i32,
        }
    })
}

/// # Safety
/// `viewer` from create.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_decoded(
    viewer: *mut rdx_dm_viewer,
    frame_id: u32,
    decoded_us: i64,
    hidden: i32,
) -> i32 {
    guard(|| match unsafe { viewer_ref(viewer) } {
        Some(viewer) => code(viewer.endpoint.decoded(frame_id, decoded_us, hidden != 0)),
        None => RDX_DM_INVALID_ARGUMENT,
    })
}

/// # Safety
/// `viewer` from create.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_presented(
    viewer: *mut rdx_dm_viewer,
    frame_id: u32,
    presented_us: i64,
    glass_us: i64,
) -> i32 {
    guard(|| match unsafe { viewer_ref(viewer) } {
        Some(viewer) => code(viewer.endpoint.presented(frame_id, presented_us, glass_us)),
        None => RDX_DM_INVALID_ARGUMENT,
    })
}

/// # Safety
/// `viewer` from create.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_decode_failed(
    viewer: *mut rdx_dm_viewer,
    frame_id: u32,
) -> i32 {
    guard(|| match unsafe { viewer_ref(viewer) } {
        Some(viewer) => code(viewer.endpoint.decode_failed(frame_id)),
        None => RDX_DM_INVALID_ARGUMENT,
    })
}

/// # Safety
/// `viewer` from create.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_decode_stalled(viewer: *mut rdx_dm_viewer) -> i32 {
    guard(|| match unsafe { viewer_ref(viewer) } {
        Some(viewer) => code(viewer.endpoint.decode_stalled()),
        None => RDX_DM_INVALID_ARGUMENT,
    })
}

/// # Safety
/// `viewer` from create.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_request_keyframe(
    viewer: *mut rdx_dm_viewer,
    frame_id: u32,
    recover_reason: u32,
) -> i32 {
    guard(|| match unsafe { viewer_ref(viewer) } {
        Some(viewer) => code(viewer.endpoint.request_keyframe(frame_id, recover_reason)),
        None => RDX_DM_INVALID_ARGUMENT,
    })
}

/// # Safety
/// `viewer` from create; `packet` valid for `length` bytes.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_send_input(
    viewer: *mut rdx_dm_viewer,
    packet: *const u8,
    length: usize,
) -> i32 {
    guard(|| {
        // SAFETY: per the function contract.
        let (Some(viewer), Some(packet)) = (unsafe { viewer_ref(viewer) }, unsafe {
            bytes(packet, length)
        }) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        code(viewer.endpoint.send_input(packet))
    })
}

/// # Safety
/// `viewer` from create; `order` and `written` valid for one write; `out` for `capacity` bytes.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_take_unacked_input(
    viewer: *mut rdx_dm_viewer,
    order: *mut u32,
    out: *mut u8,
    capacity: usize,
    written: *mut usize,
) -> i32 {
    guard(|| {
        // SAFETY: per the function contract.
        let Some(viewer) = (unsafe { viewer_ref(viewer) }) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        if order.is_null() || out.is_null() || written.is_null() {
            return RDX_DM_INVALID_ARGUMENT;
        }
        match viewer.endpoint.take_unacked_bounded(capacity) {
            Ok((item_order, packet)) => {
                // SAFETY: per the function contract.
                unsafe { *order = item_order };
                // SAFETY: per the function contract.
                unsafe { write_out(&packet, out, capacity, written) }
            }
            Err(error) => error as i32,
        }
    })
}

/// # Safety
/// `viewer` from create; `out` valid for `out->struct_size` bytes.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_stats(
    viewer: *mut rdx_dm_viewer,
    out: *mut rdx_dm_viewer_stats,
) -> i32 {
    guard(|| {
        // SAFETY: per the function contract.
        let Some(viewer) = (unsafe { viewer_ref(viewer) }) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        if out.is_null() {
            return RDX_DM_INVALID_ARGUMENT;
        }
        // SAFETY: the caller set struct_size in a valid struct.
        let size = unsafe { (*out).struct_size } as usize;
        if size < std::mem::size_of::<rdx_dm_viewer_stats>() {
            return RDX_DM_INVALID_ARGUMENT;
        }
        let stats = viewer.endpoint.stats();
        let value = rdx_dm_viewer_stats {
            struct_size: std::mem::size_of::<rdx_dm_viewer_stats>() as u32,
            state: stats.state,
            reason: stats.reason,
            host_reason: stats.host_reason,
            datagram_size: stats.datagram_size,
            srtt_us: stats.srtt_us,
            min_rtt_us: stats.min_rtt_us,
            rtt_gate_us: stats.rtt_gate_us,
            clock_offset_us: stats.clock_offset_us,
            clock_error_us: stats.clock_error_us,
            input_srtt_us: stats.input_srtt_us,
            packets_received: stats.packets_received,
            packets_rejected: stats.packets_rejected,
            frames_complete: stats.frames_complete,
            frames_recovered: stats.frames_recovered,
            loss_events: stats.loss_events,
            frames_dropped_waiting: stats.frames_dropped_waiting,
            recover_requests: stats.recover_requests,
            bytes_received: stats.bytes_received,
            send_errors: stats.send_errors,
            input_items_sent: stats.input_items_sent,
            input_retransmits: stats.input_retransmits,
            input_acked: stats.input_acked,
            input_lane_offs: stats.input_lane_offs,
            fault_onset_us: stats.fault_onset_us,
            terminal_us: stats.terminal_us,
        };
        // SAFETY: the caller's struct holds at least sizeof(rdx_dm_viewer_stats) bytes.
        unsafe { out.write(value) };
        RDX_DM_OK
    })
}

/// # Safety
/// `viewer` from create.
#[cfg(any(test, debug_assertions))]
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_set_fault(
    viewer: *mut rdx_dm_viewer,
    kind: u32,
    after_ms: u32,
    param: u32,
) -> i32 {
    guard(|| match unsafe { viewer_ref(viewer) } {
        Some(viewer) => code(viewer.endpoint.set_fault(kind, after_ms, param)),
        None => RDX_DM_INVALID_ARGUMENT,
    })
}

/// # Safety
/// `viewer` from create.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_stop(viewer: *mut rdx_dm_viewer, reason: u32) -> i32 {
    guard(|| {
        let Some(viewer) = (unsafe { viewer_ref(viewer) }) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        let Some(reason) = u8::try_from(reason).ok().and_then(Reason::from_code) else {
            return RDX_DM_INVALID_ARGUMENT;
        };
        viewer.endpoint.stop(reason);
        RDX_DM_OK
    })
}

/// # Safety
/// `viewer` from create or NULL; it must not be used afterwards.
#[no_mangle]
pub unsafe extern "C" fn rdx_dm_viewer_destroy(viewer: *mut rdx_dm_viewer) {
    if viewer.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: the pointer came from Box::into_raw in create and is released once.
        drop(unsafe { Box::from_raw(viewer) });
    }));
}
