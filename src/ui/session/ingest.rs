use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::decode::ExifHeader;
use crate::ingest::IngestScan;
use crate::ingest::execute::{IngestProgress, IngestSummary};
use crate::ingest::history::IngestDisposition;
use crate::ingest::mtp::{MtpStorageInfo, is_mtp_source_path};
use crate::ingest::plan::{
    IngestItemDraft, IngestPlan, IngestTargetMode, IngestTargetRoot, default_ingest_root_index,
    normalize_shoot_slug,
};
use crate::model::{EditParams, FolderSlot, Mark};
use crate::shoot::{PhotoItem, ShootCounts};

use super::super::jobs::{IngestItemQueueState, JobId};
use super::super::keymap::Filter;
use super::{JobSummaryPayload, SessionCommand, SessionEffects, UiSession, ViewportEffect};

/// Action paused pending user confirmation to discard un-executed pre-ingest marks or edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingIngestDiscard {
    CloseIngest,
    QuitApp,
    OpenShoot { path: PathBuf, hide_sidebar: bool },
    OpenNewIngest { path: Option<PathBuf> },
    SwitchMtpStorage(u64),
}

/// Pure session state for the active **Ingest** view.
#[derive(Debug, Clone)]
pub struct IngestSessionState {
    pub source_path: Option<PathBuf>,
    pub source_label: String,
    pub is_mtp: bool,
    pub mtp_storages: Vec<MtpStorageInfo>,
    pub active_mtp_storage_id: Option<u64>,
    pub scanning: bool,
    pub scan: Option<IngestScan>,
    pub scan_error: Option<String>,
    pub scan_busy: bool,
    pub scan_busy_gvfs_uris: Vec<String>,
    pub photos: Vec<PhotoItem>,
    pub active_idx: Option<usize>,
    pub filter: Filter,
    pub unexecuted_dirty: bool,
    pub plan_stale: bool,
    pub pending_discard: Option<PendingIngestDiscard>,
    pub handled_dispositions: BTreeMap<String, IngestDisposition>,
    pub in_flight_items: BTreeMap<String, IngestItemQueueState>,
    pub show_handled: bool,
    pub selected_keys: HashSet<String>,
    pub selection_anchor: Option<usize>,
    pub(super) selection_base: HashSet<String>,
    pub target_mode: IngestTargetMode,
    pub slug_input: String,
    pub slug_error: Option<String>,
    pub online_roots: Vec<IngestTargetRoot>,
    pub selected_root_idx: Option<usize>,
    pub plan: Option<IngestPlan>,
    pub plan_modal_open: bool,
    pub executing: bool,
    pub progress: Option<IngestProgress>,
    pub last_summary: Option<IngestSummary>,
    pub last_error: Option<String>,
}

impl IngestSessionState {
    fn new(source_path: Option<PathBuf>) -> Self {
        let source_label = source_path
            .as_ref()
            .and_then(|p| p.file_name())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string_lossy().into_owned())
            .or_else(|| source_path.as_ref().map(|p| p.display().to_string()))
            .unwrap_or_default();
        let is_mtp = source_path.as_deref().is_some_and(is_mtp_source_path);
        let scanning = source_path.is_some();
        Self {
            source_path,
            source_label,
            is_mtp,
            mtp_storages: Vec::new(),
            active_mtp_storage_id: None,
            scanning,
            scan: None,
            scan_error: None,
            scan_busy: false,
            scan_busy_gvfs_uris: Vec::new(),
            photos: Vec::new(),
            active_idx: None,
            filter: Filter::All,
            unexecuted_dirty: false,
            plan_stale: false,
            pending_discard: None,
            handled_dispositions: BTreeMap::new(),
            in_flight_items: BTreeMap::new(),
            show_handled: false,
            selected_keys: HashSet::new(),
            selection_anchor: None,
            selection_base: HashSet::new(),
            target_mode: IngestTargetMode::ByDate,
            slug_input: String::new(),
            slug_error: None,
            online_roots: Vec::new(),
            selected_root_idx: None,
            plan: None,
            plan_modal_open: false,
            executing: false,
            progress: None,
            last_summary: None,
            last_error: None,
        }
    }

    pub fn selected_root(&self) -> Option<&IngestTargetRoot> {
        self.selected_root_idx
            .and_then(|idx| self.online_roots.get(idx))
    }

    /// Collects non-default pre-ingest marks and edits keyed by item ID (`photo.key`),
    /// excluding already-handled items and items locked in running/queued **Ingest** batches.
    pub fn drafts(&self) -> BTreeMap<String, IngestItemDraft> {
        let mut out = BTreeMap::new();
        for photo in &self.photos {
            if self.handled_dispositions.contains_key(&photo.key)
                || self.in_flight_items.contains_key(&photo.key)
            {
                continue;
            }
            if photo.mark != Mark::Unmarked || !photo.edit.is_identity() {
                out.insert(
                    photo.key.clone(),
                    IngestItemDraft {
                        mark: photo.mark,
                        edit: photo.edit,
                    },
                );
            }
        }
        out
    }

    /// Number of scanned items matched against the disposable ingest history log.
    pub fn handled_count(&self) -> usize {
        self.handled_dispositions.len()
    }

    /// Total number of scanned items currently hidden when `show_handled` is `false`
    /// (previously handled plus queued/ingesting items).
    pub fn hidden_count(&self) -> usize {
        let mut count = self.handled_dispositions.len();
        for key in self.in_flight_items.keys() {
            if !self.handled_dispositions.contains_key(key) {
                count += 1;
            }
        }
        count
    }

    /// Returns the previously recorded disposition for `key`, if any.
    pub fn disposition_for(&self, key: &str) -> Option<IngestDisposition> {
        self.handled_dispositions.get(key).copied()
    }

    /// Returns the active/queued **Ingest** state for `key`, if locked by a pending batch.
    pub fn in_flight_state_for(&self, key: &str) -> Option<IngestItemQueueState> {
        self.in_flight_items.get(key).copied()
    }

    /// Returns the set of item IDs currently excluded from planning (handled + in-flight).
    pub fn excluded_item_ids(&self) -> HashSet<String> {
        let mut out: HashSet<String> = self.handled_dispositions.keys().cloned().collect();
        out.extend(self.in_flight_items.keys().cloned());
        out
    }

    pub fn selected_count(&self) -> usize {
        self.selected_keys.len()
    }

    pub fn is_selected(&self, key: &str) -> bool {
        self.selected_keys.contains(key)
    }

    pub fn range_selection_active(&self) -> bool {
        self.selection_anchor.is_some()
    }

    /// Returns `Some(&selected_keys)` when a non-empty batch selection is active.
    pub fn selected_item_ids_for_plan(&self) -> Option<HashSet<String>> {
        (!self.selected_keys.is_empty()).then(|| self.selected_keys.clone())
    }

    pub fn clear_selection(&mut self) {
        self.selected_keys.clear();
        self.selection_anchor = None;
        self.selection_base.clear();
        self.plan_stale = true;
    }

    /// Computes live culling mark counts over the scanned **Ingest Source** items.
    pub fn counts(&self) -> ShootCounts {
        let mut counts = ShootCounts {
            total: self.photos.len(),
            ..Default::default()
        };
        for photo in &self.photos {
            match photo.mark {
                Mark::Unmarked => counts.unhandled += 1,
                Mark::Keep => counts.kept += 1,
                Mark::Reject => counts.rejected += 1,
                Mark::Trash => counts.trashed += 1,
            }
        }
        counts
    }

    /// Returns the number of scanned items carrying non-default preview edits.
    pub fn edited_count(&self) -> usize {
        self.photos.iter().filter(|p| !p.edit.is_identity()).count()
    }

    /// Returns `true` when un-executed pre-ingest marks or edits would be lost on discard.
    pub fn has_unexecuted_changes(&self) -> bool {
        self.unexecuted_dirty
            && self.photos.iter().any(|p| {
                !self.handled_dispositions.contains_key(&p.key)
                    && !self.in_flight_items.contains_key(&p.key)
                    && (p.mark != Mark::Unmarked || !p.edit.is_identity())
            })
    }

    pub(super) fn refresh_dirty_flag(&mut self) {
        self.unexecuted_dirty = self.photos.iter().any(|p| {
            !self.handled_dispositions.contains_key(&p.key)
                && !self.in_flight_items.contains_key(&p.key)
                && (p.mark != Mark::Unmarked || !p.edit.is_identity())
        });
        self.plan_stale = true;
    }
}

/// Tracking metadata for an enqueued or running **Ingest** batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingIngestBatch {
    pub(super) source_path: PathBuf,
    pub(super) target_root_path: PathBuf,
    pub(super) target_shoots: Vec<PathBuf>,
    pub(super) item_keys: Vec<String>,
    pub(super) running: bool,
}

impl UiSession {
    /// Number of photos on the open **Ingest Source** that are neither handled nor in-flight.
    pub fn ingest_remaining_unhandled_count(&self) -> usize {
        let Some(ing) = &self.ingest else {
            return 0;
        };
        ing.photos
            .iter()
            .filter(|p| {
                !ing.handled_dispositions.contains_key(&p.key)
                    && !ing.in_flight_items.contains_key(&p.key)
            })
            .count()
    }
    pub fn ingest(&self) -> Option<&IngestSessionState> {
        self.ingest.as_ref()
    }

    pub fn ingest_open(&self) -> bool {
        self.ingest.is_some()
    }

    pub fn ingest_executing(&self) -> bool {
        !self.pending_ingest_batches.is_empty() || self.ingest.as_ref().is_some_and(|s| s.executing)
    }

    pub fn ingest_has_unexecuted_changes(&self) -> bool {
        self.ingest
            .as_ref()
            .is_some_and(IngestSessionState::has_unexecuted_changes)
    }
    pub(super) fn select_all_visible_ingest(&mut self) {
        let visible = self.filtered_indices();
        let mut selected_any = false;
        if let Some(ing) = &mut self.ingest {
            ing.selected_keys.clear();
            for idx in visible {
                if let Some(photo) = ing.photos.get(idx)
                    && !ing.in_flight_items.contains_key(&photo.key)
                {
                    ing.selected_keys.insert(photo.key.clone());
                    selected_any = true;
                }
            }
            ing.selection_anchor = None;
            ing.selection_base.clear();
            ing.plan_stale = true;
        }
        if selected_any {
            self.dismiss_ingest_summaries();
        }
    }

    pub(super) fn update_ingest_range_selection(&mut self) {
        let has_anchor = self
            .ingest
            .as_ref()
            .is_some_and(|ing| ing.selection_anchor.is_some());
        if !has_anchor {
            return;
        }
        let filtered = self.filtered_indices();
        let Some(ing) = &mut self.ingest else {
            return;
        };
        let (Some(anchor), Some(active)) = (ing.selection_anchor, ing.active_idx) else {
            return;
        };
        let (Some(pos_a), Some(pos_b)) = (
            filtered.iter().position(|&i| i == anchor),
            filtered.iter().position(|&i| i == active),
        ) else {
            return;
        };
        let (start, end) = if pos_a <= pos_b {
            (pos_a, pos_b)
        } else {
            (pos_b, pos_a)
        };
        ing.selected_keys = ing.selection_base.clone();
        for &idx in &filtered[start..=end] {
            if let Some(photo) = ing.photos.get(idx)
                && !ing.in_flight_items.contains_key(&photo.key)
            {
                ing.selected_keys.insert(photo.key.clone());
            }
        }
        ing.plan_stale = true;
    }

    pub(super) fn set_ingest_target_by_date(&mut self, effects: &mut SessionEffects) {
        let Some(ing) = &mut self.ingest else {
            return;
        };
        ing.target_mode = IngestTargetMode::ByDate;
        ing.slug_input.clear();
        ing.slug_error = None;
        ing.plan_stale = true;
        if ing.scan.is_some()
            && let Some(root) = ing.selected_root()
        {
            effects.push_command(SessionCommand::ReplanIngest {
                target_root_name: root.name.clone(),
                target_root_path: root.path.clone(),
            });
        }
    }

    pub(super) fn set_ingest_named_shoot_slug(
        &mut self,
        raw: String,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        let mut status_err: Option<String> = None;
        if let Some(ing) = &mut self.ingest {
            ing.slug_input = raw.clone();
            ing.plan_stale = true;
            if raw.trim().is_empty() {
                ing.target_mode = IngestTargetMode::ByDate;
                ing.slug_error = None;
                if ing.scan.is_some()
                    && let Some(root) = ing.selected_root()
                {
                    effects.push_command(SessionCommand::ReplanIngest {
                        target_root_name: root.name.clone(),
                        target_root_path: root.path.clone(),
                    });
                }
            } else {
                match normalize_shoot_slug(&raw) {
                    Ok(slug) => {
                        ing.target_mode = IngestTargetMode::NamedShoot {
                            slug,
                            anchor_date: None,
                        };
                        ing.slug_error = None;
                        if ing.scan.is_some()
                            && let Some(root) = ing.selected_root()
                        {
                            effects.push_command(SessionCommand::ReplanIngest {
                                target_root_name: root.name.clone(),
                                target_root_path: root.path.clone(),
                            });
                        }
                    }
                    Err(err) => {
                        ing.slug_error = Some(err.clone());
                        status_err = Some(err);
                    }
                }
            }
        }
        if let Some(err) = status_err {
            self.set_status(err, now);
        }
    }

    pub(super) fn prompt_ingest_discard(&mut self, pending: PendingIngestDiscard) {
        self.exit_crop_mode();
        if let Some(ing) = &mut self.ingest {
            ing.plan_modal_open = false;
            ing.pending_discard = Some(pending);
        }
    }

    pub(super) fn request_open_ingest(
        &mut self,
        path: Option<PathBuf>,
        _now: Instant,
        effects: &mut SessionEffects,
    ) {
        if self.ingest_has_unexecuted_changes() {
            self.prompt_ingest_discard(PendingIngestDiscard::OpenNewIngest { path });
            return;
        }
        effects.push_command(SessionCommand::FlushManifest);
        self.help_open = false;
        self.exit_crop_mode();
        self.sidebar.focused = false;
        self.clear_sidebar_filter();
        self.offline_shoot_notice = None;
        self.offline_drive_banner = None;
        if path.is_some() {
            self.sidebar.open = false;
        }
        self.grid_view = false;
        self.ingest = Some(IngestSessionState::new(path.clone()));
        self.ingest_history.clear();
        effects.push_command(SessionCommand::OpenIngest { path });
        effects.repaint = true;
    }

    pub(super) fn open_ingest_plan_modal(&mut self, now: Instant, effects: &mut SessionEffects) {
        let state = match self.ingest.as_mut() {
            Some(s) => s,
            None => return,
        };
        if state.scanning {
            self.set_status("Still scanning ingest source…", now);
            return;
        }
        if state.scan.is_none() {
            self.set_status("No ingest source scanned yet", now);
            return;
        }
        if state.plan.is_none() && state.selected_root().is_none() {
            self.set_status("Select an online Library Root to build an Ingest Plan", now);
            return;
        }
        if state.plan_stale
            && let Some(root) = state.selected_root()
        {
            effects.push_command(SessionCommand::ReplanIngest {
                target_root_name: root.name.clone(),
                target_root_path: root.path.clone(),
            });
        }
        state.plan_modal_open = true;
    }

    /// Updates online target **Library Roots** when opening **Ingest** without a source path yet.
    pub fn set_ingest_online_roots(&mut self, online_roots: Vec<IngestTargetRoot>) {
        if let Some(ing) = &mut self.ingest {
            let selected = default_ingest_root_index(&online_roots);
            ing.online_roots = online_roots;
            ing.selected_root_idx = selected;
        }
    }

    /// Adopts the result of scanning an **Ingest Source** and schedules planning when a target root is online.
    pub fn adopt_ingest_scan(
        &mut self,
        source_path: &Path,
        result: Result<IngestScan, String>,
        online_roots: Vec<IngestTargetRoot>,
        handled: BTreeMap<String, IngestDisposition>,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let Some(ing) = &mut self.ingest else {
            return effects;
        };
        let matches_source = ing.source_path.as_deref() == Some(source_path)
            || ing
                .source_path
                .as_deref()
                .is_some_and(|p| p == Path::new("mtp") && is_mtp_source_path(source_path));
        if !matches_source {
            return effects;
        }
        self.ingest_history.clear();
        let Some(ing) = &mut self.ingest else {
            return effects;
        };
        ing.source_path = Some(source_path.to_path_buf());
        ing.is_mtp = is_mtp_source_path(source_path);
        ing.scanning = false;
        ing.scan_busy = false;
        ing.scan_busy_gvfs_uris.clear();
        ing.online_roots = online_roots;
        ing.selected_root_idx = default_ingest_root_index(&ing.online_roots);
        ing.plan = None;
        ing.plan_modal_open = false;
        ing.pending_discard = None;
        ing.unexecuted_dirty = false;
        ing.plan_stale = false;
        ing.handled_dispositions = handled;
        ing.in_flight_items.clear();
        for batch in self.pending_ingest_batches.values() {
            if batch.source_path == source_path {
                let state = if batch.running {
                    IngestItemQueueState::Ingesting
                } else {
                    IngestItemQueueState::Queued
                };
                for key in &batch.item_keys {
                    ing.in_flight_items.insert(key.clone(), state);
                }
            }
        }
        ing.executing = self
            .pending_ingest_batches
            .values()
            .any(|b| b.source_path == source_path);
        ing.show_handled = false;
        ing.selected_keys.clear();
        ing.selection_anchor = None;
        ing.selection_base.clear();
        ing.target_mode = IngestTargetMode::ByDate;
        ing.slug_input.clear();
        ing.slug_error = None;
        ing.filter = Filter::All;
        ing.last_summary = None;
        ing.last_error = None;

        match result {
            Ok(scan) => {
                ing.source_label = scan.source_label.clone();
                ing.scan_error = None;
                ing.mtp_storages = scan.mtp_storages.clone();
                ing.active_mtp_storage_id = scan.active_mtp_storage_id;
                if !scan.mtp_storages.is_empty() {
                    ing.is_mtp = true;
                }
                ing.photos = scan
                    .items
                    .iter()
                    .map(|item| {
                        let initial_mark = if matches!(
                            ing.handled_dispositions.get(&item.id),
                            Some(IngestDisposition::SkippedTrash)
                        ) {
                            Mark::Trash
                        } else {
                            Mark::Unmarked
                        };
                        PhotoItem {
                            key: item.id.clone(),
                            stem: item.stem.clone(),
                            variant_id: None,
                            jpeg_path: item.jpeg.as_ref().map(|f| f.path.clone()),
                            raw_path: item.raw.as_ref().map(|f| f.path.clone()),
                            physical_folder: FolderSlot::Root,
                            mark: initial_mark,
                            last_executed_folder: None,
                            mark_dirty: false,
                            capture_time: item.capture_time,
                            exif: item.exif.clone(),
                            edit: EditParams::default(),
                            exports: BTreeMap::new(),
                        }
                    })
                    .collect();
                let selected_root = ing
                    .selected_root_idx
                    .and_then(|idx| ing.online_roots.get(idx))
                    .map(|r| (r.name.clone(), r.path.clone()));
                ing.scan = Some(scan);
                self.ensure_active_in_filter();
                self.grid_view = false;
                effects.set_viewport(ViewportEffect::Reset);
                effects.cache.bump_decode_generation = true;
                effects.cache.clear_full_decode_cache = true;
                effects.cache.clear_grid_textures = true;
                effects.cache.decode_window = true;
                if let Some((target_root_name, target_root_path)) = selected_root {
                    effects.push_command(SessionCommand::ReplanIngest {
                        target_root_name,
                        target_root_path,
                    });
                } else {
                    self.set_status("No online Library Root configured for Ingest", now);
                }
            }
            Err(err) => {
                ing.scan = None;
                ing.photos.clear();
                ing.active_idx = None;
                ing.scan_error = Some(err.clone());
                self.set_status(format!("Ingest scan failed: {err}"), now);
            }
        }
        effects.repaint = true;
        effects
    }

    /// Records an MTP `EBUSY` / GVFS contention failure so the UI can offer one-click release.
    pub fn adopt_ingest_scan_busy(
        &mut self,
        source_path: &Path,
        message: String,
        gvfs_uris: Vec<String>,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let Some(ing) = &mut self.ingest else {
            return effects;
        };
        let matches_source = ing.source_path.as_deref() == Some(source_path)
            || ing
                .source_path
                .as_deref()
                .is_some_and(|p| p == Path::new("mtp") && is_mtp_source_path(source_path));
        if !matches_source {
            return effects;
        }
        ing.source_path = Some(source_path.to_path_buf());
        ing.is_mtp = true;
        ing.scanning = false;
        ing.scan = None;
        ing.photos.clear();
        ing.active_idx = None;
        ing.scan_error = Some(message.clone());
        ing.scan_busy = true;
        ing.scan_busy_gvfs_uris = gvfs_uris;
        self.set_status(message, now);
        effects.repaint = true;
        effects
    }

    /// Requests switching the active MTP device storage (e.g. Internal Memory vs microSD).
    /// Guards un-executed pre-ingest marks/edits with [`PendingIngestDiscard::SwitchMtpStorage`].
    pub(super) fn request_switch_mtp_storage(
        &mut self,
        storage_id: u64,
        _now: Instant,
        effects: &mut SessionEffects,
    ) {
        let same_or_missing = self.ingest.as_ref().is_none_or(|ing| {
            !ing.is_mtp
                || ing.active_mtp_storage_id == Some(storage_id)
                || ing.source_path.is_none()
        });
        if same_or_missing {
            return;
        }
        if self.ingest_has_unexecuted_changes() {
            self.prompt_ingest_discard(PendingIngestDiscard::SwitchMtpStorage(storage_id));
            return;
        }
        self.start_mtp_storage_switch(storage_id, effects);
    }

    pub(super) fn start_mtp_storage_switch(
        &mut self,
        storage_id: u64,
        effects: &mut SessionEffects,
    ) {
        let Some(ing) = &mut self.ingest else {
            return;
        };
        let Some(source_path) = ing.source_path.clone() else {
            return;
        };
        self.ingest_history.clear();
        let Some(ing) = &mut self.ingest else {
            return;
        };
        ing.scanning = true;
        ing.active_mtp_storage_id = Some(storage_id);
        ing.plan = None;
        ing.plan_modal_open = false;
        ing.pending_discard = None;
        ing.unexecuted_dirty = false;
        ing.plan_stale = false;
        ing.selected_keys.clear();
        ing.selection_anchor = None;
        ing.selection_base.clear();
        ing.scan_busy = false;
        ing.scan_busy_gvfs_uris.clear();
        self.exit_crop_mode();
        effects.push_command(SessionCommand::ScanMtpStorage {
            source_path,
            storage_id,
        });
        effects.repaint = true;
    }

    /// Lazily hydrates full EXIF metadata for an **Ingest** item after its preview file is cached locally.
    pub fn apply_ingest_exif(&mut self, item_id: &str, header: ExifHeader) {
        let Some(ing) = &mut self.ingest else {
            return;
        };
        if let Some(photo) = ing.photos.iter_mut().find(|p| p.key == item_id) {
            if photo.capture_time.is_none() && header.capture_time.is_some() {
                photo.capture_time = header.capture_time;
            }
            if photo.exif.is_empty() && !header.summary.is_empty() {
                photo.exif = header.summary;
            }
        }
    }

    /// Adopts a newly computed dry-run [`IngestPlan`].
    pub fn adopt_ingest_plan(&mut self, plan: IngestPlan) {
        if let Some(ing) = &mut self.ingest {
            ing.plan = Some(plan);
            ing.plan_stale = false;
        }
    }

    /// Updates live copy progress for the active **Ingest** execution.
    pub fn update_ingest_progress(&mut self, progress: IngestProgress) -> SessionEffects {
        if let Some(ing) = &mut self.ingest {
            ing.progress = Some(progress);
        }
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    /// Records a newly enqueued **Ingest** batch returned by `BackgroundJobs::enqueue`.
    pub fn record_ingest_job_enqueued(
        &mut self,
        job_id: JobId,
        source_path: PathBuf,
        target_root_path: PathBuf,
        target_shoots: Vec<PathBuf>,
        item_keys: Vec<String>,
    ) {
        self.pending_ingest_batches.insert(
            job_id,
            PendingIngestBatch {
                source_path,
                target_root_path,
                target_shoots,
                item_keys,
                running: false,
            },
        );
    }

    /// Marks an enqueued **Ingest** batch as actively copying on the worker thread.
    pub fn mark_ingest_job_started(&mut self, job_id: JobId) {
        let mut started_source: Option<PathBuf> = None;
        let mut started_keys: Vec<String> = Vec::new();
        if let Some(batch) = self.pending_ingest_batches.get_mut(&job_id) {
            batch.running = true;
            started_source = Some(batch.source_path.clone());
            started_keys = batch.item_keys.clone();
        }
        if let Some(src) = started_source
            && let Some(ing) = &mut self.ingest
            && ing.source_path.as_deref() == Some(src.as_path())
        {
            for key in &started_keys {
                if ing.in_flight_items.contains_key(key) {
                    ing.in_flight_items
                        .insert(key.clone(), IngestItemQueueState::Ingesting);
                }
            }
        }
    }

    /// Restores items belonging to a cancelled queued **Ingest** batch.
    pub fn adopt_ingest_job_cancelled(
        &mut self,
        job_id: JobId,
        restored_keys: &[String],
        reason: &str,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let removed = self.pending_ingest_batches.remove(&job_id);
        let still_pending = !self.pending_ingest_batches.is_empty();
        let mut selected_root: Option<(String, PathBuf)> = None;
        if let Some(ing) = &mut self.ingest {
            let matches_open_source = removed
                .as_ref()
                .is_none_or(|b| ing.source_path.as_deref() == Some(b.source_path.as_path()));
            if matches_open_source {
                for key in restored_keys {
                    ing.in_flight_items.remove(key);
                }
                ing.executing = still_pending;
                if !still_pending {
                    ing.progress = None;
                }
                ing.refresh_dirty_flag();
                selected_root = ing
                    .selected_root()
                    .map(|r| (r.name.clone(), r.path.clone()));
            }
        }
        self.ensure_active_in_filter();
        self.set_status(format!("Ingest batch cancelled: {reason}"), now);
        if let Some((target_root_name, target_root_path)) = selected_root {
            effects.push_command(SessionCommand::ReplanIngest {
                target_root_name,
                target_root_path,
            });
        }
        effects.repaint = true;
        effects
    }

    /// Adopts completion of an **Ingest** copy job immediately at 100%, restoring failed items and
    /// enqueuing post-ingest **Offline Cache** preview generation separately.
    pub fn adopt_ingest_job_completion(
        &mut self,
        job_id: Option<JobId>,
        target_root_path: PathBuf,
        item_keys: &[String],
        result: Result<IngestSummary, String>,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let removed = job_id.and_then(|id| self.pending_ingest_batches.remove(&id));
        let still_pending = !self.pending_ingest_batches.is_empty();
        let mut selected_root: Option<(String, PathBuf)> = None;
        let matches_open_source = self.ingest.as_ref().is_some_and(|ing| {
            removed
                .as_ref()
                .is_none_or(|b| ing.source_path.as_deref() == Some(b.source_path.as_path()))
        });

        match result {
            Ok(summary) => {
                let copied = summary.files_copied;
                let trash_skipped = summary.trash_skipped;
                let errors = summary.errors.len();
                let shoots_touched = summary.shoots_touched.clone();
                let label = self
                    .ingest
                    .as_ref()
                    .filter(|_| matches_open_source)
                    .map(|i| i.source_label.as_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "Ingest".to_string(), |s| format!("Ingest {s}"));

                self.push_job_summary(
                    JobSummaryPayload::Ingest {
                        label,
                        result: Ok(summary.clone()),
                    },
                    None,
                );

                if matches_open_source && let Some(ing) = &mut self.ingest {
                    ing.executing = still_pending;
                    if !still_pending {
                        ing.progress = None;
                    }
                    for key in item_keys {
                        ing.in_flight_items.remove(key);
                    }
                    if let Some(scan) = &ing.scan {
                        for (fp, entry) in &summary.recorded_outcomes {
                            for item in &scan.items {
                                if &item.fingerprint == fp {
                                    ing.handled_dispositions
                                        .insert(item.id.clone(), entry.disposition);
                                    ing.selected_keys.remove(&item.id);
                                }
                            }
                        }
                    }
                    ing.refresh_dirty_flag();
                    selected_root = ing
                        .selected_root()
                        .map(|r| (r.name.clone(), r.path.clone()));
                    ing.last_summary = Some(summary);
                    ing.last_error = None;
                }

                if errors == 0 {
                    self.set_status(format!("Ingest complete: copied {copied} file(s)"), now);
                } else {
                    self.set_status(
                        format!("Ingest finished with {errors} error(s) ({copied} copied)"),
                        now,
                    );
                }
                self.ensure_active_in_filter();
                if copied > 0 && !self.config.library_roots.is_empty() {
                    effects.push_command(SessionCommand::StartLibraryScan);
                }
                if !shoots_touched.is_empty() {
                    effects.push_command(SessionCommand::EnqueuePostIngestCache {
                        target_root_path,
                        shoot_roots: shoots_touched,
                    });
                }
                if (copied > 0 || trash_skipped > 0 || errors > 0 || !item_keys.is_empty())
                    && let Some((target_root_name, target_root_path)) = selected_root
                {
                    effects.push_command(SessionCommand::ReplanIngest {
                        target_root_name,
                        target_root_path,
                    });
                }
            }
            Err(err) => {
                let label = self
                    .ingest
                    .as_ref()
                    .filter(|_| matches_open_source)
                    .map(|i| i.source_label.as_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "Ingest".to_string(), |s| format!("Ingest {s}"));
                self.push_job_summary(
                    JobSummaryPayload::Ingest {
                        label,
                        result: Err(err.clone()),
                    },
                    None,
                );
                if matches_open_source && let Some(ing) = &mut self.ingest {
                    ing.executing = still_pending;
                    if !still_pending {
                        ing.progress = None;
                    }
                    for key in item_keys {
                        ing.in_flight_items.remove(key);
                    }
                    ing.refresh_dirty_flag();
                    selected_root = ing
                        .selected_root()
                        .map(|r| (r.name.clone(), r.path.clone()));
                    ing.last_error = Some(err.clone());
                }
                self.ensure_active_in_filter();
                self.set_status(format!("Ingest failed: {err}"), now);
                if let Some((target_root_name, target_root_path)) = selected_root {
                    effects.push_command(SessionCommand::ReplanIngest {
                        target_root_name,
                        target_root_path,
                    });
                }
            }
        }
        effects.repaint = true;
        effects
    }

    /// Adopts completion of an **Ingest** copy run, refreshing the library sidebar and replanning.
    pub fn adopt_ingest_completion(
        &mut self,
        result: Result<IngestSummary, String>,
        now: Instant,
    ) -> SessionEffects {
        let oldest_id = self.pending_ingest_batches.keys().next().copied();
        let (target_root_path, item_keys) = oldest_id
            .and_then(|id| self.pending_ingest_batches.get(&id))
            .map(|b| (b.target_root_path.clone(), b.item_keys.clone()))
            .unwrap_or_else(|| {
                let root = self
                    .ingest
                    .as_ref()
                    .and_then(|i| i.selected_root())
                    .map(|r| r.path.clone())
                    .unwrap_or_default();
                (root, Vec::new())
            });
        self.adopt_ingest_job_completion(oldest_id, target_root_path, &item_keys, result, now)
    }
}
