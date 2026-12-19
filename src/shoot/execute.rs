use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use rayon::prelude::*;
use sha2::{Digest, Sha256};

use crate::config::{ExportPreset, is_safe_path_component};
use crate::export::{
    ExportError, compute_export_fingerprint, export_filename, export_photo_atomic,
};
use crate::fs_atomic::sync_dir;
use crate::model::{EditParams, FolderSlot, Mark};
use crate::shoot::manifest::ExportRecord;
use crate::shoot::{
    Shoot, ShootError, TargetLeafKind, ensure_no_symlink_components, ensure_slot_dir_no_symlink,
    path_folder_slot, reconcile_shoot_in_place, slot_dir,
};

static MOVE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
const COPY_BUF_BYTES: usize = 64 * 1024;

/// Progress event emitted during `execute_shoot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteProgress {
    pub stage: String,
    pub completed: usize,
    pub total: usize,
}

/// Non-fatal file collision encountered while moving a photo into its target folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecuteConflict {
    pub stem: String,
    pub reason: String,
}

/// Aggregate result summary returned by `execute_shoot`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecuteSummary {
    pub moved: usize,
    pub exported: usize,
    pub skipped: usize,
    pub removed_exports: usize,
    pub conflicts: Vec<ExecuteConflict>,
    pub errors: Vec<String>,
}

fn emit_progress(
    sender: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
    stage: &str,
    completed: usize,
    total: usize,
) {
    if let Some(tx) = sender {
        let _ = tx.send(ExecuteProgress {
            stage: stage.to_string(),
            completed,
            total,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveOutcome {
    Moved,
    Collision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenameNoReplace {
    Moved,
    Collision,
    Unsupported,
}

fn normalized_parent(path: &Path) -> Option<&Path> {
    let parent = path.parent()?;
    if parent.as_os_str().is_empty() {
        Some(Path::new("."))
    } else {
        Some(parent)
    }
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
            // CR-0003 INV-5 / TR-5: sync destination directory BEFORE unlinking `src`.
            if let Some(dst_dir) = normalized_parent(dst) {
                sync_fn(dst_dir)?;
            }
            // CR-0003 INV-3 / TR-4: NEVER delete `dst` if `remove_file(src)` fails.
            remove_src(src)?;
            if let Some(src_dir) = normalized_parent(src)
                && Some(src_dir) != normalized_parent(dst)
            {
                sync_fn(src_dir)?;
            }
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

fn sha256_file(path: &Path) -> std::io::Result<(u64, [u8; 32])> {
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

    let file_name = dst.file_name().and_then(|s| s.to_str()).unwrap_or("photo");
    let pid = std::process::id();

    let mut tmp_path = None;
    let mut src_hash = [0u8; 32];
    for attempt in 0..32u32 {
        let seq = MOVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dst_dir.join(format!(".{file_name}.{pid}.{seq}.{attempt}.mvtmp"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut dst_file) => {
                let copy_res = (|| -> std::io::Result<[u8; 32]> {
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
                })();
                drop(dst_file);
                match copy_res {
                    Ok(digest) => {
                        src_hash = digest;
                        tmp_path = Some(candidate);
                        break;
                    }
                    Err(err) => {
                        let _ = std::fs::remove_file(&candidate);
                        return Err(err);
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let Some(tmp) = tmp_path else {
        return Err(std::io::Error::new(
            ErrorKind::AlreadyExists,
            "failed to allocate temporary move file",
        ));
    };

    if let Err(err) = before_verify(&tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    // CR-0003 INV-4 / EDGE-3: re-read temp file and verify length + SHA-256 before placing at `dst`.
    let (verify_len, verify_hash) = match sha256_file(&tmp) {
        Ok(res) => res,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    };
    if verify_len != src_len || verify_hash != src_hash {
        let _ = std::fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            format!(
                "copied temp file failed verification for {} (expected {src_len} bytes, got {verify_len})",
                src.display()
            ),
        ));
    }

    match place_file_no_overwrite_same_fs_with(
        &tmp,
        dst,
        true,
        |p| std::fs::remove_file(p),
        sync_fn,
    ) {
        Ok(MoveOutcome::Moved) => {}
        Ok(MoveOutcome::Collision) => {
            let _ = std::fs::remove_file(&tmp);
            return Ok(MoveOutcome::Collision);
        }
        Err(err) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(err);
        }
    }

    // Preserve exact source permissions on `dst` AFTER placement (avoids Windows READONLY unlink trap on `.mvtmp`),
    // then sync `dst_dir` before removing `src`.
    let _ = std::fs::set_permissions(dst, src_perms);
    sync_fn(dst_dir)?;

    // CR-0003 INV-3 / TR-4: NEVER delete `dst` if `remove_file(src)` fails.
    remove_src(src)?;
    if let Some(src_dir) = normalized_parent(src)
        && src_dir != dst_dir
    {
        sync_fn(src_dir)?;
    }
    Ok(MoveOutcome::Moved)
}

fn copy_atomic_then_remove(src: &Path, dst: &Path) -> std::io::Result<MoveOutcome> {
    copy_atomic_then_remove_with(src, dst, |_| Ok(()), |p| std::fs::remove_file(p), &sync_dir)
}

fn move_file_no_overwrite(src: &Path, dst: &Path) -> std::io::Result<MoveOutcome> {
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

struct PendingFileMove {
    is_jpeg: bool,
    src: PathBuf,
    dst: PathBuf,
}

fn collect_pending_moves(root: &Path, photo: &crate::shoot::PhotoItem) -> Vec<PendingFileMove> {
    let target = photo.mark.target_folder();
    let target_dir = slot_dir(root, target);
    let mut moves = Vec::with_capacity(2);

    for (is_jpeg, path_opt) in [
        (true, photo.jpeg_path.as_deref()),
        (false, photo.raw_path.as_deref()),
    ] {
        let Some(src) = path_opt else {
            continue;
        };
        if path_folder_slot(root, src) != Some(target)
            && let Some(file_name) = src.file_name()
        {
            moves.push(PendingFileMove {
                is_jpeg,
                src: src.to_path_buf(),
                dst: target_dir.join(file_name),
            });
        }
    }

    moves
}

/// Holds an OS-level advisory lock on `<lock_dir>/<sha256(canonical_root)>.lock` for `execute_shoot`.
///
/// Dropping this guard closes the file handle (releasing the kernel lock) without unlinking the lockfile.
pub(crate) struct ShootExecuteLock {
    _file: std::fs::File,
    #[cfg(test)]
    lock_path: PathBuf,
}

/// Returns the primary per-user cache lock directory (`<cache_dir>/iv/locks`), falling back to a private temp dir.
pub(crate) fn default_lock_dir() -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("", "", "iv") {
        proj.cache_dir().join("locks")
    } else {
        fallback_temp_lock_dir()
    }
}

fn fallback_temp_lock_dir() -> PathBuf {
    #[cfg(unix)]
    {
        // SAFETY: `libc::geteuid()` is always safe and cannot fail.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("iv-locks-{uid}"))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("iv-locks")
    }
}

fn is_lock_dir_fallback_error(err: &std::io::Error) -> bool {
    if matches!(
        err.kind(),
        ErrorKind::PermissionDenied | ErrorKind::ReadOnlyFilesystem
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        if err.raw_os_error() == Some(libc::EROFS) {
            return true;
        }
    }
    false
}

fn verify_lock_dir_metadata(lock_dir: &Path, verify_owner: bool) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(lock_dir)?;
    if meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("refusing symlink lock directory: {}", lock_dir.display()),
        ));
    }
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            ErrorKind::NotADirectory,
            format!(
                "lock directory path is not a directory: {}",
                lock_dir.display()
            ),
        ));
    }
    #[cfg(unix)]
    if verify_owner {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `libc::geteuid()` is always safe and cannot fail.
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(std::io::Error::new(
                ErrorKind::PermissionDenied,
                format!(
                    "refusing temp lock directory owned by another user: {}",
                    lock_dir.display()
                ),
            ));
        }
    }
    let _ = verify_owner;
    Ok(())
}

fn ensure_safe_lock_dir(lock_dir: &Path, verify_owner: bool) -> std::io::Result<()> {
    match std::fs::symlink_metadata(lock_dir) {
        Ok(_) => verify_lock_dir_metadata(lock_dir, verify_owner),
        Err(err) if err.kind() == ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(lock_dir)?;
            verify_lock_dir_metadata(lock_dir, verify_owner)
        }
        Err(err) => Err(err),
    }
}

fn canonical_shoot_lock_filename(root: &Path) -> String {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    let mut hex = String::with_capacity(69);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex.push_str(".lock");
    hex
}

fn acquire_execute_lock_in_inner(
    lock_dir: &Path,
    root: &Path,
    verify_owner: bool,
) -> Result<ShootExecuteLock, ShootError> {
    ensure_safe_lock_dir(lock_dir, verify_owner)?;
    let lock_path = lock_dir.join(canonical_shoot_lock_filename(root));

    match std::fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(ShootError::Io(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "refusing symlink or non-file lockfile: {}",
                    lock_path.display()
                ),
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(ShootError::Io(err)),
    }

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = open_opts.open(&lock_path)?;

    match file.try_lock() {
        Ok(()) => Ok(ShootExecuteLock {
            _file: file,
            #[cfg(test)]
            lock_path,
        }),
        Err(std::fs::TryLockError::WouldBlock) => Err(ShootError::ShootLocked(root.to_path_buf())),
        Err(std::fs::TryLockError::Error(err)) => Err(ShootError::Io(err)),
    }
}

/// Acquires the single-writer shoot execution lock inside `lock_dir`.
pub(crate) fn acquire_execute_lock_in(
    lock_dir: &Path,
    root: &Path,
) -> Result<ShootExecuteLock, ShootError> {
    acquire_execute_lock_in_inner(lock_dir, root, false)
}

fn acquire_execute_lock_with_fallback(
    primary_dir: &Path,
    fallback_dir: &Path,
    root: &Path,
) -> Result<ShootExecuteLock, ShootError> {
    match acquire_execute_lock_in(primary_dir, root) {
        Ok(lock) => Ok(lock),
        Err(ShootError::Io(err)) if is_lock_dir_fallback_error(&err) => {
            tracing::warn!(
                primary = %primary_dir.display(),
                fallback = %fallback_dir.display(),
                error = %err,
                "primary lock directory is unwritable; falling back to private temp lock directory"
            );
            acquire_execute_lock_in_inner(fallback_dir, root, true)
        }
        Err(err) => Err(err),
    }
}

/// Acquires the single-writer shoot execution lock under the user cache directory (with private temp fallback).
pub(crate) fn acquire_execute_lock(root: &Path) -> Result<ShootExecuteLock, ShootError> {
    acquire_execute_lock_with_fallback(&default_lock_dir(), &fallback_temp_lock_dir(), root)
}

fn is_fatal_storage_error(root: &Path, err: &std::io::Error) -> bool {
    if !root.is_dir() {
        return true;
    }
    if matches!(
        err.kind(),
        ErrorKind::ReadOnlyFilesystem | ErrorKind::StorageFull | ErrorKind::BrokenPipe
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        if matches!(
            err.raw_os_error(),
            Some(
                libc::EIO | libc::ENODEV | libc::ENXIO | libc::EROFS | libc::ENOSPC | libc::ESTALE
            )
        ) {
            return true;
        }
    }
    false
}

fn apply_pair_rollback<F>(
    root: &Path,
    photo: &mut crate::shoot::PhotoItem,
    moved_pairs: Vec<(bool, PathBuf, PathBuf)>,
    summary: &mut ExecuteSummary,
    manifest_dirty: &mut bool,
    mut rollback_fn: F,
) -> Option<std::io::Error>
where
    F: FnMut(&Path, &Path) -> std::io::Result<MoveOutcome>,
{
    let mut fatal_err = None;
    let mut rollback_failed = false;

    for (is_jpeg, orig_src, moved_dst) in moved_pairs.into_iter().rev() {
        match rollback_fn(&moved_dst, &orig_src) {
            Ok(MoveOutcome::Moved) => {
                if is_jpeg {
                    photo.jpeg_path = Some(orig_src);
                } else {
                    photo.raw_path = Some(orig_src);
                }
            }
            Ok(MoveOutcome::Collision) => {
                rollback_failed = true;
                if is_jpeg {
                    photo.jpeg_path = Some(moved_dst.clone());
                } else {
                    photo.raw_path = Some(moved_dst.clone());
                }
                summary.errors.push(format!(
                    "failed to roll back {} -> {} for '{}': destination already exists",
                    moved_dst.display(),
                    orig_src.display(),
                    photo.stem
                ));
            }
            Err(err) => {
                rollback_failed = true;
                if is_jpeg {
                    photo.jpeg_path = Some(moved_dst.clone());
                } else {
                    photo.raw_path = Some(moved_dst.clone());
                }
                summary.errors.push(format!(
                    "failed to roll back {} -> {} for '{}': {err}",
                    moved_dst.display(),
                    orig_src.display(),
                    photo.stem
                ));
                if fatal_err.is_none() && is_fatal_storage_error(root, &err) {
                    fatal_err = Some(err);
                }
            }
        }
    }

    if rollback_failed {
        align_partial_pair_state(root, photo, manifest_dirty);
    }

    fatal_err
}

fn align_partial_pair_state(
    root: &Path,
    photo: &mut crate::shoot::PhotoItem,
    manifest_dirty: &mut bool,
) {
    // Align `physical_folder` with `pair_candidates` precedence (JPEG slot if present, else RAW slot).
    let preferred_path = photo.jpeg_path.as_deref().or(photo.raw_path.as_deref());
    if let Some(slot) = preferred_path.and_then(|p| path_folder_slot(root, p)) {
        photo.physical_folder = slot;
    }
    photo.mark_dirty = true;
    *manifest_dirty = true;
}

fn record_partial_moved_pairs(
    root: &Path,
    photo: &mut crate::shoot::PhotoItem,
    moved_pairs: Vec<(bool, PathBuf, PathBuf)>,
    manifest_dirty: &mut bool,
) {
    if moved_pairs.is_empty() {
        return;
    }
    for (is_jpeg, _, moved_dst) in moved_pairs {
        if is_jpeg {
            photo.jpeg_path = Some(moved_dst);
        } else {
            photo.raw_path = Some(moved_dst);
        }
    }
    align_partial_pair_state(root, photo, manifest_dirty);
}

fn run_moves(
    shoot: &mut Shoot,
    summary: &mut ExecuteSummary,
    progress: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
) -> Option<std::io::Error> {
    let total_moves = shoot
        .photos
        .iter()
        .filter(|p| !collect_pending_moves(&shoot.root, p).is_empty())
        .count();
    let mut completed = 0usize;
    if total_moves > 0 {
        emit_progress(progress, "moving", 0, total_moves);
    }

    let root = shoot.root.clone();
    if !root.is_dir() {
        return Some(std::io::Error::new(
            ErrorKind::NotFound,
            format!(
                "shoot root directory is no longer accessible: {}",
                root.display()
            ),
        ));
    }
    for photo in &mut shoot.photos {
        let target = photo.mark.target_folder();
        let pending = collect_pending_moves(&root, photo);

        if pending.is_empty() {
            if photo.physical_folder != target
                || photo.last_executed_folder != Some(target)
                || photo.mark_dirty
            {
                photo.physical_folder = target;
                photo.last_executed_folder = Some(target);
                photo.mark_dirty = false;
                shoot.manifest_dirty = true;
            }
            continue;
        }

        // CR-0003 INV-6 / TR-7 / EDGE-6: reject symlinked slot dirs (source or target) before probing or create_dir_all.
        let mut symlink_err = ensure_slot_dir_no_symlink(&root, target).err();
        if symlink_err.is_none() {
            for item in &pending {
                if let Some(src_slot) = path_folder_slot(&root, &item.src)
                    && let Err(err) = ensure_slot_dir_no_symlink(&root, src_slot)
                {
                    symlink_err = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = symlink_err {
            if is_fatal_storage_error(&root, &err) {
                return Some(err);
            }
            summary.errors.push(format!(
                "refusing symlinked slot folder for '{}': {err}",
                photo.stem
            ));
            completed += 1;
            emit_progress(progress, "moving", completed, total_moves);
            continue;
        }

        if let Some(collided) = pending.iter().find(|m| path_exists_no_follow(&m.dst)) {
            summary.conflicts.push(ExecuteConflict {
                stem: photo.stem.clone(),
                reason: format!("destination already exists: {}", collided.dst.display()),
            });
            completed += 1;
            emit_progress(progress, "moving", completed, total_moves);
            continue;
        }

        if !root.is_dir() {
            return Some(std::io::Error::new(
                ErrorKind::NotFound,
                format!(
                    "shoot root directory is no longer accessible: {}",
                    root.display()
                ),
            ));
        }
        let target_dir = slot_dir(&root, target);
        if target != FolderSlot::Root
            && let Err(err) = std::fs::create_dir(&target_dir)
            && !(err.kind() == ErrorKind::AlreadyExists
                && std::fs::symlink_metadata(&target_dir).is_ok_and(|m| m.is_dir()))
        {
            if is_fatal_storage_error(&root, &err) {
                return Some(err);
            }
            summary.errors.push(format!(
                "failed to create target folder {}: {err}",
                target_dir.display()
            ));
            completed += 1;
            emit_progress(progress, "moving", completed, total_moves);
            continue;
        }

        let mut moved_pairs: Vec<(bool, PathBuf, PathBuf)> = Vec::with_capacity(pending.len());
        let mut aborted = false;

        for item in pending {
            match move_file_no_overwrite(&item.src, &item.dst) {
                Ok(MoveOutcome::Moved) => {
                    moved_pairs.push((item.is_jpeg, item.src, item.dst));
                }
                Ok(MoveOutcome::Collision) => {
                    let rb_fatal = apply_pair_rollback(
                        &root,
                        photo,
                        std::mem::take(&mut moved_pairs),
                        summary,
                        &mut shoot.manifest_dirty,
                        move_file_no_overwrite,
                    );
                    summary.conflicts.push(ExecuteConflict {
                        stem: photo.stem.clone(),
                        reason: format!("destination already exists: {}", item.dst.display()),
                    });
                    if let Some(fatal) = rb_fatal {
                        return Some(fatal);
                    }
                    aborted = true;
                    break;
                }
                Err(err) => {
                    summary.errors.push(format!(
                        "failed to move {} -> {}: {err}",
                        item.src.display(),
                        item.dst.display()
                    ));
                    if is_fatal_storage_error(&root, &err) {
                        record_partial_moved_pairs(
                            &root,
                            photo,
                            std::mem::take(&mut moved_pairs),
                            &mut shoot.manifest_dirty,
                        );
                        return Some(err);
                    }
                    let rb_fatal = apply_pair_rollback(
                        &root,
                        photo,
                        std::mem::take(&mut moved_pairs),
                        summary,
                        &mut shoot.manifest_dirty,
                        move_file_no_overwrite,
                    );
                    if let Some(fatal) = rb_fatal {
                        return Some(fatal);
                    }
                    aborted = true;
                    break;
                }
            }
        }

        if !aborted {
            for (is_jpeg, _, dst) in moved_pairs {
                if is_jpeg {
                    photo.jpeg_path = Some(dst);
                } else {
                    photo.raw_path = Some(dst);
                }
            }
            photo.physical_folder = target;
            photo.last_executed_folder = Some(target);
            photo.mark_dirty = false;
            shoot.manifest_dirty = true;
            summary.moved += 1;
        }

        completed += 1;
        emit_progress(progress, "moving", completed, total_moves);
    }

    None
}

struct ExportJob {
    photo_idx: usize,
    src_jpeg: PathBuf,
    edit: EditParams,
    preset: ExportPreset,
    out_dir: PathBuf,
    stem: String,
    fingerprint: String,
    old_filename: Option<String>,
}

fn run_exports_with<F>(
    shoot: &mut Shoot,
    presets: &[ExportPreset],
    summary: &mut ExecuteSummary,
    progress: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
    export_fn: &F,
) -> Option<std::io::Error>
where
    F: Fn(&Path, &EditParams, &ExportPreset, &Path, &str) -> Result<String, ExportError> + Sync,
{
    let mut seen_names = HashSet::new();
    let mut enabled_presets = Vec::new();
    for preset in presets {
        if !preset.enabled || !seen_names.insert(preset.name.as_str()) {
            continue;
        }
        if !is_safe_path_component(&preset.name) {
            summary.errors.push(format!(
                "refusing unsafe export preset name {:?}",
                preset.name
            ));
            continue;
        }
        enabled_presets.push(preset);
    }

    if enabled_presets.is_empty() {
        return None;
    }

    let mut jobs = Vec::new();

    for (photo_idx, photo) in shoot.photos.iter().enumerate() {
        if photo.mark != Mark::Keep {
            continue;
        }
        let Some(src_jpeg) = photo.jpeg_path.as_deref() else {
            continue;
        };

        for &preset in &enabled_presets {
            let expected_filename = export_filename(&photo.stem, preset.format);
            if !is_safe_path_component(&expected_filename) {
                summary.errors.push(format!(
                    "refusing unsafe export filename {:?} for '{}' ({})",
                    expected_filename, photo.stem, preset.name
                ));
                continue;
            }
            let old_filename = photo
                .exports
                .get(&preset.name)
                .and_then(|rec| (rec.filename != expected_filename).then(|| rec.filename.clone()));
            if let Some(ref old_name) = old_filename
                && !is_safe_path_component(old_name)
            {
                summary.errors.push(format!(
                    "refusing unsafe stale export filename {:?} for '{}' ({})",
                    old_name, photo.stem, preset.name
                ));
                continue;
            }
            // CR-0003 INV-6 / TR-7 / EDGE-7 / INV-9: reject symlinks for both expected output and superseded old export,
            // and abort fast on fatal storage errors.
            if let Err(err) = ensure_no_symlink_components(
                &shoot.root,
                &["exported", &preset.name, &expected_filename],
                TargetLeafKind::RegularFile,
            ) {
                if is_fatal_storage_error(&shoot.root, &err) {
                    return Some(err);
                }
                summary.errors.push(format!(
                    "refusing symlink export target for '{}' ({}): {err}",
                    photo.stem, preset.name
                ));
                continue;
            }
            if let Some(ref old_name) = old_filename
                && let Err(err) = ensure_no_symlink_components(
                    &shoot.root,
                    &["exported", &preset.name, old_name],
                    TargetLeafKind::RegularFile,
                )
            {
                if is_fatal_storage_error(&shoot.root, &err) {
                    return Some(err);
                }
                summary.errors.push(format!(
                    "refusing symlink stale export target {:?} for '{}' ({}): {err}",
                    old_name, photo.stem, preset.name
                ));
                continue;
            }

            let fingerprint = match compute_export_fingerprint(src_jpeg, &photo.edit, preset) {
                Ok(fp) => fp,
                Err(err) if is_fatal_storage_error(&shoot.root, &err) => {
                    return Some(err);
                }
                Err(err) => {
                    summary.errors.push(format!(
                        "failed to fingerprint '{}' ({}): {err}",
                        photo.stem, preset.name
                    ));
                    continue;
                }
            };

            let out_dir = shoot.root.join("exported").join(&preset.name);
            let is_up_to_date = photo.exports.get(&preset.name).is_some_and(|rec| {
                !rec.fingerprint.is_empty()
                    && rec.fingerprint == fingerprint
                    && rec.filename == expected_filename
                    && out_dir.join(&rec.filename).is_file()
            });

            if is_up_to_date {
                summary.skipped += 1;
                continue;
            }

            jobs.push(ExportJob {
                photo_idx,
                src_jpeg: src_jpeg.to_path_buf(),
                edit: photo.edit,
                preset: preset.clone(),
                out_dir,
                stem: photo.stem.clone(),
                fingerprint,
                old_filename,
            });
        }
    }

    if jobs.is_empty() {
        return None;
    }

    let total = jobs.len();
    let completed = AtomicUsize::new(0);
    let abort_flag = AtomicBool::new(false);
    let shoot_root = shoot.root.clone();
    emit_progress(progress, "exporting", 0, total);

    let results: Vec<_> = jobs
        .par_iter()
        .map(|job| {
            // CR-0003 INV-9 / TR-6 / EDGE-10: halt remaining queued Rayon jobs once fatal storage error occurs.
            if abort_flag.load(Ordering::Acquire) {
                return None;
            }
            let res = export_fn(
                &job.src_jpeg,
                &job.edit,
                &job.preset,
                &job.out_dir,
                &job.stem,
            );
            if let Err(ExportError::Io(ref io_err)) = res
                && is_fatal_storage_error(&shoot_root, io_err)
            {
                abort_flag.store(true, Ordering::Release);
            }
            let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
            emit_progress(progress, "exporting", done, total);
            Some(res)
        })
        .collect();

    let mut fatal_err: Option<std::io::Error> = None;
    for (job, res_opt) in jobs.into_iter().zip(results) {
        let Some(res) = res_opt else {
            continue;
        };
        match res {
            Ok(filename) => {
                if fatal_err.is_none()
                    && let Some(old_name) = job.old_filename
                {
                    let old_path = job.out_dir.join(&old_name);
                    match std::fs::remove_file(&old_path) {
                        Ok(()) => summary.removed_exports += 1,
                        Err(err) if err.kind() == ErrorKind::NotFound => {}
                        Err(err) => {
                            summary.errors.push(format!(
                                "failed to remove superseded export {}: {err}",
                                old_path.display()
                            ));
                            if is_fatal_storage_error(&shoot_root, &err) {
                                fatal_err = Some(err);
                            }
                        }
                    }
                }
                shoot.photos[job.photo_idx].exports.insert(
                    job.preset.name,
                    ExportRecord {
                        filename,
                        fingerprint: job.fingerprint,
                    },
                );
                summary.exported += 1;
                shoot.manifest_dirty = true;
            }
            Err(ExportError::Io(io_err)) => {
                let is_fatal = is_fatal_storage_error(&shoot_root, &io_err);
                summary.errors.push(format!(
                    "failed to export '{}' ({}): {io_err}",
                    job.stem, job.preset.name
                ));
                if is_fatal && fatal_err.is_none() {
                    fatal_err = Some(io_err);
                }
            }
            Err(err) => {
                summary.errors.push(format!(
                    "failed to export '{}' ({}): {err}",
                    job.stem, job.preset.name
                ));
            }
        }
    }

    fatal_err
}

fn clean_one_tracked_export(
    root: &Path,
    preset_name: &str,
    filename: &str,
    summary: &mut ExecuteSummary,
    manifest_dirty: &mut bool,
) -> (bool, Option<std::io::Error>) {
    if !is_safe_path_component(preset_name) || !is_safe_path_component(filename) {
        summary.errors.push(format!(
            "refusing unsafe stale export path ({preset_name:?}, {filename:?})"
        ));
        return (false, None);
    }
    // CR-0003 INV-6 / TR-7 / EDGE-7: never unlink through a symlink inside `exported/`.
    if let Err(err) = ensure_no_symlink_components(
        root,
        &["exported", preset_name, filename],
        TargetLeafKind::RegularFile,
    ) {
        if is_fatal_storage_error(root, &err) {
            return (false, Some(err));
        }
        summary.errors.push(format!(
            "refusing symlink stale export path ({preset_name:?}, {filename:?}): {err}"
        ));
        return (false, None);
    }
    let path = root.join("exported").join(preset_name).join(filename);
    match std::fs::remove_file(&path) {
        Ok(()) => {
            summary.removed_exports += 1;
            *manifest_dirty = true;
            (true, None)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            *manifest_dirty = true;
            (true, None)
        }
        Err(err) => {
            summary.errors.push(format!(
                "failed to remove stale export {}: {err}",
                path.display()
            ));
            let fatal = is_fatal_storage_error(root, &err).then_some(err);
            (false, fatal)
        }
    }
}

fn run_cleanup(
    shoot: &mut Shoot,
    summary: &mut ExecuteSummary,
    progress: &Option<crossbeam_channel::Sender<ExecuteProgress>>,
) -> Option<std::io::Error> {
    let pending_orphan_count = shoot.stale_exports_to_clean.len();
    let pending_non_keep_count: usize = shoot
        .photos
        .iter()
        .filter(|p| p.mark != Mark::Keep || p.jpeg_path.is_none())
        .map(|p| p.exports.len())
        .sum();
    let total = pending_orphan_count + pending_non_keep_count;
    if total == 0 {
        return None;
    }

    let mut completed = 0usize;
    emit_progress(progress, "cleaning", 0, total);

    let mut orphan_iter = std::mem::take(&mut shoot.stale_exports_to_clean).into_iter();
    while let Some((preset_name, filename)) = orphan_iter.next() {
        let (removed, fatal) = clean_one_tracked_export(
            &shoot.root,
            &preset_name,
            &filename,
            summary,
            &mut shoot.manifest_dirty,
        );
        if !removed {
            shoot.stale_exports_to_clean.push((preset_name, filename));
        }
        completed += 1;
        emit_progress(progress, "cleaning", completed, total);
        if let Some(err) = fatal {
            shoot.stale_exports_to_clean.extend(orphan_iter);
            return Some(err);
        }
    }

    for photo in &mut shoot.photos {
        if (photo.mark == Mark::Keep && photo.jpeg_path.is_some()) || photo.exports.is_empty() {
            continue;
        }
        let mut exports_iter = std::mem::take(&mut photo.exports).into_iter();
        while let Some((preset_name, rec)) = exports_iter.next() {
            let (removed, fatal) = clean_one_tracked_export(
                &shoot.root,
                &preset_name,
                &rec.filename,
                summary,
                &mut shoot.manifest_dirty,
            );
            if !removed {
                photo.exports.insert(preset_name, rec);
            }
            completed += 1;
            emit_progress(progress, "cleaning", completed, total);
            if let Some(err) = fatal {
                photo.exports.extend(exports_iter);
                return Some(err);
            }
        }
    }

    None
}

fn execute_phases_with<F>(
    shoot: &mut Shoot,
    presets: &[ExportPreset],
    progress: Option<crossbeam_channel::Sender<ExecuteProgress>>,
    export_fn: F,
) -> Result<ExecuteSummary, ShootError>
where
    F: Fn(&Path, &EditParams, &ExportPreset, &Path, &str) -> Result<String, ExportError> + Sync,
{
    let mut summary = ExecuteSummary::default();

    // CR-0003 INV-9 / TR-6: checkpoint `.iv.json` after each phase and skip downstream phases on fatal error.
    if let Some(fatal_err) = run_moves(shoot, &mut summary, &progress) {
        if shoot.root.is_dir() {
            let _ = shoot.save_if_dirty();
        }
        return Err(ShootError::Io(fatal_err));
    }
    shoot.save_if_dirty()?;

    if let Some(fatal_err) = run_cleanup(shoot, &mut summary, &progress) {
        if shoot.root.is_dir() {
            let _ = shoot.save_if_dirty();
        }
        return Err(ShootError::Io(fatal_err));
    }
    shoot.save_if_dirty()?;

    if let Some(fatal_err) = run_exports_with(shoot, presets, &mut summary, &progress, &export_fn) {
        if shoot.root.is_dir() {
            let _ = shoot.save_if_dirty();
        }
        return Err(ShootError::Io(fatal_err));
    }

    shoot.save_if_dirty()?;
    Ok(summary)
}

/// Executes staged culling moves, parallel incremental preset exports, and stale cleanup idempotently.
pub fn execute_shoot(
    shoot: &mut Shoot,
    presets: &[ExportPreset],
    progress: Option<crossbeam_channel::Sender<ExecuteProgress>>,
) -> Result<ExecuteSummary, ShootError> {
    let _lock = acquire_execute_lock(&shoot.root)?;
    reconcile_shoot_in_place(shoot)?;
    execute_phases_with(shoot, presets, progress, export_photo_atomic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ExportFormat, ExportPreset};
    use crate::model::{EditParams, FolderSlot, Mark};
    use crate::shoot::manifest::{
        MANIFEST_FILENAME, MANIFEST_VERSION, Manifest, PhotoRecord, StaleExportRecord,
        load_manifest, save_manifest_atomic,
    };
    use crate::shoot::open_shoot;
    use crate::test_fixtures::{sample_presets as test_presets, write_solid_jpeg};
    use std::collections::BTreeMap;
    use std::path::Path;
    use tempfile::TempDir;

    fn write_test_jpeg(path: &Path, fill: u8) {
        write_solid_jpeg(path, 16, 12, [fill, fill, fill]);
    }

    fn write_dummy_raw(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"DUMMY_RAW_BYTES").unwrap();
    }

    #[test]
    fn execute_is_idempotent_moves_pairs_lazily_and_cleans_only_tracked_stale_exports() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("A.JPG"), 120);
        write_dummy_raw(&root.join("A.RAF"));
        write_test_jpeg(&root.join("B.JPG"), 90);
        write_test_jpeg(&root.join("C.JPG"), 60);
        write_dummy_raw(&root.join("D.RAF"));

        let mut shoot = open_shoot(root).unwrap();
        let idx_a = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        let idx_b = shoot.photos.iter().position(|p| p.stem == "B").unwrap();
        let idx_d = shoot.photos.iter().position(|p| p.stem == "D").unwrap();
        shoot.set_mark(idx_a, Mark::Keep);
        shoot.set_mark(idx_b, Mark::Reject);
        shoot.set_mark(idx_d, Mark::Keep);
        // C remains Unmarked

        let presets = test_presets();

        // Run 1: move A pair & D to selected/, B to rejected/, export A.jpg only, keep trash/ absent
        let summary1 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(summary1.moved, 3);
        assert_eq!(summary1.exported, 1);
        assert_eq!(summary1.skipped, 0);
        assert_eq!(summary1.removed_exports, 0);
        assert!(summary1.conflicts.is_empty());
        assert!(summary1.errors.is_empty());

        assert!(root.join("selected/A.JPG").is_file());
        assert!(root.join("selected/A.RAF").is_file());
        assert!(root.join("selected/D.RAF").is_file());
        assert!(!root.join("A.JPG").exists());
        assert!(!root.join("A.RAF").exists());
        assert!(!root.join("D.RAF").exists());

        assert!(root.join("rejected/B.JPG").is_file());
        assert!(!root.join("B.JPG").exists());
        assert!(root.join("C.JPG").is_file());
        assert!(
            !root.join("trash").exists(),
            "trash/ must be created lazily"
        );

        assert!(root.join("exported/social/A.jpg").is_file());
        assert!(!root.join("exported/social/D.jpg").exists());
        assert!(!root.join("exported/web").exists());
        assert!(root.join(MANIFEST_FILENAME).is_file());
        assert_eq!(shoot.pending_change_count(&presets), 0);

        // Run 2: idempotent no-op
        let summary2 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(summary2.moved, 0);
        assert_eq!(summary2.exported, 0);
        assert_eq!(summary2.skipped, 1);
        assert_eq!(summary2.removed_exports, 0);
        assert!(summary2.conflicts.is_empty());
        assert!(summary2.errors.is_empty());

        // Run 3: place untracked user file, change A to Reject -> deletes only tracked A.jpg
        let manual_note = root.join("exported/social/manual_note.jpg");
        std::fs::write(&manual_note, b"USER_MANUAL_NOTE").unwrap();

        let idx_a = shoot.photos.iter().position(|p| p.stem == "A").unwrap();
        shoot.set_mark(idx_a, Mark::Reject);
        let summary3 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(summary3.moved, 1);
        assert_eq!(summary3.exported, 0);
        assert_eq!(summary3.removed_exports, 1);
        assert!(summary3.conflicts.is_empty());
        assert!(summary3.errors.is_empty());

        assert!(root.join("rejected/A.JPG").is_file());
        assert!(root.join("rejected/A.RAF").is_file());
        assert!(!root.join("selected/A.JPG").exists());
        assert!(!root.join("selected/A.RAF").exists());
        assert!(!root.join("exported/social/A.jpg").exists());
        assert_eq!(std::fs::read(&manual_note).unwrap(), b"USER_MANUAL_NOTE");
    }

    #[test]
    fn move_collision_reports_conflict_without_overwriting_unrelated_file() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("A.JPG"), 200);
        std::fs::create_dir_all(root.join("selected")).unwrap();
        let unrelated = b"UNRELATED_EXISTING_FILE_DO_NOT_OVERWRITE";
        std::fs::write(root.join("selected/A.JPG"), unrelated).unwrap();

        let mut photos = BTreeMap::new();
        photos.insert(
            "a".to_string(),
            PhotoRecord {
                stem: "A".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Root),
                mark_dirty: true,
                ..Default::default()
            },
        );
        save_manifest_atomic(
            root,
            &Manifest {
                version: MANIFEST_VERSION,
                photos,
                ..Default::default()
            },
        )
        .unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let summary = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(summary.conflicts.len(), 1);
        assert_eq!(summary.conflicts[0].stem, "A");
        assert_eq!(summary.moved, 0);
        assert_eq!(
            std::fs::read(root.join("selected/A.JPG")).unwrap(),
            unrelated
        );
        assert!(root.join("A.JPG").is_file());

        let photo_a = shoot.photos.iter().find(|p| p.stem == "A").unwrap();
        assert_eq!(photo_a.physical_folder, FolderSlot::Root);
        assert_eq!(photo_a.last_executed_folder, Some(FolderSlot::Root));
        assert!(photo_a.mark_dirty);
    }

    #[test]
    fn move_pair_collision_on_raw_leaves_both_jpeg_and_raw_intact() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("P.JPG"), 140);
        write_dummy_raw(&root.join("P.RAF"));
        std::fs::create_dir_all(root.join("selected")).unwrap();
        std::fs::write(root.join("selected/P.RAF"), b"UNRELATED_RAW").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let idx_p = shoot.photos.iter().position(|p| p.stem == "P").unwrap();
        shoot.set_mark(idx_p, Mark::Keep);

        let summary = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(summary.conflicts.len(), 1);
        assert_eq!(summary.conflicts[0].stem, "P");
        assert_eq!(summary.moved, 0);
        assert!(root.join("P.JPG").is_file());
        assert!(root.join("P.RAF").is_file());
        assert!(!root.join("selected/P.JPG").exists());
        assert_eq!(
            std::fs::read(root.join("selected/P.RAF")).unwrap(),
            b"UNRELATED_RAW"
        );
    }

    #[test]
    fn execute_reconciles_external_changes_and_emits_progress() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("selected/GONE.JPG"), 50);
        write_test_jpeg(&root.join("KEEP_ME.JPG"), 180);

        let presets = test_presets();
        let mut shoot = open_shoot(root).unwrap();
        let idx_keep = shoot
            .photos
            .iter()
            .position(|p| p.stem == "KEEP_ME")
            .unwrap();
        shoot.set_mark(idx_keep, Mark::Keep);
        shoot.set_edit(
            idx_keep,
            EditParams {
                exposure_ev: 0.5,
                ..Default::default()
            },
        );
        execute_shoot(&mut shoot, &presets, None).unwrap();
        assert!(root.join("exported/social/GONE.jpg").is_file());
        assert!(root.join("exported/social/KEEP_ME.jpg").is_file());

        // External disk mutations while shoot is open in memory
        std::fs::remove_file(root.join("selected/GONE.JPG")).unwrap();
        write_test_jpeg(&root.join("NEW_ADD.JPG"), 75);

        let (tx, rx) = crossbeam_channel::unbounded();
        let summary = execute_shoot(&mut shoot, &presets, Some(tx)).unwrap();
        assert_eq!(summary.removed_exports, 1);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.exported, 0);
        assert!(!root.join("exported/social/GONE.jpg").exists());
        assert!(shoot.photos.iter().any(|p| p.stem == "NEW_ADD"));

        let events: Vec<_> = rx.try_iter().collect();
        assert!(!events.is_empty());
    }

    #[test]
    fn execute_reexports_only_photos_whose_edit_changed() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        write_test_jpeg(&root.join("selected/ONE.JPG"), 100);
        write_test_jpeg(&root.join("selected/TWO.JPG"), 150);

        let presets = test_presets();
        let mut shoot = open_shoot(root).unwrap();
        let s1 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(s1.exported, 2);
        assert_eq!(s1.skipped, 0);

        let idx_one = shoot.photos.iter().position(|p| p.stem == "ONE").unwrap();
        shoot.set_edit(
            idx_one,
            EditParams {
                rotate_90: 1,
                ..Default::default()
            },
        );
        let s2 = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert_eq!(s2.exported, 1);
        assert_eq!(s2.skipped, 1);
    }

    // CR-0001 INV-2, TR-7, EDGE-12
    #[test]
    fn execute_refuses_unsafe_export_preset_and_manifest_paths_without_mutating_outside_files() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("selected/A.JPG"), 110);
        let victim = root.join("victim.txt");
        std::fs::write(&victim, b"do not delete").unwrap();
        let victim_sibling = root.join("selected/sibling.txt");
        std::fs::write(&victim_sibling, b"keep sibling").unwrap();

        let mut a_exports = BTreeMap::new();
        a_exports.insert(
            "social".to_string(),
            ExportRecord {
                filename: "../../victim.txt".to_string(),
                fingerprint: "old".to_string(),
            },
        );
        a_exports.insert(
            "../selected".to_string(),
            ExportRecord {
                filename: "sibling.txt".to_string(),
                fingerprint: "old".to_string(),
            },
        );
        let mut photos = BTreeMap::new();
        photos.insert(
            "a".to_string(),
            PhotoRecord {
                stem: "A".to_string(),
                mark: Mark::Keep,
                last_executed_folder: Some(FolderSlot::Selected),
                exports: a_exports.clone(),
                ..Default::default()
            },
        );
        save_manifest_atomic(
            root,
            &Manifest {
                version: MANIFEST_VERSION,
                photos,
                stale_exports: vec![
                    StaleExportRecord {
                        preset: "social".to_string(),
                        filename: "../../victim.txt".to_string(),
                    },
                    StaleExportRecord {
                        preset: "social".to_string(),
                        filename: victim.to_string_lossy().into_owned(),
                    },
                ],
            },
        )
        .unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let presets = vec![
            ExportPreset {
                name: "../selected".to_string(),
                format: ExportFormat::Jpeg,
                max_long_edge: 64,
                quality: 85,
                keep_exif: false,
                strip_gps: true,
                enabled: true,
                canvas_aspect: None,
                background: None,
                border_pct: 0,
            },
            ExportPreset {
                name: "social".to_string(),
                format: ExportFormat::Jpeg,
                max_long_edge: 64,
                quality: 85,
                keep_exif: false,
                strip_gps: true,
                enabled: true,
                canvas_aspect: None,
                background: None,
                border_pct: 0,
            },
        ];

        let summary = execute_shoot(&mut shoot, &presets, None).unwrap();
        assert!(
            summary.errors.len() >= 4,
            "expected errors for unsafe preset/old_filename/stale_exports, got {:?}",
            summary.errors
        );
        assert_eq!(summary.exported, 0);
        assert_eq!(summary.removed_exports, 0);
        assert_eq!(std::fs::read(&victim).unwrap(), b"do not delete");
        assert_eq!(std::fs::read(&victim_sibling).unwrap(), b"keep sibling");
        assert!(!root.join("selected/A.jpg").exists());
        assert!(!root.join("exported/social/A.jpg").exists());
        assert!(!shoot.manifest_dirty);
        assert_eq!(shoot.photos[0].exports, a_exports);
    }

    // CR-0001 INV-5, TR-6, EDGE-14
    #[test]
    fn stale_exports_survive_autosave_and_cleanup_runs_before_reexport_on_restore() {
        // Case A: delete OLD.JPG -> auto-save via NEW.JPG mark -> reopen -> execute cleans OLD.jpg
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("selected/OLD.JPG"), 90);
        write_test_jpeg(&root.join("NEW.JPG"), 120);
        let presets = test_presets();

        let mut shoot = open_shoot(root).unwrap();
        execute_shoot(&mut shoot, &presets, None).unwrap();
        assert!(root.join("exported/social/OLD.jpg").is_file());

        std::fs::remove_file(root.join("selected/OLD.JPG")).unwrap();
        let mut shoot2 = open_shoot(root).unwrap();
        let idx_new = shoot2.photos.iter().position(|p| p.stem == "NEW").unwrap();
        shoot2.set_mark(idx_new, Mark::Keep);
        shoot2.save_if_dirty().unwrap();

        let manifest_mid = load_manifest(root).unwrap().unwrap();
        assert_eq!(
            manifest_mid.stale_exports,
            vec![StaleExportRecord {
                preset: "social".to_string(),
                filename: "OLD.jpg".to_string(),
            }]
        );

        let mut shoot3 = open_shoot(root).unwrap();
        let s3 = execute_shoot(&mut shoot3, &presets, None).unwrap();
        assert_eq!(s3.removed_exports, 1);
        assert!(!root.join("exported/social/OLD.jpg").exists());
        assert!(shoot3.stale_exports_to_clean.is_empty());
        let manifest_end = load_manifest(root).unwrap().unwrap();
        assert!(manifest_end.stale_exports.is_empty());

        // Case B: delete OLD.JPG -> auto-save -> restore OLD.JPG before execute -> fresh export survives
        let dir_b = TempDir::new().unwrap();
        let root_b = dir_b.path();
        write_test_jpeg(&root_b.join("selected/OLD.JPG"), 90);
        write_test_jpeg(&root_b.join("NEW.JPG"), 120);

        let mut b1 = open_shoot(root_b).unwrap();
        execute_shoot(&mut b1, &presets, None).unwrap();
        let old_bytes = std::fs::read(root_b.join("selected/OLD.JPG")).unwrap();
        std::fs::remove_file(root_b.join("selected/OLD.JPG")).unwrap();

        let mut b2 = open_shoot(root_b).unwrap();
        let idx_b_new = b2.photos.iter().position(|p| p.stem == "NEW").unwrap();
        b2.set_mark(idx_b_new, Mark::Keep);
        b2.save_if_dirty().unwrap();

        // Restore OLD.JPG before execute
        std::fs::write(root_b.join("selected/OLD.JPG"), old_bytes).unwrap();
        let mut b3 = open_shoot(root_b).unwrap();
        let sb3 = execute_shoot(&mut b3, &presets, None).unwrap();
        assert_eq!(sb3.removed_exports, 1);
        assert_eq!(sb3.exported, 2);
        assert!(root_b.join("exported/social/OLD.jpg").is_file());
        let old_photo = b3.photos.iter().find(|p| p.stem == "OLD").unwrap();
        assert!(old_photo.exports.contains_key("social"));
    }

    #[test]
    fn read_only_originals_remain_intact_across_decode_and_export() {
        // CR-0003 INV-1
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        let jpg_path = root.join("RO.JPG");
        let raw_path = root.join("RO.RAF");
        write_test_jpeg(&jpg_path, 140);
        std::fs::write(&raw_path, b"RAW-ORIGINAL-BYTES").unwrap();

        let jpg_before = sha256_file(&jpg_path).unwrap();
        let raw_before = sha256_file(&raw_path).unwrap();

        let mut jpg_perms = std::fs::metadata(&jpg_path).unwrap().permissions();
        jpg_perms.set_readonly(true);
        std::fs::set_permissions(&jpg_path, jpg_perms).unwrap();
        let mut raw_perms = std::fs::metadata(&raw_path).unwrap().permissions();
        raw_perms.set_readonly(true);
        std::fs::set_permissions(&raw_path, raw_perms).unwrap();

        let presets = test_presets();
        let _ = crate::decode::read_exif_header(&jpg_path);
        let _ = crate::decode::decode_photo_file(&jpg_path).unwrap();
        let _ = compute_export_fingerprint(&jpg_path, &EditParams::default(), &presets[0]).unwrap();
        let _ = export_photo_atomic(
            &jpg_path,
            &EditParams::default(),
            &presets[0],
            &root.join("exported/social"),
            "RO",
        )
        .unwrap();
        let shoot = open_shoot(root).unwrap();
        assert_eq!(shoot.photos.len(), 1);

        assert_eq!(sha256_file(&jpg_path).unwrap(), jpg_before);
        assert_eq!(sha256_file(&raw_path).unwrap(), raw_before);
        assert!(
            std::fs::metadata(&jpg_path)
                .unwrap()
                .permissions()
                .readonly()
        );
        assert!(
            std::fs::metadata(&raw_path)
                .unwrap()
                .permissions()
                .readonly()
        );
    }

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

        // Directly verify kernel-level `rename_noreplace` refuses to overwrite existing file
        // (kills mutations replacing `RENAME_NOREPLACE` with `0`).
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
    fn sync_dir_runs_before_src_unlink_and_tr3_reconciles_safely() {
        // CR-0003 INV-5 / TR-3 / TR-5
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

        // TR-3: BothVerified retry hits safe Collision; once leftover `src` is removed, reconcile resolves to `dst`.
        let shoot_dir = TempDir::new().unwrap();
        let root = shoot_dir.path();
        write_test_jpeg(&root.join("TR3.JPG"), 100);
        write_test_jpeg(&root.join("selected/TR3.JPG"), 100);
        let mut shoot = open_shoot(root).unwrap();
        shoot.photos[0].physical_folder = FolderSlot::Root;
        shoot.photos[0].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[0].jpeg_path = Some(root.join("TR3.JPG"));
        shoot.set_mark(0, Mark::Keep);
        let retry = execute_shoot(&mut shoot, &[], None).unwrap();
        assert_eq!(retry.conflicts.len(), 1);
        assert!(root.join("TR3.JPG").exists());
        assert!(root.join("selected/TR3.JPG").exists());

        std::fs::remove_file(root.join("TR3.JPG")).unwrap();
        reconcile_shoot_in_place(&mut shoot).unwrap();
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert_eq!(
            shoot.photos[0].jpeg_path.as_deref(),
            Some(root.join("selected/TR3.JPG").as_path())
        );
    }

    #[test]
    fn execute_lock_prevents_concurrent_runs_with_cache_fallback_and_symlink_guards() {
        // CR-0003 INV-8 / TR-6 / EDGE-11 / EDGE-12
        let dir = TempDir::new().unwrap();
        let lock_dir = dir.path().join("locks");
        let shoot_a = dir.path().join("shoot_a");
        let shoot_b = dir.path().join("shoot_b");
        std::fs::create_dir_all(&shoot_a).unwrap();
        std::fs::create_dir_all(&shoot_b).unwrap();
        write_test_jpeg(&shoot_a.join("A.JPG"), 100);

        let lock_a = acquire_execute_lock_in(&lock_dir, &shoot_a).unwrap();
        let lock_path = lock_a.lock_path.clone();
        assert!(lock_path.is_file());

        // Same canonical shoot fails immediately with ShootLocked.
        assert!(matches!(
            acquire_execute_lock_in(&lock_dir, &shoot_a),
            Err(ShootError::ShootLocked(_))
        ));

        // Independent shoot locks cleanly.
        let lock_b = acquire_execute_lock_in(&lock_dir, &shoot_b).unwrap();
        drop(lock_b);

        // View-only reads succeed while shoot_a is locked and create no files in shoot_a.
        let before_entries: Vec<_> = std::fs::read_dir(&shoot_a).unwrap().collect();
        assert_eq!(crate::shoot::open_shoot(&shoot_a).unwrap().photos.len(), 1);
        assert_eq!(
            crate::shoot::open_shoot_fast(&shoot_a)
                .unwrap()
                .0
                .photos
                .len(),
            1
        );
        assert_eq!(crate::shoot::count_shoot_fast(&shoot_a).unwrap().total, 1);
        assert_eq!(
            std::fs::read_dir(&shoot_a).unwrap().count(),
            before_entries.len()
        );

        // Dropping lock releases OS lock without unlinking lockfile.
        drop(lock_a);
        assert!(lock_path.exists());
        let reacquired = acquire_execute_lock_in(&lock_dir, &shoot_a).unwrap();
        drop(reacquired);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Two symlink paths to the same canonical shoot collide on the same lock.
            let link_a1 = dir.path().join("link_a1");
            let link_a2 = dir.path().join("link_a2");
            std::os::unix::fs::symlink(&shoot_a, &link_a1).unwrap();
            std::os::unix::fs::symlink(&shoot_a, &link_a2).unwrap();
            let _held = acquire_execute_lock_in(&lock_dir, &link_a1).unwrap();
            assert!(matches!(
                acquire_execute_lock_in(&lock_dir, &link_a2),
                Err(ShootError::ShootLocked(_))
            ));
            drop(_held);

            // Symlinked lock directory is refused.
            let real_dir = dir.path().join("real_lock_target");
            std::fs::create_dir_all(&real_dir).unwrap();
            let sym_lock_dir = dir.path().join("sym_lock_dir");
            std::os::unix::fs::symlink(&real_dir, &sym_lock_dir).unwrap();
            assert!(acquire_execute_lock_in(&sym_lock_dir, &shoot_a).is_err());

            // Pre-placed symlink at `<lock_dir>/<sha256>.lock` is refused.
            let sym_file_dir = dir.path().join("sym_file_dir");
            std::fs::create_dir_all(&sym_file_dir).unwrap();
            let lock_name = canonical_shoot_lock_filename(&shoot_a);
            let victim = dir.path().join("victim.txt");
            std::fs::write(&victim, b"keep").unwrap();
            std::os::unix::fs::symlink(&victim, sym_file_dir.join(lock_name)).unwrap();
            assert!(acquire_execute_lock_in(&sym_file_dir, &shoot_a).is_err());
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

            // Unwritable primary lock dir falls back to private temp lock dir (only when non-root).
            let ro_parent = dir.path().join("ro_parent");
            std::fs::create_dir_all(&ro_parent).unwrap();
            let mut perms = std::fs::metadata(&ro_parent).unwrap().permissions();
            perms.set_mode(0o555);
            std::fs::set_permissions(&ro_parent, perms).unwrap();
            let fallback_dir = dir.path().join("fallback_locks");
            // SAFETY: `libc::geteuid()` is always safe and cannot fail.
            if unsafe { libc::geteuid() } != 0 {
                let fb_lock = acquire_execute_lock_with_fallback(
                    &ro_parent.join("locks"),
                    &fallback_dir,
                    &shoot_a,
                )
                .unwrap();
                assert!(fb_lock.lock_path.starts_with(&fallback_dir));
                let fb_meta = std::fs::symlink_metadata(&fallback_dir).unwrap();
                assert_eq!(fb_meta.permissions().mode() & 0o777, 0o700);
                drop(fb_lock);
            }
            let mut restore = std::fs::metadata(&ro_parent).unwrap().permissions();
            restore.set_mode(0o755);
            std::fs::set_permissions(&ro_parent, restore).unwrap();

            // `execute_shoot` returns ShootLocked when another handle holds default lock dir lock.
            let _exec_held = acquire_execute_lock(&shoot_a).unwrap();
            let mut shoot = open_shoot(&shoot_a).unwrap();
            shoot.set_mark(0, Mark::Keep);
            assert!(matches!(
                execute_shoot(&mut shoot, &[], None),
                Err(ShootError::ShootLocked(_))
            ));
            assert!(shoot_a.join("A.JPG").exists());
            assert!(!shoot_a.join("selected/A.JPG").exists());
            assert!(!shoot_a.join(MANIFEST_FILENAME).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_containment_blocks_internal_escapes_while_allowing_symlink_root() {
        // CR-0003 INV-6 / TR-7 / EDGE-5 / EDGE-6 / EDGE-7
        // Case A (EDGE-5): symlinked shoot root works normally for moves and exports.
        let dir_ok = TempDir::new().unwrap();
        let real_root = dir_ok.path().join("real_shoot");
        let link_root = dir_ok.path().join("link_shoot");
        std::fs::create_dir_all(&real_root).unwrap();
        std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
        write_test_jpeg(&real_root.join("OK.JPG"), 120);
        let presets = test_presets();

        let mut shoot_ok = open_shoot(&link_root).unwrap();
        shoot_ok.set_mark(0, Mark::Keep);
        let summary_ok = execute_shoot(&mut shoot_ok, &presets, None).unwrap();
        assert_eq!(summary_ok.moved, 1);
        assert_eq!(summary_ok.exported, 1);
        assert!(summary_ok.errors.is_empty());
        assert!(real_root.join("selected/OK.JPG").is_file());
        assert!(real_root.join("exported/social/OK.jpg").is_file());

        // Case B (EDGE-6): symlinked slot directory blocks move in, move out, split-pair stray move, and dangling create_dir_all.
        let dir_slot = TempDir::new().unwrap();
        let root_s = dir_slot.path().join("shoot");
        let outside = dir_slot.path().join("outside");
        std::fs::create_dir_all(&root_s).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        write_test_jpeg(&outside.join("OUT.JPG"), 100);
        std::fs::write(outside.join("SPLIT.RAF"), b"RAW-OUT").unwrap();
        write_test_jpeg(&root_s.join("IN.JPG"), 110);
        write_test_jpeg(&root_s.join("SPLIT.JPG"), 120);
        std::os::unix::fs::symlink(&outside, root_s.join("selected")).unwrap();
        std::os::unix::fs::symlink(
            dir_slot.path().join("dangling_rej"),
            root_s.join("rejected"),
        )
        .unwrap();

        let mut shoot_s = open_shoot(&root_s).unwrap();
        let idx_in = shoot_s.photos.iter().position(|p| p.stem == "IN").unwrap();
        shoot_s.set_mark(idx_in, Mark::Keep); // move IN symlinked selected/
        let idx_out = shoot_s.photos.iter().position(|p| p.stem == "OUT").unwrap();
        shoot_s.set_mark(idx_out, Mark::Reject); // move OUT of symlinked selected/ into dangling symlinked rejected/
        // SPLIT stays Unmarked (target Root) with SPLIT.JPG in Root and SPLIT.RAF in symlinked selected/
        let summary_s = execute_shoot(&mut shoot_s, &[], None).unwrap();
        assert!(summary_s.errors.len() >= 3);
        assert!(root_s.join("IN.JPG").exists());
        assert!(outside.join("OUT.JPG").exists());
        assert!(outside.join("SPLIT.RAF").exists());
        assert!(!dir_slot.path().join("dangling_rej").exists());

        // Case C (EDGE-7): symlinked exported dir, stale leaf, and superseded old_filename are refused without touching targets.
        let dir_exp = TempDir::new().unwrap();
        let root_e = dir_exp.path().join("shoot");
        let victim_dir = dir_exp.path().join("victim_dir");
        std::fs::create_dir_all(root_e.join("selected")).unwrap();
        std::fs::create_dir_all(root_e.join("exported/web")).unwrap();
        std::fs::create_dir_all(&victim_dir).unwrap();
        let victim_file = dir_exp.path().join("victim.jpg");
        std::fs::write(&victim_file, b"DO-NOT-DELETE").unwrap();
        write_test_jpeg(&root_e.join("selected/EXP.JPG"), 130);
        std::os::unix::fs::symlink(&victim_dir, root_e.join("exported/social")).unwrap();
        std::os::unix::fs::symlink(&victim_file, root_e.join("exported/web/STALE.jpg")).unwrap();
        std::os::unix::fs::symlink(&victim_file, root_e.join("exported/web/EXP.webp")).unwrap();

        let mut presets_e = test_presets();
        presets_e[1].enabled = true; // web (jpeg) -> expects EXP.jpg while old tracked is EXP.webp symlink
        let mut shoot_e = open_shoot(&root_e).unwrap();
        shoot_e
            .stale_exports_to_clean
            .push(("web".into(), "STALE.jpg".into()));
        shoot_e.photos[0].exports.insert(
            "web".into(),
            ExportRecord {
                filename: "EXP.webp".into(),
                fingerprint: "old".into(),
            },
        );
        let summary_e = execute_shoot(&mut shoot_e, &presets_e, None).unwrap();
        assert!(summary_e.errors.len() >= 3);
        assert_eq!(std::fs::read(&victim_file).unwrap(), b"DO-NOT-DELETE");
        assert!(std::fs::read_dir(&victim_dir).unwrap().next().is_none());
        assert!(!root_e.join("exported/web/EXP.jpg").exists());
    }

    #[test]
    fn pair_move_rollback_failure_aligns_disk_truth_and_preserves_dirty_flag() {
        // CR-0003 INV-7 / EDGE-9
        let dir = TempDir::new().unwrap();
        let root = dir.path();
        write_test_jpeg(&root.join("selected/PAIR.JPG"), 120);
        std::fs::write(root.join("PAIR.RAF"), b"RAW-PAIR").unwrap();

        let mut shoot = open_shoot(root).unwrap();
        let orig_jpg = root.join("PAIR.JPG");
        let moved_jpg = root.join("selected/PAIR.JPG");
        // Pretend PAIR started in Root with mark Keep, PAIR.JPG moved to selected/PAIR.JPG,
        // PAIR.RAF failed, and rolling back PAIR.JPG fails with Collision.
        shoot.photos[0].jpeg_path = Some(orig_jpg.clone());
        shoot.photos[0].physical_folder = FolderSlot::Root;
        shoot.photos[0].last_executed_folder = Some(FolderSlot::Root);
        shoot.photos[0].mark = Mark::Keep;
        shoot.photos[0].mark_dirty = false;
        shoot.manifest_dirty = false;

        let mut summary = ExecuteSummary::default();
        let fatal = apply_pair_rollback(
            root,
            &mut shoot.photos[0],
            vec![(true, orig_jpg, moved_jpg.clone())],
            &mut summary,
            &mut shoot.manifest_dirty,
            |_from, _to| Ok(MoveOutcome::Collision),
        );
        assert!(fatal.is_none());
        assert_eq!(summary.errors.len(), 1);
        assert!(summary.errors[0].contains("failed to roll back"));
        assert_eq!(
            shoot.photos[0].jpeg_path.as_deref(),
            Some(moved_jpg.as_path())
        );
        assert_eq!(
            shoot.photos[0].raw_path.as_deref(),
            Some(root.join("PAIR.RAF").as_path())
        );
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert!(shoot.photos[0].mark_dirty);
        assert!(shoot.manifest_dirty);

        // Reverting mark to Unmarked must keep mark_dirty == true.
        shoot.set_mark(0, Mark::Unmarked);
        assert!(shoot.photos[0].mark_dirty);
    }

    #[test]
    fn fatal_storage_abort_checkpoints_moves_and_skips_downstream_phases() {
        // CR-0003 INV-9 / TR-6 / EDGE-10
        let dir = TempDir::new().unwrap();
        let root = dir.path();

        // is_fatal_storage_error classification
        assert!(!is_fatal_storage_error(
            root,
            &std::io::Error::from(ErrorKind::NotFound)
        ));
        assert!(!is_fatal_storage_error(
            root,
            &std::io::Error::from(ErrorKind::AlreadyExists)
        ));
        assert!(is_fatal_storage_error(
            root,
            &std::io::Error::from(ErrorKind::ReadOnlyFilesystem)
        ));
        assert!(is_fatal_storage_error(
            root,
            &std::io::Error::from(ErrorKind::StorageFull)
        ));
        #[cfg(unix)]
        for errno in [
            libc::EIO,
            libc::ENODEV,
            libc::ENXIO,
            libc::EROFS,
            libc::ENOSPC,
            libc::ESTALE,
        ] {
            assert!(is_fatal_storage_error(
                root,
                &std::io::Error::from_raw_os_error(errno)
            ));
        }

        // Case A: run_moves succeeds -> .iv.json checkpoint exists BEFORE run_exports hits fatal error -> remaining queued jobs abort.
        write_test_jpeg(&root.join("P1.JPG"), 100);
        write_test_jpeg(&root.join("P2.JPG"), 110);
        let presets = test_presets();
        let mut shoot = open_shoot(root).unwrap();
        shoot.set_mark(0, Mark::Keep);
        shoot.set_mark(1, Mark::Keep);

        let export_calls = AtomicUsize::new(0);
        let checkpoint_seen = AtomicBool::new(false);
        let res = execute_phases_with(&mut shoot, &presets, None, |_src, _edit, _p, _out, _s| {
            let n = export_calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Verify move checkpoint already persisted `.iv.json` before export failure!
                if let Ok(Some(m)) = load_manifest(root)
                    && m.photos
                        .values()
                        .all(|rec| rec.mark == Mark::Keep && !rec.mark_dirty)
                {
                    checkpoint_seen.store(true, Ordering::SeqCst);
                }
            }
            Err(ExportError::Io(std::io::Error::from(
                ErrorKind::StorageFull,
            )))
        });
        assert!(matches!(res, Err(ShootError::Io(err)) if err.kind() == ErrorKind::StorageFull));
        assert!(checkpoint_seen.load(Ordering::SeqCst));
        assert!(root.join("selected/P1.JPG").is_file());
        assert!(root.join("selected/P2.JPG").is_file());
        assert_eq!(shoot.photos[0].physical_folder, FolderSlot::Selected);
        assert_eq!(shoot.photos[1].physical_folder, FolderSlot::Selected);

        // Case B: missing shoot root triggers fatal abort inside run_moves and skips cleanup/exports entirely.
        let dir_gone = TempDir::new().unwrap();
        let root_gone = dir_gone.path().join("unmounted");
        std::fs::create_dir_all(&root_gone).unwrap();
        write_test_jpeg(&root_gone.join("GONE.JPG"), 90);
        let mut shoot_gone = open_shoot(&root_gone).unwrap();
        shoot_gone.set_mark(0, Mark::Keep);
        shoot_gone
            .stale_exports_to_clean
            .push(("social".into(), "STALE.jpg".into()));
        std::fs::remove_dir_all(&root_gone).unwrap();
        assert!(is_fatal_storage_error(
            &root_gone,
            &std::io::Error::from(ErrorKind::NotFound)
        ));

        let export_after_unmount = AtomicUsize::new(0);
        let res_gone = execute_phases_with(
            &mut shoot_gone,
            &presets,
            None,
            |_src, _edit, _p, _out, _s| {
                export_after_unmount.fetch_add(1, Ordering::SeqCst);
                Ok("x.jpg".into())
            },
        );
        assert!(matches!(res_gone, Err(ShootError::Io(_))));
        assert_eq!(export_after_unmount.load(Ordering::SeqCst), 0);
        assert!(!shoot_gone.stale_exports_to_clean.is_empty());
    }
}
