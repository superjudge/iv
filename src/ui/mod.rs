mod actions;
pub mod command;
pub mod grid;
mod input;
pub mod keymap;
pub mod overlays;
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
use crate::decode::{ExifHeader, read_exif_header};
use crate::histogram::{HistogramData, HistogramMode};
use crate::model::EditParams;
use crate::shoot::execute::{ExecuteProgress, ExecuteSummary, execute_shoot};
use crate::shoot::library::{DriveStatus, LibraryDriveState, scan_library};
use crate::shoot::{
    PhotoItem, Shoot, apply_hydrated_exif, open_shoot_fast, reconcile_shoot_in_place,
};

use self::grid::{GridState, show_grid_view};
use self::input::egui_key_to_ascii_char;
use self::keymap::{Action, Filter, KeyEvent, KeyRouter, Mode};
use self::overlays::{
    APP_VERSION, HistogramOverlayOutput, StatusBarAction, StatusBarState, show_config_error_banner,
    show_crop_toolbar, show_execute_toast, show_help_modal, show_histogram_overlay,
    show_status_bar,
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

fn round_ev(ev: f32) -> f32 {
    ((ev * 100.0).round() / 100.0).clamp(-6.0, 6.0)
}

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

struct SidebarState {
    open: bool,
    focused: bool,
    selected_path: Option<PathBuf>,
    scroll_to_selected: bool,
    last_visible_rows: usize,
}

struct HistogramState {
    open: bool,
    mode: HistogramMode,
    cached: Option<(HistogramCacheKey, HistogramData)>,
}

#[derive(Default)]
struct ExecuteState {
    in_flight: bool,
    handle: Option<std::thread::JoinHandle<()>>,
    progress: Option<ExecuteProgress>,
    progress_rx: Option<crossbeam_channel::Receiver<ExecuteProgress>>,
    done_rx: Option<crossbeam_channel::Receiver<(Shoot, Result<ExecuteSummary, String>)>>,
    last_summary: Option<ExecuteSummary>,
    last_finished_at: Option<Instant>,
    last_error: Option<String>,
    pending_count: usize,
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
    config: Config,
    config_path: PathBuf,
    has_real_config_path: bool,
    config_error: Option<String>,
    library_cache_path: PathBuf,
    drives: Vec<LibraryDriveState>,
    library_rx: Option<crossbeam_channel::Receiver<Vec<LibraryDriveState>>>,
    library_scanning: bool,
    shoot: Option<Shoot>,
    active_idx: Option<usize>,
    filter: Filter,
    key_router: KeyRouter,
    decode_cache: DecodeCache,
    decode_generation: u64,
    viewport: ViewportState,
    grid: GridState,
    grid_view: bool,
    last_grid_cols: usize,
    scroll_grid_to_active: bool,
    sidebar: SidebarState,
    help_open: bool,
    histogram: HistogramState,
    straighten_dragging: bool,
    last_edit_at: Option<Instant>,
    status_message: Option<(String, Instant)>,
    execute: ExecuteState,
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
        let key_router = KeyRouter::new(&config.ux);
        let sidebar_open = launch_target.is_none();

        let drives =
            if sync_library_scan && launch_target.is_none() && !config.library_roots.is_empty() {
                scan_library(&config.library_roots, &library_cache_path)
            } else {
                Vec::new()
            };

        let decode_cache = DecodeCache::new(workers);
        if let Some(ctx_wake) = egui_ctx.clone() {
            decode_cache.set_repaint_callback(Arc::new(move || ctx_wake.request_repaint()));
        }

        let mut app = Self {
            config,
            config_path,
            has_real_config_path,
            config_error,
            library_cache_path,
            drives,
            library_rx: None,
            library_scanning: false,
            shoot: None,
            active_idx: None,
            filter: Filter::All,
            key_router,
            decode_cache,
            decode_generation: 1,
            viewport: ViewportState::default(),
            grid: GridState::default(),
            grid_view: false,
            last_grid_cols: 4,
            scroll_grid_to_active: false,
            sidebar: SidebarState {
                open: sidebar_open,
                focused: sidebar_open,
                selected_path: None,
                scroll_to_selected: false,
                last_visible_rows: 20,
            },
            help_open: false,
            histogram: HistogramState {
                open: false,
                mode: HistogramMode::RgbLuma,
                cached: None,
            },
            straighten_dragging: false,
            last_edit_at: None,
            status_message: None,
            execute: ExecuteState::default(),
            lazy_exif_checked: HashSet::new(),
            exif_scan_generation: Arc::new(AtomicU64::new(1)),
            exif_scan_rx: None,
            last_window_title: "iv".to_string(),
            egui_ctx,
        };

        app.sync_sidebar_selection();
        if let Some(target) = launch_target {
            app.open_target(target);
        }
        if app.status_message.is_none()
            && let Some(warning) = app.key_router.warnings().first()
        {
            app.set_status(format!("Keymap warning: {warning}"));
        }
        app
    }

    pub fn shoot(&self) -> Option<&Shoot> {
        self.shoot.as_ref()
    }

    pub fn active_photo(&self) -> Option<&PhotoItem> {
        let shoot = self.shoot.as_ref()?;
        let idx = self.active_idx?;
        shoot.photos.get(idx)
    }

    pub fn mode(&self) -> Mode {
        self.key_router.mode()
    }

    pub fn filter(&self) -> Filter {
        self.filter
    }

    pub fn grid_view(&self) -> bool {
        self.grid_view
    }

    pub fn histogram_open(&self) -> bool {
        self.histogram.open
    }

    pub fn histogram_mode(&self) -> HistogramMode {
        self.histogram.mode
    }

    pub fn sidebar_open(&self) -> bool {
        self.sidebar.open
    }

    pub fn sidebar_focused(&self) -> bool {
        self.sidebar.focused
    }

    pub fn sidebar_selected_path(&self) -> Option<&Path> {
        self.sidebar.selected_path.as_deref()
    }

    pub fn drives(&self) -> &[LibraryDriveState] {
        &self.drives
    }

    pub fn execute_in_flight(&self) -> bool {
        self.execute.in_flight
    }

    pub fn last_execute_summary(&self) -> Option<&ExecuteSummary> {
        self.execute.last_summary.as_ref()
    }

    /// Processes one `KeyEvent` through `KeyRouter` and applies any emitted actions.
    pub fn handle_key_event(&mut self, ev: KeyEvent) {
        let prev_mode = self.key_router.mode();
        let sidebar_blocking_crop = prev_mode == Mode::Normal
            && self.sidebar.open
            && self.sidebar.focused
            && !self.help_open;
        let actions = self.key_router.handle_key(ev);
        for action in actions {
            if sidebar_blocking_crop && matches!(action, Action::EnterCrop) {
                self.exit_crop_mode();
                continue;
            }
            self.apply_action(action);
        }
    }

    /// Synchronously writes `.iv.json` if the active shoot has uncommitted edits/marks.
    pub fn flush_if_dirty(&mut self) {
        self.last_edit_at = None;
        let Some(shoot) = &mut self.shoot else {
            return;
        };
        if !shoot.manifest_dirty {
            return;
        }
        if let Err(err) = shoot.save_if_dirty() {
            tracing::warn!(error = %err, "failed to save .iv.json");
            let msg = format!("Failed to save .iv.json: {err}");
            self.status_message = Some((msg, Instant::now()));
        } else {
            self.sync_active_shoot_counts_into_drives();
        }
    }

    fn apply_executed_shoot(&mut self, updated_shoot: Shoot) {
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
        self.decode_generation += 1;
        self.grid.clear();
        self.sync_active_shoot_counts_into_drives();
        self.recompute_pending_count();
        self.request_decode_window();
    }

    /// Polls background decode, library scan, and `execute` channels. Returns `true` if state updated.
    pub fn poll_background(&mut self) -> bool {
        let mut updated = self.decode_cache.poll_updates();

        if let Some(rx) = &self.library_rx {
            match rx.try_recv() {
                Ok(drives) => {
                    self.drives = drives;
                    self.library_scanning = false;
                    self.library_rx = None;
                    self.sync_active_shoot_counts_into_drives();
                    self.sync_sidebar_selection();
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
                    if gen_id == self.exif_scan_generation.load(Ordering::Relaxed)
                        && let Some(shoot) = &mut self.shoot
                        && shoot.root == shoot_root
                    {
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
                self.execute.progress = Some(progress);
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
            self.execute.in_flight = false;
            if let Some(handle) = self.execute.handle.take() {
                let _ = handle.join();
            }
            self.execute.progress = None;
            self.execute.progress_rx = None;
            self.execute.done_rx = None;
            match done {
                Ok((updated_shoot, Ok(summary))) => {
                    self.apply_executed_shoot(updated_shoot);
                    self.execute.last_finished_at =
                        if summary.conflicts.is_empty() && summary.errors.is_empty() {
                            Some(Instant::now())
                        } else {
                            None
                        };
                    self.execute.last_summary = Some(summary);
                    self.execute.last_error = None;
                    updated = true;
                }
                Ok((updated_shoot, Err(err_msg))) => {
                    // CR-0003 INV-9 / EDGE-10: adopt progressed `Shoot` on accessible-root error so
                    // autosave cannot clobber checkpointed `.iv.json`, while ignoring panic sentinels.
                    let should_adopt = self.shoot.as_ref().is_some_and(|cur| {
                        updated_shoot.root == cur.root
                            && updated_shoot.root.is_dir()
                            && updated_shoot != *cur
                    });
                    if should_adopt {
                        self.apply_executed_shoot(updated_shoot);
                    }
                    self.execute.last_finished_at = None;
                    self.execute.last_error = Some(err_msg);
                    updated = true;
                }
                Err(()) => {
                    self.execute.last_finished_at = None;
                    self.execute.last_error =
                        Some("Execute worker disconnected unexpectedly".into());
                    updated = true;
                }
            }
        }

        if let Some(finished_at) = self.execute.last_finished_at
            && finished_at.elapsed() >= EXECUTE_TOAST_TTL
        {
            self.execute.last_summary = None;
            self.execute.last_finished_at = None;
            updated = true;
        }

        if let Some((_, at)) = &self.status_message
            && at.elapsed() > STATUS_MSG_TTL
        {
            self.status_message = None;
        }

        updated
    }

    fn open_target(&mut self, target: &Path) -> bool {
        if self.execute.in_flight {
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
                let switching_shoot = self.shoot.as_ref().is_none_or(|s| s.root != shoot.root);

                self.shoot = Some(shoot);
                self.active_idx = selected_idx;
                self.sidebar.focused = false;
                self.lazy_exif_checked.clear();
                self.exit_crop_mode();
                self.filter = Filter::All;
                self.grid_view = false;
                self.last_edit_at = None;
                self.execute.last_summary = None;
                self.execute.last_finished_at = None;
                self.execute.last_error = None;
                self.decode_generation += 1;
                if switching_shoot {
                    self.decode_cache.clear_full_cache();
                }
                self.grid.clear();
                self.viewport.reset_view();
                self.sync_active_shoot_counts_into_drives();
                self.sync_sidebar_selection();
                self.recompute_pending_count();
                self.sync_router_aspect();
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
        if self.execute.in_flight {
            self.set_status("Execute in progress");
            return;
        }
        if self.has_real_config_path {
            let (cfg, cfg_err) = load_or_init_config(&self.config_path);
            self.config = cfg;
            self.config_error = cfg_err;
            self.key_router.reload_ux(&self.config.ux);
            self.sync_router_aspect();
        }
        self.exif_scan_generation.fetch_add(1, Ordering::Relaxed);
        self.exif_scan_rx = None;
        self.decode_cache.clear_all();
        self.histogram.cached = None;
        self.lazy_exif_checked.clear();
        let mut shoot_reloaded = false;
        let mut shoot_err: Option<String> = None;
        if let Some(shoot) = &mut self.shoot {
            let prev_key = self
                .active_idx
                .and_then(|i| shoot.photos.get(i))
                .map(|p| p.key.clone());
            match reconcile_shoot_in_place(shoot) {
                Ok(()) => {
                    self.active_idx = prev_key
                        .as_deref()
                        .and_then(|k| shoot.photos.iter().position(|p| p.key == k))
                        .or_else(|| (!shoot.photos.is_empty()).then_some(0));
                    self.ensure_active_in_filter();
                    if self.active_idx.is_none() {
                        self.exit_crop_mode();
                    }
                    self.decode_generation += 1;
                    self.grid.clear();
                    self.sync_active_shoot_counts_into_drives();
                    self.request_decode_window();
                    shoot_reloaded = true;
                }
                Err(err) => {
                    shoot_err = Some(format!("Reload failed: {err}"));
                }
            }
        }
        self.recompute_pending_count();
        if !self.config.library_roots.is_empty() && (self.sidebar.open || !self.drives.is_empty()) {
            self.start_library_scan();
        } else if self.config.library_roots.is_empty() && !self.library_scanning {
            self.drives.clear();
            self.sidebar.selected_path = None;
        }
        if let Some(err) = shoot_err {
            self.set_status(err);
        } else if self.has_real_config_path && self.config_error.is_some() {
            self.set_status("Config reload error (using defaults)");
        } else if let Some(warning) = self.key_router.warnings().first().cloned() {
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
        let roots = self.config.library_roots.clone();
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
        if self.execute.in_flight {
            self.set_status("Execute already in progress");
            return;
        }
        if self.shoot.is_none() {
            self.set_status("No shoot open to execute");
            return;
        }
        self.flush_if_dirty();

        let mut shoot_clone = self.shoot.clone().unwrap();
        let presets = self.config.presets.clone();
        let ctx = self.egui_ctx.clone();

        let (prog_tx, prog_rx) = crossbeam_channel::unbounded();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        self.execute.in_flight = true;
        self.execute.progress = Some(ExecuteProgress {
            stage: "starting".to_string(),
            completed: 0,
            total: 0,
        });
        self.execute.progress_rx = Some(prog_rx);
        self.execute.done_rx = Some(done_rx);
        self.execute.last_summary = None;
        self.execute.last_finished_at = None;
        self.execute.last_error = None;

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

    fn online_shoot_paths(&self) -> Vec<PathBuf> {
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

    fn sync_sidebar_selection(&mut self) {
        let online = self.online_shoot_paths();
        if online.is_empty() {
            self.sidebar.selected_path = None;
            return;
        }
        if let Some(sel) = &self.sidebar.selected_path
            && online.iter().any(|p| p == sel)
        {
            return;
        }
        if let Some(shoot) = &self.shoot
            && online.iter().any(|p| p == &shoot.root)
        {
            self.sidebar.selected_path = Some(shoot.root.clone());
            return;
        }
        self.sidebar.selected_path = online.into_iter().next();
    }

    fn move_sidebar_selection(&mut self, delta: isize) {
        let online = self.online_shoot_paths();
        if online.is_empty() {
            self.sidebar.selected_path = None;
            return;
        }
        let cur = self
            .sidebar
            .selected_path
            .as_ref()
            .and_then(|sel| online.iter().position(|p| p == sel))
            .unwrap_or(0);
        let next = if delta >= 0 {
            cur.saturating_add(delta as usize).min(online.len() - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        self.sidebar.selected_path = Some(online[next].clone());
        self.sidebar.scroll_to_selected = true;
    }

    fn jump_sidebar_selection(&mut self, first: bool) {
        let online = self.online_shoot_paths();
        if online.is_empty() {
            self.sidebar.selected_path = None;
            return;
        }
        self.sidebar.selected_path = if first {
            online.into_iter().next()
        } else {
            online.into_iter().last()
        };
        self.sidebar.scroll_to_selected = true;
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

    fn request_decode_window(&self) {
        let Some(shoot) = &self.shoot else {
            return;
        };
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        let paths: Vec<Option<PathBuf>> = filtered
            .iter()
            .map(|&idx| shoot.photos[idx].display_path().map(Path::to_path_buf))
            .collect();
        let active_pos = self
            .active_idx
            .and_then(|idx| filtered.iter().position(|&p| p == idx))
            .unwrap_or(0);
        self.decode_cache
            .request_window(self.decode_generation, active_pos, &paths);
    }

    fn maybe_flush_debounced_save(&mut self, ctx: &egui::Context) {
        let Some(t) = self.last_edit_at else {
            return;
        };
        if self.shoot.as_ref().is_none_or(|s| !s.manifest_dirty) {
            self.last_edit_at = None;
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
        let title = if let Some(shoot) = &self.shoot {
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

        if self.execute.in_flight && ctx.input(|i| i.viewport().close_requested()) {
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
        let can_peek_backslash = !ctx.text_edit_focused()
            && self.key_router.mode() != Mode::Command
            && !self.help_open
            && self.config.ux.leader != "\\"
            && self.config.ux.localleader != "\\";

        if !ctx.text_edit_focused() {
            let (events, mods) = ctx.input(|i| (i.events.clone(), i.modifiers));
            let in_cmd = self.key_router.mode() == Mode::Command;
            let key_events = translate_egui_events(&events, mods);
            let had_keys = !key_events.is_empty();
            for kev in key_events {
                if can_peek_backslash && kev.key == "\\" && !kev.ctrl && !kev.alt {
                    continue;
                }
                self.handle_key_event(kev);
            }
            if in_cmd || had_keys {
                let in_cmd_now = self.key_router.mode() == Mode::Command;
                let consume_tab = in_cmd
                    || in_cmd_now
                    || (self.key_router.mode() == Mode::Normal
                        && self.sidebar.open
                        && !self.help_open);
                let consume_ctrl = !in_cmd && !in_cmd_now && !self.help_open;
                ctx.input_mut(|i| {
                    i.events.retain(|ev| match ev {
                        egui::Event::Text(_) => false,
                        egui::Event::Key { key, modifiers, .. } => {
                            if consume_ctrl
                                && modifiers.ctrl
                                && !modifiers.alt
                                && !modifiers.shift
                                && egui_key_to_ascii_char(*key)
                                    .is_some_and(|ch| self.key_router.wants_ctrl_key(ch))
                            {
                                false
                            } else if !in_cmd
                                && (modifiers.ctrl
                                    || modifiers.alt
                                    || modifiers.command
                                    || modifiers.mac_cmd)
                            {
                                true
                            } else {
                                *key == Key::Tab && !consume_tab
                            }
                        }
                        _ => true,
                    });
                });
            }
        }

        self.sidebar.last_visible_rows =
            ((ui.available_height() - 70.0) / 24.0).floor().max(2.0) as usize;

        self.sync_window_title(&ctx);

        // 1. Config warning banner (non-crashing)
        if let Some(err) = self.config_error.clone()
            && show_config_error_banner(ui, &err, &self.config_path)
        {
            self.config_error = None;
        }

        let peeking_original = can_peek_backslash
            && !self.grid_view
            && self.active_photo().is_some_and(|p| !p.edit.is_identity())
            && ctx.input(|i| i.key_down(Key::Backslash));

        // 2. Bottom status bar / : command prompt
        let filtered = self.filtered_indices();
        let filtered_pos = self
            .active_idx
            .and_then(|idx| filtered.iter().position(|&p| p == idx));
        let total_photos = self.shoot.as_ref().map_or(0, |s| s.photos.len());
        let pending_exec = self.execute.pending_count;
        let status_msg = self.status_message.as_ref().map(|(m, _)| m.as_str());

        let bar_action = show_status_bar(
            ui,
            &StatusBarState {
                mode: self.key_router.mode(),
                command_buffer: self.key_router.command_buffer(),
                pending_sequence: self.key_router.pending_sequence(),
                filter: self.filter,
                filtered_pos,
                filtered_total: filtered.len(),
                total_photos,
                active_photo: self.active_photo(),
                zoomed: self.viewport.is_zoomed(),
                grid_view: self.grid_view,
                sidebar_open: self.sidebar.open,
                histogram_open: self.histogram.open,
                pending_execute_count: pending_exec,
                execute_in_flight: self.execute.in_flight,
                status_message: status_msg,
                peeking_original,
            },
        );
        match bar_action {
            StatusBarAction::None => {}
            StatusBarAction::ToggleSidebar => self.apply_action(Action::ToggleSidebar),
            StatusBarAction::ToggleHistogram => self.apply_action(Action::ToggleHistogram),
            StatusBarAction::ToggleGrid => self.apply_action(Action::ToggleGrid),
            StatusBarAction::ToggleCrop => {
                self.sidebar.focused = false;
                self.apply_action(Action::EnterCrop);
            }
            StatusBarAction::CycleFilter => self.cycle_filter(),
            StatusBarAction::Execute => self.apply_action(Action::Execute),
            StatusBarAction::ToggleHelp => self.apply_action(Action::ToggleHelp),
        }

        // 3. Collapsible Library Sidebar
        if self.sidebar.open {
            let active_root = self.shoot.as_ref().map(|s| s.root.clone());
            let scroll_sidebar = std::mem::take(&mut self.sidebar.scroll_to_selected);
            match show_library_sidebar(
                ui,
                &LibrarySidebarInput {
                    drives: &self.drives,
                    active_shoot_root: active_root.as_deref(),
                    selected_shoot_path: self.sidebar.selected_path.as_deref(),
                    sidebar_focused: self.sidebar.focused,
                    scroll_to_selected: scroll_sidebar,
                    config_path: &self.config_path,
                    library_scanning: self.library_scanning,
                },
            ) {
                SidebarAction::None => {}
                SidebarAction::OpenShoot(path) => {
                    self.sidebar.selected_path = Some(path.clone());
                    let _ = self.open_target(&path);
                }
                SidebarAction::RefreshLibrary => self.reload_current(),
                SidebarAction::Collapse => {
                    self.sidebar.open = false;
                    self.sidebar.focused = false;
                }
            }
        }

        let toast_visible = self.execute.in_flight
            || self.execute.last_summary.is_some()
            || self.execute.last_error.is_some();

        // 4. Floating Crop & Straighten toolbar ('c') + Interactive Histogram ('H')
        if self.key_router.mode() == Mode::Crop
            && !self.grid_view
            && !peeking_original
            && !self.help_open
            && let Some(active) = self.active_photo()
            && active.jpeg_path.is_some()
        {
            let dims = self.active_upright_dims();
            let toolbar = show_crop_toolbar(&ctx, active.edit, dims);
            self.straighten_dragging = toolbar.straighten_dragging;
            if let Some(updated) = toolbar.updated_edit {
                self.set_active_edit_direct(updated);
            }
            if toolbar.close_requested {
                self.exit_crop_mode();
            }
        } else {
            self.straighten_dragging = false;
        }

        if self.histogram.open && !self.grid_view && self.shoot.is_some() && !self.help_open {
            let hist_edit = if peeking_original {
                EditParams::default()
            } else {
                self.active_photo()
                    .map_or_else(EditParams::default, |p| p.edit)
            };
            let active_histogram = self.active_histogram(&hist_edit);
            let editable_edit = if peeking_original {
                None
            } else {
                self.active_photo()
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
                self.histogram.mode,
                editable_edit,
                toast_visible,
            );
            if mode_toggled {
                self.apply_action(Action::ToggleHistogramMode);
            }
            if auto_levels_requested {
                self.apply_action(Action::AutoLevels);
            } else if let Some(updated) = updated_edit {
                self.set_active_edit_direct(updated);
            }
            if close_requested {
                self.histogram.open = false;
            }
        }

        // 5. Central Viewport / Grid / Landing view
        let mut decode_pending_active = false;
        let mut grid_pending_thumbs = 0usize;

        CentralPanel::no_frame().show(ui, |ui| {
            let central_rect = ui.available_rect_before_wrap();
            if self.sidebar.focused
                && ui.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer
                            .interact_pos()
                            .is_some_and(|p| central_rect.contains(p))
                })
            {
                self.sidebar.focused = false;
            }
            if self.shoot.is_none() {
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
                            .drives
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

            if self.grid_view {
                let filtered = self.filtered_indices();
                let shoot = self.shoot.as_ref().unwrap();
                let scroll_flag = std::mem::take(&mut self.scroll_grid_to_active);
                let grid_out = show_grid_view(
                    ui,
                    &mut self.grid,
                    &self.decode_cache,
                    &shoot.photos,
                    &filtered,
                    self.active_idx,
                    scroll_flag,
                );
                self.last_grid_cols = grid_out.cols.max(1);
                grid_pending_thumbs = grid_out.pending_thumbnails;
                if let Some(clicked_idx) = grid_out.clicked_photo_idx {
                    self.sidebar.focused = false;
                    self.active_idx = Some(clicked_idx);
                    self.exit_crop_if_uneditable();
                    self.sync_router_aspect();
                    self.ensure_active_exif_populated();
                    self.request_decode_window();
                }
                if grid_out.open_single {
                    self.grid_view = false;
                    self.viewport.reset_view();
                }
                return;
            }

            if let Some(active) = self.active_photo().cloned() {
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
                let crop_mode = self.key_router.mode() == Mode::Crop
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
                        straighten_dragging: self.straighten_dragging,
                        is_decoding: decode_pending_active,
                        decode_error: decode_error.as_deref(),
                    },
                    &mut draft_edit,
                );
                if changed && !peeking_original {
                    self.set_active_edit_direct(draft_edit);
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
            self.execute.in_flight,
            self.execute.progress.as_ref(),
            self.execute.last_summary.as_ref(),
            self.execute.last_error.as_deref(),
        ) {
            self.execute.last_summary = None;
            self.execute.last_finished_at = None;
            self.execute.last_error = None;
        }

        // 7. '?' Modal Cheatsheet
        if self.help_open && show_help_modal(&ctx, &self.key_router) {
            self.help_open = false;
        }

        // Gentle safety-net repaint while background work is active; workers wake the UI
        // immediately on completion/progress via ctx.request_repaint().
        if decode_pending_active
            || grid_pending_thumbs > 0
            || self.library_scanning
            || self.execute.in_flight
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        } else if let Some(finished_at) = self.execute.last_finished_at {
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
