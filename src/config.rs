use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Top-level `iv` configuration loaded from `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub library_roots: Vec<LibraryRoot>,
    #[serde(default = "default_presets")]
    pub presets: Vec<ExportPreset>,
    #[serde(default)]
    pub ux: UxConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            library_roots: Vec::new(),
            presets: default_presets(),
            ux: UxConfig::default(),
        }
    }
}

/// Named root directory (e.g. a year drive or USB mount) scanned in library mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryRoot {
    pub name: String,
    pub path: PathBuf,
}

/// Supported image output formats for export presets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    #[default]
    Jpeg,
    Webp,
}

/// Default target aspect ratio for the starter framed Instagram preset.
pub const DEFAULT_CANVAS_ASPECT: &str = "1:1";
/// Default canvas/border background color (Gallery Neutral).
pub const DEFAULT_CANVAS_BACKGROUND: &str = "#F3F3F3";
/// Default canvas/border RGB color bytes (Gallery Neutral).
pub const DEFAULT_CANVAS_BACKGROUND_RGB: [u8; 3] = [0xF3, 0xF3, 0xF3];
/// Maximum allowed minimum-border percentage on each side of the canvas short edge.
pub const MAX_BORDER_PCT: u8 = 45;

fn is_zero_u8(v: &u8) -> bool {
    *v == 0
}

/// Export preset defining resize bounds, output format, quality, framing, and EXIF policy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ExportPreset {
    pub name: String,
    #[serde(default)]
    pub format: ExportFormat,
    pub max_long_edge: u32,
    pub quality: u8,
    #[serde(default = "default_true")]
    pub keep_exif: bool,
    #[serde(default = "default_true")]
    pub strip_gps: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_aspect: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default, skip_serializing_if = "is_zero_u8")]
    pub border_pct: u8,
}

/// Parses a `"W:H"` canvas aspect ratio string into non-zero positive integer parts.
pub fn parse_canvas_aspect(spec: &str) -> Result<(u32, u32), String> {
    let trimmed = spec.trim();
    let mut parts = trimmed.split(':');
    let (Some(w_raw), Some(h_raw), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(format!(
            "invalid canvas_aspect {spec:?}: expected \"W:H\" (e.g. \"1:1\" or \"4:5\")"
        ));
    };
    let w = w_raw.trim().parse::<u32>().map_err(|_| {
        format!("invalid canvas_aspect {spec:?}: width {w_raw:?} is not a positive integer")
    })?;
    let h = h_raw.trim().parse::<u32>().map_err(|_| {
        format!("invalid canvas_aspect {spec:?}: height {h_raw:?} is not a positive integer")
    })?;
    if w == 0 || h == 0 {
        return Err(format!(
            "invalid canvas_aspect {spec:?}: width and height must be greater than zero"
        ));
    }
    Ok((w, h))
}

/// Returns `true` when `value` is a single normal path component safe to join under a directory.
pub fn is_safe_path_component(value: &str) -> bool {
    if value.is_empty()
        || value.contains('\0')
        || value.contains('/')
        || value.contains('\\')
        || value == "."
        || value == ".."
    {
        return false;
    }
    let mut comps = Path::new(value).components();
    matches!(
        (comps.next(), comps.next()),
        (Some(std::path::Component::Normal(_)), None)
    )
}

/// Validates that `preset.name` is a single safe path component under `exported/`.
pub fn validate_preset_name(preset: &ExportPreset) -> Result<(), String> {
    if is_safe_path_component(&preset.name) {
        Ok(())
    } else {
        Err(format!(
            "invalid preset name {:?}: must be a single path component without separators or '..'",
            preset.name
        ))
    }
}

/// Parses a `#RRGGBB` or `#RGB` hex color string into RGB bytes.
pub fn parse_hex_rgb(spec: &str) -> Result<[u8; 3], String> {
    let trimmed = spec.trim();
    let Some(hex) = trimmed.strip_prefix('#') else {
        return Err(format!(
            "invalid background {spec:?}: expected hex RGB like \"#F3F3F3\""
        ));
    };
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid background {spec:?}: non-hex digits"));
    }
    match hex.len() {
        6 => {
            let r = u8::from_str_radix(&hex[0..2], 16)
                .map_err(|_| format!("invalid background {spec:?}: non-hex digits"))?;
            let g = u8::from_str_radix(&hex[2..4], 16)
                .map_err(|_| format!("invalid background {spec:?}: non-hex digits"))?;
            let b = u8::from_str_radix(&hex[4..6], 16)
                .map_err(|_| format!("invalid background {spec:?}: non-hex digits"))?;
            Ok([r, g, b])
        }
        3 => {
            let mut rgb = [0u8; 3];
            for (i, byte) in hex.as_bytes().iter().enumerate() {
                let digit = (*byte as char)
                    .to_digit(16)
                    .ok_or_else(|| format!("invalid background {spec:?}: non-hex digits"))?
                    as u8;
                rgb[i] = digit * 17;
            }
            Ok(rgb)
        }
        _ => Err(format!(
            "invalid background {spec:?}: expected #RRGGBB or #RGB hex color"
        )),
    }
}

/// Validates optional canvas framing fields (`canvas_aspect`, `background`, `border_pct`) on `preset`.
pub fn validate_preset_canvas(preset: &ExportPreset) -> Result<(), String> {
    if let Some(ref aspect) = preset.canvas_aspect {
        parse_canvas_aspect(aspect)?;
    }
    if let Some(ref bg) = preset.background {
        parse_hex_rgb(bg)?;
    }
    if preset.border_pct > MAX_BORDER_PCT {
        return Err(format!(
            "invalid border_pct {}: maximum is {MAX_BORDER_PCT}",
            preset.border_pct
        ));
    }
    Ok(())
}

/// Interaction and Vi-modal keybinding preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UxConfig {
    #[serde(default = "default_true")]
    pub auto_advance_on_mark: bool,
    #[serde(default = "default_leader")]
    pub leader: String,
    #[serde(default = "default_localleader")]
    pub localleader: String,
    #[serde(default)]
    pub keymap: BTreeMap<String, String>,
    #[serde(default, alias = "edit_keymap")]
    pub crop_keymap: BTreeMap<String, String>,
}

impl Default for UxConfig {
    fn default() -> Self {
        Self {
            auto_advance_on_mark: true,
            leader: default_leader(),
            localleader: default_localleader(),
            keymap: BTreeMap::new(),
            crop_keymap: BTreeMap::new(),
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_leader() -> String {
    " ".to_string()
}

fn default_localleader() -> String {
    ",".to_string()
}

fn default_presets() -> Vec<ExportPreset> {
    vec![
        ExportPreset {
            name: "social".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 2048,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        },
        ExportPreset {
            name: "web".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 2560,
            quality: 90,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: None,
            background: None,
            border_pct: 0,
        },
        ExportPreset {
            name: "instagram".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 2048,
            quality: 88,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
            canvas_aspect: Some(DEFAULT_CANVAS_ASPECT.to_string()),
            background: Some(DEFAULT_CANVAS_BACKGROUND.to_string()),
            border_pct: 4,
        },
    ]
}

/// Returns the platform-appropriate default path for `iv`'s `config.toml`.
pub fn default_config_path() -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("", "", "iv") {
        proj.config_dir().join("config.toml")
    } else {
        PathBuf::from("config.toml")
    }
}

/// Returns a clean, commented starter `config.toml` matching `Config::default()`.
pub fn starter_config_toml() -> String {
    r##"# iv configuration file

# Named library roots (e.g. external USB drives or yearly photo folders).
# Missing/unmounted roots appear dimmed as [offline] using cached shoot counts.
# [[library_roots]]
# name = "2024"
# path = "/mnt/photos-2024"
#
# [[library_roots]]
# name = "2025"
# path = "/mnt/photos-2025"
#
# [[library_roots]]
# name = "2026"
# path = "/mnt/photos-2026"

[ux]
auto_advance_on_mark = true
leader = " "
localleader = ","

# Optional Normal-mode keymap overrides (supports <leader>, <localleader>, <C-...>, and "nop" to unbind):
# [ux.keymap]
# "n" = "next"
# "<leader>q" = ":quit"
# "<C-n>" = ":next 5"
#
# Optional Crop-mode keymap overrides:
# [ux.crop_keymap]
# "s" = "aspect 1:1"

[[presets]]
name = "social"
format = "jpeg"
max_long_edge = 2048
quality = 88
keep_exif = true
strip_gps = true
enabled = true

[[presets]]
name = "web"
format = "jpeg"
max_long_edge = 2560
quality = 90
keep_exif = true
strip_gps = true
enabled = true

[[presets]]
name = "instagram"
format = "jpeg"
max_long_edge = 2048
quality = 88
# Target canvas aspect ratio ("1:1", "4:5", "3:4", or any "W:H"). Omit for unpadded exports.
canvas_aspect = "1:1"
# Minimum outer border (% of canvas short edge, 0..=45). Set 0 for edge-to-edge bars only.
border_pct = 4
# Canvas/border background color (hex RGB):
background = "#F3F3F3"   # Gallery Neutral — pure achromatic off-white
# background = "#F5F0E6" # Warm Linen — warm off-white
# background = "#F4F3F0" # Alabaster — subtle matte archival warmth
# background = "#EAEAE8" # Gallery Gray — slightly deeper neutral light gray so highlights pop
# background = "#181818" # Charcoal — neutral dark charcoal
keep_exif = true
strip_gps = true
enabled = true
"##
    .to_string()
}

fn write_file_atomic(path: &Path, contents: &str) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(dir) = parent {
        std::fs::create_dir_all(dir)?;
    }

    let dir = parent.unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("config.toml");

    let pid = std::process::id();
    for attempt in 0..16u32 {
        let tmp_path = dir.join(format!(".{file_name}.{pid}.{attempt}.tmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut file) => {
                let res = (|| -> std::io::Result<()> {
                    file.write_all(contents.as_bytes())?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(err) = res {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
                if let Err(err) = std::fs::rename(&tmp_path, path) {
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(err);
                }
                return Ok(());
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary config path",
    ))
}

/// Loads `config.toml` from `path`, creating the starter file if absent.
///
/// On read or TOML parse error, returns `(Config::default(), Some(message))`
/// without panicking or overwriting the user's file.
pub fn load_or_init_config(path: &Path) -> (Config, Option<String>) {
    if !path.exists() {
        let starter = starter_config_toml();
        if let Err(err) = write_file_atomic(path, &starter) {
            return (
                Config::default(),
                Some(format!(
                    "Failed to write starter config {}: {err}",
                    path.display()
                )),
            );
        }
        return (Config::default(), None);
    }

    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) => {
            return (
                Config::default(),
                Some(format!("Failed to read config {}: {err}", path.display())),
            );
        }
    };

    match toml::from_str::<Config>(&raw) {
        Ok(cfg) => {
            let mut errors = Vec::new();
            for preset in &cfg.presets {
                if let Err(msg) = validate_preset_name(preset) {
                    errors.push(format!("preset {:?}: {msg}", preset.name));
                }
                if let Err(msg) = validate_preset_canvas(preset) {
                    errors.push(format!("preset {:?}: {msg}", preset.name));
                }
            }
            let warning = if errors.is_empty() {
                None
            } else {
                Some(format!(
                    "Invalid preset settings in {}: {}",
                    path.display(),
                    errors.join("; ")
                ))
            };
            (cfg, warning)
        }
        Err(err) => (
            Config::default(),
            Some(format!("Failed to parse config {}: {err}", path.display())),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starter_config_is_created_and_parses_with_expected_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iv/config.toml");
        let (cfg, err) = load_or_init_config(&path);
        assert!(err.is_none());
        assert!(path.exists());
        assert!(cfg.ux.auto_advance_on_mark);
        assert_eq!(cfg.ux.leader, " ");
        assert_eq!(cfg.ux.localleader, ",");
        assert_eq!(cfg.presets.len(), 3);
        assert_eq!(cfg.presets[0].name, "social");
        assert_eq!(cfg.presets[0].max_long_edge, 2048);
        assert_eq!(cfg.presets[0].quality, 88);
        assert!(cfg.presets[0].keep_exif && cfg.presets[0].strip_gps);
        assert_eq!(cfg.presets[1].name, "web");
        assert_eq!(cfg.presets[1].max_long_edge, 2560);
        assert_eq!(cfg.presets[1].quality, 90);
        assert_eq!(cfg.presets[2].name, "instagram");
        assert_eq!(cfg.presets[2].max_long_edge, 2048);
        assert_eq!(cfg.presets[2].quality, 88);
        assert_eq!(cfg.presets[2].canvas_aspect.as_deref(), Some("1:1"));
        assert_eq!(cfg.presets[2].background.as_deref(), Some("#F3F3F3"));
        assert_eq!(cfg.presets[2].border_pct, 4);
        assert!(cfg.presets[2].enabled);
    }

    #[test]
    fn malformed_toml_returns_defaults_and_error_without_crashing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let broken = "[[presets]\nbroken = [";
        std::fs::write(&path, broken).unwrap();
        let (cfg, err) = load_or_init_config(&path);
        assert!(err.is_some());
        assert_eq!(cfg.ux.leader, " ");
        assert_eq!(cfg.presets.len(), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    fn starter_config_toml_round_trips_to_default() {
        let parsed: Config = toml::from_str(&starter_config_toml()).unwrap();
        assert_eq!(parsed, Config::default());
    }

    #[test]
    fn partial_toml_uses_defaults_for_omitted_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[ux]\nleader = \",\"\n").unwrap();
        let (cfg, err) = load_or_init_config(&path);
        assert!(err.is_none());
        assert_eq!(cfg.ux.leader, ",");
        assert_eq!(cfg.ux.localleader, ",");
        assert!(cfg.ux.auto_advance_on_mark);
        assert_eq!(cfg.presets.len(), 3);
    }

    #[test]
    fn parses_canvas_aspect_and_hex_rgb() {
        assert_eq!(parse_canvas_aspect("1:1"), Ok((1, 1)));
        assert_eq!(parse_canvas_aspect(" 4 : 5 "), Ok((4, 5)));
        assert!(parse_canvas_aspect("0:5").is_err());
        assert!(parse_canvas_aspect("4:0").is_err());
        assert!(parse_canvas_aspect("4x5").is_err());
        assert!(parse_canvas_aspect("4:5:6").is_err());

        assert_eq!(parse_hex_rgb("#F3F3F3"), Ok([0xF3, 0xF3, 0xF3]));
        assert_eq!(parse_hex_rgb(" #181818 "), Ok([0x18, 0x18, 0x18]));
        assert_eq!(parse_hex_rgb("#abc"), Ok([0xAA, 0xBB, 0xCC]));
        assert!(parse_hex_rgb("F3F3F3").is_err());
        assert!(parse_hex_rgb("#12345").is_err());
        assert!(parse_hex_rgb("#GGGGGG").is_err());
    }

    #[test]
    fn invalid_preset_canvas_settings_return_warning_while_keeping_parsed_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r##"
[ux]
leader = ";"

[[presets]]
name = "broken-aspect"
max_long_edge = 1080
quality = 85
canvas_aspect = "0:4"

[[presets]]
name = "broken-bg"
max_long_edge = 1080
quality = 85
background = "not-hex"

[[presets]]
name = "broken-border"
max_long_edge = 1080
quality = 85
border_pct = 50
"##,
        )
        .unwrap();

        let (cfg, err) = load_or_init_config(&path);
        let msg = err.expect("expected validation warning");
        assert!(msg.contains("broken-aspect"));
        assert!(msg.contains("broken-bg"));
        assert!(msg.contains("broken-border"));
        assert_eq!(cfg.ux.leader, ";");
        assert_eq!(cfg.presets.len(), 3);
    }

    #[test]
    fn legacy_preset_without_canvas_fields_deserializes_and_serializes_unchanged() {
        let legacy_toml = r#"
[[presets]]
name = "social"
format = "jpeg"
max_long_edge = 2048
quality = 88
keep_exif = true
strip_gps = true
enabled = true
"#;
        let cfg: Config = toml::from_str(legacy_toml).unwrap();
        assert_eq!(cfg.presets.len(), 1);
        let preset = &cfg.presets[0];
        assert_eq!(preset.canvas_aspect, None);
        assert_eq!(preset.background, None);
        assert_eq!(preset.border_pct, 0);

        let json = serde_json::to_string(preset).unwrap();
        assert!(!json.contains("canvas_aspect"));
        assert!(!json.contains("background"));
        assert!(!json.contains("border_pct"));
    }

    #[test]
    fn default_config_path_ends_with_config_toml() {
        let path = default_config_path();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("config.toml")
        );
    }

    // CR-0001 INV-1, EDGE-11
    #[test]
    fn parse_hex_rgb_rejects_non_ascii_and_signs_without_panicking() {
        assert_eq!(parse_hex_rgb("#F3F3F3"), Ok([0xF3, 0xF3, 0xF3]));
        assert_eq!(parse_hex_rgb(" #0aF "), Ok([0x00, 0xAA, 0xFF]));

        for bad in [
            "#aéaé", "#a😀a", "#+a+b+c", "#-1-2-3", "#+12", "#12", "#1234", "#1234567", "F3F3F3",
            "#gggggg", "#äöü",
        ] {
            assert!(
                parse_hex_rgb(bad).is_err(),
                "expected parse_hex_rgb({bad:?}) to error"
            );
        }

        // Property check: arbitrary 1..=8-char non-ASCII / punctuation combinations never panic.
        let samples = ["é", "😀", "+", "-", " ", "#", "a", "f", "0", "z"];
        for a in samples {
            for b in samples {
                let candidate = format!("#{a}{b}{a}{b}");
                let _ = parse_hex_rgb(&candidate);
            }
        }
    }

    // CR-0001 INV-2, EDGE-12
    #[test]
    fn unsafe_preset_name_triggers_validation_warning_without_dropping_valid_presets() {
        assert!(is_safe_path_component("social"));
        assert!(is_safe_path_component("DSCF0001.jpg"));
        for unsafe_val in [
            "",
            ".",
            "..",
            "../selected",
            "a/b",
            "a\\b",
            "/abs",
            "bad\0name",
        ] {
            assert!(
                !is_safe_path_component(unsafe_val),
                "expected {unsafe_val:?} to be rejected"
            );
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r##"
[[presets]]
name = "social"
max_long_edge = 1080
quality = 85

[[presets]]
name = "../selected"
max_long_edge = 1080
quality = 85
"##,
        )
        .unwrap();

        let (cfg, warn) = load_or_init_config(&path);
        let msg = warn.expect("expected warning for unsafe preset name");
        assert!(msg.contains("../selected"));
        assert_eq!(cfg.presets.len(), 2);
        assert_eq!(cfg.presets[0].name, "social");
    }
}
