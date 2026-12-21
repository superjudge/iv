//! Generic canonical-path advisory lockfiles with symlink and ownership guards.

use std::fmt::Write;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Holds an OS-level advisory lock on `<lock_dir>/<sha256(canonical_target)>.lock`.
///
/// Dropping this guard closes the file handle (releasing the kernel lock) without unlinking the lockfile.
pub(crate) struct PathLock {
    _file: std::fs::File,
    #[cfg(test)]
    lock_path: PathBuf,
}

#[derive(Debug)]
pub(crate) enum LockError {
    AlreadyLocked(PathBuf),
    Io(std::io::Error),
}

impl From<std::io::Error> for LockError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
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

fn canonical_path_lock_filename(target: &Path) -> String {
    let canonical = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    let digest: [u8; 32] = hasher.finalize().into();
    let mut hex = String::with_capacity(69);
    for byte in digest {
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex.push_str(".lock");
    hex
}

fn acquire_path_lock_in_inner(
    lock_dir: &Path,
    target: &Path,
    verify_owner: bool,
) -> Result<PathLock, LockError> {
    ensure_safe_lock_dir(lock_dir, verify_owner)?;
    let lock_path = lock_dir.join(canonical_path_lock_filename(target));

    match std::fs::symlink_metadata(&lock_path) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_file() => {
            return Err(LockError::Io(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "refusing symlink or non-file lockfile: {}",
                    lock_path.display()
                ),
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(LockError::Io(err)),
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
        Ok(()) => Ok(PathLock {
            _file: file,
            #[cfg(test)]
            lock_path,
        }),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(LockError::AlreadyLocked(target.to_path_buf()))
        }
        Err(std::fs::TryLockError::Error(err)) => Err(LockError::Io(err)),
    }
}

#[cfg(test)]
fn acquire_path_lock_in(lock_dir: &Path, target: &Path) -> Result<PathLock, LockError> {
    acquire_path_lock_in_inner(lock_dir, target, false)
}

/// Acquires an advisory lock for `target` inside `primary_dir`, falling back to `fallback_dir`
/// (with owner verification) when `primary_dir` is unwritable or read-only.
pub(crate) fn acquire_path_lock_with_fallback(
    primary_dir: &Path,
    fallback_dir: &Path,
    target: &Path,
) -> Result<PathLock, LockError> {
    match acquire_path_lock_in_inner(primary_dir, target, false) {
        Ok(lock) => Ok(lock),
        Err(LockError::Io(err)) if is_lock_dir_fallback_error(&err) => {
            tracing::warn!(
                primary = %primary_dir.display(),
                fallback = %fallback_dir.display(),
                error = %err,
                "primary lock directory is unwritable; falling back to private temp lock directory"
            );
            acquire_path_lock_in_inner(fallback_dir, target, true)
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn path_lock_prevents_concurrent_runs_with_fallback_and_symlink_guards() {
        // CR-0003 INV-8 / TR-6 / EDGE-11 / EDGE-12
        let dir = TempDir::new().unwrap();
        let lock_dir = dir.path().join("locks");
        let target_a = dir.path().join("target_a");
        let target_b = dir.path().join("target_b");
        std::fs::create_dir_all(&target_a).unwrap();
        std::fs::create_dir_all(&target_b).unwrap();

        let lock_a = acquire_path_lock_in(&lock_dir, &target_a).unwrap();
        let lock_path = lock_a.lock_path.clone();
        assert!(lock_path.is_file());

        // Same canonical target fails immediately with AlreadyLocked.
        assert!(matches!(
            acquire_path_lock_in(&lock_dir, &target_a),
            Err(LockError::AlreadyLocked(_))
        ));

        // Independent target locks cleanly.
        let lock_b = acquire_path_lock_in(&lock_dir, &target_b).unwrap();
        drop(lock_b);

        // Dropping lock releases OS lock without unlinking lockfile.
        drop(lock_a);
        assert!(lock_path.exists());
        let reacquired = acquire_path_lock_in(&lock_dir, &target_a).unwrap();
        drop(reacquired);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Two symlink paths to the same canonical target collide on the same lock.
            let link_a1 = dir.path().join("link_a1");
            let link_a2 = dir.path().join("link_a2");
            std::os::unix::fs::symlink(&target_a, &link_a1).unwrap();
            std::os::unix::fs::symlink(&target_a, &link_a2).unwrap();
            let _held = acquire_path_lock_in(&lock_dir, &link_a1).unwrap();
            assert!(matches!(
                acquire_path_lock_in(&lock_dir, &link_a2),
                Err(LockError::AlreadyLocked(_))
            ));
            drop(_held);

            // Symlinked lock directory is refused.
            let real_dir = dir.path().join("real_lock_target");
            std::fs::create_dir_all(&real_dir).unwrap();
            let sym_lock_dir = dir.path().join("sym_lock_dir");
            std::os::unix::fs::symlink(&real_dir, &sym_lock_dir).unwrap();
            assert!(acquire_path_lock_in(&sym_lock_dir, &target_a).is_err());

            // Pre-placed symlink at `<lock_dir>/<sha256>.lock` is refused.
            let sym_file_dir = dir.path().join("sym_file_dir");
            std::fs::create_dir_all(&sym_file_dir).unwrap();
            let lock_name = canonical_path_lock_filename(&target_a);
            let victim = dir.path().join("victim.txt");
            std::fs::write(&victim, b"keep").unwrap();
            std::os::unix::fs::symlink(&victim, sym_file_dir.join(lock_name)).unwrap();
            assert!(acquire_path_lock_in(&sym_file_dir, &target_a).is_err());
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
                let fb_lock = acquire_path_lock_with_fallback(
                    &ro_parent.join("locks"),
                    &fallback_dir,
                    &target_a,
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
        }
    }
}
