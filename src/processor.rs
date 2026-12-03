//! Image processing with libvips.
//!
//! Accepts source bytes plus a resolved [`Transform`] and returns encoded
//! bytes or a typed [`ProcessError`]. Knows nothing about HTTP, Sources, or
//! configuration allowlists.
//!
//! Pipeline:
//!
//! 1. Identify the loader libvips would pick for the bytes
//!    (`vips_foreign_find_load_buffer`) and whitelist the JPEG, PNG, WebP,
//!    and HEIF buffer loaders only. SVG, PDF, GIF, TIFF, and every other
//!    loader is rejected as undecodable. For HEIF input the `ftyp` major
//!    brand must be `avif` or `avis`: this cheaply excludes HEIC without a
//!    decode. AVIF files that carry `avif` only as a compatible brand are
//!    conservatively rejected.
//! 2. Open the header only (no pixel decode) and reject animated or
//!    multi-page input (`n-pages > 1`; for WebP additionally the VP8X
//!    animation flag in case metadata is insufficient).
//! 3. Read width, height, and EXIF orientation from the header. An
//!    orientation of 5..=8 swaps the oriented width and height. Enforce
//!    `oriented_width * oriented_height <= max_source_megapixels *
//!    1_000_000` entirely in checked u64 arithmetic; any overflow or excess
//!    is [`ProcessError::TooManyPixels`]. This happens before any pixel is
//!    decoded.
//! 4. Decode, auto-rotate, and downscale in one fused `thumbnail_buffer`
//!    call (`size=Down` never upscales: a source narrower than the request
//!    keeps its dimensions; `no_rotate=false` applies EXIF orientation
//!    before the resize; `fail_on=Error` makes corrupt or truncated pixel
//!    data fail instead of decoding partially). The result is materialized
//!    with `vips_image_copy_memory`, which forces full evaluation, so
//!    decode errors surface here and not during encoding.
//! 5. For JPEG output only, flatten transparency onto white
//!    ([`ProcessError::Flatten`] on failure). WebP and AVIF preserve alpha.
//! 6. Encode with the resolved quality, stripping all source metadata
//!    (`keep=None`). AVIF is heifsave with AV1 compression at 8-bit depth
//!    and effort 3 (`AVIF_EFFORT`).
//!
//! Error classification: everything up to and including the materialized
//! decode is attributed to the source bytes ([`ProcessError::Undecodable`],
//! 502) because no valid source image has been accepted yet and the
//! service's own arithmetic cannot fail there; failures after that point
//! are pipeline errors ([`ProcessError::Flatten`] / [`ProcessError::Encode`],
//! 500).
//!
//! The process-wide libvips runtime is initialized exactly once via
//! [`init_vips`]. Native handles are never cloned or double-released: every
//! `VipsImage` is owned by exactly one binding wrapper and consumed or
//! dropped exactly once. libvips operations are thread-safe;
//! [`process_image`] is synchronous and safe to run from multiple blocking
//! threads. The libvips error buffer is process-global, so the `detail`
//! strings attached to errors are best-effort diagnostics only.

use std::sync::OnceLock;

use libvips::ops::{
    self, FlattenOptions, ForeignHeifCompression, ForeignKeep, HeifsaveBufferOptions,
    JpegsaveBufferOptions, Size, ThumbnailBufferOptions, WebpsaveBufferOptions,
};
use libvips::{VipsApp, VipsImage};

use crate::errors::{ConfigError, ProcessError};
use crate::types::{OutputFormat, Transform};

/// Loader classes accepted for source bytes. `vips_foreign_find_load_buffer`
/// returns the GObject class name (e.g. "VipsForeignLoadJpegBuffer"); the
/// codec token between the "VipsForeignLoad" prefix and the "Buffer" suffix
/// is matched case-insensitively. "spng" is the libspng-based PNG loader
/// that libvips builds may prefer over libpng. "heif" is a candidate only:
/// the `ftyp` brand check below decides whether the container is actually
/// AVIF rather than HEIC.
const LOADER_TOKENS: [(&str, SniffedKind); 5] = [
    ("jpeg", SniffedKind::Jpeg),
    ("png", SniffedKind::Png),
    ("spng", SniffedKind::Png),
    ("webp", SniffedKind::Webp),
    ("heif", SniffedKind::Heif),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SniffedKind {
    Jpeg,
    Png,
    Webp,
    Heif,
}

/// The process-wide libvips runtime handle. Intentionally leaked:
/// `VipsApp`'s `Drop` calls `vips_shutdown()`, which must never run while
/// the process may still use libvips. Holding the leaked `&'static`
/// reference (instead of `mem::forget` alone) keeps the safe `VipsApp`
/// methods — error-buffer access in particular — usable for the process
/// lifetime.
static VIPS_APP: OnceLock<&'static VipsApp> = OnceLock::new();

/// Initialize the process-wide libvips runtime. Safe to call more than
/// once; only the first call does work. Must be called before
/// [`process_image`].
pub fn init_vips() {
    let _ = vips_app();
}

/// The initialized process-wide libvips runtime. The first call performs
/// initialization with the same single-init guarantee `Once::call_once`
/// gave: concurrent callers block until the winning initializer finishes.
fn vips_app() -> &'static VipsApp {
    VIPS_APP.get_or_init(|| {
        let app = VipsApp::new("pixtega", false).expect("libvips runtime failed to initialize");
        // Modest per-operation thread pool: request-level parallelism comes
        // from max_concurrent_derivations, not from libvips worker threads.
        app.concurrency_set(2);
        // Disable the libvips operation cache. Every request passes a fresh
        // source buffer, so cached operations can never be hit again; the
        // cache would only pin source bytes and decoded pixel buffers (by
        // default up to 100 operations) long after the response was sent.
        app.cache_set_max(0);
        app.cache_set_max_mem(0);
        // Leak the handle on purpose so Drop/vips_shutdown() never runs.
        Box::leak(Box::new(app))
    })
}

/// Verify at runtime that libvips can actually encode every enabled format
/// (a tiny in-memory encode per format). AVIF support in particular must
/// not be inferred from a successful compile. Called at startup;
/// failure stops the service.
pub fn verify_encoders(formats: &[OutputFormat]) -> Result<(), ConfigError> {
    init_vips();
    let probe = ops::black_with_opts(2, 2, &ops::BlackOptions { bands: 3 }).map_err(|e| {
        ConfigError::new(format!(
            "libvips cannot create a probe image: {}",
            describe_vips_error(&e)
        ))
    })?;
    for format in formats {
        encode(&probe, *format, 60).map_err(|_| {
            ConfigError::new(format!(
                "libvips cannot encode {}: encoder verification failed ({})",
                format,
                take_vips_error_buffer()
            ))
        })?;
    }
    Ok(())
}

/// Source size limits, checked from the header before any pixel is
/// decoded. In units of 1_000_000 oriented pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelLimits {
    pub max_source_megapixels: u64,
    /// AVIF sources decode whole whatever the output width, at about 20 MB
    /// per megapixel, so they get their own, usually lower, limit.
    pub max_avif_source_megapixels: u64,
}

/// The largest output dimension each encoder accepts, measured against
/// libvips 8.18: WebP stops at 16383 px, libjpeg at 65500, and libheif's
/// AV1 encoder at 16384. An output past these fails in the encoder, after
/// the whole decode has been paid for.
fn max_output_dimension(format: OutputFormat) -> u64 {
    match format {
        OutputFormat::Webp => 16_383,
        OutputFormat::Jpeg => 65_500,
        OutputFormat::Avif => 16_384,
    }
}

/// Derive one image: decode `source_bytes`, apply the pipeline above, and
/// encode under `transform`.
///
/// `limits` bound the oriented `width * height` (checked u64 arithmetic,
/// in units of 1_000_000 pixels); AVIF sources use their own limit. If
/// either side of the comparison overflows u64, the source is rejected as
/// too large. So is a source whose output would exceed what the encoder
/// accepts on either axis (a very tall image narrower than the request is
/// never downscaled).
///
/// `source_bytes` is taken by value and freed once the pixels are decoded,
/// so it is not held through the encode.
///
/// This is CPU-bound synchronous work; the HTTP layer runs it on a blocking
/// thread while holding a derivation permit.
pub fn process_image(
    source_bytes: Vec<u8>,
    transform: &Transform,
    limits: &PixelLimits,
) -> Result<Vec<u8>, ProcessError> {
    let kind = sniff_loader(&source_bytes)?;

    if kind == SniffedKind::Heif && !is_avif_brand(&source_bytes) {
        return Err(undecodable("HEIF container is not AVIF (ftyp brand)"));
    }

    // Header-only open: libvips reads metadata immediately but defers all
    // pixel decoding until pixels are pulled, which never happens on this
    // handle.
    let header = VipsImage::new_from_buffer(&source_bytes, "").map_err(|e| {
        undecodable(format!(
            "cannot read image header: {}",
            describe_vips_error(&e)
        ))
    })?;

    if header.get_n_pages() > 1 {
        return Err(undecodable("animated or multi-page input"));
    }
    if kind == SniffedKind::Webp && webp_vp8x_animated(&source_bytes) {
        return Err(undecodable("animated WebP input"));
    }

    let width = header.get_width();
    let height = header.get_height();
    if width <= 0 || height <= 0 {
        return Err(undecodable("image header reports empty dimensions"));
    }

    // EXIF orientation before limits: 5..=8 rotate by 90/270 degrees and
    // swap the oriented axes. The product is unchanged by the swap, but the
    // contract requires the check to apply to oriented dimensions.
    let (oriented_w, oriented_h) = if header.get_orientation() >= 5 {
        (height as u64, width as u64)
    } else {
        (width as u64, height as u64)
    };
    drop(header);

    let max_megapixels = if kind == SniffedKind::Heif {
        limits.max_avif_source_megapixels
    } else {
        limits.max_source_megapixels
    };
    let pixels = oriented_w.checked_mul(oriented_h);
    let limit = max_megapixels.checked_mul(1_000_000);
    match (pixels, limit) {
        (Some(p), Some(l)) if p <= l => {}
        _ => return Err(ProcessError::TooManyPixels),
    }

    // Fused decode + auto-rotate + downscale-only resize. `height` is set
    // to the operation maximum so the requested width is the only
    // constraint; `Size::Down` keeps a narrower source at its original
    // dimensions (never upscale). Widths are capped at 16384 by request
    // parsing and configuration, so the i32 cast cannot truncate.
    let target_width = transform.width as i32;
    // Verified against libvips 8.18 + libvips-rust 2.3.0:
    // - Both profile fallbacks point at the built-in sRGB profile, so
    //   output is normalized to sRGB, which is what the encoders expect.
    // - The `fail_on` struct field still does not reach the underlying
    //   loader (same quirk as the 1.6.1 bindings), so corrupt input would
    //   decode partially. Passing `fail-on=error` through the loader
    //   option string does work; corrupt or truncated pixel data then
    //   errors at evaluation time below.
    // `no_rotate` is left at its default `false`: EXIF orientation is
    // applied before the resize.
    let thumb_options = ThumbnailBufferOptions {
        option_string: Some("fail-on=error".to_string()),
        height: 10_000_000,
        size: Size::Down,
        input_profile: Some("srgb".to_string()),
        output_profile: Some("srgb".to_string()),
        ..ThumbnailBufferOptions::default()
    };
    let resized = ops::thumbnail_buffer_with_opts(&source_bytes, target_width, &thumb_options)
        .map_err(|e| undecodable(format!("cannot decode source: {}", describe_vips_error(&e))))?;

    // A source narrower than the request is not downscaled, so a very
    // tall one keeps its height; refuse what the encoder would reject
    // before decoding and encoding it. The pipeline is usually still lazy
    // here, so no pixel has been decoded. One that thumbnail must rotate
    // (EXIF orientation 5..=8) is already decoded inside thumbnail_buffer;
    // its cost stays within the megapixel limit, and it is still refused
    // before the encode.
    let longest = resized.get_width().max(resized.get_height());
    if u64::try_from(longest).unwrap_or(u64::MAX) > max_output_dimension(transform.format) {
        return Err(ProcessError::TooManyPixels);
    }

    // Force full evaluation now. Truncated or corrupt pixel data fails here
    // (a source problem), instead of surfacing later inside the encoder.
    let decoded = VipsImage::image_copy_memory(resized).map_err(|e| {
        undecodable(format!(
            "cannot decode source pixels: {}",
            describe_vips_error(&e)
        ))
    })?;
    // The decoded copy owns its pixels; the source is not needed again.
    drop(source_bytes);

    // Alpha policy: WebP and AVIF preserve transparency; JPEG cannot carry
    // it, so flatten onto white — but only when alpha is actually present.
    let output = if transform.format == OutputFormat::Jpeg && decoded.image_hasalpha() {
        let flatten_options = FlattenOptions {
            background: vec![255.0, 255.0, 255.0],
            ..FlattenOptions::default()
        };
        ops::flatten_with_opts(&decoded, &flatten_options).map_err(|e| ProcessError::Flatten {
            detail: describe_vips_error(&e),
        })?
    } else {
        decoded
    };

    encode(&output, transform.format, transform.quality as i32).map_err(|e| ProcessError::Encode {
        detail: describe_vips_error(&e),
    })
}

/// AV1 encoder effort, on libvips' scale of 0 (fastest) to 9; libvips
/// defaults to 4. AVIF is the most expensive output and effort is most of
/// its cost: a 1920 px wide photograph takes about 0.3 s to encode at 3 and
/// 1.2 s at 4. The file is the same size within a few percent and PSNR is
/// 0.1 to 0.4 dB lower. Effort 2 is a third faster again but loses another
/// 0.5 dB. The one cost in memory is transparency: encoding an image with
/// an alpha channel peaks 40 to 80 MB higher at 3.
/// `scripts/bench/bench.sh` on an image built with each setting shows the
/// difference in time, memory, and size.
const AVIF_EFFORT: i32 = 3;

/// Encode `image` as `format` at `quality`, stripping all source metadata.
fn encode(
    image: &VipsImage,
    format: OutputFormat,
    quality: i32,
) -> Result<Vec<u8>, libvips::error::Error> {
    match format {
        OutputFormat::Jpeg => ops::jpegsave_buffer_with_opts(
            image,
            &JpegsaveBufferOptions {
                q: quality,
                keep: ForeignKeep::None,
                ..JpegsaveBufferOptions::default()
            },
        ),
        OutputFormat::Webp => ops::webpsave_buffer_with_opts(
            image,
            &WebpsaveBufferOptions {
                q: quality,
                keep: ForeignKeep::None,
                ..WebpsaveBufferOptions::default()
            },
        ),
        OutputFormat::Avif => ops::heifsave_buffer_with_opts(
            image,
            &HeifsaveBufferOptions {
                q: quality,
                bitdepth: 8,
                effort: AVIF_EFFORT,
                compression: ForeignHeifCompression::Av1,
                keep: ForeignKeep::None,
                ..HeifsaveBufferOptions::default()
            },
        ),
    }
}

/// Ask libvips which buffer loader it would use for these bytes and map it
/// through the whitelist. `None` from libvips (no loader at all) and any
/// non-whitelisted loader are both undecodable.
fn sniff_loader(bytes: &[u8]) -> Result<SniffedKind, ProcessError> {
    let Some(name) = vips_ffi::find_load_buffer(bytes) else {
        // find_load_buffer leaves a message in the global error buffer.
        let detail = take_vips_error_buffer();
        return Err(undecodable(format!(
            "no image loader accepts these bytes: {detail}"
        )));
    };
    let lower = name.to_ascii_lowercase();
    let codec = lower
        .strip_prefix("vipsforeignload")
        .and_then(|rest| rest.strip_suffix("buffer"))
        .unwrap_or("");
    LOADER_TOKENS
        .iter()
        .find(|(token, _)| codec == *token)
        .map(|(_, kind)| *kind)
        .ok_or_else(|| undecodable(format!("unsupported image loader: {name}")))
}

/// True when the bytes start with an ISO-BMFF `ftyp` box that declares an
/// AVIF brand — `avif` (still) or `avis` (sequence; sequences are then
/// rejected by the multi-page check) — as either the major brand or one of
/// the compatible brands. MIAF files (major brand `mif1`) commonly carry
/// `avif` only in the compatible-brands list; HEIC files declare neither
/// brand anywhere and stay rejected.
fn is_avif_brand(bytes: &[u8]) -> bool {
    // Size (4), "ftyp" (4), major brand (4), minor version (4), then
    // compatible brands up to the declared box size. The size is caller
    // data: one below the 16-byte header (including the 0 "to end of file"
    // and 1 "64-bit size" escapes) is not a usable ftyp box.
    let Some(([size, ftyp, major, _minor], rest)) = bytes.as_chunks::<4>().0.split_first_chunk()
    else {
        return false;
    };
    if ftyp != b"ftyp" {
        return false;
    }
    let box_len = u32::from_be_bytes(*size) as usize;
    let Some(compatible_len) = box_len.checked_sub(16) else {
        return false;
    };
    let is_avif = |brand: &[u8; 4]| matches!(brand, b"avif" | b"avis");
    is_avif(major) || rest.iter().take(compatible_len / 4).any(is_avif)
}

/// True when a WebP RIFF container has an extended (VP8X) header with the
/// animation flag set. Used in addition to `n-pages` in case the loader
/// does not surface frame-count metadata from a header-only open.
fn webp_vp8x_animated(bytes: &[u8]) -> bool {
    bytes.len() > 20 && &bytes[12..16] == b"VP8X" && (bytes[20] & 0x02) != 0
}

fn undecodable(detail: impl Into<String>) -> ProcessError {
    ProcessError::Undecodable {
        detail: detail.into(),
    }
}

/// Best-effort diagnostic: binding error plus whatever is currently in the
/// process-global libvips error buffer (which is then cleared). Concurrent
/// operations may interleave buffer contents; details are for logs only.
fn describe_vips_error(err: &libvips::error::Error) -> String {
    let buffer = take_vips_error_buffer();
    if buffer.is_empty() {
        err.to_string()
    } else {
        format!("{err}: {buffer}")
    }
}

/// Return the buffer content as an owned, trimmed String and clear the
/// buffer. `vips_error_buffer_copy` copies and clears under one lock, so a
/// message another thread writes afterwards is kept for that thread.
/// Empty when the buffer is empty; non-UTF-8 bytes are replaced — the
/// buffer is best-effort diagnostics only.
fn take_vips_error_buffer() -> String {
    init_vips();
    vips_ffi::error_buffer_copy().trim().to_string()
}

/// One of the two places in the crate allowed to use `unsafe` (the crate
/// roots are `#![deny(unsafe_code)]`; the other is `allocator::glibc`): raw
/// libvips calls with no safe wrapper in the pinned `libvips = "=2.3.0"`
/// bindings. Keep this module minimal and keep `unsafe` out of call sites;
/// everything else must go through `VipsApp`'s safe methods.
///
/// Error-buffer reads come here too: `VipsApp::error_buffer` borrows the
/// process-global buffer as `&str` with no lock held, so another thread's
/// failing operation can rewrite it while it is read.
#[allow(unsafe_code)]
mod vips_ffi {
    use std::ffi::CStr;
    use std::os::raw::c_void;

    use libvips::bindings;

    /// Ask libvips which buffer loader it would pick for these bytes.
    /// Returns the loader's GObject class name (e.g.
    /// "VipsForeignLoadJpegBuffer"), or `None` when no loader accepts the
    /// bytes — libvips then leaves a message in the global error buffer.
    pub fn find_load_buffer(bytes: &[u8]) -> Option<String> {
        // SAFETY: `bytes.as_ptr()` is valid for `bytes.len()` bytes for
        // the whole call and libvips only reads the buffer (it sniffs a
        // prefix). The returned pointer is either null or a libvips-owned
        // static class-name string valid for the process lifetime; it is
        // copied into an owned String here, so nothing borrowed escapes.
        unsafe {
            let ptr = bindings::vips_foreign_find_load_buffer(
                bytes.as_ptr() as *const c_void,
                bytes.len() as _,
            );
            (!ptr.is_null()).then(|| CStr::from_ptr(ptr).to_string_lossy().into_owned())
        }
    }

    /// Take the process-global libvips error buffer: copied and cleared
    /// under libvips' lock. Concurrent failures may still interleave
    /// messages; the read itself is safe.
    pub fn error_buffer_copy() -> String {
        // SAFETY: `vips_error_buffer_copy` copies and clears the buffer
        // under libvips' own lock and returns a newly allocated NUL-terminated string
        // owned by the caller (never null in practice; checked anyway). It
        // is copied into an owned String, then released with `g_free`, the
        // GLib allocator it came from, exactly once.
        unsafe {
            let ptr = bindings::vips_error_buffer_copy();
            if ptr.is_null() {
                return String::new();
            }
            let copy = CStr::from_ptr(ptr).to_string_lossy().into_owned();
            bindings::g_free(ptr as *mut c_void);
            copy
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ------------------------------------------------ vips error plumbing

    /// The libvips error buffer is process-global; tests that touch it must
    /// not interleave with each other.
    static VIPS_ERROR_BUFFER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Push `message` into the process-global libvips error buffer through
    /// the safe `VipsApp` API. The binding passes the message as the printf
    /// format string of `vips_error`, so it must not contain `%`.
    fn set_vips_error(message: &str) {
        assert!(
            !message.contains('%'),
            "message would be interpreted as a printf format"
        );
        vips_app()
            .error("pixtega-test", message)
            .expect("set libvips error buffer");
    }

    #[test]
    fn take_vips_error_buffer_returns_and_clears_the_message() {
        init_vips();
        let _guard = VIPS_ERROR_BUFFER_LOCK.lock().unwrap();
        let _ = take_vips_error_buffer(); // drain anything left behind
        set_vips_error("buffered diagnostic");
        let taken = take_vips_error_buffer();
        assert!(
            taken.contains("buffered diagnostic"),
            "buffer content must be returned, got {taken:?}"
        );
        assert_eq!(
            take_vips_error_buffer(),
            "",
            "the buffer must be cleared by the first take"
        );
    }

    #[test]
    fn describe_vips_error_includes_binding_error_and_buffer() {
        init_vips();
        let _guard = VIPS_ERROR_BUFFER_LOCK.lock().unwrap();
        let err = VipsImage::new_from_buffer(b"not an image", "")
            .expect_err("garbage bytes must not load");
        let _ = take_vips_error_buffer(); // drain: exercise the empty case
        assert_eq!(describe_vips_error(&err), err.to_string());

        set_vips_error("extra context");
        let described = describe_vips_error(&err);
        assert!(
            described.starts_with(&err.to_string()),
            "description must start with the binding error, got {described:?}"
        );
        assert!(
            described.contains("extra context"),
            "description must include the buffer content, got {described:?}"
        );
    }

    // ------------------------------------------------ AVIF brand check

    fn ftyp(size: u32, major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut bytes = size.to_be_bytes().to_vec();
        bytes.extend_from_slice(b"ftyp");
        bytes.extend_from_slice(major);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        for brand in compatible {
            bytes.extend_from_slice(*brand);
        }
        bytes
    }

    #[test]
    fn avif_brand_is_found_as_major_or_compatible_brand() {
        assert!(is_avif_brand(&ftyp(16, b"avif", &[])));
        assert!(is_avif_brand(&ftyp(24, b"mif1", &[b"miaf", b"avif"])));
        assert!(!is_avif_brand(&ftyp(24, b"heic", &[b"mif1", b"heic"])));
    }

    #[test]
    fn compatible_brands_beyond_the_declared_box_are_ignored() {
        assert!(!is_avif_brand(&ftyp(20, b"mif1", &[b"miaf", b"avif"])));
        // A declared size past the end of the bytes reads what is there.
        assert!(is_avif_brand(&ftyp(1 << 20, b"mif1", &[b"avif"])));
    }

    /// Declared box sizes below the 16-byte header, including the 0 and 1
    /// escapes, are rejected instead of panicking on an inverted slice.
    #[test]
    fn undersized_or_truncated_ftyp_boxes_are_not_avif() {
        for size in [0, 1, 8, 15] {
            assert!(
                !is_avif_brand(&ftyp(size, b"heic", &[b"avif"])),
                "size {size}"
            );
        }
        assert!(!is_avif_brand(&ftyp(24, b"avif", &[])[..15]));
        assert!(!is_avif_brand(b"\0\0\0\x18ftypavif"));
    }
}
