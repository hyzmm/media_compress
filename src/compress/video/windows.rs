use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use super::frame_rate::{ceil_fps, frame_duration_100ns};
use super::rgb;
use super::windows_sample::{classify_read_sample, ReadSampleAction};
use super::{
    compute_video_target_dimensions, H264Target, VideoCompressOptions, VideoFormat, VideoInfo,
};
use crate::error::Error;

// ---------------------------------------------------------------------------
// Windows-only scalar types
// ---------------------------------------------------------------------------

type HRESULT = i32;

const S_OK: HRESULT = 0;

/// MF_E_TOPO_CODEC_NOT_FOUND: no suitable transform found to encode/decode.
const MF_E_TOPO_CODEC_NOT_FOUND: HRESULT = 0xC00D5212u32 as i32;

const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_FULL: u32 = 0;

/// MF_SOURCE_READER_FIRST_VIDEO_STREAM / _FIRST_AUDIO_STREAM.
const MF_SOURCE_READER_FIRST_VIDEO_STREAM: u32 = 0xFFFF_FFFC;
const MF_SOURCE_READER_FIRST_AUDIO_STREAM: u32 = 0xFFFF_FFFD;
/// Presentation-descriptor attributes such as MF_PD_DURATION belong to the
/// media source, not to any single stream.
const MF_SOURCE_READER_MEDIASOURCE: u32 = 0xFFFF_FFFF;

/// MFVideoInterlace_Progressive.
const MF_VIDEO_INTERLACE_PROGRESSIVE: u32 = 2;

const AUDIO_SAMPLE_RATE: u32 = 44100;
const AUDIO_CHANNELS: u32 = 2;
const AUDIO_BITS_PER_SAMPLE: u32 = 16;
const AUDIO_BLOCK_ALIGNMENT: u32 = 4; // channels * bits_per_sample / 8
const AUDIO_BITRATE_BPS: u32 = 128_000;
const DEFAULT_FRAME_RATE: u32 = 30;

// ---------------------------------------------------------------------------
// GUID
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct GUID {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

/// Subtype / major-type GUIDs follow the FOURCC pattern
/// `XXXXXXXX-0000-0010-8000-00AA00389B71`.
const fn fourcc_guid(dword: u32) -> GUID {
    GUID {
        data1: dword,
        data2: 0,
        data3: 0x10,
        data4: [0x80, 0x00, 0x00, 0xaa, 0x00, 0x38, 0x9b, 0x71],
    }
}

/// MFMediaType_Video ("vids").
const MF_MEDIA_TYPE_VIDEO: GUID = fourcc_guid(0x7364_6976);
/// MFMediaType_Audio ("auds").
const MF_MEDIA_TYPE_AUDIO: GUID = fourcc_guid(0x7364_7561);
/// MFVideoFormat_H264 ('H264').
const MF_VIDEO_FORMAT_H264: GUID = fourcc_guid(0x3436_3248);
/// MFVideoFormat_RGB32 (D3DFMT_X8R8G8B8 = 22).
const MF_VIDEO_FORMAT_RGB32: GUID = fourcc_guid(0x0000_0016);
/// MFVideoFormat_NV12 ('NV12').
const MF_VIDEO_FORMAT_NV12: GUID = fourcc_guid(0x3231_564e);
/// MFAudioFormat_AAC (WAVE_FORMAT_MPEG_HEAAC = 0x1610).
const MF_AUDIO_FORMAT_AAC: GUID = fourcc_guid(0x0000_1610);
/// MFAudioFormat_PCM (WAVE_FORMAT_PCM = 1).
const MF_AUDIO_FORMAT_PCM: GUID = fourcc_guid(0x0000_0001);

// Source reader attribute (defined in mfreadwrite.h). Without it the source
// reader refuses non-native output types such as RGB32 with
// MF_E_INVALIDMEDIATYPE (0xC00D36B4), because it will not insert the Video
// Processor MFT on its own.
const MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING: GUID = GUID {
    data1: 0xfb394f3d,
    data2: 0xccf1,
    data3: 0x42ee,
    data4: [0xbb, 0xb3, 0xf9, 0xb8, 0x45, 0xd5, 0x68, 0x1d],
};

// Media type attribute GUIDs (defined in mfapi.h).
const MF_MT_MAJOR_TYPE: GUID = GUID {
    data1: 0x48eba18e,
    data2: 0xf8c9,
    data3: 0x4687,
    data4: [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f],
};
const MF_MT_SUBTYPE: GUID = GUID {
    data1: 0xf7e34c9a,
    data2: 0x42e8,
    data3: 0x4714,
    data4: [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5],
};
const MF_MT_FRAME_SIZE: GUID = GUID {
    data1: 0x1652c33d,
    data2: 0xd6b2,
    data3: 0x4012,
    data4: [0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d],
};
const MF_MT_FRAME_RATE: GUID = GUID {
    data1: 0xc459a2e8,
    data2: 0x3d2c,
    data3: 0x4e44,
    data4: [0xb1, 0x32, 0xfe, 0xe5, 0x15, 0x6c, 0x7b, 0xb0],
};
const MF_MT_PIXEL_ASPECT_RATIO: GUID = GUID {
    data1: 0xc6376a1e,
    data2: 0x8d0a,
    data3: 0x4027,
    data4: [0xbe, 0x45, 0x6d, 0x9a, 0x0a, 0xd3, 0x9b, 0xb6],
};
const MF_MT_INTERLACE_MODE: GUID = GUID {
    data1: 0xe2724bb8,
    data2: 0xe676,
    data3: 0x4806,
    data4: [0xb4, 0xb2, 0xa8, 0xd6, 0xef, 0xb4, 0x4c, 0xcd],
};
const MF_MT_AVG_BITRATE: GUID = GUID {
    data1: 0x20332624,
    data2: 0xfb0d,
    data3: 0x4d9e,
    data4: [0xbd, 0x0d, 0xcb, 0xf6, 0x78, 0x6c, 0x10, 0x2e],
};
const MF_MT_DEFAULT_STRIDE: GUID = GUID {
    data1: 0x644b4e48,
    data2: 0x1e02,
    data3: 0x4516,
    data4: [0xb0, 0xeb, 0xc0, 0x1c, 0xa9, 0xd4, 0x9a, 0xc6],
};
const MF_MT_AUDIO_NUM_CHANNELS: GUID = GUID {
    data1: 0x37e48bf5,
    data2: 0x645e,
    data3: 0x4c5b,
    data4: [0x89, 0xde, 0xad, 0xa9, 0xe2, 0x9b, 0x69, 0x6a],
};
const MF_MT_AUDIO_SAMPLES_PER_SECOND: GUID = GUID {
    data1: 0x5faeeae7,
    data2: 0x0290,
    data3: 0x4c31,
    data4: [0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d, 0x9d, 0xba],
};
const MF_MT_AUDIO_BLOCK_ALIGNMENT: GUID = GUID {
    data1: 0x322de230,
    data2: 0x9eeb,
    data3: 0x43bd,
    data4: [0xab, 0x7a, 0xff, 0x41, 0x22, 0x51, 0x54, 0x1d],
};
const MF_MT_AUDIO_AVG_BYTES_PER_SECOND: GUID = GUID {
    data1: 0x1aab75c8,
    data2: 0xcfef,
    data3: 0x451c,
    data4: [0xab, 0x95, 0xac, 0x03, 0x4b, 0x8e, 0x17, 0x31],
};
const MF_MT_AUDIO_BITS_PER_SAMPLE: GUID = GUID {
    data1: 0xf2deb57f,
    data2: 0x40fa,
    data3: 0x4764,
    data4: [0xaa, 0x33, 0xed, 0x4f, 0x2d, 0x1f, 0xf6, 0x69],
};
const MF_MT_YUV_MATRIX: GUID = GUID {
    data1: 0x3e23d450,
    data2: 0x2c75,
    data3: 0x4d25,
    data4: [0xa0, 0x0e, 0xb9, 0x16, 0x70, 0xd1, 0x23, 0x27],
};
const MF_MT_VIDEO_NOMINAL_RANGE: GUID = GUID {
    data1: 0xc21b8ee5,
    data2: 0xb956,
    data3: 0x4071,
    data4: [0x8d, 0xaf, 0x32, 0x5e, 0xdf, 0x5c, 0xab, 0x11],
};
/// MF_MT_VIDEO_ROTATION: how far the content was rotated counter-clockwise
/// (0 / 90 / 180 / 270 degrees). Displaying it upright requires rotating the
/// decoded frame clockwise by the same angle.
const MF_MT_VIDEO_ROTATION: GUID = GUID {
    data1: 0xc380_465d,
    data2: 0x2271,
    data3: 0x428c,
    data4: [0x9b, 0x83, 0xec, 0xea, 0x3b, 0x4a, 0x85, 0xc1],
};

// MFVideoTransferMatrix_* (mfobjects.h).
const MF_VIDEO_TRANSFER_MATRIX_BT601: u32 = 2;
const MF_VIDEO_TRANSFER_MATRIX_BT709: u32 = 1;
// MFNominalRange_0_255 (mfobjects.h). 16_235 and Unknown both mean video range.
const MF_NOMINAL_RANGE_0_255: u32 = 1;

// ---------------------------------------------------------------------------
// COM vtable helpers
// ---------------------------------------------------------------------------

#[repr(C)]
struct IUnknown {
    vtable: *const *const c_void,
}

macro_rules! com_call {
    ($iface:expr, $slot:expr, $fn_ty:ty $(, $arg:expr)*) => {{
        let this = $iface as *mut IUnknown;
        let vtbl = (*this).vtable;
        let fn_ptr = *vtbl.add($slot);
        let f: $fn_ty = std::mem::transmute(fn_ptr);
        f(this as *mut c_void $(, $arg)*)
    }};
}

// IUnknown slot 2 = Release.
unsafe fn release_com(p: *mut c_void) {
    if !p.is_null() {
        com_call!(p, 2, unsafe extern "system" fn(*mut c_void) -> u32);
    }
}

/// Owned Media Foundation sample.
///
/// `IMFSample` is a reference-counted COM object. Holding it in this guard
/// means an early return in the pump loop releases every sample that was
/// already pulled from the source reader, instead of leaking it when a later
/// write fails.
struct OwnedSample(*mut c_void);

impl OwnedSample {
    fn new(sample: *mut c_void) -> Option<Self> {
        (!sample.is_null()).then_some(Self(sample))
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for OwnedSample {
    fn drop(&mut self) {
        unsafe { release_com(self.0) };
    }
}

// ---------------------------------------------------------------------------
// FFI — Media Foundation free functions
// ---------------------------------------------------------------------------

#[link(name = "mfplat")]
extern "system" {
    fn MFStartup(version: u32, flags: u32) -> HRESULT;
    fn MFCreateAttributes(pp_attributes: *mut *mut c_void, initial_size: u32) -> HRESULT;
    fn MFCreateMediaType(pp_mt: *mut *mut c_void) -> HRESULT;
    fn MFCreateMemoryBuffer(max_length: u32, pp_buffer: *mut *mut c_void) -> HRESULT;
    fn MFCreateSample(pp_sample: *mut *mut c_void) -> HRESULT;
}

#[link(name = "mfreadwrite")]
extern "system" {
    fn MFCreateSourceReaderFromURL(
        url: *const u16,
        attrs: *mut c_void,
        pp_reader: *mut *mut c_void,
    ) -> HRESULT;
    fn MFCreateSinkWriterFromURL(
        url: *const u16,
        byte_stream: *mut c_void,
        attrs: *mut c_void,
        pp_writer: *mut *mut c_void,
    ) -> HRESULT;
}

// ---------------------------------------------------------------------------
// Attribute helpers (IMFMediaType inherits IMFAttributes)
// ---------------------------------------------------------------------------

// IMFAttributes vtable slots, counted from the interface returned by
// `offsetof(IMFAttributesVtbl, ...) / sizeof(void*)` in the Windows SDK
// (mfobjects.h): GetUINT32=7, GetUINT64=8, GetGUID=10, SetUINT32=21,
// SetUINT64=22, SetGUID=24.
unsafe fn attr_set_guid(p: *mut c_void, key: &GUID, value: &GUID) -> HRESULT {
    com_call!(
        p,
        24,
        unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID) -> HRESULT,
        key,
        value
    )
}

unsafe fn attr_set_u32(p: *mut c_void, key: &GUID, value: u32) -> HRESULT {
    com_call!(
        p,
        21,
        unsafe extern "system" fn(*mut c_void, *const GUID, u32) -> HRESULT,
        key,
        value
    )
}

unsafe fn attr_set_u64(p: *mut c_void, key: &GUID, value: u64) -> HRESULT {
    com_call!(
        p,
        22,
        unsafe extern "system" fn(*mut c_void, *const GUID, u64) -> HRESULT,
        key,
        value
    )
}

unsafe fn attr_get_u64(p: *mut c_void, key: &GUID) -> Result<u64, HRESULT> {
    let mut v: u64 = 0;
    let hr = com_call!(
        p,
        8,
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut u64) -> HRESULT,
        key,
        &mut v
    );
    if hr == S_OK {
        Ok(v)
    } else {
        Err(hr)
    }
}

unsafe fn attr_get_u32(p: *mut c_void, key: &GUID) -> Result<u32, HRESULT> {
    let mut v: u32 = 0;
    let hr = com_call!(
        p,
        7,
        unsafe extern "system" fn(*mut c_void, *const GUID, *mut u32) -> HRESULT,
        key,
        &mut v
    );
    if hr == S_OK {
        Ok(v)
    } else {
        Err(hr)
    }
}

// MF_MT_FRAME_SIZE / MF_MT_FRAME_RATE / MF_MT_PIXEL_ASPECT_RATIO are packed
// UINT64 values. Following `Pack2UINT32AsUINT64` in mfapi.h, the FIRST value
// (width / numerator) goes in the HIGH 32 bits and the second (height /
// denominator) in the low 32 bits:
//   MFSetAttributeSize(mt, key, w, h)   -> (w << 32) | h
//   MFSetAttributeRatio(mt, key, n, d)  -> (n << 32) | d
// The MFSetAttributeSize / MFGetAttributeSize / ... helpers are inline
// wrappers over SetUINT64 / GetUINT64 in mfapi.h, NOT exported from
// mfplat.dll, so reimplement the packing here.

/// Pack a frame size the way `MFSetAttributeSize` does.
fn pack_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | height as u64
}

/// Inverse of [`pack_size`].
fn unpack_size(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, value as u32)
}

/// Pack a ratio the way `MFSetAttributeRatio` does.
fn pack_ratio(numerator: u32, denominator: u32) -> u64 {
    ((numerator as u64) << 32) | denominator as u64
}

/// Inverse of [`pack_ratio`].
fn unpack_ratio(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, value as u32)
}

unsafe fn attr_set_size(p: *mut c_void, key: &GUID, w: u32, h: u32) -> HRESULT {
    attr_set_u64(p, key, pack_size(w, h))
}

unsafe fn attr_set_ratio(p: *mut c_void, key: &GUID, num: u32, den: u32) -> HRESULT {
    attr_set_u64(p, key, pack_ratio(num, den))
}

unsafe fn attr_get_size(p: *mut c_void, key: &GUID) -> Result<(u32, u32), HRESULT> {
    attr_get_u64(p, key).map(unpack_size)
}

unsafe fn attr_get_ratio(p: *mut c_void, key: &GUID) -> Result<(u32, u32), HRESULT> {
    attr_get_u64(p, key).map(unpack_ratio)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn hres_ok(hr: HRESULT) -> bool {
    hr == S_OK
}

fn err_decode(context: &str, hr: HRESULT) -> Error {
    if hr == MF_E_TOPO_CODEC_NOT_FOUND {
        Error::PlatformNotSupported(format!("{context}: codec not found"))
    } else {
        Error::DecodeError(format!("{context}: 0x{:08x}", hr as u32))
    }
}

fn err_encode(context: &str, hr: HRESULT) -> Error {
    if hr == MF_E_TOPO_CODEC_NOT_FOUND {
        Error::PlatformNotSupported(format!("{context}: codec not found"))
    } else {
        Error::EncodeError(format!("{context}: 0x{:08x}", hr as u32))
    }
}

/// Null-terminated UTF-16 path (LPCWSTR) for the MF URL APIs.
fn wide_path(path: &Path) -> Vec<u16> {
    let mut v: Vec<u16> = path.as_os_str().encode_wide().collect();
    v.push(0);
    v
}

fn unique_temp_path(ext: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "media_compress_{}_{}.{}",
        std::process::id(),
        nanos,
        ext
    ))
}

fn detected_extension(input: &[u8]) -> &'static str {
    match VideoFormat::detect(input) {
        Some(VideoFormat::QuickTime) => "mov",
        Some(VideoFormat::Webm) => "webm",
        Some(VideoFormat::Avi) => "avi",
        _ => "mp4",
    }
}

unsafe fn new_media_type() -> Result<*mut c_void, Error> {
    let mut mt: *mut c_void = std::ptr::null_mut();
    let hr = MFCreateMediaType(&mut mt);
    if !hres_ok(hr) || mt.is_null() {
        return Err(err_encode("MFCreateMediaType", hr));
    }
    Ok(mt)
}

/// Attributes for the fallback Video Processor pipeline.
///
/// `MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING` makes the source reader insert
/// the Video Processor MFT, which converts the decoder's P010/NV12 output to
/// the RGB32 type this backend asks for. It is only used when the decoder's
/// native output cannot be recognised (10-bit sources and the like); without
/// it `SetCurrentMediaType` fails with `MF_E_INVALIDMEDIATYPE` (0xC00D36B4).
unsafe fn source_reader_attributes() -> Result<*mut c_void, Error> {
    let mut attrs: *mut c_void = std::ptr::null_mut();
    let hr = MFCreateAttributes(&mut attrs, 1);
    if !hres_ok(hr) || attrs.is_null() {
        return Err(err_decode("MFCreateAttributes", hr));
    }
    let hr = attr_set_u32(attrs, &MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
    if !hres_ok(hr) {
        release_com(attrs);
        return Err(err_decode(
            "set MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING",
            hr,
        ));
    }
    Ok(attrs)
}

/// Media type for decoding video as RGB32 at the source resolution.
unsafe fn source_rgb32_type(src_w: u32, src_h: u32) -> Result<*mut c_void, Error> {
    let mt = new_media_type()?;
    let r = (|| {
        if !hres_ok(attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)) {
            return Err(err_decode("set MF_MT_MAJOR_TYPE", -1));
        }
        if !hres_ok(attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_RGB32)) {
            return Err(err_decode("set MF_MT_SUBTYPE (RGB32)", -1));
        }
        if !hres_ok(attr_set_size(mt, &MF_MT_FRAME_SIZE, src_w, src_h)) {
            return Err(err_decode("set MF_MT_FRAME_SIZE", -1));
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(mt),
        Err(e) => {
            release_com(mt);
            Err(e)
        }
    }
}

/// Media type for decoding video as NV12 at the source resolution.
unsafe fn source_nv12_type(src_w: u32, src_h: u32) -> Result<*mut c_void, Error> {
    let mt = new_media_type()?;
    let r = (|| {
        if !hres_ok(attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)) {
            return Err(err_decode("set MF_MT_MAJOR_TYPE", -1));
        }
        if !hres_ok(attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_NV12)) {
            return Err(err_decode("set MF_MT_SUBTYPE (NV12)", -1));
        }
        if !hres_ok(attr_set_size(mt, &MF_MT_FRAME_SIZE, src_w, src_h)) {
            return Err(err_decode("set MF_MT_FRAME_SIZE", -1));
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(mt),
        Err(e) => {
            release_com(mt);
            Err(e)
        }
    }
}

/// Media type for decoding audio as 16-bit stereo PCM at 44.1 kHz.
unsafe fn source_pcm_type() -> Result<*mut c_void, Error> {
    let mt = new_media_type()?;
    let r = (|| {
        if !hres_ok(attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_AUDIO)) {
            return Err(err_decode("set MF_MT_MAJOR_TYPE (audio)", -1));
        }
        if !hres_ok(attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_PCM)) {
            return Err(err_decode("set MF_MT_SUBTYPE (PCM)", -1));
        }
        if !hres_ok(attr_set_u32(mt, &MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)) {
            return Err(err_decode("set MF_MT_AUDIO_NUM_CHANNELS", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_SAMPLES_PER_SECOND,
            AUDIO_SAMPLE_RATE,
        )) {
            return Err(err_decode("set MF_MT_AUDIO_SAMPLES_PER_SECOND", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_BITS_PER_SAMPLE,
            AUDIO_BITS_PER_SAMPLE,
        )) {
            return Err(err_decode("set MF_MT_AUDIO_BITS_PER_SAMPLE", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_BLOCK_ALIGNMENT,
            AUDIO_BLOCK_ALIGNMENT,
        )) {
            return Err(err_decode("set MF_MT_AUDIO_BLOCK_ALIGNMENT", -1));
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(mt),
        Err(e) => {
            release_com(mt);
            Err(e)
        }
    }
}

/// Sink writer output type: H.264 at target dimensions and bitrate.
unsafe fn h264_output_type(
    w: u32,
    h: u32,
    bitrate_bps: u32,
    fps_num: u32,
    fps_den: u32,
) -> Result<*mut c_void, Error> {
    let mt = new_media_type()?;
    let r = (|| {
        if !hres_ok(attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)) {
            return Err(err_encode("set MF_MT_MAJOR_TYPE", -1));
        }
        if !hres_ok(attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_H264)) {
            return Err(err_encode("set MF_MT_SUBTYPE (H264)", -1));
        }
        if !hres_ok(attr_set_size(mt, &MF_MT_FRAME_SIZE, w, h)) {
            return Err(err_encode("set MF_MT_FRAME_SIZE", -1));
        }
        if !hres_ok(attr_set_u32(mt, &MF_MT_AVG_BITRATE, bitrate_bps)) {
            return Err(err_encode("set MF_MT_AVG_BITRATE", -1));
        }
        if !hres_ok(attr_set_ratio(mt, &MF_MT_FRAME_RATE, fps_num, fps_den)) {
            return Err(err_encode("set MF_MT_FRAME_RATE", -1));
        }
        if !hres_ok(attr_set_ratio(mt, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)) {
            return Err(err_encode("set MF_MT_PIXEL_ASPECT_RATIO", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_INTERLACE_MODE,
            MF_VIDEO_INTERLACE_PROGRESSIVE,
        )) {
            return Err(err_encode("set MF_MT_INTERLACE_MODE", -1));
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(mt),
        Err(e) => {
            release_com(mt);
            Err(e)
        }
    }
}

/// Sink writer input type: RGB32 at target dimensions.
unsafe fn rgb32_input_type(
    w: u32,
    h: u32,
    fps_num: u32,
    fps_den: u32,
) -> Result<*mut c_void, Error> {
    let mt = new_media_type()?;
    let r = (|| {
        if !hres_ok(attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_VIDEO)) {
            return Err(err_encode("set MF_MT_MAJOR_TYPE", -1));
        }
        if !hres_ok(attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_VIDEO_FORMAT_RGB32)) {
            return Err(err_encode("set MF_MT_SUBTYPE (RGB32)", -1));
        }
        if !hres_ok(attr_set_size(mt, &MF_MT_FRAME_SIZE, w, h)) {
            return Err(err_encode("set MF_MT_FRAME_SIZE", -1));
        }
        if !hres_ok(attr_set_ratio(mt, &MF_MT_FRAME_RATE, fps_num, fps_den)) {
            return Err(err_encode("set MF_MT_FRAME_RATE", -1));
        }
        if !hres_ok(attr_set_ratio(mt, &MF_MT_PIXEL_ASPECT_RATIO, 1, 1)) {
            return Err(err_encode("set MF_MT_PIXEL_ASPECT_RATIO", -1));
        }
        if !hres_ok(attr_set_u32(mt, &MF_MT_DEFAULT_STRIDE, w * 4)) {
            return Err(err_encode("set MF_MT_DEFAULT_STRIDE", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_INTERLACE_MODE,
            MF_VIDEO_INTERLACE_PROGRESSIVE,
        )) {
            return Err(err_encode("set MF_MT_INTERLACE_MODE", -1));
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(mt),
        Err(e) => {
            release_com(mt);
            Err(e)
        }
    }
}

/// Sink writer output type: AAC stereo at 44.1 kHz / 128 kbps.
unsafe fn aac_output_type() -> Result<*mut c_void, Error> {
    let mt = new_media_type()?;
    let r = (|| {
        if !hres_ok(attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_AUDIO)) {
            return Err(err_encode("set MF_MT_MAJOR_TYPE (audio)", -1));
        }
        if !hres_ok(attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_AAC)) {
            return Err(err_encode("set MF_MT_SUBTYPE (AAC)", -1));
        }
        if !hres_ok(attr_set_u32(mt, &MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)) {
            return Err(err_encode("set MF_MT_AUDIO_NUM_CHANNELS", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_SAMPLES_PER_SECOND,
            AUDIO_SAMPLE_RATE,
        )) {
            return Err(err_encode("set MF_MT_AUDIO_SAMPLES_PER_SECOND", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            AUDIO_BITRATE_BPS / 8,
        )) {
            return Err(err_encode("set MF_MT_AUDIO_AVG_BYTES_PER_SECOND", -1));
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(mt),
        Err(e) => {
            release_com(mt);
            Err(e)
        }
    }
}

/// Sink writer input type: PCM stereo at 44.1 kHz.
unsafe fn pcm_input_type() -> Result<*mut c_void, Error> {
    let mt = new_media_type()?;
    let r = (|| {
        if !hres_ok(attr_set_guid(mt, &MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_AUDIO)) {
            return Err(err_encode("set MF_MT_MAJOR_TYPE (audio)", -1));
        }
        if !hres_ok(attr_set_guid(mt, &MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_PCM)) {
            return Err(err_encode("set MF_MT_SUBTYPE (PCM)", -1));
        }
        if !hres_ok(attr_set_u32(mt, &MF_MT_AUDIO_NUM_CHANNELS, AUDIO_CHANNELS)) {
            return Err(err_encode("set MF_MT_AUDIO_NUM_CHANNELS", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_SAMPLES_PER_SECOND,
            AUDIO_SAMPLE_RATE,
        )) {
            return Err(err_encode("set MF_MT_AUDIO_SAMPLES_PER_SECOND", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_BITS_PER_SAMPLE,
            AUDIO_BITS_PER_SAMPLE,
        )) {
            return Err(err_encode("set MF_MT_AUDIO_BITS_PER_SAMPLE", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_BLOCK_ALIGNMENT,
            AUDIO_BLOCK_ALIGNMENT,
        )) {
            return Err(err_encode("set MF_MT_AUDIO_BLOCK_ALIGNMENT", -1));
        }
        if !hres_ok(attr_set_u32(
            mt,
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            AUDIO_SAMPLE_RATE * AUDIO_BLOCK_ALIGNMENT,
        )) {
            return Err(err_encode("set MF_MT_AUDIO_AVG_BYTES_PER_SECOND", -1));
        }
        Ok(())
    })();
    match r {
        Ok(()) => Ok(mt),
        Err(e) => {
            release_com(mt);
            Err(e)
        }
    }
}

// ---------------------------------------------------------------------------
// Source reader setup
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum DecodeStrategy {
    /// Read the decoder's native NV12 output and convert to BGRA on the CPU.
    Native,
    /// Let the source reader insert the Video Processor MFT and hand back
    /// packed RGB32 at the source resolution.
    VideoProcessor,
}

/// Layout of the buffers a decoder actually emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DecodedLayout {
    /// 32-bpp BGRX (the memory layout of `MFVideoFormat_RGB32`).
    Bgra { stride: usize },
    /// NV12: full-size Y plane, then interleaved UV at half height.
    ///
    /// `plane_height` is the height of the coded Y plane, which can exceed the
    /// visible frame height when the container crop hides padding rows. The UV
    /// plane starts after all coded luma rows.
    Nv12 { stride: usize, plane_height: usize },
}

/// How many coded rows/columns beyond the visible frame the sniffing accepts.
/// H.264 pads to 16-pixel macroblocks and HEVC to much larger CTBs, so the
/// coded size can exceed the display size by dozens of rows.
const MAX_CODED_PADDING: usize = 128;

/// Recognise the buffer layouts decoders actually emit and the real geometry
/// of the frame inside them.
///
/// The buffer geometry cannot be taken from the media type: decoders and the
/// Video Processor can hand back frames at the coded size (2048x1088 for a
/// 2046x1080 H.264 stream, for example) while `MF_MT_FRAME_SIZE` and
/// `MF_MT_DEFAULT_STRIDE` describe the visible size. Reading such a buffer
/// with the visible stride shifts every row and shears the picture, so the
/// real stride is derived from the buffer length instead: `len` must equal
/// `stride * plane_height` for BGRX or `stride * plane_height * 3/2` for NV12.
/// P010 (`3` bytes/pixel with a doubled stride) and anything unrecognised
/// return `None` so the caller can fall back to the Video Processor path.
fn detect_layout(len: usize, w: usize, h: usize) -> Option<DecodedLayout> {
    if w == 0 || h == 0 {
        return None;
    }

    // Bytes per visible pixel separates the layouts before any stride math:
    // BGRX is ~4, NV12 ~1.5, P010 ~3 (16-bit samples). The coded padding
    // allowed by MAX_CODED_PADDING moves these by only a few percent.
    let visible_pixels = w as u64 * h as u64;
    let len64 = len as u64;
    let might_be_bgra = len64 * 10 >= visible_pixels * 35 && len64 * 10 <= visible_pixels * 45;
    let might_be_nv12 = len64 * 10 >= visible_pixels * 13 && len64 * 10 <= visible_pixels * 18;

    let first_even = h + h % 2;
    if might_be_bgra {
        for plane_height in (first_even..=h + MAX_CODED_PADDING).step_by(2) {
            if len % plane_height != 0 {
                continue;
            }
            let stride = len / plane_height;
            if stride >= w * 4 && stride < w * 4 + 4096 && stride % 4 == 0 {
                return Some(DecodedLayout::Bgra { stride });
            }
        }
    }

    if might_be_nv12 {
        for plane_height in (first_even..=h + MAX_CODED_PADDING).step_by(2) {
            let doubled = len.checked_mul(2)?;
            if doubled % (3 * plane_height) != 0 {
                continue;
            }
            let stride = doubled / (3 * plane_height);
            // A stride of 2*w would mean 16-bit samples (P010), not NV12.
            if stride >= w && stride < w * 2 && stride % 2 == 0 {
                return Some(DecodedLayout::Nv12 {
                    stride,
                    plane_height,
                });
            }
        }
    }

    None
}

struct SourceSetup {
    reader: *mut c_void,
    src_w: u32,
    src_h: u32,
    fps_num: u32,
    fps_den: u32,
    has_audio: bool,
    layout: DecodedLayout,
    matrix: rgb::YuvMatrix,
    full_range: bool,
    /// Counter-clockwise content rotation from `MF_MT_VIDEO_ROTATION`,
    /// normalized to 0 / 90 / 180 / 270 degrees. The frame is rotated back
    /// clockwise by this amount for display.
    rotation: u32,
    /// First decoded video sample, read up front to sniff the real buffer
    /// geometry.
    first_video: Option<(OwnedSample, i64)>,
}

unsafe fn set_current_media_type(
    reader: *mut c_void,
    stream: u32,
    media_type: *mut c_void,
) -> HRESULT {
    com_call!(
        reader,
        7,
        unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut c_void) -> HRESULT,
        stream,
        std::ptr::null_mut::<u32>(),
        media_type
    )
}

unsafe fn set_stream_selection(reader: *mut c_void, stream: u32) {
    com_call!(
        reader,
        4,
        unsafe extern "system" fn(*mut c_void, u32, i32) -> HRESULT,
        stream,
        1i32
    );
}

/// Byte length of the sample's contiguous buffer.
unsafe fn sample_contiguous_len(sample: *mut c_void) -> Result<u32, Error> {
    let mut buffer: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        sample,
        41,
        unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
        &mut buffer
    );
    if !hres_ok(hr) || buffer.is_null() {
        if !buffer.is_null() {
            release_com(buffer);
        }
        return Err(err_decode("ConvertToContiguousBuffer", hr));
    }

    let mut data: *mut u8 = std::ptr::null_mut();
    let mut max_len: u32 = 0;
    let mut cur_len: u32 = 0;
    let hr = com_call!(
        buffer,
        3,
        unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> HRESULT,
        &mut data,
        &mut max_len,
        &mut cur_len
    );
    com_call!(buffer, 4, unsafe extern "system" fn(*mut c_void) -> HRESULT);
    release_com(buffer);
    let _ = max_len;
    if !hres_ok(hr) || data.is_null() {
        return Err(err_decode("IMFMediaBuffer::Lock", hr));
    }
    Ok(cur_len)
}

unsafe fn open_source(in_url: &[u16], strategy: DecodeStrategy) -> Result<SourceSetup, Error> {
    let attrs = match strategy {
        DecodeStrategy::Native => std::ptr::null_mut(),
        DecodeStrategy::VideoProcessor => source_reader_attributes()?,
    };
    let mut reader: *mut c_void = std::ptr::null_mut();
    let hr = MFCreateSourceReaderFromURL(in_url.as_ptr(), attrs, &mut reader);
    release_com(attrs);
    if !hres_ok(hr) || reader.is_null() {
        return Err(err_decode("MFCreateSourceReaderFromURL", hr));
    }

    match configure_source(reader, strategy) {
        Ok(setup) => Ok(setup),
        Err(e) => {
            release_com(reader);
            Err(e)
        }
    }
}

unsafe fn configure_source(
    reader: *mut c_void,
    strategy: DecodeStrategy,
) -> Result<SourceSetup, Error> {
    // Native (compressed) video type: size, frame rate, bitrate, colour space.
    let mut native: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        reader,
        5,
        unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> HRESULT,
        MF_SOURCE_READER_FIRST_VIDEO_STREAM,
        0u32,
        &mut native
    );
    if !hres_ok(hr) || native.is_null() {
        return Err(err_decode("GetNativeMediaType (video)", hr));
    }
    let size = attr_get_size(native, &MF_MT_FRAME_SIZE);
    let (fps_num, fps_den) = match attr_get_ratio(native, &MF_MT_FRAME_RATE) {
        Ok((n, d)) if n > 0 && d > 0 => (n, d),
        _ => (DEFAULT_FRAME_RATE, 1),
    };
    let yuv_matrix = attr_get_u32(native, &MF_MT_YUV_MATRIX).ok();
    let full_range =
        attr_get_u32(native, &MF_MT_VIDEO_NOMINAL_RANGE).ok() == Some(MF_NOMINAL_RANGE_0_255);
    // The source reader hands back unrotated decoder frames. The container's
    // rotation is undone on the CPU before scaling.
    let rotation = attr_get_u32(native, &MF_MT_VIDEO_ROTATION)
        .map(rgb::normalize_rotation)
        .unwrap_or(0);
    release_com(native);

    let (src_w, src_h) = size.map_err(|hr| err_decode("GetUINT64 (MF_MT_FRAME_SIZE)", hr))?;
    if src_w == 0 || src_h == 0 {
        return Err(err_decode("video stream has zero dimensions", -1));
    }

    let mut audio_native: *mut c_void = std::ptr::null_mut();
    let audio_hr = com_call!(
        reader,
        5,
        unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> HRESULT,
        MF_SOURCE_READER_FIRST_AUDIO_STREAM,
        0u32,
        &mut audio_native
    );
    let has_audio = hres_ok(audio_hr) && !audio_native.is_null();
    if has_audio {
        release_com(audio_native);
    }

    // Select the first video / audio stream only.
    set_stream_selection(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM);
    if has_audio {
        set_stream_selection(reader, MF_SOURCE_READER_FIRST_AUDIO_STREAM);
    }

    let matrix = match yuv_matrix {
        Some(MF_VIDEO_TRANSFER_MATRIX_BT601) => rgb::YuvMatrix::Bt601,
        Some(MF_VIDEO_TRANSFER_MATRIX_BT709) => rgb::YuvMatrix::Bt709,
        // Same heuristic Media Foundation uses: HD and above is BT.709.
        _ if src_h >= 720 => rgb::YuvMatrix::Bt709,
        _ => rgb::YuvMatrix::Bt601,
    };

    let (video_type, context) = match strategy {
        DecodeStrategy::Native => (
            source_nv12_type(src_w, src_h)?,
            "SetCurrentMediaType (NV12)",
        ),
        DecodeStrategy::VideoProcessor => (
            source_rgb32_type(src_w, src_h)?,
            "SetCurrentMediaType (RGB32)",
        ),
    };
    let hr = set_current_media_type(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM, video_type);
    release_com(video_type);
    if !hres_ok(hr) {
        return Err(err_decode(context, hr));
    }

    if has_audio {
        let audio_type = source_pcm_type()?;
        let hr = set_current_media_type(reader, MF_SOURCE_READER_FIRST_AUDIO_STREAM, audio_type);
        release_com(audio_type);
        if !hres_ok(hr) {
            return Err(err_decode("SetCurrentMediaType (PCM)", hr));
        }
    }

    // Both strategies sniff the first sample: decoders and the Video
    // Processor may deliver coded-size buffers (visible size rounded up to
    // macroblocks) even when the negotiated type reports the visible size.
    let Some((sample, ts)) = read_sample(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM)? else {
        return Err(err_decode("video stream has no samples", -1));
    };
    let len = sample_contiguous_len(sample.as_ptr())?;
    let layout = match detect_layout(len as usize, src_w as usize, src_h as usize) {
        Some(layout) => layout,
        // The Video Processor is asked for packed RGB32 at the source size;
        // if its buffer length fits no known geometry, assume exactly that
        // rather than failing a source that used to transcode.
        None if matches!(strategy, DecodeStrategy::VideoProcessor) => DecodedLayout::Bgra {
            stride: src_w as usize * 4,
        },
        None => {
            return Err(err_decode("unexpected decoder buffer layout", -1));
        }
    };
    let first_video = Some((sample, ts));

    Ok(SourceSetup {
        reader,
        src_w,
        src_h,
        fps_num,
        fps_den,
        has_audio,
        layout,
        matrix,
        full_range,
        rotation,
        first_video,
    })
}

// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

pub fn compress(input: &[u8], options: VideoCompressOptions) -> Result<Vec<u8>, Error> {
    let in_path = unique_temp_path(detected_extension(input));
    let out_path = unique_temp_path("mp4");

    std::fs::write(&in_path, input)
        .map_err(|e| Error::EncodeError(format!("failed to write temp input: {e}")))?;

    let result = transcode(&in_path, &out_path, H264Target::compress(options));

    let _ = std::fs::remove_file(&in_path);

    match result {
        Ok(()) => {
            let out = std::fs::read(&out_path)
                .map_err(|e| Error::EncodeError(format!("failed to read temp output: {e}")))?;
            let _ = std::fs::remove_file(&out_path);
            Ok(out)
        }
        Err(e) => {
            let _ = std::fs::remove_file(&out_path);
            Err(e)
        }
    }
}

/// Transcode a video file directly to `out_path`.
///
/// Neither file is buffered in memory; Media Foundation streams samples.
pub fn compress_file(
    input: &Path,
    output: &Path,
    options: VideoCompressOptions,
) -> Result<(), Error> {
    transcode(input, output, H264Target::compress(options))
}

/// MF_PD_DURATION: total presentation duration in 100-nanosecond units
/// (VT_UI8, occasionally VT_UI4).
const MF_PD_DURATION: GUID = GUID {
    data1: 0x6c99_0d33,
    data2: 0xbb8e,
    data3: 0x477a,
    data4: [0x85, 0x98, 0x0d, 0x5d, 0x96, 0xfc, 0xd8, 0x8a],
};

/// Minimal PROPVARIANT layout for the scalar cases read here.
#[repr(C)]
struct PropVariant {
    vt: u16,
    reserved: [u16; 3],
    value: u64,
    _padding: u64,
}

const VT_UI4: u16 = 19;
const VT_UI8: u16 = 21;

/// Duration carried by a `VT_UI8` / `VT_UI4` PROPVARIANT, in milliseconds.
fn prop_variant_millis(value: &PropVariant) -> u32 {
    let hundred_ns = match value.vt {
        VT_UI8 => value.value,
        VT_UI4 => value.value & 0xFFFF_FFFF,
        _ => return 0,
    };

    (hundred_ns / 10_000).min(u32::MAX as u64) as u32
}

/// Display size and duration from container metadata; never decodes a frame.
pub fn probe_info(path: &Path) -> Result<VideoInfo, Error> {
    ensure_media_foundation()?;

    let in_url = wide_path(path);

    unsafe {
        let mut reader: *mut c_void = std::ptr::null_mut();
        let hr = MFCreateSourceReaderFromURL(in_url.as_ptr(), std::ptr::null_mut(), &mut reader);
        if !hres_ok(hr) || reader.is_null() {
            return Err(err_decode("MFCreateSourceReaderFromURL", hr));
        }

        let mut native: *mut c_void = std::ptr::null_mut();
        let hr = com_call!(
            reader,
            5,
            unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> HRESULT,
            MF_SOURCE_READER_FIRST_VIDEO_STREAM,
            0u32,
            &mut native
        );
        if !hres_ok(hr) || native.is_null() {
            release_com(reader);
            return Err(err_decode("GetNativeMediaType (video)", hr));
        }

        let size = attr_get_size(native, &MF_MT_FRAME_SIZE);
        let rotation = attr_get_u32(native, &MF_MT_VIDEO_ROTATION)
            .map(rgb::normalize_rotation)
            .unwrap_or(0);
        release_com(native);

        let mut duration = PropVariant {
            vt: 0,
            reserved: [0; 3],
            value: 0,
            _padding: 0,
        };
        let hr = com_call!(
            reader,
            12,
            unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut PropVariant) -> HRESULT,
            MF_SOURCE_READER_MEDIASOURCE,
            &MF_PD_DURATION,
            &mut duration
        );
        let duration_ms = if hres_ok(hr) {
            prop_variant_millis(&duration)
        } else {
            0
        };
        release_com(reader);

        let (src_w, src_h) = size.map_err(|hr| err_decode("GetUINT64 (MF_MT_FRAME_SIZE)", hr))?;
        if src_w == 0 || src_h == 0 {
            return Err(err_decode("video stream has zero dimensions", -1));
        }

        let (width, height) = rgb::rotated_dimensions(src_w as usize, src_h as usize, rotation);

        Ok(VideoInfo {
            width: width as u32,
            height: height as u32,
            rotation,
            duration_ms,
        })
    }
}

// ---------------------------------------------------------------------------
// Transcode implementation
// ---------------------------------------------------------------------------

/// Initialise Media Foundation once for the whole process.
///
/// `MFStartup` / `MFShutdown` are process-wide, and Microsoft recommends
/// pairing them during application startup and teardown rather than around
/// each operation. Calling `MFShutdown` when one transcode finishes would tear
/// the platform down under any concurrent transcode, so start it lazily on
/// first use and keep it initialised for the process lifetime.
fn ensure_media_foundation() -> Result<(), Error> {
    static STARTUP: OnceLock<HRESULT> = OnceLock::new();
    let hr = *STARTUP.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) });
    if hres_ok(hr) {
        Ok(())
    } else {
        Err(err_encode("MFStartup", hr))
    }
}

fn transcode(in_path: &Path, out_path: &Path, target: H264Target) -> Result<(), Error> {
    ensure_media_foundation()?;

    let in_url = wide_path(in_path);
    let out_url = wide_path(out_path);

    unsafe { transcode_impl(&in_url, &out_url, target) }
}

unsafe fn transcode_impl(in_url: &[u16], out_url: &[u16], target: H264Target) -> Result<(), Error> {
    // ── Source reader ────────────────────────────────────────────────────
    // Read the decoder's native output first and convert on the CPU. Some
    // decoders advertise NV12 but emit 32-bpp BGRX for 4:4:4 (RExt) streams;
    // the Video Processor would misinterpret those buffers and garble every
    // frame. Sources the native path cannot serve (P010 and other 10-bit
    // formats) fall back to the processor, which converts them to RGB32.
    let setup = match open_source(in_url, DecodeStrategy::Native) {
        Ok(setup) => setup,
        Err(_) => open_source(in_url, DecodeStrategy::VideoProcessor)?,
    };
    let SourceSetup {
        reader,
        src_w,
        src_h,
        fps_num,
        fps_den,
        has_audio,
        layout,
        matrix,
        full_range,
        rotation,
        first_video,
    } = setup;

    // Encoder dimensions follow the displayed orientation; the decoded buffer
    // keeps the coded dimensions until the frame is rotated in
    // `write_video_sample`.
    let (display_w, display_h) = rgb::rotated_dimensions(src_w as usize, src_h as usize, rotation);
    let (target_w, target_h) = compute_video_target_dimensions(display_w as u32, display_h as u32);
    let fps_for_bitrate = ceil_fps(fps_num, fps_den);
    // Media Foundation's sink writer only exposes average-bitrate control, so
    // the CRF target is converted to an equivalent VBR bitrate here.
    let bitrate_bps =
        H264Target::crf_fallback_bitrate_bps(target_w, target_h, fps_for_bitrate, target.crf);

    // ── Sink writer ──────────────────────────────────────────────────────
    let mut writer: *mut c_void = std::ptr::null_mut();
    let hr = MFCreateSinkWriterFromURL(
        out_url.as_ptr(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        &mut writer,
    );
    if !hres_ok(hr) || writer.is_null() {
        release_com(reader);
        return Err(err_encode("MFCreateSinkWriterFromURL", hr));
    }

    let video_output_type = h264_output_type(target_w, target_h, bitrate_bps, fps_num, fps_den)?;
    let mut video_stream: u32 = 0;
    let hr = com_call!(
        writer,
        3,
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> HRESULT,
        video_output_type,
        &mut video_stream
    );
    release_com(video_output_type);
    if !hres_ok(hr) {
        release_com(writer);
        release_com(reader);
        return Err(err_encode("AddStream (video)", hr));
    }

    let video_input_type = rgb32_input_type(target_w, target_h, fps_num, fps_den)?;
    let hr = com_call!(
        writer,
        4,
        unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> HRESULT,
        video_stream,
        video_input_type,
        std::ptr::null_mut::<c_void>()
    );
    release_com(video_input_type);
    if !hres_ok(hr) {
        release_com(writer);
        release_com(reader);
        return Err(err_encode("SetInputMediaType (video)", hr));
    }

    let mut audio_stream: u32 = 0;
    if has_audio {
        let audio_output_type = aac_output_type()?;
        let hr = com_call!(
            writer,
            3,
            unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> HRESULT,
            audio_output_type,
            &mut audio_stream
        );
        release_com(audio_output_type);
        if !hres_ok(hr) {
            release_com(writer);
            release_com(reader);
            return Err(err_encode("AddStream (audio)", hr));
        }

        let audio_input_type = pcm_input_type()?;
        let hr = com_call!(
            writer,
            4,
            unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> HRESULT,
            audio_stream,
            audio_input_type,
            std::ptr::null_mut::<c_void>()
        );
        release_com(audio_input_type);
        if !hres_ok(hr) {
            release_com(writer);
            release_com(reader);
            return Err(err_encode("SetInputMediaType (audio)", hr));
        }
    }

    let hr = com_call!(writer, 5, unsafe extern "system" fn(*mut c_void) -> HRESULT);
    if !hres_ok(hr) {
        release_com(writer);
        release_com(reader);
        return Err(err_encode("BeginWriting", hr));
    }

    // ── Pump samples (timestamp-interleaved) ─────────────────────────────
    let mut video_pending: Option<(OwnedSample, i64)> = first_video;
    let mut audio_pending: Option<(OwnedSample, i64)> = None;
    let mut video_done = false;
    let mut audio_done = !has_audio;

    let pump = (|| -> Result<(), Error> {
        loop {
            if video_done && audio_done {
                break;
            }

            if !video_done && video_pending.is_none() {
                match read_sample(reader, MF_SOURCE_READER_FIRST_VIDEO_STREAM)? {
                    Some((s, ts)) => video_pending = Some((s, ts)),
                    None => video_done = true,
                }
            }
            if !audio_done && audio_pending.is_none() {
                match read_sample(reader, MF_SOURCE_READER_FIRST_AUDIO_STREAM)? {
                    Some((s, ts)) => audio_pending = Some((s, ts)),
                    None => audio_done = true,
                }
            }

            let write_video = match (&video_pending, &audio_pending) {
                (Some((_, vt)), Some((_, at))) => *vt <= *at,
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => continue,
            };

            if write_video {
                let (sample, ts) = video_pending.take().unwrap();
                write_video_sample(
                    writer,
                    video_stream,
                    sample.as_ptr(),
                    ts,
                    src_w as usize,
                    src_h as usize,
                    rotation,
                    target_w as usize,
                    target_h as usize,
                    fps_num,
                    fps_den,
                    layout,
                    matrix,
                    full_range,
                )?;
            } else {
                let (sample, _ts) = audio_pending.take().unwrap();
                let hr = com_call!(
                    writer,
                    6,
                    unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> HRESULT,
                    audio_stream,
                    sample.as_ptr()
                );
                if !hres_ok(hr) {
                    return Err(err_encode("WriteSample (audio)", hr));
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = pump {
        release_com(writer);
        release_com(reader);
        return Err(e);
    }

    // ── Finalize ─────────────────────────────────────────────────────────
    let hr = com_call!(
        writer,
        11,
        unsafe extern "system" fn(*mut c_void) -> HRESULT
    );
    release_com(writer);
    release_com(reader);
    if !hres_ok(hr) {
        return Err(err_encode("Finalize", hr));
    }

    Ok(())
}

/// Read the next sample for `stream`. Returns `None` at end of stream.
unsafe fn read_sample(
    reader: *mut c_void,
    stream: u32,
) -> Result<Option<(OwnedSample, i64)>, Error> {
    loop {
        let mut sample: *mut c_void = std::ptr::null_mut();
        let mut actual_index: u32 = 0;
        let mut flags: u32 = 0;
        let mut ts: i64 = 0;
        let hr = com_call!(
            reader,
            9,
            unsafe extern "system" fn(
                *mut c_void,
                u32,
                u32,
                *mut u32,
                *mut u32,
                *mut i64,
                *mut *mut c_void,
            ) -> HRESULT,
            stream,
            0u32,
            &mut actual_index,
            &mut flags,
            &mut ts,
            &mut sample
        );
        if !hres_ok(hr) {
            drop(OwnedSample::new(sample));
            return Err(err_decode("ReadSample", hr));
        }
        let _ = actual_index;

        match classify_read_sample(!sample.is_null(), flags) {
            ReadSampleAction::UseSample => {
                let sample = OwnedSample::new(sample).ok_or_else(|| {
                    Error::DecodeError("ReadSample reported a sample but returned null".into())
                })?;
                return Ok(Some((sample, ts)));
            }
            ReadSampleAction::EndOfStream => return Ok(None),
            ReadSampleAction::Retry => {
                // A null sample without EOS is a stream event (tick, media type
                // change, etc.). Try again instead of truncating the output.
                drop(OwnedSample::new(sample));
            }
            ReadSampleAction::Fail => {
                drop(OwnedSample::new(sample));
                return Err(Error::DecodeError(format!(
                    "ReadSample reported MF_SOURCE_READERF_ERROR (flags: 0x{flags:08x})"
                )));
            }
        }
    }
}

/// Convert one decoded frame to packed BGRA, apply the container rotation,
/// scale it to the target size and write it.
unsafe fn write_video_sample(
    writer: *mut c_void,
    stream: u32,
    sample: *mut c_void,
    ts: i64,
    src_w: usize,
    src_h: usize,
    rotation: u32,
    target_w: usize,
    target_h: usize,
    fps_num: u32,
    fps_den: u32,
    layout: DecodedLayout,
    matrix: rgb::YuvMatrix,
    full_range: bool,
) -> Result<(), Error> {
    // IMFSample vtable slots (from the Windows SDK, mfobjects.h):
    // GetSampleTime=35, SetSampleTime=36, GetSampleDuration=37,
    // SetSampleDuration=38, GetBufferByIndex=40,
    // ConvertToContiguousBuffer=41, AddBuffer=42.
    let mut duration: i64 = 0;
    com_call!(
        sample,
        37,
        unsafe extern "system" fn(*mut c_void, *mut i64) -> HRESULT,
        &mut duration
    );
    if duration <= 0 {
        duration = frame_duration_100ns(fps_num, fps_den);
    }

    let mut buffer: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        sample,
        40,
        unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT,
        0u32,
        &mut buffer
    );
    if !hres_ok(hr) || buffer.is_null() {
        if !buffer.is_null() {
            release_com(buffer);
        }
        return Err(err_decode("GetBufferByIndex", hr));
    }

    let mut contiguous: *mut c_void = std::ptr::null_mut();
    let hr = com_call!(
        sample,
        41,
        unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HRESULT,
        &mut contiguous
    );
    release_com(buffer);
    if !hres_ok(hr) || contiguous.is_null() {
        if !contiguous.is_null() {
            release_com(contiguous);
        }
        return Err(err_decode("ConvertToContiguousBuffer", hr));
    }

    // IMFMediaBuffer: Lock=3, Unlock=4, SetCurrentLength=6.
    let mut data: *mut u8 = std::ptr::null_mut();
    let mut max_len: u32 = 0;
    let mut cur_len: u32 = 0;
    let hr = com_call!(
        contiguous,
        3,
        unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> HRESULT,
        &mut data,
        &mut max_len,
        &mut cur_len
    );
    if !hres_ok(hr) || data.is_null() {
        release_com(contiguous);
        return Err(err_decode("IMFMediaBuffer::Lock", hr));
    }
    let _ = max_len;

    // Copy out while the source buffer is still locked: Media Foundation may
    // hand the same memory to the output buffer created below.
    let src_slice = std::slice::from_raw_parts(data, cur_len as usize);
    let bgra: Vec<u8> = match layout {
        DecodedLayout::Bgra { stride } if stride == src_w * 4 => {
            let len = (src_w * src_h * 4).min(src_slice.len());
            src_slice[..len].to_vec()
        }
        DecodedLayout::Bgra { stride } => rgb::pack_bgra_rows(src_slice, src_w, src_h, stride),
        DecodedLayout::Nv12 {
            stride,
            plane_height,
        } => rgb::nv12_to_bgra(
            src_slice,
            src_w,
            src_h,
            stride,
            plane_height,
            matrix,
            full_range,
        ),
    };

    com_call!(
        contiguous,
        4,
        unsafe extern "system" fn(*mut c_void) -> HRESULT
    );
    release_com(contiguous);

    if bgra.is_empty() {
        return Err(err_decode("frame conversion produced empty buffer", -1));
    }

    // Decoder buffers are unrotated even when the container records
    // MF_MT_VIDEO_ROTATION. Undo the content's counter-clockwise rotation
    // clockwise so the scaler works on the displayed orientation (90/270
    // degree rotation swaps width and height).
    let rotated: Vec<u8>;
    let frame: &[u8] = if rotation == 0 {
        &bgra
    } else {
        rotated = rgb::rotate_bgra_cw(&bgra, src_w, src_h, rotation);
        &rotated
    };
    if frame.is_empty() {
        return Err(err_decode("frame rotation produced empty buffer", -1));
    }
    let (display_w, display_h) = rgb::rotated_dimensions(src_w, src_h, rotation);

    let scaled: Vec<u8>;
    let frame: &[u8] = if target_w != display_w || target_h != display_h {
        scaled = rgb::scale_bgra(frame, display_w, display_h, target_w, target_h);
        &scaled
    } else {
        frame
    };

    if frame.is_empty() {
        return Err(err_decode("frame scale produced empty buffer", -1));
    }

    // Build a new sample backed by a contiguous memory buffer.
    let mut out_buffer: *mut c_void = std::ptr::null_mut();
    let hr = MFCreateMemoryBuffer(frame.len() as u32, &mut out_buffer);
    if !hres_ok(hr) || out_buffer.is_null() {
        if !out_buffer.is_null() {
            release_com(out_buffer);
        }
        return Err(err_encode("MFCreateMemoryBuffer", hr));
    }

    let mut out_data: *mut u8 = std::ptr::null_mut();
    let mut out_max: u32 = 0;
    let mut out_cur: u32 = 0;
    let hr = com_call!(
        out_buffer,
        3,
        unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> HRESULT,
        &mut out_data,
        &mut out_max,
        &mut out_cur
    );
    if !hres_ok(hr) || out_data.is_null() {
        release_com(out_buffer);
        return Err(err_encode("IMFMediaBuffer::Lock (out)", hr));
    }
    let _ = (out_max, out_cur);
    std::ptr::copy_nonoverlapping(frame.as_ptr(), out_data, frame.len());
    com_call!(
        out_buffer,
        4,
        unsafe extern "system" fn(*mut c_void) -> HRESULT
    );
    com_call!(
        out_buffer,
        6,
        unsafe extern "system" fn(*mut c_void, u32) -> HRESULT,
        frame.len() as u32
    );

    let mut out_sample: *mut c_void = std::ptr::null_mut();
    let hr = MFCreateSample(&mut out_sample);
    if !hres_ok(hr) || out_sample.is_null() {
        release_com(out_buffer);
        if !out_sample.is_null() {
            release_com(out_sample);
        }
        return Err(err_encode("MFCreateSample", hr));
    }

    let hr = com_call!(
        out_sample,
        42,
        unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
        out_buffer
    );
    release_com(out_buffer);
    if !hres_ok(hr) {
        release_com(out_sample);
        return Err(err_encode("IMFSample::AddBuffer", hr));
    }

    com_call!(
        out_sample,
        36,
        unsafe extern "system" fn(*mut c_void, i64) -> HRESULT,
        ts
    );
    com_call!(
        out_sample,
        38,
        unsafe extern "system" fn(*mut c_void, i64) -> HRESULT,
        duration
    );

    let hr = com_call!(
        writer,
        6,
        unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> HRESULT,
        stream,
        out_sample
    );
    release_com(out_sample);
    if !hres_ok(hr) {
        return Err(err_encode("WriteSample (video)", hr));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_packed_nv12_and_bgra_layouts() {
        assert_eq!(
            detect_layout(1280 * 720 * 3 / 2, 1280, 720),
            Some(DecodedLayout::Nv12 {
                stride: 1280,
                plane_height: 720
            })
        );
        assert_eq!(
            detect_layout(1280 * 720 * 4, 1280, 720),
            Some(DecodedLayout::Bgra { stride: 5120 })
        );
    }

    #[test]
    fn detects_stride_padded_layouts() {
        // NV12 with 1280 pixels on a 1344-byte stride.
        assert_eq!(
            detect_layout(1344 * 720 * 3 / 2, 1280, 720),
            Some(DecodedLayout::Nv12 {
                stride: 1344,
                plane_height: 720
            })
        );
        // BGRA with a 5184-byte stride.
        assert_eq!(
            detect_layout(5184 * 720, 1280, 720),
            Some(DecodedLayout::Bgra { stride: 5184 })
        );
    }

    #[test]
    fn detects_frames_stored_at_the_coded_size() {
        // A 2046x1080 H.264 stream is coded as 2048x1088. Decoders emit the
        // coded size even though the media type reports 2046x1080; reading
        // those buffers with the visible stride shears the picture.
        assert_eq!(
            detect_layout(2048 * 1088 * 3 / 2, 2046, 1080),
            Some(DecodedLayout::Nv12 {
                stride: 2048,
                plane_height: 1088
            })
        );
        assert_eq!(
            detect_layout(2048 * 1088 * 4, 2046, 1080),
            Some(DecodedLayout::Bgra { stride: 8192 })
        );
        // 1080p coded as 1088 rows is the same story at a common size.
        assert_eq!(
            detect_layout(1920 * 1088 * 3 / 2, 1920, 1080),
            Some(DecodedLayout::Nv12 {
                stride: 1920,
                plane_height: 1088
            })
        );
    }

    #[test]
    fn rejects_p010_and_unknown_layouts() {
        // P010 is 16-bit: `w * h * 3` bytes must not be read as NV12.
        assert_eq!(detect_layout(1280 * 720 * 3, 1280, 720), None);
        assert_eq!(detect_layout(1234, 1280, 720), None);
    }

    /// Values observed from `MF_MT_FRAME_SIZE` on a 480x640 source: Media
    /// Foundation puts the width in the high dword.
    #[test]
    fn frame_size_packs_width_in_the_high_dword() {
        assert_eq!(pack_size(480, 640), 0x0000_01E0_0000_0280);
        assert_eq!(unpack_size(0x0000_01E0_0000_0280), (480, 640));
    }

    /// `MF_MT_FRAME_RATE` for 30/1 is 0x0000001E00000001: numerator high.
    #[test]
    fn frame_rate_packs_numerator_in_the_high_dword() {
        assert_eq!(pack_ratio(30, 1), 0x0000_001E_0000_0001);
        assert_eq!(unpack_ratio(0x0000_001E_0000_0001), (30, 1));
    }

    #[test]
    fn pack_round_trips_arbitrary_values() {
        assert_eq!(unpack_size(pack_size(1918, 1078)), (1918, 1078));
        assert_eq!(unpack_ratio(pack_ratio(30000, 1001)), (30000, 1001));
    }
}
