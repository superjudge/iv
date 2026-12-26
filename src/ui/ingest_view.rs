use std::path::PathBuf;

use egui::{
    Align, Align2, Button, Color32, ComboBox, CornerRadius, Frame, Margin, ProgressBar, RichText,
    Stroke, Window,
};

use super::session::{IngestSessionState, PendingIngestDiscard};
use super::theme::{
    AMBER_ACCENT, AMBER_DEEP, BANNER_WARN_BG, BANNER_WARN_TEXT, BANNER_WARN_TITLE, CANVAS_BG,
    COMMAND_GREEN, ERROR_RED, ERROR_SOFT, PILL_ACTIVE_BG, SKY_ACCENT, SLATE_MUTED, SUCCESS_GREEN,
    TEXT_LIGHT_205, TEXT_MUTED_130, TEXT_MUTED_135, TEXT_MUTED_165, TITLE_SLATE,
};
use crate::ingest::history::IngestDisposition;
use crate::ingest::plan::{IngestPlan, IngestRefusal, IngestTargetMode};

/// Actions emitted by user interactions inside the **Ingest** panels and modals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestViewAction {
    None,
    SelectRoot(usize),
    OpenPlanModal,
    ConfirmExecute,
    CancelPlanModal,
    Close,
    OpenResultShoot(PathBuf),
    ConfirmDiscard,
    CancelDiscard,
    ToggleShowHandled,
    SetTargetByDate,
    SetNamedShootSlug(String),
    ClearSelection,
    SelectAllVisible,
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

/// Renders the compact **Ingest** header bar, target **Library Root** selector, live mark/edit
/// counters, video warning banner, progress bar, and completion summary.
pub fn show_ingest_top_panel(ui: &mut egui::Ui, state: &IngestSessionState) -> IngestViewAction {
    let mut action = IngestViewAction::None;

    Frame::NONE
        .fill(Color32::from_rgb(18, 21, 27))
        .stroke(Stroke::new(1.0, Color32::from_rgb(38, 44, 54)))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("INGEST")
                        .strong()
                        .size(13.5)
                        .color(TITLE_SLATE),
                );
                if !state.source_label.is_empty() {
                    ui.separator();
                    ui.label(
                        RichText::new(&state.source_label)
                            .strong()
                            .size(12.5)
                            .color(Color32::WHITE),
                    );
                }
                if let Some(src_path) = &state.source_path {
                    ui.label(
                        RichText::new(src_path.display().to_string())
                            .monospace()
                            .size(11.0)
                            .color(TEXT_MUTED_130),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(Button::new("Close"))
                        .on_hover_text("Leave Ingest view (background jobs keep running)")
                        .clicked()
                    {
                        action = IngestViewAction::Close;
                    }

                    let can_review = !state.scanning
                        && state.scan.is_some()
                        && (state.plan.is_some() || state.selected_root().is_some());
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

            ui.add_space(4.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Target:").size(11.5).color(SLATE_MUTED));
                if state.online_roots.is_empty() {
                    ui.label(
                        RichText::new("No online [[library_roots]] available")
                            .size(11.5)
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

                if !state.photos.is_empty() {
                    let counts = state.counts();
                    let edited = state.edited_count();
                    ui.separator();
                    ui.label(
                        RichText::new(format!(
                            "keep {} · rej {} · trash {} · new {}",
                            counts.kept, counts.rejected, counts.trashed, counts.unhandled
                        ))
                        .monospace()
                        .size(11.0)
                        .color(TEXT_LIGHT_205),
                    );
                    if edited > 0 {
                        ui.label(
                            RichText::new(format!("· {edited} edited"))
                                .monospace()
                                .size(11.0)
                                .color(AMBER_ACCENT),
                        );
                    }
                    let handled_count = state.hidden_count();
                    if handled_count > 0 {
                        let toggle_label = if state.show_handled {
                            format!("Hide handled ({handled_count})")
                        } else {
                            format!("Show handled ({handled_count})")
                        };
                        if ui
                            .small_button(toggle_label)
                            .on_hover_text(
                                "Toggle visibility of previously ingested or Trash-skipped photos from ingest history",
                            )
                            .clicked()
                        {
                            action = IngestViewAction::ToggleShowHandled;
                        }
                    }
                    if let Some(active) = state.active_idx.and_then(|i| state.photos.get(i)) {
                        if state.is_selected(&active.key) {
                            ui.label(
                                RichText::new("[SELECTED]")
                                    .monospace()
                                    .size(10.5)
                                    .color(SKY_ACCENT),
                            );
                        }
                        if let Some(disp) = state.disposition_for(&active.key) {
                            let (badge, color) = match disp {
                                IngestDisposition::Copied => ("[ingested]", COMMAND_GREEN),
                                IngestDisposition::SkippedTrash => ("[skipped]", AMBER_ACCENT),
                            };
                            ui.label(RichText::new(badge).monospace().size(10.5).color(color));
                        } else if let Some(qstate) = state.in_flight_state_for(&active.key) {
                            let (badge, color) = match qstate {
                                super::jobs::IngestItemQueueState::Ingesting => {
                                    ("[ingesting…]", SKY_ACCENT)
                                }
                                super::jobs::IngestItemQueueState::Queued => {
                                    ("[queued…]", AMBER_ACCENT)
                                }
                            };
                            ui.label(RichText::new(badge).monospace().size(10.5).color(color));
                        }
                    }
                    ui.label(
                        RichText::new("· read-only source")
                            .monospace()
                            .size(10.5)
                            .color(TEXT_MUTED_130),
                    );
                }
            });

            if state.scan.is_some() {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Mode:").size(11.5).color(SLATE_MUTED));
                    let is_by_date = matches!(state.target_mode, IngestTargetMode::ByDate);
                    if ui
                        .selectable_label(is_by_date, "By Date")
                        .on_hover_text("Group photos into <YYYY>/<YYYY-MM-DD>/ (:named-shoot clear)")
                        .clicked()
                        && !is_by_date
                    {
                        action = IngestViewAction::SetTargetByDate;
                    }
                    ui.label(
                        RichText::new("Named Shoot:")
                            .size(11.5)
                            .color(SLATE_MUTED),
                    );
                    let mut slug_buf = state.slug_input.clone();
                    let edit_resp = ui.add(
                        egui::TextEdit::singleline(&mut slug_buf)
                            .desired_width(150.0)
                            .hint_text("slug (e.g. lofoten)"),
                    );
                    if edit_resp.changed() {
                        action = IngestViewAction::SetNamedShootSlug(slug_buf);
                    }
                    if let Some(err) = &state.slug_error {
                        ui.label(RichText::new(err).size(10.5).color(ERROR_SOFT));
                    }

                    ui.separator();
                    let selected_count = state.selected_count();
                    if selected_count > 0 {
                        let range_tag = if state.range_selection_active() {
                            " [RANGE]"
                        } else {
                            ""
                        };
                        ui.label(
                            RichText::new(format!("{selected_count} selected{range_tag}"))
                                .monospace()
                                .size(11.0)
                                .color(SKY_ACCENT),
                        );
                        if ui
                            .small_button("Clear")
                            .on_hover_text("Clear batch selection (M / :select clear)")
                            .clicked()
                        {
                            action = IngestViewAction::ClearSelection;
                        }
                    } else {
                        ui.label(
                            RichText::new("All un-ingested (m toggle · V range)")
                                .monospace()
                                .size(10.5)
                                .color(TEXT_MUTED_130),
                        );
                        if ui
                            .small_button("Select all")
                            .on_hover_text("Select all visible photos (:select all)")
                            .clicked()
                        {
                            action = IngestViewAction::SelectAllVisible;
                        }
                    }
                });
            }

            if let Some(scan) = &state.scan
                && scan.video_count > 0
            {
                ui.add_space(6.0);
                let samples = if scan.video_examples.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", scan.video_examples.join(", "))
                };
                Frame::NONE
                    .fill(BANNER_WARN_BG)
                    .stroke(Stroke::new(1.0, AMBER_DEEP))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "Warning: {} un-copied video file(s) detected{samples} — v1 Ingest copies photos (JPEG + RAW) only.",
                                scan.video_count
                            ))
                            .size(11.5)
                            .color(BANNER_WARN_TITLE),
                        );
                    });
            }

            if state.executing {
                ui.add_space(6.0);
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
                        .size(11.5)
                        .color(Color32::WHITE),
                    );
                    ui.add(ProgressBar::new(frac).show_percentage());
                } else {
                    ui.spinner();
                }
            }

            if let Some(summary) = &state.last_summary {
                ui.add_space(6.0);
                let border = if summary.errors.is_empty() {
                    SUCCESS_GREEN
                } else {
                    AMBER_DEEP
                };
                Frame::NONE
                    .fill(Color32::from_rgb(20, 32, 26))
                    .stroke(Stroke::new(1.0, border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        let manifest_note = if summary.manifests_written > 0 {
                            format!(", {} manifest(s) updated", summary.manifests_written)
                        } else {
                            String::new()
                        };
                        ui.label(
                            RichText::new(format!(
                                "Ingest complete: {} file(s) copied ({}), {} trash skipped, {} skipped existing, {} renamed{manifest_note}",
                                summary.files_copied,
                                format_bytes(summary.bytes_copied),
                                summary.trash_skipped,
                                summary.skipped_existing,
                                summary.renamed
                            ))
                            .strong()
                            .size(11.5)
                            .color(if summary.errors.is_empty() {
                                COMMAND_GREEN
                            } else {
                                AMBER_ACCENT
                            }),
                        );
                        if !summary.errors.is_empty() {
                            for err in summary.errors.iter().take(4) {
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
            } else if let Some(err) = &state.last_error {
                ui.add_space(6.0);
                Frame::NONE
                    .fill(Color32::from_rgb(42, 20, 22))
                    .stroke(Stroke::new(1.0, ERROR_SOFT))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!("Ingest failed: {err}"))
                                .size(11.5)
                                .color(ERROR_SOFT),
                        );
                    });
            }
        });

    action
}

/// Renders the centered placeholder when the **Ingest Source** is unset, scanning, failed, or empty.
pub fn show_ingest_empty_or_status(ui: &mut egui::Ui, state: &IngestSessionState) {
    let rect = ui.available_rect_before_wrap();
    ui.painter().rect_filled(rect, 0.0, CANVAS_BG);
    ui.centered_and_justified(|ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(rect.height() * 0.22);
            if state.source_path.is_none() {
                ui.label(
                    RichText::new("No Ingest Source selected")
                        .size(15.0)
                        .color(TEXT_MUTED_165),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Run :ingest <path> or drag a mounted camera card / folder here")
                        .monospace()
                        .size(12.0)
                        .color(SKY_ACCENT),
                );
            } else if state.scanning {
                ui.spinner();
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Scanning Ingest Source…")
                        .size(13.0)
                        .color(TEXT_MUTED_135),
                );
            } else if let Some(err) = &state.scan_error {
                ui.label(
                    RichText::new(format!("Failed to scan source: {err}"))
                        .size(13.0)
                        .color(ERROR_SOFT),
                );
            } else {
                ui.label(
                    RichText::new("No supported photos (JPEG or RAW) found on this source.")
                        .size(13.0)
                        .color(TEXT_MUTED_135),
                );
            }
        });
    });
}

/// Renders active **Ingest** modals (dry-run **Ingest Plan** and discard confirmation).
pub fn show_ingest_modals(ctx: &egui::Context, state: &IngestSessionState) -> IngestViewAction {
    if let Some(pending) = &state.pending_discard {
        return show_discard_modal(ctx, state, pending);
    }
    if state.plan_modal_open
        && let Some(plan) = &state.plan
    {
        return show_ingest_plan_modal(ctx, plan);
    }
    IngestViewAction::None
}

fn show_discard_modal(
    ctx: &egui::Context,
    state: &IngestSessionState,
    pending: &PendingIngestDiscard,
) -> IngestViewAction {
    let mut action = IngestViewAction::None;
    let counts = state.counts();
    let marked = counts.kept + counts.rejected + counts.trashed;
    let edited = state.edited_count();
    let verb = match pending {
        PendingIngestDiscard::CloseIngest => "leave Ingest",
        PendingIngestDiscard::QuitApp => "quit iv",
        PendingIngestDiscard::OpenShoot { .. } => "open another Shoot",
        PendingIngestDiscard::OpenNewIngest { .. } => "switch Ingest Sources",
    };

    Window::new("Discard un-executed Ingest changes?")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .fixed_size([400.0, 0.0])
        .show(ctx, |ui| {
            ui.label(
                RichText::new(format!(
                    "You have {marked} mark(s) and {edited} edit(s) in memory that have not been executed yet."
                ))
                .size(12.5)
                .color(Color32::WHITE),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(format!(
                    "Because the Ingest Source stays strictly read-only, continuing to {verb} will discard these changes."
                ))
                .size(11.5)
                .color(TEXT_MUTED_135),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Keep Working").clicked() {
                    action = IngestViewAction::CancelDiscard;
                }
                if ui
                    .add(
                        Button::new(RichText::new("Discard Changes").color(Color32::WHITE))
                            .fill(ERROR_RED),
                    )
                    .clicked()
                {
                    action = IngestViewAction::ConfirmDiscard;
                }
            });
        });

    action
}

fn show_ingest_plan_modal(ctx: &egui::Context, plan: &IngestPlan) -> IngestViewAction {
    let mut action = IngestViewAction::None;
    Window::new("Ingest Plan")
        .collapsible(false)
        .resizable(false)
        .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
        .fixed_size([520.0, 0.0])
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

            let scope_str = match plan.selected_batch_count {
                Some(n) => format!("Selected batch ({n} photo(s))"),
                None => "All un-ingested photos".to_string(),
            };
            let mode_str = match &plan.target_mode {
                IngestTargetMode::ByDate => "By Date".to_string(),
                IngestTargetMode::NamedShoot { slug, .. } => format!("Named Shoot ({slug})"),
            };
            ui.label(
                RichText::new(format!("Scope: {scope_str} · Mode: {mode_str}"))
                    .monospace()
                    .size(11.0)
                    .color(SKY_ACCENT),
            );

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

            if plan.excluded_handled_count > 0 {
                ui.label(
                    RichText::new(format!(
                        "Hiding {} already-handled photo(s) from ingest history",
                        plan.excluded_handled_count
                    ))
                    .size(11.5)
                    .color(TEXT_MUTED_135),
                );
            }
            if plan.trash_skipped_count > 0 {
                ui.label(
                    RichText::new(format!(
                        "Skipping {} Trash-marked photo(s) (not copied; source untouched)",
                        plan.trash_skipped_count
                    ))
                    .size(11.5)
                    .color(AMBER_ACCENT),
                );
            }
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
                    let manifest_tag = if shoot.will_write_manifest {
                        " · writes .iv.json"
                    } else {
                        ""
                    };
                    ui.label(
                        RichText::new(format!(
                            "• {}  (selected: {}, root: {}, rejected: {}, trash skip: {}, on disk: {}){manifest_tag}",
                            shoot.shoot_rel_path,
                            shoot.selected_slot_count,
                            shoot.root_slot_count,
                            shoot.rejected_slot_count,
                            shoot.trash_skipped_count,
                            shoot.already_present_count,
                        ))
                        .monospace()
                        .size(10.5)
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
                let label = if plan.total_files_to_copy == 0 && plan.trash_skipped_count > 0 {
                    "Apply"
                } else {
                    "Copy Photos"
                };
                if ui
                    .add_enabled(
                        executable,
                        Button::new(RichText::new(label).color(Color32::WHITE)).fill(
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
