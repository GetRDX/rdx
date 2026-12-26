//! The codecs this computer decodes in hardware, bit (id − 1) for each, as the RDX app's
//! presenter reports them to a session: H.264 always, and HEVC, AV1 and HEVC 4:4:4 each where
//! the presenter's own rule finds a hardware decoder. `rdx viewer codec` and the interface list
//! only these, so the terminal offers what the app's Settings offer.
//!
//! On macOS the rule is the presenter's exactly: VideoToolbox's answer for HEVC, a hardware-required
//! AV1 Main 8-bit 4:2:0 session probe with an NV12 Metal/IOSurface output, and a hardware-required
//! HEVC Main 4:4:4 session probe with a 4:4:4 biplanar output (`'444v'` or `'x444'`). On Windows it is the presenter's
//! without its last step: the default adapter decodes the codec's D3D11 profile to its output
//! format (NV12/P010 for HEVC, NV12 for AV1, AYUV for HEVC 4:4:4), and a registered decoder of
//! it that works with Direct3D 11 is there (falling back to any output subtype for HEVC 4:4:4,
//! since some MFTs advertise AYUV dynamically via `GetOutputAvailableType`). The presenter also
//! opens that decoder on its device once; a decoder that is registered but fails to open is
//! listed here and not by the app, whose session then asks for Automatic. Elsewhere there is no
//! app, and H.264 alone.

/// Bit (id − 1) of H.264, HEVC, AV1 and HEVC 4:4:4, the presenters' `RDX_PRESENTER_CODEC_*`
/// (`RDX_FRAME_CODEC_*`) ids.
const H264: u32 = 1 << 0;
const HEVC: u32 = 1 << 1;
const AV1: u32 = 1 << 2;
const HEVC_444: u32 = 1 << 4;

/// The codecs a presenter may decode in hardware beside H.264.
#[derive(Clone, Copy)]
#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
enum Codec {
    Hevc,
    Av1,
    Hevc444,
}

/// What this computer decodes in hardware. It asks the system each time: a probe of a
/// moment, made only when a codec is shown or saved.
pub fn decodable() -> u32 {
    let hevc = if decodes(Codec::Hevc) { HEVC } else { 0 };
    let av1 = if decodes(Codec::Av1) { AV1 } else { 0 };
    let hevc_444 = if decodes(Codec::Hevc444) { HEVC_444 } else { 0 };
    H264 | hevc | av1 | hevc_444
}

#[cfg(target_os = "macos")]
fn decodes(codec: Codec) -> bool {
    match codec {
        // `kCMVideoCodecType_HEVC` (hvc1) and `kCMVideoCodecType_AV1` (av01).
        Codec::Hevc => macos_probe::hardware_decode_supported(u32::from_be_bytes(*b"hvc1")),
        Codec::Av1 => macos_probe::av1_supported(),
        Codec::Hevc444 => macos_probe::hevc_444_supported(),
    }
}

#[cfg(windows)]
fn decodes(codec: Codec) -> bool {
    windows_probe::adapter_decodes(codec) && windows_probe::has_decoder(codec)
}

#[cfg(not(any(target_os = "macos", windows)))]
fn decodes(_codec: Codec) -> bool {
    false
}

#[cfg(target_os = "macos")]
mod macos_probe {
    use std::ffi::{c_char, c_void};
    use std::ptr;

    type CFTypeRef = *const c_void;
    type OSStatus = i32;

    /// `kCFNumberSInt32Type`.
    const NUMBER_SINT32: isize = 3;

    /// `CFDictionaryKeyCallBacks`; only its address is taken.
    #[repr(C)]
    struct DictionaryKeyCallBacks {
        _fields: [usize; 6],
    }

    /// `CFDictionaryValueCallBacks`; only its address is taken.
    #[repr(C)]
    struct DictionaryValueCallBacks {
        _fields: [usize; 5],
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CFTypeRef;
        static kCFTypeDictionaryKeyCallBacks: DictionaryKeyCallBacks;
        static kCFTypeDictionaryValueCallBacks: DictionaryValueCallBacks;
        fn CFRelease(cf: CFTypeRef);
        fn CFDataCreate(allocator: CFTypeRef, bytes: *const u8, length: isize) -> CFTypeRef;
        fn CFStringCreateWithCString(
            allocator: CFTypeRef,
            text: *const c_char,
            encoding: u32,
        ) -> CFTypeRef;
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
    unsafe extern "C" {
        static kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms: CFTypeRef;
        fn CMVideoFormatDescriptionCreate(
            allocator: CFTypeRef,
            codec_type: u32,
            width: i32,
            height: i32,
            extensions: CFTypeRef,
            format_description_out: *mut CFTypeRef,
        ) -> OSStatus;
        fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
            allocator: CFTypeRef,
            parameter_set_count: usize,
            parameter_set_pointers: *const *const u8,
            parameter_set_sizes: *const usize,
            nal_unit_header_length: i32,
            extensions: CFTypeRef,
            format_description_out: *mut CFTypeRef,
        ) -> OSStatus;
    }

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        static kCVPixelBufferPixelFormatTypeKey: CFTypeRef;
        static kCVPixelBufferMetalCompatibilityKey: CFTypeRef;
        static kCVPixelBufferIOSurfacePropertiesKey: CFTypeRef;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        static kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder: CFTypeRef;
        fn VTIsHardwareDecodeSupported(codec_type: u32) -> u8;
        fn VTDecompressionSessionCreate(
            allocator: CFTypeRef,
            video_format_description: CFTypeRef,
            video_decoder_specification: CFTypeRef,
            destination_image_buffer_attributes: CFTypeRef,
            output_callback: *const c_void,
            decompression_session_out: *mut CFTypeRef,
        ) -> OSStatus;
        fn VTDecompressionSessionInvalidate(session: CFTypeRef);
    }

    /// A Core Foundation object created here, released on drop.
    struct Owned(CFTypeRef);

    impl Owned {
        fn new(object: CFTypeRef) -> Option<Self> {
            (!object.is_null()).then(|| Self(object))
        }
    }

    #[cfg(test)]
    #[test]
    fn owned_rejects_null_without_releasing_it() {
        assert!(Owned::new(ptr::null()).is_none());
    }

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: created by a CF/CM/VT Create call here and released once.
            unsafe { CFRelease(self.0) };
        }
    }

    /// A `VTDecompressionSessionRef` invalidated before its `CFRelease` on every exit path.
    struct OwnedSession(Owned);

    impl Drop for OwnedSession {
        fn drop(&mut self) {
            // SAFETY: `self.0.0` is a live session; invalidating precedes `Owned::drop`'s `CFRelease`.
            unsafe { VTDecompressionSessionInvalidate(self.0 .0) };
        }
    }

    pub(super) fn hardware_decode_supported(codec_type: u32) -> bool {
        // SAFETY: takes a codec type by value and only answers; any thread.
        unsafe { VTIsHardwareDecodeSupported(codec_type) != 0 }
    }

    fn hardware_session_supported(format: &Owned, pixel_formats: &[u32]) -> bool {
        // SAFETY: static CoreFoundation and VideoToolbox symbols, retained by CFDictionaryCreate.
        let Some(decoder) = Owned::new(unsafe {
            let keys = [kVTVideoDecoderSpecification_RequireHardwareAcceleratedVideoDecoder];
            let values = [kCFBooleanTrue];
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        }) else {
            return false;
        };
        // SAFETY: empty dictionary (`count == 0`, null key/value pointers permitted by CoreFoundation).
        let Some(empty) = Owned::new(unsafe {
            CFDictionaryCreate(
                ptr::null(),
                ptr::null(),
                ptr::null(),
                0,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        }) else {
            return false;
        };
        for &pixel_format in pixel_formats {
            let value = pixel_format as i32;
            // SAFETY: `value` is a live i32 for the duration of CFNumberCreate.
            let Some(number) = Owned::new(unsafe {
                CFNumberCreate(ptr::null(), NUMBER_SINT32, ptr::from_ref(&value).cast())
            }) else {
                continue;
            };
            // SAFETY: keys and values are live CF objects for the call, which retains them.
            let Some(output) = Owned::new(unsafe {
                let keys = [
                    kCVPixelBufferPixelFormatTypeKey,
                    kCVPixelBufferMetalCompatibilityKey,
                    kCVPixelBufferIOSurfacePropertiesKey,
                ];
                let values = [number.0, kCFBooleanTrue, empty.0];
                CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    3,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                )
            }) else {
                continue;
            };
            let mut raw_session = ptr::null();
            // SAFETY: `format`, `decoder`, and `output` are live CF objects; no output callback is used.
            let status = unsafe {
                VTDecompressionSessionCreate(
                    ptr::null(),
                    format.0,
                    decoder.0,
                    output.0,
                    ptr::null(),
                    &mut raw_session,
                )
            };
            let session = Owned::new(raw_session).map(OwnedSession);
            if status == 0 && session.is_some() {
                return true;
            }
        }
        false
    }

    pub(super) fn av1_supported() -> bool {
        const AV1: u32 = u32::from_be_bytes(*b"av01");
        if !hardware_decode_supported(AV1) {
            return false;
        }
        // AV1-ISOBMFF av1C derived from the presenter's real baseline fixture sequence header.
        const AV1C: [u8; 17] = [
            0x81, 0x00, 0x0c, 0x00, 0x0a, 0x0b, 0x00, 0x00, 0x00, 0x03, 0xbf, 0xfc, 0x79, 0xb5,
            0xf2, 0x00, 0x80,
        ];
        const UTF8: u32 = 0x0800_0100;
        // SAFETY: the bytes and terminated ASCII string remain live for their Create calls.
        let (Some(record), Some(name)) = (
            unsafe {
                Owned::new(CFDataCreate(
                    ptr::null(),
                    AV1C.as_ptr(),
                    AV1C.len() as isize,
                ))
            },
            unsafe {
                Owned::new(CFStringCreateWithCString(
                    ptr::null(),
                    c"av1C".as_ptr(),
                    UTF8,
                ))
            },
        ) else {
            return false;
        };
        // SAFETY: the key and value are live CF objects retained by the created dictionaries.
        let Some(atoms) = Owned::new(unsafe {
            let keys = [name.0];
            let values = [record.0];
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        }) else {
            return false;
        };
        // SAFETY: the static extension key and `atoms` are live and retained by the dictionary.
        let Some(extensions) = Owned::new(unsafe {
            let keys = [kCMFormatDescriptionExtension_SampleDescriptionExtensionAtoms];
            let values = [atoms.0];
            CFDictionaryCreate(
                ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                1,
                &raw const kCFTypeDictionaryKeyCallBacks,
                &raw const kCFTypeDictionaryValueCallBacks,
            )
        }) else {
            return false;
        };
        let mut raw_format = ptr::null();
        // SAFETY: `extensions` is live for the call and the output points to a live local.
        let status = unsafe {
            CMVideoFormatDescriptionCreate(
                ptr::null(),
                AV1,
                256,
                144,
                extensions.0,
                &mut raw_format,
            )
        };
        let format = Owned::new(raw_format);
        let Some(format) = format.filter(|_| status == 0) else {
            return false;
        };
        hardware_session_supported(&format, &[u32::from_be_bytes(*b"420v")])
    }

    /// Matches `HardwareHevc444Supported()` in `native/presenter/src/direct-presenter.mm`:
    /// probes whether VideoToolbox can create a hardware-accelerated HEVC Main 4:4:4 (8-bit,
    /// `chroma_format_idc = 3`) decompression session with a 4:4:4 biplanar Metal/IOSurface output.
    pub(super) fn hevc_444_supported() -> bool {
        if !hardware_decode_supported(u32::from_be_bytes(*b"hvc1")) {
            return false;
        }
        // Minimal compliant H.265 Main 4:4:4 (RExt, profile_idc=4, Level 3.1, 256x256, 8-bit 4:4:4)
        // VPS/SPS/PPS.
        const VPS: [u8; 22] = [
            0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0xbe, 0x08,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x5d, 0x2c, 0x09,
        ];
        const SPS: [u8; 27] = [
            0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0xbe, 0x08, 0x00, 0x00, 0x03,
            0x00, 0x00, 0x5d, 0x90, 0x01, 0x01, 0x00, 0x80, 0xb2, 0x97, 0x25, 0xe1, 0x04,
        ];
        const PPS: [u8; 6] = [0x44, 0x01, 0xc0, 0x71, 0x81, 0x12];

        let sets = [VPS.as_ptr(), SPS.as_ptr(), PPS.as_ptr()];
        let sizes = [VPS.len(), SPS.len(), PPS.len()];
        let mut raw_format = ptr::null();
        // SAFETY: three parameter sets whose pointers remain valid for the duration of the call.
        let status = unsafe {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                ptr::null(),
                sets.len(),
                sets.as_ptr(),
                sizes.as_ptr(),
                4,
                ptr::null(),
                &mut raw_format,
            )
        };
        let format = Owned::new(raw_format);
        let Some(format) = format.filter(|_| status == 0) else {
            return false;
        };

        // '444v' (8-bit 4:4:4 biplanar), falling back to 'x444' (10-bit 4:4:4 biplanar).
        const FORMATS: [u32; 2] = [u32::from_be_bytes(*b"444v"), u32::from_be_bytes(*b"x444")];
        hardware_session_supported(&format, &FORMATS)
    }
}

#[cfg(windows)]
mod windows_probe {
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Device, ID3D11VideoDevice, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
        D3D11_SDK_VERSION,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT, DXGI_FORMAT_AYUV, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFTransform, MFMediaType_Video, MFTEnumEx, MFVideoFormat_AV1,
        MFVideoFormat_AYUV, MFVideoFormat_HEVC, MFVideoFormat_NV12, MFT_CATEGORY_VIDEO_DECODER,
        MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
        MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MF_SA_D3D11_AWARE,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_MULTITHREADED,
    };
    use windows_core::{Interface, GUID};

    use super::Codec;

    /// `D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10` (`d3d11.h`, `kHevcVldMain10` in
    /// `windows-dm-decoder.cc`).
    const HEVC_VLD_MAIN10: GUID = GUID::from_u128(0x107a_f0e0_ef1a_4d19_aba8_67a1_6307_3d13);
    /// `DXVA_ModeHEVC_VLD_Main444` (`dxva.h`, `kHevcVldMain444` in `windows-dm-decoder.cc`).
    const HEVC_VLD_MAIN444: GUID = GUID::from_u128(0x4008_018f_f537_4b36_98cf_61af_8a2c_1a33);

    /// The D3D11 decoder profiles and DXGI output formats accepted for `codec`
    /// (`DecodesInHardware` in `native/presenter/windows/src/windows-dm-decoder.cc`).
    fn profiles(codec: Codec) -> &'static [(GUID, DXGI_FORMAT)] {
        match codec {
            Codec::Hevc => &[
                (D3D11_DECODER_PROFILE_HEVC_VLD_MAIN, DXGI_FORMAT_NV12),
                (HEVC_VLD_MAIN10, DXGI_FORMAT_P010),
            ],
            Codec::Av1 => &[(D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, DXGI_FORMAT_NV12)],
            Codec::Hevc444 => &[(HEVC_VLD_MAIN444, DXGI_FORMAT_AYUV)],
        }
    }

    /// The Media Foundation input and preferred output subtypes for `codec`.
    fn subtypes(codec: Codec) -> (GUID, GUID) {
        match codec {
            Codec::Hevc => (MFVideoFormat_HEVC, MFVideoFormat_NV12),
            Codec::Av1 => (MFVideoFormat_AV1, MFVideoFormat_NV12),
            Codec::Hevc444 => (MFVideoFormat_HEVC, MFVideoFormat_AYUV),
        }
    }

    /// Whether the default hardware adapter decodes any of `codec`'s accepted D3D11 profiles to
    /// its corresponding DXGI output format.
    pub(super) fn adapter_decodes(codec: Codec) -> bool {
        let wanted = profiles(codec);
        let mut device: Option<ID3D11Device> = None;
        // SAFETY: makes a device and nothing else; the out parameter is a live local.
        let made = unsafe {
            D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        let Some(video) = made
            .ok()
            .and(device)
            .and_then(|device| device.cast::<ID3D11VideoDevice>().ok())
        else {
            return false;
        };
        // SAFETY: the video device is live for these calls, and the profile is a live local.
        unsafe {
            (0..video.GetVideoDecoderProfileCount())
                .filter_map(|index| video.GetVideoDecoderProfile(index).ok())
                .any(|profile| {
                    wanted.iter().any(|&(wanted_profile, format)| {
                        profile == wanted_profile
                            && video
                                .CheckVideoDecoderFormat(&profile, format)
                                .is_ok_and(|supported| supported.as_bool())
                    })
                })
        }
    }

    /// Whether a registered synchronous, asynchronous or hardware decoder takes `codec` to its
    /// output format and works with Direct3D 11, the presenter's kind; each one made to ask is
    /// shut down again.
    pub(super) fn has_decoder(codec: Codec) -> bool {
        let (input, output) = subtypes(codec);
        let any_d3d11_aware = |activates: Vec<IMFActivate>| {
            activates.iter().any(|activate| {
                // SAFETY: the activation object is live; the decoder made from it is let go
                // through it.
                unsafe {
                    let aware = activate
                        .ActivateObject::<IMFTransform>()
                        .and_then(|decoder| decoder.GetAttributes())
                        .and_then(|attributes| attributes.GetUINT32(&MF_SA_D3D11_AWARE))
                        .is_ok_and(|value| value != 0);
                    let _ = activate.ShutdownObject();
                    aware
                }
            })
        };
        // SAFETY: balanced below when it succeeded; a thread that already has COM keeps it.
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let found = any_d3d11_aware(registered_decoders(input, Some(output)))
            || (output != MFVideoFormat_NV12 && any_d3d11_aware(registered_decoders(input, None)));
        if com.is_ok() {
            // SAFETY: balances the successful CoInitializeEx above, on the same thread.
            unsafe { CoUninitialize() };
        }
        found
    }

    fn registered_decoders(subtype: GUID, output_subtype: Option<GUID>) -> Vec<IMFActivate> {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let output = output_subtype.map(|guid_subtype| MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: guid_subtype,
        });
        let flags = MFT_ENUM_FLAG_SYNCMFT
            | MFT_ENUM_FLAG_ASYNCMFT
            | MFT_ENUM_FLAG_HARDWARE
            | MFT_ENUM_FLAG_SORTANDFILTER;
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: the type infos and out parameters are live locals.
        let listed = unsafe {
            match output.as_ref() {
                Some(output) => MFTEnumEx(
                    MFT_CATEGORY_VIDEO_DECODER,
                    flags,
                    Some(&input),
                    Some(output),
                    &mut activates,
                    &mut count,
                ),
                None => MFTEnumEx(
                    MFT_CATEGORY_VIDEO_DECODER,
                    flags,
                    Some(&input),
                    None,
                    &mut activates,
                    &mut count,
                ),
            }
        };
        if listed.is_err() || activates.is_null() {
            return Vec::new();
        }
        // SAFETY: MFTEnumEx gave `count` owned references in one CoTaskMemAlloc'd array;
        // each is moved out once, and the array is freed once.
        unsafe {
            let found = (0..count as usize)
                .filter_map(|index| activates.add(index).read())
                .collect();
            CoTaskMemFree(Some(activates.cast_const().cast()));
            found
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdx_devices::settings::{codec_choices, CodecChoice};

    /// Each hardware bit matches the shared `rdx_devices::settings` wire-id bit (`1 << (id - 1)`),
    /// including HEVC 4:4:4 at bit 4 (wire id 5), and `decodable()` always includes H.264 with no
    /// unknown bits set.
    #[test]
    fn decodable_bits_match_settings_wire_ids_and_live_probe_succeeds() {
        assert_eq!(
            codec_choices(H264 | HEVC | AV1 | HEVC_444),
            CodecChoice::ALL
        );
        assert_eq!(
            codec_choices(H264 | HEVC_444),
            [
                CodecChoice::Automatic,
                CodecChoice::Hevc444,
                CodecChoice::H264
            ]
        );
        let probed = decodable();
        assert_ne!(probed & H264, 0, "H.264 is always decodable");
        assert_eq!(
            probed & !(H264 | HEVC | AV1 | HEVC_444),
            0,
            "unexpected codec bits in {probed:#x}"
        );
    }
}
