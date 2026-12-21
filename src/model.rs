use serde::{Deserialize, Serialize};

/// Culling mark assigned to a photo in `iv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Mark {
    #[default]
    Unmarked,
    Keep,
    Reject,
    Trash,
}

impl Mark {
    /// Returns the shoot folder slot corresponding to this mark.
    pub fn target_folder(&self) -> FolderSlot {
        match self {
            Mark::Unmarked => FolderSlot::Root,
            Mark::Keep => FolderSlot::Selected,
            Mark::Reject => FolderSlot::Rejected,
            Mark::Trash => FolderSlot::Trash,
        }
    }
}

/// Physical folder slot within a shoot directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum FolderSlot {
    #[default]
    Root,
    Selected,
    Rejected,
    Trash,
}

impl FolderSlot {
    /// Subdirectory name under the shoot root, or `None` for the shoot root itself.
    pub fn subdir_name(&self) -> Option<&'static str> {
        match self {
            FolderSlot::Root => None,
            FolderSlot::Selected => Some("selected"),
            FolderSlot::Rejected => Some("rejected"),
            FolderSlot::Trash => Some("trash"),
        }
    }

    /// Default culling mark inferred when discovering a photo in this folder slot.
    pub fn default_mark(&self) -> Mark {
        match self {
            FolderSlot::Root => Mark::Unmarked,
            FolderSlot::Selected => Mark::Keep,
            FolderSlot::Rejected => Mark::Reject,
            FolderSlot::Trash => Mark::Trash,
        }
    }
}

/// Aspect ratio presets for interactive and programmatic cropping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AspectPreset {
    #[default]
    Free,
    Original,
    Ratio4x5,
    Ratio1x1,
    Ratio4x3,
    Ratio3x2,
    Ratio16x9,
}

impl AspectPreset {
    /// Returns the target `width / height` ratio for this preset, or `None` for `Free`.
    pub fn target_ratio(&self, img_aspect: f32, portrait: bool) -> Option<f32> {
        let safe_img = img_aspect.max(1e-6);
        match self {
            AspectPreset::Free => None,
            AspectPreset::Original => Some(if portrait { 1.0 / safe_img } else { safe_img }),
            AspectPreset::Ratio4x5 => Some(if portrait { 4.0 / 5.0 } else { 5.0 / 4.0 }),
            AspectPreset::Ratio1x1 => Some(1.0),
            AspectPreset::Ratio4x3 => Some(if portrait { 3.0 / 4.0 } else { 4.0 / 3.0 }),
            AspectPreset::Ratio3x2 => Some(if portrait { 2.0 / 3.0 } else { 3.0 / 2.0 }),
            AspectPreset::Ratio16x9 => Some(if portrait { 9.0 / 16.0 } else { 16.0 / 9.0 }),
        }
    }

    /// Advances to the next preset in the standard UI/keymap cycle.
    pub const fn next(self) -> Self {
        match self {
            AspectPreset::Free => AspectPreset::Original,
            AspectPreset::Original => AspectPreset::Ratio4x5,
            AspectPreset::Ratio4x5 => AspectPreset::Ratio1x1,
            AspectPreset::Ratio1x1 => AspectPreset::Ratio4x3,
            AspectPreset::Ratio4x3 => AspectPreset::Ratio3x2,
            AspectPreset::Ratio3x2 => AspectPreset::Ratio16x9,
            AspectPreset::Ratio16x9 => AspectPreset::Free,
        }
    }
}

/// Normalized crop rectangle `(cx, cy, w, h)` in upright post-90°-rotate image coordinates `[0, 1]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CropRect {
    pub cx: f32,
    pub cy: f32,
    pub w: f32,
    pub h: f32,
}

impl CropRect {
    /// Full-frame normalized crop `(0.5, 0.5, 1.0, 1.0)`.
    pub fn full() -> Self {
        Self {
            cx: 0.5,
            cy: 0.5,
            w: 1.0,
            h: 1.0,
        }
    }
}

impl Default for CropRect {
    fn default() -> Self {
        Self::full()
    }
}

/// Minimum normalized separation between input black and white levels (`1 / 255`).
pub const MIN_LEVELS_GAP: f32 = 1.0 / 255.0;

/// Non-destructive per-photo edit state persisted in `.iv-manifest.json`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EditParams {
    pub rotate_90: u8,
    pub straighten_deg: f32,
    pub crop: CropRect,
    pub aspect: AspectPreset,
    pub aspect_portrait: bool,
    pub exposure_ev: f32,
    pub black_point: f32,
    pub white_point: f32,
}

impl Default for EditParams {
    fn default() -> Self {
        Self {
            rotate_90: 0,
            straighten_deg: 0.0,
            crop: CropRect::full(),
            aspect: AspectPreset::Free,
            aspect_portrait: false,
            exposure_ev: 0.0,
            black_point: 0.0,
            white_point: 1.0,
        }
    }
}

impl EditParams {
    /// Returns `true` when `crop` matches the full uncropped frame `(0.5, 0.5, 1.0, 1.0)`.
    pub fn is_full_crop(&self) -> bool {
        (self.crop.cx - 0.5).abs() < 1e-5
            && (self.crop.cy - 0.5).abs() < 1e-5
            && (self.crop.w - 1.0).abs() < 1e-5
            && (self.crop.h - 1.0).abs() < 1e-5
    }

    /// Returns `true` when input black or white levels differ from `(0.0, 1.0)`.
    pub fn has_levels_edit(&self) -> bool {
        self.black_point > 1e-5 || (1.0 - self.white_point) > 1e-5
    }

    /// Sanitizes non-finite values and enforces `0 <= black_point <= white_point - MIN_LEVELS_GAP <= 1`.
    pub fn clamp_levels(&mut self) {
        let bp = if self.black_point.is_finite() {
            self.black_point
        } else {
            0.0
        };
        let wp = if self.white_point.is_finite() {
            self.white_point
        } else {
            1.0
        };
        self.black_point = bp.clamp(0.0, 1.0 - MIN_LEVELS_GAP);
        self.white_point = wp.clamp(self.black_point + MIN_LEVELS_GAP, 1.0);
    }

    /// Returns `black_point` quantized to `[0, 254]`.
    pub fn black_level_u8(&self) -> u8 {
        let bp = if self.black_point.is_finite() {
            self.black_point
        } else {
            0.0
        };
        (bp * 255.0).round().clamp(0.0, 254.0) as u8
    }

    /// Returns `white_point` quantized to `[1, 255]`.
    pub fn white_level_u8(&self) -> u8 {
        let wp = if self.white_point.is_finite() {
            self.white_point
        } else {
            1.0
        };
        (wp * 255.0).round().clamp(1.0, 255.0) as u8
    }

    /// Sets `black_point` from an integer `[0, 254]` level, keeping at least 1 step below `white_point`.
    pub fn set_black_level_u8(&mut self, level: u8) {
        let max_b = self.white_level_u8().saturating_sub(1);
        let clamped = level.min(max_b);
        self.black_point = f32::from(clamped) / 255.0;
    }

    /// Sets `white_point` from an integer `[1, 255]` level, keeping at least 1 step above `black_point`.
    pub fn set_white_level_u8(&mut self, level: u8) {
        let min_w = self.black_level_u8().saturating_add(1);
        let clamped = level.max(min_w);
        self.white_point = f32::from(clamped) / 255.0;
    }

    /// Resets black and white input levels back to `(0.0, 1.0)`.
    pub fn reset_levels(&mut self) {
        self.black_point = 0.0;
        self.white_point = 1.0;
    }

    /// Resets crop, aspect preset, orientation, and straighten back to full frame.
    pub fn reset_crop(&mut self) {
        self.crop = CropRect::full();
        self.aspect = AspectPreset::Free;
        self.aspect_portrait = false;
        self.straighten_deg = 0.0;
    }

    /// Returns short human-readable tokens describing each active non-default edit.
    pub fn summary_parts(&self) -> Vec<String> {
        let mut parts = Vec::new();
        if self.exposure_ev.abs() >= 1e-3 {
            parts.push(format!("{:+.2} EV", self.exposure_ev));
        }
        if self.has_levels_edit() {
            let b = self.black_level_u8();
            let w = self.white_level_u8();
            if b > 0 && w < 255 {
                parts.push(format!("B {b} / W {w}"));
            } else if b > 0 {
                parts.push(format!("B {b}"));
            } else if w < 255 {
                parts.push(format!("W {w}"));
            }
        }
        if !self.rotate_90.is_multiple_of(4) {
            parts.push(format!("{}°", (self.rotate_90 % 4) * 90));
        }
        if self.straighten_deg.abs() >= 0.05 {
            parts.push(format!("{:+.1}°", self.straighten_deg));
        }
        if !self.is_full_crop() {
            let crop_label = match self.aspect {
                AspectPreset::Ratio4x5 => "4:5",
                AspectPreset::Ratio1x1 => "1:1",
                AspectPreset::Ratio4x3 => "4:3",
                AspectPreset::Ratio3x2 => "3:2",
                AspectPreset::Ratio16x9 => "16:9",
                AspectPreset::Free | AspectPreset::Original => "Crop",
            };
            parts.push(crop_label.to_string());
        }
        parts
    }

    /// Formats active non-default edits as a compact `·`-separated summary string.
    pub fn format_summary(&self) -> String {
        self.summary_parts().join(" · ")
    }

    /// Returns `true` when this edit produces no visual change relative to the upright source.
    pub fn is_identity(&self) -> bool {
        self.rotate_90.is_multiple_of(4)
            && self.straighten_deg.abs() < 1e-5
            && self.is_full_crop()
            && self.exposure_ev.abs() < 1e-5
            && self.black_point.abs() < 1e-5
            && (self.white_point - 1.0).abs() < 1e-5
    }

    /// Resets all edit fields back to their identity defaults.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Structured EXIF metadata extracted for display and lossless export rational tags.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExifSummary {
    pub make: Option<String>,
    pub model: Option<String>,
    pub lens: Option<String>,
    pub focal_length_mm: Option<f32>,
    pub aperture_f: Option<f32>,
    pub exposure_time_sec: Option<(u32, u32)>,
    pub shutter: Option<String>,
    pub iso: Option<u32>,
    pub copyright: Option<String>,
}

impl ExifSummary {
    /// Returns `true` when all EXIF summary fields are empty.
    pub fn is_empty(&self) -> bool {
        self.make.is_none()
            && self.model.is_none()
            && self.lens.is_none()
            && self.focal_length_mm.is_none()
            && self.aperture_f.is_none()
            && self.exposure_time_sec.is_none()
            && self.shutter.is_none()
            && self.iso.is_none()
            && self.copyright.is_none()
    }

    /// Formats a clean camera display string from `make` and `model` without duplicating `make`.
    pub fn camera_display(&self) -> Option<String> {
        let make = self
            .make
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (make, model) {
            (Some(mk), Some(md)) => {
                let mk_lower = mk.to_ascii_lowercase();
                let md_lower = md.to_ascii_lowercase();
                let first_word_matches = mk_lower
                    .split_whitespace()
                    .next()
                    .is_some_and(|first| first.len() >= 2 && md_lower.starts_with(first));
                if md_lower.starts_with(&mk_lower) || first_word_matches {
                    Some(md.to_string())
                } else {
                    Some(format!("{mk} {md}"))
                }
            }
            (None, Some(md)) => Some(md.to_string()),
            (Some(mk), None) => Some(mk.to_string()),
            (None, None) => None,
        }
    }
}

const MIN_CROP_EXTENT: f32 = 1e-4;

/// Returns upright dimensions `(w, h)` swapped when `rotate_90` is an odd quarter turn.
pub const fn rotated_dims(w: u32, h: u32, rotate_90: u8) -> (u32, u32) {
    if rotate_90 % 2 == 1 { (h, w) } else { (w, h) }
}

/// Computes `width / height` after applying `rotate_90`, clamping zero denominators safely.
pub fn rotated_aspect(upright_dims: (u32, u32), rotate_90: u8) -> f32 {
    let (w, h) = rotated_dims(upright_dims.0, upright_dims.1, rotate_90);
    (w.max(1) as f32) / (h.max(1) as f32)
}

/// Applies the inverse of `rotate_90` (0..4 clockwise 90° steps) to centered UV delta `(du, dv)`.
fn inv_rotate_90_delta(du: f32, dv: f32, rotate_90: u8) -> [f32; 2] {
    match rotate_90 % 4 {
        0 => [du, dv],
        1 => [dv, -du],
        2 => [-du, -dv],
        _ => [-dv, du],
    }
}

/// Precomputed inverse affine parameters mapping output UV `[0, 1]^2` to source UV `[0, 1]^2`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedTransform {
    /// Source texture UV at crop output center `(0.5, 0.5)`.
    pub origin: [f32; 2],
    /// Source texture UV delta per +1.0 change in crop output `u`.
    pub col_u: [f32; 2],
    /// Source texture UV delta per +1.0 change in crop output `v`.
    pub col_v: [f32; 2],
    /// Aspect ratio (`w / h`) of the upright image after `rotate_90`.
    pub rot_aspect: f32,
    /// Normalized 90° clockwise rotation steps (`0..4`).
    pub rotate_90: u8,
    /// Straighten angle in radians.
    pub straighten_rad: f32,
    /// Active crop rectangle in post-`rotate_90` normalized coordinates.
    pub crop: CropRect,
}

impl NormalizedTransform {
    /// Builds the precomputed inverse affine transform from source upright dimensions and edits.
    pub fn from_edit(src_w: u32, src_h: u32, edit: &EditParams) -> Self {
        let rotate_90 = edit.rotate_90 % 4;
        let (rot_w, rot_h) = rotated_dims(src_w, src_h, rotate_90);
        let rot_aspect = if rot_h > 0 && rot_w > 0 {
            rot_w as f32 / rot_h as f32
        } else {
            1.0
        };

        let straighten_rad = edit.straighten_deg.to_radians();
        let cos_t = straighten_rad.cos();
        let sin_t = straighten_rad.sin();

        let crop = edit.crop;
        let dx = (crop.cx - 0.5) * rot_aspect;
        let dy = crop.cy - 0.5;
        let crop_w_aspect = crop.w * rot_aspect;
        let crop_h = crop.h;

        let origin_du_r = dx / rot_aspect;
        let origin_dv_r = dy;

        let col_u_du_r = cos_t * crop.w;
        let col_u_dv_r = sin_t * crop_w_aspect;
        let col_v_du_r = -(sin_t * crop_h) / rot_aspect;
        let col_v_dv_r = cos_t * crop_h;

        let origin_delta = inv_rotate_90_delta(origin_du_r, origin_dv_r, rotate_90);
        let origin = [0.5 + origin_delta[0], 0.5 + origin_delta[1]];
        let col_u = inv_rotate_90_delta(col_u_du_r, col_u_dv_r, rotate_90);
        let col_v = inv_rotate_90_delta(col_v_du_r, col_v_dv_r, rotate_90);

        Self {
            origin,
            col_u,
            col_v,
            rot_aspect,
            rotate_90,
            straighten_rad,
            crop,
        }
    }

    /// Computes final pixel dimensions `(out_w, out_h)` after `rotate_90` and crop.
    pub fn output_size(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        if src_w == 0 || src_h == 0 {
            return (0, 0);
        }
        let (rot_w, rot_h) = rotated_dims(src_w, src_h, self.rotate_90);
        let out_w = ((rot_w as f32) * self.crop.w.abs()).round().max(1.0) as u32;
        let out_h = ((rot_h as f32) * self.crop.h.abs()).round().max(1.0) as u32;
        (out_w, out_h)
    }

    /// Maps output UV `(u, v)` in `[0, 1]^2` to source texture UV `[su, sv]`.
    pub fn output_uv_to_source_uv(&self, u: f32, v: f32) -> [f32; 2] {
        let ou = u - 0.5;
        let ov = v - 0.5;
        [
            self.origin[0] + self.col_u[0] * ou + self.col_v[0] * ov,
            self.origin[1] + self.col_u[1] * ou + self.col_v[1] * ov,
        ]
    }
}

/// Clamps and, if needed, uniformly scales `crop` so all 4 corners remain inside rotated bounds.
pub fn clamp_crop_to_rotated_bounds(crop: CropRect, img_aspect: f32, angle_deg: f32) -> CropRect {
    let a = img_aspect.max(1e-6);
    let half_a = 0.5 * a;
    let half_y = 0.5;

    let theta = angle_deg.to_radians();
    let cos_t = theta.cos().abs();
    let sin_t = theta.sin().abs();

    let mut hx = 0.5 * crop.w.max(MIN_CROP_EXTENT) * a;
    let mut hy = 0.5 * crop.h.max(MIN_CROP_EXTENT);
    let mut dx = (crop.cx - 0.5) * a;
    let mut dy = crop.cy - 0.5;

    let mut ext_x = hx * cos_t + hy * sin_t;
    let mut ext_y = hx * sin_t + hy * cos_t;

    let scale_x = if ext_x > half_a { half_a / ext_x } else { 1.0 };
    let scale_y = if ext_y > half_y { half_y / ext_y } else { 1.0 };
    let scale = scale_x.min(scale_y);
    if scale < 1.0 {
        hx *= scale;
        hy *= scale;
        ext_x = hx * cos_t + hy * sin_t;
        ext_y = hx * sin_t + hy * cos_t;
    }

    let max_dx = (half_a - ext_x).max(0.0);
    let max_dy = (half_y - ext_y).max(0.0);
    dx = dx.clamp(-max_dx, max_dx);
    dy = dy.clamp(-max_dy, max_dy);

    CropRect {
        cx: dx / a + 0.5,
        cy: dy + 0.5,
        w: (2.0 * hx) / a,
        h: 2.0 * hy,
    }
}

/// Applies `preset` (oriented by `portrait`) relative to the full original image bounds.
///
/// `AspectPreset::Free` preserves `crop` as-is (simply unlocking aspect constraints), clamped
/// to rotated bounds. Fixed presets compute the largest centered rectangle of `target_ratio`
/// that fits inside the full rotated & straightened original image.
pub fn apply_aspect_preset(
    crop: CropRect,
    preset: AspectPreset,
    portrait: bool,
    img_aspect: f32,
    angle_deg: f32,
) -> CropRect {
    let a = img_aspect.max(1e-6);
    let Some(target_ratio) = preset.target_ratio(a, portrait) else {
        return clamp_crop_to_rotated_bounds(crop, a, angle_deg);
    };

    let theta = angle_deg.to_radians();
    let cos_t = theta.cos().abs();
    let sin_t = theta.sin().abs();
    let half_a = 0.5 * a;

    let max_hy_x = half_a / (target_ratio * cos_t + sin_t).max(1e-6);
    let max_hy_y = 0.5 / (target_ratio * sin_t + cos_t).max(1e-6);
    let hy = max_hy_x.min(max_hy_y).max(0.5 * MIN_CROP_EXTENT);
    let hx = hy * target_ratio;

    let fitted = CropRect {
        cx: 0.5,
        cy: 0.5,
        w: ((2.0 * hx) / a).clamp(MIN_CROP_EXTENT, 1.0),
        h: (2.0 * hy).clamp(MIN_CROP_EXTENT, 1.0),
    };
    clamp_crop_to_rotated_bounds(fitted, a, angle_deg)
}

/// Rotates `edit` by `delta_steps` (mod 4) clockwise 90° steps and clamps/re-applies `crop`
/// against the new rotated dimensions and active `AspectPreset`.
pub fn apply_rotate_90_step(edit: &mut EditParams, delta_steps: u8, upright_dims: (u32, u32)) {
    edit.rotate_90 = (edit.rotate_90 + delta_steps) % 4;
    let rot_aspect = rotated_aspect(upright_dims, edit.rotate_90);
    edit.crop = apply_aspect_preset(
        edit.crop,
        edit.aspect,
        edit.aspect_portrait,
        rot_aspect,
        edit.straighten_deg,
    );
}

/// Converts an IEC 61966-2-1 sRGB component in `[0, 1]` to linear light.
pub fn srgb_to_linear(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Converts a linear light component in `[0, 1]` to IEC 61966-2-1 sRGB.
pub fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

/// Applies EV exposure adjustment in linear sRGB space and returns clamped sRGB `[0, 1]`.
pub fn apply_exposure_srgb(rgb: [f32; 3], exposure_ev: f32) -> [f32; 3] {
    let gain = 2.0_f32.powf(exposure_ev);
    [
        linear_to_srgb((srgb_to_linear(rgb[0]) * gain).clamp(0.0, 1.0)),
        linear_to_srgb((srgb_to_linear(rgb[1]) * gain).clamp(0.0, 1.0)),
        linear_to_srgb((srgb_to_linear(rgb[2]) * gain).clamp(0.0, 1.0)),
    ]
}

/// Applies input black/white point levels remapping in sRGB `[0, 1]`.
pub fn apply_srgb_levels(rgb: [f32; 3], black_point: f32, white_point: f32) -> [f32; 3] {
    let bp = if black_point.is_finite() {
        black_point.clamp(0.0, 1.0 - MIN_LEVELS_GAP)
    } else {
        0.0
    };
    let wp = if white_point.is_finite() {
        white_point.clamp(bp + MIN_LEVELS_GAP, 1.0)
    } else {
        1.0
    };
    if bp <= 1e-5 && (1.0 - wp) <= 1e-5 {
        return [
            rgb[0].clamp(0.0, 1.0),
            rgb[1].clamp(0.0, 1.0),
            rgb[2].clamp(0.0, 1.0),
        ];
    }
    let span = (wp - bp).max(MIN_LEVELS_GAP);
    [
        ((rgb[0] - bp) / span).clamp(0.0, 1.0),
        ((rgb[1] - bp) / span).clamp(0.0, 1.0),
        ((rgb[2] - bp) / span).clamp(0.0, 1.0),
    ]
}

/// Applies linear-sRGB exposure compensation followed by sRGB input levels.
pub fn apply_tone_srgb(
    rgb: [f32; 3],
    exposure_ev: f32,
    black_point: f32,
    white_point: f32,
) -> [f32; 3] {
    let exposed = if exposure_ev.is_finite() && exposure_ev.abs() >= 1e-5 {
        apply_exposure_srgb(rgb, exposure_ev)
    } else {
        [
            rgb[0].clamp(0.0, 1.0),
            rgb[1].clamp(0.0, 1.0),
            rgb[2].clamp(0.0, 1.0),
        ]
    };
    apply_srgb_levels(exposed, black_point, white_point)
}

/// Returns upright `(width, height)` after applying EXIF Orientation tag (1..=8).
pub fn apply_exif_orientation_dims(w: u32, h: u32, exif_orientation: u16) -> (u32, u32) {
    match exif_orientation {
        5..=8 => (h, w),
        _ => (w, h),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portrait_exif_orientation_and_90_rotate_compose_dimensions() {
        // Review Focus #1: EXIF Orientation 6 (90° CW) turns 6000x4000 sensor into 4000x6000 upright
        assert_eq!(apply_exif_orientation_dims(6000, 4000, 6), (4000, 6000));
        let edit = EditParams {
            rotate_90: 1,
            ..Default::default()
        };
        let tf = NormalizedTransform::from_edit(4000, 6000, &edit);
        assert_eq!(tf.output_size(4000, 6000), (6000, 4000));
    }

    #[test]
    fn linear_srgb_exposure_doubles_linear_light_at_plus_one_ev() {
        let mid = 0.5_f32;
        let out = apply_exposure_srgb([mid, mid, mid], 1.0);
        let expected = linear_to_srgb((srgb_to_linear(mid) * 2.0).min(1.0));
        assert!((out[0] - expected).abs() < 1e-5);
    }

    #[test]
    fn mark_and_folder_slot_round_trip() {
        let pairs = [
            (Mark::Unmarked, FolderSlot::Root, None),
            (Mark::Keep, FolderSlot::Selected, Some("selected")),
            (Mark::Reject, FolderSlot::Rejected, Some("rejected")),
            (Mark::Trash, FolderSlot::Trash, Some("trash")),
        ];
        for (mark, slot, subdir) in pairs {
            assert_eq!(mark.target_folder(), slot);
            assert_eq!(slot.subdir_name(), subdir);
            assert_eq!(slot.default_mark(), mark);
        }
    }

    #[test]
    fn edit_params_identity_and_reset() {
        let mut edit = EditParams::default();
        assert!(edit.is_identity());

        edit.rotate_90 = 4;
        assert!(edit.is_identity());

        edit.rotate_90 = 1;
        assert!(!edit.is_identity());
        edit.reset();
        assert!(edit.is_identity());

        edit.straighten_deg = 0.5;
        assert!(!edit.is_identity());
        edit.reset();
        assert!(edit.is_identity());

        edit.crop.w = 0.8;
        assert!(!edit.is_identity());
        edit.reset();
        assert!(edit.is_identity());

        edit.exposure_ev = -0.3;
        assert!(!edit.is_identity());
        edit.reset();
        assert_eq!(edit, EditParams::default());
    }

    #[test]
    fn partial_manifest_deserialization_uses_safe_defaults() {
        let empty_crop: CropRect = serde_json::from_str("{}").unwrap();
        assert_eq!(empty_crop, CropRect::full());

        let partial_crop: CropRect = serde_json::from_str(r#"{"cx": 0.4}"#).unwrap();
        assert_eq!(
            partial_crop,
            CropRect {
                cx: 0.4,
                cy: 0.5,
                w: 1.0,
                h: 1.0,
            }
        );

        let empty_edit: EditParams = serde_json::from_str("{}").unwrap();
        assert_eq!(empty_edit, EditParams::default());

        let partial_edit: EditParams = serde_json::from_str(r#"{"exposure_ev": 0.75}"#).unwrap();
        assert_eq!(partial_edit.crop, CropRect::full());
        assert_eq!(partial_edit.exposure_ev, 0.75);
        assert_eq!(partial_edit.rotate_90, 0);
    }

    #[test]
    fn exif_summary_camera_display_avoids_duplicate_make() {
        let fuji = ExifSummary {
            make: Some("FUJIFILM".into()),
            model: Some("X-T5".into()),
            ..Default::default()
        };
        assert_eq!(fuji.camera_display().as_deref(), Some("FUJIFILM X-T5"));

        let canon = ExifSummary {
            make: Some("Canon".into()),
            model: Some("Canon EOS R5".into()),
            ..Default::default()
        };
        assert_eq!(canon.camera_display().as_deref(), Some("Canon EOS R5"));

        let model_only = ExifSummary {
            make: Some("  ".into()),
            model: Some("Leica Q3".into()),
            ..Default::default()
        };
        assert_eq!(model_only.camera_display().as_deref(), Some("Leica Q3"));

        let make_only = ExifSummary {
            make: Some("Sony".into()),
            model: None,
            ..Default::default()
        };
        assert_eq!(make_only.camera_display().as_deref(), Some("Sony"));

        assert_eq!(ExifSummary::default().camera_display(), None);
    }

    #[test]
    fn rotate_90_all_four_orientations_map_corners_accurately() {
        let assert_uv = |actual: [f32; 2], expected: [f32; 2]| {
            assert!(
                (actual[0] - expected[0]).abs() < 1e-5 && (actual[1] - expected[1]).abs() < 1e-5,
                "expected {expected:?}, got {actual:?}"
            );
        };

        // 0°
        let tf0 = NormalizedTransform::from_edit(400, 200, &EditParams::default());
        assert_eq!(tf0.output_size(400, 200), (400, 200));
        assert_uv(tf0.output_uv_to_source_uv(0.0, 0.0), [0.0, 0.0]);
        assert_uv(tf0.output_uv_to_source_uv(1.0, 0.0), [1.0, 0.0]);

        // 90° CW: top-left of output comes from bottom-left (0, 1) of source;
        // top-right of output comes from top-left (0, 0) of source.
        let tf1 = NormalizedTransform::from_edit(
            400,
            200,
            &EditParams {
                rotate_90: 1,
                ..Default::default()
            },
        );
        assert_eq!(tf1.output_size(400, 200), (200, 400));
        assert_uv(tf1.output_uv_to_source_uv(0.0, 0.0), [0.0, 1.0]);
        assert_uv(tf1.output_uv_to_source_uv(1.0, 0.0), [0.0, 0.0]);
        assert_uv(tf1.output_uv_to_source_uv(1.0, 1.0), [1.0, 0.0]);
        assert_uv(tf1.output_uv_to_source_uv(0.0, 1.0), [1.0, 1.0]);

        // 180°
        let tf2 = NormalizedTransform::from_edit(
            400,
            200,
            &EditParams {
                rotate_90: 2,
                ..Default::default()
            },
        );
        assert_eq!(tf2.output_size(400, 200), (400, 200));
        assert_uv(tf2.output_uv_to_source_uv(0.0, 0.0), [1.0, 1.0]);
        assert_uv(tf2.output_uv_to_source_uv(1.0, 0.0), [0.0, 1.0]);

        // 270° CW (90° CCW): top-left of output comes from top-right (1, 0) of source.
        let tf3 = NormalizedTransform::from_edit(
            400,
            200,
            &EditParams {
                rotate_90: 3,
                ..Default::default()
            },
        );
        assert_eq!(tf3.output_size(400, 200), (200, 400));
        assert_uv(tf3.output_uv_to_source_uv(0.0, 0.0), [1.0, 0.0]);
        assert_uv(tf3.output_uv_to_source_uv(1.0, 0.0), [1.0, 1.0]);
    }

    #[test]
    fn clamp_crop_to_rotated_bounds_handles_offcenter_and_negative_angle() {
        let img_aspect = 3.0 / 2.0;
        let angle = -12.5;
        let offcenter = CropRect {
            cx: 0.95,
            cy: 0.92,
            w: 0.45,
            h: 0.45,
        };
        let clamped = clamp_crop_to_rotated_bounds(offcenter, img_aspect, angle);
        let edit = EditParams {
            straighten_deg: angle,
            crop: clamped,
            ..Default::default()
        };
        let tf = NormalizedTransform::from_edit(3000, 2000, &edit);
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let [su, sv] = tf.output_uv_to_source_uv(u, v);
            assert!((-1e-4..=1.0 + 1e-4).contains(&su), "su out of bounds: {su}");
            assert!((-1e-4..=1.0 + 1e-4).contains(&sv), "sv out of bounds: {sv}");
        }
    }

    #[test]
    fn apply_aspect_preset_handles_square_widescreen_and_portrait_original() {
        // 1:1 on 3:2 image
        let sq = apply_aspect_preset(CropRect::full(), AspectPreset::Ratio1x1, false, 1.5, 0.0);
        assert!(((sq.w * 1.5) / sq.h - 1.0).abs() < 1e-5);
        assert!((sq.h - 1.0).abs() < 1e-5);

        // 16:9 landscape vs portrait on 3:2
        let wide = apply_aspect_preset(CropRect::full(), AspectPreset::Ratio16x9, false, 1.5, 0.0);
        assert!(((wide.w * 1.5) / wide.h - 16.0 / 9.0).abs() < 1e-5);
        let tall = apply_aspect_preset(CropRect::full(), AspectPreset::Ratio16x9, true, 1.5, 0.0);
        assert!(((tall.w * 1.5) / tall.h - 9.0 / 16.0).abs() < 1e-5);

        // Original on portrait 2:3 image keeps 2:3 when portrait=false, flips to 3:2 when portrait=true
        let orig_p = apply_aspect_preset(
            CropRect::full(),
            AspectPreset::Original,
            false,
            2.0 / 3.0,
            0.0,
        );
        assert!(((orig_p.w * (2.0 / 3.0)) / orig_p.h - 2.0 / 3.0).abs() < 1e-5);
        let orig_flipped = apply_aspect_preset(
            CropRect::full(),
            AspectPreset::Original,
            true,
            2.0 / 3.0,
            0.0,
        );
        assert!(((orig_flipped.w * (2.0 / 3.0)) / orig_flipped.h - 3.0 / 2.0).abs() < 1e-5);
    }

    #[test]
    fn srgb_transfer_roundtrip_and_zero_ev_identity() {
        for x in [0.0_f32, 0.01, 0.04045, 0.1, 0.5, 0.9, 1.0] {
            let rt = linear_to_srgb(srgb_to_linear(x));
            assert!((rt - x).abs() < 1e-5, "roundtrip mismatch for {x}: {rt}");
        }
        let id = apply_exposure_srgb([0.2, 0.5, 0.8], 0.0);
        assert!((id[0] - 0.2).abs() < 1e-5);
        assert!((id[1] - 0.5).abs() < 1e-5);
        assert!((id[2] - 0.8).abs() < 1e-5);

        let clipped = apply_exposure_srgb([0.9, 0.9, 0.9], 2.0);
        assert!((clipped[0] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn exif_orientation_dims_covers_all_1_to_8() {
        for o in [1, 2, 3, 4] {
            assert_eq!(apply_exif_orientation_dims(6000, 4000, o), (6000, 4000));
        }
        for o in [5, 6, 7, 8] {
            assert_eq!(apply_exif_orientation_dims(6000, 4000, o), (4000, 6000));
        }
        assert_eq!(apply_exif_orientation_dims(6000, 4000, 0), (6000, 4000));
    }

    #[test]
    fn edit_params_default_levels_and_legacy_deserialization() {
        let def = EditParams::default();
        assert_eq!(def.black_point, 0.0);
        assert_eq!(def.white_point, 1.0);
        assert!(def.is_identity());
        assert!(!def.has_levels_edit());

        let legacy: EditParams = serde_json::from_str(r#"{"exposure_ev": 0.5}"#).unwrap();
        assert_eq!(legacy.black_point, 0.0);
        assert_eq!(legacy.white_point, 1.0);
        assert!(!legacy.has_levels_edit());
    }

    #[test]
    fn levels_u8_clamping_enforces_minimum_gap() {
        let mut edit = EditParams::default();
        edit.set_black_level_u8(200);
        assert_eq!(edit.black_level_u8(), 200);

        // White point cannot drop to or below black_point
        edit.set_white_level_u8(150);
        assert_eq!(edit.white_level_u8(), 201);

        // Black point cannot rise to or above white_point
        edit.set_white_level_u8(220);
        edit.set_black_level_u8(250);
        assert_eq!(edit.black_level_u8(), 219);

        // clamp_levels handles non-finite and inverted inputs
        edit.black_point = f32::NAN;
        edit.white_point = 0.2;
        edit.clamp_levels();
        assert_eq!(edit.black_point, 0.0);
        assert!((edit.white_point - 0.2).abs() < 1e-6);

        edit.reset_levels();
        assert!(!edit.has_levels_edit());
        assert!(edit.is_identity());
    }

    #[test]
    fn apply_srgb_levels_and_tone_srgb_remap_and_clamp() {
        let id = apply_srgb_levels([0.1, 0.5, 0.9], 0.0, 1.0);
        assert!((id[0] - 0.1).abs() < 1e-6);
        assert!((id[1] - 0.5).abs() < 1e-6);
        assert!((id[2] - 0.9).abs() < 1e-6);

        // Black = 0.2, White = 0.8 -> 0.2 maps to 0.0, 0.5 maps to 0.5, 0.8 maps to 1.0
        let leveled = apply_srgb_levels([0.1, 0.5, 0.9], 0.2, 0.8);
        assert!((leveled[0] - 0.0).abs() < 1e-6);
        assert!((leveled[1] - 0.5).abs() < 1e-6);
        assert!((leveled[2] - 1.0).abs() < 1e-6);

        let toned = apply_tone_srgb([0.5, 0.5, 0.5], 0.0, 0.2, 0.8);
        assert!((toned[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn edit_params_format_summary_lists_non_default_edits() {
        let mut edit = EditParams::default();
        assert_eq!(edit.format_summary(), "");

        edit.exposure_ev = 0.4;
        edit.set_black_level_u8(8);
        edit.set_white_level_u8(246);
        edit.rotate_90 = 1;
        edit.straighten_deg = 1.2;
        edit.aspect = AspectPreset::Ratio4x5;
        edit.crop = CropRect {
            cx: 0.5,
            cy: 0.5,
            w: 0.8,
            h: 1.0,
        };
        assert_eq!(
            edit.format_summary(),
            "+0.40 EV · B 8 / W 246 · 90° · +1.2° · 4:5"
        );

        let mut black_only = EditParams::default();
        black_only.set_black_level_u8(12);
        assert_eq!(black_only.format_summary(), "B 12");

        let mut white_only = EditParams::default();
        white_only.set_white_level_u8(240);
        assert_eq!(white_only.format_summary(), "W 240");
    }

    #[test]
    fn switching_aspect_presets_always_fits_original_image_and_free_unlocks() {
        let img_aspect = 1.5; // 3:2
        let orig = apply_aspect_preset(
            CropRect::full(),
            AspectPreset::Original,
            false,
            img_aspect,
            0.0,
        );
        assert!((orig.w - 1.0).abs() < 1e-5 && (orig.h - 1.0).abs() < 1e-5);

        let r4x5 = apply_aspect_preset(orig, AspectPreset::Ratio4x5, true, img_aspect, 0.0);
        assert!((r4x5.h - 1.0).abs() < 1e-5);
        assert!(((r4x5.w * img_aspect) / r4x5.h - 0.8).abs() < 1e-5);

        // 4:3 landscape & portrait fit full original image height/width respectively
        let r4x3_land = apply_aspect_preset(r4x5, AspectPreset::Ratio4x3, false, img_aspect, 0.0);
        assert!((r4x3_land.h - 1.0).abs() < 1e-5);
        assert!(((r4x3_land.w * img_aspect) / r4x3_land.h - 4.0 / 3.0).abs() < 1e-5);
        let r4x3_port =
            apply_aspect_preset(r4x3_land, AspectPreset::Ratio4x3, true, img_aspect, 0.0);
        assert!((r4x3_port.h - 1.0).abs() < 1e-5);
        assert!(((r4x3_port.w * img_aspect) / r4x3_port.h - 3.0 / 4.0).abs() < 1e-5);

        // Switching to 16:9 fills full width of original image (never shrinks from 4:5!)
        let r16x9 = apply_aspect_preset(r4x3_port, AspectPreset::Ratio16x9, false, img_aspect, 0.0);
        assert!((r16x9.w - 1.0).abs() < 1e-5);
        assert!(((r16x9.w * img_aspect) / r16x9.h - 16.0 / 9.0).abs() < 1e-5);

        // Cycling back to Original restores full 1.0 x 1.0 frame
        let back_orig = apply_aspect_preset(r16x9, AspectPreset::Original, false, img_aspect, 0.0);
        assert!((back_orig.w - 1.0).abs() < 1e-5 && (back_orig.h - 1.0).abs() < 1e-5);

        // Free simply unlocks the current crop box without resizing it
        let custom = CropRect {
            cx: 0.4,
            cy: 0.6,
            w: 0.5,
            h: 0.5,
        };
        assert_eq!(
            apply_aspect_preset(custom, AspectPreset::Free, false, img_aspect, 0.0),
            custom
        );
    }

    #[test]
    fn aspect_next_cycles_all_presets_and_rotated_aspect_guards_zero_dims() {
        // CR-0002 INV-4 / EDGE-10
        let mut p = AspectPreset::Free;
        let mut visited = Vec::new();
        for _ in 0..7 {
            p = p.next();
            visited.push(p);
        }
        assert_eq!(
            visited,
            vec![
                AspectPreset::Original,
                AspectPreset::Ratio4x5,
                AspectPreset::Ratio1x1,
                AspectPreset::Ratio4x3,
                AspectPreset::Ratio3x2,
                AspectPreset::Ratio16x9,
                AspectPreset::Free,
            ]
        );

        assert_eq!(rotated_dims(3000, 2000, 1), (2000, 3000));
        for rot in 0..4 {
            for dims in [(0, 200), (200, 0), (0, 0)] {
                let a = rotated_aspect(dims, rot);
                assert!(a.is_finite() && a > 0.0);
            }
        }
    }

    #[test]
    fn apply_rotate_90_step_updates_crop_for_new_orientation_and_bounds() {
        let dims = (3000, 2000);
        let mut edit = EditParams {
            straighten_deg: 6.0,
            aspect: AspectPreset::Ratio16x9,
            crop: apply_aspect_preset(CropRect::full(), AspectPreset::Ratio16x9, false, 1.5, 6.0),
            ..Default::default()
        };
        apply_rotate_90_step(&mut edit, 1, dims);
        assert_eq!(edit.rotate_90, 1);
        let ratio = (edit.crop.w * (2000.0 / 3000.0)) / edit.crop.h;
        assert!((ratio - 16.0 / 9.0).abs() < 1e-4, "got {ratio}");

        let tf = NormalizedTransform::from_edit(dims.0, dims.1, &edit);
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let [su, sv] = tf.output_uv_to_source_uv(u, v);
            assert!((-1e-4..=1.0 + 1e-4).contains(&su));
            assert!((-1e-4..=1.0 + 1e-4).contains(&sv));
        }
    }
}
