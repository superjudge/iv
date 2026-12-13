use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::config::UxConfig;
use crate::model::{AspectPreset, Mark};

/// Active modal interaction state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Normal,
    Edit,
    Command,
}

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

/// Thin egui-independent key event for pure unit testing and routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// High-level semantic action produced by the modal key router.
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
    SetMark(Mark),
    ToggleZoom,
    ToggleGrid,
    ToggleSidebar,
    EnterEdit,
    ExitToNormal,
    EnterCommand,
    ToggleHelp,
    SetFilter(Filter),
    RotateCw,
    RotateCcw,
    AdjustExposure(f32),
    AdjustStraighten(f32),
    SetAspect(AspectPreset),
    FlipAspect,
    ResetEdits,
    Execute,
    Reload,
    OpenPath(PathBuf),
    Quit,
    StatusMessage(String),
}

/// Pure Vi/Vim/Neovim modal keymap and `:` command-line router.
#[derive(Debug, Clone)]
pub struct KeyRouter {
    mode: Mode,
    command_buffer: String,
    pending_sequence: String,
    count: Option<usize>,
    chord: String,
    leader: String,
    localleader: String,
    current_aspect: AspectPreset,
    overrides: BTreeMap<String, Action>,
}

impl KeyRouter {
    /// Creates a new key router configured from `[ux]` preferences.
    pub fn new(ux: &UxConfig) -> Self {
        let mut overrides = BTreeMap::new();
        for (k, v) in &ux.keymap {
            if let Some(action) = parse_keymap_action(v) {
                overrides.insert(k.clone(), action);
            }
        }
        Self {
            mode: Mode::Normal,
            command_buffer: String::new(),
            pending_sequence: String::new(),
            count: None,
            chord: String::new(),
            leader: normalize_leader_key(&ux.leader),
            localleader: normalize_leader_key(&ux.localleader),
            current_aspect: AspectPreset::Free,
            overrides,
        }
    }

    /// Returns the active interaction mode.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Returns the current `:` command-line input buffer.
    pub fn command_buffer(&self) -> &str {
        &self.command_buffer
    }

    /// Returns the pending multi-key sequence or count prefix for status bar display.
    pub fn pending_sequence(&self) -> &str {
        &self.pending_sequence
    }

    /// Synchronizes the tracked aspect preset (e.g. when switching photos).
    pub fn set_aspect(&mut self, aspect: AspectPreset) {
        self.current_aspect = aspect;
    }

    /// Reloads leader keys and keymap overrides from `ux` while preserving active mode and aspect.
    pub fn reload_ux(&mut self, ux: &UxConfig) {
        let mut updated = Self::new(ux);
        updated.mode = self.mode;
        updated.current_aspect = self.current_aspect;
        *self = updated;
    }

    /// Processes one key event and returns zero or more semantic actions.
    pub fn handle_key(&mut self, ev: KeyEvent) -> Vec<Action> {
        let Some(k) = normalize_event_key(&ev) else {
            return Vec::new();
        };

        match self.mode {
            Mode::Normal => self.handle_normal(&k),
            Mode::Edit => self.handle_edit(&k),
            Mode::Command => self.handle_command(&k),
        }
    }

    /// Parses a `:` command-line string into an `Action` or user-facing error message.
    pub fn parse_command(cmd: &str) -> Result<Action, String> {
        let trimmed = cmd.trim();
        let trimmed = trimmed.strip_prefix(':').unwrap_or(trimmed).trim();
        if trimmed.is_empty() {
            return Err("Empty command".to_string());
        }

        let (verb, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((v, r)) => (v, r.trim()),
            None => (trimmed, ""),
        };

        match verb {
            "w" | "exec" | "execute" => {
                if !rest.is_empty() {
                    return Err(format!("Unexpected arguments for :{verb}"));
                }
                Ok(Action::Execute)
            }
            "q" | "quit" => {
                if !rest.is_empty() {
                    return Err(format!("Unexpected arguments for :{verb}"));
                }
                Ok(Action::Quit)
            }
            "sidebar" => {
                if !rest.is_empty() {
                    return Err("Unexpected arguments for :sidebar".to_string());
                }
                Ok(Action::ToggleSidebar)
            }
            "reload" => {
                if !rest.is_empty() {
                    return Err("Unexpected arguments for :reload".to_string());
                }
                Ok(Action::Reload)
            }
            "filter" => {
                if rest.is_empty() {
                    return Err("Usage: filter <all|unhandled|kept|rejected|trash>".to_string());
                }
                match rest.to_ascii_lowercase().as_str() {
                    "all" => Ok(Action::SetFilter(Filter::All)),
                    "unhandled" => Ok(Action::SetFilter(Filter::Unhandled)),
                    "kept" => Ok(Action::SetFilter(Filter::Kept)),
                    "rejected" => Ok(Action::SetFilter(Filter::Rejected)),
                    "trash" => Ok(Action::SetFilter(Filter::Trash)),
                    other => Err(format!("Unknown filter: {other}")),
                }
            }
            "open" => {
                if rest.is_empty() {
                    return Err("Usage: open <path>".to_string());
                }
                Ok(Action::OpenPath(PathBuf::from(rest)))
            }
            other => Err(format!("Unknown command: {other}")),
        }
    }

    /// Returns `(section, keys, description)` entries for the `?` cheatsheet overlay.
    pub fn cheatsheet_entries(&self) -> Vec<(&'static str, &'static str, &'static str)> {
        vec![
            ("Normal", "l / Right", "Next photo (pan right when 100% zoomed)"),
            ("Normal", "h / Left", "Previous photo (pan left when 100% zoomed)"),
            ("Normal", "j / Down", "Next photo / grid down / pan down when zoomed"),
            ("Normal", "k / Up", "Prev photo / grid up / pan up when zoomed"),
            ("Normal", "[count]<motion>", "Repeat motion N times (also scales zoom pan)"),
            ("Normal", "gg / G", "Jump to first / last photo"),
            ("Normal", "Ctrl+d / Ctrl+u", "Page forward / backward"),
            ("Normal", "a / p", "Mark Keep"),
            ("Normal", "x", "Mark Reject"),
            ("Normal", "d", "Mark Trash"),
            ("Normal", "u", "Clear mark (Unmarked)"),
            ("Normal", "z", "Toggle 100% zoom (h/j/k/l or arrows to pan)"),
            ("Normal", "s / <leader>s", "Toggle & focus folder sidebar"),
            ("Normal", "v", "Toggle grid view"),
            ("Normal", "e / <localleader>e", "Enter Edit mode (JPEG only)"),
            ("Normal", ":", "Enter Command mode"),
            ("Normal", "?", "Toggle help overlay"),
            ("Normal", "Esc", "Clear pending / exit zoom, sidebar focus, or mode"),
            ("Sidebar", "Tab", "Toggle focus between open sidebar and viewport"),
            ("Sidebar", "Ctrl+w / Tab", "Switch focus between folder list and viewport"),
            ("Sidebar", "j / k / Up / Down", "Move cursor through online shoots"),
            ("Sidebar", "Ctrl+d / Ctrl+u", "Page down / up in folder list"),
            ("Sidebar", "Enter / l / Right", "Open selected shoot & focus viewport"),
            ("Sidebar", "Esc / s / <leader>s", "Unfocus or close sidebar"),
            ("Leader", "<leader>x", "Execute file moves & exports"),
            ("Leader", "<leader>s", "Toggle & focus library sidebar"),
            (
                "Leader",
                "<leader>fa / fu / fk / fr / ft",
                "Filter: all / unhandled / kept / rejected / trash",
            ),
            ("Leader", "<leader>r", "Reload shoot & config"),
            ("Edit", "r / R", "Rotate 90° CW / CCW"),
            ("Edit", "+ / -", "Adjust exposure ±0.1 EV"),
            ("Edit", "[ / ]", "Straighten -0.5° / +0.5°"),
            ("Edit", "c", "Cycle aspect ratio preset"),
            ("Edit", "f", "Flip aspect orientation"),
            ("Edit", "0", "Reset all edits"),
            ("Edit", "Esc", "Return to Normal mode"),
            ("Command", ":w / :exec / :execute", "Execute file moves & exports"),
            ("Command", ":q / :quit", "Quit iv"),
            ("Command", ":sidebar", "Toggle folder sidebar"),
            ("Command", ":filter <kind>", "Set gallery filter"),
            ("Command", ":reload", "Reload current shoot & config"),
            ("Command", ":open <path>", "Open shoot or image path"),
        ]
    }

    fn handle_normal(&mut self, k: &str) -> Vec<Action> {
        if k == "Escape" {
            let had_pending = self.count.is_some() || !self.chord.is_empty();
            self.clear_pending();
            return if had_pending {
                Vec::new()
            } else {
                vec![Action::ExitToNormal]
            };
        }

        // Accumulate numeric count prefix when no chord prefix is active.
        if self.chord.is_empty() && !self.overrides.contains_key(k) {
            if let Some(digit) = single_ascii_digit(k) {
                if digit != 0 || self.count.is_some() {
                    let next = self
                        .count
                        .unwrap_or(0)
                        .saturating_mul(10)
                        .saturating_add(digit);
                    self.count = Some(next.max(1));
                    self.refresh_pending();
                    return Vec::new();
                }
            }
        }

        if self.chord.is_empty() {
            // Check explicit user overrides first.
            if let Some(action) = self.overrides.get(k).cloned() {
                let count = self.take_count();
                self.clear_pending();
                return vec![self.apply_normal_action(action, count)];
            }
            if self.has_override_prefix(k) {
                self.chord = k.to_string();
                self.refresh_pending();
                return Vec::new();
            }

            // Leader / localleader prefixes.
            if !self.leader.is_empty() && k == self.leader {
                self.chord = "<leader>".to_string();
                self.refresh_pending();
                return Vec::new();
            }
            if !self.localleader.is_empty() && k == self.localleader {
                self.chord = "<localleader>".to_string();
                self.refresh_pending();
                return Vec::new();
            }

            if k == "g" {
                self.chord = "g".to_string();
                self.refresh_pending();
                return Vec::new();
            }

            let count = self.take_count();
            self.clear_pending();

            let action = match k {
                "l" | "Right" => Action::MoveNext(count),
                "h" | "Left" => Action::MovePrev(count),
                "k" | "Up" => Action::MoveUp(count),
                "j" | "Down" => Action::MoveDown(count),
                "G" => Action::JumpLast,
                "C-d" => Action::PageDown,
                "C-u" => Action::PageUp,
                "C-w" => Action::SwitchFocus,
                "a" | "p" => Action::SetMark(Mark::Keep),
                "x" => Action::SetMark(Mark::Reject),
                "d" => Action::SetMark(Mark::Trash),
                "u" => Action::SetMark(Mark::Unmarked),
                "z" => Action::ToggleZoom,
                "v" => Action::ToggleGrid,
                "s" => Action::ToggleSidebar,
                "e" => Action::EnterEdit,
                ":" => Action::EnterCommand,
                "?" => Action::ToggleHelp,
                _ => return Vec::new(),
            };
            return vec![self.apply_normal_action(action, count)];
        }

        // Continuing an active chord (`g`, `<leader>`, `<leader>f`, `<localleader>`, or user prefix).
        let combined = format!("{}{}", self.chord, k);
        if let Some(action) = self.overrides.get(&combined).cloned() {
            let count = self.take_count();
            self.clear_pending();
            return vec![self.apply_normal_action(action, count)];
        }
        if self.has_override_prefix(&combined) {
            self.chord = combined;
            self.refresh_pending();
            return Vec::new();
        }

        // If user set leader == localleader, allow `<localleader>e` even when `<leader>` matched first.
        if self.chord == "<leader>"
            && self.leader == self.localleader
            && k == "e"
        {
            self.clear_pending();
            return vec![self.apply_normal_action(Action::EnterEdit, 1)];
        }

        match combined.as_str() {
            "<leader>f" => {
                self.chord = combined;
                self.refresh_pending();
                Vec::new()
            }
            "gg" => {
                self.clear_pending();
                vec![Action::JumpFirst]
            }
            "<leader>x" => {
                self.clear_pending();
                vec![Action::Execute]
            }
            "<leader>s" => {
                self.clear_pending();
                vec![Action::ToggleSidebar]
            }
            "<leader>r" => {
                self.clear_pending();
                vec![Action::Reload]
            }
            "<leader>fa" => {
                self.clear_pending();
                vec![Action::SetFilter(Filter::All)]
            }
            "<leader>fu" => {
                self.clear_pending();
                vec![Action::SetFilter(Filter::Unhandled)]
            }
            "<leader>fk" => {
                self.clear_pending();
                vec![Action::SetFilter(Filter::Kept)]
            }
            "<leader>fr" => {
                self.clear_pending();
                vec![Action::SetFilter(Filter::Rejected)]
            }
            "<leader>ft" => {
                self.clear_pending();
                vec![Action::SetFilter(Filter::Trash)]
            }
            "<localleader>e" => {
                self.clear_pending();
                vec![self.apply_normal_action(Action::EnterEdit, 1)]
            }
            _ => {
                self.clear_pending();
                Vec::new()
            }
        }
    }

    fn handle_edit(&mut self, k: &str) -> Vec<Action> {
        match k {
            "Escape" => {
                self.mode = Mode::Normal;
                vec![Action::ExitToNormal]
            }
            "r" => vec![Action::RotateCw],
            "R" => vec![Action::RotateCcw],
            "+" => vec![Action::AdjustExposure(0.1)],
            "-" => vec![Action::AdjustExposure(-0.1)],
            "]" => vec![Action::AdjustStraighten(0.5)],
            "[" => vec![Action::AdjustStraighten(-0.5)],
            "c" => {
                self.current_aspect = next_aspect_preset(self.current_aspect);
                vec![Action::SetAspect(self.current_aspect)]
            }
            "f" => vec![Action::FlipAspect],
            "0" => {
                self.current_aspect = AspectPreset::Free;
                vec![Action::ResetEdits]
            }
            _ => Vec::new(),
        }
    }

    fn handle_command(&mut self, k: &str) -> Vec<Action> {
        match k {
            "Escape" => {
                self.command_buffer.clear();
                self.mode = Mode::Normal;
                vec![Action::ExitToNormal]
            }
            "Enter" => {
                let raw = std::mem::take(&mut self.command_buffer);
                self.mode = Mode::Normal;
                if raw.trim().is_empty() {
                    return vec![Action::ExitToNormal];
                }
                match Self::parse_command(&raw) {
                    Ok(action) => vec![action],
                    Err(msg) => vec![Action::StatusMessage(msg)],
                }
            }
            "Backspace" => {
                self.command_buffer.pop();
                Vec::new()
            }
            _ if k.chars().count() == 1 => {
                self.command_buffer.push_str(k);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn apply_normal_action(&mut self, action: Action, count: usize) -> Action {
        match action {
            Action::MoveNext(_) => Action::MoveNext(count),
            Action::MovePrev(_) => Action::MovePrev(count),
            Action::MoveUp(_) => Action::MoveUp(count),
            Action::MoveDown(_) => Action::MoveDown(count),
            Action::EnterEdit => {
                self.mode = Mode::Edit;
                Action::EnterEdit
            }
            Action::EnterCommand => {
                self.command_buffer.clear();
                self.mode = Mode::Command;
                Action::EnterCommand
            }
            other => other,
        }
    }

    fn has_override_prefix(&self, prefix: &str) -> bool {
        self.overrides
            .keys()
            .any(|k| k.len() > prefix.len() && k.starts_with(prefix))
    }

    fn take_count(&mut self) -> usize {
        self.count.take().unwrap_or(1)
    }

    fn clear_pending(&mut self) {
        self.count = None;
        self.chord.clear();
        self.pending_sequence.clear();
    }

    fn refresh_pending(&mut self) {
        self.pending_sequence.clear();
        if let Some(c) = self.count {
            self.pending_sequence.push_str(&c.to_string());
        }
        self.pending_sequence.push_str(&self.chord);
    }
}

fn normalize_leader_key(raw: &str) -> String {
    if raw.eq_ignore_ascii_case("space") || raw.eq_ignore_ascii_case("<space>") {
        " ".to_string()
    } else {
        raw.to_string()
    }
}

fn normalize_event_key(ev: &KeyEvent) -> Option<String> {
    if ev.alt || ev.key.is_empty() {
        return None;
    }
    if ev.ctrl {
        if !ev.shift && ev.key.len() == 1 {
            return Some(format!("C-{}", ev.key.to_ascii_lowercase()));
        }
        return None;
    }
    if ev.shift && ev.key.len() == 1 {
        let ch = ev.key.chars().next()?;
        if ch.is_ascii_lowercase() {
            return Some(ch.to_ascii_uppercase().to_string());
        }
    }
    Some(ev.key.clone())
}

fn single_ascii_digit(k: &str) -> Option<usize> {
    if k.len() == 1 {
        let b = k.as_bytes()[0];
        if b.is_ascii_digit() {
            return Some((b - b'0') as usize);
        }
    }
    None
}

fn next_aspect_preset(current: AspectPreset) -> AspectPreset {
    match current {
        AspectPreset::Free => AspectPreset::Original,
        AspectPreset::Original => AspectPreset::Ratio4x5,
        AspectPreset::Ratio4x5 => AspectPreset::Ratio1x1,
        AspectPreset::Ratio1x1 => AspectPreset::Ratio3x2,
        AspectPreset::Ratio3x2 => AspectPreset::Ratio16x9,
        AspectPreset::Ratio16x9 => AspectPreset::Free,
    }
}

fn parse_keymap_action(raw: &str) -> Option<Action> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with(':') {
        return KeyRouter::parse_command(trimmed).ok();
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "next" | "move_next" => Some(Action::MoveNext(1)),
        "prev" | "previous" | "move_prev" => Some(Action::MovePrev(1)),
        "up" | "move_up" => Some(Action::MoveUp(1)),
        "down" | "move_down" => Some(Action::MoveDown(1)),
        "first" | "jump_first" => Some(Action::JumpFirst),
        "last" | "jump_last" => Some(Action::JumpLast),
        "keep" => Some(Action::SetMark(Mark::Keep)),
        "reject" => Some(Action::SetMark(Mark::Reject)),
        "trash" => Some(Action::SetMark(Mark::Trash)),
        "unmark" | "unmarked" => Some(Action::SetMark(Mark::Unmarked)),
        "zoom" | "toggle_zoom" => Some(Action::ToggleZoom),
        "grid" | "toggle_grid" => Some(Action::ToggleGrid),
        "sidebar" | "toggle_sidebar" => Some(Action::ToggleSidebar),
        "edit" | "enter_edit" => Some(Action::EnterEdit),
        "command" | "enter_command" => Some(Action::EnterCommand),
        "help" | "toggle_help" => Some(Action::ToggleHelp),
        "rotate_cw" => Some(Action::RotateCw),
        "rotate_ccw" => Some(Action::RotateCcw),
        "flip_aspect" => Some(Action::FlipAspect),
        "reset" | "reset_edits" => Some(Action::ResetEdits),
        "execute" | "exec" => Some(Action::Execute),
        "reload" => Some(Action::Reload),
        "quit" => Some(Action::Quit),
        _ => KeyRouter::parse_command(trimmed).ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: &str) -> KeyEvent {
        KeyEvent {
            key: k.to_string(),
            ctrl: false,
            shift: false,
            alt: false,
        }
    }

    fn shift(k: &str) -> KeyEvent {
        KeyEvent {
            key: k.to_string(),
            ctrl: false,
            shift: true,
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

    #[test]
    fn vi_navigation_counts_and_gg_g() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(r.handle_key(key("l")), vec![Action::MoveNext(1)]);
        assert_eq!(r.handle_key(key("h")), vec![Action::MovePrev(1)]);
        assert_eq!(r.handle_key(key("j")), vec![Action::MoveDown(1)]);
        assert_eq!(r.handle_key(key("k")), vec![Action::MoveUp(1)]);
        assert_eq!(r.handle_key(key("Right")), vec![Action::MoveNext(1)]);
        assert_eq!(r.handle_key(key("Left")), vec![Action::MovePrev(1)]);
        assert_eq!(r.handle_key(key("Up")), vec![Action::MoveUp(1)]);
        assert_eq!(r.handle_key(key("Down")), vec![Action::MoveDown(1)]);
        assert!(r.handle_key(key("5")).is_empty());
        assert_eq!(r.pending_sequence(), "5");
        assert_eq!(r.handle_key(key("l")), vec![Action::MoveNext(5)]);
        assert_eq!(r.pending_sequence(), "");
        assert!(r.handle_key(key("1")).is_empty());
        assert!(r.handle_key(key("0")).is_empty());
        assert_eq!(r.pending_sequence(), "10");
        assert_eq!(r.handle_key(key("Up")), vec![Action::MoveUp(10)]);
        assert!(r.handle_key(key("g")).is_empty());
        assert_eq!(r.pending_sequence(), "g");
        assert_eq!(r.handle_key(key("g")), vec![Action::JumpFirst]);
        assert_eq!(r.pending_sequence(), "");
        assert_eq!(r.handle_key(shift("G")), vec![Action::JumpLast]);
    }

    #[test]
    fn leader_and_localleader_chords_and_custom_leader() {
        let mut ux = UxConfig::default();
        ux.leader = " ".into();
        ux.localleader = ",".into();
        let mut r = KeyRouter::new(&ux);
        assert!(r.handle_key(key(" ")).is_empty());
        assert_eq!(r.pending_sequence(), "<leader>");
        assert_eq!(r.handle_key(key("x")), vec![Action::Execute]);
        assert_eq!(r.pending_sequence(), "");

        assert!(r.handle_key(key(",")).is_empty());
        assert_eq!(r.pending_sequence(), "<localleader>");
        assert_eq!(r.handle_key(key("e")), vec![Action::EnterEdit]);
        assert_eq!(r.mode(), Mode::Edit);
        assert_eq!(r.handle_key(key("Escape")), vec![Action::ExitToNormal]);
        assert_eq!(r.mode(), Mode::Normal);

        // Custom leader and all filter chords
        let mut custom = UxConfig::default();
        custom.leader = ";".into();
        custom.localleader = "\\".into();
        let mut r2 = KeyRouter::new(&custom);
        for (ch, expected) in [
            ("a", Filter::All),
            ("u", Filter::Unhandled),
            ("k", Filter::Kept),
            ("r", Filter::Rejected),
            ("t", Filter::Trash),
        ] {
            assert!(r2.handle_key(key(";")).is_empty());
            assert_eq!(r2.pending_sequence(), "<leader>");
            assert!(r2.handle_key(key("f")).is_empty());
            assert_eq!(r2.pending_sequence(), "<leader>f");
            assert_eq!(
                r2.handle_key(key(ch)),
                vec![Action::SetFilter(expected)]
            );
            assert_eq!(r2.pending_sequence(), "");
        }

        assert!(r2.handle_key(key(";")).is_empty());
        assert_eq!(r2.handle_key(key("s")), vec![Action::ToggleSidebar]);

        assert!(r2.handle_key(key(";")).is_empty());
        assert_eq!(r2.handle_key(key("r")), vec![Action::Reload]);

        assert!(r2.handle_key(key("\\")).is_empty());
        assert_eq!(r2.handle_key(key("e")), vec![Action::EnterEdit]);
    }

    #[test]
    fn command_line_mode_parses_execute_filter_open_quit_and_esc_cancels() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(r.handle_key(key(":")), vec![Action::EnterCommand]);
        assert_eq!(r.mode(), Mode::Command);
        for ch in ["e", "x", "e", "c", "u", "t", "e"] {
            assert!(r.handle_key(key(ch)).is_empty());
        }
        assert_eq!(r.command_buffer(), "execute");
        assert_eq!(r.handle_key(key("Enter")), vec![Action::Execute]);
        assert_eq!(r.mode(), Mode::Normal);
        assert_eq!(r.command_buffer(), "");

        // Esc cancels command mode without executing
        assert_eq!(r.handle_key(key(":")), vec![Action::EnterCommand]);
        r.handle_key(key("q"));
        r.handle_key(key("x"));
        r.handle_key(key("Backspace"));
        assert_eq!(r.command_buffer(), "q");
        assert_eq!(r.handle_key(key("Escape")), vec![Action::ExitToNormal]);
        assert_eq!(r.mode(), Mode::Normal);
        assert_eq!(r.command_buffer(), "");

        // Invalid command returns StatusMessage and returns to Normal
        assert_eq!(r.handle_key(key(":")), vec![Action::EnterCommand]);
        for ch in ["b", "o", "g", "u", "s"] {
            r.handle_key(key(ch));
        }
        assert_eq!(
            r.handle_key(key("Enter")),
            vec![Action::StatusMessage("Unknown command: bogus".to_string())]
        );
        assert_eq!(r.mode(), Mode::Normal);

        assert_eq!(KeyRouter::parse_command("w"), Ok(Action::Execute));
        assert_eq!(KeyRouter::parse_command("exec"), Ok(Action::Execute));
        assert_eq!(KeyRouter::parse_command("execute"), Ok(Action::Execute));
        assert_eq!(KeyRouter::parse_command("q"), Ok(Action::Quit));
        assert_eq!(KeyRouter::parse_command("quit"), Ok(Action::Quit));
        assert_eq!(KeyRouter::parse_command("reload"), Ok(Action::Reload));
        assert_eq!(
            KeyRouter::parse_command("filter all"),
            Ok(Action::SetFilter(Filter::All))
        );
        assert_eq!(
            KeyRouter::parse_command("filter unhandled"),
            Ok(Action::SetFilter(Filter::Unhandled))
        );
        assert_eq!(
            KeyRouter::parse_command("filter kept"),
            Ok(Action::SetFilter(Filter::Kept))
        );
        assert_eq!(
            KeyRouter::parse_command("filter rejected"),
            Ok(Action::SetFilter(Filter::Rejected))
        );
        assert_eq!(
            KeyRouter::parse_command("filter trash"),
            Ok(Action::SetFilter(Filter::Trash))
        );
        assert_eq!(
            KeyRouter::parse_command("open /tmp/a"),
            Ok(Action::OpenPath(PathBuf::from("/tmp/a")))
        );
        assert!(KeyRouter::parse_command("open").is_err());
        assert!(KeyRouter::parse_command("filter unknown").is_err());
        assert!(KeyRouter::parse_command("bogus").is_err());
    }

    #[test]
    fn normal_mode_marks_toggles_and_esc_clearing() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(r.handle_key(key("a")), vec![Action::SetMark(Mark::Keep)]);
        assert_eq!(r.handle_key(key("p")), vec![Action::SetMark(Mark::Keep)]);
        assert_eq!(r.handle_key(key("x")), vec![Action::SetMark(Mark::Reject)]);
        assert_eq!(r.handle_key(key("d")), vec![Action::SetMark(Mark::Trash)]);
        assert_eq!(
            r.handle_key(key("u")),
            vec![Action::SetMark(Mark::Unmarked)]
        );
        assert_eq!(r.handle_key(key("z")), vec![Action::ToggleZoom]);
        assert_eq!(r.handle_key(key("v")), vec![Action::ToggleGrid]);
        assert_eq!(r.handle_key(key("s")), vec![Action::ToggleSidebar]);
        assert_eq!(r.handle_key(key("?")), vec![Action::ToggleHelp]);
        assert_eq!(
            KeyRouter::parse_command("sidebar"),
            Ok(Action::ToggleSidebar)
        );
        assert!(KeyRouter::parse_command("sidebar extra").is_err());

        // Esc clears pending sequence without emitting ExitToNormal
        assert!(r.handle_key(key("g")).is_empty());
        assert_eq!(r.pending_sequence(), "g");
        assert!(r.handle_key(key("Escape")).is_empty());
        assert_eq!(r.pending_sequence(), "");

        // Unknown chord clears pending sequence cleanly
        assert!(r.handle_key(key(" ")).is_empty());
        assert!(r.handle_key(key("z")).is_empty());
        assert_eq!(r.pending_sequence(), "");

        // Esc when nothing is pending emits ExitToNormal (e.g. exit zoom/help)
        assert_eq!(r.handle_key(key("Escape")), vec![Action::ExitToNormal]);

        // Ctrl/Alt modifiers do not trigger plain single-key bindings
        assert!(r.handle_key(ctrl("x")).is_empty());

        // Ctrl+d / Ctrl+u / Ctrl+w emit PageDown / PageUp / SwitchFocus in Normal mode
        assert_eq!(r.handle_key(ctrl("d")), vec![Action::PageDown]);
        assert_eq!(r.handle_key(ctrl("u")), vec![Action::PageUp]);
        assert_eq!(r.handle_key(ctrl("w")), vec![Action::SwitchFocus]);

        // Ctrl chords do not leak into Command mode buffer
        assert_eq!(r.handle_key(key(":")), vec![Action::EnterCommand]);
        assert!(r.handle_key(ctrl("d")).is_empty());
        assert!(r.handle_key(ctrl("u")).is_empty());
        assert!(r.handle_key(ctrl("w")).is_empty());
        assert_eq!(r.command_buffer(), "");
        assert_eq!(r.handle_key(key("Escape")), vec![Action::ExitToNormal]);
    }

    #[test]
    fn edit_mode_transforms_exposure_straighten_aspect_and_reset() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(r.handle_key(key("e")), vec![Action::EnterEdit]);
        assert_eq!(r.mode(), Mode::Edit);

        assert_eq!(r.handle_key(key("r")), vec![Action::RotateCw]);
        assert_eq!(r.handle_key(shift("R")), vec![Action::RotateCcw]);
        assert_eq!(r.handle_key(key("+")), vec![Action::AdjustExposure(0.1)]);
        assert_eq!(r.handle_key(key("-")), vec![Action::AdjustExposure(-0.1)]);
        assert_eq!(
            r.handle_key(key("]")),
            vec![Action::AdjustStraighten(0.5)]
        );
        assert_eq!(
            r.handle_key(key("[")),
            vec![Action::AdjustStraighten(-0.5)]
        );
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Original)]
        );
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Ratio4x5)]
        );
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Ratio1x1)]
        );
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Ratio3x2)]
        );
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Ratio16x9)]
        );
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Free)]
        );
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Original)]
        );
        assert_eq!(r.handle_key(key("f")), vec![Action::FlipAspect]);
        assert_eq!(r.handle_key(key("0")), vec![Action::ResetEdits]);
        assert_eq!(
            r.handle_key(key("c")),
            vec![Action::SetAspect(AspectPreset::Original)]
        );
        assert_eq!(r.handle_key(key("Escape")), vec![Action::ExitToNormal]);
        assert_eq!(r.mode(), Mode::Normal);
    }

    #[test]
    fn cheatsheet_and_ux_keymap_override() {
        let mut ux = UxConfig::default();
        ux.keymap.insert("n".to_string(), "next".to_string());
        ux.keymap
            .insert("<leader>q".to_string(), ":quit".to_string());
        let mut r = KeyRouter::new(&ux);
        assert_eq!(r.handle_key(key("n")), vec![Action::MoveNext(1)]);
        assert!(r.handle_key(key("3")).is_empty());
        assert_eq!(r.handle_key(key("n")), vec![Action::MoveNext(3)]);
        assert!(r.handle_key(key(" ")).is_empty());
        assert_eq!(r.handle_key(key("q")), vec![Action::Quit]);
        assert!(!r.cheatsheet_entries().is_empty());
    }
}
