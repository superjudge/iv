//! Unified crash-safe filesystem operations: atomic writes, no-overwrite moves,
//! directory durability, advisory path locks, and path/symlink safety checks.

mod file_move;
mod lock;
mod path_safety;

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) use file_move::{
    CopyOutcome, MoveOutcome, copy_file_atomic_no_overwrite, move_file_no_overwrite, sha256_file,
};
pub(crate) use lock::{LockError, PathLock, acquire_path_lock_with_fallback};
pub use path_safety::is_safe_path_component;
pub(crate) use path_safety::{
    TargetLeafKind, ensure_no_symlink_components, is_fatal_storage_error,
};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Removes a temporary file on drop unless `disarm()` is called after successful placement.
pub(crate) struct TempPathGuard {
    path: PathBuf,
    armed: bool,
}

impl TempPathGuard {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempPathGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

pub(crate) fn normalized_parent(path: &Path) -> Option<&Path> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        Some(Path::new("."))
    } else {
        Some(parent)
    }
}

fn resolve_target(path: &Path) -> std::io::Result<(&Path, bool, &OsStr)> {
    let Some(file_name) = path.file_name().filter(|s| !s.is_empty()) else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "atomic write path is missing a file name",
        ));
    };
    let Some(raw_parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "atomic write path is missing a parent directory",
        ));
    };
    if raw_parent.as_os_str().is_empty() {
        Ok((Path::new("."), false, file_name))
    } else {
        Ok((raw_parent, true, file_name))
    }
}

/// Returns `(TempPathGuard, File)` in drop order so the file handle always closes
/// before `TempPathGuard` attempts `remove_file` on early error returns (required on Windows).
pub(crate) fn create_unique_temp_file(
    dir: &Path,
    file_name: &OsStr,
    suffix: &str,
) -> std::io::Result<(TempPathGuard, std::fs::File)> {
    let file_name_lossy = file_name.to_string_lossy();
    let pid = std::process::id();

    for attempt in 0..32u32 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".{file_name_lossy}.{pid}.{seq}.{attempt}.{suffix}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                return Ok((
                    TempPathGuard {
                        path: tmp_path,
                        armed: true,
                    },
                    file,
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "failed to allocate unique temporary file path",
    ))
}

fn handle_sync_dir_result(dir: &Path, res: std::io::Result<()>) -> std::io::Result<()> {
    match res {
        Ok(()) => Ok(()),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) =>
        {
            tracing::debug!(
                path = %dir.display(),
                error = %err,
                "filesystem does not support syncing directory fd; continuing"
            );
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Flushes directory metadata entries to stable storage after atomic renames or before source unlinks.
pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    let meta = std::fs::metadata(dir)?;
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            format!("sync_dir path is not a directory: {}", dir.display()),
        ));
    }
    #[cfg(unix)]
    {
        let dir_file = std::fs::File::open(dir)?;
        handle_sync_dir_result(dir, dir_file.sync_all())
    }
    #[cfg(not(unix))]
    {
        let _ = handle_sync_dir_result(dir, Ok(()));
        Ok(())
    }
}

fn write_bytes_atomic_with_sync<F>(
    path: &Path,
    bytes: &[u8],
    create_parents: bool,
    sync_fn: F,
) -> std::io::Result<()>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let (dir, should_create_parent, file_name) = resolve_target(path)?;
    if create_parents && should_create_parent {
        std::fs::create_dir_all(dir)?;
    }

    let (mut tmp_guard, mut file) = create_unique_temp_file(dir, file_name, "tmp")?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);

    std::fs::rename(tmp_guard.path(), path)?;
    tmp_guard.disarm();
    sync_fn(dir)?;
    Ok(())
}

/// Atomically writes `bytes` to `path` via a sibling unique temporary file, `sync_all`, `rename`, and `sync_dir`.
pub(crate) fn write_bytes_atomic(
    path: &Path,
    bytes: &[u8],
    create_parents: bool,
) -> std::io::Result<()> {
    write_bytes_atomic_with_sync(path, bytes, create_parents, sync_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn write_bytes_atomic_respects_create_parents_false_and_cleans_up_temp_files() {
        // CR-0002 INV-1 / EDGE-5
        let dir = TempDir::new().unwrap();
        let missing_dir = dir.path().join("missing_parent");
        let missing_target = missing_dir.join("out.json");
        let err = write_bytes_atomic(&missing_target, b"{}", false).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert!(!missing_dir.exists());

        let created_target = dir.path().join("nested/dir/data.bin");
        write_bytes_atomic(&created_target, b"hello", true).unwrap();
        assert_eq!(std::fs::read(&created_target).unwrap(), b"hello");

        let leftover_tmps: Vec<_> = std::fs::read_dir(created_target.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());

        // Trigger a post-create rename failure (renaming a file onto an existing directory)
        // and confirm the temporary file is removed on error (`CR-0002 INV-1`).
        let dir_target = dir.path().join("existing_dir");
        std::fs::create_dir(&dir_target).unwrap();
        assert!(write_bytes_atomic(&dir_target, b"x", false).is_err());
        let leftover_after_rename_err: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_after_rename_err.is_empty());
    }

    #[test]
    fn write_bytes_atomic_handles_bare_filenames_and_rejects_paths_without_filename() {
        // CR-0002 EDGE-6
        assert_eq!(
            resolve_target(Path::new("file.toml")).unwrap(),
            (Path::new("."), false, OsStr::new("file.toml"))
        );
        let root_err = write_bytes_atomic(Path::new("/"), b"x", true).unwrap_err();
        assert_eq!(root_err.kind(), std::io::ErrorKind::InvalidInput);
        let empty_err = write_bytes_atomic(Path::new(""), b"x", true).unwrap_err();
        assert_eq!(empty_err.kind(), std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn write_bytes_atomic_supports_concurrent_writers_to_same_target() {
        // CR-0002 INV-1 / EDGE-7
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("shared.bin");
        std::thread::scope(|scope| {
            for t in 0..8usize {
                let target_ref = &target;
                scope.spawn(move || {
                    for iter in 0..20usize {
                        let payload = vec![((t * 31 + iter) % 251) as u8; 4096];
                        write_bytes_atomic(target_ref, &payload, false).unwrap();
                    }
                });
            }
        });

        let final_bytes = std::fs::read(&target).unwrap();
        assert_eq!(final_bytes.len(), 4096);
        let first = final_bytes[0];
        assert!(final_bytes.iter().all(|&b| b == first));

        let leftover_tmps: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());
    }

    #[test]
    fn sync_dir_validates_dirs_and_discriminates_errno_kinds() {
        // CR-0003 EDGE-8
        let dir = TempDir::new().unwrap();
        let sentinel = dir.path().join("keep.txt");
        std::fs::write(&sentinel, b"keep-bytes").unwrap();

        sync_dir(dir.path()).unwrap();
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep-bytes");

        let file_err = sync_dir(&sentinel).unwrap_err();
        assert_eq!(file_err.kind(), std::io::ErrorKind::NotADirectory);

        let missing_err = sync_dir(&dir.path().join("does-not-exist")).unwrap_err();
        assert_eq!(missing_err.kind(), std::io::ErrorKind::NotFound);

        assert!(
            handle_sync_dir_result(
                dir.path(),
                Err(std::io::Error::from(std::io::ErrorKind::InvalidInput)),
            )
            .is_ok()
        );
        assert!(
            handle_sync_dir_result(
                dir.path(),
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
            )
            .is_ok()
        );

        let ro_err = handle_sync_dir_result(
            dir.path(),
            Err(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem)),
        )
        .unwrap_err();
        assert_eq!(ro_err.kind(), std::io::ErrorKind::ReadOnlyFilesystem);

        let perm_err = handle_sync_dir_result(
            dir.path(),
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
        )
        .unwrap_err();
        assert_eq!(perm_err.kind(), std::io::ErrorKind::PermissionDenied);

        #[cfg(unix)]
        {
            let eio_err = handle_sync_dir_result(
                dir.path(),
                Err(std::io::Error::from_raw_os_error(libc::EIO)),
            )
            .unwrap_err();
            assert_eq!(eio_err.raw_os_error(), Some(libc::EIO));
        }
    }

    #[test]
    fn write_bytes_atomic_preserves_target_if_sync_dir_fails_and_allows_symlink_target() {
        // CR-0003 EDGE-13 & Constraint (symlinked config.toml target remains allowed)
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("config.toml");

        let err = write_bytes_atomic_with_sync(&target, b"important-state", false, |_| {
            Err(std::io::Error::other("simulated sync_dir EIO"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("simulated sync_dir EIO"));
        assert_eq!(std::fs::read(&target).unwrap(), b"important-state");

        let leftover_tmps: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftover_tmps.is_empty());

        #[cfg(unix)]
        {
            let real_target = dir.path().join("dotfile-config.toml");
            std::fs::write(&real_target, b"old").unwrap();
            let link_path = dir.path().join("symlink-config.toml");
            std::os::unix::fs::symlink(&real_target, &link_path).unwrap();

            write_bytes_atomic(&link_path, b"new-config", false).unwrap();
            assert_eq!(std::fs::read(&link_path).unwrap(), b"new-config");
        }
    }
}
