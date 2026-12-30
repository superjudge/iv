use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::ingest::detect::DetectedIngestSource;
use crate::shoot::library::{DriveStatus, LibraryDriveState};

use super::super::keymap::KeyEvent;
use super::super::sidebar_tree::{
    FuzzyShootMatch, SidebarTarget, SidebarTreeRow, build_visible_sidebar_rows, fuzzy_match_shoots,
    shoot_ancestor_targets,
};
use super::{
    OfflineDriveBanner, OfflineShootNotice, PendingIngestDiscard, SessionCommand, SessionEffects,
    UiSession,
};

pub(super) struct SidebarState {
    pub(super) open: bool,
    pub(super) focused: bool,
    pub(super) selected_target: Option<SidebarTarget>,
    pub(super) expanded_nodes: HashSet<SidebarTarget>,
    pub(super) initialized_roots: HashSet<PathBuf>,
    pub(super) filter_active: bool,
    pub(super) filter_query: String,
    pub(super) filter_selected_idx: usize,
    pub(super) scroll_to_selected: bool,
    pub(super) last_visible_rows: usize,
}

impl UiSession {
    pub fn sidebar_open(&self) -> bool {
        self.sidebar.open
    }

    pub fn sidebar_focused(&self) -> bool {
        self.sidebar.focused
    }

    pub fn sidebar_selected_path(&self) -> Option<&Path> {
        match self.sidebar.selected_target.as_ref() {
            Some(SidebarTarget::Shoot(path)) => Some(path.as_path()),
            _ => None,
        }
    }

    pub fn sidebar_selected_source(&self) -> Option<&Path> {
        match self.sidebar.selected_target.as_ref() {
            Some(SidebarTarget::IngestSource(path)) => Some(path.as_path()),
            _ => None,
        }
    }

    pub fn sidebar_selected_target(&self) -> Option<&SidebarTarget> {
        self.sidebar.selected_target.as_ref()
    }

    pub fn detected_sources(&self) -> &[DetectedIngestSource] {
        &self.detected_sources
    }

    pub fn offline_shoot_notice(&self) -> Option<&OfflineShootNotice> {
        self.offline_shoot_notice.as_ref()
    }

    pub fn offline_drive_banner(&self) -> Option<&OfflineDriveBanner> {
        self.offline_drive_banner.as_ref()
    }

    pub fn is_offline_read_only(&self) -> bool {
        self.offline_drive_banner.is_some()
    }

    pub fn drive_cache_in_flight(&self) -> Option<&Path> {
        self.drive_cache_in_flight.as_deref()
    }

    pub fn sidebar_tree_rows(&self) -> Vec<SidebarTreeRow> {
        build_visible_sidebar_rows(&self.drives, &self.sidebar.expanded_nodes)
    }

    pub fn sidebar_filter_active(&self) -> bool {
        self.sidebar.filter_active
    }

    pub fn sidebar_filter_query(&self) -> &str {
        &self.sidebar.filter_query
    }

    pub fn sidebar_filter_selected_idx(&self) -> usize {
        self.sidebar.filter_selected_idx
    }

    pub fn sidebar_fuzzy_matches(&self) -> Vec<FuzzyShootMatch> {
        fuzzy_match_shoots(&self.drives, &self.sidebar.filter_query)
    }
    /// Returns absolute paths of all `Shoot` entries on online library drives.
    pub fn online_shoot_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        for drive in &self.drives {
            if drive.status == DriveStatus::Online {
                for shoot in &drive.shoots {
                    paths.push(shoot.abs_path.clone());
                }
            }
        }
        paths
    }

    pub(super) fn open_and_focus_sidebar(&mut self, effects: &mut SessionEffects) {
        self.sidebar.open = true;
        self.sidebar.focused = true;
        self.sync_sidebar_selection();
        self.sidebar.scroll_to_selected = true;
        if self.drives.is_empty() && !self.config.library_roots.is_empty() {
            effects.push_command(SessionCommand::StartLibraryScan);
        }
        if self.detected_sources.is_empty() {
            effects.push_command(SessionCommand::ScanIngestSources);
        }
    }
    pub(super) fn clear_sidebar_filter(&mut self) {
        self.sidebar.filter_active = false;
        self.sidebar.filter_query.clear();
        self.sidebar.filter_selected_idx = 0;
    }

    pub(super) fn init_sidebar_tree_defaults(&mut self) {
        for drive in &self.drives {
            if self
                .sidebar
                .initialized_roots
                .insert(drive.root_path.clone())
                && drive.status == DriveStatus::Online
            {
                self.sidebar
                    .expanded_nodes
                    .insert(SidebarTarget::LibraryRoot(drive.root_path.clone()));
            }
        }
    }

    pub(super) fn expand_ancestors_of_shoot(&mut self, abs_path: &Path) {
        for ancestor in shoot_ancestor_targets(&self.drives, abs_path) {
            self.sidebar.expanded_nodes.insert(ancestor);
        }
    }

    pub(super) fn toggle_sidebar_node(&mut self, target: &SidebarTarget) {
        if !matches!(
            target,
            SidebarTarget::LibraryRoot(_) | SidebarTarget::Directory { .. }
        ) {
            return;
        }
        if !self.sidebar.expanded_nodes.remove(target) {
            self.sidebar.expanded_nodes.insert(target.clone());
        }
    }

    pub(super) fn handle_sidebar_filter_key(
        &mut self,
        ev: KeyEvent,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects {
            repaint: true,
            ..Default::default()
        };

        if ev.key == "Escape" {
            self.clear_sidebar_filter();
            return effects;
        }

        if ev.key == "Enter" {
            let matches = self.sidebar_fuzzy_matches();
            if !matches.is_empty() {
                let idx = self.sidebar.filter_selected_idx.min(matches.len() - 1);
                let path = matches[idx].abs_path.clone();
                self.clear_sidebar_filter();
                self.expand_ancestors_of_shoot(&path);
                self.sidebar.selected_target = Some(SidebarTarget::Shoot(path.clone()));
                self.open_sidebar_shoot(path, true, now, &mut effects);
            }
            return effects;
        }

        let is_next = (ev.key == "Down" && !ev.ctrl && !ev.alt)
            || (ev.ctrl && !ev.alt && matches!(ev.key.as_str(), "j" | "n"))
            || (ev.key == "Tab" && !ev.shift && !ev.ctrl && !ev.alt);
        if is_next {
            let len = self.sidebar_fuzzy_matches().len();
            if len > 0 {
                self.sidebar.filter_selected_idx =
                    (self.sidebar.filter_selected_idx + 1).min(len - 1);
                self.sidebar.scroll_to_selected = true;
            }
            return effects;
        }

        let is_prev = (ev.key == "Up" && !ev.ctrl && !ev.alt)
            || (ev.ctrl && !ev.alt && matches!(ev.key.as_str(), "k" | "p"))
            || (ev.key == "Tab" && ev.shift && !ev.ctrl && !ev.alt);
        if is_prev {
            self.sidebar.filter_selected_idx = self.sidebar.filter_selected_idx.saturating_sub(1);
            self.sidebar.scroll_to_selected = true;
            return effects;
        }

        if ev.key == "Backspace" && !ev.ctrl && !ev.alt {
            self.sidebar.filter_query.pop();
            self.sidebar.filter_selected_idx = 0;
            self.sidebar.scroll_to_selected = true;
            return effects;
        }

        if ev.ctrl && !ev.alt && ev.key == "u" {
            self.sidebar.filter_query.clear();
            self.sidebar.filter_selected_idx = 0;
            self.sidebar.scroll_to_selected = true;
            return effects;
        }

        if !ev.ctrl && !ev.alt && ev.key.chars().count() == 1 {
            let ch = ev.key.chars().next().unwrap();
            if !ch.is_control() {
                self.sidebar.filter_query.push(ch);
                self.sidebar.filter_selected_idx = 0;
                self.sidebar.scroll_to_selected = true;
            }
        }

        effects
    }

    pub(super) fn navigable_sidebar_targets(&self) -> Vec<SidebarTarget> {
        let mut targets: Vec<SidebarTarget> = self
            .detected_sources
            .iter()
            .map(|s| SidebarTarget::IngestSource(s.root_path.clone()))
            .collect();
        targets.extend(self.sidebar_tree_rows().into_iter().map(|row| row.target));
        targets
    }

    pub(super) fn activate_selected_sidebar_target(
        &mut self,
        hide_sidebar: bool,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        match self.sidebar.selected_target.clone() {
            Some(SidebarTarget::IngestSource(path)) => {
                self.request_open_ingest(Some(path), now, effects);
            }
            Some(
                ref target @ (SidebarTarget::LibraryRoot(_) | SidebarTarget::Directory { .. }),
            ) => {
                self.toggle_sidebar_node(target);
                effects.repaint = true;
            }
            Some(SidebarTarget::Shoot(path)) => {
                self.open_sidebar_shoot(path, hide_sidebar, now, effects);
            }
            None => {}
        }
    }

    pub(super) fn expand_or_open_sidebar_target(
        &mut self,
        hide_sidebar: bool,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        match self.sidebar.selected_target.clone() {
            Some(SidebarTarget::IngestSource(path)) => {
                self.request_open_ingest(Some(path), now, effects);
            }
            Some(target @ (SidebarTarget::LibraryRoot(_) | SidebarTarget::Directory { .. })) => {
                if !self.sidebar.expanded_nodes.contains(&target) {
                    self.sidebar.expanded_nodes.insert(target);
                } else {
                    let rows = self.sidebar_tree_rows();
                    if let Some(pos) = rows.iter().position(|r| r.target == target)
                        && let Some(next) = rows.get(pos + 1)
                        && next.parent.as_ref() == Some(&target)
                    {
                        self.sidebar.selected_target = Some(next.target.clone());
                        self.sidebar.scroll_to_selected = true;
                    }
                }
                effects.repaint = true;
            }
            Some(SidebarTarget::Shoot(path)) => {
                self.open_sidebar_shoot(path, hide_sidebar, now, effects);
            }
            None => {}
        }
    }

    pub(super) fn collapse_or_jump_parent_sidebar_target(&mut self) {
        let Some(current) = self.sidebar.selected_target.clone() else {
            return;
        };
        if matches!(
            current,
            SidebarTarget::LibraryRoot(_) | SidebarTarget::Directory { .. }
        ) && self.sidebar.expanded_nodes.remove(&current)
        {
            return;
        }
        let rows = self.sidebar_tree_rows();
        if let Some(row) = rows.iter().find(|r| r.target == current)
            && let Some(parent) = row.parent.clone()
        {
            self.sidebar.selected_target = Some(parent);
            self.sidebar.scroll_to_selected = true;
        }
    }

    pub(super) fn move_sidebar_selection(&mut self, delta: isize) {
        let targets = self.navigable_sidebar_targets();
        if targets.is_empty() {
            self.sidebar.selected_target = None;
            return;
        }
        let cur = self
            .sidebar
            .selected_target
            .as_ref()
            .and_then(|sel| targets.iter().position(|t| t == sel))
            .unwrap_or(0);
        let next = if delta >= 0 {
            cur.saturating_add(delta as usize).min(targets.len() - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        self.sidebar.selected_target = Some(targets[next].clone());
        self.sidebar.scroll_to_selected = true;
    }

    pub(super) fn jump_sidebar_selection(&mut self, first: bool) {
        let targets = self.navigable_sidebar_targets();
        if targets.is_empty() {
            self.sidebar.selected_target = None;
            return;
        }
        self.sidebar.selected_target = if first {
            targets.into_iter().next()
        } else {
            targets.into_iter().last()
        };
        self.sidebar.scroll_to_selected = true;
    }

    // --- Manifest persistence, deterministic timers, reload, and background adoption ---

    pub fn mark_library_scan_started(&mut self) {
        self.library_scanning = true;
    }

    pub fn adopt_library_scan(&mut self, drives: Vec<LibraryDriveState>) -> SessionEffects {
        self.drives = drives;
        self.library_scanning = false;
        self.init_sidebar_tree_defaults();
        self.sync_active_shoot_counts_into_drives();
        self.sync_sidebar_selection();
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    pub fn adopt_detected_sources(&mut self, sources: Vec<DetectedIngestSource>) -> SessionEffects {
        self.detected_sources = sources;
        self.sync_sidebar_selection();
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    pub fn mark_library_scan_disconnected(&mut self) {
        self.library_scanning = false;
    }
    pub(super) fn find_offline_shoot(&self, abs_path: &Path) -> Option<OfflineShootNotice> {
        for drive in &self.drives {
            if drive.status == DriveStatus::Offline
                && let Some(shoot) = drive.shoots.iter().find(|s| s.abs_path == abs_path)
            {
                return Some(OfflineShootNotice {
                    drive_name: drive.name.clone(),
                    root_path: drive.root_path.clone(),
                    rel_path: shoot.rel_path.clone(),
                    abs_path: shoot.abs_path.clone(),
                    counts: shoot.counts,
                });
            }
        }
        None
    }

    pub(super) fn open_sidebar_shoot(
        &mut self,
        path: PathBuf,
        hide_sidebar: bool,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        if let Some(notice) = self.find_offline_shoot(&path) {
            if let Some(kind) = self.busy_shoot_kind(&path) {
                self.report_busy_shoot(kind, now);
                return;
            }
            if self.ingest_has_unexecuted_changes() {
                self.prompt_ingest_discard(PendingIngestDiscard::OpenShoot { path, hide_sidebar });
                return;
            }
            effects.push_command(SessionCommand::FlushManifest);
            self.shoot = None;
            self.active_idx = None;
            self.ingest = None;
            self.offline_drive_banner = None;
            self.offline_shoot_notice = Some(notice.clone());
            self.grid_view = false;
            self.exit_crop_mode();
            self.help_open = false;
            self.sidebar.focused = false;
            self.clear_sidebar_filter();
            if hide_sidebar {
                self.sidebar.open = false;
            }
            self.set_status(
                format!(
                    "Drive '{}' is offline — no cached previews found; connect {} or run :cache-drive when online",
                    notice.drive_name,
                    notice.root_path.display()
                ),
                now,
            );
            effects.push_command(SessionCommand::OpenOfflineShoot {
                notice,
                hide_sidebar,
            });
            effects.repaint = true;
            return;
        }
        self.request_open_target(path, hide_sidebar, now, effects);
    }

    pub(super) fn request_open_target(
        &mut self,
        path: PathBuf,
        hide_sidebar: bool,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        if let Some(kind) = self.busy_shoot_kind(&path) {
            self.report_busy_shoot(kind, now);
            return;
        }
        if self.ingest_has_unexecuted_changes() {
            self.prompt_ingest_discard(PendingIngestDiscard::OpenShoot { path, hide_sidebar });
            return;
        }
        effects.push_command(SessionCommand::FlushManifest);
        effects.push_command(SessionCommand::OpenTarget { path, hide_sidebar });
    }
    pub(super) fn sync_sidebar_selection(&mut self) {
        let targets = self.navigable_sidebar_targets();
        if targets.is_empty() {
            self.sidebar.selected_target = None;
            return;
        }
        if let Some(sel) = &self.sidebar.selected_target
            && targets.iter().any(|t| t == sel)
        {
            return;
        }
        if let Some(shoot) = &self.shoot {
            let active = SidebarTarget::Shoot(shoot.root.clone());
            if targets.iter().any(|t| t == &active) {
                self.sidebar.selected_target = Some(active);
                return;
            }
        }
        if let Some(notice) = &self.offline_shoot_notice {
            let active = SidebarTarget::Shoot(notice.abs_path.clone());
            if targets.iter().any(|t| t == &active) {
                self.sidebar.selected_target = Some(active);
                return;
            }
        }
        self.sidebar.selected_target = targets.into_iter().next();
    }

    pub(super) fn sync_active_shoot_counts_into_drives(&mut self) {
        let Some(shoot) = &self.shoot else {
            return;
        };
        let counts = shoot.counts();
        for drive in &mut self.drives {
            for summary in &mut drive.shoots {
                if summary.abs_path == shoot.root {
                    summary.counts = counts;
                }
            }
        }
    }
}
