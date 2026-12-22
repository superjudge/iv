use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use clap::{Parser, Subcommand};

/// Explicit CLI subcommands for `iv`.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum CliCommand {
    /// Open the Ingest view for a mounted camera card or local folder
    Ingest {
        /// Optional path to a mounted camera card or folder
        path: Option<PathBuf>,
    },
}

/// Resolved launch mode for `iv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchMode {
    Library,
    Shoot(PathBuf),
    Ingest(Option<PathBuf>),
}

/// Command-line arguments for `iv`.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(
    name = "iv",
    version,
    about = "Fast Wayland-first image culling and finishing desktop app"
)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Option<CliCommand>,

    /// Optional shoot folder to open directly in culling mode
    pub folder: Option<PathBuf>,

    /// Stay attached to the controlling terminal instead of detaching
    #[arg(short = 'f', long = "foreground", global = true)]
    pub foreground: bool,

    /// Internal flag passed when re-execed in detached mode
    #[arg(long = "detached", hide = true, global = true)]
    pub detached: bool,
}

impl CliArgs {
    /// Returns the high-level launch mode selected by CLI arguments.
    pub fn launch_mode(&self) -> LaunchMode {
        match &self.command {
            Some(CliCommand::Ingest { path }) => LaunchMode::Ingest(path.clone()),
            None => match &self.folder {
                Some(folder) => LaunchMode::Shoot(folder.clone()),
                None => LaunchMode::Library,
            },
        }
    }
}

/// Parses CLI arguments from an iterator of OS-string-convertible items.
pub fn parse_args_from<I, T>(iter: I) -> Result<CliArgs, clap::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    CliArgs::try_parse_from(iter)
}

/// Returns `true` when `iv` should re-exec itself detached from the terminal.
///
/// Direct folder invocations (and `iv ingest <path>`) detach by default unless
/// `-f`/`--foreground` or the internal `--detached` flag is set. Bare `iv`
/// (library mode) and bare `iv ingest` always stay attached.
pub fn should_detach(args: &CliArgs) -> bool {
    let has_target =
        args.folder.is_some() || matches!(args.command, Some(CliCommand::Ingest { path: Some(_) }));
    has_target && !args.foreground && !args.detached
}

/// Builds the detached child-process `Command` for re-executing `exe`.
pub fn build_detached_command(exe: &Path, args: &CliArgs) -> Command {
    let mut cmd = Command::new(exe);
    cmd.arg("--detached");
    match &args.command {
        Some(CliCommand::Ingest { path }) => {
            cmd.arg("ingest");
            if let Some(p) = path {
                cmd.arg("--");
                cmd.arg(p);
            }
        }
        None => {
            if let Some(folder) = &args.folder {
                cmd.arg("--");
                cmd.arg(folder);
            }
        }
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `libc::setsid()` is async-signal-safe and executes in the
        // forked child immediately prior to `exec` to create a new session.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
    }

    cmd
}

/// Spawns a detached child process when `should_detach(args)` is `true`.
///
/// Returns `Ok(true)` in the parent process after spawning the detached child
/// so the parent can exit immediately, or `Ok(false)` when running directly
/// in foreground, library, or already-detached mode.
pub fn spawn_detached_if_needed(args: &CliArgs) -> std::io::Result<bool> {
    if !should_detach(args) {
        return Ok(false);
    }
    let exe = std::env::current_exe()?;
    let mut cmd = build_detached_command(&exe, args);
    let _child = cmd.spawn()?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_detach_logic_matches_spec() {
        let folder_mode = parse_args_from(["iv", "/tmp/shoot"]).unwrap();
        assert_eq!(folder_mode.folder, Some(PathBuf::from("/tmp/shoot")));
        assert!(should_detach(&folder_mode));

        let fg = parse_args_from(["iv", "-f", "/tmp/shoot"]).unwrap();
        assert!(!should_detach(&fg));

        let detached = parse_args_from(["iv", "--detached", "/tmp/shoot"]).unwrap();
        assert!(!should_detach(&detached));

        let library_mode = parse_args_from(["iv"]).unwrap();
        assert_eq!(library_mode.folder, None);
        assert!(!should_detach(&library_mode));
    }

    #[test]
    fn build_detached_command_forwards_folder_and_sets_detached_flag() {
        let args = parse_args_from(["iv", "/tmp/shoot"]).unwrap();
        let cmd = build_detached_command(Path::new("/usr/bin/iv"), &args);
        let argv: Vec<_> = cmd
            .get_args()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(argv, vec!["--detached", "--", "/tmp/shoot"]);

        // Folder starting with '-' survives re-exec roundtrip cleanly
        let dash_args = parse_args_from(["iv", "--", "-my-shoot"]).unwrap();
        let dash_cmd = build_detached_command(Path::new("/usr/bin/iv"), &dash_args);
        let mut child_argv = vec!["iv".to_string()];
        child_argv.extend(
            dash_cmd
                .get_args()
                .map(|s| s.to_string_lossy().into_owned()),
        );
        let reparsed = parse_args_from(child_argv).unwrap();
        assert!(reparsed.detached);
        assert_eq!(reparsed.folder, Some(PathBuf::from("-my-shoot")));
    }

    #[test]
    fn cli_version_flag_reports_crate_version() {
        let err = parse_args_from(["iv", "--version"]).unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        assert!(err.to_string().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn spawn_detached_if_needed_returns_false_when_not_detaching() {
        for argv in [
            vec!["iv"],
            vec!["iv", "-f", "/tmp/shoot"],
            vec!["iv", "--detached", "/tmp/shoot"],
            vec!["iv", "ingest"],
            vec!["iv", "-f", "ingest", "/tmp/card"],
            vec!["iv", "ingest", "-f", "/tmp/card"],
        ] {
            let args = parse_args_from(argv).unwrap();
            assert!(!spawn_detached_if_needed(&args).unwrap());
        }
    }

    #[test]
    fn parses_ingest_subcommand_and_roundtrips_detached_command() {
        let bare_ingest = parse_args_from(["iv", "ingest"]).unwrap();
        assert_eq!(bare_ingest.launch_mode(), LaunchMode::Ingest(None));
        assert!(!should_detach(&bare_ingest));

        let with_path = parse_args_from(["iv", "ingest", "/mnt/card"]).unwrap();
        assert_eq!(
            with_path.launch_mode(),
            LaunchMode::Ingest(Some(PathBuf::from("/mnt/card")))
        );
        assert!(should_detach(&with_path));

        let fg_before = parse_args_from(["iv", "-f", "ingest", "/mnt/card"]).unwrap();
        assert_eq!(
            fg_before.launch_mode(),
            LaunchMode::Ingest(Some(PathBuf::from("/mnt/card")))
        );
        assert!(!should_detach(&fg_before));

        let fg_after = parse_args_from(["iv", "ingest", "-f", "/mnt/card"]).unwrap();
        assert_eq!(
            fg_after.launch_mode(),
            LaunchMode::Ingest(Some(PathBuf::from("/mnt/card")))
        );
        assert!(!should_detach(&fg_after));

        // `-- ingest` opens a folder literally named "ingest".
        let folder_named_ingest = parse_args_from(["iv", "--", "ingest"]).unwrap();
        assert_eq!(
            folder_named_ingest.launch_mode(),
            LaunchMode::Shoot(PathBuf::from("ingest"))
        );

        // Dash-prefixed card path survives detached re-exec roundtrip.
        let dash_card = parse_args_from(["iv", "ingest", "--", "-card"]).unwrap();
        let cmd = build_detached_command(Path::new("/usr/bin/iv"), &dash_card);
        let mut child_argv = vec!["iv".to_string()];
        child_argv.extend(cmd.get_args().map(|s| s.to_string_lossy().into_owned()));
        let reparsed = parse_args_from(child_argv).unwrap();
        assert!(reparsed.detached);
        assert_eq!(
            reparsed.launch_mode(),
            LaunchMode::Ingest(Some(PathBuf::from("-card")))
        );
    }
}
