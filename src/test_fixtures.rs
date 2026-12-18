use std::path::Path;

use exif::Field;
use img_parts::ImageEXIF;
use img_parts::jpeg::Jpeg;
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

use crate::config::{ExportFormat, ExportPreset};

pub(crate) fn encode_rgb_jpeg(w: u16, h: u16, pixels: &[u8], quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = Encoder::new(&mut out, quality);
    encoder.set_sampling_factor(SamplingFactor::F_1_1);
    encoder.encode(pixels, w, h, ColorType::Rgb).unwrap();
    out
}

pub(crate) fn encode_solid_rgb_jpeg(w: u16, h: u16, rgb: [u8; 3], quality: u8) -> Vec<u8> {
    let mut pixels = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
    for _ in 0..(usize::from(w) * usize::from(h)) {
        pixels.extend_from_slice(&rgb);
    }
    encode_rgb_jpeg(w, h, &pixels, quality)
}

pub(crate) fn write_solid_jpeg(path: &Path, w: u16, h: u16, rgb: [u8; 3]) {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, encode_solid_rgb_jpeg(w, h, rgb, 90)).unwrap();
}

pub(crate) fn encode_luma_jpeg(w: u16, h: u16, pixels: &[u8], quality: u8) -> Vec<u8> {
    let mut out = Vec::new();
    let encoder = Encoder::new(&mut out, quality);
    encoder.encode(pixels, w, h, ColorType::Luma).unwrap();
    out
}

pub(crate) fn build_exif_bytes(fields: &[Field]) -> Vec<u8> {
    let mut writer = exif::experimental::Writer::new();
    for f in fields {
        writer.push_field(f);
    }
    let mut cur = std::io::Cursor::new(Vec::new());
    writer.write(&mut cur, true).unwrap();
    cur.into_inner()
}

pub(crate) fn inject_exif_into_jpeg(jpeg_bytes: Vec<u8>, exif_tiff_bytes: Vec<u8>) -> Vec<u8> {
    let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
    jpeg.set_exif(Some(exif_tiff_bytes.into()));
    let mut out = Vec::new();
    jpeg.encoder().write_to(&mut out).unwrap();
    out
}

pub(crate) fn encode_rgb_jpeg_with_exif(w: u16, h: u16, rgb: &[u8], fields: &[Field]) -> Vec<u8> {
    let jpeg_bytes = encode_rgb_jpeg(w, h, rgb, 95);
    let exif_bytes = build_exif_bytes(fields);
    inject_exif_into_jpeg(jpeg_bytes, exif_bytes)
}

pub(crate) fn sample_presets() -> Vec<ExportPreset> {
    vec![
        ExportPreset {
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
        },
        ExportPreset {
            name: "web".to_string(),
            format: ExportFormat::Webp,
            max_long_edge: 2560,
            quality: 90,
            keep_exif: true,
            strip_gps: true,
            enabled: false,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        },
    ]
}
