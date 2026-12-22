use std::path::PathBuf;

use egui::{
    Align, Align2, Button, Color32, ComboBox, CornerRadius, Frame, Margin, ProgressBar, RichText,
    ScrollArea, Stroke, Window,
};

use super::session::IngestSessionState;
use super::theme::{
    AMBER_ACCENT, AMBER_DEEP, BANNER_WARN_BG, BANNER_WARN_TEXT, BANNER_WARN_TITLE, CANVAS_BG,
    COMMAND_GREEN, ERROR_SOFT, PILL_ACTIVE_BG, SKY_ACCENT, SLATE_MUTED, SUCCESS_GREEN,
    TEXT_LIGHT_205, TEXT_MUTED_115, TEXT_MUTED_130, TEXT_MUTED_135, TEXT_MUTED_165, TITLE_SLATE,
};
use crate::ingest::IngestDateSource;
use crate::ingest::plan::{IngestPlan, IngestRefusal};

/// Actions emitted by user interactions inside [`show_ingest_view`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestViewAction {
    None,
    SelectRoot(usize),
    OpenPlanModal,
    ConfirmExecute,
    CancelPlanModal,
    Close,
    OpenResultShoot(PathBuf),
}

fn format_bytes(bytes: u64) -> String {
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

/// Renders the **Ingest** view (source header, video warning, date-grouped shoots, and dry-run **Ingest Plan** modal).
pub fn show_ingest_view(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    state: &IngestSessionState,
) -> IngestViewAction {
    let mut action = IngestViewAction::None;
    let rect = ui.available_rect_before_wrap();
    ui.painter().rect_filled(rect, 0.0, CANVAS_BG);

    Frame::NONE
        .inner_margin(Margin::same(16))
        .show(ui, |ui| {
            // Header bar
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("INGEST")
                        .strong()
                        .size(16.0)
                        .color(TITLE_SLATE),
                );
                if !state.source_label.is_empty() {
                    ui.separator();
                    ui.label(
                        RichText::new(&state.source_label)
                            .strong()
                            .size(14.0)
                            .color(Color32::WHITE),
                    );
                }
                if let Some(src_path) = &state.source_path {
                    ui.label(
                        RichText::new(src_path.display().to_string())
                            .monospace()
                            .size(11.5)
                            .color(TEXT_MUTED_130),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled(!state.executing, Button::new("Close"))
                        .on_hover_text("Leave Ingest view")
                        .clicked()
                    {
                        action = IngestViewAction::Close;
                    }

                    let can_review = !state.executing && !state.scanning && state.plan.is_some();
                    if ui
                        .add_enabled(
                            can_review,
                            Button::new(RichText::new("Review Ingest Plan").color(Color32::WHITE))
                                .fill(if can_review {
                                    PILL_ACTIVE_BG
                                } else {
                                    Color32::from_gray(45)
                                }),
                        )
                        .on_hover_text("Review dry-run Ingest Plan (:execute)")
                        .clicked()
                    {
                        action = IngestViewAction::OpenPlanModal;
                    }
                });
            });

            ui.add_space(6.0);

            // Target Library Root selector row
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Target Library Root:")
                        .size(12.0)
                        .color(SLATE_MUTED),
                );
                if state.online_roots.is_empty() {
                    ui.label(
                        RichText::new("No online [[library_roots]] available")
                            .size(12.0)
                            .color(AMBER_ACCENT),
                    );
                } else {
                    let selected_label = state
                        .selected_root()
                        .map(|r| {
                            if r.ingest_default {
                                format!("{} (default)", r.name)
                            } else {
                                r.name.clone()
                            }
                        })
                        .unwrap_or_else(|| "Select…".to_string());
                    let prev_idx = state.selected_root_idx;
                    let mut chosen_idx = prev_idx;
                    ComboBox::from_id_salt("ingest_target_root")
                        .selected_text(selected_label)
                        .show_ui(ui, |ui| {
                            for (idx, root) in state.online_roots.iter().enumerate() {
                                let label = if root.ingest_default {
                                    format!("{} (default) — {}", root.name, root.path.display())
                                } else {
                                    format!("{} — {}", root.name, root.path.display())
                                };
                                ui.selectable_value(&mut chosen_idx, Some(idx), label);
                            }
                        });
                    if chosen_idx != prev_idx
                        && let Some(idx) = chosen_idx
                    {
                        action = IngestViewAction::SelectRoot(idx);
                    }
                }

                if let Some(scan) = &state.scan {
                    ui.separator();
                    ui.label(
                        RichText::new(format!("{} photo(s)", scan.items.len()))
                            .monospace()
                            .size(11.5)
                            .color(TEXT_LIGHT_205),
                    );
                    if let Some(plan) = &state.plan {
                        ui.label(
                            RichText::new(format!(
                                "· {} to copy ({})",
                                plan.total_files_to_copy,
                                format_bytes(plan.total_bytes_to_copy)
                            ))
                            .monospace()
                            .size(11.5)
                            .color(SKY_ACCENT),
                        );
                    }
                }
            });

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            // Prominent un-copied video warning banner
            if let Some(scan) = &state.scan
                && scan.video_count > 0
            {
                let samples = if scan.video_examples.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", scan.video_examples.join(", "))
                };
                Frame::NONE
                    .fill(BANNER_WARN_BG)
                    .stroke(Stroke::new(1.0, AMBER_DEEP))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "Warning: {} un-copied video file(s) detected on this Ingest Source",
                                scan.video_count
                            ))
                            .strong()
                            .size(12.5)
                            .color(BANNER_WARN_TITLE),
                        );
                        ui.label(
                            RichText::new(format!(
                                "v1 Ingest copies supported photo formats (JPEG + RAW) only{samples}. Do not format the card before copying videos separately."
                            ))
                            .size(11.5)
                            .color(BANNER_WARN_TEXT),
                        );
                    });
                ui.add_space(8.0);
            }

            // Progress bar while executing
            if state.executing {
                Frame::NONE
                    .fill(Color32::from_rgb(24, 30, 40))
                    .stroke(Stroke::new(1.0, PILL_ACTIVE_BG))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        if let Some(prog) = &state.progress {
                            let frac = if prog.total > 0 {
                                prog.completed as f32 / prog.total as f32
                            } else {
                                0.0
                            };
                            ui.label(
                                RichText::new(format!(
                                    "{} ({}/{})",
                                    prog.stage, prog.completed, prog.total
                                ))
                                .monospace()
                                .size(12.0)
                                .color(Color32::WHITE),
                            );
                            ui.add(ProgressBar::new(frac).show_percentage());
                        } else {
                            ui.spinner();
                        }
                    });
                ui.add_space(8.0);
            }

            // Completion summary or error banner
            if let Some(summary) = &state.last_summary {
                let border = if summary.errors.is_empty() {
                    SUCCESS_GREEN
                } else {
                    AMBER_DEEP
                };
                Frame::NONE
                    .fill(Color32::from_rgb(20, 32, 26))
                    .stroke(Stroke::new(1.0, border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "Ingest complete: {} file(s) copied ({}), {} skipped existing, {} renamed",
                                summary.files_copied,
                                format_bytes(summary.bytes_copied),
                                summary.skipped_existing,
                                summary.renamed
                            ))
                            .strong()
                            .size(12.5)
                            .color(if summary.errors.is_empty() {
                                COMMAND_GREEN
                            } else {
                                AMBER_ACCENT
                            }),
                        );
                        if !summary.errors.is_empty() {
                            for err in summary.errors.iter().take(5) {
                                ui.label(RichText::new(err).size(11.0).color(ERROR_SOFT));
                            }
                        }
                        if !summary.shoots_touched.is_empty() {
                            ui.add_space(4.0);
                            ui.horizontal_wrapped(|ui| {
                                for shoot_path in &summary.shoots_touched {
                                    let label = shoot_path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("shoot");
                                    if ui
                                        .small_button(format!("Open {label}"))
                                        .on_hover_text(shoot_path.display().to_string())
                                        .clicked()
                                    {
                                        action =
                                            IngestViewAction::OpenResultShoot(shoot_path.clone());
                                    }
                                }
                            });
                        }
                    });
                ui.add_space(8.0);
            } else if let Some(err) = &state.last_error {
                Frame::NONE
                    .fill(Color32::from_rgb(42, 20, 22))
                    .stroke(Stroke::new(1.0, ERROR_SOFT))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("Ingest failed: {err}"))
                                .size(12.0)
                                .color(ERROR_SOFT),
                        );
                    });
                ui.add_space(8.0);
            }

            // Main body
            if state.source_path.is_none() {
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("No Ingest Source selected")
                                .size(15.0)
                                .color(TEXT_MUTED_165),
                        );
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(
                                "Run :ingest <path> or drag a mounted camera card / folder here",
                            )
                            .monospace()
                            .size(12.0)
                            .color(SKY_ACCENT),
                        );
                    });
                });
                return;
            }

            if state.scanning {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(
                        RichText::new("Scanning Ingest Source…")
                            .size(13.0)
                            .color(TEXT_MUTED_135),
                    );
                });
                return;
            }

            if let Some(err) = &state.scan_error {
                ui.label(
                    RichText::new(format!("Failed to scan source: {err}"))
                        .size(13.0)
                        .color(ERROR_SOFT),
                );
                return;
            }

            if let Some(plan) = &state.plan {
                show_planned_shoots_list(ui, plan);
            } else if let Some(scan) = &state.scan {
                if scan.items.is_empty() {
                    ui.label(
                        RichText::new("No supported photos (JPEG or RAW) found on this source.")
                            .size(13.0)
                            .color(TEXT_MUTED_135),
                    );
                } else {
                    ui.label(
                        RichText::new(format!(
                            "Found {} photo(s). Configure or mount an online [[library_roots]] entry to plan Ingest.",
                            scan.items.len()
                        ))
                        .size(13.0)
                        .color(AMBER_ACCENT),
                    );
                }
            }
        });

    if state.plan_modal_open
        && let Some(plan) = &state.plan
    {
        match show_ingest_plan_modal(ctx, plan) {
            IngestViewAction::None => {}
            modal_act => action = modal_act,
        }
    }

    action
}

fn show_planned_shoots_list(ui: &mut egui::Ui, plan: &IngestPlan) {
    if plan.shoots.is_empty() {
        ui.label(
            RichText::new("No supported photos (JPEG or RAW) found on this source.")
                .size(13.0)
                .color(TEXT_MUTED_135),
        );
        return;
    }

    ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for shoot in &plan.shoots {
                Frame::NONE
                    .fill(Color32::from_rgb(24, 27, 34))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(44, 50, 62)))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::same(10))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(&shoot.shoot_rel_path)
                                    .monospace()
                                    .strong()
                                    .size(13.0)
                                    .color(Color32::WHITE),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{} item(s) · {} already on disk",
                                    shoot.root_slot_count, shoot.already_present_count
                                ))
                                .monospace()
                                .size(11.0)
                                .color(TEXT_MUTED_130),
                            );
                        });
                        ui.add_space(4.0);
                        for item in &shoot.items {
                            ui.horizontal(|ui| {
                                let name_color = if item.already_present {
                                    TEXT_MUTED_115
                                } else {
                                    TEXT_LIGHT_205
                                };
                                let label = if item.resolved_stem != item.original_stem {
                                    format!("{} → {}", item.original_stem, item.resolved_stem)
                                } else {
                                    item.original_stem.clone()
                                };
                                ui.label(
                                    RichText::new(label)
                                        .monospace()
                                        .size(11.5)
                                        .color(name_color),
                                );
                                if item.already_present {
                                    ui.label(
                                        RichText::new("[on disk]")
                                            .monospace()
                                            .size(10.5)
                                            .color(COMMAND_GREEN),
                                    );
                                }
                                if item.resolved_stem != item.original_stem {
                                    ui.label(
                                        RichText::new("[renamed]")
                                            .monospace()
                                            .size(10.5)
                                            .color(AMBER_ACCENT),
                                    );
                                }
                                if item.date_source != IngestDateSource::Exif {
                                    ui.label(
                                        RichText::new("[mtime]")
                                            .monospace()
                                            .size(10.5)
                                            .color(SKY_ACCENT),
                                    );
                                }
                            });
                        }
                    });
                ui.add_space(6.0);
            }
        });
}

fn show_ingest_plan_modal(ctx: &egui::Context, plan: &IngestPlan) -> IngestViewAction {
    let mut action = IngestViewAction::None;
    Window::new("Ingest Plan")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .fixed_size([480.0, 0.0])
        .show(ctx, |ui| {
            ui.label(
                RichText::new(format!(
                    "Target Library Root: {} ({})",
                    plan.target_root_name,
                    plan.target_root_path.display()
                ))
                .strong()
                .size(12.5)
                .color(Color32::WHITE),
            );
            ui.add_space(6.0);

            let free_str = plan
                .available_bytes
                .map_or_else(|| "unknown".to_string(), format_bytes);
            ui.label(
                RichText::new(format!(
                    "To copy: {} file(s) across {} photo(s) ({}) · Free space: {}",
                    plan.total_files_to_copy,
                    plan.total_items_to_copy,
                    format_bytes(plan.total_bytes_to_copy),
                    free_str
                ))
                .monospace()
                .size(11.5)
                .color(TEXT_LIGHT_205),
            );

            if plan.already_present_count > 0 {
                ui.label(
                    RichText::new(format!(
                        "Skipping {} already-present identical photo(s)",
                        plan.already_present_count
                    ))
                    .size(11.5)
                    .color(COMMAND_GREEN),
                );
            }
            if plan.mtime_fallback_count > 0 {
                ui.label(
                    RichText::new(format!(
                        "Note: {} photo(s) lack EXIF capture date and use file mtime",
                        plan.mtime_fallback_count
                    ))
                    .size(11.5)
                    .color(SKY_ACCENT),
                );
            }
            if plan.video_count > 0 {
                ui.label(
                    RichText::new(format!(
                        "Warning: {} video file(s) on source will NOT be copied",
                        plan.video_count
                    ))
                    .size(11.5)
                    .color(AMBER_ACCENT),
                );
            }

            if !plan.shoots.is_empty() {
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                for shoot in &plan.shoots {
                    ui.label(
                        RichText::new(format!(
                            "• {}  (root: {}, selected: {}, rejected: {}, on disk: {})",
                            shoot.shoot_rel_path,
                            shoot.root_slot_count,
                            shoot.selected_slot_count,
                            shoot.rejected_slot_count,
                            shoot.already_present_count,
                        ))
                        .monospace()
                        .size(11.0)
                        .color(TEXT_LIGHT_205),
                    );
                }
            }

            if !plan.renames.is_empty() {
                ui.add_space(6.0);
                ui.separator();
                ui.label(
                    RichText::new("Filename disambiguations:")
                        .strong()
                        .size(11.5)
                        .color(AMBER_ACCENT),
                );
                for rename in &plan.renames {
                    ui.label(
                        RichText::new(format!(
                            "  {} → {} ({})",
                            rename.original_stem, rename.resolved_stem, rename.reason
                        ))
                        .monospace()
                        .size(10.5)
                        .color(BANNER_WARN_TEXT),
                    );
                }
            }

            if !plan.refusals.is_empty() {
                ui.add_space(6.0);
                ui.separator();
                for refusal in &plan.refusals {
                    let msg = match refusal {
                        IngestRefusal::TargetRootOffline(p) => {
                            format!("Target Library Root is offline: {}", p.display())
                        }
                        IngestRefusal::InsufficientSpace {
                            required_bytes,
                            available_bytes,
                        } => format!(
                            "Insufficient free space: need {}, only {} available",
                            format_bytes(*required_bytes),
                            format_bytes(*available_bytes)
                        ),
                        IngestRefusal::UnsafePath(msg) => format!("Unsafe target path: {msg}"),
                    };
                    ui.label(RichText::new(msg).size(11.5).color(ERROR_SOFT));
                }
            }

            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Cancel").clicked() {
                    action = IngestViewAction::CancelPlanModal;
                }
                let executable = plan.is_executable();
                if ui
                    .add_enabled(
                        executable,
                        Button::new(RichText::new("Copy Photos").color(Color32::WHITE)).fill(
                            if executable {
                                PILL_ACTIVE_BG
                            } else {
                                Color32::from_gray(45)
                            },
                        ),
                    )
                    .clicked()
                {
                    action = IngestViewAction::ConfirmExecute;
                }
            });
        });
    action
}
