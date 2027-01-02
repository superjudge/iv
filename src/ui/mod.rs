pub mod command;
pub mod grid;
pub mod ingest_view;
mod input;
pub mod jobs;
pub mod keymap;
pub mod overlays;
pub mod session;
pub mod sidebar;
pub mod sidebar_tree;
pub(crate) mod theme;
pub mod viewport;

#[cfg(test)]
mod tests;

pub use input::translate_egui_events;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::TryRecvError;
use egui::{Align2, CentralPanel, Key, RichText};

use crate::config::{Config, load_or_init_config};
use crate::decode::cache::DecodeCache;
use crate::decode::{DecodedImage, ExifHeader, read_exif_header};
use crate::histogram::{HistogramData, HistogramMode, compute_auto_levels, compute_histogram};
use crate::ingest::detect::{
    DetectedIngestSource, detect_ingest_sources_from_paths, detect_mounted_ingest_sources,
};
use crate::ingest::execute::IngestProgress;
use crate::ingest::history::{
    IngestDisposition, ingest_history_path_for_cache, load_ingest_history, match_scan_history,
};
use crate::ingest::mtp::{
    MtpBackend, MtpHost, MtpHostEvent, MtpScanError, RealMtpBackend, is_mtp_source_path,
    parse_mtp_device_key,
};
use crate::ingest::plan::{online_ingest_roots, plan_ingest_batch_with_reservations};
use crate::ingest::{IngestScan, IngestSource, MountedIngestSource};
use crate::model::EditParams;
use crate::shoot::execute::ExecuteSummary;
use crate::shoot::library::{DriveStatus, LibraryDriveState, scan_library};
use crate::shoot::manifest::save_manifest_atomic;
use crate::shoot::offline_cache::{
    DriveCacheProgress, cache_shoot_previews, load_offline_shoot,
    offline_cache_dir_for_library_cache, prune_offline_cache_manual, prune_online_drives,
    sync_shoot_metadata_to_offline_cache,
};
use crate::shoot::{
    PhotoItem, ReadOnlyGallery, Shoot, discover_shoot_galleries, open_shoot_fast,
    reconcile_shoot_in_place, resolve_gallery_target, variant_group_badge,
};

use self::grid::{GridState, show_grid_view_with_selection};
use self::ingest_view::{
    IngestViewAction, show_ingest_empty_or_status, show_ingest_modals, show_ingest_top_panel,
};
use self::input::egui_key_to_ascii_char;
use self::jobs::{BackgroundJobs, JobEvent, JobKind, JobOutcome, JobSpec};
use self::keymap::{Action, Filter, KeyEvent, Mode};
use self::overlays::{
    APP_VERSION, BackgroundHudAction, BackgroundHudInput, GalleryBarAction, HistogramOverlayOutput,
    StatusBarAction, StatusBarState, show_background_jobs_hud, show_config_error_banner,
    show_crop_toolbar, show_gallery_bar, show_help_modal, show_histogram_overlay,
    show_offline_shoot_banner, show_status_bar,
};
use self::session::{
    KeyRetentionQuery, OfflineShootNotice, SessionCommand, SessionCtx, SessionEffects, UiSession,
    ViewportEffect, WidgetEvent,
};
use self::sidebar::{LibrarySidebarInput, SidebarAction, show_library_sidebar};
use self::theme::{
    AMBER_DEEP, CANVAS_BG, SKY_ACCENT, TEXT_MUTED_130, TEXT_MUTED_135, TEXT_MUTED_165,
    TEXT_PLACEHOLDER, TITLE_SLATE,
};
use self::viewport::{PhotoViewportInput, ViewportState, show_photo_viewport};

#[derive(Debug, Clone, PartialEq, Eq)]
struct HistogramCacheKey {
    photo_key: String,
    generation: u64,
    is_thumb: bool,
    rotate_90: u8,
    straighten_bits: u32,
    crop_bits: [u32; 4],
    exposure_bits: u32,
    black_bits: u32,
    white_bits: u32,
}

impl HistogramCacheKey {
    fn new(photo_key: &str, generation: u64, is_thumb: bool, edit: &EditParams) -> Self {
        Self {
            photo_key: photo_key.to_string(),
            generation,
            is_thumb,
            rotate_90: edit.rotate_90 % 4,
            straighten_bits: edit.straighten_deg.to_bits(),
            crop_bits: [
                edit.crop.cx.to_bits(),
                edit.crop.cy.to_bits(),
                edit.crop.w.to_bits(),
                edit.crop.h.to_bits(),
            ],
            exposure_bits: edit.exposure_ev.to_bits(),
            black_bits: edit.black_point.to_bits(),
            white_bits: edit.white_point.to_bits(),
        }
    }
}

type ExifScanBatch = (u64, PathBuf, Vec<(String, ExifHeader)>);

enum IngestScanOutcome {
    Ok {
        source_path: PathBuf,
        scan: IngestScan,
        handled: BTreeMap<String, IngestDisposition>,
    },
    Busy {
        source_path: PathBuf,
        message: String,
        gvfs_uris: Vec<String>,
    },
    Err {
        source_path: PathBuf,
        message: String,
    },
}

#[derive(Default)]
struct IngestWorker {
    scan_rx: Option<crossbeam_channel::Receiver<IngestScanOutcome>>,
}

#[derive(Default)]
struct MtpPreviewState {
    thumbs: HashMap<String, PathBuf>,
    failed_thumbs: HashSet<String>,
    full_ready: HashSet<String>,
    full_errors: HashMap<String, String>,
    in_flight_thumbs: HashSet<u64>,
    in_flight_full: HashSet<u64>,
}

impl MtpPreviewState {
    fn clear(&mut self) {
        self.thumbs.clear();
        self.failed_thumbs.clear();
        self.full_ready.clear();
        self.full_errors.clear();
        self.in_flight_thumbs.clear();
        self.in_flight_full.clear();
    }
}

struct AppLaunchConfig<'a> {
    launch_target: Option<&'a Path>,
    config: Config,
    config_path: PathBuf,
    has_real_config_path: bool,
    config_error: Option<String>,
    library_cache_path: PathBuf,
    egui_ctx: Option<egui::Context>,
    sync_library_scan: bool,
    mtp_backend: Arc<dyn MtpBackend>,
}

/// Main `iv` desktop application state implementing `eframe::App`.
pub struct IvApp {
    config_path: PathBuf,
    has_real_config_path: bool,
    library_cache_path: PathBuf,
    offline_cache_dir: PathBuf,
    offline_cache_cancel: Arc<AtomicBool>,
    offline_cache_rx: Option<crossbeam_channel::Receiver<PathBuf>>,
    ingest_history_path: PathBuf,
    library_rx: Option<crossbeam_channel::Receiver<Vec<LibraryDriveState>>>,
    sources_rx: Option<crossbeam_channel::Receiver<Vec<DetectedIngestSource>>>,
    test_source_candidates: Option<Vec<PathBuf>>,
    session: UiSession,
    decode_cache: DecodeCache,
    decode_generation: u64,
    viewport: ViewportState,
    grid: GridState,
    histogram_cached: Option<(HistogramCacheKey, HistogramData)>,
    jobs: BackgroundJobs,
    mtp_host: Arc<MtpHost>,
    mtp_previews: MtpPreviewState,
    ingest_worker: IngestWorker,
    exif_scan_generation: Arc<AtomicU64>,
    exif_scan_rx: Option<crossbeam_channel::Receiver<ExifScanBatch>>,
    last_window_title: String,
    egui_ctx: Option<egui::Context>,
}

impl IvApp {
    /// Initializes GPU shader resources and opens `launch_target` (or library mode if `None`).
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        launch_target: Option<PathBuf>,
        config: Config,
        config_path: PathBuf,
        config_error: Option<String>,
        library_cache_path: PathBuf,
    ) -> Self {
        if let Some(render_state) = &cc.wgpu_render_state {
            let resources = crate::gpu::PhotoRenderResources::new(
                &render_state.device,
                render_state.target_format,
            );
            render_state
                .renderer
                .write()
                .callback_resources
                .insert(resources);
        }

        let mut app = Self::build_core(AppLaunchConfig {
            launch_target: launch_target.as_deref(),
            config,
            config_path,
            has_real_config_path: true,
            config_error,
            library_cache_path,
            egui_ctx: Some(cc.egui_ctx.clone()),
            sync_library_scan: false,
            mtp_backend: Arc::new(RealMtpBackend),
        });
        if launch_target.is_none() {
            app.start_library_scan();
        }
        app.start_source_scan();
        app
    }

    /// Creates a headless `IvApp` instance for testing without a window or GPU surface.
    pub fn new_headless(
        launch_target: Option<PathBuf>,
        config: Config,
        config_error: Option<String>,
        library_cache_path: PathBuf,
    ) -> Self {
        Self::build_core(AppLaunchConfig {
            launch_target: launch_target.as_deref(),
            config,
            config_path: PathBuf::from("config.toml"),
            has_real_config_path: false,
            config_error,
            library_cache_path,
            egui_ctx: None,
            sync_library_scan: true,
            mtp_backend: Arc::new(RealMtpBackend),
        })
    }

    /// Creates a headless `IvApp` with a custom [`MtpBackend`] (e.g., `MockMtpBackend` for tests).
    pub fn new_headless_with_mtp(
        launch_target: Option<PathBuf>,
        config: Config,
        config_error: Option<String>,
        library_cache_path: PathBuf,
        mtp_backend: Arc<dyn MtpBackend>,
    ) -> Self {
        Self::build_core(AppLaunchConfig {
            launch_target: launch_target.as_deref(),
            config,
            config_path: PathBuf::from("config.toml"),
            has_real_config_path: false,
            config_error,
            library_cache_path,
            egui_ctx: None,
            sync_library_scan: true,
            mtp_backend,
        })
    }

    /// Creates a headless `IvApp` bound to a real `config.toml` path (supporting `:reload` tests).
    pub fn new_headless_with_config(
        launch_target: Option<PathBuf>,
        config_path: PathBuf,
        library_cache_path: PathBuf,
    ) -> Self {
        let (config, config_error) = load_or_init_config(&config_path);
        Self::build_core(AppLaunchConfig {
            launch_target: launch_target.as_deref(),
            config,
            config_path,
            has_real_config_path: true,
            config_error,
            library_cache_path,
            egui_ctx: None,
            sync_library_scan: true,
            mtp_backend: Arc::new(RealMtpBackend),
        })
    }

    fn build_core(cfg: AppLaunchConfig<'_>) -> Self {
        let AppLaunchConfig {
            launch_target,
            config,
            config_path,
            has_real_config_path,
            config_error,
            library_cache_path,
            egui_ctx,
            sync_library_scan,
            mtp_backend,
        } = cfg;

        let workers = std::thread::available_parallelism()
            .map_or(2, |n| n.get().saturating_sub(1).clamp(1, 3));
        let sidebar_open = launch_target.is_none();

        let drives =
            if sync_library_scan && launch_target.is_none() && !config.library_roots.is_empty() {
                scan_library(&config.library_roots, &library_cache_path)
            } else {
                Vec::new()
            };

        let ingest_history_path = ingest_history_path_for_cache(&library_cache_path);
        let offline_cache_dir = offline_cache_dir_for_library_cache(&library_cache_path);
        if sync_library_scan && !drives.is_empty() {
            let _ = prune_online_drives(&offline_cache_dir, &drives);
        }
        let session = UiSession::new(config, config_error, drives, sidebar_open);

        let decode_cache = DecodeCache::new(workers);
        if let Some(ctx_wake) = egui_ctx.clone() {
            decode_cache.set_repaint_callback(Arc::new(move || ctx_wake.request_repaint()));
        }
        let mtp_host = Arc::new(MtpHost::with_preview_root(
            mtp_backend,
            offline_cache_dir.join("mtp_previews"),
        ));
        if let Some(ctx_wake) = egui_ctx.clone() {
            mtp_host.set_repaint_callback(Arc::new(move || ctx_wake.request_repaint()));
        }
        let jobs = BackgroundJobs::with_mtp_host(egui_ctx.clone(), Arc::clone(&mtp_host));
        let mut app = Self {
            config_path,
            has_real_config_path,
            library_cache_path,
            offline_cache_dir,
            offline_cache_cancel: Arc::new(AtomicBool::new(false)),
            offline_cache_rx: None,
            ingest_history_path,
            library_rx: None,
            sources_rx: None,
            test_source_candidates: None,
            session,
            decode_cache,
            decode_generation: 1,
            viewport: ViewportState::default(),
            grid: GridState::default(),
            histogram_cached: None,
            jobs,
            mtp_host,
            mtp_previews: MtpPreviewState::default(),
            ingest_worker: IngestWorker::default(),
            exif_scan_generation: Arc::new(AtomicU64::new(1)),
            exif_scan_rx: None,
            last_window_title: "iv".to_string(),
            egui_ctx,
        };

        if let Some(target) = launch_target {
            app.open_target(target);
        }
        if app.session.status_message().is_none()
            && let Some(warning) = app.session.key_router().warnings().first().cloned()
        {
            app.set_status(format!("Keymap warning: {warning}"));
        }
        app
    }

    pub fn shoot(&self) -> Option<&Shoot> {
        self.session.shoot()
    }

    pub fn active_photo(&self) -> Option<&PhotoItem> {
        self.session.active_photo()
    }

    pub fn mode(&self) -> Mode {
        self.session.mode()
    }

    pub fn filter(&self) -> Filter {
        self.session.filter()
    }

    pub fn grid_view(&self) -> bool {
        self.session.grid_view()
    }

    pub fn histogram_open(&self) -> bool {
        self.session.histogram_open()
    }

    pub fn histogram_mode(&self) -> HistogramMode {
        self.session.histogram_mode()
    }

    pub fn sidebar_open(&self) -> bool {
        self.session.sidebar_open()
    }

    pub fn sidebar_focused(&self) -> bool {
        self.session.sidebar_focused()
    }

    pub fn sidebar_selected_path(&self) -> Option<&Path> {
        self.session.sidebar_selected_path()
    }

    pub fn offline_shoot_notice(&self) -> Option<&OfflineShootNotice> {
        self.session.offline_shoot_notice()
    }

    pub fn is_offline_read_only(&self) -> bool {
        self.session.is_offline_read_only()
    }

    pub fn galleries(&self) -> &[ReadOnlyGallery] {
        self.session.galleries()
    }

    pub fn active_gallery_rel_path(&self) -> Option<&str> {
        self.session.active_gallery_rel_path()
    }

    pub fn is_view_read_only(&self) -> bool {
        self.session.is_view_read_only()
    }

    pub fn offline_cache_dir(&self) -> &Path {
        &self.offline_cache_dir
    }

    pub fn drive_cache_in_flight(&self) -> bool {
        self.session.drive_cache_in_flight().is_some()
    }

    pub fn has_active_background_jobs(&self) -> bool {
        self.jobs.has_any_active_or_queued()
    }

    pub fn library_scanning(&self) -> bool {
        self.session.library_scanning()
    }

    pub fn status_message(&self) -> Option<&str> {
        self.session.status_message()
    }

    pub fn drives(&self) -> &[LibraryDriveState] {
        self.session.drives()
    }

    pub fn execute_in_flight(&self) -> bool {
        self.session.execute_in_flight()
    }

    pub fn last_execute_summary(&self) -> Option<&ExecuteSummary> {
        self.session.execute_last_summary()
    }

    pub fn job_summaries(&self) -> &[self::session::JobSummaryCard] {
        self.session.job_summaries()
    }

    pub fn ingest_open(&self) -> bool {
        self.session.ingest_open()
    }

    pub fn ingest_state(&self) -> Option<&self::session::IngestSessionState> {
        self.session.ingest()
    }

    pub fn can_undo(&self) -> bool {
        self.session.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.session.can_redo()
    }

    /// Opens the **Ingest** view for an optional mounted **Ingest Source** path.
    pub fn open_ingest(&mut self, path: Option<PathBuf>) {
        self.apply_action(Action::OpenIngest(path));
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.session.set_status(msg, Instant::now());
    }

    fn ensure_active_exif_populated(&mut self) {
        let Some((key, path)) = self.session.take_active_exif_request() else {
            return;
        };
        if path.is_file() {
            let header = read_exif_header(&path);
            self.session.apply_active_exif(&key, header);
        }
    }

    fn active_upright_dims(&self) -> (u32, u32) {
        if let Some(photo) = self.session.active_photo()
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

    fn compute_and_apply_auto_levels(&mut self) {
        let levels = self.session.active_photo().and_then(|photo| {
            let (img, _) = self.active_decoded_or_thumb(photo)?;
            Some(compute_auto_levels(&img, &photo.edit))
        });
        let effects = self.session.apply_auto_levels(levels, Instant::now());
        self.run_effects(effects);
    }

    fn active_histogram(&mut self, display_edit: &EditParams) -> Option<HistogramData> {
        let photo = self.session.active_photo()?.clone();
        let (img, is_thumb) = self.active_decoded_or_thumb(&photo)?;
        let key =
            HistogramCacheKey::new(&photo.key, self.decode_generation, is_thumb, display_edit);
        if let Some((cached_key, cached_data)) = &self.histogram_cached
            && cached_key == &key
        {
            return Some(cached_data.clone());
        }
        let computed = compute_histogram(&img, display_edit);
        self.histogram_cached = Some((key, computed.clone()));
        Some(computed)
    }

    fn session_ctx(&self) -> SessionCtx {
        SessionCtx {
            now: Instant::now(),
            active_dims: self.active_upright_dims(),
            zoom_toggle: self.viewport.zoom_toggle,
            is_zoomed: self.viewport.is_zoomed(),
        }
    }

    fn run_effects(&mut self, effects: SessionEffects) {
        // 1. Viewport camera updates.
        if let Some(vp) = effects.viewport {
            match vp {
                ViewportEffect::Reset => self.viewport.reset_view(),
                ViewportEffect::ToggleZoom => {
                    self.viewport.zoom_toggle = !self.viewport.zoom_toggle;
                    self.viewport.hold_zoom = false;
                    self.viewport.pan = [0.0, 0.0];
                }
                ViewportEffect::PanBy([dx, dy]) => self.viewport.pan_by(dx, dy),
            }
        }

        // 2. Cache and generation invalidation before decode-window request.
        if effects.cache.reset_exif_scan {
            self.exif_scan_generation.fetch_add(1, Ordering::Relaxed);
            self.exif_scan_rx = None;
        }
        if effects.cache.clear_all_caches {
            self.decode_cache.clear_all();
            self.histogram_cached = None;
        }
        if effects.cache.clear_full_decode_cache {
            self.decode_cache.clear_full_cache();
        }
        if effects.cache.bump_decode_generation {
            self.decode_generation += 1;
        }
        if effects.cache.clear_grid_textures {
            self.grid.clear();
        }
        if effects.cache.active_exif {
            self.ensure_active_exif_populated();
        }
        if effects.cache.decode_window {
            self.request_decode_window();
        }

        // 3. Ordered imperative commands.
        for cmd in effects.commands {
            match cmd {
                SessionCommand::FlushManifest => self.flush_if_dirty(),
                SessionCommand::OpenTarget { path, hide_sidebar } => {
                    self.open_target_with_sidebar(&path, hide_sidebar);
                }
                SessionCommand::OpenOfflineShoot {
                    notice,
                    hide_sidebar,
                } => {
                    if let Some(cached_shoot) =
                        load_offline_shoot(&self.offline_cache_dir, &notice.abs_path)
                    {
                        let fx = self.session.adopt_offline_shoot(
                            cached_shoot,
                            notice,
                            hide_sidebar,
                            Instant::now(),
                        );
                        self.run_effects(fx);
                    }
                }
                SessionCommand::OpenIngest { path } => {
                    self.start_ingest_open(path);
                }
                SessionCommand::ScanMtpStorage {
                    source_path,
                    storage_id,
                } => {
                    self.start_mtp_scan(source_path, Some(storage_id), None);
                }
                SessionCommand::ReleaseGvfsAndRetryIngest {
                    source_path,
                    gvfs_uris,
                } => {
                    self.start_mtp_scan(source_path, None, Some(gvfs_uris));
                }
                SessionCommand::ReplanIngest {
                    target_root_name,
                    target_root_path,
                } => {
                    self.replan_ingest(&target_root_name, &target_root_path);
                }
                SessionCommand::ReloadCurrent => self.reload_current(),
                SessionCommand::StartLibraryScan => self.start_library_scan(),
                SessionCommand::ScanIngestSources => self.start_source_scan(),
                SessionCommand::StartDriveCache {
                    drive_name,
                    root_path,
                } => {
                    self.start_drive_cache(drive_name, root_path);
                }
                SessionCommand::PruneOfflineCache { mode } => {
                    let summary = prune_offline_cache_manual(
                        &self.offline_cache_dir,
                        self.session.drives(),
                        mode,
                    );
                    let fx = self
                        .session
                        .adopt_cache_prune_result(mode, summary, Instant::now());
                    self.run_effects(fx);
                }
                SessionCommand::StartExecute => self.start_execute(),
                SessionCommand::EnqueueIngest {
                    source_path,
                    source_label,
                    plan,
                    item_keys,
                } => {
                    let target_root_path = plan.target_root_path.clone();
                    let target_shoots: Vec<PathBuf> = plan
                        .shoots
                        .iter()
                        .filter(|s| s.items.iter().any(|i| !i.files_to_copy.is_empty()))
                        .map(|s| s.shoot_abs_path.clone())
                        .collect();
                    let job_id = self.jobs.enqueue(JobSpec::Ingest {
                        source_path: source_path.clone(),
                        source_label,
                        plan,
                        history_path: self.ingest_history_path.clone(),
                        item_keys: item_keys.clone(),
                    });
                    self.session.record_ingest_job_enqueued(
                        job_id,
                        source_path,
                        target_root_path,
                        target_shoots,
                        item_keys,
                    );
                }
                SessionCommand::EnqueuePostIngestCache {
                    target_root_path,
                    shoot_roots,
                } => {
                    self.jobs.enqueue(JobSpec::OfflineCacheShoots {
                        cache_dir: self.offline_cache_dir.clone(),
                        target_root_path,
                        shoot_roots,
                        label: String::new(),
                    });
                }
                SessionCommand::CancelBackgroundJob(id) => {
                    self.jobs.cancel(id);
                }
                SessionCommand::ComputeAutoLevels => self.compute_and_apply_auto_levels(),
                SessionCommand::CloseWindow => {
                    self.jobs.cancel_all_cache_jobs();
                    if let Some(ctx) = &self.egui_ctx {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
        }

        // 4. Repaint hints.
        if let Some(ctx) = &self.egui_ctx {
            if effects.repaint {
                ctx.request_repaint();
            }
            if let Some(after) = effects.repaint_after {
                ctx.request_repaint_after(after);
            }
        }
    }

    /// Applies a semantic UI `Action` through `UiSession` and executes resulting effects.
    pub fn apply_action(&mut self, action: Action) {
        let ctx = self.session_ctx();
        let effects = self.session.apply_action(action, ctx);
        self.run_effects(effects);
    }

    /// Applies a panel, overlay, toast, or layout `WidgetEvent` through `UiSession`.
    pub fn apply_widget(&mut self, event: WidgetEvent) {
        let effects = self.session.apply_widget(event, Instant::now());
        self.run_effects(effects);
    }

    /// Processes one `KeyEvent` through `UiSession` and executes resulting effects.
    pub fn handle_key_event(&mut self, ev: KeyEvent) {
        let ctx = self.session_ctx();
        let effects = self.session.handle_key_event(ev, ctx);
        self.run_effects(effects);
    }

    /// Synchronously writes `.iv.json` if the active shoot has uncommitted edits/marks.
    pub fn flush_if_dirty(&mut self) {
        let Some((root, manifest)) = self.session.take_dirty_manifest() else {
            return;
        };
        let result = save_manifest_atomic(&root, &manifest).map_err(|err| {
            tracing::warn!(error = %err, "failed to save .iv.json");
            err.to_string()
        });
        self.session
            .record_manifest_save_result(&root, result, Instant::now());
        self.sync_active_shoot_offline_metadata();
    }

    /// Polls background decode, library scan, and `execute` channels. Returns `true` if state updated.
    pub fn poll_background(&mut self) -> bool {
        let mut updated = self.decode_cache.poll_updates();
        let mut effects = SessionEffects::default();

        if let Some(rx) = &self.library_rx {
            match rx.try_recv() {
                Ok(drives) => {
                    self.library_rx = None;
                    effects.merge(self.session.adopt_library_scan(drives));
                    updated = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.library_rx = None;
                    self.session.mark_library_scan_disconnected();
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = &self.sources_rx {
            match rx.try_recv() {
                Ok(sources) => {
                    self.sources_rx = None;
                    effects.merge(self.session.adopt_detected_sources(sources));
                    updated = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.sources_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = &self.exif_scan_rx {
            match rx.try_recv() {
                Ok((gen_id, shoot_root, headers)) => {
                    self.exif_scan_rx = None;
                    if gen_id == self.exif_scan_generation.load(Ordering::Relaxed) {
                        let fx = self.session.adopt_exif_batch(&shoot_root, headers);
                        if !fx.is_empty() {
                            self.sync_active_shoot_offline_metadata();
                            effects.merge(fx);
                            updated = true;
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.exif_scan_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = &self.offline_cache_rx {
            match rx.try_recv() {
                Ok(done_root) => {
                    self.offline_cache_rx = None;
                    if self.session.shoot().is_some_and(|s| s.root == done_root) {
                        self.sync_active_shoot_offline_metadata();
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.offline_cache_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        for event in self.jobs.poll() {
            match event {
                JobEvent::Started { id, kind, .. } => {
                    if kind == JobKind::Ingest {
                        self.session.mark_ingest_job_started(id);
                    }
                    updated = true;
                }
                JobEvent::Progress {
                    kind,
                    label,
                    target_root_path,
                    progress,
                    ..
                } => {
                    match kind {
                        JobKind::Ingest => {
                            effects.merge(self.session.update_ingest_progress(IngestProgress {
                                stage: progress.stage,
                                completed: progress.completed,
                                total: progress.total,
                            }));
                        }
                        JobKind::Execute => {
                            effects.merge(self.session.update_execute_progress(
                                crate::shoot::execute::ExecuteProgress {
                                    stage: progress.stage,
                                    completed: progress.completed,
                                    total: progress.total,
                                },
                            ));
                        }
                        JobKind::DriveCache => {
                            let drive_name = label
                                .strip_prefix("Cache ")
                                .unwrap_or(label.as_str())
                                .to_string();
                            effects.merge(self.session.update_drive_cache_progress(
                                DriveCacheProgress {
                                    drive_name,
                                    root_path: target_root_path.unwrap_or_default(),
                                    shoots_completed: progress.completed,
                                    shoots_total: progress.total,
                                    current_shoot: progress.stage,
                                },
                                Instant::now(),
                            ));
                        }
                        JobKind::OfflineCacheShoot => {}
                    }
                    updated = true;
                }
                JobEvent::Completed {
                    id, label, outcome, ..
                } => {
                    match outcome {
                        JobOutcome::Ingest {
                            target_root_path,
                            item_keys,
                            result,
                            ..
                        } => {
                            effects.merge(self.session.adopt_ingest_job_completion(
                                Some(id),
                                target_root_path,
                                &item_keys,
                                result,
                                Instant::now(),
                            ));
                        }
                        JobOutcome::Execute { completion, .. } => {
                            effects.merge(self.session.adopt_execute_job_completion(
                                Some(id),
                                completion,
                                Instant::now(),
                            ));
                            if !self.session.is_offline_read_only()
                                && let Some(shoot_root) =
                                    self.session.shoot().map(|s| s.root.clone())
                            {
                                let galleries = discover_shoot_galleries(&shoot_root);
                                effects.merge(self.session.refresh_shoot_galleries(galleries));
                            }
                            self.sync_active_shoot_offline_metadata();
                        }
                        JobOutcome::DriveCache { result, .. } => {
                            effects.merge(
                                self.session
                                    .adopt_drive_cache_completion(result, Instant::now()),
                            );
                        }
                        JobOutcome::OfflineCacheShoots { summary, .. } => {
                            effects.merge(self.session.adopt_shoot_cache_completion(
                                label,
                                summary,
                                Instant::now(),
                            ));
                        }
                    }
                    updated = true;
                }
                JobEvent::Cancelled {
                    id,
                    kind,
                    reason,
                    restored_ingest_keys,
                    ..
                } => {
                    match kind {
                        JobKind::Ingest => {
                            effects.merge(self.session.adopt_ingest_job_cancelled(
                                id,
                                &restored_ingest_keys,
                                &reason,
                                Instant::now(),
                            ));
                        }
                        JobKind::DriveCache => {
                            effects.merge(
                                self.session
                                    .adopt_drive_cache_completion(Err(reason), Instant::now()),
                            );
                        }
                        JobKind::Execute => {
                            effects.merge(self.session.adopt_execute_job_cancelled(
                                id,
                                &reason,
                                Instant::now(),
                            ));
                        }
                        JobKind::OfflineCacheShoot => {}
                    }
                    updated = true;
                }
            }
        }

        if let Some(rx) = &self.ingest_worker.scan_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.ingest_worker.scan_rx = None;
                    let online = online_ingest_roots(&self.session.config().library_roots);
                    match outcome {
                        IngestScanOutcome::Ok {
                            source_path,
                            scan,
                            handled,
                        } => {
                            effects.merge(self.session.adopt_ingest_scan(
                                &source_path,
                                Ok(scan),
                                online,
                                handled,
                                Instant::now(),
                            ));
                        }
                        IngestScanOutcome::Busy {
                            source_path,
                            message,
                            gvfs_uris,
                        } => {
                            effects.merge(self.session.adopt_ingest_scan_busy(
                                &source_path,
                                message,
                                gvfs_uris,
                                Instant::now(),
                            ));
                        }
                        IngestScanOutcome::Err {
                            source_path,
                            message,
                        } => {
                            effects.merge(self.session.adopt_ingest_scan(
                                &source_path,
                                Err(message),
                                online,
                                BTreeMap::new(),
                                Instant::now(),
                            ));
                        }
                    }
                    updated = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.ingest_worker.scan_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        for ev in self.mtp_host.poll_events() {
            match ev {
                MtpHostEvent::ThumbReady { item_id, path } => {
                    self.mtp_previews.thumbs.insert(item_id, path.clone());
                    self.decode_cache
                        .request_thumbnail(path, self::grid::THUMB_REQUEST_EDGE);
                    updated = true;
                }
                MtpHostEvent::ThumbFailed { item_id } => {
                    self.mtp_previews.failed_thumbs.insert(item_id);
                    updated = true;
                }
                MtpHostEvent::FullReady { item_id, path } => {
                    self.mtp_previews.full_errors.remove(&item_id);
                    self.mtp_previews.full_ready.insert(item_id.clone());
                    self.decode_cache
                        .ensure_full_requested(self.decode_generation, &path);
                    if path.is_file() {
                        let header = read_exif_header(&path);
                        self.session.apply_ingest_exif(&item_id, header);
                    }
                    updated = true;
                }
                MtpHostEvent::FullFailed { item_id, error } => {
                    self.mtp_previews.full_errors.insert(item_id, error);
                    updated = true;
                }
            }
        }

        let tick_fx = self.session.tick(Instant::now());
        if tick_fx.repaint || !tick_fx.commands.is_empty() {
            updated = true;
        }
        effects.merge(tick_fx);
        self.run_effects(effects);

        updated
    }

    fn open_target(&mut self, target: &Path) -> bool {
        self.open_target_with_sidebar(target, false)
    }

    fn open_target_with_sidebar(&mut self, target: &Path, hide_sidebar: bool) -> bool {
        let gallery_target = resolve_gallery_target(target);
        let (shoot_dir, target_file): (PathBuf, Option<PathBuf>) =
            if let Some((parent_shoot, _, file)) = &gallery_target {
                (parent_shoot.clone(), file.clone())
            } else if target.is_file() {
                let parent = target
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                (parent.to_path_buf(), Some(target.to_path_buf()))
            } else {
                (target.to_path_buf(), None)
            };

        if let Some(kind) = self.session.busy_shoot_kind(&shoot_dir) {
            self.session.report_busy_shoot(kind, Instant::now());
            return false;
        }
        self.flush_if_dirty();

        match open_shoot_fast(&shoot_dir) {
            Ok((shoot, pending_exif)) => {
                let selected_idx = if gallery_target.is_some() {
                    (!shoot.photos.is_empty()).then_some(0)
                } else {
                    let target_canon = target_file
                        .as_deref()
                        .and_then(|p| std::fs::canonicalize(p).ok());
                    target_file
                        .as_deref()
                        .and_then(|file| {
                            let file_name = file.file_name();
                            shoot.photos.iter().position(|p| {
                                let matches_path = |candidate: Option<&PathBuf>| {
                                    candidate.is_some_and(|c| {
                                        c == file
                                            || target_canon.as_ref().is_some_and(|tc| {
                                                std::fs::canonicalize(c).ok().as_ref() == Some(tc)
                                            })
                                            || c.file_name() == file_name
                                    })
                                };
                                matches_path(p.jpeg_path.as_ref())
                                    || matches_path(p.raw_path.as_ref())
                            })
                        })
                        .or_else(|| (!shoot.photos.is_empty()).then_some(0))
                };

                let shoot_root_clone = shoot.root.clone();
                let shoot_for_cache = shoot.clone();
                let galleries = discover_shoot_galleries(&shoot.root);
                let effects = self
                    .session
                    .adopt_opened_shoot(shoot, selected_idx, hide_sidebar);
                self.run_effects(effects);
                let gallery_fx = match &gallery_target {
                    Some((_, rel, file)) => self
                        .session
                        .adopt_shoot_galleries(galleries, Some((rel.as_str(), file.as_deref()))),
                    None => self.session.adopt_shoot_galleries(galleries, None),
                };
                self.run_effects(gallery_fx);
                self.start_passive_offline_cache(&shoot_for_cache);

                let my_gen = self.exif_scan_generation.load(Ordering::Relaxed);
                let mut pending_exif = pending_exif;
                pending_exif.retain(|(key, _)| !self.session.is_exif_checked(key));
                if !pending_exif.is_empty() {
                    let gen_counter = Arc::clone(&self.exif_scan_generation);
                    let ctx = self.egui_ctx.clone();
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    self.exif_scan_rx = Some(rx);
                    let _ = std::thread::Builder::new()
                        .name("iv-exif-scan".to_string())
                        .spawn(move || {
                            for _ in 0..3 {
                                if gen_counter.load(Ordering::Relaxed) != my_gen {
                                    return;
                                }
                                std::thread::sleep(Duration::from_millis(50));
                            }
                            if gen_counter.load(Ordering::Relaxed) != my_gen {
                                return;
                            }
                            let mut headers = Vec::with_capacity(pending_exif.len());
                            for (key, path) in pending_exif {
                                if gen_counter.load(Ordering::Relaxed) != my_gen {
                                    return;
                                }
                                headers.push((key, read_exif_header(&path)));
                            }
                            if gen_counter.load(Ordering::Relaxed) == my_gen {
                                let _ = tx.send((my_gen, shoot_root_clone, headers));
                                if let Some(ctx) = ctx {
                                    ctx.request_repaint();
                                }
                            }
                        });
                }
                true
            }
            Err(err) => {
                self.session
                    .report_open_failed(target, &err.to_string(), Instant::now());
                false
            }
        }
    }

    fn library_root_for_shoot(&self, shoot_root: &Path) -> Option<PathBuf> {
        self.session
            .config()
            .library_roots
            .iter()
            .find(|r| shoot_root.starts_with(&r.path))
            .map(|r| r.path.clone())
    }

    fn start_passive_offline_cache(&mut self, shoot: &Shoot) {
        if self.session.is_offline_read_only() {
            return;
        }
        self.offline_cache_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.offline_cache_cancel = Arc::clone(&cancel);

        let cache_dir = self.offline_cache_dir.clone();
        let lib_root = self.library_root_for_shoot(&shoot.root);

        if self.egui_ctx.is_none() {
            let _ = cache_shoot_previews(&cache_dir, lib_root.as_deref(), shoot, None);
            return;
        }

        let shoot_clone = shoot.clone();
        let ctx = self.egui_ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.offline_cache_rx = Some(rx);
        let _ = std::thread::Builder::new()
            .name("iv-offline-cache".to_string())
            .spawn(move || {
                let _ = cache_shoot_previews(
                    &cache_dir,
                    lib_root.as_deref(),
                    &shoot_clone,
                    Some(&cancel),
                );
                if !cancel.load(Ordering::Relaxed) {
                    let _ = tx.send(shoot_clone.root);
                    if let Some(c) = ctx {
                        c.request_repaint();
                    }
                }
            });
    }

    fn sync_active_shoot_offline_metadata(&self) {
        if self.session.is_offline_read_only() {
            return;
        }
        let Some(shoot) = self.session.shoot() else {
            return;
        };
        let lib_root = self.library_root_for_shoot(&shoot.root);
        sync_shoot_metadata_to_offline_cache(&self.offline_cache_dir, lib_root.as_deref(), shoot);
    }

    fn reload_current(&mut self) {
        if self.session.active_shoot_executing() {
            self.set_status("Execute in progress");
            return;
        }
        let reloaded_config = self
            .has_real_config_path
            .then(|| load_or_init_config(&self.config_path));
        let reloaded_shoot = if self.session.is_offline_read_only() {
            None
        } else {
            self.session.shoot().cloned().map(|mut shoot| {
                reconcile_shoot_in_place(&mut shoot)
                    .map(|()| shoot)
                    .map_err(|err| err.to_string())
            })
        };
        let mut effects =
            self.session
                .apply_reload_result(reloaded_config, reloaded_shoot, Instant::now());
        if !self.session.is_offline_read_only()
            && let Some(shoot_root) = self.session.shoot().map(|s| s.root.clone())
        {
            let galleries = discover_shoot_galleries(&shoot_root);
            effects.merge(self.session.refresh_shoot_galleries(galleries));
        }
        self.run_effects(effects);
    }

    fn start_library_scan(&mut self) {
        if self.session.library_scanning() {
            return;
        }
        let roots = self.session.config().library_roots.clone();
        let cache_path = self.library_cache_path.clone();
        let offline_cache_dir = self.offline_cache_dir.clone();
        let ctx = self.egui_ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.library_rx = Some(rx);
        self.session.mark_library_scan_started();

        std::thread::Builder::new()
            .name("iv-library-scan".to_string())
            .spawn(move || {
                let states = scan_library(&roots, &cache_path);
                let _ = prune_online_drives(&offline_cache_dir, &states);
                let _ = tx.send(states);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            })
            .expect("failed to spawn library scan thread");
    }

    /// Returns currently detected mounted **Ingest Sources**.
    pub fn detected_sources(&self) -> &[DetectedIngestSource] {
        self.session.detected_sources()
    }

    /// Overrides source detection candidates (for deterministic headless tests) and scans immediately.
    pub fn set_ingest_source_candidates(&mut self, paths: Vec<PathBuf>) {
        self.test_source_candidates = Some(paths);
        self.start_source_scan();
    }

    /// Triggers a passive mounted + USB/MTP **Ingest Source** scan immediately (useful in tests).
    pub fn refresh_ingest_sources(&mut self) {
        self.start_source_scan();
    }

    fn start_source_scan(&mut self) {
        if let Some(candidates) = self.test_source_candidates.clone() {
            let sources = detect_ingest_sources_from_paths(&candidates);
            let effects = self.session.adopt_detected_sources(sources);
            self.run_effects(effects);
            return;
        }
        if self.egui_ctx.is_none() {
            let sources = self.mtp_host.detect_mtp_sources();
            let effects = self.session.adopt_detected_sources(sources);
            self.run_effects(effects);
            return;
        }
        if self.sources_rx.is_some() {
            return;
        }
        let ctx = self.egui_ctx.clone();
        let mtp_host = Arc::clone(&self.mtp_host);
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.sources_rx = Some(rx);
        std::thread::Builder::new()
            .name("iv-source-scan".to_string())
            .spawn(move || {
                let mut sources = detect_mounted_ingest_sources();
                sources.extend(mtp_host.detect_mtp_sources());
                let _ = tx.send(sources);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            })
            .expect("failed to spawn ingest source scan thread");
    }

    fn start_drive_cache(&mut self, drive_name: String, root_path: PathBuf) {
        let shoots = self
            .session
            .drives()
            .iter()
            .find(|d| d.root_path == root_path)
            .map(|d| d.shoots.clone())
            .unwrap_or_default();
        self.jobs.enqueue(JobSpec::DriveCache {
            cache_dir: self.offline_cache_dir.clone(),
            library_cache_path: self.library_cache_path.clone(),
            drive_name,
            root_path,
            shoots,
        });
    }

    fn start_execute(&mut self) {
        if self.session.active_shoot_executing() {
            self.set_status("Execute already in progress");
            return;
        }
        if self.session.shoot().is_none() {
            self.set_status("No shoot open to execute");
            return;
        }
        self.flush_if_dirty();

        let shoot_clone = self.session.shoot().cloned().unwrap();
        let shoot_root = shoot_clone.root.clone();
        let presets = self.session.config().presets.clone();
        let job_id = self.jobs.enqueue(JobSpec::Execute {
            shoot: shoot_clone,
            presets,
        });
        self.session.record_execute_job_enqueued(job_id, shoot_root);
    }

    fn start_ingest_open(&mut self, path: Option<PathBuf>) {
        self.mtp_previews.clear();
        let online_roots = online_ingest_roots(&self.session.config().library_roots);
        let Some(src_path) = path else {
            self.ingest_worker.scan_rx = None;
            self.session.set_ingest_online_roots(online_roots);
            return;
        };

        if is_mtp_source_path(&src_path) {
            self.start_mtp_scan(src_path, None, None);
            return;
        }

        let history_path = self.ingest_history_path.clone();
        // Run scan synchronously in headless mode for deterministic tests; background thread in GUI.
        if self.egui_ctx.is_none() {
            let res = MountedIngestSource::new(src_path.clone())
                .scan()
                .map_err(|e| e.to_string());
            let handled = res
                .as_ref()
                .map(|scan| {
                    let history = load_ingest_history(&history_path);
                    match_scan_history(scan, &history)
                })
                .unwrap_or_default();
            let fx = self.session.adopt_ingest_scan(
                &src_path,
                res,
                online_roots,
                handled,
                Instant::now(),
            );
            self.run_effects(fx);
            return;
        }

        let (tx, rx) = crossbeam_channel::bounded(1);
        self.ingest_worker.scan_rx = Some(rx);
        let ctx = self.egui_ctx.clone();
        let _ = std::thread::Builder::new()
            .name("iv-ingest-scan".to_string())
            .spawn(move || {
                let outcome = match MountedIngestSource::new(src_path.clone()).scan() {
                    Ok(scan) => {
                        let history = load_ingest_history(&history_path);
                        let handled = match_scan_history(&scan, &history);
                        IngestScanOutcome::Ok {
                            source_path: src_path,
                            scan,
                            handled,
                        }
                    }
                    Err(err) => IngestScanOutcome::Err {
                        source_path: src_path,
                        message: err.to_string(),
                    },
                };
                let _ = tx.send(outcome);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            });
    }

    fn start_mtp_scan(
        &mut self,
        src_path: PathBuf,
        storage_id: Option<u64>,
        release_gvfs_uris: Option<Vec<String>>,
    ) {
        self.mtp_previews.clear();
        let online_roots = online_ingest_roots(&self.session.config().library_roots);
        let history_path = self.ingest_history_path.clone();
        let mtp_host = Arc::clone(&self.mtp_host);
        let device_key = parse_mtp_device_key(&src_path)
            .flatten()
            .map(str::to_string);

        let run_scan = move || -> IngestScanOutcome {
            if let Some(uris) = release_gvfs_uris
                && !uris.is_empty()
                && let Err(err) = mtp_host.release_gvfs_sync(uris)
            {
                return IngestScanOutcome::Err {
                    source_path: src_path,
                    message: format!("Failed to release GVFS mount: {err}"),
                };
            }
            match mtp_host.open_and_scan_sync(device_key, storage_id) {
                Ok(opened) => {
                    let history = load_ingest_history(&history_path);
                    let handled = match_scan_history(&opened.scan, &history);
                    IngestScanOutcome::Ok {
                        source_path: opened.source_uri,
                        scan: opened.scan,
                        handled,
                    }
                }
                Err(MtpScanError {
                    message,
                    busy: true,
                    gvfs_uris,
                }) => IngestScanOutcome::Busy {
                    source_path: src_path,
                    message,
                    gvfs_uris,
                },
                Err(MtpScanError { message, .. }) => IngestScanOutcome::Err {
                    source_path: src_path,
                    message,
                },
            }
        };

        if self.egui_ctx.is_none() {
            let outcome = run_scan();
            let fx = match outcome {
                IngestScanOutcome::Ok {
                    source_path,
                    scan,
                    handled,
                } => self.session.adopt_ingest_scan(
                    &source_path,
                    Ok(scan),
                    online_roots,
                    handled,
                    Instant::now(),
                ),
                IngestScanOutcome::Busy {
                    source_path,
                    message,
                    gvfs_uris,
                } => self.session.adopt_ingest_scan_busy(
                    &source_path,
                    message,
                    gvfs_uris,
                    Instant::now(),
                ),
                IngestScanOutcome::Err {
                    source_path,
                    message,
                } => self.session.adopt_ingest_scan(
                    &source_path,
                    Err(message),
                    online_roots,
                    BTreeMap::new(),
                    Instant::now(),
                ),
            };
            self.run_effects(fx);
            return;
        }

        let (tx, rx) = crossbeam_channel::bounded(1);
        self.ingest_worker.scan_rx = Some(rx);
        let ctx = self.egui_ctx.clone();
        let _ = std::thread::Builder::new()
            .name("iv-mtp-scan".to_string())
            .spawn(move || {
                let outcome = run_scan();
                let _ = tx.send(outcome);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            });
    }

    fn mtp_handle_for_item(&self, item_id: &str) -> Option<(u64, PathBuf, u64)> {
        let scan = self.session.ingest()?.scan.as_ref()?;
        let item = scan.items.iter().find(|i| i.id == item_id)?;
        let file = item.jpeg.as_ref().or(item.raw.as_ref())?;
        let handle = file.mtp_handle?;
        Some((handle, file.path.clone(), file.size_bytes))
    }

    fn ensure_mtp_full_requested(&mut self, item_id: &str, interactive: bool) {
        if self.mtp_previews.full_ready.contains(item_id)
            || self.mtp_previews.full_errors.contains_key(item_id)
        {
            return;
        }
        let Some((handle, dst_path, expected_size)) = self.mtp_handle_for_item(item_id) else {
            return;
        };
        if !self.mtp_previews.in_flight_full.insert(handle) {
            return;
        }
        if interactive {
            self.mtp_host.request_full_interactive(
                item_id.to_string(),
                handle,
                dst_path,
                expected_size,
            );
        } else {
            self.mtp_host.request_full_prefetch(
                item_id.to_string(),
                handle,
                dst_path,
                expected_size,
            );
        }
    }

    fn replan_ingest(&mut self, target_root_name: &str, target_root_path: &Path) {
        let Some(ing) = self.session.ingest() else {
            return;
        };
        let Some(scan) = ing.scan.as_ref() else {
            return;
        };
        let drafts = ing.drafts();
        let excluded = ing.excluded_item_ids();
        let selected = ing.selected_item_ids_for_plan();
        let reservations = self.jobs.ingest_reservations();
        let plan = plan_ingest_batch_with_reservations(
            scan,
            target_root_name,
            target_root_path,
            &drafts,
            &excluded,
            selected.as_ref(),
            &ing.target_mode,
            &reservations,
        );
        self.session.adopt_ingest_plan(plan);
    }

    fn request_decode_window(&mut self) {
        let Some(photos_slice) = self.session.active_photos() else {
            return;
        };
        let filtered = self.session.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        let is_mtp_ingest = self.session.ingest().is_some_and(|i| i.is_mtp);
        let active_pos = self
            .session
            .active_idx()
            .and_then(|idx| filtered.iter().position(|&p| p == idx))
            .unwrap_or(0);

        if is_mtp_ingest {
            let active_key = photos_slice
                .get(filtered[active_pos])
                .map(|p| p.key.clone());
            let mut neighbor_keys = Vec::new();
            if !self.session.ingest_executing() {
                let start = active_pos.saturating_sub(1);
                let end = (active_pos + 1).min(filtered.len() - 1);
                for (pos, &idx) in filtered.iter().enumerate().take(end + 1).skip(start) {
                    if pos != active_pos
                        && let Some(p) = photos_slice.get(idx)
                    {
                        neighbor_keys.push(p.key.clone());
                    }
                }
            }
            let ready_paths: Vec<Option<PathBuf>> = filtered
                .iter()
                .map(|&idx| {
                    let p = &photos_slice[idx];
                    self.mtp_previews
                        .full_ready
                        .contains(&p.key)
                        .then(|| p.display_path().map(Path::to_path_buf))
                        .flatten()
                })
                .collect();
            self.decode_cache
                .request_window(self.decode_generation, active_pos, &ready_paths);
            if let Some(key) = active_key {
                self.ensure_mtp_full_requested(&key, true);
            }
            for key in neighbor_keys {
                self.ensure_mtp_full_requested(&key, false);
            }
            return;
        }

        let paths: Vec<Option<PathBuf>> = filtered
            .iter()
            .map(|&idx| photos_slice[idx].display_path().map(Path::to_path_buf))
            .collect();
        self.decode_cache
            .request_window(self.decode_generation, active_pos, &paths);
    }

    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let title = if let Some(ing) = self.session.ingest() {
            let source = if ing.source_label.is_empty() {
                "Ingest"
            } else {
                ing.source_label.as_str()
            };
            if let Some(photo) = self.active_photo() {
                format!("iv — Ingest — {source} — {}", photo.stem)
            } else {
                format!("iv — Ingest — {source}")
            }
        } else if let Some(shoot) = self.session.shoot() {
            let folder = shoot
                .root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("iv");
            if let Some(gallery) = self.session.active_gallery() {
                if let Some(photo) = self.active_photo() {
                    let filename = photo
                        .display_path()
                        .and_then(|p| p.file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or(&photo.stem);
                    format!(
                        "iv [Read-Only] — {folder} / {} — {filename}",
                        gallery.rel_path
                    )
                } else {
                    format!("iv [Read-Only] — {folder} / {}", gallery.rel_path)
                }
            } else {
                let prefix = if self.session.is_offline_read_only() {
                    "iv [Offline]"
                } else {
                    "iv"
                };
                if let Some(photo) = self.active_photo() {
                    let suffix = photo.variant_suffix().unwrap_or_default();
                    format!("{prefix} — {folder} — {}{suffix}", photo.stem)
                } else {
                    format!("{prefix} — {folder}")
                }
            }
        } else {
            "iv".to_string()
        };
        if title != self.last_window_title {
            self.last_window_title = title.clone();
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    /// Renders one frame of the `iv` desktop UI into `ui`.
    pub fn show_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        if self.egui_ctx.is_none() {
            self.egui_ctx = Some(ctx.clone());
            let ctx_wake = ctx.clone();
            self.decode_cache
                .set_repaint_callback(Arc::new(move || ctx_wake.request_repaint()));
        }

        let bg_updated = self.poll_background();
        if bg_updated {
            ctx.request_repaint();
        }

        if ctx.input(|i| i.viewport().close_requested()) {
            if self.session.execute_in_flight() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.set_status("Execute in progress; please wait…");
            } else if self.session.ingest_executing() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.set_status("Ingest in progress; please wait…");
            } else if self.session.ingest_has_unexecuted_changes() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.apply_widget(WidgetEvent::IngestRequestQuit);
            } else {
                self.jobs.cancel_all_cache_jobs();
            }
        }

        // Handle dropped files/folders
        let dropped_path =
            ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(path) = dropped_path {
            if self.session.ingest_open() {
                self.open_ingest(Some(path));
            } else {
                self.open_target(&path);
            }
        }

        // Route keyboard input cleanly before rendering panels so Mode::Command / Vi chords
        // never leak into focused buttons or sliders, unless a TextEdit has focus.
        let text_edit_focused = ctx.text_edit_focused();
        let can_peek_backslash = self.session.can_peek_backslash(text_edit_focused);

        if !text_edit_focused {
            let (events, mods) = ctx.input(|i| (i.events.clone(), i.modifiers));
            let was_in_command = self.session.mode() == Mode::Command;
            let key_events = translate_egui_events(&events, mods);
            let had_keys = !key_events.is_empty();
            for kev in key_events {
                if can_peek_backslash && kev.key == "\\" && !kev.ctrl && !kev.alt {
                    continue;
                }
                self.handle_key_event(kev);
            }
            let consumption = self.session.input_consumption(was_in_command, had_keys);
            if consumption.should_filter() {
                ctx.input_mut(|i| {
                    i.events.retain(|ev| match ev {
                        egui::Event::Text(_) => false,
                        egui::Event::Key { key, modifiers, .. } => {
                            consumption.retain_key(KeyRetentionQuery {
                                is_tab: *key == Key::Tab,
                                ascii_char: egui_key_to_ascii_char(*key),
                                ctrl: modifiers.ctrl,
                                alt: modifiers.alt,
                                shift: modifiers.shift,
                                command: modifiers.command || modifiers.mac_cmd,
                            })
                        }
                        _ => true,
                    });
                });
            }
        }

        let sidebar_rows = ((ui.available_height() - 70.0) / 24.0).floor().max(2.0) as usize;
        self.apply_widget(WidgetEvent::SetSidebarVisibleRows(sidebar_rows));

        self.sync_window_title(&ctx);

        // 1. Config warning banner (non-crashing) + offline read-only banner
        if let Some(err) = self.session.config_error().map(str::to_owned)
            && show_config_error_banner(ui, &err, &self.config_path)
        {
            self.apply_widget(WidgetEvent::DismissConfigError);
        }
        if let Some(banner) = self.session.offline_drive_banner() {
            show_offline_shoot_banner(ui, &banner.drive_name, &banner.root_path);
        }
        if !self.session.ingest_open()
            && !self.session.is_offline_read_only()
            && !self.session.galleries().is_empty()
        {
            let shoot_count = self.session.shoot().map_or(0, |s| s.photos.len());
            match show_gallery_bar(
                ui,
                shoot_count,
                self.session.galleries(),
                self.session.active_gallery_rel_path(),
            ) {
                GalleryBarAction::None => {}
                GalleryBarAction::SelectShoot => {
                    self.apply_widget(WidgetEvent::SelectShootView);
                }
                GalleryBarAction::SelectGallery(rel) => {
                    self.apply_widget(WidgetEvent::SelectGallery(rel));
                }
            }
        }

        let backslash_down = ctx.input(|i| i.key_down(Key::Backslash));
        let peeking_original = self
            .session
            .is_peeking_original(text_edit_focused, backslash_down);

        // 2. Bottom status bar / : command prompt
        let filtered = self.session.filtered_indices();
        let filtered_pos = self
            .session
            .active_idx()
            .and_then(|idx| filtered.iter().position(|&p| p == idx));
        let total_photos = self.session.active_photos().map_or(0, <[PhotoItem]>::len);
        let pending_exec = self.session.execute_pending_count();
        let execute_in_flight = self.session.active_shoot_executing();
        let status_msg = self.session.status_message();
        let variant_badge = if !self.session.ingest_open() && !self.session.is_gallery_open() {
            if let (Some(photos), Some(idx)) =
                (self.session.active_photos(), self.session.active_idx())
            {
                variant_group_badge(photos, idx).map(|(pos, total, vid)| match vid {
                    Some(id) => format!("{pos}/{total} · _{id:02}"),
                    None => format!("{pos}/{total}"),
                })
            } else {
                None
            }
        } else {
            None
        };

        let bar_action = show_status_bar(
            ui,
            &StatusBarState {
                mode: self.session.mode(),
                command_buffer: self.session.command_buffer(),
                pending_sequence: self.session.pending_sequence(),
                filter: self.session.filter(),
                filtered_pos,
                filtered_total: filtered.len(),
                total_photos,
                active_photo: self.session.active_photo(),
                zoomed: self.viewport.is_zoomed(),
                grid_view: self.session.grid_view(),
                sidebar_open: self.session.sidebar_open(),
                histogram_open: self.session.histogram_open(),
                pending_execute_count: pending_exec,
                execute_in_flight,
                status_message: status_msg,
                peeking_original,
                read_only: self.session.is_view_read_only(),
                gallery_label: self.session.active_gallery_rel_path(),
                variant_badge: variant_badge.as_deref(),
            },
        );
        match bar_action {
            StatusBarAction::None => {}
            StatusBarAction::ToggleSidebar => self.apply_widget(WidgetEvent::ToggleSidebar),
            StatusBarAction::ToggleHistogram => self.apply_widget(WidgetEvent::ToggleHistogram),
            StatusBarAction::ToggleGrid => self.apply_widget(WidgetEvent::ToggleGrid),
            StatusBarAction::ToggleCrop => self.apply_widget(WidgetEvent::EnterCropFromStatusBar),
            StatusBarAction::CycleFilter => self.apply_widget(WidgetEvent::CycleFilter),
            StatusBarAction::Execute => self.apply_widget(WidgetEvent::RequestExecute),
            StatusBarAction::ToggleHelp => self.apply_widget(WidgetEvent::ToggleHelp),
        }

        // 3. Collapsible Library Sidebar
        if self.session.sidebar_open() {
            let scroll_sidebar = self.session.take_scroll_sidebar_to_selected();
            let active_root = self.session.shoot().map(|s| s.root.as_path());
            let active_offline_shoot = self
                .session
                .offline_shoot_notice()
                .map(|n| n.abs_path.as_path());
            let active_ingest_source = self.session.ingest().and_then(|s| s.source_path.as_deref());
            let tree_rows = self.session.sidebar_tree_rows();
            let filter_active = self.session.sidebar_filter_active();
            let fuzzy_matches = if filter_active {
                self.session.sidebar_fuzzy_matches()
            } else {
                Vec::new()
            };
            let busy_shoots = self.session.busy_shoots();
            let sidebar_action = show_library_sidebar(
                ui,
                &LibrarySidebarInput {
                    drives: self.session.drives(),
                    tree_rows: &tree_rows,
                    detected_sources: self.session.detected_sources(),
                    active_ingest_source,
                    active_shoot_root: active_root,
                    active_offline_shoot,
                    selected_target: self.session.sidebar_selected_target(),
                    filter_active,
                    filter_query: self.session.sidebar_filter_query(),
                    filter_selected_idx: self.session.sidebar_filter_selected_idx(),
                    fuzzy_matches: &fuzzy_matches,
                    sidebar_focused: self.session.sidebar_focused(),
                    scroll_to_selected: scroll_sidebar,
                    config_path: &self.config_path,
                    library_scanning: self.session.library_scanning(),
                    caching_drive_root: self.session.drive_cache_in_flight(),
                    busy_shoots: &busy_shoots,
                },
            );
            match sidebar_action {
                SidebarAction::None => {}
                SidebarAction::OpenShoot(path) => {
                    self.apply_widget(WidgetEvent::SidebarOpenShoot(path));
                }
                SidebarAction::OpenIngestSource(path) => {
                    self.apply_widget(WidgetEvent::SidebarOpenIngestSource(path));
                }
                SidebarAction::ToggleNode(target) => {
                    self.apply_widget(WidgetEvent::SidebarToggleNode(target));
                }
                SidebarAction::StartFilter => {
                    self.apply_widget(WidgetEvent::SidebarStartFilter);
                }
                SidebarAction::ClearFilter => {
                    self.apply_widget(WidgetEvent::SidebarClearFilter);
                }
                SidebarAction::JumpToShoot(path) => {
                    self.apply_widget(WidgetEvent::SidebarJumpToShoot(path));
                }
                SidebarAction::CacheDrive(path) => {
                    self.apply_widget(WidgetEvent::SidebarCacheDrive(path));
                }
                SidebarAction::RefreshLibrary => {
                    self.apply_widget(WidgetEvent::SidebarRefreshLibrary);
                }
                SidebarAction::Collapse => self.apply_widget(WidgetEvent::SidebarCollapse),
            }
        }

        let job_snapshots = self.jobs.snapshots();
        let toast_visible = self.session.has_hud_overlay(!job_snapshots.is_empty());

        // 4. Floating Crop & Straighten toolbar ('c') + Interactive Histogram ('H')
        if self.session.mode() == Mode::Crop
            && !self.session.grid_view()
            && !peeking_original
            && !self.session.help_open()
            && let Some(active) = self.session.active_photo()
            && active.jpeg_path.is_some()
        {
            let dims = self.active_upright_dims();
            let toolbar = show_crop_toolbar(&ctx, active.edit, dims);
            self.apply_widget(WidgetEvent::SetStraightenDragging(
                toolbar.straighten_dragging,
            ));
            if let Some(updated) = toolbar.updated_edit {
                self.apply_widget(WidgetEvent::SetEdit(updated));
            }
            if toolbar.drag_finished {
                self.apply_widget(WidgetEvent::EndEditDrag);
            }
            if toolbar.close_requested {
                self.apply_widget(WidgetEvent::CloseCropToolbar);
            }
        } else if self.session.straighten_dragging() {
            self.apply_widget(WidgetEvent::SetStraightenDragging(false));
        }

        if self.session.histogram_open()
            && !self.session.grid_view()
            && self.session.active_photos().is_some()
            && !self.session.help_open()
        {
            let hist_edit = if peeking_original {
                EditParams::default()
            } else {
                self.session
                    .active_photo()
                    .map_or_else(EditParams::default, |p| p.edit)
            };
            let active_histogram = self.active_histogram(&hist_edit);
            let editable_edit = if peeking_original || self.session.is_view_read_only() {
                None
            } else {
                self.session
                    .active_photo()
                    .filter(|p| p.jpeg_path.is_some())
                    .map(|p| p.edit)
            };
            let HistogramOverlayOutput {
                updated_edit,
                drag_finished,
                mode_toggled,
                auto_levels_requested,
                close_requested,
            } = show_histogram_overlay(
                &ctx,
                active_histogram.as_ref(),
                self.session.histogram_mode(),
                editable_edit,
                toast_visible,
            );
            if mode_toggled {
                self.apply_widget(WidgetEvent::ToggleHistogramMode);
            }
            if auto_levels_requested {
                self.apply_widget(WidgetEvent::RequestAutoLevels);
            } else if let Some(updated) = updated_edit {
                self.apply_widget(WidgetEvent::SetEdit(updated));
            }
            if drag_finished {
                self.apply_widget(WidgetEvent::EndEditDrag);
            }
            if close_requested {
                self.apply_widget(WidgetEvent::CloseHistogram);
            }
        }

        // 5. Central Viewport / Grid / Landing view
        let mut decode_pending_active = false;
        let mut grid_pending_thumbs = 0usize;

        CentralPanel::no_frame().show(ui, |ui| {
            let central_rect = ui.available_rect_before_wrap();
            if self.session.sidebar_focused()
                && ui.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer
                            .interact_pos()
                            .is_some_and(|p| central_rect.contains(p))
                })
            {
                self.apply_widget(WidgetEvent::UnfocusSidebar);
            }
            if let Some(ingest_state) = self.session.ingest() {
                let top_action = show_ingest_top_panel(ui, ingest_state);
                let show_empty = ingest_state.source_path.is_none()
                    || ingest_state.scanning
                    || ingest_state.scan_error.is_some()
                    || ingest_state.photos.is_empty();
                let modal_action = show_ingest_modals(&ctx, ingest_state);
                let empty_action = if show_empty {
                    show_ingest_empty_or_status(ui, ingest_state)
                } else {
                    IngestViewAction::None
                };
                for ingest_action in [top_action, empty_action, modal_action] {
                    match ingest_action {
                        IngestViewAction::None => {}
                        IngestViewAction::SelectRoot(idx) => {
                            self.apply_widget(WidgetEvent::IngestSelectRoot(idx));
                        }
                        IngestViewAction::SelectMtpStorage(storage_id) => {
                            self.apply_widget(WidgetEvent::IngestSelectMtpStorage(storage_id));
                        }
                        IngestViewAction::ReleaseGvfsAndRetry => {
                            self.apply_widget(WidgetEvent::IngestReleaseGvfsAndRetry);
                        }
                        IngestViewAction::OpenPlanModal => {
                            self.apply_widget(WidgetEvent::IngestOpenPlanModal);
                        }
                        IngestViewAction::ConfirmExecute => {
                            self.apply_widget(WidgetEvent::IngestConfirmExecute);
                        }
                        IngestViewAction::CancelPlanModal => {
                            self.apply_widget(WidgetEvent::IngestCancelPlanModal);
                        }
                        IngestViewAction::Close => {
                            self.apply_widget(WidgetEvent::IngestClose);
                        }
                        IngestViewAction::ConfirmDiscard => {
                            self.apply_widget(WidgetEvent::IngestConfirmDiscard);
                        }
                        IngestViewAction::CancelDiscard => {
                            self.apply_widget(WidgetEvent::IngestCancelDiscard);
                        }
                        IngestViewAction::ToggleShowHandled => {
                            self.apply_widget(WidgetEvent::IngestToggleShowHandled);
                        }
                        IngestViewAction::SetTargetByDate => {
                            self.apply_widget(WidgetEvent::IngestSetTargetByDate);
                        }
                        IngestViewAction::SetNamedShootSlug(slug) => {
                            self.apply_widget(WidgetEvent::IngestSetNamedShootSlug(slug));
                        }
                        IngestViewAction::ClearSelection => {
                            self.apply_widget(WidgetEvent::IngestClearSelection);
                        }
                        IngestViewAction::SelectAllVisible => {
                            self.apply_widget(WidgetEvent::IngestSelectAllVisible);
                        }
                    }
                }
                if show_empty {
                    return;
                }
            }
            if self.session.active_photos().is_none() {
                let rect = ui.available_rect_before_wrap();
                ui.painter().rect_filled(rect, 0.0, CANVAS_BG);
                if let Some(notice) = self.session.offline_shoot_notice() {
                    ui.centered_and_justified(|ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(rect.height() * 0.25);
                            ui.label(
                                RichText::new("OFFLINE SHOOT — READ ONLY")
                                    .size(16.0)
                                    .strong()
                                    .color(AMBER_DEEP),
                            );
                            ui.add_space(8.0);
                            ui.label(
                                RichText::new(&notice.rel_path)
                                    .monospace()
                                    .size(15.0)
                                    .color(TITLE_SLATE),
                            );
                            ui.add_space(6.0);
                            ui.label(
                                RichText::new(format!(
                                    "Library Root '{}' is disconnected ({}).",
                                    notice.drive_name,
                                    notice.root_path.display()
                                ))
                                .size(13.5)
                                .color(TEXT_MUTED_165),
                            );
                            ui.add_space(4.0);
                            ui.label(
                                RichText::new(format!(
                                    "Cached summary: {} total · {} new · {} kept",
                                    notice.counts.total,
                                    notice.counts.unhandled,
                                    notice.counts.kept
                                ))
                                .monospace()
                                .size(12.0)
                                .color(TEXT_MUTED_135),
                            );
                            ui.add_space(10.0);
                            ui.label(
                                RichText::new(
                                    "Connect the drive to view full-resolution photos, edit, or run :cache-drive for offline previews.",
                                )
                                .size(12.5)
                                .color(SKY_ACCENT),
                            );
                        });
                    });
                    return;
                }
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(rect.height() * 0.25);
                        ui.label(
                            RichText::new("iv")
                                .size(36.0)
                                .strong()
                                .color(TITLE_SLATE),
                        );
                        ui.label(
                            RichText::new(APP_VERSION)
                                .monospace()
                                .size(12.5)
                                .color(TEXT_MUTED_135),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "Select a shoot from the sidebar, drag a folder here, or run :open <path>",
                            )
                            .size(14.0)
                            .color(TEXT_MUTED_165),
                        );
                        ui.add_space(12.0);
                        let online_count: usize = self
                            .session
                            .drives()
                            .iter()
                            .filter(|d| d.status == DriveStatus::Online)
                            .map(|d| d.shoots.len())
                            .sum();
                        if online_count == 0 && !self.session.library_scanning() {
                            ui.label(
                                RichText::new(format!(
                                    "Config file: {}",
                                    self.config_path.display()
                                ))
                                .monospace()
                                .size(12.0)
                                .color(SKY_ACCENT),
                            );
                        }
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Press ? for keyboard shortcuts")
                                .size(12.0)
                                .color(TEXT_MUTED_130),
                        );
                    });
                });
                return;
            }

            if self.session.grid_view() {
                let filtered = self.session.filtered_indices();
                let scroll_flag = self.session.take_scroll_grid_to_active();
                let active_idx = self.session.active_idx();
                let is_mtp_ingest = self.session.ingest().is_some_and(|i| i.is_mtp);
                let grid_out = {
                    let photos = self.session.active_photos().unwrap();
                    let selected_keys = self.session.ingest().map(|ing| &ing.selected_keys);
                    let thumb_overrides = is_mtp_ingest.then_some(&self.mtp_previews.thumbs);
                    let defer_keys = is_mtp_ingest.then_some(&self.mtp_previews.failed_thumbs);
                    show_grid_view_with_selection(
                        ui,
                        &mut self.grid,
                        &self.decode_cache,
                        photos,
                        &filtered,
                        active_idx,
                        scroll_flag,
                        selected_keys,
                        thumb_overrides,
                        defer_keys,
                    )
                };
                if is_mtp_ingest {
                    let to_fetch: Vec<(String, u64)> = self
                        .session
                        .active_photos()
                        .map(|photos| {
                            grid_out
                                .missing_mtp_indices
                                .iter()
                                .filter_map(|&idx| {
                                    let p = photos.get(idx)?;
                                    let (handle, _, _) = self.mtp_handle_for_item(&p.key)?;
                                    Some((p.key.clone(), handle))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    for (item_id, handle) in to_fetch {
                        if self.mtp_previews.in_flight_thumbs.insert(handle) {
                            let _ = self.mtp_host.request_thumb(item_id, handle);
                        }
                    }
                }
                self.apply_widget(WidgetEvent::SetGridCols(grid_out.cols));
                grid_pending_thumbs = grid_out.pending_thumbnails;
                if let Some(clicked_idx) = grid_out.clicked_photo_idx {
                    self.apply_widget(WidgetEvent::GridClickPhoto(clicked_idx));
                }
                if grid_out.open_single {
                    self.apply_widget(WidgetEvent::GridOpenSingle);
                }
                return;
            }

            if let Some(active) = self.session.active_photo().cloned() {
                let is_mtp_ingest = self.session.ingest().is_some_and(|i| i.is_mtp);
                let mtp_ready = !is_mtp_ingest || self.mtp_previews.full_ready.contains(&active.key);
                if is_mtp_ingest && !mtp_ready {
                    self.ensure_mtp_full_requested(&active.key, true);
                }
                let display_path = if mtp_ready {
                    active.display_path().map(Path::to_path_buf)
                } else {
                    None
                };
                let cached_img = display_path
                    .as_deref()
                    .and_then(|p| self.decode_cache.get_full(p));
                let decode_error = if !mtp_ready {
                    self.mtp_previews.full_errors.get(&active.key).cloned()
                } else {
                    display_path
                        .as_deref()
                        .filter(|_| cached_img.is_none())
                        .and_then(|p| self.decode_cache.get_full_error(p))
                };
                decode_pending_active = (!mtp_ready && decode_error.is_none())
                    || (display_path.is_some() && cached_img.is_none() && decode_error.is_none());
                if mtp_ready && decode_pending_active && let Some(path) = display_path.as_deref() {
                    self.decode_cache
                        .ensure_full_requested(self.decode_generation, path);
                }

                let photo_key = display_path
                    .as_ref()
                    .map_or_else(|| active.key.clone(), |p| p.to_string_lossy().into_owned());
                let mut draft_edit = if peeking_original {
                    EditParams::default()
                } else {
                    active.edit
                };
                let crop_mode = self.session.mode() == Mode::Crop
                    && active.jpeg_path.is_some()
                    && !peeking_original;

                let vp_out = show_photo_viewport(
                    ui,
                    &mut self.viewport,
                    PhotoViewportInput {
                        photo_key: &photo_key,
                        generation: self.decode_generation,
                        image: cached_img,
                        crop_mode,
                        straighten_dragging: self.session.straighten_dragging(),
                        is_decoding: decode_pending_active,
                        decode_error: decode_error.as_deref(),
                    },
                    &mut draft_edit,
                );
                if vp_out.edit_changed && !peeking_original && !self.session.is_view_read_only() {
                    self.apply_widget(WidgetEvent::SetEdit(draft_edit));
                }
                if vp_out.drag_finished {
                    self.apply_widget(WidgetEvent::EndEditDrag);
                }
            } else {
                let empty_msg = if let Some(ing) = self.session.ingest()
                    && !ing.photos.is_empty()
                    && !ing.show_handled
                    && ing.hidden_count() > 0
                {
                    format!(
                        "All {} photo(s) on this source are handled or queued/ingesting — click \"Show handled\" to reveal them",
                        ing.hidden_count()
                    )
                } else {
                    "No photos in current view".to_string()
                };
                let rect = ui.available_rect_before_wrap();
                ui.painter().rect_filled(rect, 0.0, CANVAS_BG);
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    empty_msg,
                    egui::FontId::proportional(15.0),
                    TEXT_PLACEHOLDER,
                );
            }
        });

        // 6. Unified top-right background jobs & completion summaries HUD
        let hud_action = show_background_jobs_hud(
            &ctx,
            &BackgroundHudInput {
                jobs: &job_snapshots,
                summaries: self.session.job_summaries(),
                ingest_open: self.session.ingest_open(),
                ingest_remaining_count: self.session.ingest_remaining_unhandled_count(),
            },
        );
        match hud_action {
            BackgroundHudAction::None => {}
            BackgroundHudAction::CancelJob(id) => {
                self.apply_widget(WidgetEvent::CancelBackgroundJob(id));
            }
            BackgroundHudAction::DismissSummary(id) => {
                self.apply_widget(WidgetEvent::DismissJobSummary(id));
            }
            BackgroundHudAction::DismissAllSummaries => {
                self.apply_widget(WidgetEvent::DismissAllJobSummaries);
            }
            BackgroundHudAction::OpenShoot(path) => {
                self.apply_widget(WidgetEvent::IngestOpenResultShoot(path));
            }
            BackgroundHudAction::ContinueIngestBrowsing(id) => {
                self.apply_widget(WidgetEvent::IngestContinueBrowsing(id));
            }
            BackgroundHudAction::ShowHandledIngest => {
                self.apply_widget(WidgetEvent::IngestToggleShowHandled);
            }
            BackgroundHudAction::CloseIngest => {
                self.apply_widget(WidgetEvent::IngestClose);
            }
        }

        // 7. '?' Modal Cheatsheet
        if self.session.help_open() && show_help_modal(&ctx, self.session.key_router()) {
            self.apply_widget(WidgetEvent::CloseHelp);
        }

        // Re-arm deterministic timers after this frame's key/widget transitions.
        let tick_fx = self.session.tick(Instant::now());
        self.run_effects(tick_fx);

        // Gentle safety-net repaint while background work is active; workers wake the UI
        // immediately on completion/progress via ctx.request_repaint().
        if decode_pending_active
            || grid_pending_thumbs > 0
            || self.session.library_scanning()
            || self.session.execute_in_flight()
            || self.session.ingest_executing()
            || self.jobs.has_any_active_or_queued()
            || self.session.ingest().is_some_and(|s| s.scanning)
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
    }
}

impl eframe::App for IvApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show_ui(ui);
    }

    fn on_exit(&mut self) {
        self.jobs.shutdown_and_join();
        self.poll_background();
        self.flush_if_dirty();
    }
}
