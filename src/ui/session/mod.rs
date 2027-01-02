mod history;
mod ingest;
mod jobs;
mod shoot;
mod sidebar;

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::histogram::HistogramMode;
use crate::ingest::detect::DetectedIngestSource;
use crate::ingest::execute::IngestProgress;
use crate::ingest::plan::{IngestPlan, IngestTargetMode};
use crate::model::{
    EditParams, apply_aspect_preset, apply_rotate_90_step, clamp_crop_to_rotated_bounds,
    rotated_aspect,
};
use crate::shoot::library::LibraryDriveState;
use crate::shoot::offline_cache::CachePruneMode;
use crate::shoot::{PhotoItem, ReadOnlyGallery, Shoot, ShootCounts};

use self::history::{CoalesceKey, UndoHistory};
use self::ingest::PendingIngestBatch;
pub use self::ingest::{IngestSessionState, PendingIngestDiscard};
use self::jobs::ExecuteUiState;
pub use self::jobs::{
    BusyShootKind, ExecuteCompletion, HudSummaryId, JobSummaryCard, JobSummaryPayload,
};
use self::shoot::round_ev;
use self::sidebar::SidebarState;
use super::jobs::{IngestItemQueueState, JobId};
use super::keymap::{Action, Filter, GalleryTarget, KeyEvent, KeyRouter, Mode};
pub use super::sidebar_tree::{FuzzyShootMatch, SidebarRowKind, SidebarTarget, SidebarTreeRow};

const ZOOM_PAN_STEP: f32 = 0.08;
pub const AUTO_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);
pub const STATUS_MSG_TTL: Duration = Duration::from_secs(5);
pub const EXECUTE_TOAST_TTL: Duration = Duration::from_secs(3);
pub const CACHE_SUMMARY_TTL: Duration = Duration::from_secs(4);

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
    ScanMtpStorage {
        source_path: PathBuf,
        storage_id: u64,
    },
    ReleaseGvfsAndRetryIngest {
        source_path: PathBuf,
        gvfs_uris: Vec<String>,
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
    SelectShootView,
    SelectGallery(String),
    SetStraightenDragging(bool),
    CloseCropToolbar,
    ToggleHistogramMode,
    RequestAutoLevels,
    CloseHistogram,
    SetEdit(EditParams),
    EndEditDrag,
    IngestSelectRoot(usize),
    IngestSelectMtpStorage(u64),
    IngestReleaseGvfsAndRetry,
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
        let wants_ctrl = if query.shift {
            query
                .ascii_char
                .is_some_and(|ch| self.key_router.wants_ctrl_shift_key(self.mode, ch))
        } else {
            query
                .ascii_char
                .is_some_and(|ch| self.key_router.wants_ctrl_key(self.mode, ch))
        };
        if self.consume_ctrl && query.ctrl && !query.alt && wants_ctrl {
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

/// Pure, in-process UI session owning the active `Shoot`, `Mode`, `Filter`, focus arbitration,
/// sidebar/grid/help/histogram toggle state, and stateless-mode `KeyRouter`.
pub struct UiSession {
    config: Config,
    config_error: Option<String>,
    drives: Vec<LibraryDriveState>,
    detected_sources: Vec<DetectedIngestSource>,
    shoot: Option<Shoot>,
    galleries: Vec<ReadOnlyGallery>,
    active_gallery: Option<String>,
    gallery_active_indices: HashMap<String, usize>,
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
    shoot_history: UndoHistory,
    ingest_history: UndoHistory,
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
            galleries: Vec::new(),
            active_gallery: None,
            gallery_active_indices: HashMap::new(),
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
            shoot_history: UndoHistory::new(),
            ingest_history: UndoHistory::new(),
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

    pub fn library_scanning(&self) -> bool {
        self.library_scanning
    }

    pub fn galleries(&self) -> &[ReadOnlyGallery] {
        &self.galleries
    }

    pub fn active_gallery(&self) -> Option<&ReadOnlyGallery> {
        let rel = self.active_gallery.as_deref()?;
        self.galleries.iter().find(|g| g.rel_path == rel)
    }

    pub fn active_gallery_rel_path(&self) -> Option<&str> {
        self.active_gallery.as_deref()
    }

    pub fn is_gallery_open(&self) -> bool {
        self.ingest.is_none() && self.active_gallery().is_some()
    }

    pub fn is_view_read_only(&self) -> bool {
        self.is_offline_read_only() || self.is_gallery_open()
    }

    pub fn can_undo(&self) -> bool {
        if self.is_view_read_only() || self.active_shoot_executing() {
            return false;
        }
        self.active_history().undo_len() > 0
    }

    pub fn can_redo(&self) -> bool {
        if self.is_view_read_only() || self.active_shoot_executing() {
            return false;
        }
        self.active_history().redo_len() > 0
    }

    fn active_history(&self) -> &UndoHistory {
        if self.ingest.is_some() {
            &self.ingest_history
        } else {
            &self.shoot_history
        }
    }

    fn active_history_mut(&mut self) -> &mut UndoHistory {
        if self.ingest.is_some() {
            &mut self.ingest_history
        } else {
            &mut self.shoot_history
        }
    }

    pub fn active_photos(&self) -> Option<&[PhotoItem]> {
        if let Some(ing) = &self.ingest {
            Some(ing.photos.as_slice())
        } else if let Some(gallery) = self.active_gallery() {
            Some(gallery.photos.as_slice())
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
        } else if let Some(gallery) = self.active_gallery() {
            if gallery.photos.is_empty() {
                None
            } else {
                let saved = self
                    .gallery_active_indices
                    .get(&gallery.rel_path)
                    .copied()
                    .unwrap_or(0);
                Some(saved.min(gallery.photos.len() - 1))
            }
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
                if let Some(msg) = self.readonly_status("edit") {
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
                if self.is_gallery_open() {
                    self.set_status(
                        "Filters apply only to Shoot view — switch to Shoot (<leader>g)",
                        ctx.now,
                    );
                } else {
                    self.apply_filter(filter, &mut effects);
                }
            }
            Action::CycleFilter => {
                if self.is_gallery_open() {
                    self.set_status(
                        "Filters apply only to Shoot view — switch to Shoot (<leader>g)",
                        ctx.now,
                    );
                } else {
                    let next = match self.filter {
                        Filter::All => Filter::Unhandled,
                        Filter::Unhandled => Filter::Kept,
                        Filter::Kept => Filter::Rejected,
                        Filter::Rejected => Filter::Trash,
                        Filter::Trash => Filter::All,
                    };
                    self.apply_filter(next, &mut effects);
                }
            }
            Action::SwitchGallery(target) => {
                self.switch_gallery(target, ctx.now, &mut effects);
            }
            Action::Variant(variant_action) => {
                self.handle_variant_action(variant_action, ctx.now, &mut effects);
            }
            Action::Undo(n) => {
                self.perform_undo(n, ctx.now, &mut effects);
            }
            Action::Redo(n) => {
                self.perform_redo(n, ctx.now, &mut effects);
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
                    self.mutate_active_edit(ctx, "Rotate CW", None, |edit, dims| {
                        apply_rotate_90_step(edit, 1, dims);
                    });
                }
            }
            Action::RotateCcw => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, "Rotate CCW", None, |edit, dims| {
                        apply_rotate_90_step(edit, 3, dims);
                    });
                }
            }
            Action::AdjustExposure(delta) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(
                        ctx,
                        "Exposure",
                        Some(CoalesceKey::Exposure),
                        |edit, _| {
                            edit.exposure_ev = round_ev(edit.exposure_ev + delta);
                        },
                    );
                }
            }
            Action::AdjustStraighten(delta) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(
                        ctx,
                        "Straighten",
                        Some(CoalesceKey::Straighten),
                        |edit, dims| {
                            edit.straighten_deg = ((edit.straighten_deg + delta) * 10.0)
                                .round()
                                .clamp(-150.0, 150.0)
                                / 10.0;
                            let rot_a = rotated_aspect(dims, edit.rotate_90);
                            edit.crop =
                                clamp_crop_to_rotated_bounds(edit.crop, rot_a, edit.straighten_deg);
                        },
                    );
                }
            }
            Action::AdjustBlackPoint(delta) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(
                        ctx,
                        "Black point",
                        Some(CoalesceKey::BlackPoint),
                        |edit, _| {
                            let next =
                                (i16::from(edit.black_level_u8()) + delta).clamp(0, 254) as u8;
                            edit.set_black_level_u8(next);
                        },
                    );
                }
            }
            Action::SetBlackPoint(val) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(
                        ctx,
                        "Black point",
                        Some(CoalesceKey::BlackPoint),
                        |edit, _| {
                            edit.set_black_level_u8(val);
                        },
                    );
                }
            }
            Action::AdjustWhitePoint(delta) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(
                        ctx,
                        "White point",
                        Some(CoalesceKey::WhitePoint),
                        |edit, _| {
                            let next =
                                (i16::from(edit.white_level_u8()) + delta).clamp(1, 255) as u8;
                            edit.set_white_level_u8(next);
                        },
                    );
                }
            }
            Action::SetWhitePoint(val) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(
                        ctx,
                        "White point",
                        Some(CoalesceKey::WhitePoint),
                        |edit, _| {
                            edit.set_white_level_u8(val);
                        },
                    );
                }
            }
            Action::AutoLevels => {
                if focus != FocusOwner::Sidebar {
                    self.request_auto_levels(ctx.now, &mut effects);
                }
            }
            Action::ResetLevels => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, "Reset levels", None, |edit, _| {
                        edit.reset_levels();
                    });
                }
            }
            Action::SetAspect(preset) => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, "Aspect", None, |edit, dims| {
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
                    self.mutate_active_edit(ctx, "Aspect", None, |edit, dims| {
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
                    self.mutate_active_edit(ctx, "Flip aspect", None, |edit, dims| {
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
                    self.mutate_active_edit(ctx, "Reset crop", None, |edit, _| edit.reset_crop());
                }
            }
            Action::ResetEdits => {
                if focus != FocusOwner::Sidebar {
                    self.mutate_active_edit(ctx, "Reset edits", None, |edit, _| edit.reset());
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
                self.active_history_mut().seal_top();
                self.sidebar.focused = false;
                if let Some(ing) = &mut self.ingest {
                    ing.active_idx = Some(idx);
                    self.update_ingest_range_selection();
                    self.exit_crop_if_uneditable();
                    effects.cache.decode_window = true;
                } else {
                    self.set_active_idx_raw(Some(idx));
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
            WidgetEvent::SelectShootView => {
                self.switch_gallery(GalleryTarget::Shoot, now, &mut effects);
            }
            WidgetEvent::SelectGallery(rel) => {
                self.switch_gallery(GalleryTarget::Named(rel), now, &mut effects);
            }
            WidgetEvent::SetStraightenDragging(dragging) => {
                self.straighten_dragging = dragging;
                if !dragging {
                    self.active_history_mut().seal_top();
                }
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
            WidgetEvent::EndEditDrag => {
                self.active_history_mut().seal_top();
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
            WidgetEvent::IngestSelectMtpStorage(storage_id) => {
                self.request_switch_mtp_storage(storage_id, now, &mut effects);
            }
            WidgetEvent::IngestReleaseGvfsAndRetry => {
                if let Some(ing) = &mut self.ingest
                    && let Some(source_path) = ing.source_path.clone()
                {
                    let gvfs_uris = std::mem::take(&mut ing.scan_busy_gvfs_uris);
                    ing.scan_busy = false;
                    ing.scan_error = None;
                    ing.scanning = true;
                    effects.push_command(SessionCommand::ReleaseGvfsAndRetryIngest {
                        source_path,
                        gvfs_uris,
                    });
                    effects.repaint = true;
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
                    self.ingest_history.clear();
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
                    self.ingest_history.clear();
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
                            self.ingest_history.clear();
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
                        PendingIngestDiscard::SwitchMtpStorage(storage_id) => {
                            self.start_mtp_storage_switch(storage_id, &mut effects);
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

    // --- Internal helpers & temporary test-only setters (until Issue 05 migrates tests.rs) ---

    pub(super) fn set_status(&mut self, msg: impl Into<String>, now: Instant) {
        self.status_message = Some((msg.into(), now));
    }

    pub(super) fn take_scroll_grid_to_active(&mut self) -> bool {
        std::mem::take(&mut self.scroll_grid_to_active)
    }

    pub(super) fn take_scroll_sidebar_to_selected(&mut self) -> bool {
        std::mem::take(&mut self.sidebar.scroll_to_selected)
    }
}
