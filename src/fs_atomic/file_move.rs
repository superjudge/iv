//! Atomic no-overwrite file moves and SHA-256 verified cross-device copy-then-remove.

use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use super::{create_unique_temp_file, normalized_parent, sync_dir};

const COPY_BUF_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MoveOutcome {
    Moved,
    Collision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CopyOutcome {
    Copied(u64),
    Collision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameNoReplace {
    Moved,
    Collision,
    Unsupported,
}

fn sync_move_dirs_with<S>(src: &Path, dst: &Path, sync_fn: &S) -> std::io::Result<()>
where
    S: Fn(&Path) -> std::io::Result<()>,
{
    let dst_dir = normalized_parent(dst);
    let src_dir = normalized_parent(src);
    if let Some(dir) = dst_dir {
        sync_fn(dir)?;
    }
    if let Some(dir) = src_dir
        && Some(dir) != dst_dir
    {
        sync_fn(dir)?;
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn path_to_cstring(path: &Path) -> std::io::Result<std::ffi::CString> {
    std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).map_err(|_| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("path contains interior NUL byte: {}", path.display()),
        )
    })
}

#[cfg(target_os = "linux")]
fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<RenameNoReplace> {
    let c_src = path_to_cstring(src)?;
    let c_dst = path_to_cstring(dst)?;
    // SAFETY: `c_src` and `c_dst` are valid NUL-terminated paths for the duration of the syscall.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            c_src.as_ptr(),
            libc::AT_FDCWD,
            c_dst.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if rc == 0 {
        return Ok(RenameNoReplace::Moved);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST) => Ok(RenameNoReplace::Collision),
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP) => Ok(RenameNoReplace::Unsupported),
        _ => Err(err),
    }
}

#[cfg(target_os = "macos")]
fn rename_noreplace(src: &Path, dst: &Path) -> std::io::Result<RenameNoReplace> {
    let c_src = path_to_cstring(src)?;
    let c_dst = path_to_cstring(dst)?;
    // SAFETY: `c_src` and `c_dst` are valid NUL-terminated paths for the duration of the call.
    let rc = unsafe { libc::renamex_np(c_src.as_ptr(), c_dst.as_ptr(), libc::RENAME_EXCL) };
    if rc == 0 {
        return Ok(RenameNoReplace::Moved);
    }
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EEXIST) => Ok(RenameNoReplace::Collision),
        Some(libc::ENOTSUP | libc::EOPNOTSUPP | libc::ENOSYS | libc::EINVAL) => {
            Ok(RenameNoReplace::Unsupported)
        }
        _ => Err(err),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_noreplace(_src: &Path, _dst: &Path) -> std::io::Result<RenameNoReplace> {
    Ok(RenameNoReplace::Unsupported)
}

fn path_exists_no_follow(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn sync_dst_remove_src_sync_src_with<R, S>(
    src: &Path,
    dst: &Path,
    remove_src: R,
    sync_fn: &S,
) -> std::io::Result<()>
where
    R: FnOnce(&Path) -> std::io::Result<()>,
    S: Fn(&Path) -> std::io::Result<()>,
{
    let dst_dir = normalized_parent(dst);
    // CR-0003 INV-5 / TR-5: sync destination directory BEFORE unlinking `src`.
    if let Some(dir) = dst_dir {
        sync_fn(dir)?;
    }
    // CR-0003 INV-3 / TR-4: NEVER delete `dst` if `remove_file(src)` fails.
    remove_src(src)?;
    if let Some(src_dir) = normalized_parent(src)
        && Some(src_dir) != dst_dir
    {
        sync_fn(src_dir)?;
    }
    Ok(())
}

fn place_file_no_overwrite_same_fs_with<R, S>(
    src: &Path,
    dst: &Path,
    allow_noreplace: bool,
    remove_src: R,
    sync_fn: &S,
) -> std::io::Result<MoveOutcome>
where
    R: FnOnce(&Path) -> std::io::Result<()>,
    S: Fn(&Path) -> std::io::Result<()>,
{
    if path_exists_no_follow(dst) {
        return Ok(MoveOutcome::Collision);
    }

    if allow_noreplace {
        match rename_noreplace(src, dst)? {
            RenameNoReplace::Moved => {
                sync_move_dirs_with(src, dst, sync_fn)?;
                return Ok(MoveOutcome::Moved);
            }
            RenameNoReplace::Collision => return Ok(MoveOutcome::Collision),
            RenameNoReplace::Unsupported => {}
        }
    }

    match std::fs::hard_link(src, dst) {
        Ok(()) => {
            sync_dst_remove_src_sync_src_with(src, dst, remove_src, sync_fn)?;
            Ok(MoveOutcome::Moved)
        }
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(MoveOutcome::Collision),
        Err(err) if err.kind() == ErrorKind::CrossesDevices => Err(err),
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::Unsupported | ErrorKind::PermissionDenied
            ) =>
        {
            fallback_rename_no_overwrite(src, dst, sync_fn)
        }
        Err(err) => Err(err),
    }
}

fn fallback_rename_no_overwrite<S>(
    src: &Path,
    dst: &Path,
    sync_fn: &S,
) -> std::io::Result<MoveOutcome>
where
    S: Fn(&Path) -> std::io::Result<()>,
{
    if path_exists_no_follow(dst) {
        return Ok(MoveOutcome::Collision);
    }
    std::fs::rename(src, dst)?;
    sync_move_dirs_with(src, dst, sync_fn)?;
    Ok(MoveOutcome::Moved)
}

pub(crate) fn sha256_file(path: &Path) -> std::io::Result<(u64, [u8; 32])> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; COPY_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    let digest: [u8; 32] = hasher.finalize().into();
    Ok((total, digest))
}

fn copy_atomic_then_remove_with<B, R, S>(
    src: &Path,
    dst: &Path,
    before_verify: B,
    remove_src: R,
    sync_fn: &S,
) -> std::io::Result<MoveOutcome>
where
    B: FnOnce(&Path) -> std::io::Result<()>,
    R: FnOnce(&Path) -> std::io::Result<()>,
    S: Fn(&Path) -> std::io::Result<()>,
{
    if path_exists_no_follow(dst) {
        return Ok(MoveOutcome::Collision);
    }
    let Some(dst_dir) = normalized_parent(dst) else {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "destination has no parent directory",
        ));
    };

    let src_meta = std::fs::metadata(src)?;
    let src_len = src_meta.len();
    let src_mtime = src_meta.modified().ok();
    let src_perms = src_meta.permissions();
    let file_name = dst.file_name().unwrap_or_else(|| OsStr::new("photo"));

    let (mut tmp_guard, mut dst_file) = create_unique_temp_file(dst_dir, file_name, "mvtmp")?;
    let src_hash = (|| -> std::io::Result<[u8; 32]> {
        let mut src_file = std::fs::File::open(src)?;
        let mut hasher = Sha256::new();
        let mut buf = [0u8; COPY_BUF_BYTES];
        let mut written = 0u64;
        loop {
            let n = src_file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst_file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            written += n as u64;
        }
        if written != src_len {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "source file size changed during copy (expected {src_len} bytes, copied {written})"
                ),
            ));
        }
        if let Some(mtime) = src_mtime {
            let _ = dst_file.set_times(std::fs::FileTimes::new().set_modified(mtime));
        }
        dst_file.sync_all()?;
        Ok(hasher.finalize().into())
    })()?;
    drop(dst_file);

    before_verify(tmp_guard.path())?;

    // CR-0003 INV-4 / EDGE-3: re-read temp file and verify length + SHA-256 before placing at `dst`.
    let (verify_len, verify_hash) = sha256_file(tmp_guard.path())?;
    if verify_len != src_len || verify_hash != src_hash {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "copied temp file failed verification for {} (expected {src_len} bytes, got {verify_len})",
                src.display()
            ),
        ));
    }

    match place_file_no_overwrite_same_fs_with(
        tmp_guard.path(),
        dst,
        true,
        |p| std::fs::remove_file(p),
        sync_fn,
    )? {
        MoveOutcome::Moved => tmp_guard.disarm(),
        MoveOutcome::Collision => return Ok(MoveOutcome::Collision),
    }

    // Preserve exact source permissions on `dst` AFTER placement (avoids Windows READONLY unlink trap on `.mvtmp`),
    // then sync `dst_dir` before removing `src`.
    let _ = std::fs::set_permissions(dst, src_perms);
    sync_dst_remove_src_sync_src_with(src, dst, remove_src, sync_fn)?;
    Ok(MoveOutcome::Moved)
}

fn copy_atomic_then_remove(src: &Path, dst: &Path) -> std::io::Result<MoveOutcome> {
    copy_atomic_then_remove_with(src, dst, |_| Ok(()), |p| std::fs::remove_file(p), &sync_dir)
}

fn copy_file_atomic_no_overwrite_with<B, S>(
    src: &Path,
    dst: &Path,
    before_verify: B,
    sync_fn: &S,
) -> std::io::Result<CopyOutcome>
where
    B: FnOnce(&Path) -> std::io::Result<()>,
    S: Fn(&Path) -> std::io::Result<()>,
{
    if path_exists_no_follow(dst) {
        return Ok(CopyOutcome::Collision);
    }
    let Some(dst_dir) = normalized_parent(dst) else {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "destination has no parent directory",
        ));
    };
    std::fs::create_dir_all(dst_dir)?;

    let src_meta = std::fs::metadata(src)?;
    let src_len = src_meta.len();
    let src_mtime = src_meta.modified().ok();
    let src_perms = src_meta.permissions();
    let file_name = dst.file_name().unwrap_or_else(|| OsStr::new("photo"));

    let (mut tmp_guard, mut dst_file) = create_unique_temp_file(dst_dir, file_name, "ingtmp")?;
    let written = (|| -> std::io::Result<u64> {
        let mut src_file = std::fs::File::open(src)?;
        let mut buf = [0u8; COPY_BUF_BYTES];
        let mut total = 0u64;
        loop {
            let n = src_file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst_file.write_all(&buf[..n])?;
            total += n as u64;
        }
        if total != src_len {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!(
                    "source file size changed during copy (expected {src_len} bytes, copied {total})"
                ),
            ));
        }
        if let Some(mtime) = src_mtime {
            let _ = dst_file.set_times(std::fs::FileTimes::new().set_modified(mtime));
        }
        dst_file.sync_all()?;
        Ok(total)
    })()?;
    drop(dst_file);

    before_verify(tmp_guard.path())?;

    let verify_len = std::fs::metadata(tmp_guard.path())?.len();
    if verify_len != src_len || verify_len != written {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "copied temp file failed size verification for {} (expected {src_len} bytes, got {verify_len})",
                src.display()
            ),
        ));
    }

    match place_file_no_overwrite_same_fs_with(
        tmp_guard.path(),
        dst,
        true,
        |p| std::fs::remove_file(p),
        sync_fn,
    )? {
        MoveOutcome::Moved => tmp_guard.disarm(),
        MoveOutcome::Collision => return Ok(CopyOutcome::Collision),
    }

    let _ = std::fs::set_permissions(dst, src_perms);
    Ok(CopyOutcome::Copied(src_len))
}

/// Atomically copies `src` (opened strictly read-only) to `dst` without overwriting any existing
/// destination entry. Verifies post-copy temp file size before atomic placement and leaves `src`
/// untouched.
pub(crate) fn copy_file_atomic_no_overwrite(
    src: &Path,
    dst: &Path,
) -> std::io::Result<CopyOutcome> {
    copy_file_atomic_no_overwrite_with(src, dst, |_| Ok(()), &sync_dir)
}

/// Moves `src` to `dst` without ever overwriting an existing destination entry (including dangling symlinks).
/// Falls back to SHA-256 verified cross-device copy-then-remove on `CrossesDevices`.
pub(crate) fn move_file_no_overwrite(src: &Path, dst: &Path) -> std::io::Result<MoveOutcome> {
    if src == dst {
        return Ok(MoveOutcome::Moved);
    }
    match place_file_no_overwrite_same_fs_with(
        src,
        dst,
        true,
        |p| std::fs::remove_file(p),
        &sync_dir,
    ) {
        Ok(outcome) => Ok(outcome),
        Err(err) if err.kind() == ErrorKind::CrossesDevices => copy_atomic_then_remove(src, dst),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn move_file_blocks_file_and_dangling_symlink_collisions_and_cleans_mvtmp() {
        // CR-0003 INV-2 / TR-2 / EDGE-1 / EDGE-4
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src = src_dir.join("A.JPG");
        let dst = dst_dir.join("A.JPG");
        std::fs::write(&src, b"SOURCE-A").unwrap();
        std::fs::write(&dst, b"EXISTING-DST").unwrap();
        assert_eq!(
            move_file_no_overwrite(&src, &dst).unwrap(),
            MoveOutcome::Collision
        );
        assert_eq!(std::fs::read(&src).unwrap(), b"SOURCE-A");
        assert_eq!(std::fs::read(&dst).unwrap(), b"EXISTING-DST");

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            assert_eq!(
                rename_noreplace(&src, &dst).unwrap(),
                RenameNoReplace::Collision
            );
            assert_eq!(std::fs::read(&src).unwrap(), b"SOURCE-A");
            assert_eq!(std::fs::read(&dst).unwrap(), b"EXISTING-DST");
        }

        // Same-path no-op returns Moved without altering file.
        assert_eq!(
            move_file_no_overwrite(&src, &src).unwrap(),
            MoveOutcome::Moved
        );
        assert_eq!(std::fs::read(&src).unwrap(), b"SOURCE-A");

        #[cfg(unix)]
        {
            let dangling_dst = dst_dir.join("DANGLING.JPG");
            std::os::unix::fs::symlink(dir.path().join("missing-target"), &dangling_dst).unwrap();
            assert_eq!(
                move_file_no_overwrite(&src, &dangling_dst).unwrap(),
                MoveOutcome::Collision
            );
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            assert_eq!(
                rename_noreplace(&src, &dangling_dst).unwrap(),
                RenameNoReplace::Collision
            );
            assert!(
                std::fs::symlink_metadata(&dangling_dst)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(
                copy_atomic_then_remove(&src, &dangling_dst).unwrap(),
                MoveOutcome::Collision
            );
            let leftover_mvtmps: Vec<_> = std::fs::read_dir(&dst_dir)
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().ends_with(".mvtmp"))
                .collect();
            assert!(leftover_mvtmps.is_empty());
        }

        // Normal `rename_noreplace` move (TR-2) succeeds, syncs both dirs, and leaves no `.mvtmp`.
        let clean_dst = dst_dir.join("CLEAN.JPG");
        let tr2_syncs = std::sync::Mutex::new(Vec::<PathBuf>::new());
        assert_eq!(
            place_file_no_overwrite_same_fs_with(
                &src,
                &clean_dst,
                true,
                |p| std::fs::remove_file(p),
                &|d| {
                    tr2_syncs.lock().unwrap().push(d.to_path_buf());
                    sync_dir(d)
                },
            )
            .unwrap(),
            MoveOutcome::Moved
        );
        assert!(!src.exists());
        assert_eq!(std::fs::read(&clean_dst).unwrap(), b"SOURCE-A");
        let synced_tr2 = tr2_syncs.into_inner().unwrap();
        assert!(synced_tr2.contains(&dst_dir));
        assert!(synced_tr2.contains(&src_dir));

        // EDGE-4: verify pre-checked `fallback_rename_no_overwrite` blocks collisions and syncs dirs.
        assert_eq!(
            fallback_rename_no_overwrite(&clean_dst, &dst, &sync_dir).unwrap(),
            MoveOutcome::Collision
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"EXISTING-DST");
        let fallback_dst = dst_dir.join("FALLBACK.JPG");
        let fb_syncs = std::sync::Mutex::new(Vec::<PathBuf>::new());
        assert_eq!(
            fallback_rename_no_overwrite(&clean_dst, &fallback_dst, &|d| {
                fb_syncs.lock().unwrap().push(d.to_path_buf());
                sync_dir(d)
            })
            .unwrap(),
            MoveOutcome::Moved
        );
        assert!(!clean_dst.exists());
        assert_eq!(std::fs::read(&fallback_dst).unwrap(), b"SOURCE-A");
        assert!(fb_syncs.into_inner().unwrap().contains(&dst_dir));
    }

    #[test]
    fn move_and_copy_never_delete_dst_when_remove_file_src_fails() {
        // CR-0003 INV-3 / TR-1 / TR-4 / EDGE-2
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        // Case A: hard_link path with remove_file(src) returning NotFound
        let src_a = src_dir.join("A.JPG");
        let dst_a = dst_dir.join("A.JPG");
        std::fs::write(&src_a, b"ORIGINAL-A").unwrap();
        let err_a = place_file_no_overwrite_same_fs_with(
            &src_a,
            &dst_a,
            false,
            |_| Err(std::io::Error::from(ErrorKind::NotFound)),
            &sync_dir,
        )
        .unwrap_err();
        assert_eq!(err_a.kind(), ErrorKind::NotFound);
        assert_eq!(std::fs::read(&dst_a).unwrap(), b"ORIGINAL-A");
        assert!(src_a.exists());

        // Case B: copy_atomic_then_remove with remove_file(src) returning PermissionDenied
        let src_b = src_dir.join("B.JPG");
        let dst_b = dst_dir.join("B.JPG");
        std::fs::write(&src_b, b"ORIGINAL-B").unwrap();
        let err_b = copy_atomic_then_remove_with(
            &src_b,
            &dst_b,
            |_| Ok(()),
            |_| Err(std::io::Error::from(ErrorKind::PermissionDenied)),
            &sync_dir,
        )
        .unwrap_err();
        assert_eq!(err_b.kind(), ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read(&dst_b).unwrap(), b"ORIGINAL-B");
        assert_eq!(std::fs::read(&src_b).unwrap(), b"ORIGINAL-B");
    }

    #[test]
    fn copy_atomic_then_remove_verifies_sha256_preserves_metadata_and_cleans_corrupt_tmp() {
        // CR-0003 INV-4 / EDGE-3
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src = src_dir.join("VERIFY.JPG");
        let dst = dst_dir.join("VERIFY.JPG");
        let payload = vec![0x5Au8; 150_000];
        std::fs::write(&src, &payload).unwrap();
        let fixed_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        {
            let f = std::fs::File::options().write(true).open(&src).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(fixed_mtime))
                .unwrap();
        }

        // Corrupt `.mvtmp` before SHA-256 verification -> aborts, removes `.mvtmp`, leaves `src` intact and `dst` absent.
        let err = copy_atomic_then_remove_with(
            &src,
            &dst,
            |tmp| {
                let mut f = std::fs::File::options().write(true).open(tmp)?;
                f.write_all(b"FLIP")?;
                Ok(())
            },
            |p| std::fs::remove_file(p),
            &sync_dir,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(!dst.exists());
        assert_eq!(std::fs::read(&src).unwrap(), payload);
        let leftover_mvtmps: Vec<_> = std::fs::read_dir(&dst_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".mvtmp"))
            .collect();
        assert!(leftover_mvtmps.is_empty());

        // Valid cross-device copy preserves content and mtime.
        assert_eq!(
            copy_atomic_then_remove(&src, &dst).unwrap(),
            MoveOutcome::Moved
        );
        assert!(!src.exists());
        assert_eq!(std::fs::read(&dst).unwrap(), payload);
        assert_eq!(
            std::fs::metadata(&dst).unwrap().modified().unwrap(),
            fixed_mtime
        );
    }

    #[test]
    fn sync_dir_runs_before_src_unlink_for_copy_and_hard_link() {
        // CR-0003 INV-5 / TR-5
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::create_dir_all(&dst_dir).unwrap();

        let src = src_dir.join("ORDER.JPG");
        let dst = dst_dir.join("ORDER.JPG");
        std::fs::write(&src, b"ORDER-DATA").unwrap();

        let events = std::sync::Mutex::new(Vec::<String>::new());
        let outcome = copy_atomic_then_remove_with(
            &src,
            &dst,
            |_| Ok(()),
            |p| {
                events.lock().unwrap().push("unlink_src".into());
                std::fs::remove_file(p)
            },
            &|d| {
                let tag = if d == dst_dir {
                    "sync_dst_dir"
                } else {
                    "sync_src_dir"
                };
                events.lock().unwrap().push(tag.into());
                sync_dir(d)
            },
        )
        .unwrap();
        assert_eq!(outcome, MoveOutcome::Moved);
        let log = events.into_inner().unwrap();
        let unlink_pos = log.iter().position(|e| e == "unlink_src").unwrap();
        let first_dst_sync = log.iter().position(|e| e == "sync_dst_dir").unwrap();
        let src_sync_pos = log.iter().position(|e| e == "sync_src_dir").unwrap();
        assert!(first_dst_sync < unlink_pos);
        assert!(unlink_pos < src_sync_pos);

        // Also assert `sync_dst_dir < unlink_src < sync_src_dir` on the `hard_link` branch (TR-5 / INV-5).
        let hl_src = src_dir.join("HL_ORDER.JPG");
        let hl_dst = dst_dir.join("HL_ORDER.JPG");
        std::fs::write(&hl_src, b"HL-DATA").unwrap();
        let hl_events = std::sync::Mutex::new(Vec::<String>::new());
        let hl_outcome = place_file_no_overwrite_same_fs_with(
            &hl_src,
            &hl_dst,
            false,
            |p| {
                hl_events.lock().unwrap().push("unlink_src".into());
                std::fs::remove_file(p)
            },
            &|d| {
                let tag = if d == dst_dir {
                    "sync_dst_dir"
                } else {
                    "sync_src_dir"
                };
                hl_events.lock().unwrap().push(tag.into());
                sync_dir(d)
            },
        )
        .unwrap();
        assert_eq!(hl_outcome, MoveOutcome::Moved);
        let hl_log = hl_events.into_inner().unwrap();
        let hl_unlink = hl_log.iter().position(|e| e == "unlink_src").unwrap();
        let hl_dst_sync = hl_log.iter().position(|e| e == "sync_dst_dir").unwrap();
        let hl_src_sync = hl_log.iter().position(|e| e == "sync_src_dir").unwrap();
        assert!(hl_dst_sync < hl_unlink);
        assert!(hl_unlink < hl_src_sync);
    }

    #[test]
    fn copy_file_atomic_no_overwrite_preserves_source_blocks_collisions_and_verifies_size() {
        let dir = TempDir::new().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst/nested");
        std::fs::create_dir_all(&src_dir).unwrap();

        let src = src_dir.join("INGEST.JPG");
        let payload = vec![0x42u8; 80_000];
        std::fs::write(&src, &payload).unwrap();
        let fixed_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_710_000_000);
        {
            let f = std::fs::File::options().write(true).open(&src).unwrap();
            f.set_times(std::fs::FileTimes::new().set_modified(fixed_mtime))
                .unwrap();
        }

        // Size verification failure aborts, cleans `.ingtmp`, and leaves `src` intact.
        let dst_bad = dst_dir.join("BAD.JPG");
        let err = copy_file_atomic_no_overwrite_with(
            &src,
            &dst_bad,
            |tmp| {
                let mut f = std::fs::File::options().append(true).open(tmp)?;
                f.write_all(b"EXTRA")?;
                Ok(())
            },
            &sync_dir,
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidData);
        assert!(!dst_bad.exists());
        assert_eq!(std::fs::read(&src).unwrap(), payload);

        // Normal copy creates parent dir, preserves bytes and mtime, and leaves `src` untouched.
        let dst = dst_dir.join("INGEST.JPG");
        assert_eq!(
            copy_file_atomic_no_overwrite(&src, &dst).unwrap(),
            CopyOutcome::Copied(payload.len() as u64)
        );
        assert_eq!(std::fs::read(&src).unwrap(), payload);
        assert_eq!(std::fs::read(&dst).unwrap(), payload);
        assert_eq!(
            std::fs::metadata(&dst).unwrap().modified().unwrap(),
            fixed_mtime
        );

        // Existing destination file triggers Collision without overwriting.
        let dst_existing = dst_dir.join("EXISTING.JPG");
        std::fs::write(&dst_existing, b"KEEP-ME").unwrap();
        assert_eq!(
            copy_file_atomic_no_overwrite(&src, &dst_existing).unwrap(),
            CopyOutcome::Collision
        );
        assert_eq!(std::fs::read(&dst_existing).unwrap(), b"KEEP-ME");

        // Dangling symlink triggers Collision without overwriting.
        #[cfg(unix)]
        {
            let dangling = dst_dir.join("DANGLING.JPG");
            std::os::unix::fs::symlink(dir.path().join("missing-target"), &dangling).unwrap();
            assert_eq!(
                copy_file_atomic_no_overwrite(&src, &dangling).unwrap(),
                CopyOutcome::Collision
            );
            assert!(
                std::fs::symlink_metadata(&dangling)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }

        let leftover_ingtmps: Vec<_> = std::fs::read_dir(&dst_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".ingtmp"))
            .collect();
        assert!(leftover_ingtmps.is_empty());
    }
}
