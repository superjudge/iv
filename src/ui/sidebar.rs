use std::path::{Path, PathBuf};

use egui::{Color32, Panel, RichText, ScrollArea, Sense, Stroke, vec2};

use super::theme::{
    AMBER_DEEP, COMMAND_GREEN, FOCUS_BLUE, PILL_ACTIVE_BG, SKY_ACCENT, SLATE_MUTED, TEXT_LIGHT_205,
    TEXT_MUTED_115, TEXT_MUTED_130, TEXT_MUTED_135,
};
use crate::ingest::detect::DetectedIngestSource;
use crate::shoot::ShootCounts;
use crate::shoot::library::{DriveStatus, LibraryDriveState};

/// Actions requested by user interaction in the library sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarAction {
    None,
    OpenShoot(PathBuf),
    OpenIngestSource(PathBuf),
    RefreshLibrary,
    Collapse,
}

/// Shortens `text` with a trailing `…` if needed so it fits within `max_width`.
pub fn truncate_text_to_width(
    painter: &egui::Painter,
    text: &str,
    font_id: &egui::FontId,
    max_width: f32,
) -> String {
    if max_width <= 0.0 || text.is_empty() {
        return String::new();
    }
    let full = painter.layout_no_wrap(text.to_string(), font_id.clone(), Color32::WHITE);
    if full.size().x <= max_width {
        return text.to_string();
    }
    let ellipsis = painter.layout_no_wrap("…".to_string(), font_id.clone(), Color32::WHITE);
    if ellipsis.size().x > max_width {
        return String::new();
    }

    let boundaries: Vec<usize> = text.char_indices().map(|(idx, _)| idx).collect();
    let mut lo = 0usize;
    let mut hi = boundaries.len().saturating_sub(1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let candidate = if mid == 0 {
            "…".to_string()
        } else {
            format!("{}…", &text[..boundaries[mid]])
        };
        let w = painter
            .layout_no_wrap(candidate, font_id.clone(), Color32::WHITE)
            .size()
            .x;
        if w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if lo == 0 {
        "…".to_string()
    } else {
        format!("{}…", &text[..boundaries[lo]])
    }
}

/// Formats shoot counts cleanly as `"<unhandled> / <kept>"` for sidebar rows.
pub fn format_shoot_counts_label(counts: &ShootCounts) -> String {
    format!("{} / {}", counts.unhandled, counts.kept)
}

/// Borrowed view state passed to [`show_library_sidebar`].
pub struct LibrarySidebarInput<'a> {
    pub drives: &'a [LibraryDriveState],
    pub detected_sources: &'a [DetectedIngestSource],
    pub active_ingest_source: Option<&'a Path>,
    pub selected_source_path: Option<&'a Path>,
    pub active_shoot_root: Option<&'a Path>,
    pub selected_shoot_path: Option<&'a Path>,
    pub sidebar_focused: bool,
    pub scroll_to_selected: bool,
    pub config_path: &'a Path,
    pub library_scanning: bool,
}

/// Renders the collapsible library sidebar listing detected sources, configured drives, and shoot summaries.
pub fn show_library_sidebar(ui: &mut egui::Ui, input: &LibrarySidebarInput<'_>) -> SidebarAction {
    let LibrarySidebarInput {
        drives,
        detected_sources,
        active_ingest_source,
        selected_source_path,
        active_shoot_root,
        selected_shoot_path,
        sidebar_focused,
        scroll_to_selected,
        config_path,
        library_scanning,
    } = *input;
    let mut action = SidebarAction::None;

    Panel::left("library_sidebar")
        .resizable(true)
        .default_size(264.0)
        .size_range(200.0..=420.0)
        .show(ui, |ui| {
            ui.add_space(4.0);
            egui::Sides::new().shrink_left().show(
                ui,
                |ui| {
                    let header_color = if sidebar_focused {
                        FOCUS_BLUE
                    } else {
                        SLATE_MUTED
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
                                .color(SKY_ACCENT),
                        );
                    }
                    if library_scanning {
                        ui.spinner();
                    }
                },
                |ui| {
                    if ui
                        .small_button("Hide")
                        .on_hover_text("Hide folder list (s / <leader>s)")
                        .clicked()
                    {
                        action = SidebarAction::Collapse;
                    }
                    if ui
                        .small_button("Rescan")
                        .on_hover_text("Rescan library & sources (r / <leader>r)")
                        .clicked()
                    {
                        action = SidebarAction::RefreshLibrary;
                    }
                },
            );
            ui.separator();

            if drives.is_empty() && detected_sources.is_empty() {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("No [[library_roots]] configured.")
                        .color(Color32::from_gray(170)),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Add drives or year folders to:")
                        .size(11.5)
                        .color(TEXT_MUTED_135),
                );
                ui.label(
                    RichText::new(config_path.display().to_string())
                        .monospace()
                        .size(11.0)
                        .color(SKY_ACCENT),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Or open directly with :open <path>")
                        .size(11.5)
                        .color(TEXT_MUTED_135),
                );
                return;
            }

            if !drives.is_empty()
                && let Some(active) = active_shoot_root
            {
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
                            .color(SLATE_MUTED),
                    );
                    ui.add(
                        egui::Label::new(RichText::new(label).monospace().color(SKY_ACCENT))
                            .truncate(),
                    )
                    .on_hover_text(active.display().to_string());
                    ui.separator();
                }
            }

            ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if !detected_sources.is_empty() {
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("SOURCES")
                                .size(10.5)
                                .strong()
                                .color(SKY_ACCENT),
                        );
                        for source in detected_sources {
                            let is_active =
                                active_ingest_source.is_some_and(|p| p == source.root_path);
                            let is_selected = sidebar_focused
                                && selected_source_path.is_some_and(|p| p == source.root_path);
                            let badge = if source.video_count > 0 {
                                format!("{} +V", source.photo_count)
                            } else {
                                format!("{}", source.photo_count)
                            };

                            let row_w = ui.available_width();
                            let (rect, resp) =
                                ui.allocate_exact_size(vec2(row_w, 24.0), Sense::click());

                            if is_selected && scroll_to_selected {
                                resp.scroll_to_me(None);
                            }
                            if !ui.is_rect_visible(rect) {
                                continue;
                            }

                            if is_active {
                                ui.painter().rect_filled(rect, 4.0, PILL_ACTIVE_BG);
                            } else if is_selected {
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    Color32::from_rgb(36, 46, 62),
                                );
                            } else if resp.hovered() {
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
                                    Stroke::new(1.5, FOCUS_BLUE),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let text_color = if is_active {
                                Color32::WHITE
                            } else {
                                TEXT_LIGHT_205
                            };
                            let count_color = if source.photo_count > 0 {
                                SKY_ACCENT
                            } else {
                                TEXT_MUTED_130
                            };

                            let count_font = egui::FontId::monospace(11.0);
                            let name_font = egui::FontId::monospace(12.0);
                            let count_galley =
                                ui.painter().layout_no_wrap(badge, count_font, count_color);
                            let pad = 8.0;
                            let gap = 8.0;
                            let count_x = (rect.max.x - pad - count_galley.size().x).max(rect.min.x);
                            let name_max_w = (count_x - gap - (rect.min.x + pad)).max(0.0);
                            let display_name = truncate_text_to_width(
                                ui.painter(),
                                &source.label,
                                &name_font,
                                name_max_w,
                            );

                            let name_clip = egui::Rect::from_min_max(
                                rect.min,
                                egui::pos2((count_x - gap).max(rect.min.x), rect.max.y),
                            );
                            ui.painter().with_clip_rect(name_clip).text(
                                rect.left_center() + vec2(pad, 0.0),
                                egui::Align2::LEFT_CENTER,
                                &display_name,
                                name_font,
                                text_color,
                            );
                            ui.painter().galley(
                                egui::pos2(count_x, rect.center().y - 0.5 * count_galley.size().y),
                                count_galley,
                                count_color,
                            );

                            let tooltip = format!(
                                "{}\n{}\nphotos: {} | videos: {}\nClick or Enter to open in Ingest",
                                source.label,
                                source.root_path.display(),
                                source.photo_count,
                                source.video_count,
                            );
                            let resp = resp.on_hover_text(tooltip);
                            if resp.clicked() {
                                action = SidebarAction::OpenIngestSource(source.root_path.clone());
                            }
                        }
                        ui.separator();
                    }

                    if drives.is_empty() {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("No [[library_roots]] configured.")
                                .size(11.5)
                                .color(Color32::from_gray(170)),
                        );
                        ui.label(
                            RichText::new(config_path.display().to_string())
                                .monospace()
                                .size(10.5)
                                .color(SKY_ACCENT),
                        );
                        return;
                    }

                    for drive in drives {
                        let is_offline = drive.status == DriveStatus::Offline;
                        ui.add_space(4.0);
                        egui::Sides::new().shrink_left().show(
                            ui,
                            |ui| {
                                let name_color = if is_offline {
                                    Color32::from_gray(120)
                                } else {
                                    Color32::from_gray(230)
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&drive.name).strong().color(name_color),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(drive.root_path.display().to_string());
                            },
                            |ui| {
                                if is_offline {
                                    ui.label(
                                        RichText::new("[offline]")
                                            .monospace()
                                            .size(11.0)
                                            .color(AMBER_DEEP),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new(format!("({})", drive.shoots.len()))
                                            .size(11.0)
                                            .color(TEXT_MUTED_130),
                                    );
                                }
                            },
                        );

                        if drive.shoots.is_empty() {
                            let empty_msg = if is_offline {
                                "  (offline — no cached shoots)"
                            } else {
                                "  (no shoots found)"
                            };
                            ui.label(
                                RichText::new(empty_msg)
                                    .size(11.5)
                                    .color(TEXT_MUTED_115),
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
                            if !ui.is_rect_visible(rect) {
                                continue;
                            }

                            if is_active {
                                ui.painter().rect_filled(rect, 4.0, PILL_ACTIVE_BG);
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
                                    Stroke::new(1.5, FOCUS_BLUE),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let text_color = if is_offline {
                                Color32::from_gray(110)
                            } else if is_active {
                                Color32::WHITE
                            } else {
                                TEXT_LIGHT_205
                            };

                            let count_color = if is_offline {
                                Color32::from_gray(95)
                            } else if shoot.counts.unhandled > 0 {
                                SKY_ACCENT
                            } else {
                                COMMAND_GREEN
                            };

                            let count_font = egui::FontId::monospace(11.0);
                            let name_font = egui::FontId::monospace(12.0);
                            let count_galley = ui.painter().layout_no_wrap(
                                counts_label.clone(),
                                count_font,
                                count_color,
                            );
                            let pad = 8.0;
                            let gap = 8.0;
                            let count_x = (rect.max.x - pad - count_galley.size().x).max(rect.min.x);
                            let name_max_w = (count_x - gap - (rect.min.x + pad)).max(0.0);
                            let display_name = truncate_text_to_width(
                                ui.painter(),
                                &shoot.rel_path,
                                &name_font,
                                name_max_w,
                            );

                            let name_clip = egui::Rect::from_min_max(
                                rect.min,
                                egui::pos2((count_x - gap).max(rect.min.x), rect.max.y),
                            );
                            ui.painter().with_clip_rect(name_clip).text(
                                rect.left_center() + vec2(pad, 0.0),
                                egui::Align2::LEFT_CENTER,
                                &display_name,
                                name_font,
                                text_color,
                            );
                            ui.painter().galley(
                                egui::pos2(count_x, rect.center().y - 0.5 * count_galley.size().y),
                                count_galley,
                                count_color,
                            );

                            let tooltip = format!(
                                "{}\n{}\ntotal: {} | new: {} | kept: {} | rejected: {} | trash: {}{}",
                                shoot.rel_path,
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

    #[test]
    fn truncate_text_to_width_fits_long_catalog_names_and_narrow_sidebar_renders() {
        use crate::shoot::library::ShootSummary;

        let ctx = egui::Context::default();
        let long_rel =
            "2026/2026-12-13_very_long_catalog_name_with_extra_details_that_exceeds_sidebar_width";
        let drives = vec![LibraryDriveState {
            name: "VeryLongDriveName2026_External_USB_Archive".into(),
            root_path: PathBuf::from("/mnt/usb2026"),
            status: DriveStatus::Online,
            shoots: vec![ShootSummary {
                rel_path: long_rel.into(),
                abs_path: PathBuf::from("/mnt/usb2026").join(long_rel),
                counts: ShootCounts {
                    total: 120,
                    unhandled: 99,
                    kept: 21,
                    rejected: 0,
                    trashed: 0,
                },
            }],
        }];

        let mut truncated_val = String::new();
        let mut measured_w = 0.0;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(210.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let font = egui::FontId::monospace(12.0);
                truncated_val = truncate_text_to_width(ui.painter(), long_rel, &font, 110.0);
                measured_w = ui
                    .painter()
                    .layout_no_wrap(truncated_val.clone(), font, Color32::WHITE)
                    .size()
                    .x;
                let _ = show_library_sidebar(
                    ui,
                    &LibrarySidebarInput {
                        drives: &drives,
                        detected_sources: &[],
                        active_ingest_source: None,
                        selected_source_path: None,
                        active_shoot_root: None,
                        selected_shoot_path: None,
                        sidebar_focused: false,
                        scroll_to_selected: false,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                    },
                );
            },
        );
        out.textures_delta.clear();
        assert!(truncated_val.ends_with('…'));
        assert!(truncated_val.len() < long_rel.len());
        assert!(measured_w <= 110.0 + 0.5);
    }

    #[test]
    fn truncate_text_to_width_never_panics_on_tight_widths_and_short_strings() {
        let ctx = egui::Context::default();
        let font = egui::FontId::monospace(12.0);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(300.0, 200.0),
                )),
                ..Default::default()
            },
            |ui| {
                for s in ["a", "ab", "abc", "abcd", "abcde", "2026/2026-12-13_shoot"] {
                    let full_w = ui
                        .painter()
                        .layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE)
                        .size()
                        .x;
                    for max_w in [
                        0.0,
                        2.0,
                        6.0,
                        10.0,
                        (full_w - 0.5).max(0.0),
                        full_w,
                        full_w + 10.0,
                    ] {
                        let res = truncate_text_to_width(ui.painter(), s, &font, max_w);
                        let res_w = ui
                            .painter()
                            .layout_no_wrap(res, font.clone(), Color32::WHITE)
                            .size()
                            .x;
                        assert!(res_w <= max_w + 0.5, "s={s} max_w={max_w} res_w={res_w}");
                    }
                }
            },
        );
        out.textures_delta.clear();
    }

    #[test]
    fn sidebar_renders_detected_sources_alongside_drives_and_without_drives() {
        let ctx = egui::Context::default();
        let sources = vec![
            DetectedIngestSource {
                label: "EOS_DIGITAL".into(),
                root_path: PathBuf::from("/media/EOS_DIGITAL"),
                photo_count: 42,
                video_count: 2,
            },
            DetectedIngestSource {
                label: "FUJI_CARD_WITH_VERY_LONG_VOLUME_NAME".into(),
                root_path: PathBuf::from("/media/FUJI_CARD"),
                photo_count: 5,
                video_count: 0,
            },
        ];
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(240.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let action = show_library_sidebar(
                    ui,
                    &LibrarySidebarInput {
                        drives: &[],
                        detected_sources: &sources,
                        active_ingest_source: None,
                        selected_source_path: Some(Path::new("/media/EOS_DIGITAL")),
                        active_shoot_root: None,
                        selected_shoot_path: None,
                        sidebar_focused: true,
                        scroll_to_selected: true,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                    },
                );
                assert_eq!(action, SidebarAction::None);
            },
        );
        let texts: String = out
            .shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" | ");
        out.textures_delta.clear();
        assert!(texts.contains("SOURCES"), "texts={texts}");
        assert!(texts.contains("EOS_DIGITAL"), "texts={texts}");
        assert!(texts.contains("42 +V"), "texts={texts}");
    }
}
