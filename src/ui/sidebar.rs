use std::path::{Path, PathBuf};

use egui::{Color32, Panel, RichText, ScrollArea, Sense, Stroke, vec2};

use crate::shoot::ShootCounts;
use crate::shoot::library::{DriveStatus, LibraryDriveState};

/// Actions requested by user interaction in the library sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarAction {
    None,
    OpenShoot(PathBuf),
    RefreshLibrary,
    Collapse,
}

/// Formats shoot counts cleanly as `"<unhandled> / <kept>"` for sidebar rows.
pub fn format_shoot_counts_label(counts: &ShootCounts) -> String {
    format!("{} / {}", counts.unhandled, counts.kept)
}

/// Renders the collapsible library sidebar listing configured drives and shoot summaries.
#[allow(clippy::too_many_arguments)]
pub fn show_library_sidebar(
    ui: &mut egui::Ui,
    drives: &[LibraryDriveState],
    active_shoot_root: Option<&Path>,
    selected_shoot_path: Option<&Path>,
    sidebar_focused: bool,
    scroll_to_selected: bool,
    config_path: &Path,
    library_scanning: bool,
) -> SidebarAction {
    let mut action = SidebarAction::None;

    Panel::left("library_sidebar")
        .resizable(true)
        .default_size(264.0)
        .size_range(200.0..=420.0)
        .show(ui, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let header_color = if sidebar_focused {
                    Color32::from_rgb(56, 189, 248)
                } else {
                    Color32::from_rgb(148, 163, 184)
                };
                ui.label(
                    RichText::new("LIBRARY")
                        .strong()
                        .size(12.0)
                        .color(header_color),
                );
                if sidebar_focused {
                    ui.label(
                        RichText::new("[j/k · Enter]")
                            .monospace()
                            .size(10.0)
                            .color(Color32::from_rgb(125, 211, 252)),
                    );
                }
                if library_scanning {
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("«")
                        .on_hover_text("Hide sidebar (<leader>s)")
                        .clicked()
                    {
                        action = SidebarAction::Collapse;
                    }
                    if ui
                        .small_button("↻")
                        .on_hover_text("Rescan library (<leader>r)")
                        .clicked()
                    {
                        action = SidebarAction::RefreshLibrary;
                    }
                });
            });
            ui.separator();

            if drives.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("No [[library_roots]] configured.")
                        .color(Color32::from_gray(170)),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Add drives or year folders to:")
                        .size(11.5)
                        .color(Color32::from_gray(135)),
                );
                ui.label(
                    RichText::new(config_path.display().to_string())
                        .monospace()
                        .size(11.0)
                        .color(Color32::from_rgb(125, 211, 252)),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Or open directly with :open <path>")
                        .size(11.5)
                        .color(Color32::from_gray(135)),
                );
                return;
            }

            if let Some(active) = active_shoot_root {
                let in_library = drives
                    .iter()
                    .any(|d| d.shoots.iter().any(|s| s.abs_path == active));
                if !in_library {
                    let label = active
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("Direct shoot");
                    ui.label(
                        RichText::new("DIRECT SHOOT")
                            .size(10.5)
                            .strong()
                            .color(Color32::from_rgb(148, 163, 184)),
                    );
                    ui.label(
                        RichText::new(label)
                            .monospace()
                            .color(Color32::from_rgb(125, 211, 252)),
                    )
                    .on_hover_text(active.display().to_string());
                    ui.separator();
                }
            }

            ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for drive in drives {
                        let is_offline = drive.status == DriveStatus::Offline;
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            let name_color = if is_offline {
                                Color32::from_gray(120)
                            } else {
                                Color32::from_gray(230)
                            };
                            ui.label(RichText::new(&drive.name).strong().color(name_color))
                                .on_hover_text(drive.root_path.display().to_string());

                            if is_offline {
                                ui.label(
                                    RichText::new("[offline]")
                                        .monospace()
                                        .size(11.0)
                                        .color(Color32::from_rgb(217, 119, 6)),
                                );
                            } else {
                                ui.label(
                                    RichText::new(format!("({})", drive.shoots.len()))
                                        .size(11.0)
                                        .color(Color32::from_gray(130)),
                                );
                            }
                        });

                        if drive.shoots.is_empty() {
                            let empty_msg = if is_offline {
                                "  (offline — no cached shoots)"
                            } else {
                                "  (no shoots found)"
                            };
                            ui.label(
                                RichText::new(empty_msg)
                                    .size(11.5)
                                    .color(Color32::from_gray(115)),
                            );
                            continue;
                        }

                        for shoot in &drive.shoots {
                            let is_active =
                                active_shoot_root.is_some_and(|p| p == shoot.abs_path);
                            let is_selected = !is_offline
                                && sidebar_focused
                                && selected_shoot_path.is_some_and(|p| p == shoot.abs_path);
                            let counts_label = format_shoot_counts_label(&shoot.counts);

                            let row_w = ui.available_width();
                            let (rect, resp) = ui.allocate_exact_size(
                                vec2(row_w, 24.0),
                                if is_offline {
                                    Sense::hover()
                                } else {
                                    Sense::click()
                                },
                            );

                            if is_selected && scroll_to_selected {
                                resp.scroll_to_me(None);
                            }

                            if is_active {
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    Color32::from_rgb(30, 58, 95),
                                );
                            } else if is_selected {
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    Color32::from_rgb(36, 46, 62),
                                );
                            } else if !is_offline && resp.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    Color32::from_rgb(32, 37, 46),
                                );
                            }
                            if is_selected {
                                ui.painter().rect_stroke(
                                    rect,
                                    4.0,
                                    Stroke::new(1.5, Color32::from_rgb(56, 189, 248)),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let text_color = if is_offline {
                                Color32::from_gray(110)
                            } else if is_active {
                                Color32::WHITE
                            } else {
                                Color32::from_gray(205)
                            };

                            let count_color = if is_offline {
                                Color32::from_gray(95)
                            } else if shoot.counts.unhandled > 0 {
                                Color32::from_rgb(125, 211, 252)
                            } else {
                                Color32::from_rgb(134, 239, 172)
                            };

                            ui.painter().text(
                                rect.left_center() + vec2(8.0, 0.0),
                                egui::Align2::LEFT_CENTER,
                                &shoot.rel_path,
                                egui::FontId::monospace(12.0),
                                text_color,
                            );
                            ui.painter().text(
                                rect.right_center() - vec2(8.0, 0.0),
                                egui::Align2::RIGHT_CENTER,
                                &counts_label,
                                egui::FontId::monospace(11.0),
                                count_color,
                            );

                            let tooltip = format!(
                                "{}\ntotal: {} | new: {} | kept: {} | rejected: {} | trash: {}{}",
                                shoot.abs_path.display(),
                                shoot.counts.total,
                                shoot.counts.unhandled,
                                shoot.counts.kept,
                                shoot.counts.rejected,
                                shoot.counts.trashed,
                                if is_offline { "\n(Drive offline)" } else { "" }
                            );
                            let resp = resp.on_hover_text(tooltip);

                            if !is_offline && resp.clicked() {
                                action = SidebarAction::OpenShoot(shoot.abs_path.clone());
                            }
                        }
                    }
                });
        });

    action
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_shoot_counts_label_shows_unhandled_and_kept() {
        let counts = ShootCounts {
            total: 12,
            unhandled: 5,
            kept: 4,
            rejected: 2,
            trashed: 1,
        };
        assert_eq!(format_shoot_counts_label(&counts), "5 / 4");
    }
}
