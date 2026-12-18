use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn resolve_target(path: &Path) -> std::io::Result<(&Path, bool, &std::ffi::OsStr)> {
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

/// Atomically writes `bytes` to `path` via a sibling unique temporary file, `sync_all`, and `rename`.
pub(crate) fn write_bytes_atomic(
    path: &Path,
    bytes: &[u8],
    create_parents: bool,
) -> std::io::Result<()> {
    let (dir, should_create_parent, file_name) = resolve_target(path)?;
    if create_parents && should_create_parent {
        std::fs::create_dir_all(dir)?;
    }

    let file_name_lossy = file_name.to_string_lossy();
    let pid = std::process::id();

    for attempt in 0..32u32 {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".{file_name_lossy}.{pid}.{seq}.{attempt}.tmp"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut file) => {
                let write_res = (|| -> std::io::Result<()> {
                    file.write_all(bytes)?;
                    file.sync_all()?;
                    Ok(())
                })();
                drop(file);
                if let Err(err) = write_res {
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
        "failed to allocate unique temporary file path",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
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
}
