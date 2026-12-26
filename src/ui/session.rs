use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::decode::ExifHeader;
use crate::histogram::HistogramMode;
use crate::ingest::IngestScan;
use crate::ingest::detect::DetectedIngestSource;
use crate::ingest::execute::{IngestProgress, IngestSummary};
use crate::ingest::history::IngestDisposition;
use crate::ingest::plan::{
    IngestItemDraft, IngestPlan, IngestTargetMode, IngestTargetRoot, default_ingest_root_index,
    normalize_shoot_slug,
};
use crate::model::{
    EditParams, FolderSlot, Mark, apply_aspect_preset, apply_rotate_90_step,
    clamp_crop_to_rotated_bounds, rotated_aspect,
};
use crate::shoot::execute::{ExecuteProgress, ExecuteSummary};
use crate::shoot::library::{DriveStatus, LibraryDriveState};
use crate::shoot::manifest::Manifest;
use crate::shoot::offline_cache::{
    CachePruneMode, DriveCacheProgress, DriveCacheSummary, PruneSummary, format_bytes_human,
};
use crate::shoot::{PhotoItem, Shoot, ShootCounts, apply_hydrated_exif};

use super::jobs::{IngestItemQueueState, JobId, ShootCacheSummary};
use super::keymap::{Action, Filter, KeyEvent, KeyRouter, Mode};
pub use super::sidebar_tree::{FuzzyShootMatch, SidebarRowKind, SidebarTarget, SidebarTreeRow};
use super::sidebar_tree::{build_visible_sidebar_rows, fuzzy_match_shoots, shoot_ancestor_targets};

const ZOOM_PAN_STEP: f32 = 0.08;
pub const AUTO_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);
pub const STATUS_MSG_TTL: Duration = Duration::from_secs(5);
pub const EXECUTE_TOAST_TTL: Duration = Duration::from_secs(3);
pub const CACHE_SUMMARY_TTL: Duration = Duration::from_secs(4);

/// Identifier for a completion summary card rendered in the top-right background HUD.
pub type HudSummaryId = u64;

/// Payload rendered inside a [`JobSummaryCard`] in the unified top-right floating HUD.
#[derive(Debug, Clone, PartialEq)]
pub enum JobSummaryPayload {
    Ingest {
        label: String,
        result: Result<IngestSummary, String>,
    },
    Execute {
        label: String,
        result: Result<ExecuteSummary, String>,
    },
    OfflineCacheShoots {
        label: String,
        summary: ShootCacheSummary,
    },
    DriveCache {
        label: String,
        result: Result<DriveCacheSummary, String>,
    },
}

/// Completed job notification displayed in the top-right background HUD.
#[derive(Debug, Clone, PartialEq)]
pub struct JobSummaryCard {
    pub id: HudSummaryId,
    pub payload: JobSummaryPayload,
    pub auto_fade_at: Option<Instant>,
}

/// Outcome delivered by the host execute worker to [`UiSession::adopt_execute_completion`].
#[derive(Debug, Clone, PartialEq)]
pub enum ExecuteCompletion {
    Succeeded {
        shoot: Shoot,
        summary: ExecuteSummary,
    },
    Failed {
        shoot: Shoot,
        error: String,
        root_accessible: bool,
    },
    Disconnected,
}

/// Reason a **Shoot** is currently busy with an active or queued background write job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyShootKind {
    Ingesting,
    Executing,
}

fn round_ev(ev: f32) -> f32 {
    ((ev * 100.0).round() / 100.0).clamp(-6.0, 6.0)
}

/// Per-transition host context supplied to [`UiSession`] without coupling it to clocks or caches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCtx {
    pub now: Instant,
    pub active_dims: (u32, u32),
    pub zoom_toggle: bool,
    pub is_zoomed: bool,
}

impl SessionCtx {
    /// Builds a default context anchored at `now` with `(3, 2)` upright aspect fallback.
    pub fn at(now: Instant) -> Self {
        Self {
            now,
            active_dims: (3, 2),
            zoom_toggle: false,
            is_zoomed: false,
        }
    }
}

/// Camera/viewport effect emitted by [`UiSession`] transitions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewportEffect {
    Reset,
    ToggleZoom,
    PanBy([f32; 2]),
}

/// Cache and decode-window synchronization flags coalesced across transitions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheSync {
    pub reset_exif_scan: bool,
    pub clear_all_caches: bool,
    pub clear_full_decode_cache: bool,
    pub bump_decode_generation: bool,
    pub clear_grid_textures: bool,
    pub active_exif: bool,
    pub pending_count: bool,
    pub decode_window: bool,
}

impl CacheSync {
    /// Coalesces `other` into `self` using logical OR.
    pub fn merge(&mut self, other: Self) {
        self.reset_exif_scan |= other.reset_exif_scan;
        self.clear_all_caches |= other.clear_all_caches;
        self.clear_full_decode_cache |= other.clear_full_decode_cache;
        self.bump_decode_generation |= other.bump_decode_generation;
        self.clear_grid_textures |= other.clear_grid_textures;
        self.active_exif |= other.active_exif;
        self.pending_count |= other.pending_count;
        self.decode_window |= other.decode_window;
    }

    /// Returns `true` if no cache or decode synchronization flag is set.
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Ordered imperative commands for the desktop shell to execute after state updates.
#[derive(Debug, Clone, PartialEq)]
pub enum SessionCommand {
    FlushManifest,
    OpenTarget {
        path: PathBuf,
        hide_sidebar: bool,
    },
    OpenOfflineShoot {
        notice: OfflineShootNotice,
        hide_sidebar: bool,
    },
    OpenIngest {
        path: Option<PathBuf>,
    },
    ReplanIngest {
        target_root_name: String,
        target_root_path: PathBuf,
    },
    ReloadCurrent,
    StartLibraryScan,
    ScanIngestSources,
    StartDriveCache {
        drive_name: String,
        root_path: PathBuf,
    },
    PruneOfflineCache {
        mode: CachePruneMode,
    },
    StartExecute,
    EnqueueIngest {
        source_path: PathBuf,
        source_label: String,
        plan: Box<IngestPlan>,
        item_keys: Vec<String>,
    },
    EnqueuePostIngestCache {
        target_root_path: PathBuf,
        shoot_roots: Vec<PathBuf>,
    },
    CancelBackgroundJob(JobId),
    ComputeAutoLevels,
    CloseWindow,
}

/// Panel, overlay, toast, and layout callbacks routed through [`UiSession::apply_widget`].
#[derive(Debug, Clone, PartialEq)]
pub enum WidgetEvent {
    SetSidebarVisibleRows(usize),
    SetGridCols(usize),
    DismissConfigError,
    DismissExecuteToast,
    CancelBackgroundJob(JobId),
    DismissJobSummary(HudSummaryId),
    DismissAllJobSummaries,
    IngestContinueBrowsing(HudSummaryId),
    CloseHelp,
    ToggleSidebar,
    ToggleHistogram,
    ToggleGrid,
    EnterCropFromStatusBar,
    CycleFilter,
    RequestExecute,
    ToggleHelp,
    SidebarOpenShoot(PathBuf),
    SidebarOpenIngestSource(PathBuf),
    SidebarToggleNode(SidebarTarget),
    SidebarStartFilter,
    SidebarClearFilter,
    SidebarJumpToShoot(PathBuf),
    SidebarCacheDrive(PathBuf),
    SidebarRefreshLibrary,
    SidebarCollapse,
    UnfocusSidebar,
    GridClickPhoto(usize),
    GridOpenSingle,
    SetStraightenDragging(bool),
    CloseCropToolbar,
    ToggleHistogramMode,
    RequestAutoLevels,
    CloseHistogram,
    SetEdit(EditParams),
    IngestSelectRoot(usize),
    IngestOpenPlanModal,
    IngestConfirmExecute,
    IngestCancelPlanModal,
    IngestClose,
    IngestOpenResultShoot(PathBuf),
    IngestConfirmDiscard,
    IngestCancelDiscard,
    IngestRequestQuit,
    IngestToggleShowHandled,
    IngestSetTargetByDate,
    IngestSetNamedShootSlug(String),
    IngestClearSelection,
    IngestSelectAllVisible,
}

/// Coalesced side-effect bundle returned by every [`UiSession`] transition.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SessionEffects {
    pub viewport: Option<ViewportEffect>,
    pub cache: CacheSync,
    pub commands: Vec<SessionCommand>,
    pub repaint: bool,
    pub repaint_after: Option<Duration>,
}

impl SessionEffects {
    /// Coalesces `other` into `self`.
    ///
    /// `ViewportEffect::Reset` supersedes pan/toggle/reset; consecutive `PanBy` vectors sum;
    /// cache flags OR; commands append in order; shortest `repaint_after` wins.
    pub fn merge(&mut self, other: Self) {
        self.viewport = merge_viewport(self.viewport, other.viewport);
        self.cache.merge(other.cache);
        self.commands.extend(other.commands);
        self.repaint |= other.repaint;
        self.repaint_after = match (self.repaint_after, other.repaint_after) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
    }

    /// Applies a single viewport effect using the same coalescing rule as [`Self::merge`].
    pub fn set_viewport(&mut self, effect: ViewportEffect) {
        self.viewport = merge_viewport(self.viewport, Some(effect));
    }

    /// Appends an imperative command in execution order.
    pub fn push_command(&mut self, cmd: SessionCommand) {
        self.commands.push(cmd);
    }

    /// Returns `true` when no viewport, cache, command, or repaint effect is queued.
    pub fn is_empty(&self) -> bool {
        self.viewport.is_none()
            && self.cache.is_empty()
            && self.commands.is_empty()
            && !self.repaint
            && self.repaint_after.is_none()
    }
}

fn merge_viewport(
    current: Option<ViewportEffect>,
    incoming: Option<ViewportEffect>,
) -> Option<ViewportEffect> {
    match (current, incoming) {
        (Some(ViewportEffect::Reset), _) | (_, Some(ViewportEffect::Reset)) => {
            Some(ViewportEffect::Reset)
        }
        (Some(ViewportEffect::PanBy(a)), Some(ViewportEffect::PanBy(b))) => {
            Some(ViewportEffect::PanBy([a[0] + b[0], a[1] + b[1]]))
        }
        (cur, None) => cur,
        (_, inc) => inc,
    }
}

/// Framework-independent key description used with [`InputConsumption::retain_key`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyRetentionQuery {
    pub is_tab: bool,
    pub ascii_char: Option<char>,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub command: bool,
}

/// Pure event-retention policy evaluated after routing a frame's key events.
#[derive(Debug, Clone, Copy)]
pub struct InputConsumption<'a> {
    active: bool,
    was_in_command: bool,
    in_sidebar_filter: bool,
    consume_tab: bool,
    consume_ctrl: bool,
    mode: Mode,
    key_router: &'a KeyRouter,
}

impl<'a> InputConsumption<'a> {
    /// Returns `true` when frame text and key events should be filtered by [`Self::retain_key`].
    pub fn should_filter(&self) -> bool {
        self.active
    }

    /// Returns `true` if the host UI framework should retain the key event for widget handling.
    pub fn retain_key(&self, query: KeyRetentionQuery) -> bool {
        if !self.active {
            return true;
        }
        if self.in_sidebar_filter {
            return false;
        }
        if self.consume_ctrl
            && query.ctrl
            && !query.alt
            && !query.shift
            && query
                .ascii_char
                .is_some_and(|ch| self.key_router.wants_ctrl_key(self.mode, ch))
        {
            false
        } else if !self.was_in_command && (query.ctrl || query.alt || query.command) {
            true
        } else {
            query.is_tab && !self.consume_tab
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusOwner {
    Help,
    CommandLine,
    IngestModal,
    Crop,
    SidebarFilter,
    Sidebar,
    ZoomedViewport,
    Grid,
    Viewport,
}

/// Read-only notice displayed when selecting a **Shoot** whose **Library Root** is offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineShootNotice {
    pub drive_name: String,
    pub root_path: PathBuf,
    pub rel_path: String,
    pub abs_path: PathBuf,
    pub counts: ShootCounts,
}

/// Active read-only banner metadata when browsing a cached offline **Shoot**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineDriveBanner {
    pub drive_name: String,
    pub root_path: PathBuf,
    pub rel_path: String,
}

struct SidebarState {
    open: bool,
    focused: bool,
    selected_target: Option<SidebarTarget>,
    expanded_nodes: HashSet<SidebarTarget>,
    initialized_roots: HashSet<PathBuf>,
    filter_active: bool,
    filter_query: String,
    filter_selected_idx: usize,
    scroll_to_selected: bool,
    last_visible_rows: usize,
}

fn photo_matches_filter(photo: &PhotoItem, filter: Filter) -> bool {
    match filter {
        Filter::All => true,
        Filter::Unhandled => photo.mark == Mark::Unmarked,
        Filter::Kept => photo.mark == Mark::Keep,
        Filter::Rejected => photo.mark == Mark::Reject,
        Filter::Trash => photo.mark == Mark::Trash,
    }
}

#[derive(Debug, Default)]
struct ExecuteUiState {
    in_flight: bool,
    progress: Option<ExecuteProgress>,
    last_summary: Option<ExecuteSummary>,
    last_finished_at: Option<Instant>,
    last_error: Option<String>,
    pending_count: usize,
}

/// Action paused pending user confirmation to discard un-executed pre-ingest marks or edits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PendingIngestDiscard {
    CloseIngest,
    QuitApp,
    OpenShoot { path: PathBuf, hide_sidebar: bool },
    OpenNewIngest { path: Option<PathBuf> },
}

/// Pure session state for the active **Ingest** view.
#[derive(Debug, Clone)]
pub struct IngestSessionState {
    pub source_path: Option<PathBuf>,
    pub source_label: String,
    pub scanning: bool,
    pub scan: Option<IngestScan>,
    pub scan_error: Option<String>,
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
    selection_base: HashSet<String>,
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
        let scanning = source_path.is_some();
        Self {
            source_path,
            source_label,
            scanning,
            scan: None,
            scan_error: None,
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

    fn refresh_dirty_flag(&mut self) {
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
struct PendingIngestBatch {
    source_path: PathBuf,
    target_root_path: PathBuf,
    target_shoots: Vec<PathBuf>,
    item_keys: Vec<String>,
    running: bool,
}

/// Pure, in-process UI session owning the active `Shoot`, `Mode`, `Filter`, focus arbitration,
/// sidebar/grid/help/histogram toggle state, and stateless-mode `KeyRouter`.
pub struct UiSession {
    config: Config,
    config_error: Option<String>,
    drives: Vec<LibraryDriveState>,
    detected_sources: Vec<DetectedIngestSource>,
    shoot: Option<Shoot>,
    offline_shoot_notice: Option<OfflineShootNotice>,
    offline_drive_banner: Option<OfflineDriveBanner>,
    active_idx: Option<usize>,
    filter: Filter,
    mode: Mode,
    key_router: KeyRouter,
    grid_view: bool,
    last_grid_cols: usize,
    scroll_grid_to_active: bool,
    sidebar: SidebarState,
    help_open: bool,
    histogram_open: bool,
    histogram_mode: HistogramMode,
    straighten_dragging: bool,
    last_edit_at: Option<Instant>,
    status_message: Option<(String, Instant)>,
    execute: ExecuteUiState,
    ingest: Option<IngestSessionState>,
    library_scanning: bool,
    drive_cache_in_flight: Option<PathBuf>,
    pending_ingest_batches: BTreeMap<JobId, PendingIngestBatch>,
    pending_execute_jobs: BTreeMap<JobId, PathBuf>,
    job_summaries: Vec<JobSummaryCard>,
    next_hud_summary_id: HudSummaryId,
    lazy_exif_checked: HashSet<String>,
}

impl UiSession {
    /// Creates a new session with the given configuration, optional config error, library drives,
    /// and initial sidebar state.
    pub fn new(
        config: Config,
        config_error: Option<String>,
        drives: Vec<LibraryDriveState>,
        sidebar_open: bool,
    ) -> Self {
        let key_router = KeyRouter::new(&config.ux);
        let mut session = Self {
            config,
            config_error,
            drives,
            detected_sources: Vec::new(),
            shoot: None,
            offline_shoot_notice: None,
            offline_drive_banner: None,
            active_idx: None,
            filter: Filter::All,
            mode: Mode::Normal,
            key_router,
            grid_view: false,
            last_grid_cols: 4,
            scroll_grid_to_active: false,
            sidebar: SidebarState {
                open: sidebar_open,
                focused: sidebar_open,
                selected_target: None,
                expanded_nodes: HashSet::new(),
                initialized_roots: HashSet::new(),
                filter_active: false,
                filter_query: String::new(),
                filter_selected_idx: 0,
                scroll_to_selected: false,
                last_visible_rows: 20,
            },
            help_open: false,
            histogram_open: false,
            histogram_mode: HistogramMode::RgbLuma,
            straighten_dragging: false,
            last_edit_at: None,
            status_message: None,
            execute: ExecuteUiState::default(),
            ingest: None,
            library_scanning: false,
            drive_cache_in_flight: None,
            pending_ingest_batches: BTreeMap::new(),
            pending_execute_jobs: BTreeMap::new(),
            job_summaries: Vec::new(),
            next_hud_summary_id: 1,
            lazy_exif_checked: HashSet::new(),
        };
        session.init_sidebar_tree_defaults();
        session.sync_sidebar_selection();
        session
    }

    /// Creates a new session opened directly on `shoot` with the sidebar hidden.
    pub fn with_shoot(config: Config, shoot: Shoot) -> Self {
        let active_idx = (!shoot.photos.is_empty()).then_some(0);
        let mut session = Self::new(config, None, Vec::new(), false);
        session.shoot = Some(shoot);
        session.active_idx = active_idx;
        session.recompute_pending_count();
        session
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn config_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    pub fn last_edit_at(&self) -> Option<Instant> {
        self.last_edit_at
    }

    pub fn execute_in_flight(&self) -> bool {
        !self.pending_execute_jobs.is_empty() || self.execute.in_flight
    }

    /// Returns `true` if the currently open **Shoot** is executing in the background.
    pub fn active_shoot_executing(&self) -> bool {
        if !self.pending_execute_jobs.is_empty() {
            self.shoot.as_ref().is_some_and(|s| {
                self.pending_execute_jobs
                    .values()
                    .any(|root| root == &s.root)
            })
        } else {
            self.execute.in_flight
        }
    }

    /// Returns `true` if any background write job (**Ingest** or `:execute`) is running or queued.
    pub fn has_pending_writes(&self) -> bool {
        self.execute_in_flight() || self.ingest_executing()
    }

    /// Returns all **Shoots** currently targeted by active or queued write jobs.
    pub fn busy_shoots(&self) -> BTreeMap<PathBuf, BusyShootKind> {
        let mut out = BTreeMap::new();
        for root in self.pending_execute_jobs.values() {
            out.insert(root.clone(), BusyShootKind::Executing);
        }
        if self.execute.in_flight
            && self.pending_execute_jobs.is_empty()
            && let Some(shoot) = &self.shoot
        {
            out.insert(shoot.root.clone(), BusyShootKind::Executing);
        }
        for batch in self.pending_ingest_batches.values() {
            for shoot in &batch.target_shoots {
                out.insert(shoot.clone(), BusyShootKind::Ingesting);
            }
        }
        out
    }

    /// Returns the busy reason if `path` (or its parent directory) belongs to a busy **Shoot**.
    pub fn busy_shoot_kind(&self, path: &Path) -> Option<BusyShootKind> {
        let busy = self.busy_shoots();
        busy.get(path)
            .copied()
            .or_else(|| path.parent().and_then(|p| busy.get(p).copied()))
    }

    /// Reports a non-blocking status notice when attempting to open a busy **Shoot**.
    pub fn report_busy_shoot(&mut self, kind: BusyShootKind, now: Instant) {
        let msg = match kind {
            BusyShootKind::Ingesting => {
                "Shoot is currently being ingested — wait for copy to finish"
            }
            BusyShootKind::Executing => "Shoot is currently executing — wait for execute to finish",
        };
        self.set_status(msg, now);
    }

    pub fn execute_progress(&self) -> Option<&ExecuteProgress> {
        self.execute.progress.as_ref()
    }

    pub fn execute_last_summary(&self) -> Option<&ExecuteSummary> {
        self.execute.last_summary.as_ref()
    }

    pub fn execute_last_finished_at(&self) -> Option<Instant> {
        self.execute.last_finished_at
    }

    pub fn execute_last_error(&self) -> Option<&str> {
        self.execute.last_error.as_deref()
    }

    pub fn execute_pending_count(&self) -> usize {
        self.execute.pending_count
    }

    pub fn has_execute_toast(&self) -> bool {
        self.execute.in_flight
            || self.execute.last_summary.is_some()
            || self.execute.last_error.is_some()
    }

    pub fn job_summaries(&self) -> &[JobSummaryCard] {
        &self.job_summaries
    }

    pub fn has_hud_overlay(&self, has_active_jobs: bool) -> bool {
        has_active_jobs || !self.job_summaries.is_empty() || self.has_execute_toast()
    }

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

    fn push_job_summary(
        &mut self,
        payload: JobSummaryPayload,
        auto_fade_at: Option<Instant>,
    ) -> HudSummaryId {
        let id = self.next_hud_summary_id;
        self.next_hud_summary_id += 1;
        self.job_summaries.push(JobSummaryCard {
            id,
            payload,
            auto_fade_at,
        });
        id
    }

    fn dismiss_ingest_summaries(&mut self) {
        self.job_summaries
            .retain(|c| !matches!(c.payload, JobSummaryPayload::Ingest { .. }));
        if let Some(ing) = &mut self.ingest {
            ing.last_summary = None;
            ing.last_error = None;
        }
    }

    fn dismiss_all_job_summaries(&mut self) {
        self.job_summaries.clear();
        self.clear_execute_feedback();
        if let Some(ing) = &mut self.ingest {
            ing.last_summary = None;
            ing.last_error = None;
        }
    }

    pub fn library_scanning(&self) -> bool {
        self.library_scanning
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

    pub fn active_photos(&self) -> Option<&[PhotoItem]> {
        if let Some(ing) = &self.ingest {
            Some(ing.photos.as_slice())
        } else {
            self.shoot.as_ref().map(|s| s.photos.as_slice())
        }
    }

    pub fn is_exif_checked(&self, key: &str) -> bool {
        self.lazy_exif_checked.contains(key)
    }

    pub fn drives(&self) -> &[LibraryDriveState] {
        &self.drives
    }

    pub fn shoot(&self) -> Option<&Shoot> {
        self.shoot.as_ref()
    }

    pub fn active_idx(&self) -> Option<usize> {
        if let Some(ing) = &self.ingest {
            ing.active_idx
        } else {
            self.active_idx
        }
    }

    pub fn active_photo(&self) -> Option<&PhotoItem> {
        let photos = self.active_photos()?;
        let idx = self.active_idx()?;
        photos.get(idx)
    }

    pub fn filter(&self) -> Filter {
        if let Some(ing) = &self.ingest {
            ing.filter
        } else {
            self.filter
        }
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn key_router(&self) -> &KeyRouter {
        &self.key_router
    }

    pub fn command_buffer(&self) -> &str {
        self.key_router.command_buffer()
    }

    pub fn pending_sequence(&self) -> &str {
        self.key_router.pending_sequence()
    }

    pub fn grid_view(&self) -> bool {
        self.grid_view
    }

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

    pub fn help_open(&self) -> bool {
        self.help_open
    }

    pub fn histogram_open(&self) -> bool {
        self.histogram_open
    }

    pub fn histogram_mode(&self) -> HistogramMode {
        self.histogram_mode
    }

    pub fn straighten_dragging(&self) -> bool {
        self.straighten_dragging
    }

    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_ref().map(|(m, _)| m.as_str())
    }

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

    /// Returns `true` when holding `\` is allowed to peek at the unedited original image.
    pub fn can_peek_backslash(&self, text_edit_focused: bool) -> bool {
        !text_edit_focused
            && !matches!(
                self.focus_owner_modal(),
                FocusOwner::Help
                    | FocusOwner::CommandLine
                    | FocusOwner::IngestModal
                    | FocusOwner::SidebarFilter
            )
            && self.config.ux.leader != "\\"
            && self.config.ux.localleader != "\\"
    }

    /// Returns `true` when the original unedited image should currently be displayed.
    pub fn is_peeking_original(&self, text_edit_focused: bool, backslash_down: bool) -> bool {
        backslash_down
            && self.can_peek_backslash(text_edit_focused)
            && !self.grid_view
            && self.active_photo().is_some_and(|p| !p.edit.is_identity())
    }

    /// Returns the pure event-retention policy governing `Tab` and `Ctrl+<key>` consumption.
    pub fn input_consumption(&self, was_in_command: bool, had_keys: bool) -> InputConsumption<'_> {
        let in_sidebar_filter = self.sidebar.open && self.sidebar.filter_active;
        let active = was_in_command || had_keys || in_sidebar_filter;
        let focus = self.focus_owner_modal();
        let in_cmd_now = focus == FocusOwner::CommandLine;
        let consume_tab = was_in_command
            || in_cmd_now
            || in_sidebar_filter
            || (self.mode == Mode::Normal && self.sidebar.open && focus != FocusOwner::Help);
        let consume_ctrl = !was_in_command && !in_cmd_now && focus != FocusOwner::Help;
        InputConsumption {
            active,
            was_in_command,
            in_sidebar_filter,
            consume_tab,
            consume_ctrl,
            mode: self.mode,
            key_router: &self.key_router,
        }
    }

    fn ingest_modal_open(&self) -> bool {
        self.ingest
            .as_ref()
            .is_some_and(|s| s.pending_discard.is_some() || s.plan_modal_open)
    }

    fn focus_owner(&self, ctx: SessionCtx) -> FocusOwner {
        if self.help_open {
            FocusOwner::Help
        } else if self.mode == Mode::Command {
            FocusOwner::CommandLine
        } else if self.ingest_modal_open() {
            FocusOwner::IngestModal
        } else if self.mode == Mode::Crop {
            FocusOwner::Crop
        } else if self.sidebar.open && self.sidebar.filter_active {
            FocusOwner::SidebarFilter
        } else if self.sidebar.open && self.sidebar.focused {
            FocusOwner::Sidebar
        } else if !self.grid_view && ctx.zoom_toggle {
            FocusOwner::ZoomedViewport
        } else if self.grid_view {
            FocusOwner::Grid
        } else {
            FocusOwner::Viewport
        }
    }

    fn focus_owner_modal(&self) -> FocusOwner {
        if self.help_open {
            FocusOwner::Help
        } else if self.mode == Mode::Command {
            FocusOwner::CommandLine
        } else if self.ingest_modal_open() {
            FocusOwner::IngestModal
        } else if self.mode == Mode::Crop {
            FocusOwner::Crop
        } else if self.sidebar.open && self.sidebar.filter_active {
            FocusOwner::SidebarFilter
        } else if self.sidebar.open && self.sidebar.focused {
            FocusOwner::Sidebar
        } else if self.grid_view {
            FocusOwner::Grid
        } else {
            FocusOwner::Viewport
        }
    }

    /// Processes one `KeyEvent` through the stateless-mode `KeyRouter` and applies emitted actions.
    pub fn handle_key_event(&mut self, ev: KeyEvent, ctx: SessionCtx) -> SessionEffects {
        let prev_mode = self.mode;
        let prev_focus = self.focus_owner(ctx);
        if prev_mode == Mode::Normal && prev_focus == FocusOwner::SidebarFilter {
            return self.handle_sidebar_filter_key(ev, ctx.now);
        }
        if prev_mode == Mode::Normal
            && prev_focus == FocusOwner::Sidebar
            && ev.key == "r"
            && !ev.ctrl
            && !ev.alt
            && !ev.shift
            && self.key_router.pending_sequence().is_empty()
        {
            let mut effects = SessionEffects::default();
            effects.push_command(SessionCommand::ScanIngestSources);
            if !self.config.library_roots.is_empty() {
                effects.push_command(SessionCommand::StartLibraryScan);
            }
            effects.repaint = true;
            return effects;
        }
        let actions = self.key_router.handle_key(prev_mode, ev);
        if prev_mode == Mode::Command && !actions.is_empty() {
            let is_exit_only = actions.len() == 1 && matches!(actions[0], Action::ExitToNormal);
            if !is_exit_only {
                self.mode = Mode::Normal;
            }
        }
        let mut effects = SessionEffects::default();
        for action in actions {
            if prev_focus == FocusOwner::Sidebar && matches!(action, Action::EnterCrop) {
                continue;
            }
            if prev_focus == FocusOwner::IngestModal
                && !matches!(action, Action::ExitToNormal | Action::ToggleHelp)
            {
                continue;
            }
            effects.merge(self.apply_action(action, ctx));
        }
        effects
    }

    /// Applies one semantic UI `Action` and returns coalesced effects for the desktop shell.
    pub fn apply_action(&mut self, action: Action, ctx: SessionCtx) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let focus = self.focus_owner(ctx);

        match action {
            Action::MoveNext(n) => match focus {
                FocusOwner::Sidebar => {
                    self.expand_or_open_sidebar_target(false, ctx.now, &mut effects);
                }
                FocusOwner::ZoomedViewport => {
                    effects.set_viewport(ViewportEffect::PanBy([
                        -ZOOM_PAN_STEP * (n.max(1) as f32),
                        0.0,
                    ]));
                }
                _ => {
                    self.move_in_filtered(n as isize, &mut effects);
                }
            },
            Action::MovePrev(n) => match focus {
                FocusOwner::Sidebar => {
                    self.collapse_or_jump_parent_sidebar_target();
                }
                FocusOwner::ZoomedViewport => {
                    effects.set_viewport(ViewportEffect::PanBy([
                        ZOOM_PAN_STEP * (n.max(1) as f32),
                        0.0,
                    ]));
                }
                _ => {
                    self.move_in_filtered(-(n as isize), &mut effects);
                }
            },
            Action::MoveUp(n) => match focus {
                FocusOwner::Sidebar => {
                    self.move_sidebar_selection(-(n as isize));
                }
                FocusOwner::ZoomedViewport => {
                    effects.set_viewport(ViewportEffect::PanBy([
                        0.0,
                        ZOOM_PAN_STEP * (n.max(1) as f32),
                    ]));
                }
                FocusOwner::Grid => {
                    let step = n.saturating_mul(self.last_grid_cols.max(1));
                    self.move_in_filtered(-(step as isize), &mut effects);
                }
                _ => {
                    let step = if self.grid_view {
                        n.saturating_mul(self.last_grid_cols.max(1))
                    } else {
                        n
                    };
                    self.move_in_filtered(-(step as isize), &mut effects);
                }
            },
            Action::MoveDown(n) => match focus {
                FocusOwner::Sidebar => {
                    self.move_sidebar_selection(n as isize);
                }
                FocusOwner::ZoomedViewport => {
                    effects.set_viewport(ViewportEffect::PanBy([
                        0.0,
                        -ZOOM_PAN_STEP * (n.max(1) as f32),
                    ]));
                }
                FocusOwner::Grid => {
                    let step = n.saturating_mul(self.last_grid_cols.max(1));
                    self.move_in_filtered(step as isize, &mut effects);
                }
                _ => {
                    let step = if self.grid_view {
                        n.saturating_mul(self.last_grid_cols.max(1))
                    } else {
                        n
                    };
                    self.move_in_filtered(step as isize, &mut effects);
                }
            },
            Action::JumpFirst => {
                if focus == FocusOwner::Sidebar {
                    self.jump_sidebar_selection(true);
                } else {
                    self.jump_filtered(true, &mut effects);
                }
            }
            Action::JumpLast => {
                if focus == FocusOwner::Sidebar {
                    self.jump_sidebar_selection(false);
                } else {
                    self.jump_filtered(false, &mut effects);
                }
            }
            Action::PageDown => {
                let sidebar_page = (self.sidebar.last_visible_rows / 2).max(1) as isize;
                match focus {
                    FocusOwner::Sidebar => self.move_sidebar_selection(sidebar_page),
                    FocusOwner::ZoomedViewport => {}
                    _ => {
                        let step = if self.grid_view {
                            self.last_grid_cols.max(1) * 3
                        } else {
                            10
                        } as isize;
                        self.move_in_filtered(step, &mut effects);
                    }
                }
            }
            Action::PageUp => {
                let sidebar_page = (self.sidebar.last_visible_rows / 2).max(1) as isize;
                match focus {
                    FocusOwner::Sidebar => self.move_sidebar_selection(-sidebar_page),
                    FocusOwner::ZoomedViewport => {}
                    _ => {
                        let step = if self.grid_view {
                            self.last_grid_cols.max(1) * 3
                        } else {
                            10
                        } as isize;
                        self.move_in_filtered(-step, &mut effects);
                    }
                }
            }
            Action::SwitchFocus => {
                if self.sidebar.open {
                    self.sidebar.focused = !self.sidebar.focused;
                    if self.sidebar.focused {
                        self.sync_sidebar_selection();
                        self.sidebar.scroll_to_selected = true;
                    } else {
                        self.clear_sidebar_filter();
                    }
                } else {
                    self.open_and_focus_sidebar(&mut effects);
                }
            }
            Action::ToggleSidebarFocus => {
                if matches!(
                    focus,
                    FocusOwner::Sidebar
                        | FocusOwner::ZoomedViewport
                        | FocusOwner::Grid
                        | FocusOwner::Viewport
                ) && self.sidebar.open
                {
                    self.sidebar.focused = !self.sidebar.focused;
                    if self.sidebar.focused {
                        self.sync_sidebar_selection();
                        self.sidebar.scroll_to_selected = true;
                    } else {
                        self.clear_sidebar_filter();
                    }
                }
            }
            Action::Confirm => match focus {
                FocusOwner::Sidebar => {
                    self.activate_selected_sidebar_target(true, ctx.now, &mut effects);
                }
                FocusOwner::Grid => {
                    self.grid_view = false;
                    effects.set_viewport(ViewportEffect::Reset);
                }
                _ => {}
            },
            Action::OpenSelectedShoot { hide_sidebar } => {
                self.activate_selected_sidebar_target(hide_sidebar, ctx.now, &mut effects);
            }
            Action::ToggleZoom => {
                if self.active_photo().is_some() && self.mode == Mode::Normal {
                    self.grid_view = false;
                    effects.set_viewport(ViewportEffect::ToggleZoom);
                }
            }
            Action::ToggleGrid => {
                if self.active_photos().is_some() {
                    self.sidebar.focused = false;
                    self.grid_view = !self.grid_view;
                    effects.set_viewport(ViewportEffect::Reset);
                    if self.grid_view {
                        self.scroll_grid_to_active = true;
                    }
                }
            }
            Action::ToggleHistogram => {
                self.histogram_open = !self.histogram_open;
            }
            Action::ToggleHistogramMode => {
                self.histogram_mode = match self.histogram_mode {
                    HistogramMode::RgbLuma => HistogramMode::LumaOnly,
                    HistogramMode::LumaOnly => HistogramMode::RgbLuma,
                };
            }
            Action::SetHistogramMode(mode) => {
                self.histogram_mode = mode;
            }
            Action::ToggleSidebar => {
                if self.sidebar.open {
                    self.sidebar.open = false;
                    self.sidebar.focused = false;
                    self.clear_sidebar_filter();
                } else {
                    self.open_and_focus_sidebar(&mut effects);
                }
            }
            Action::ShowSidebar => {
                self.open_and_focus_sidebar(&mut effects);
            }
            Action::HideSidebar => {
                self.sidebar.open = false;
                self.sidebar.focused = false;
                self.clear_sidebar_filter();
            }
            Action::JumpShoot(initial_query) => {
                self.sidebar.open = true;
                self.sidebar.focused = true;
                if self.drives.is_empty() && !self.config.library_roots.is_empty() {
                    effects.push_command(SessionCommand::StartLibraryScan);
                }
                self.sidebar.filter_active = true;
                self.sidebar.filter_query = initial_query.unwrap_or_default();
                self.sidebar.filter_selected_idx = 0;
                self.sidebar.scroll_to_selected = true;
                effects.repaint = true;
            }
            Action::EnterCrop => {
                self.help_open = false;
                if let Some(msg) = self.offline_readonly_status("edit") {
                    self.mode = Mode::Normal;
                    self.key_router.clear_pending_input();
                    self.straighten_dragging = false;
                    self.set_status(msg, ctx.now);
                } else {
                    match self.active_photo().map(|p| p.jpeg_path.is_some()) {
                        Some(true) => {
                            self.sidebar.focused = false;
                            self.grid_view = false;
                            effects.set_viewport(ViewportEffect::Reset);
                            self.mode = Mode::Crop;
                            self.key_router.clear_pending_input();
                        }
                        Some(false) => {
                            self.mode = Mode::Normal;
                            self.key_router.clear_pending_input();
                            self.straighten_dragging = false;
                            self.set_status("RAW-only photo: cropping disabled (no JPEG)", ctx.now);
                        }
                        None => {
                            self.mode = Mode::Normal;
                            self.key_router.clear_pending_input();
                            self.straighten_dragging = false;
                            self.set_status("No photo selected to crop", ctx.now);
                        }
                    }
                }
            }
            Action::ExitToNormal => match focus {
                FocusOwner::Help => {
                    self.help_open = false;
                }
                FocusOwner::CommandLine => {
                    self.mode = Mode::Normal;
                    self.key_router.clear_pending_input();
                }
                FocusOwner::IngestModal => {
                    if let Some(ing) = &mut self.ingest {
                        if ing.pending_discard.is_some() {
                            ing.pending_discard = None;
                        } else if ing.plan_modal_open {
                            ing.plan_modal_open = false;
                        }
                    }
                }
                FocusOwner::Crop => {
                    if self.sidebar.focused {
                        self.sidebar.focused = false;
                    } else if ctx.is_zoomed {
                        effects.set_viewport(ViewportEffect::Reset);
                    } else {
                        self.exit_crop_mode();
                    }
                }
                FocusOwner::SidebarFilter => {
                    self.clear_sidebar_filter();
                }
                FocusOwner::Sidebar => {
                    self.sidebar.focused = false;
                }
                FocusOwner::ZoomedViewport => {
                    effects.set_viewport(ViewportEffect::Reset);
                }
                FocusOwner::Grid | FocusOwner::Viewport => {
                    if self.sidebar.focused {
                        self.sidebar.focused = false;
                    } else if ctx.is_zoomed {
                        effects.set_viewport(ViewportEffect::Reset);
                    } else if let Some(ing) = &mut self.ingest
                        && ing.selection_anchor.is_some()
                    {
                        ing.selection_anchor = None;
                        ing.selection_base.clear();
                    } else if !self.job_summaries.is_empty() {
                        self.dismiss_all_job_summaries();
                        effects.repaint = true;
                    } else if let Some(ing) = &mut self.ingest
                        && !ing.selected_keys.is_empty()
                    {
                        ing.clear_selection();
                    }
                }
            },
            Action::EnterCommand => {
                self.help_open = false;
                self.straighten_dragging = false;
                self.mode = Mode::Command;
                self.key_router.clear_pending_input();
            }
            Action::ToggleHelp => {
                self.help_open = !self.help_open;
            }
            Action::SetFilter(filter) => {
                self.apply_filter(filter, &mut effects);
            }
            Action::CycleFilter => {
                let next = match self.filter {
                    Filter::All => Filter::Unhandled,
                    Filter::Unhandled => Filter::Kept,
                    Filter::Kept => Filter::Rejected,
                    Filter::Rejected => Filter::Trash,
                    Filter::Trash => Filter::All,
                };
                self.apply_filter(next, &mut effects);
            }
            Action::Execute => {
                self.request_execute(ctx.now, &mut effects);
            }
            Action::Reload => {
                self.request_reload(ctx.now, &mut effects);
            }
            Action::OpenPath(path) => {
                self.request_open_target(path, false, ctx.now, &mut effects);
            }
            Action::OpenIngest(path) => {
                self.request_open_ingest(path, ctx.now, &mut effects);
            }
            Action::CacheDrive(query) => {
                self.request_cache_drive(query.as_deref(), ctx.now, &mut effects);
            }
            Action::CachePrune(mode) => {
                effects.push_command(SessionCommand::PruneOfflineCache { mode });
                effects.repaint = true;
            }
            Action::ToggleSelect => {
                if focus != FocusOwner::Sidebar
                    && let Some(idx) = self.active_idx()
                {
                    let mut locked_notice = false;
                    let mut interacted = false;
                    if let Some(ing) = &mut self.ingest
                        && let Some(photo) = ing.photos.get(idx)
                    {
                        let key = photo.key.clone();
                        if ing.in_flight_items.contains_key(&key) {
                            locked_notice = true;
                        } else {
                            if !ing.selected_keys.insert(key.clone()) {
                                ing.selected_keys.remove(&key);
                            }
                            ing.selection_anchor = None;
                            ing.selection_base.clear();
                            ing.plan_stale = true;
                            interacted = true;
                        }
                    }
                    if interacted {
                        self.dismiss_ingest_summaries();
                    }
                    if locked_notice {
                        self.set_status(
                            "Photo is currently queued/ingesting and cannot be selected",
                            ctx.now,
                        );
                    }
                }
            }
            Action::ToggleSelectRange => {
                if focus != FocusOwner::Sidebar
                    && let Some(idx) = self.active_idx()
                {
                    let mut locked_notice = false;
                    let mut interacted = false;
                    if let Some(ing) = &mut self.ingest {
                        if ing.selection_anchor.is_some() {
                            ing.selection_anchor = None;
                            ing.selection_base.clear();
                        } else if let Some(photo) = ing.photos.get(idx) {
                            if ing.in_flight_items.contains_key(&photo.key) {
                                locked_notice = true;
                            } else {
                                ing.selection_base = ing.selected_keys.clone();
                                ing.selection_anchor = Some(idx);
                                ing.selected_keys.insert(photo.key.clone());
                                ing.plan_stale = true;
                                interacted = true;
                            }
                        }
                    }
                    if interacted {
                        self.dismiss_ingest_summaries();
                    }
                    if locked_notice {
                        self.set_status(
                            "Photo is currently queued/ingesting and cannot be selected",
                            ctx.now,
                        );
                    }
                }
            }
            Action::SelectAll => {
                self.select_all_visible_ingest();
            }
            Action::ClearSelection => {
                if let Some(ing) = &mut self.ingest {
                    ing.clear_selection();
                }
            }
            Action::SetIngestNamedShoot(opt_slug) => {
                if self.ingest.is_some() {
                    match opt_slug {
                        None => self.set_ingest_target_by_date(&mut effects),
                        Some(raw) => self.set_ingest_named_shoot_slug(raw, ctx.now, &mut effects),
                    }
                }
            }
            Action::Quit => {
                self.request_quit(ctx.now, &mut effects);
            }
            Action::Noop => {}
            Action::StatusMessage(msg) => {
                self.set_status(msg, ctx.now);
            }
            Action::SetMark(mark) => {
                self.mark_active_photo(mark, ctx.now, &mut effects);
            }
            Action::RotateCw => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, dims| {
                        apply_rotate_90_step(edit, 1, dims);
                    });
                }
            }
            Action::RotateCcw => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, dims| {
                        apply_rotate_90_step(edit, 3, dims);
                    });
                }
            }
            Action::AdjustExposure(delta) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| {
                        edit.exposure_ev = round_ev(edit.exposure_ev + delta);
                    });
                }
            }
            Action::AdjustStraighten(delta) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, dims| {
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
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| {
                        let next = (i16::from(edit.black_level_u8()) + delta).clamp(0, 254) as u8;
                        edit.set_black_level_u8(next);
                    });
                }
            }
            Action::SetBlackPoint(val) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| {
                        edit.set_black_level_u8(val);
                    });
                }
            }
            Action::AdjustWhitePoint(delta) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| {
                        let next = (i16::from(edit.white_level_u8()) + delta).clamp(1, 255) as u8;
                        edit.set_white_level_u8(next);
                    });
                }
            }
            Action::SetWhitePoint(val) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| {
                        edit.set_white_level_u8(val);
                    });
                }
            }
            Action::AutoLevels => {
                if focus != FocusOwner::Sidebar {
                    self.request_auto_levels(ctx.now, &mut effects);
                }
            }
            Action::ResetLevels => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| {
                        edit.reset_levels();
                    });
                }
            }
            Action::SetAspect(preset) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, dims| {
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
                if focus != FocusOwner::Sidebar
                    && let Some(photo) = self.active_photo()
                {
                    let next = photo.edit.aspect.next();
                    self.mutate_active_edit(ctx, |edit, dims| {
                        edit.aspect = next;
                        let rot_a = rotated_aspect(dims, edit.rotate_90);
                        edit.crop = apply_aspect_preset(
                            edit.crop,
                            next,
                            edit.aspect_portrait,
                            rot_a,
                            edit.straighten_deg,
                        );
                    });
                }
            }
            Action::FlipAspect => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, dims| {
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
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| edit.reset_crop());
                }
            }
            Action::ResetEdits => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, |edit, _| edit.reset());
                }
            }
        }

        effects
    }

    /// Applies a panel, overlay, toast, or layout metric event and returns coalesced effects.
    pub fn apply_widget(&mut self, event: WidgetEvent, now: Instant) -> SessionEffects {
        let mut effects = SessionEffects::default();
        let ctx = SessionCtx::at(now);

        match event {
            WidgetEvent::SetSidebarVisibleRows(rows) => {
                self.sidebar.last_visible_rows = rows;
            }
            WidgetEvent::SetGridCols(cols) => {
                self.last_grid_cols = cols.max(1);
            }
            WidgetEvent::DismissConfigError => {
                self.config_error = None;
            }
            WidgetEvent::DismissExecuteToast => {
                self.clear_execute_feedback();
                self.job_summaries
                    .retain(|c| !matches!(c.payload, JobSummaryPayload::Execute { .. }));
            }
            WidgetEvent::CancelBackgroundJob(id) => {
                effects.push_command(SessionCommand::CancelBackgroundJob(id));
                effects.repaint = true;
            }
            WidgetEvent::DismissJobSummary(id) => {
                self.job_summaries.retain(|c| c.id != id);
                if !self
                    .job_summaries
                    .iter()
                    .any(|c| matches!(c.payload, JobSummaryPayload::Execute { .. }))
                {
                    self.clear_execute_feedback();
                }
                if !self
                    .job_summaries
                    .iter()
                    .any(|c| matches!(c.payload, JobSummaryPayload::Ingest { .. }))
                    && let Some(ing) = &mut self.ingest
                {
                    ing.last_summary = None;
                    ing.last_error = None;
                }
                effects.repaint = true;
            }
            WidgetEvent::DismissAllJobSummaries => {
                self.dismiss_all_job_summaries();
                effects.repaint = true;
            }
            WidgetEvent::IngestContinueBrowsing(id) => {
                self.job_summaries.retain(|c| c.id != id);
                if !self
                    .job_summaries
                    .iter()
                    .any(|c| matches!(c.payload, JobSummaryPayload::Ingest { .. }))
                    && let Some(ing) = &mut self.ingest
                {
                    ing.last_summary = None;
                    ing.last_error = None;
                }
                self.sidebar.focused = false;
                self.ensure_active_in_filter();
                effects.repaint = true;
            }
            WidgetEvent::CloseHelp => {
                self.help_open = false;
            }
            WidgetEvent::ToggleSidebar => {
                return self.apply_action(Action::ToggleSidebar, ctx);
            }
            WidgetEvent::ToggleHistogram => {
                return self.apply_action(Action::ToggleHistogram, ctx);
            }
            WidgetEvent::ToggleGrid => {
                return self.apply_action(Action::ToggleGrid, ctx);
            }
            WidgetEvent::EnterCropFromStatusBar => {
                self.sidebar.focused = false;
                return self.apply_action(Action::EnterCrop, ctx);
            }
            WidgetEvent::CycleFilter => {
                return self.apply_action(Action::CycleFilter, ctx);
            }
            WidgetEvent::RequestExecute => {
                return self.apply_action(Action::Execute, ctx);
            }
            WidgetEvent::ToggleHelp => {
                return self.apply_action(Action::ToggleHelp, ctx);
            }
            WidgetEvent::SidebarOpenShoot(path) => {
                self.expand_ancestors_of_shoot(&path);
                self.sidebar.selected_target = Some(SidebarTarget::Shoot(path.clone()));
                self.open_sidebar_shoot(path, false, now, &mut effects);
            }
            WidgetEvent::SidebarOpenIngestSource(path) => {
                self.sidebar.selected_target = Some(SidebarTarget::IngestSource(path.clone()));
                self.request_open_ingest(Some(path), now, &mut effects);
            }
            WidgetEvent::SidebarToggleNode(target) => {
                self.sidebar.selected_target = Some(target.clone());
                self.toggle_sidebar_node(&target);
                effects.repaint = true;
            }
            WidgetEvent::SidebarStartFilter => {
                self.sidebar.open = true;
                self.sidebar.focused = true;
                self.sidebar.filter_active = true;
                self.sidebar.filter_selected_idx = 0;
                self.sidebar.scroll_to_selected = true;
                effects.repaint = true;
            }
            WidgetEvent::SidebarClearFilter => {
                self.clear_sidebar_filter();
                effects.repaint = true;
            }
            WidgetEvent::SidebarJumpToShoot(path) => {
                self.clear_sidebar_filter();
                self.expand_ancestors_of_shoot(&path);
                self.sidebar.selected_target = Some(SidebarTarget::Shoot(path.clone()));
                self.open_sidebar_shoot(path, true, now, &mut effects);
            }
            WidgetEvent::SidebarCacheDrive(path) => {
                self.request_cache_drive_by_path(&path, now, &mut effects);
            }
            WidgetEvent::SidebarRefreshLibrary => {
                effects.push_command(SessionCommand::ScanIngestSources);
                self.request_reload(now, &mut effects);
            }
            WidgetEvent::SidebarCollapse => {
                self.sidebar.open = false;
                self.sidebar.focused = false;
                self.clear_sidebar_filter();
            }
            WidgetEvent::UnfocusSidebar => {
                self.sidebar.focused = false;
                self.clear_sidebar_filter();
            }
            WidgetEvent::GridClickPhoto(idx) => {
                self.sidebar.focused = false;
                if let Some(ing) = &mut self.ingest {
                    ing.active_idx = Some(idx);
                    self.update_ingest_range_selection();
                    self.exit_crop_if_uneditable();
                    effects.cache.decode_window = true;
                } else {
                    self.active_idx = Some(idx);
                    self.exit_crop_if_uneditable();
                    if !self.is_offline_read_only() {
                        effects.cache.active_exif = true;
                    }
                    effects.cache.decode_window = true;
                }
            }
            WidgetEvent::GridOpenSingle => {
                self.grid_view = false;
                effects.set_viewport(ViewportEffect::Reset);
            }
            WidgetEvent::SetStraightenDragging(dragging) => {
                self.straighten_dragging = dragging;
            }
            WidgetEvent::CloseCropToolbar => {
                self.exit_crop_mode();
            }
            WidgetEvent::ToggleHistogramMode => {
                return self.apply_action(Action::ToggleHistogramMode, ctx);
            }
            WidgetEvent::RequestAutoLevels => {
                self.request_auto_levels(now, &mut effects);
            }
            WidgetEvent::CloseHistogram => {
                self.histogram_open = false;
            }
            WidgetEvent::SetEdit(edit) => {
                self.set_active_edit_direct(edit, now);
            }
            WidgetEvent::IngestSelectRoot(idx) => {
                if let Some(ing) = &mut self.ingest
                    && idx < ing.online_roots.len()
                {
                    ing.selected_root_idx = Some(idx);
                    let root = &ing.online_roots[idx];
                    if ing.scan.is_some() {
                        effects.push_command(SessionCommand::ReplanIngest {
                            target_root_name: root.name.clone(),
                            target_root_path: root.path.clone(),
                        });
                    }
                }
            }
            WidgetEvent::IngestOpenPlanModal => {
                self.open_ingest_plan_modal(now, &mut effects);
            }
            WidgetEvent::IngestConfirmExecute => {
                let mut enqueued = false;
                let mut queued_count = 0usize;
                let mut selected_root: Option<(String, PathBuf)> = None;
                if let Some(ing) = &mut self.ingest
                    && ing.plan.as_ref().is_some_and(IngestPlan::is_executable)
                    && let Some(source_path) = ing.source_path.clone()
                {
                    let plan = ing.plan.take().unwrap();
                    let source_label = ing.source_label.clone();
                    let mut item_keys: Vec<String> = Vec::new();
                    for shoot in &plan.shoots {
                        for item in &shoot.items {
                            if !item_keys.contains(&item.item_id) {
                                item_keys.push(item.item_id.clone());
                            }
                        }
                    }
                    for key in &item_keys {
                        ing.in_flight_items
                            .insert(key.clone(), IngestItemQueueState::Queued);
                    }
                    queued_count = item_keys.len();
                    ing.plan_modal_open = false;
                    ing.executing = true;
                    ing.last_summary = None;
                    ing.last_error = None;
                    ing.progress = Some(IngestProgress {
                        stage: "Queued…".to_string(),
                        completed: 0,
                        total: plan.total_files_to_copy,
                    });
                    ing.clear_selection();
                    ing.target_mode = IngestTargetMode::ByDate;
                    ing.slug_input.clear();
                    ing.slug_error = None;
                    ing.refresh_dirty_flag();
                    selected_root = ing
                        .selected_root()
                        .map(|r| (r.name.clone(), r.path.clone()));
                    effects.push_command(SessionCommand::EnqueueIngest {
                        source_path,
                        source_label,
                        plan: Box::new(plan),
                        item_keys,
                    });
                    enqueued = true;
                }
                if enqueued {
                    self.dismiss_ingest_summaries();
                    self.ensure_active_in_filter();
                    effects.set_viewport(ViewportEffect::Reset);
                    self.scroll_grid_to_active = true;
                    effects.cache.decode_window = true;
                    effects.repaint = true;
                    self.set_status(format!("Queued ingest ({queued_count} item(s))"), now);
                    if let Some((target_root_name, target_root_path)) = selected_root {
                        effects.push_command(SessionCommand::ReplanIngest {
                            target_root_name,
                            target_root_path,
                        });
                    }
                }
            }
            WidgetEvent::IngestCancelPlanModal => {
                if let Some(ing) = &mut self.ingest {
                    ing.plan_modal_open = false;
                }
            }
            WidgetEvent::IngestClose => {
                if self.ingest_has_unexecuted_changes() {
                    self.prompt_ingest_discard(PendingIngestDiscard::CloseIngest);
                } else {
                    self.ingest = None;
                    self.exit_crop_mode();
                    self.grid_view = false;
                    effects.cache.clear_grid_textures = true;
                    effects.cache.decode_window = true;
                    effects.repaint = true;
                }
            }
            WidgetEvent::IngestOpenResultShoot(path) => {
                self.request_open_target(path, false, now, &mut effects);
            }
            WidgetEvent::IngestConfirmDiscard => {
                if let Some(pending) = self.ingest.as_mut().and_then(|ing| {
                    ing.unexecuted_dirty = false;
                    ing.pending_discard.take()
                }) {
                    match pending {
                        PendingIngestDiscard::CloseIngest => {
                            self.ingest = None;
                            self.exit_crop_mode();
                            self.grid_view = false;
                            effects.cache.clear_grid_textures = true;
                            effects.cache.decode_window = true;
                            effects.repaint = true;
                        }
                        PendingIngestDiscard::QuitApp => {
                            effects.push_command(SessionCommand::FlushManifest);
                            effects.push_command(SessionCommand::CloseWindow);
                        }
                        PendingIngestDiscard::OpenShoot { path, hide_sidebar } => {
                            self.open_sidebar_shoot(path, hide_sidebar, now, &mut effects);
                        }
                        PendingIngestDiscard::OpenNewIngest { path } => {
                            self.request_open_ingest(path, now, &mut effects);
                        }
                    }
                }
            }
            WidgetEvent::IngestCancelDiscard => {
                if let Some(ing) = &mut self.ingest {
                    ing.pending_discard = None;
                }
            }
            WidgetEvent::IngestRequestQuit => {
                self.request_quit(now, &mut effects);
            }
            WidgetEvent::IngestToggleShowHandled => {
                if let Some(ing) = &mut self.ingest {
                    ing.show_handled = !ing.show_handled;
                }
                self.ensure_active_in_filter();
                effects.set_viewport(ViewportEffect::Reset);
                self.scroll_grid_to_active = true;
                effects.cache.decode_window = true;
                effects.repaint = true;
            }
            WidgetEvent::IngestSetTargetByDate => {
                self.set_ingest_target_by_date(&mut effects);
            }
            WidgetEvent::IngestSetNamedShootSlug(raw) => {
                self.set_ingest_named_shoot_slug(raw, now, &mut effects);
            }
            WidgetEvent::IngestClearSelection => {
                if let Some(ing) = &mut self.ingest {
                    ing.clear_selection();
                }
            }
            WidgetEvent::IngestSelectAllVisible => {
                self.select_all_visible_ingest();
            }
        }

        effects
    }

    /// Applies the result of an asynchronous/host-computed Auto Levels analysis (`None` when the
    /// active photo has not finished decoding yet).
    pub fn apply_auto_levels(&mut self, levels: Option<(u8, u8)>, now: Instant) -> SessionEffects {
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

    fn offline_readonly_status(&self, action_verb: &str) -> Option<String> {
        let banner = self.offline_drive_banner.as_ref()?;
        Some(format!(
            "Offline shoot ('{}') is read-only — connect {} to {action_verb}",
            banner.drive_name,
            banner.root_path.display()
        ))
    }

    fn request_auto_levels(&mut self, now: Instant, effects: &mut SessionEffects) {
        if let Some(msg) = self.offline_readonly_status("edit") {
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

    fn mark_active_photo(&mut self, mark: Mark, now: Instant, effects: &mut SessionEffects) {
        if let Some(msg) = self.offline_readonly_status("cull") {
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
            && pos + 1 < filtered_after.len()
        {
            self.set_active_idx_raw(Some(filtered_after[pos + 1]));
            effects.set_viewport(ViewportEffect::Reset);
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

    fn mutate_active_edit(
        &mut self,
        ctx: SessionCtx,
        mut f: impl FnMut(&mut EditParams, (u32, u32)),
    ) {
        if let Some(msg) = self.offline_readonly_status("edit") {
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

    fn set_active_edit_direct(&mut self, next: EditParams, now: Instant) {
        if let Some(msg) = self.offline_readonly_status("edit") {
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

    fn set_active_idx_raw(&mut self, idx: Option<usize>) {
        if let Some(ing) = &mut self.ingest {
            ing.active_idx = idx;
        } else {
            self.active_idx = idx;
        }
    }

    fn open_and_focus_sidebar(&mut self, effects: &mut SessionEffects) {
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

    fn apply_filter(&mut self, filter: Filter, effects: &mut SessionEffects) {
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

    fn move_in_filtered(&mut self, delta: isize, effects: &mut SessionEffects) {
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

    fn jump_filtered(&mut self, first: bool, effects: &mut SessionEffects) {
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

    fn clear_sidebar_filter(&mut self) {
        self.sidebar.filter_active = false;
        self.sidebar.filter_query.clear();
        self.sidebar.filter_selected_idx = 0;
    }

    fn init_sidebar_tree_defaults(&mut self) {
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

    fn expand_ancestors_of_shoot(&mut self, abs_path: &Path) {
        for ancestor in shoot_ancestor_targets(&self.drives, abs_path) {
            self.sidebar.expanded_nodes.insert(ancestor);
        }
    }

    fn toggle_sidebar_node(&mut self, target: &SidebarTarget) {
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

    fn handle_sidebar_filter_key(&mut self, ev: KeyEvent, now: Instant) -> SessionEffects {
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

    fn navigable_sidebar_targets(&self) -> Vec<SidebarTarget> {
        let mut targets: Vec<SidebarTarget> = self
            .detected_sources
            .iter()
            .map(|s| SidebarTarget::IngestSource(s.root_path.clone()))
            .collect();
        targets.extend(self.sidebar_tree_rows().into_iter().map(|row| row.target));
        targets
    }

    fn activate_selected_sidebar_target(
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

    fn expand_or_open_sidebar_target(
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

    fn collapse_or_jump_parent_sidebar_target(&mut self) {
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

    fn move_sidebar_selection(&mut self, delta: isize) {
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

    fn jump_sidebar_selection(&mut self, first: bool) {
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

    /// Advances all deterministic timers (`AUTO_SAVE_DEBOUNCE`, `EXECUTE_TOAST_TTL`,
    /// `STATUS_MSG_TTL`) using caller-supplied `now` and returns coalesced flush/repaint effects.
    pub fn tick(&mut self, now: Instant) -> SessionEffects {
        let mut effects = SessionEffects::default();

        if let Some(t) = self.last_edit_at {
            if self.shoot.as_ref().is_none_or(|s| !s.manifest_dirty) {
                self.last_edit_at = None;
            } else {
                let elapsed = now.saturating_duration_since(t);
                if elapsed >= AUTO_SAVE_DEBOUNCE {
                    self.last_edit_at = None;
                    effects.push_command(SessionCommand::FlushManifest);
                } else {
                    effects.merge(SessionEffects {
                        repaint_after: Some(
                            AUTO_SAVE_DEBOUNCE - elapsed + Duration::from_millis(5),
                        ),
                        ..Default::default()
                    });
                }
            }
        }

        if let Some(finished_at) = self.execute.last_finished_at {
            let elapsed = now.saturating_duration_since(finished_at);
            if elapsed >= EXECUTE_TOAST_TTL {
                self.execute.last_summary = None;
                self.execute.last_finished_at = None;
                effects.repaint = true;
            } else {
                effects.merge(SessionEffects {
                    repaint_after: Some(EXECUTE_TOAST_TTL - elapsed + Duration::from_millis(16)),
                    ..Default::default()
                });
            }
        }

        let prev_summary_len = self.job_summaries.len();
        self.job_summaries.retain(|card| {
            card.auto_fade_at
                .is_none_or(|at| now.saturating_duration_since(at) < CACHE_SUMMARY_TTL)
        });
        if self.job_summaries.len() != prev_summary_len {
            effects.repaint = true;
        }
        for card in &self.job_summaries {
            if let Some(at) = card.auto_fade_at {
                let elapsed = now.saturating_duration_since(at);
                if elapsed < CACHE_SUMMARY_TTL {
                    effects.merge(SessionEffects {
                        repaint_after: Some(
                            CACHE_SUMMARY_TTL - elapsed + Duration::from_millis(16),
                        ),
                        ..Default::default()
                    });
                }
            }
        }

        if let Some((_, at)) = &self.status_message {
            let elapsed = now.saturating_duration_since(*at);
            if elapsed >= STATUS_MSG_TTL {
                self.status_message = None;
                effects.repaint = true;
            } else {
                effects.merge(SessionEffects {
                    repaint_after: Some(STATUS_MSG_TTL - elapsed + Duration::from_millis(16)),
                    ..Default::default()
                });
            }
        }

        effects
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
                    let prev_key = self.active_photo().map(|p| p.key.clone());
                    let next_active = prev_key
                        .as_deref()
                        .and_then(|k| updated_shoot.photos.iter().position(|p| p.key == k))
                        .or_else(|| (!updated_shoot.photos.is_empty()).then_some(0));
                    self.shoot = Some(updated_shoot);
                    self.active_idx = next_active;
                    self.ensure_active_in_filter();
                    if self.active_idx.is_none() {
                        self.exit_crop_mode();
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

    fn resolve_drive_for_cache(&self, query: Option<&str>) -> Result<usize, String> {
        if self.drives.is_empty() {
            return Err("No Library Roots configured to cache".to_string());
        }
        if let Some(q) = query {
            let trimmed = q.trim();
            if let Some(idx) = self.drives.iter().position(|d| {
                d.name.eq_ignore_ascii_case(trimmed) || d.root_path.to_string_lossy() == trimmed
            }) {
                return Ok(idx);
            }
            let names: Vec<&str> = self
                .drives
                .iter()
                .filter(|d| d.status == DriveStatus::Online)
                .map(|d| d.name.as_str())
                .collect();
            return if names.is_empty() {
                Err(format!(
                    "Library Root '{trimmed}' not found (no online drives)"
                ))
            } else {
                Err(format!(
                    "Library Root '{trimmed}' not found (online: {})",
                    names.join(", ")
                ))
            };
        }

        // Contextual resolution: selected sidebar node -> active online shoot -> sole online drive.
        if let Some(sel) = &self.sidebar.selected_target {
            let idx = match sel {
                SidebarTarget::LibraryRoot(root)
                | SidebarTarget::Directory {
                    root_path: root, ..
                } => self.drives.iter().position(|d| &d.root_path == root),
                SidebarTarget::Shoot(abs) => self
                    .drives
                    .iter()
                    .position(|d| abs.starts_with(&d.root_path)),
                SidebarTarget::IngestSource(_) => None,
            };
            if let Some(i) = idx {
                return Ok(i);
            }
        }
        if !self.is_offline_read_only()
            && let Some(shoot) = &self.shoot
            && let Some(i) = self
                .drives
                .iter()
                .position(|d| shoot.root.starts_with(&d.root_path))
        {
            return Ok(i);
        }
        let online: Vec<usize> = self
            .drives
            .iter()
            .enumerate()
            .filter_map(|(i, d)| (d.status == DriveStatus::Online).then_some(i))
            .collect();
        if online.len() == 1 {
            return Ok(online[0]);
        }
        if online.is_empty() {
            Err("No online Library Roots configured to cache".to_string())
        } else {
            let names: Vec<&str> = online
                .iter()
                .map(|&i| self.drives[i].name.as_str())
                .collect();
            Err(format!(
                "Specify a drive: :cache-drive <{}>",
                names.join("|")
            ))
        }
    }

    fn request_cache_drive(
        &mut self,
        query: Option<&str>,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        if self.drive_cache_in_flight.is_some() {
            self.set_status("Drive caching already in progress", now);
            return;
        }
        let idx = match self.resolve_drive_for_cache(query) {
            Ok(i) => i,
            Err(msg) => {
                self.set_status(msg, now);
                return;
            }
        };
        let drive = &self.drives[idx];
        if drive.status == DriveStatus::Offline {
            self.set_status(
                format!(
                    "Library Root '{}' is offline — connect {} to cache",
                    drive.name,
                    drive.root_path.display()
                ),
                now,
            );
            return;
        }
        let drive_name = drive.name.clone();
        let root_path = drive.root_path.clone();
        self.drive_cache_in_flight = Some(root_path.clone());
        self.set_status(format!("Caching offline previews for '{drive_name}'…"), now);
        effects.push_command(SessionCommand::StartDriveCache {
            drive_name,
            root_path,
        });
        effects.repaint = true;
    }

    fn request_cache_drive_by_path(
        &mut self,
        root_path: &Path,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        let key = root_path.to_string_lossy().into_owned();
        self.request_cache_drive(Some(&key), now, effects);
    }

    pub fn update_drive_cache_progress(
        &mut self,
        progress: DriveCacheProgress,
        now: Instant,
    ) -> SessionEffects {
        let msg = if progress.current_shoot.is_empty() {
            format!(
                "Caching '{}' ({}/{})…",
                progress.drive_name, progress.shoots_completed, progress.shoots_total
            )
        } else {
            format!(
                "Caching '{}' ({}/{}): {}",
                progress.drive_name,
                progress.shoots_completed + 1,
                progress.shoots_total,
                progress.current_shoot
            )
        };
        self.set_status(msg, now);
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    pub fn adopt_drive_cache_completion(
        &mut self,
        result: Result<DriveCacheSummary, String>,
        now: Instant,
    ) -> SessionEffects {
        self.drive_cache_in_flight = None;
        let mut effects = SessionEffects {
            repaint: true,
            ..Default::default()
        };
        let (label, auto_fade_at) = match &result {
            Ok(s) => {
                let msg = if s.failed > 0 {
                    format!(
                        "Cached '{}' ({} shoot(s): {} new, {} reused, {} failed)",
                        s.drive_name, s.shoots_indexed, s.generated, s.reused, s.failed
                    )
                } else {
                    format!(
                        "Cached '{}' ({} shoot(s): {} new, {} reused)",
                        s.drive_name, s.shoots_indexed, s.generated, s.reused
                    )
                };
                self.set_status(msg, now);
                (
                    format!("Cache {}", s.drive_name),
                    (s.failed == 0).then_some(now),
                )
            }
            Err(err) => {
                self.set_status(format!("Drive cache failed: {err}"), now);
                ("Drive cache".to_string(), None)
            }
        };
        if auto_fade_at.is_some() {
            effects.merge(SessionEffects {
                repaint_after: Some(CACHE_SUMMARY_TTL + Duration::from_millis(16)),
                ..Default::default()
            });
        }
        self.push_job_summary(
            JobSummaryPayload::DriveCache { label, result },
            auto_fade_at,
        );
        effects
    }

    /// Adopts completion of a post-ingest **Offline Cache** preview job. Clean completions
    /// auto-fade after [`CACHE_SUMMARY_TTL`]; failures stay visible until dismissed.
    pub fn adopt_shoot_cache_completion(
        &mut self,
        label: String,
        summary: ShootCacheSummary,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects {
            repaint: true,
            ..Default::default()
        };
        if summary.cancelled {
            self.set_status(format!("Cancelled {label}"), now);
            return effects;
        }
        let auto_fade_at = (summary.failed == 0).then_some(now);
        if auto_fade_at.is_some() {
            effects.merge(SessionEffects {
                repaint_after: Some(CACHE_SUMMARY_TTL + Duration::from_millis(16)),
                ..Default::default()
            });
        }
        self.push_job_summary(
            JobSummaryPayload::OfflineCacheShoots { label, summary },
            auto_fade_at,
        );
        effects
    }

    pub fn adopt_cache_prune_result(
        &mut self,
        mode: CachePruneMode,
        summary: PruneSummary,
        now: Instant,
    ) -> SessionEffects {
        let label = match mode {
            CachePruneMode::Stale => "Pruned stale cache",
            CachePruneMode::All => "Cleared offline cache",
        };
        self.set_status(
            format!(
                "{label}: {} shoot(s), {} preview(s) ({} reclaimed)",
                summary.shoots_removed,
                summary.previews_removed,
                format_bytes_human(summary.bytes_reclaimed)
            ),
            now,
        );
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    /// Returns `(photo_key, display_path)` once per photo key if the active photo needs lazy EXIF
    /// hydration.
    pub fn take_active_exif_request(&mut self) -> Option<(String, PathBuf)> {
        let idx = self.active_idx?;
        let photo = self.shoot.as_ref()?.photos.get(idx)?;
        if (!photo.exif.is_empty() && photo.capture_time.is_some())
            || !self.lazy_exif_checked.insert(photo.key.clone())
        {
            return None;
        }
        let path = photo.display_path()?.to_path_buf();
        Some((photo.key.clone(), path))
    }

    /// Applies lazily read EXIF header fields to the matching photo in the active `Shoot`.
    pub fn apply_active_exif(&mut self, key: &str, header: ExifHeader) {
        let Some(shoot) = &mut self.shoot else {
            return;
        };
        let Some(photo) = shoot.photos.iter_mut().find(|p| p.key == key) else {
            return;
        };
        if photo.capture_time.is_none() && header.capture_time.is_some() {
            photo.capture_time = header.capture_time;
        }
        if photo.exif.is_empty() && !header.summary.is_empty() {
            photo.exif = header.summary;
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

    pub fn mark_execute_started(&mut self) {
        self.execute.in_flight = true;
        self.execute.progress = Some(ExecuteProgress {
            stage: "starting".to_string(),
            completed: 0,
            total: 0,
        });
        self.clear_execute_feedback();
    }

    /// Records a newly enqueued **Shoot** `:execute` job returned by `BackgroundJobs::enqueue`.
    pub fn record_execute_job_enqueued(&mut self, job_id: JobId, shoot_root: PathBuf) {
        self.pending_execute_jobs.insert(job_id, shoot_root);
        self.execute.in_flight = true;
        if self.execute.progress.is_none() {
            self.execute.progress = Some(ExecuteProgress {
                stage: "queued".to_string(),
                completed: 0,
                total: 0,
            });
        }
        self.clear_execute_feedback();
    }

    /// Clears a cancelled queued **Shoot** `:execute` job.
    pub fn adopt_execute_job_cancelled(
        &mut self,
        job_id: JobId,
        reason: &str,
        now: Instant,
    ) -> SessionEffects {
        self.pending_execute_jobs.remove(&job_id);
        self.execute.in_flight = !self.pending_execute_jobs.is_empty();
        if !self.execute.in_flight {
            self.execute.progress = None;
        }
        self.set_status(format!("Execute cancelled: {reason}"), now);
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    pub fn update_execute_progress(&mut self, progress: ExecuteProgress) -> SessionEffects {
        self.execute.progress = Some(progress);
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    /// Adopts completion of a background `:execute` job. If the user navigated away from that
    /// **Shoot**, their active view is left undisturbed and the sidebar refreshes.
    pub fn adopt_execute_job_completion(
        &mut self,
        job_id: Option<JobId>,
        outcome: ExecuteCompletion,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects {
            repaint: true,
            ..Default::default()
        };
        if let Some(id) = job_id {
            self.pending_execute_jobs.remove(&id);
        }
        self.execute.in_flight = !self.pending_execute_jobs.is_empty();
        if !self.execute.in_flight {
            self.execute.progress = None;
        }

        match outcome {
            ExecuteCompletion::Succeeded { shoot, summary } => {
                let label = shoot
                    .root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "Execute".to_string(), |n| format!("Execute {n}"));
                let is_open = self
                    .shoot
                    .as_ref()
                    .is_some_and(|cur| cur.root == shoot.root);
                if is_open {
                    self.apply_executed_shoot(shoot, &mut effects);
                } else if !self.config.library_roots.is_empty() {
                    effects.push_command(SessionCommand::StartLibraryScan);
                }
                let is_clean = summary.conflicts.is_empty() && summary.errors.is_empty();
                self.execute.last_finished_at = if is_clean {
                    effects.merge(SessionEffects {
                        repaint_after: Some(EXECUTE_TOAST_TTL + Duration::from_millis(16)),
                        ..Default::default()
                    });
                    Some(now)
                } else {
                    None
                };
                self.push_job_summary(
                    JobSummaryPayload::Execute {
                        label,
                        result: Ok(summary.clone()),
                    },
                    None,
                );
                self.execute.last_summary = Some(summary);
                self.execute.last_error = None;
            }
            ExecuteCompletion::Failed {
                shoot,
                error,
                root_accessible,
            } => {
                let label = shoot
                    .root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "Execute".to_string(), |n| format!("Execute {n}"));
                let should_adopt = root_accessible
                    && self
                        .shoot
                        .as_ref()
                        .is_some_and(|cur| shoot.root == cur.root && shoot != *cur);
                if should_adopt {
                    self.apply_executed_shoot(shoot, &mut effects);
                }
                self.push_job_summary(
                    JobSummaryPayload::Execute {
                        label,
                        result: Err(error.clone()),
                    },
                    None,
                );
                self.execute.last_finished_at = None;
                self.execute.last_error = Some(error);
            }
            ExecuteCompletion::Disconnected => {
                let err = "Execute worker disconnected unexpectedly".to_string();
                self.push_job_summary(
                    JobSummaryPayload::Execute {
                        label: "Execute".to_string(),
                        result: Err(err.clone()),
                    },
                    None,
                );
                self.execute.last_finished_at = None;
                self.execute.last_error = Some(err);
            }
        }

        effects
    }

    /// Adopts the completion outcome of an execute run, enforcing CR-0003 INV-9 / EDGE-10 so
    /// accessible progressed `Shoot` state is adopted on error while panic sentinels and unmounted
    /// roots are ignored.
    pub fn adopt_execute_completion(
        &mut self,
        outcome: ExecuteCompletion,
        now: Instant,
    ) -> SessionEffects {
        let oldest_id = self.pending_execute_jobs.keys().next().copied();
        self.adopt_execute_job_completion(oldest_id, outcome, now)
    }

    fn select_all_visible_ingest(&mut self) {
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

    fn update_ingest_range_selection(&mut self) {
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

    fn set_ingest_target_by_date(&mut self, effects: &mut SessionEffects) {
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

    fn set_ingest_named_shoot_slug(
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

    fn prompt_ingest_discard(&mut self, pending: PendingIngestDiscard) {
        self.exit_crop_mode();
        if let Some(ing) = &mut self.ingest {
            ing.plan_modal_open = false;
            ing.pending_discard = Some(pending);
        }
    }

    fn request_quit(&mut self, now: Instant, effects: &mut SessionEffects) {
        if self.execute_in_flight() {
            self.set_status("Execute in progress; please wait…", now);
        } else if self.ingest_executing() {
            self.set_status("Ingest in progress; please wait…", now);
        } else if self.ingest_has_unexecuted_changes() {
            self.prompt_ingest_discard(PendingIngestDiscard::QuitApp);
        } else {
            effects.push_command(SessionCommand::FlushManifest);
            effects.push_command(SessionCommand::CloseWindow);
        }
    }

    fn find_offline_shoot(&self, abs_path: &Path) -> Option<OfflineShootNotice> {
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

    fn open_sidebar_shoot(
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

    fn request_open_target(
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

    fn request_open_ingest(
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
        effects.push_command(SessionCommand::OpenIngest { path });
        effects.repaint = true;
    }

    fn open_ingest_plan_modal(&mut self, now: Instant, effects: &mut SessionEffects) {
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
        if ing.source_path.as_deref() != Some(source_path) {
            return effects;
        }
        ing.scanning = false;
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

    fn request_execute(&mut self, now: Instant, effects: &mut SessionEffects) {
        if self.ingest.is_some() {
            self.open_ingest_plan_modal(now, effects);
            return;
        }
        if let Some(msg) = self.offline_readonly_status("execute") {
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

    fn request_reload(&mut self, now: Instant, effects: &mut SessionEffects) {
        if self.active_shoot_executing() {
            self.set_status("Execute in progress", now);
            return;
        }
        effects.push_command(SessionCommand::ReloadCurrent);
    }

    fn apply_executed_shoot(&mut self, updated_shoot: Shoot, effects: &mut SessionEffects) {
        let prev_key = self.active_photo().map(|p| p.key.clone());
        let next_active = prev_key
            .as_deref()
            .and_then(|k| updated_shoot.photos.iter().position(|p| p.key == k))
            .or_else(|| (!updated_shoot.photos.is_empty()).then_some(0));

        self.shoot = Some(updated_shoot);
        self.active_idx = next_active;
        self.ensure_active_in_filter();
        if self.active_idx.is_none() {
            self.exit_crop_mode();
        }
        self.sync_active_shoot_counts_into_drives();
        self.recompute_pending_count();
        effects.cache.bump_decode_generation = true;
        effects.cache.clear_grid_textures = true;
        effects.cache.decode_window = true;
    }

    // --- Internal helpers & temporary test-only setters (until Issue 05 migrates tests.rs) ---

    pub(super) fn set_status(&mut self, msg: impl Into<String>, now: Instant) {
        self.status_message = Some((msg.into(), now));
    }

    fn recompute_pending_count(&mut self) {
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

    fn clear_execute_feedback(&mut self) {
        self.execute.last_summary = None;
        self.execute.last_finished_at = None;
        self.execute.last_error = None;
    }

    fn exit_crop_mode(&mut self) {
        if self.mode == Mode::Crop {
            self.mode = Mode::Normal;
            self.key_router.clear_pending_input();
        }
        self.straighten_dragging = false;
    }

    fn exit_crop_if_uneditable(&mut self) {
        if self.mode == Mode::Crop && self.active_photo().is_none_or(|p| p.jpeg_path.is_none()) {
            self.exit_crop_mode();
        }
    }

    fn ensure_active_in_filter(&mut self) {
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

    fn sync_sidebar_selection(&mut self) {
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

    fn sync_active_shoot_counts_into_drives(&mut self) {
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

    pub(super) fn take_scroll_grid_to_active(&mut self) -> bool {
        std::mem::take(&mut self.scroll_grid_to_active)
    }

    pub(super) fn take_scroll_sidebar_to_selected(&mut self) -> bool {
        std::mem::take(&mut self.sidebar.scroll_to_selected)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::model::{EditParams, ExifSummary, FolderSlot};

    fn key(k: &str) -> KeyEvent {
        KeyEvent {
            key: k.to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        }
    }

    fn ctrl(k: &str) -> KeyEvent {
        KeyEvent {
            key: k.to_string(),
            ctrl: true,
            shift: false,
            alt: false,
        }
    }

    fn make_photo(stem: &str, has_jpeg: bool, mark: Mark, edit: EditParams) -> PhotoItem {
        PhotoItem {
            key: stem.to_lowercase(),
            stem: stem.to_string(),
            jpeg_path: has_jpeg.then(|| PathBuf::from(format!("/shoot/{stem}.JPG"))),
            raw_path: Some(PathBuf::from(format!("/shoot/{stem}.RAF"))),
            physical_folder: FolderSlot::Root,
            mark,
            last_executed_folder: None,
            mark_dirty: false,
            capture_time: None,
            exif: ExifSummary::default(),
            edit,
            exports: BTreeMap::new(),
        }
    }

    fn make_shoot(photos: Vec<PhotoItem>) -> Shoot {
        Shoot {
            root: PathBuf::from("/shoot"),
            photos,
            manifest_dirty: false,
            had_manifest_on_disk: false,
            stale_exports_to_clean: Vec::new(),
        }
    }

    fn t0() -> SessionCtx {
        SessionCtx::at(Instant::now())
    }

    #[test]
    fn mode_transitions_and_exit_crop_preserve_command_buffer_and_pending_chords() {
        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let shoot = make_shoot(vec![
            make_photo("IMG_1", true, Mark::Unmarked, EditParams::default()),
            make_photo("IMG_2", false, Mark::Unmarked, EditParams::default()),
        ]);
        let mut session = UiSession::with_shoot(Config::default(), shoot);

        // Normal -> Crop on JPEG photo
        let fx = session.handle_key_event(key("c"), ctx);
        assert_eq!(session.mode(), Mode::Crop);
        assert_eq!(fx.viewport, Some(ViewportEffect::Reset));

        // Escape exits Crop -> Normal
        session.handle_key_event(key("Escape"), ctx);
        assert_eq!(session.mode(), Mode::Normal);

        // Normal -> Command -> :bogus -> Normal with status message
        session.handle_key_event(key(":"), ctx);
        assert_eq!(session.mode(), Mode::Command);
        for ch in ["b", "o", "g", "u", "s"] {
            session.handle_key_event(key(ch), ctx);
        }
        session.handle_key_event(key("Enter"), ctx);
        assert_eq!(session.mode(), Mode::Normal);
        assert_eq!(session.status_message(), Some("Unknown command: bogus"));

        // RAW-only photo rejects EnterCrop from Command mode and settles in Normal
        session.apply_action(Action::MoveNext(1), ctx);
        assert_eq!(session.active_photo().unwrap().stem, "IMG_2");
        session.handle_key_event(key(":"), ctx);
        assert_eq!(session.mode(), Mode::Command);
        session.apply_action(Action::EnterCrop, ctx);
        assert_eq!(session.mode(), Mode::Normal);
        assert!(
            session
                .status_message()
                .is_some_and(|m| m.contains("RAW-only"))
        );

        // CloseCropToolbar preserves Command buffer
        session.handle_key_event(key(":"), ctx);
        session.handle_key_event(key("o"), ctx);
        assert_eq!(session.mode(), Mode::Command);
        assert_eq!(session.command_buffer(), "o");
        session.apply_widget(WidgetEvent::CloseCropToolbar, now);
        assert_eq!(session.mode(), Mode::Command);
        assert_eq!(session.command_buffer(), "o");

        // CloseCropToolbar preserves Normal pending leader chord
        session.handle_key_event(key("Escape"), ctx);
        assert_eq!(session.mode(), Mode::Normal);
        session.handle_key_event(key(" "), ctx);
        assert_eq!(session.pending_sequence(), "<leader>");
        session.apply_widget(WidgetEvent::CloseCropToolbar, now);
        assert_eq!(session.pending_sequence(), "<leader>");

        // Empty shoot rejects EnterCrop cleanly
        let mut empty_session = UiSession::new(Config::default(), None, Vec::new(), false);
        empty_session.apply_action(Action::EnterCrop, ctx);
        assert_eq!(empty_session.mode(), Mode::Normal);
        assert_eq!(
            empty_session.status_message(),
            Some("No photo selected to crop")
        );
    }

    #[test]
    fn sidebar_focus_blocks_c_key_while_command_crop_clears_sidebar_focus() {
        let ctx = t0();
        let shoot = make_shoot(vec![make_photo(
            "IMG_1",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut session = UiSession::with_shoot(Config::default(), shoot);
        session.apply_action(Action::ShowSidebar, ctx);
        assert!(session.sidebar_open());
        assert!(session.sidebar_focused());

        // Pressing 'c' while sidebar is focused is blocked and keeps sidebar focus.
        session.handle_key_event(key("c"), ctx);
        assert_eq!(session.mode(), Mode::Normal);
        assert!(session.sidebar_focused());

        // Edit actions are also suppressed while sidebar owns focus.
        let edit_fx = session.apply_action(Action::RotateCw, ctx);
        assert!(edit_fx.is_empty());

        // ':crop' from Command mode clears sidebar focus and enters Crop.
        for ch in [":", "c", "r", "o", "p", "Enter"] {
            session.handle_key_event(key(ch), ctx);
        }
        assert_eq!(session.mode(), Mode::Crop);
        assert!(!session.sidebar_focused());
    }

    #[test]
    fn filter_switching_cycling_clamping_and_crop_auto_exit() {
        let ctx = t0();
        let shoot = make_shoot(vec![
            make_photo("A_JPEG", true, Mark::Keep, EditParams::default()),
            make_photo("B_RAW", false, Mark::Unmarked, EditParams::default()),
            make_photo("C_JPEG", true, Mark::Reject, EditParams::default()),
        ]);
        let mut session = UiSession::with_shoot(Config::default(), shoot);

        // Enter Crop on A_JPEG, then switch to Unhandled (only B_RAW matches) -> exits Crop.
        session.handle_key_event(key("c"), ctx);
        assert_eq!(session.mode(), Mode::Crop);
        let fx = session.apply_action(Action::SetFilter(Filter::Unhandled), ctx);
        assert_eq!(session.filter(), Filter::Unhandled);
        assert_eq!(session.active_photo().unwrap().stem, "B_RAW");
        assert_eq!(session.mode(), Mode::Normal);
        assert_eq!(fx.viewport, Some(ViewportEffect::Reset));
        assert!(fx.cache.active_exif);
        assert!(fx.cache.decode_window);

        // Cycle through all remaining filters in canonical order.
        session.apply_action(Action::CycleFilter, ctx);
        assert_eq!(session.filter(), Filter::Kept);
        assert_eq!(session.active_photo().unwrap().stem, "A_JPEG");

        session.apply_action(Action::CycleFilter, ctx);
        assert_eq!(session.filter(), Filter::Rejected);
        assert_eq!(session.active_photo().unwrap().stem, "C_JPEG");

        // Trash has no matching photos -> active_idx becomes None and Crop exits if active.
        session.handle_key_event(key("c"), ctx);
        assert_eq!(session.mode(), Mode::Crop);
        session.apply_action(Action::CycleFilter, ctx);
        assert_eq!(session.filter(), Filter::Trash);
        assert!(session.active_photo().is_none());
        assert_eq!(session.mode(), Mode::Normal);

        // Wrapping back to All selects the first photo again.
        session.apply_action(Action::CycleFilter, ctx);
        assert_eq!(session.filter(), Filter::All);
        assert_eq!(session.active_photo().unwrap().stem, "A_JPEG");
    }

    #[test]
    fn escape_cascades_in_strict_priority_order() {
        let now = Instant::now();
        let zoomed_ctx = SessionCtx {
            now,
            active_dims: (3, 2),
            zoom_toggle: true,
            is_zoomed: true,
        };
        let unzoomed_ctx = SessionCtx::at(now);
        let shoot = make_shoot(vec![make_photo(
            "IMG_1",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut session = UiSession::with_shoot(Config::default(), shoot);

        // Layer everything: Crop + Sidebar open/focused + Zoom + Command + Help.
        session.handle_key_event(key("c"), unzoomed_ctx);
        session.apply_action(Action::ShowSidebar, unzoomed_ctx);
        session.handle_key_event(key(":"), zoomed_ctx);
        session.apply_widget(WidgetEvent::ToggleHelp, now);

        // 1. Help closes first.
        session.apply_action(Action::ExitToNormal, zoomed_ctx);
        assert!(!session.help_open());
        assert_eq!(session.mode(), Mode::Command);

        // 2. Command exits to Normal without dropping sidebar focus.
        session.apply_action(Action::ExitToNormal, zoomed_ctx);
        assert_eq!(session.mode(), Mode::Normal);
        assert!(session.sidebar_focused());

        // 3. Sidebar unfocuses next.
        session.apply_action(Action::ExitToNormal, zoomed_ctx);
        assert!(!session.sidebar_focused());

        // 4. Zoom resets next.
        let fx_zoom = session.apply_action(Action::ExitToNormal, zoomed_ctx);
        assert_eq!(fx_zoom.viewport, Some(ViewportEffect::Reset));

        // 5. Crop exits to Normal when unzoomed.
        session.handle_key_event(key("c"), unzoomed_ctx);
        assert_eq!(session.mode(), Mode::Crop);
        session.apply_action(Action::ExitToNormal, unzoomed_ctx);
        assert_eq!(session.mode(), Mode::Normal);
    }

    #[test]
    fn zoomed_viewport_routes_directional_keys_to_pan_and_ignores_paging() {
        let now = Instant::now();
        let zoomed_ctx = SessionCtx {
            now,
            active_dims: (3, 2),
            zoom_toggle: true,
            is_zoomed: true,
        };
        let shoot = make_shoot(vec![
            make_photo("A", true, Mark::Unmarked, EditParams::default()),
            make_photo("B", true, Mark::Unmarked, EditParams::default()),
        ]);
        let mut session = UiSession::with_shoot(Config::default(), shoot);

        // ToggleZoom emits ViewportEffect::ToggleZoom.
        let toggle_fx = session.apply_action(Action::ToggleZoom, SessionCtx::at(now));
        assert_eq!(toggle_fx.viewport, Some(ViewportEffect::ToggleZoom));

        // h/j/k/l and counts emit PanBy without switching photos.
        let right = session.handle_key_event(key("l"), zoomed_ctx);
        assert_eq!(right.viewport, Some(ViewportEffect::PanBy([-0.08, 0.0])));
        assert_eq!(session.active_photo().unwrap().stem, "A");

        let left = session.handle_key_event(key("h"), zoomed_ctx);
        assert_eq!(left.viewport, Some(ViewportEffect::PanBy([0.08, 0.0])));

        let down = session.handle_key_event(key("j"), zoomed_ctx);
        assert_eq!(down.viewport, Some(ViewportEffect::PanBy([0.0, -0.08])));

        let up = session.handle_key_event(key("k"), zoomed_ctx);
        assert_eq!(up.viewport, Some(ViewportEffect::PanBy([0.0, 0.08])));

        // Count prefix scales pan step.
        assert!(session.handle_key_event(key("3"), zoomed_ctx).is_empty());
        let scaled = session.handle_key_event(key("Left"), zoomed_ctx);
        assert_eq!(scaled.viewport, Some(ViewportEffect::PanBy([0.24, 0.0])));
        assert_eq!(session.active_photo().unwrap().stem, "A");

        // PageDown / PageUp are no-ops while zoomed.
        assert!(session.handle_key_event(ctrl("d"), zoomed_ctx).is_empty());
        assert!(session.handle_key_event(ctrl("u"), zoomed_ctx).is_empty());
    }

    #[test]
    fn backslash_peek_eligibility_and_state() {
        let ctx = t0();
        let edited = EditParams {
            exposure_ev: 0.5,
            ..Default::default()
        };
        let shoot = make_shoot(vec![
            make_photo("EDITED", true, Mark::Unmarked, edited),
            make_photo("PLAIN", true, Mark::Unmarked, EditParams::default()),
        ]);
        let mut session = UiSession::with_shoot(Config::default(), shoot);

        assert!(session.can_peek_backslash(false));
        assert!(session.is_peeking_original(false, true));
        assert!(!session.is_peeking_original(false, false));

        // Text edit focus disables peek.
        assert!(!session.can_peek_backslash(true));
        assert!(!session.is_peeking_original(true, true));

        // Grid view disables is_peeking_original even when can_peek_backslash is true.
        session.apply_action(Action::ToggleGrid, ctx);
        assert!(session.can_peek_backslash(false));
        assert!(!session.is_peeking_original(false, true));
        session.apply_action(Action::ToggleGrid, ctx);

        // Help modal disables peek.
        session.apply_widget(WidgetEvent::ToggleHelp, ctx.now);
        assert!(!session.can_peek_backslash(false));
        session.apply_widget(WidgetEvent::CloseHelp, ctx.now);

        // Command mode disables peek.
        session.handle_key_event(key(":"), ctx);
        assert!(!session.can_peek_backslash(false));
        session.handle_key_event(key("Escape"), ctx);

        // Identity edit reports false for is_peeking_original.
        session.apply_action(Action::MoveNext(1), ctx);
        assert_eq!(session.active_photo().unwrap().stem, "PLAIN");
        assert!(!session.is_peeking_original(false, true));

        // Backslash as leader or localleader disables peek.
        let mut leader_cfg = Config::default();
        leader_cfg.ux.leader = "\\".to_string();
        let leader_session = UiSession::new(leader_cfg, None, Vec::new(), false);
        assert!(!leader_session.can_peek_backslash(false));

        let mut local_cfg = Config::default();
        local_cfg.ux.localleader = "\\".to_string();
        let local_session = UiSession::new(local_cfg, None, Vec::new(), false);
        assert!(!local_session.can_peek_backslash(false));
    }

    #[test]
    fn input_consumption_retain_key_matches_modal_and_sidebar_precedence() {
        let ctx = t0();
        let shoot = make_shoot(vec![make_photo(
            "IMG_1",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut session = UiSession::with_shoot(Config::default(), shoot);

        let tab = KeyRetentionQuery {
            is_tab: true,
            ascii_char: None,
            ctrl: false,
            alt: false,
            shift: false,
            command: false,
        };
        let ctrl_d = KeyRetentionQuery {
            is_tab: false,
            ascii_char: Some('d'),
            ctrl: true,
            alt: false,
            shift: false,
            command: false,
        };
        let ctrl_x = KeyRetentionQuery {
            is_tab: false,
            ascii_char: Some('x'),
            ctrl: true,
            alt: false,
            shift: false,
            command: false,
        };

        // Inactive when not in Command and no keys pressed.
        let idle = session.input_consumption(false, false);
        assert!(!idle.should_filter());
        assert!(idle.retain_key(tab));
        assert!(idle.retain_key(ctrl_d));

        // Normal mode with sidebar closed retains Tab, consumes bound Ctrl+d, retains unbound Ctrl+x.
        let closed = session.input_consumption(false, true);
        assert!(closed.should_filter());
        assert!(closed.retain_key(tab));
        assert!(!closed.retain_key(ctrl_d));
        assert!(closed.retain_key(ctrl_x));

        // Normal mode with sidebar open consumes Tab.
        session.apply_action(Action::ShowSidebar, ctx);
        let open = session.input_consumption(false, true);
        assert!(!open.retain_key(tab));
        assert!(!open.retain_key(ctrl_d));

        // Help open retains Tab and bound Ctrl+d.
        session.apply_widget(WidgetEvent::ToggleHelp, ctx.now);
        let help = session.input_consumption(false, true);
        assert!(help.retain_key(tab));
        assert!(help.retain_key(ctrl_d));
        session.apply_widget(WidgetEvent::CloseHelp, ctx.now);

        // Command mode consumes Tab and Ctrl keys when entered/active.
        session.handle_key_event(key(":"), ctx);
        let cmd = session.input_consumption(true, true);
        assert!(!cmd.retain_key(tab));
        assert!(!cmd.retain_key(ctrl_d));
        assert!(!cmd.retain_key(ctrl_x));
    }

    #[test]
    fn session_effects_merge_coalesces_viewport_cache_commands_and_repaint_deadline() {
        let mut a = SessionEffects {
            viewport: Some(ViewportEffect::PanBy([0.1, -0.2])),
            cache: CacheSync {
                active_exif: true,
                ..Default::default()
            },
            commands: vec![SessionCommand::FlushManifest],
            repaint: false,
            repaint_after: Some(Duration::from_millis(250)),
        };
        let b = SessionEffects {
            viewport: Some(ViewportEffect::PanBy([0.05, 0.3])),
            cache: CacheSync {
                decode_window: true,
                pending_count: true,
                ..Default::default()
            },
            commands: vec![SessionCommand::StartExecute],
            repaint: true,
            repaint_after: Some(Duration::from_millis(50)),
        };
        a.merge(b);
        match a.viewport {
            Some(ViewportEffect::PanBy([x, y])) => {
                assert!((x - 0.15).abs() < 1e-6, "got x={x}");
                assert!((y - 0.1).abs() < 1e-6, "got y={y}");
            }
            other => panic!("expected PanBy, got {other:?}"),
        }
        assert!(a.cache.active_exif && a.cache.decode_window && a.cache.pending_count);
        assert!(!a.cache.clear_all_caches);
        assert_eq!(
            a.commands,
            vec![SessionCommand::FlushManifest, SessionCommand::StartExecute]
        );
        assert!(a.repaint);
        assert_eq!(a.repaint_after, Some(Duration::from_millis(50)));

        // Reset supersedes PanBy in either order.
        let mut pan_then_reset = SessionEffects {
            viewport: Some(ViewportEffect::PanBy([0.2, 0.2])),
            ..Default::default()
        };
        pan_then_reset.merge(SessionEffects {
            viewport: Some(ViewportEffect::Reset),
            ..Default::default()
        });
        assert_eq!(pan_then_reset.viewport, Some(ViewportEffect::Reset));

        let mut reset_then_pan = SessionEffects {
            viewport: Some(ViewportEffect::Reset),
            ..Default::default()
        };
        reset_then_pan.merge(SessionEffects {
            viewport: Some(ViewportEffect::PanBy([0.2, 0.2])),
            ..Default::default()
        });
        assert_eq!(reset_then_pan.viewport, Some(ViewportEffect::Reset));
    }

    #[test]
    fn marking_handles_filter_ejection_fallback_auto_advance_and_counts() {
        use crate::shoot::ShootCounts;
        use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let shoot = make_shoot(vec![
            make_photo("P0", true, Mark::Unmarked, EditParams::default()),
            make_photo("P1", true, Mark::Unmarked, EditParams::default()),
            make_photo("P2", true, Mark::Unmarked, EditParams::default()),
        ]);
        let drive = LibraryDriveState {
            name: "Lib".to_string(),
            root_path: PathBuf::from("/"),
            status: DriveStatus::Online,
            shoots: vec![ShootSummary {
                abs_path: PathBuf::from("/shoot"),
                rel_path: "shoot".to_string(),
                counts: ShootCounts::default(),
            }],
        };

        // 1. In Unhandled filter, marking P1 Keep ejects it and selects next matching (P2).
        let mut s = UiSession::new(Config::default(), None, vec![drive], false);
        s.adopt_opened_shoot(shoot, Some(1), false);
        s.apply_action(Action::SetFilter(Filter::Unhandled), ctx);
        let fx = s.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "P2");
        assert_eq!(fx.viewport, Some(ViewportEffect::Reset));
        assert!(fx.cache.active_exif && fx.cache.decode_window);
        assert_eq!(s.last_edit_at(), Some(now));
        assert!(s.shoot().unwrap().manifest_dirty);
        assert!(s.shoot().unwrap().photos[1].mark_dirty);
        assert_eq!(s.drives()[0].shoots[0].counts.kept, 1);
        assert_eq!(s.drives()[0].shoots[0].counts.unhandled, 2);
        assert_eq!(
            s.execute_pending_count(),
            s.shoot().unwrap().pending_change_count(&s.config().presets)
        );

        // 2. Marking last matching photo (P2) ejects it and falls back to previous (P0).
        s.apply_action(Action::SetMark(Mark::Reject), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "P0");

        // 3. Marking the final remaining matching photo leaves active_photo as None.
        s.apply_action(Action::SetMark(Mark::Trash), ctx);
        assert!(s.active_photo().is_none());

        // 4. auto_advance_on_mark advances in single view, not in grid view.
        let mut adv_cfg = Config::default();
        adv_cfg.ux.auto_advance_on_mark = true;
        let adv_shoot = make_shoot(vec![
            make_photo("A", true, Mark::Unmarked, EditParams::default()),
            make_photo("B", true, Mark::Unmarked, EditParams::default()),
            make_photo("C", true, Mark::Unmarked, EditParams::default()),
        ]);
        let mut adv = UiSession::with_shoot(adv_cfg, adv_shoot);
        adv.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert_eq!(adv.active_photo().unwrap().stem, "B");
        adv.apply_action(Action::ToggleGrid, ctx);
        adv.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert_eq!(adv.active_photo().unwrap().stem, "B");

        // 5. auto_advance_on_mark = false stays on same photo in single view.
        let mut no_adv_cfg = Config::default();
        no_adv_cfg.ux.auto_advance_on_mark = false;
        let no_adv_shoot = make_shoot(vec![
            make_photo("A", true, Mark::Unmarked, EditParams::default()),
            make_photo("B", true, Mark::Unmarked, EditParams::default()),
        ]);
        let mut no_adv = UiSession::with_shoot(no_adv_cfg, no_adv_shoot);
        no_adv.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert_eq!(no_adv.active_photo().unwrap().stem, "A");
    }

    #[test]
    fn geometry_and_tone_edits_use_supplied_active_dims_and_clamp_bounds() {
        use crate::model::{AspectPreset, NormalizedTransform};

        let now = Instant::now();
        let dims = (3000, 2000);
        let ctx = SessionCtx {
            now,
            active_dims: dims,
            zoom_toggle: false,
            is_zoomed: false,
        };
        let shoot = make_shoot(vec![make_photo(
            "LANDSCAPE",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut s = UiSession::with_shoot(Config::default(), shoot);

        s.apply_action(Action::SetAspect(AspectPreset::Ratio16x9), ctx);
        s.apply_action(Action::AdjustStraighten(8.0), ctx);
        s.apply_action(Action::RotateCw, ctx);
        let edit = s.active_photo().unwrap().edit;
        assert_eq!(edit.rotate_90, 1);
        let tf = NormalizedTransform::from_edit(dims.0, dims.1, &edit);
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let [su, sv] = tf.output_uv_to_source_uv(u, v);
            assert!((-1e-4..=1.0 + 1e-4).contains(&su));
            assert!((-1e-4..=1.0 + 1e-4).contains(&sv));
        }

        s.apply_action(Action::CycleAspect, ctx);
        assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
        s.apply_action(Action::SetAspect(AspectPreset::Ratio4x5), ctx);
        s.apply_action(Action::FlipAspect, ctx);
        assert!(s.active_photo().unwrap().edit.aspect_portrait);
        s.apply_action(Action::RotateCcw, ctx);
        assert_eq!(s.active_photo().unwrap().edit.rotate_90, 0);

        // Tone clamping and resets.
        s.apply_action(Action::AdjustExposure(10.0), ctx);
        assert!((s.active_photo().unwrap().edit.exposure_ev - 6.0).abs() < 1e-4);
        s.apply_action(Action::AdjustExposure(-20.0), ctx);
        assert!((s.active_photo().unwrap().edit.exposure_ev + 6.0).abs() < 1e-4);
        s.apply_action(Action::SetBlackPoint(12), ctx);
        s.apply_action(Action::AdjustBlackPoint(4), ctx);
        assert_eq!(s.active_photo().unwrap().edit.black_level_u8(), 16);
        s.apply_action(Action::SetWhitePoint(240), ctx);
        s.apply_action(Action::AdjustWhitePoint(-4), ctx);
        assert_eq!(s.active_photo().unwrap().edit.white_level_u8(), 236);
        s.apply_action(Action::ResetLevels, ctx);
        assert_eq!(s.active_photo().unwrap().edit.black_level_u8(), 0);
        assert_eq!(s.active_photo().unwrap().edit.white_level_u8(), 255);
        s.apply_action(Action::ResetCrop, ctx);
        assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
        assert!(s.active_photo().unwrap().edit.is_full_crop());
        s.apply_action(Action::ResetEdits, ctx);
        assert!(s.active_photo().unwrap().edit.is_identity());
    }

    #[test]
    fn raw_only_and_in_flight_guards_reject_edits_auto_levels_and_quit() {
        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let shoot = make_shoot(vec![
            make_photo("JPEG", true, Mark::Unmarked, EditParams::default()),
            make_photo("RAW_ONLY", false, Mark::Unmarked, EditParams::default()),
        ]);
        let mut s = UiSession::with_shoot(Config::default(), shoot);

        // Execute-in-flight rejects mark, edit, SetEdit, AutoLevels, and Quit.
        s.mark_execute_started();
        s.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert_eq!(s.active_photo().unwrap().mark, Mark::Unmarked);
        s.apply_action(Action::AdjustExposure(0.5), ctx);
        s.apply_widget(
            WidgetEvent::SetEdit(EditParams {
                exposure_ev: 0.5,
                ..Default::default()
            }),
            now,
        );
        let auto_fx = s.apply_action(Action::AutoLevels, ctx);
        assert!(auto_fx.commands.is_empty());
        let quit_fx = s.apply_action(Action::Quit, ctx);
        assert!(quit_fx.commands.is_empty());
        assert!(s.status_message().is_some_and(|m| m.contains("Execute")));
        assert!(s.active_photo().unwrap().edit.is_identity());

        // Normal Quit emits FlushManifest before CloseWindow.
        s.adopt_execute_completion(ExecuteCompletion::Disconnected, now);
        let ok_quit = s.apply_action(Action::Quit, ctx);
        assert_eq!(
            ok_quit.commands,
            vec![SessionCommand::FlushManifest, SessionCommand::CloseWindow]
        );

        // RAW-only photo rejects edits, 'c', '<localleader>c', and AutoLevels without emitting ComputeAutoLevels.
        s.apply_action(Action::MoveNext(1), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "RAW_ONLY");
        s.handle_key_event(key("c"), ctx);
        assert_eq!(s.mode(), Mode::Normal);
        assert!(s.status_message().is_some_and(|m| m.contains("RAW-only")));
        s.handle_key_event(key(","), ctx);
        s.handle_key_event(key("c"), ctx);
        assert_eq!(s.mode(), Mode::Normal);
        s.apply_action(Action::RotateCw, ctx);
        assert!(s.active_photo().unwrap().edit.is_identity());
        let raw_auto = s.apply_action(Action::AutoLevels, ctx);
        assert!(raw_auto.commands.is_empty());
        assert!(s.status_message().is_some_and(|m| m.contains("RAW-only")));
        s.apply_auto_levels(Some((10, 240)), now);
        assert!(s.active_photo().unwrap().edit.is_identity());

        // Entering Crop on JPEG then marking Keep + filtering Unhandled onto RAW-only auto-exits Crop.
        s.handle_key_event(key("h"), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "JPEG");
        s.handle_key_event(key("c"), ctx);
        assert_eq!(s.mode(), Mode::Crop);
        s.apply_action(Action::SetMark(Mark::Keep), ctx);
        s.apply_action(Action::SetFilter(Filter::Unhandled), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "RAW_ONLY");
        assert_eq!(s.mode(), Mode::Normal);

        // RAW-only edit guard preserves Command buffer and Normal pending chords.
        s.handle_key_event(key(":"), ctx);
        s.handle_key_event(key("q"), ctx);
        s.apply_action(Action::AutoLevels, ctx);
        assert_eq!(s.mode(), Mode::Command);
        assert_eq!(s.command_buffer(), "q");
        s.handle_key_event(key("Escape"), ctx);
        s.handle_key_event(key(" "), ctx);
        s.apply_action(Action::RotateCw, ctx);
        assert_eq!(s.pending_sequence(), "<leader>");
    }

    #[test]
    fn auto_levels_preflight_and_result_application() {
        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let shoot = make_shoot(vec![make_photo(
            "IMG",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut s = UiSession::with_shoot(Config::default(), shoot);

        // Preflight emits ComputeAutoLevels.
        let fx = s.apply_action(Action::AutoLevels, ctx);
        assert_eq!(fx.commands, vec![SessionCommand::ComputeAutoLevels]);

        // None result informs user to wait for decode without modifying edit.
        s.apply_auto_levels(None, now);
        assert!(
            s.status_message()
                .is_some_and(|m| m.contains("Wait for photo to decode"))
        );
        assert!(s.active_photo().unwrap().edit.is_identity());

        // Some((b, w)) updates black and white points and marks last_edit_at.
        s.apply_auto_levels(Some((20, 230)), now);
        assert_eq!(s.active_photo().unwrap().edit.black_level_u8(), 20);
        assert_eq!(s.active_photo().unwrap().edit.white_level_u8(), 230);
        assert_eq!(s.last_edit_at(), Some(now));
    }

    #[test]
    fn apply_widget_routes_panels_overlays_and_layout_metrics() {
        let now = Instant::now();
        let shoot = make_shoot(vec![
            make_photo("IMG_0", true, Mark::Unmarked, EditParams::default()),
            make_photo("IMG_1", true, Mark::Unmarked, EditParams::default()),
        ]);
        let mut s = UiSession::new(
            Config::default(),
            Some("bad config".into()),
            Vec::new(),
            true,
        );
        s.adopt_opened_shoot(shoot, Some(0), false);
        s.apply_action(Action::ShowSidebar, SessionCtx::at(now));

        assert_eq!(s.config_error(), Some("bad config"));
        s.apply_widget(WidgetEvent::DismissConfigError, now);
        assert!(s.config_error().is_none());

        s.adopt_execute_completion(ExecuteCompletion::Disconnected, now);
        assert!(s.has_execute_toast());
        s.apply_widget(WidgetEvent::DismissExecuteToast, now);
        assert!(!s.has_execute_toast());

        s.apply_widget(WidgetEvent::SetSidebarVisibleRows(12), now);
        s.apply_widget(WidgetEvent::SetGridCols(5), now);

        let open_fx = s.apply_widget(WidgetEvent::SidebarOpenShoot(PathBuf::from("/other")), now);
        assert_eq!(
            open_fx.commands,
            vec![
                SessionCommand::FlushManifest,
                SessionCommand::OpenTarget {
                    path: PathBuf::from("/other"),
                    hide_sidebar: false,
                },
            ]
        );
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/other")));

        let refresh_fx = s.apply_widget(WidgetEvent::SidebarRefreshLibrary, now);
        assert_eq!(
            refresh_fx.commands,
            vec![
                SessionCommand::ScanIngestSources,
                SessionCommand::ReloadCurrent,
            ]
        );

        s.apply_widget(WidgetEvent::EnterCropFromStatusBar, now);
        assert_eq!(s.mode(), Mode::Crop);
        assert!(!s.sidebar_focused());
        s.apply_widget(WidgetEvent::SetStraightenDragging(true), now);
        assert!(s.straighten_dragging());
        s.apply_widget(WidgetEvent::CloseCropToolbar, now);
        assert_eq!(s.mode(), Mode::Normal);
        assert!(!s.straighten_dragging());

        s.apply_widget(WidgetEvent::ToggleHistogram, now);
        assert!(s.histogram_open());
        s.apply_widget(WidgetEvent::ToggleHistogramMode, now);
        assert_eq!(s.histogram_mode(), HistogramMode::LumaOnly);
        let auto_fx = s.apply_widget(WidgetEvent::RequestAutoLevels, now);
        assert_eq!(auto_fx.commands, vec![SessionCommand::ComputeAutoLevels]);
        s.apply_widget(WidgetEvent::CloseHistogram, now);
        assert!(!s.histogram_open());

        s.apply_widget(WidgetEvent::ToggleGrid, now);
        assert!(s.grid_view());
        let click_fx = s.apply_widget(WidgetEvent::GridClickPhoto(1), now);
        assert_eq!(s.active_photo().unwrap().stem, "IMG_1");
        assert!(click_fx.cache.active_exif && click_fx.cache.decode_window);
        let single_fx = s.apply_widget(WidgetEvent::GridOpenSingle, now);
        assert!(!s.grid_view());
        assert_eq!(single_fx.viewport, Some(ViewportEffect::Reset));

        s.apply_widget(WidgetEvent::SidebarCollapse, now);
        assert!(!s.sidebar_open());
        assert!(!s.sidebar_focused());

        let edited = EditParams {
            exposure_ev: 0.75,
            ..Default::default()
        };
        s.apply_widget(WidgetEvent::SetEdit(edited), now);
        assert_eq!(s.active_photo().unwrap().edit.exposure_ev, 0.75);
    }

    #[test]
    fn tick_handles_debounce_status_and_toast_ttls_deterministically() {
        let t0 = Instant::now();
        let shoot = make_shoot(vec![make_photo(
            "IMG",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut s = UiSession::with_shoot(Config::default(), shoot);

        // Idle tick produces no effects.
        assert!(s.tick(t0).is_empty());

        // Arm all three timers at t0: autosave (300ms), clean execute toast (3s), status (5s).
        s.apply_action(Action::SetMark(Mark::Keep), SessionCtx::at(t0));
        s.apply_action(Action::StatusMessage("hello".into()), SessionCtx::at(t0));
        s.adopt_execute_completion(
            ExecuteCompletion::Succeeded {
                shoot: s.shoot().unwrap().clone(),
                summary: ExecuteSummary::default(),
            },
            t0,
        );

        // Before 300ms: no flush, shortest deadline is autosave debounce.
        let fx_early = s.tick(t0 + Duration::from_millis(100));
        assert!(fx_early.commands.is_empty());
        assert!(!fx_early.repaint);
        assert_eq!(fx_early.repaint_after, Some(Duration::from_millis(205)));
        assert_eq!(s.status_message(), Some("hello"));
        assert!(s.execute_last_summary().is_some());

        // At 300ms: FlushManifest fires; toast & status still alive.
        let fx_flush = s.tick(t0 + AUTO_SAVE_DEBOUNCE);
        assert_eq!(fx_flush.commands, vec![SessionCommand::FlushManifest]);
        assert!(s.last_edit_at().is_none());
        assert!(s.execute_last_summary().is_some());
        assert_eq!(s.status_message(), Some("hello"));

        // At 3s: clean execute toast expires; status still alive.
        let fx_toast = s.tick(t0 + EXECUTE_TOAST_TTL);
        assert!(fx_toast.repaint);
        assert!(s.execute_last_summary().is_none());
        assert_eq!(s.status_message(), Some("hello"));

        // At 5s: status message expires.
        let fx_status = s.tick(t0 + STATUS_MSG_TTL);
        assert!(fx_status.repaint);
        assert!(s.status_message().is_none());

        // Toast containing conflicts/errors stays sticky indefinitely.
        s.adopt_execute_completion(
            ExecuteCompletion::Succeeded {
                shoot: s.shoot().unwrap().clone(),
                summary: ExecuteSummary {
                    errors: vec!["disk full".into()],
                    ..Default::default()
                },
            },
            t0,
        );
        let fx_sticky = s.tick(t0 + Duration::from_secs(60));
        assert!(fx_sticky.is_empty());
        assert!(s.execute_last_summary().is_some());
    }

    #[test]
    fn take_dirty_manifest_and_record_manifest_save_result_sync_state() {
        use crate::shoot::ShootCounts;
        use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

        let now = Instant::now();
        let drive = LibraryDriveState {
            name: "Lib".to_string(),
            root_path: PathBuf::from("/"),
            status: DriveStatus::Online,
            shoots: vec![ShootSummary {
                abs_path: PathBuf::from("/shoot"),
                rel_path: "shoot".to_string(),
                counts: ShootCounts::default(),
            }],
        };
        let shoot = make_shoot(vec![make_photo(
            "A",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut s = UiSession::new(Config::default(), None, vec![drive], false);
        s.adopt_opened_shoot(shoot, Some(0), true);

        // Clean shoot yields None.
        assert!(s.take_dirty_manifest().is_none());

        // Marking dirties manifest and arms debounce.
        s.apply_action(Action::SetMark(Mark::Keep), SessionCtx::at(now));
        let (root, manifest) = s.take_dirty_manifest().expect("dirty manifest");
        assert_eq!(root, PathBuf::from("/shoot"));
        assert!(s.last_edit_at().is_none());
        assert_eq!(manifest.photos.len(), 1);

        // Error keeps manifest dirty and surfaces status message.
        s.record_manifest_save_result(&root, Err("read-only".into()), now);
        assert!(s.shoot().unwrap().manifest_dirty);
        assert!(
            s.status_message()
                .is_some_and(|m| m.contains("Failed to save .iv.json: read-only"))
        );

        // Success clears dirty, sets had_manifest_on_disk, and syncs drive counts.
        s.record_manifest_save_result(&root, Ok(()), now);
        assert!(!s.shoot().unwrap().manifest_dirty);
        assert!(s.shoot().unwrap().had_manifest_on_disk);
        assert_eq!(s.drives()[0].shoots[0].counts.kept, 1);
    }

    #[test]
    fn apply_reload_result_preserves_edge_17_generation_and_status_priority() {
        let now = Instant::now();

        // EDGE-17: no shoot open must NOT bump decode_generation.
        let mut s = UiSession::new(Config::default(), None, Vec::new(), true);
        let fx_empty = s.apply_reload_result(Some((Config::default(), None)), None, now);
        assert!(!fx_empty.cache.bump_decode_generation);
        assert!(fx_empty.cache.clear_all_caches);
        assert!(fx_empty.cache.reset_exif_scan);
        assert_eq!(s.status_message(), Some("Config reloaded"));

        // Keymap warning overrides plain reload status.
        let mut bad_keymap = Config::default();
        bad_keymap
            .ux
            .keymap
            .insert("<nope>".to_string(), "next".to_string());
        let _ = s.apply_reload_result(Some((bad_keymap, None)), None, now);
        assert!(
            s.status_message()
                .is_some_and(|m| m.starts_with("Keymap warning:"))
        );

        // Config error overrides keymap warning.
        let _ = s.apply_reload_result(
            Some((Config::default(), Some("bad toml".into()))),
            None,
            now,
        );
        assert_eq!(
            s.status_message(),
            Some("Config reload error (using defaults)")
        );

        // Shoot error overrides config error.
        let _ = s.apply_reload_result(
            Some((Config::default(), Some("bad toml".into()))),
            Some(Err("io error".into())),
            now,
        );
        assert_eq!(s.status_message(), Some("Reload failed: io error"));

        // Shoot reload with config vs without config.
        let shoot = make_shoot(vec![
            make_photo("A", true, Mark::Unmarked, EditParams::default()),
            make_photo("B", true, Mark::Unmarked, EditParams::default()),
        ]);
        let fx_both = s.apply_reload_result(
            Some((Config::default(), None)),
            Some(Ok(shoot.clone())),
            now,
        );
        assert!(fx_both.cache.bump_decode_generation);
        assert!(fx_both.cache.decode_window);
        assert_eq!(s.status_message(), Some("Shoot and config reloaded"));

        let _ = s.apply_reload_result(None, Some(Ok(shoot)), now);
        assert_eq!(s.status_message(), Some("Shoot reloaded"));

        // Library roots configured triggers StartLibraryScan when sidebar open.
        let mut lib_cfg = Config::default();
        lib_cfg.library_roots.push(crate::config::LibraryRoot {
            name: "Lib".into(),
            path: PathBuf::from("/lib"),
            ingest_default: false,
        });
        let fx_lib = s.apply_reload_result(Some((lib_cfg, None)), None, now);
        assert!(fx_lib.commands.contains(&SessionCommand::StartLibraryScan));

        // Execute in flight blocks reload.
        s.mark_execute_started();
        let fx_blocked = s.apply_reload_result(Some((Config::default(), None)), None, now);
        assert!(fx_blocked.commands.is_empty());
        assert_eq!(s.status_message(), Some("Execute in progress"));
    }

    #[test]
    fn lazy_exif_deduplicates_and_batch_adoption_preserves_active_photo_across_resort() {
        use chrono::NaiveDate;

        let t_early = NaiveDate::from_ymd_opt(2026, 12, 13)
            .unwrap()
            .and_hms_opt(8, 0, 0)
            .unwrap();
        let t_late = NaiveDate::from_ymd_opt(2026, 12, 13)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();

        let shoot = make_shoot(vec![
            make_photo("A_LATE", true, Mark::Unmarked, EditParams::default()),
            make_photo("B_EARLY", true, Mark::Unmarked, EditParams::default()),
        ]);
        let mut s = UiSession::with_shoot(Config::default(), shoot);

        // Lazy request fires once per key.
        let (key_a, _) = s.take_active_exif_request().expect("first request");
        assert_eq!(key_a, "a_late");
        assert!(s.take_active_exif_request().is_none());
        s.apply_active_exif(
            &key_a,
            ExifHeader {
                capture_time: Some(t_late),
                orientation: 1,
                gps: None,
                summary: ExifSummary {
                    make: Some("FUJIFILM".into()),
                    ..Default::default()
                },
            },
        );
        assert_eq!(
            s.active_photo().unwrap().exif.make.as_deref(),
            Some("FUJIFILM")
        );

        // Stale root batch is ignored.
        let stale_fx = s.adopt_exif_batch(
            Path::new("/wrong-root"),
            vec![(
                "b_early".into(),
                ExifHeader {
                    capture_time: Some(t_early),
                    orientation: 1,
                    gps: None,
                    summary: ExifSummary::default(),
                },
            )],
        );
        assert!(stale_fx.is_empty());

        // Matching root batch re-sorts chronologically and keeps active photo on A_LATE (idx 1).
        let ok_fx = s.adopt_exif_batch(
            Path::new("/shoot"),
            vec![(
                "b_early".into(),
                ExifHeader {
                    capture_time: Some(t_early),
                    orientation: 1,
                    gps: None,
                    summary: ExifSummary::default(),
                },
            )],
        );
        assert!(ok_fx.cache.decode_window && ok_fx.repaint);
        assert_eq!(s.shoot().unwrap().photos[0].stem, "B_EARLY");
        assert_eq!(s.shoot().unwrap().photos[1].stem, "A_LATE");
        assert_eq!(s.active_photo().unwrap().stem, "A_LATE");
        assert_eq!(s.active_idx(), Some(1));
    }

    #[test]
    fn library_scan_adoption_and_disconnect_update_scanning_state() {
        use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

        let mut s = UiSession::new(Config::default(), None, Vec::new(), true);
        s.mark_library_scan_started();
        assert!(s.library_scanning());

        s.mark_library_scan_disconnected();
        assert!(!s.library_scanning());

        s.mark_library_scan_started();
        let fx = s.adopt_library_scan(vec![LibraryDriveState {
            name: "Lib".into(),
            root_path: PathBuf::from("/"),
            status: DriveStatus::Online,
            shoots: vec![ShootSummary {
                abs_path: PathBuf::from("/shoot"),
                rel_path: "shoot".into(),
                counts: crate::shoot::ShootCounts::default(),
            }],
        }]);
        assert!(fx.repaint);
        assert!(!s.library_scanning());
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::LibraryRoot(PathBuf::from("/")))
        );
        assert_eq!(s.sidebar_tree_rows().len(), 2);
        assert_eq!(
            s.sidebar_tree_rows()[1].target,
            SidebarTarget::Shoot(PathBuf::from("/shoot"))
        );
    }

    #[test]
    fn adopt_execute_completion_enforces_cr0003_inv9_and_edge10_rules() {
        let now = Instant::now();
        let shoot = make_shoot(vec![make_photo(
            "A",
            true,
            Mark::Keep,
            EditParams::default(),
        )]);
        let mut s = UiSession::with_shoot(Config::default(), shoot.clone());

        // 1. Panic sentinel (empty root) is ignored.
        s.mark_execute_started();
        let fx1 = s.adopt_execute_completion(
            ExecuteCompletion::Failed {
                shoot: Shoot {
                    root: PathBuf::new(),
                    photos: Vec::new(),
                    manifest_dirty: false,
                    had_manifest_on_disk: false,
                    stale_exports_to_clean: Vec::new(),
                },
                error: "panic".into(),
                root_accessible: true,
            },
            now,
        );
        assert!(!fx1.cache.bump_decode_generation);
        assert_eq!(s.shoot().unwrap().root, PathBuf::from("/shoot"));
        assert_eq!(s.execute_last_error(), Some("panic"));
        assert!(s.execute_last_finished_at().is_none());

        // 2. Wrong root is ignored.
        let mut wrong_root = shoot.clone();
        wrong_root.root = PathBuf::from("/other");
        let fx2 = s.adopt_execute_completion(
            ExecuteCompletion::Failed {
                shoot: wrong_root,
                error: "wrong".into(),
                root_accessible: true,
            },
            now,
        );
        assert!(!fx2.cache.bump_decode_generation);

        // 3. Unchanged shoot is not re-adopted.
        let fx3 = s.adopt_execute_completion(
            ExecuteCompletion::Failed {
                shoot: shoot.clone(),
                error: "unchanged".into(),
                root_accessible: true,
            },
            now,
        );
        assert!(!fx3.cache.bump_decode_generation);

        // 4. Unmounted root (`root_accessible: false`) is NOT adopted even if progressed.
        let mut progressed = shoot.clone();
        progressed.photos[0].physical_folder = FolderSlot::Selected;
        progressed.photos[0].last_executed_folder = Some(FolderSlot::Selected);
        let fx4 = s.adopt_execute_completion(
            ExecuteCompletion::Failed {
                shoot: progressed.clone(),
                error: "ENODEV".into(),
                root_accessible: false,
            },
            now,
        );
        assert!(!fx4.cache.bump_decode_generation);
        assert_eq!(
            s.shoot().unwrap().photos[0].physical_folder,
            FolderSlot::Root
        );

        // 5. Accessible progressed shoot IS adopted on error, preventing subsequent flush clobber.
        progressed.manifest_dirty = false;
        progressed.photos[0].mark_dirty = false;
        let fx5 = s.adopt_execute_completion(
            ExecuteCompletion::Failed {
                shoot: progressed.clone(),
                error: "ENOSPC".into(),
                root_accessible: true,
            },
            now,
        );
        assert!(fx5.cache.bump_decode_generation && fx5.cache.decode_window);
        assert_eq!(
            s.shoot().unwrap().photos[0].physical_folder,
            FolderSlot::Selected
        );
        assert!(!s.shoot().unwrap().photos[0].mark_dirty);
        assert!(!s.shoot().unwrap().manifest_dirty);
        assert!(s.take_dirty_manifest().is_none());
        assert_eq!(s.execute_last_error(), Some("ENOSPC"));
        assert!(s.execute_last_finished_at().is_none());

        // 6. Clean success arms toast auto-dismiss timer.
        let fx6 = s.adopt_execute_completion(
            ExecuteCompletion::Succeeded {
                shoot: progressed,
                summary: ExecuteSummary::default(),
            },
            now,
        );
        assert!(fx6.cache.bump_decode_generation);
        assert_eq!(s.execute_last_finished_at(), Some(now));
        assert!(s.execute_last_error().is_none());

        // 7. Disconnected sets error and clears in-flight.
        s.mark_execute_started();
        s.adopt_execute_completion(ExecuteCompletion::Disconnected, now);
        assert!(!s.execute_in_flight());
        assert_eq!(
            s.execute_last_error(),
            Some("Execute worker disconnected unexpectedly")
        );
    }

    #[test]
    fn adopt_empty_shoot_from_crop_mode_resets_to_normal_mode() {
        let ctx = t0();
        let shoot = make_shoot(vec![make_photo(
            "IMG_1",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        let mut s = UiSession::with_shoot(Config::default(), shoot);
        s.handle_key_event(key("c"), ctx);
        assert_eq!(s.mode(), Mode::Crop);

        let empty = Shoot {
            root: PathBuf::from("/empty"),
            photos: Vec::new(),
            manifest_dirty: false,
            had_manifest_on_disk: false,
            stale_exports_to_clean: Vec::new(),
        };
        s.adopt_opened_shoot(empty, None, false);
        assert!(s.active_photo().is_none());
        assert_eq!(s.mode(), Mode::Normal);

        s.handle_key_event(key("v"), ctx);
        assert!(s.grid_view());
        s.handle_key_event(key(":"), ctx);
        assert_eq!(s.mode(), Mode::Command);
    }

    #[test]
    fn sidebar_keyboard_navigation_paging_focus_and_toggling() {
        use crate::shoot::ShootCounts;
        use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

        let ctx = t0();
        let online_shoots: Vec<ShootSummary> = (0..25usize)
            .map(|i| ShootSummary {
                abs_path: PathBuf::from(format!("/lib/shoot_{i:02}")),
                rel_path: format!("shoot_{i:02}"),
                counts: ShootCounts::default(),
            })
            .collect();
        let drives = vec![
            LibraryDriveState {
                name: "Online".into(),
                root_path: PathBuf::from("/lib"),
                status: DriveStatus::Online,
                shoots: online_shoots,
            },
            LibraryDriveState {
                name: "Offline".into(),
                root_path: PathBuf::from("/offline"),
                status: DriveStatus::Offline,
                shoots: vec![ShootSummary {
                    abs_path: PathBuf::from("/offline/hidden"),
                    rel_path: "hidden".into(),
                    counts: ShootCounts::default(),
                }],
            },
        ];

        let mut s = UiSession::new(Config::default(), None, drives, true);
        assert!(s.sidebar_open() && s.sidebar_focused());
        assert_eq!(s.online_shoot_paths().len(), 25);
        // Online root starts expanded 1 level; row 0 is the root node, followed by shoot_00..shoot_24,
        // then the collapsed offline root node.
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
        );

        // j/k/gg/G navigation traverses visible tree rows (including collapsed offline root).
        s.handle_key_event(key("j"), ctx);
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_00")));
        s.handle_key_event(key("j"), ctx);
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_01")));
        s.handle_key_event(key("k"), ctx);
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_00")));
        s.handle_key_event(key("G"), ctx);
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::LibraryRoot(PathBuf::from("/offline")))
        );
        s.handle_key_event(key("g"), ctx);
        s.handle_key_event(key("g"), ctx);
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
        );

        // Ctrl+d / Ctrl+u half-page paging (default last_visible_rows = 20 -> step 10).
        s.handle_key_event(ctrl("d"), ctx);
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_09")));
        s.handle_key_event(ctrl("d"), ctx);
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_19")));
        s.handle_key_event(ctrl("u"), ctx);
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_09")));

        // Enter emits [FlushManifest, OpenTarget { hide_sidebar: true }].
        let enter_fx = s.handle_key_event(key("Enter"), ctx);
        assert_eq!(
            enter_fx.commands,
            vec![
                SessionCommand::FlushManifest,
                SessionCommand::OpenTarget {
                    path: PathBuf::from("/lib/shoot_09"),
                    hide_sidebar: true,
                },
            ]
        );
        let mut shoot_10 = make_shoot(vec![
            make_photo("A", true, Mark::Unmarked, EditParams::default()),
            make_photo("B", true, Mark::Unmarked, EditParams::default()),
        ]);
        shoot_10.root = PathBuf::from("/lib/shoot_09");
        s.adopt_opened_shoot(shoot_10, Some(0), true);
        assert!(!s.sidebar_open() && !s.sidebar_focused());

        // 'j' now moves photos in viewport.
        s.handle_key_event(key("j"), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "B");

        // Ctrl+w reopens and focuses hidden sidebar; 'l' opens keeping sidebar visible.
        s.handle_key_event(ctrl("w"), ctx);
        assert!(s.sidebar_open() && s.sidebar_focused());
        s.handle_key_event(key("k"), ctx);
        let l_fx = s.handle_key_event(key("l"), ctx);
        assert_eq!(
            l_fx.commands,
            vec![
                SessionCommand::FlushManifest,
                SessionCommand::OpenTarget {
                    path: PathBuf::from("/lib/shoot_08"),
                    hide_sidebar: false,
                },
            ]
        );
        let mut shoot_09 = make_shoot(vec![make_photo(
            "IMG_09",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        shoot_09.root = PathBuf::from("/lib/shoot_08");
        s.adopt_opened_shoot(shoot_09, Some(0), false);
        assert!(s.sidebar_open() && !s.sidebar_focused());

        // Tab focuses sidebar, Escape unfocuses keeping it open, 's' toggles it closed/open.
        s.handle_key_event(key("Tab"), ctx);
        assert!(s.sidebar_focused());
        s.handle_key_event(key("Escape"), ctx);
        assert!(s.sidebar_open() && !s.sidebar_focused());
        s.handle_key_event(key("s"), ctx);
        assert!(!s.sidebar_open() && !s.sidebar_focused());
        s.handle_key_event(key("s"), ctx);
        assert!(s.sidebar_open() && s.sidebar_focused());
    }

    #[test]
    fn interactive_commands_and_remapped_normal_and_crop_keymaps_drive_session() {
        let ctx = t0();
        let shoot = make_shoot(
            (0..4usize)
                .map(|i| {
                    make_photo(
                        &format!("IMG_{i}"),
                        true,
                        Mark::Unmarked,
                        EditParams::default(),
                    )
                })
                .collect(),
        );
        let mut cfg = Config::default();
        cfg.ux.auto_advance_on_mark = false;
        cfg.ux.keymap.insert("<C-n>".into(), ":next 2".into());
        cfg.ux.crop_keymap.insert("s".into(), "aspect 1:1".into());
        let mut s = UiSession::with_shoot(cfg, shoot);

        let run_cmd = |s: &mut UiSession, cmd: &str| {
            s.handle_key_event(key(":"), ctx);
            for ch in cmd.chars() {
                s.handle_key_event(key(&ch.to_string()), ctx);
            }
            s.handle_key_event(key("Enter"), ctx);
        };

        s.handle_key_event(ctrl("n"), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "IMG_2");

        run_cmd(&mut s, "keep");
        assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);

        run_cmd(&mut s, "sidebar show");
        assert!(s.sidebar_open() && s.sidebar_focused());

        run_cmd(&mut s, "sidebar hide");
        assert!(!s.sidebar_open() && !s.sidebar_focused());

        run_cmd(&mut s, "exposure +0.2");
        assert!((s.active_photo().unwrap().edit.exposure_ev - 0.2).abs() < 1e-4);

        s.handle_key_event(key("c"), ctx);
        assert_eq!(s.mode(), Mode::Crop);
        s.handle_key_event(key("s"), ctx);
        assert_eq!(
            s.active_photo().unwrap().edit.aspect,
            crate::model::AspectPreset::Ratio1x1
        );
    }

    #[test]
    fn crop_mode_transitions_with_unbound_c_and_escape_work_via_widgets() {
        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let shoot = make_shoot(vec![
            make_photo("IMG_1", true, Mark::Unmarked, EditParams::default()),
            make_photo("RAW_ONLY", false, Mark::Unmarked, EditParams::default()),
        ]);
        let mut cfg = Config::default();
        cfg.ux.keymap.insert("c".into(), "nop".into());
        cfg.ux.crop_keymap.insert("Escape".into(), "nop".into());
        let mut s = UiSession::with_shoot(cfg, shoot);

        s.apply_action(Action::ShowSidebar, ctx);
        assert!(s.sidebar_focused());
        s.apply_widget(WidgetEvent::EnterCropFromStatusBar, now);
        assert_eq!(s.mode(), Mode::Crop);
        assert!(!s.sidebar_focused());

        s.apply_widget(WidgetEvent::CloseCropToolbar, now);
        assert_eq!(s.mode(), Mode::Normal);

        // CloseCropToolbar preserves Command buffer and Normal pending leader chord.
        s.handle_key_event(key(":"), ctx);
        s.handle_key_event(key("o"), ctx);
        s.apply_widget(WidgetEvent::CloseCropToolbar, now);
        assert_eq!(s.mode(), Mode::Command);
        assert_eq!(s.command_buffer(), "o");

        s.apply_action(Action::ExitToNormal, ctx);
        s.handle_key_event(key(" "), ctx);
        assert_eq!(s.pending_sequence(), "<leader>");
        s.apply_widget(WidgetEvent::CloseCropToolbar, now);
        assert_eq!(s.pending_sequence(), "<leader>");
    }

    #[test]
    fn crop_aspect_cycles_from_active_photo_and_command_escape_preserves_sidebar_focus() {
        use crate::model::AspectPreset;

        let ctx = t0();
        let shoot = make_shoot(vec![
            make_photo("A", true, Mark::Unmarked, EditParams::default()),
            make_photo("B", true, Mark::Unmarked, EditParams::default()),
        ]);
        let mut s = UiSession::with_shoot(Config::default(), shoot);

        s.handle_key_event(key("c"), ctx);
        assert_eq!(s.mode(), Mode::Crop);
        for expected in [
            AspectPreset::Original,
            AspectPreset::Ratio4x5,
            AspectPreset::Ratio1x1,
            AspectPreset::Ratio4x3,
            AspectPreset::Ratio3x2,
            AspectPreset::Ratio16x9,
            AspectPreset::Free,
        ] {
            s.handle_key_event(key("c"), ctx);
            assert_eq!(s.active_photo().unwrap().edit.aspect, expected);
        }

        // Switching from A (16:9) to B (Free) starts cycling from B's Free.
        s.apply_action(Action::SetAspect(AspectPreset::Ratio16x9), ctx);
        s.apply_action(Action::MoveNext(1), ctx);
        assert_eq!(s.active_photo().unwrap().stem, "B");
        assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
        s.handle_key_event(key("c"), ctx);
        assert_eq!(
            s.active_photo().unwrap().edit.aspect,
            AspectPreset::Original
        );

        // After :crop reset, cycling restarts from Free -> Original.
        s.apply_action(Action::ResetCrop, ctx);
        assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
        s.handle_key_event(key("c"), ctx);
        assert_eq!(
            s.active_photo().unwrap().edit.aspect,
            AspectPreset::Original
        );

        // Escape in Command mode exits Command without dropping sidebar focus.
        s.handle_key_event(key("Escape"), ctx);
        assert_eq!(s.mode(), Mode::Normal);
        s.apply_action(Action::ShowSidebar, ctx);
        assert!(s.sidebar_focused());
        s.handle_key_event(key(":"), ctx);
        assert_eq!(s.mode(), Mode::Command);
        s.handle_key_event(key("Escape"), ctx);
        assert_eq!(s.mode(), Mode::Normal);
        assert!(s.sidebar_focused());
    }

    #[test]
    fn ingest_session_handles_open_replan_modal_escape_and_execute_guards() {
        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let mut cfg = Config::default();
        cfg.library_roots.push(crate::config::LibraryRoot {
            name: "Current".into(),
            path: PathBuf::from("/mnt/current"),
            ingest_default: true,
        });
        let mut s = UiSession::new(cfg, None, Vec::new(), true);

        let card = PathBuf::from("/mnt/sd");
        let fx_open = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);
        assert!(s.ingest_open());
        assert!(!s.sidebar_open());
        assert!(fx_open.commands.contains(&SessionCommand::OpenIngest {
            path: Some(card.clone()),
        }));

        let roots = vec![
            IngestTargetRoot {
                config_index: 0,
                name: "Archive".into(),
                path: PathBuf::from("/mnt/archive"),
                ingest_default: false,
            },
            IngestTargetRoot {
                config_index: 1,
                name: "Current".into(),
                path: PathBuf::from("/mnt/current"),
                ingest_default: true,
            },
        ];
        let scan = IngestScan {
            source_label: "sd".into(),
            source_root: Some(card.clone()),
            items: Vec::new(),
            video_count: 1,
            video_examples: vec!["CLIP.MOV".into()],
        };
        let fx_scan = s.adopt_ingest_scan(&card, Ok(scan), roots, BTreeMap::new(), now);
        assert_eq!(s.ingest().unwrap().selected_root_idx, Some(1));
        assert!(fx_scan.commands.contains(&SessionCommand::ReplanIngest {
            target_root_name: "Current".into(),
            target_root_path: PathBuf::from("/mnt/current"),
        }));

        // Switching target root emits ReplanIngest.
        let fx_switch = s.apply_widget(WidgetEvent::IngestSelectRoot(0), now);
        assert_eq!(s.ingest().unwrap().selected_root_idx, Some(0));
        assert!(fx_switch.commands.contains(&SessionCommand::ReplanIngest {
            target_root_name: "Archive".into(),
            target_root_path: PathBuf::from("/mnt/archive"),
        }));

        // Adopt an executable plan, open modal via :execute, close via Escape.
        s.adopt_ingest_plan(IngestPlan {
            target_root_name: "Archive".into(),
            target_root_path: PathBuf::from("/mnt/archive"),
            shoots: Vec::new(),
            total_items_to_copy: 1,
            total_files_to_copy: 1,
            total_bytes_to_copy: 100,
            available_bytes: Some(10_000),
            already_present_count: 0,
            excluded_handled_count: 0,
            selected_batch_count: None,
            target_mode: IngestTargetMode::ByDate,
            trash_skipped_count: 0,
            mtime_fallback_count: 0,
            renames: Vec::new(),
            video_count: 1,
            video_examples: vec!["CLIP.MOV".into()],
            refusals: Vec::new(),
        });
        let _ = s.apply_action(Action::Execute, ctx);
        assert!(s.ingest().unwrap().plan_modal_open);
        let _ = s.apply_action(Action::ExitToNormal, ctx);
        assert!(!s.ingest().unwrap().plan_modal_open);

        // Confirm starts ingest execution and queues the background batch.
        let _ = s.apply_widget(WidgetEvent::IngestOpenPlanModal, now);
        let fx_exec = s.apply_widget(WidgetEvent::IngestConfirmExecute, now);
        assert!(
            fx_exec
                .commands
                .iter()
                .any(|c| matches!(c, SessionCommand::EnqueueIngest { .. }))
        );
        s.record_ingest_job_enqueued(
            1,
            PathBuf::from("/card"),
            PathBuf::from("/mnt/archive"),
            vec![PathBuf::from("/mnt/archive/2026/2026-12-22")],
            vec!["dcim/100/img1".into()],
        );
        assert!(s.ingest_executing());

        // Quit still blocks while background ingest writes are pending, while IngestClose
        // and Reload are non-blocking.
        let fx_quit = s.apply_action(Action::Quit, ctx);
        assert!(fx_quit.commands.is_empty());
        let fx_reload = s.apply_action(Action::Reload, ctx);
        assert_eq!(fx_reload.commands, vec![SessionCommand::ReloadCurrent]);
        let _ = s.apply_widget(WidgetEvent::IngestClose, now);
        assert!(!s.ingest_open());
        assert!(s.ingest_executing());

        // Completion clears executing flag and triggers library scan + replan.
        let fx_done = s.adopt_ingest_completion(
            Ok(IngestSummary {
                shoots_touched: vec![PathBuf::from("/mnt/archive/2026/2026-12-22")],
                items_copied: 1,
                files_copied: 1,
                bytes_copied: 100,
                skipped_existing: 0,
                trash_skipped: 0,
                renamed: 0,
                manifests_written: 0,
                recorded_outcomes: Vec::new(),
                errors: Vec::new(),
            }),
            now,
        );
        assert!(!s.ingest_executing());
        assert!(fx_done.commands.contains(&SessionCommand::StartLibraryScan));

        // Quit succeeds now.
        let fx_quit_ok = s.apply_action(Action::Quit, ctx);
        assert!(fx_quit_ok.commands.contains(&SessionCommand::CloseWindow));
    }

    #[test]
    fn ingest_pre_culling_edits_raw_guard_replan_and_discard_confirmation() {
        use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
        let card = PathBuf::from("/mnt/sd");
        let _ = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);

        let scan = IngestScan {
            source_label: "SD".into(),
            source_root: Some(card.clone()),
            items: vec![
                IngestItem {
                    id: "dcim/100/a".into(),
                    rel_dir: PathBuf::from("DCIM/100"),
                    stem: "A".into(),
                    jpeg: Some(IngestFileRef {
                        path: card.join("DCIM/100/A.JPG"),
                        file_name: "A.JPG".into(),
                        size_bytes: 100,
                        mtime: None,
                    }),
                    raw: None,
                    capture_time: None,
                    date_source: IngestDateSource::FileMtime,
                    exif: Default::default(),
                    total_bytes: 100,
                    fingerprint: "fp-a".into(),
                },
                IngestItem {
                    id: "dcim/100/b_raw".into(),
                    rel_dir: PathBuf::from("DCIM/100"),
                    stem: "B_RAW".into(),
                    jpeg: None,
                    raw: Some(IngestFileRef {
                        path: card.join("DCIM/100/B_RAW.RAF"),
                        file_name: "B_RAW.RAF".into(),
                        size_bytes: 200,
                        mtime: None,
                    }),
                    capture_time: None,
                    date_source: IngestDateSource::FileMtime,
                    exif: Default::default(),
                    total_bytes: 200,
                    fingerprint: "fp-b".into(),
                },
                IngestItem {
                    id: "dcim/100/c".into(),
                    rel_dir: PathBuf::from("DCIM/100"),
                    stem: "C".into(),
                    jpeg: Some(IngestFileRef {
                        path: card.join("DCIM/100/C.JPG"),
                        file_name: "C.JPG".into(),
                        size_bytes: 100,
                        mtime: None,
                    }),
                    raw: None,
                    capture_time: None,
                    date_source: IngestDateSource::FileMtime,
                    exif: Default::default(),
                    total_bytes: 100,
                    fingerprint: "fp-c".into(),
                },
            ],
            video_count: 0,
            video_examples: Vec::new(),
        };
        let roots = vec![IngestTargetRoot {
            config_index: 0,
            name: "Main".into(),
            path: PathBuf::from("/mnt/main"),
            ingest_default: true,
        }];
        let fx_scan = s.adopt_ingest_scan(&card, Ok(scan), roots, BTreeMap::new(), now);
        assert!(fx_scan.cache.decode_window);
        assert!(fx_scan.cache.bump_decode_generation);
        assert_eq!(s.active_photo().unwrap().stem, "A");
        assert!(!s.ingest_has_unexecuted_changes());

        // Edit active JPEG (exposure + crop rotate), mark Keep (auto-advances to B_RAW).
        let _ = s.apply_action(Action::EnterCrop, ctx);
        assert_eq!(s.mode(), Mode::Crop);
        let _ = s.apply_action(Action::AdjustExposure(0.5), ctx);
        let _ = s.apply_action(Action::RotateCw, ctx);
        assert_eq!(s.active_photo().unwrap().edit.exposure_ev, 0.5);
        assert_eq!(s.active_photo().unwrap().edit.rotate_90, 1);
        let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert!(s.ingest_has_unexecuted_changes());
        assert!(s.take_dirty_manifest().is_none());
        assert!(s.last_edit_at().is_none());

        // Auto-advanced onto RAW-only photo -> Crop mode exited and editing blocked!
        assert_eq!(s.active_photo().unwrap().stem, "B_RAW");
        assert_eq!(s.mode(), Mode::Normal);
        let _ = s.apply_action(Action::EnterCrop, ctx);
        assert_eq!(s.mode(), Mode::Normal);
        let _ = s.apply_action(Action::AdjustExposure(1.0), ctx);
        assert!(s.active_photo().unwrap().edit.is_identity());
        let _ = s.apply_action(Action::AutoLevels, ctx);
        assert!(s.status_message().unwrap().contains("RAW-only"));

        // Mark B_RAW Trash and filter to Kept -> only A visible.
        let _ = s.apply_action(Action::SetMark(Mark::Trash), ctx);
        let _ = s.apply_action(Action::SetFilter(Filter::Kept), ctx);
        assert_eq!(s.filtered_indices(), vec![0]);
        assert_eq!(s.active_photo().unwrap().stem, "A");
        let _ = s.apply_action(Action::SetFilter(Filter::All), ctx);

        // Execute replans stale drafts and opens modal; stray mark key is blocked while modal open.
        let fx_plan = s.apply_action(Action::Execute, ctx);
        assert!(s.ingest().unwrap().plan_modal_open);
        assert!(fx_plan.commands.contains(&SessionCommand::ReplanIngest {
            target_root_name: "Main".into(),
            target_root_path: PathBuf::from("/mnt/main"),
        }));
        let _ = s.handle_key_event(key("x"), ctx);
        assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
        let _ = s.apply_action(Action::ExitToNormal, ctx);
        assert!(!s.ingest().unwrap().plan_modal_open);

        // Discard guard intercepts Close, Quit, OpenPath, and OpenIngest; Escape cancels.
        let _ = s.apply_widget(WidgetEvent::IngestClose, now);
        assert_eq!(
            s.ingest().unwrap().pending_discard,
            Some(PendingIngestDiscard::CloseIngest)
        );
        let _ = s.apply_action(Action::ExitToNormal, ctx);
        assert!(s.ingest().unwrap().pending_discard.is_none());
        assert!(s.ingest_open());

        let fx_quit = s.apply_action(Action::Quit, ctx);
        assert!(fx_quit.commands.is_empty());
        assert_eq!(
            s.ingest().unwrap().pending_discard,
            Some(PendingIngestDiscard::QuitApp)
        );
        let _ = s.apply_widget(WidgetEvent::IngestCancelDiscard, now);

        let fx_open = s.apply_action(Action::OpenPath(PathBuf::from("/other")), ctx);
        assert!(fx_open.commands.is_empty());
        assert!(matches!(
            s.ingest().unwrap().pending_discard,
            Some(PendingIngestDiscard::OpenShoot { .. })
        ));
        let fx_confirm = s.apply_widget(WidgetEvent::IngestConfirmDiscard, now);
        assert!(fx_confirm.commands.contains(&SessionCommand::OpenTarget {
            path: PathBuf::from("/other"),
            hide_sidebar: false,
        }));
    }

    #[test]
    fn ingest_hides_handled_items_reveals_on_toggle_and_allows_remarking_skipped_trash() {
        use crate::ingest::history::IngestHistoryEntry;
        use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
        let card = PathBuf::from("/mnt/sd");
        let _ = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);

        let make_item = |name: &str, fp: &str| IngestItem {
            id: format!("dcim/100/{}", name.to_ascii_lowercase()),
            rel_dir: PathBuf::from("DCIM/100"),
            stem: name.into(),
            jpeg: Some(IngestFileRef {
                path: card.join(format!("DCIM/100/{name}.JPG")),
                file_name: format!("{name}.JPG"),
                size_bytes: 100,
                mtime: None,
            }),
            raw: None,
            capture_time: None,
            date_source: IngestDateSource::FileMtime,
            exif: Default::default(),
            total_bytes: 100,
            fingerprint: fp.into(),
        };
        let scan = IngestScan {
            source_label: "SD".into(),
            source_root: Some(card.clone()),
            items: vec![
                make_item("OLD_COPY", "fp-1"),
                make_item("OLD_TRASH", "fp-2"),
                make_item("NEW_ONE", "fp-3"),
            ],
            video_count: 0,
            video_examples: Vec::new(),
        };
        let mut handled = BTreeMap::new();
        handled.insert("dcim/100/old_copy".into(), IngestDisposition::Copied);
        handled.insert("dcim/100/old_trash".into(), IngestDisposition::SkippedTrash);
        let roots = vec![IngestTargetRoot {
            config_index: 0,
            name: "Main".into(),
            path: PathBuf::from("/mnt/main"),
            ingest_default: true,
        }];
        let _ = s.adopt_ingest_scan(&card, Ok(scan), roots, handled, now);

        // Handled items are hidden by default; active photo lands directly on NEW_ONE.
        assert_eq!(s.filtered_indices(), vec![2]);
        assert_eq!(s.active_photo().unwrap().stem, "NEW_ONE");
        assert!(!s.ingest_has_unexecuted_changes());

        // Reveal toggle exposes all 3, with OLD_TRASH initialized as Mark::Trash (still clean!).
        let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
        assert_eq!(s.filtered_indices(), vec![0, 1, 2]);
        assert_eq!(s.ingest().unwrap().photos[1].mark, Mark::Trash);
        assert!(!s.ingest_has_unexecuted_changes());

        // User changes mind on OLD_TRASH -> marks Keep -> leaves excluded_item_ids() and dirties session!
        let _ = s.apply_widget(WidgetEvent::GridClickPhoto(1), now);
        let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert!(s.ingest_has_unexecuted_changes());
        assert!(
            !s.ingest()
                .unwrap()
                .excluded_item_ids()
                .contains("dcim/100/old_trash")
        );

        // Completion updates handled_dispositions so newly handled items hide when show_handled is false.
        let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
        let _ = s.adopt_ingest_completion(
            Ok(IngestSummary {
                shoots_touched: vec![PathBuf::from("/mnt/main/2026/2026-12-22")],
                items_copied: 1,
                files_copied: 1,
                bytes_copied: 100,
                skipped_existing: 0,
                trash_skipped: 0,
                renamed: 0,
                manifests_written: 0,
                recorded_outcomes: vec![(
                    "fp-2".into(),
                    IngestHistoryEntry {
                        disposition: IngestDisposition::Copied,
                        target_shoot: None,
                        resolved_stem: None,
                    },
                )],
                errors: Vec::new(),
            }),
            now,
        );
        assert!(!s.ingest_has_unexecuted_changes());
        assert_eq!(s.filtered_indices(), vec![2]);
    }

    #[test]
    fn ingest_batch_selection_range_and_named_shoot_commands() {
        use crate::ingest::history::IngestHistoryEntry;
        use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
        let card = PathBuf::from("/mnt/sd");
        let _ = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);

        let make_item = |name: &str, fp: &str| IngestItem {
            id: format!("dcim/100/{}", name.to_ascii_lowercase()),
            rel_dir: PathBuf::from("DCIM/100"),
            stem: name.into(),
            jpeg: Some(IngestFileRef {
                path: card.join(format!("DCIM/100/{name}.JPG")),
                file_name: format!("{name}.JPG"),
                size_bytes: 100,
                mtime: None,
            }),
            raw: None,
            capture_time: None,
            date_source: IngestDateSource::FileMtime,
            exif: Default::default(),
            total_bytes: 100,
            fingerprint: fp.into(),
        };
        let scan = IngestScan {
            source_label: "SD".into(),
            source_root: Some(card.clone()),
            items: vec![
                make_item("P1", "fp-1"),
                make_item("P2", "fp-2"),
                make_item("P3", "fp-3"),
                make_item("P4", "fp-4"),
            ],
            video_count: 0,
            video_examples: Vec::new(),
        };
        let roots = vec![IngestTargetRoot {
            config_index: 0,
            name: "Main".into(),
            path: PathBuf::from("/mnt/main"),
            ingest_default: true,
        }];
        let _ = s.adopt_ingest_scan(&card, Ok(scan), roots, BTreeMap::new(), now);

        // Toggle P1 with `m`, start range at P3 with `V`, move to P4 -> P1, P3, P4 selected.
        let _ = s.handle_key_event(key("m"), ctx);
        assert_eq!(s.ingest().unwrap().selected_count(), 1);
        let _ = s.apply_action(Action::MoveNext(2), ctx);
        let _ = s.handle_key_event(key("V"), ctx);
        assert!(s.ingest().unwrap().range_selection_active());
        let _ = s.apply_action(Action::MoveNext(1), ctx);
        assert_eq!(s.ingest().unwrap().selected_count(), 3);
        assert!(s.ingest().unwrap().is_selected("dcim/100/p1"));
        assert!(!s.ingest().unwrap().is_selected("dcim/100/p2"));
        assert!(s.ingest().unwrap().is_selected("dcim/100/p3"));
        assert!(s.ingest().unwrap().is_selected("dcim/100/p4"));

        // Escape clears range anchor first, then clears selection.
        let _ = s.apply_action(Action::ExitToNormal, ctx);
        assert!(!s.ingest().unwrap().range_selection_active());
        assert_eq!(s.ingest().unwrap().selected_count(), 3);
        let _ = s.apply_action(Action::ExitToNormal, ctx);
        assert_eq!(s.ingest().unwrap().selected_count(), 0);

        // Invalid Named Shoot slug surfaces error; valid slug replans cleanly.
        let _ = s.apply_action(Action::SetIngestNamedShoot(Some("../bad".into())), ctx);
        assert!(s.ingest().unwrap().slug_error.is_some());
        let fx_slug = s.apply_action(
            Action::SetIngestNamedShoot(Some("Lofoten Trip".into())),
            ctx,
        );
        assert_eq!(
            s.ingest().unwrap().target_mode,
            IngestTargetMode::NamedShoot {
                slug: "lofoten-trip".into(),
                anchor_date: None
            }
        );
        assert!(fx_slug.commands.contains(&SessionCommand::ReplanIngest {
            target_root_name: "Main".into(),
            target_root_path: PathBuf::from("/mnt/main"),
        }));

        // Mark P2 Keep (outside batch) and select P1 for batch completion -> P2 stays dirty!
        let _ = s.apply_action(Action::JumpFirst, ctx);
        let _ = s.handle_key_event(key("m"), ctx); // select P1
        let _ = s.apply_action(Action::MoveNext(1), ctx); // move to P2
        let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert!(s.ingest_has_unexecuted_changes());

        let _ = s.adopt_ingest_completion(
            Ok(IngestSummary {
                shoots_touched: vec![PathBuf::from("/mnt/main/2026/2026-12-22-lofoten-trip")],
                items_copied: 1,
                files_copied: 1,
                bytes_copied: 100,
                skipped_existing: 0,
                trash_skipped: 0,
                renamed: 0,
                manifests_written: 0,
                recorded_outcomes: vec![(
                    "fp-1".into(),
                    IngestHistoryEntry {
                        disposition: IngestDisposition::Copied,
                        target_shoot: None,
                        resolved_stem: None,
                    },
                )],
                errors: Vec::new(),
            }),
            now,
        );
        assert_eq!(s.ingest().unwrap().selected_count(), 0);
        // P2 still carries an un-executed Keep mark, so discard protection remains armed.
        assert!(s.ingest_has_unexecuted_changes());
        // Named Shoot slug stays set for incremental missed-frame merges.
        assert!(matches!(
            s.ingest().unwrap().target_mode,
            IngestTargetMode::NamedShoot { .. }
        ));

        let fx_clear = s.apply_action(Action::SetIngestNamedShoot(None), ctx);
        assert_eq!(s.ingest().unwrap().target_mode, IngestTargetMode::ByDate);
        assert!(fx_clear.commands.contains(&SessionCommand::ReplanIngest {
            target_root_name: "Main".into(),
            target_root_path: PathBuf::from("/mnt/main"),
        }));
    }

    #[test]
    fn sidebar_navigates_activates_refreshes_and_disconnects_ingest_sources() {
        use crate::config::LibraryRoot;
        use crate::shoot::library::ShootSummary;

        let ctx = t0();
        let mut cfg = Config::default();
        cfg.library_roots.push(LibraryRoot {
            name: "Main".into(),
            path: PathBuf::from("/lib"),
            ingest_default: false,
        });
        let drives = vec![LibraryDriveState {
            name: "Main".into(),
            root_path: PathBuf::from("/lib"),
            status: DriveStatus::Online,
            shoots: vec![ShootSummary {
                abs_path: PathBuf::from("/lib/shoot_a"),
                rel_path: "shoot_a".into(),
                counts: ShootCounts::default(),
            }],
        }];
        let mut s = UiSession::new(cfg, None, Vec::new(), true);
        let _ = s.adopt_detected_sources(vec![
            DetectedIngestSource {
                label: "EOS_DIGITAL".into(),
                root_path: PathBuf::from("/media/EOS_DIGITAL"),
                photo_count: 12,
                video_count: 1,
            },
            DetectedIngestSource {
                label: "FUJI_X100".into(),
                root_path: PathBuf::from("/media/FUJI_X100"),
                photo_count: 4,
                video_count: 0,
            },
        ]);
        let _ = s.adopt_library_scan(drives);

        // Initial selection lands on the first detected source and stays there when drives load.
        assert_eq!(
            s.sidebar_selected_source(),
            Some(Path::new("/media/EOS_DIGITAL"))
        );
        assert_eq!(s.sidebar_selected_path(), None);

        // j steps across sources, LibraryRoot("/lib"), and into online shoot_a.
        s.handle_key_event(key("j"), ctx);
        assert_eq!(
            s.sidebar_selected_source(),
            Some(Path::new("/media/FUJI_X100"))
        );
        s.handle_key_event(key("j"), ctx);
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
        );
        s.handle_key_event(key("j"), ctx);
        assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_a")));
        assert_eq!(s.sidebar_selected_source(), None);

        // k steps back up to LibraryRoot, then second source; Enter opens it via OpenIngest.
        s.handle_key_event(key("k"), ctx);
        s.handle_key_event(key("k"), ctx);
        let enter_fx = s.handle_key_event(key("Enter"), ctx);
        assert!(enter_fx.commands.contains(&SessionCommand::OpenIngest {
            path: Some(PathBuf::from("/media/FUJI_X100")),
        }));
        assert!(!s.sidebar_open());
        assert_eq!(
            s.ingest().and_then(|i| i.source_path.as_deref()),
            Some(Path::new("/media/FUJI_X100"))
        );

        // Re-focus sidebar and press 'r' to trigger source + library scan without rotating.
        s.apply_action(Action::SwitchFocus, ctx);
        assert!(s.sidebar_open() && s.sidebar_focused());
        let refresh_fx = s.handle_key_event(key("r"), ctx);
        assert!(
            refresh_fx
                .commands
                .contains(&SessionCommand::ScanIngestSources)
        );
        assert!(
            refresh_fx
                .commands
                .contains(&SessionCommand::StartLibraryScan)
        );

        // Disconnect all sources; stale source selection advances cleanly to the first tree row.
        let _ = s.adopt_detected_sources(Vec::new());
        assert_eq!(s.sidebar_selected_source(), None);
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
        );

        // Mouse/widget activation on a source emits OpenIngest as well.
        let w_fx = s.apply_widget(
            WidgetEvent::SidebarOpenIngestSource(PathBuf::from("/media/NEW_CARD")),
            ctx.now,
        );
        assert!(w_fx.commands.contains(&SessionCommand::OpenIngest {
            path: Some(PathBuf::from("/media/NEW_CARD")),
        }));
    }

    #[test]
    fn sidebar_tree_expand_collapse_vi_navigation_and_offline_notice() {
        use crate::shoot::library::ShootSummary;

        let ctx = t0();
        let drives = vec![
            LibraryDriveState {
                name: "Main".into(),
                root_path: PathBuf::from("/lib"),
                status: DriveStatus::Online,
                shoots: vec![
                    ShootSummary {
                        rel_path: "2020/2020-05-01".into(),
                        abs_path: PathBuf::from("/lib/2020/2020-05-01"),
                        counts: ShootCounts::default(),
                    },
                    ShootSummary {
                        rel_path: "2026/2026-12-22-lofoten".into(),
                        abs_path: PathBuf::from("/lib/2026/2026-12-22-lofoten"),
                        counts: ShootCounts {
                            total: 5,
                            unhandled: 3,
                            kept: 2,
                            rejected: 0,
                            trashed: 0,
                        },
                    },
                ],
            },
            LibraryDriveState {
                name: "Archive2019".into(),
                root_path: PathBuf::from("/archive2019"),
                status: DriveStatus::Offline,
                shoots: vec![ShootSummary {
                    rel_path: "2019/2019-08-01-alps".into(),
                    abs_path: PathBuf::from("/archive2019/2019/2019-08-01-alps"),
                    counts: ShootCounts {
                        total: 8,
                        unhandled: 0,
                        kept: 8,
                        rejected: 0,
                        trashed: 0,
                    },
                }],
            },
        ];

        let mut s = UiSession::new(Config::default(), None, drives, true);
        // Online root starts expanded one level (Main, 2020/, 2026/); offline root starts collapsed.
        assert_eq!(s.sidebar_tree_rows().len(), 4);

        // Move to 2026/, press 'l' to expand, 'l' again to drill into first child, 'l' to open keeping sidebar.
        s.handle_key_event(key("j"), ctx); // 2020/
        s.handle_key_event(key("j"), ctx); // 2026/
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::Directory {
                root_path: PathBuf::from("/lib"),
                rel_dir: "2026".into(),
            })
        );
        s.handle_key_event(key("l"), ctx); // expand 2026/
        assert_eq!(s.sidebar_tree_rows().len(), 5);
        s.handle_key_event(key("l"), ctx); // step into 2026-12-22-lofoten
        assert_eq!(
            s.sidebar_selected_path(),
            Some(Path::new("/lib/2026/2026-12-22-lofoten"))
        );

        // 'h' jumps to parent directory (2026/), second 'h' collapses 2026/.
        s.handle_key_event(key("h"), ctx);
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::Directory {
                root_path: PathBuf::from("/lib"),
                rel_dir: "2026".into(),
            })
        );
        s.handle_key_event(key("h"), ctx);
        assert_eq!(s.sidebar_tree_rows().len(), 4);

        // Jump to collapsed offline root, expand with Enter, expand 2019/, activate offline shoot.
        s.handle_key_event(key("G"), ctx);
        assert_eq!(
            s.sidebar_selected_target(),
            Some(&SidebarTarget::LibraryRoot(PathBuf::from("/archive2019")))
        );
        s.handle_key_event(key("Enter"), ctx); // expand Archive2019
        s.handle_key_event(key("j"), ctx); // 2019/
        s.handle_key_event(key("Enter"), ctx); // expand 2019/
        s.handle_key_event(key("j"), ctx); // 2019-08-01-alps
        let off_fx = s.handle_key_event(key("Enter"), ctx);
        assert!(off_fx.commands.contains(&SessionCommand::FlushManifest));
        assert!(
            !off_fx
                .commands
                .iter()
                .any(|c| matches!(c, SessionCommand::OpenTarget { .. }))
        );
        let notice = s
            .offline_shoot_notice()
            .expect("offline notice should be set");
        assert_eq!(notice.drive_name, "Archive2019");
        assert_eq!(
            notice.abs_path,
            PathBuf::from("/archive2019/2019/2019-08-01-alps")
        );
        assert!(!s.sidebar_open());
        let status = s.status_message().unwrap_or("");
        assert!(status.contains("Archive2019"), "status={status}");
        assert!(status.contains("offline"), "status={status}");
    }

    #[test]
    fn sidebar_fuzzy_jump_filters_navigates_and_expands_ancestors() {
        use crate::shoot::library::ShootSummary;

        let ctx = t0();
        let drives = vec![
            LibraryDriveState {
                name: "Main".into(),
                root_path: PathBuf::from("/lib"),
                status: DriveStatus::Online,
                shoots: vec![
                    ShootSummary {
                        rel_path: "2020/2020-05-01-city".into(),
                        abs_path: PathBuf::from("/lib/2020/2020-05-01-city"),
                        counts: ShootCounts::default(),
                    },
                    ShootSummary {
                        rel_path: "2026/2026-12-22-lofoten".into(),
                        abs_path: PathBuf::from("/lib/2026/2026-12-22-lofoten"),
                        counts: ShootCounts::default(),
                    },
                ],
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

        let mut s = UiSession::new(Config::default(), None, drives, false);
        assert!(!s.sidebar_open());

        // '/' opens sidebar in fuzzy filter mode.
        s.handle_key_event(key("/"), ctx);
        assert!(s.sidebar_open() && s.sidebar_filter_active());
        assert_eq!(s.sidebar_fuzzy_matches().len(), 3);

        // InputConsumption blocks widget key leakage while filtering.
        let cons = s.input_consumption(false, false);
        assert!(cons.should_filter());
        assert!(!cons.retain_key(KeyRetentionQuery {
            is_tab: true,
            ascii_char: None,
            ctrl: false,
            alt: false,
            shift: false,
            command: false,
        }));

        // Navigate matches with Ctrl+n / Down / Ctrl+p / Up.
        s.handle_key_event(ctrl("n"), ctx);
        assert_eq!(s.sidebar_filter_selected_idx(), 1);
        s.handle_key_event(key("Down"), ctx);
        assert_eq!(s.sidebar_filter_selected_idx(), 2);
        s.handle_key_event(ctrl("p"), ctx);
        assert_eq!(s.sidebar_filter_selected_idx(), 1);

        // Type "lof" and press Enter -> expands 2026/ and opens lofoten shoot.
        for ch in ["l", "o", "f"] {
            s.handle_key_event(key(ch), ctx);
        }
        assert_eq!(s.sidebar_filter_query(), "lof");
        assert_eq!(s.sidebar_fuzzy_matches().len(), 1);
        let fx = s.handle_key_event(key("Enter"), ctx);
        assert!(!s.sidebar_filter_active());
        assert!(fx.commands.contains(&SessionCommand::OpenTarget {
            path: PathBuf::from("/lib/2026/2026-12-22-lofoten"),
            hide_sidebar: true,
        }));
        assert!(s.sidebar_tree_rows().iter().any(|r| {
            r.target == SidebarTarget::Shoot(PathBuf::from("/lib/2026/2026-12-22-lofoten"))
        }));

        // ':jump alps' jumps directly to the offline shoot and sets offline notice.
        let off_fx = s.apply_action(Action::JumpShoot(Some("alps".into())), ctx);
        assert!(off_fx.repaint);
        assert_eq!(s.sidebar_fuzzy_matches().len(), 1);
        s.handle_key_event(key("Enter"), ctx);
        assert_eq!(
            s.offline_shoot_notice().map(|n| n.drive_name.as_str()),
            Some("Archive2019")
        );
        // Ancestors of the offline shoot were expanded automatically.
        assert!(s.sidebar_tree_rows().iter().any(|r| {
            r.target == SidebarTarget::Shoot(PathBuf::from("/archive2019/2019/2019-08-01-alps"))
        }));

        // Escape cancels filter without losing sidebar focus.
        s.handle_key_event(key("/"), ctx);
        s.handle_key_event(key("x"), ctx);
        s.handle_key_event(key("Escape"), ctx);
        assert!(s.sidebar_open() && s.sidebar_focused() && !s.sidebar_filter_active());
        assert_eq!(s.sidebar_filter_query(), "");
    }

    #[test]
    fn offline_shoot_supports_all_filters_and_blocks_all_mutations() {
        let ctx = t0();
        let notice = OfflineShootNotice {
            drive_name: "TravelSSD".into(),
            root_path: PathBuf::from("/mnt/travel"),
            rel_path: "2026/2026-12-22".into(),
            abs_path: PathBuf::from("/mnt/travel/2026/2026-12-22"),
            counts: ShootCounts {
                total: 4,
                unhandled: 1,
                kept: 1,
                rejected: 1,
                trashed: 1,
            },
        };
        let shoot = make_shoot(vec![
            make_photo("U", true, Mark::Unmarked, EditParams::default()),
            make_photo(
                "K",
                true,
                Mark::Keep,
                EditParams {
                    exposure_ev: 0.5,
                    ..Default::default()
                },
            ),
            make_photo("R", true, Mark::Reject, EditParams::default()),
            make_photo("T", true, Mark::Trash, EditParams::default()),
        ]);

        let mut s = UiSession::new(Config::default(), None, Vec::new(), true);
        let fx = s.adopt_offline_shoot(shoot, notice, true, ctx.now);
        assert!(fx.repaint);
        assert!(s.is_offline_read_only());
        assert!(!s.sidebar_open());
        assert_eq!(s.execute_pending_count(), 0);
        assert!(fx.cache.decode_window);
        assert!(!fx.cache.active_exif);

        // All 5 filters work offline.
        for (filter, expected_stem) in [
            (Filter::All, "U"),
            (Filter::Unhandled, "U"),
            (Filter::Kept, "K"),
            (Filter::Rejected, "R"),
            (Filter::Trash, "T"),
        ] {
            let f_fx = s.apply_action(Action::SetFilter(filter), ctx);
            assert!(!f_fx.cache.active_exif);
            assert_eq!(s.active_photo().unwrap().stem, expected_stem);
        }
        s.apply_action(Action::SetFilter(Filter::Kept), ctx);
        assert!((s.active_photo().unwrap().edit.exposure_ev - 0.5).abs() < 1e-4);

        // Every mutating operation is blocked with a clear message naming the disconnected root.
        let mutating_actions = [
            Action::SetMark(Mark::Trash),
            Action::AdjustExposure(0.2),
            Action::RotateCw,
            Action::AdjustStraighten(1.0),
            Action::AutoLevels,
            Action::ResetEdits,
            Action::EnterCrop,
            Action::Execute,
        ];
        for action in mutating_actions {
            let m_fx = s.apply_action(action, ctx);
            assert!(
                !m_fx.commands.contains(&SessionCommand::StartExecute),
                "execute must stay blocked offline"
            );
            assert!(
                !m_fx.commands.contains(&SessionCommand::ComputeAutoLevels),
                "auto levels must stay blocked offline"
            );
            let msg = s.status_message().unwrap_or("");
            assert!(msg.contains("TravelSSD"), "msg={msg}");
            assert!(msg.contains("read-only"), "msg={msg}");
        }
        assert_eq!(s.mode(), Mode::Normal);
        assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
        assert!((s.active_photo().unwrap().edit.exposure_ev - 0.5).abs() < 1e-4);
        assert!(!s.shoot().unwrap().manifest_dirty);
        assert!(s.take_dirty_manifest().is_none());

        s.apply_widget(
            WidgetEvent::SetEdit(EditParams {
                exposure_ev: 2.0,
                ..Default::default()
            }),
            ctx.now,
        );
        assert!((s.active_photo().unwrap().edit.exposure_ev - 0.5).abs() < 1e-4);
    }

    #[test]
    fn cache_drive_and_cache_prune_commands_resolve_and_report_status() {
        let ctx = t0();
        let drives = vec![
            LibraryDriveState {
                name: "OnlineA".into(),
                root_path: PathBuf::from("/mnt/a"),
                status: DriveStatus::Online,
                shoots: Vec::new(),
            },
            LibraryDriveState {
                name: "OfflineB".into(),
                root_path: PathBuf::from("/mnt/b"),
                status: DriveStatus::Offline,
                shoots: Vec::new(),
            },
        ];
        let mut s = UiSession::new(Config::default(), None, drives, true);

        // Explicit offline drive rejected with clear message.
        let fx_off = s.apply_action(Action::CacheDrive(Some("OfflineB".into())), ctx);
        assert!(fx_off.commands.is_empty());
        assert!(s.status_message().unwrap_or("").contains("offline"));

        // Contextual :cache-drive resolves to selected online root.
        let fx_on = s.apply_action(Action::CacheDrive(None), ctx);
        assert_eq!(
            fx_on.commands,
            vec![SessionCommand::StartDriveCache {
                drive_name: "OnlineA".into(),
                root_path: PathBuf::from("/mnt/a"),
            }]
        );
        assert_eq!(s.drive_cache_in_flight(), Some(Path::new("/mnt/a")));

        // Second request while in flight is rejected cleanly.
        let fx_busy = s.apply_action(Action::CacheDrive(Some("OnlineA".into())), ctx);
        assert!(fx_busy.commands.is_empty());
        assert!(
            s.status_message()
                .unwrap_or("")
                .contains("already in progress")
        );

        // Progress + completion update status and clear in-flight flag.
        let _ = s.update_drive_cache_progress(
            DriveCacheProgress {
                drive_name: "OnlineA".into(),
                root_path: PathBuf::from("/mnt/a"),
                shoots_completed: 1,
                shoots_total: 3,
                current_shoot: "2026/2026-01-01".into(),
            },
            ctx.now,
        );
        assert!(s.status_message().unwrap_or("").contains("2/3"));
        let _ = s.adopt_drive_cache_completion(
            Ok(DriveCacheSummary {
                drive_name: "OnlineA".into(),
                root_path: PathBuf::from("/mnt/a"),
                shoots_indexed: 3,
                generated: 10,
                reused: 2,
                failed: 0,
            }),
            ctx.now,
        );
        assert!(s.drive_cache_in_flight().is_none());
        assert!(s.status_message().unwrap_or("").contains("10 new"));

        // :cache-prune emits PruneOfflineCache and reports reclaimed summary.
        let fx_prune = s.apply_action(Action::CachePrune(CachePruneMode::All), ctx);
        assert_eq!(
            fx_prune.commands,
            vec![SessionCommand::PruneOfflineCache {
                mode: CachePruneMode::All
            }]
        );
        let _ = s.adopt_cache_prune_result(
            CachePruneMode::All,
            PruneSummary {
                shoots_removed: 2,
                previews_removed: 8,
                bytes_reclaimed: 2048,
            },
            ctx.now,
        );
        assert!(s.status_message().unwrap_or("").contains("2.0 KB"));
    }

    #[test]
    fn fifo_ingest_enqueue_hides_locks_resets_slug_and_restores_on_cancel_or_error() {
        use crate::ingest::plan::{PlannedIngestItem, PlannedIngestShoot};
        use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
        let _ = s.apply_action(Action::OpenIngest(Some(PathBuf::from("/card"))), ctx);

        let make_item = |id: &str, stem: &str, fp: &str| IngestItem {
            id: id.into(),
            rel_dir: PathBuf::from("DCIM/100"),
            stem: stem.into(),
            jpeg: Some(IngestFileRef {
                path: PathBuf::from(format!("/card/DCIM/100/{stem}.JPG")),
                file_name: format!("{stem}.JPG"),
                size_bytes: 100,
                mtime: None,
            }),
            raw: None,
            capture_time: None,
            date_source: IngestDateSource::Exif,
            exif: ExifSummary::default(),
            total_bytes: 100,
            fingerprint: fp.into(),
        };
        let scan = IngestScan {
            source_label: "CARD".into(),
            source_root: Some(PathBuf::from("/card")),
            items: vec![
                make_item("dcim/100/a", "A", "fp_a"),
                make_item("dcim/100/b", "B", "fp_b"),
                make_item("dcim/100/c", "C", "fp_c"),
            ],
            video_count: 0,
            video_examples: Vec::new(),
        };
        let _ = s.adopt_ingest_scan(
            Path::new("/card"),
            Ok(scan),
            vec![IngestTargetRoot {
                config_index: 0,
                name: "Main".into(),
                path: PathBuf::from("/mnt/main"),
                ingest_default: true,
            }],
            BTreeMap::new(),
            now,
        );

        // Toggle Grid, set Named Shoot slug, select A and B, and confirm batch 1.
        let _ = s.apply_action(Action::ToggleGrid, ctx);
        let _ = s.apply_action(Action::SetIngestNamedShoot(Some("trip".into())), ctx);
        s.adopt_ingest_plan(IngestPlan {
            target_root_name: "Main".into(),
            target_root_path: PathBuf::from("/mnt/main"),
            shoots: vec![PlannedIngestShoot {
                shoot_rel_path: "2026/2026-12-22-trip".into(),
                shoot_abs_path: PathBuf::from("/mnt/main/2026/2026-12-22-trip"),
                items: vec!["dcim/100/a", "dcim/100/b"]
                    .into_iter()
                    .enumerate()
                    .map(|(i, id)| PlannedIngestItem {
                        item_id: id.into(),
                        fingerprint: if i == 0 { "fp_a".into() } else { "fp_b".into() },
                        original_stem: if i == 0 { "A".into() } else { "B".into() },
                        resolved_stem: if i == 0 { "A".into() } else { "B".into() },
                        slot: FolderSlot::Root,
                        mark: Mark::Unmarked,
                        edit: EditParams::default(),
                        capture_time: None,
                        exif: ExifSummary::default(),
                        date_source: IngestDateSource::Exif,
                        files_to_copy: Vec::new(),
                        already_present: false,
                        skipped_trash: false,
                    })
                    .collect(),
                root_slot_count: 2,
                selected_slot_count: 0,
                rejected_slot_count: 0,
                trash_skipped_count: 0,
                already_present_count: 0,
                will_write_manifest: false,
            }],
            total_items_to_copy: 2,
            total_files_to_copy: 2,
            total_bytes_to_copy: 200,
            available_bytes: Some(100_000),
            already_present_count: 0,
            excluded_handled_count: 0,
            selected_batch_count: Some(2),
            target_mode: IngestTargetMode::NamedShoot {
                slug: "trip".into(),
                anchor_date: None,
            },
            trash_skipped_count: 0,
            mtime_fallback_count: 0,
            renames: Vec::new(),
            video_count: 0,
            video_examples: Vec::new(),
            refusals: Vec::new(),
        });

        let fx_enq = s.apply_widget(WidgetEvent::IngestConfirmExecute, now);
        assert!(
            fx_enq
                .commands
                .iter()
                .any(|c| matches!(c, SessionCommand::EnqueueIngest { .. }))
        );
        // Slug resets to ByDate, selection clears, Grid mode is preserved, and A & B hide immediately.
        assert!(s.grid_view());
        let ing = s.ingest().unwrap();
        assert_eq!(ing.target_mode, IngestTargetMode::ByDate);
        assert!(ing.slug_input.is_empty());
        assert_eq!(ing.selected_count(), 0);
        assert_eq!(s.filtered_indices(), vec![2]); // only C visible

        s.record_ingest_job_enqueued(
            1,
            PathBuf::from("/card"),
            PathBuf::from("/mnt/main"),
            vec![PathBuf::from("/mnt/main/2026/2026-12-22-trip")],
            vec!["dcim/100/a".into(), "dcim/100/b".into()],
        );
        s.mark_ingest_job_started(1);
        assert_eq!(
            s.ingest().unwrap().in_flight_state_for("dcim/100/a"),
            Some(IngestItemQueueState::Ingesting)
        );

        // With Show handled ON, A is visible but locked against mark/edit/select.
        let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
        assert_eq!(s.filtered_indices(), vec![0, 1, 2]);
        let _ = s.apply_widget(WidgetEvent::GridClickPhoto(0), now);
        let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
        let _ = s.apply_action(Action::AdjustExposure(0.5), ctx);
        let _ = s.apply_action(Action::ToggleSelect, ctx);
        assert_eq!(s.ingest().unwrap().photos[0].mark, Mark::Unmarked);
        assert!(s.ingest().unwrap().photos[0].edit.is_identity());
        assert_eq!(s.ingest().unwrap().selected_count(), 0);

        // Partial completion: A succeeds, B fails -> B restores to un-ingested view; post-ingest cache enqueued.
        let fx_done = s.adopt_ingest_job_completion(
            Some(1),
            PathBuf::from("/mnt/main"),
            &["dcim/100/a".into(), "dcim/100/b".into()],
            Ok(IngestSummary {
                shoots_touched: vec![PathBuf::from("/mnt/main/2026/2026-12-22-trip")],
                items_copied: 1,
                files_copied: 1,
                bytes_copied: 100,
                skipped_existing: 0,
                trash_skipped: 0,
                renamed: 0,
                manifests_written: 0,
                recorded_outcomes: vec![(
                    "fp_a".into(),
                    crate::ingest::history::IngestHistoryEntry {
                        disposition: IngestDisposition::Copied,
                        target_shoot: Some(PathBuf::from("/mnt/main/2026/2026-12-22-trip")),
                        resolved_stem: Some("A".into()),
                    },
                )],
                errors: vec!["B failed".into()],
            }),
            now,
        );
        assert!(
            fx_done
                .commands
                .iter()
                .any(|c| matches!(c, SessionCommand::EnqueuePostIngestCache { .. }))
        );
        let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
        assert_eq!(s.filtered_indices(), vec![1, 2]); // B restored alongside C

        // Cancelling a queued batch restores its items immediately.
        s.record_ingest_job_enqueued(
            2,
            PathBuf::from("/card"),
            PathBuf::from("/mnt/main"),
            Vec::new(),
            vec!["dcim/100/c".into()],
        );
        s.ingest
            .as_mut()
            .unwrap()
            .in_flight_items
            .insert("dcim/100/c".into(), IngestItemQueueState::Queued);
        assert_eq!(s.filtered_indices(), vec![1]);
        let _ = s.adopt_ingest_job_cancelled(2, &["dcim/100/c".into()], "Cancelled", now);
        assert_eq!(s.filtered_indices(), vec![1, 2]);
    }

    #[test]
    fn non_blocking_navigation_busy_shoots_execute_adoption_and_quit_guards() {
        let now = Instant::now();
        let ctx = SessionCtx::at(now);
        let shoot_a_root = PathBuf::from("/lib/2026/shoot-a");
        let shoot_b_root = PathBuf::from("/lib/2026/shoot-b");
        let shoot_c_root = PathBuf::from("/lib/2026/shoot-c");
        let mut shoot_a = make_shoot(vec![make_photo(
            "A1",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        shoot_a.root = shoot_a_root.clone();
        let mut shoot_b = make_shoot(vec![make_photo(
            "B1",
            true,
            Mark::Unmarked,
            EditParams::default(),
        )]);
        shoot_b.root = shoot_b_root.clone();

        let mut cfg = Config::default();
        cfg.library_roots.push(crate::config::LibraryRoot {
            name: "Main".into(),
            path: PathBuf::from("/lib"),
            ingest_default: true,
        });
        let mut s = UiSession::with_shoot(cfg, shoot_a.clone());

        // Start :execute on shoot-a -> shoot-a is read-only and busy.
        s.record_execute_job_enqueued(10, shoot_a_root.clone());
        assert!(s.active_shoot_executing());
        assert_eq!(
            s.busy_shoot_kind(&shoot_a_root),
            Some(BusyShootKind::Executing)
        );
        let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert_eq!(s.active_photo().unwrap().mark, Mark::Unmarked);

        // Switching to shoot-b succeeds non-blockingly!
        let fx_open_b = s.apply_widget(WidgetEvent::SidebarOpenShoot(shoot_b_root.clone()), now);
        assert!(fx_open_b.commands.iter().any(|c| matches!(
            c,
            SessionCommand::OpenTarget { path, .. } if path == &shoot_b_root
        )));
        s.adopt_opened_shoot(shoot_b.clone(), Some(0), false);
        assert!(!s.active_shoot_executing());
        // Marks/edits and queuing :execute on shoot-b all succeed while shoot-a runs.
        let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
        assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
        let fx_exec_b = s.apply_action(Action::Execute, ctx);
        assert!(fx_exec_b.commands.contains(&SessionCommand::StartExecute));
        s.record_execute_job_enqueued(11, shoot_b_root.clone());

        // Attempting to re-open busy shoot-a is refused with a non-blocking status message.
        let fx_open_a = s.apply_widget(WidgetEvent::SidebarOpenShoot(shoot_a_root.clone()), now);
        assert!(fx_open_a.commands.is_empty());
        assert!(s.status_message().is_some_and(|m| m.contains("executing")));

        // Completing shoot-a while viewing shoot-b leaves shoot-b untouched and triggers library scan.
        let fx_done_a = s.adopt_execute_job_completion(
            Some(10),
            ExecuteCompletion::Succeeded {
                shoot: shoot_a,
                summary: ExecuteSummary::default(),
            },
            now,
        );
        assert_eq!(s.shoot().unwrap().root, shoot_b_root);
        assert!(
            fx_done_a
                .commands
                .contains(&SessionCommand::StartLibraryScan)
        );
        assert!(s.active_shoot_executing()); // shoot-b still executing

        // Completing shoot-b while viewing shoot-b adopts updated shoot seamlessly.
        let mut shoot_b_after = shoot_b.clone();
        shoot_b_after.photos[0].mark = Mark::Keep;
        let _ = s.adopt_execute_job_completion(
            Some(11),
            ExecuteCompletion::Succeeded {
                shoot: shoot_b_after,
                summary: ExecuteSummary::default(),
            },
            now,
        );
        assert!(!s.execute_in_flight());
        assert_eq!(s.shoot().unwrap().photos[0].mark, Mark::Keep);

        // Ingest targeting shoot-c greys/refuses shoot-c, allows shoot-b, and blocks Quit.
        s.record_ingest_job_enqueued(
            20,
            PathBuf::from("/card"),
            PathBuf::from("/lib"),
            vec![shoot_c_root.clone()],
            vec!["dcim/100/x".into()],
        );
        assert_eq!(
            s.busy_shoot_kind(&shoot_c_root),
            Some(BusyShootKind::Ingesting)
        );
        let fx_open_c = s.apply_widget(WidgetEvent::SidebarOpenShoot(shoot_c_root), now);
        assert!(fx_open_c.commands.is_empty());
        assert!(s.status_message().is_some_and(|m| m.contains("ingested")));
        let fx_quit_ing = s.apply_action(Action::Quit, ctx);
        assert!(fx_quit_ing.commands.is_empty());

        // Clearing pending writes allows Quit immediately even if a disposable cache job is running.
        let _ = s.adopt_ingest_job_cancelled(20, &["dcim/100/x".into()], "Cancelled", now);
        s.drive_cache_in_flight = Some(PathBuf::from("/lib"));
        let fx_quit_cache = s.apply_action(Action::Quit, ctx);
        assert!(
            fx_quit_cache
                .commands
                .contains(&SessionCommand::CloseWindow)
        );
    }

    #[test]
    fn hud_summaries_auto_fade_clean_cache_stack_writes_and_dismiss_via_escape_or_continue() {
        let t0 = Instant::now();
        let ctx = SessionCtx::at(t0);
        let mut s = UiSession::new(Config::default(), None, Vec::new(), false);

        // Clean cache summaries auto-fade after CACHE_SUMMARY_TTL; failed cache stays.
        let _ = s.adopt_shoot_cache_completion(
            "Caching s1".into(),
            ShootCacheSummary {
                shoots_cached: 1,
                generated: 2,
                reused: 0,
                failed: 0,
                cancelled: false,
            },
            t0,
        );
        let _ = s.adopt_drive_cache_completion(
            Ok(DriveCacheSummary {
                drive_name: "Main".into(),
                root_path: PathBuf::from("/lib"),
                shoots_indexed: 1,
                generated: 1,
                reused: 0,
                failed: 1,
            }),
            t0,
        );
        assert_eq!(s.job_summaries().len(), 2);
        let fx_tick = s.tick(t0 + CACHE_SUMMARY_TTL);
        assert!(fx_tick.repaint);
        assert_eq!(s.job_summaries().len(), 1); // failed drive cache persists

        // Write summaries (Ingest & Execute) stack without auto-fading.
        let _ = s.adopt_ingest_job_completion(
            None,
            PathBuf::from("/lib"),
            &[],
            Ok(IngestSummary::default()),
            t0,
        );
        let _ = s.adopt_execute_job_completion(
            None,
            ExecuteCompletion::Succeeded {
                shoot: make_shoot(Vec::new()),
                summary: ExecuteSummary::default(),
            },
            t0,
        );
        assert_eq!(s.job_summaries().len(), 3);
        let _ = s.tick(t0 + CACHE_SUMMARY_TTL + Duration::from_secs(60));
        assert_eq!(s.job_summaries().len(), 3);

        // Continue browsing dismisses only the targeted ingest summary card.
        let ing_id = s
            .job_summaries()
            .iter()
            .find(|c| matches!(c.payload, JobSummaryPayload::Ingest { .. }))
            .unwrap()
            .id;
        let _ = s.apply_widget(WidgetEvent::IngestContinueBrowsing(ing_id), t0);
        assert_eq!(s.job_summaries().len(), 2);

        // Esc in normal viewport dismisses remaining stacked summaries.
        let fx_esc = s.apply_action(Action::ExitToNormal, ctx);
        assert!(fx_esc.repaint);
        assert!(s.job_summaries().is_empty());
    }
}
