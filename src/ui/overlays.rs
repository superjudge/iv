use std::path::{Path, PathBuf};

use chrono::NaiveDateTime;
use egui::{
    Align, Align2, Area, Button, Color32, CornerRadius, Frame, Grid, Id, Label, Margin, Mesh,
    Order, Panel, Pos2, ProgressBar, Rect, RichText, ScrollArea, Sense, Shape, Sides, Slider,
    Stroke, Window, pos2, vec2,
};

use super::jobs::{JobId, JobSnapshot};
use super::session::{HudSummaryId, JobSummaryCard, JobSummaryPayload};
use super::theme::{
    AMBER_ACCENT, AMBER_DEEP, BANNER_WARN_BG, BANNER_WARN_TEXT, BANNER_WARN_TITLE, BAR_BG,
    BAR_BORDER, COMMAND_GREEN, EDITED_CHIP_FG, ERROR_RED, ERROR_SOFT, EXECUTE_GREEN,
    FILTER_BADGE_FG, FOCUS_BLUE, HUD_BORDER, MODE_NORMAL_BG, PILL_ACTIVE_BG, SKY_ACCENT,
    SUCCESS_GREEN, TEXT_LIGHT_200, TEXT_LIGHT_205, TEXT_LIGHT_210, TEXT_MUTED_115, TEXT_MUTED_165,
    TEXT_PLACEHOLDER, VIOLET_BADGE_BG, amber_muted, edited_chip_bg, hud_bg, mark_badge_style,
    toast_bg,
};
use crate::histogram::{HistogramData, HistogramMode};
use crate::model::{
    AspectPreset, EditParams, ExifSummary, apply_aspect_preset, clamp_crop_to_rotated_bounds,
    rotated_aspect,
};
use crate::shoot::{PhotoItem, ReadOnlyGallery};
use crate::ui::keymap::{Filter, KeyRouter, Mode};

/// Crate version prefixed with `v`, sourced directly from `Cargo.toml`.
pub const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Actions triggered by clicking interactive controls in the bottom status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBarAction {
    None,
    ToggleSidebar,
    ToggleHistogram,
    ToggleGrid,
    ToggleCrop,
    CycleFilter,
    Execute,
    ToggleHelp,
}

/// Output from the floating interactive histogram HUD (`H`).
#[derive(Debug, Clone, Default)]
pub struct HistogramOverlayOutput {
    pub updated_edit: Option<EditParams>,
    pub drag_finished: bool,
    pub mode_toggled: bool,
    pub auto_levels_requested: bool,
    pub close_requested: bool,
}

/// Output from the floating Crop & Straighten toolbar (`c`).
#[derive(Debug, Clone, Default)]
pub struct CropToolbarOutput {
    pub updated_edit: Option<EditParams>,
    pub straighten_dragging: bool,
    pub drag_finished: bool,
    pub close_requested: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct HistogramWidgetResult {
    levels_changed: bool,
    drag_finished: bool,
    mode_toggled: bool,
    close_requested: bool,
}

fn add_histogram_area_mesh(
    painter: &egui::Painter,
    rect: Rect,
    bins: &[u32; 256],
    peak: f32,
    fill: Color32,
) {
    let mut mesh = Mesh::default();
    mesh.vertices.reserve(512);
    mesh.indices.reserve(255 * 6);

    let w = rect.width().max(1.0);
    let h = rect.height().max(1.0);
    let bottom = rect.bottom();
    let left = rect.left();

    for (i, &count) in bins.iter().enumerate() {
        let t = i as f32 / 255.0;
        let x = left + t * w;
        let norm = (count as f32 / peak).clamp(0.0, 1.0);
        let y = bottom - norm * h;
        mesh.colored_vertex(pos2(x, y), fill);
        mesh.colored_vertex(pos2(x, bottom), fill);
    }

    for i in 0..255u32 {
        let idx = i * 2;
        mesh.add_triangle(idx, idx + 1, idx + 2);
        mesh.add_triangle(idx + 1, idx + 3, idx + 2);
    }

    painter.add(Shape::mesh(mesh));
}

fn draw_level_triangle(painter: &egui::Painter, apex: Pos2, fill: Color32, stroke: Stroke) {
    let pts = vec![
        apex,
        pos2(apex.x - 5.5, apex.y + 9.5),
        pos2(apex.x + 5.5, apex.y + 9.5),
    ];
    painter.add(Shape::convex_polygon(pts, fill, stroke));
}

fn draw_histogram_widget(
    ui: &mut egui::Ui,
    widget_id: Id,
    hist: Option<&HistogramData>,
    mode: HistogramMode,
    interactive_levels: Option<&mut EditParams>,
    show_close_button: bool,
) -> HistogramWidgetResult {
    let mut res = HistogramWidgetResult::default();

    ui.horizontal(|ui| {
        ui.label(RichText::new("Histogram").strong().size(11.5));
        if let Some(h) = hist {
            let shadow_on = h.is_shadow_clipped();
            let hi_on = h.is_highlight_clipped();
            let (s_rect, s_resp) = ui.allocate_exact_size(vec2(10.0, 14.0), Sense::hover());
            let shadow_color = if shadow_on {
                FOCUS_BLUE
            } else {
                Color32::from_gray(70)
            };
            ui.painter()
                .circle_filled(s_rect.center(), 3.5, shadow_color);
            s_resp.on_hover_text(format!("Shadow clip: {:.1}%", h.shadow_clip_pct * 100.0));

            let (h_rect, h_resp) = ui.allocate_exact_size(vec2(10.0, 14.0), Sense::hover());
            let hi_color = if hi_on {
                ERROR_RED
            } else {
                Color32::from_gray(70)
            };
            ui.painter().circle_filled(h_rect.center(), 3.5, hi_color);
            h_resp.on_hover_text(format!(
                "Highlight clip: {:.1}%",
                h.highlight_clip_pct * 100.0
            ));
        }

        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if show_close_button
                && ui
                    .small_button("×")
                    .on_hover_text("Hide histogram (H)")
                    .clicked()
            {
                res.close_requested = true;
            }
            let mode_label = match mode {
                HistogramMode::RgbLuma => "RGB+L",
                HistogramMode::LumaOnly => "Luma",
            };
            if ui
                .small_button(mode_label)
                .on_hover_text("Switch RGB+Luma / Luma-only (:histogram mode)")
                .clicked()
            {
                res.mode_toggled = true;
            }
        });
    });

    let avail_w = ui.available_width().max(80.0);
    let (graph_rect, _) = ui.allocate_exact_size(vec2(avail_w, 76.0), Sense::hover());
    let painter = ui.painter_at(graph_rect);
    painter.rect(
        graph_rect,
        CornerRadius::same(4),
        Color32::from_rgb(12, 14, 18),
        Stroke::new(1.0, Color32::from_rgb(42, 48, 60)),
        egui::StrokeKind::Inside,
    );

    let plot_rect = graph_rect.shrink2(vec2(2.0, 3.0));
    for frac in [0.25_f32, 0.5, 0.75] {
        let x = egui::lerp(plot_rect.left()..=plot_rect.right(), frac);
        painter.line_segment(
            [pos2(x, plot_rect.top()), pos2(x, plot_rect.bottom())],
            Stroke::new(1.0, Color32::from_white_alpha(16)),
        );
    }

    if let Some(h) = hist
        && h.sample_count > 0
    {
        let peak = h.peak_count(mode).max(1) as f32;
        if mode == HistogramMode::RgbLuma && !h.is_monochrome {
            add_histogram_area_mesh(
                &painter,
                plot_rect,
                &h.r,
                peak,
                Color32::from_rgba_unmultiplied(239, 68, 68, 95),
            );
            add_histogram_area_mesh(
                &painter,
                plot_rect,
                &h.g,
                peak,
                Color32::from_rgba_unmultiplied(34, 197, 94, 95),
            );
            add_histogram_area_mesh(
                &painter,
                plot_rect,
                &h.b,
                peak,
                Color32::from_rgba_unmultiplied(59, 130, 246, 105),
            );
            let mut luma_pts = Vec::with_capacity(256);
            for (i, &count) in h.luma.iter().enumerate() {
                let x = plot_rect.left() + (i as f32 / 255.0) * plot_rect.width();
                let y =
                    plot_rect.bottom() - (count as f32 / peak).clamp(0.0, 1.0) * plot_rect.height();
                luma_pts.push(pos2(x, y));
            }
            painter.line(
                luma_pts,
                Stroke::new(1.2, Color32::from_rgba_unmultiplied(240, 244, 248, 215)),
            );
        } else {
            add_histogram_area_mesh(
                &painter,
                plot_rect,
                &h.luma,
                peak,
                Color32::from_rgba_unmultiplied(210, 220, 232, 135),
            );
        }
    } else {
        painter.text(
            graph_rect.center(),
            Align2::CENTER_CENTER,
            "No histogram",
            egui::FontId::proportional(11.0),
            Color32::from_gray(110),
        );
    }

    if let Some(edit) = interactive_levels {
        let bp = edit.black_point.clamp(0.0, 1.0);
        let wp = edit.white_point.clamp(0.0, 1.0);
        if edit.black_level_u8() > 0 {
            let bx = egui::lerp(plot_rect.left()..=plot_rect.right(), bp);
            painter.line_segment(
                [pos2(bx, plot_rect.top()), pos2(bx, plot_rect.bottom())],
                Stroke::new(1.0, amber_muted()),
            );
        }
        if edit.white_level_u8() < 255 {
            let wx = egui::lerp(plot_rect.left()..=plot_rect.right(), wp);
            painter.line_segment(
                [pos2(wx, plot_rect.top()), pos2(wx, plot_rect.bottom())],
                Stroke::new(1.0, amber_muted()),
            );
        }

        let (track_rect, track_resp) =
            ui.allocate_exact_size(vec2(avail_w, 18.0), Sense::click_and_drag());
        let track_left = track_rect.left() + 2.0;
        let track_right = (track_rect.right() - 2.0).max(track_left + 1.0);
        let track_w = track_right - track_left;

        let tp = ui.painter_at(track_rect);
        tp.line_segment(
            [
                pos2(track_left, track_rect.top() + 3.0),
                pos2(track_right, track_rect.top() + 3.0),
            ],
            Stroke::new(1.5, Color32::from_rgb(65, 75, 92)),
        );

        let black_x = track_left + bp * track_w;
        let white_x = track_left + wp * track_w;

        let drag_state_id = widget_id.with("levels_drag_handle");
        let mut active_handle: u8 = ui.ctx().data(|d| d.get_temp(drag_state_id)).unwrap_or(0);

        if track_resp.double_clicked()
            && let Some(pos) = ui.input(|i| i.pointer.interact_pos())
        {
            let d_black = (pos.x - black_x).abs();
            let d_white = (pos.x - white_x).abs();
            if d_black <= d_white {
                if edit.black_level_u8() != 0 {
                    edit.black_point = 0.0;
                    res.levels_changed = true;
                    res.drag_finished = true;
                }
            } else if edit.white_level_u8() != 255 {
                edit.white_point = 1.0;
                res.levels_changed = true;
                res.drag_finished = true;
            }
            active_handle = 0;
        } else {
            if track_resp.drag_started()
                && let Some(pos) =
                    ui.input(|i| i.pointer.press_origin().or(i.pointer.interact_pos()))
            {
                let d_black = (pos.x - black_x).abs();
                let d_white = (pos.x - white_x).abs();
                if d_black.min(d_white) <= 18.0 {
                    active_handle = if d_black <= d_white { 1 } else { 2 };
                } else {
                    active_handle = 0;
                }
            }

            if track_resp.dragged()
                && active_handle != 0
                && let Some(pos) = ui.input(|i| i.pointer.interact_pos())
            {
                let norm = ((pos.x - track_left) / track_w).clamp(0.0, 1.0);
                let level = (norm * 255.0).round().clamp(0.0, 255.0) as u8;
                let before = (edit.black_level_u8(), edit.white_level_u8());
                if active_handle == 1 {
                    edit.set_black_level_u8(level);
                } else if active_handle == 2 {
                    edit.set_white_level_u8(level);
                }
                if (edit.black_level_u8(), edit.white_level_u8()) != before {
                    res.levels_changed = true;
                }
            }

            if track_resp.drag_stopped() {
                res.drag_finished = true;
            }
            if track_resp.drag_stopped() || !ui.input(|i| i.pointer.primary_down()) {
                active_handle = 0;
            }
        }

        ui.ctx()
            .data_mut(|d| d.insert_temp(drag_state_id, active_handle));

        let black_stroke = Stroke::new(
            1.2,
            if active_handle == 1 {
                AMBER_ACCENT
            } else {
                TEXT_LIGHT_200
            },
        );
        let white_stroke = Stroke::new(
            1.2,
            if active_handle == 2 {
                AMBER_ACCENT
            } else {
                Color32::from_rgb(30, 35, 45)
            },
        );
        draw_level_triangle(
            &tp,
            pos2(black_x, track_rect.top() + 3.0),
            Color32::from_rgb(20, 24, 30),
            black_stroke,
        );
        draw_level_triangle(
            &tp,
            pos2(white_x, track_rect.top() + 3.0),
            Color32::from_rgb(241, 245, 249),
            white_stroke,
        );
        track_resp.on_hover_text(
            "Drag black/white triangles to set input levels · Double-click a handle to reset",
        );
    }

    res
}

/// Renders the toggleable floating histogram HUD (`H`) with interactive black/white point handles.
pub fn show_histogram_overlay(
    ctx: &egui::Context,
    hist: Option<&HistogramData>,
    mode: HistogramMode,
    editable_edit: Option<EditParams>,
    offset_below_toast: bool,
) -> HistogramOverlayOutput {
    let mut out = HistogramOverlayOutput::default();
    let mut draft_opt = editable_edit;
    let mut levels_changed = false;
    let y_offset = if offset_below_toast { 112.0 } else { 16.0 };

    Area::new(Id::new("histogram_overlay"))
        .anchor(Align2::RIGHT_TOP, vec2(-16.0, y_offset))
        .order(Order::Foreground)
        .show(ctx, |ui| {
            Frame::window(ui.style())
                .fill(hud_bg())
                .stroke(Stroke::new(1.0, HUD_BORDER))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(10))
                .show(ui, |ui| {
                    ui.set_width(248.0);
                    let wres = draw_histogram_widget(
                        ui,
                        Id::new("floating_histogram_widget"),
                        hist,
                        mode,
                        draft_opt.as_mut(),
                        true,
                    );
                    if wres.close_requested {
                        out.close_requested = true;
                    }
                    if wres.mode_toggled {
                        out.mode_toggled = true;
                    }
                    if wres.levels_changed {
                        levels_changed = true;
                    }
                    if wres.drag_finished {
                        out.drag_finished = true;
                    }

                    if let Some(draft) = draft_opt.as_mut() {
                        ui.add_space(2.0);
                        ui.horizontal(|ui| {
                            let b_val = draft.black_level_u8();
                            let w_val = draft.white_level_u8();
                            ui.label(
                                RichText::new(format!("B {b_val:>3}"))
                                    .monospace()
                                    .size(11.5)
                                    .color(if b_val > 0 {
                                        AMBER_ACCENT
                                    } else {
                                        Color32::from_gray(190)
                                    }),
                            )
                            .on_hover_text("Black point (b raise / B lower)");
                            ui.label(
                                RichText::new(format!("W {w_val:>3}"))
                                    .monospace()
                                    .size(11.5)
                                    .color(if w_val < 255 {
                                        AMBER_ACCENT
                                    } else {
                                        Color32::from_gray(190)
                                    }),
                            )
                            .on_hover_text("White point (w lower / W raise)");

                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if ui
                                    .small_button("Auto (A)")
                                    .on_hover_text(
                                        "Auto-set black & white points from histogram (A)",
                                    )
                                    .clicked()
                                {
                                    out.auto_levels_requested = true;
                                }
                                if draft.has_levels_edit()
                                    && ui
                                        .small_button("↺")
                                        .on_hover_text("Reset levels (:levels reset)")
                                        .clicked()
                                {
                                    draft.reset_levels();
                                    levels_changed = true;
                                    out.drag_finished = true;
                                }
                            });
                        });
                    }
                });
        });

    if levels_changed {
        out.updated_edit = draft_opt;
    }
    out
}

/// Formats a concise single-line EXIF summary (including capture date/time) for the status bar.
pub fn format_exif_line(exif: &ExifSummary, capture_time: Option<NaiveDateTime>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(dt) = capture_time {
        parts.push(dt.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    if let Some(cam) = exif.camera_display() {
        parts.push(cam);
    }
    if let Some(fl) = exif.focal_length_mm {
        if (fl - fl.round()).abs() < 0.05 {
            parts.push(format!("{:.0}mm", fl));
        } else {
            parts.push(format!("{:.1}mm", fl));
        }
    }
    if let Some(f) = exif.aperture_f {
        let formatted = format!("{f:.1}");
        let clean = formatted.strip_suffix(".0").unwrap_or(&formatted);
        parts.push(format!("f/{clean}"));
    }
    if let Some(shutter) = &exif.shutter {
        parts.push(shutter.clone());
    }
    if let Some(iso) = exif.iso {
        parts.push(format!("ISO {iso}"));
    }
    parts.join(" · ")
}

/// Renders the non-crashing `config.toml` parse/IO error banner at the top of the window.
///
/// Returns `true` if the user dismissed the banner.
pub fn show_config_error_banner(ui: &mut egui::Ui, error_msg: &str, config_path: &Path) -> bool {
    let mut dismissed = false;
    Panel::top("config_error_banner")
        .frame(
            Frame::NONE
                .fill(BANNER_WARN_BG)
                .inner_margin(Margin::symmetric(12, 6)),
        )
        .show(ui, |ui| {
            Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.label(
                        RichText::new("CONFIG WARNING:")
                            .strong()
                            .color(BANNER_WARN_TITLE),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(format!(
                                "{error_msg} (using defaults; config path: {})",
                                config_path.display()
                            ))
                            .color(BANNER_WARN_TEXT),
                        )
                        .wrap(),
                    );
                },
                |ui| {
                    if ui.small_button("Dismiss").clicked() {
                        dismissed = true;
                    }
                },
            );
        });
    dismissed
}

/// Renders a persistent read-only banner when browsing a cached offline **Shoot**.
pub fn show_offline_shoot_banner(ui: &mut egui::Ui, drive_name: &str, root_path: &Path) {
    Panel::top("offline_shoot_banner")
        .frame(
            Frame::NONE
                .fill(BANNER_WARN_BG)
                .inner_margin(Margin::symmetric(12, 6)),
        )
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new("OFFLINE (READ-ONLY):")
                        .strong()
                        .color(BANNER_WARN_TITLE),
                );
                ui.label(
                    RichText::new(format!(
                        "Library Root '{drive_name}' ({}) is disconnected — browsing cached previews with live edits; connect drive for full resolution, culling, or editing.",
                        root_path.display()
                    ))
                    .color(BANNER_WARN_TEXT),
                );
            });
        });
}

/// Action triggered by clicking a pill in the conditional top **Read-Only Gallery** bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GalleryBarAction {
    None,
    SelectShoot,
    SelectGallery(String),
}

/// Renders a slim conditional top bar switching between the active **Shoot** and its discovered
/// **Read-Only Galleries** (`delivered/` and `exported/`).
pub fn show_gallery_bar(
    ui: &mut egui::Ui,
    shoot_photo_count: usize,
    galleries: &[ReadOnlyGallery],
    active_gallery: Option<&str>,
) -> GalleryBarAction {
    let mut action = GalleryBarAction::None;
    Panel::top("gallery_bar")
        .frame(
            Frame::NONE
                .fill(BAR_BG)
                .stroke(Stroke::new(1.0, BAR_BORDER))
                .inner_margin(Margin::symmetric(10, 4)),
        )
        .show(ui, |ui| {
            Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ScrollArea::horizontal()
                        .id_salt("gallery_bar_scroll")
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                let shoot_active = active_gallery.is_none();
                                let (shoot_fill, shoot_fg) = if shoot_active {
                                    (PILL_ACTIVE_BG, Color32::WHITE)
                                } else {
                                    (BAR_BORDER, TEXT_LIGHT_210)
                                };
                                if ui
                                    .add(
                                        Button::new(
                                            RichText::new(format!("Shoot ({shoot_photo_count})"))
                                                .size(11.0)
                                                .color(shoot_fg),
                                        )
                                        .fill(shoot_fill)
                                        .small(),
                                    )
                                    .on_hover_text("Switch to culling Shoot (:gallery shoot)")
                                    .clicked()
                                {
                                    action = GalleryBarAction::SelectShoot;
                                }

                                for g in galleries {
                                    let is_active = active_gallery == Some(g.rel_path.as_str());
                                    let (fill, fg) = if is_active {
                                        (PILL_ACTIVE_BG, Color32::WHITE)
                                    } else {
                                        (BAR_BORDER, TEXT_LIGHT_210)
                                    };
                                    let label = format!("{} ({})", g.rel_path, g.photos.len());
                                    if ui
                                        .add(
                                            Button::new(RichText::new(label).size(11.0).color(fg))
                                                .fill(fill)
                                                .small(),
                                        )
                                        .on_hover_text("Read-only gallery (<leader>g / <leader>G)")
                                        .clicked()
                                    {
                                        action =
                                            GalleryBarAction::SelectGallery(g.rel_path.clone());
                                    }
                                }
                            });
                        });
                },
                |ui| {
                    if active_gallery.is_some() {
                        Frame::NONE
                            .fill(AMBER_DEEP)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("READ-ONLY")
                                        .strong()
                                        .size(10.5)
                                        .color(Color32::WHITE),
                                );
                            });
                    }
                },
            );
        });
    action
}

/// Renders live `execute` progress or completion summary toast in the top-right corner.
/// Action emitted by interactive controls in the unified top-right background HUD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackgroundHudAction {
    None,
    CancelJob(JobId),
    DismissSummary(HudSummaryId),
    DismissAllSummaries,
    OpenShoot(PathBuf),
    ContinueIngestBrowsing(HudSummaryId),
    ShowHandledIngest,
    CloseIngest,
}

/// Borrowed state rendered by [`show_background_jobs_hud`].
pub struct BackgroundHudInput<'a> {
    pub jobs: &'a [JobSnapshot],
    pub summaries: &'a [JobSummaryCard],
    pub ingest_open: bool,
    pub ingest_remaining_count: usize,
}

fn format_hud_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GiB", b / GB)
    } else if b >= MB {
        format!("{:.1} MiB", b / MB)
    } else if b >= KB {
        format!("{:.0} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Renders the unified top-right floating HUD showing completion summary cards, the active job
/// with live progress, and any queued background jobs with cancel controls.
pub fn show_background_jobs_hud(
    ctx: &egui::Context,
    input: &BackgroundHudInput<'_>,
) -> BackgroundHudAction {
    let mut action = BackgroundHudAction::None;
    if input.jobs.is_empty() && input.summaries.is_empty() {
        return action;
    }

    Area::new(egui::Id::new("background_jobs_hud"))
        .anchor(Align2::RIGHT_TOP, vec2(-16.0, 16.0))
        .order(Order::Foreground)
        .show(ctx, |ui| {
            Frame::window(ui.style())
                .fill(toast_bg())
                .stroke(Stroke::new(1.0, HUD_BORDER))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_max_width(420.0);

                    if input.summaries.len() > 1 {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("{} notifications", input.summaries.len()))
                                    .size(11.0)
                                    .color(TEXT_MUTED_165),
                            );
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("Dismiss all").clicked() {
                                    action = BackgroundHudAction::DismissAllSummaries;
                                }
                            });
                        });
                        ui.add_space(4.0);
                    }

                    for (s_idx, card) in input.summaries.iter().enumerate() {
                        if s_idx > 0 {
                            ui.separator();
                        }
                        match &card.payload {
                            JobSummaryPayload::Ingest { label, result } => match result {
                                Ok(summary) => {
                                    let has_errors = !summary.errors.is_empty();
                                    let title_color = if has_errors {
                                        AMBER_ACCENT
                                    } else {
                                        SUCCESS_GREEN
                                    };
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(if has_errors {
                                                format!("{label} finished with errors")
                                            } else {
                                                format!("{label} complete")
                                            })
                                            .strong()
                                            .color(title_color),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    action =
                                                        BackgroundHudAction::DismissSummary(card.id);
                                                }
                                            },
                                        );
                                    });
                                    let manifest_note = if summary.manifests_written > 0 {
                                        format!(", {} manifest(s)", summary.manifests_written)
                                    } else {
                                        String::new()
                                    };
                                    ui.label(
                                        RichText::new(format!(
                                            "{} copied ({}) · {} trash skipped · {} existing · {} renamed{manifest_note}",
                                            summary.files_copied,
                                            format_hud_bytes(summary.bytes_copied),
                                            summary.trash_skipped,
                                            summary.skipped_existing,
                                            summary.renamed
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(Color32::from_gray(225)),
                                    );
                                    for err in summary.errors.iter().take(4) {
                                        ui.label(RichText::new(err).size(11.0).color(ERROR_SOFT));
                                    }
                                    if summary.errors.len() > 4 {
                                        ui.label(
                                            RichText::new(format!(
                                                "…and {} more errors",
                                                summary.errors.len() - 4
                                            ))
                                            .size(10.5),
                                        );
                                    }
                                    ui.add_space(4.0);
                                    ui.horizontal_wrapped(|ui| {
                                        for shoot_path in &summary.shoots_touched {
                                            let shoot_label = shoot_path
                                                .file_name()
                                                .and_then(|n| n.to_str())
                                                .unwrap_or("shoot");
                                            if ui
                                                .small_button(format!("Open {shoot_label}"))
                                                .on_hover_text(shoot_path.display().to_string())
                                                .clicked()
                                            {
                                                action = BackgroundHudAction::OpenShoot(
                                                    shoot_path.clone(),
                                                );
                                            }
                                        }
                                        if input.ingest_open {
                                            if input.ingest_remaining_count > 0 {
                                                if ui
                                                    .small_button(format!(
                                                        "Continue browsing ({} remaining)",
                                                        input.ingest_remaining_count
                                                    ))
                                                    .clicked()
                                                {
                                                    action =
                                                        BackgroundHudAction::ContinueIngestBrowsing(
                                                            card.id,
                                                        );
                                                }
                                            } else {
                                                if ui.small_button("Show handled").clicked() {
                                                    action = BackgroundHudAction::ShowHandledIngest;
                                                }
                                                if ui.small_button("Close Ingest").clicked() {
                                                    action = BackgroundHudAction::CloseIngest;
                                                }
                                            }
                                        }
                                    });
                                }
                                Err(err) => {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("{label} failed"))
                                                .strong()
                                                .color(ERROR_RED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    action =
                                                        BackgroundHudAction::DismissSummary(card.id);
                                                }
                                            },
                                        );
                                    });
                                    ui.label(RichText::new(err).size(11.0).color(ERROR_SOFT));
                                }
                            },
                            JobSummaryPayload::Execute { label, result } => match result {
                                Ok(summary) => {
                                    let has_issues =
                                        !summary.conflicts.is_empty() || !summary.errors.is_empty();
                                    let title_color = if has_issues {
                                        AMBER_ACCENT
                                    } else {
                                        SUCCESS_GREEN
                                    };
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("{label} finished"))
                                                .strong()
                                                .color(title_color),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    action =
                                                        BackgroundHudAction::DismissSummary(card.id);
                                                }
                                            },
                                        );
                                    });
                                    ui.label(
                                        RichText::new(format!(
                                            "moved {} · exported {} · skipped {} · cleaned {}",
                                            summary.moved,
                                            summary.exported,
                                            summary.skipped,
                                            summary.removed_exports
                                        ))
                                        .monospace()
                                        .size(11.5)
                                        .color(Color32::from_gray(225)),
                                    );
                                    for conflict in summary.conflicts.iter().take(4) {
                                        ui.label(
                                            RichText::new(format!(
                                                "Conflict ({}): {}",
                                                conflict.stem, conflict.reason
                                            ))
                                            .size(11.5)
                                            .color(AMBER_ACCENT),
                                        );
                                    }
                                    if summary.conflicts.len() > 4 {
                                        ui.label(
                                            RichText::new(format!(
                                                "…and {} more conflicts",
                                                summary.conflicts.len() - 4
                                            ))
                                            .size(11.0),
                                        );
                                    }
                                    for err in summary.errors.iter().take(4) {
                                        ui.label(RichText::new(err).size(11.5).color(ERROR_RED));
                                    }
                                    if summary.errors.len() > 4 {
                                        ui.label(
                                            RichText::new(format!(
                                                "…and {} more errors",
                                                summary.errors.len() - 4
                                            ))
                                            .size(11.0),
                                        );
                                    }
                                }
                                Err(err) => {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("{label} failed"))
                                                .strong()
                                                .color(ERROR_RED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    action =
                                                        BackgroundHudAction::DismissSummary(card.id);
                                                }
                                            },
                                        );
                                    });
                                    ui.label(RichText::new(err).size(11.0).color(ERROR_SOFT));
                                }
                            },
                            JobSummaryPayload::OfflineCacheShoots { label, summary } => {
                                let has_errors = summary.failed > 0;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(if has_errors {
                                            format!("{label} finished with errors")
                                        } else {
                                            format!("{label} complete")
                                        })
                                        .strong()
                                        .color(if has_errors {
                                            AMBER_ACCENT
                                        } else {
                                            SUCCESS_GREEN
                                        }),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(Align::Center),
                                        |ui| {
                                            if ui.small_button("×").clicked() {
                                                action =
                                                    BackgroundHudAction::DismissSummary(card.id);
                                            }
                                        },
                                    );
                                });
                                ui.label(
                                    RichText::new(format!(
                                        "{} shoot(s) · {} new · {} reused · {} failed",
                                        summary.shoots_cached,
                                        summary.generated,
                                        summary.reused,
                                        summary.failed
                                    ))
                                    .monospace()
                                    .size(11.0)
                                    .color(Color32::from_gray(215)),
                                );
                            }
                            JobSummaryPayload::DriveCache { label, result } => match result {
                                Ok(summary) => {
                                    let has_errors = summary.failed > 0;
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("{label} complete"))
                                                .strong()
                                                .color(if has_errors {
                                                    AMBER_ACCENT
                                                } else {
                                                    SUCCESS_GREEN
                                                }),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    action =
                                                        BackgroundHudAction::DismissSummary(card.id);
                                                }
                                            },
                                        );
                                    });
                                    ui.label(
                                        RichText::new(format!(
                                            "{} shoot(s) · {} new · {} reused · {} failed",
                                            summary.shoots_indexed,
                                            summary.generated,
                                            summary.reused,
                                            summary.failed
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(Color32::from_gray(215)),
                                    );
                                }
                                Err(err) => {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            RichText::new(format!("{label} failed"))
                                                .strong()
                                                .color(ERROR_RED),
                                        );
                                        ui.with_layout(
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                if ui.small_button("×").clicked() {
                                                    action =
                                                        BackgroundHudAction::DismissSummary(card.id);
                                                }
                                            },
                                        );
                                    });
                                    ui.label(RichText::new(err).size(11.0).color(ERROR_SOFT));
                                }
                            },
                        }
                    }

                    if !input.summaries.is_empty() && !input.jobs.is_empty() {
                        ui.separator();
                    }

                    for (j_idx, job) in input.jobs.iter().enumerate() {
                        if j_idx > 0 {
                            ui.add_space(4.0);
                        }
                        ui.horizontal(|ui| {
                            if job.running {
                                ui.spinner();
                                ui.label(
                                    RichText::new(&job.label).strong().color(Color32::WHITE),
                                );
                            } else {
                                ui.label(
                                    RichText::new(format!("Queued · {}", job.label))
                                        .size(11.5)
                                        .color(TEXT_LIGHT_205),
                                );
                            }
                            if job.cancellable {
                                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                    if ui.small_button("Cancel").clicked() {
                                        action = BackgroundHudAction::CancelJob(job.id);
                                    }
                                });
                            }
                        });
                        if job.running
                            && let Some(p) = &job.progress
                        {
                            if !p.stage.is_empty() {
                                ui.label(
                                    RichText::new(&p.stage)
                                        .monospace()
                                        .size(10.5)
                                        .color(TEXT_MUTED_165),
                                );
                            }
                            if p.total > 0 {
                                let frac = (p.completed as f32 / p.total as f32).clamp(0.0, 1.0);
                                ui.add(
                                    ProgressBar::new(frac)
                                        .text(format!("{} / {}", p.completed, p.total)),
                                );
                            }
                        }
                    }
                });
        });

    action
}

/// Renders the floating top Crop & Straighten toolbar (`c`).
pub fn show_crop_toolbar(
    ctx: &egui::Context,
    current_edit: EditParams,
    upright_dims: (u32, u32),
) -> CropToolbarOutput {
    let mut out = CropToolbarOutput::default();
    let mut draft = current_edit;
    let mut changed = false;

    Area::new(Id::new("crop_toolbar"))
        .anchor(Align2::CENTER_TOP, vec2(0.0, 12.0))
        .order(Order::Foreground)
        .show(ctx, |ui| {
            Frame::window(ui.style())
                .fill(hud_bg())
                .stroke(Stroke::new(1.0, HUD_BORDER))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("CROP")
                                .strong()
                                .size(11.5)
                                .color(AMBER_ACCENT),
                        );
                        ui.separator();

                        let presets = [
                            (AspectPreset::Free, "Free"),
                            (AspectPreset::Original, "Orig"),
                            (AspectPreset::Ratio4x5, "4:5"),
                            (AspectPreset::Ratio1x1, "1:1"),
                            (AspectPreset::Ratio4x3, "4:3"),
                            (AspectPreset::Ratio3x2, "3:2"),
                            (AspectPreset::Ratio16x9, "16:9"),
                        ];
                        for (preset, label) in presets {
                            let selected = draft.aspect == preset;
                            if ui.selectable_label(selected, label).clicked() {
                                draft.aspect = preset;
                                draft.crop = apply_aspect_preset(
                                    draft.crop,
                                    preset,
                                    draft.aspect_portrait,
                                    rotated_aspect(upright_dims, draft.rotate_90),
                                    draft.straighten_deg,
                                );
                                changed = true;
                                out.drag_finished = true;
                            }
                        }

                        let orient_label = if draft.aspect_portrait {
                            "Portrait (f)"
                        } else {
                            "Landscape (f)"
                        };
                        if ui
                            .small_button(orient_label)
                            .on_hover_text("Flip aspect orientation (f)")
                            .clicked()
                        {
                            draft.aspect_portrait = !draft.aspect_portrait;
                            draft.crop = apply_aspect_preset(
                                draft.crop,
                                draft.aspect,
                                draft.aspect_portrait,
                                rotated_aspect(upright_dims, draft.rotate_90),
                                draft.straighten_deg,
                            );
                            changed = true;
                            out.drag_finished = true;
                        }

                        ui.separator();
                        ui.label(RichText::new("Straighten").size(11.5));
                        let straight_resp = ui.add(
                            Slider::new(&mut draft.straighten_deg, -15.0..=15.0)
                                .step_by(0.1)
                                .fixed_decimals(1)
                                .suffix("°"),
                        );
                        out.straighten_dragging = straight_resp.dragged();
                        out.drag_finished |= straight_resp.drag_stopped();
                        if straight_resp.changed() {
                            draft.crop = clamp_crop_to_rotated_bounds(
                                draft.crop,
                                rotated_aspect(upright_dims, draft.rotate_90),
                                draft.straighten_deg,
                            );
                            changed = true;
                        }

                        let crop_modified = !draft.is_full_crop()
                            || draft.straighten_deg.abs() >= 0.05
                            || draft.aspect != AspectPreset::Free
                            || draft.aspect_portrait;
                        if ui
                            .add_enabled(crop_modified, Button::new("Reset Crop").small())
                            .on_hover_text("Reset crop, aspect, and straighten (:crop reset)")
                            .clicked()
                        {
                            draft.reset_crop();
                            changed = true;
                            out.drag_finished = true;
                        }

                        if ui
                            .small_button("Done (Esc)")
                            .on_hover_text("Exit Crop mode (Enter / Esc)")
                            .clicked()
                        {
                            out.close_requested = true;
                        }
                    });
                });
        });

    if changed {
        out.updated_edit = Some(draft);
    }
    out
}

/// Borrowed view state passed to [`show_status_bar`].
pub struct StatusBarState<'a> {
    pub mode: Mode,
    pub command_buffer: &'a str,
    pub pending_sequence: &'a str,
    pub filter: Filter,
    pub filtered_pos: Option<usize>,
    pub filtered_total: usize,
    pub total_photos: usize,
    pub active_photo: Option<&'a PhotoItem>,
    pub zoomed: bool,
    pub grid_view: bool,
    pub sidebar_open: bool,
    pub histogram_open: bool,
    pub pending_execute_count: usize,
    pub execute_in_flight: bool,
    pub status_message: Option<&'a str>,
    pub peeking_original: bool,
    pub read_only: bool,
    pub gallery_label: Option<&'a str>,
    pub variant_badge: Option<&'a str>,
}

/// Renders the slim bottom status bar or active `:` command prompt.
pub fn show_status_bar(ui: &mut egui::Ui, state: &StatusBarState<'_>) -> StatusBarAction {
    let StatusBarState {
        mode,
        command_buffer,
        pending_sequence,
        filter,
        filtered_pos,
        filtered_total,
        total_photos,
        active_photo,
        zoomed,
        grid_view,
        sidebar_open,
        histogram_open,
        pending_execute_count,
        execute_in_flight,
        status_message,
        peeking_original,
        read_only,
        gallery_label,
        variant_badge,
    } = *state;
    let mut action = StatusBarAction::None;

    Panel::bottom("status_bar")
        .exact_size(30.0)
        .frame(
            Frame::NONE
                .fill(BAR_BG)
                .stroke(Stroke::new(1.0, BAR_BORDER))
                .inner_margin(Margin::symmetric(10, 4)),
        )
        .show(ui, |ui| {
            let (left_act, right_act) = Sides::new().shrink_left().show(
                ui,
                |ui| {
                    let mut left_action = None;
                    if mode == Mode::Command {
                        Frame::NONE
                            .fill(VIOLET_BADGE_BG)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("CMD")
                                        .strong()
                                        .size(11.0)
                                        .color(Color32::WHITE),
                                );
                            });
                        ui.add_space(6.0);
                        ui.add(
                            Label::new(
                                RichText::new(format!(":{command_buffer}█"))
                                    .monospace()
                                    .size(13.0)
                                    .color(Color32::WHITE),
                            )
                            .truncate(),
                        );
                        return None;
                    }

                    let (folders_fill, folders_fg, folders_tip) = if sidebar_open {
                        (
                            PILL_ACTIVE_BG,
                            Color32::WHITE,
                            "Hide folder list (s / <leader>s)",
                        )
                    } else {
                        (
                            BAR_BORDER,
                            TEXT_LIGHT_210,
                            "Show folder list (s / <leader>s)",
                        )
                    };
                    if ui
                        .add(
                            Button::new(RichText::new("Folders").size(11.0).color(folders_fg))
                                .fill(folders_fill)
                                .small(),
                        )
                        .on_hover_text(folders_tip)
                        .clicked()
                    {
                        left_action = Some(StatusBarAction::ToggleSidebar);
                    }

                    let (mode_label, mode_bg) = match mode {
                        Mode::Normal => ("NORMAL", MODE_NORMAL_BG),
                        Mode::Crop => ("CROP", AMBER_DEEP),
                        Mode::Command => ("CMD", VIOLET_BADGE_BG),
                    };
                    Frame::NONE
                        .fill(mode_bg)
                        .corner_radius(CornerRadius::same(4))
                        .inner_margin(Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(mode_label)
                                    .strong()
                                    .size(11.0)
                                    .color(Color32::WHITE),
                            );
                        });

                    let filter_label = if gallery_label.is_some() {
                        None
                    } else {
                        match filter {
                            Filter::All => None,
                            Filter::Unhandled => Some("UNHANDLED"),
                            Filter::Kept => Some("KEPT"),
                            Filter::Rejected => Some("REJECTED"),
                            Filter::Trash => Some("TRASH"),
                        }
                    };
                    if gallery_label.is_some() {
                        Frame::NONE
                            .fill(AMBER_DEEP)
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new("READ-ONLY")
                                        .strong()
                                        .size(11.0)
                                        .color(Color32::WHITE),
                                );
                            });
                    }
                    if let Some(fl) = filter_label
                        && ui
                            .add(
                                Button::new(
                                    RichText::new(fl).strong().size(11.0).color(FILTER_BADGE_FG),
                                )
                                .fill(PILL_ACTIVE_BG),
                            )
                            .on_hover_text("Click to cycle filter (<leader>fa/fu/fk/fr/ft)")
                            .clicked()
                    {
                        left_action = Some(StatusBarAction::CycleFilter);
                    }

                    let pos_str = match filtered_pos {
                        Some(pos) if filtered_total != total_photos => {
                            format!("{}/{} ({})", pos + 1, filtered_total, total_photos)
                        }
                        Some(pos) => format!("{}/{}", pos + 1, filtered_total),
                        None => format!("0/{filtered_total}"),
                    };
                    ui.label(
                        RichText::new(pos_str)
                            .monospace()
                            .size(12.0)
                            .color(TEXT_LIGHT_205),
                    );

                    if let Some(photo) = active_photo {
                        ui.separator();
                        let name = photo
                            .display_path()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or(&photo.stem);
                        let pair_suffix = if photo.jpeg_path.is_some() && photo.raw_path.is_some() {
                            " +RAW"
                        } else if photo.jpeg_path.is_none() && photo.raw_path.is_some() {
                            " [RAW]"
                        } else {
                            ""
                        };
                        ui.label(
                            RichText::new(format!("{name}{pair_suffix}"))
                                .monospace()
                                .size(12.0)
                                .color(Color32::WHITE),
                        );

                        if gallery_label.is_none()
                            && let Some(vb) = variant_badge
                        {
                            Frame::NONE
                                .fill(PILL_ACTIVE_BG)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(5, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(vb)
                                            .monospace()
                                            .size(10.5)
                                            .color(Color32::WHITE),
                                    );
                                })
                                .response
                                .on_hover_text(
                                    "Variant copy (<leader>vd duplicate · <leader>vo original · <leader>vx delete)",
                                );
                        }

                        if gallery_label.is_none() {
                            let (mark_text, mark_bg) = mark_badge_style(photo.mark);
                            Frame::NONE
                                .fill(mark_bg)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(mark_text)
                                            .strong()
                                            .size(10.5)
                                            .color(Color32::WHITE),
                                    );
                                });
                        }

                        if peeking_original {
                            Frame::NONE
                                .fill(VIOLET_BADGE_BG)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new("ORIGINAL")
                                            .strong()
                                            .size(10.5)
                                            .color(Color32::WHITE),
                                    );
                                })
                                .response
                                .on_hover_text("Showing unedited original (release \\ to return)");
                        } else if !photo.edit.is_identity() {
                            let summary = photo.edit.format_summary();
                            let chip_text = if summary.is_empty() {
                                "EDITED".to_string()
                            } else {
                                summary
                            };
                            let tip_parts = photo.edit.summary_parts();
                            let tip = if tip_parts.is_empty() {
                                "Edited · Hold \\ to compare original · :reset to clear".to_string()
                            } else {
                                format!(
                                    "Edits: {}\nHold \\ to compare original · :reset to clear",
                                    tip_parts.join(" · ")
                                )
                            };
                            Frame::NONE
                                .fill(edited_chip_bg())
                                .stroke(Stroke::new(1.0, AMBER_DEEP))
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(Margin::symmetric(6, 2))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(&chip_text)
                                            .monospace()
                                            .size(10.5)
                                            .color(EDITED_CHIP_FG),
                                    );
                                })
                                .response
                                .on_hover_text(tip);
                        }

                        if zoomed {
                            ui.label(
                                RichText::new("100%")
                                    .monospace()
                                    .size(11.0)
                                    .color(SKY_ACCENT),
                            );
                        }
                        if grid_view {
                            ui.label(
                                RichText::new("GRID")
                                    .monospace()
                                    .size(11.0)
                                    .color(SKY_ACCENT),
                            );
                        }

                        let exif_line = format_exif_line(&photo.exif, photo.capture_time);
                        if !exif_line.is_empty() && status_message.is_none() {
                            ui.separator();
                            ui.add(
                                Label::new(
                                    RichText::new(&exif_line).size(11.5).color(TEXT_MUTED_165),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&exif_line);
                        }
                    }

                    if let Some(msg) = status_message {
                        ui.separator();
                        ui.add(
                            Label::new(RichText::new(msg).size(11.5).color(AMBER_ACCENT))
                                .truncate(),
                        );
                    }
                    left_action
                },
                |ui| {
                    let mut right_action = None;
                    if mode == Mode::Command {
                        ui.label(
                            RichText::new("Tab complete · Enter run · Esc cancel")
                                .size(11.0)
                                .color(Color32::from_gray(145)),
                        );
                        return None;
                    }

                    ui.label(
                        RichText::new(APP_VERSION)
                            .monospace()
                            .size(10.5)
                            .color(TEXT_MUTED_115),
                    );

                    if ui
                        .small_button("?")
                        .on_hover_text("Keyboard shortcuts (?)")
                        .clicked()
                    {
                        right_action = Some(StatusBarAction::ToggleHelp);
                    }

                    let exec_text = if execute_in_flight {
                        "Executing…".to_string()
                    } else if pending_execute_count > 0 {
                        format!("Execute ({pending_execute_count})")
                    } else {
                        "Synced".to_string()
                    };
                    let exec_fill = if pending_execute_count > 0 && !execute_in_flight {
                        EXECUTE_GREEN
                    } else {
                        BAR_BORDER
                    };
                    let exec_btn =
                        Button::new(RichText::new(exec_text).size(11.0).color(Color32::WHITE))
                            .fill(exec_fill);
                    if ui
                        .add_enabled(
                            !read_only && !execute_in_flight && pending_execute_count > 0,
                            exec_btn,
                        )
                        .on_hover_text("Run file moves and exports (<leader>x / :w)")
                        .on_disabled_hover_text(if gallery_label.is_some() {
                            "Read-only gallery — switch to Shoot (<leader>g)"
                        } else if read_only {
                            "Offline shoot is read-only"
                        } else {
                            "No pending moves or exports"
                        })
                        .clicked()
                    {
                        right_action = Some(StatusBarAction::Execute);
                    }

                    if mode != Mode::Crop
                        && let Some(photo) = active_photo
                    {
                        let can_crop = !read_only && photo.jpeg_path.is_some();
                        let crop_resp = ui
                            .add_enabled(
                                can_crop,
                                Button::new(RichText::new("Crop").size(11.0)).small(),
                            )
                            .on_hover_text("Enter Crop & Straighten mode (c)")
                            .on_disabled_hover_text(if gallery_label.is_some() {
                                "Read-only gallery — switch to Shoot (<leader>g)"
                            } else if read_only {
                                "Offline shoot is read-only"
                            } else {
                                "RAW-only photo: cropping disabled"
                            });
                        if can_crop && crop_resp.clicked() {
                            right_action = Some(StatusBarAction::ToggleCrop);
                        }
                    }

                    let (hist_fill, hist_fg) = if histogram_open {
                        (PILL_ACTIVE_BG, Color32::WHITE)
                    } else {
                        (BAR_BORDER, TEXT_LIGHT_210)
                    };
                    if ui
                        .add(
                            Button::new(RichText::new("Hist").size(11.0).color(hist_fg))
                                .fill(hist_fill)
                                .small(),
                        )
                        .on_hover_text("Toggle histogram & levels (H)")
                        .clicked()
                    {
                        right_action = Some(StatusBarAction::ToggleHistogram);
                    }

                    if ui
                        .small_button(if grid_view { "Single" } else { "Grid" })
                        .on_hover_text("Toggle Grid view (v)")
                        .clicked()
                    {
                        right_action = Some(StatusBarAction::ToggleGrid);
                    }

                    if !pending_sequence.is_empty() {
                        ui.label(
                            RichText::new(pending_sequence)
                                .monospace()
                                .strong()
                                .size(12.0)
                                .color(AMBER_ACCENT),
                        );
                    }
                    right_action
                },
            );
            action = right_act.or(left_act).unwrap_or(StatusBarAction::None);
        });

    action
}

/// Renders the centered `?` keyboard shortcuts cheatsheet modal.
///
/// Returns `true` if the user clicked Close.
pub fn show_help_modal(ctx: &egui::Context, key_router: &KeyRouter) -> bool {
    let mut close_clicked = false;

    Window::new("Keyboard Shortcuts & Commands")
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .collapsible(false)
        .resizable(false)
        .default_width(680.0)
        .show(ctx, |ui| {
            let entries = key_router.cheatsheet_entries();
            let mut current_section = String::new();

            egui::ScrollArea::vertical()
                .max_height(460.0)
                .show(ui, |ui| {
                    Grid::new("help_cheatsheet_grid")
                        .num_columns(3)
                        .spacing([16.0, 5.0])
                        .striped(true)
                        .show(ui, |ui| {
                            for entry in entries {
                                if entry.section != current_section {
                                    if !current_section.is_empty() {
                                        ui.end_row();
                                    }
                                    current_section = entry.section.clone();
                                    ui.label(
                                        RichText::new(&entry.section)
                                            .strong()
                                            .size(12.5)
                                            .color(SKY_ACCENT),
                                    );
                                    ui.label("");
                                    ui.label("");
                                    ui.end_row();
                                }
                                ui.label(
                                    RichText::new(&entry.keys).monospace().color(AMBER_ACCENT),
                                );
                                ui.label(
                                    RichText::new(&entry.command)
                                        .monospace()
                                        .color(COMMAND_GREEN),
                                );
                                ui.label(&entry.description);
                                ui.end_row();
                            }

                            ui.end_row();
                            ui.label(RichText::new("Mouse").strong().size(12.5).color(SKY_ACCENT));
                            ui.label("");
                            ui.label("");
                            ui.end_row();

                            ui.label(
                                RichText::new("Hold Click / Drag")
                                    .monospace()
                                    .color(AMBER_ACCENT),
                            );
                            ui.label("");
                            ui.label("100% loupe zoom + pan (Normal mode)");
                            ui.end_row();

                            ui.label(
                                RichText::new("Drag Crop Handles")
                                    .monospace()
                                    .color(AMBER_ACCENT),
                            );
                            ui.label("");
                            ui.label("Resize or move crop frame (Crop mode)");
                            ui.end_row();

                            ui.label(
                                RichText::new("Drag Histogram Triangles")
                                    .monospace()
                                    .color(AMBER_ACCENT),
                            );
                            ui.label("");
                            ui.label("Adjust black & white points (when histogram open)");
                            ui.end_row();

                            ui.label(RichText::new("Hold \\").monospace().color(AMBER_ACCENT));
                            ui.label("");
                            ui.label("Peek unedited original (Before/After)");
                            ui.end_row();
                        });
                });

            ui.separator();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("iv {APP_VERSION} · Press Esc or ? to close"))
                        .size(11.5)
                        .color(TEXT_PLACEHOLDER),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui.button("Close").clicked() {
                        close_clicked = true;
                    }
                });
            });
        });

    close_clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Mark;

    #[test]
    fn format_exif_line_renders_cleanly_with_partial_and_full_metadata() {
        use chrono::NaiveDate;

        let dt = NaiveDate::from_ymd_opt(2026, 12, 13)
            .unwrap()
            .and_hms_opt(17, 44, 32)
            .unwrap();
        let full = ExifSummary {
            make: Some("FUJIFILM".into()),
            model: Some("X-T5".into()),
            focal_length_mm: Some(35.0),
            aperture_f: Some(2.0),
            shutter: Some("1/500s".into()),
            iso: Some(320),
            ..Default::default()
        };
        assert_eq!(
            format_exif_line(&full, Some(dt)),
            "2026-12-13 17:44:32 · FUJIFILM X-T5 · 35mm · f/2 · 1/500s · ISO 320"
        );
        assert_eq!(
            format_exif_line(&ExifSummary::default(), Some(dt)),
            "2026-12-13 17:44:32"
        );

        let partial = ExifSummary {
            make: Some("RICOH IMAGING COMPANY, LTD.".into()),
            model: Some("RICOH GR IV Monochrome".into()),
            iso: Some(800),
            ..Default::default()
        };
        assert_eq!(
            format_exif_line(&partial, None),
            "RICOH GR IV Monochrome · ISO 800"
        );
        assert_eq!(format_exif_line(&ExifSummary::default(), None), "");
    }

    fn collect_shape_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
        match shape {
            egui::epaint::Shape::Text(ts) => out.push(ts.galley.text().to_string()),
            egui::epaint::Shape::Vec(children) => {
                for child in children {
                    collect_shape_texts(child, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn config_banner_keeps_dismiss_visible_in_narrow_window_and_toast_caps_errors() {
        let ctx1 = egui::Context::default();
        let long_path =
            Path::new("/very/long/nested/config/directory/that/would/overflow/config.toml");
        let mut out1 = egui::FullOutput::default();
        for _ in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(320.0, 240.0),
                )),
                ..Default::default()
            };
            out1 = ctx1.run_ui(raw, |ui| {
                let _ = show_config_error_banner(
                    ui,
                    "Failed to parse TOML near line 42 due to unclosed array",
                    long_path,
                );
            });
            out1.textures_delta.clear();
        }

        let has_dismiss_within_width = out1.shapes.iter().any(|clipped| {
            matches!(
                &clipped.shape,
                egui::epaint::Shape::Text(ts)
                    if ts.galley.text() == "Dismiss"
                        && clipped.clip_rect.right() <= 320.5
                        && ts.pos.x + ts.galley.rect.width() <= 320.5
            )
        });
        assert!(
            has_dismiss_within_width,
            "Dismiss button clipped off narrow 320px window"
        );

        let ctx2 = egui::Context::default();
        let summary = crate::shoot::execute::ExecuteSummary {
            errors: (1..=6).map(|i| format!("error {i}")).collect(),
            ..Default::default()
        };
        let cards = vec![JobSummaryCard {
            id: 1,
            payload: JobSummaryPayload::Execute {
                label: "Execute shoot".to_string(),
                result: Ok(summary),
            },
            auto_fade_at: None,
        }];
        let mut out2 = egui::FullOutput::default();
        for _ in 0..3 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            out2 = ctx2.run_ui(raw, |ui| {
                let _ = show_background_jobs_hud(
                    ui.ctx(),
                    &BackgroundHudInput {
                        jobs: &[],
                        summaries: &cards,
                        ingest_open: false,
                        ingest_remaining_count: 0,
                    },
                );
            });
            out2.textures_delta.clear();
        }

        let mut texts = Vec::new();
        for clipped in &out2.shapes {
            collect_shape_texts(&clipped.shape, &mut texts);
        }
        let has_more_errors_label = texts.iter().any(|t| t.contains("2 more errors"));
        assert!(
            has_more_errors_label,
            "expected '…and 2 more errors' in execute HUD card, got: {texts:?}"
        );

        // Verify stacked summaries render "Dismiss all" and context-aware ingest actions.
        let stacked = vec![
            JobSummaryCard {
                id: 10,
                payload: JobSummaryPayload::Ingest {
                    label: "Ingest CARD".to_string(),
                    result: Ok(crate::ingest::execute::IngestSummary {
                        shoots_touched: vec![PathBuf::from("/lib/2026/2026-12-22")],
                        files_copied: 2,
                        ..Default::default()
                    }),
                },
                auto_fade_at: None,
            },
            JobSummaryCard {
                id: 11,
                payload: JobSummaryPayload::OfflineCacheShoots {
                    label: "Caching 2026-12-22".to_string(),
                    summary: crate::ui::jobs::ShootCacheSummary {
                        shoots_cached: 1,
                        generated: 2,
                        ..Default::default()
                    },
                },
                auto_fade_at: None,
            },
        ];
        let mut out3 = egui::FullOutput::default();
        for _ in 0..2 {
            out3 = ctx2.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        egui::vec2(800.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let _ = show_background_jobs_hud(
                        ui.ctx(),
                        &BackgroundHudInput {
                            jobs: &[],
                            summaries: &stacked,
                            ingest_open: true,
                            ingest_remaining_count: 3,
                        },
                    );
                },
            );
            out3.textures_delta.clear();
        }
        let mut texts3 = Vec::new();
        for clipped in &out3.shapes {
            collect_shape_texts(&clipped.shape, &mut texts3);
        }
        assert!(texts3.iter().any(|t| t.contains("Dismiss all")));
        assert!(
            texts3
                .iter()
                .any(|t| t.contains("Continue browsing (3 remaining)"))
        );
        assert!(texts3.iter().any(|t| t.contains("Open 2026-12-22")));
    }

    #[test]
    fn app_version_renders_in_status_bar_and_help_modal() {
        assert_eq!(APP_VERSION, format!("v{}", env!("CARGO_PKG_VERSION")));

        let ctx = egui::Context::default();
        let router = KeyRouter::new(&crate::config::UxConfig::default());
        let mut out = egui::FullOutput::default();
        for _ in 0..8 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 900.0),
                )),
                ..Default::default()
            };
            out = ctx.run_ui(raw, |ui| {
                let _ = show_status_bar(
                    ui,
                    &StatusBarState {
                        mode: Mode::Normal,
                        command_buffer: "",
                        pending_sequence: "",
                        filter: Filter::All,
                        filtered_pos: None,
                        filtered_total: 0,
                        total_photos: 0,
                        active_photo: None,
                        zoomed: false,
                        grid_view: false,
                        sidebar_open: false,
                        histogram_open: false,
                        pending_execute_count: 0,
                        execute_in_flight: false,
                        status_message: None,
                        peeking_original: false,
                        read_only: false,
                        gallery_label: None,
                        variant_badge: None,
                    },
                );
                let _ = show_help_modal(ui.ctx(), &router);
            });
            out.textures_delta.clear();
        }

        let mut texts = Vec::new();
        for clipped in &out.shapes {
            collect_shape_texts(&clipped.shape, &mut texts);
        }
        let version_count = texts.iter().filter(|t| t.contains(APP_VERSION)).count();
        assert!(
            version_count >= 2,
            "expected APP_VERSION in both status bar and help modal, got texts: {texts:?}"
        );
    }

    #[test]
    fn status_bar_shows_inline_edit_summary_and_original_peek_badge() {
        use crate::model::FolderSlot;
        use std::path::PathBuf;

        let mut edit = EditParams {
            exposure_ev: 0.4,
            ..Default::default()
        };
        edit.set_black_level_u8(8);
        edit.set_white_level_u8(246);
        let photo = PhotoItem {
            key: "IMG_1".to_string(),
            stem: "IMG_1".to_string(),
            variant_id: None,
            jpeg_path: Some(PathBuf::from("IMG_1.JPG")),
            raw_path: None,
            physical_folder: FolderSlot::Root,
            mark: Mark::Keep,
            last_executed_folder: None,
            mark_dirty: false,
            capture_time: None,
            exif: ExifSummary::default(),
            edit,
            exports: Default::default(),
        };

        let run_bar = |peeking: bool| -> Vec<String> {
            let ctx = egui::Context::default();
            let mut out = egui::FullOutput::default();
            for _ in 0..4 {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::pos2(0.0, 0.0),
                        egui::vec2(1280.0, 900.0),
                    )),
                    ..Default::default()
                };
                out = ctx.run_ui(raw, |ui| {
                    let _ = show_status_bar(
                        ui,
                        &StatusBarState {
                            mode: Mode::Normal,
                            command_buffer: "",
                            pending_sequence: "",
                            filter: Filter::All,
                            filtered_pos: Some(0),
                            filtered_total: 1,
                            total_photos: 1,
                            active_photo: Some(&photo),
                            zoomed: false,
                            grid_view: false,
                            sidebar_open: false,
                            histogram_open: false,
                            pending_execute_count: 0,
                            execute_in_flight: false,
                            status_message: None,
                            peeking_original: peeking,
                            read_only: false,
                            gallery_label: None,
                            variant_badge: Some("2/3 · _01"),
                        },
                    );
                });
                out.textures_delta.clear();
            }
            let mut texts = Vec::new();
            for clipped in &out.shapes {
                collect_shape_texts(&clipped.shape, &mut texts);
            }
            texts
        };

        let edited_texts = run_bar(false);
        assert!(
            edited_texts
                .iter()
                .any(|t| t.contains("+0.40 EV · B 8 / W 246")),
            "expected inline edit summary in status bar, got: {edited_texts:?}"
        );
        assert!(
            edited_texts.iter().any(|t| t == "2/3 · _01"),
            "expected variant badge in status bar, got: {edited_texts:?}"
        );

        let peek_texts = run_bar(true);
        assert!(
            peek_texts.iter().any(|t| t == "ORIGINAL"),
            "expected ORIGINAL badge while peeking before/after, got: {peek_texts:?}"
        );
    }

    #[test]
    fn crop_toolbar_and_interactive_histogram_overlay_render_cleanly() {
        let ctx = egui::Context::default();
        let hist = HistogramData::default();
        let edit = EditParams::default();
        let mut out = egui::FullOutput::default();
        for _ in 0..4 {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 900.0),
                )),
                ..Default::default()
            };
            out = ctx.run_ui(raw, |ui| {
                let _ = show_crop_toolbar(ui.ctx(), edit, (3000, 2000));
                let _ = show_histogram_overlay(
                    ui.ctx(),
                    Some(&hist),
                    HistogramMode::RgbLuma,
                    Some(edit),
                    false,
                );
            });
            out.textures_delta.clear();
        }
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            collect_shape_texts(&clipped.shape, &mut texts);
        }
        assert!(texts.iter().any(|t| t == "CROP"));
        assert!(texts.iter().any(|t| t.contains("Histogram")));
        assert!(texts.iter().any(|t| t.contains("Auto (A)")));
    }

    #[test]
    fn offline_shoot_banner_names_disconnected_drive_and_root_path() {
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024.0, 200.0),
                )),
                ..Default::default()
            },
            |ui| {
                show_offline_shoot_banner(ui, "TravelSSD", Path::new("/mnt/travel"));
            },
        );
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            collect_shape_texts(&clipped.shape, &mut texts);
        }
        out.textures_delta.clear();
        let joined = texts.join(" | ");
        assert!(joined.contains("OFFLINE (READ-ONLY)"), "texts={joined}");
        assert!(joined.contains("TravelSSD"), "texts={joined}");
        assert!(joined.contains("/mnt/travel"), "texts={joined}");
    }

    #[test]
    fn gallery_bar_renders_shoot_and_galleries_with_read_only_badge() {
        use crate::shoot::GalleryKind;

        let galleries = vec![
            ReadOnlyGallery {
                kind: GalleryKind::Delivered,
                rel_path: "delivered/juliana".into(),
                abs_path: PathBuf::from("/shoot/delivered/juliana"),
                photos: Vec::new(),
            },
            ReadOnlyGallery {
                kind: GalleryKind::Exported,
                rel_path: "exported/social".into(),
                abs_path: PathBuf::from("/shoot/exported/social"),
                photos: Vec::new(),
            },
        ];
        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024.0, 200.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_gallery_bar(ui, 5, &galleries, Some("delivered/juliana"));
            },
        );
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            collect_shape_texts(&clipped.shape, &mut texts);
        }
        out.textures_delta.clear();
        let joined = texts.join(" | ");
        assert!(joined.contains("Shoot (5)"), "texts={joined}");
        assert!(joined.contains("delivered/juliana (0)"), "texts={joined}");
        assert!(joined.contains("exported/social (0)"), "texts={joined}");
        assert!(joined.contains("READ-ONLY"), "texts={joined}");
    }
}
