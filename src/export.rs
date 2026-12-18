use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use exif::{Field, In, Rational, Tag, Value};
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use img_parts::ImageEXIF;
use img_parts::jpeg::Jpeg;
use jpeg_encoder::{ColorType, Encoder};
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::config::{
    DEFAULT_CANVAS_BACKGROUND_RGB, ExportFormat, ExportPreset, MAX_BORDER_PCT, parse_canvas_aspect,
    parse_hex_rgb,
};
use crate::decode::{DecodedImage, ExifGps, ExifHeader, decode_photo_file, read_exif_header};
use crate::model::{EditParams, NormalizedTransform, apply_tone_srgb};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Errors returned while rendering, encoding, or writing exported images.
#[derive(Debug, Error)]
pub enum ExportError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("decode error: {0}")]
    Decode(#[from] crate::decode::DecodeError),

    #[error("JPEG encode error: {0}")]
    JpegEncode(#[from] jpeg_encoder::EncodingError),

    #[error("WebP encode error: {0}")]
    WebpEncode(String),

    #[error("image container error: {0}")]
    Container(#[from] img_parts::Error),

    #[error("invalid export dimensions: {0}")]
    InvalidDimensions(String),

    #[error("EXIF serialization error: {0}")]
    ExifWrite(String),

    #[error("invalid export preset config: {0}")]
    InvalidConfig(String),
}

/// Returns the canonical output filename for `(stem, format)`.
pub(crate) fn export_filename(stem: &str, format: ExportFormat) -> String {
    match format {
        ExportFormat::Jpeg => format!("{stem}.jpg"),
        ExportFormat::Webp => format!("{stem}.webp"),
    }
}

fn canonical_f32(v: f32) -> f32 {
    if v == 0.0 { 0.0 } else { v }
}

fn canonicalize_edit(edit: &EditParams) -> EditParams {
    let mut out = *edit;
    out.rotate_90 %= 4;
    out.straighten_deg = canonical_f32(out.straighten_deg);
    out.crop.cx = canonical_f32(out.crop.cx);
    out.crop.cy = canonical_f32(out.crop.cy);
    out.crop.w = canonical_f32(out.crop.w);
    out.crop.h = canonical_f32(out.crop.h);
    out.exposure_ev = canonical_f32(out.exposure_ev);
    out.clamp_levels();
    out.black_point = canonical_f32(out.black_point);
    out.white_point = canonical_f32(out.white_point);
    out
}

/// Computes SHA-256 hex fingerprint from source file size, mtime nanos, `edit`, and `preset`.
pub fn compute_export_fingerprint(
    src_path: &Path,
    edit: &EditParams,
    preset: &ExportPreset,
) -> std::io::Result<String> {
    let meta = std::fs::metadata(src_path)?;
    let file_size = meta.len();
    let mtime = meta.modified()?;
    let mtime_nanos: i128 = match mtime.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };

    let canon_edit = canonicalize_edit(edit);
    let edit_json = serde_json::to_vec(&canon_edit).map_err(std::io::Error::other)?;
    let preset_json = serde_json::to_vec(preset).map_err(std::io::Error::other)?;

    let mut hasher = Sha256::new();
    hasher.update(b"iv-export-v1\0");
    hasher.update(file_size.to_le_bytes());
    hasher.update(mtime_nanos.to_le_bytes());
    hasher.update((edit_json.len() as u64).to_le_bytes());
    hasher.update(&edit_json);
    hasher.update((preset_json.len() as u64).to_le_bytes());
    hasher.update(&preset_json);

    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

#[inline]
fn sample_bilinear_clamp(src: &DecodedImage, sx: f32, sy: f32) -> [f32; 4] {
    let max_x = (src.width - 1) as f32;
    let max_y = (src.height - 1) as f32;
    let cx = sx.clamp(0.0, max_x);
    let cy = sy.clamp(0.0, max_y);

    let x0 = cx.floor() as u32;
    let y0 = cy.floor() as u32;
    let x1 = (x0 + 1).min(src.width - 1);
    let y1 = (y0 + 1).min(src.height - 1);

    let fx = cx - x0 as f32;
    let fy = cy - y0 as f32;
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;

    let stride = src.width as usize;
    let i00 = (y0 as usize * stride + x0 as usize) * 4;
    let i10 = (y0 as usize * stride + x1 as usize) * 4;
    let i01 = (y1 as usize * stride + x0 as usize) * 4;
    let i11 = (y1 as usize * stride + x1 as usize) * 4;

    let inv255 = 1.0 / 255.0;
    let mut out = [0.0_f32; 4];
    for c in 0..4 {
        let v = f32::from(src.rgba[i00 + c]) * w00
            + f32::from(src.rgba[i10 + c]) * w10
            + f32::from(src.rgba[i01 + c]) * w01
            + f32::from(src.rgba[i11 + c]) * w11;
        out[c] = v * inv255;
    }
    out
}

#[inline]
fn f32_to_u8(v: f32) -> u8 {
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

/// Applies `NormalizedTransform` and linear-sRGB exposure/levels without scaling.
fn render_transformed_rgba(src: &DecodedImage, edit: &EditParams) -> DecodedImage {
    let expected_len = src.width as usize * src.height as usize * 4;
    if src.width == 0 || src.height == 0 || src.rgba.len() < expected_len {
        return DecodedImage {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    }

    let tf = NormalizedTransform::from_edit(src.width, src.height, edit);
    let (crop_w, crop_h) = tf.output_size(src.width, src.height);
    if crop_w == 0 || crop_h == 0 {
        return DecodedImage {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    }

    let transformed = if edit.is_identity() && crop_w == src.width && crop_h == src.height {
        src.rgba[..expected_len].to_vec()
    } else {
        let mut buf = vec![0u8; crop_w as usize * crop_h as usize * 4];
        let row_bytes = crop_w as usize * 4;
        let apply_tone = edit.exposure_ev.abs() >= 1e-5 || edit.has_levels_edit();
        let src_w_f = src.width as f32;
        let src_h_f = src.height as f32;
        let crop_w_f = crop_w as f32;
        let crop_h_f = crop_h as f32;

        let render_row = |oy: usize, row: &mut [u8]| {
            let v = (oy as f32 + 0.5) / crop_h_f;
            for (ox, px) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let u = (ox as f32 + 0.5) / crop_w_f;
                let [su, sv] = tf.output_uv_to_source_uv(u, v);
                let sx = su * src_w_f - 0.5;
                let sy = sv * src_h_f - 0.5;
                let sampled = sample_bilinear_clamp(src, sx, sy);
                let rgb = if apply_tone {
                    apply_tone_srgb(
                        [sampled[0], sampled[1], sampled[2]],
                        edit.exposure_ev,
                        edit.black_point,
                        edit.white_point,
                    )
                } else {
                    [sampled[0], sampled[1], sampled[2]]
                };
                px[0] = f32_to_u8(rgb[0]);
                px[1] = f32_to_u8(rgb[1]);
                px[2] = f32_to_u8(rgb[2]);
                px[3] = f32_to_u8(sampled[3]);
            }
        };

        if crop_w as usize * crop_h as usize >= 16_384 {
            buf.par_chunks_exact_mut(row_bytes)
                .enumerate()
                .for_each(|(oy, row)| render_row(oy, row));
        } else {
            buf.chunks_exact_mut(row_bytes)
                .enumerate()
                .for_each(|(oy, row)| render_row(oy, row));
        }
        buf
    };

    DecodedImage {
        width: crop_w,
        height: crop_h,
        rgba: transformed,
    }
}

/// Maximum width or height supported for exported raster buffers (matches JPEG's `u16::MAX` limit).
pub const MAX_EXPORT_DIMENSION: u32 = 65_535;

fn checked_rgba_len(w: u32, h: u32) -> Result<usize, ExportError> {
    if w == 0 || h == 0 || w > MAX_EXPORT_DIMENSION || h > MAX_EXPORT_DIMENSION {
        return Err(ExportError::InvalidDimensions(format!(
            "{w}x{h} outside 1..={MAX_EXPORT_DIMENSION}"
        )));
    }
    usize::try_from(w)
        .ok()
        .and_then(|wu| usize::try_from(h).ok().and_then(|hu| wu.checked_mul(hu)))
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| ExportError::InvalidDimensions(format!("{w}x{h} RGBA size overflow")))
}

fn validate_crop_for_export(src: &DecodedImage, edit: &EditParams) -> Result<(), ExportError> {
    let src_len = checked_rgba_len(src.width, src.height)?;
    if src.rgba.len() < src_len {
        return Err(ExportError::InvalidDimensions(format!(
            "source buffer too short for {}x{}",
            src.width, src.height
        )));
    }
    if !edit.crop.cx.is_finite()
        || !edit.crop.cy.is_finite()
        || !edit.crop.w.is_finite()
        || !edit.crop.h.is_finite()
        || edit.crop.w <= 0.0
        || edit.crop.h <= 0.0
        || !edit.straighten_deg.is_finite()
    {
        return Err(ExportError::InvalidDimensions(
            "non-finite or non-positive crop/straighten edit".to_string(),
        ));
    }
    let tf = NormalizedTransform::from_edit(src.width, src.height, edit);
    let (crop_w, crop_h) = tf.output_size(src.width, src.height);
    let _ = checked_rgba_len(crop_w, crop_h)?;
    Ok(())
}

fn resize_rgba_lanczos(
    img: &DecodedImage,
    dst_w: u32,
    dst_h: u32,
) -> Result<DecodedImage, ExportError> {
    let expected_src = checked_rgba_len(img.width, img.height)?;
    if img.rgba.len() < expected_src {
        return Err(ExportError::InvalidDimensions(format!(
            "source buffer shorter than {}x{} RGBA",
            img.width, img.height
        )));
    }
    let _ = checked_rgba_len(dst_w, dst_h)?;
    if img.width == dst_w && img.height == dst_h {
        return Ok(DecodedImage {
            width: img.width,
            height: img.height,
            rgba: img.rgba[..expected_src].to_vec(),
        });
    }
    let src_view = ImageRef::new(
        img.width,
        img.height,
        &img.rgba[..expected_src],
        PixelType::U8x4,
    )
    .map_err(|e| ExportError::InvalidDimensions(e.to_string()))?;
    let mut dst_view = Image::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    resizer
        .resize(&src_view, &mut dst_view, &options)
        .map_err(|e| ExportError::InvalidDimensions(e.to_string()))?;
    Ok(DecodedImage {
        width: dst_w,
        height: dst_h,
        rgba: dst_view.into_vec(),
    })
}

fn scaled_dimensions_for_long_edge(w: u32, h: u32, max_long_edge: u32) -> (u32, u32) {
    let long_edge = w.max(h);
    if max_long_edge > 0 && long_edge > max_long_edge {
        if w >= h {
            let dst_h = ((f64::from(h) * f64::from(max_long_edge)) / f64::from(w))
                .round()
                .max(1.0) as u32;
            (max_long_edge, dst_h)
        } else {
            let dst_w = ((f64::from(w) * f64::from(max_long_edge)) / f64::from(h))
                .round()
                .max(1.0) as u32;
            (dst_w, max_long_edge)
        }
    } else {
        (w, h)
    }
}

/// Applies `NormalizedTransform`, linear-sRGB exposure, and Lanczos3 downscaling without upscaling.
pub fn render_to_rgba(src: &DecodedImage, edit: &EditParams, max_long_edge: u32) -> DecodedImage {
    let transformed = render_transformed_rgba(src, edit);
    if transformed.width == 0 || transformed.height == 0 {
        return transformed;
    }
    let (dst_w, dst_h) =
        scaled_dimensions_for_long_edge(transformed.width, transformed.height, max_long_edge);
    resize_rgba_lanczos(&transformed, dst_w, dst_h).unwrap_or(transformed)
}

fn canvas_dimensions_for_aspect(aw: u32, ah: u32, long_edge: u32) -> (u32, u32) {
    if aw >= ah {
        let h = ((f64::from(long_edge) * f64::from(ah)) / f64::from(aw))
            .round()
            .max(1.0) as u32;
        (long_edge, h)
    } else {
        let w = ((f64::from(long_edge) * f64::from(aw)) / f64::from(ah))
            .round()
            .max(1.0) as u32;
        (w, long_edge)
    }
}

fn compute_canvas_margin(canvas_w: u32, canvas_h: u32, border_pct: u8) -> u32 {
    if border_pct == 0 {
        return 0;
    }
    let short_edge = canvas_w.min(canvas_h);
    let raw_margin = ((f64::from(short_edge) * f64::from(border_pct)) / 100.0).round() as u32;
    raw_margin
        .min(canvas_w.saturating_sub(1) / 2)
        .min(canvas_h.saturating_sub(1) / 2)
}

/// Renders `src` with `edit` and optional canvas framing/padding configured on `preset`.
pub fn render_for_preset(
    src: &DecodedImage,
    edit: &EditParams,
    preset: &ExportPreset,
) -> Result<DecodedImage, ExportError> {
    let canvas_aspect = preset
        .canvas_aspect
        .as_deref()
        .map(parse_canvas_aspect)
        .transpose()
        .map_err(ExportError::InvalidConfig)?;
    let bg_rgb = match preset.background.as_deref() {
        Some(spec) => parse_hex_rgb(spec).map_err(ExportError::InvalidConfig)?,
        None => DEFAULT_CANVAS_BACKGROUND_RGB,
    };
    if preset.border_pct > MAX_BORDER_PCT {
        return Err(ExportError::InvalidConfig(format!(
            "invalid border_pct {}: maximum is {MAX_BORDER_PCT}",
            preset.border_pct
        )));
    }

    validate_crop_for_export(src, edit)?;
    let cropped = render_transformed_rgba(src, edit);
    let _ = checked_rgba_len(cropped.width, cropped.height)?;

    if canvas_aspect.is_none() && preset.border_pct == 0 {
        let (dst_w, dst_h) =
            scaled_dimensions_for_long_edge(cropped.width, cropped.height, preset.max_long_edge);
        let _ = checked_rgba_len(dst_w, dst_h)?;
        return resize_rgba_lanczos(&cropped, dst_w, dst_h);
    }

    let (canvas_w, canvas_h) = match canvas_aspect {
        Some((aw, ah)) => {
            let target_long = if preset.max_long_edge > 0 {
                preset.max_long_edge
            } else {
                let aw_f = f64::from(aw);
                let ah_f = f64::from(ah);
                let (w_scale, h_scale) = if aw >= ah {
                    (1.0, ah_f / aw_f)
                } else {
                    (aw_f / ah_f, 1.0)
                };
                let short_scale = w_scale.min(h_scale);
                let r = f64::from(preset.border_pct) / 100.0;
                let inner_w_factor = w_scale - 2.0 * r * short_scale;
                let inner_h_factor = h_scale - 2.0 * r * short_scale;
                if inner_w_factor <= 0.0 || inner_h_factor <= 0.0 {
                    return Err(ExportError::InvalidDimensions(
                        "canvas inner factors must be positive".to_string(),
                    ));
                }
                let required = (f64::from(cropped.width) / inner_w_factor)
                    .max(f64::from(cropped.height) / inner_h_factor)
                    .ceil()
                    .max(1.0);
                if !required.is_finite() || required > f64::from(MAX_EXPORT_DIMENSION) {
                    return Err(ExportError::InvalidDimensions(format!(
                        "required canvas long edge {required} exceeds {MAX_EXPORT_DIMENSION}"
                    )));
                }
                let mut candidate = required as u32;
                loop {
                    let (cw, ch) = canvas_dimensions_for_aspect(aw, ah, candidate);
                    let m = compute_canvas_margin(cw, ch, preset.border_pct);
                    if cw.saturating_sub(2 * m) >= cropped.width
                        && ch.saturating_sub(2 * m) >= cropped.height
                    {
                        break candidate;
                    }
                    if candidate >= MAX_EXPORT_DIMENSION {
                        return Err(ExportError::InvalidDimensions(format!(
                            "required canvas long edge exceeds {MAX_EXPORT_DIMENSION}"
                        )));
                    }
                    candidate += 1;
                }
            };
            canvas_dimensions_for_aspect(aw, ah, target_long)
        }
        None => {
            scaled_dimensions_for_long_edge(cropped.width, cropped.height, preset.max_long_edge)
        }
    };

    let canvas_rgba_len = checked_rgba_len(canvas_w, canvas_h)?;
    let margin = compute_canvas_margin(canvas_w, canvas_h, preset.border_pct);
    let inner_w = canvas_w.saturating_sub(2 * margin);
    let inner_h = canvas_h.saturating_sub(2 * margin);
    if inner_w == 0 || inner_h == 0 {
        return Err(ExportError::InvalidDimensions(format!(
            "canvas inner region {inner_w}x{inner_h} is empty"
        )));
    }

    let scale = (f64::from(inner_w) / f64::from(cropped.width))
        .min(f64::from(inner_h) / f64::from(cropped.height));
    let dst_w = (f64::from(cropped.width) * scale)
        .round()
        .clamp(1.0, f64::from(inner_w)) as u32;
    let dst_h = (f64::from(cropped.height) * scale)
        .round()
        .clamp(1.0, f64::from(inner_h)) as u32;

    let fitted = resize_rgba_lanczos(&cropped, dst_w, dst_h)?;

    let offset_x = canvas_w.checked_sub(fitted.width).ok_or_else(|| {
        ExportError::InvalidDimensions(format!(
            "fitted width {} exceeds canvas width {canvas_w}",
            fitted.width
        ))
    })? as usize
        / 2;
    let offset_y = canvas_h.checked_sub(fitted.height).ok_or_else(|| {
        ExportError::InvalidDimensions(format!(
            "fitted height {} exceeds canvas height {canvas_h}",
            fitted.height
        ))
    })? as usize
        / 2;

    let mut rgba = vec![0u8; canvas_rgba_len];
    for px in rgba.as_chunks_mut::<4>().0 {
        px[0] = bg_rgb[0];
        px[1] = bg_rgb[1];
        px[2] = bg_rgb[2];
        px[3] = 255;
    }

    let canvas_stride = canvas_w as usize * 4;
    let row_bytes = fitted.width as usize * 4;
    for y in 0..fitted.height as usize {
        let dst_start = (offset_y + y) * canvas_stride + offset_x * 4;
        let src_start = y * row_bytes;
        rgba[dst_start..dst_start + row_bytes]
            .copy_from_slice(&fitted.rgba[src_start..src_start + row_bytes]);
    }

    Ok(DecodedImage {
        width: canvas_w,
        height: canvas_h,
        rgba,
    })
}

fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

fn rational_from_f32(val: f32) -> Rational {
    const SCALE: u64 = 1000;
    let scaled = (f64::from(val) * SCALE as f64)
        .round()
        .clamp(1.0, f64::from(u32::MAX));
    let raw_num = scaled as u64;
    let g = gcd_u64(raw_num, SCALE);
    let num = (raw_num / g).min(u64::from(u32::MAX)) as u32;
    let denom = (SCALE / g).min(u64::from(u32::MAX)) as u32;
    Rational::from((num.max(1), denom.max(1)))
}

fn push_trimmed_ascii(fields: &mut Vec<Field>, tag: Tag, value: &Option<String>) {
    if let Some(raw) = value.as_deref() {
        let cleaned = raw.replace('\0', "");
        let trimmed = cleaned.trim();
        if !trimmed.is_empty() {
            fields.push(Field {
                tag,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![trimmed.as_bytes().to_vec()]),
            });
        }
    }
}

/// Builds a clean little-endian TIFF/EXIF payload with `Orientation = 1`, no thumbnail,
/// and optional GPS preservation (`strip_gps == false`).
pub fn build_clean_standard_exif(
    header: &ExifHeader,
    strip_gps: bool,
) -> Result<Vec<u8>, ExportError> {
    let mut fields = Vec::with_capacity(16);
    fields.push(Field {
        tag: Tag::Orientation,
        ifd_num: In::PRIMARY,
        value: Value::Short(vec![1]),
    });

    push_trimmed_ascii(&mut fields, Tag::Make, &header.summary.make);
    push_trimmed_ascii(&mut fields, Tag::Model, &header.summary.model);
    push_trimmed_ascii(&mut fields, Tag::Copyright, &header.summary.copyright);
    push_trimmed_ascii(&mut fields, Tag::LensModel, &header.summary.lens);

    if let Some((num, denom)) = header.summary.exposure_time_sec
        && num > 0
        && denom > 0
    {
        fields.push(Field {
            tag: Tag::ExposureTime,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![Rational::from((num, denom))]),
        });
    }

    if let Some(aperture) = header.summary.aperture_f
        && aperture.is_finite()
        && aperture > 0.0
    {
        fields.push(Field {
            tag: Tag::FNumber,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![rational_from_f32(aperture)]),
        });
    }

    if let Some(iso) = header.summary.iso
        && iso > 0
    {
        if let Ok(iso_u16) = u16::try_from(iso) {
            fields.push(Field {
                tag: Tag::PhotographicSensitivity,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![iso_u16]),
            });
        } else {
            fields.push(Field {
                tag: Tag::RecommendedExposureIndex,
                ifd_num: In::PRIMARY,
                value: Value::Long(vec![iso]),
            });
        }
    }

    if let Some(dt) = header.capture_time {
        let formatted = dt.format("%Y:%m:%d %H:%M:%S").to_string();
        fields.push(Field {
            tag: Tag::DateTimeOriginal,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![formatted.into_bytes()]),
        });
    }

    if let Some(focal) = header.summary.focal_length_mm
        && focal.is_finite()
        && focal > 0.0
    {
        fields.push(Field {
            tag: Tag::FocalLength,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![rational_from_f32(focal)]),
        });
    }

    if !strip_gps && let Some(gps) = header.gps.as_ref().and_then(ExifGps::sanitized) {
        if let (Some(lat_ref), Some(lat)) = (&gps.latitude_ref, gps.latitude) {
            fields.push(Field {
                tag: Tag::GPSLatitudeRef,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![lat_ref.as_bytes().to_vec()]),
            });
            fields.push(Field {
                tag: Tag::GPSLatitude,
                ifd_num: In::PRIMARY,
                value: Value::Rational(
                    lat.iter()
                        .map(|&(num, denom)| Rational::from((num, denom)))
                        .collect(),
                ),
            });
        }
        if let (Some(lon_ref), Some(lon)) = (&gps.longitude_ref, gps.longitude) {
            fields.push(Field {
                tag: Tag::GPSLongitudeRef,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![lon_ref.as_bytes().to_vec()]),
            });
            fields.push(Field {
                tag: Tag::GPSLongitude,
                ifd_num: In::PRIMARY,
                value: Value::Rational(
                    lon.iter()
                        .map(|&(num, denom)| Rational::from((num, denom)))
                        .collect(),
                ),
            });
        }
        if let (Some(alt_ref), Some(alt)) = (gps.altitude_ref, gps.altitude) {
            fields.push(Field {
                tag: Tag::GPSAltitudeRef,
                ifd_num: In::PRIMARY,
                value: Value::Byte(vec![alt_ref]),
            });
            fields.push(Field {
                tag: Tag::GPSAltitude,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from(alt)]),
            });
        }
    }

    let mut writer = exif::experimental::Writer::new();
    for field in &fields {
        writer.push_field(field);
    }
    let mut cursor = std::io::Cursor::new(Vec::new());
    writer
        .write(&mut cursor, true)
        .map_err(|e| ExportError::ExifWrite(e.to_string()))?;
    Ok(cursor.into_inner())
}

fn write_bytes_atomic(out_dir: &Path, filename: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(out_dir)?;
    let target = out_dir.join(filename);
    let pid = std::process::id();

    for attempt in 0..32u32 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = out_dir.join(format!(".{filename}.{pid}.{seq}.{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut file) => {
                let write_res = (|| -> std::io::Result<()> {
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(err) = write_res {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
                if let Err(err) = std::fs::rename(&tmp_path, &target) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary export path",
    ))
}

/// Renders and atomically writes a preset export for `src_jpeg` into `out_dir`, returning filename.
pub fn export_photo_atomic(
    src_jpeg: &Path,
    edit: &EditParams,
    preset: &ExportPreset,
    out_dir: &Path,
    stem: &str,
) -> Result<String, ExportError> {
    let decoded = decode_photo_file(src_jpeg)?;
    let exif_header = preset.keep_exif.then(|| read_exif_header(src_jpeg));
    let rendered = render_for_preset(&decoded, edit, preset)?;
    if rendered.width == 0 || rendered.height == 0 {
        return Err(ExportError::InvalidDimensions(format!(
            "{}x{}",
            rendered.width, rendered.height
        )));
    }

    let exif_bytes = exif_header
        .as_ref()
        .map(|h| build_clean_standard_exif(h, preset.strip_gps))
        .transpose()?;

    let encoded = match preset.format {
        ExportFormat::Jpeg => {
            let w_u16 = u16::try_from(rendered.width).map_err(|_| {
                ExportError::InvalidDimensions(format!(
                    "JPEG width {} exceeds 65535",
                    rendered.width
                ))
            })?;
            let h_u16 = u16::try_from(rendered.height).map_err(|_| {
                ExportError::InvalidDimensions(format!(
                    "JPEG height {} exceeds 65535",
                    rendered.height
                ))
            })?;
            let quality = preset.quality.clamp(1, 100);
            let mut jpeg_buf = Vec::new();
            let encoder = Encoder::new(&mut jpeg_buf, quality);
            encoder.encode(&rendered.rgba, w_u16, h_u16, ColorType::Rgba)?;

            if let Some(exif) = exif_bytes {
                let mut jpeg = Jpeg::from_bytes(jpeg_buf.into())?;
                jpeg.set_exif(Some(exif.into()));
                let mut out = Vec::new();
                jpeg.encoder().write_to(&mut out)?;
                out
            } else {
                jpeg_buf
            }
        }
        ExportFormat::Webp => {
            let quality = f32::from(preset.quality.clamp(0, 100));
            let config = zenwebp::LossyConfig::with_preset(zenwebp::Preset::Photo, quality);
            let mut req = zenwebp::EncodeRequest::lossy(
                &config,
                &rendered.rgba,
                zenwebp::PixelLayout::Rgba8,
                rendered.width,
                rendered.height,
            );
            if let Some(ref exif) = exif_bytes {
                req = req.with_exif(exif);
            }
            req.encode()
                .map_err(|e| ExportError::WebpEncode(e.to_string()))?
        }
    };

    let filename = export_filename(stem, preset.format);
    write_bytes_atomic(out_dir, &filename, &encoded)?;
    Ok(filename)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ExportFormat;
    use crate::decode::{decode_photo_file, read_exif_header};
    use crate::model::{CropRect, ExifSummary, apply_exposure_srgb};
    use chrono::NaiveDate;
    use exif::{Field, In, Rational, Reader, Tag, Value};
    use img_parts::ImageEXIF;
    use img_parts::jpeg::Jpeg;
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
    use tempfile::TempDir;

    fn make_rgb_jpeg_with_exif(
        width: u16,
        height: u16,
        rgb: &[u8],
        exif_fields: Vec<Field>,
    ) -> Vec<u8> {
        let mut jpeg_bytes = Vec::new();
        let mut encoder = Encoder::new(&mut jpeg_bytes, 95);
        encoder.set_sampling_factor(SamplingFactor::F_1_1);
        encoder.encode(rgb, width, height, ColorType::Rgb).unwrap();

        let mut writer = exif::experimental::Writer::new();
        for f in &exif_fields {
            writer.push_field(f);
        }
        let mut exif_cur = std::io::Cursor::new(Vec::new());
        writer.write(&mut exif_cur, true).unwrap();

        let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
        jpeg.set_exif(Some(exif_cur.into_inner().into()));
        let mut out = Vec::new();
        jpeg.encoder().write_to(&mut out).unwrap();
        out
    }

    fn make_luma_jpeg(width: u16, height: u16) -> Vec<u8> {
        let luma: Vec<u8> = (0..usize::from(width) * usize::from(height))
            .map(|i| ((i * 5) % 256) as u8)
            .collect();
        let mut out = Vec::new();
        let encoder = Encoder::new(&mut out, 90);
        encoder
            .encode(&luma, width, height, ColorType::Luma)
            .unwrap();
        out
    }

    #[test]
    fn exports_portrait_exif_jpeg_upright_with_standard_exif_and_stripped_gps() {
        let dir = TempDir::new().unwrap();
        let src_path = dir.path().join("portrait.JPG");
        let out_dir = dir.path().join("out");

        let w = 120u16;
        let h = 80u16;
        let mut rgb = vec![40u8; usize::from(w) * usize::from(h) * 3];
        // Paint top-left corner bright red in sensor orientation; Orientation 6 rotates it to top-right.
        for y in 0..16u16 {
            for x in 0..16u16 {
                let idx = (usize::from(y) * usize::from(w) + usize::from(x)) * 3;
                rgb[idx..idx + 3].copy_from_slice(&[235, 20, 20]);
            }
        }

        let jpeg_bytes = make_rgb_jpeg_with_exif(
            w,
            h,
            &rgb,
            vec![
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
                    tag: Tag::Model,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"X100VI".to_vec()]),
                },
                Field {
                    tag: Tag::LensModel,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"XF23mmF2 R WR".to_vec()]),
                },
                Field {
                    tag: Tag::FocalLength,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((23, 1))]),
                },
                Field {
                    tag: Tag::FNumber,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((20, 10))]),
                },
                Field {
                    tag: Tag::ExposureTime,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![Rational::from((1, 250))]),
                },
                Field {
                    tag: Tag::PhotographicSensitivity,
                    ifd_num: In::PRIMARY,
                    value: Value::Short(vec![400]),
                },
                Field {
                    tag: Tag::DateTimeOriginal,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"2026:12:13 10:20:30".to_vec()]),
                },
                Field {
                    tag: Tag::Copyright,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"Jane Doe".to_vec()]),
                },
                Field {
                    tag: Tag::GPSLatitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"N".to_vec()]),
                },
                Field {
                    tag: Tag::GPSLatitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![
                        Rational::from((35, 1)),
                        Rational::from((40, 1)),
                        Rational::from((12, 1)),
                    ]),
                },
                Field {
                    tag: Tag::GPSLongitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"E".to_vec()]),
                },
                Field {
                    tag: Tag::GPSLongitude,
                    ifd_num: In::PRIMARY,
                    value: Value::Rational(vec![
                        Rational::from((139, 1)),
                        Rational::from((45, 1)),
                        Rational::from((30, 1)),
                    ]),
                },
            ],
        );
        std::fs::write(&src_path, jpeg_bytes).unwrap();

        let preset = ExportPreset {
            name: "social".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 60,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        };

        let filename = export_photo_atomic(
            &src_path,
            &EditParams::default(),
            &preset,
            &out_dir,
            "portrait",
        )
        .unwrap();
        assert_eq!(filename, "portrait.jpg");

        let out_path = out_dir.join(&filename);
        let decoded = decode_photo_file(&out_path).unwrap();
        assert_eq!((decoded.width, decoded.height), (40, 60));

        // Top-right pixel should be red after Orientation 6 upright normalization
        let tr_idx = (39) * 4;
        assert!(decoded.rgba[tr_idx] > 170);
        assert!(decoded.rgba[tr_idx + 1] < 80);

        let file = std::fs::File::open(&out_path).unwrap();
        let parsed = Reader::new()
            .read_from_container(&mut std::io::BufReader::new(file))
            .unwrap();
        assert_eq!(
            parsed
                .get_field(Tag::Orientation, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(1)
        );
        assert!(parsed.get_field(Tag::GPSLatitude, In::PRIMARY).is_none());
        assert!(parsed.get_field(Tag::GPSLongitude, In::PRIMARY).is_none());
        assert!(parsed.get_field(Tag::GPSLatitudeRef, In::PRIMARY).is_none());
        assert!(
            parsed
                .get_field(Tag::GPSLongitudeRef, In::PRIMARY)
                .is_none()
        );
        assert!(
            parsed
                .get_field(Tag::GPSInfoIFDPointer, In::PRIMARY)
                .is_none()
        );
        assert!(parsed.fields().all(|f| f.ifd_num == In::PRIMARY));

        let header = read_exif_header(&out_path);
        assert_eq!(header.orientation, 1);
        assert_eq!(header.summary.make.as_deref(), Some("FUJIFILM"));
        assert_eq!(header.summary.model.as_deref(), Some("X100VI"));
        assert_eq!(header.summary.lens.as_deref(), Some("XF23mmF2 R WR"));
        assert_eq!(header.summary.iso, Some(400));
        assert_eq!(header.summary.exposure_time_sec, Some((1, 250)));
        assert_eq!(header.summary.copyright.as_deref(), Some("Jane Doe"));
        assert_eq!(
            header.capture_time,
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(10, 20, 30)
                    .unwrap()
            )
        );
    }

    #[test]
    fn exports_grayscale_monochrome_jpeg_to_jpeg_and_webp() {
        let dir = TempDir::new().unwrap();
        let src_path = dir.path().join("mono.JPG");
        let out_dir = dir.path().join("out");

        std::fs::write(&src_path, make_luma_jpeg(64, 48)).unwrap();

        let jpeg_preset = ExportPreset {
            name: "jpg".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 2048,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        };
        let webp_preset = ExportPreset {
            name: "webp".to_string(),
            format: ExportFormat::Webp,
            max_long_edge: 2048,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        };

        let jpg_name = export_photo_atomic(
            &src_path,
            &EditParams::default(),
            &jpeg_preset,
            &out_dir,
            "mono",
        )
        .unwrap();
        let webp_name = export_photo_atomic(
            &src_path,
            &EditParams::default(),
            &webp_preset,
            &out_dir,
            "mono",
        )
        .unwrap();

        assert_eq!(jpg_name, "mono.jpg");
        assert_eq!(webp_name, "mono.webp");

        let jpg_path = out_dir.join(&jpg_name);
        let webp_path = out_dir.join(&webp_name);
        assert!(std::fs::metadata(&jpg_path).unwrap().len() > 0);
        assert!(std::fs::metadata(&webp_path).unwrap().len() > 0);

        let decoded_jpg = decode_photo_file(&jpg_path).unwrap();
        assert_eq!((decoded_jpg.width, decoded_jpg.height), (64, 48));

        let webp_bytes = std::fs::read(&webp_path).unwrap();
        let (webp_rgba, w_w, w_h) = zenwebp::oneshot::decode_rgba(&webp_bytes).unwrap();
        assert_eq!((w_w, w_h), (64, 48));
        assert_eq!(webp_rgba.len(), 64 * 48 * 4);

        let webp_exif = Reader::new()
            .read_from_container(&mut std::io::Cursor::new(&webp_bytes))
            .unwrap();
        assert_eq!(
            webp_exif
                .get_field(Tag::Orientation, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(1)
        );
    }

    #[test]
    fn never_upscales_when_source_smaller_than_max_long_edge() {
        let src = DecodedImage {
            width: 40,
            height: 30,
            rgba: vec![128u8; 40 * 30 * 4],
        };
        let out = render_to_rgba(&src, &EditParams::default(), 2048);
        assert_eq!((out.width, out.height), (40, 30));
        assert_eq!(out.rgba.len(), 40 * 30 * 4);
    }

    #[test]
    fn render_to_rgba_applies_rotate_crop_exposure_and_lanczos_downscale() {
        // 160x80 image: top half dark (50), bottom half mid-gray (128)
        let mut rgba = vec![0u8; 160 * 80 * 4];
        for y in 0..80 {
            let val = if y < 40 { 50u8 } else { 128u8 };
            for x in 0..160 {
                let idx = (y * 160 + x) * 4;
                rgba[idx] = val;
                rgba[idx + 1] = val;
                rgba[idx + 2] = val;
                rgba[idx + 3] = 255;
            }
        }
        let src = DecodedImage {
            width: 160,
            height: 80,
            rgba,
        };
        let edit = EditParams {
            rotate_90: 1,
            crop: CropRect {
                cx: 0.5,
                cy: 0.5,
                w: 0.5,
                h: 0.5,
            },
            exposure_ev: 1.0,
            ..Default::default()
        };
        // After rotate_90=1 -> 80x160; crop 0.5x0.5 -> 40x80; downscale max_long_edge=40 -> 20x40
        let out = render_to_rgba(&src, &edit, 40);
        assert_eq!((out.width, out.height), (20, 40));

        // Left side of output comes from bottom half of source (originally 128, brightened by +1 EV)
        let left_px = (20 * 20 + 2) * 4;
        let expected_bright = f32_to_u8(apply_exposure_srgb([128.0 / 255.0; 3], 1.0)[0]);
        assert!((out.rgba[left_px] as i16 - expected_bright as i16).abs() <= 4);

        // Right side comes from top half (originally 50, brightened by +1 EV)
        let right_px = (20 * 20 + 17) * 4;
        let expected_dark = f32_to_u8(apply_exposure_srgb([50.0 / 255.0; 3], 1.0)[0]);
        assert!((out.rgba[right_px] as i16 - expected_dark as i16).abs() <= 4);
    }

    #[test]
    fn build_clean_standard_exif_is_valid_little_endian_tiff_and_roundtrips() {
        let empty = build_clean_standard_exif(&ExifHeader::default(), true).unwrap();
        assert!(empty.starts_with(b"II\x2a\0"));
        let parsed_empty = Reader::new().read_raw(empty).unwrap();
        assert_eq!(
            parsed_empty
                .get_field(Tag::Orientation, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(1)
        );

        let full = ExifHeader {
            orientation: 6,
            capture_time: Some(
                NaiveDate::from_ymd_opt(2026, 12, 13)
                    .unwrap()
                    .and_hms_opt(14, 5, 9)
                    .unwrap(),
            ),
            summary: ExifSummary {
                make: Some("Sony".to_string()),
                model: Some("ILCE-7M4".to_string()),
                lens: Some("FE 35mm F1.4 GM".to_string()),
                focal_length_mm: Some(35.0),
                aperture_f: Some(1.4),
                exposure_time_sec: Some((1, 1000)),
                shutter: Some("1/1000s".to_string()),
                iso: Some(102_400),
                copyright: Some("Studio".to_string()),
            },
            gps: None,
        };
        let raw = build_clean_standard_exif(&full, false).unwrap();
        let parsed = Reader::new().read_raw(raw).unwrap();
        assert_eq!(
            parsed
                .get_field(Tag::Orientation, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(1)
        );
        assert_eq!(
            parsed
                .get_field(Tag::RecommendedExposureIndex, In::PRIMARY)
                .and_then(|f| f.value.get_uint(0)),
            Some(102_400)
        );
    }

    #[test]
    fn build_clean_standard_exif_strips_interior_nuls_and_returns_result() {
        let header = ExifHeader {
            orientation: 1,
            capture_time: None,
            summary: ExifSummary {
                make: Some("FUJI\0FILM\0".to_string()),
                model: Some("X-\0T5".to_string()),
                copyright: Some("Jane\0Doe".to_string()),
                lens: Some("XF\0 35mm".to_string()),
                ..Default::default()
            },
            gps: None,
        };
        let raw = build_clean_standard_exif(&header, true).unwrap();
        let parsed = Reader::new().read_raw(raw).unwrap();
        let make = parsed
            .get_field(Tag::Make, In::PRIMARY)
            .map(|f| f.display_value().to_string());
        assert_eq!(make.as_deref(), Some("\"FUJIFILM\""));
    }

    #[test]
    fn compute_export_fingerprint_detects_edit_preset_and_file_changes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("photo.jpg");
        std::fs::write(&path, b"payload-v1").unwrap();

        let preset = ExportPreset {
            name: "social".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 2048,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        };
        let edit1 = EditParams::default();
        let fp1 = compute_export_fingerprint(&path, &edit1, &preset).unwrap();
        assert_eq!(fp1.len(), 64);
        assert_eq!(
            fp1,
            compute_export_fingerprint(&path, &edit1, &preset).unwrap()
        );

        let edit2 = EditParams {
            exposure_ev: 0.5,
            ..Default::default()
        };
        let fp2 = compute_export_fingerprint(&path, &edit2, &preset).unwrap();
        assert_ne!(fp1, fp2);

        let mut edit3 = edit2;
        edit3.set_black_level_u8(12);
        edit3.set_white_level_u8(242);
        assert_ne!(
            fp2,
            compute_export_fingerprint(&path, &edit3, &preset).unwrap()
        );

        let mut preset2 = preset.clone();
        preset2.quality = 92;
        assert_ne!(
            fp1,
            compute_export_fingerprint(&path, &edit1, &preset2).unwrap()
        );

        let mut preset_aspect = preset.clone();
        preset_aspect.canvas_aspect = Some("1:1".to_string());
        assert_ne!(
            fp1,
            compute_export_fingerprint(&path, &edit1, &preset_aspect).unwrap()
        );

        let mut preset_bg = preset_aspect.clone();
        preset_bg.background = Some("#181818".to_string());
        assert_ne!(
            compute_export_fingerprint(&path, &edit1, &preset_aspect).unwrap(),
            compute_export_fingerprint(&path, &edit1, &preset_bg).unwrap()
        );

        let mut preset_border = preset_bg.clone();
        preset_border.border_pct = 4;
        assert_ne!(
            compute_export_fingerprint(&path, &edit1, &preset_bg).unwrap(),
            compute_export_fingerprint(&path, &edit1, &preset_border).unwrap()
        );

        std::fs::write(&path, b"payload-v2-longer").unwrap();
        assert_ne!(
            fp1,
            compute_export_fingerprint(&path, &edit1, &preset).unwrap()
        );
    }

    #[test]
    fn export_photo_atomic_respects_keep_exif_false() {
        let dir = TempDir::new().unwrap();
        let src_path = dir.path().join("meta.JPG");
        let out_dir = dir.path().join("out");

        let jpeg_bytes = make_rgb_jpeg_with_exif(
            16,
            16,
            &[100u8; 16 * 16 * 3],
            vec![Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"Nikon".to_vec()]),
            }],
        );
        std::fs::write(&src_path, jpeg_bytes).unwrap();

        for (fmt, name) in [
            (ExportFormat::Jpeg, "noexif_jpg"),
            (ExportFormat::Webp, "noexif_webp"),
        ] {
            let preset = ExportPreset {
                name: name.to_string(),
                format: fmt,
                max_long_edge: 2048,
                quality: 85,
                keep_exif: false,
                strip_gps: true,
                enabled: true,
                canvas_aspect: None,
                background: None,
                border_pct: 0,
            };
            let out_name =
                export_photo_atomic(&src_path, &EditParams::default(), &preset, &out_dir, name)
                    .unwrap();
            let file = std::fs::File::open(out_dir.join(out_name)).unwrap();
            assert!(
                Reader::new()
                    .read_from_container(&mut std::io::BufReader::new(file))
                    .is_err()
            );
        }
    }

    fn solid_rgba(width: u32, height: u32, rgb: [u8; 3]) -> DecodedImage {
        let mut rgba = vec![0u8; width as usize * height as usize * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = rgb[0];
            px[1] = rgb[1];
            px[2] = rgb[2];
            px[3] = 255;
        }
        DecodedImage {
            width,
            height,
            rgba,
        }
    }

    fn pixel_at(img: &DecodedImage, x: u32, y: u32) -> [u8; 4] {
        let idx = (y as usize * img.width as usize + x as usize) * 4;
        [
            img.rgba[idx],
            img.rgba[idx + 1],
            img.rgba[idx + 2],
            img.rgba[idx + 3],
        ]
    }

    fn framed_preset(
        aspect: Option<&str>,
        bg: Option<&str>,
        border_pct: u8,
        max_long_edge: u32,
    ) -> ExportPreset {
        ExportPreset {
            name: "instagram".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: aspect.map(str::to_string),
            background: bg.map(str::to_string),
            border_pct,
        }
    }

    #[test]
    fn render_for_preset_fits_landscape_3x2_into_1x1_without_margin() {
        let src = solid_rgba(120, 80, [20, 120, 200]);
        let preset = framed_preset(Some("1:1"), Some("#F3F3F3"), 0, 120);
        let out = render_for_preset(&src, &EditParams::default(), &preset).unwrap();
        assert_eq!((out.width, out.height), (120, 120));
        // Top/bottom bars in #F3F3F3 (120x80 centered -> y in 20..100)
        assert_eq!(pixel_at(&out, 60, 0), [0xF3, 0xF3, 0xF3, 255]);
        assert_eq!(pixel_at(&out, 60, 119), [0xF3, 0xF3, 0xF3, 255]);
        // Edge-to-edge horizontally at vertical center
        assert_eq!(pixel_at(&out, 0, 60), [20, 120, 200, 255]);
        assert_eq!(pixel_at(&out, 119, 60), [20, 120, 200, 255]);
    }

    #[test]
    fn render_for_preset_fits_portrait_2x3_into_1x1_without_margin() {
        let src = solid_rgba(80, 120, [200, 80, 40]);
        let preset = framed_preset(Some("1:1"), Some("#F3F3F3"), 0, 120);
        let out = render_for_preset(&src, &EditParams::default(), &preset).unwrap();
        assert_eq!((out.width, out.height), (120, 120));
        // Left/right bars in #F3F3F3 (80x120 centered -> x in 20..100)
        assert_eq!(pixel_at(&out, 0, 60), [0xF3, 0xF3, 0xF3, 255]);
        assert_eq!(pixel_at(&out, 119, 60), [0xF3, 0xF3, 0xF3, 255]);
        // Edge-to-edge vertically at horizontal center
        assert_eq!(pixel_at(&out, 60, 0), [200, 80, 40, 255]);
        assert_eq!(pixel_at(&out, 60, 119), [200, 80, 40, 255]);
    }

    #[test]
    fn render_for_preset_landscape_3x2_into_1x1_with_4pct_gallery_margin() {
        let src = solid_rgba(300, 200, [30, 160, 90]);
        let preset = framed_preset(Some("1:1"), Some("#F3F3F3"), 4, 200);
        let out = render_for_preset(&src, &EditParams::default(), &preset).unwrap();
        assert_eq!((out.width, out.height), (200, 200));
        // 4% of 200 = 8px outer margin on all sides; 184px wide x 123px tall centered
        assert_eq!(pixel_at(&out, 4, 100), [0xF3, 0xF3, 0xF3, 255]);
        assert_eq!(pixel_at(&out, 195, 100), [0xF3, 0xF3, 0xF3, 255]);
        assert_eq!(pixel_at(&out, 100, 4), [0xF3, 0xF3, 0xF3, 255]);
        assert_eq!(pixel_at(&out, 100, 195), [0xF3, 0xF3, 0xF3, 255]);
        // Inside margin, photo pixels are centered
        assert_eq!(pixel_at(&out, 12, 100), [30, 160, 90, 255]);
        assert_eq!(pixel_at(&out, 187, 100), [30, 160, 90, 255]);
        assert_eq!(pixel_at(&out, 100, 100), [30, 160, 90, 255]);
    }

    #[test]
    fn render_for_preset_portrait_2x3_into_4x5_with_charcoal_border() {
        let src = solid_rgba(200, 300, [220, 220, 210]);
        let preset = framed_preset(Some("4:5"), Some("#181818"), 4, 250);
        let out = render_for_preset(&src, &EditParams::default(), &preset).unwrap();
        // 4:5 with long edge 250 -> 200x250
        assert_eq!((out.width, out.height), (200, 250));
        assert_eq!(pixel_at(&out, 0, 0), [0x18, 0x18, 0x18, 255]);
        assert_eq!(pixel_at(&out, 199, 249), [0x18, 0x18, 0x18, 255]);
        assert_eq!(pixel_at(&out, 100, 2), [0x18, 0x18, 0x18, 255]);
        assert_eq!(pixel_at(&out, 2, 125), [0x18, 0x18, 0x18, 255]);
        assert_eq!(pixel_at(&out, 100, 125), [220, 220, 210, 255]);
    }

    #[test]
    fn render_for_preset_uniform_border_without_canvas_aspect() {
        let src = solid_rgba(120, 80, [90, 140, 200]);
        let preset = framed_preset(None, Some("#EAEAE8"), 5, 120);
        let out = render_for_preset(&src, &EditParams::default(), &preset).unwrap();
        assert_eq!((out.width, out.height), (120, 80));
        // 5% of short edge (80) = 4px border on all 4 sides
        assert_eq!(pixel_at(&out, 2, 40), [0xEA, 0xEA, 0xE8, 255]);
        assert_eq!(pixel_at(&out, 60, 2), [0xEA, 0xEA, 0xE8, 255]);
        assert_eq!(pixel_at(&out, 117, 40), [0xEA, 0xEA, 0xE8, 255]);
        assert_eq!(pixel_at(&out, 60, 77), [0xEA, 0xEA, 0xE8, 255]);
        assert_eq!(pixel_at(&out, 60, 40), [90, 140, 200, 255]);
    }

    #[test]
    fn render_for_preset_rejects_invalid_canvas_config() {
        let src = solid_rgba(40, 30, [100, 100, 100]);
        assert!(matches!(
            render_for_preset(
                &src,
                &EditParams::default(),
                &framed_preset(Some("0:1"), None, 0, 100)
            ),
            Err(ExportError::InvalidConfig(_))
        ));
        assert!(matches!(
            render_for_preset(
                &src,
                &EditParams::default(),
                &framed_preset(Some("1:1"), Some("badcolor"), 0, 100)
            ),
            Err(ExportError::InvalidConfig(_))
        ));
        assert!(matches!(
            render_for_preset(
                &src,
                &EditParams::default(),
                &framed_preset(Some("1:1"), None, 50, 100)
            ),
            Err(ExportError::InvalidConfig(_))
        ));
    }

    #[test]
    fn export_photo_atomic_writes_square_instagram_jpeg_with_gallery_neutral_border_and_exif() {
        let dir = TempDir::new().unwrap();
        let src_path = dir.path().join("landscape.JPG");
        let out_dir = dir.path().join("out");

        let w = 150u16;
        let h = 100u16;
        let mut rgb = vec![0u8; usize::from(w) * usize::from(h) * 3];
        for px in rgb.as_chunks_mut::<3>().0 {
            *px = [35, 95, 165];
        }
        let jpeg_bytes = make_rgb_jpeg_with_exif(
            w,
            h,
            &rgb,
            vec![Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"RICOH".to_vec()]),
            }],
        );
        std::fs::write(&src_path, jpeg_bytes).unwrap();

        let preset = framed_preset(Some("1:1"), Some("#F3F3F3"), 4, 200);
        let filename =
            export_photo_atomic(&src_path, &EditParams::default(), &preset, &out_dir, "ig")
                .unwrap();
        assert_eq!(filename, "ig.jpg");

        let out_path = out_dir.join(&filename);
        let decoded = decode_photo_file(&out_path).unwrap();
        assert_eq!((decoded.width, decoded.height), (200, 200));

        // Top-left corner pixel is Gallery Neutral (#F3F3F3 within JPEG compression tolerance)
        let corner = pixel_at(&decoded, 2, 2);
        assert!((corner[0] as i16 - 0xF3).abs() <= 4);
        assert!((corner[1] as i16 - 0xF3).abs() <= 4);
        assert!((corner[2] as i16 - 0xF3).abs() <= 4);

        // Center pixel is the photo color
        let center = pixel_at(&decoded, 100, 100);
        assert!((center[0] as i16 - 35).abs() <= 6);
        assert!((center[1] as i16 - 95).abs() <= 6);
        assert!((center[2] as i16 - 165).abs() <= 6);

        let header = read_exif_header(&out_path);
        assert_eq!(header.orientation, 1);
        assert_eq!(header.summary.make.as_deref(), Some("RICOH"));
    }

    // CR-0001 INV-4, EDGE-1, EDGE-2, EDGE-3, EDGE-4
    #[test]
    fn strip_gps_false_preserves_sanitized_gps_and_respects_keep_exif() {
        let dir = TempDir::new().unwrap();
        let out_dir = dir.path().join("out");
        let src_gps_path = dir.path().join("with_gps.JPG");
        let src_no_gps_path = dir.path().join("without_gps.JPG");
        let rgb = vec![120u8; 24 * 16 * 3];

        let with_gps_bytes = make_rgb_jpeg_with_exif(
            24,
            16,
            &rgb,
            vec![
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
                    tag: Tag::GPSLatitudeRef,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![b"N".to_vec()]),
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
                    value: Value::Ascii(vec![b"E".to_vec()]),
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
            ],
        );
        std::fs::write(&src_gps_path, &with_gps_bytes).unwrap();

        let no_gps_bytes = make_rgb_jpeg_with_exif(
            24,
            16,
            &rgb,
            vec![Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"RICOH".to_vec()]),
            }],
        );
        std::fs::write(&src_no_gps_path, &no_gps_bytes).unwrap();

        // EDGE-1: keep_exif = true, strip_gps = false with valid GPS
        let mut keep_gps_preset = framed_preset(None, None, 0, 200);
        keep_gps_preset.strip_gps = false;
        let f1 = export_photo_atomic(
            &src_gps_path,
            &EditParams::default(),
            &keep_gps_preset,
            &out_dir,
            "edge1",
        )
        .unwrap();
        let h1 = read_exif_header(&out_dir.join(f1));
        assert_eq!(h1.orientation, 1);
        assert_eq!(h1.summary.make.as_deref(), Some("FUJIFILM"));
        assert_eq!(
            h1.gps,
            Some(ExifGps {
                latitude_ref: Some("N".to_string()),
                latitude: Some([(59, 1), (20, 1), (15, 1)]),
                longitude_ref: Some("E".to_string()),
                longitude: Some([(18, 1), (4, 1), (10, 1)]),
                altitude_ref: Some(0),
                altitude: Some((42, 1)),
            })
        );

        // strip_gps = true omits all GPS tags
        let mut strip_preset = keep_gps_preset.clone();
        strip_preset.strip_gps = true;
        let f_strip = export_photo_atomic(
            &src_gps_path,
            &EditParams::default(),
            &strip_preset,
            &out_dir,
            "stripped",
        )
        .unwrap();
        let h_strip = read_exif_header(&out_dir.join(f_strip));
        assert_eq!(h_strip.gps, None);

        // EDGE-2: keep_exif = true, strip_gps = false with no GPS or default ExifGps emits no GPS IFD
        let f2 = export_photo_atomic(
            &src_no_gps_path,
            &EditParams::default(),
            &keep_gps_preset,
            &out_dir,
            "edge2",
        )
        .unwrap();
        let h2 = read_exif_header(&out_dir.join(f2));
        assert_eq!(h2.gps, None);
        let raw_empty_gps = build_clean_standard_exif(
            &ExifHeader {
                gps: Some(ExifGps::default()),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let parsed_empty = Reader::new().read_raw(raw_empty_gps).unwrap();
        assert!(
            parsed_empty
                .get_field(Tag::GPSInfoIFDPointer, In::PRIMARY)
                .is_none()
        );

        // EDGE-3: partial/invalid GPS pairs dropped individually while valid pair survives
        let partial_raw = build_clean_standard_exif(
            &ExifHeader {
                gps: Some(ExifGps {
                    latitude_ref: Some("s\0 ".to_string()),
                    latitude: Some([(10, 1), (20, 1), (30, 1)]),
                    longitude_ref: Some("Q".to_string()),
                    longitude: Some([(1, 1), (2, 1), (3, 0)]),
                    altitude_ref: Some(99),
                    altitude: Some((5, 1)),
                }),
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let parsed_partial = Reader::new().read_raw(partial_raw).unwrap();
        assert!(
            parsed_partial
                .get_field(Tag::GPSLatitude, In::PRIMARY)
                .is_some()
        );
        assert!(
            parsed_partial
                .get_field(Tag::GPSLongitude, In::PRIMARY)
                .is_none()
        );
        assert!(
            parsed_partial
                .get_field(Tag::GPSAltitude, In::PRIMARY)
                .is_none()
        );

        // EDGE-4: keep_exif = false, strip_gps = false omits EXIF completely
        let mut no_exif_preset = keep_gps_preset;
        no_exif_preset.keep_exif = false;
        let f4 = export_photo_atomic(
            &src_gps_path,
            &EditParams::default(),
            &no_exif_preset,
            &out_dir,
            "edge4",
        )
        .unwrap();
        let bytes4 = std::fs::read(out_dir.join(f4)).unwrap();
        let jpg4 = Jpeg::from_bytes(bytes4.into()).unwrap();
        assert!(jpg4.exif().is_none());
    }

    // CR-0001 INV-3, EDGE-13
    #[test]
    fn render_for_preset_bounds_extreme_dimensions_and_preserves_40_to_1_framing() {
        let img = DecodedImage {
            width: 100,
            height: 100,
            rgba: vec![128; 100 * 100 * 4],
        };

        // EDGE-13(a): max_long_edge = 0 with extreme 100_000_000:1 aspect terminates immediately with Err
        let err_extreme = render_for_preset(
            &img,
            &EditParams::default(),
            &framed_preset(Some("100000000:1"), None, 0, 0),
        );
        assert!(matches!(
            err_extreme,
            Err(ExportError::InvalidDimensions(_))
        ));

        // EDGE-13(b): max_long_edge = u32::MAX with 1:1 canvas terminates with Err (no overflow/OOM)
        let err_u32_max = render_for_preset(
            &img,
            &EditParams::default(),
            &framed_preset(Some("1:1"), None, 0, u32::MAX),
        );
        assert!(matches!(
            err_u32_max,
            Err(ExportError::InvalidDimensions(_))
        ));

        // EDGE-13(c): infinite and huge CropRect rejected before allocation
        let inf_edit = EditParams {
            crop: crate::model::CropRect {
                cx: 0.5,
                cy: 0.5,
                w: f32::INFINITY,
                h: f32::INFINITY,
            },
            ..Default::default()
        };
        assert!(matches!(
            render_for_preset(&img, &inf_edit, &framed_preset(None, None, 0, 0)),
            Err(ExportError::InvalidDimensions(_))
        ));
        let huge_edit = EditParams {
            crop: crate::model::CropRect {
                cx: 0.5,
                cy: 0.5,
                w: 1e9,
                h: 1e9,
            },
            ..Default::default()
        };
        assert!(matches!(
            render_for_preset(&img, &huge_edit, &framed_preset(None, None, 0, 0)),
            Err(ExportError::InvalidDimensions(_))
        ));

        // EDGE-13(d): 10x11 with 40:1, border_pct = 45, max_long_edge = 0 still succeeds at 4420x111
        let small = DecodedImage {
            width: 10,
            height: 11,
            rgba: vec![200; 10 * 11 * 4],
        };
        let rendered = render_for_preset(
            &small,
            &EditParams::default(),
            &framed_preset(Some("40:1"), None, 45, 0),
        )
        .unwrap();
        assert_eq!((rendered.width, rendered.height), (4420, 111));
    }
}
