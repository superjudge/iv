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

/// Export preset defining resize bounds, output format, quality, and EXIF policy.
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
        },
        ExportPreset {
            name: "web".to_string(),
            format: ExportFormat::Jpeg,
            max_long_edge: 2560,
            quality: 90,
            keep_exif: true,
            strip_gps: true,
            enabled: true,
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
    r#"# iv configuration file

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
"#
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
        Ok(cfg) => (cfg, None),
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
        assert_eq!(cfg.ux.auto_advance_on_mark, true);
        assert_eq!(cfg.ux.leader, " ");
        assert_eq!(cfg.ux.localleader, ",");
        assert_eq!(cfg.presets.len(), 2);
        assert_eq!(cfg.presets[0].name, "social");
        assert_eq!(cfg.presets[0].max_long_edge, 2048);
        assert_eq!(cfg.presets[0].quality, 88);
        assert!(cfg.presets[0].keep_exif && cfg.presets[0].strip_gps);
        assert_eq!(cfg.presets[1].name, "web");
        assert_eq!(cfg.presets[1].max_long_edge, 2560);
        assert_eq!(cfg.presets[1].quality, 90);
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
        assert_eq!(cfg.presets.len(), 2);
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
        assert_eq!(cfg.presets.len(), 2);
    }

    #[test]
    fn default_config_path_ends_with_config_toml() {
        let path = default_config_path();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some("config.toml")
        );
    }
}
