pub mod cache;
pub mod raw_preview;

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{NaiveDate, NaiveDateTime};
use exif::{Context, Exif, In, Reader, Tag, Value};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use thiserror::Error;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::model::{ExifSummary, apply_exif_orientation_dims};

const EXIF_HEADER_READ_LIMIT: usize = 256 * 1024;
const FUJI_RAF_MAGIC: &[u8] = b"FUJIFILMCCD-RAW";
const RAW_EXTENSIONS: &[&str] = &[
    "raf", "dng", "arw", "cr2", "cr3", "nef", "orf", "rw2", "pef", "srw",
];

/// Errors produced while decoding JPEG files, extracting RAW previews, or reading photo files.
#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JPEG decode error: {0}")]
    Jpeg(String),

    #[error("WebP decode error: {0}")]
    Webp(String),

    #[error("unsupported photo format: {0}")]
    UnsupportedFormat(String),

    #[error("no valid embedded JPEG preview found in RAW file: {0}")]
    NoEmbeddedPreview(String),

    #[error("invalid decoded image dimensions: {0}")]
    InvalidDimensions(String),
}

/// Decoded upright RGBA8 sRGB image buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Sanitized GPS metadata extracted from EXIF tags.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExifGps {
    pub latitude_ref: Option<String>,
    pub latitude: Option<[(u32, u32); 3]>,
    pub longitude_ref: Option<String>,
    pub longitude: Option<[(u32, u32); 3]>,
    pub altitude_ref: Option<u8>,
    pub altitude: Option<(u32, u32)>,
}

fn sanitize_gps_ref(raw: Option<&str>, allowed: &[&str]) -> Option<String> {
    let cleaned = raw?.replace('\0', "");
    let norm = cleaned.trim().to_ascii_uppercase();
    allowed.contains(&norm.as_str()).then_some(norm)
}

impl ExifGps {
    /// Validates and normalizes GPS pairs (latitude, longitude, altitude), returning `None` if no pair is valid.
    pub fn sanitized(&self) -> Option<ExifGps> {
        let (latitude_ref, latitude) = match (
            sanitize_gps_ref(self.latitude_ref.as_deref(), &["N", "S"]),
            self.latitude
                .filter(|coords| coords.iter().all(|&(_, denom)| denom > 0)),
        ) {
            (Some(r), Some(coords)) => (Some(r), Some(coords)),
            _ => (None, None),
        };

        let (longitude_ref, longitude) = match (
            sanitize_gps_ref(self.longitude_ref.as_deref(), &["E", "W"]),
            self.longitude
                .filter(|coords| coords.iter().all(|&(_, denom)| denom > 0)),
        ) {
            (Some(r), Some(coords)) => (Some(r), Some(coords)),
            _ => (None, None),
        };

        let (altitude_ref, altitude) = match (
            self.altitude_ref.filter(|&v| v <= 1),
            self.altitude.filter(|&(_, denom)| denom > 0),
        ) {
            (Some(r), Some(alt)) => (Some(r), Some(alt)),
            _ => (None, None),
        };

        if latitude.is_none() && longitude.is_none() && altitude.is_none() {
            return None;
        }
        Some(ExifGps {
            latitude_ref,
            latitude,
            longitude_ref,
            longitude,
            altitude_ref,
            altitude,
        })
    }
}

/// Header-only EXIF metadata extracted from an image or RAW file.
#[derive(Debug, Clone, PartialEq)]
pub struct ExifHeader {
    pub orientation: u16,
    pub capture_time: Option<NaiveDateTime>,
    pub summary: ExifSummary,
    pub gps: Option<ExifGps>,
}

impl Default for ExifHeader {
    fn default() -> Self {
        Self {
            orientation: 1,
            capture_time: None,
            summary: ExifSummary::default(),
            gps: None,
        }
    }
}

/// Returns `true` for supported JPEG file extensions (case-insensitive, optional leading dot).
pub fn is_jpeg_ext(ext: &str) -> bool {
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("jpeg")
}

/// Returns `true` for supported RAW camera file extensions (case-insensitive, optional leading dot).
pub fn is_raw_ext(ext: &str) -> bool {
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    RAW_EXTENSIONS
        .iter()
        .any(|candidate| ext.eq_ignore_ascii_case(candidate))
}

/// Returns `true` if `ext` is either a supported JPEG or RAW extension.
pub fn is_supported_ext(ext: &str) -> bool {
    is_jpeg_ext(ext) || is_raw_ext(ext)
}

/// Returns `true` for WebP file extensions (used for disposable offline cache previews).
pub fn is_webp_ext(ext: &str) -> bool {
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    ext.eq_ignore_ascii_case("webp")
}

/// Reads EXIF orientation, capture timestamp, and camera/exposure metadata from a file header.
///
/// Reads only a bounded header prefix (up to 256 KB) and never fails; missing or corrupt EXIF
/// returns default values (`orientation = 1`).
pub fn read_exif_header(path: &Path) -> ExifHeader {
    read_exif_header_inner(path).unwrap_or_default()
}

fn read_exif_header_inner(path: &Path) -> Option<ExifHeader> {
    let mut file = File::open(path).ok()?;
    let mut head = [0u8; 16];
    let n = file.read(&mut head).ok()?;
    if n < 4 {
        return None;
    }

    // Fast path for JPEG: stream only up to the APP1 EXIF segment instead of reading 256 KB.
    if head[0] == 0xFF && head[1] == 0xD8 {
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut reader = std::io::BufReader::with_capacity(16 * 1024, file);
        let exif = Reader::new()
            .continue_on_error(true)
            .read_from_container(&mut reader)
            .or_else(|err| err.distill_partial_result(|_| {}))
            .ok()?;
        return Some(extract_exif_header(&exif));
    }

    file.seek(SeekFrom::Start(0)).ok()?;
    let mut prefix = Vec::new();
    (&mut file)
        .take(EXIF_HEADER_READ_LIMIT as u64)
        .read_to_end(&mut prefix)
        .ok()?;

    if prefix.starts_with(FUJI_RAF_MAGIC) && prefix.len() >= 0x5C {
        let jpeg_off = u64::from(u32::from_be_bytes([
            prefix[0x54],
            prefix[0x55],
            prefix[0x56],
            prefix[0x57],
        ]));
        if (jpeg_off as usize) < prefix.len() {
            return parse_exif_from_container_bytes(&prefix[jpeg_off as usize..]);
        }
        file.seek(SeekFrom::Start(jpeg_off)).ok()?;
        let mut jpeg_prefix = Vec::new();
        (&mut file)
            .take(EXIF_HEADER_READ_LIMIT as u64)
            .read_to_end(&mut jpeg_prefix)
            .ok()?;
        return parse_exif_from_container_bytes(&jpeg_prefix);
    }

    if let Some(parsed) = parse_exif_from_container_bytes(&prefix) {
        return Some(parsed);
    }

    // Fallback for Canon CR3 ISO-BMFF where EXIF lives in moov/uuid CMT1+CMT2 or PRVW box
    if n >= 12 && &head[4..8] == b"ftyp" {
        return read_cr3_exif_header(&mut file);
    }

    None
}

fn parse_exif_from_container_bytes(bytes: &[u8]) -> Option<ExifHeader> {
    let mut cursor = Cursor::new(bytes);
    let exif = Reader::new()
        .continue_on_error(true)
        .read_from_container(&mut cursor)
        .or_else(|err| err.distill_partial_result(|_| {}))
        .ok()?;
    Some(extract_exif_header(&exif))
}

fn exif_orientation_tag_from_bytes(bytes: &[u8]) -> Option<u16> {
    let mut cursor = Cursor::new(bytes);
    let exif = Reader::new()
        .continue_on_error(true)
        .read_from_container(&mut cursor)
        .or_else(|err| err.distill_partial_result(|_| {}))
        .ok()?;
    let val = exif
        .get_field(Tag::Orientation, In::PRIMARY)?
        .value
        .get_uint(0)?;
    (1..=8).contains(&val).then_some(val as u16)
}

#[derive(Default)]
struct Cr3ExifState {
    header: ExifHeader,
    found_any: bool,
    capture_is_original: bool,
}

fn read_cr3_exif_header(file: &mut File) -> Option<ExifHeader> {
    let file_len = file.metadata().ok()?.len();
    let mut state = Cr3ExifState::default();
    scan_cr3_exif_boxes(file, 0, file_len, 0, &mut state);
    state.found_any.then_some(state.header)
}

fn scan_cr3_exif_boxes(file: &mut File, start: u64, end: u64, depth: u8, state: &mut Cr3ExifState) {
    if depth > 8 {
        return;
    }
    let mut pos = start;
    while let Some((box_type, payload_start, box_end)) =
        raw_preview::read_isobmff_box_header(file, pos, end)
    {
        match &box_type {
            b"moov" => scan_cr3_exif_boxes(file, payload_start, box_end, depth + 1, state),
            b"uuid" if payload_start + 24 <= box_end => {
                scan_cr3_exif_boxes(file, payload_start + 16, box_end, depth + 1, state);
            }
            b"CMT1" | b"CMT2" => {
                let len = box_end - payload_start;
                if len <= EXIF_HEADER_READ_LIMIT as u64
                    && file.seek(SeekFrom::Start(payload_start)).is_ok()
                {
                    let mut raw = vec![0u8; len as usize];
                    if file.read_exact(&mut raw).is_ok()
                        && let Ok(exif) = Reader::new()
                            .continue_on_error(true)
                            .read_raw(raw)
                            .or_else(|e| e.distill_partial_result(|_| {}))
                    {
                        let allow_tiff_fallback = &box_type == b"CMT2";
                        let (part, is_orig) =
                            extract_exif_header_with_options(&exif, allow_tiff_fallback);
                        merge_exif_headers(state, part, is_orig);
                    }
                }
            }
            b"PRVW" => {
                let len = (box_end - payload_start).min(EXIF_HEADER_READ_LIMIT as u64);
                if len >= 4 && file.seek(SeekFrom::Start(payload_start)).is_ok() {
                    let mut buf = vec![0u8; len as usize];
                    if file.read_exact(&mut buf).is_ok()
                        && let Some(soi) = buf.windows(2).position(|w| w == [0xFF, 0xD8])
                        && let Some((part, is_orig)) = parse_exif_from_jpeg_with_origin(&buf[soi..])
                    {
                        merge_exif_headers(state, part, is_orig);
                    }
                }
            }
            _ => {}
        }
        if box_end <= pos {
            break;
        }
        pos = box_end;
    }
}

fn parse_exif_from_jpeg_with_origin(bytes: &[u8]) -> Option<(ExifHeader, bool)> {
    let mut cursor = Cursor::new(bytes);
    let exif = Reader::new()
        .continue_on_error(true)
        .read_from_container(&mut cursor)
        .or_else(|err| err.distill_partial_result(|_| {}))
        .ok()?;
    Some(extract_exif_header_with_options(&exif, false))
}

fn merge_exif_headers(state: &mut Cr3ExifState, src: ExifHeader, src_capture_is_original: bool) {
    state.found_any = true;
    let dst = &mut state.header;
    if dst.orientation == 1 && src.orientation != 1 {
        dst.orientation = src.orientation;
    }
    if src.capture_time.is_some()
        && (dst.capture_time.is_none() || (!state.capture_is_original && src_capture_is_original))
    {
        dst.capture_time = src.capture_time;
        state.capture_is_original = src_capture_is_original;
    }
    if dst.summary.make.is_none() {
        dst.summary.make = src.summary.make;
    }
    if dst.summary.model.is_none() {
        dst.summary.model = src.summary.model;
    }
    if dst.summary.lens.is_none() {
        dst.summary.lens = src.summary.lens;
    }
    if dst.summary.focal_length_mm.is_none() {
        dst.summary.focal_length_mm = src.summary.focal_length_mm;
    }
    if dst.summary.aperture_f.is_none() {
        dst.summary.aperture_f = src.summary.aperture_f;
    }
    if dst.summary.exposure_time_sec.is_none() {
        dst.summary.exposure_time_sec = src.summary.exposure_time_sec;
    }
    if dst.summary.shutter.is_none() {
        dst.summary.shutter = src.summary.shutter;
    }
    if dst.summary.iso.is_none() {
        dst.summary.iso = src.summary.iso;
    }
    if dst.summary.copyright.is_none() {
        dst.summary.copyright = src.summary.copyright;
    }
    if dst.gps.is_none() {
        dst.gps = src.gps;
    }
}

fn extract_exif_header(exif: &Exif) -> ExifHeader {
    extract_exif_header_with_options(exif, false).0
}

fn get_primary_field(exif: &Exif, tag: Tag, allow_tiff_fallback: bool) -> Option<&exif::Field> {
    exif.get_field(tag, In::PRIMARY).or_else(|| {
        allow_tiff_fallback
            .then(|| exif.get_field(Tag(Context::Tiff, tag.number()), In::PRIMARY))
            .flatten()
    })
}

fn extract_exif_header_with_options(exif: &Exif, allow_tiff_fallback: bool) -> (ExifHeader, bool) {
    let orientation = get_primary_field(exif, Tag::Orientation, allow_tiff_fallback)
        .and_then(|f| f.value.get_uint(0))
        .filter(|&v| (1..=8).contains(&v))
        .map_or(1, |v| v as u16);

    let (capture_time, capture_is_original) = if let Some(dt) =
        [Tag::DateTimeOriginal, Tag::DateTimeDigitized]
            .into_iter()
            .find_map(|tag| parse_exif_datetime_tag(exif, tag, allow_tiff_fallback))
    {
        (Some(dt), true)
    } else {
        (
            parse_exif_datetime_tag(exif, Tag::DateTime, allow_tiff_fallback),
            false,
        )
    };

    let make = read_ascii_tag(exif, Tag::Make, false, allow_tiff_fallback);
    let model = read_ascii_tag(exif, Tag::Model, false, allow_tiff_fallback);
    let lens = read_ascii_tag(exif, Tag::LensModel, false, allow_tiff_fallback);
    let focal_length_mm = read_positive_rational_f32(exif, Tag::FocalLength, allow_tiff_fallback);
    let aperture_f =
        read_positive_rational_f32(exif, Tag::FNumber, allow_tiff_fallback).or_else(|| {
            read_rational_f32(exif, Tag::ApertureValue, allow_tiff_fallback)
                .map(|apex| 2.0_f32.powf(apex * 0.5))
        });
    let exposure_time_sec = get_primary_field(exif, Tag::ExposureTime, allow_tiff_fallback)
        .and_then(|f| match &f.value {
            Value::Rational(rats) => rats
                .iter()
                .find(|r| r.num > 0 && r.denom > 0)
                .map(|r| (r.num, r.denom)),
            _ => None,
        });
    let shutter = exposure_time_sec.and_then(|(num, denom)| format_shutter(num, denom));
    let iso = [
        Tag::PhotographicSensitivity,
        Tag::RecommendedExposureIndex,
        Tag::StandardOutputSensitivity,
    ]
    .into_iter()
    .find_map(|tag| {
        get_primary_field(exif, tag, allow_tiff_fallback)
            .and_then(|f| f.value.get_uint(0))
            .filter(|&v| v > 0)
    });
    let copyright = read_ascii_tag(exif, Tag::Copyright, true, allow_tiff_fallback);
    let gps = ExifGps {
        latitude_ref: read_ascii_tag(exif, Tag::GPSLatitudeRef, false, false),
        latitude: read_gps_rationals_3(exif, Tag::GPSLatitude),
        longitude_ref: read_ascii_tag(exif, Tag::GPSLongitudeRef, false, false),
        longitude: read_gps_rationals_3(exif, Tag::GPSLongitude),
        altitude_ref: exif
            .get_field(Tag::GPSAltitudeRef, In::PRIMARY)
            .and_then(|f| f.value.get_uint(0))
            .and_then(|v| u8::try_from(v).ok()),
        altitude: read_gps_rational_1(exif, Tag::GPSAltitude),
    }
    .sanitized();

    (
        ExifHeader {
            orientation,
            capture_time,
            summary: ExifSummary {
                make,
                model,
                lens,
                focal_length_mm,
                aperture_f,
                exposure_time_sec,
                shutter,
                iso,
                copyright,
            },
            gps,
        },
        capture_is_original,
    )
}

fn read_gps_rationals_3(exif: &Exif, tag: Tag) -> Option<[(u32, u32); 3]> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    let Value::Rational(rats) = &field.value else {
        return None;
    };
    if rats.len() != 3 {
        return None;
    }
    Some([
        (rats[0].num, rats[0].denom),
        (rats[1].num, rats[1].denom),
        (rats[2].num, rats[2].denom),
    ])
}

fn read_gps_rational_1(exif: &Exif, tag: Tag) -> Option<(u32, u32)> {
    let field = exif.get_field(tag, In::PRIMARY)?;
    let Value::Rational(rats) = &field.value else {
        return None;
    };
    let r = rats.first()?;
    Some((r.num, r.denom))
}

fn read_ascii_tag(
    exif: &Exif,
    tag: Tag,
    join_multiple: bool,
    allow_tiff_fallback: bool,
) -> Option<String> {
    let field = get_primary_field(exif, tag, allow_tiff_fallback)?;
    let Value::Ascii(parts) = &field.value else {
        return None;
    };
    let cleaned: Vec<String> = parts
        .iter()
        .filter_map(|raw| {
            let s = String::from_utf8_lossy(raw);
            let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
            (!trimmed.is_empty()).then(|| trimmed.to_string())
        })
        .collect();
    if cleaned.is_empty() {
        return None;
    }
    if join_multiple {
        Some(cleaned.join(" / "))
    } else {
        Some(cleaned.into_iter().next().unwrap())
    }
}

fn read_positive_rational_f32(exif: &Exif, tag: Tag, allow_tiff_fallback: bool) -> Option<f32> {
    read_rational_f32(exif, tag, allow_tiff_fallback).filter(|&v| v > 0.0)
}

fn read_rational_f32(exif: &Exif, tag: Tag, allow_tiff_fallback: bool) -> Option<f32> {
    let field = get_primary_field(exif, tag, allow_tiff_fallback)?;
    match &field.value {
        Value::Rational(rats) => rats
            .iter()
            .find(|r| r.denom != 0)
            .map(|r| (f64::from(r.num) / f64::from(r.denom)) as f32),
        Value::SRational(rats) => rats
            .iter()
            .find(|r| r.denom != 0)
            .map(|r| (f64::from(r.num) / f64::from(r.denom)) as f32),
        _ => None,
    }
}

fn parse_exif_datetime_tag(
    exif: &Exif,
    tag: Tag,
    allow_tiff_fallback: bool,
) -> Option<NaiveDateTime> {
    let field = get_primary_field(exif, tag, allow_tiff_fallback)?;
    let Value::Ascii(parts) = &field.value else {
        return None;
    };
    for raw in parts {
        if let Ok(dt) = exif::DateTime::from_ascii(raw)
            && let Some(date) =
                NaiveDate::from_ymd_opt(i32::from(dt.year), u32::from(dt.month), u32::from(dt.day))
            && let Some(ndt) = date.and_hms_opt(
                u32::from(dt.hour),
                u32::from(dt.minute),
                u32::from(dt.second),
            )
        {
            return Some(ndt);
        }
        let s = String::from_utf8_lossy(raw);
        let trimmed = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
        for fmt in ["%Y:%m:%d %H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
            if let Ok(ndt) = NaiveDateTime::parse_from_str(trimmed, fmt) {
                return Some(ndt);
            }
        }
    }
    None
}

fn format_shutter(num: u32, denom: u32) -> Option<String> {
    if num == 0 || denom == 0 {
        return None;
    }
    let sec = f64::from(num) / f64::from(denom);
    if num >= denom {
        if num.is_multiple_of(denom) {
            Some(format!("{}s", num / denom))
        } else {
            let formatted = format!("{sec:.1}");
            let clean = formatted.strip_suffix(".0").unwrap_or(&formatted);
            Some(format!("{clean}s"))
        }
    } else if denom.is_multiple_of(num) {
        Some(format!("1/{}s", denom / num))
    } else if sec >= 0.3 {
        let formatted = format!("{sec:.1}");
        let clean = formatted.strip_suffix(".0").unwrap_or(&formatted);
        Some(format!("{clean}s"))
    } else {
        let recip = (f64::from(denom) / f64::from(num)).round().max(1.0) as u32;
        Some(format!("1/{recip}s"))
    }
}

/// Decodes JPEG bytes into an upright tightly packed RGBA8 sRGB `DecodedImage`.
///
/// Handles 1-channel grayscale (`ColorSpace::Luma`) and 3-channel RGB/YCbCr JPEGs cleanly,
/// expanding them to RGBA8 (`alpha = 255`), and applies EXIF orientation `1..=8`.
pub fn decode_jpeg_bytes_srgb(bytes: &[u8], orientation: u16) -> Result<DecodedImage, DecodeError> {
    let options = DecoderOptions::default().jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder
        .decode_headers()
        .map_err(|e| DecodeError::Jpeg(e.to_string()))?;

    let info = decoder
        .info()
        .ok_or_else(|| DecodeError::Jpeg("missing JPEG header info".to_string()))?;
    let width = u32::from(info.width);
    let height = u32::from(info.height);
    if width == 0 || height == 0 {
        return Err(DecodeError::InvalidDimensions(format!("{width}x{height}")));
    }

    match decoder.input_colorspace() {
        Some(ColorSpace::Luma) => {
            let opts = decoder.options().jpeg_set_out_colorspace(ColorSpace::Luma);
            decoder.set_options(opts);
        }
        Some(ColorSpace::RGB) => {
            // zune-jpeg supports RGB->RGB directly (RGB->RGBA is unimplemented in zune-jpeg)
            let opts = decoder.options().jpeg_set_out_colorspace(ColorSpace::RGB);
            decoder.set_options(opts);
        }
        _ => {}
    }

    let raw_pixels = decoder
        .decode()
        .map_err(|e| DecodeError::Jpeg(e.to_string()))?;

    let pixel_count = usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .ok_or_else(|| DecodeError::InvalidDimensions(format!("{width}x{height}")))?;

    let rgba = expand_to_rgba8(raw_pixels, pixel_count)?;
    Ok(apply_exif_orientation(width, height, rgba, orientation))
}

fn expand_to_rgba8(pixels: Vec<u8>, pixel_count: usize) -> Result<Vec<u8>, DecodeError> {
    if pixels.len() == pixel_count * 4 {
        return Ok(pixels);
    }
    if pixels.len() == pixel_count * 3 {
        let mut rgba = Vec::with_capacity(pixel_count * 4);
        for rgb in pixels.as_chunks::<3>().0 {
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        return Ok(rgba);
    }
    if pixels.len() == pixel_count {
        let mut rgba = Vec::with_capacity(pixel_count * 4);
        for &y in &pixels {
            rgba.extend_from_slice(&[y, y, y, 255]);
        }
        return Ok(rgba);
    }
    Err(DecodeError::Jpeg(format!(
        "unexpected decoded byte count {} for {pixel_count} pixels",
        pixels.len()
    )))
}

fn apply_exif_orientation(
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    orientation: u16,
) -> DecodedImage {
    if !(2..=8).contains(&orientation) {
        return DecodedImage {
            width,
            height,
            rgba,
        };
    }

    let (out_w, out_h) = apply_exif_orientation_dims(width, height, orientation);
    let w = width as usize;
    let h = height as usize;
    let ow = out_w as usize;
    let oh = out_h as usize;

    let mut out = vec![0u8; rgba.len()];
    let (src, _) = rgba.as_chunks::<4>();
    let (dst, _) = out.as_chunks_mut::<4>();

    match orientation {
        2 => {
            for oy in 0..oh {
                let srow = &src[oy * w..(oy + 1) * w];
                let drow = &mut dst[oy * ow..(oy + 1) * ow];
                for (d, s) in drow.iter_mut().zip(srow.iter().rev()) {
                    *d = *s;
                }
            }
        }
        3 => {
            for (d, s) in dst.iter_mut().zip(src.iter().rev()) {
                *d = *s;
            }
        }
        4 => {
            for oy in 0..oh {
                let sy = h - 1 - oy;
                dst[oy * ow..(oy + 1) * ow].copy_from_slice(&src[sy * w..(sy + 1) * w]);
            }
        }
        5..=8 => {
            const TILE: usize = 32;
            for oy0 in (0..oh).step_by(TILE) {
                let oy1 = (oy0 + TILE).min(oh);
                for ox0 in (0..ow).step_by(TILE) {
                    let ox1 = (ox0 + TILE).min(ow);
                    match orientation {
                        5 => {
                            for oy in oy0..oy1 {
                                for ox in ox0..ox1 {
                                    dst[oy * ow + ox] = src[ox * w + oy];
                                }
                            }
                        }
                        6 => {
                            for oy in oy0..oy1 {
                                for ox in ox0..ox1 {
                                    dst[oy * ow + ox] = src[(h - 1 - ox) * w + oy];
                                }
                            }
                        }
                        7 => {
                            for oy in oy0..oy1 {
                                for ox in ox0..ox1 {
                                    dst[oy * ow + ox] = src[(h - 1 - ox) * w + (w - 1 - oy)];
                                }
                            }
                        }
                        8 => {
                            for oy in oy0..oy1 {
                                for ox in ox0..ox1 {
                                    dst[oy * ow + ox] = src[ox * w + (w - 1 - oy)];
                                }
                            }
                        }
                        _ => unreachable!(),
                    }
                }
            }
        }
        _ => unreachable!(),
    }

    DecodedImage {
        width: out_w,
        height: out_h,
        rgba: out,
    }
}

/// Computes `width * height * 4` safely, returning `None` on zero dims or `usize` overflow.
pub(crate) fn checked_rgba_len(width: u32, height: u32) -> Option<usize> {
    if width == 0 || height == 0 {
        return None;
    }
    usize::try_from(width)
        .ok()
        .and_then(|w| usize::try_from(height).ok().and_then(|h| w.checked_mul(h)))
        .and_then(|px| px.checked_mul(4))
}

/// Scales `(width, height)` proportionally so `max(w, h) <= max_dim`, returning `None` if any arg is `0`.
pub(crate) fn fit_dimensions_to_max(width: u32, height: u32, max_dim: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || max_dim == 0 {
        return None;
    }
    if width.max(height) <= max_dim {
        return Some((width, height));
    }
    if width >= height {
        let dst_h = ((f64::from(height) * f64::from(max_dim)) / f64::from(width))
            .round()
            .clamp(1.0, f64::from(max_dim)) as u32;
        Some((max_dim, dst_h))
    } else {
        let dst_w = ((f64::from(width) * f64::from(max_dim)) / f64::from(height))
            .round()
            .clamp(1.0, f64::from(max_dim)) as u32;
        Some((dst_w, max_dim))
    }
}

/// Resizes an RGBA8 buffer from `src_w x src_h` to `dst_w x dst_h` using Bilinear filtering.
pub(crate) fn resize_rgba_bilinear(
    rgba: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Result<Vec<u8>, String> {
    let src_len = checked_rgba_len(src_w, src_h)
        .ok_or_else(|| format!("invalid source RGBA dimensions {src_w}x{src_h}"))?;
    let _dst_len = checked_rgba_len(dst_w, dst_h)
        .ok_or_else(|| format!("invalid destination RGBA dimensions {dst_w}x{dst_h}"))?;
    if rgba.len() < src_len {
        return Err(format!(
            "source RGBA buffer length {} smaller than expected {src_len}",
            rgba.len()
        ));
    }
    if (src_w, src_h) == (dst_w, dst_h) {
        return Ok(rgba[..src_len].to_vec());
    }

    let src_view = ImageRef::new(src_w, src_h, &rgba[..src_len], PixelType::U8x4)
        .map_err(|e| e.to_string())?;
    let mut dst_view = Image::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    resizer
        .resize(&src_view, &mut dst_view, &options)
        .map_err(|e| e.to_string())?;
    Ok(dst_view.into_vec())
}

/// Decodes a JPEG or RAW photo file (via embedded JPEG preview) into an upright RGBA8 sRGB image.
///
/// Reads EXIF orientation from the photo (or embedded JPEG bytes) and applies it so the
/// returned `DecodedImage` is always upright.
pub fn decode_photo_file(path: &Path) -> Result<DecodedImage, DecodeError> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default();

    if is_jpeg_ext(ext) {
        let bytes = std::fs::read(path)?;
        let orientation = exif_orientation_tag_from_bytes(&bytes).unwrap_or(1);
        decode_jpeg_bytes_srgb(&bytes, orientation)
    } else if is_raw_ext(ext) {
        let jpeg_bytes = raw_preview::extract_raw_embedded_jpeg(path)?;
        let orientation = exif_orientation_tag_from_bytes(&jpeg_bytes)
            .unwrap_or_else(|| read_exif_header(path).orientation);
        decode_jpeg_bytes_srgb(&jpeg_bytes, orientation)
    } else if is_webp_ext(ext) {
        let bytes = std::fs::read(path)?;
        let (rgba, width, height) =
            zenwebp::oneshot::decode_rgba(&bytes).map_err(|e| DecodeError::Webp(e.to_string()))?;
        if width == 0 || height == 0 || checked_rgba_len(width, height) != Some(rgba.len()) {
            return Err(DecodeError::InvalidDimensions(format!(
                "{width}x{height} (len={})",
                rgba.len()
            )));
        }
        Ok(DecodedImage {
            width,
            height,
            rgba,
        })
    } else {
        Err(DecodeError::UnsupportedFormat(path.display().to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::{encode_luma_jpeg, encode_rgb_jpeg, inject_exif_into_jpeg};
    use chrono::NaiveDate;
    use exif::{Field, In, Rational, Tag, Value};
    use jpeg_encoder::{ColorType, Encoder};
    use tempfile::TempDir;

    fn build_exif_bytes(fields: Vec<Field>) -> Vec<u8> {
        crate::test_fixtures::build_exif_bytes(&fields)
    }

    #[test]
    fn decodes_rgb_jpeg_to_rgba8() {
        let w = 16u16;
        let h = 10u16;
        let mut rgb = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
        for _ in 0..(usize::from(w) * usize::from(h)) {
            rgb.extend_from_slice(&[20, 140, 220]);
        }
        let jpeg = encode_rgb_jpeg(w, h, &rgb, 98);
        let img = decode_jpeg_bytes_srgb(&jpeg, 1).unwrap();
        assert_eq!(img.width, 16);
        assert_eq!(img.height, 10);
        assert_eq!(img.rgba.len(), 16 * 10 * 4);
        for px in img.rgba.as_chunks::<4>().0 {
            assert_eq!(px[3], 255);
            assert!((px[0] as i16 - 20).abs() <= 5);
            assert!((px[1] as i16 - 140).abs() <= 5);
            assert!((px[2] as i16 - 220).abs() <= 5);
        }
    }

    #[test]
    fn decodes_grayscale_monochrome_jpeg_to_rgba8() {
        let w = 16u16;
        let h = 10u16;
        let luma: Vec<u8> = (0..(usize::from(w) * usize::from(h)))
            .map(|i| ((i * 7) % 256) as u8)
            .collect();
        let jpeg = encode_luma_jpeg(w, h, &luma, 98);
        let img = decode_jpeg_bytes_srgb(&jpeg, 1).unwrap();
        assert_eq!(img.width, 16);
        assert_eq!(img.height, 10);
        assert_eq!(img.rgba.len(), 16 * 10 * 4);
        for px in img.rgba.as_chunks::<4>().0 {
            assert_eq!(px[0], px[1]);
            assert_eq!(px[1], px[2]);
            assert_eq!(px[3], 255);
        }
    }

    #[test]
    fn applies_exif_orientation_6_to_portrait_jpeg() {
        let w = 12u16;
        let h = 8u16;
        let mut rgb = vec![0u8; usize::from(w) * usize::from(h) * 3];
        for px in rgb.as_chunks_mut::<3>().0 {
            px.copy_from_slice(&[0, 0, 240]);
        }
        rgb[0..3].copy_from_slice(&[240, 0, 0]);

        let jpeg = encode_rgb_jpeg(w, h, &rgb, 100);
        let img = decode_jpeg_bytes_srgb(&jpeg, 6).unwrap();
        assert_eq!(img.width, 8);
        assert_eq!(img.height, 12);
        let tr = 7 * 4;
        assert!(
            img.rgba[tr] > 180,
            "expected red at top-right, got {:?}",
            &img.rgba[tr..tr + 4]
        );
        assert!(img.rgba[tr + 2] < 80);
        assert!(img.rgba[2] > 180);
    }

    #[test]
    fn applies_all_exif_orientations_1_through_8() {
        let w = 16u16;
        let h = 8u16;
        let mut rgb = vec![0u8; usize::from(w) * usize::from(h) * 3];
        for y in 0..h {
            for x in 0..w {
                let color = match (x < 8, y < 4) {
                    (true, true) => [240, 0, 0],
                    (false, true) => [0, 240, 0],
                    (true, false) => [0, 0, 240],
                    (false, false) => [240, 240, 0],
                };
                let idx = (usize::from(y) * usize::from(w) + usize::from(x)) * 3;
                rgb[idx..idx + 3].copy_from_slice(&color);
            }
        }
        let jpeg = encode_rgb_jpeg(w, h, &rgb, 100);

        let corner_rgb = |img: &DecodedImage, cx: u32, cy: u32| -> [u8; 3] {
            let i = ((cy * img.width + cx) * 4) as usize;
            [img.rgba[i], img.rgba[i + 1], img.rgba[i + 2]]
        };
        let is_color = |actual: [u8; 3], target: [u8; 3]| -> bool {
            (actual[0] as i16 - target[0] as i16).abs() < 40
                && (actual[1] as i16 - target[1] as i16).abs() < 40
                && (actual[2] as i16 - target[2] as i16).abs() < 40
        };
        const R: [u8; 3] = [240, 0, 0];
        const G: [u8; 3] = [0, 240, 0];
        const B: [u8; 3] = [0, 0, 240];
        const Y: [u8; 3] = [240, 240, 0];

        let cases = [
            (1, (16, 8), (R, G, B, Y)),
            (2, (16, 8), (G, R, Y, B)),
            (3, (16, 8), (Y, B, G, R)),
            (4, (16, 8), (B, Y, R, G)),
            (5, (8, 16), (R, B, G, Y)),
            (6, (8, 16), (B, R, Y, G)),
            (7, (8, 16), (Y, G, B, R)),
            (8, (8, 16), (G, Y, R, B)),
        ];

        for (orient, (ew, eh), (e_tl, e_tr, e_bl, e_br)) in cases {
            let img = decode_jpeg_bytes_srgb(&jpeg, orient).unwrap();
            assert_eq!((img.width, img.height), (ew, eh), "orient {orient}");
            assert!(is_color(corner_rgb(&img, 0, 0), e_tl), "orient {orient} TL");
            assert!(
                is_color(corner_rgb(&img, ew - 1, 0), e_tr),
                "orient {orient} TR"
            );
            assert!(
                is_color(corner_rgb(&img, 0, eh - 1), e_bl),
                "orient {orient} BL"
            );
            assert!(
                is_color(corner_rgb(&img, ew - 1, eh - 1), e_br),
                "orient {orient} BR"
            );
        }
    }

    #[test]
    fn tiled_exif_orientation_matches_reference_on_non_tile_aligned_dimensions() {
        let w = 53u32;
        let h = 37u32;
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for sy in 0..h {
            for sx in 0..w {
                let idx = ((sy * w + sx) * 4) as usize;
                rgba[idx] = (sx & 0xFF) as u8;
                rgba[idx + 1] = (sy & 0xFF) as u8;
                rgba[idx + 2] = ((sx * 7 + sy * 13) & 0xFF) as u8;
                rgba[idx + 3] = 255;
            }
        }

        for orient in 1u16..=8 {
            let rotated = apply_exif_orientation(w, h, rgba.clone(), orient);
            let (ew, eh) = apply_exif_orientation_dims(w, h, orient);
            assert_eq!((rotated.width, rotated.height), (ew, eh), "orient {orient}");

            for oy in 0..eh {
                for ox in 0..ew {
                    let (sx, sy) = match orient {
                        1 => (ox, oy),
                        2 => (w - 1 - ox, oy),
                        3 => (w - 1 - ox, h - 1 - oy),
                        4 => (ox, h - 1 - oy),
                        5 => (oy, ox),
                        6 => (oy, h - 1 - ox),
                        7 => (w - 1 - oy, h - 1 - ox),
                        8 => (w - 1 - oy, ox),
                        _ => unreachable!(),
                    };
                    let got = ((oy * ew + ox) * 4) as usize;
                    let exp = ((sy * w + sx) * 4) as usize;
                    assert_eq!(
                        &rotated.rgba[got..got + 4],
                        &rgba[exp..exp + 4],
                        "orient {orient} at ({ox}, {oy})"
                    );
                }
            }
        }
    }

    #[test]
    fn reads_exif_datetime_and_orientation_from_jpeg_header() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("photo.jpg");

        let base_jpeg = encode_rgb_jpeg(8, 8, &[128u8; 8 * 8 * 3], 90);
        let exif_bytes = build_exif_bytes(vec![
            Field {
                tag: Tag::Orientation,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![6]),
            },
            Field {
                tag: Tag::DateTimeOriginal,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"2026:12:13 10:15:30".to_vec()]),
            },
        ]);
        let with_exif = inject_exif_into_jpeg(base_jpeg, exif_bytes);
        std::fs::write(&path, with_exif).unwrap();

        let header = read_exif_header(&path);
        assert_eq!(header.orientation, 6);
        assert_eq!(
            header.capture_time,
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(10, 15, 30)
                    .unwrap()
            )
        );
    }

    #[test]
    fn reads_all_exif_summary_fields_and_defaults_on_missing_or_corrupt() {
        let dir = TempDir::new().unwrap();
        let full_path = dir.path().join("full_meta.jpg");
        let base_jpeg = encode_rgb_jpeg(8, 8, &[100u8; 8 * 8 * 3], 90);
        let exif_bytes = build_exif_bytes(vec![
            Field {
                tag: Tag::Orientation,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![8]),
            },
            Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"FUJIFILM ".to_vec()]),
            },
            Field {
                tag: Tag::Model,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"X-T5".to_vec()]),
            },
            Field {
                tag: Tag::LensModel,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"XF23mmF1.4 R LM WR".to_vec()]),
            },
            Field {
                tag: Tag::FocalLength,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((230, 10))]),
            },
            Field {
                tag: Tag::FNumber,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((28, 10))]),
            },
            Field {
                tag: Tag::ExposureTime,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((1, 500))]),
            },
            Field {
                tag: Tag::PhotographicSensitivity,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![640]),
            },
            Field {
                tag: Tag::Copyright,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Jane Doe".to_vec()]),
            },
            Field {
                tag: Tag::DateTimeOriginal,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"2026:12:13 14:05:09".to_vec()]),
            },
        ]);
        std::fs::write(
            &full_path,
            inject_exif_into_jpeg(base_jpeg.clone(), exif_bytes),
        )
        .unwrap();

        let h = read_exif_header(&full_path);
        assert_eq!(h.orientation, 8);
        assert_eq!(h.summary.make.as_deref(), Some("FUJIFILM"));
        assert_eq!(h.summary.model.as_deref(), Some("X-T5"));
        assert_eq!(h.summary.lens.as_deref(), Some("XF23mmF1.4 R LM WR"));
        assert!((h.summary.focal_length_mm.unwrap() - 23.0).abs() < 1e-4);
        assert!((h.summary.aperture_f.unwrap() - 2.8).abs() < 1e-4);
        assert_eq!(h.summary.exposure_time_sec, Some((1, 500)));
        assert_eq!(h.summary.shutter.as_deref(), Some("1/500s"));
        assert_eq!(h.summary.iso, Some(640));
        assert_eq!(h.summary.copyright.as_deref(), Some("Jane Doe"));

        let no_exif_path = dir.path().join("no_exif.jpg");
        std::fs::write(&no_exif_path, &base_jpeg).unwrap();
        assert_eq!(read_exif_header(&no_exif_path), ExifHeader::default());

        let corrupt_path = dir.path().join("corrupt.jpg");
        std::fs::write(&corrupt_path, b"not a valid image at all").unwrap();
        assert_eq!(read_exif_header(&corrupt_path), ExifHeader::default());
        assert_eq!(
            read_exif_header(&dir.path().join("missing.jpg")),
            ExifHeader::default()
        );
    }

    #[test]
    fn reads_exif_header_from_fuji_raf_and_large_truncated_tiff_dng() {
        let dir = TempDir::new().unwrap();

        let raf_path = dir.path().join("DSCF1000.RAF");
        let base_jpeg = encode_rgb_jpeg(12, 8, &vec![80u8; 12 * 8 * 3], 90);
        let exif_bytes = build_exif_bytes(vec![
            Field {
                tag: Tag::Orientation,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![6]),
            },
            Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"FUJIFILM".to_vec()]),
            },
            Field {
                tag: Tag::DateTimeOriginal,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"2026:12:13 08:30:00".to_vec()]),
            },
        ]);
        let embedded = inject_exif_into_jpeg(base_jpeg, exif_bytes);
        let mut raf = vec![0u8; 0x100];
        raf[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        raf[0x54..0x58].copy_from_slice(&0x100u32.to_be_bytes());
        raf[0x58..0x5C].copy_from_slice(&(embedded.len() as u32).to_be_bytes());
        raf.extend_from_slice(&embedded);
        std::fs::write(&raf_path, &raf).unwrap();

        let raf_hdr = read_exif_header(&raf_path);
        assert_eq!(raf_hdr.orientation, 6);
        assert_eq!(raf_hdr.summary.make.as_deref(), Some("FUJIFILM"));
        assert!(raf_hdr.capture_time.is_some());

        let dng_path = dir.path().join("R0001000.DNG");
        let mut writer = exif::experimental::Writer::new();
        let orient = Field {
            tag: Tag::Orientation,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![6]),
        };
        let make = Field {
            tag: Tag::Make,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"RICOH IMAGING COMPANY, LTD.".to_vec()]),
        };
        let dt = Field {
            tag: Tag::DateTimeOriginal,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![b"2026:12:13 09:00:00".to_vec()]),
        };
        let thumb_make = Field {
            tag: Tag::Make,
            ifd_num: In::THUMBNAIL,
            value: Value::Ascii(vec![b"IGNORED".to_vec()]),
        };
        writer.push_field(&orient);
        writer.push_field(&make);
        writer.push_field(&dt);
        writer.push_field(&thumb_make);
        let mut cur = std::io::Cursor::new(Vec::new());
        writer.write(&mut cur, true).unwrap();
        let mut dng_bytes = cur.into_inner();
        let ifd0_count = u16::from_le_bytes([dng_bytes[8], dng_bytes[9]]) as usize;
        let next_ifd_pos = 8 + 2 + ifd0_count * 12;
        dng_bytes[next_ifd_pos..next_ifd_pos + 4].copy_from_slice(&350_000u32.to_le_bytes());
        dng_bytes.resize(360_000, 0);
        std::fs::write(&dng_path, &dng_bytes).unwrap();

        let dng_hdr = read_exif_header(&dng_path);
        assert_eq!(dng_hdr.orientation, 6);
        assert_eq!(
            dng_hdr.summary.make.as_deref(),
            Some("RICOH IMAGING COMPANY, LTD.")
        );
        assert!(dng_hdr.capture_time.is_some());
    }

    #[test]
    fn decode_photo_file_returns_upright_srgb_for_portrait_jpeg_and_raw() {
        let dir = TempDir::new().unwrap();
        let mut rgb = vec![0u8; 12 * 8 * 3];
        for px in rgb.as_chunks_mut::<3>().0 {
            px.copy_from_slice(&[0, 0, 230]);
        }
        rgb[0..3].copy_from_slice(&[230, 0, 0]);
        let base_jpeg = encode_rgb_jpeg(12, 8, &rgb, 100);
        let exif_bytes = build_exif_bytes(vec![Field {
            tag: Tag::Orientation,
            ifd_num: In::PRIMARY,
            value: Value::Short(vec![6]),
        }]);
        let portrait_jpeg = inject_exif_into_jpeg(base_jpeg.clone(), exif_bytes);

        let jpg_path = dir.path().join("portrait.JPG");
        std::fs::write(&jpg_path, &portrait_jpeg).unwrap();
        let decoded_jpg = decode_photo_file(&jpg_path).unwrap();
        assert_eq!((decoded_jpg.width, decoded_jpg.height), (8, 12));

        let raf_path = dir.path().join("portrait.RAF");
        let mut raf = vec![0u8; 0x100];
        raf[0..16].copy_from_slice(b"FUJIFILMCCD-RAW ");
        raf[0x54..0x58].copy_from_slice(&0x100u32.to_be_bytes());
        raf[0x58..0x5C].copy_from_slice(&(portrait_jpeg.len() as u32).to_be_bytes());
        raf.extend_from_slice(&portrait_jpeg);
        std::fs::write(&raf_path, &raf).unwrap();
        let decoded_raf = decode_photo_file(&raf_path).unwrap();
        assert_eq!((decoded_raf.width, decoded_raf.height), (8, 12));

        let dng_path = dir.path().join("portrait.DNG");
        let mut dng_ifd = Vec::new();
        let jpeg_off = 8 + 2 + 3 * 12 + 4;
        dng_ifd.extend_from_slice(b"II\x2A\x00");
        dng_ifd.extend_from_slice(&8u32.to_le_bytes());
        dng_ifd.extend_from_slice(&3u16.to_le_bytes());
        for (tag, typ, cnt, val) in [
            (0x0112u16, 3u16, 1u32, 6u32),
            (0x0201u16, 4u16, 1u32, jpeg_off as u32),
            (0x0202u16, 4u16, 1u32, base_jpeg.len() as u32),
        ] {
            dng_ifd.extend_from_slice(&tag.to_le_bytes());
            dng_ifd.extend_from_slice(&typ.to_le_bytes());
            dng_ifd.extend_from_slice(&cnt.to_le_bytes());
            dng_ifd.extend_from_slice(&val.to_le_bytes());
        }
        dng_ifd.extend_from_slice(&0u32.to_le_bytes());
        dng_ifd.extend_from_slice(&base_jpeg);
        std::fs::write(&dng_path, &dng_ifd).unwrap();

        let decoded_dng = decode_photo_file(&dng_path).unwrap();
        assert_eq!((decoded_dng.width, decoded_dng.height), (8, 12));
    }

    #[test]
    fn extension_helpers_handle_case_and_leading_dot() {
        assert!(is_jpeg_ext("jpg"));
        assert!(is_jpeg_ext("JPG"));
        assert!(is_jpeg_ext(".jpeg"));
        assert!(!is_jpeg_ext("raf"));

        assert!(is_raw_ext("raf"));
        assert!(is_raw_ext("DNG"));
        assert!(is_raw_ext(".CR3"));
        assert!(is_raw_ext("nef"));
        assert!(is_raw_ext("arw"));
        assert!(is_raw_ext("cr2"));
        assert!(is_raw_ext("orf"));
        assert!(is_raw_ext("rw2"));
        assert!(!is_raw_ext("jpg"));

        assert!(is_supported_ext("JPG"));
        assert!(is_supported_ext("raf"));
        assert!(!is_supported_ext("txt"));
        assert!(!is_supported_ext("xmp"));
    }

    #[test]
    fn decodes_progressive_and_odd_dimension_jpegs_and_rejects_invalid_inputs() {
        let dir = TempDir::new().unwrap();

        // Odd dimensions 17x13 (non-MCU-aligned) progressive RGB and Luma JPEGs
        let mut rgb = vec![0u8; 17 * 13 * 3];
        for (i, px) in rgb.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            px[0] = ((i * 13) % 255) as u8;
            px[1] = ((i * 7) % 255) as u8;
            px[2] = ((i * 3) % 255) as u8;
        }
        let mut prog_rgb = Vec::new();
        let mut enc = Encoder::new(&mut prog_rgb, 92);
        enc.set_progressive(true);
        enc.encode(&rgb, 17, 13, ColorType::Rgb).unwrap();
        let dec_rgb = decode_jpeg_bytes_srgb(&prog_rgb, 1).unwrap();
        assert_eq!((dec_rgb.width, dec_rgb.height), (17, 13));
        assert_eq!(dec_rgb.rgba.len(), 17 * 13 * 4);

        let luma: Vec<u8> = (0..(17 * 13)).map(|i| ((i * 9) % 256) as u8).collect();
        let mut prog_luma = Vec::new();
        let mut enc_luma = Encoder::new(&mut prog_luma, 92);
        enc_luma.set_progressive(true);
        enc_luma.encode(&luma, 17, 13, ColorType::Luma).unwrap();
        let dec_luma = decode_jpeg_bytes_srgb(&prog_luma, 5).unwrap();
        assert_eq!((dec_luma.width, dec_luma.height), (13, 17));
        assert_eq!(dec_luma.rgba.len(), 13 * 17 * 4);
        assert!(
            dec_luma
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == px[1] && px[1] == px[2] && px[3] == 255)
        );

        assert!(matches!(
            decode_jpeg_bytes_srgb(b"not a jpeg", 1),
            Err(DecodeError::Jpeg(_))
        ));

        let unsupported = dir.path().join("notes.txt");
        std::fs::write(&unsupported, b"hello").unwrap();
        assert!(matches!(
            decode_photo_file(&unsupported),
            Err(DecodeError::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn reads_exif_header_from_canon_cr3_cmt1_cmt2_and_prvw() {
        let dir = TempDir::new().unwrap();

        let wrap_box = |fourcc: &[u8; 4], payload: &[u8]| -> Vec<u8> {
            let mut b = Vec::with_capacity(8 + payload.len());
            b.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            b.extend_from_slice(fourcc);
            b.extend_from_slice(payload);
            b
        };
        let wrap_uuid = |uuid: &[u8; 16], inner: &[u8]| -> Vec<u8> {
            let mut payload = Vec::with_capacity(16 + inner.len());
            payload.extend_from_slice(uuid);
            payload.extend_from_slice(inner);
            wrap_box(b"uuid", &payload)
        };

        let cmt1_bytes = build_exif_bytes(vec![
            Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Canon".to_vec()]),
            },
            Field {
                tag: Tag::Model,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Canon EOS R5".to_vec()]),
            },
            Field {
                tag: Tag::Orientation,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![6]),
            },
            Field {
                tag: Tag::DateTime,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"2026:12:13 12:00:00".to_vec()]),
            },
            Field {
                tag: Tag::Copyright,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Canon Tester".to_vec()]),
            },
        ]);

        // Real Canon CR3 CMT2 stores ExifIFD tag numbers directly in its root TIFF IFD
        let cmt2_bytes = build_exif_bytes(vec![
            Field {
                tag: Tag(exif::Context::Tiff, Tag::ExposureTime.number()),
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((1, 250))]),
            },
            Field {
                tag: Tag(exif::Context::Tiff, Tag::FNumber.number()),
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((40, 10))]),
            },
            Field {
                tag: Tag(exif::Context::Tiff, Tag::PhotographicSensitivity.number()),
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![800]),
            },
            Field {
                tag: Tag(exif::Context::Tiff, Tag::DateTimeOriginal.number()),
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"2026:12:13 09:45:12".to_vec()]),
            },
            Field {
                tag: Tag(exif::Context::Tiff, Tag::FocalLength.number()),
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((50, 1))]),
            },
            Field {
                tag: Tag(exif::Context::Tiff, Tag::LensModel.number()),
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"RF50mm F1.2 L USM".to_vec()]),
            },
        ]);

        let base_jpeg = encode_rgb_jpeg(16, 12, &[50u8; 16 * 12 * 3], 90);
        let prvw_jpeg = inject_exif_into_jpeg(
            base_jpeg,
            build_exif_bytes(vec![
                Field {
                    tag: Tag::Orientation,
                    ifd_num: In::PRIMARY,
                    value: Value::Short(vec![1]),
                },
                Field {
                    tag: Tag::DateTimeOriginal,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"2026:12:13 11:11:11".to_vec()]),
                },
                Field {
                    tag: Tag::LensModel,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"PRVW Lens".to_vec()]),
                },
                Field {
                    tag: Tag::FocalLength,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((35, 1))]),
                },
                Field {
                    tag: Tag::FNumber,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((20, 10))]),
                },
                Field {
                    tag: Tag::ExposureTime,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((1, 100))]),
                },
                Field {
                    tag: Tag::PhotographicSensitivity,
                    ifd_num: In::PRIMARY,
                    value: Value::Short(vec![100]),
                },
            ]),
        );

        let mut prvw_payload = vec![0u8; 16];
        prvw_payload.extend_from_slice(&prvw_jpeg);
        let prvw_box = wrap_box(b"PRVW", &prvw_payload);
        let prvw_uuid = wrap_uuid(
            &[
                0xEA, 0xF4, 0x2B, 0x5E, 0x1C, 0x98, 0x4B, 0x88, 0xB9, 0xFB, 0xB7, 0xDC, 0x40, 0x6E,
                0x4D, 0x16,
            ],
            &prvw_box,
        );

        let cmt_uuid_id = [
            0x85, 0xC0, 0xB6, 0x87, 0x82, 0x0F, 0x11, 0xE0, 0x81, 0x11, 0xF4, 0xCE, 0x46, 0x2B,
            0x6A, 0x48,
        ];

        // Case 1: CMT1 + CMT2 + PRVW (CMT1/CMT2 populate all fields; CMT2 DateTimeOriginal beats CMT1 DateTime)
        let mut cmt_inner_full = wrap_box(b"CMT1", &cmt1_bytes);
        cmt_inner_full.extend_from_slice(&wrap_box(b"CMT2", &cmt2_bytes));
        let moov_full = wrap_box(b"moov", &wrap_uuid(&cmt_uuid_id, &cmt_inner_full));

        let mut cr3_full = wrap_box(b"ftyp", b"crx \x00\x00\x00\x00crx isom");
        cr3_full.extend_from_slice(&moov_full);
        cr3_full.extend_from_slice(&prvw_uuid);

        let cr3_full_path = dir.path().join("IMG_FULL.CR3");
        std::fs::write(&cr3_full_path, &cr3_full).unwrap();

        let h_full = read_exif_header(&cr3_full_path);
        assert_eq!(h_full.orientation, 6);
        assert_eq!(
            h_full.capture_time,
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(9, 45, 12)
                    .unwrap()
            )
        );
        assert_eq!(h_full.summary.make.as_deref(), Some("Canon"));
        assert_eq!(h_full.summary.model.as_deref(), Some("Canon EOS R5"));
        assert_eq!(h_full.summary.lens.as_deref(), Some("RF50mm F1.2 L USM"));
        assert!((h_full.summary.focal_length_mm.unwrap() - 50.0).abs() < 1e-4);
        assert!((h_full.summary.aperture_f.unwrap() - 4.0).abs() < 1e-4);
        assert_eq!(h_full.summary.exposure_time_sec, Some((1, 250)));
        assert_eq!(h_full.summary.shutter.as_deref(), Some("1/250s"));
        assert_eq!(h_full.summary.iso, Some(800));
        assert_eq!(h_full.summary.copyright.as_deref(), Some("Canon Tester"));

        // Case 2: CMT1 + PRVW without CMT2 (PRVW must still be parsed after CMT1 to fill Exif fields)
        let cmt1_only = build_exif_bytes(vec![
            Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Canon".to_vec()]),
            },
            Field {
                tag: Tag::Orientation,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![8]),
            },
        ]);
        let moov_cmt1_only = wrap_box(
            b"moov",
            &wrap_uuid(&cmt_uuid_id, &wrap_box(b"CMT1", &cmt1_only)),
        );
        let mut cr3_prvw_fallback = wrap_box(b"ftyp", b"crx \x00\x00\x00\x00crx isom");
        cr3_prvw_fallback.extend_from_slice(&moov_cmt1_only);
        cr3_prvw_fallback.extend_from_slice(&prvw_uuid);

        let cr3_prvw_path = dir.path().join("IMG_PRVW.CR3");
        std::fs::write(&cr3_prvw_path, &cr3_prvw_fallback).unwrap();

        let h_prvw = read_exif_header(&cr3_prvw_path);
        assert_eq!(h_prvw.orientation, 8);
        assert_eq!(h_prvw.summary.make.as_deref(), Some("Canon"));
        assert_eq!(
            h_prvw.capture_time,
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(11, 11, 11)
                    .unwrap()
            )
        );
        assert_eq!(h_prvw.summary.lens.as_deref(), Some("PRVW Lens"));
        assert!((h_prvw.summary.focal_length_mm.unwrap() - 35.0).abs() < 1e-4);
        assert!((h_prvw.summary.aperture_f.unwrap() - 2.0).abs() < 1e-4);
        assert_eq!(h_prvw.summary.exposure_time_sec, Some((1, 100)));
        assert_eq!(h_prvw.summary.shutter.as_deref(), Some("1/100s"));
        assert_eq!(h_prvw.summary.iso, Some(100));
    }

    // CR-0001 INV-4, EDGE-1, EDGE-3
    #[test]
    fn reads_and_sanitizes_gps_exif_pairs_and_drops_invalid_or_unpaired_tags() {
        let dir = TempDir::new().unwrap();
        let base_jpeg = encode_rgb_jpeg(16, 12, &vec![120u8; 16 * 12 * 3], 90);

        let full_gps = inject_exif_into_jpeg(
            base_jpeg.clone(),
            build_exif_bytes(vec![
                Field {
                    tag: Tag::Orientation,
                    ifd_num: In::PRIMARY,
                    value: Value::Short(vec![1]),
                },
                Field {
                    tag: Tag::GPSLatitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"n \0".to_vec()]),
                },
                Field {
                    tag: Tag::GPSLatitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![
                        Rational::from((59, 1)),
                        Rational::from((20, 1)),
                        Rational::from((15, 1)),
                    ]),
                },
                Field {
                    tag: Tag::GPSLongitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"e".to_vec()]),
                },
                Field {
                    tag: Tag::GPSLongitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![
                        Rational::from((18, 1)),
                        Rational::from((4, 1)),
                        Rational::from((10, 1)),
                    ]),
                },
                Field {
                    tag: Tag::GPSAltitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Byte(vec![0]),
                },
                Field {
                    tag: Tag::GPSAltitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((42, 1))]),
                },
            ]),
        );
        let full_path = dir.path().join("full_gps.jpg");
        std::fs::write(&full_path, &full_gps).unwrap();
        let h_full = read_exif_header(&full_path);
        assert_eq!(
            h_full.gps,
            Some(ExifGps {
                latitude_ref: Some("N".to_string()),
                latitude: Some([(59, 1), (20, 1), (15, 1)]),
                longitude_ref: Some("E".to_string()),
                longitude: Some([(18, 1), (4, 1), (10, 1)]),
                altitude_ref: Some(0),
                altitude: Some((42, 1)),
            })
        );

        let partial_gps = inject_exif_into_jpeg(
            base_jpeg,
            build_exif_bytes(vec![
                Field {
                    tag: Tag::GPSLatitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"S".to_vec()]),
                },
                Field {
                    tag: Tag::GPSLatitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![
                        Rational::from((12, 1)),
                        Rational::from((34, 1)),
                        Rational::from((56, 1)),
                    ]),
                },
                Field {
                    tag: Tag::GPSLongitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"X".to_vec()]),
                },
                Field {
                    tag: Tag::GPSLongitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![
                        Rational::from((1, 1)),
                        Rational::from((2, 1)),
                        Rational::from((3, 0)),
                    ]),
                },
                Field {
                    tag: Tag::GPSAltitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Byte(vec![99]),
                },
                Field {
                    tag: Tag::GPSAltitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((10, 1))]),
                },
            ]),
        );
        let partial_path = dir.path().join("partial_gps.jpg");
        std::fs::write(&partial_path, &partial_gps).unwrap();
        let h_partial = read_exif_header(&partial_path);
        assert_eq!(
            h_partial.gps,
            Some(ExifGps {
                latitude_ref: Some("S".to_string()),
                latitude: Some([(12, 1), (34, 1), (56, 1)]),
                longitude_ref: None,
                longitude: None,
                altitude_ref: None,
                altitude: None,
            })
        );
        assert_eq!(ExifGps::default().sanitized(), None);
    }

    #[test]
    fn shared_bilinear_resize_and_bounds_helpers_handle_valid_and_extreme_inputs() {
        // CR-0002 INV-3
        assert_eq!(checked_rgba_len(0, 10), None);
        assert_eq!(checked_rgba_len(10, 0), None);
        assert_eq!(checked_rgba_len(u32::MAX, u32::MAX), None);
        assert_eq!(checked_rgba_len(4, 3), Some(48));

        assert_eq!(fit_dimensions_to_max(100, 50, 0), None);
        assert_eq!(fit_dimensions_to_max(100, 50, 200), Some((100, 50)));
        assert_eq!(fit_dimensions_to_max(100, 50, 50), Some((50, 25)));
        assert_eq!(fit_dimensions_to_max(50, 100, 50), Some((25, 50)));
        let src = vec![42u8; 4 * 4 * 4];
        assert_eq!(resize_rgba_bilinear(&src, 4, 4, 4, 4).unwrap(), src);
        let scaled = resize_rgba_bilinear(&src, 4, 4, 2, 2).unwrap();
        assert_eq!(scaled.len(), 2 * 2 * 4);
        assert!(resize_rgba_bilinear(&[0u8; 4], 4, 4, 2, 2).is_err());
        assert!(resize_rgba_bilinear(&src, 4, 4, 0, 2).is_err());
    }

    #[test]
    fn decode_photo_file_decodes_webp_and_excludes_from_supported_shoot_ext() {
        assert!(is_webp_ext("webp"));
        assert!(is_webp_ext(".WEBP"));
        assert!(!is_supported_ext("webp"));

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("preview.webp");
        let rgba = [200u8, 100, 50, 255].repeat(16 * 12);
        let cfg = zenwebp::LossyConfig::with_preset(zenwebp::Preset::Photo, 90.0);
        let encoded =
            zenwebp::EncodeRequest::lossy(&cfg, &rgba, zenwebp::PixelLayout::Rgba8, 16, 12)
                .encode()
                .unwrap();
        std::fs::write(&path, encoded).unwrap();

        let decoded = decode_photo_file(&path).unwrap();
        assert_eq!((decoded.width, decoded.height), (16, 12));
        assert_eq!(decoded.rgba.len(), 16 * 12 * 4);
    }
}
