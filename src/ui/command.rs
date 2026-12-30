use std::path::PathBuf;

use crate::histogram::HistogramMode;
use crate::model::{AspectPreset, Mark};
use crate::shoot::offline_cache::CachePruneMode;

/// Active gallery filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Filter {
    #[default]
    All,
    Unhandled,
    Kept,
    Rejected,
    Trash,
}

impl Filter {
    /// Canonical lowercase name used in `:filter <kind>`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Filter::All => "all",
            Filter::Unhandled => "unhandled",
            Filter::Kept => "kept",
            Filter::Rejected => "rejected",
            Filter::Trash => "trash",
        }
    }
}

/// Target for `:gallery` switching between the active **Shoot** and its **Read-Only Galleries**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GalleryTarget {
    Shoot,
    Next,
    Prev,
    Named(String),
}

/// Action on an independent edit **Variant** of the active photo inside a **Shoot**.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariantAction {
    Duplicate,
    NewFromOriginal,
    Delete,
}

/// High-level semantic action shared by keybindings, `:` commands, and UI buttons.
#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    MoveNext(usize),
    MovePrev(usize),
    MoveUp(usize),
    MoveDown(usize),
    JumpFirst,
    JumpLast,
    PageDown,
    PageUp,
    SwitchFocus,
    ToggleSidebarFocus,
    Confirm,
    OpenSelectedShoot { hide_sidebar: bool },
    SetMark(Mark),
    ToggleZoom,
    ToggleGrid,
    ToggleHistogram,
    ToggleHistogramMode,
    SetHistogramMode(HistogramMode),
    ToggleSidebar,
    ShowSidebar,
    HideSidebar,
    EnterCrop,
    ResetCrop,
    ExitToNormal,
    EnterCommand,
    ToggleHelp,
    SetFilter(Filter),
    CycleFilter,
    SwitchGallery(GalleryTarget),
    Variant(VariantAction),
    RotateCw,
    RotateCcw,
    AdjustExposure(f32),
    AdjustStraighten(f32),
    AdjustBlackPoint(i16),
    SetBlackPoint(u8),
    AdjustWhitePoint(i16),
    SetWhitePoint(u8),
    AutoLevels,
    ResetLevels,
    SetAspect(AspectPreset),
    CycleAspect,
    FlipAspect,
    ResetEdits,
    Undo(usize),
    Redo(usize),
    Execute,
    Reload,
    OpenPath(PathBuf),
    OpenIngest(Option<PathBuf>),
    JumpShoot(Option<String>),
    CacheDrive(Option<String>),
    CachePrune(CachePruneMode),
    ToggleSelect,
    ToggleSelectRange,
    SelectAll,
    ClearSelection,
    SetIngestNamedShoot(Option<String>),
    Quit,
    Noop,
    StatusMessage(String),
}

impl Action {
    /// Canonical `:` command string representing this action (used in cheatsheet and serialization).
    pub fn canonical_command(&self) -> String {
        match self {
            Action::MoveNext(1) => ":next".to_string(),
            Action::MoveNext(n) => format!(":next {n}"),
            Action::MovePrev(1) => ":prev".to_string(),
            Action::MovePrev(n) => format!(":prev {n}"),
            Action::MoveUp(1) => ":up".to_string(),
            Action::MoveUp(n) => format!(":up {n}"),
            Action::MoveDown(1) => ":down".to_string(),
            Action::MoveDown(n) => format!(":down {n}"),
            Action::JumpFirst => ":first".to_string(),
            Action::JumpLast => ":last".to_string(),
            Action::PageDown => ":page-down".to_string(),
            Action::PageUp => ":page-up".to_string(),
            Action::SwitchFocus => ":focus".to_string(),
            Action::ToggleSidebarFocus => ":focus-toggle".to_string(),
            Action::Confirm => ":confirm".to_string(),
            Action::OpenSelectedShoot { hide_sidebar: true } => ":open-selected".to_string(),
            Action::OpenSelectedShoot {
                hide_sidebar: false,
            } => ":open-selected keep-sidebar".to_string(),
            Action::SetMark(Mark::Keep) => ":keep".to_string(),
            Action::SetMark(Mark::Reject) => ":reject".to_string(),
            Action::SetMark(Mark::Trash) => ":trash".to_string(),
            Action::SetMark(Mark::Unmarked) => ":unmark".to_string(),
            Action::ToggleZoom => ":zoom".to_string(),
            Action::ToggleGrid => ":grid".to_string(),
            Action::ToggleHistogram => ":histogram".to_string(),
            Action::ToggleHistogramMode => ":histogram mode".to_string(),
            Action::SetHistogramMode(HistogramMode::RgbLuma) => ":histogram rgb".to_string(),
            Action::SetHistogramMode(HistogramMode::LumaOnly) => ":histogram luma".to_string(),
            Action::ToggleSidebar => ":sidebar".to_string(),
            Action::ShowSidebar => ":sidebar show".to_string(),
            Action::HideSidebar => ":sidebar hide".to_string(),
            Action::EnterCrop => ":crop".to_string(),
            Action::ResetCrop => ":crop reset".to_string(),
            Action::ExitToNormal => ":normal".to_string(),
            Action::EnterCommand => ":command".to_string(),
            Action::ToggleHelp => ":help".to_string(),
            Action::SetFilter(f) => format!(":filter {}", f.as_str()),
            Action::CycleFilter => ":filter cycle".to_string(),
            Action::SwitchGallery(GalleryTarget::Shoot) => ":gallery shoot".to_string(),
            Action::SwitchGallery(GalleryTarget::Next) => ":gallery next".to_string(),
            Action::SwitchGallery(GalleryTarget::Prev) => ":gallery prev".to_string(),
            Action::SwitchGallery(GalleryTarget::Named(name)) => format!(":gallery {name}"),
            Action::Variant(VariantAction::Duplicate) => ":variant duplicate".to_string(),
            Action::Variant(VariantAction::NewFromOriginal) => ":variant original".to_string(),
            Action::Variant(VariantAction::Delete) => ":variant delete".to_string(),
            Action::RotateCw => ":rotate cw".to_string(),
            Action::RotateCcw => ":rotate ccw".to_string(),
            Action::AdjustExposure(ev) => format!(":exposure {ev:+.1}"),
            Action::AdjustStraighten(deg) => format!(":straighten {deg:+.1}"),
            Action::AdjustBlackPoint(d) => format!(":black {d:+}"),
            Action::SetBlackPoint(v) => format!(":black {v}"),
            Action::AdjustWhitePoint(d) => format!(":white {d:+}"),
            Action::SetWhitePoint(v) => format!(":white {v}"),
            Action::AutoLevels => ":levels auto".to_string(),
            Action::ResetLevels => ":levels reset".to_string(),
            Action::SetAspect(preset) => format!(":aspect {}", aspect_arg(*preset)),
            Action::CycleAspect => ":aspect next".to_string(),
            Action::FlipAspect => ":aspect flip".to_string(),
            Action::ResetEdits => ":reset".to_string(),
            Action::Undo(1) => ":undo".to_string(),
            Action::Undo(n) => format!(":undo {n}"),
            Action::Redo(1) => ":redo".to_string(),
            Action::Redo(n) => format!(":redo {n}"),
            Action::Execute => ":execute".to_string(),
            Action::Reload => ":reload".to_string(),
            Action::OpenPath(p) => format!(":open {}", p.display()),
            Action::OpenIngest(Some(p)) => format!(":ingest {}", p.display()),
            Action::OpenIngest(None) => ":ingest".to_string(),
            Action::JumpShoot(Some(q)) => format!(":jump {q}"),
            Action::JumpShoot(None) => ":jump".to_string(),
            Action::CacheDrive(Some(d)) => format!(":cache-drive {d}"),
            Action::CacheDrive(None) => ":cache-drive".to_string(),
            Action::CachePrune(CachePruneMode::Stale) => ":cache-prune".to_string(),
            Action::CachePrune(CachePruneMode::All) => ":cache-prune all".to_string(),
            Action::ToggleSelect => ":select".to_string(),
            Action::ToggleSelectRange => ":select range".to_string(),
            Action::SelectAll => ":select all".to_string(),
            Action::ClearSelection => ":select clear".to_string(),
            Action::SetIngestNamedShoot(Some(slug)) => format!(":named-shoot {slug}"),
            Action::SetIngestNamedShoot(None) => ":named-shoot clear".to_string(),
            Action::Quit => ":quit".to_string(),
            Action::Noop => ":nop".to_string(),
            Action::StatusMessage(_) => ":status".to_string(),
        }
    }

    /// Concise human-readable description for cheatsheets and command listings.
    pub fn description(&self) -> &'static str {
        match self {
            Action::MoveNext(_) => "Next photo / pan right / expand node or open shoot",
            Action::MovePrev(_) => "Previous photo / pan left / collapse or parent node",
            Action::MoveUp(_) => "Prev photo / grid up / sidebar up / pan up",
            Action::MoveDown(_) => "Next photo / grid down / sidebar down / pan down",
            Action::JumpFirst => "Jump to first photo or shoot",
            Action::JumpLast => "Jump to last photo or shoot",
            Action::PageDown => "Page forward / down in folder list",
            Action::PageUp => "Page backward / up in folder list",
            Action::SwitchFocus => "Switch focus between folder list and viewport",
            Action::ToggleSidebarFocus => "Toggle focus when folder sidebar is open",
            Action::Confirm => "Open selected shoot (& hide sidebar) or exit grid",
            Action::OpenSelectedShoot { hide_sidebar: true } => {
                "Open selected shoot & hide sidebar"
            }
            Action::OpenSelectedShoot {
                hide_sidebar: false,
            } => "Open selected shoot (keep sidebar open)",
            Action::SetMark(Mark::Keep) => "Mark Keep",
            Action::SetMark(Mark::Reject) => "Mark Reject",
            Action::SetMark(Mark::Trash) => "Mark Trash",
            Action::SetMark(Mark::Unmarked) => "Clear mark (Unmarked)",
            Action::ToggleZoom => "Toggle 100% zoom",
            Action::ToggleGrid => "Toggle grid view",
            Action::ToggleHistogram => "Toggle histogram overlay",
            Action::ToggleHistogramMode => "Switch histogram mode (RGB+Luma / Luma)",
            Action::SetHistogramMode(HistogramMode::RgbLuma) => "Set histogram to RGB + Luminance",
            Action::SetHistogramMode(HistogramMode::LumaOnly) => "Set histogram to Luminance only",
            Action::ToggleSidebar => "Toggle folder sidebar",
            Action::ShowSidebar => "Show & focus folder sidebar",
            Action::HideSidebar => "Hide folder sidebar",
            Action::EnterCrop => "Enter Crop & Straighten mode (JPEG only)",
            Action::ResetCrop => "Reset crop, aspect, and straighten",
            Action::ExitToNormal => "Exit zoom, sidebar focus, or current mode",
            Action::EnterCommand => "Enter Command mode",
            Action::ToggleHelp => "Toggle help overlay",
            Action::SetFilter(Filter::All) => "Show all photos",
            Action::SetFilter(Filter::Unhandled) => "Show unhandled photos",
            Action::SetFilter(Filter::Kept) => "Show kept photos",
            Action::SetFilter(Filter::Rejected) => "Show rejected photos",
            Action::SetFilter(Filter::Trash) => "Show trashed photos",
            Action::CycleFilter => "Cycle gallery filter",
            Action::SwitchGallery(_) => "Switch between Shoot and Read-Only Galleries",
            Action::Variant(VariantAction::Duplicate) => "Duplicate active edit as a new Variant",
            Action::Variant(VariantAction::NewFromOriginal) => {
                "Create a new unedited Variant from the original"
            }
            Action::Variant(VariantAction::Delete) => "Delete the active Variant (keeps Primary)",
            Action::RotateCw => "Rotate 90° clockwise",
            Action::RotateCcw => "Rotate 90° counter-clockwise",
            Action::AdjustExposure(ev) if *ev >= 0.0 => "Increase exposure",
            Action::AdjustExposure(_) => "Decrease exposure",
            Action::AdjustStraighten(deg) if *deg >= 0.0 => "Straighten clockwise",
            Action::AdjustStraighten(_) => "Straighten counter-clockwise",
            Action::AdjustBlackPoint(d) if *d >= 0 => "Raise black point",
            Action::AdjustBlackPoint(_) => "Lower black point",
            Action::SetBlackPoint(_) => "Set black point (0..255)",
            Action::AdjustWhitePoint(d) if *d < 0 => "Lower white point (brighten)",
            Action::AdjustWhitePoint(_) => "Raise white point",
            Action::SetWhitePoint(_) => "Set white point (0..255)",
            Action::AutoLevels => "Auto-set black & white levels",
            Action::ResetLevels => "Reset black & white levels",
            Action::SetAspect(_) => "Set crop aspect ratio preset",
            Action::CycleAspect => "Cycle crop aspect ratio preset",
            Action::FlipAspect => "Flip crop aspect orientation",
            Action::ResetEdits => "Reset all edits",
            Action::Undo(_) => "Undo last staged change",
            Action::Redo(_) => "Redo last undone change",
            Action::Execute => "Execute file moves & exports",
            Action::Reload => "Reload current shoot & config",
            Action::OpenPath(_) => "Open shoot or image path",
            Action::OpenIngest(_) => "Open Ingest view for a mounted card or folder",
            Action::JumpShoot(_) => "Quick fuzzy filter & jump to any Shoot",
            Action::CacheDrive(_) => "Index offline previews for a connected Library Root",
            Action::CachePrune(CachePruneMode::Stale) => {
                "Prune stale/corrupt Offline Cache entries (preserves offline roots)"
            }
            Action::CachePrune(CachePruneMode::All) => "Clear entire Offline Cache",
            Action::ToggleSelect => "Toggle current photo in Ingest batch selection",
            Action::ToggleSelectRange => "Start or finish range selection in Ingest",
            Action::SelectAll => "Select all visible photos in Ingest",
            Action::ClearSelection => "Clear Ingest batch selection",
            Action::SetIngestNamedShoot(_) => "Set or clear Named Shoot slug for Ingest",
            Action::Quit => "Quit iv",
            Action::Noop => "No operation (unbind key)",
            Action::StatusMessage(_) => "Display status message",
        }
    }
}

/// Metadata entry describing an interactive `:` / mappable command in `iv`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub usage: &'static str,
    pub description: &'static str,
}

/// Canonical registry of all user-facing commands in `iv`.
pub const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "next",
        aliases: &["move-next", "move_next"],
        usage: ":next [N]",
        description: "Move forward N photos (or pan right / open shoot)",
    },
    CommandSpec {
        name: "prev",
        aliases: &["previous", "move-prev", "move_prev"],
        usage: ":prev [N]",
        description: "Move backward N photos (or pan left)",
    },
    CommandSpec {
        name: "up",
        aliases: &["move-up", "move_up"],
        usage: ":up [N]",
        description: "Move up in sidebar/grid or previous photo",
    },
    CommandSpec {
        name: "down",
        aliases: &["move-down", "move_down"],
        usage: ":down [N]",
        description: "Move down in sidebar/grid or next photo",
    },
    CommandSpec {
        name: "first",
        aliases: &["jump-first", "jump_first"],
        usage: ":first",
        description: "Jump to first photo or shoot",
    },
    CommandSpec {
        name: "last",
        aliases: &["jump-last", "jump_last"],
        usage: ":last",
        description: "Jump to last photo or shoot",
    },
    CommandSpec {
        name: "page-down",
        aliases: &["page_down", "pgdn"],
        usage: ":page-down",
        description: "Page forward or down in folder list",
    },
    CommandSpec {
        name: "page-up",
        aliases: &["page_up", "pgup"],
        usage: ":page-up",
        description: "Page backward or up in folder list",
    },
    CommandSpec {
        name: "keep",
        aliases: &["mark-keep"],
        usage: ":keep",
        description: "Mark current photo as Keep",
    },
    CommandSpec {
        name: "reject",
        aliases: &["mark-reject"],
        usage: ":reject",
        description: "Mark current photo as Reject",
    },
    CommandSpec {
        name: "trash",
        aliases: &["mark-trash"],
        usage: ":trash",
        description: "Mark current photo as Trash",
    },
    CommandSpec {
        name: "unmark",
        aliases: &["unmarked", "clear-mark"],
        usage: ":unmark",
        description: "Clear culling mark on current photo",
    },
    CommandSpec {
        name: "filter",
        aliases: &[],
        usage: ":filter <all|unhandled|kept|rejected|trash|cycle>",
        description: "Set or cycle gallery filter",
    },
    CommandSpec {
        name: "zoom",
        aliases: &["toggle-zoom", "toggle_zoom"],
        usage: ":zoom",
        description: "Toggle 100% zoom",
    },
    CommandSpec {
        name: "grid",
        aliases: &["toggle-grid", "toggle_grid"],
        usage: ":grid",
        description: "Toggle grid view",
    },
    CommandSpec {
        name: "histogram",
        aliases: &["hist"],
        usage: ":histogram [toggle|mode|rgb|luma]",
        description: "Toggle histogram overlay or switch RGB+Luma / Luma mode",
    },
    CommandSpec {
        name: "crop",
        aliases: &[
            "edit",
            "enter-crop",
            "enter_crop",
            "enter-edit",
            "enter_edit",
        ],
        usage: ":crop [reset]",
        description: "Enter Crop & Straighten mode or reset crop",
    },
    CommandSpec {
        name: "normal",
        aliases: &["exit-mode", "escape"],
        usage: ":normal",
        description: "Return to Normal mode / unfocus",
    },
    CommandSpec {
        name: "command",
        aliases: &["enter-command", "enter_command"],
        usage: ":command",
        description: "Enter Command mode",
    },
    CommandSpec {
        name: "help",
        aliases: &["toggle-help", "toggle_help"],
        usage: ":help",
        description: "Toggle keyboard & command cheatsheet",
    },
    CommandSpec {
        name: "sidebar",
        aliases: &["toggle-sidebar", "toggle_sidebar"],
        usage: ":sidebar [toggle|show|hide]",
        description: "Toggle, show, or hide the folder sidebar",
    },
    CommandSpec {
        name: "focus",
        aliases: &["switch-focus", "switch_focus"],
        usage: ":focus",
        description: "Switch focus between folder sidebar and viewport (opens sidebar if hidden)",
    },
    CommandSpec {
        name: "focus-toggle",
        aliases: &["toggle-sidebar-focus", "toggle_sidebar_focus"],
        usage: ":focus-toggle",
        description: "Toggle focus when folder sidebar is already open",
    },
    CommandSpec {
        name: "confirm",
        aliases: &[],
        usage: ":confirm",
        description: "Open focused shoot (& hide sidebar) or exit grid view",
    },
    CommandSpec {
        name: "open-selected",
        aliases: &["open_selected"],
        usage: ":open-selected [keep-sidebar]",
        description: "Open the shoot currently highlighted in the sidebar",
    },
    CommandSpec {
        name: "rotate",
        aliases: &[],
        usage: ":rotate <cw|ccw>",
        description: "Rotate active JPEG 90° clockwise or counter-clockwise",
    },
    CommandSpec {
        name: "exposure",
        aliases: &[],
        usage: ":exposure <±EV>",
        description: "Adjust exposure compensation in EV stops",
    },
    CommandSpec {
        name: "straighten",
        aliases: &[],
        usage: ":straighten <±deg>",
        description: "Adjust horizon straighten angle in degrees",
    },
    CommandSpec {
        name: "black",
        aliases: &["black-point", "black_point"],
        usage: ":black <0..255|±delta>",
        description: "Set or nudge sRGB input black point",
    },
    CommandSpec {
        name: "white",
        aliases: &["white-point", "white_point"],
        usage: ":white <0..255|±delta>",
        description: "Set or nudge sRGB input white point",
    },
    CommandSpec {
        name: "levels",
        aliases: &[],
        usage: ":levels <auto|reset>",
        description: "Auto-set or reset black & white points",
    },
    CommandSpec {
        name: "aspect",
        aliases: &[],
        usage: ":aspect <next|free|original|4:5|1:1|4:3|3:2|16:9|flip>",
        description: "Set, cycle, or flip crop aspect ratio preset",
    },
    CommandSpec {
        name: "reset",
        aliases: &["reset-edits", "reset_edits"],
        usage: ":reset",
        description: "Reset all edits on the active photo",
    },
    CommandSpec {
        name: "undo",
        aliases: &[],
        usage: ":undo [N]",
        description: "Undo the last N staged changes",
    },
    CommandSpec {
        name: "redo",
        aliases: &[],
        usage: ":redo [N]",
        description: "Redo the last N undone changes",
    },
    CommandSpec {
        name: "execute",
        aliases: &["w", "exec"],
        usage: ":execute",
        description: "Execute file moves and exports",
    },
    CommandSpec {
        name: "reload",
        aliases: &[],
        usage: ":reload",
        description: "Reload current shoot and config.toml",
    },
    CommandSpec {
        name: "jump",
        aliases: &["find", "filter-shoots"],
        usage: ":jump [query]",
        description: "Fuzzy filter and jump to any Shoot across Library Roots",
    },
    CommandSpec {
        name: "cache-drive",
        aliases: &["cache_drive"],
        usage: ":cache-drive [drive]",
        description: "Background-index offline previews for a connected Library Root",
    },
    CommandSpec {
        name: "cache-prune",
        aliases: &["cache_prune"],
        usage: ":cache-prune [stale|all]",
        description: "Prune stale Offline Cache entries or clear the entire cache",
    },
    CommandSpec {
        name: "open",
        aliases: &[],
        usage: ":open <path>",
        description: "Open a shoot directory or image file",
    },
    CommandSpec {
        name: "ingest",
        aliases: &[],
        usage: ":ingest [path]",
        description: "Open Ingest view for a mounted camera card or folder",
    },
    CommandSpec {
        name: "gallery",
        aliases: &["gal"],
        usage: ":gallery [shoot|next|prev|<name>]",
        description: "Switch between Shoot and Read-Only Galleries",
    },
    CommandSpec {
        name: "variant",
        aliases: &["var"],
        usage: ":variant [duplicate|original|delete]",
        description: "Duplicate, create from original, or delete an edit Variant",
    },
    CommandSpec {
        name: "select",
        aliases: &[],
        usage: ":select [toggle|range|all|clear]",
        description: "Toggle, range-select, select all, or clear Ingest batch selection",
    },
    CommandSpec {
        name: "named-shoot",
        aliases: &["named_shoot"],
        usage: ":named-shoot <slug|clear>",
        description: "Set or clear Named Shoot slug for Ingest batch",
    },
    CommandSpec {
        name: "quit",
        aliases: &["q"],
        usage: ":quit",
        description: "Quit iv",
    },
    CommandSpec {
        name: "nop",
        aliases: &["noop", "unbind"],
        usage: ":nop",
        description: "No operation (useful for unbinding a default key)",
    },
];

fn aspect_arg(preset: AspectPreset) -> &'static str {
    match preset {
        AspectPreset::Free => "free",
        AspectPreset::Original => "original",
        AspectPreset::Ratio4x5 => "4:5",
        AspectPreset::Ratio1x1 => "1:1",
        AspectPreset::Ratio4x3 => "4:3",
        AspectPreset::Ratio3x2 => "3:2",
        AspectPreset::Ratio16x9 => "16:9",
    }
}

fn reject_extra_args(verb: &str, rest: &str) -> Result<(), String> {
    if rest.is_empty() {
        Ok(())
    } else {
        Err(format!("Unexpected arguments for :{verb}"))
    }
}

fn parse_optional_count(verb: &str, rest: &str) -> Result<usize, String> {
    if rest.is_empty() {
        return Ok(1);
    }
    let n: usize = rest
        .parse()
        .map_err(|_| format!("Invalid count for :{verb}: {rest}"))?;
    if (1..=10_000).contains(&n) {
        Ok(n)
    } else {
        Err(format!("Count for :{verb} must be between 1 and 10000"))
    }
}

fn parse_finite_range(verb: &str, rest: &str, min: f32, max: f32) -> Result<f32, String> {
    if rest.is_empty() {
        return Err(format!("Usage: :{verb} <value>"));
    }
    let val: f32 = rest
        .parse()
        .map_err(|_| format!("Invalid number for :{verb}: {rest}"))?;
    if val.is_finite() && (min..=max).contains(&val) {
        Ok(val)
    } else {
        Err(format!(":{verb} value must be between {min} and {max}"))
    }
}

fn parse_level_delta_or_value(verb: &str, rest: &str) -> Result<Result<i16, u8>, String> {
    if rest.is_empty() {
        return Err(format!("Usage: :{verb} <0..255|±delta>"));
    }
    if rest.starts_with('+') || rest.starts_with('-') {
        let delta: i16 = rest
            .parse()
            .map_err(|_| format!("Invalid delta for :{verb}: {rest}"))?;
        if (-255..=255).contains(&delta) {
            Ok(Ok(delta))
        } else {
            Err(format!(":{verb} delta must be between -255 and +255"))
        }
    } else {
        let val: u8 = rest
            .parse()
            .map_err(|_| format!("Invalid level (0..255) for :{verb}: {rest}"))?;
        Ok(Err(val))
    }
}

/// Parses an interactive `:` command or keymap target string into an `Action`.
pub fn parse_command(cmd: &str) -> Result<Action, String> {
    let trimmed = cmd.trim();
    let trimmed = trimmed.strip_prefix(':').unwrap_or(trimmed).trim();
    if trimmed.is_empty() {
        return Err("Empty command".to_string());
    }

    let (raw_verb, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((v, r)) => (v, r.trim()),
        None => (trimmed, ""),
    };
    let verb = raw_verb.to_ascii_lowercase();

    match verb.as_str() {
        "next" | "move-next" | "move_next" => {
            Ok(Action::MoveNext(parse_optional_count(&verb, rest)?))
        }
        "prev" | "previous" | "move-prev" | "move_prev" => {
            Ok(Action::MovePrev(parse_optional_count(&verb, rest)?))
        }
        "up" | "move-up" | "move_up" => Ok(Action::MoveUp(parse_optional_count(&verb, rest)?)),
        "down" | "move-down" | "move_down" => {
            Ok(Action::MoveDown(parse_optional_count(&verb, rest)?))
        }
        "first" | "jump-first" | "jump_first" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::JumpFirst)
        }
        "last" | "jump-last" | "jump_last" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::JumpLast)
        }
        "page-down" | "page_down" | "pgdn" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::PageDown)
        }
        "page-up" | "page_up" | "pgup" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::PageUp)
        }
        "keep" | "mark-keep" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::SetMark(Mark::Keep))
        }
        "reject" | "mark-reject" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::SetMark(Mark::Reject))
        }
        "trash" | "mark-trash" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::SetMark(Mark::Trash))
        }
        "unmark" | "unmarked" | "clear-mark" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::SetMark(Mark::Unmarked))
        }
        "filter" => {
            if rest.is_empty() {
                return Err("Usage: filter <all|unhandled|kept|rejected|trash|cycle>".to_string());
            }
            match rest.to_ascii_lowercase().as_str() {
                "all" => Ok(Action::SetFilter(Filter::All)),
                "unhandled" => Ok(Action::SetFilter(Filter::Unhandled)),
                "kept" => Ok(Action::SetFilter(Filter::Kept)),
                "rejected" => Ok(Action::SetFilter(Filter::Rejected)),
                "trash" => Ok(Action::SetFilter(Filter::Trash)),
                "cycle" => Ok(Action::CycleFilter),
                other => Err(format!("Unknown filter: {other}")),
            }
        }
        "zoom" | "toggle-zoom" | "toggle_zoom" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::ToggleZoom)
        }
        "grid" | "toggle-grid" | "toggle_grid" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::ToggleGrid)
        }
        "histogram" | "hist" => {
            if rest.is_empty() {
                return Ok(Action::ToggleHistogram);
            }
            match rest.to_ascii_lowercase().as_str() {
                "toggle" => Ok(Action::ToggleHistogram),
                "mode" => Ok(Action::ToggleHistogramMode),
                "rgb" | "rgb+luma" => Ok(Action::SetHistogramMode(HistogramMode::RgbLuma)),
                "luma" | "luma-only" => Ok(Action::SetHistogramMode(HistogramMode::LumaOnly)),
                _ => Err("Usage: histogram [toggle|mode|rgb|luma]".to_string()),
            }
        }
        "crop" | "enter-crop" | "enter_crop" => {
            if rest.is_empty() {
                Ok(Action::EnterCrop)
            } else if rest.eq_ignore_ascii_case("reset") {
                Ok(Action::ResetCrop)
            } else {
                Err("Usage: crop [reset]".to_string())
            }
        }
        "edit" | "enter-edit" | "enter_edit" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::EnterCrop)
        }
        "normal" | "exit-mode" | "escape" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::ExitToNormal)
        }
        "command" | "enter-command" | "enter_command" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::EnterCommand)
        }
        "help" | "toggle-help" | "toggle_help" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::ToggleHelp)
        }
        "sidebar" | "toggle-sidebar" | "toggle_sidebar" => {
            if rest.is_empty() {
                return Ok(Action::ToggleSidebar);
            }
            match rest.to_ascii_lowercase().as_str() {
                "toggle" => Ok(Action::ToggleSidebar),
                "show" => Ok(Action::ShowSidebar),
                "hide" => Ok(Action::HideSidebar),
                _ => Err("Unexpected arguments for :sidebar".to_string()),
            }
        }
        "focus" | "switch-focus" | "switch_focus" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::SwitchFocus)
        }
        "focus-toggle" | "toggle-sidebar-focus" | "toggle_sidebar_focus" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::ToggleSidebarFocus)
        }
        "confirm" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::Confirm)
        }
        "open-selected" | "open_selected" => {
            if rest.is_empty() {
                Ok(Action::OpenSelectedShoot { hide_sidebar: true })
            } else if rest.eq_ignore_ascii_case("keep-sidebar") {
                Ok(Action::OpenSelectedShoot {
                    hide_sidebar: false,
                })
            } else {
                Err("Usage: open-selected [keep-sidebar]".to_string())
            }
        }
        "rotate" => match rest.to_ascii_lowercase().as_str() {
            "cw" => Ok(Action::RotateCw),
            "ccw" => Ok(Action::RotateCcw),
            _ => Err("Usage: rotate <cw|ccw>".to_string()),
        },
        "rotate-cw" | "rotate_cw" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::RotateCw)
        }
        "rotate-ccw" | "rotate_ccw" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::RotateCcw)
        }
        "exposure" => Ok(Action::AdjustExposure(parse_finite_range(
            "exposure", rest, -12.0, 12.0,
        )?)),
        "straighten" => Ok(Action::AdjustStraighten(parse_finite_range(
            "straighten",
            rest,
            -30.0,
            30.0,
        )?)),
        "black" | "black-point" | "black_point" => match parse_level_delta_or_value(&verb, rest)? {
            Ok(delta) => Ok(Action::AdjustBlackPoint(delta)),
            Err(val) => Ok(Action::SetBlackPoint(val)),
        },
        "white" | "white-point" | "white_point" => match parse_level_delta_or_value(&verb, rest)? {
            Ok(delta) => Ok(Action::AdjustWhitePoint(delta)),
            Err(val) => Ok(Action::SetWhitePoint(val)),
        },
        "levels" => match rest.to_ascii_lowercase().as_str() {
            "auto" => Ok(Action::AutoLevels),
            "reset" => Ok(Action::ResetLevels),
            _ => Err("Usage: levels <auto|reset>".to_string()),
        },
        "aspect" => match rest.to_ascii_lowercase().as_str() {
            "next" => Ok(Action::CycleAspect),
            "free" => Ok(Action::SetAspect(AspectPreset::Free)),
            "original" | "orig" => Ok(Action::SetAspect(AspectPreset::Original)),
            "4:5" => Ok(Action::SetAspect(AspectPreset::Ratio4x5)),
            "1:1" => Ok(Action::SetAspect(AspectPreset::Ratio1x1)),
            "4:3" => Ok(Action::SetAspect(AspectPreset::Ratio4x3)),
            "3:2" => Ok(Action::SetAspect(AspectPreset::Ratio3x2)),
            "16:9" => Ok(Action::SetAspect(AspectPreset::Ratio16x9)),
            "flip" => Ok(Action::FlipAspect),
            _ => Err("Usage: aspect <next|free|original|4:5|1:1|4:3|3:2|16:9|flip>".to_string()),
        },
        "aspect-next" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::CycleAspect)
        }
        "flip-aspect" | "flip_aspect" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::FlipAspect)
        }
        "reset" | "reset-edits" | "reset_edits" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::ResetEdits)
        }
        "undo" => Ok(Action::Undo(parse_optional_count(&verb, rest)?)),
        "redo" => Ok(Action::Redo(parse_optional_count(&verb, rest)?)),
        "w" | "exec" | "execute" => {
            reject_extra_args(raw_verb, rest)?;
            Ok(Action::Execute)
        }
        "reload" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::Reload)
        }
        "jump" | "find" | "filter-shoots" => {
            let query = (!rest.is_empty()).then(|| rest.to_string());
            Ok(Action::JumpShoot(query))
        }
        "cache-drive" | "cache_drive" => {
            let drive = (!rest.is_empty()).then(|| rest.to_string());
            Ok(Action::CacheDrive(drive))
        }
        "cache-prune" | "cache_prune" => {
            if rest.is_empty() || rest.eq_ignore_ascii_case("stale") {
                Ok(Action::CachePrune(CachePruneMode::Stale))
            } else if rest.eq_ignore_ascii_case("all") || rest.eq_ignore_ascii_case("clear") {
                Ok(Action::CachePrune(CachePruneMode::All))
            } else {
                Err("Usage: cache-prune [stale|all]".to_string())
            }
        }
        "open" => {
            if rest.is_empty() {
                return Err("Usage: open <path>".to_string());
            }
            Ok(Action::OpenPath(PathBuf::from(rest)))
        }
        "ingest" => {
            if rest.is_empty() {
                Ok(Action::OpenIngest(None))
            } else {
                Ok(Action::OpenIngest(Some(PathBuf::from(rest))))
            }
        }
        "gallery" | "gal" => {
            if rest.is_empty() || rest.eq_ignore_ascii_case("next") {
                Ok(Action::SwitchGallery(GalleryTarget::Next))
            } else if rest.eq_ignore_ascii_case("prev") || rest.eq_ignore_ascii_case("previous") {
                Ok(Action::SwitchGallery(GalleryTarget::Prev))
            } else if rest.eq_ignore_ascii_case("shoot") {
                Ok(Action::SwitchGallery(GalleryTarget::Shoot))
            } else {
                Ok(Action::SwitchGallery(GalleryTarget::Named(
                    rest.to_string(),
                )))
            }
        }
        "variant" | "var" => {
            if rest.is_empty()
                || rest.eq_ignore_ascii_case("duplicate")
                || rest.eq_ignore_ascii_case("dup")
                || rest.eq_ignore_ascii_case("clone")
                || rest.eq_ignore_ascii_case("copy")
            {
                Ok(Action::Variant(VariantAction::Duplicate))
            } else if rest.eq_ignore_ascii_case("original")
                || rest.eq_ignore_ascii_case("orig")
                || rest.eq_ignore_ascii_case("new")
                || rest.eq_ignore_ascii_case("blank")
            {
                Ok(Action::Variant(VariantAction::NewFromOriginal))
            } else if rest.eq_ignore_ascii_case("delete")
                || rest.eq_ignore_ascii_case("del")
                || rest.eq_ignore_ascii_case("rm")
                || rest.eq_ignore_ascii_case("remove")
            {
                Ok(Action::Variant(VariantAction::Delete))
            } else {
                Err("Usage: variant [duplicate|original|delete]".to_string())
            }
        }
        "select" => {
            if rest.is_empty() || rest.eq_ignore_ascii_case("toggle") {
                Ok(Action::ToggleSelect)
            } else if rest.eq_ignore_ascii_case("range") {
                Ok(Action::ToggleSelectRange)
            } else if rest.eq_ignore_ascii_case("all") {
                Ok(Action::SelectAll)
            } else if rest.eq_ignore_ascii_case("clear") {
                Ok(Action::ClearSelection)
            } else {
                Err("Usage: select [toggle|range|all|clear]".to_string())
            }
        }
        "named-shoot" | "named_shoot" => {
            if rest.is_empty() {
                return Err("Usage: named-shoot <slug|clear>".to_string());
            }
            if rest.eq_ignore_ascii_case("clear") {
                Ok(Action::SetIngestNamedShoot(None))
            } else {
                Ok(Action::SetIngestNamedShoot(Some(rest.to_string())))
            }
        }
        "q" | "quit" => {
            reject_extra_args(raw_verb, rest)?;
            Ok(Action::Quit)
        }
        "nop" | "noop" | "unbind" => {
            reject_extra_args(&verb, rest)?;
            Ok(Action::Noop)
        }
        _ => Err(format!("Unknown command: {raw_verb}")),
    }
}

/// Returns whether `name` expects a required argument (used to append a trailing space on Tab).
pub fn command_requires_arg(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "filter"
            | "open"
            | "rotate"
            | "exposure"
            | "straighten"
            | "aspect"
            | "black"
            | "white"
            | "levels"
    )
}

/// Returns sorted command or command+argument completions matching `prefix` (without leading `:`).
pub fn complete_command(prefix: &str) -> Vec<String> {
    let trimmed = prefix.trim_start();
    let trimmed = trimmed.strip_prefix(':').unwrap_or(trimmed);

    if let Some((verb_raw, arg_raw)) = trimmed.split_once(char::is_whitespace) {
        let verb = verb_raw.to_ascii_lowercase();
        let arg_prefix = arg_raw.trim_start().to_ascii_lowercase();
        let (canonical_verb, options): (&str, &[&str]) = match verb.as_str() {
            "filter" => (
                "filter",
                &["all", "cycle", "kept", "rejected", "trash", "unhandled"],
            ),
            "sidebar" | "toggle-sidebar" | "toggle_sidebar" => {
                ("sidebar", &["hide", "show", "toggle"])
            }
            "rotate" => ("rotate", &["ccw", "cw"]),
            "histogram" | "hist" => ("histogram", &["luma", "mode", "rgb", "toggle"]),
            "crop" | "enter-crop" | "enter_crop" => ("crop", &["reset"]),
            "levels" => ("levels", &["auto", "reset"]),
            "aspect" => (
                "aspect",
                &[
                    "1:1", "16:9", "3:2", "4:3", "4:5", "flip", "free", "next", "original",
                ],
            ),
            "open-selected" | "open_selected" => ("open-selected", &["keep-sidebar"]),
            "gallery" | "gal" => ("gallery", &["next", "prev", "shoot"]),
            "variant" | "var" => ("variant", &["delete", "duplicate", "original"]),
            "select" => ("select", &["all", "clear", "range", "toggle"]),
            "named-shoot" | "named_shoot" => ("named-shoot", &["clear"]),
            _ => return Vec::new(),
        };
        let mut out: Vec<String> = options
            .iter()
            .filter(|opt| opt.starts_with(&arg_prefix))
            .map(|opt| format!("{canonical_verb} {opt}"))
            .collect();
        out.sort();
        return out;
    }

    let verb_prefix = trimmed.to_ascii_lowercase();
    let mut matches: Vec<String> = COMMANDS
        .iter()
        .filter(|spec| spec.name.starts_with(&verb_prefix))
        .map(|spec| spec.name.to_string())
        .collect();
    matches.sort();
    matches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_command_categories_and_aliases() {
        assert_eq!(parse_command("next"), Ok(Action::MoveNext(1)));
        assert_eq!(parse_command(":next 5"), Ok(Action::MoveNext(5)));
        assert_eq!(parse_command("prev 2"), Ok(Action::MovePrev(2)));
        assert_eq!(parse_command("up"), Ok(Action::MoveUp(1)));
        assert_eq!(parse_command("down"), Ok(Action::MoveDown(1)));
        assert_eq!(parse_command("first"), Ok(Action::JumpFirst));
        assert_eq!(parse_command("last"), Ok(Action::JumpLast));
        assert_eq!(parse_command("page-down"), Ok(Action::PageDown));
        assert_eq!(parse_command("pgup"), Ok(Action::PageUp));

        assert_eq!(parse_command(":keep"), Ok(Action::SetMark(Mark::Keep)));
        assert_eq!(parse_command("reject"), Ok(Action::SetMark(Mark::Reject)));
        assert_eq!(parse_command("trash"), Ok(Action::SetMark(Mark::Trash)));
        assert_eq!(parse_command("unmark"), Ok(Action::SetMark(Mark::Unmarked)));
        assert_eq!(
            parse_command("filter kept"),
            Ok(Action::SetFilter(Filter::Kept))
        );
        assert_eq!(parse_command("filter cycle"), Ok(Action::CycleFilter));

        assert_eq!(parse_command("zoom"), Ok(Action::ToggleZoom));
        assert_eq!(parse_command("grid"), Ok(Action::ToggleGrid));
        assert_eq!(parse_command("crop"), Ok(Action::EnterCrop));
        assert_eq!(parse_command("crop reset"), Ok(Action::ResetCrop));
        assert_eq!(parse_command("edit"), Ok(Action::EnterCrop));
        assert_eq!(parse_command("histogram"), Ok(Action::ToggleHistogram));
        assert_eq!(
            parse_command("histogram mode"),
            Ok(Action::ToggleHistogramMode)
        );
        assert_eq!(
            parse_command("histogram rgb"),
            Ok(Action::SetHistogramMode(HistogramMode::RgbLuma))
        );
        assert_eq!(
            parse_command("histogram luma"),
            Ok(Action::SetHistogramMode(HistogramMode::LumaOnly))
        );
        assert_eq!(parse_command("black +2"), Ok(Action::AdjustBlackPoint(2)));
        assert_eq!(parse_command("black 14"), Ok(Action::SetBlackPoint(14)));
        assert_eq!(parse_command("white -3"), Ok(Action::AdjustWhitePoint(-3)));
        assert_eq!(parse_command("white 244"), Ok(Action::SetWhitePoint(244)));
        assert_eq!(parse_command("levels auto"), Ok(Action::AutoLevels));
        assert_eq!(parse_command("levels reset"), Ok(Action::ResetLevels));
        assert_eq!(parse_command("normal"), Ok(Action::ExitToNormal));
        assert_eq!(parse_command("command"), Ok(Action::EnterCommand));
        assert_eq!(parse_command("help"), Ok(Action::ToggleHelp));

        assert_eq!(parse_command("sidebar"), Ok(Action::ToggleSidebar));
        assert_eq!(parse_command("sidebar toggle"), Ok(Action::ToggleSidebar));
        assert_eq!(parse_command("sidebar show"), Ok(Action::ShowSidebar));
        assert_eq!(parse_command("sidebar hide"), Ok(Action::HideSidebar));
        assert_eq!(parse_command("focus"), Ok(Action::SwitchFocus));
        assert_eq!(
            parse_command("focus-toggle"),
            Ok(Action::ToggleSidebarFocus)
        );
        assert_eq!(parse_command("confirm"), Ok(Action::Confirm));
        assert_eq!(
            parse_command("open-selected"),
            Ok(Action::OpenSelectedShoot { hide_sidebar: true })
        );
        assert_eq!(
            parse_command("open-selected keep-sidebar"),
            Ok(Action::OpenSelectedShoot {
                hide_sidebar: false
            })
        );

        assert_eq!(parse_command("rotate cw"), Ok(Action::RotateCw));
        assert_eq!(parse_command("rotate-ccw"), Ok(Action::RotateCcw));
        assert_eq!(
            parse_command("exposure +0.25"),
            Ok(Action::AdjustExposure(0.25))
        );
        assert_eq!(
            parse_command("exposure +6.0"),
            Ok(Action::AdjustExposure(6.0))
        );
        assert_eq!(
            parse_command("straighten -1.5"),
            Ok(Action::AdjustStraighten(-1.5))
        );
        assert_eq!(
            parse_command("aspect 4:5"),
            Ok(Action::SetAspect(AspectPreset::Ratio4x5))
        );
        assert_eq!(
            parse_command("aspect 4:3"),
            Ok(Action::SetAspect(AspectPreset::Ratio4x3))
        );
        assert_eq!(parse_command("aspect next"), Ok(Action::CycleAspect));
        assert_eq!(parse_command("aspect flip"), Ok(Action::FlipAspect));
        assert_eq!(parse_command("reset"), Ok(Action::ResetEdits));
        assert_eq!(parse_command("undo"), Ok(Action::Undo(1)));
        assert_eq!(parse_command(":undo 3"), Ok(Action::Undo(3)));
        assert_eq!(parse_command("redo"), Ok(Action::Redo(1)));
        assert_eq!(parse_command(":redo 2"), Ok(Action::Redo(2)));

        assert_eq!(parse_command("w"), Ok(Action::Execute));
        assert_eq!(parse_command("execute"), Ok(Action::Execute));
        assert_eq!(parse_command("reload"), Ok(Action::Reload));
        assert_eq!(
            parse_command("open /tmp/MyShoot"),
            Ok(Action::OpenPath(PathBuf::from("/tmp/MyShoot")))
        );
        assert_eq!(parse_command("ingest"), Ok(Action::OpenIngest(None)));
        assert_eq!(
            parse_command(":ingest /mnt/card"),
            Ok(Action::OpenIngest(Some(PathBuf::from("/mnt/card"))))
        );
        assert_eq!(parse_command("select"), Ok(Action::ToggleSelect));
        assert_eq!(parse_command("select range"), Ok(Action::ToggleSelectRange));
        assert_eq!(parse_command("select all"), Ok(Action::SelectAll));
        assert_eq!(parse_command("select clear"), Ok(Action::ClearSelection));
        assert_eq!(
            parse_command("named-shoot lofoten-trip"),
            Ok(Action::SetIngestNamedShoot(Some("lofoten-trip".into())))
        );
        assert_eq!(
            parse_command("named-shoot clear"),
            Ok(Action::SetIngestNamedShoot(None))
        );
        assert_eq!(parse_command("q"), Ok(Action::Quit));
        assert_eq!(parse_command("nop"), Ok(Action::Noop));
    }

    #[test]
    fn rejects_invalid_commands_and_arguments() {
        assert!(parse_command("").is_err());
        assert!(parse_command(":").is_err());
        assert!(parse_command("bogus").is_err());
        assert!(parse_command("sidebar extra").is_err());
        assert!(parse_command("keep extra").is_err());
        assert!(parse_command("next 0").is_err());
        assert!(parse_command("undo 0").is_err());
        assert!(parse_command("redo 0").is_err());
        assert!(parse_command("undo -1").is_err());
        assert!(parse_command("redo abc").is_err());
        assert!(parse_command("exposure 13.0").is_err());
        assert!(parse_command("exposure NaN").is_err());
        assert!(parse_command("straighten 45").is_err());
        assert!(parse_command("rotate left").is_err());
        assert!(parse_command("aspect 21:9").is_err());
        assert!(parse_command("open").is_err());
        assert!(parse_command("filter unknown").is_err());
        assert!(parse_command("histogram bogus").is_err());
        assert!(parse_command("black 300").is_err());
        assert!(parse_command("white -300").is_err());
        assert!(parse_command("levels foo").is_err());
        assert!(parse_command("crop foo").is_err());
    }

    #[test]
    fn complete_command_supports_verb_prefixes_and_arguments() {
        assert_eq!(complete_command("fil"), vec!["filter"]);
        assert_eq!(complete_command("in"), vec!["ingest"]);
        assert_eq!(
            complete_command("select "),
            vec![
                "select all",
                "select clear",
                "select range",
                "select toggle"
            ]
        );
        assert_eq!(complete_command("named-shoot "), vec!["named-shoot clear"]);
        assert_eq!(
            complete_command("gallery "),
            vec!["gallery next", "gallery prev", "gallery shoot"]
        );
        assert_eq!(
            complete_command("variant "),
            vec!["variant delete", "variant duplicate", "variant original"]
        );
        assert_eq!(
            parse_command("variant"),
            Ok(Action::Variant(VariantAction::Duplicate))
        );
        assert_eq!(
            parse_command("var clone"),
            Ok(Action::Variant(VariantAction::Duplicate))
        );
        assert_eq!(
            parse_command("var blank"),
            Ok(Action::Variant(VariantAction::NewFromOriginal))
        );
        assert_eq!(
            parse_command("variant rm"),
            Ok(Action::Variant(VariantAction::Delete))
        );
        assert!(parse_command("variant bogus").is_err());
        assert_eq!(
            parse_command("gallery"),
            Ok(Action::SwitchGallery(GalleryTarget::Next))
        );
        assert_eq!(
            parse_command("gal previous"),
            Ok(Action::SwitchGallery(GalleryTarget::Prev))
        );
        assert_eq!(
            parse_command("gal SHOOT"),
            Ok(Action::SwitchGallery(GalleryTarget::Shoot))
        );
        assert_eq!(
            parse_command("gallery edited by juliana"),
            Ok(Action::SwitchGallery(GalleryTarget::Named(
                "edited by juliana".into()
            )))
        );
        assert_eq!(
            complete_command("filter "),
            vec![
                "filter all",
                "filter cycle",
                "filter kept",
                "filter rejected",
                "filter trash",
                "filter unhandled",
            ]
        );
        assert_eq!(complete_command("filter k"), vec!["filter kept"]);
        assert_eq!(
            complete_command("sidebar "),
            vec!["sidebar hide", "sidebar show", "sidebar toggle"]
        );
        assert_eq!(
            complete_command("rotate c"),
            vec!["rotate ccw", "rotate cw"]
        );
        assert_eq!(
            complete_command("histogram "),
            vec![
                "histogram luma",
                "histogram mode",
                "histogram rgb",
                "histogram toggle",
            ]
        );
        assert_eq!(
            complete_command("levels "),
            vec!["levels auto", "levels reset"]
        );
        assert_eq!(
            complete_command("aspect 4"),
            vec!["aspect 4:3", "aspect 4:5"]
        );
        assert_eq!(
            complete_command("open-selected k"),
            vec!["open-selected keep-sidebar"]
        );
        assert!(complete_command("zzz").is_empty());
        assert!(!COMMANDS.is_empty());
    }

    #[test]
    fn every_action_canonical_command_roundtrips_through_parse_command() {
        let samples = [
            Action::MoveNext(1),
            Action::MovePrev(3),
            Action::MoveUp(1),
            Action::MoveDown(2),
            Action::JumpFirst,
            Action::JumpLast,
            Action::PageDown,
            Action::PageUp,
            Action::SwitchFocus,
            Action::ToggleSidebarFocus,
            Action::Confirm,
            Action::OpenSelectedShoot { hide_sidebar: true },
            Action::OpenSelectedShoot {
                hide_sidebar: false,
            },
            Action::SetMark(Mark::Keep),
            Action::SetMark(Mark::Reject),
            Action::SetMark(Mark::Trash),
            Action::SetMark(Mark::Unmarked),
            Action::ToggleZoom,
            Action::ToggleGrid,
            Action::ToggleHistogram,
            Action::ToggleHistogramMode,
            Action::SetHistogramMode(HistogramMode::RgbLuma),
            Action::SetHistogramMode(HistogramMode::LumaOnly),
            Action::ToggleSidebar,
            Action::ShowSidebar,
            Action::HideSidebar,
            Action::EnterCrop,
            Action::ResetCrop,
            Action::ExitToNormal,
            Action::EnterCommand,
            Action::ToggleHelp,
            Action::SetFilter(Filter::Kept),
            Action::CycleFilter,
            Action::SwitchGallery(GalleryTarget::Shoot),
            Action::SwitchGallery(GalleryTarget::Next),
            Action::SwitchGallery(GalleryTarget::Prev),
            Action::SwitchGallery(GalleryTarget::Named("delivered/juliana".into())),
            Action::Variant(VariantAction::Duplicate),
            Action::Variant(VariantAction::NewFromOriginal),
            Action::Variant(VariantAction::Delete),
            Action::RotateCw,
            Action::RotateCcw,
            Action::AdjustExposure(0.1),
            Action::AdjustStraighten(-0.5),
            Action::AdjustBlackPoint(2),
            Action::SetBlackPoint(10),
            Action::AdjustWhitePoint(-2),
            Action::SetWhitePoint(245),
            Action::AutoLevels,
            Action::ResetLevels,
            Action::SetAspect(AspectPreset::Ratio4x3),
            Action::SetAspect(AspectPreset::Ratio16x9),
            Action::CycleAspect,
            Action::FlipAspect,
            Action::ResetEdits,
            Action::Undo(1),
            Action::Undo(3),
            Action::Redo(1),
            Action::Redo(2),
            Action::Execute,
            Action::Reload,
            Action::OpenPath(PathBuf::from("/tmp/shoot")),
            Action::OpenIngest(None),
            Action::OpenIngest(Some(PathBuf::from("/mnt/card"))),
            Action::JumpShoot(None),
            Action::JumpShoot(Some("lofoten".into())),
            Action::CacheDrive(None),
            Action::CacheDrive(Some("TravelSSD".into())),
            Action::CachePrune(CachePruneMode::Stale),
            Action::CachePrune(CachePruneMode::All),
            Action::ToggleSelect,
            Action::ToggleSelectRange,
            Action::SelectAll,
            Action::ClearSelection,
            Action::SetIngestNamedShoot(Some("lofoten".into())),
            Action::SetIngestNamedShoot(None),
            Action::Quit,
            Action::Noop,
        ];
        for action in samples {
            let cmd = action.canonical_command();
            assert_eq!(parse_command(&cmd), Ok(action), "cmd={cmd}");
        }
    }
}
