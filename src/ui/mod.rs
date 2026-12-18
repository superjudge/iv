pub mod command;
pub mod grid;
pub mod keymap;
pub mod overlays;
pub mod sidebar;
pub mod viewport;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::TryRecvError;
use egui::{Align2, CentralPanel, Color32, Key, Modifiers, RichText};

use crate::config::{Config, load_or_init_config};
use crate::decode::DecodedImage;
use crate::decode::cache::DecodeCache;
use crate::decode::{ExifHeader, read_exif_header};
use crate::histogram::{HistogramData, HistogramMode, compute_auto_levels, compute_histogram};
use crate::model::{
    AspectPreset, EditParams, Mark, apply_aspect_preset, clamp_crop_to_rotated_bounds,
};
use crate::shoot::execute::{ExecuteProgress, ExecuteSummary, execute_shoot};
use crate::shoot::library::{DriveStatus, LibraryDriveState, scan_library};
use crate::shoot::{
    PhotoItem, Shoot, apply_hydrated_exif, open_shoot_fast, reconcile_shoot_in_place,
};

use self::grid::{GridState, show_grid_view};
use self::keymap::{Action, Filter, KeyEvent, KeyRouter, Mode};
use self::overlays::{
    APP_VERSION, HistogramOverlayOutput, StatusBarAction, apply_rotate_90_step,
    show_config_error_banner, show_crop_toolbar, show_execute_toast, show_help_modal,
    show_histogram_overlay, show_status_bar,
};
use self::sidebar::{SidebarAction, show_library_sidebar};
use self::viewport::{ViewportState, show_photo_viewport};

const AUTO_SAVE_DEBOUNCE: Duration = Duration::from_millis(300);
const STATUS_MSG_TTL: Duration = Duration::from_secs(5);
const EXECUTE_TOAST_TTL: Duration = Duration::from_secs(3);

fn photo_display_path(photo: &PhotoItem) -> Option<PathBuf> {
    photo
        .jpeg_path
        .as_ref()
        .or(photo.raw_path.as_ref())
        .cloned()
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

fn rotated_aspect(upright_dims: (u32, u32), rotate_90: u8) -> f32 {
    let (w, h) = if rotate_90 % 2 == 1 {
        (upright_dims.1, upright_dims.0)
    } else {
        upright_dims
    };
    (w.max(1) as f32) / (h.max(1) as f32)
}

fn round_ev(ev: f32) -> f32 {
    ((ev * 100.0).round() / 100.0).clamp(-6.0, 6.0)
}

fn is_non_text_special_key(key: Key) -> Option<&'static str> {
    match key {
        Key::Enter => Some("Enter"),
        Key::Escape => Some("Escape"),
        Key::Backspace => Some("Backspace"),
        Key::Tab => Some("Tab"),
        Key::ArrowLeft => Some("Left"),
        Key::ArrowRight => Some("Right"),
        Key::ArrowUp => Some("Up"),
        Key::ArrowDown => Some("Down"),
        _ => None,
    }
}

fn fallback_key_name(key: Key, shift: bool) -> Option<String> {
    if let Some(special) = is_non_text_special_key(key) {
        return Some(special.to_string());
    }
    let ch = match key {
        Key::Space => " ",
        Key::Colon => ":",
        Key::Semicolon => {
            if shift {
                ":"
            } else {
                ";"
            }
        }
        Key::Comma => ",",
        Key::Backslash => "\\",
        Key::Slash => {
            if shift {
                "?"
            } else {
                "/"
            }
        }
        Key::Questionmark => "?",
        Key::Exclamationmark => "!",
        Key::OpenBracket => "[",
        Key::CloseBracket => "]",
        Key::Minus => "-",
        Key::Period => ".",
        Key::Plus => "+",
        Key::Equals => {
            if shift {
                "+"
            } else {
                "="
            }
        }
        Key::Quote => "'",
        Key::Num0 => "0",
        Key::Num1 => "1",
        Key::Num2 => "2",
        Key::Num3 => "3",
        Key::Num4 => "4",
        Key::Num5 => "5",
        Key::Num6 => "6",
        Key::Num7 => "7",
        Key::Num8 => "8",
        Key::Num9 => "9",
        Key::A => "a",
        Key::B => "b",
        Key::C => "c",
        Key::D => "d",
        Key::E => "e",
        Key::F => "f",
        Key::G => "g",
        Key::H => "h",
        Key::I => "i",
        Key::J => "j",
        Key::K => "k",
        Key::L => "l",
        Key::M => "m",
        Key::N => "n",
        Key::O => "o",
        Key::P => "p",
        Key::Q => "q",
        Key::R => "r",
        Key::S => "s",
        Key::T => "t",
        Key::U => "u",
        Key::V => "v",
        Key::W => "w",
        Key::X => "x",
        Key::Y => "y",
        Key::Z => "z",
        _ => return None,
    };
    let mut chars = ch.chars();
    let c = chars.next()?;
    (chars.next().is_none()).then_some(c)?;
    Some(ch.to_string())
}

fn egui_key_to_ascii_char(key: Key) -> Option<char> {
    let s = fallback_key_name(key, false)?;
    let mut chars = s.chars();
    let ch = chars.next()?;
    (chars.next().is_none() && ch.is_ascii() && !ch.is_whitespace()).then_some(ch)
}

fn has_paired_text_ahead(events: &[egui::Event], key_idx: usize) -> bool {
    for ev in &events[key_idx + 1..] {
        match ev {
            egui::Event::Text(t) if t.chars().any(|c| !c.is_control()) => return true,
            egui::Event::Key { pressed: true, .. } => return false,
            _ => {}
        }
    }
    false
}

/// Translates `egui` frame input events into `KeyRouter` events without double-dispatching.
///
/// Printable keys prefer `Event::Text` (supporting layout-shifted punctuation like `:`, `?`, `+`)
/// and suppress the matching `Event::Key` on the same frame, while non-text keys (`Enter`, `Escape`,
/// `Backspace`, arrows) and `Event::Key` fallbacks when `Event::Text` is absent are preserved.
pub fn translate_egui_events(events: &[egui::Event], frame_modifiers: Modifiers) -> Vec<KeyEvent> {
    let mut out = Vec::new();
    let mut active_mods = frame_modifiers;

    for (idx, ev) in events.iter().enumerate() {
        match ev {
            egui::Event::ModifiersChanged(mods) => {
                active_mods = *mods;
            }
            egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } => {
                active_mods = *modifiers;
                let has_cmd =
                    modifiers.ctrl || modifiers.alt || modifiers.command || modifiers.mac_cmd;
                if let Some(special) = is_non_text_special_key(*key) {
                    out.push(KeyEvent {
                        key: special.to_string(),
                        ctrl: modifiers.ctrl || modifiers.command || modifiers.mac_cmd,
                        shift: modifiers.shift,
                        alt: modifiers.alt,
                    });
                    continue;
                }

                if !has_cmd && has_paired_text_ahead(events, idx) {
                    continue;
                }

                if let Some(name) = fallback_key_name(*key, modifiers.shift) {
                    out.push(KeyEvent {
                        key: name,
                        ctrl: modifiers.ctrl || modifiers.command || modifiers.mac_cmd,
                        shift: modifiers.shift,
                        alt: modifiers.alt,
                    });
                }
            }
            egui::Event::Text(text) => {
                let has_cmd = active_mods.ctrl
                    || active_mods.alt
                    || active_mods.command
                    || active_mods.mac_cmd;
                if has_cmd {
                    continue;
                }
                for ch in text.chars().filter(|c| !c.is_control()) {
                    out.push(KeyEvent {
                        key: ch.to_string(),
                        ctrl: false,
                        shift: ch.is_ascii_uppercase(),
                        alt: false,
                    });
                }
            }
            _ => {}
        }
    }

    out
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
    sidebar_open: bool,
    sidebar_focused: bool,
    sidebar_selected_path: Option<PathBuf>,
    scroll_sidebar_to_selected: bool,
    last_sidebar_visible_rows: usize,
    help_open: bool,
    histogram_open: bool,
    histogram_mode: HistogramMode,
    cached_histogram: Option<(HistogramCacheKey, HistogramData)>,
    straighten_dragging: bool,
    last_edit_at: Option<Instant>,
    status_message: Option<(String, Instant)>,
    execute_in_flight: bool,
    execute_handle: Option<std::thread::JoinHandle<()>>,
    execute_progress: Option<ExecuteProgress>,
    execute_progress_rx: Option<crossbeam_channel::Receiver<ExecuteProgress>>,
    execute_done_rx: Option<crossbeam_channel::Receiver<Result<(Shoot, ExecuteSummary), String>>>,
    last_execute_summary: Option<ExecuteSummary>,
    last_execute_finished_at: Option<Instant>,
    last_execute_error: Option<String>,
    pending_execute_count: usize,
    lazy_exif_checked: HashSet<String>,
    exif_scan_generation: Arc<AtomicU64>,
    exif_scan_rx: Option<crossbeam_channel::Receiver<ExifScanBatch>>,
    last_window_title: String,
    egui_ctx: Option<egui::Context>,
}

impl IvApp {
    /// Creates the GUI application, registering `PhotoRenderResources` in `cc.wgpu_render_state`.
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        launch_target: Option<PathBuf>,
        config: Config,
        config_path: PathBuf,
        config_error: Option<String>,
        library_cache_path: PathBuf,
    ) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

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

        let mut app = Self::build_core(
            launch_target.as_deref(),
            config,
            config_path,
            true,
            config_error,
            library_cache_path,
            Some(cc.egui_ctx.clone()),
            false,
        );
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
        Self::build_core(
            launch_target.as_deref(),
            config,
            PathBuf::from("config.toml"),
            false,
            config_error,
            library_cache_path,
            None,
            true,
        )
    }

    /// Creates a headless `IvApp` bound to a real `config.toml` path (supporting `:reload` tests).
    pub fn new_headless_with_config(
        launch_target: Option<PathBuf>,
        config_path: PathBuf,
        library_cache_path: PathBuf,
    ) -> Self {
        let (config, config_error) = load_or_init_config(&config_path);
        Self::build_core(
            launch_target.as_deref(),
            config,
            config_path,
            true,
            config_error,
            library_cache_path,
            None,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_core(
        launch_target: Option<&Path>,
        config: Config,
        config_path: PathBuf,
        has_real_config_path: bool,
        config_error: Option<String>,
        library_cache_path: PathBuf,
        egui_ctx: Option<egui::Context>,
        sync_library_scan: bool,
    ) -> Self {
        let workers = std::thread::available_parallelism()
            .map_or(2, |n| n.get().saturating_sub(1).clamp(1, 3));
        let key_router = KeyRouter::new(&config.ux);
        let sidebar_open = launch_target.is_none();
        let sidebar_focused = sidebar_open;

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
            sidebar_open,
            sidebar_focused,
            sidebar_selected_path: None,
            scroll_sidebar_to_selected: false,
            last_sidebar_visible_rows: 20,
            help_open: false,
            histogram_open: false,
            histogram_mode: HistogramMode::RgbLuma,
            cached_histogram: None,
            straighten_dragging: false,
            last_edit_at: None,
            status_message: None,
            execute_in_flight: false,
            execute_handle: None,
            execute_progress: None,
            execute_progress_rx: None,
            execute_done_rx: None,
            last_execute_summary: None,
            last_execute_finished_at: None,
            last_execute_error: None,
            pending_execute_count: 0,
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
        self.histogram_open
    }

    pub fn histogram_mode(&self) -> HistogramMode {
        self.histogram_mode
    }

    pub fn sidebar_open(&self) -> bool {
        self.sidebar_open
    }

    pub fn sidebar_focused(&self) -> bool {
        self.sidebar_focused
    }

    pub fn sidebar_selected_path(&self) -> Option<&Path> {
        self.sidebar_selected_path.as_deref()
    }

    pub fn drives(&self) -> &[LibraryDriveState] {
        &self.drives
    }

    pub fn execute_in_flight(&self) -> bool {
        self.execute_in_flight
    }

    pub fn last_execute_summary(&self) -> Option<&ExecuteSummary> {
        self.last_execute_summary.as_ref()
    }

    /// Processes one `KeyEvent` through `KeyRouter` and applies any emitted actions.
    pub fn handle_key_event(&mut self, ev: KeyEvent) {
        let prev_mode = self.key_router.mode();
        let sidebar_blocking_crop = prev_mode == Mode::Normal
            && self.sidebar_open
            && self.sidebar_focused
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

    /// Applies a semantic UI `Action`.
    pub fn apply_action(&mut self, action: Action) {
        const ZOOM_PAN_STEP: f32 = 0.08;
        let sidebar_nav = self.sidebar_open
            && self.sidebar_focused
            && self.key_router.mode() == Mode::Normal
            && !self.help_open;
        let zoom_pan_active = !sidebar_nav
            && !self.grid_view
            && self.key_router.mode() == Mode::Normal
            && self.viewport.zoom_toggle;

        match action {
            Action::MoveNext(n) => {
                if sidebar_nav {
                    if let Some(path) = self.sidebar_selected_path.clone() {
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
                let sidebar_page = (self.last_sidebar_visible_rows / 2).max(1) as isize;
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
                let sidebar_page = (self.last_sidebar_visible_rows / 2).max(1) as isize;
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
                if self.sidebar_open {
                    self.sidebar_focused = !self.sidebar_focused;
                    if self.sidebar_focused {
                        self.sync_sidebar_selection();
                        self.scroll_sidebar_to_selected = true;
                    }
                } else {
                    self.sidebar_open = true;
                    self.sidebar_focused = true;
                    self.sync_sidebar_selection();
                    self.scroll_sidebar_to_selected = true;
                    if self.drives.is_empty() && !self.config.library_roots.is_empty() {
                        self.start_library_scan();
                    }
                }
            }
            Action::ToggleSidebarFocus => {
                if self.key_router.mode() == Mode::Normal && !self.help_open && self.sidebar_open {
                    self.sidebar_focused = !self.sidebar_focused;
                    if self.sidebar_focused {
                        self.sync_sidebar_selection();
                        self.scroll_sidebar_to_selected = true;
                    }
                }
            }
            Action::Confirm => {
                if self.key_router.mode() == Mode::Normal && !self.help_open {
                    if self.sidebar_open && self.sidebar_focused {
                        if let Some(path) = self.sidebar_selected_path.clone()
                            && self.open_target(&path)
                        {
                            self.sidebar_open = false;
                        }
                    } else if self.grid_view {
                        self.grid_view = false;
                        self.viewport.reset_view();
                    }
                }
            }
            Action::OpenSelectedShoot { hide_sidebar } => {
                if let Some(path) = self.sidebar_selected_path.clone()
                    && self.open_target(&path)
                    && hide_sidebar
                {
                    self.sidebar_open = false;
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
                    self.sidebar_focused = false;
                    self.grid_view = !self.grid_view;
                    self.viewport.reset_view();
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
                self.sidebar_open = !self.sidebar_open;
                if self.sidebar_open {
                    self.sidebar_focused = true;
                    self.sync_sidebar_selection();
                    self.scroll_sidebar_to_selected = true;
                    if self.drives.is_empty() && !self.config.library_roots.is_empty() {
                        self.start_library_scan();
                    }
                } else {
                    self.sidebar_focused = false;
                }
            }
            Action::ShowSidebar => {
                self.sidebar_open = true;
                self.sidebar_focused = true;
                self.sync_sidebar_selection();
                self.scroll_sidebar_to_selected = true;
                if self.drives.is_empty() && !self.config.library_roots.is_empty() {
                    self.start_library_scan();
                }
            }
            Action::HideSidebar => {
                self.sidebar_open = false;
                self.sidebar_focused = false;
            }
            Action::EnterCrop => {
                self.help_open = false;
                if let Some(photo) = self.active_photo().cloned() {
                    if photo.jpeg_path.is_none() {
                        self.key_router.exit_to_normal();
                        self.straighten_dragging = false;
                        self.set_status("RAW-only photo: cropping disabled (no JPEG)");
                    } else {
                        self.sidebar_focused = false;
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
                } else if self.sidebar_focused {
                    self.sidebar_focused = false;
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
                    let next = match photo.edit.aspect {
                        AspectPreset::Free => AspectPreset::Original,
                        AspectPreset::Original => AspectPreset::Ratio4x5,
                        AspectPreset::Ratio4x5 => AspectPreset::Ratio1x1,
                        AspectPreset::Ratio1x1 => AspectPreset::Ratio4x3,
                        AspectPreset::Ratio4x3 => AspectPreset::Ratio3x2,
                        AspectPreset::Ratio3x2 => AspectPreset::Ratio16x9,
                        AspectPreset::Ratio16x9 => AspectPreset::Free,
                    };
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
                if self.execute_in_flight {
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

        if let Some(rx) = &self.execute_progress_rx {
            while let Ok(progress) = rx.try_recv() {
                self.execute_progress = Some(progress);
                updated = true;
            }
        }

        let done_msg = self
            .execute_done_rx
            .as_ref()
            .and_then(|rx| match rx.try_recv() {
                Ok(res) => Some(Ok(res)),
                Err(TryRecvError::Disconnected) => Some(Err(())),
                Err(TryRecvError::Empty) => None,
            });

        if let Some(done) = done_msg {
            self.execute_in_flight = false;
            if let Some(handle) = self.execute_handle.take() {
                let _ = handle.join();
            }
            self.execute_progress = None;
            self.execute_progress_rx = None;
            self.execute_done_rx = None;
            match done {
                Ok(Ok((updated_shoot, summary))) => {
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
                    self.last_execute_finished_at =
                        if summary.conflicts.is_empty() && summary.errors.is_empty() {
                            Some(Instant::now())
                        } else {
                            None
                        };
                    self.last_execute_summary = Some(summary);
                    self.last_execute_error = None;
                    updated = true;
                }
                Ok(Err(err_msg)) => {
                    self.last_execute_finished_at = None;
                    self.last_execute_error = Some(err_msg);
                    updated = true;
                }
                Err(()) => {
                    self.last_execute_finished_at = None;
                    self.last_execute_error =
                        Some("Execute worker disconnected unexpectedly".into());
                    updated = true;
                }
            }
        }

        if let Some(finished_at) = self.last_execute_finished_at
            && finished_at.elapsed() >= EXECUTE_TOAST_TTL
        {
            self.last_execute_summary = None;
            self.last_execute_finished_at = None;
            updated = true;
        }

        if let Some((_, at)) = &self.status_message
            && at.elapsed() > STATUS_MSG_TTL
        {
            self.status_message = None;
        }

        updated
    }

    fn set_status(&mut self, msg: impl Into<String>) {
        self.status_message = Some((msg.into(), Instant::now()));
    }

    fn filtered_indices(&self) -> Vec<usize> {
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

    fn ensure_active_in_filter(&mut self) {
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

    fn exit_crop_if_uneditable(&mut self) {
        if self.key_router.mode() == Mode::Crop
            && self.active_photo().is_none_or(|p| p.jpeg_path.is_none())
        {
            self.exit_crop_mode();
        }
    }

    fn sync_router_aspect(&mut self) {
        if let Some(photo) = self.active_photo() {
            self.key_router.set_aspect(photo.edit.aspect);
        } else {
            self.key_router.set_aspect(AspectPreset::Free);
        }
    }

    fn recompute_pending_count(&mut self) {
        self.pending_execute_count = self
            .shoot
            .as_ref()
            .map_or(0, |s| s.pending_change_count(&self.config.presets));
    }

    fn ensure_active_exif_populated(&mut self) {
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
        if let Some(path) = photo
            .jpeg_path
            .as_deref()
            .or(photo.raw_path.as_deref())
            .filter(|p| p.is_file())
        {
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

    fn cycle_filter(&mut self) {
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
        if self.execute_in_flight {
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

    fn active_upright_dims(&self) -> (u32, u32) {
        if let Some(photo) = self.active_photo()
            && let Some(path) = photo_display_path(photo)
        {
            if let Some(img) = self.decode_cache.get_full(&path) {
                return (img.width, img.height);
            }
            if let Some(thumb) = self.decode_cache.get_thumbnail(&path) {
                return (thumb.width, thumb.height);
            }
        }
        (3, 2)
    }

    fn active_decoded_or_thumb(&self, photo: &PhotoItem) -> Option<(Arc<DecodedImage>, bool)> {
        let path = photo_display_path(photo)?;
        if let Some(full) = self.decode_cache.get_full(&path) {
            return Some((full, false));
        }
        self.decode_cache
            .get_thumbnail(&path)
            .map(|thumb| (thumb, true))
    }

    fn apply_auto_levels_to_active(&mut self) {
        if self.execute_in_flight {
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

    fn active_histogram(&mut self, display_edit: &EditParams) -> Option<HistogramData> {
        let photo = self.active_photo()?.clone();
        let (img, is_thumb) = self.active_decoded_or_thumb(&photo)?;
        let key =
            HistogramCacheKey::new(&photo.key, self.decode_generation, is_thumb, display_edit);
        if let Some((cached_key, cached_data)) = &self.cached_histogram
            && cached_key == &key
        {
            return Some(cached_data.clone());
        }
        let computed = compute_histogram(&img, display_edit);
        self.cached_histogram = Some((key, computed.clone()));
        Some(computed)
    }

    fn mutate_active_edit(&mut self, mut f: impl FnMut(&mut EditParams, (u32, u32))) {
        if self.execute_in_flight {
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

    fn set_active_edit_direct(&mut self, next: EditParams) {
        if self.execute_in_flight {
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

    fn exit_crop_mode(&mut self) {
        if self.key_router.mode() == Mode::Crop {
            self.key_router.exit_to_normal();
        }
        self.straighten_dragging = false;
    }

    fn open_target(&mut self, target: &Path) -> bool {
        if self.execute_in_flight {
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
                self.sidebar_focused = false;
                self.lazy_exif_checked.clear();
                self.exit_crop_mode();
                self.filter = Filter::All;
                self.grid_view = false;
                self.last_edit_at = None;
                self.last_execute_summary = None;
                self.last_execute_finished_at = None;
                self.last_execute_error = None;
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
        if self.execute_in_flight {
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
        self.cached_histogram = None;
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
        if !self.config.library_roots.is_empty() && (self.sidebar_open || !self.drives.is_empty()) {
            self.start_library_scan();
        } else if self.config.library_roots.is_empty() && !self.library_scanning {
            self.drives.clear();
            self.sidebar_selected_path = None;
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
        if self.execute_in_flight {
            self.set_status("Execute already in progress");
            return;
        }
        let Some(_) = &self.shoot else {
            self.set_status("No shoot open to execute");
            return;
        };
        self.flush_if_dirty();

        let mut shoot_clone = self.shoot.clone().unwrap();
        let presets = self.config.presets.clone();
        let ctx = self.egui_ctx.clone();

        let (prog_tx, prog_rx) = crossbeam_channel::unbounded();
        let (done_tx, done_rx) = crossbeam_channel::bounded(1);
        self.execute_in_flight = true;
        self.execute_progress = Some(ExecuteProgress {
            stage: "starting".to_string(),
            completed: 0,
            total: 0,
        });
        self.execute_progress_rx = Some(prog_rx);
        self.execute_done_rx = Some(done_rx);
        self.last_execute_summary = None;
        self.last_execute_finished_at = None;
        self.last_execute_error = None;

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
                let payload = match res {
                    Ok(summary) => Ok((shoot_out, summary)),
                    Err(err) => Err(err.to_string()),
                };
                let _ = done_tx.send(payload);
                if let Some(c) = ctx {
                    c.request_repaint();
                }
            })
            .expect("failed to spawn execute thread");
        self.execute_handle = Some(handle);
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
            self.sidebar_selected_path = None;
            return;
        }
        if let Some(sel) = &self.sidebar_selected_path
            && online.iter().any(|p| p == sel)
        {
            return;
        }
        if let Some(shoot) = &self.shoot
            && online.iter().any(|p| p == &shoot.root)
        {
            self.sidebar_selected_path = Some(shoot.root.clone());
            return;
        }
        self.sidebar_selected_path = online.into_iter().next();
    }

    fn move_sidebar_selection(&mut self, delta: isize) {
        let online = self.online_shoot_paths();
        if online.is_empty() {
            self.sidebar_selected_path = None;
            return;
        }
        let cur = self
            .sidebar_selected_path
            .as_ref()
            .and_then(|sel| online.iter().position(|p| p == sel))
            .unwrap_or(0);
        let next = if delta >= 0 {
            cur.saturating_add(delta as usize).min(online.len() - 1)
        } else {
            cur.saturating_sub((-delta) as usize)
        };
        self.sidebar_selected_path = Some(online[next].clone());
        self.scroll_sidebar_to_selected = true;
    }

    fn jump_sidebar_selection(&mut self, first: bool) {
        let online = self.online_shoot_paths();
        if online.is_empty() {
            self.sidebar_selected_path = None;
            return;
        }
        self.sidebar_selected_path = if first {
            online.into_iter().next()
        } else {
            online.into_iter().last()
        };
        self.scroll_sidebar_to_selected = true;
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
            .map(|&idx| photo_display_path(&shoot.photos[idx]))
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

        if self.execute_in_flight && ctx.input(|i| i.viewport().close_requested()) {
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
                        && self.sidebar_open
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

        self.last_sidebar_visible_rows =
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
        let pending_exec = self.pending_execute_count;
        let status_msg = self.status_message.as_ref().map(|(m, _)| m.as_str());

        let bar_action = show_status_bar(
            ui,
            self.key_router.mode(),
            self.key_router.command_buffer(),
            self.key_router.pending_sequence(),
            self.filter,
            filtered_pos,
            filtered.len(),
            total_photos,
            self.active_photo(),
            self.viewport.is_zoomed(),
            self.grid_view,
            self.sidebar_open,
            self.histogram_open,
            pending_exec,
            self.execute_in_flight,
            status_msg,
            peeking_original,
        );
        match bar_action {
            StatusBarAction::None => {}
            StatusBarAction::ToggleSidebar => self.apply_action(Action::ToggleSidebar),
            StatusBarAction::ToggleHistogram => self.apply_action(Action::ToggleHistogram),
            StatusBarAction::ToggleGrid => self.apply_action(Action::ToggleGrid),
            StatusBarAction::ToggleCrop => {
                self.sidebar_focused = false;
                self.apply_action(Action::EnterCrop);
            }
            StatusBarAction::CycleFilter => self.cycle_filter(),
            StatusBarAction::Execute => self.apply_action(Action::Execute),
            StatusBarAction::ToggleHelp => self.apply_action(Action::ToggleHelp),
        }

        // 3. Collapsible Library Sidebar
        if self.sidebar_open {
            let active_root = self.shoot.as_ref().map(|s| s.root.clone());
            let scroll_sidebar = std::mem::take(&mut self.scroll_sidebar_to_selected);
            match show_library_sidebar(
                ui,
                &self.drives,
                active_root.as_deref(),
                self.sidebar_selected_path.as_deref(),
                self.sidebar_focused,
                scroll_sidebar,
                &self.config_path,
                self.library_scanning,
            ) {
                SidebarAction::None => {}
                SidebarAction::OpenShoot(path) => {
                    self.sidebar_selected_path = Some(path.clone());
                    let _ = self.open_target(&path);
                }
                SidebarAction::RefreshLibrary => self.reload_current(),
                SidebarAction::Collapse => {
                    self.sidebar_open = false;
                    self.sidebar_focused = false;
                }
            }
        }

        let toast_visible = self.execute_in_flight
            || self.last_execute_summary.is_some()
            || self.last_execute_error.is_some();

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

        if self.histogram_open && !self.grid_view && self.shoot.is_some() && !self.help_open {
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
                self.histogram_mode,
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
                self.histogram_open = false;
            }
        }

        // 5. Central Viewport / Grid / Landing view
        let mut decode_pending_active = false;
        let mut grid_pending_thumbs = 0usize;

        CentralPanel::no_frame().show(ui, |ui| {
            let central_rect = ui.available_rect_before_wrap();
            if self.sidebar_focused
                && ui.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer
                            .interact_pos()
                            .is_some_and(|p| central_rect.contains(p))
                })
            {
                self.sidebar_focused = false;
            }
            if self.shoot.is_none() {
                let rect = ui.available_rect_before_wrap();
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_rgb(16, 18, 22));
                ui.centered_and_justified(|ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(rect.height() * 0.25);
                        ui.label(
                            RichText::new("iv")
                                .size(36.0)
                                .strong()
                                .color(Color32::from_rgb(226, 232, 240)),
                        );
                        ui.label(
                            RichText::new(APP_VERSION)
                                .monospace()
                                .size(12.5)
                                .color(Color32::from_gray(135)),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(
                                "Select a shoot from the sidebar, drag a folder here, or run :open <path>",
                            )
                            .size(14.0)
                            .color(Color32::from_gray(165)),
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
                                .color(Color32::from_rgb(125, 211, 252)),
                            );
                        }
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Press ? for keyboard shortcuts")
                                .size(12.0)
                                .color(Color32::from_gray(130)),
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
                    self.sidebar_focused = false;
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
                let display_path = photo_display_path(&active);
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
                    &photo_key,
                    self.decode_generation,
                    cached_img,
                    &mut draft_edit,
                    crop_mode,
                    self.straighten_dragging,
                    decode_pending_active,
                    decode_error.as_deref(),
                );
                if changed && !peeking_original {
                    self.set_active_edit_direct(draft_edit);
                }
            } else {
                let rect = ui.available_rect_before_wrap();
                ui.painter()
                    .rect_filled(rect, 0.0, Color32::from_rgb(16, 18, 22));
                ui.painter().text(
                    rect.center(),
                    Align2::CENTER_CENTER,
                    "No photos in current view",
                    egui::FontId::proportional(15.0),
                    Color32::from_gray(150),
                );
            }
        });

        // 6. Execute progress / summary toast
        if show_execute_toast(
            &ctx,
            self.execute_in_flight,
            self.execute_progress.as_ref(),
            self.last_execute_summary.as_ref(),
            self.last_execute_error.as_deref(),
        ) {
            self.last_execute_summary = None;
            self.last_execute_finished_at = None;
            self.last_execute_error = None;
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
            || self.execute_in_flight
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        } else if let Some(finished_at) = self.last_execute_finished_at {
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
        if let Some(handle) = self.execute_handle.take() {
            let _ = handle.join();
        }
        self.poll_background();
        self.flush_if_dirty();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, shift: bool, alt: bool) -> Modifiers {
        Modifiers {
            alt,
            ctrl,
            shift,
            mac_cmd: false,
            command: ctrl,
        }
    }

    #[test]
    fn translate_egui_events_deduplicates_paired_text_and_supports_shifted_punctuation() {
        let events = vec![
            egui::Event::Key {
                key: Key::Semicolon,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods(false, true, false),
            },
            egui::Event::Text(":".to_string()),
            egui::Event::Key {
                key: Key::Equals,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods(false, true, false),
            },
            egui::Event::Text("+".to_string()),
            egui::Event::Key {
                key: Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Text(" ".to_string()),
            egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
        ];

        let translated = translate_egui_events(&events, Modifiers::NONE);
        assert_eq!(
            translated,
            vec![
                KeyEvent {
                    key: ":".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "+".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: " ".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "Enter".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
            ]
        );
    }

    #[test]
    fn translate_egui_events_falls_back_when_key_has_no_text_event_and_respects_alt() {
        let events = vec![
            egui::Event::Key {
                key: Key::Space,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Key {
                key: Key::ArrowLeft,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            },
            egui::Event::Key {
                key: Key::X,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: mods(false, false, true),
            },
            egui::Event::Text("x".to_string()),
        ];

        let translated = translate_egui_events(&events, Modifiers::NONE);
        assert_eq!(
            translated,
            vec![
                KeyEvent {
                    key: " ".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "Left".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                },
                KeyEvent {
                    key: "x".to_string(),
                    ctrl: false,
                    shift: false,
                    alt: true,
                },
            ]
        );
    }

    #[test]
    fn show_ui_renders_modes_debounces_manifest_and_never_writes_on_view_only() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        for name in ["A.JPG", "B.JPG"] {
            let mut buf = Vec::new();
            let enc = Encoder::new(&mut buf, 85);
            enc.encode(&[128u8; 32 * 24 * 3], 32, 24, ColorType::Rgb)
                .unwrap();
            std::fs::write(shoot_dir.join(name), buf).unwrap();
        }
        let cache_path = dir.path().join("cache.json");

        let mut app = IvApp::new_headless(
            Some(shoot_dir.clone()),
            Config::default(),
            Some("Test config error banner".to_string()),
            cache_path,
        );
        let ctx = egui::Context::default();
        fn step(ctx: &egui::Context, app: &mut IvApp, events: Vec<egui::Event>) {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 800.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| app.show_ui(ui));
            out.textures_delta.clear();
        }

        // 1. View-only navigation (l, h, v, Enter, ?) never creates .iv.json
        step(&ctx, &mut app, vec![egui::Event::Text("l".to_string())]);
        assert_eq!(app.active_photo().unwrap().stem, "B");
        assert!(!shoot_dir.join(".iv.json").exists());

        // Toggle grid with 'v', return with 'Enter'
        step(&ctx, &mut app, vec![egui::Event::Text("v".to_string())]);
        assert!(app.grid_view());
        step(
            &ctx,
            &mut app,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert!(!app.grid_view());

        // Open help with '?', enter Crop with 'c' (closes help), exit Crop with Escape
        step(&ctx, &mut app, vec![egui::Event::Text("?".to_string())]);
        assert!(app.help_open);
        step(&ctx, &mut app, vec![egui::Event::Text("c".to_string())]);
        assert!(!app.help_open);
        assert_eq!(app.mode(), Mode::Crop);
        step(
            &ctx,
            &mut app,
            vec![egui::Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            }],
        );
        assert_eq!(app.mode(), Mode::Normal);
        assert!(!shoot_dir.join(".iv.json").exists());

        // 2. Mark Keep ('a') and wait past 300ms debounce -> show_ui auto-saves .iv.json
        step(&ctx, &mut app, vec![egui::Event::Text("a".to_string())]);
        assert!(!shoot_dir.join(".iv.json").exists());
        std::thread::sleep(Duration::from_millis(320));
        step(&ctx, &mut app, Vec::new());
        assert!(shoot_dir.join(".iv.json").is_file());
    }

    #[test]
    fn rotate_90_in_edit_mode_reapplies_aspect_and_clamps_crop_to_rotated_bounds() {
        use crate::model::{CropRect, NormalizedTransform};
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let mut buf = Vec::new();
        let enc = Encoder::new(&mut buf, 90);
        enc.encode(&[128u8; 300 * 200 * 3], 300, 200, ColorType::Rgb)
            .unwrap();
        let img_path = shoot_dir.join("LANDSCAPE.JPG");
        std::fs::write(&img_path, buf).unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        while app.decode_cache.get_full(&img_path).is_none() {
            app.poll_background();
            assert!(
                Instant::now() < deadline,
                "timed out decoding 300x200 image"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Case A: 16:9 locked crop + 8° straighten on 3:2 -> rotate 90° CW ('r')
        app.handle_key_event(KeyEvent {
            key: "c".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.mode(), Mode::Crop);
        app.apply_action(Action::SetAspect(AspectPreset::Ratio16x9));
        app.apply_action(Action::AdjustStraighten(8.0));
        app.handle_key_event(KeyEvent {
            key: "r".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });

        let edit_a = app.active_photo().unwrap().edit;
        assert_eq!(edit_a.rotate_90, 1);
        let rot_aspect_a = 200.0_f32 / 300.0_f32;
        let actual_ratio = (edit_a.crop.w * rot_aspect_a) / edit_a.crop.h;
        assert!(
            (actual_ratio - 16.0 / 9.0).abs() < 1e-3,
            "expected 16:9 after 90° CW rotation, got {actual_ratio}"
        );
        let tf_a = NormalizedTransform::from_edit(300, 200, &edit_a);
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let [su, sv] = tf_a.output_uv_to_source_uv(u, v);
            assert!(
                (-1e-4..=1.0 + 1e-4).contains(&su) && (-1e-4..=1.0 + 1e-4).contains(&sv),
                "rotated 16:9 corner ({u}, {v}) escaped bounds: ({su}, {sv})"
            );
        }

        // Case B: Free wide crop + 10° straighten on 3:2 -> rotate 90° CCW ('R') back to 0° then 3
        app.apply_action(Action::ResetEdits);
        app.set_active_edit_direct(EditParams {
            rotate_90: 0,
            straighten_deg: 10.0,
            crop: CropRect {
                cx: 0.72,
                cy: 0.5,
                w: 0.50,
                h: 0.35,
            },
            aspect: AspectPreset::Free,
            aspect_portrait: false,
            exposure_ev: 0.0,
            ..Default::default()
        });
        app.handle_key_event(KeyEvent {
            key: "R".to_string(),
            ctrl: false,
            shift: true,
            alt: false,
        });
        let edit_b = app.active_photo().unwrap().edit;
        assert_eq!(edit_b.rotate_90, 3);
        let tf_b = NormalizedTransform::from_edit(300, 200, &edit_b);
        for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
            let [su, sv] = tf_b.output_uv_to_source_uv(u, v);
            assert!(
                (-1e-4..=1.0 + 1e-4).contains(&su) && (-1e-4..=1.0 + 1e-4).contains(&sv),
                "rotated Free corner ({u}, {v}) escaped bounds: ({su}, {sv})"
            );
        }
    }

    #[test]
    fn switching_to_empty_shoot_from_edit_mode_resets_to_normal_mode() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_a = dir.path().join("shoot_a");
        let shoot_b_empty = dir.path().join("shoot_b_empty");
        std::fs::create_dir_all(&shoot_a).unwrap();
        std::fs::create_dir_all(&shoot_b_empty).unwrap();

        let mut buf = Vec::new();
        let enc = Encoder::new(&mut buf, 85);
        enc.encode(&[100u8; 32 * 24 * 3], 32, 24, ColorType::Rgb)
            .unwrap();
        std::fs::write(shoot_a.join("IMG_1.JPG"), buf).unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_a),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );

        app.handle_key_event(KeyEvent {
            key: "c".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.mode(), Mode::Crop);

        // Switch via open_target (same path as sidebar click or dropped folder) to empty shoot
        app.open_target(&shoot_b_empty);
        assert!(app.active_photo().is_none());
        assert_eq!(app.mode(), Mode::Normal);

        // Normal-mode commands must work immediately without pressing Esc
        app.handle_key_event(KeyEvent {
            key: "v".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(app.grid_view());
        app.handle_key_event(KeyEvent {
            key: ":".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.mode(), Mode::Command);
    }

    #[test]
    fn corrupt_file_stops_retrying_and_shows_preview_unavailable_without_60hz_spin() {
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let bad_path = shoot_dir.join("CORRUPT.JPG");
        std::fs::write(&bad_path, b"corrupt-jpeg-data").unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );

        let ctx = egui::Context::default();
        let step_out = |ctx: &egui::Context, app: &mut IvApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 800.0),
                )),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(raw, |ui| app.show_ui(ui));
            out.textures_delta.clear();
            out
        };

        // Wait for single-view full decode failure and worker quiescence
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.decode_cache.get_full_error(&bad_path).is_none()
            || app.decode_cache.has_pending_work()
        {
            app.poll_background();
            assert!(
                Instant::now() < deadline,
                "timed out waiting for full error"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let has_preview_unavailable = |out: &egui::FullOutput| {
            out.shapes.iter().any(|clipped| {
                matches!(
                    &clipped.shape,
                    egui::epaint::Shape::Text(ts) if ts.galley.text().contains("Preview unavailable")
                )
            })
        };

        // Warm up initial egui panel sizing passes, then verify steady-state does NOT request 60Hz repaint
        for _ in 0..4 {
            let _ = step_out(&ctx, &mut app, Vec::new());
        }
        let out_single = step_out(&ctx, &mut app, Vec::new());
        assert!(has_preview_unavailable(&out_single));
        let delay_single = out_single
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(Duration::MAX, |v| v.repaint_delay);
        assert!(
            delay_single > Duration::from_secs(1),
            "single view kept spinning after decode error: delay={delay_single:?}"
        );

        // Switch to grid view ('v'), render once to queue thumbnail, wait for failure
        let _ = step_out(&ctx, &mut app, vec![egui::Event::Text("v".to_string())]);
        assert!(app.grid_view());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !app
            .decode_cache
            .is_thumb_failed(&bad_path, grid::THUMB_REQUEST_EDGE)
            || app.decode_cache.has_pending_work()
        {
            app.poll_background();
            assert!(
                Instant::now() < deadline,
                "timed out waiting for thumb failure"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Draining/sizing frames then steady-state frame must NOT request 30Hz repaint or re-queue
        for _ in 0..4 {
            let _ = step_out(&ctx, &mut app, Vec::new());
        }
        let out_grid = step_out(&ctx, &mut app, Vec::new());
        assert!(has_preview_unavailable(&out_grid));
        let delay_grid = out_grid
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map_or(Duration::MAX, |v| v.repaint_delay);
        assert!(
            delay_grid > Duration::from_secs(1),
            "grid view kept spinning after thumb error: delay={delay_grid:?}"
        );
    }

    #[test]
    fn legacy_manifest_lazily_populates_active_exif_without_dirtying_disk() {
        use chrono::NaiveDate;
        use exif::{Field, In, Rational, Tag, Value};
        use img_parts::ImageEXIF;
        use img_parts::jpeg::Jpeg;
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();

        let mut jpeg_bytes = Vec::new();
        Encoder::new(&mut jpeg_bytes, 85)
            .encode(&[100u8; 16 * 16 * 3], 16, 16, ColorType::Rgb)
            .unwrap();
        let fields = vec![
            Field {
                tag: Tag::Make,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"RICOH".to_vec()]),
            },
            Field {
                tag: Tag::Model,
                ifd_num: In::PRIMARY,
                value: Value::Ascii(vec![b"GR III".to_vec()]),
            },
            Field {
                tag: Tag::FocalLength,
                ifd_num: In::PRIMARY,
                value: Value::Rational(vec![Rational::from((183, 10))]),
            },
            Field {
                tag: Tag::PhotographicSensitivity,
                ifd_num: In::PRIMARY,
                value: Value::Short(vec![400]),
            },
        ];
        let mut writer = exif::experimental::Writer::new();
        for f in &fields {
            writer.push_field(f);
        }
        let mut exif_cur = std::io::Cursor::new(Vec::new());
        writer.write(&mut exif_cur, true).unwrap();
        let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
        jpeg.set_exif(Some(exif_cur.into_inner().into()));
        let mut out = Vec::new();
        jpeg.encoder().write_to(&mut out).unwrap();
        std::fs::write(shoot_dir.join("R0001.JPG"), out).unwrap();

        // Simulate older .iv.json with capture_time: Some(...) and NO exif field
        let legacy_json = r#"{
  "version": 1,
  "photos": {
    "r0001": {
      "stem": "R0001",
      "mark": "Unmarked",
      "last_executed_folder": "Root",
      "mark_dirty": false,
      "capture_time": "2026-12-13T10:00:00",
      "edit": {},
      "exports": {}
    }
  }
}"#;
        let manifest_path = shoot_dir.join(".iv.json");
        std::fs::write(&manifest_path, legacy_json).unwrap();
        let _ = NaiveDate::from_ymd_opt(2026, 12, 13);

        let app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );

        let active = app.active_photo().unwrap();
        assert_eq!(active.exif.make.as_deref(), Some("RICOH"));
        assert_eq!(active.exif.model.as_deref(), Some("GR III"));
        assert_eq!(active.exif.iso, Some(400));
        assert!(!app.shoot().unwrap().manifest_dirty);
        assert_eq!(
            std::fs::read_to_string(&manifest_path).unwrap(),
            legacy_json
        );
    }

    #[test]
    fn raw_only_photo_disables_edit_mode_mutations_and_exits_edit_on_navigation() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();

        let mut jpg_bytes = Vec::new();
        Encoder::new(&mut jpg_bytes, 85)
            .encode(&[120u8; 16 * 16 * 3], 16, 16, ColorType::Rgb)
            .unwrap();
        std::fs::write(shoot_dir.join("A_JPEG.JPG"), &jpg_bytes).unwrap();
        std::fs::write(shoot_dir.join("B_RAW_ONLY.RAF"), b"RAW_BYTES").unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir.clone()),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );
        // Active is A_JPEG, move to B_RAW_ONLY
        app.handle_key_event(KeyEvent {
            key: "l".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().stem, "B_RAW_ONLY");
        assert!(app.active_photo().unwrap().jpeg_path.is_none());

        // Pressing 'c' or ',c' must NOT enter Crop mode
        app.handle_key_event(KeyEvent {
            key: "c".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.mode(), Mode::Normal);
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(m, _)| m.contains("RAW-only"))
        );

        app.handle_key_event(KeyEvent {
            key: ",".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        app.handle_key_event(KeyEvent {
            key: "c".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.mode(), Mode::Normal);

        // Programmatic edit mutations must do nothing and keep manifest clean
        app.mutate_active_edit(|edit, _| edit.exposure_ev = 1.0);
        app.apply_action(Action::RotateCw);
        app.set_active_edit_direct(EditParams {
            exposure_ev: 0.5,
            ..Default::default()
        });
        assert!(app.active_photo().unwrap().edit.is_identity());
        assert!(!app.shoot().unwrap().manifest_dirty);
        assert!(!shoot_dir.join(".iv.json").exists());

        // Enter Crop mode on A_JPEG, then navigate/filter onto B_RAW_ONLY -> auto-exits Crop mode
        app.handle_key_event(KeyEvent {
            key: "h".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().stem, "A_JPEG");
        app.handle_key_event(KeyEvent {
            key: "c".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.mode(), Mode::Crop);

        // Mark A_JPEG as Kept, filter Unhandled -> lands on B_RAW_ONLY -> must exit Edit mode!
        app.apply_action(Action::SetMark(Mark::Keep));
        app.apply_action(Action::SetFilter(Filter::Unhandled));
        assert_eq!(app.active_photo().unwrap().stem, "B_RAW_ONLY");
        assert_eq!(app.mode(), Mode::Normal);
    }

    #[test]
    fn zoom_toggle_routes_hjkl_and_arrows_to_pan_without_switching_photos() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        for name in ["A.JPG", "B.JPG"] {
            let mut buf = Vec::new();
            Encoder::new(&mut buf, 85)
                .encode(&[128u8; 32 * 24 * 3], 32, 24, ColorType::Rgb)
                .unwrap();
            std::fs::write(shoot_dir.join(name), buf).unwrap();
        }

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );
        assert_eq!(app.active_photo().unwrap().stem, "A");

        // Enter 100% zoom with 'z'
        app.handle_key_event(KeyEvent {
            key: "z".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(app.viewport.zoom_toggle);
        assert_eq!(app.viewport.pan, [0.0, 0.0]);

        // h/j/k/l must pan instead of switching to B.JPG
        app.handle_key_event(KeyEvent {
            key: "l".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().stem, "A");
        assert!(
            app.viewport.pan[0] < 0.0,
            "expected pan right (pan[0] < 0), got {:?}",
            app.viewport.pan
        );

        app.handle_key_event(KeyEvent {
            key: "h".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!((app.viewport.pan[0]).abs() < 1e-5);

        app.handle_key_event(KeyEvent {
            key: "j".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().stem, "A");
        assert!(
            app.viewport.pan[1] < 0.0,
            "expected pan down (pan[1] < 0), got {:?}",
            app.viewport.pan
        );

        app.handle_key_event(KeyEvent {
            key: "k".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!((app.viewport.pan[1]).abs() < 1e-5);

        // Count prefix + clamping at [-0.5, 0.5]
        app.handle_key_event(KeyEvent {
            key: "9".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        app.handle_key_event(KeyEvent {
            key: "Left".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.viewport.pan[0], 0.5);

        // Esc exits 100% zoom and resets pan, then l switches photo again
        app.handle_key_event(KeyEvent {
            key: "Escape".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(!app.viewport.zoom_toggle);
        assert_eq!(app.viewport.pan, [0.0, 0.0]);
        app.handle_key_event(KeyEvent {
            key: "l".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().stem, "B");
    }

    #[test]
    fn sidebar_keyboard_navigation_moves_through_online_shoots_opens_and_unfocuses() {
        use crate::config::LibraryRoot;
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let online_root = dir.path().join("drive_online");
        let shoot_1 = online_root.join("2026/01_first");
        let shoot_2 = online_root.join("2026/02_second");
        std::fs::create_dir_all(&shoot_1).unwrap();
        std::fs::create_dir_all(&shoot_2).unwrap();

        for (shoot, name) in [
            (&shoot_1, "IMG_1A.JPG"),
            (&shoot_1, "IMG_1B.JPG"),
            (&shoot_2, "IMG_2A.JPG"),
        ] {
            let mut buf = Vec::new();
            Encoder::new(&mut buf, 85)
                .encode(&[100u8; 16 * 16 * 3], 16, 16, ColorType::Rgb)
                .unwrap();
            std::fs::write(shoot.join(name), buf).unwrap();
        }

        let offline_root = dir.path().join("drive_offline_missing");
        let cfg = Config {
            library_roots: vec![
                LibraryRoot {
                    name: "Online".to_string(),
                    path: online_root,
                },
                LibraryRoot {
                    name: "Offline".to_string(),
                    path: offline_root,
                },
            ],
            ..Default::default()
        };

        // Launch in library mode: sidebar open and focused on first online shoot
        let mut app = IvApp::new_headless(None, cfg, None, dir.path().join("cache.json"));
        assert!(app.sidebar_open());
        assert!(app.sidebar_focused());
        assert_eq!(app.sidebar_selected_path(), Some(shoot_1.as_path()));

        // Move down with 'j' to second online shoot, then open with Enter
        app.handle_key_event(KeyEvent {
            key: "j".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.sidebar_selected_path(), Some(shoot_2.as_path()));
        app.handle_key_event(KeyEvent {
            key: "Enter".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(
            app.shoot().map(|s| s.root.as_path()),
            Some(shoot_2.as_path())
        );
        assert!(!app.sidebar_open());
        assert!(!app.sidebar_focused());

        // Ctrl+w reopens and focuses hidden sidebar, 'k' moves back up to shoot_1, 'l' opens shoot_1 keeping sidebar open
        app.handle_key_event(KeyEvent {
            key: "w".to_string(),
            ctrl: true,
            shift: false,
            alt: false,
        });
        assert!(app.sidebar_open());
        assert!(app.sidebar_focused());
        app.handle_key_event(KeyEvent {
            key: "k".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.sidebar_selected_path(), Some(shoot_1.as_path()));
        app.handle_key_event(KeyEvent {
            key: "l".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(
            app.shoot().map(|s| s.root.as_path()),
            Some(shoot_1.as_path())
        );
        assert!(app.sidebar_open());
        assert!(!app.sidebar_focused());

        // Normal-mode 'j' switches photos in viewport when sidebar is NOT focused!
        assert_eq!(app.active_photo().unwrap().stem, "IMG_1A");
        app.handle_key_event(KeyEvent {
            key: "j".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().stem, "IMG_1B");

        // Tab focuses sidebar, Esc unfocuses without closing, <leader>s closes
        app.handle_key_event(KeyEvent {
            key: "Tab".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(app.sidebar_focused());
        app.handle_key_event(KeyEvent {
            key: "Escape".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(!app.sidebar_focused());
        assert!(app.sidebar_open());
        app.apply_action(Action::ToggleSidebar);
        assert!(!app.sidebar_open());
    }

    #[test]
    fn toggling_sidebar_in_direct_mode_triggers_library_scan() {
        use crate::config::LibraryRoot;
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let root = dir.path().join("library");
        let shoot_dir = root.join("2026/05_trip");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let mut buf = Vec::new();
        Encoder::new(&mut buf, 85)
            .encode(&[100u8; 16 * 16 * 3], 16, 16, ColorType::Rgb)
            .unwrap();
        std::fs::write(shoot_dir.join("IMG_1.JPG"), buf).unwrap();

        let cfg = Config {
            library_roots: vec![LibraryRoot {
                name: "2026".to_string(),
                path: root,
            }],
            ..Default::default()
        };

        // Direct shoot mode: sidebar initially closed and drives not scanned yet
        let mut app = IvApp::new_headless(
            Some(shoot_dir.clone()),
            cfg,
            None,
            dir.path().join("cache.json"),
        );
        assert!(!app.sidebar_open());
        assert!(app.drives().is_empty());

        // Toggling sidebar on via <leader>s triggers initial library scan
        app.handle_key_event(KeyEvent {
            key: " ".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        app.handle_key_event(KeyEvent {
            key: "s".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(app.sidebar_open());
        assert!(app.library_scanning);

        let deadline = Instant::now() + Duration::from_secs(5);
        while app.library_scanning {
            app.poll_background();
            assert!(
                Instant::now() < deadline,
                "timed out waiting for library scan"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.drives().len(), 1);
        assert_eq!(app.drives()[0].shoots.len(), 1);
        assert_eq!(app.drives()[0].shoots[0].abs_path, shoot_dir);
    }

    #[test]
    fn quit_is_refused_while_execute_is_in_flight() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let mut buf = Vec::new();
        Encoder::new(&mut buf, 85)
            .encode(&[100u8; 16 * 16 * 3], 16, 16, ColorType::Rgb)
            .unwrap();
        std::fs::write(shoot_dir.join("IMG_1.JPG"), buf).unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let mut init_out = ctx.run_ui(raw, |ui| app.show_ui(ui));
        init_out.textures_delta.clear();

        // Simulate in-flight execute
        app.execute_in_flight = true;
        app.apply_action(Action::Quit);
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(m, _)| m.contains("Execute in progress"))
        );

        let raw2 = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 800.0),
            )),
            ..Default::default()
        };
        let mut out2 = ctx.run_ui(raw2, |ui| app.show_ui(ui));
        out2.textures_delta.clear();
        let sent_close = out2
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .is_some_and(|v| v.commands.contains(&egui::ViewportCommand::Close));
        assert!(
            !sent_close,
            "Action::Quit must not send Close while execute is in flight"
        );
    }

    #[test]
    fn reload_reloads_config_presets_and_surfaces_malformed_toml() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let config_path = dir.path().join("config.toml");
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let mut buf = Vec::new();
        Encoder::new(&mut buf, 85)
            .encode(&[120u8; 16 * 16 * 3], 16, 16, ColorType::Rgb)
            .unwrap();
        std::fs::create_dir_all(shoot_dir.join("selected")).unwrap();
        std::fs::write(shoot_dir.join("selected/IMG_1.JPG"), &buf).unwrap();

        // Write initial config with one preset and run execute so pending_execute_count == 0
        std::fs::write(
            &config_path,
            r#"
[[presets]]
name = "social"
format = "jpeg"
max_long_edge = 2048
quality = 88
enabled = true
"#,
        )
        .unwrap();

        let mut app = IvApp::new_headless_with_config(
            Some(shoot_dir),
            config_path.clone(),
            dir.path().join("cache.json"),
        );
        app.apply_action(Action::Execute);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.execute_in_flight() {
            app.poll_background();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(app.pending_execute_count, 0);

        // Edit preset quality in config.toml and run :reload
        std::fs::write(
            &config_path,
            r#"
[ux]
leader = ";"

[[presets]]
name = "social"
format = "jpeg"
max_long_edge = 1024
quality = 72
enabled = true
"#,
        )
        .unwrap();
        app.apply_action(Action::Reload);
        assert!(app.config_error.is_none());
        assert_eq!(app.config.presets[0].quality, 72);
        assert_eq!(app.config.presets[0].max_long_edge, 1024);
        assert_eq!(app.config.ux.leader, ";");
        assert!(app.pending_execute_count > 0);
        // KeyRouter updated leader to ';'
        assert_eq!(
            app.key_router.handle_key(KeyEvent {
                key: ";".to_string(),
                ctrl: false,
                shift: false,
                alt: false,
            }),
            Vec::<Action>::new()
        );
        assert_eq!(
            app.key_router.handle_key(KeyEvent {
                key: "x".to_string(),
                ctrl: false,
                shift: false,
                alt: false,
            }),
            vec![Action::Execute]
        );

        // Malformed TOML on :reload surfaces error banner without crashing
        std::fs::write(&config_path, "[[presets]\nbroken = [").unwrap();
        app.apply_action(Action::Reload);
        assert!(app.config_error.is_some());
    }

    #[test]
    fn open_target_opens_immediately_and_hydrates_exif_in_background_preserving_active_photo() {
        use exif::{Field, In, Tag, Value};
        use img_parts::ImageEXIF;
        use img_parts::jpeg::Jpeg;
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let make_exif_jpeg = |dt: &str, make: &str, model: &str| -> Vec<u8> {
            let mut jpeg_bytes = Vec::new();
            Encoder::new(&mut jpeg_bytes, 85)
                .encode(&[100u8; 16 * 16 * 3], 16, 16, ColorType::Rgb)
                .unwrap();
            let fields = vec![
                Field {
                    tag: Tag::DateTimeOriginal,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![dt.as_bytes().to_vec()]),
                },
                Field {
                    tag: Tag::Make,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![make.as_bytes().to_vec()]),
                },
                Field {
                    tag: Tag::Model,
                    ifd_num: In::PRIMARY,
                    value: Value::Ascii(vec![model.as_bytes().to_vec()]),
                },
            ];
            let mut writer = exif::experimental::Writer::new();
            for f in &fields {
                writer.push_field(f);
            }
            let mut exif_cur = std::io::Cursor::new(Vec::new());
            writer.write(&mut exif_cur, true).unwrap();
            let mut jpeg = Jpeg::from_bytes(jpeg_bytes.into()).unwrap();
            jpeg.set_exif(Some(exif_cur.into_inner().into()));
            let mut out = Vec::new();
            jpeg.encoder().write_to(&mut out).unwrap();
            out
        };

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        // Filename order: A_LATE < B_EARLY; EXIF order: B_EARLY (08:00) < A_LATE (12:00)
        std::fs::write(
            shoot_dir.join("A_LATE.JPG"),
            make_exif_jpeg("2026:12:13 12:00:00", "FUJIFILM", "X-T5"),
        )
        .unwrap();
        std::fs::write(
            shoot_dir.join("B_EARLY.JPG"),
            make_exif_jpeg("2026:12:13 08:00:00", "RICOH", "GR IV"),
        )
        .unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );
        // Immediately after open_target, active photo #0 is A_LATE (filename order) with EXIF + capture_time
        assert_eq!(app.active_photo().unwrap().stem, "A_LATE");
        assert_eq!(
            app.active_photo().unwrap().exif.make.as_deref(),
            Some("FUJIFILM")
        );
        assert!(app.active_photo().unwrap().capture_time.is_some());

        let deadline = Instant::now() + Duration::from_secs(5);
        while app.exif_scan_rx.is_some() {
            app.poll_background();
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }

        // After background hydration, shoot sorted chronologically (B_EARLY at 0, A_LATE at 1),
        // and active_idx followed A_LATE so the user's current frame did not jump!
        assert_eq!(app.shoot().unwrap().photos[0].stem, "B_EARLY");
        assert_eq!(app.shoot().unwrap().photos[1].stem, "A_LATE");
        assert_eq!(app.active_photo().unwrap().stem, "A_LATE");
        assert_eq!(app.active_idx, Some(1));
    }

    #[test]
    fn single_key_s_toggles_folder_sidebar_open_and_closed() {
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );
        assert!(!app.sidebar_open());

        app.handle_key_event(KeyEvent {
            key: "s".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(app.sidebar_open());
        assert!(app.sidebar_focused());

        app.handle_key_event(KeyEvent {
            key: "s".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(!app.sidebar_open());
        assert!(!app.sidebar_focused());
    }

    #[test]
    fn ctrl_d_u_pages_sidebar_ctrl_w_switches_focus_and_enter_focuses_image_window() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let root = dir.path().join("library");
        for i in 0..25usize {
            let shoot_dir = root.join(format!("shoot_{i:02}"));
            std::fs::create_dir_all(&shoot_dir).unwrap();
            let mut jpg = Vec::new();
            Encoder::new(&mut jpg, 85)
                .encode(&[100u8; 8 * 8 * 3], 8, 8, ColorType::Rgb)
                .unwrap();
            std::fs::write(shoot_dir.join("A.JPG"), &jpg).unwrap();
            std::fs::write(shoot_dir.join("B.JPG"), &jpg).unwrap();
        }

        let cfg = Config {
            library_roots: vec![crate::config::LibraryRoot {
                name: "Lib".to_string(),
                path: root.clone(),
            }],
            ..Default::default()
        };

        let mut app = IvApp::new_headless(None, cfg, None, dir.path().join("cache.json"));
        assert!(app.sidebar_open());
        assert!(app.sidebar_focused());
        assert_eq!(app.online_shoot_paths().len(), 25);
        // last_sidebar_visible_rows defaults to 20 -> half-page is 10
        let first_path = app.sidebar_selected_path().unwrap().to_path_buf();
        assert_eq!(first_path, app.online_shoot_paths()[0]);

        let ctrl_key = |k: &str| KeyEvent {
            key: k.to_string(),
            ctrl: true,
            shift: false,
            alt: false,
        };
        let plain_key = |k: &str| KeyEvent {
            key: k.to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        };

        // Ctrl+d pages down by half a screen (10 rows) in the folder list
        app.handle_key_event(ctrl_key("d"));
        assert_eq!(
            app.sidebar_selected_path(),
            Some(app.online_shoot_paths()[10].as_path())
        );
        app.handle_key_event(ctrl_key("d"));
        assert_eq!(
            app.sidebar_selected_path(),
            Some(app.online_shoot_paths()[20].as_path())
        );

        // Ctrl+u pages back up
        app.handle_key_event(ctrl_key("u"));
        assert_eq!(
            app.sidebar_selected_path(),
            Some(app.online_shoot_paths()[10].as_path())
        );

        // Enter opens the selected shoot, hides the sidebar, and focuses the image viewport
        app.handle_key_event(plain_key("Enter"));
        assert!(!app.sidebar_open());
        assert!(!app.sidebar_focused());
        assert_eq!(app.shoot().unwrap().root, app.online_shoot_paths()[10]);
        assert_eq!(app.active_photo().unwrap().stem, "A");

        // Next motion ('j' / 'l') immediately navigates images instead of moving the sidebar
        app.handle_key_event(plain_key("j"));
        assert_eq!(app.active_photo().unwrap().stem, "B");
        assert_eq!(
            app.sidebar_selected_path(),
            Some(app.online_shoot_paths()[10].as_path())
        );

        // Ctrl+w reopens and focuses the hidden sidebar, and again switches back to the image viewport
        app.handle_key_event(ctrl_key("w"));
        assert!(app.sidebar_open());
        assert!(app.sidebar_focused());
        app.handle_key_event(ctrl_key("w"));
        assert!(app.sidebar_open());
        assert!(!app.sidebar_focused());

        // Mouse-click shoot open (open_target while sidebar_open) keeps sidebar open
        let target_11 = app.online_shoot_paths()[11].clone();
        assert!(app.open_target(&target_11));
        assert!(app.sidebar_open());
        assert!(!app.sidebar_focused());
    }

    #[test]
    fn interactive_commands_and_remapped_normal_and_edit_keymaps_drive_app() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let mut jpg = Vec::new();
        Encoder::new(&mut jpg, 85)
            .encode(&[100u8; 8 * 8 * 3], 8, 8, ColorType::Rgb)
            .unwrap();
        for i in 0..4usize {
            std::fs::write(shoot_dir.join(format!("IMG_{i}.JPG")), &jpg).unwrap();
        }

        let mut cfg = Config::default();
        cfg.ux.auto_advance_on_mark = false;
        cfg.ux
            .keymap
            .insert("<C-n>".to_string(), ":next 2".to_string());
        cfg.ux
            .crop_keymap
            .insert("s".to_string(), "aspect 1:1".to_string());

        let mut app =
            IvApp::new_headless(Some(shoot_dir), cfg, None, dir.path().join("cache.json"));

        let run_cmd = |app: &mut IvApp, cmd: &str| {
            app.handle_key_event(KeyEvent {
                key: ":".to_string(),
                ctrl: false,
                shift: false,
                alt: false,
            });
            for ch in cmd.chars() {
                app.handle_key_event(KeyEvent {
                    key: ch.to_string(),
                    ctrl: false,
                    shift: false,
                    alt: false,
                });
            }
            app.handle_key_event(KeyEvent {
                key: "Enter".to_string(),
                ctrl: false,
                shift: false,
                alt: false,
            });
        };

        // Remapped <C-n> advances 2 photos (IMG_0 -> IMG_2)
        app.handle_key_event(KeyEvent {
            key: "n".to_string(),
            ctrl: true,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().stem, "IMG_2");

        // Interactive commands: :keep, :sidebar show, :sidebar hide, :exposure +0.2
        run_cmd(&mut app, "keep");
        assert_eq!(app.active_photo().unwrap().mark, Mark::Keep);

        run_cmd(&mut app, "sidebar show");
        assert!(app.sidebar_open());
        assert!(app.sidebar_focused());

        run_cmd(&mut app, "sidebar hide");
        assert!(!app.sidebar_open());
        assert!(!app.sidebar_focused());

        run_cmd(&mut app, "exposure +0.2");
        assert!((app.active_photo().unwrap().edit.exposure_ev - 0.2).abs() < 1e-4);

        // [ux.crop_keymap] override 's' sets 1:1 aspect in Crop mode
        app.handle_key_event(KeyEvent {
            key: "c".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.mode(), Mode::Crop);
        app.handle_key_event(KeyEvent {
            key: "s".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(
            app.active_photo().unwrap().edit.aspect,
            AspectPreset::Ratio1x1
        );
    }

    #[test]
    fn histogram_levels_auto_levels_and_hold_backslash_peek_work_end_to_end() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();

        let mut rgb = Vec::with_capacity(32 * 32 * 3);
        for y in 0..32 {
            for x in 0..32 {
                let v = 40 + (((x + y) * 170) / 62) as u8;
                rgb.extend_from_slice(&[v, v, v]);
            }
        }
        let mut jpg = Vec::new();
        Encoder::new(&mut jpg, 95)
            .encode(&rgb, 32, 32, ColorType::Rgb)
            .unwrap();
        std::fs::write(shoot_dir.join("IMG_0.JPG"), &jpg).unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );

        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while app
            .active_photo()
            .and_then(photo_display_path)
            .and_then(|p| app.decode_cache.get_full(&p))
            .is_none()
        {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for JPEG decode"
            );
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
            out.textures_delta.clear();
            std::thread::sleep(Duration::from_millis(10));
        }

        // 'H' toggles floating histogram overlay in Normal mode
        assert!(!app.histogram_open());
        app.handle_key_event(KeyEvent {
            key: "H".to_string(),
            ctrl: false,
            shift: true,
            alt: false,
        });
        assert!(app.histogram_open());
        let mut out_hist = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 900.0),
                )),
                ..Default::default()
            },
            |ui| app.show_ui(ui),
        );
        out_hist.textures_delta.clear();

        // Directly in Normal mode (modeless!): test b/B, w/W, ,h (mode switch), A (Auto Levels), and bare 0 does not reset
        assert_eq!(app.mode(), Mode::Normal);

        app.handle_key_event(KeyEvent {
            key: "b".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().edit.black_level_u8(), 2);
        app.handle_key_event(KeyEvent {
            key: "B".to_string(),
            ctrl: false,
            shift: true,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().edit.black_level_u8(), 0);

        app.handle_key_event(KeyEvent {
            key: "w".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().edit.white_level_u8(), 253);
        app.handle_key_event(KeyEvent {
            key: "W".to_string(),
            ctrl: false,
            shift: true,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().edit.white_level_u8(), 255);

        assert_eq!(app.histogram_mode(), HistogramMode::RgbLuma);
        app.handle_key_event(KeyEvent {
            key: ",".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        app.handle_key_event(KeyEvent {
            key: "h".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.histogram_mode(), HistogramMode::LumaOnly);

        app.handle_key_event(KeyEvent {
            key: "A".to_string(),
            ctrl: false,
            shift: true,
            alt: false,
        });
        let after_auto = app.active_photo().unwrap().edit;
        assert!(
            after_auto.black_level_u8() >= 30 && after_auto.white_level_u8() <= 220,
            "expected auto levels to snap inward, got ({}, {})",
            after_auto.black_level_u8(),
            after_auto.white_level_u8()
        );

        // Bare '0' does not wipe edits (only :reset clears everything)
        app.handle_key_event(KeyEvent {
            key: "0".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.active_photo().unwrap().edit, after_auto);

        // Hold '\' peeks original without modifying stored edit
        let saved_edit = app.active_photo().unwrap().edit;
        let mut out_peek = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1280.0, 900.0),
                )),
                events: vec![egui::Event::Key {
                    key: Key::Backslash,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| app.show_ui(ui),
        );
        out_peek.textures_delta.clear();
        assert_eq!(app.active_photo().unwrap().edit, saved_edit);

        // ':reset' clears edits
        app.handle_key_event(KeyEvent {
            key: ":".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        for ch in "reset".chars() {
            app.handle_key_event(KeyEvent {
                key: ch.to_string(),
                ctrl: false,
                shift: false,
                alt: false,
            });
        }
        app.handle_key_event(KeyEvent {
            key: "Enter".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert!(app.active_photo().unwrap().edit.is_identity());
    }

    #[test]
    fn exposure_clamps_to_six_ev_and_clean_execute_toast_auto_closes_after_ttl() {
        use crate::shoot::execute::ExecuteConflict;
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let mut jpg = Vec::new();
        Encoder::new(&mut jpg, 85)
            .encode(&[120u8; 8 * 8 * 3], 8, 8, ColorType::Rgb)
            .unwrap();
        std::fs::write(shoot_dir.join("IMG_0.JPG"), &jpg).unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );

        // Exposure reaches +6.0 EV and -6.0 EV without over/under-flowing
        app.apply_action(Action::AdjustExposure(6.0));
        assert!((app.active_photo().unwrap().edit.exposure_ev - 6.0).abs() < 1e-4);
        app.apply_action(Action::AdjustExposure(1.0));
        assert!((app.active_photo().unwrap().edit.exposure_ev - 6.0).abs() < 1e-4);
        app.apply_action(Action::AdjustExposure(-12.0));
        assert!((app.active_photo().unwrap().edit.exposure_ev + 6.0).abs() < 1e-4);
        app.apply_action(Action::AdjustExposure(-1.0));
        assert!((app.active_photo().unwrap().edit.exposure_ev + 6.0).abs() < 1e-4);

        // Clean execute summary stays visible within TTL and auto-closes after 3s
        let clean_summary = ExecuteSummary {
            moved: 1,
            exported: 1,
            skipped: 0,
            removed_exports: 0,
            conflicts: Vec::new(),
            errors: Vec::new(),
        };
        app.last_execute_summary = Some(clean_summary.clone());
        app.last_execute_finished_at = Some(Instant::now());
        app.poll_background();
        assert!(app.last_execute_summary().is_some());

        app.last_execute_finished_at =
            Some(Instant::now() - EXECUTE_TOAST_TTL - Duration::from_millis(50));
        assert!(app.poll_background());
        assert!(app.last_execute_summary().is_none());
        assert!(app.last_execute_finished_at.is_none());

        // Execute summary with conflicts/errors keeps finished_at unset so it does not auto-close
        let warn_summary = ExecuteSummary {
            conflicts: vec![ExecuteConflict {
                stem: "IMG_0".to_string(),
                reason: "already exists".to_string(),
            }],
            ..clean_summary
        };
        app.last_execute_summary = Some(warn_summary);
        app.last_execute_finished_at = None;
        app.poll_background();
        assert!(app.last_execute_summary().is_some());
    }

    // CR-0001 INV-7, TR-1, TR-2, TR-3, TR-4, TR-5, EDGE-5..EDGE-10
    #[test]
    fn crop_mode_transitions_respect_sidebar_custom_keymaps_and_command_buffer() {
        use jpeg_encoder::{ColorType, Encoder};
        use std::collections::BTreeMap;
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let mut jpg = Vec::new();
        Encoder::new(&mut jpg, 85)
            .encode(&[120u8; 8 * 8 * 3], 8, 8, ColorType::Rgb)
            .unwrap();
        std::fs::write(shoot_dir.join("IMG_1.JPG"), &jpg).unwrap();
        std::fs::write(shoot_dir.join("RAW_ONLY.RAF"), b"DUMMY_RAW").unwrap();

        let mut keymap = BTreeMap::new();
        keymap.insert("c".to_string(), "nop".to_string());
        let mut crop_keymap = BTreeMap::new();
        crop_keymap.insert("Escape".to_string(), "nop".to_string());
        let cfg = Config {
            ux: crate::config::UxConfig {
                keymap,
                crop_keymap,
                ..Default::default()
            },
            ..Default::default()
        };

        let mut app = IvApp::new_headless(
            Some(shoot_dir.clone()),
            cfg.clone(),
            None,
            dir.path().join("cache.json"),
        );

        // EDGE-5 / TR-2: sidebar_focused_active blocks Normal-mode 'c'
        let mut app_default = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache2.json"),
        );
        app_default.sidebar_open = true;
        app_default.sidebar_focused = true;
        app_default.handle_key_event(KeyEvent {
            key: "c".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app_default.key_router.mode(), Mode::Normal);

        // EDGE-6 / TR-3: :crop while sidebar focused clears sidebar_focused and enters Crop
        for ch in [":", "c", "r", "o", "p", "Enter"] {
            app_default.handle_key_event(KeyEvent {
                key: ch.to_string(),
                ctrl: false,
                shift: false,
                alt: false,
            });
        }
        assert_eq!(app_default.key_router.mode(), Mode::Crop);
        assert!(!app_default.sidebar_focused());

        // EDGE-7 / EDGE-9 / TR-5: direct ToggleCrop / exit_crop_mode work when 'c' and 'Escape' are nop
        app.sidebar_open = true;
        app.sidebar_focused = true;
        // Simulate StatusBarAction::ToggleCrop path
        app.sidebar_focused = false;
        app.apply_action(Action::EnterCrop);
        assert_eq!(app.key_router.mode(), Mode::Crop);
        assert!(!app.sidebar_focused());
        app.exit_crop_mode();
        assert_eq!(app.key_router.mode(), Mode::Normal);

        // EDGE-8 / TR-4: RAW-only photo from Mode::Command settles cleanly in Mode::Normal
        app.apply_action(Action::MoveNext(1));
        assert!(app.active_photo().unwrap().jpeg_path.is_none());
        app.handle_key_event(KeyEvent {
            key: ":".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.key_router.mode(), Mode::Command);
        app.apply_action(Action::EnterCrop);
        assert_eq!(app.key_router.mode(), Mode::Normal);

        // EDGE-10 / TR-5: exit_crop_mode preserves active Mode::Command buffer & Normal pending chord
        app.handle_key_event(KeyEvent {
            key: ":".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        app.handle_key_event(KeyEvent {
            key: "o".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.key_router.mode(), Mode::Command);
        assert_eq!(app.key_router.command_buffer(), "o");
        app.exit_crop_mode();
        assert_eq!(app.key_router.mode(), Mode::Command);
        assert_eq!(app.key_router.command_buffer(), "o");

        app.key_router.exit_to_normal();
        app.handle_key_event(KeyEvent {
            key: " ".to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        });
        assert_eq!(app.key_router.pending_sequence(), "<leader>");
        app.exit_crop_mode();
        assert_eq!(app.key_router.pending_sequence(), "<leader>");
    }

    // CR-0001 INV-6, EDGE-15
    #[test]
    fn grid_view_survives_external_deletion_rescan_and_smaller_shoot_switch() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let root = dir.path().join("lib");
        let shoot_a = root.join("2026/shoot-a");
        let shoot_b = root.join("2026/shoot-b");
        std::fs::create_dir_all(&shoot_a).unwrap();
        std::fs::create_dir_all(&shoot_b).unwrap();

        let mut jpg = Vec::new();
        Encoder::new(&mut jpg, 85)
            .encode(&[140u8; 8 * 8 * 3], 8, 8, ColorType::Rgb)
            .unwrap();
        for i in 1..=5 {
            std::fs::write(shoot_a.join(format!("A{i}.JPG")), &jpg).unwrap();
        }
        std::fs::write(shoot_b.join("B1.JPG"), &jpg).unwrap();

        let cfg = Config {
            library_roots: vec![crate::config::LibraryRoot {
                name: "Lib".to_string(),
                path: root,
            }],
            ..Default::default()
        };
        let mut app = IvApp::new_headless(
            Some(shoot_a.clone()),
            cfg,
            None,
            dir.path().join("cache.json"),
        );
        app.apply_action(Action::ToggleGrid);
        assert!(app.grid_view());

        let ctx = egui::Context::default();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
        out.textures_delta.clear();

        // Delete 4 of 5 files externally while in grid view and trigger reload_current (sidebar Rescan).
        for i in 2..=5 {
            std::fs::remove_file(shoot_a.join(format!("A{i}.JPG"))).unwrap();
        }
        app.reload_current();
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
        out.textures_delta.clear();
        assert_eq!(app.shoot.as_ref().unwrap().photos.len(), 1);

        // Also test show_grid_view directly against stale out-of-bounds indices.
        let shoot_photos = &app.shoot.as_ref().unwrap().photos;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_grid_view(
                ui,
                &mut app.grid,
                &app.decode_cache,
                shoot_photos,
                &[0, 4, 99],
                Some(0),
                false,
            );
        });
        out.textures_delta.clear();

        // Switching to a smaller shoot while in grid_view resets cleanly without panic.
        assert!(app.open_target(&shoot_b));
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| app.show_ui(ui));
        out.textures_delta.clear();
    }

    // CR-0001 EDGE-16, INV-8, EDGE-17
    #[test]
    fn active_upright_dims_uses_cached_thumbnail_and_reload_redecodes_modified_file() {
        use jpeg_encoder::{ColorType, Encoder};
        use tempfile::TempDir;

        let dir = TempDir::new().unwrap();
        let shoot_dir = dir.path().join("shoot");
        std::fs::create_dir_all(&shoot_dir).unwrap();
        let img_path = shoot_dir.join("IMG.JPG");

        let mut red_jpg = Vec::new();
        let red = [240u8, 10, 10].repeat(12 * 18);
        Encoder::new(&mut red_jpg, 95)
            .encode(&red, 12, 18, ColorType::Rgb)
            .unwrap();
        std::fs::write(&img_path, &red_jpg).unwrap();

        let mut app = IvApp::new_headless(
            Some(shoot_dir),
            Config::default(),
            None,
            dir.path().join("cache.json"),
        );

        // EDGE-16: before full decode finishes, cached portrait thumbnail provides dims (12, 18).
        app.decode_cache.clear_all();
        app.decode_cache.request_thumbnail(img_path.clone(), 320);
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.decode_cache.get_thumbnail(&img_path).is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for thumb");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.decode_cache.get_full(&img_path).is_none());
        assert_eq!(app.active_upright_dims(), (12, 18));

        // Ensure full frame is decoded with red pixels first.
        app.request_decode_window();
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.decode_cache.get_full(&img_path).is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for full");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(app.decode_cache.get_full(&img_path).unwrap().rgba[0] > 180);

        // Overwrite file with blue pixels and :reload; new pixels must be decoded fresh.
        let mut blue_jpg = Vec::new();
        let blue = [10u8, 20, 245].repeat(12 * 18);
        Encoder::new(&mut blue_jpg, 95)
            .encode(&blue, 12, 18, ColorType::Rgb)
            .unwrap();
        std::fs::write(&img_path, &blue_jpg).unwrap();

        app.reload_current();
        let deadline = Instant::now() + Duration::from_secs(5);
        while app.decode_cache.get_full(&img_path).is_none()
            || app.decode_cache.get_thumbnail(&img_path).is_none()
        {
            if app.decode_cache.get_thumbnail(&img_path).is_none() {
                app.decode_cache.request_thumbnail(img_path.clone(), 320);
            }
            assert!(Instant::now() < deadline, "timed out after reload");
            std::thread::sleep(Duration::from_millis(5));
        }
        let reloaded_full = app.decode_cache.get_full(&img_path).unwrap();
        assert!(reloaded_full.rgba[2] > 180 && reloaded_full.rgba[0] < 60);

        // EDGE-17: reload_current with no shoot open does not desync DecodeCache current_generation.
        app.shoot = None;
        app.active_idx = None;
        let gen_before = app.decode_generation;
        app.reload_current();
        app.reload_current();
        assert_eq!(app.decode_generation, gen_before);
    }
}
