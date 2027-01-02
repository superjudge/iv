use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use egui::{Color32, Panel, RichText, ScrollArea, Sense, Stroke, vec2};

use super::session::BusyShootKind;
use super::sidebar_tree::{FuzzyShootMatch, SidebarRowKind, SidebarTarget, SidebarTreeRow};
use super::theme::{
    AMBER_DEEP, COMMAND_GREEN, FOCUS_BLUE, PILL_ACTIVE_BG, SKY_ACCENT, SLATE_MUTED, TEXT_LIGHT_205,
    TEXT_MUTED_115, TEXT_MUTED_130, TEXT_MUTED_135,
};
use crate::ingest::detect::DetectedIngestSource;
use crate::shoot::ShootCounts;
use crate::shoot::library::DriveStatus;
use crate::shoot::library::LibraryDriveState;

/// Actions requested by user interaction in the library sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidebarAction {
    None,
    OpenShoot(PathBuf),
    OpenIngestSource(PathBuf),
    ToggleNode(SidebarTarget),
    StartFilter,
    ClearFilter,
    JumpToShoot(PathBuf),
    CacheDrive(PathBuf),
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
    pub tree_rows: &'a [SidebarTreeRow],
    pub detected_sources: &'a [DetectedIngestSource],
    pub active_ingest_source: Option<&'a Path>,
    pub active_shoot_root: Option<&'a Path>,
    pub active_offline_shoot: Option<&'a Path>,
    pub selected_target: Option<&'a SidebarTarget>,
    pub filter_active: bool,
    pub filter_query: &'a str,
    pub filter_selected_idx: usize,
    pub fuzzy_matches: &'a [FuzzyShootMatch],
    pub sidebar_focused: bool,
    pub scroll_to_selected: bool,
    pub config_path: &'a Path,
    pub library_scanning: bool,
    pub caching_drive_root: Option<&'a Path>,
    pub busy_shoots: &'a BTreeMap<PathBuf, BusyShootKind>,
}

/// Renders the collapsible library sidebar with detected sources, fuzzy shoot jump, and
/// collapsible directory tree (**Library Root** → directories → leaf **Shoots**).
pub fn show_library_sidebar(ui: &mut egui::Ui, input: &LibrarySidebarInput<'_>) -> SidebarAction {
    let LibrarySidebarInput {
        drives,
        tree_rows,
        detected_sources,
        active_ingest_source,
        active_shoot_root,
        active_offline_shoot,
        selected_target,
        filter_active,
        filter_query,
        filter_selected_idx,
        fuzzy_matches,
        sidebar_focused,
        scroll_to_selected,
        config_path,
        library_scanning,
        caching_drive_root,
        busy_shoots,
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
                    if filter_active {
                        ui.label(
                            RichText::new("[↑/↓ · Enter · Esc]")
                                .monospace()
                                .size(9.5)
                                .color(SKY_ACCENT),
                        );
                    } else if sidebar_focused {
                        ui.label(
                            RichText::new("[j/k/h/l · /]")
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

            if !drives.is_empty() || filter_active {
                let bar_w = ui.available_width();
                let (rect, resp) = ui.allocate_exact_size(vec2(bar_w, 22.0), Sense::click());
                let bg = if filter_active {
                    Color32::from_rgb(28, 36, 48)
                } else if resp.hovered() {
                    Color32::from_rgb(30, 35, 44)
                } else {
                    Color32::from_rgb(24, 28, 34)
                };
                let stroke = if filter_active {
                    Stroke::new(1.5, FOCUS_BLUE)
                } else {
                    Stroke::new(1.0, Color32::from_rgb(52, 60, 74))
                };
                ui.painter().rect_filled(rect, 4.0, bg);
                ui.painter()
                    .rect_stroke(rect, 4.0, stroke, egui::StrokeKind::Inside);

                let font = egui::FontId::monospace(11.5);
                if filter_active {
                    let display = if filter_query.is_empty() {
                        "/ type to filter shoots…".to_string()
                    } else {
                        format!("/ {filter_query}▌")
                    };
                    let color = if filter_query.is_empty() {
                        TEXT_MUTED_130
                    } else {
                        Color32::WHITE
                    };
                    let clear_w = 20.0;
                    let text_clip = egui::Rect::from_min_max(
                        rect.min,
                        egui::pos2((rect.max.x - clear_w).max(rect.min.x), rect.max.y),
                    );
                    ui.painter().with_clip_rect(text_clip).text(
                        rect.left_center() + vec2(6.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        display,
                        font,
                        color,
                    );
                    let clear_rect = egui::Rect::from_min_max(
                        egui::pos2(rect.max.x - clear_w, rect.min.y),
                        rect.max,
                    );
                    let clear_resp = ui.interact(
                        clear_rect,
                        ui.id().with("sidebar_filter_clear"),
                        Sense::click(),
                    );
                    ui.painter().text(
                        clear_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "×",
                        egui::FontId::monospace(13.0),
                        if clear_resp.hovered() {
                            Color32::WHITE
                        } else {
                            TEXT_MUTED_135
                        },
                    );
                    if clear_resp.on_hover_text("Clear filter (Esc)").clicked() {
                        action = SidebarAction::ClearFilter;
                    }
                } else {
                    ui.painter().text(
                        rect.left_center() + vec2(6.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        "/ Filter shoots…",
                        font,
                        TEXT_MUTED_130,
                    );
                    if resp.on_hover_text("Fuzzy jump to shoot (/ or :jump)").clicked() {
                        action = SidebarAction::StartFilter;
                    }
                }
                ui.add_space(4.0);
            }

            if drives.is_empty() && detected_sources.is_empty() && !filter_active {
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

            if !filter_active
                && !drives.is_empty()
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
                    if filter_active {
                        if fuzzy_matches.is_empty() {
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(if filter_query.trim().is_empty() {
                                    "No shoots indexed."
                                } else {
                                    "No shoots match filter."
                                })
                                .size(11.5)
                                .color(TEXT_MUTED_130),
                            );
                            return;
                        }
                        let clamped = filter_selected_idx.min(fuzzy_matches.len() - 1);
                        for (idx, m) in fuzzy_matches.iter().enumerate() {
                            let is_selected = idx == clamped;
                            let busy = busy_shoots.get(&m.abs_path).copied();
                            let counts_label = match busy {
                                Some(BusyShootKind::Ingesting) => "[ingesting…]".to_string(),
                                Some(BusyShootKind::Executing) => "[executing…]".to_string(),
                                None if m.offline => {
                                    format!("[off] {}", format_shoot_counts_label(&m.counts))
                                }
                                None => format_shoot_counts_label(&m.counts),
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
                            if is_selected {
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    Color32::from_rgb(36, 46, 62),
                                );
                                ui.painter().rect_stroke(
                                    rect,
                                    4.0,
                                    Stroke::new(1.5, FOCUS_BLUE),
                                    egui::StrokeKind::Inside,
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_filled(
                                    rect,
                                    4.0,
                                    Color32::from_rgb(32, 37, 46),
                                );
                            }

                            let text_color = if busy.is_some() {
                                Color32::from_gray(115)
                            } else if m.offline {
                                Color32::from_gray(145)
                            } else {
                                TEXT_LIGHT_205
                            };
                            let badge_color = match busy {
                                Some(BusyShootKind::Ingesting) => SKY_ACCENT,
                                Some(BusyShootKind::Executing) => AMBER_DEEP,
                                None if m.offline => AMBER_DEEP,
                                None if m.counts.unhandled > 0 => SKY_ACCENT,
                                None => COMMAND_GREEN,
                            };
                            let count_font = egui::FontId::monospace(10.5);
                            let name_font = egui::FontId::monospace(11.5);
                            let count_galley = ui.painter().layout_no_wrap(
                                counts_label,
                                count_font,
                                badge_color,
                            );
                            let pad = 6.0;
                            let gap = 6.0;
                            let count_x = (rect.max.x - pad - count_galley.size().x).max(rect.min.x);
                            let name_max_w = (count_x - gap - (rect.min.x + pad)).max(0.0);
                            let display_name = truncate_text_to_width(
                                ui.painter(),
                                &m.rel_path,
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
                                display_name,
                                name_font,
                                text_color,
                            );
                            ui.painter().galley(
                                egui::pos2(count_x, rect.center().y - 0.5 * count_galley.size().y),
                                count_galley,
                                badge_color,
                            );

                            let tooltip = format!(
                                "{}: {}\n{}\ntotal: {} | new: {} | kept: {} | rejected: {} | trash: {}{}",
                                m.drive_name,
                                m.rel_path,
                                m.abs_path.display(),
                                m.counts.total,
                                m.counts.unhandled,
                                m.counts.kept,
                                m.counts.rejected,
                                m.counts.trashed,
                                if m.offline {
                                    "\n(Drive offline — read-only)"
                                } else if let Some(kind) = busy {
                                    match kind {
                                        BusyShootKind::Ingesting => {
                                            "\n(Currently ingesting in background)"
                                        }
                                        BusyShootKind::Executing => {
                                            "\n(Currently executing in background)"
                                        }
                                    }
                                } else {
                                    ""
                                }
                            );
                            if resp.on_hover_text(tooltip).clicked() {
                                action = SidebarAction::JumpToShoot(m.abs_path.clone());
                            }
                        }
                        return;
                    }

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
                                && selected_target.is_some_and(|t| {
                                    matches!(t, SidebarTarget::IngestSource(p) if p == &source.root_path)
                                });
                            let is_mtp = source.kind
                                == crate::ingest::detect::IngestSourceKind::Mtp;
                            let badge = if is_mtp {
                                "MTP".to_string()
                            } else if source.video_count > 0 {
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

                            paint_row_bg(ui.painter(), rect, is_active, is_selected, resp.hovered());

                            let text_color = if is_active {
                                Color32::WHITE
                            } else {
                                TEXT_LIGHT_205
                            };
                            let count_color = if is_mtp || source.photo_count > 0 {
                                SKY_ACCENT
                            } else {
                                TEXT_MUTED_130
                            };

                            paint_label_and_badge(
                                ui.painter(),
                                rect,
                                8.0,
                                &source.label,
                                egui::FontId::monospace(12.0),
                                text_color,
                                badge,
                                egui::FontId::monospace(11.0),
                                count_color,
                            );

                            let tooltip = if is_mtp {
                                format!(
                                    "{}\n{}\nUSB/MTP camera — click or Enter to open in Ingest",
                                    source.label,
                                    source.root_path.display(),
                                )
                            } else {
                                format!(
                                    "{}\n{}\nphotos: {} | videos: {}\nClick or Enter to open in Ingest",
                                    source.label,
                                    source.root_path.display(),
                                    source.photo_count,
                                    source.video_count,
                                )
                            };
                            if resp.on_hover_text(tooltip).clicked() {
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

                    for row in tree_rows {
                        let is_selected =
                            sidebar_focused && selected_target.is_some_and(|t| t == &row.target);
                        let indent = 6.0 + (row.depth as f32) * 14.0;
                        let row_w = ui.available_width();
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(row_w, 24.0), Sense::click());

                        if is_selected && scroll_to_selected {
                            resp.scroll_to_me(None);
                        }
                        if ui.is_rect_visible(rect) {
                            match &row.kind {
                                SidebarRowKind::LibraryRoot {
                                    name,
                                    root_path,
                                    status,
                                    shoot_count,
                                    expanded,
                                } => {
                                    let is_offline = *status == DriveStatus::Offline;
                                    let show_cache_btn = !is_offline && *shoot_count > 0;
                                    let is_caching =
                                        caching_drive_root.is_some_and(|p| p == root_path);
                                    let cache_w = if show_cache_btn {
                                        if is_caching { 54.0 } else { 44.0 }
                                    } else {
                                        0.0
                                    };
                                    let cache_rect = egui::Rect::from_min_max(
                                        egui::pos2(
                                            (rect.max.x - 4.0 - cache_w).max(rect.min.x),
                                            rect.min.y + 3.0,
                                        ),
                                        egui::pos2(rect.max.x - 4.0, rect.max.y - 3.0),
                                    );
                                    let cache_clicked = if show_cache_btn {
                                        let c_resp = ui.interact(
                                            cache_rect,
                                            ui.id().with(("cache_drive", root_path)),
                                            Sense::click(),
                                        );
                                        let hovered = c_resp.hovered();
                                        let c_resp = c_resp.on_hover_text(format!(
                                            "Cache offline previews for '{name}' (:cache-drive {name})"
                                        ));
                                        let clicked = c_resp.clicked();
                                        (hovered, clicked)
                                    } else {
                                        (false, false)
                                    };

                                    paint_row_bg(
                                        ui.painter(),
                                        rect,
                                        false,
                                        is_selected,
                                        resp.hovered() && !cache_clicked.0,
                                    );
                                    let chevron = if *expanded { "▾" } else { "▸" };
                                    let label = format!("{chevron} {name}");
                                    let name_color = if is_offline {
                                        Color32::from_gray(120)
                                    } else {
                                        Color32::from_gray(230)
                                    };
                                    let (badge, badge_color) = if is_offline {
                                        ("[offline]".to_string(), AMBER_DEEP)
                                    } else {
                                        (format!("({shoot_count})"), TEXT_MUTED_130)
                                    };
                                    let content_rect = if show_cache_btn {
                                        egui::Rect::from_min_max(
                                            rect.min,
                                            egui::pos2(
                                                (cache_rect.min.x - 2.0).max(rect.min.x),
                                                rect.max.y,
                                            ),
                                        )
                                    } else {
                                        rect
                                    };
                                    paint_label_and_badge(
                                        ui.painter(),
                                        content_rect,
                                        indent,
                                        &label,
                                        egui::FontId::proportional(12.5),
                                        name_color,
                                        badge,
                                        egui::FontId::monospace(10.5),
                                        badge_color,
                                    );
                                    if show_cache_btn {
                                        let pill_bg = if is_caching {
                                            PILL_ACTIVE_BG
                                        } else if cache_clicked.0 {
                                            Color32::from_rgb(48, 62, 82)
                                        } else {
                                            Color32::from_rgb(34, 42, 54)
                                        };
                                        ui.painter().rect_filled(cache_rect, 3.0, pill_bg);
                                        ui.painter().text(
                                            cache_rect.center(),
                                            egui::Align2::CENTER_CENTER,
                                            if is_caching { "Cache…" } else { "Cache" },
                                            egui::FontId::monospace(9.5),
                                            if is_caching || cache_clicked.0 {
                                                Color32::WHITE
                                            } else {
                                                SKY_ACCENT
                                            },
                                        );
                                    }
                                    let tooltip = if is_offline {
                                        format!(
                                            "{} (offline)\n{}\nClick or Enter to expand cached shoots",
                                            name,
                                            root_path.display()
                                        )
                                    } else {
                                        format!("{}\n{}", name, root_path.display())
                                    };
                                    let toggled = resp.on_hover_text(tooltip).clicked();
                                    if cache_clicked.1 {
                                        action = SidebarAction::CacheDrive(root_path.clone());
                                    } else if toggled {
                                        action = SidebarAction::ToggleNode(row.target.clone());
                                    }
                                }
                                SidebarRowKind::Directory {
                                    root_path,
                                    rel_dir,
                                    name,
                                    offline,
                                    shoot_count,
                                    expanded,
                                } => {
                                    paint_row_bg(
                                        ui.painter(),
                                        rect,
                                        false,
                                        is_selected,
                                        resp.hovered(),
                                    );
                                    let chevron = if *expanded { "▾" } else { "▸" };
                                    let label = format!("{chevron} {name}/");
                                    let name_color = if *offline {
                                        Color32::from_gray(120)
                                    } else {
                                        TEXT_LIGHT_205
                                    };
                                    paint_label_and_badge(
                                        ui.painter(),
                                        rect,
                                        indent,
                                        &label,
                                        egui::FontId::monospace(12.0),
                                        name_color,
                                        format!("({shoot_count})"),
                                        egui::FontId::monospace(10.5),
                                        TEXT_MUTED_130,
                                    );
                                    let tooltip = format!(
                                        "{rel_dir}/\n{}\n{shoot_count} shoot(s)",
                                        root_path.join(rel_dir).display()
                                    );
                                    if resp.on_hover_text(tooltip).clicked() {
                                        action = SidebarAction::ToggleNode(row.target.clone());
                                    }
                                }
                                SidebarRowKind::Shoot {
                                    drive_name,
                                    rel_path,
                                    abs_path,
                                    label,
                                    counts,
                                    offline,
                                    ..
                                } => {
                                    let busy = busy_shoots.get(abs_path).copied();
                                    let is_active =
                                        active_shoot_root.is_some_and(|p| p == abs_path)
                                            || active_offline_shoot.is_some_and(|p| p == abs_path);
                                    paint_row_bg(
                                        ui.painter(),
                                        rect,
                                        is_active,
                                        is_selected,
                                        resp.hovered(),
                                    );
                                    let text_color = if busy.is_some() {
                                        Color32::from_gray(115)
                                    } else if is_active {
                                        Color32::WHITE
                                    } else if *offline {
                                        Color32::from_gray(135)
                                    } else {
                                        TEXT_LIGHT_205
                                    };
                                    let (badge_text, count_color) = match busy {
                                        Some(BusyShootKind::Ingesting) => {
                                            ("ingesting…".to_string(), SKY_ACCENT)
                                        }
                                        Some(BusyShootKind::Executing) => {
                                            ("executing…".to_string(), AMBER_DEEP)
                                        }
                                        None => {
                                            let c = if *offline {
                                                Color32::from_gray(115)
                                            } else if counts.unhandled > 0 {
                                                SKY_ACCENT
                                            } else {
                                                COMMAND_GREEN
                                            };
                                            (format_shoot_counts_label(counts), c)
                                        }
                                    };
                                    paint_label_and_badge(
                                        ui.painter(),
                                        rect,
                                        indent + 4.0,
                                        label,
                                        egui::FontId::monospace(12.0),
                                        text_color,
                                        badge_text,
                                        egui::FontId::monospace(11.0),
                                        count_color,
                                    );
                                    let extra_note = if *offline {
                                        format!("\n(Drive '{drive_name}' offline — read-only)")
                                    } else if let Some(kind) = busy {
                                        match kind {
                                            BusyShootKind::Ingesting => {
                                                "\n(Currently ingesting in background)".to_string()
                                            }
                                            BusyShootKind::Executing => {
                                                "\n(Currently executing in background)".to_string()
                                            }
                                        }
                                    } else {
                                        String::new()
                                    };
                                    let tooltip = format!(
                                        "{rel_path}\n{}\ntotal: {} | new: {} | kept: {} | rejected: {} | trash: {}{extra_note}",
                                        abs_path.display(),
                                        counts.total,
                                        counts.unhandled,
                                        counts.kept,
                                        counts.rejected,
                                        counts.trashed,
                                    );
                                    if resp.on_hover_text(tooltip).clicked() {
                                        action = SidebarAction::OpenShoot(abs_path.clone());
                                    }
                                }
                            }
                        }

                        if let SidebarRowKind::LibraryRoot {
                            status,
                            shoot_count: 0,
                            expanded: true,
                            ..
                        } = &row.kind
                        {
                            let msg = if *status == DriveStatus::Offline {
                                "    (offline — no cached shoots)"
                            } else {
                                "    (no shoots found)"
                            };
                            ui.label(RichText::new(msg).size(11.0).color(TEXT_MUTED_115));
                        }
                    }
                });
        });

    action
}

fn paint_row_bg(
    painter: &egui::Painter,
    rect: egui::Rect,
    is_active: bool,
    is_selected: bool,
    hovered: bool,
) {
    if is_active {
        painter.rect_filled(rect, 4.0, PILL_ACTIVE_BG);
    } else if is_selected {
        painter.rect_filled(rect, 4.0, Color32::from_rgb(36, 46, 62));
    } else if hovered {
        painter.rect_filled(rect, 4.0, Color32::from_rgb(32, 37, 46));
    }
    if is_selected {
        painter.rect_stroke(
            rect,
            4.0,
            Stroke::new(1.5, FOCUS_BLUE),
            egui::StrokeKind::Inside,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_label_and_badge(
    painter: &egui::Painter,
    rect: egui::Rect,
    left_pad: f32,
    label: &str,
    name_font: egui::FontId,
    name_color: Color32,
    badge: String,
    badge_font: egui::FontId,
    badge_color: Color32,
) {
    let badge_galley = painter.layout_no_wrap(badge, badge_font, badge_color);
    let right_pad = 8.0;
    let gap = 8.0;
    let badge_x = (rect.max.x - right_pad - badge_galley.size().x).max(rect.min.x);
    let name_max_w = (badge_x - gap - (rect.min.x + left_pad)).max(0.0);
    let display_name = truncate_text_to_width(painter, label, &name_font, name_max_w);
    let name_clip = egui::Rect::from_min_max(
        rect.min,
        egui::pos2((badge_x - gap).max(rect.min.x), rect.max.y),
    );
    painter.with_clip_rect(name_clip).text(
        rect.left_center() + vec2(left_pad, 0.0),
        egui::Align2::LEFT_CENTER,
        display_name,
        name_font,
        name_color,
    );
    painter.galley(
        egui::pos2(badge_x, rect.center().y - 0.5 * badge_galley.size().y),
        badge_galley,
        badge_color,
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::ui::sidebar_tree::{build_visible_sidebar_rows, fuzzy_match_shoots};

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
        let mut expanded = HashSet::new();
        expanded.insert(SidebarTarget::LibraryRoot(PathBuf::from("/mnt/usb2026")));
        expanded.insert(SidebarTarget::Directory {
            root_path: PathBuf::from("/mnt/usb2026"),
            rel_dir: "2026".into(),
        });
        let rows = build_visible_sidebar_rows(&drives, &expanded);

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
                        tree_rows: &rows,
                        detected_sources: &[],
                        active_ingest_source: None,
                        active_shoot_root: None,
                        active_offline_shoot: None,
                        selected_target: None,
                        filter_active: false,
                        filter_query: "",
                        filter_selected_idx: 0,
                        fuzzy_matches: &[],
                        sidebar_focused: false,
                        scroll_to_selected: false,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                        caching_drive_root: None,
                        busy_shoots: &BTreeMap::new(),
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
                kind: crate::ingest::detect::IngestSourceKind::Mounted,
            },
            DetectedIngestSource {
                label: "FUJI_CARD_WITH_VERY_LONG_VOLUME_NAME".into(),
                root_path: PathBuf::from("/media/FUJI_CARD"),
                photo_count: 5,
                video_count: 0,
                kind: crate::ingest::detect::IngestSourceKind::Mounted,
            },
        ];
        let target = SidebarTarget::IngestSource(PathBuf::from("/media/EOS_DIGITAL"));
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
                        tree_rows: &[],
                        detected_sources: &sources,
                        active_ingest_source: None,
                        active_shoot_root: None,
                        active_offline_shoot: None,
                        selected_target: Some(&target),
                        filter_active: false,
                        filter_query: "",
                        filter_selected_idx: 0,
                        fuzzy_matches: &[],
                        sidebar_focused: true,
                        scroll_to_selected: true,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                        caching_drive_root: None,
                        busy_shoots: &BTreeMap::new(),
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

    #[test]
    fn sidebar_renders_tree_hierarchy_offline_root_and_fuzzy_filter_results() {
        use crate::shoot::library::ShootSummary;

        let ctx = egui::Context::default();
        let drives = vec![
            LibraryDriveState {
                name: "Main".into(),
                root_path: PathBuf::from("/lib"),
                status: DriveStatus::Online,
                shoots: vec![ShootSummary {
                    rel_path: "2026/2026-12-22-lofoten".into(),
                    abs_path: PathBuf::from("/lib/2026/2026-12-22-lofoten"),
                    counts: ShootCounts {
                        total: 7,
                        unhandled: 4,
                        kept: 3,
                        rejected: 0,
                        trashed: 0,
                    },
                }],
            },
            LibraryDriveState {
                name: "Archive2019".into(),
                root_path: PathBuf::from("/archive2019"),
                status: DriveStatus::Offline,
                shoots: vec![ShootSummary {
                    rel_path: "2019/2019-08-01-alps".into(),
                    abs_path: PathBuf::from("/archive2019/2019/2019-08-01-alps"),
                    counts: ShootCounts::default(),
                }],
            },
        ];
        let mut expanded = HashSet::new();
        expanded.insert(SidebarTarget::LibraryRoot(PathBuf::from("/lib")));
        let rows = build_visible_sidebar_rows(&drives, &expanded);

        let collect_texts = |out: &mut egui::FullOutput| -> String {
            let s = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::epaint::Shape::Text(t) => Some(t.galley.text().to_string()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(" | ");
            out.textures_delta.clear();
            s
        };

        let mut tree_out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(264.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_library_sidebar(
                    ui,
                    &LibrarySidebarInput {
                        drives: &drives,
                        tree_rows: &rows,
                        detected_sources: &[],
                        active_ingest_source: None,
                        active_shoot_root: None,
                        active_offline_shoot: None,
                        selected_target: None,
                        filter_active: false,
                        filter_query: "",
                        filter_selected_idx: 0,
                        fuzzy_matches: &[],
                        sidebar_focused: true,
                        scroll_to_selected: false,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                        caching_drive_root: None,
                        busy_shoots: &BTreeMap::new(),
                    },
                );
            },
        );
        let tree_texts = collect_texts(&mut tree_out);
        assert!(tree_texts.contains("Main"), "tree_texts={tree_texts}");
        assert!(tree_texts.contains("2026/"), "tree_texts={tree_texts}");
        assert!(tree_texts.contains("[offline]"), "tree_texts={tree_texts}");
        assert!(
            !tree_texts.contains("2026-12-22-lofoten"),
            "leaf should stay hidden when 2026/ is collapsed: {tree_texts}"
        );

        let matches = fuzzy_match_shoots(&drives, "alps");
        let mut filter_out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(264.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_library_sidebar(
                    ui,
                    &LibrarySidebarInput {
                        drives: &drives,
                        tree_rows: &rows,
                        detected_sources: &[],
                        active_ingest_source: None,
                        active_shoot_root: None,
                        active_offline_shoot: None,
                        selected_target: None,
                        filter_active: true,
                        filter_query: "alps",
                        filter_selected_idx: 0,
                        fuzzy_matches: &matches,
                        sidebar_focused: true,
                        scroll_to_selected: true,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                        caching_drive_root: None,
                        busy_shoots: &BTreeMap::new(),
                    },
                );
            },
        );
        let filter_texts = collect_texts(&mut filter_out);
        assert!(
            filter_texts.contains("/ alps"),
            "filter_texts={filter_texts}"
        );
        assert!(
            filter_texts.contains("2019-08-01-alps"),
            "filter_texts={filter_texts}"
        );

        // Busy shoots show ingesting… / executing… badges in both tree view and fuzzy jump.
        let mut busy_expanded = expanded.clone();
        busy_expanded.insert(SidebarTarget::Directory {
            root_path: PathBuf::from("/lib"),
            rel_dir: "2026".into(),
        });
        let busy_rows = build_visible_sidebar_rows(&drives, &busy_expanded);
        let mut busy = BTreeMap::new();
        busy.insert(
            PathBuf::from("/lib/2026/2026-12-22-lofoten"),
            BusyShootKind::Ingesting,
        );
        busy.insert(
            PathBuf::from("/archive2019/2019/2019-08-01-alps"),
            BusyShootKind::Executing,
        );
        let mut busy_tree_out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(264.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_library_sidebar(
                    ui,
                    &LibrarySidebarInput {
                        drives: &drives,
                        tree_rows: &busy_rows,
                        detected_sources: &[],
                        active_ingest_source: None,
                        active_shoot_root: None,
                        active_offline_shoot: None,
                        selected_target: None,
                        filter_active: false,
                        filter_query: "",
                        filter_selected_idx: 0,
                        fuzzy_matches: &[],
                        sidebar_focused: false,
                        scroll_to_selected: false,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                        caching_drive_root: None,
                        busy_shoots: &busy,
                    },
                );
            },
        );
        let busy_tree_texts = collect_texts(&mut busy_tree_out);
        assert!(
            busy_tree_texts.contains("ingesting…"),
            "busy_tree_texts={busy_tree_texts}"
        );
        let mut busy_filter_out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(264.0, 400.0),
                )),
                ..Default::default()
            },
            |ui| {
                let _ = show_library_sidebar(
                    ui,
                    &LibrarySidebarInput {
                        drives: &drives,
                        tree_rows: &busy_rows,
                        detected_sources: &[],
                        active_ingest_source: None,
                        active_shoot_root: None,
                        active_offline_shoot: None,
                        selected_target: None,
                        filter_active: true,
                        filter_query: "alps",
                        filter_selected_idx: 0,
                        fuzzy_matches: &matches,
                        sidebar_focused: true,
                        scroll_to_selected: false,
                        config_path: Path::new("config.toml"),
                        library_scanning: false,
                        caching_drive_root: None,
                        busy_shoots: &busy,
                    },
                );
            },
        );
        let busy_filter_texts = collect_texts(&mut busy_filter_out);
        assert!(
            busy_filter_texts.contains("[executing…]"),
            "busy_filter_texts={busy_filter_texts}"
        );
    }
}
