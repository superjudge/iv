use crate::decode::DecodedImage;
use crate::model::{EditParams, NormalizedTransform, apply_tone_srgb};

/// Display channel mode for the histogram widget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HistogramMode {
    #[default]
    RgbLuma,
    LumaOnly,
}

/// 256-bin RGB + Rec. 709 luminance histogram computed from an edited frame.
#[derive(Debug, Clone, PartialEq)]
pub struct HistogramData {
    pub r: [u32; 256],
    pub g: [u32; 256],
    pub b: [u32; 256],
    pub luma: [u32; 256],
    pub sample_count: u32,
    /// Fraction in `[0, 1]` of sampled pixels with any RGB channel at `0`.
    pub shadow_clip_pct: f32,
    /// Fraction in `[0, 1]` of sampled pixels with any RGB channel at `255`.
    pub highlight_clip_pct: f32,
    /// `true` when R, G, and B distributions are identical across all bins.
    pub is_monochrome: bool,
}

impl Default for HistogramData {
    fn default() -> Self {
        Self {
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            luma: [0; 256],
            sample_count: 0,
            shadow_clip_pct: 0.0,
            highlight_clip_pct: 0.0,
            is_monochrome: true,
        }
    }
}

impl HistogramData {
    /// Returns `true` when at least 0.1% of sampled pixels clip at black (`0`).
    pub fn is_shadow_clipped(&self) -> bool {
        self.shadow_clip_pct >= 0.001
    }

    /// Returns `true` when at least 0.1% of sampled pixels clip at white (`255`).
    pub fn is_highlight_clipped(&self) -> bool {
        self.highlight_clip_pct >= 0.001
    }

    /// Returns the normalization peak bin count for `mode`.
    ///
    /// Uses interior bins `1..255` first so a single clipped black/white spike does not squash
    /// the tonal curve, falling back to `0..=255` only if all samples are at the endpoints.
    pub fn peak_count(&self, mode: HistogramMode) -> u32 {
        let include_rgb = mode == HistogramMode::RgbLuma && !self.is_monochrome;
        let peak_range = |start: usize, end: usize| -> u32 {
            let mut max_bin = 0u32;
            for i in start..end {
                max_bin = max_bin.max(self.luma[i]);
                if include_rgb {
                    max_bin = max_bin.max(self.r[i]).max(self.g[i]).max(self.b[i]);
                }
            }
            max_bin
        };

        let interior = peak_range(1, 255);
        if interior > 0 {
            interior
        } else {
            peak_range(0, 256)
        }
    }
}

/// Builds a 256-entry sRGB LUT matching `apply_tone_srgb` for fast histogram sampling.
pub fn build_tone_lut(exposure_ev: f32, black_point: f32, white_point: f32) -> [u8; 256] {
    let mut lut = [0u8; 256];
    let inv255 = 1.0 / 255.0;
    for (i, slot) in lut.iter_mut().enumerate() {
        let x = i as f32 * inv255;
        let out = apply_tone_srgb([x, x, x], exposure_ev, black_point, white_point);
        *slot = (out[0] * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    lut
}

/// Computes a fast strided RGB + luminance histogram for the active crop and tonal edits.
pub fn compute_histogram(src: &DecodedImage, edit: &EditParams) -> HistogramData {
    let expected_len = src.width as usize * src.height as usize * 4;
    if src.width == 0 || src.height == 0 || src.rgba.len() < expected_len {
        return HistogramData::default();
    }

    let tf = NormalizedTransform::from_edit(src.width, src.height, edit);
    let (crop_w, crop_h) = tf.output_size(src.width, src.height);
    if crop_w == 0 || crop_h == 0 {
        return HistogramData::default();
    }

    let lut = build_tone_lut(edit.exposure_ev, edit.black_point, edit.white_point);
    let step = (crop_w.max(crop_h) as f32 / 256.0).ceil().max(1.0) as usize;

    let src_w_f = src.width as f32;
    let src_h_f = src.height as f32;
    let max_sx = (src.width - 1) as f32;
    let max_sy = (src.height - 1) as f32;
    let crop_w_f = crop_w as f32;
    let crop_h_f = crop_h as f32;
    let stride = src.width as usize;

    let mut data = HistogramData::default();
    let mut shadow_clipped = 0u32;
    let mut highlight_clipped = 0u32;

    for oy in (0..crop_h as usize).step_by(step) {
        let v = (oy as f32 + 0.5) / crop_h_f;
        for ox in (0..crop_w as usize).step_by(step) {
            let u = (ox as f32 + 0.5) / crop_w_f;
            let [su, sv] = tf.output_uv_to_source_uv(u, v);
            let sx = (su * src_w_f - 0.5).round().clamp(0.0, max_sx) as usize;
            let sy = (sv * src_h_f - 0.5).round().clamp(0.0, max_sy) as usize;
            let idx = (sy * stride + sx) * 4;

            let r = lut[usize::from(src.rgba[idx])];
            let g = lut[usize::from(src.rgba[idx + 1])];
            let b = lut[usize::from(src.rgba[idx + 2])];
            let luma = ((54 * u32::from(r) + 183 * u32::from(g) + 19 * u32::from(b) + 128) >> 8)
                .min(255) as usize;

            data.r[usize::from(r)] += 1;
            data.g[usize::from(g)] += 1;
            data.b[usize::from(b)] += 1;
            data.luma[luma] += 1;
            data.sample_count += 1;

            if r == 0 || g == 0 || b == 0 {
                shadow_clipped += 1;
            }
            if r == 255 || g == 255 || b == 255 {
                highlight_clipped += 1;
            }
        }
    }

    if data.sample_count > 0 {
        let total = data.sample_count as f32;
        data.shadow_clip_pct = shadow_clipped as f32 / total;
        data.highlight_clip_pct = highlight_clipped as f32 / total;
    }
    data.is_monochrome = data.r == data.g && data.g == data.b;
    data
}

/// Computes `(black_u8, white_u8)` input levels snapping to the 0.1% / 99.9% luminance tails
/// of the current crop and exposure (before black/white levels).
pub fn compute_auto_levels(src: &DecodedImage, edit: &EditParams) -> (u8, u8) {
    let pre_levels = EditParams {
        black_point: 0.0,
        white_point: 1.0,
        ..*edit
    };
    let hist = compute_histogram(src, &pre_levels);
    if hist.sample_count == 0 {
        return (0, 255);
    }

    let clip_target = (f64::from(hist.sample_count) * 0.001).floor() as u32;

    let mut black = 0usize;
    let mut acc = 0u32;
    for (bin, &count) in hist.luma.iter().enumerate() {
        acc += count;
        if acc > clip_target {
            black = bin;
            break;
        }
    }

    let mut white = 255usize;
    let mut acc_hi = 0u32;
    for (bin, &count) in hist.luma.iter().enumerate().rev() {
        acc_hi += count;
        if acc_hi > clip_target {
            white = bin;
            break;
        }
    }

    let b = (black.min(254)) as u8;
    let w = (white.max(1)) as u8;
    if w <= b { (0, 255) } else { (b, w) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CropRect;

    fn solid_image(w: u32, h: u32, rgb: [u8; 3]) -> DecodedImage {
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        for _ in 0..(w as usize * h as usize) {
            rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
        }
        DecodedImage {
            width: w,
            height: h,
            rgba,
        }
    }

    #[test]
    fn histogram_detects_monochrome_vs_color_and_tracks_edits() {
        let mono = solid_image(32, 32, [100, 100, 100]);
        let h_mono = compute_histogram(&mono, &EditParams::default());
        assert!(h_mono.is_monochrome);
        assert_eq!(h_mono.sample_count, 1024);
        assert_eq!(h_mono.luma[100], 1024);
        assert!(!h_mono.is_shadow_clipped());
        assert!(!h_mono.is_highlight_clipped());

        // Exposure increase shifts luminance bin upward
        let brighter = EditParams {
            exposure_ev: 0.5,
            ..Default::default()
        };
        let h_bright = compute_histogram(&mono, &brighter);
        let peak_bin = h_bright
            .luma
            .iter()
            .enumerate()
            .max_by_key(|(_, c)| *c)
            .unwrap()
            .0;
        assert!(peak_bin > 115, "expected brighter peak, got {peak_bin}");

        // RGB image is marked non-monochrome and reports RGB+Luma peak
        let color = solid_image(16, 16, [200, 50, 20]);
        let h_color = compute_histogram(&color, &EditParams::default());
        assert!(!h_color.is_monochrome);
        assert_eq!(h_color.r[200], 256);
        assert_eq!(h_color.g[50], 256);
        assert_eq!(h_color.b[20], 256);
        assert_eq!(h_color.peak_count(HistogramMode::RgbLuma), 256);
    }

    #[test]
    fn histogram_respects_crop_region_and_clipping_flags() {
        // Left half dark [0, 0, 0] (clipped shadow), right half [140, 140, 140]
        let mut rgba = vec![0u8; 32 * 16 * 4];
        for y in 0..16 {
            for x in 0..32 {
                let v = if x < 16 { 0 } else { 140 };
                let idx = (y * 32 + x) * 4;
                rgba[idx] = v;
                rgba[idx + 1] = v;
                rgba[idx + 2] = v;
                rgba[idx + 3] = 255;
            }
        }
        let img = DecodedImage {
            width: 32,
            height: 16,
            rgba,
        };

        let full = compute_histogram(&img, &EditParams::default());
        assert!(full.is_shadow_clipped());
        assert!(!full.is_highlight_clipped());

        // Cropping strictly to the right half removes all clipped blacks
        let right_only = EditParams {
            crop: CropRect {
                cx: 0.75,
                cy: 0.5,
                w: 0.45,
                h: 1.0,
            },
            ..Default::default()
        };
        let cropped = compute_histogram(&img, &right_only);
        assert!(!cropped.is_shadow_clipped());
        assert_eq!(cropped.luma[140], cropped.sample_count);

        // Levels pushing black_point >= 140 clips the cropped region to pure black
        let mut pushed = right_only;
        pushed.set_black_level_u8(150);
        let h_pushed = compute_histogram(&img, &pushed);
        assert!(h_pushed.is_shadow_clipped());
        assert_eq!(h_pushed.luma[0], h_pushed.sample_count);
    }

    #[test]
    fn compute_auto_levels_expands_narrow_range_and_leaves_flat_or_full_alone() {
        // Narrow dynamic range [40..210]
        let mut rgba = Vec::with_capacity(64 * 64 * 4);
        for y in 0..64 {
            for x in 0..64 {
                let v = 40 + (((x + y) * 170) / 126) as u8;
                rgba.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let narrow = DecodedImage {
            width: 64,
            height: 64,
            rgba,
        };
        let (b, w) = compute_auto_levels(&narrow, &EditParams::default());
        assert!((39..=44).contains(&b), "unexpected auto black {b}");
        assert!((206..=211).contains(&w), "unexpected auto white {w}");

        // Existing levels do not cause repeated auto-levels to compound
        let mut with_levels = EditParams::default();
        with_levels.set_black_level_u8(b);
        with_levels.set_white_level_u8(w);
        assert_eq!(compute_auto_levels(&narrow, &with_levels), (b, w));

        // Solid uniform image safely returns (0, 255)
        let flat = solid_image(16, 16, [120, 120, 120]);
        assert_eq!(compute_auto_levels(&flat, &EditParams::default()), (0, 255));
    }
}
