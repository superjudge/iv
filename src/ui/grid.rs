use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use egui::{Align2, Color32, CornerRadius, Rect, Sense, Stroke, TextureHandle, pos2, vec2};

use super::theme::{
    AMBER_ACCENT, CANVAS_BG, ERROR_RED, FOCUS_BLUE, SLATE_MUTED, TEXT_LIGHT_200, TEXT_PLACEHOLDER,
    mark_dot_color,
};
use crate::decode::DecodedImage;
use crate::decode::cache::DecodeCache;
use crate::model::{EditParams, rotated_dims};
use crate::shoot::{PhotoItem, variant_group_badge};

const TARGET_CELL_WIDTH: f32 = 220.0;
const CELL_SPACING: f32 = 12.0;
pub(crate) const THUMB_REQUEST_EDGE: u32 = 320;
const CELL_FOOTER_HEIGHT: f32 = 26.0;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct GridThumbKey {
    path: PathBuf,
    rotate_90: u8,
    straighten_bits: u32,
    crop_bits: [u32; 4],
    exposure_bits: u32,
    black_bits: u32,
    white_bits: u32,
}

impl GridThumbKey {
    fn new(path: PathBuf, edit: &EditParams) -> Self {
        Self {
            path,
            rotate_90: edit.rotate_90 % 4,
            straighten_bits: edit.straighten_deg.to_bits(),
            crop_bits: [
                edit.crop.cx.to_bits(),
                edit.crop.cy.to_bits(),
                edit.crop.w.to_bits(),
                edit.crop.h.to_bits(),
            ],
            exposure_bits: edit.exposure_ev.to_bits(),
            black_bits: edit.black_point.to_bits(),
            white_bits: edit.white_point.to_bits(),
        }
    }
}

/// Renders a decoded grid thumbnail with `edit` applied (fast path when `edit` is identity).
pub(crate) fn render_grid_thumbnail(thumb: &DecodedImage, edit: &EditParams) -> egui::ColorImage {
    if edit.is_identity() {
        decoded_to_color_image(thumb, 0)
    } else {
        let rendered = crate::export::render_to_rgba(thumb, edit, THUMB_REQUEST_EDGE);
        decoded_to_color_image(&rendered, 0)
    }
}

/// Cached egui texture handles for grid thumbnails.
#[derive(Default)]
pub struct GridState {
    textures: HashMap<GridThumbKey, TextureHandle>,
}

impl GridState {
    /// Clears cached GPU thumbnail textures (e.g. on shoot switch, reload, or post-execute move).
    pub fn clear(&mut self) {
        self.textures.clear();
    }
}

/// Output from rendering the responsive thumbnail grid.
#[derive(Debug, Clone, Default)]
pub struct GridRenderOutput {
    pub cols: usize,
    pub clicked_photo_idx: Option<usize>,
    pub open_single: bool,
    pub pending_thumbnails: usize,
    pub missing_mtp_indices: Vec<usize>,
}

/// Computes responsive column count for `available_width`.
pub fn grid_column_count(available_width: f32) -> usize {
    if !available_width.is_finite() || available_width <= 0.0 {
        return 1;
    }
    ((available_width + CELL_SPACING) / (TARGET_CELL_WIDTH + CELL_SPACING))
        .floor()
        .max(1.0) as usize
}

/// Rotates a decoded RGBA thumbnail by `rotate_90` (`0..4`) clockwise 90° steps for grid display.
pub fn decoded_to_color_image(img: &DecodedImage, rotate_90: u8) -> egui::ColorImage {
    let w = img.width as usize;
    let h = img.height as usize;
    let expected = w * h * 4;
    if w == 0 || h == 0 || img.rgba.len() < expected {
        return egui::ColorImage::filled([1, 1], Color32::DARK_GRAY);
    }
    let rot = rotate_90 % 4;
    if rot == 0 {
        return egui::ColorImage::from_rgba_unmultiplied([w, h], &img.rgba[..expected]);
    }

    let (ow_u32, oh_u32) = rotated_dims(img.width, img.height, rot);
    let (ow, oh) = (ow_u32 as usize, oh_u32 as usize);
    let mut rotated = vec![0u8; expected];
    let src = &img.rgba[..expected];
    for oy in 0..oh {
        for ox in 0..ow {
            let (sx, sy) = match rot {
                1 => (oy, h - 1 - ox),
                2 => (w - 1 - ox, h - 1 - oy),
                _ => (w - 1 - oy, ox),
            };
            let si = (sy * w + sx) * 4;
            let di = (oy * ow + ox) * 4;
            rotated[di..di + 4].copy_from_slice(&src[si..si + 4]);
        }
    }
    egui::ColorImage::from_rgba_unmultiplied([ow, oh], &rotated)
}

/// Renders the responsive thumbnail grid for `filtered_indices` inside `photos`.
pub fn show_grid_view(
    ui: &mut egui::Ui,
    state: &mut GridState,
    decode_cache: &DecodeCache,
    photos: &[PhotoItem],
    filtered_indices: &[usize],
    active_photo_idx: Option<usize>,
    scroll_to_active: bool,
) -> GridRenderOutput {
    show_grid_view_with_selection(
        ui,
        state,
        decode_cache,
        photos,
        filtered_indices,
        active_photo_idx,
        scroll_to_active,
        None,
        None,
        None,
    )
}

/// Renders the responsive thumbnail grid with optional batch-selection highlighting and MTP
/// thumbnail overrides/deferrals (used by **Ingest**).
#[allow(clippy::too_many_arguments)]
pub fn show_grid_view_with_selection(
    ui: &mut egui::Ui,
    state: &mut GridState,
    decode_cache: &DecodeCache,
    photos: &[PhotoItem],
    filtered_indices: &[usize],
    active_photo_idx: Option<usize>,
    scroll_to_active: bool,
    selected_keys: Option<&HashSet<String>>,
    thumb_overrides: Option<&HashMap<String, PathBuf>>,
    defer_unready_keys: Option<&HashSet<String>>,
) -> GridRenderOutput {
    let available = ui.available_rect_before_wrap();
    ui.painter().rect_filled(available, 0.0, CANVAS_BG);

    let pad = 14.0;
    let inner_w = (available.width() - pad * 2.0).max(120.0);
    let cols = grid_column_count(inner_w);
    let cell_w = ((inner_w - CELL_SPACING * (cols as f32 - 1.0)) / cols as f32).max(110.0);
    let thumb_h = (cell_w * 0.72).round();
    let cell_h = thumb_h + CELL_FOOTER_HEIGHT;

    let mut out = GridRenderOutput {
        cols,
        ..Default::default()
    };

    if filtered_indices.is_empty() {
        ui.painter().text(
            available.center(),
            Align2::CENTER_CENTER,
            "No photos match the current filter",
            egui::FontId::proportional(15.0),
            TEXT_PLACEHOLDER,
        );
        return out;
    }

    let total_rows = filtered_indices.len().div_ceil(cols);
    let active_filtered_pos =
        active_photo_idx.and_then(|idx| filtered_indices.iter().position(|&p| p == idx));

    let frame_margin = egui::Margin::same(pad as i8);
    egui::Frame::NONE.inner_margin(frame_margin).show(ui, |ui| {
        ui.spacing_mut().item_spacing = vec2(CELL_SPACING, CELL_SPACING);

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show_rows(ui, cell_h, total_rows, |ui, row_range| {
                if scroll_to_active && let Some(pos) = active_filtered_pos {
                    let target_row = pos / cols;
                    let row_step = cell_h + CELL_SPACING;
                    let origin = ui.min_rect().min;
                    let target_rect = Rect::from_min_size(
                        pos2(origin.x, origin.y + target_row as f32 * row_step),
                        vec2(cell_w, cell_h),
                    );
                    ui.scroll_to_rect(target_rect, None);
                }

                for row in row_range {
                    ui.horizontal(|ui| {
                        for col in 0..cols {
                            let fpos = row * cols + col;
                            if fpos >= filtered_indices.len() {
                                break;
                            }
                            let photo_idx = filtered_indices[fpos];
                            let Some(photo) = photos.get(photo_idx) else {
                                continue;
                            };
                            let is_active = active_photo_idx == Some(photo_idx);
                            let is_selected =
                                selected_keys.is_some_and(|set| set.contains(&photo.key));

                            let (cell_rect, resp) =
                                ui.allocate_exact_size(vec2(cell_w, cell_h), Sense::click());

                            if resp.clicked() {
                                out.clicked_photo_idx = Some(photo_idx);
                            }
                            if resp.double_clicked() {
                                out.clicked_photo_idx = Some(photo_idx);
                                out.open_single = true;
                            }

                            let bg = if is_selected {
                                Color32::from_rgb(26, 48, 56)
                            } else if is_active {
                                Color32::from_rgb(30, 41, 59)
                            } else if resp.hovered() {
                                Color32::from_rgb(28, 32, 40)
                            } else {
                                Color32::from_rgb(22, 25, 31)
                            };
                            let border = if is_active {
                                Stroke::new(2.5, FOCUS_BLUE)
                            } else if is_selected {
                                Stroke::new(2.0, Color32::from_rgb(56, 189, 248))
                            } else if let Some(dot) = mark_dot_color(photo.mark) {
                                Stroke::new(1.5, dot.linear_multiply(0.7))
                            } else {
                                Stroke::new(1.0, Color32::from_rgb(45, 50, 60))
                            };

                            ui.painter().rect(
                                cell_rect,
                                CornerRadius::same(6),
                                bg,
                                border,
                                egui::StrokeKind::Inside,
                            );

                            let thumb_box = Rect::from_min_size(
                                cell_rect.min + vec2(4.0, 4.0),
                                vec2(cell_w - 8.0, thumb_h - 6.0),
                            );

                            let resolved_path = thumb_overrides
                                .and_then(|map| map.get(&photo.key).map(|p| p.as_path()))
                                .or_else(|| photo.display_path());
                            let deferred = thumb_overrides
                                .is_some_and(|map| !map.contains_key(&photo.key))
                                && defer_unready_keys.is_some_and(|set| !set.contains(&photo.key));
                            if deferred {
                                out.missing_mtp_indices.push(photo_idx);
                                out.pending_thumbnails += 1;
                                ui.painter().rect_filled(
                                    thumb_box,
                                    CornerRadius::same(4),
                                    Color32::from_rgb(30, 34, 42),
                                );
                                ui.painter().text(
                                    thumb_box.center(),
                                    Align2::CENTER_CENTER,
                                    "…",
                                    egui::FontId::proportional(14.0),
                                    Color32::from_gray(120),
                                );
                            } else if let Some(path) = resolved_path {
                                let tex_key = GridThumbKey::new(path.to_path_buf(), &photo.edit);
                                let mut thumb_failed = false;
                                if !state.textures.contains_key(&tex_key) {
                                    if let Some(thumb) = decode_cache.get_thumbnail(path) {
                                        let color_img = render_grid_thumbnail(&thumb, &photo.edit);
                                        let tex = ui.ctx().load_texture(
                                            format!("thumb:{}:{}", path.display(), photo.key),
                                            color_img,
                                            egui::TextureOptions::LINEAR,
                                        );
                                        state.textures.insert(tex_key.clone(), tex);
                                    } else if decode_cache.is_thumb_failed(path, THUMB_REQUEST_EDGE)
                                    {
                                        thumb_failed = true;
                                    } else {
                                        decode_cache.request_thumbnail(
                                            path.to_path_buf(),
                                            THUMB_REQUEST_EDGE,
                                        );
                                        out.pending_thumbnails += 1;
                                    }
                                }

                                if let Some(tex) = state.textures.get(&tex_key) {
                                    let [tw, th] = tex.size();
                                    let aspect = (tw.max(1) as f32) / (th.max(1) as f32);
                                    let box_aspect =
                                        thumb_box.width() / thumb_box.height().max(1.0);
                                    let draw_size = if aspect >= box_aspect {
                                        vec2(thumb_box.width(), thumb_box.width() / aspect)
                                    } else {
                                        vec2(thumb_box.height() * aspect, thumb_box.height())
                                    };
                                    let draw_rect =
                                        Rect::from_center_size(thumb_box.center(), draw_size);
                                    ui.painter().image(
                                        tex.id(),
                                        draw_rect,
                                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    ui.painter().rect_filled(
                                        thumb_box,
                                        CornerRadius::same(4),
                                        Color32::from_rgb(30, 34, 42),
                                    );
                                    let (label, font_size, color) = if thumb_failed {
                                        ("Preview unavailable", 12.0, ERROR_RED)
                                    } else {
                                        ("…", 14.0, Color32::from_gray(120))
                                    };
                                    ui.painter().text(
                                        thumb_box.center(),
                                        Align2::CENTER_CENTER,
                                        label,
                                        egui::FontId::proportional(font_size),
                                        color,
                                    );
                                }
                            }

                            // Batch selection checkmark badge in top-left corner of thumbnail
                            if is_selected {
                                let badge_rect = Rect::from_min_size(
                                    pos2(thumb_box.left() + 4.0, thumb_box.top() + 4.0),
                                    vec2(18.0, 18.0),
                                );
                                ui.painter().rect_filled(
                                    badge_rect,
                                    CornerRadius::same(4),
                                    Color32::from_rgb(14, 165, 233),
                                );
                                ui.painter().text(
                                    badge_rect.center(),
                                    Align2::CENTER_CENTER,
                                    "✓",
                                    egui::FontId::proportional(12.0),
                                    Color32::WHITE,
                                );
                            }

                            // Mark indicator dot in top-right corner of thumbnail
                            if let Some(dot_color) = mark_dot_color(photo.mark) {
                                let dot_center =
                                    pos2(thumb_box.right() - 10.0, thumb_box.top() + 10.0);
                                ui.painter().circle_filled(
                                    dot_center,
                                    6.5,
                                    Color32::from_black_alpha(180),
                                );
                                ui.painter().circle_filled(dot_center, 5.0, dot_color);
                            }

                            // Footer: stem + optional variant badge + RAW/edited indicator
                            let footer_y = thumb_box.bottom() + 11.0;
                            let footer_label = match variant_group_badge(photos, photo_idx) {
                                Some((pos, total, Some(vid))) => {
                                    format!("{} _{vid:02} [{pos}/{total}]", photo.stem)
                                }
                                Some((pos, total, None)) => {
                                    format!("{} [{pos}/{total}]", photo.stem)
                                }
                                None => photo.stem.clone(),
                            };
                            ui.painter().text(
                                pos2(cell_rect.left() + 8.0, footer_y),
                                Align2::LEFT_CENTER,
                                footer_label,
                                egui::FontId::monospace(11.5),
                                if is_active {
                                    Color32::WHITE
                                } else {
                                    TEXT_LIGHT_200
                                },
                            );

                            let mut right_x = cell_rect.right() - 8.0;
                            if !photo.edit.is_identity() {
                                ui.painter().text(
                                    pos2(right_x, footer_y),
                                    Align2::RIGHT_CENTER,
                                    "*",
                                    egui::FontId::monospace(11.5),
                                    AMBER_ACCENT,
                                );
                                right_x -= 11.0;
                                let summary = photo.edit.format_summary();
                                if !summary.is_empty() {
                                    resp.on_hover_text(format!("Edited: {summary}"));
                                }
                            }
                            if photo.raw_path.is_some() {
                                let raw_badge = if photo.jpeg_path.is_some() {
                                    "+RAW"
                                } else {
                                    "RAW"
                                };
                                ui.painter().text(
                                    pos2(right_x, footer_y),
                                    Align2::RIGHT_CENTER,
                                    raw_badge,
                                    egui::FontId::monospace(10.5),
                                    SLATE_MUTED,
                                );
                            }
                        }
                    });
                }
            });
    });

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_column_count_adapts_responsively() {
        assert_eq!(grid_column_count(180.0), 1);
        assert_eq!(grid_column_count(500.0), 2);
        assert_eq!(grid_column_count(1200.0), 5);
        assert_eq!(grid_column_count(0.0), 1);
    }

    #[test]
    fn decoded_to_color_image_rotates_90_cw_accurately() {
        // 2x1: left red, right blue -> 90° CW becomes 1x2: top red, bottom blue
        let img = DecodedImage {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
        };
        let rotated = decoded_to_color_image(&img, 1);
        assert_eq!(rotated.size, [1, 2]);
        assert_eq!(
            rotated.pixels[0],
            Color32::from_rgba_unmultiplied(255, 0, 0, 255)
        );
        assert_eq!(
            rotated.pixels[1],
            Color32::from_rgba_unmultiplied(0, 0, 255, 255)
        );
    }

    #[test]
    fn render_grid_thumbnail_applies_crop_and_exposure_for_variants() {
        let mut rgba = Vec::with_capacity(40 * 20 * 4);
        for _y in 0..20 {
            for x in 0..40 {
                if x < 20 {
                    rgba.extend_from_slice(&[200, 40, 40, 255]);
                } else {
                    rgba.extend_from_slice(&[40, 40, 200, 255]);
                }
            }
        }
        let img = DecodedImage {
            width: 40,
            height: 20,
            rgba,
        };
        let identity = render_grid_thumbnail(&img, &EditParams::default());
        assert_eq!(identity.size, [40, 20]);

        let cropped_edit = EditParams {
            crop: crate::model::CropRect {
                cx: 0.25,
                cy: 0.5,
                w: 0.5,
                h: 1.0,
            },
            ..Default::default()
        };
        let cropped = render_grid_thumbnail(&img, &cropped_edit);
        assert_eq!(cropped.size, [20, 20]);
        // Left-half crop should be mostly red.
        let center = cropped.pixels[10 * 20 + 10];
        assert!(center.r() > center.b(), "expected red crop, got {center:?}");
    }
}
