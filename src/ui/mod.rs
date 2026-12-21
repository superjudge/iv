pub mod command;
pub mod grid;
mod input;
pub mod keymap;
pub mod overlays;
pub mod session;
pub mod sidebar;
pub(crate) mod theme;
pub mod viewport;

#[cfg(test)]
mod tests;

pub use input::translate_egui_events;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::TryRecvError;
use egui::{Align2, CentralPanel, Key, RichText};

use crate::config::{Config, load_or_init_config};
use crate::decode::cache::DecodeCache;
use crate::decode::{DecodedImage, ExifHeader, read_exif_header};
use crate::histogram::{HistogramData, HistogramMode, compute_auto_levels, compute_histogram};
use crate::model::EditParams;
use crate::shoot::execute::{ExecuteProgress, ExecuteSummary, execute_shoot};
use crate::shoot::library::{DriveStatus, LibraryDriveState, scan_library};
use crate::shoot::{
    PhotoItem, Shoot, apply_hydrated_exif, open_shoot_fast, reconcile_shoot_in_place,
};

use self::grid::{GridState, show_grid_view};
use self::input::egui_key_to_ascii_char;
use self::keymap::{Action, Filter, KeyEvent, Mode};
use self::overlays::{
    APP_VERSION, HistogramOverlayOutput, StatusBarAction, StatusBarState, show_config_error_banner,
    show_crop_toolbar, show_execute_toast, show_help_modal, show_histogram_overlay,
    show_status_bar,
};
use self::session::{
    KeyRetentionQuery, SessionCommand, SessionCtx, SessionEffects, UiSession, ViewportEffect,
    WidgetEvent,
};
use self::sidebar::{LibrarySidebarInput, SidebarAction, show_library_sidebar};
use self::theme::{
    CANVAS_BG, SKY_ACCENT, TEXT_MUTED_130, TEXT_MUTED_135, TEXT_MUTED_165, TEXT_PLACEHOLDER,
    TITLE_SLATE,
};
use self::viewport::{PhotoViewportInput, ViewportState, show_photo_viewport};

const AUTO_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);
const STATUS_MSG_TTL: Duration = Duration::from_secs(5);
const EXECUTE_TOAST_TTL: Duration = Duration::from_secs(3);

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

#[derive(Default)]
struct ExecuteWorker {
    handle: Option<std::thread::JoinHandle<()>>,
    progress_rx: Option<crossbeam_channel::Receiver<ExecuteProgress>>,
    done_rx: Option<crossbeam_channel::Receiver<(Shoot, Result<ExecuteSummary, String>)>>,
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
}

/// Main `iv` desktop application state implementing `eframe::App`.
pub struct IvApp {
    config_path: PathBuf,
    has_real_config_path: bool,
    library_cache_path: PathBuf,
    library_rx: Option<crossbeam_channel::Receiver<Vec<LibraryDriveState>>>,
    library_scanning: bool,
    session: UiSession,
    decode_cache: DecodeCache,
    decode_generation: u64,
    viewport: ViewportState,
    grid: GridState,
    histogram_cached: Option<(HistogramCacheKey, HistogramData)>,
    execute: ExecuteWorker,
    lazy_exif_checked: HashSet<String>,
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
        });
        if launch_target.is_none() {
            app.start_library_scan();
        }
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

        let session = UiSession::new(config, config_error, drives, sidebar_open);

        let decode_cache = DecodeCache::new(workers);
        if let Some(ctx_wake) = egui_ctx.clone() {
            decode_cache.set_repaint_callback(Arc::new(move || ctx_wake.request_repaint()));
        }

        let mut app = Self {
            config_path,
            has_real_config_path,
            library_cache_path,
            library_rx: None,
            library_scanning: false,
            session,
            decode_cache,
            decode_generation: 1,
            viewport: ViewportState::default(),
            grid: GridState::default(),
            histogram_cached: None,
            execute: ExecuteWorker::default(),
            lazy_exif_checked: HashSet::new(),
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

    pub fn drives(&self) -> &[LibraryDriveState] {
        self.session.drives()
    }

    pub fn execute_in_flight(&self) -> bool {
        self.session.execute_in_flight()
    }

    pub fn last_execute_summary(&self) -> Option<&ExecuteSummary> {
        self.session.execute_last_summary()
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.session.set_status(msg, Instant::now());
    }

    fn ensure_active_exif_populated(&mut self) {
        let Some(idx) = self.session.active_idx() else {
            return;
        };
        let lazy_checked = &mut self.lazy_exif_checked;
        let Some(shoot) = self.session.shoot_mut() else {
            return;
        };
        let Some(photo) = shoot.photos.get_mut(idx) else {
            return;
        };
        if (!photo.exif.is_empty() && photo.capture_time.is_some())
            || !lazy_checked.insert(photo.key.clone())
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
            self.lazy_exif_checked.clear();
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
        if effects.cache.pending_count {
            self.session.recompute_pending_count();
        }
        if effects.cache.decode_window {
            self.request_decode_window();
        }

        // 3. Ordered imperative commands.
        for cmd in effects.commands {
            match cmd {
                SessionCommand::FlushManifest => self.flush_if_dirty(),
                SessionCommand::OpenTarget { path, hide_sidebar } => {
                    if self.open_target(&path) && hide_sidebar {
                        self.session.set_sidebar_open(false);
                    }
                }
                SessionCommand::ReloadCurrent => self.reload_current(),
                SessionCommand::StartLibraryScan => self.start_library_scan(),
                SessionCommand::StartExecute => self.start_execute(),
                SessionCommand::ComputeAutoLevels => self.compute_and_apply_auto_levels(),
                SessionCommand::CloseWindow => {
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
        self.session.clear_last_edit_at();
        let Some(shoot) = self.session.shoot_mut() else {
            return;
        };
        if !shoot.manifest_dirty {
            return;
        }
        if let Err(err) = shoot.save_if_dirty() {
            tracing::warn!(error = %err, "failed to save .iv.json");
            let msg = format!("Failed to save .iv.json: {err}");
            self.session.set_status(msg, Instant::now());
        } else {
            self.session.sync_active_shoot_counts_into_drives();
        }
    }

    fn apply_executed_shoot(&mut self, updated_shoot: Shoot) {
        let prev_key = self.active_photo().map(|p| p.key.clone());
        let next_active = prev_key
            .as_deref()
            .and_then(|k| updated_shoot.photos.iter().position(|p| p.key == k))
            .or_else(|| (!updated_shoot.photos.is_empty()).then_some(0));

        self.session
            .set_shoot_and_active(Some(updated_shoot), next_active);
        self.session.ensure_active_in_filter();
        if self.session.active_idx().is_none() {
            self.session.exit_crop_mode();
        }
        self.decode_generation += 1;
        self.grid.clear();
        self.session.sync_active_shoot_counts_into_drives();
        self.session.recompute_pending_count();
        self.request_decode_window();
    }

    /// Polls background decode, library scan, and `execute` channels. Returns `true` if state updated.
    pub fn poll_background(&mut self) -> bool {
        let mut updated = self.decode_cache.poll_updates();

        if let Some(rx) = &self.library_rx {
            match rx.try_recv() {
                Ok(drives) => {
                    self.session.set_drives(drives);
                    self.library_scanning = false;
                    self.library_rx = None;
                    self.session.sync_active_shoot_counts_into_drives();
                    self.session.sync_sidebar_selection();
                    updated = true;
                }
                Err(TryRecvError::Disconnected) => {
                    self.library_scanning = false;
                    self.library_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = &self.exif_scan_rx {
            match rx.try_recv() {
                Ok((gen_id, shoot_root, headers)) => {
                    self.exif_scan_rx = None;
                    if gen_id == self.exif_scan_generation.load(Ordering::Relaxed) {
                        let prev_key = self.session.active_photo().map(|p| p.key.clone());
                        let hydrated = if let Some(shoot) = self.session.shoot_mut()
                            && shoot.root == shoot_root
                        {
                            if apply_hydrated_exif(shoot, headers) {
                                let new_idx = prev_key
                                    .as_deref()
                                    .and_then(|k| shoot.photos.iter().position(|p| p.key == k));
                                Some(new_idx)
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(new_idx) = hydrated {
                            if let Some(idx) = new_idx {
                                self.session.set_active_idx(Some(idx));
                            }
                            self.request_decode_window();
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

        if let Some(rx) = &self.execute.progress_rx {
            while let Ok(progress) = rx.try_recv() {
                self.session.set_execute_progress(progress);
                updated = true;
            }
        }

        let done_msg = self
            .execute
            .done_rx
            .as_ref()
            .and_then(|rx| match rx.try_recv() {
                Ok(res) => Some(Ok(res)),
                Err(TryRecvError::Disconnected) => Some(Err(())),
                Err(TryRecvError::Empty) => None,
            });

        if let Some(done) = done_msg {
            if let Some(handle) = self.execute.handle.take() {
                let _ = handle.join();
            }
            self.execute.progress_rx = None;
            self.execute.done_rx = None;
            match done {
                Ok((updated_shoot, Ok(summary))) => {
                    self.apply_executed_shoot(updated_shoot);
                    self.session.finish_execute_ok(summary, Instant::now());
                    updated = true;
                }
                Ok((updated_shoot, Err(err_msg))) => {
                    // CR-0003 INV-9 / EDGE-10: adopt progressed `Shoot` on accessible-root error so
                    // autosave cannot clobber checkpointed `.iv.json`, while ignoring panic sentinels.
                    let should_adopt = self.session.shoot().is_some_and(|cur| {
                        updated_shoot.root == cur.root
                            && updated_shoot.root.is_dir()
                            && updated_shoot != *cur
                    });
                    if should_adopt {
                        self.apply_executed_shoot(updated_shoot);
                    }
                    self.session.finish_execute_err(err_msg);
                    updated = true;
                }
                Err(()) => {
                    self.session
                        .finish_execute_err("Execute worker disconnected unexpectedly".into());
                    updated = true;
                }
            }
        }

        if self
            .session
            .expire_execute_toast_if_older_than(Instant::now(), EXECUTE_TOAST_TTL)
        {
            updated = true;
        }

        self.session
            .expire_status_if_older_than(Instant::now(), STATUS_MSG_TTL);

        updated
    }

    fn open_target(&mut self, target: &Path) -> bool {
        if self.session.execute_in_flight() {
            self.set_status("Execute in progress; wait for completion before switching shoots");
            return false;
        }
        self.flush_if_dirty();

        let (shoot_dir, target_file): (&Path, Option<&Path>) = if target.is_file() {
            let parent = target
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            (parent, Some(target))
        } else {
            (target, None)
        };

        match open_shoot_fast(shoot_dir) {
            Ok((shoot, pending_exif)) => {
                let target_canon = target_file.and_then(|p| std::fs::canonicalize(p).ok());
                let selected_idx = target_file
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
                            matches_path(p.jpeg_path.as_ref()) || matches_path(p.raw_path.as_ref())
                        })
                    })
                    .or_else(|| (!shoot.photos.is_empty()).then_some(0));

                let my_gen = self.exif_scan_generation.fetch_add(1, Ordering::Relaxed) + 1;
                self.exif_scan_rx = None;
                let shoot_root_clone = shoot.root.clone();
                let switching_shoot = self.session.shoot().is_none_or(|s| s.root != shoot.root);

                self.session.set_shoot_and_active(Some(shoot), selected_idx);
                self.session.set_sidebar_focused(false);
                self.lazy_exif_checked.clear();
                self.session.exit_crop_mode();
                self.session.set_filter_raw(Filter::All);
                self.session.set_grid_view(false);
                self.session.clear_last_edit_at();
                self.session.clear_execute_feedback();
                self.decode_generation += 1;
                if switching_shoot {
                    self.decode_cache.clear_full_cache();
                }
                self.grid.clear();
                self.viewport.reset_view();
                self.session.sync_active_shoot_counts_into_drives();
                self.session.sync_sidebar_selection();
                self.session.recompute_pending_count();
                self.ensure_active_exif_populated();
                self.request_decode_window();

                let mut pending_exif = pending_exif;
                pending_exif.retain(|(key, _)| !self.lazy_exif_checked.contains(key));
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
                self.set_status(format!("Failed to open {}: {err}", target.display()));
                false
            }
        }
    }

    fn reload_current(&mut self) {
        if self.session.execute_in_flight() {
            self.set_status("Execute in progress");
            return;
        }
        if self.has_real_config_path {
            let (cfg, cfg_err) = load_or_init_config(&self.config_path);
            self.session.set_config(cfg);
            self.session.set_config_error(cfg_err);
            self.session.reload_keymap();
        }
        self.exif_scan_generation.fetch_add(1, Ordering::Relaxed);
        self.exif_scan_rx = None;
        self.decode_cache.clear_all();
        self.histogram_cached = None;
        self.lazy_exif_checked.clear();
        let mut shoot_reloaded = false;
        let mut shoot_err: Option<String> = None;
        let prev_key = self.session.active_photo().map(|p| p.key.clone());
        let reconcile_res = self.session.shoot_mut().map(|shoot| {
            let res = reconcile_shoot_in_place(shoot);
            let next_active = prev_key
                .as_deref()
                .and_then(|k| shoot.photos.iter().position(|p| p.key == k))
                .or_else(|| (!shoot.photos.is_empty()).then_some(0));
            (res, next_active)
        });
        if let Some((res, next_active)) = reconcile_res {
            match res {
                Ok(()) => {
                    self.session.set_active_idx(next_active);
                    self.session.ensure_active_in_filter();
                    if self.session.active_idx().is_none() {
                        self.session.exit_crop_mode();
                    }
                    self.decode_generation += 1;
                    self.grid.clear();
                    self.session.sync_active_shoot_counts_into_drives();
                    self.request_decode_window();
                    shoot_reloaded = true;
                }
                Err(err) => {
                    shoot_err = Some(format!("Reload failed: {err}"));
                }
            }
        }
        self.session.recompute_pending_count();
        if !self.session.config().library_roots.is_empty()
            && (self.session.sidebar_open() || !self.session.drives().is_empty())
        {
            self.start_library_scan();
        } else if self.session.config().library_roots.is_empty() && !self.library_scanning {
            self.session.clear_drives();
            self.session.clear_sidebar_selected_path();
        }
        if let Some(err) = shoot_err {
            self.set_status(err);
        } else if self.has_real_config_path && self.session.config_error().is_some() {
            self.set_status("Config reload error (using defaults)");
        } else if let Some(warning) = self.session.key_router().warnings().first().cloned() {
            self.set_status(format!("Keymap warning: {warning}"));
        } else if shoot_reloaded && self.has_real_config_path {
            self.set_status("Shoot and config reloaded");
        } else if shoot_reloaded {
            self.set_status("Shoot reloaded");
        } else if self.has_real_config_path {
            self.set_status("Config reloaded");
        }
    }

    fn start_library_scan(&mut self) {
        if self.library_scanning {
            return;
        }
        let roots = self.session.config().library_roots.clone();
        let cache_path = self.library_cache_path.clone();
        let ctx = self.egui_ctx.clone();
        let (tx, rx) = crossbeam_channel::bounded(1);
        self.library_rx = Some(rx);
        self.library_scanning = true;

        std::thread::Builder::new()
            .name("iv-library-scan".to_string())
            .spawn(move || {
                let states = scan_library(&roots, &cache_path);
                let _ = tx.send(states);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            })
            .expect("failed to spawn library scan thread");
    }

    fn start_execute(&mut self) {
        if self.session.execute_in_flight() {
            self.set_status("Execute already in progress");
            return;
        }
        if self.session.shoot().is_none() {
            self.set_status("No shoot open to execute");
            return;
        }
        self.flush_if_dirty();

        let mut shoot_clone = self.session.shoot().cloned().unwrap();
        let presets = self.session.config().presets.clone();
        let ctx = self.egui_ctx.clone();

        let (prog_tx, prog_rx) = crossbeam_channel::unbounded();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        self.session.set_execute_started();
        self.execute.progress_rx = Some(prog_rx);
        self.execute.done_rx = Some(done_rx);

        let handle = std::thread::Builder::new()
            .name("iv-execute".to_string())
            .spawn(move || {
                let prog_ctx = ctx.clone();
                let (fwd_tx, fwd_rx) = crossbeam_channel::unbounded::<ExecuteProgress>();
                let worker = std::thread::spawn(move || {
                    let res = execute_shoot(&mut shoot_clone, &presets, Some(fwd_tx));
                    (res, shoot_clone)
                });
                while let Ok(p) = fwd_rx.recv() {
                    let _ = prog_tx.send(p);
                    if let Some(c) = &prog_ctx {
                        c.request_repaint();
                    }
                }
                let (res, shoot_out) = worker.join().unwrap_or_else(|_| {
                    (
                        Err(crate::shoot::ShootError::Io(std::io::Error::other(
                            "execute worker panicked",
                        ))),
                        Shoot {
                            root: PathBuf::new(),
                            photos: Vec::new(),
                            manifest_dirty: false,
                            had_manifest_on_disk: false,
                            stale_exports_to_clean: Vec::new(),
                        },
                    )
                });
                let payload = (shoot_out, res.map_err(|err| err.to_string()));
                let _ = done_tx.send(payload);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            })
            .expect("failed to spawn execute thread");
        self.execute.handle = Some(handle);
    }

    #[cfg(test)]
    fn online_shoot_paths(&self) -> Vec<PathBuf> {
        self.session.online_shoot_paths()
    }

    fn request_decode_window(&self) {
        let Some(shoot) = self.session.shoot() else {
            return;
        };
        let filtered = self.session.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        let paths: Vec<Option<PathBuf>> = filtered
            .iter()
            .map(|&idx| shoot.photos[idx].display_path().map(Path::to_path_buf))
            .collect();
        let active_pos = self
            .session
            .active_idx()
            .and_then(|idx| filtered.iter().position(|&p| p == idx))
            .unwrap_or(0);
        self.decode_cache
            .request_window(self.decode_generation, active_pos, &paths);
    }

    fn maybe_flush_debounced_save(&mut self, ctx: &egui::Context) {
        let Some(t) = self.session.last_edit_at() else {
            return;
        };
        if self.session.shoot().is_none_or(|s| !s.manifest_dirty) {
            self.session.clear_last_edit_at();
            return;
        }
        let elapsed = t.elapsed();
        if elapsed >= AUTO_SAVE_DEBOUNCE {
            self.flush_if_dirty();
        } else {
            ctx.request_repaint_after(AUTO_SAVE_DEBOUNCE - elapsed + Duration::from_millis(5));
        }
    }

    fn sync_window_title(&mut self, ctx: &egui::Context) {
        let title = if let Some(shoot) = self.session.shoot() {
            let folder = shoot
                .root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("iv");
            if let Some(photo) = self.active_photo() {
                format!("iv — {folder} — {}", photo.stem)
            } else {
                format!("iv — {folder}")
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
        self.maybe_flush_debounced_save(&ctx);

        if self.session.execute_in_flight() && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.set_status("Execute in progress; please wait…");
        }

        // Handle dropped files/folders
        let dropped_path =
            ctx.input(|i| i.raw.dropped_files.first().map(|f| f.path().to_path_buf()));
        if let Some(path) = dropped_path {
            self.open_target(&path);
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

        // 1. Config warning banner (non-crashing)
        if let Some(err) = self.session.config_error().map(str::to_owned)
            && show_config_error_banner(ui, &err, &self.config_path)
        {
            self.apply_widget(WidgetEvent::DismissConfigError);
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
        let total_photos = self.session.shoot().map_or(0, |s| s.photos.len());
        let pending_exec = self.session.execute_pending_count();
        let execute_in_flight = self.session.execute_in_flight();
        let status_msg = self.session.status_message();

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
            let sidebar_action = show_library_sidebar(
                ui,
                &LibrarySidebarInput {
                    drives: self.session.drives(),
                    active_shoot_root: active_root,
                    selected_shoot_path: self.session.sidebar_selected_path(),
                    sidebar_focused: self.session.sidebar_focused(),
                    scroll_to_selected: scroll_sidebar,
                    config_path: &self.config_path,
                    library_scanning: self.library_scanning,
                },
            );
            match sidebar_action {
                SidebarAction::None => {}
                SidebarAction::OpenShoot(path) => {
                    self.apply_widget(WidgetEvent::SidebarOpenShoot(path));
                }
                SidebarAction::RefreshLibrary => {
                    self.apply_widget(WidgetEvent::SidebarRefreshLibrary);
                }
                SidebarAction::Collapse => self.apply_widget(WidgetEvent::SidebarCollapse),
            }
        }

        let toast_visible = self.session.has_execute_toast();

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
            if toolbar.close_requested {
                self.apply_widget(WidgetEvent::CloseCropToolbar);
            }
        } else if self.session.straighten_dragging() {
            self.apply_widget(WidgetEvent::SetStraightenDragging(false));
        }

        if self.session.histogram_open()
            && !self.session.grid_view()
            && self.session.shoot().is_some()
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
            let editable_edit = if peeking_original {
                None
            } else {
                self.session
                    .active_photo()
                    .filter(|p| p.jpeg_path.is_some())
                    .map(|p| p.edit)
            };
            let HistogramOverlayOutput {
                updated_edit,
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
            if self.session.shoot().is_none() {
                let rect = ui.available_rect_before_wrap();
                ui.painter().rect_filled(rect, 0.0, CANVAS_BG);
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
                        if online_count == 0 && !self.library_scanning {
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
                let grid_out = {
                    let shoot = self.session.shoot().unwrap();
                    show_grid_view(
                        ui,
                        &mut self.grid,
                        &self.decode_cache,
                        &shoot.photos,
                        &filtered,
                        active_idx,
                        scroll_flag,
                    )
                };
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
                let display_path = active.display_path().map(Path::to_path_buf);
                let cached_img = display_path
                    .as_deref()
                    .and_then(|p| self.decode_cache.get_full(p));
                let decode_error = display_path
                    .as_deref()
                    .filter(|_| cached_img.is_none())
                    .and_then(|p| self.decode_cache.get_full_error(p));
                decode_pending_active =
                    display_path.is_some() && cached_img.is_none() && decode_error.is_none();
                if decode_pending_active && let Some(path) = display_path.as_deref() {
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

                let changed = show_photo_viewport(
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
                if changed && !peeking_original {
                    self.apply_widget(WidgetEvent::SetEdit(draft_edit));
                }
            } else {
                let rect = ui.available_rect_before_wrap();
                ui.painter().rect_filled(rect, 0.0, CANVAS_BG);
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "No photos in current view",
                    egui::FontId::proportional(15.0),
                    TEXT_PLACEHOLDER,
                );
            }
        });

        // 6. Execute progress / summary toast
        if show_execute_toast(
            &ctx,
            self.session.execute_in_flight(),
            self.session.execute_progress(),
            self.session.execute_last_summary(),
            self.session.execute_last_error(),
        ) {
            self.apply_widget(WidgetEvent::DismissExecuteToast);
        }

        // 7. '?' Modal Cheatsheet
        if self.session.help_open() && show_help_modal(&ctx, self.session.key_router()) {
            self.apply_widget(WidgetEvent::CloseHelp);
        }

        // Gentle safety-net repaint while background work is active; workers wake the UI
        // immediately on completion/progress via ctx.request_repaint().
        if decode_pending_active
            || grid_pending_thumbs > 0
            || self.library_scanning
            || self.session.execute_in_flight()
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        } else if let Some(finished_at) = self.session.execute_last_finished_at() {
            let remaining = EXECUTE_TOAST_TTL.saturating_sub(finished_at.elapsed());
            ctx.request_repaint_after(remaining + Duration::from_millis(16));
        }
    }
}

impl eframe::App for IvApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.show_ui(ui);
    }

    fn on_exit(&mut self) {
        if let Some(handle) = self.execute.handle.take() {
            let _ = handle.join();
        }
        self.poll_background();
        self.flush_if_dirty();
    }
}
