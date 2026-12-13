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
            AspectPreset::Ratio3x2 => Some(if portrait { 2.0 / 3.0 } else { 3.0 / 2.0 }),
            AspectPreset::Ratio16x9 => Some(if portrait { 9.0 / 16.0 } else { 16.0 / 9.0 }),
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

/// Non-destructive per-photo edit state persisted in `.iv-manifest.json`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EditParams {
    pub rotate_90: u8,
    pub straighten_deg: f32,
    pub crop: CropRect,
    pub aspect: AspectPreset,
    pub aspect_portrait: bool,
    pub exposure_ev: f32,
}

impl EditParams {
    /// Returns `true` when this edit produces no visual change relative to the upright source.
    pub fn is_identity(&self) -> bool {
        self.rotate_90.is_multiple_of(4)
            && self.straighten_deg.abs() < 1e-5
            && (self.crop.cx - 0.5).abs() < 1e-5
            && (self.crop.cy - 0.5).abs() < 1e-5
            && (self.crop.w - 1.0).abs() < 1e-5
            && (self.crop.h - 1.0).abs() < 1e-5
            && self.exposure_ev.abs() < 1e-5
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

fn rotated_dims(w: u32, h: u32, rotate_90: u8) -> (u32, u32) {
    if rotate_90 % 2 == 1 { (h, w) } else { (w, h) }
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

/// Computes the largest centered crop preserving `img_aspect` inscribed inside the tilted image.
pub fn inscribed_crop_for_angle(img_aspect: f32, angle_deg: f32) -> CropRect {
    let a = img_aspect.max(1e-6);
    let theta = angle_deg.to_radians();
    let c = theta.cos().abs();
    let s = theta.sin().abs();

    let scale_x = 1.0 / (c + (1.0 / a) * s);
    let scale_y = 1.0 / (a * s + c);
    let scale = scale_x.min(scale_y).clamp(MIN_CROP_EXTENT, 1.0);

    CropRect {
        cx: 0.5,
        cy: 0.5,
        w: scale,
        h: scale,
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

/// Applies `preset` (oriented by `portrait`) to `crop` and clamps directly to rotated bounds.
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

    // Preserve current crop area in aspect-corrected coordinates so switching presets
    // does not progressively shrink the crop, then let rotated-bounds clamping enforce limits.
    let hx0 = 0.5 * crop.w.max(MIN_CROP_EXTENT) * a;
    let hy0 = 0.5 * crop.h.max(MIN_CROP_EXTENT);
    let area = (hx0 * hy0).max(MIN_CROP_EXTENT * MIN_CROP_EXTENT);

    let hy = (area / target_ratio).sqrt();
    let hx = hy * target_ratio;

    let reshaped = CropRect {
        cx: crop.cx,
        cy: crop.cy,
        w: (2.0 * hx) / a,
        h: 2.0 * hy,
    };
    clamp_crop_to_rotated_bounds(reshaped, a, angle_deg)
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
    fn inscribed_crop_at_15_degrees_keeps_all_corners_inside_unit_square() {
        let img_aspect = 3.0 / 2.0;
        let crop = inscribed_crop_for_angle(img_aspect, 15.0);
        let edit = EditParams {
            straighten_deg: 15.0,
            crop,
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
    fn custom_4x5_crop_on_tilted_3x2_uses_rotated_bounds_without_double_clipping() {
        let img_aspect = 3.0 / 2.0;
        let angle = 5.0;
        let inscribed = inscribed_crop_for_angle(img_aspect, angle);
        let custom = apply_aspect_preset(
            CropRect::full(),
            AspectPreset::Ratio4x5,
            true,
            img_aspect,
            angle,
        );
        // 4:5 portrait crop on 3:2 landscape has taller usable height than cropping inside the inscribed 3:2 box
        assert!(custom.h > inscribed.h * 0.99);
        let edit = EditParams {
            straighten_deg: angle,
            crop: custom,
            ..Default::default()
        };
        let tf = NormalizedTransform::from_edit(3000, 2000, &edit);
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let [su, sv] = tf.output_uv_to_source_uv(u, v);
            assert!((-1e-4..=1.0 + 1e-4).contains(&su));
            assert!((-1e-4..=1.0 + 1e-4).contains(&sv));
        }
    }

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
}
