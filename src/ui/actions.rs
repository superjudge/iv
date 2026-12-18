use std::sync::Arc;
use std::time::Instant;

use crate::decode::{DecodedImage, read_exif_header};
use crate::histogram::{HistogramData, HistogramMode, compute_auto_levels, compute_histogram};
use crate::model::{
    AspectPreset, EditParams, Mark, apply_aspect_preset, clamp_crop_to_rotated_bounds,
    rotated_aspect,
};
use crate::shoot::PhotoItem;

use super::keymap::{Action, Filter, Mode};
use super::overlays::apply_rotate_90_step;
use super::{HistogramCacheKey, IvApp, round_ev};

fn photo_matches_filter(photo: &PhotoItem, filter: Filter) -> bool {
    match filter {
        Filter::All => true,
        Filter::Unhandled => photo.mark == Mark::Unmarked,
        Filter::Kept => photo.mark == Mark::Keep,
        Filter::Rejected => photo.mark == Mark::Reject,
        Filter::Trash => photo.mark == Mark::Trash,
    }
}

impl IvApp {
    /// Applies a semantic UI `Action`.
    pub fn apply_action(&mut self, action: Action) {
        const ZOOM_PAN_STEP: f32 = 0.08;
        let sidebar_nav = self.sidebar.open
            && self.sidebar.focused
            && self.key_router.mode() == Mode::Normal
            && !self.help_open;
        let zoom_pan_active = !sidebar_nav
            && !self.grid_view
            && self.key_router.mode() == Mode::Normal
            && self.viewport.zoom_toggle;

        match action {
            Action::MoveNext(n) => {
                if sidebar_nav {
                    if let Some(path) = self.sidebar.selected_path.clone() {
                        let _ = self.open_target(&path);
                    }
                } else if zoom_pan_active {
                    self.viewport
                        .pan_by(-ZOOM_PAN_STEP * (n.max(1) as f32), 0.0);
                } else {
                    self.move_in_filtered(n as isize);
                }
            }
            Action::MovePrev(n) => {
                if sidebar_nav {
                    // Left/h in focused sidebar leaves shoot selection untouched
                } else if zoom_pan_active {
                    self.viewport.pan_by(ZOOM_PAN_STEP * (n.max(1) as f32), 0.0);
                } else {
                    self.move_in_filtered(-(n as isize));
                }
            }
            Action::MoveUp(n) => {
                if sidebar_nav {
                    self.move_sidebar_selection(-(n as isize));
                } else if zoom_pan_active {
                    self.viewport.pan_by(0.0, ZOOM_PAN_STEP * (n.max(1) as f32));
                } else {
                    let step = if self.grid_view {
                        n.saturating_mul(self.last_grid_cols.max(1))
                    } else {
                        n
                    };
                    self.move_in_filtered(-(step as isize));
                }
            }
            Action::MoveDown(n) => {
                if sidebar_nav {
                    self.move_sidebar_selection(n as isize);
                } else if zoom_pan_active {
                    self.viewport
                        .pan_by(0.0, -ZOOM_PAN_STEP * (n.max(1) as f32));
                } else {
                    let step = if self.grid_view {
                        n.saturating_mul(self.last_grid_cols.max(1))
                    } else {
                        n
                    };
                    self.move_in_filtered(step as isize);
                }
            }
            Action::JumpFirst => {
                if sidebar_nav {
                    self.jump_sidebar_selection(true);
                } else {
                    self.jump_filtered(true);
                }
            }
            Action::JumpLast => {
                if sidebar_nav {
                    self.jump_sidebar_selection(false);
                } else {
                    self.jump_filtered(false);
                }
            }
            Action::PageDown => {
                let sidebar_page = (self.sidebar.last_visible_rows / 2).max(1) as isize;
                if sidebar_nav {
                    self.move_sidebar_selection(sidebar_page);
                } else if !zoom_pan_active {
                    let step = if self.grid_view {
                        self.last_grid_cols.max(1) * 3
                    } else {
                        10
                    } as isize;
                    self.move_in_filtered(step);
                }
            }
            Action::PageUp => {
                let sidebar_page = (self.sidebar.last_visible_rows / 2).max(1) as isize;
                if sidebar_nav {
                    self.move_sidebar_selection(-sidebar_page);
                } else if !zoom_pan_active {
                    let step = if self.grid_view {
                        self.last_grid_cols.max(1) * 3
                    } else {
                        10
                    } as isize;
                    self.move_in_filtered(-step);
                }
            }
            Action::SwitchFocus => {
                if self.sidebar.open {
                    self.sidebar.focused = !self.sidebar.focused;
                    if self.sidebar.focused {
                        self.sync_sidebar_selection();
                        self.sidebar.scroll_to_selected = true;
                    }
                } else {
                    self.sidebar.open = true;
                    self.sidebar.focused = true;
                    self.sync_sidebar_selection();
                    self.sidebar.scroll_to_selected = true;
                    if self.drives.is_empty() && !self.config.library_roots.is_empty() {
                        self.start_library_scan();
                    }
                }
            }
            Action::ToggleSidebarFocus => {
                if self.key_router.mode() == Mode::Normal && !self.help_open && self.sidebar.open {
                    self.sidebar.focused = !self.sidebar.focused;
                    if self.sidebar.focused {
                        self.sync_sidebar_selection();
                        self.sidebar.scroll_to_selected = true;
                    }
                }
            }
            Action::Confirm => {
                if self.key_router.mode() == Mode::Normal && !self.help_open {
                    if self.sidebar.open && self.sidebar.focused {
                        if let Some(path) = self.sidebar.selected_path.clone()
                            && self.open_target(&path)
                        {
                            self.sidebar.open = false;
                        }
                    } else if self.grid_view {
                        self.grid_view = false;
                        self.viewport.reset_view();
                    }
                }
            }
            Action::OpenSelectedShoot { hide_sidebar } => {
                if let Some(path) = self.sidebar.selected_path.clone()
                    && self.open_target(&path)
                    && hide_sidebar
                {
                    self.sidebar.open = false;
                }
            }
            Action::SetMark(mark) => self.mark_active_photo(mark),
            Action::ToggleZoom => {
                if self.active_photo().is_some() && self.key_router.mode() == Mode::Normal {
                    if self.grid_view {
                        self.grid_view = false;
                    }
                    self.viewport.zoom_toggle = !self.viewport.zoom_toggle;
                    self.viewport.hold_zoom = false;
                    self.viewport.pan = [0.0, 0.0];
                }
            }
            Action::ToggleGrid => {
                if self.shoot.is_some() {
                    self.sidebar.focused = false;
                    self.grid_view = !self.grid_view;
                    self.viewport.reset_view();
                    if self.grid_view {
                        self.scroll_grid_to_active = true;
                    }
                }
            }
            Action::ToggleHistogram => {
                self.histogram.open = !self.histogram.open;
            }
            Action::ToggleHistogramMode => {
                self.histogram.mode = match self.histogram.mode {
                    HistogramMode::RgbLuma => HistogramMode::LumaOnly,
                    HistogramMode::LumaOnly => HistogramMode::RgbLuma,
                };
            }
            Action::SetHistogramMode(mode) => {
                self.histogram.mode = mode;
            }
            Action::ToggleSidebar => {
                self.sidebar.open = !self.sidebar.open;
                if self.sidebar.open {
                    self.sidebar.focused = true;
                    self.sync_sidebar_selection();
                    self.sidebar.scroll_to_selected = true;
                    if self.drives.is_empty() && !self.config.library_roots.is_empty() {
                        self.start_library_scan();
                    }
                } else {
                    self.sidebar.focused = false;
                }
            }
            Action::ShowSidebar => {
                self.sidebar.open = true;
                self.sidebar.focused = true;
                self.sync_sidebar_selection();
                self.sidebar.scroll_to_selected = true;
                if self.drives.is_empty() && !self.config.library_roots.is_empty() {
                    self.start_library_scan();
                }
            }
            Action::HideSidebar => {
                self.sidebar.open = false;
                self.sidebar.focused = false;
            }
            Action::EnterCrop => {
                self.help_open = false;
                if let Some(photo) = self.active_photo().cloned() {
                    if photo.jpeg_path.is_none() {
                        self.key_router.exit_to_normal();
                        self.straighten_dragging = false;
                        self.set_status("RAW-only photo: cropping disabled (no JPEG)");
                    } else {
                        self.sidebar.focused = false;
                        self.grid_view = false;
                        self.viewport.reset_view();
                        self.key_router.enter_crop();
                        self.key_router.set_aspect(photo.edit.aspect);
                    }
                } else {
                    self.key_router.exit_to_normal();
                    self.straighten_dragging = false;
                    self.set_status("No photo selected to crop");
                }
            }
            Action::ExitToNormal => {
                if self.help_open {
                    self.help_open = false;
                } else if self.sidebar.focused {
                    self.sidebar.focused = false;
                } else if self.viewport.is_zoomed() {
                    self.viewport.reset_view();
                }
            }
            Action::EnterCommand => {
                self.help_open = false;
            }
            Action::ToggleHelp => {
                self.help_open = !self.help_open;
            }
            Action::SetFilter(f) => {
                self.set_filter(f);
            }
            Action::CycleFilter => {
                self.cycle_filter();
            }
            Action::RotateCw => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, dims| {
                        apply_rotate_90_step(edit, 1, dims);
                    });
                }
            }
            Action::RotateCcw => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, dims| {
                        apply_rotate_90_step(edit, 3, dims);
                    });
                }
            }
            Action::AdjustExposure(delta) => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, _| {
                        edit.exposure_ev = round_ev(edit.exposure_ev + delta);
                    });
                }
            }
            Action::AdjustStraighten(delta) => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, dims| {
                        edit.straighten_deg = ((edit.straighten_deg + delta) * 10.0)
                            .round()
                            .clamp(-150.0, 150.0)
                            / 10.0;
                        let rot_a = rotated_aspect(dims, edit.rotate_90);
                        edit.crop =
                            clamp_crop_to_rotated_bounds(edit.crop, rot_a, edit.straighten_deg);
                    });
                }
            }
            Action::AdjustBlackPoint(delta) => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, _| {
                        let next = (i16::from(edit.black_level_u8()) + delta).clamp(0, 254) as u8;
                        edit.set_black_level_u8(next);
                    });
                }
            }
            Action::SetBlackPoint(val) => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, _| {
                        edit.set_black_level_u8(val);
                    });
                }
            }
            Action::AdjustWhitePoint(delta) => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, _| {
                        let next = (i16::from(edit.white_level_u8()) + delta).clamp(1, 255) as u8;
                        edit.set_white_level_u8(next);
                    });
                }
            }
            Action::SetWhitePoint(val) => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, _| {
                        edit.set_white_level_u8(val);
                    });
                }
            }
            Action::AutoLevels => {
                if !sidebar_nav {
                    self.apply_auto_levels_to_active();
                }
            }
            Action::ResetLevels => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, _| {
                        edit.reset_levels();
                    });
                }
            }
            Action::SetAspect(preset) => {
                if !sidebar_nav {
                    self.key_router.set_aspect(preset);
                    self.mutate_active_edit(|edit, dims| {
                        edit.aspect = preset;
                        let rot_a = rotated_aspect(dims, edit.rotate_90);
                        edit.crop = apply_aspect_preset(
                            edit.crop,
                            preset,
                            edit.aspect_portrait,
                            rot_a,
                            edit.straighten_deg,
                        );
                    });
                }
            }
            Action::CycleAspect => {
                if !sidebar_nav && let Some(photo) = self.active_photo() {
                    let next = photo.edit.aspect.next();
                    self.apply_action(Action::SetAspect(next));
                }
            }
            Action::FlipAspect => {
                if !sidebar_nav {
                    self.mutate_active_edit(|edit, dims| {
                        edit.aspect_portrait = !edit.aspect_portrait;
                        let rot_a = rotated_aspect(dims, edit.rotate_90);
                        edit.crop = apply_aspect_preset(
                            edit.crop,
                            edit.aspect,
                            edit.aspect_portrait,
                            rot_a,
                            edit.straighten_deg,
                        );
                    });
                }
            }
            Action::ResetCrop => {
                if !sidebar_nav {
                    self.key_router.set_aspect(AspectPreset::Free);
                    self.mutate_active_edit(|edit, _| edit.reset_crop());
                }
            }
            Action::ResetEdits => {
                if !sidebar_nav {
                    self.key_router.set_aspect(AspectPreset::Free);
                    self.mutate_active_edit(|edit, _| edit.reset());
                }
            }
            Action::Execute => {
                self.start_execute();
            }
            Action::Reload => {
                self.reload_current();
            }
            Action::OpenPath(path) => {
                self.open_target(&path);
            }
            Action::Quit => {
                if self.execute.in_flight {
                    self.set_status("Execute in progress; please wait…");
                    return;
                }
                self.flush_if_dirty();
                if let Some(ctx) = &self.egui_ctx {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
            Action::Noop => {}
            Action::StatusMessage(msg) => {
                self.set_status(msg);
            }
        }
    }

    pub(super) fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = Some((msg.into(), Instant::now()));
    }

    pub(super) fn filtered_indices(&self) -> Vec<usize> {
        let Some(shoot) = &self.shoot else {
            return Vec::new();
        };
        shoot
            .photos
            .iter()
            .enumerate()
            .filter_map(|(i, p)| photo_matches_filter(p, self.filter).then_some(i))
            .collect()
    }

    pub(super) fn ensure_active_in_filter(&mut self) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.active_idx = None;
            self.exit_crop_mode();
            self.sync_router_aspect();
            return;
        }
        if self.active_idx.is_none_or(|idx| !filtered.contains(&idx)) {
            self.active_idx = Some(filtered[0]);
        }
        self.exit_crop_if_uneditable();
        self.sync_router_aspect();
        self.ensure_active_exif_populated();
    }

    pub(super) fn exit_crop_if_uneditable(&mut self) {
        if self.key_router.mode() == Mode::Crop
            && self.active_photo().is_none_or(|p| p.jpeg_path.is_none())
        {
            self.exit_crop_mode();
        }
    }

    pub(super) fn sync_router_aspect(&mut self) {
        if let Some(photo) = self.active_photo() {
            self.key_router.set_aspect(photo.edit.aspect);
        } else {
            self.key_router.set_aspect(AspectPreset::Free);
        }
    }

    pub(super) fn recompute_pending_count(&mut self) {
        self.execute.pending_count = self
            .shoot
            .as_ref()
            .map_or(0, |s| s.pending_change_count(&self.config.presets));
    }

    pub(super) fn ensure_active_exif_populated(&mut self) {
        let Some(idx) = self.active_idx else {
            return;
        };
        let Some(shoot) = &mut self.shoot else {
            return;
        };
        let Some(photo) = shoot.photos.get_mut(idx) else {
            return;
        };
        if (!photo.exif.is_empty() && photo.capture_time.is_some())
            || !self.lazy_exif_checked.insert(photo.key.clone())
        {
            return;
        }
        if let Some(path) = photo.display_path().filter(|p| p.is_file()) {
            let header = read_exif_header(path);
            if photo.capture_time.is_none() && header.capture_time.is_some() {
                photo.capture_time = header.capture_time;
            }
            if photo.exif.is_empty() && !header.summary.is_empty() {
                photo.exif = header.summary;
            }
        }
    }

    fn set_filter(&mut self, filter: Filter) {
        self.filter = filter;
        self.ensure_active_in_filter();
        self.viewport.reset_view();
        self.scroll_grid_to_active = true;
        self.request_decode_window();
    }

    pub(super) fn cycle_filter(&mut self) {
        let next = match self.filter {
            Filter::All => Filter::Unhandled,
            Filter::Unhandled => Filter::Kept,
            Filter::Kept => Filter::Rejected,
            Filter::Rejected => Filter::Trash,
            Filter::Trash => Filter::All,
        };
        self.set_filter(next);
    }

    fn move_in_filtered(&mut self, delta: isize) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.active_idx = None;
            return;
        }
        let current_pos = self
            .active_idx
            .and_then(|idx| filtered.iter().position(|&p| p == idx))
            .unwrap_or(0);
        let next_pos = if delta >= 0 {
            current_pos
                .saturating_add(delta as usize)
                .min(filtered.len() - 1)
        } else {
            current_pos.saturating_sub((-delta) as usize)
        };
        self.active_idx = Some(filtered[next_pos]);
        self.viewport.reset_view();
        self.scroll_grid_to_active = true;
        self.exit_crop_if_uneditable();
        self.sync_router_aspect();
        self.ensure_active_exif_populated();
        self.request_decode_window();
    }

    fn jump_filtered(&mut self, first: bool) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.active_idx = None;
            self.exit_crop_mode();
            return;
        }
        let idx = if first {
            filtered[0]
        } else {
            *filtered.last().unwrap()
        };
        self.active_idx = Some(idx);
        self.viewport.reset_view();
        self.scroll_grid_to_active = true;
        self.exit_crop_if_uneditable();
        self.sync_router_aspect();
        self.ensure_active_exif_populated();
        self.request_decode_window();
    }

    fn mark_active_photo(&mut self, mark: Mark) {
        if self.execute.in_flight {
            self.set_status("Execute in progress; wait for completion before marking");
            return;
        }
        let Some(idx) = self.active_idx else {
            return;
        };

        let filtered_before = self.filtered_indices();
        let pos_before = filtered_before.iter().position(|&p| p == idx);

        let Some(shoot) = &mut self.shoot else {
            return;
        };
        let was_dirty = shoot.manifest_dirty;
        let prev_mark = shoot.photos.get(idx).map(|p| p.mark);
        shoot.set_mark(idx, mark);
        if shoot.manifest_dirty && (!was_dirty || prev_mark != Some(mark)) {
            self.last_edit_at = Some(Instant::now());
        }

        let filtered_after = self.filtered_indices();
        if filtered_after.is_empty() {
            self.active_idx = None;
        } else if !filtered_after.contains(&idx) {
            // Current photo left the active filter (e.g. marked Keep while viewing Unhandled)
            let fallback = pos_before
                .and_then(|pos| {
                    filtered_before[pos + 1..]
                        .iter()
                        .copied()
                        .find(|cand| filtered_after.contains(cand))
                        .or_else(|| {
                            filtered_before[..pos]
                                .iter()
                                .rev()
                                .copied()
                                .find(|cand| filtered_after.contains(cand))
                        })
                })
                .unwrap_or(filtered_after[0]);
            self.active_idx = Some(fallback);
            self.viewport.reset_view();
            self.scroll_grid_to_active = true;
        } else if self.config.ux.auto_advance_on_mark
            && !self.grid_view
            && let Some(pos) = filtered_after.iter().position(|&p| p == idx)
            && pos + 1 < filtered_after.len()
        {
            self.active_idx = Some(filtered_after[pos + 1]);
            self.viewport.reset_view();
        }

        self.sync_active_shoot_counts_into_drives();
        self.recompute_pending_count();
        self.exit_crop_if_uneditable();
        self.sync_router_aspect();
        self.ensure_active_exif_populated();
        self.request_decode_window();
    }

    pub(super) fn active_upright_dims(&self) -> (u32, u32) {
        if let Some(photo) = self.active_photo()
            && let Some(path) = photo.display_path()
        {
            if let Some(img) = self.decode_cache.get_full(path) {
                return (img.width, img.height);
            }
            if let Some(thumb) = self.decode_cache.get_thumbnail(path) {
                return (thumb.width, thumb.height);
            }
        }
        (3, 2)
    }

    fn active_decoded_or_thumb(&self, photo: &PhotoItem) -> Option<(Arc<DecodedImage>, bool)> {
        let path = photo.display_path()?;
        if let Some(full) = self.decode_cache.get_full(path) {
            return Some((full, false));
        }
        self.decode_cache
            .get_thumbnail(path)
            .map(|thumb| (thumb, true))
    }

    fn apply_auto_levels_to_active(&mut self) {
        if self.execute.in_flight {
            self.set_status("Execute in progress; wait for completion before editing");
            return;
        }
        let Some(photo) = self.active_photo().cloned() else {
            return;
        };
        if photo.jpeg_path.is_none() {
            self.exit_crop_mode();
            self.set_status("RAW-only photo: editing disabled (no JPEG)");
            return;
        }
        let Some((img, _)) = self.active_decoded_or_thumb(&photo) else {
            self.set_status("Wait for photo to decode before Auto Levels");
            return;
        };
        let (b, w) = compute_auto_levels(&img, &photo.edit);
        self.mutate_active_edit(|edit, _| {
            edit.black_point = f32::from(b) / 255.0;
            edit.white_point = f32::from(w) / 255.0;
            edit.clamp_levels();
        });
    }

    pub(super) fn active_histogram(&mut self, display_edit: &EditParams) -> Option<HistogramData> {
        let photo = self.active_photo()?.clone();
        let (img, is_thumb) = self.active_decoded_or_thumb(&photo)?;
        let key =
            HistogramCacheKey::new(&photo.key, self.decode_generation, is_thumb, display_edit);
        if let Some((cached_key, cached_data)) = &self.histogram.cached
            && cached_key == &key
        {
            return Some(cached_data.clone());
        }
        let computed = compute_histogram(&img, display_edit);
        self.histogram.cached = Some((key, computed.clone()));
        Some(computed)
    }

    pub(super) fn mutate_active_edit(&mut self, mut f: impl FnMut(&mut EditParams, (u32, u32))) {
        if self.execute.in_flight {
            self.set_status("Execute in progress; wait for completion before editing");
            return;
        }
        let Some(idx) = self.active_idx else {
            return;
        };
        let dims = self.active_upright_dims();
        let Some(shoot) = &mut self.shoot else {
            return;
        };
        let Some(photo) = shoot.photos.get(idx) else {
            return;
        };
        if photo.jpeg_path.is_none() {
            self.exit_crop_mode();
            self.set_status("RAW-only photo: editing disabled (no JPEG)");
            return;
        }
        let current = photo.edit;
        let mut next = current;
        f(&mut next, dims);
        if next != current {
            shoot.set_edit(idx, next);
            self.last_edit_at = Some(Instant::now());
            self.recompute_pending_count();
        }
    }

    pub(super) fn set_active_edit_direct(&mut self, next: EditParams) {
        if self.execute.in_flight {
            self.set_status("Execute in progress; wait for completion before editing");
            return;
        }
        let Some(idx) = self.active_idx else {
            return;
        };
        let Some(shoot) = &mut self.shoot else {
            return;
        };
        let Some(photo) = shoot.photos.get(idx) else {
            return;
        };
        if photo.jpeg_path.is_none() {
            self.exit_crop_mode();
            self.set_status("RAW-only photo: editing disabled (no JPEG)");
            return;
        }
        let current = photo.edit;
        if next != current {
            self.key_router.set_aspect(next.aspect);
            shoot.set_edit(idx, next);
            self.last_edit_at = Some(Instant::now());
            self.recompute_pending_count();
        }
    }

    pub(super) fn exit_crop_mode(&mut self) {
        if self.key_router.mode() == Mode::Crop {
            self.key_router.exit_to_normal();
        }
        self.straighten_dragging = false;
    }
}
