use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::config::Config;
use crate::decode::ExifHeader;
use crate::model::{EditParams, Mark};
use crate::shoot::manifest::Manifest;
use crate::shoot::{GalleryKind, PhotoItem, ReadOnlyGallery, Shoot, apply_hydrated_exif};

use super::super::keymap::{Filter, GalleryTarget, Mode, VariantAction};
use super::{
    OfflineDriveBanner, OfflineShootNotice, SessionCommand, SessionCtx, SessionEffects, UiSession,
    ViewportEffect,
};

pub(super) fn round_ev(ev: f32) -> f32 {
    ((ev * 100.0).round() / 100.0).clamp(-6.0, 6.0)
}

pub(super) fn photo_matches_filter(photo: &PhotoItem, filter: Filter) -> bool {
    match filter {
        Filter::All => true,
        Filter::Unhandled => photo.mark == Mark::Unmarked,
        Filter::Kept => photo.mark == Mark::Keep,
        Filter::Rejected => photo.mark == Mark::Reject,
        Filter::Trash => photo.mark == Mark::Trash,
    }
}

impl UiSession {
    /// Returns indices of photos in the active **Shoot** or **Ingest Source** matching the active `Filter`.
    pub fn filtered_indices(&self) -> Vec<usize> {
        if let Some(ing) = &self.ingest {
            return ing
                .photos
                .iter()
                .enumerate()
                .filter_map(|(i, p)| {
                    let visible = ing.show_handled
                        || (!ing.handled_dispositions.contains_key(&p.key)
                            && !ing.in_flight_items.contains_key(&p.key));
                    (visible && photo_matches_filter(p, ing.filter)).then_some(i)
                })
                .collect();
        }
        if let Some(gallery) = self.active_gallery() {
            return (0..gallery.photos.len()).collect();
        }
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

    /// Applies the result of an asynchronous/host-computed Auto Levels analysis (`None` when the
    /// active photo has not finished decoding yet).
    pub fn apply_auto_levels(&mut self, levels: Option<(u8, u8)>, now: Instant) -> SessionEffects {
        if let Some(msg) = self.readonly_status("edit") {
            self.set_status(msg, now);
            return SessionEffects::default();
        }
        if self.active_shoot_executing() {
            self.set_status(
                "Execute in progress; wait for completion before editing",
                now,
            );
            return SessionEffects::default();
        }
        let Some(photo) = self.active_photo() else {
            return SessionEffects::default();
        };
        if photo.jpeg_path.is_none() {
            self.exit_crop_mode();
            self.set_status("RAW-only photo: editing disabled (no JPEG)", now);
            return SessionEffects::default();
        }
        let Some((b, w)) = levels else {
            self.set_status("Wait for photo to decode before Auto Levels", now);
            return SessionEffects::default();
        };
        self.mutate_active_edit(SessionCtx::at(now), |edit, _| {
            edit.black_point = f32::from(b) / 255.0;
            edit.white_point = f32::from(w) / 255.0;
            edit.clamp_levels();
        });
        SessionEffects::default()
    }

    pub(super) fn readonly_status(&self, action_verb: &str) -> Option<String> {
        if let Some(banner) = self.offline_drive_banner.as_ref() {
            return Some(format!(
                "Offline shoot ('{}') is read-only — connect {} to {action_verb}",
                banner.drive_name,
                banner.root_path.display()
            ));
        }
        if self.ingest.is_none()
            && let Some(gallery) = self.active_gallery()
        {
            return Some(format!(
                "Read-only gallery ('{}') — switch to Shoot (<leader>g) to {action_verb}",
                gallery.rel_path
            ));
        }
        None
    }

    pub(super) fn request_auto_levels(&mut self, now: Instant, effects: &mut SessionEffects) {
        if let Some(msg) = self.readonly_status("edit") {
            self.set_status(msg, now);
            return;
        }
        if self.active_shoot_executing() {
            self.set_status(
                "Execute in progress; wait for completion before editing",
                now,
            );
            return;
        }
        let Some(photo) = self.active_photo() else {
            return;
        };
        if photo.jpeg_path.is_none() {
            self.exit_crop_mode();
            self.set_status("RAW-only photo: editing disabled (no JPEG)", now);
            return;
        }
        effects.push_command(SessionCommand::ComputeAutoLevels);
    }

    pub(super) fn mark_active_photo(
        &mut self,
        mark: Mark,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        if let Some(msg) = self.readonly_status("cull") {
            self.set_status(msg, now);
            return;
        }
        if self.active_shoot_executing() {
            self.set_status(
                "Execute in progress; wait for completion before marking",
                now,
            );
            return;
        }
        let Some(idx) = self.active_idx() else {
            return;
        };

        if let Some(ing) = &self.ingest
            && let Some(photo) = ing.photos.get(idx)
            && ing.in_flight_items.contains_key(&photo.key)
        {
            self.set_status(
                "Photo is currently queued/ingesting and cannot be modified",
                now,
            );
            return;
        }

        let filtered_before = self.filtered_indices();
        let pos_before = filtered_before.iter().position(|&p| p == idx);
        let auto_advance = self.config.ux.auto_advance_on_mark;
        let grid_view = self.grid_view;
        let marked_source_key = if self.ingest.is_none() && !self.is_gallery_open() {
            self.shoot
                .as_ref()
                .and_then(|s| s.photos.get(idx))
                .map(|p| p.source_key().to_string())
        } else {
            None
        };

        if let Some(ing) = &mut self.ingest {
            let Some(photo) = ing.photos.get_mut(idx) else {
                return;
            };
            let was_handled = ing.handled_dispositions.remove(&photo.key).is_some();
            if photo.mark != mark || was_handled {
                photo.mark = mark;
                ing.refresh_dirty_flag();
            }
            self.dismiss_ingest_summaries();
        } else {
            let Some(shoot) = &mut self.shoot else {
                return;
            };
            let was_dirty = shoot.manifest_dirty;
            let prev_mark = shoot.photos.get(idx).map(|p| p.mark);
            shoot.set_mark(idx, mark);
            if shoot.manifest_dirty && (!was_dirty || prev_mark != Some(mark)) {
                self.last_edit_at = Some(now);
            }
        }

        let filtered_after = self.filtered_indices();
        if filtered_after.is_empty() {
            self.set_active_idx_raw(None);
        } else if !filtered_after.contains(&idx) {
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
            self.set_active_idx_raw(Some(fallback));
            effects.set_viewport(ViewportEffect::Reset);
            self.scroll_grid_to_active = true;
        } else if auto_advance
            && !grid_view
            && let Some(pos) = filtered_after.iter().position(|&p| p == idx)
        {
            let next_target = if let (Some(src_key), Some(shoot)) =
                (marked_source_key.as_deref(), self.shoot.as_ref())
            {
                filtered_after[pos + 1..]
                    .iter()
                    .copied()
                    .find(|&cand| shoot.photos[cand].source_key() != src_key)
            } else {
                filtered_after.get(pos + 1).copied()
            };
            if let Some(next_idx) = next_target {
                self.set_active_idx_raw(Some(next_idx));
                effects.set_viewport(ViewportEffect::Reset);
            }
        }

        if self.ingest.is_none() {
            self.sync_active_shoot_counts_into_drives();
            self.recompute_pending_count();
            if self.active_idx().is_some() && !self.is_offline_read_only() {
                effects.cache.active_exif = true;
            }
        }
        self.exit_crop_if_uneditable();
        effects.cache.decode_window = true;
    }

    pub(super) fn mutate_active_edit(
        &mut self,
        ctx: SessionCtx,
        mut f: impl FnMut(&mut EditParams, (u32, u32)),
    ) {
        if let Some(msg) = self.readonly_status("edit") {
            self.set_status(msg, ctx.now);
            return;
        }
        if self.active_shoot_executing() {
            self.set_status(
                "Execute in progress; wait for completion before editing",
                ctx.now,
            );
            return;
        }
        let Some(idx) = self.active_idx() else {
            return;
        };
        if let Some(ing) = &self.ingest
            && let Some(photo) = ing.photos.get(idx)
            && ing.in_flight_items.contains_key(&photo.key)
        {
            self.set_status(
                "Photo is currently queued/ingesting and cannot be modified",
                ctx.now,
            );
            return;
        }
        let Some(photo) = self.active_photos().and_then(|p| p.get(idx)) else {
            return;
        };
        if photo.jpeg_path.is_none() {
            self.exit_crop_mode();
            self.set_status("RAW-only photo: editing disabled (no JPEG)", ctx.now);
            return;
        }
        let current = photo.edit;
        let mut next = current;
        f(&mut next, ctx.active_dims);
        if next != current {
            if let Some(ing) = &mut self.ingest {
                if let Some(item) = ing.photos.get_mut(idx) {
                    ing.handled_dispositions.remove(&item.key);
                    item.edit = next;
                    ing.refresh_dirty_flag();
                }
                self.dismiss_ingest_summaries();
            } else {
                if let Some(shoot) = &mut self.shoot {
                    shoot.set_edit(idx, next);
                }
                self.last_edit_at = Some(ctx.now);
                self.recompute_pending_count();
            }
        }
    }

    pub(super) fn set_active_edit_direct(&mut self, next: EditParams, now: Instant) {
        if let Some(msg) = self.readonly_status("edit") {
            self.set_status(msg, now);
            return;
        }
        if self.active_shoot_executing() {
            self.set_status(
                "Execute in progress; wait for completion before editing",
                now,
            );
            return;
        }
        let Some(idx) = self.active_idx() else {
            return;
        };
        if let Some(ing) = &self.ingest
            && let Some(photo) = ing.photos.get(idx)
            && ing.in_flight_items.contains_key(&photo.key)
        {
            self.set_status(
                "Photo is currently queued/ingesting and cannot be modified",
                now,
            );
            return;
        }
        let Some(photo) = self.active_photos().and_then(|p| p.get(idx)) else {
            return;
        };
        if photo.jpeg_path.is_none() {
            self.exit_crop_mode();
            self.set_status("RAW-only photo: editing disabled (no JPEG)", now);
            return;
        }
        let current = photo.edit;
        if next != current {
            if let Some(ing) = &mut self.ingest {
                if let Some(item) = ing.photos.get_mut(idx) {
                    ing.handled_dispositions.remove(&item.key);
                    item.edit = next;
                    ing.refresh_dirty_flag();
                }
                self.dismiss_ingest_summaries();
            } else {
                if let Some(shoot) = &mut self.shoot {
                    shoot.set_edit(idx, next);
                }
                self.last_edit_at = Some(now);
                self.recompute_pending_count();
            }
        }
    }

    pub(super) fn set_active_idx_raw(&mut self, idx: Option<usize>) {
        if let Some(ing) = &mut self.ingest {
            ing.active_idx = idx;
        } else if let Some(rel) = self.active_gallery.as_deref() {
            if let Some(i) = idx {
                self.gallery_active_indices.insert(rel.to_string(), i);
            }
        } else {
            self.active_idx = idx;
        }
    }

    pub(super) fn apply_filter(&mut self, filter: Filter, effects: &mut SessionEffects) {
        if let Some(ing) = &mut self.ingest {
            ing.filter = filter;
        } else {
            self.filter = filter;
        }
        self.ensure_active_in_filter();
        effects.set_viewport(ViewportEffect::Reset);
        self.scroll_grid_to_active = true;
        if self.ingest.is_none() && self.active_idx().is_some() && !self.is_offline_read_only() {
            effects.cache.active_exif = true;
        }
        effects.cache.decode_window = true;
    }

    pub(super) fn move_in_filtered(&mut self, delta: isize, effects: &mut SessionEffects) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.set_active_idx_raw(None);
            return;
        }
        let current_pos = self
            .active_idx()
            .and_then(|idx| filtered.iter().position(|&p| p == idx))
            .unwrap_or(0);
        let next_pos = if delta >= 0 {
            current_pos
                .saturating_add(delta as usize)
                .min(filtered.len() - 1)
        } else {
            current_pos.saturating_sub((-delta) as usize)
        };
        self.set_active_idx_raw(Some(filtered[next_pos]));
        self.update_ingest_range_selection();
        effects.set_viewport(ViewportEffect::Reset);
        self.scroll_grid_to_active = true;
        self.exit_crop_if_uneditable();
        if self.ingest.is_none() && !self.is_offline_read_only() {
            effects.cache.active_exif = true;
        }
        effects.cache.decode_window = true;
    }

    pub(super) fn jump_filtered(&mut self, first: bool, effects: &mut SessionEffects) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.set_active_idx_raw(None);
            self.exit_crop_mode();
            return;
        }
        let idx = if first {
            filtered[0]
        } else {
            *filtered.last().unwrap()
        };
        self.set_active_idx_raw(Some(idx));
        self.update_ingest_range_selection();
        effects.set_viewport(ViewportEffect::Reset);
        self.scroll_grid_to_active = true;
        self.exit_crop_if_uneditable();
        if self.ingest.is_none() && !self.is_offline_read_only() {
            effects.cache.active_exif = true;
        }
        effects.cache.decode_window = true;
    }

    /// Clears the pending debounce timer and returns `(shoot_root, manifest)` if the active
    /// `Shoot` has unsaved changes.
    pub fn take_dirty_manifest(&mut self) -> Option<(PathBuf, Manifest)> {
        self.last_edit_at = None;
        if self.is_offline_read_only() {
            return None;
        }
        let shoot = self.shoot.as_ref()?;
        if !shoot.manifest_dirty {
            return None;
        }
        Some((shoot.root.clone(), shoot.to_manifest()))
    }

    /// Reconciles the outcome of writing `.iv.json` for `root`.
    pub fn record_manifest_save_result(
        &mut self,
        root: &Path,
        result: Result<(), String>,
        now: Instant,
    ) {
        match result {
            Ok(()) => {
                if let Some(shoot) = &mut self.shoot
                    && shoot.root == root
                {
                    shoot.manifest_dirty = false;
                    shoot.had_manifest_on_disk = true;
                }
                self.sync_active_shoot_counts_into_drives();
            }
            Err(err) => {
                self.set_status(format!("Failed to save .iv.json: {err}"), now);
            }
        }
    }

    /// Adopts a newly opened `Shoot` into the session.
    pub fn adopt_opened_shoot(
        &mut self,
        shoot: Shoot,
        selected_idx: Option<usize>,
        hide_sidebar: bool,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let switching_shoot = self.shoot.as_ref().is_none_or(|s| s.root != shoot.root);

        self.shoot = Some(shoot);
        self.galleries.clear();
        self.active_gallery = None;
        self.gallery_active_indices.clear();
        self.offline_shoot_notice = None;
        self.offline_drive_banner = None;
        self.active_idx = selected_idx;
        self.ingest = None;
        self.sidebar.focused = false;
        self.clear_sidebar_filter();
        if hide_sidebar {
            self.sidebar.open = false;
        }
        self.lazy_exif_checked.clear();
        self.exit_crop_mode();
        self.filter = Filter::All;
        self.grid_view = false;
        self.last_edit_at = None;
        self.clear_execute_feedback();
        self.sync_active_shoot_counts_into_drives();
        self.sync_sidebar_selection();
        self.recompute_pending_count();

        effects.set_viewport(ViewportEffect::Reset);
        effects.cache.reset_exif_scan = true;
        effects.cache.bump_decode_generation = true;
        effects.cache.clear_full_decode_cache = switching_shoot;
        effects.cache.clear_grid_textures = true;
        effects.cache.active_exif = true;
        effects.cache.decode_window = true;
        effects.repaint = true;
        effects
    }

    /// Adopts a cached offline **Shoot** for strictly read-only browsing with live GPU edits.
    pub fn adopt_offline_shoot(
        &mut self,
        shoot: Shoot,
        notice: OfflineShootNotice,
        hide_sidebar: bool,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let active_idx = (!shoot.photos.is_empty()).then_some(0);
        self.shoot = Some(shoot);
        self.galleries.clear();
        self.active_gallery = None;
        self.gallery_active_indices.clear();
        self.active_idx = active_idx;
        self.offline_shoot_notice = None;
        self.offline_drive_banner = Some(OfflineDriveBanner {
            drive_name: notice.drive_name.clone(),
            root_path: notice.root_path.clone(),
            rel_path: notice.rel_path,
        });
        self.ingest = None;
        self.sidebar.focused = false;
        self.clear_sidebar_filter();
        if hide_sidebar {
            self.sidebar.open = false;
        }
        self.lazy_exif_checked.clear();
        self.exit_crop_mode();
        self.filter = Filter::All;
        self.grid_view = false;
        self.last_edit_at = None;
        self.clear_execute_feedback();
        self.execute.pending_count = 0;
        self.sync_sidebar_selection();
        self.set_status(
            format!(
                "Browsing '{}' offline (read-only) — connect {} for full resolution or edits",
                notice.drive_name,
                notice.root_path.display()
            ),
            now,
        );

        effects.set_viewport(ViewportEffect::Reset);
        effects.cache.reset_exif_scan = true;
        effects.cache.bump_decode_generation = true;
        effects.cache.clear_full_decode_cache = true;
        effects.cache.clear_grid_textures = true;
        effects.cache.decode_window = true;
        effects.repaint = true;
        effects
    }

    /// Attaches discovered **Read-Only Galleries** for the active **Shoot**, optionally jumping
    /// directly into `initial_target` or auto-entering the first `delivered/` gallery for a
    /// `delivered/`-only **Shoot** (zero own originals).
    pub fn adopt_shoot_galleries(
        &mut self,
        galleries: Vec<ReadOnlyGallery>,
        initial_target: Option<(&str, Option<&Path>)>,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        self.galleries = galleries;
        self.active_gallery = None;
        self.gallery_active_indices.clear();

        if let Some((target_rel, target_file)) = initial_target {
            let prefix = format!("{target_rel}/");
            let matched_idx = self
                .galleries
                .iter()
                .position(|g| g.rel_path == target_rel)
                .or_else(|| {
                    self.galleries
                        .iter()
                        .position(|g| g.rel_path.starts_with(&prefix))
                });
            if let Some(idx) = matched_idx {
                let rel = self.galleries[idx].rel_path.clone();
                let photo_idx = target_file
                    .and_then(|file| {
                        let file_name = file.file_name();
                        self.galleries[idx].photos.iter().position(|p| {
                            p.display_path().is_some_and(|c| {
                                c == file || (file_name.is_some() && c.file_name() == file_name)
                            })
                        })
                    })
                    .unwrap_or(0);
                self.active_gallery = Some(rel.clone());
                self.gallery_active_indices.insert(rel, photo_idx);
                self.exit_crop_mode();
                effects.set_viewport(ViewportEffect::Reset);
                effects.cache.clear_grid_textures = true;
                effects.cache.active_exif = true;
                effects.cache.decode_window = true;
                effects.repaint = true;
            }
        } else if self.shoot.as_ref().is_some_and(|s| s.photos.is_empty())
            && let Some(first_del) = self
                .galleries
                .iter()
                .find(|g| g.kind == GalleryKind::Delivered)
        {
            let rel = first_del.rel_path.clone();
            self.active_gallery = Some(rel.clone());
            self.gallery_active_indices.insert(rel, 0);
            self.exit_crop_mode();
            effects.set_viewport(ViewportEffect::Reset);
            effects.cache.clear_grid_textures = true;
            effects.cache.active_exif = true;
            effects.cache.decode_window = true;
            effects.repaint = true;
        }
        effects
    }

    /// Refreshes the active **Shoot**'s **Read-Only Galleries** after `:reload` or `:execute`,
    /// preserving the active gallery and clamping its index (or returning to Shoot view if removed).
    pub fn refresh_shoot_galleries(&mut self, galleries: Vec<ReadOnlyGallery>) -> SessionEffects {
        let mut effects = SessionEffects::default();
        self.galleries = galleries;
        self.gallery_active_indices.retain(|rel, idx| {
            let Some(g) = self.galleries.iter().find(|g| &g.rel_path == rel) else {
                return false;
            };
            if g.photos.is_empty() {
                *idx = 0;
            } else if *idx >= g.photos.len() {
                *idx = g.photos.len() - 1;
            }
            true
        });
        if let Some(active_rel) = self.active_gallery.clone()
            && !self.galleries.iter().any(|g| g.rel_path == active_rel)
        {
            self.active_gallery = None;
            self.ensure_active_in_filter();
            effects.set_viewport(ViewportEffect::Reset);
            effects.cache.clear_grid_textures = true;
            effects.cache.active_exif = true;
            effects.cache.decode_window = true;
            effects.repaint = true;
        } else if self.is_gallery_open() {
            effects.cache.clear_grid_textures = true;
            effects.cache.decode_window = true;
            effects.repaint = true;
        }
        effects
    }

    pub(super) fn switch_gallery(
        &mut self,
        target: GalleryTarget,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        if self.ingest.is_some() || self.shoot.is_none() {
            return;
        }
        if self.galleries.is_empty() {
            if !matches!(target, GalleryTarget::Shoot) {
                self.set_status("No read-only galleries in this Shoot", now);
            }
            return;
        }

        let next_rel: Option<String> = match target {
            GalleryTarget::Shoot => None,
            GalleryTarget::Next => match self.active_gallery.as_deref() {
                None => Some(self.galleries[0].rel_path.clone()),
                Some(cur) => {
                    let pos = self.galleries.iter().position(|g| g.rel_path == cur);
                    match pos {
                        Some(i) if i + 1 < self.galleries.len() => {
                            Some(self.galleries[i + 1].rel_path.clone())
                        }
                        _ => None,
                    }
                }
            },
            GalleryTarget::Prev => match self.active_gallery.as_deref() {
                None => self.galleries.last().map(|g| g.rel_path.clone()),
                Some(cur) => {
                    let pos = self.galleries.iter().position(|g| g.rel_path == cur);
                    match pos {
                        Some(0) | None => None,
                        Some(i) => Some(self.galleries[i - 1].rel_path.clone()),
                    }
                }
            },
            GalleryTarget::Named(query) => {
                let q = query.trim();
                if q.eq_ignore_ascii_case("shoot") {
                    None
                } else {
                    let q_lower = q.to_lowercase();
                    let found = self
                        .galleries
                        .iter()
                        .find(|g| g.rel_path.eq_ignore_ascii_case(q))
                        .or_else(|| {
                            self.galleries.iter().find(|g| {
                                g.rel_path
                                    .rsplit('/')
                                    .next()
                                    .is_some_and(|leaf| leaf.eq_ignore_ascii_case(q))
                            })
                        })
                        .or_else(|| {
                            self.galleries
                                .iter()
                                .find(|g| g.rel_path.to_lowercase().contains(&q_lower))
                        });
                    if let Some(g) = found {
                        Some(g.rel_path.clone())
                    } else {
                        self.set_status(format!("No gallery matching '{q}'"), now);
                        return;
                    }
                }
            }
        };

        if next_rel == self.active_gallery {
            return;
        }
        self.active_gallery = next_rel;
        self.sidebar.focused = false;
        self.exit_crop_mode();
        if self.active_gallery.is_none() {
            self.ensure_active_in_filter();
        }
        self.scroll_grid_to_active = true;
        effects.set_viewport(ViewportEffect::Reset);
        effects.cache.clear_grid_textures = true;
        if !self.is_offline_read_only() {
            effects.cache.active_exif = true;
        }
        effects.cache.decode_window = true;
        effects.repaint = true;
    }

    /// Records a failed `open_target` attempt without altering active `Shoot` or sidebar state.
    pub fn report_open_failed(&mut self, target: &Path, error: &str, now: Instant) {
        self.set_status(format!("Failed to open {}: {error}", target.display()), now);
    }

    /// Records that opening another `Shoot` was blocked by an in-flight execute run.
    pub fn report_open_blocked(&mut self, now: Instant) {
        self.set_status(
            "Execute in progress; wait for completion before switching shoots",
            now,
        );
    }

    /// Adopts reloaded config and/or reconciled `Shoot`, preserving `decode_generation` when no
    /// `Shoot` is open (`EDGE-17`) and maintaining the canonical status-message priority order.
    pub fn apply_reload_result(
        &mut self,
        reloaded_config: Option<(Config, Option<String>)>,
        reloaded_shoot: Option<Result<Shoot, String>>,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        if self.active_shoot_executing() {
            self.set_status("Execute in progress", now);
            return effects;
        }

        let has_real_config = reloaded_config.is_some();
        if let Some((cfg, cfg_err)) = reloaded_config {
            self.config = cfg;
            self.config_error = cfg_err;
            self.key_router.reload_ux(&self.config.ux);
        }

        self.lazy_exif_checked.clear();
        effects.cache.reset_exif_scan = true;
        effects.cache.clear_all_caches = true;

        let mut shoot_reloaded = false;
        let mut shoot_err: Option<String> = None;
        if let Some(res) = reloaded_shoot {
            match res {
                Ok(updated_shoot) => {
                    let prev_key = self
                        .shoot
                        .as_ref()
                        .and_then(|s| self.active_idx.and_then(|i| s.photos.get(i)))
                        .map(|p| p.key.clone());
                    let next_active = prev_key
                        .as_deref()
                        .and_then(|k| updated_shoot.photos.iter().position(|p| p.key == k))
                        .or_else(|| (!updated_shoot.photos.is_empty()).then_some(0));
                    self.shoot = Some(updated_shoot);
                    self.active_idx = next_active;
                    if self.active_gallery.is_none() {
                        self.ensure_active_in_filter();
                        if self.active_idx.is_none() {
                            self.exit_crop_mode();
                        }
                    }
                    self.sync_active_shoot_counts_into_drives();
                    effects.cache.bump_decode_generation = true;
                    effects.cache.clear_grid_textures = true;
                    effects.cache.decode_window = true;
                    shoot_reloaded = true;
                }
                Err(err) => {
                    shoot_err = Some(format!("Reload failed: {err}"));
                }
            }
        }

        self.recompute_pending_count();
        if !self.config.library_roots.is_empty() && (self.sidebar.open || !self.drives.is_empty()) {
            effects.push_command(SessionCommand::StartLibraryScan);
        } else if self.config.library_roots.is_empty() && !self.library_scanning {
            self.drives.clear();
            self.sync_sidebar_selection();
        }
        if self.sidebar.open || !self.detected_sources.is_empty() {
            effects.push_command(SessionCommand::ScanIngestSources);
        }

        if let Some(err) = shoot_err {
            self.set_status(err, now);
        } else if has_real_config && self.config_error.is_some() {
            self.set_status("Config reload error (using defaults)", now);
        } else if let Some(warning) = self.key_router.warnings().first().cloned() {
            self.set_status(format!("Keymap warning: {warning}"), now);
        } else if shoot_reloaded && has_real_config {
            self.set_status("Shoot and config reloaded", now);
        } else if shoot_reloaded {
            self.set_status("Shoot reloaded", now);
        } else if has_real_config {
            self.set_status("Config reloaded", now);
        }

        effects.repaint = true;
        effects
    }

    /// Returns `(photo_key, display_path)` once per photo key if the active photo needs lazy EXIF
    /// hydration. Gallery keys are namespaced with `gallery:<rel>\0` so they never collide with
    /// **Shoot** keys or dirty `.iv.json`.
    pub fn take_active_exif_request(&mut self) -> Option<(String, PathBuf)> {
        if let Some(rel) = self.active_gallery.clone() {
            let idx = self.active_idx()?;
            let photo = self
                .galleries
                .iter()
                .find(|g| g.rel_path == rel)?
                .photos
                .get(idx)?;
            let ns_key = format!("gallery:{rel}\0{}", photo.key);
            if (!photo.exif.is_empty() && photo.capture_time.is_some())
                || !self.lazy_exif_checked.insert(ns_key.clone())
            {
                return None;
            }
            let path = photo.display_path()?.to_path_buf();
            return Some((ns_key, path));
        }
        let idx = self.active_idx?;
        let photo = self.shoot.as_ref()?.photos.get(idx)?;
        let source_key = photo.source_key().to_string();
        if (!photo.exif.is_empty() && photo.capture_time.is_some())
            || !self.lazy_exif_checked.insert(source_key.clone())
        {
            return None;
        }
        let path = photo.display_path()?.to_path_buf();
        Some((source_key, path))
    }

    /// Applies lazily read EXIF header fields to the matching photo in the active **Shoot** (and
    /// sibling **Variants**) or **Read-Only Gallery** (never dirtying `.iv.json`).
    pub fn apply_active_exif(&mut self, key: &str, header: ExifHeader) {
        if let Some(rest) = key.strip_prefix("gallery:")
            && let Some((rel, photo_key)) = rest.split_once('\0')
        {
            let Some(gallery) = self.galleries.iter_mut().find(|g| g.rel_path == rel) else {
                return;
            };
            let Some(photo) = gallery.photos.iter_mut().find(|p| p.key == photo_key) else {
                return;
            };
            if photo.capture_time.is_none() && header.capture_time.is_some() {
                photo.capture_time = header.capture_time;
            }
            if photo.exif.is_empty() && !header.summary.is_empty() {
                photo.exif = header.summary;
            }
            return;
        }
        let Some(shoot) = &mut self.shoot else {
            return;
        };
        for photo in shoot.photos.iter_mut().filter(|p| p.source_key() == key) {
            if photo.capture_time.is_none() && header.capture_time.is_some() {
                photo.capture_time = header.capture_time;
            }
            if photo.exif.is_empty() && !header.summary.is_empty() {
                photo.exif = header.summary.clone();
            }
        }
    }

    pub(super) fn handle_variant_action(
        &mut self,
        action: VariantAction,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        if self.ingest.is_some() {
            self.set_status("Variants are only available inside a Shoot", now);
            return;
        }
        if let Some(msg) = self.readonly_status("manage variants") {
            self.set_status(msg, now);
            return;
        }
        if self.active_shoot_executing() {
            self.set_status(
                "Execute in progress; wait for completion before modifying variants",
                now,
            );
            return;
        }
        let Some(idx) = self.active_idx() else {
            self.set_status("No photo selected", now);
            return;
        };
        match action {
            VariantAction::Duplicate | VariantAction::NewFromOriginal => {
                let Some(photo) = self.shoot.as_ref().and_then(|s| s.photos.get(idx)) else {
                    return;
                };
                if photo.jpeg_path.is_none() {
                    self.exit_crop_mode();
                    self.set_status("RAW-only photo: variants disabled (no JPEG)", now);
                    return;
                }
                let clone_edits = action == VariantAction::Duplicate;
                let Some(new_idx) = self
                    .shoot
                    .as_mut()
                    .and_then(|s| s.create_variant(idx, clone_edits))
                else {
                    return;
                };
                let suffix = self
                    .shoot
                    .as_ref()
                    .and_then(|s| s.photos.get(new_idx))
                    .and_then(PhotoItem::variant_suffix)
                    .unwrap_or_default();
                self.active_idx = Some(new_idx);
                self.last_edit_at = Some(now);
                self.recompute_pending_count();
                self.scroll_grid_to_active = true;
                effects.set_viewport(ViewportEffect::Reset);
                effects.cache.clear_grid_textures = true;
                effects.cache.decode_window = true;
                effects.repaint = true;
                let msg = if clone_edits {
                    format!("Created variant {suffix}")
                } else {
                    format!("Created unedited variant {suffix}")
                };
                self.set_status(msg, now);
            }
            VariantAction::Delete => {
                let Some(res) = self.shoot.as_mut().map(|s| s.delete_variant(idx)) else {
                    return;
                };
                match res {
                    Ok(fallback_idx) => {
                        self.active_idx =
                            (!self.shoot.as_ref().is_some_and(|s| s.photos.is_empty()))
                                .then_some(fallback_idx);
                        self.ensure_active_in_filter();
                        self.last_edit_at = Some(now);
                        self.recompute_pending_count();
                        self.scroll_grid_to_active = true;
                        effects.set_viewport(ViewportEffect::Reset);
                        effects.cache.clear_grid_textures = true;
                        effects.cache.decode_window = true;
                        effects.repaint = true;
                        self.set_status("Deleted variant", now);
                    }
                    Err(msg) => {
                        self.set_status(msg, now);
                    }
                }
            }
        }
    }

    /// Adopts a background EXIF hydration batch only if it matches the current `Shoot` root,
    /// preserving the active photo by key across chronological re-sorting.
    pub fn adopt_exif_batch(
        &mut self,
        shoot_root: &Path,
        headers: Vec<(String, ExifHeader)>,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let Some(shoot) = &mut self.shoot else {
            return effects;
        };
        if shoot.root != shoot_root {
            return effects;
        }
        let prev_key = self
            .active_idx
            .and_then(|i| shoot.photos.get(i))
            .map(|p| p.key.clone());
        if apply_hydrated_exif(shoot, headers) {
            if let Some(k) = prev_key
                && let Some(new_idx) = shoot.photos.iter().position(|p| p.key == k)
            {
                self.active_idx = Some(new_idx);
            }
            effects.cache.decode_window = true;
            effects.repaint = true;
        }
        effects
    }

    pub(super) fn request_execute(&mut self, now: Instant, effects: &mut SessionEffects) {
        if self.ingest.is_some() {
            self.open_ingest_plan_modal(now, effects);
            return;
        }
        if let Some(msg) = self.readonly_status("execute") {
            self.set_status(msg, now);
            return;
        }
        if self.active_shoot_executing() {
            self.set_status("Execute already in progress", now);
            return;
        }
        if self.shoot.is_none() {
            self.set_status("No shoot open to execute", now);
            return;
        }
        effects.push_command(SessionCommand::FlushManifest);
        effects.push_command(SessionCommand::StartExecute);
    }

    pub(super) fn request_reload(&mut self, now: Instant, effects: &mut SessionEffects) {
        if self.active_shoot_executing() {
            self.set_status("Execute in progress", now);
            return;
        }
        effects.push_command(SessionCommand::ReloadCurrent);
    }

    pub(super) fn apply_executed_shoot(
        &mut self,
        updated_shoot: Shoot,
        effects: &mut SessionEffects,
    ) {
        let prev_key = self
            .shoot
            .as_ref()
            .and_then(|s| self.active_idx.and_then(|i| s.photos.get(i)))
            .map(|p| p.key.clone());
        let next_active = prev_key
            .as_deref()
            .and_then(|k| updated_shoot.photos.iter().position(|p| p.key == k))
            .or_else(|| (!updated_shoot.photos.is_empty()).then_some(0));

        self.shoot = Some(updated_shoot);
        self.active_idx = next_active;
        if self.active_gallery.is_none() {
            self.ensure_active_in_filter();
            if self.active_idx.is_none() {
                self.exit_crop_mode();
            }
        }
        self.sync_active_shoot_counts_into_drives();
        self.recompute_pending_count();
        effects.cache.bump_decode_generation = true;
        effects.cache.clear_grid_textures = true;
        effects.cache.decode_window = true;
    }

    pub(super) fn recompute_pending_count(&mut self) {
        if self.is_offline_read_only() {
            self.execute.pending_count = 0;
            return;
        }
        let presets = &self.config.presets;
        self.execute.pending_count = self
            .shoot
            .as_ref()
            .map_or(0, |s| s.pending_change_count(presets));
    }
    pub(super) fn exit_crop_mode(&mut self) {
        if self.mode == Mode::Crop {
            self.mode = Mode::Normal;
            self.key_router.clear_pending_input();
        }
        self.straighten_dragging = false;
    }

    pub(super) fn exit_crop_if_uneditable(&mut self) {
        if self.mode == Mode::Crop && self.active_photo().is_none_or(|p| p.jpeg_path.is_none()) {
            self.exit_crop_mode();
        }
    }

    pub(super) fn ensure_active_in_filter(&mut self) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.set_active_idx_raw(None);
            self.exit_crop_mode();
            return;
        }
        if self.active_idx().is_none_or(|idx| !filtered.contains(&idx)) {
            self.set_active_idx_raw(Some(filtered[0]));
        }
        self.exit_crop_if_uneditable();
    }
}
