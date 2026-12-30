use std::collections::BTreeMap;

use crate::config::UxConfig;
use crate::model::Mark;

pub use crate::ui::command::{
    Action, COMMANDS, CommandSpec, Filter, GalleryTarget, VariantAction, command_requires_arg,
    complete_command, parse_command,
};

/// Active modal interaction state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    #[default]
    Normal,
    Crop,
    Command,
}

/// Thin egui-independent key event for pure unit testing and routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: String,
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

/// Dynamic row rendered in the `?` keyboard & command cheatsheet modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheatsheetEntry {
    pub section: String,
    pub keys: String,
    pub command: String,
    pub description: String,
}

/// Pure Vi/Vim/Neovim modal keymap and `:` command-line router.
#[derive(Debug, Clone)]
pub struct KeyRouter {
    command_buffer: String,
    pending_sequence: String,
    count: Option<usize>,
    chord: Vec<String>,
    leader: String,
    localleader: String,
    normal_bindings: BTreeMap<Vec<String>, Action>,
    crop_bindings: BTreeMap<Vec<String>, Action>,
    warnings: Vec<String>,
    completion_candidates: Vec<String>,
    completion_index: usize,
}

impl KeyRouter {
    /// Creates a new key router configured from `[ux]` preferences.
    pub fn new(ux: &UxConfig) -> Self {
        let leader = normalize_leader_key(&ux.leader);
        let localleader = normalize_leader_key(&ux.localleader);
        let mut warnings = Vec::new();

        let mut normal_bindings = default_normal_bindings(&leader, &localleader);
        apply_keymap_overrides(
            &mut normal_bindings,
            &ux.keymap,
            &leader,
            &localleader,
            "ux.keymap",
            &mut warnings,
        );

        let mut crop_bindings = default_crop_bindings();
        apply_keymap_overrides(
            &mut crop_bindings,
            &ux.crop_keymap,
            &leader,
            &localleader,
            "ux.crop_keymap",
            &mut warnings,
        );

        Self {
            command_buffer: String::new(),
            pending_sequence: String::new(),
            count: None,
            chord: Vec::new(),
            leader,
            localleader,
            normal_bindings,
            crop_bindings,
            warnings,
            completion_candidates: Vec::new(),
            completion_index: 0,
        }
    }

    /// Returns the current `:` command-line input buffer.
    pub fn command_buffer(&self) -> &str {
        &self.command_buffer
    }

    /// Returns the pending multi-key sequence or count prefix for status bar display.
    pub fn pending_sequence(&self) -> &str {
        &self.pending_sequence
    }

    /// Returns non-fatal keymap configuration warnings encountered while loading overrides.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Returns `true` if `mode` has a `C-<ch>` binding or prefix for `ch`.
    pub fn wants_ctrl_key(&self, mode: Mode, ch: char) -> bool {
        let token = format!("C-{}", ch.to_ascii_lowercase());
        self.wants_key_token(mode, token)
    }

    /// Returns `true` if `mode` has a `C-S-<ch>` binding or prefix for `ch`.
    pub fn wants_ctrl_shift_key(&self, mode: Mode, ch: char) -> bool {
        let token = format!("C-S-{}", ch.to_ascii_lowercase());
        self.wants_key_token(mode, token)
    }

    fn wants_key_token(&self, mode: Mode, token: String) -> bool {
        let table = match mode {
            Mode::Normal => &self.normal_bindings,
            Mode::Crop => &self.crop_bindings,
            Mode::Command => return false,
        };
        if self.chord.is_empty() {
            let seq = [token];
            table.contains_key(seq.as_slice()) || has_prefix(table, &seq)
        } else {
            let mut seq = self.chord.clone();
            seq.push(token);
            table.contains_key(&seq) || has_prefix(table, &seq)
        }
    }

    /// Clears any pending chord, count, command buffer, and completion state.
    pub fn clear_pending_input(&mut self) {
        self.command_buffer.clear();
        self.pending_sequence.clear();
        self.count = None;
        self.chord.clear();
        self.completion_candidates.clear();
        self.completion_index = 0;
    }

    /// Reloads leader keys and keymap overrides from `ux`.
    pub fn reload_ux(&mut self, ux: &UxConfig) {
        *self = Self::new(ux);
    }

    /// Processes one key event in `mode` and returns zero or more semantic actions.
    pub fn handle_key(&mut self, mode: Mode, ev: KeyEvent) -> Vec<Action> {
        let Some(k) = normalize_event_key(&ev) else {
            return Vec::new();
        };

        match mode {
            Mode::Normal => self.handle_table_key(&k, false),
            Mode::Crop => self.handle_table_key(&k, true),
            Mode::Command => self.handle_command(&k),
        }
    }

    /// Parses a `:` command-line string into an `Action` or user-facing error message.
    pub fn parse_command(cmd: &str) -> Result<Action, String> {
        parse_command(cmd)
    }

    /// Builds a dynamic cheatsheet reflecting active Normal/Crop bindings, overrides, and commands.
    pub fn cheatsheet_entries(&self) -> Vec<CheatsheetEntry> {
        let mut out = Vec::new();

        // Collect Normal, Sidebar, and Leader bindings grouped by (section, command).
        let mut normal_groups: Vec<(String, Vec<String>, String, String)> = Vec::new();
        for (seq, action) in &self.normal_bindings {
            let section = classify_normal_section(seq, action, &self.leader, &self.localleader);
            let key_label = format_key_sequence(seq, &self.leader, &self.localleader);
            let cmd = action.canonical_command();
            let desc = action.description().to_string();
            if let Some((_, keys, _, _)) = normal_groups
                .iter_mut()
                .find(|(s, _, c, _)| s == section && c == &cmd)
            {
                keys.push(key_label);
            } else {
                normal_groups.push((section.to_string(), vec![key_label], cmd, desc));
            }
        }

        for section_name in ["Normal", "Sidebar", "Leader"] {
            if section_name == "Normal" {
                out.push(CheatsheetEntry {
                    section: "Normal".to_string(),
                    keys: "[count]<motion>".to_string(),
                    command: ":next [N]".to_string(),
                    description: "Repeat motion N times (also scales zoom pan)".to_string(),
                });
            }
            for (section, keys, command, description) in &normal_groups {
                if section == section_name {
                    out.push(CheatsheetEntry {
                        section: section.clone(),
                        keys: keys.join(" / "),
                        command: command.clone(),
                        description: description.clone(),
                    });
                }
            }
        }

        // Collect Crop bindings grouped by command.
        let mut crop_groups: Vec<(Vec<String>, String, String)> = Vec::new();
        for (seq, action) in &self.crop_bindings {
            let key_label = format_key_sequence(seq, &self.leader, &self.localleader);
            let cmd = action.canonical_command();
            let desc = action.description().to_string();
            if let Some((keys, _, _)) = crop_groups.iter_mut().find(|(_, c, _)| c == &cmd) {
                keys.push(key_label);
            } else {
                crop_groups.push((vec![key_label], cmd, desc));
            }
        }
        for (keys, command, description) in crop_groups {
            out.push(CheatsheetEntry {
                section: "Crop".to_string(),
                keys: keys.join(" / "),
                command,
                description,
            });
        }

        // Include interactive command reference from the canonical registry.
        for spec in COMMANDS {
            let aliases = if spec.aliases.is_empty() {
                String::new()
            } else {
                format!("aliases: {}", spec.aliases.join(", "))
            };
            out.push(CheatsheetEntry {
                section: "Commands".to_string(),
                keys: aliases,
                command: spec.usage.to_string(),
                description: spec.description.to_string(),
            });
        }

        out
    }

    fn handle_table_key(&mut self, k: &str, is_crop: bool) -> Vec<Action> {
        if k == "Escape" && (self.count.is_some() || !self.chord.is_empty()) {
            self.clear_pending();
            return Vec::new();
        }

        if !is_crop && self.chord.is_empty() {
            let single = [k.to_string()];
            if !self.normal_bindings.contains_key(single.as_slice())
                && !has_prefix(&self.normal_bindings, &single)
                && let Some(digit) = single_ascii_digit(k)
                && (digit != 0 || self.count.is_some())
            {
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

        let mut candidate = self.chord.clone();
        candidate.push(k.to_string());

        let exact = if is_crop {
            self.crop_bindings.get(&candidate).cloned()
        } else {
            self.normal_bindings.get(&candidate).cloned()
        };

        if let Some(action) = exact {
            let count = if is_crop { 1 } else { self.take_count() };
            self.clear_pending();
            return vec![self.finalize_action(action, count)];
        }

        let is_prefix = if is_crop {
            has_prefix(&self.crop_bindings, &candidate)
        } else {
            has_prefix(&self.normal_bindings, &candidate)
        };

        if is_prefix {
            self.chord = candidate;
            self.refresh_pending();
            return Vec::new();
        }

        self.clear_pending();
        Vec::new()
    }

    fn handle_command(&mut self, k: &str) -> Vec<Action> {
        if k != "Tab" {
            self.completion_candidates.clear();
            self.completion_index = 0;
        }

        match k {
            "Escape" => {
                self.command_buffer.clear();
                vec![Action::ExitToNormal]
            }
            "Enter" => {
                let raw = std::mem::take(&mut self.command_buffer);
                if raw.trim().is_empty() {
                    return vec![Action::ExitToNormal];
                }
                match Self::parse_command(&raw) {
                    Ok(action) => vec![self.finalize_action(action, 1)],
                    Err(msg) => vec![Action::StatusMessage(msg)],
                }
            }
            "Backspace" => {
                self.command_buffer.pop();
                Vec::new()
            }
            "Tab" => {
                self.apply_command_completion();
                Vec::new()
            }
            _ if k.chars().count() == 1 => {
                self.command_buffer.push_str(k);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn apply_command_completion(&mut self) {
        if self.completion_candidates.is_empty() {
            let candidates = complete_command(&self.command_buffer);
            if candidates.is_empty() {
                return;
            }
            if candidates.len() == 1 {
                let mut completed = candidates[0].clone();
                if !completed.contains(' ') && command_requires_arg(&completed) {
                    completed.push(' ');
                }
                self.command_buffer = completed;
                return;
            }
            let lcp = longest_common_prefix(&candidates);
            self.completion_candidates = candidates;
            self.completion_index = 0;
            if lcp.len() > self.command_buffer.len() {
                self.command_buffer = lcp;
            } else {
                self.command_buffer = self.completion_candidates[0].clone();
            }
        } else {
            self.completion_index = (self.completion_index + 1) % self.completion_candidates.len();
            self.command_buffer = self.completion_candidates[self.completion_index].clone();
        }
    }

    fn finalize_action(&mut self, action: Action, count: usize) -> Action {
        match action {
            Action::MoveNext(base) => Action::MoveNext(base.saturating_mul(count.max(1))),
            Action::MovePrev(base) => Action::MovePrev(base.saturating_mul(count.max(1))),
            Action::MoveUp(base) => Action::MoveUp(base.saturating_mul(count.max(1))),
            Action::MoveDown(base) => Action::MoveDown(base.saturating_mul(count.max(1))),
            Action::Undo(base) => Action::Undo(base.saturating_mul(count.max(1))),
            Action::Redo(base) => Action::Redo(base.saturating_mul(count.max(1))),
            Action::EnterCommand => {
                self.command_buffer.clear();
                self.completion_candidates.clear();
                self.completion_index = 0;
                Action::EnterCommand
            }
            other => other,
        }
    }

    fn take_count(&mut self) -> usize {
        self.count.take().unwrap_or(1)
    }

    fn clear_pending(&mut self) {
        self.count = None;
        self.chord.clear();
        self.pending_sequence.clear();
        self.completion_candidates.clear();
        self.completion_index = 0;
    }

    fn refresh_pending(&mut self) {
        self.pending_sequence.clear();
        if let Some(c) = self.count {
            self.pending_sequence.push_str(&c.to_string());
        }
        for step in &self.chord {
            self.pending_sequence.push_str(&format_pending_token(
                step,
                &self.leader,
                &self.localleader,
            ));
        }
    }
}

/// Parses a human-readable keybinding sequence (e.g. `"gg"`, `"<leader>fk"`, `"<C-d>"`, `"<Tab>"`)
/// into normalized `KeyEvent` key tokens.
pub fn parse_key_sequence(
    raw: &str,
    leader: &str,
    localleader: &str,
) -> Result<Vec<String>, String> {
    if raw.is_empty() {
        return Err("Empty key sequence".to_string());
    }

    let mut out = Vec::new();
    let mut rest = raw;
    while !rest.is_empty() {
        if let Some(after_lt) = rest.strip_prefix('<') {
            let Some(end) = after_lt.find('>') else {
                return Err(format!("Unclosed '<' in key sequence: {raw}"));
            };
            let inner = &after_lt[..end];
            let lower = inner.to_ascii_lowercase();
            let token = match lower.as_str() {
                "leader" => {
                    if leader.is_empty() {
                        return Err("<leader> is disabled (empty)".to_string());
                    }
                    leader.to_string()
                }
                "localleader" => {
                    if localleader.is_empty() {
                        return Err("<localleader> is disabled (empty)".to_string());
                    }
                    localleader.to_string()
                }
                "space" => " ".to_string(),
                "cr" | "enter" => "Enter".to_string(),
                "esc" | "escape" => "Escape".to_string(),
                "tab" => "Tab".to_string(),
                "bs" | "backspace" => "Backspace".to_string(),
                "left" => "Left".to_string(),
                "right" => "Right".to_string(),
                "up" => "Up".to_string(),
                "down" => "Down".to_string(),
                _ => {
                    if let Some(cs_arg) = lower
                        .strip_prefix("c-s-")
                        .or_else(|| lower.strip_prefix("ctrl-shift-"))
                        .or_else(|| lower.strip_prefix("s-c-"))
                        .or_else(|| lower.strip_prefix("shift-ctrl-"))
                    {
                        let mut chars = cs_arg.chars();
                        let Some(ch) = chars.next() else {
                            return Err(format!("Invalid Ctrl+Shift key token: <{inner}>"));
                        };
                        if chars.next().is_some() || !ch.is_ascii() || ch.is_whitespace() {
                            return Err(format!("Invalid Ctrl+Shift key token: <{inner}>"));
                        }
                        format!("C-S-{}", ch.to_ascii_lowercase())
                    } else if let Some(ctrl_arg) = lower
                        .strip_prefix("c-")
                        .or_else(|| lower.strip_prefix("ctrl-"))
                    {
                        let mut chars = ctrl_arg.chars();
                        let Some(ch) = chars.next() else {
                            return Err(format!("Invalid Ctrl key token: <{inner}>"));
                        };
                        if chars.next().is_some() || !ch.is_ascii() || ch.is_whitespace() {
                            return Err(format!("Invalid Ctrl key token: <{inner}>"));
                        }
                        format!("C-{}", ch.to_ascii_lowercase())
                    } else {
                        return Err(format!("Unknown key token: <{inner}>"));
                    }
                }
            };
            out.push(token);
            rest = &after_lt[end + 1..];
        } else if let Some(after_cs) = rest.strip_prefix("C-S-")
            && let Some(ch) = after_cs.chars().next()
            && ch.is_ascii()
            && !ch.is_whitespace()
        {
            out.push(format!("C-S-{}", ch.to_ascii_lowercase()));
            rest = &after_cs[ch.len_utf8()..];
        } else if let Some(after_c) = rest.strip_prefix("C-")
            && let Some(ch) = after_c.chars().next()
            && ch.is_ascii()
            && !ch.is_whitespace()
        {
            out.push(format!("C-{}", ch.to_ascii_lowercase()));
            rest = &after_c[ch.len_utf8()..];
        } else {
            let ch = rest.chars().next().unwrap();
            out.push(ch.to_string());
            rest = &rest[ch.len_utf8()..];
        }
    }

    if out.is_empty() {
        Err("Empty key sequence".to_string())
    } else {
        Ok(out)
    }
}

fn default_normal_bindings(leader: &str, localleader: &str) -> BTreeMap<Vec<String>, Action> {
    let mut map = BTreeMap::new();
    let mut bind = |keys: &[&str], action: Action| {
        map.insert(keys.iter().map(|s| (*s).to_string()).collect(), action);
    };

    bind(&["Escape"], Action::ExitToNormal);
    bind(&["l"], Action::MoveNext(1));
    bind(&["Right"], Action::MoveNext(1));
    bind(&["h"], Action::MovePrev(1));
    bind(&["Left"], Action::MovePrev(1));
    bind(&["k"], Action::MoveUp(1));
    bind(&["Up"], Action::MoveUp(1));
    bind(&["j"], Action::MoveDown(1));
    bind(&["Down"], Action::MoveDown(1));
    bind(&["g", "g"], Action::JumpFirst);
    bind(&["G"], Action::JumpLast);
    bind(&["C-d"], Action::PageDown);
    bind(&["C-u"], Action::PageUp);
    bind(&["C-w"], Action::SwitchFocus);
    bind(&["Tab"], Action::ToggleSidebarFocus);
    bind(&["Enter"], Action::Confirm);
    bind(&["a"], Action::SetMark(Mark::Keep));
    bind(&["p"], Action::SetMark(Mark::Keep));
    bind(&["x"], Action::SetMark(Mark::Reject));
    bind(&["d"], Action::SetMark(Mark::Trash));
    bind(&["U"], Action::SetMark(Mark::Unmarked));
    bind(&["u"], Action::Undo(1));
    bind(&["C-r"], Action::Redo(1));
    bind(&["C-z"], Action::Undo(1));
    bind(&["C-S-z"], Action::Redo(1));
    bind(&["m"], Action::ToggleSelect);
    bind(&["V"], Action::ToggleSelectRange);
    bind(&["M"], Action::ClearSelection);
    bind(&["z"], Action::ToggleZoom);
    bind(&["v"], Action::ToggleGrid);
    bind(&["H"], Action::ToggleHistogram);
    bind(&["s"], Action::ToggleSidebar);
    bind(&["c"], Action::EnterCrop);
    bind(&["r"], Action::RotateCw);
    bind(&["R"], Action::RotateCcw);
    bind(&["+"], Action::AdjustExposure(0.1));
    bind(&["-"], Action::AdjustExposure(-0.1));
    bind(&["b"], Action::AdjustBlackPoint(2));
    bind(&["B"], Action::AdjustBlackPoint(-2));
    bind(&["w"], Action::AdjustWhitePoint(-2));
    bind(&["W"], Action::AdjustWhitePoint(2));
    bind(&["A"], Action::AutoLevels);
    bind(&["["], Action::AdjustStraighten(-0.5));
    bind(&["]"], Action::AdjustStraighten(0.5));
    bind(&[":"], Action::EnterCommand);
    bind(&["?"], Action::ToggleHelp);
    bind(&["/"], Action::JumpShoot(None));

    if !leader.is_empty() {
        bind(&[leader, "x"], Action::Execute);
        bind(&[leader, "s"], Action::ToggleSidebar);
        bind(&[leader, "r"], Action::Reload);
        bind(&[leader, "g"], Action::SwitchGallery(GalleryTarget::Next));
        bind(&[leader, "G"], Action::SwitchGallery(GalleryTarget::Prev));
        bind(
            &[leader, "v", "d"],
            Action::Variant(VariantAction::Duplicate),
        );
        bind(
            &[leader, "v", "o"],
            Action::Variant(VariantAction::NewFromOriginal),
        );
        bind(&[leader, "v", "x"], Action::Variant(VariantAction::Delete));
        bind(&[leader, "f", "a"], Action::SetFilter(Filter::All));
        bind(&[leader, "f", "u"], Action::SetFilter(Filter::Unhandled));
        bind(&[leader, "f", "k"], Action::SetFilter(Filter::Kept));
        bind(&[leader, "f", "r"], Action::SetFilter(Filter::Rejected));
        bind(&[leader, "f", "t"], Action::SetFilter(Filter::Trash));
    }

    if !localleader.is_empty() {
        bind(&[localleader, "c"], Action::EnterCrop);
        bind(&[localleader, "h"], Action::ToggleHistogramMode);
    }

    map
}

fn default_crop_bindings() -> BTreeMap<Vec<String>, Action> {
    let mut map = BTreeMap::new();
    let mut bind = |keys: &[&str], action: Action| {
        map.insert(keys.iter().map(|s| (*s).to_string()).collect(), action);
    };

    bind(&["Escape"], Action::ExitToNormal);
    bind(&["Enter"], Action::ExitToNormal);
    bind(&["c"], Action::CycleAspect);
    bind(&["f"], Action::FlipAspect);
    bind(&["r"], Action::RotateCw);
    bind(&["R"], Action::RotateCcw);
    bind(&["]"], Action::AdjustStraighten(0.5));
    bind(&["["], Action::AdjustStraighten(-0.5));
    bind(&["+"], Action::AdjustExposure(0.1));
    bind(&["-"], Action::AdjustExposure(-0.1));
    bind(&["b"], Action::AdjustBlackPoint(2));
    bind(&["B"], Action::AdjustBlackPoint(-2));
    bind(&["w"], Action::AdjustWhitePoint(-2));
    bind(&["W"], Action::AdjustWhitePoint(2));
    bind(&["A"], Action::AutoLevels);
    bind(&["H"], Action::ToggleHistogram);
    bind(&["C-z"], Action::Undo(1));
    bind(&["C-S-z"], Action::Redo(1));
    bind(&[":"], Action::EnterCommand);
    bind(&["?"], Action::ToggleHelp);
    bind(&["/"], Action::JumpShoot(None));

    map
}

fn apply_keymap_overrides(
    table: &mut BTreeMap<Vec<String>, Action>,
    overrides: &BTreeMap<String, String>,
    leader: &str,
    localleader: &str,
    section: &str,
    warnings: &mut Vec<String>,
) {
    for (lhs, rhs) in overrides {
        let seq = match parse_key_sequence(lhs, leader, localleader) {
            Ok(seq) => seq,
            Err(err) => {
                let msg = format!("[{section}] invalid key '{lhs}': {err}");
                tracing::warn!("{msg}");
                warnings.push(msg);
                continue;
            }
        };

        let action = if rhs.trim().is_empty() {
            Action::Noop
        } else {
            match parse_command(rhs) {
                Ok(act) => act,
                Err(err) => {
                    let msg = format!("[{section}] invalid command for '{lhs}' ('{rhs}'): {err}");
                    tracing::warn!("{msg}");
                    warnings.push(msg);
                    continue;
                }
            }
        };

        if action == Action::Noop {
            table.remove(&seq);
        } else {
            table.insert(seq, action);
        }
    }
}

fn has_prefix(table: &BTreeMap<Vec<String>, Action>, prefix: &[String]) -> bool {
    table
        .keys()
        .any(|seq| seq.len() > prefix.len() && seq.starts_with(prefix))
}

fn classify_normal_section(
    seq: &[String],
    action: &Action,
    leader: &str,
    localleader: &str,
) -> &'static str {
    if let Some(first) = seq.first()
        && ((!leader.is_empty() && first == leader)
            || (!localleader.is_empty() && first == localleader))
    {
        return "Leader";
    }
    match action {
        Action::ToggleSidebarFocus
        | Action::Confirm
        | Action::OpenSelectedShoot { .. }
        | Action::ShowSidebar
        | Action::HideSidebar
        | Action::JumpShoot(_) => "Sidebar",
        _ => "Normal",
    }
}

fn format_pending_token(tok: &str, leader: &str, localleader: &str) -> String {
    if !leader.is_empty() && tok == leader {
        "<leader>".to_string()
    } else if !localleader.is_empty() && tok == localleader {
        "<localleader>".to_string()
    } else {
        tok.to_string()
    }
}

fn format_display_token(tok: &str, leader: &str, localleader: &str) -> String {
    if !leader.is_empty() && tok == leader {
        "<leader>".to_string()
    } else if !localleader.is_empty() && tok == localleader {
        "<localleader>".to_string()
    } else if tok == " " {
        "Space".to_string()
    } else if let Some(ch) = tok.strip_prefix("C-S-") {
        format!("Ctrl+Shift+{}", ch.to_ascii_uppercase())
    } else if let Some(ch) = tok.strip_prefix("C-") {
        format!("Ctrl+{ch}")
    } else {
        tok.to_string()
    }
}

fn format_key_sequence(seq: &[String], leader: &str, localleader: &str) -> String {
    let mut out = String::new();
    for (idx, tok) in seq.iter().enumerate() {
        let formatted = format_display_token(tok, leader, localleader);
        if idx > 0 && (formatted.starts_with("Ctrl+") || out.ends_with('+')) {
            out.push(' ');
        }
        out.push_str(&formatted);
    }
    out
}

fn longest_common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut prefix = first.clone();
    for item in &items[1..] {
        let common_bytes = prefix
            .char_indices()
            .zip(item.chars())
            .take_while(|((_, a), b)| a == b)
            .last()
            .map_or(0, |((idx, ch), _)| idx + ch.len_utf8());
        prefix.truncate(common_bytes);
    }
    prefix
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
        if ev.key.len() == 1 {
            let prefix = if ev.shift { "C-S-" } else { "C-" };
            return Some(format!("{prefix}{}", ev.key.to_ascii_lowercase()));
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

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::model::AspectPreset;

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

    fn ctrl_shift(k: &str) -> KeyEvent {
        KeyEvent {
            key: k.to_string(),
            ctrl: true,
            shift: true,
            alt: false,
        }
    }

    #[test]
    fn vi_navigation_counts_and_gg_g() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(
            r.handle_key(Mode::Normal, key("l")),
            vec![Action::MoveNext(1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("h")),
            vec![Action::MovePrev(1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("j")),
            vec![Action::MoveDown(1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("k")),
            vec![Action::MoveUp(1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("Right")),
            vec![Action::MoveNext(1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("Left")),
            vec![Action::MovePrev(1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("Up")),
            vec![Action::MoveUp(1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("Down")),
            vec![Action::MoveDown(1)]
        );
        assert!(r.handle_key(Mode::Normal, key("5")).is_empty());
        assert_eq!(r.pending_sequence(), "5");
        assert_eq!(
            r.handle_key(Mode::Normal, key("l")),
            vec![Action::MoveNext(5)]
        );
        assert_eq!(r.pending_sequence(), "");
        assert!(r.handle_key(Mode::Normal, key("1")).is_empty());
        assert!(r.handle_key(Mode::Normal, key("0")).is_empty());
        assert_eq!(r.pending_sequence(), "10");
        assert_eq!(
            r.handle_key(Mode::Normal, key("Up")),
            vec![Action::MoveUp(10)]
        );
        assert!(r.handle_key(Mode::Normal, key("g")).is_empty());
        assert_eq!(r.pending_sequence(), "g");
        assert_eq!(
            r.handle_key(Mode::Normal, key("g")),
            vec![Action::JumpFirst]
        );
        assert_eq!(r.pending_sequence(), "");
        assert_eq!(
            r.handle_key(Mode::Normal, shift("G")),
            vec![Action::JumpLast]
        );
    }

    #[test]
    fn leader_and_localleader_chords_and_custom_leader() {
        let ux = UxConfig {
            leader: " ".into(),
            localleader: ",".into(),
            ..Default::default()
        };
        let mut r = KeyRouter::new(&ux);
        assert!(r.handle_key(Mode::Normal, key(" ")).is_empty());
        assert_eq!(r.pending_sequence(), "<leader>");
        assert_eq!(r.handle_key(Mode::Normal, key("x")), vec![Action::Execute]);
        assert_eq!(r.pending_sequence(), "");

        assert!(r.handle_key(Mode::Normal, key(",")).is_empty());
        assert_eq!(r.pending_sequence(), "<localleader>");
        assert_eq!(
            r.handle_key(Mode::Normal, key("c")),
            vec![Action::EnterCrop]
        );
        assert_eq!(
            r.handle_key(Mode::Crop, key("Escape")),
            vec![Action::ExitToNormal]
        );

        // <localleader>h switches histogram mode directly
        assert!(r.handle_key(Mode::Normal, key(",")).is_empty());
        assert_eq!(
            r.handle_key(Mode::Normal, key("h")),
            vec![Action::ToggleHistogramMode]
        );

        // Custom leader and all filter chords
        let custom = UxConfig {
            leader: ";".into(),
            localleader: "\\".into(),
            ..Default::default()
        };
        let mut r2 = KeyRouter::new(&custom);
        for (ch, expected) in [
            ("a", Filter::All),
            ("u", Filter::Unhandled),
            ("k", Filter::Kept),
            ("r", Filter::Rejected),
            ("t", Filter::Trash),
        ] {
            assert!(r2.handle_key(Mode::Normal, key(";")).is_empty());
            assert_eq!(r2.pending_sequence(), "<leader>");
            assert!(r2.handle_key(Mode::Normal, key("f")).is_empty());
            assert_eq!(r2.pending_sequence(), "<leader>f");
            assert_eq!(
                r2.handle_key(Mode::Normal, key(ch)),
                vec![Action::SetFilter(expected)]
            );
            assert_eq!(r2.pending_sequence(), "");
        }

        assert!(r2.handle_key(Mode::Normal, key(";")).is_empty());
        assert_eq!(
            r2.handle_key(Mode::Normal, key("s")),
            vec![Action::ToggleSidebar]
        );

        assert!(r2.handle_key(Mode::Normal, key(";")).is_empty());
        assert_eq!(r2.handle_key(Mode::Normal, key("r")), vec![Action::Reload]);

        assert!(r2.handle_key(Mode::Normal, key("\\")).is_empty());
        assert_eq!(
            r2.handle_key(Mode::Normal, key("c")),
            vec![Action::EnterCrop]
        );

        // Same leader and localleader still supports <localleader>c
        let same = UxConfig {
            leader: ",".into(),
            localleader: ",".into(),
            ..Default::default()
        };
        let mut r3 = KeyRouter::new(&same);
        assert!(r3.handle_key(Mode::Normal, key(",")).is_empty());
        assert_eq!(
            r3.handle_key(Mode::Normal, key("c")),
            vec![Action::EnterCrop]
        );
    }

    #[test]
    fn command_line_mode_parses_execute_filter_open_quit_and_esc_cancels() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(
            r.handle_key(Mode::Normal, key(":")),
            vec![Action::EnterCommand]
        );
        for ch in ["e", "x", "e", "c", "u", "t", "e"] {
            assert!(r.handle_key(Mode::Command, key(ch)).is_empty());
        }
        assert_eq!(r.command_buffer(), "execute");
        assert_eq!(
            r.handle_key(Mode::Command, key("Enter")),
            vec![Action::Execute]
        );
        assert_eq!(r.command_buffer(), "");

        // Esc cancels command mode without executing
        assert_eq!(
            r.handle_key(Mode::Normal, key(":")),
            vec![Action::EnterCommand]
        );
        r.handle_key(Mode::Command, key("q"));
        r.handle_key(Mode::Command, key("x"));
        r.handle_key(Mode::Command, key("Backspace"));
        assert_eq!(r.command_buffer(), "q");
        assert_eq!(
            r.handle_key(Mode::Command, key("Escape")),
            vec![Action::ExitToNormal]
        );
        assert_eq!(r.command_buffer(), "");

        // Invalid command returns StatusMessage
        assert_eq!(
            r.handle_key(Mode::Normal, key(":")),
            vec![Action::EnterCommand]
        );
        for ch in ["b", "o", "g", "u", "s"] {
            r.handle_key(Mode::Command, key(ch));
        }
        assert_eq!(
            r.handle_key(Mode::Command, key("Enter")),
            vec![Action::StatusMessage("Unknown command: bogus".to_string())]
        );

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
        assert_eq!(
            r.handle_key(Mode::Normal, key("a")),
            vec![Action::SetMark(Mark::Keep)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("p")),
            vec![Action::SetMark(Mark::Keep)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("x")),
            vec![Action::SetMark(Mark::Reject)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("d")),
            vec![Action::SetMark(Mark::Trash)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, shift("U")),
            vec![Action::SetMark(Mark::Unmarked)]
        );
        assert_eq!(r.handle_key(Mode::Normal, key("u")), vec![Action::Undo(1)]);
        assert_eq!(r.handle_key(Mode::Normal, ctrl("r")), vec![Action::Redo(1)]);
        assert_eq!(r.handle_key(Mode::Normal, ctrl("z")), vec![Action::Undo(1)]);
        assert_eq!(
            r.handle_key(Mode::Normal, ctrl_shift("z")),
            vec![Action::Redo(1)]
        );
        assert_eq!(r.handle_key(Mode::Crop, ctrl("z")), vec![Action::Undo(1)]);
        assert_eq!(
            r.handle_key(Mode::Crop, ctrl_shift("z")),
            vec![Action::Redo(1)]
        );
        assert!(r.wants_ctrl_key(Mode::Normal, 'r'));
        assert!(r.wants_ctrl_key(Mode::Normal, 'z'));
        assert!(r.wants_ctrl_shift_key(Mode::Normal, 'z'));
        assert!(r.wants_ctrl_key(Mode::Crop, 'z'));
        assert!(r.wants_ctrl_shift_key(Mode::Crop, 'z'));
        assert!(!r.wants_ctrl_shift_key(Mode::Normal, 'r'));
        assert!(!r.wants_ctrl_shift_key(Mode::Command, 'z'));

        // Vi counts multiply undo/redo
        assert!(r.handle_key(Mode::Normal, key("3")).is_empty());
        assert_eq!(r.handle_key(Mode::Normal, key("u")), vec![Action::Undo(3)]);
        assert!(r.handle_key(Mode::Normal, key("2")).is_empty());
        assert_eq!(r.handle_key(Mode::Normal, ctrl("r")), vec![Action::Redo(2)]);
        assert_eq!(
            r.handle_key(Mode::Normal, key("z")),
            vec![Action::ToggleZoom]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("v")),
            vec![Action::ToggleGrid]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, shift("H")),
            vec![Action::ToggleHistogram]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("s")),
            vec![Action::ToggleSidebar]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("Tab")),
            vec![Action::ToggleSidebarFocus]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("Enter")),
            vec![Action::Confirm]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("?")),
            vec![Action::ToggleHelp]
        );
        assert_eq!(
            KeyRouter::parse_command("sidebar"),
            Ok(Action::ToggleSidebar)
        );
        assert!(KeyRouter::parse_command("sidebar extra").is_err());

        // Esc clears pending sequence without emitting ExitToNormal
        assert!(r.handle_key(Mode::Normal, key("g")).is_empty());
        assert_eq!(r.pending_sequence(), "g");
        assert!(r.handle_key(Mode::Normal, key("Escape")).is_empty());
        assert_eq!(r.pending_sequence(), "");

        // Unknown chord clears pending sequence cleanly
        assert!(r.handle_key(Mode::Normal, key(" ")).is_empty());
        assert!(r.handle_key(Mode::Normal, key("z")).is_empty());
        assert_eq!(r.pending_sequence(), "");

        // Esc when nothing is pending emits ExitToNormal (e.g. exit zoom/help)
        assert_eq!(
            r.handle_key(Mode::Normal, key("Escape")),
            vec![Action::ExitToNormal]
        );

        // Ctrl/Alt modifiers do not trigger plain single-key bindings
        assert!(r.handle_key(Mode::Normal, ctrl("x")).is_empty());

        // Ctrl+d / Ctrl+u / Ctrl+w emit PageDown / PageUp / SwitchFocus in Normal mode
        assert_eq!(
            r.handle_key(Mode::Normal, ctrl("d")),
            vec![Action::PageDown]
        );
        assert_eq!(r.handle_key(Mode::Normal, ctrl("u")), vec![Action::PageUp]);
        assert_eq!(
            r.handle_key(Mode::Normal, ctrl("w")),
            vec![Action::SwitchFocus]
        );
        assert!(r.wants_ctrl_key(Mode::Normal, 'd'));
        assert!(r.wants_ctrl_key(Mode::Normal, 'u'));
        assert!(r.wants_ctrl_key(Mode::Normal, 'w'));
        assert!(!r.wants_ctrl_key(Mode::Normal, 'x'));
        assert!(!r.wants_ctrl_key(Mode::Command, 'd'));

        // Ctrl chords do not leak into Command mode buffer
        assert_eq!(
            r.handle_key(Mode::Normal, key(":")),
            vec![Action::EnterCommand]
        );
        assert!(r.handle_key(Mode::Command, ctrl("d")).is_empty());
        assert!(r.handle_key(Mode::Command, ctrl("u")).is_empty());
        assert!(r.handle_key(Mode::Command, ctrl("w")).is_empty());
        assert_eq!(r.command_buffer(), "");
        assert_eq!(
            r.handle_key(Mode::Command, key("Escape")),
            vec![Action::ExitToNormal]
        );
    }

    #[test]
    fn modeless_normal_edits_and_crop_mode_transforms_work() {
        let mut r = KeyRouter::new(&UxConfig::default());

        // Direct tonal, rotation, and straighten keys work in Normal mode without entering a mode
        assert_eq!(r.handle_key(Mode::Normal, key("r")), vec![Action::RotateCw]);
        assert_eq!(
            r.handle_key(Mode::Normal, shift("R")),
            vec![Action::RotateCcw]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("+")),
            vec![Action::AdjustExposure(0.1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("-")),
            vec![Action::AdjustExposure(-0.1)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("b")),
            vec![Action::AdjustBlackPoint(2)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, shift("B")),
            vec![Action::AdjustBlackPoint(-2)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("w")),
            vec![Action::AdjustWhitePoint(-2)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, shift("W")),
            vec![Action::AdjustWhitePoint(2)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, shift("A")),
            vec![Action::AutoLevels]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("]")),
            vec![Action::AdjustStraighten(0.5)]
        );
        assert_eq!(
            r.handle_key(Mode::Normal, key("[")),
            vec![Action::AdjustStraighten(-0.5)]
        );
        // Bare '0' does nothing so accidental taps never reset edits
        assert!(r.handle_key(Mode::Normal, key("0")).is_empty());

        // 'c' emits EnterCrop in Normal mode and CycleAspect verbatim in Crop mode
        assert_eq!(
            r.handle_key(Mode::Normal, key("c")),
            vec![Action::EnterCrop]
        );
        assert_eq!(
            r.handle_key(Mode::Crop, key("c")),
            vec![Action::CycleAspect]
        );
        assert_eq!(r.handle_key(Mode::Crop, key("f")), vec![Action::FlipAspect]);
        assert_eq!(
            r.handle_key(Mode::Crop, shift("H")),
            vec![Action::ToggleHistogram]
        );
        assert!(r.handle_key(Mode::Crop, key("0")).is_empty());
        assert_eq!(
            r.handle_key(Mode::Crop, key("Enter")),
            vec![Action::ExitToNormal]
        );

        // Esc also emits ExitToNormal in Crop mode
        assert_eq!(
            r.handle_key(Mode::Normal, key("c")),
            vec![Action::EnterCrop]
        );
        assert_eq!(
            r.handle_key(Mode::Crop, key("Escape")),
            vec![Action::ExitToNormal]
        );
    }

    #[test]
    fn parse_key_sequence_handles_special_tokens_ctrl_and_errors() {
        assert_eq!(
            parse_key_sequence("<C-d>", " ", ","),
            Ok(vec!["C-d".to_string()])
        );
        assert_eq!(
            parse_key_sequence("<C-S-z>", " ", ","),
            Ok(vec!["C-S-z".to_string()])
        );
        assert_eq!(
            parse_key_sequence("<Ctrl-Shift-Z>", " ", ","),
            Ok(vec!["C-S-z".to_string()])
        );
        assert_eq!(
            parse_key_sequence("C-S-z", " ", ","),
            Ok(vec!["C-S-z".to_string()])
        );
        assert_eq!(
            parse_key_sequence("<ctrl-W>", " ", ","),
            Ok(vec!["C-w".to_string()])
        );
        assert_eq!(
            parse_key_sequence("<leader>fk", " ", ","),
            Ok(vec![" ".to_string(), "f".to_string(), "k".to_string()])
        );
        assert_eq!(
            parse_key_sequence("<localleader><CR>", " ", ","),
            Ok(vec![",".to_string(), "Enter".to_string()])
        );
        assert_eq!(
            parse_key_sequence("<Tab>", " ", ","),
            Ok(vec!["Tab".to_string()])
        );
        assert_eq!(
            parse_key_sequence("gg", " ", ","),
            Ok(vec!["g".to_string(), "g".to_string()])
        );
        assert!(parse_key_sequence("", " ", ",").is_err());
        assert!(parse_key_sequence("<unknown>", " ", ",").is_err());
        assert!(parse_key_sequence("<C->", " ", ",").is_err());
        assert!(parse_key_sequence("<unclosed", " ", ",").is_err());
    }

    #[test]
    fn ux_keymap_and_edit_keymap_overrides_unbinds_warnings_and_dynamic_cheatsheet() {
        let mut ux = UxConfig::default();
        ux.keymap.insert("n".to_string(), "next".to_string());
        ux.keymap
            .insert("<leader>q".to_string(), ":quit".to_string());
        ux.keymap.insert("<C-n>".to_string(), ":next 5".to_string());
        ux.keymap
            .insert("<C-S-y>".to_string(), ":undo 2".to_string());
        // Unbind default 'd' via "nop" and 'x' via ""
        ux.keymap.insert("d".to_string(), "nop".to_string());
        ux.keymap.insert("x".to_string(), "".to_string());
        // Invalid override produces warning without crashing
        ux.keymap
            .insert("<badtoken>".to_string(), "keep".to_string());
        // Crop mode override
        ux.crop_keymap
            .insert("s".to_string(), "aspect 1:1".to_string());

        let mut r = KeyRouter::new(&ux);
        assert_eq!(r.warnings().len(), 1);
        assert_eq!(
            r.handle_key(Mode::Normal, key("n")),
            vec![Action::MoveNext(1)]
        );
        assert!(r.handle_key(Mode::Normal, key("3")).is_empty());
        assert_eq!(
            r.handle_key(Mode::Normal, key("n")),
            vec![Action::MoveNext(3)]
        );
        assert!(r.handle_key(Mode::Normal, key(" ")).is_empty());
        assert_eq!(r.handle_key(Mode::Normal, key("q")), vec![Action::Quit]);
        assert_eq!(
            r.handle_key(Mode::Normal, ctrl("n")),
            vec![Action::MoveNext(5)]
        );
        assert!(r.wants_ctrl_key(Mode::Normal, 'n'));
        assert_eq!(
            r.handle_key(Mode::Normal, ctrl_shift("y")),
            vec![Action::Undo(2)]
        );
        assert!(r.wants_ctrl_shift_key(Mode::Normal, 'y'));
        assert!(r.handle_key(Mode::Normal, key("d")).is_empty());
        assert!(r.handle_key(Mode::Normal, key("x")).is_empty());

        // Dynamic cheatsheet reflects remaps & unbinds
        let sheet = r.cheatsheet_entries();
        assert!(!sheet.is_empty());
        assert!(
            sheet
                .iter()
                .any(|e| e.section == "Normal" && e.keys == "Ctrl+n" && e.command == ":next 5")
        );
        assert!(sheet.iter().any(|e| {
            e.section == "Normal" && e.keys == "Ctrl+Shift+Y" && e.command == ":undo 2"
        }));
        assert!(
            !sheet
                .iter()
                .any(|e| e.section == "Normal" && e.command == ":trash")
        );
        assert!(
            !sheet
                .iter()
                .any(|e| e.section == "Normal" && e.command == ":reject")
        );

        // Crop mode override works cleanly
        assert_eq!(
            r.handle_key(Mode::Normal, key("c")),
            vec![Action::EnterCrop]
        );
        assert_eq!(
            r.handle_key(Mode::Crop, key("s")),
            vec![Action::SetAspect(AspectPreset::Ratio1x1)]
        );
        assert_eq!(
            r.handle_key(Mode::Crop, key("Escape")),
            vec![Action::ExitToNormal]
        );
    }

    #[test]
    fn command_mode_tab_completes_verbs_and_cycles_arguments() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(
            r.handle_key(Mode::Normal, key(":")),
            vec![Action::EnterCommand]
        );
        for ch in ["f", "i", "l"] {
            r.handle_key(Mode::Command, key(ch));
        }
        // Single match for "fil" -> "filter " (with trailing space because arg is required)
        r.handle_key(Mode::Command, key("Tab"));
        assert_eq!(r.command_buffer(), "filter ");

        // Pressing Tab on "filter " cycles through filter arguments
        r.handle_key(Mode::Command, key("Tab"));
        assert_eq!(r.command_buffer(), "filter all");
        r.handle_key(Mode::Command, key("Tab"));
        assert_eq!(r.command_buffer(), "filter cycle");
        r.handle_key(Mode::Command, key("Tab"));
        assert_eq!(r.command_buffer(), "filter kept");

        // Running the completed command works immediately
        assert_eq!(
            r.handle_key(Mode::Command, key("Enter")),
            vec![Action::SetFilter(Filter::Kept)]
        );
    }

    #[test]
    fn legacy_edit_keymap_config_and_edit_command_aliases_remain_functional() {
        // CR-0002 INV-6 / EDGE-12
        let cfg: crate::config::Config = toml::from_str(
            r#"
[ux.edit_keymap]
s = "aspect 1:1"
"#,
        )
        .unwrap();
        assert_eq!(
            cfg.ux.crop_keymap.get("s").map(String::as_str),
            Some("aspect 1:1")
        );

        assert_eq!(parse_command("edit"), Ok(Action::EnterCrop));
        assert_eq!(parse_command("enter-edit"), Ok(Action::EnterCrop));
        assert_eq!(parse_command("enter_edit"), Ok(Action::EnterCrop));

        let mut r = KeyRouter::new(&cfg.ux);
        assert_eq!(
            r.handle_key(Mode::Normal, key("c")),
            vec![Action::EnterCrop]
        );
        assert_eq!(
            r.handle_key(Mode::Crop, key("s")),
            vec![Action::SetAspect(AspectPreset::Ratio1x1)]
        );
    }

    #[test]
    fn slash_and_jump_command_route_to_jump_shoot() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(
            r.handle_key(Mode::Normal, key("/")),
            vec![Action::JumpShoot(None)]
        );
        assert_eq!(parse_command("jump"), Ok(Action::JumpShoot(None)));
        assert_eq!(
            parse_command("jump 2026 lof"),
            Ok(Action::JumpShoot(Some("2026 lof".into())))
        );
        assert_eq!(
            parse_command("find lofoten"),
            Ok(Action::JumpShoot(Some("lofoten".into())))
        );
        assert_eq!(parse_command("filter-shoots"), Ok(Action::JumpShoot(None)));
    }

    #[test]
    fn leader_g_and_shift_g_switch_read_only_galleries() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(r.handle_key(Mode::Normal, key(" ")), Vec::new());
        assert_eq!(
            r.handle_key(Mode::Normal, key("g")),
            vec![Action::SwitchGallery(GalleryTarget::Next)]
        );
        assert_eq!(r.handle_key(Mode::Normal, key(" ")), Vec::new());
        assert_eq!(
            r.handle_key(
                Mode::Normal,
                KeyEvent {
                    key: "G".to_string(),
                    ctrl: false,
                    shift: true,
                    alt: false,
                }
            ),
            vec![Action::SwitchGallery(GalleryTarget::Prev)]
        );
    }

    #[test]
    fn leader_v_chords_drive_variant_actions() {
        let mut r = KeyRouter::new(&UxConfig::default());
        assert_eq!(r.handle_key(Mode::Normal, key(" ")), Vec::new());
        assert_eq!(r.handle_key(Mode::Normal, key("v")), Vec::new());
        assert_eq!(
            r.handle_key(Mode::Normal, key("d")),
            vec![Action::Variant(VariantAction::Duplicate)]
        );
        assert_eq!(r.handle_key(Mode::Normal, key(" ")), Vec::new());
        assert_eq!(r.handle_key(Mode::Normal, key("v")), Vec::new());
        assert_eq!(
            r.handle_key(Mode::Normal, key("o")),
            vec![Action::Variant(VariantAction::NewFromOriginal)]
        );
        assert_eq!(r.handle_key(Mode::Normal, key(" ")), Vec::new());
        assert_eq!(r.handle_key(Mode::Normal, key("v")), Vec::new());
        assert_eq!(
            r.handle_key(Mode::Normal, key("x")),
            vec![Action::Variant(VariantAction::Delete)]
        );
    }
}
