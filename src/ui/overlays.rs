use std::path::Path;

use chrono::NaiveDateTime;
use egui::{
    Align, Align2, Area, Button, Color32, CornerRadius, Frame, Grid, Label, Margin, Order, Panel,
    ProgressBar, RichText, Sides, Slider, Stroke, Window, vec2,
};

use crate::model::{
    AspectPreset, EditParams, ExifSummary, Mark, apply_aspect_preset,
    clamp_crop_to_rotated_bounds,
};
use crate::shoot::PhotoItem;
use crate::shoot::execute::{ExecuteProgress, ExecuteSummary};
use crate::ui::keymap::{Filter, KeyRouter, Mode};

/// Crate version prefixed with `v`, sourced directly from `Cargo.toml`.
pub const APP_VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Actions triggered by clicking interactive controls in the bottom status bar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusBarAction {
    None,
    ToggleSidebar,
    ToggleGrid,
    ToggleEdit,
    CycleFilter,
    Execute,
    ToggleHelp,
}

/// Output from the collapsible Edit drawer panel.
#[derive(Debug, Clone, Default)]
pub struct EditDrawerOutput {
    pub updated_edit: Option<EditParams>,
    pub straighten_dragging: bool,
    pub close_requested: bool,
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
pub fn show_config_error_banner(
    ui: &mut egui::Ui,
    error_msg: &str,
    config_path: &Path,
) -> bool {
    let mut dismissed = false;
    Panel::top("config_error_banner")
        .frame(
            Frame::NONE
                .fill(Color32::from_rgb(120, 53, 15))
                .inner_margin(Margin::symmetric(12, 6)),
        )
        .show(ui, |ui| {
            Sides::new().shrink_left().show(
                ui,
                |ui| {
                    ui.label(
                        RichText::new("CONFIG WARNING:")
                            .strong()
                            .color(Color32::from_rgb(254, 243, 199)),
                    );
                    ui.add(
                        Label::new(
                            RichText::new(format!(
                                "{error_msg} (using defaults; config path: {})",
                                config_path.display()
                            ))
                            .color(Color32::from_rgb(254, 249, 195)),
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

/// Renders live `execute` progress or completion summary toast in the top-right corner.
///
/// Returns `true` if the user dismissed the completion toast.
pub fn show_execute_toast(
    ctx: &egui::Context,
    in_flight: bool,
    progress: Option<&ExecuteProgress>,
    last_summary: Option<&ExecuteSummary>,
    last_error: Option<&str>,
) -> bool {
    let mut dismiss = false;
    if !in_flight && last_summary.is_none() && last_error.is_none() {
        return false;
    }

    Area::new(egui::Id::new("execute_toast"))
        .anchor(Align2::RIGHT_TOP, vec2(-16.0, 16.0))
        .order(Order::Foreground)
        .show(ctx, |ui| {
            Frame::window(ui.style())
                .fill(Color32::from_rgba_unmultiplied(20, 24, 32, 240))
                .stroke(Stroke::new(1.0, Color32::from_rgb(56, 72, 96)))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_max_width(420.0);
                    if in_flight {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            let stage = progress.map_or("preparing", |p| p.stage.as_str());
                            ui.label(
                                RichText::new(format!("Executing ({stage})…"))
                                    .strong()
                                    .color(Color32::WHITE),
                            );
                        });
                        if let Some(p) = progress
                            && p.total > 0
                        {
                            let frac = (p.completed as f32 / p.total as f32).clamp(0.0, 1.0);
                            ui.add(
                                ProgressBar::new(frac)
                                    .text(format!("{} / {}", p.completed, p.total)),
                            );
                        }
                    } else if let Some(err) = last_error {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Execute failed")
                                    .strong()
                                    .color(Color32::from_rgb(248, 113, 113)),
                            );
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("×").clicked() {
                                    dismiss = true;
                                }
                            });
                        });
                        ui.label(RichText::new(err).color(Color32::from_rgb(254, 202, 202)));
                    } else if let Some(summary) = last_summary {
                        ui.horizontal(|ui| {
                            let has_issues =
                                !summary.conflicts.is_empty() || !summary.errors.is_empty();
                            let title_color = if has_issues {
                                Color32::from_rgb(251, 191, 36)
                            } else {
                                Color32::from_rgb(74, 222, 128)
                            };
                            ui.label(RichText::new("Execute finished").strong().color(title_color));
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if ui.small_button("×").clicked() {
                                    dismiss = true;
                                }
                            });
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
                        if !summary.conflicts.is_empty() {
                            ui.add_space(4.0);
                            for conflict in summary.conflicts.iter().take(4) {
                                ui.label(
                                    RichText::new(format!(
                                        "Conflict ({}): {}",
                                        conflict.stem, conflict.reason
                                    ))
                                    .size(11.5)
                                    .color(Color32::from_rgb(251, 191, 36)),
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
                        }
                        if !summary.errors.is_empty() {
                            ui.add_space(4.0);
                            for err in summary.errors.iter().take(4) {
                                ui.label(
                                    RichText::new(err)
                                        .size(11.5)
                                        .color(Color32::from_rgb(248, 113, 113)),
                                );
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
                    }
                });
        });

    dismiss
}

fn rotated_aspect(upright_dims: (u32, u32), rotate_90: u8) -> f32 {
    let (w, h) = if rotate_90 % 2 == 1 {
        (upright_dims.1, upright_dims.0)
    } else {
        upright_dims
    };
    (w.max(1) as f32) / (h.max(1) as f32)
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

/// Renders the collapsible right-hand `Edit` drawer (rotation, straighten, crop aspect, exposure, reset).
pub fn show_edit_drawer(
    ui: &mut egui::Ui,
    current_edit: EditParams,
    upright_dims: (u32, u32),
) -> EditDrawerOutput {
    let mut out = EditDrawerOutput::default();
    let mut draft = current_edit;
    let mut changed = false;

    Panel::right("edit_drawer")
        .resizable(false)
        .default_size(248.0)
        .show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("EDIT")
                        .strong()
                        .size(12.0)
                        .color(Color32::from_rgb(251, 191, 36)),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .small_button("Done (Esc)")
                        .on_hover_text("Exit Edit mode")
                        .clicked()
                    {
                        out.close_requested = true;
                    }
                });
            });
            ui.separator();

            ui.label(RichText::new("Rotate").strong().size(12.0));
            ui.horizontal(|ui| {
                if ui.button("↺ -90° (R)").clicked() {
                    apply_rotate_90_step(&mut draft, 3, upright_dims);
                    changed = true;
                }
                if ui.button("↻ +90° (r)").clicked() {
                    apply_rotate_90_step(&mut draft, 1, upright_dims);
                    changed = true;
                }
            });
            ui.add_space(8.0);

            ui.label(RichText::new("Straighten ([ / ])").strong().size(12.0));
            let straight_resp = ui.add(
                Slider::new(&mut draft.straighten_deg, -15.0..=15.0)
                    .step_by(0.1)
                    .fixed_decimals(1)
                    .suffix("°"),
            );
            out.straighten_dragging = straight_resp.dragged();
            if straight_resp.changed() {
                draft.crop = clamp_crop_to_rotated_bounds(
                    draft.crop,
                    rotated_aspect(upright_dims, draft.rotate_90),
                    draft.straighten_deg,
                );
                changed = true;
            }
            ui.add_space(8.0);

            ui.label(RichText::new("Aspect Ratio (c / f)").strong().size(12.0));
            let presets = [
                (AspectPreset::Free, "Free"),
                (AspectPreset::Original, "Orig"),
                (AspectPreset::Ratio4x5, "4:5"),
                (AspectPreset::Ratio1x1, "1:1"),
                (AspectPreset::Ratio3x2, "3:2"),
                (AspectPreset::Ratio16x9, "16:9"),
            ];
            ui.horizontal_wrapped(|ui| {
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
                    }
                }
            });
            ui.horizontal(|ui| {
                let orient_label = if draft.aspect_portrait {
                    "Orientation: Portrait (f)"
                } else {
                    "Orientation: Landscape (f)"
                };
                if ui.button(orient_label).clicked() {
                    draft.aspect_portrait = !draft.aspect_portrait;
                    draft.crop = apply_aspect_preset(
                        draft.crop,
                        draft.aspect,
                        draft.aspect_portrait,
                        rotated_aspect(upright_dims, draft.rotate_90),
                        draft.straighten_deg,
                    );
                    changed = true;
                }
            });
            ui.add_space(8.0);

            ui.label(RichText::new("Exposure (+ / -)").strong().size(12.0));
            let exp_resp = ui.add(
                Slider::new(&mut draft.exposure_ev, -2.0..=2.0)
                    .step_by(0.05)
                    .fixed_decimals(2)
                    .suffix(" EV"),
            );
            if exp_resp.changed() {
                changed = true;
            }
            ui.add_space(12.0);
            ui.separator();

            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!draft.is_identity(), Button::new("Reset All (0)"))
                    .clicked()
                {
                    draft.reset();
                    changed = true;
                }
            });
        });

    if changed {
        out.updated_edit = Some(draft);
    }
    out
}

#[allow(clippy::too_many_arguments)]
/// Renders the slim bottom status bar or active `:` command prompt.
pub fn show_status_bar(
    ui: &mut egui::Ui,
    mode: Mode,
    command_buffer: &str,
    pending_sequence: &str,
    filter: Filter,
    filtered_pos: Option<usize>,
    filtered_total: usize,
    total_photos: usize,
    active_photo: Option<&PhotoItem>,
    zoomed: bool,
    grid_view: bool,
    sidebar_open: bool,
    pending_execute_count: usize,
    execute_in_flight: bool,
    status_message: Option<&str>,
) -> StatusBarAction {
    let mut action = StatusBarAction::None;

    Panel::bottom("status_bar")
        .exact_size(30.0)
        .frame(
            Frame::NONE
                .fill(Color32::from_rgb(20, 23, 29))
                .stroke(Stroke::new(1.0, Color32::from_rgb(38, 44, 54)))
                .inner_margin(Margin::symmetric(10, 4)),
        )
        .show(ui, |ui| {
            let (left_act, right_act) = Sides::new().shrink_left().show(
                ui,
                |ui| {
                    let mut left_action = None;
                    if mode == Mode::Command {
                        Frame::NONE
                            .fill(Color32::from_rgb(109, 40, 217))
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
                            Color32::from_rgb(30, 58, 95),
                            Color32::WHITE,
                            "Hide folder list (s / <leader>s)",
                        )
                    } else {
                        (
                            Color32::from_rgb(38, 44, 54),
                            Color32::from_gray(210),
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
                        Mode::Normal => ("NORMAL", Color32::from_rgb(37, 99, 235)),
                        Mode::Edit => ("EDIT", Color32::from_rgb(217, 119, 6)),
                        Mode::Command => ("CMD", Color32::from_rgb(109, 40, 217)),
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

                    let filter_label = match filter {
                        Filter::All => None,
                        Filter::Unhandled => Some("UNHANDLED"),
                        Filter::Kept => Some("KEPT"),
                        Filter::Rejected => Some("REJECTED"),
                        Filter::Trash => Some("TRASH"),
                    };
                    if let Some(fl) = filter_label
                        && ui
                            .add(
                                Button::new(
                                    RichText::new(fl)
                                        .strong()
                                        .size(11.0)
                                        .color(Color32::from_rgb(186, 230, 253)),
                                )
                                .fill(Color32::from_rgb(30, 58, 95)),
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
                            .color(Color32::from_gray(205)),
                    );

                    if let Some(photo) = active_photo {
                        ui.separator();
                        let name = photo
                            .jpeg_path
                            .as_deref()
                            .or(photo.raw_path.as_deref())
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or(&photo.stem);
                        let pair_suffix =
                            if photo.jpeg_path.is_some() && photo.raw_path.is_some() {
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

                        let (mark_text, mark_bg) = match photo.mark {
                            Mark::Keep => ("KEEP", Color32::from_rgb(22, 163, 74)),
                            Mark::Reject => ("REJECT", Color32::from_rgb(234, 88, 12)),
                            Mark::Trash => ("TRASH", Color32::from_rgb(185, 28, 28)),
                            Mark::Unmarked => ("UNMARKED", Color32::from_rgb(55, 65, 81)),
                        };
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

                        if !photo.edit.is_identity() {
                            ui.label(
                                RichText::new("EDITED")
                                    .size(10.5)
                                    .color(Color32::from_rgb(251, 191, 36)),
                            );
                        }

                        if zoomed {
                            ui.label(
                                RichText::new("100%")
                                    .monospace()
                                    .size(11.0)
                                    .color(Color32::from_rgb(125, 211, 252)),
                            );
                        }
                        if grid_view {
                            ui.label(
                                RichText::new("GRID")
                                    .monospace()
                                    .size(11.0)
                                    .color(Color32::from_rgb(125, 211, 252)),
                            );
                        }

                        let exif_line = format_exif_line(&photo.exif, photo.capture_time);
                        if !exif_line.is_empty() && status_message.is_none() {
                            ui.separator();
                            ui.add(
                                Label::new(
                                    RichText::new(&exif_line)
                                        .size(11.5)
                                        .color(Color32::from_gray(165)),
                                )
                                .truncate(),
                            )
                            .on_hover_text(&exif_line);
                        }
                    }

                    if let Some(msg) = status_message {
                        ui.separator();
                        ui.add(
                            Label::new(
                                RichText::new(msg)
                                    .size(11.5)
                                    .color(Color32::from_rgb(251, 191, 36)),
                            )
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
                            .color(Color32::from_gray(115)),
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
                        Color32::from_rgb(21, 128, 61)
                    } else {
                        Color32::from_rgb(38, 44, 54)
                    };
                    let exec_btn = Button::new(
                        RichText::new(exec_text).size(11.0).color(Color32::WHITE),
                    )
                    .fill(exec_fill);
                    if ui
                        .add_enabled(!execute_in_flight && pending_execute_count > 0, exec_btn)
                        .on_hover_text("Run file moves and exports (<leader>x / :w)")
                        .clicked()
                    {
                        right_action = Some(StatusBarAction::Execute);
                    }

                    if mode != Mode::Edit
                        && let Some(photo) = active_photo
                    {
                        let can_edit = photo.jpeg_path.is_some();
                        let edit_resp = ui
                            .add_enabled(
                                can_edit,
                                Button::new(RichText::new("Edit").size(11.0)).small(),
                            )
                            .on_hover_text("Enter Edit mode (e / ,e)")
                            .on_disabled_hover_text("RAW-only photo: editing disabled");
                        if can_edit && edit_resp.clicked() {
                            right_action = Some(StatusBarAction::ToggleEdit);
                        }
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
                                .color(Color32::from_rgb(251, 191, 36)),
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
                                            .color(Color32::from_rgb(125, 211, 252)),
                                    );
                                    ui.label("");
                                    ui.label("");
                                    ui.end_row();
                                }
                                ui.label(
                                    RichText::new(&entry.keys)
                                        .monospace()
                                        .color(Color32::from_rgb(251, 191, 36)),
                                );
                                ui.label(
                                    RichText::new(&entry.command)
                                        .monospace()
                                        .color(Color32::from_rgb(134, 239, 172)),
                                );
                                ui.label(&entry.description);
                                ui.end_row();
                            }

                            ui.end_row();
                            ui.label(
                                RichText::new("Mouse")
                                    .strong()
                                    .size(12.5)
                                    .color(Color32::from_rgb(125, 211, 252)),
                            );
                            ui.label("");
                            ui.label("");
                            ui.end_row();

                            ui.label(
                                RichText::new("Hold Click / Drag")
                                    .monospace()
                                    .color(Color32::from_rgb(251, 191, 36)),
                            );
                            ui.label("");
                            ui.label("100% loupe zoom + pan (Normal mode)");
                            ui.end_row();

                            ui.label(
                                RichText::new("Drag Crop Handles")
                                    .monospace()
                                    .color(Color32::from_rgb(251, 191, 36)),
                            );
                            ui.label("");
                            ui.label("Resize or move crop frame (Edit mode)");
                            ui.end_row();
                        });
                });

            ui.separator();
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!("iv {APP_VERSION} · Press Esc or ? to close"))
                        .size(11.5)
                        .color(Color32::from_gray(150)),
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

    #[test]
    fn apply_rotate_90_step_updates_crop_for_new_orientation_and_bounds() {
        use crate::model::{CropRect, NormalizedTransform};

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
        let long_path = Path::new("/very/long/nested/config/directory/that/would/overflow/config.toml");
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
        let summary = ExecuteSummary {
            errors: (1..=6).map(|i| format!("error {i}")).collect(),
            ..Default::default()
        };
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
                let _ = show_execute_toast(ui.ctx(), false, None, Some(&summary), None);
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
            "expected '…and 2 more errors' in execute toast, got: {texts:?}"
        );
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
                    Mode::Normal,
                    "",
                    "",
                    Filter::All,
                    None,
                    0,
                    0,
                    None,
                    false,
                    false,
                    false,
                    0,
                    false,
                    None,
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
}
