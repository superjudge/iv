use std::sync::Arc;

use egui::{Color32, CursorIcon, PointerButton, Pos2, Rect, Stroke, Vec2, pos2};

use super::theme::{CANVAS_BG, ERROR_RED, FOCUS_BLUE, TEXT_PLACEHOLDER};
use crate::decode::DecodedImage;
use crate::gpu::{PhotoUniforms, PhotoViewportCallback};
use crate::model::{
    AspectPreset, CropRect, EditParams, NormalizedTransform, clamp_crop_to_rotated_bounds,
};

const HANDLE_HIT_RADIUS_PT: f32 = 10.0;
const HANDLE_DRAW_RADIUS_PT: f32 = 4.5;
const MIN_CROP_EXTENT: f32 = 0.04;

/// Interactive crop handle or box-move drag target in Crop mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CropDragHandle {
    Move,
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

impl CropDragHandle {
    fn cursor_icon(self, dragging: bool) -> CursorIcon {
        match self {
            CropDragHandle::Move => {
                if dragging {
                    CursorIcon::Grabbing
                } else {
                    CursorIcon::Grab
                }
            }
            CropDragHandle::TopLeft | CropDragHandle::BottomRight => CursorIcon::ResizeNwSe,
            CropDragHandle::TopRight | CropDragHandle::BottomLeft => CursorIcon::ResizeNeSw,
            CropDragHandle::Top | CropDragHandle::Bottom => CursorIcon::ResizeVertical,
            CropDragHandle::Left | CropDragHandle::Right => CursorIcon::ResizeHorizontal,
        }
    }
}

/// Persistent viewport zoom, pan, and crop-drag state.
#[derive(Debug, Default)]
pub struct ViewportState {
    pub zoom_toggle: bool,
    pub hold_zoom: bool,
    pub pan: [f32; 2],
    pub active_crop_drag: Option<CropDragHandle>,
}

impl ViewportState {
    /// Returns `true` when either toggle-zoom (`z`) or click-hold loupe zoom is active.
    pub fn is_zoomed(&self) -> bool {
        self.zoom_toggle || self.hold_zoom
    }

    /// Resets zoom and pan back to fit-to-screen.
    pub fn reset_view(&mut self) {
        self.zoom_toggle = false;
        self.hold_zoom = false;
        self.pan = [0.0, 0.0];
        self.active_crop_drag = None;
    }

    /// Pans the zoomed viewport by `(dx, dy)` in normalized frame-UV units, clamped to `[-0.5, 0.5]`.
    pub fn pan_by(&mut self, dx: f32, dy: f32) {
        self.pan[0] = (self.pan[0] + dx).clamp(-0.5, 0.5);
        self.pan[1] = (self.pan[1] + dy).clamp(-0.5, 0.5);
    }
}

/// Computes the zoom factor where 1 source pixel maps to 1 physical framebuffer pixel.
pub fn zoom_100_scale(out_w: u32, out_h: u32, vp_px: [f32; 2]) -> f32 {
    let vp_w = vp_px[0].max(1.0);
    let vp_h = vp_px[1].max(1.0);
    let frame_aspect = (out_w.max(1) as f32) / (out_h.max(1) as f32);
    let vp_aspect = vp_w / vp_h;
    let fit_w = if vp_aspect >= frame_aspect {
        frame_aspect / vp_aspect
    } else {
        1.0
    };
    let exact = (out_w.max(1) as f32) / (fit_w * vp_w);
    exact.max(1.5)
}

/// Computes initial `pan` so clicking normalized viewport UV `(vp_u, vp_v)` zooms onto that point.
pub fn pan_for_zoom_anchor(
    frame_aspect: f32,
    vp_px: [f32; 2],
    target_zoom: f32,
    vp_u: f32,
    vp_v: f32,
) -> [f32; 2] {
    let vp_aspect = vp_px[0].max(1.0) / vp_px[1].max(1.0);
    let (fit_w, fit_h) = if vp_aspect >= frame_aspect {
        (frame_aspect / vp_aspect, 1.0)
    } else {
        (1.0, vp_aspect / frame_aspect)
    };
    let f_u = 0.5 + (vp_u - 0.5) / fit_w;
    let f_v = 0.5 + (vp_v - 0.5) / fit_h;

    let z = target_zoom.max(1.0);
    let scale_x = 1.0 / (fit_w * z);
    let scale_y = 1.0 / (fit_h * z);

    let pan_x = (0.5 + (vp_u - 0.5) * scale_x - f_u).clamp(-0.5, 0.5);
    let pan_y = (0.5 + (vp_v - 0.5) * scale_y - f_v).clamp(-0.5, 0.5);
    [pan_x, pan_y]
}

/// Maps `uniforms.crop_rect` from `frame_uv` space into logical screen coordinates inside `rect`.
pub fn crop_screen_rect(rect: Rect, uniforms: &PhotoUniforms) -> Rect {
    let [ccu, ccv, chw, chh] = uniforms.crop_rect;
    let sx = uniforms.vp_scale[0].max(1e-6);
    let sy = uniforms.vp_scale[1].max(1e-6);

    let min_vp_u = ((ccu - chw) - uniforms.vp_offset[0]) / sx;
    let max_vp_u = ((ccu + chw) - uniforms.vp_offset[0]) / sx;
    let min_vp_v = ((ccv - chh) - uniforms.vp_offset[1]) / sy;
    let max_vp_v = ((ccv + chh) - uniforms.vp_offset[1]) / sy;

    Rect::from_min_max(
        pos2(
            rect.left() + min_vp_u * rect.width(),
            rect.top() + min_vp_v * rect.height(),
        ),
        pos2(
            rect.left() + max_vp_u * rect.width(),
            rect.top() + max_vp_v * rect.height(),
        ),
    )
}

fn handle_positions(crop_rect: Rect) -> [(CropDragHandle, Pos2); 8] {
    let min = crop_rect.min;
    let max = crop_rect.max;
    let cx = crop_rect.center().x;
    let cy = crop_rect.center().y;
    [
        (CropDragHandle::TopLeft, pos2(min.x, min.y)),
        (CropDragHandle::Top, pos2(cx, min.y)),
        (CropDragHandle::TopRight, pos2(max.x, min.y)),
        (CropDragHandle::Right, pos2(max.x, cy)),
        (CropDragHandle::BottomRight, pos2(max.x, max.y)),
        (CropDragHandle::Bottom, pos2(cx, max.y)),
        (CropDragHandle::BottomLeft, pos2(min.x, max.y)),
        (CropDragHandle::Left, pos2(min.x, cy)),
    ]
}

fn hit_test_crop_handle(pos: Pos2, crop_rect: Rect) -> Option<CropDragHandle> {
    let handles = handle_positions(crop_rect);
    let mut best: Option<(CropDragHandle, f32)> = None;
    for (kind, hpos) in handles {
        let dist = pos.distance(hpos);
        if dist <= HANDLE_HIT_RADIUS_PT && best.is_none_or(|(_, d)| dist < d) {
            best = Some((kind, dist));
        }
    }
    if let Some((kind, _)) = best {
        return Some(kind);
    }

    // Edge bands (if pointer is along an edge away from midpoint)
    let edge_tol = 6.0;
    let in_x = pos.x >= crop_rect.left() - edge_tol && pos.x <= crop_rect.right() + edge_tol;
    let in_y = pos.y >= crop_rect.top() - edge_tol && pos.y <= crop_rect.bottom() + edge_tol;
    if in_x && (pos.y - crop_rect.top()).abs() <= edge_tol {
        return Some(CropDragHandle::Top);
    }
    if in_x && (pos.y - crop_rect.bottom()).abs() <= edge_tol {
        return Some(CropDragHandle::Bottom);
    }
    if in_y && (pos.x - crop_rect.left()).abs() <= edge_tol {
        return Some(CropDragHandle::Left);
    }
    if in_y && (pos.x - crop_rect.right()).abs() <= edge_tol {
        return Some(CropDragHandle::Right);
    }

    if crop_rect.contains(pos) {
        return Some(CropDragHandle::Move);
    }
    None
}

/// Applies one frame's drag delta in `frame_uv` units to `crop` while enforcing rotated bounds
/// and any locked `aspect_preset`.
pub fn drag_crop_handle(
    crop: CropRect,
    rot_aspect: f32,
    straighten_deg: f32,
    aspect_preset: AspectPreset,
    aspect_portrait: bool,
    handle: CropDragHandle,
    delta_frame_uv: [f32; 2],
) -> CropRect {
    let a = rot_aspect.max(1e-6);
    let theta = straighten_deg.to_radians();
    let cos_t = theta.cos();
    let sin_t = theta.sin();

    let bb_w = (a * cos_t.abs() + sin_t.abs()).max(1e-6);
    let bb_h = (a * sin_t.abs() + cos_t.abs()).max(1e-6);

    let dx = (crop.cx - 0.5) * a;
    let dy = crop.cy - 0.5;
    let sx = cos_t * dx + sin_t * dy;
    let sy = -sin_t * dx + cos_t * dy;

    let hx = 0.5 * crop.w.abs() * a;
    let hy = 0.5 * crop.h.abs();

    let dsx = delta_frame_uv[0] * bb_w;
    let dsy = delta_frame_uv[1] * bb_h;

    let (mut l, mut r, mut t, mut b) = (sx - hx, sx + hx, sy - hy, sy + hy);
    let min_phys_w = MIN_CROP_EXTENT * a;
    let min_phys_h = MIN_CROP_EXTENT;

    if handle == CropDragHandle::Move {
        l += dsx;
        r += dsx;
        t += dsy;
        b += dsy;
    } else {
        match handle {
            CropDragHandle::TopLeft | CropDragHandle::Left | CropDragHandle::BottomLeft => {
                l = (l + dsx).min(r - min_phys_w);
            }
            CropDragHandle::TopRight | CropDragHandle::Right | CropDragHandle::BottomRight => {
                r = (r + dsx).max(l + min_phys_w);
            }
            CropDragHandle::Top | CropDragHandle::Bottom | CropDragHandle::Move => {}
        }
        match handle {
            CropDragHandle::TopLeft | CropDragHandle::Top | CropDragHandle::TopRight => {
                t = (t + dsy).min(b - min_phys_h);
            }
            CropDragHandle::BottomLeft | CropDragHandle::Bottom | CropDragHandle::BottomRight => {
                b = (b + dsy).max(t + min_phys_h);
            }
            CropDragHandle::Left | CropDragHandle::Right | CropDragHandle::Move => {}
        }

        if let Some(target_ratio) = aspect_preset.target_ratio(a, aspect_portrait) {
            let mut new_w = (r - l).max(min_phys_w);
            let mut new_h = (b - t).max(min_phys_h);
            match handle {
                CropDragHandle::Top | CropDragHandle::Bottom => {
                    new_w = (new_h * target_ratio).max(min_phys_w);
                    new_h = new_w / target_ratio;
                    let cx_s = 0.5 * (l + r);
                    l = cx_s - 0.5 * new_w;
                    r = cx_s + 0.5 * new_w;
                    if handle == CropDragHandle::Top {
                        t = b - new_h;
                    } else {
                        b = t + new_h;
                    }
                }
                CropDragHandle::Left | CropDragHandle::Right => {
                    new_h = (new_w / target_ratio).max(min_phys_h);
                    new_w = new_h * target_ratio;
                    let cy_s = 0.5 * (t + b);
                    t = cy_s - 0.5 * new_h;
                    b = cy_s + 0.5 * new_h;
                    if handle == CropDragHandle::Left {
                        l = r - new_w;
                    } else {
                        r = l + new_w;
                    }
                }
                CropDragHandle::TopLeft
                | CropDragHandle::TopRight
                | CropDragHandle::BottomRight
                | CropDragHandle::BottomLeft => {
                    if dsx.abs() >= dsy.abs() {
                        new_h = (new_w / target_ratio).max(min_phys_h);
                        new_w = new_h * target_ratio;
                    } else {
                        new_w = (new_h * target_ratio).max(min_phys_w);
                        new_h = new_w / target_ratio;
                    }
                    match handle {
                        CropDragHandle::TopLeft => {
                            l = r - new_w;
                            t = b - new_h;
                        }
                        CropDragHandle::TopRight => {
                            r = l + new_w;
                            t = b - new_h;
                        }
                        CropDragHandle::BottomRight => {
                            r = l + new_w;
                            b = t + new_h;
                        }
                        CropDragHandle::BottomLeft => {
                            l = r - new_w;
                            b = t + new_h;
                        }
                        _ => {}
                    }
                }
                CropDragHandle::Move => {}
            }
        }
    }

    let new_sx = 0.5 * (l + r);
    let new_sy = 0.5 * (t + b);
    let new_dx = cos_t * new_sx - sin_t * new_sy;
    let new_dy = sin_t * new_sx + cos_t * new_sy;

    let candidate = CropRect {
        cx: 0.5 + new_dx / a,
        cy: 0.5 + new_dy,
        w: (r - l).max(min_phys_w) / a,
        h: (b - t).max(min_phys_h),
    };
    clamp_crop_to_rotated_bounds(candidate, a, straighten_deg)
}

fn draw_crop_overlay(
    ui: &egui::Ui,
    crop_rect: Rect,
    hovered_handle: Option<CropDragHandle>,
    active_handle: Option<CropDragHandle>,
    straighten_active: bool,
) {
    let painter = ui.painter();
    let shadow_stroke = Stroke::new(2.5, Color32::from_black_alpha(150));
    let border_stroke = Stroke::new(1.25, Color32::from_white_alpha(235));
    let grid_stroke = Stroke::new(1.0, Color32::from_white_alpha(110));

    // Rule-of-thirds grid (or denser 6x6 grid while actively straightening/dragging crop)
    let divisions = if straighten_active || active_handle.is_some() {
        6
    } else {
        3
    };
    for i in 1..divisions {
        let t = i as f32 / divisions as f32;
        let x = egui::lerp(crop_rect.left()..=crop_rect.right(), t);
        let y = egui::lerp(crop_rect.top()..=crop_rect.bottom(), t);
        let stroke = if divisions == 6 && i % 2 != 0 {
            Stroke::new(0.75, Color32::from_white_alpha(55))
        } else {
            grid_stroke
        };
        painter.line_segment(
            [pos2(x, crop_rect.top()), pos2(x, crop_rect.bottom())],
            stroke,
        );
        painter.line_segment(
            [pos2(crop_rect.left(), y), pos2(crop_rect.right(), y)],
            stroke,
        );
    }

    painter.rect_stroke(crop_rect, 0.0, shadow_stroke, egui::StrokeKind::Middle);
    painter.rect_stroke(crop_rect, 0.0, border_stroke, egui::StrokeKind::Middle);

    for (kind, pos) in handle_positions(crop_rect) {
        let is_hot = active_handle == Some(kind) || hovered_handle == Some(kind);
        let fill = if is_hot { FOCUS_BLUE } else { Color32::WHITE };
        let radius = if is_hot {
            HANDLE_DRAW_RADIUS_PT + 1.5
        } else {
            HANDLE_DRAW_RADIUS_PT
        };
        painter.circle_filled(pos, radius + 1.2, Color32::from_black_alpha(180));
        painter.circle_filled(pos, radius, fill);
    }
}

fn apply_viewport_pan_delta(
    state: &mut ViewportState,
    vp_scale: [f32; 2],
    rect: Rect,
    delta: Vec2,
) {
    if delta == Vec2::ZERO || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    state.pan[0] = (state.pan[0] + (delta.x / rect.width()) * vp_scale[0]).clamp(-0.5, 0.5);
    state.pan[1] = (state.pan[1] + (delta.y / rect.height()) * vp_scale[1]).clamp(-0.5, 0.5);
}

/// Borrowed inputs for rendering [`show_photo_viewport`].
pub struct PhotoViewportInput<'a> {
    pub photo_key: &'a str,
    pub generation: u64,
    pub image: Option<Arc<DecodedImage>>,
    pub crop_mode: bool,
    pub straighten_dragging: bool,
    pub is_decoding: bool,
    pub decode_error: Option<&'a str>,
}

/// Output from rendering [`show_photo_viewport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ViewportOutput {
    pub edit_changed: bool,
    pub drag_finished: bool,
}

/// Renders the GPU-accelerated single-photo viewport with zoom/pan and Crop-mode handles.
pub fn show_photo_viewport(
    ui: &mut egui::Ui,
    state: &mut ViewportState,
    input: PhotoViewportInput<'_>,
    edit: &mut EditParams,
) -> ViewportOutput {
    let PhotoViewportInput {
        photo_key,
        generation,
        image,
        crop_mode,
        straighten_dragging,
        is_decoding,
        decode_error,
    } = input;

    let rect = ui.available_rect_before_wrap();
    let response = ui.allocate_rect(rect, egui::Sense::click_and_drag());
    ui.painter().rect_filled(rect, 0.0, CANVAS_BG);

    let Some(img) = image else {
        let (label, color) = if let Some(err) = decode_error {
            (format!("Preview unavailable\n{err}"), ERROR_RED)
        } else if is_decoding {
            ("Decoding…".to_string(), TEXT_PLACEHOLDER)
        } else {
            ("No preview available".to_string(), TEXT_PLACEHOLDER)
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            label,
            egui::FontId::proportional(15.0),
            color,
        );
        return ViewportOutput::default();
    };

    let ppp = ui.ctx().pixels_per_point();
    let vp_px = [
        (rect.width() * ppp).max(1.0),
        (rect.height() * ppp).max(1.0),
    ];

    let mut tf = NormalizedTransform::from_edit(img.width, img.height, edit);
    let (out_w, out_h) = tf.output_size(img.width, img.height);
    let mut edit_changed = false;
    let mut drag_finished = false;

    if crop_mode {
        state.hold_zoom = false;
        state.zoom_toggle = false;
        state.pan = [0.0, 0.0];

        let uniforms = PhotoUniforms::from_transform(
            &tf,
            edit.exposure_ev,
            vp_px,
            [img.width as f32, img.height as f32],
            1.0,
            [0.0, 0.0],
            true,
        )
        .with_levels(edit.black_point, edit.white_point);
        let crop_rect = crop_screen_rect(rect, &uniforms);

        let pointer_pos = ui.input(|i| i.pointer.interact_pos().or(i.pointer.hover_pos()));
        let hovered_handle = if response.hovered() {
            pointer_pos.and_then(|p| hit_test_crop_handle(p, crop_rect))
        } else {
            None
        };

        if response.drag_started_by(PointerButton::Primary) {
            state.active_crop_drag = ui
                .input(|i| i.pointer.press_origin().or(i.pointer.interact_pos()))
                .and_then(|p| hit_test_crop_handle(p, crop_rect));
        }

        if response.dragged_by(PointerButton::Primary)
            && let Some(handle) = state.active_crop_drag
        {
            let delta = response.drag_delta();
            if delta != Vec2::ZERO && rect.width() > 0.0 && rect.height() > 0.0 {
                let delta_fu_fv = [
                    (delta.x / rect.width()) * uniforms.vp_scale[0],
                    (delta.y / rect.height()) * uniforms.vp_scale[1],
                ];
                let next_crop = drag_crop_handle(
                    edit.crop,
                    tf.rot_aspect,
                    edit.straighten_deg,
                    edit.aspect,
                    edit.aspect_portrait,
                    handle,
                    delta_fu_fv,
                );
                if next_crop != edit.crop {
                    edit.crop = next_crop;
                    tf = NormalizedTransform::from_edit(img.width, img.height, edit);
                    edit_changed = true;
                }
            }
        }

        if response.drag_stopped() {
            drag_finished = true;
        }
        if response.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
            state.active_crop_drag = None;
        }

        if let Some(handle) = state.active_crop_drag.or(hovered_handle) {
            ui.ctx()
                .set_cursor_icon(handle.cursor_icon(state.active_crop_drag.is_some()));
        }

        let final_uniforms = PhotoUniforms::from_transform(
            &tf,
            edit.exposure_ev,
            vp_px,
            [img.width as f32, img.height as f32],
            1.0,
            [0.0, 0.0],
            true,
        )
        .with_levels(edit.black_point, edit.white_point);
        let final_crop_rect = crop_screen_rect(rect, &final_uniforms);

        let callback = egui_wgpu::Callback::new_paint_callback(
            rect,
            PhotoViewportCallback {
                photo_key: photo_key.to_string(),
                generation,
                image: Some(img),
                uniforms: final_uniforms,
            },
        );
        ui.painter().add(callback);
        draw_crop_overlay(
            ui,
            final_crop_rect,
            hovered_handle,
            state.active_crop_drag,
            straighten_dragging,
        );
    } else {
        state.active_crop_drag = None;
        let z_100 = zoom_100_scale(out_w, out_h, vp_px);
        let preview_vp_scale = PhotoUniforms::from_transform(
            &tf,
            edit.exposure_ev,
            vp_px,
            [img.width as f32, img.height as f32],
            z_100,
            [0.0, 0.0],
            false,
        )
        .vp_scale;
        let primary_down = ui.input(|i| i.pointer.primary_down());

        if !state.zoom_toggle {
            if response.is_pointer_button_down_on() && primary_down {
                if !state.hold_zoom {
                    if let Some(pos) = ui.input(|i| i.pointer.interact_pos())
                        && rect.width() > 0.0
                        && rect.height() > 0.0
                    {
                        let vp_u = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
                        let vp_v = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
                        let frame_aspect = (out_w.max(1) as f32) / (out_h.max(1) as f32);
                        state.pan = pan_for_zoom_anchor(frame_aspect, vp_px, z_100, vp_u, vp_v);
                    }
                    state.hold_zoom = true;
                } else {
                    apply_viewport_pan_delta(state, preview_vp_scale, rect, response.drag_delta());
                }
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            } else if state.hold_zoom {
                state.hold_zoom = false;
                state.pan = [0.0, 0.0];
            }
        } else {
            state.hold_zoom = false;
            if response.dragged_by(PointerButton::Primary) {
                apply_viewport_pan_delta(state, preview_vp_scale, rect, response.drag_delta());
                ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
            } else if response.hovered() {
                ui.ctx().set_cursor_icon(CursorIcon::Grab);
            }
        }

        if state.is_zoomed() && response.hovered() {
            let scroll_delta = ui.input(|i| i.smooth_scroll_delta);
            apply_viewport_pan_delta(state, preview_vp_scale, rect, scroll_delta);
        }

        let active_zoom = if state.is_zoomed() { z_100 } else { 1.0 };
        let active_pan = if state.is_zoomed() {
            state.pan
        } else {
            [0.0, 0.0]
        };

        let uniforms = PhotoUniforms::from_transform(
            &tf,
            edit.exposure_ev,
            vp_px,
            [img.width as f32, img.height as f32],
            active_zoom,
            active_pan,
            false,
        )
        .with_levels(edit.black_point, edit.white_point);

        let callback = egui_wgpu::Callback::new_paint_callback(
            rect,
            PhotoViewportCallback {
                photo_key: photo_key.to_string(),
                generation,
                image: Some(img),
                uniforms,
            },
        );
        ui.painter().add(callback);
    }

    ViewportOutput {
        edit_changed,
        drag_finished,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;

    #[test]
    fn zoom_100_scale_matches_physical_framebuffer_dimensions() {
        // 4000x3000 photo in 2000x1500 physical pixels -> 2.0x fit scale
        let z = zoom_100_scale(4000, 3000, [2000.0, 1500.0]);
        assert!((z - 2.0).abs() < 1e-4, "got {z}");

        // Portrait 3000x4500 photo in 2400x1500 physical pixels -> 4500 / 1500 = 3.0x
        let z_port = zoom_100_scale(3000, 4500, [2400.0, 1500.0]);
        assert!((z_port - 3.0).abs() < 1e-4, "got {z_port}");
    }

    #[test]
    fn drag_crop_handle_enforces_rotated_bounds_and_aspect_preset() {
        let rot_aspect = 1.5;
        let angle = 6.0;
        let initial = clamp_crop_to_rotated_bounds(CropRect::full(), rot_aspect, angle);

        // Free drag inward on BottomRight shrinks crop cleanly inside bounds
        let shrunk = drag_crop_handle(
            initial,
            rot_aspect,
            angle,
            AspectPreset::Free,
            false,
            CropDragHandle::BottomRight,
            [-0.2, -0.2],
        );
        assert!(shrunk.w < initial.w);
        assert!(shrunk.h < initial.h);

        // Moving crop way past edge stays inside rotated bounds
        let moved = drag_crop_handle(
            shrunk,
            rot_aspect,
            angle,
            AspectPreset::Free,
            false,
            CropDragHandle::Move,
            [2.0, 2.0],
        );
        let tf = NormalizedTransform::from_edit(
            3000,
            2000,
            &EditParams {
                straighten_deg: angle,
                crop: moved,
                ..Default::default()
            },
        );
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let [su, sv] = tf.output_uv_to_source_uv(u, v);
            assert!((-1e-4..=1.0 + 1e-4).contains(&su));
            assert!((-1e-4..=1.0 + 1e-4).contains(&sv));
        }

        // Aspect-locked 4:5 portrait corner drag maintains 4:5 physical aspect
        let crop_4x5 = crate::model::apply_aspect_preset(
            CropRect::full(),
            AspectPreset::Ratio4x5,
            true,
            rot_aspect,
            angle,
        );
        let dragged_4x5 = drag_crop_handle(
            crop_4x5,
            rot_aspect,
            angle,
            AspectPreset::Ratio4x5,
            true,
            CropDragHandle::TopLeft,
            [0.1, 0.12],
        );
        let ratio = (dragged_4x5.w * rot_aspect) / dragged_4x5.h;
        assert!((ratio - 0.8).abs() < 1e-4, "expected 0.8, got {ratio}");
    }

    #[test]
    fn crop_screen_rect_matches_uniforms_at_hidpi_viewport() {
        let edit = EditParams {
            straighten_deg: 4.0,
            crop: CropRect {
                cx: 0.45,
                cy: 0.55,
                w: 0.6,
                h: 0.5,
            },
            ..Default::default()
        };
        let tf = NormalizedTransform::from_edit(3000, 2000, &edit);
        let logical_rect = Rect::from_min_size(pos2(100.0, 50.0), vec2(800.0, 600.0));
        let ppp = 1.5;
        let uniforms = PhotoUniforms::from_transform(
            &tf,
            0.0,
            [800.0 * ppp, 600.0 * ppp],
            [3000.0, 2000.0],
            1.0,
            [0.0, 0.0],
            true,
        );
        let screen = crop_screen_rect(logical_rect, &uniforms);
        assert!(logical_rect.contains_rect(screen));
        assert!(screen.width() > 0.0 && screen.height() > 0.0);
    }

    #[test]
    fn crop_mode_leaves_cursor_alone_over_foreground_bar_and_zoomed_scroll_pans() {
        let ctx = egui::Context::default();
        let img = Arc::new(DecodedImage {
            width: 3000,
            height: 2000,
            rgba: vec![128; 16],
        });
        let mut vp_state = ViewportState::default();
        let mut edit = EditParams::default();

        // 1. Foreground bar above the center-top crop area blocks viewport hover -> default cursor stays intact
        let mut out_bar = egui::FullOutput::default();
        for _ in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 900.0))),
                events: vec![egui::Event::PointerMoved(pos2(640.0, 24.0))],
                ..Default::default()
            };
            out_bar = ctx.run_ui(raw, |ui| {
                egui::Area::new(egui::Id::new("test_crop_bar"))
                    .anchor(egui::Align2::CENTER_TOP, vec2(0.0, 12.0))
                    .order(egui::Order::Foreground)
                    .show(ui.ctx(), |ui| {
                        let (_r, _resp) =
                            ui.allocate_exact_size(vec2(300.0, 32.0), egui::Sense::hover());
                    });
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    let _ = show_photo_viewport(
                        ui,
                        &mut vp_state,
                        PhotoViewportInput {
                            photo_key: "photo",
                            generation: 1,
                            image: Some(Arc::clone(&img)),
                            crop_mode: true,
                            straighten_dragging: false,
                            is_decoding: false,
                            decode_error: None,
                        },
                        &mut edit,
                    );
                });
            });
            out_bar.textures_delta.clear();
        }
        assert_eq!(out_bar.platform_output.cursor_icon, CursorIcon::Default);

        // Moving pointer onto the photo inside crop box DOES show Grab cursor
        let mut out_photo = egui::FullOutput::default();
        for _ in 0..2 {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 900.0))),
                events: vec![egui::Event::PointerMoved(pos2(640.0, 450.0))],
                ..Default::default()
            };
            out_photo = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::no_frame().show(ui, |ui| {
                    let _ = show_photo_viewport(
                        ui,
                        &mut vp_state,
                        PhotoViewportInput {
                            photo_key: "photo",
                            generation: 1,
                            image: Some(Arc::clone(&img)),
                            crop_mode: true,
                            straighten_dragging: false,
                            is_decoding: false,
                            decode_error: None,
                        },
                        &mut edit,
                    );
                });
            });
            out_photo.textures_delta.clear();
        }
        assert_eq!(out_photo.platform_output.cursor_icon, CursorIcon::Grab);

        // 2. Two-finger scroll does NOT pan when unzoomed, and DOES pan X/Y when zoom_toggle is active
        let mut run_scroll = |state: &mut ViewportState, delta: Vec2| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1280.0, 900.0))),
                    events: vec![
                        egui::Event::PointerMoved(pos2(640.0, 450.0)),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta,
                            modifiers: egui::Modifiers::NONE,
                            phase: egui::TouchPhase::Move,
                        },
                    ],
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::no_frame().show(ui, |ui| {
                        let _ = show_photo_viewport(
                            ui,
                            state,
                            PhotoViewportInput {
                                photo_key: "photo",
                                generation: 1,
                                image: Some(Arc::clone(&img)),
                                crop_mode: false,
                                straighten_dragging: false,
                                is_decoding: false,
                                decode_error: None,
                            },
                            &mut edit,
                        );
                    });
                },
            );
            out.textures_delta.clear();
        };

        vp_state.reset_view();
        run_scroll(&mut vp_state, vec2(-40.0, -25.0));
        assert_eq!(vp_state.pan, [0.0, 0.0]);

        vp_state.zoom_toggle = true;
        run_scroll(&mut vp_state, vec2(-40.0, -25.0));
        assert!(
            vp_state.pan[0] < 0.0,
            "expected negative pan.x, got {:?}",
            vp_state.pan
        );
        assert!(
            vp_state.pan[1] < 0.0,
            "expected negative pan.y, got {:?}",
            vp_state.pan
        );
    }

    #[test]
    fn apply_viewport_pan_delta_guards_zero_rect_zero_delta_and_clamps_rotated_crop() {
        // CR-0002 EDGE-11
        let mut st = ViewportState {
            pan: [0.25, -0.25],
            ..Default::default()
        };
        let empty_rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(0.0, 100.0));
        apply_viewport_pan_delta(&mut st, [1.0, 1.0], empty_rect, vec2(50.0, 50.0));
        assert_eq!(st.pan, [0.25, -0.25]);

        let rect = Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0));
        apply_viewport_pan_delta(&mut st, [1.0, 1.0], rect, Vec2::ZERO);
        assert_eq!(st.pan, [0.25, -0.25]);

        let edit = EditParams {
            rotate_90: 1,
            straighten_deg: 5.0,
            crop: CropRect {
                cx: 0.5,
                cy: 0.5,
                w: 0.6,
                h: 0.6,
            },
            ..Default::default()
        };
        let tf = NormalizedTransform::from_edit(3000, 2000, &edit);
        let vp_scale = PhotoUniforms::from_transform(
            &tf,
            0.0,
            [800.0, 600.0],
            [3000.0, 2000.0],
            2.0,
            [0.0, 0.0],
            false,
        )
        .vp_scale;
        apply_viewport_pan_delta(&mut st, vp_scale, rect, vec2(10_000.0, -10_000.0));
        assert_eq!(st.pan, [0.5, -0.5]);
    }
}
