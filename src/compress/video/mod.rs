use std::path::Path;

use crate::error::Error;

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;

#[cfg(target_os = "android")]
mod android;

#[cfg(target_os = "windows")]
mod windows;

// Windows Media Foundation sample-read state machine; compiled during
// `cargo test` so its flag handling runs on the host.
#[cfg(any(target_os = "windows", test))]
mod windows_sample;

// Rational frame-rate helpers used by the Windows path; compiled during
// `cargo test` so the exact 1001-denominator durations run on the host.
#[cfg(any(target_os = "windows", test))]
mod frame_rate;

// Pure-Rust transform helpers used by the Apple path; compiled on the Apple
// platforms and during `cargo test` so the orientation math runs on the host.
#[cfg(any(target_os = "macos", target_os = "ios", test))]
mod transform;

// Pure-Rust YUV helpers used by the Android path; compiled on Android and
// during `cargo test` (so its unit tests run on the host).
#[cfg(any(target_os = "android", test))]
mod yuv;

// Pure-Rust PCM conversion used by the Android path; compiled on Android and
// during `cargo test` (so every decoder output encoding is covered on the host).
#[cfg(any(target_os = "android", test))]
mod android_audio;

// Pure-Rust BGRA32 scaler used by the Windows path; compiled on Windows and
// during `cargo test` (so its unit tests run on the host).
#[cfg(any(target_os = "windows", test))]
mod rgb;

// ---------------------------------------------------------------------------
// Supported input video container formats
// ---------------------------------------------------------------------------

/// Supported input video container formats.
#[derive(Debug, Clone, PartialEq)]
pub enum VideoFormat {
    /// ISO Base Media File Format (mp4 / m4v / 3gp / …)
    Mp4,
    /// QuickTime movie
    QuickTime,
    /// WebM / Matroska (EBML)
    Webm,
    /// AVI (RIFF)
    Avi,
    /// MPEG-TS
    MpegTs,
}

impl VideoFormat {
    /// Attempt to detect the video container from magic bytes.
    pub fn detect(data: &[u8]) -> Option<Self> {
        if data.len() < 12 {
            return None;
        }

        // ISO Base Media File Format (mp4 / mov / m4v / 3gp / …): "ftyp" box
        if &data[4..8] == b"ftyp" {
            let brand = &data[8..12];
            // `ftyp` is shared by images and audio-only containers. Those are
            // not videos, and handing them to a video backend only produces a
            // misleading "no video track" decode error.
            if is_image_ftyp_brand(brand) || is_audio_only_ftyp_brand(brand) {
                return None;
            }
            return match brand {
                b"qt  " => Some(Self::QuickTime),
                _ => Some(Self::Mp4),
            };
        }

        // WebM / Matroska (EBML magic)
        if data.starts_with(b"\x1a\x45\xdf\xa3") {
            return Some(Self::Webm);
        }

        // AVI (RIFF + "AVI ")
        if data.starts_with(b"RIFF") && &data[8..12] == b"AVI " {
            return Some(Self::Avi);
        }

        // MPEG-TS: 0x47 sync byte every 188 bytes
        if data[0] == 0x47 && data.len() >= 188 && data[188] == 0x47 {
            return Some(Self::MpegTs);
        }

        None
    }
}

/// HEIF/AVIF image brands (ISO/IEC 23008-12 and the AVIF specification).
/// These files use the ISO BMFF `ftyp` box but contain still images, not video
/// tracks.
fn is_image_ftyp_brand(brand: &[u8]) -> bool {
    matches!(
        brand,
        b"heic"
            | b"heix"
            | b"hevc"
            | b"hevx"
            | b"heim"
            | b"heis"
            | b"hevm"
            | b"hevs"
            | b"mif1"
            | b"msf1"
            | b"avif"
            | b"avis"
    )
}

/// Audio-only ISO BMFF brands: iTunes/QuickTime audio (`.m4a`, `.m4b`, `.m4p`)
/// and Adobe Flash audio (`.f4a`, `.f4b`). None of them can carry a video
/// track.
fn is_audio_only_ftyp_brand(brand: &[u8]) -> bool {
    matches!(brand, b"M4A " | b"M4B " | b"M4P " | b"F4A " | b"F4B ")
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Default compression quality (x264-style CRF).
pub(crate) const DEFAULT_CRF: f32 = 28.0;

/// Minimum / maximum x264-style CRF.
pub(crate) const MIN_CRF: f32 = 0.0;
pub(crate) const MAX_CRF: f32 = 51.0;

/// Container metadata of a video track.
///
/// `width`/`height` already have the container rotation applied, so they match
/// what players (and the compressed output) show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoInfo {
    /// Display width in pixels.
    pub width: u32,
    /// Display height in pixels.
    pub height: u32,
    /// Rotation recorded by the container, normalised to 0 / 90 / 180 / 270
    /// degrees. Mirrored tracks report the rotation part of the transform.
    pub rotation: u32,
    /// Total duration in milliseconds; 0 when the container does not expose it.
    pub duration_ms: u32,
}

/// Probe a video's display size and duration without decoding any frame.
///
/// Only container/track metadata is read, so this is cheap enough to run
/// before compression. Unlike coded-frame metadata readers, the result has the
/// container rotation applied (a 90°-rotated portrait recording reports the
/// landscape display size).
///
/// # Platform support
/// Implemented for macOS / iOS (AVFoundation), Android (MediaExtractor) and
/// Windows (Media Foundation). Other platforms return
/// `Error::PlatformNotSupported`.
pub fn probe_video_info(path: &Path) -> Result<VideoInfo, Error> {
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        apple::probe_info(path)
    }

    #[cfg(target_os = "android")]
    {
        android::probe_info(path)
    }

    #[cfg(target_os = "windows")]
    {
        windows::probe_info(path)
    }

    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "windows"
    )))]
    {
        let _ = path;
        Err(Error::PlatformNotSupported(
            "Video probe is currently only supported on macOS/iOS/Android/Windows".into(),
        ))
    }
}

#[derive(Debug, Clone, Copy)]
pub struct VideoCompressOptions {
    /// x264-style CRF, 0–51. Lower keeps more quality, higher compresses more.
    pub crf: f32,
    /// Preferred upper bound for a fallback downscale. The encoder normally
    /// keeps the source dimensions; the Android backend shrinks to fit only
    /// when its encoder rejects the source size (for example a 1344×2992
    /// screen recording on an encoder capped below that).
    pub max_width: Option<u32>,
    /// Preferred upper bound for a fallback downscale. See [`Self::max_width`].
    pub max_height: Option<u32>,
}

impl VideoCompressOptions {
    pub fn new(crf: f32) -> Self {
        Self {
            crf,
            max_width: None,
            max_height: None,
        }
    }
}

impl Default for VideoCompressOptions {
    fn default() -> Self {
        Self::new(DEFAULT_CRF)
    }
}

/// H.264 encode target shared by the platform backends.
pub(crate) struct H264Target {
    /// Normalized x264-style CRF.
    pub(crate) crf: f32,
    /// Preferred fallback width when the source size is not encodable.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) max_width: Option<u32>,
    /// Preferred fallback height when the source size is not encodable.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    pub(crate) max_height: Option<u32>,
}

impl H264Target {
    /// CRF compression target. Size limits are kept as fallback hints only:
    /// the output normally keeps the source dimensions.
    pub(crate) fn compress(options: VideoCompressOptions) -> Self {
        Self {
            crf: normalized_crf(options.crf),
            max_width: options.max_width.filter(|value| *value >= 2),
            max_height: options.max_height.filter(|value| *value >= 2),
        }
    }

    /// CRF-equivalent average bitrate for encoders that only take a bitrate.
    /// Calibrated against x264 on natural video: CRF 24 ≈ 0.085 bit per pixel
    /// per frame, roughly halving every 5 CRF steps.
    #[cfg_attr(
        not(any(target_os = "android", target_os = "windows")),
        allow(dead_code)
    )]
    pub(crate) fn crf_fallback_bitrate_bps(width: u32, height: u32, fps: u32, crf: f32) -> u32 {
        let pixels_per_second = (width.max(2) as u64) * (height.max(2) as u64) * fps.max(1) as u64;
        let bpp = 0.085 * 2f64.powf((24.0 - normalized_crf(crf) as f64) / 5.0);
        (pixels_per_second as f64 * bpp).clamp(100_000.0, 100_000_000.0) as u32
    }
}

/// Clamp a user-supplied CRF to the x264 range; non-finite values fall back to
/// the default.
fn normalized_crf(crf: f32) -> f32 {
    if crf.is_finite() {
        crf.clamp(MIN_CRF, MAX_CRF)
    } else {
        DEFAULT_CRF
    }
}

/// Map x264 CRF to a normalized quality in `0.0..=1.0` (1.0 = best).
pub(crate) fn crf_to_quality_unit(crf: f32) -> f32 {
    1.0 - normalized_crf(crf) / MAX_CRF
}

/// Map x264 CRF to the `1..=100` quality scale used by MediaCodec CQ.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn crf_to_quality_100(crf: f32) -> i32 {
    (crf_to_quality_unit(crf) * 100.0).round().clamp(1.0, 100.0) as i32
}

/// Fit the source dimensions to H.264: round down to even values, never
/// resize. H.264 requires even dimensions.
pub(crate) fn compute_video_target_dimensions(src_w: u32, src_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (src_w, src_h);
    }

    // Round down to even (>= 2) for H.264.
    ((src_w.max(2) / 2) * 2, (src_h.max(2) / 2) * 2)
}

/// Shrink `src` to fit inside `max_w` × `max_h`, preserving aspect ratio and
/// rounding down to H.264-friendly even dimensions. Never enlarges. Used only
/// when an encoder rejects the source size.
#[cfg_attr(not(any(target_os = "android", test)), allow(dead_code))]
pub(crate) fn fit_video_dimensions(
    src_w: u32,
    src_h: u32,
    max_w: Option<u32>,
    max_h: Option<u32>,
) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (src_w, src_h);
    }

    let mut width = src_w.max(2) as u64;
    let mut height = src_h.max(2) as u64;

    if let Some(limit) = max_w.filter(|value| *value >= 2) {
        let limit = limit as u64;
        if width > limit {
            height = ((height * limit + width / 2) / width).max(2);
            width = limit;
        }
    }
    if let Some(limit) = max_h.filter(|value| *value >= 2) {
        let limit = limit as u64;
        if height > limit {
            width = ((width * limit + height / 2) / height).max(2);
            height = limit;
        }
    }

    let even = |value: u64| ((value.max(2) / 2) * 2).min(u32::MAX as u64) as u32;
    (even(width), even(height))
}

/// Compress a video file directly from `input` to `output`.
///
/// The input and output files never go through memory: the platform backend
/// reads and writes them itself.
///
/// `input` and `output` must refer to different files. The platform backend
/// writes to a temporary file next to `output`, then replaces `output` only
/// after the re-encode succeeds. If compression fails, an existing `output`
/// is left untouched; only the temporary file is removed.
///
/// Returns `Ok(())` once `output` has been written. The re-encode is kept even
/// when it ends up larger than `input` — the caller should use `output` as the
/// result.
pub fn compress_video_file(
    input: &Path,
    output: &Path,
    options: VideoCompressOptions,
) -> Result<(), Error> {
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "windows"
    )))]
    {
        let _ = (input, output, options);
        return Err(Error::PlatformNotSupported(
            "Video compression is currently only supported on macOS/iOS/Android/Windows".into(),
        ));
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "windows"
    ))]
    {
        // Never let the backend create/truncate a path that is also the input.
        // This check runs before opening the input so `input == output` cannot
        // destroy the source even when the file is not a valid video.
        if same_file(input, output) {
            return Err(Error::NativeError(
                "input and output must refer to different files".into(),
            ));
        }

        let header = read_header(input)?;
        VideoFormat::detect(&header).ok_or_else(|| {
            Error::UnsupportedFormat("Cannot detect video format from magic bytes".into())
        })?;

        write_video_atomically(input, output, |temp_output| {
            compress_video_file_platform(input, temp_output, options)
        })
    }
}

/// Run the platform writer against a temporary sibling, then move it into
/// place. On failure the temporary file is removed and any existing output is
/// left untouched.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_os = "windows"
))]
fn write_video_atomically<F>(input: &Path, output: &Path, write: F) -> Result<(), Error>
where
    F: FnOnce(&Path) -> Result<(), Error>,
{
    let temp_output = unique_temp_output_path(input, output)?;
    match write(&temp_output) {
        Ok(()) => std::fs::rename(&temp_output, output).map_err(|e| {
            let _ = std::fs::remove_file(&temp_output);
            Error::EncodeError(format!(
                "failed to replace output video {}: {e}",
                output.display()
            ))
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&temp_output);
            Err(e)
        }
    }
}

/// Whether two paths point at the same file.
///
/// A textual comparison catches the common case; metadata/hard-link and
/// symlink aliases are caught by inode comparison on Unix and canonicalization
/// elsewhere. Missing paths simply compare as different.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_os = "windows"
))]
fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(ma), Ok(mb)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            if ma.dev() == mb.dev() && ma.ino() == mb.ino() {
                return true;
            }
        }
    }

    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

/// Build a unique temporary path in the same directory as `output`.
///
/// Keeping the temporary file on the same filesystem makes the final rename
/// atomic and avoids cross-device moves. The `.mp4` suffix is retained because
/// platform muxers may use it to select the output container.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_os = "windows"
))]
fn unique_temp_output_path(input: &Path, output: &Path) -> Result<std::path::PathBuf, Error> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let file_name = output.file_name().ok_or_else(|| {
        Error::NativeError(format!(
            "output path must include a file name: {}",
            output.display()
        ))
    })?;
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("video");

    // Retry a few times in the unlikely event that a stale temp file already
    // exists (or collides with the input path).
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let name = format!(
            ".{stem}.{}.{}.{}.tmp.mp4",
            std::process::id(),
            nanos,
            counter
        );
        let candidate = output.with_file_name(name);
        if !candidate.exists() && !same_file(input, &candidate) {
            return Ok(candidate);
        }
    }

    Err(Error::NativeError(format!(
        "could not allocate a temporary output path next to {}",
        output.display()
    )))
}

/// Read just enough of the file to run [`VideoFormat::detect`] (MPEG-TS needs
/// byte 188).
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_os = "windows"
))]
fn read_header(path: &Path) -> Result<Vec<u8>, Error> {
    use std::io::Read;

    let mut file = std::fs::File::open(path)
        .map_err(|e| Error::DecodeError(format!("failed to open input video: {e}")))?;
    let mut header = vec![0u8; 189];
    let len = file
        .read(&mut header)
        .map_err(|e| Error::DecodeError(format!("failed to read input video header: {e}")))?;
    header.truncate(len);

    Ok(header)
}

/// Compress a video to H.264 in an MP4 container.
///
/// # Arguments
/// * `input`   — raw bytes of the source video
/// * `options` — `crf` quality target (x264-style 0–51). `max_width` /
///   `max_height` are preferred fallback bounds used by the Android backend
///   only when its encoder rejects the source size; otherwise the output keeps
///   the source dimensions. Audio is re-encoded to AAC when present.
///
/// The re-encode is returned even when it is larger than `input`; callers that
/// need a size guarantee should decide after comparing lengths themselves.
///
/// # Platform support
/// Implemented for macOS / iOS (AVFoundation), Android (MediaCodec) and
/// Windows (Media Foundation). Other platforms return
/// `Error::PlatformNotSupported`.
pub fn compress_video(input: &[u8], options: VideoCompressOptions) -> Result<Vec<u8>, Error> {
    VideoFormat::detect(input).ok_or_else(|| {
        Error::UnsupportedFormat("Cannot detect video format from magic bytes".into())
    })?;

    compress_video_platform(input, options)
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn compress_video_platform(input: &[u8], options: VideoCompressOptions) -> Result<Vec<u8>, Error> {
    apple::compress(input, options)
}

#[cfg(target_os = "android")]
fn compress_video_platform(input: &[u8], options: VideoCompressOptions) -> Result<Vec<u8>, Error> {
    android::compress(input, options)
}

#[cfg(target_os = "windows")]
fn compress_video_platform(input: &[u8], options: VideoCompressOptions) -> Result<Vec<u8>, Error> {
    windows::compress(input, options)
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "android",
    target_os = "windows"
)))]
fn compress_video_platform(
    _input: &[u8],
    _options: VideoCompressOptions,
) -> Result<Vec<u8>, Error> {
    Err(Error::PlatformNotSupported(
        "Video compression is currently only supported on macOS/iOS/Android/Windows".into(),
    ))
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn compress_video_file_platform(
    input: &Path,
    output: &Path,
    options: VideoCompressOptions,
) -> Result<(), Error> {
    apple::compress_file(input, output, options)
}

#[cfg(target_os = "android")]
fn compress_video_file_platform(
    input: &Path,
    output: &Path,
    options: VideoCompressOptions,
) -> Result<(), Error> {
    android::compress_file(input, output, options)
}

#[cfg(target_os = "windows")]
fn compress_video_file_platform(
    input: &Path,
    output: &Path,
    options: VideoCompressOptions,
) -> Result<(), Error> {
    windows::compress_file(input, output, options)
}

#[cfg(test)]
mod tests {
    use super::{
        compute_video_target_dimensions, crf_to_quality_100, crf_to_quality_unit,
        fit_video_dimensions, H264Target, VideoCompressOptions, VideoFormat, DEFAULT_CRF,
    };

    fn ftyp_brand(brand: &[u8; 4]) -> Vec<u8> {
        let mut data = vec![0, 0, 0, 12, b'f', b't', b'y', b'p'];
        data.extend_from_slice(brand);
        data
    }

    #[test]
    fn detects_video_ftyp_brands() {
        for brand in [
            b"isom", b"mp41", b"mp42", b"M4V ", b"3gp4", b"3g2a", b"avc1",
        ] {
            assert_eq!(
                VideoFormat::detect(&ftyp_brand(brand)),
                Some(VideoFormat::Mp4),
                "brand {} should be treated as MP4",
                std::str::from_utf8(brand).unwrap()
            );
        }
        assert_eq!(
            VideoFormat::detect(&ftyp_brand(b"qt  ")),
            Some(VideoFormat::QuickTime)
        );
    }

    #[test]
    fn rejects_image_ftyp_brands() {
        for brand in [
            b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1",
            b"msf1", b"avif", b"avis",
        ] {
            assert_eq!(
                VideoFormat::detect(&ftyp_brand(brand)),
                None,
                "image brand {} must not be treated as video",
                std::str::from_utf8(brand).unwrap()
            );
        }
    }

    #[test]
    fn rejects_audio_only_ftyp_brands() {
        for brand in [b"M4A ", b"M4B ", b"M4P ", b"F4A ", b"F4B "] {
            assert_eq!(
                VideoFormat::detect(&ftyp_brand(brand)),
                None,
                "audio brand {} must not be treated as video",
                std::str::from_utf8(brand).unwrap()
            );
        }
    }

    #[test]
    fn compress_video_rejects_non_video_ftyp_inputs() {
        for brand in [b"heic", b"avif", b"M4A "] {
            let error = super::compress_video(&ftyp_brand(brand), VideoCompressOptions::default())
                .expect_err("non-video ftyp input must be rejected");
            assert!(
                matches!(error, crate::error::Error::UnsupportedFormat(_)),
                "brand {} returned {error:?}",
                std::str::from_utf8(brand).unwrap()
            );
        }
    }

    #[test]
    fn keeps_source_dimensions() {
        assert_eq!(compute_video_target_dimensions(3840, 2160), (3840, 2160));
        assert_eq!(compute_video_target_dimensions(800, 600), (800, 600));
    }

    #[test]
    fn rounds_down_to_even_dimensions() {
        assert_eq!(compute_video_target_dimensions(1921, 1081), (1920, 1080));
    }

    #[test]
    fn size_limits_are_fallback_hints_not_always_applied() {
        let target = H264Target::compress(VideoCompressOptions {
            crf: 28.0,
            max_width: Some(640),
            max_height: Some(360),
        });

        assert_eq!(target.crf, 28.0);
        assert_eq!(target.max_width, Some(640));
        assert_eq!(target.max_height, Some(360));
        // A normal source keeps its dimensions even when limits are supplied.
        assert_eq!(compute_video_target_dimensions(3840, 2160), (3840, 2160));
    }

    #[test]
    fn fallback_fit_preserves_aspect_and_even_dimensions() {
        // Pixel 9 Pro XL screen recording: 1344x2992 does not fit some H.264
        // encoders, so the fallback lands at 862x1920.
        assert_eq!(
            fit_video_dimensions(1344, 2992, Some(1920), Some(1920)),
            (862, 1920)
        );
        // The old 720p cap used by the Android harness keeps the same result
        // as the removed size-limit math: 404x720.
        assert_eq!(
            fit_video_dimensions(1080, 1920, Some(1280), Some(720)),
            (404, 720)
        );
        assert_eq!(
            fit_video_dimensions(800, 600, Some(1920), Some(1920)),
            (800, 600)
        );
        assert_eq!(
            fit_video_dimensions(1921, 1081, Some(1920), None),
            (1920, 1080)
        );
    }

    #[test]
    fn crf_is_clamped_and_non_finite_uses_default() {
        assert_eq!(
            H264Target::compress(VideoCompressOptions::new(80.0)).crf,
            51.0
        );
        assert_eq!(
            H264Target::compress(VideoCompressOptions::new(-1.0)).crf,
            0.0
        );
        assert_eq!(
            H264Target::compress(VideoCompressOptions::new(f32::NAN)).crf,
            DEFAULT_CRF
        );
    }

    #[test]
    fn crf_maps_to_platform_quality_scales() {
        assert_eq!(crf_to_quality_unit(0.0), 1.0);
        assert!((crf_to_quality_unit(25.5) - 0.5).abs() < 1e-6);
        assert_eq!(crf_to_quality_unit(51.0), 0.0);

        assert_eq!(crf_to_quality_100(0.0), 100);
        assert_eq!(crf_to_quality_100(25.5), 50);
        assert_eq!(crf_to_quality_100(51.0), 1);
    }

    #[test]
    fn crf_fallback_bitrate_shrinks_as_crf_rises() {
        let at_24 = H264Target::crf_fallback_bitrate_bps(1920, 1080, 30, 24.0);
        let at_28 = H264Target::crf_fallback_bitrate_bps(1920, 1080, 30, 28.0);
        let at_35 = H264Target::crf_fallback_bitrate_bps(1920, 1080, 30, 35.0);

        assert!(at_24 > at_28 && at_28 > at_35);
        assert_eq!(H264Target::crf_fallback_bitrate_bps(2, 2, 1, 51.0), 100_000);

        let target = H264Target::compress(VideoCompressOptions::new(28.0));
        assert_eq!(
            H264Target::crf_fallback_bitrate_bps(1920, 1080, 30, target.crf),
            at_28
        );
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "android",
        target_os = "windows"
    ))]
    #[test]
    fn atomic_output_removes_temp_when_writer_fails() {
        use super::write_video_atomically;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "media_compress_atomic_{}_{}",
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let output = dir.join("output.mp4");

        let result =
            write_video_atomically(std::path::Path::new("missing-input.mp4"), &output, |temp| {
                std::fs::write(temp, b"partial output").unwrap();
                Err(crate::error::Error::EncodeError("simulated".into()))
            });

        assert!(result.is_err());
        assert!(
            !output.exists(),
            "failed writer must not leave an output file"
        );
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "failed writer must clean up its temporary file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
