//! Windows: Microsoft's H.264 decoder transform from Media Foundation, which every Windows
//! desktop has, in low-latency mode. It gives NV12, read with the colour the stream's
//! parameter sets describe (`crate::nv12`).
//!
//! Low-latency mode does not promise that an access unit gives its own picture: the decoder
//! sometimes holds one and gives it out only with the next unit (a probe on a loaded machine
//! saw 0, 2 and 1 pictures for three units). So each input carries its frame id as its sample
//! time, every output is collected, and each picture comes back with the id of its own unit, as
//! the presenter's decoder does (`native/presenter/windows`).
//!
//! The decoder is made and used on the one thread that owns it (the headless driver's decode
//! thread, or the thread that checks a decoder can be made), which joins the multithreaded
//! apartment for it.

use std::mem::ManuallyDrop;

use windows::core::Interface;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer, IMF2DBuffer2, IMFMediaType, IMFSample, IMFTransform,
    MF2DBuffer_LockFlags_Read, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFShutdown, MFStartup, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFSTARTUP_LITE, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_ATTRIBUTENOTFOUND,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use super::{Colour, Decoded};

/// Maximum `MF_E_TRANSFORM_STREAM_CHANGE` retries per access unit so a misbehaving transform
/// or malformed stream cannot spin the decode thread forever.
const MAX_STREAM_CHANGES: usize = 8;
/// Maximum output pictures drained from a single access unit.
const MAX_OUTPUTS_PER_AU: usize = 64;

/// The thread's share of COM and Media Foundation, given back when dropped.
struct Runtime {
    joined_com: bool,
    started_media: bool,
}

impl Runtime {
    fn start() -> Result<Self, String> {
        // SAFETY: plain calls; each success is undone once in Drop, on this same thread.
        let joined_com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let mut runtime = Self {
            joined_com,
            started_media: false,
        };
        // SAFETY: as above.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
            .map_err(|error| format!("Media Foundation could not start: {error}"))?;
        runtime.started_media = true;
        Ok(runtime)
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: each undoes a success of `start`, on the thread that started it.
        unsafe {
            if self.started_media {
                let _ = MFShutdown();
            }
            if self.joined_com {
                CoUninitialize();
            }
        }
    }
}

pub(super) struct Backend {
    // Dropped before the runtime it needs.
    transform: IMFTransform,
    /// The output picture's stored size (rows padded to the decoder's alignment) and the part
    /// of it the stream shows.
    layout: Option<Layout>,
    _runtime: Runtime,
}

#[derive(Clone, Copy)]
struct Layout {
    stored_width: u32,
    stored_height: u32,
    default_stride: u32,
    width: u32,
    height: u32,
}

fn failed(error: windows::core::Error) -> String {
    format!("Windows' H.264 decoder could not be set up: {error}")
}

impl Backend {
    pub(super) fn new() -> Result<Self, String> {
        let runtime = Runtime::start()?;
        // SAFETY: COM is joined on this thread; the transform is used only here.
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(failed)?;
        // SAFETY: calls on a live transform.
        unsafe {
            transform
                .GetAttributes()
                .and_then(|attributes| attributes.SetUINT32(&MF_LOW_LATENCY, 1))
                .map_err(failed)?;
            let input = MFCreateMediaType().map_err(failed)?;
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(failed)?;
            input
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(failed)?;
            transform.SetInputType(0, &input, 0).map_err(failed)?;
        }
        let mut backend = Self {
            transform,
            layout: None,
            _runtime: runtime,
        };
        backend.choose_nv12().map_err(failed)?;
        // SAFETY: as above.
        unsafe {
            backend
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(failed)?;
            backend
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(failed)?;
        }
        Ok(backend)
    }

    /// Sets NV12 output, from the types the decoder offers now, and reads its layout.
    fn choose_nv12(&mut self) -> windows::core::Result<()> {
        let mut index = 0;
        let chosen = loop {
            // SAFETY: a call on a live transform; it ends with an error past the last type.
            let offered: IMFMediaType = unsafe { self.transform.GetOutputAvailableType(0, index)? };
            // SAFETY: as above.
            if unsafe { offered.GetGUID(&MF_MT_SUBTYPE)? } == MFVideoFormat_NV12 {
                break offered;
            }
            index += 1;
        };
        // SAFETY: as above.
        unsafe { self.transform.SetOutputType(0, &chosen, 0)? };
        self.layout = layout(&chosen);
        Ok(())
    }

    pub(super) fn decode(
        &mut self,
        frame_id: u32,
        data: &[u8],
        _units: &[&[u8]],
        colour: Colour,
        wants_rgba: bool,
    ) -> Result<Vec<Decoded>, ()> {
        let input = sample_of(data).map_err(|_| ())?;
        // SAFETY: calls on a sample made here and a live transform, which may keep the sample.
        unsafe {
            input.SetSampleTime(i64::from(frame_id)).map_err(|_| ())?;
            self.transform.ProcessInput(0, &input, 0).map_err(|_| ())?;
        }
        // Each output with the layout in force when it came out: a stream change between two
        // of them changes the layout for the later ones only.
        let mut outputs = Vec::new();
        let mut stream_changes = 0usize;
        loop {
            match self.next_output() {
                Ok(sample) => {
                    if outputs.len() >= MAX_OUTPUTS_PER_AU {
                        return Err(());
                    }
                    outputs.push((sample, self.layout.ok_or(())?));
                }
                Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    stream_changes += 1;
                    if stream_changes > MAX_STREAM_CHANGES {
                        return Err(());
                    }
                    self.choose_nv12().map_err(|_| ())?;
                }
                Err(_) => return Err(()),
            }
        }
        let newest = outputs.len().saturating_sub(1);
        outputs
            .iter()
            .enumerate()
            .map(|(position, (sample, layout))| {
                // SAFETY: a read of a live sample the decoder gave.
                let time = unsafe { sample.GetSampleTime() }.map_err(|_| ())?;
                let rgba = if wants_rgba && position == newest {
                    Some(read(sample, *layout, colour).ok_or(())?)
                } else {
                    None
                };
                Ok(Decoded {
                    frame_id: u32::try_from(time).map_err(|_| ())?,
                    width: layout.width,
                    height: layout.height,
                    rgba,
                })
            })
            .collect()
    }

    /// One output picture, or the decoder's reason for none.
    fn next_output(&mut self) -> windows::core::Result<IMFSample> {
        // SAFETY: calls on a live transform. The output buffer's sample and events are taken
        // back out of their ManuallyDrop wrappers whatever the call returned.
        unsafe {
            let info = self.transform.GetOutputStreamInfo(0)?;
            let provided = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0 {
                None
            } else {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1))?)?;
                Some(sample)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let sample = ManuallyDrop::take(&mut buffers[0].pSample);
            drop(ManuallyDrop::take(&mut buffers[0].pEvents));
            result?;
            sample.ok_or_else(|| windows::core::Error::from(MF_E_TRANSFORM_NEED_MORE_INPUT))
        }
    }
}

/// A sample holding `data`.
fn sample_of(data: &[u8]) -> windows::core::Result<IMFSample> {
    let length = u32::try_from(data.len()).map_err(|_| windows::core::Error::from(E_FAIL))?;
    // SAFETY: the buffer is locked for at least `length` bytes while they are copied in.
    unsafe {
        let buffer = MFCreateMemoryBuffer(length.max(1))?;
        let mut bytes = std::ptr::null_mut();
        let mut max_len = 0u32;
        buffer.Lock(&mut bytes, Some(&mut max_len), None)?;
        if bytes.is_null() || max_len < length {
            let _ = buffer.Unlock();
            return Err(windows::core::Error::from(E_FAIL));
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), bytes, data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(length)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        Ok(sample)
    }
}

/// Parses `MF_MT_DEFAULT_STRIDE` (stored as a signed `i32` inside a `u32` attribute).
/// Rejects negative (bottom-up) strides or strides narrower than `stored_width`.
fn parse_default_stride(raw: Option<u32>, stored_width: u32) -> Option<u32> {
    let stride = match raw {
        Some(bits) => u32::try_from(bits as i32).ok()?,
        None => stored_width,
    };
    (stride >= stored_width).then_some(stride)
}

/// Checked byte length of an NV12 image (`stored_height` luma rows plus `ceil(stored_height / 2)`
/// interleaved UV rows, each `stride` bytes wide).
fn nv12_bytes(stride: usize, stored_height: u32) -> Option<usize> {
    let height = usize::try_from(stored_height).ok()?;
    let total_rows = height.checked_add(height.div_ceil(2))?;
    stride.checked_mul(total_rows)
}

/// Validates that a locked 2D NV12 view starting at `scanline0` lies within `[buffer_start,
/// buffer_start + buffer_len)` and holds all `nv12_bytes(stride, stored_height)` bytes.
fn locked_2d_span(
    scanline0: *const u8,
    pitch: i32,
    buffer_start: *const u8,
    buffer_len: usize,
    layout: Layout,
) -> Option<(usize, usize)> {
    if scanline0.is_null() || buffer_start.is_null() {
        return None;
    }
    let stride = usize::try_from(pitch).ok()?;
    if stride < layout.stored_width as usize {
        return None;
    }
    let offset = (scanline0 as usize).checked_sub(buffer_start as usize)?;
    let available = buffer_len.checked_sub(offset)?;
    let needed = nv12_bytes(stride, layout.stored_height)?;
    (available >= needed).then_some((stride, needed))
}

/// The stored size of an output type and the area of it the stream shows.
fn layout(output: &IMFMediaType) -> Option<Layout> {
    // SAFETY: reads of a live media type's attributes.
    let packed = unsafe { output.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?;
    let (stored_width, stored_height) = ((packed >> 32) as u32, packed as u32);
    let default_stride_attr = match unsafe { output.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
        Ok(value) => Some(value),
        Err(error) if error.code() == MF_E_ATTRIBUTENOTFOUND => None,
        Err(_) => return None,
    };
    let default_stride = parse_default_stride(default_stride_attr, stored_width)?;
    let mut area = MFVideoArea::default();
    // SAFETY: the blob is read into a buffer of exactly an MFVideoArea's size.
    let aperture = unsafe {
        output.GetBlob(
            &MF_MT_MINIMUM_DISPLAY_APERTURE,
            std::slice::from_raw_parts_mut(
                std::ptr::from_mut(&mut area).cast::<u8>(),
                size_of::<MFVideoArea>(),
            ),
            None,
        )
    };
    let (width, height) = match aperture {
        Ok(()) if area.OffsetX.value == 0 && area.OffsetY.value == 0 => (
            u32::try_from(area.Area.cx).ok()?,
            u32::try_from(area.Area.cy).ok()?,
        ),
        _ => (stored_width, stored_height),
    };
    let fits = width > 0 && height > 0 && width <= stored_width && height <= stored_height;
    fits.then_some(Layout {
        stored_width,
        stored_height,
        default_stride,
        width,
        height,
    })
}

/// The shown part of an NV12 output sample as RGBA.
fn read(sample: &IMFSample, layout: Layout, colour: Colour) -> Option<Vec<u8>> {
    // SAFETY: the buffer is locked while its bytes are read and unlocked before it returns;
    // every pointer is null-checked and every slice length is checked and bounded by the
    // locked buffer size.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer().ok()?;
        if let Ok(planar) = buffer.cast::<IMF2DBuffer2>() {
            let mut scanline0 = std::ptr::null_mut();
            let mut pitch = 0;
            let mut buffer_start = std::ptr::null_mut();
            let mut buffer_len = 0u32;
            planar
                .Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut scanline0,
                    &mut pitch,
                    &mut buffer_start,
                    &mut buffer_len,
                )
                .ok()?;
            let read = locked_2d_span(scanline0, pitch, buffer_start, buffer_len as usize, layout)
                .and_then(|(stride, needed)| {
                    to_rgba(
                        std::slice::from_raw_parts(scanline0, needed),
                        stride,
                        layout,
                        colour,
                    )
                });
            let _ = planar.Unlock2D();
            return read;
        }
        if let Ok(planar) = buffer.cast::<IMF2DBuffer>() {
            let mut start = std::ptr::null_mut();
            let mut pitch = 0;
            planar.Lock2D(&mut start, &mut pitch).ok()?;
            let read = (!start.is_null())
                .then(|| usize::try_from(pitch).ok())
                .flatten()
                .filter(|&stride| stride >= layout.stored_width as usize)
                .and_then(|stride| {
                    let needed = nv12_bytes(stride, layout.stored_height)?;
                    let max_len = buffer.GetMaxLength().ok();
                    if max_len.is_some_and(|max| (max as usize) < needed) {
                        return None;
                    }
                    to_rgba(
                        std::slice::from_raw_parts(start, needed),
                        stride,
                        layout,
                        colour,
                    )
                });
            let _ = planar.Unlock2D();
            return read;
        }
        let mut start = std::ptr::null_mut();
        let mut length = 0u32;
        buffer.Lock(&mut start, None, Some(&mut length)).ok()?;
        let stride = layout.default_stride as usize;
        let read = (!start.is_null())
            .then(|| nv12_bytes(stride, layout.stored_height))
            .flatten()
            .filter(|&needed| (length as usize) >= needed)
            .and_then(|needed| {
                to_rgba(
                    std::slice::from_raw_parts(start, needed),
                    stride,
                    layout,
                    colour,
                )
            });
        let _ = buffer.Unlock();
        read
    }
}

/// NV12 as stored (`stored_height` luma rows of `stride` bytes, then the chroma rows) to the
/// RGBA of its shown part.
fn to_rgba(bytes: &[u8], stride: usize, layout: Layout, colour: Colour) -> Option<Vec<u8>> {
    let chroma_start = stride.checked_mul(layout.stored_height as usize)?;
    crate::nv12::to_rgba(&crate::nv12::Nv12 {
        width: layout.width,
        height: layout.height,
        y: bytes.get(..chroma_start)?,
        y_stride: stride,
        uv: bytes.get(chroma_start..)?,
        uv_stride: stride,
        matrix: colour.matrix,
        is_full_range: colour.is_full_range,
    })
}

#[cfg(test)]
mod tests {
    use super::{locked_2d_span, nv12_bytes, parse_default_stride, Layout};

    #[test]
    fn nv12_bytes_handles_odd_heights_and_rejects_overflow() {
        assert_eq!(nv12_bytes(16, 4), Some(16 * 6));
        // Odd height needs ceil(height / 2) chroma rows, not truncated height / 2.
        assert_eq!(nv12_bytes(16, 5), Some(16 * 8));
        assert_eq!(nv12_bytes(usize::MAX, 4), None);
    }

    #[test]
    fn default_stride_respects_signed_attribute_and_rejects_invalid_values() {
        assert_eq!(parse_default_stride(None, 64), Some(64));
        assert_eq!(parse_default_stride(Some(128), 64), Some(128));
        // Negative (bottom-up) stride encoded in UINT32 two's complement is rejected.
        assert_eq!(parse_default_stride(Some((-64i32) as u32), 64), None);
        // Stride smaller than stored width is rejected.
        assert_eq!(parse_default_stride(Some(32), 64), None);
    }

    #[test]
    fn locked_2d_span_rejects_null_negative_pitch_and_short_buffers() {
        let layout = Layout {
            stored_width: 16,
            stored_height: 5,
            default_stride: 32,
            width: 16,
            height: 5,
        };
        let buf = [0u8; 256];
        let base = buf.as_ptr();
        assert_eq!(
            locked_2d_span(std::ptr::null(), 32, base, 256, layout),
            None
        );
        assert_eq!(
            locked_2d_span(base, 32, std::ptr::null(), 256, layout),
            None
        );
        assert_eq!(locked_2d_span(base, -32, base, 256, layout), None);
        assert_eq!(locked_2d_span(base, 8, base, 256, layout), None);
        // Exact needed size for stride 32, height 5 is 32 * (5 + 3) = 256 bytes.
        assert_eq!(locked_2d_span(base, 32, base, 255, layout), None);
        assert_eq!(locked_2d_span(base, 32, base, 256, layout), Some((32, 256)));
        // Scanline0 offset inside buffer reduces available bytes.
        let shifted = unsafe { base.add(16) };
        assert_eq!(locked_2d_span(shifted, 32, base, 256, layout), None);
    }
}
