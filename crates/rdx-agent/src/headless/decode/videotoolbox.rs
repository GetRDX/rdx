//! macOS: VideoToolbox, which decodes in hardware where the Mac can and gives the picture as
//! BGRA, converted with the colour the stream's parameter sets describe.
//!
//! Each access unit goes in as one sample, its NAL units with four-byte lengths in place of
//! start codes, and is decoded synchronously: the output callback has run by the time the
//! decode call (and the wait after it) returns. A change of parameter sets starts a new
//! session.

use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::sync::{Arc, Mutex};

use super::{unit_type, Colour, Decoded, NAL_PPS, NAL_SPS};

type CFTypeRef = *const c_void;
type OSStatus = i32;

const NAL_AUD: u8 = 9;
/// kCVPixelFormatType_32BGRA.
const PIXEL_FORMAT_BGRA: u32 = u32::from_be_bytes(*b"BGRA");
/// kCFNumberSInt32Type.
const NUMBER_SINT32: isize = 3;
/// kCMBlockBufferAssureMemoryNowFlag.
const BLOCK_ASSURE_MEMORY_NOW: u32 = 1;
/// kCVPixelBufferLock_ReadOnly.
const LOCK_READ_ONLY: u64 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

type OutputCallback = unsafe extern "C" fn(
    decompression_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    info_flags: u32,
    image_buffer: CFTypeRef,
    presentation_time: CMTime,
    presentation_duration: CMTime,
);

#[repr(C)]
struct OutputCallbackRecord {
    callback: Option<OutputCallback>,
    ref_con: *mut c_void,
}

/// CFDictionaryKeyCallBacks; only its address is taken.
#[repr(C)]
struct DictionaryKeyCallBacks {
    _fields: [usize; 6],
}

/// CFDictionaryValueCallBacks; only its address is taken.
#[repr(C)]
struct DictionaryValueCallBacks {
    _fields: [usize; 5],
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFTypeDictionaryKeyCallBacks: DictionaryKeyCallBacks;
    static kCFTypeDictionaryValueCallBacks: DictionaryValueCallBacks;
    fn CFRelease(cf: CFTypeRef);
    fn CFNumberCreate(allocator: CFTypeRef, kind: isize, value: *const c_void) -> CFTypeRef;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const CFTypeRef,
        values: *const CFTypeRef,
        count: isize,
        key_callbacks: *const DictionaryKeyCallBacks,
        value_callbacks: *const DictionaryValueCallBacks,
    ) -> CFTypeRef;
}

#[link(name = "CoreMedia", kind = "framework")]
extern "C" {
    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFTypeRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CFTypeRef,
    ) -> OSStatus;
    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFTypeRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFTypeRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CFTypeRef,
    ) -> OSStatus;
    fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: CFTypeRef,
        offset_into_destination: usize,
        data_length: usize,
    ) -> OSStatus;
    fn CMSampleBufferCreateReady(
        allocator: CFTypeRef,
        data_buffer: CFTypeRef,
        format_description: CFTypeRef,
        sample_count: isize,
        sample_timing_entry_count: isize,
        sample_timing_array: *const c_void,
        sample_size_entry_count: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CFTypeRef,
    ) -> OSStatus;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    static kCVPixelBufferPixelFormatTypeKey: CFTypeRef;
    fn CVPixelBufferLockBaseAddress(buffer: CFTypeRef, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(buffer: CFTypeRef, flags: u64) -> i32;
    fn CVPixelBufferGetPixelFormatType(buffer: CFTypeRef) -> u32;
    fn CVPixelBufferGetWidth(buffer: CFTypeRef) -> usize;
    fn CVPixelBufferGetHeight(buffer: CFTypeRef) -> usize;
    fn CVPixelBufferGetBytesPerRow(buffer: CFTypeRef) -> usize;
    fn CVPixelBufferGetBaseAddress(buffer: CFTypeRef) -> *mut c_void;
}

#[link(name = "VideoToolbox", kind = "framework")]
extern "C" {
    static kVTDecompressionPropertyKey_RealTime: CFTypeRef;
    fn VTSessionSetProperty(
        session: CFTypeRef,
        property_key: CFTypeRef,
        property_value: CFTypeRef,
    ) -> OSStatus;
    fn VTDecompressionSessionCreate(
        allocator: CFTypeRef,
        video_format_description: CFTypeRef,
        video_decoder_specification: CFTypeRef,
        destination_image_buffer_attributes: CFTypeRef,
        output_callback: *const OutputCallbackRecord,
        decompression_session_out: *mut CFTypeRef,
    ) -> OSStatus;
    fn VTDecompressionSessionDecodeFrame(
        session: CFTypeRef,
        sample_buffer: CFTypeRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;
    fn VTDecompressionSessionWaitForAsynchronousFrames(session: CFTypeRef) -> OSStatus;
    fn VTDecompressionSessionFinishDelayedFrames(session: CFTypeRef) -> OSStatus;
    fn VTDecompressionSessionInvalidate(session: CFTypeRef);
}

/// A Core Foundation object this code made, released when dropped.
struct Owned(CFTypeRef);

impl Owned {
    /// None for a null result.
    fn new(object: CFTypeRef) -> Option<Self> {
        (!object.is_null()).then_some(Self(object))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the object was made by a Create call here and is released once.
        unsafe { CFRelease(self.0) };
    }
}

/// Heap-owned state shared between a live [`Session`] and its VideoToolbox output callback.
/// Lives on the heap behind an `Arc` until after delayed frames are flushed and the session is
/// invalidated and released, so reordered or late callbacks can never write through a dangling
/// stack pointer.
#[derive(Default)]
struct OutputState {
    wants_rgba: bool,
    is_closing: bool,
    results: Vec<Result<Decoded, ()>>,
}

/// The picture in `image`, a locked-for-reading BGRA pixel buffer.
///
/// # Safety
///
/// `image` is the pixel buffer the output callback was given, alive for the call.
unsafe fn read(image: CFTypeRef, frame_id: u32, wants_rgba: bool) -> Result<Decoded, ()> {
    if CVPixelBufferGetPixelFormatType(image) != PIXEL_FORMAT_BGRA {
        return Err(());
    }
    let width = CVPixelBufferGetWidth(image);
    let height = CVPixelBufferGetHeight(image);
    let size = |value: usize| u32::try_from(value).map_err(|_| ());
    let (picture_width, picture_height) = (size(width)?, size(height)?);
    if !wants_rgba {
        return Ok(Decoded {
            frame_id,
            width: picture_width,
            height: picture_height,
            rgba: None,
        });
    }
    let row_bytes = width.checked_mul(4).ok_or(())?;
    let total_bytes = row_bytes.checked_mul(height).ok_or(())?;
    if CVPixelBufferLockBaseAddress(image, LOCK_READ_ONLY) != 0 {
        return Err(());
    }
    let stride = CVPixelBufferGetBytesPerRow(image);
    let base = CVPixelBufferGetBaseAddress(image).cast::<u8>();
    let rgba = if base.is_null() || stride < row_bytes {
        None
    } else {
        let mut rgba = Vec::with_capacity(total_bytes);
        for row in 0..height {
            // SAFETY: the locked buffer holds `height` rows of `stride` bytes.
            let line = std::slice::from_raw_parts(base.add(row * stride), row_bytes);
            for &[blue, green, red, _] in line.as_chunks::<4>().0 {
                rgba.extend_from_slice(&[red, green, blue, 255]);
            }
        }
        Some(rgba)
    };
    CVPixelBufferUnlockBaseAddress(image, LOCK_READ_ONLY);
    Ok(Decoded {
        frame_id,
        width: picture_width,
        height: picture_height,
        rgba: Some(rgba.ok_or(())?),
    })
}

unsafe extern "C" fn output(
    decompression_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: CFTypeRef,
    _presentation_time: CMTime,
    _presentation_duration: CMTime,
) {
    // A panic must not cross into VideoToolbox.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `decompression_ref_con` is the `Arc::into_raw` clone held by `Session`
        // until after `VTDecompressionSessionFinishDelayedFrames`,
        // `VTDecompressionSessionWaitForAsynchronousFrames`, `VTDecompressionSessionInvalidate`,
        // and `CFRelease(session)`.
        let Some(state) = (unsafe { decompression_ref_con.cast::<Mutex<OutputState>>().as_ref() })
        else {
            return;
        };
        // `source_frame_ref_con` carries `frame_id` directly as an opaque integer cookie and
        // is never dereferenced.
        let frame_id = source_frame_ref_con as usize as u32;
        let wants_rgba = {
            let mut guard = state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.is_closing {
                return;
            }
            if status != 0 {
                guard.results.push(Err(()));
                return;
            }
            if image_buffer.is_null() {
                // A frame the decoder dropped: no picture, and no fault either.
                return;
            }
            guard.wants_rgba
        };
        // SAFETY: `image_buffer` is non-null and alive for the duration of this callback.
        let decoded = unsafe { read(image_buffer, frame_id, wants_rgba) };
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.is_closing {
            guard.results.push(decoded);
        }
    }));
}

/// The decoder of one set of parameter sets.
struct Session {
    // Taken and released in Drop before `format` and before `callback_ref` is reclaimed.
    session: Option<Owned>,
    format: Owned,
    state: Arc<Mutex<OutputState>>,
    /// Raw `Arc` clone passed as `decompression_ref_con`; reclaimed in `Drop` after
    /// VideoToolbox is fully invalidated and released.
    callback_ref: *const Mutex<OutputState>,
    sps: Vec<u8>,
    pps: Vec<u8>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_closing = true;
        if let Some(session) = self.session.take() {
            // SAFETY: flush delayed/reordered frames and wait for every callback before
            // invalidating and releasing the session, so no callback can run after this block.
            unsafe {
                let _ = VTDecompressionSessionFinishDelayedFrames(session.0);
                let _ = VTDecompressionSessionWaitForAsynchronousFrames(session.0);
                VTDecompressionSessionInvalidate(session.0);
            }
            drop(session);
        }
        // SAFETY: paired one-for-one with `Arc::into_raw` in `Session::new`, reclaimed only
        // after VideoToolbox has finished all callbacks and released the session.
        unsafe { drop(Arc::from_raw(self.callback_ref)) };
    }
}

impl Session {
    fn new(sps: &[u8], pps: &[u8]) -> Result<Self, ()> {
        let pointers = [sps.as_ptr(), pps.as_ptr()];
        let sizes = [sps.len(), pps.len()];
        let mut format = ptr::null();
        // SAFETY: two parameter sets, each pointer valid for its size during the call.
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                ptr::null(),
                2,
                pointers.as_ptr(),
                sizes.as_ptr(),
                4,
                &mut format,
            )
        };
        if status != 0 {
            return Err(());
        }
        let format = Owned::new(format).ok_or(())?;
        let attributes = bgra_attributes().ok_or(())?;
        let state = Arc::new(Mutex::new(OutputState::default()));
        let callback_ref = Arc::into_raw(Arc::clone(&state));
        let record = OutputCallbackRecord {
            callback: Some(output),
            ref_con: callback_ref.cast_mut().cast(),
        };
        let mut session = ptr::null();
        // SAFETY: the format and the attributes are alive; the record is copied by the call.
        let status = unsafe {
            VTDecompressionSessionCreate(
                ptr::null(),
                format.0,
                ptr::null(),
                attributes.0,
                &record,
                &mut session,
            )
        };
        let session = if status == 0 {
            Owned::new(session)
        } else {
            None
        };
        let Some(session) = session else {
            // SAFETY: session creation failed so VideoToolbox owns no callback reference.
            unsafe { drop(Arc::from_raw(callback_ref)) };
            return Err(());
        };
        // Ask VideoToolbox for real-time decoding to minimize DPB reorder buffering; best
        // effort because heap-owned `OutputState` keeps delayed frames memory-safe either way.
        // SAFETY: `session` is live and both CoreFoundation/VideoToolbox symbols are static.
        let _ = unsafe {
            VTSessionSetProperty(
                session.0,
                kVTDecompressionPropertyKey_RealTime,
                kCFBooleanTrue,
            )
        };
        Ok(Self {
            session: Some(session),
            format,
            state,
            callback_ref,
            sps: sps.to_vec(),
            pps: pps.to_vec(),
        })
    }
}

/// `{kCVPixelBufferPixelFormatTypeKey: 32BGRA}`.
fn bgra_attributes() -> Option<Owned> {
    let value = PIXEL_FORMAT_BGRA as i32;
    // SAFETY: a number made from an i32 that lives for the call.
    let number = Owned::new(unsafe {
        CFNumberCreate(ptr::null(), NUMBER_SINT32, ptr::from_ref(&value).cast())
    })?;
    // SAFETY: one key and one value, both CF objects alive for the call, which retains them.
    let dictionary = unsafe {
        let keys = [kCVPixelBufferPixelFormatTypeKey];
        let values = [number.0];
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        )
    };
    Owned::new(dictionary)
}

pub(super) struct Backend {
    session: Option<Session>,
}

impl Backend {
    pub(super) fn new() -> Result<Self, String> {
        Ok(Self { session: None })
    }

    pub(super) fn decode(
        &mut self,
        frame_id: u32,
        _data: &[u8],
        units: &[&[u8]],
        _colour: Colour,
        wants_rgba: bool,
    ) -> Result<Vec<Decoded>, ()> {
        let sps = units.iter().rfind(|unit| unit_type(unit) == NAL_SPS);
        let pps = units.iter().rfind(|unit| unit_type(unit) == NAL_PPS);
        if let (Some(sps), Some(pps)) = (sps, pps) {
            let is_same = self
                .session
                .as_ref()
                .is_some_and(|session| session.sps == *sps && session.pps == *pps);
            if !is_same {
                self.session = None;
                self.session = Some(Session::new(sps, pps)?);
            }
        }
        let session = self.session.as_ref().ok_or(())?;
        let mut sample_bytes = Vec::new();
        for unit in units {
            if matches!(unit_type(unit), NAL_SPS | NAL_PPS | NAL_AUD) {
                continue;
            }
            let length = u32::try_from(unit.len()).map_err(|_| ())?;
            sample_bytes.extend_from_slice(&length.to_be_bytes());
            sample_bytes.extend_from_slice(unit);
        }
        if sample_bytes.is_empty() {
            return Ok(Vec::new());
        }
        let mut block = ptr::null();
        // SAFETY: a block of `len` bytes allocated by Core Media, filled just below.
        let status = unsafe {
            CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                sample_bytes.len(),
                ptr::null(),
                ptr::null(),
                0,
                sample_bytes.len(),
                BLOCK_ASSURE_MEMORY_NOW,
                &mut block,
            )
        };
        if status != 0 {
            return Err(());
        }
        let block = Owned::new(block).ok_or(())?;
        // SAFETY: the bytes fit the block, which was made with their length.
        let status = unsafe {
            CMBlockBufferReplaceDataBytes(
                sample_bytes.as_ptr().cast(),
                block.0,
                0,
                sample_bytes.len(),
            )
        };
        if status != 0 {
            return Err(());
        }
        let size = sample_bytes.len();
        let mut sample = ptr::null();
        // SAFETY: one sample of `size` bytes in the block, with the session's format.
        let status = unsafe {
            CMSampleBufferCreateReady(
                ptr::null(),
                block.0,
                session.format.0,
                1,
                0,
                ptr::null(),
                1,
                &size,
                &mut sample,
            )
        };
        if status != 0 {
            return Err(());
        }
        let sample = Owned::new(sample).ok_or(())?;
        let session_handle = session.session.as_ref().ok_or(())?.0;
        {
            let mut guard = session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.wants_rgba = wants_rgba;
            guard.results.clear();
        }
        let mut info = 0;
        // SAFETY: `session_handle` and `sample` are live; `source_frame_ref_con` is an opaque
        // integer cookie (never dereferenced) and `decompression_ref_con` is the heap-owned
        // `OutputState` kept alive past `VTDecompressionSessionInvalidate` in `Session::drop`.
        let status = unsafe {
            let status = VTDecompressionSessionDecodeFrame(
                session_handle,
                sample.0,
                0,
                frame_id as usize as *mut c_void,
                &mut info,
            );
            VTDecompressionSessionWaitForAsynchronousFrames(session_handle);
            status
        };
        let results = {
            let mut guard = session
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut guard.results)
        };
        if status != 0 {
            return Err(());
        }
        let mut decoded: Vec<Decoded> = results.into_iter().collect::<Result<_, _>>()?;
        if let Some((_, earlier)) = decoded.split_last_mut() {
            for picture in earlier {
                picture.rgba = None;
            }
        }
        Ok(decoded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZERO_TIME: CMTime = CMTime {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };

    #[test]
    fn output_callback_uses_heap_state_and_never_dereferences_frame_ref_con() {
        let state = Arc::new(Mutex::new(OutputState::default()));
        let ref_con = Arc::into_raw(Arc::clone(&state));
        // Passing an arbitrary non-pointer integer cookie (such as a frame id or poisoned
        // value) must never be dereferenced even if a delayed callback arrives late.
        unsafe {
            output(
                ref_con.cast_mut().cast(),
                0xDEAD_BEEFusize as *mut c_void,
                0,
                0,
                ptr::null(),
                ZERO_TIME,
                ZERO_TIME,
            );
            output(
                ref_con.cast_mut().cast(),
                42usize as *mut c_void,
                -12909,
                0,
                ptr::null(),
                ZERO_TIME,
                ZERO_TIME,
            );
        }
        {
            let mut guard = state.lock().unwrap();
            assert_eq!(guard.results.len(), 1);
            assert!(guard.results[0].is_err());
            guard.results.clear();
            guard.is_closing = true;
        }
        // Callbacks arriving during teardown (`is_closing == true`) are ignored cleanly.
        unsafe {
            output(
                ref_con.cast_mut().cast(),
                99usize as *mut c_void,
                -12909,
                0,
                ptr::null(),
                ZERO_TIME,
                ZERO_TIME,
            );
            drop(Arc::from_raw(ref_con));
        }
        assert!(state.lock().unwrap().results.is_empty());
    }
}
