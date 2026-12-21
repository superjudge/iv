//! Path-segment safety, symlink-free containment checks, and fatal storage error classification.

use std::io::ErrorKind;
use std::path::Path;

/// Expected filesystem node kind when validating relative paths without following symlinks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetLeafKind {
    Dir,
    RegularFile,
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

/// Rejects symlinks or mismatched node kinds along `base/rel_components[..]`, leaving `base` unrestricted.
pub(crate) fn ensure_no_symlink_components(
    base: &Path,
    rel_components: &[&str],
    leaf_kind: TargetLeafKind,
) -> std::io::Result<()> {
    if rel_components.is_empty() {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "relative path component list cannot be empty",
        ));
    }

    let mut cursor = base.to_path_buf();
    for (idx, component) in rel_components.iter().enumerate() {
        cursor.push(component);
        let meta = match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err),
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("refusing symlink path component: {}", cursor.display()),
            ));
        }

        let is_last = idx + 1 == rel_components.len();
        if !is_last {
            if !ft.is_dir() {
                return Err(std::io::Error::new(
                    ErrorKind::NotADirectory,
                    format!("expected directory component: {}", cursor.display()),
                ));
            }
        } else {
            match leaf_kind {
                TargetLeafKind::Dir if !ft.is_dir() => {
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidInput,
                        format!("expected directory: {}", cursor.display()),
                    ));
                }
                TargetLeafKind::RegularFile if !ft.is_file() => {
                    return Err(std::io::Error::new(
                        ErrorKind::InvalidInput,
                        format!("expected regular file: {}", cursor.display()),
                    ));
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// Returns `true` for OS errors indicating the storage root is gone, read-only, full, or unhealthy.
pub(crate) fn is_fatal_storage_error(root: &Path, err: &std::io::Error) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn is_safe_path_component_accepts_normal_names_and_rejects_traversal() {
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
    }

    #[test]
    fn ensure_no_symlink_components_enforces_dir_vs_file_and_allows_symlink_base() {
        // CR-0003 INV-6 / EDGE-5
        let dir = TempDir::new().unwrap();
        let real_root = dir.path().join("real_shoot");
        std::fs::create_dir_all(real_root.join("exported/social")).unwrap();
        std::fs::create_dir_all(real_root.join("selected")).unwrap();
        std::fs::write(real_root.join("exported/social/A.jpg"), b"ok").unwrap();

        ensure_no_symlink_components(&real_root, &["selected"], TargetLeafKind::Dir).unwrap();
        ensure_no_symlink_components(
            &real_root,
            &["exported", "social", "A.jpg"],
            TargetLeafKind::RegularFile,
        )
        .unwrap();
        ensure_no_symlink_components(
            &real_root,
            &["exported", "social", "missing.jpg"],
            TargetLeafKind::RegularFile,
        )
        .unwrap();

        // Wrong leaf kind fails even without symlinks
        assert!(
            ensure_no_symlink_components(
                &real_root,
                &["exported", "social"],
                TargetLeafKind::RegularFile,
            )
            .is_err()
        );
        assert!(
            ensure_no_symlink_components(
                &real_root,
                &["exported", "social", "A.jpg"],
                TargetLeafKind::Dir,
            )
            .is_err()
        );

        #[cfg(unix)]
        {
            let link_root = dir.path().join("shoot_symlink");
            std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
            // Symlinked shoot root itself is allowed (`EDGE-5`).
            ensure_no_symlink_components(&link_root, &["selected"], TargetLeafKind::Dir).unwrap();
            ensure_no_symlink_components(
                &link_root,
                &["exported", "social", "A.jpg"],
                TargetLeafKind::RegularFile,
            )
            .unwrap();

            let outside = dir.path().join("outside");
            std::fs::create_dir_all(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, real_root.join("rejected")).unwrap();
            assert!(
                ensure_no_symlink_components(&real_root, &["rejected"], TargetLeafKind::Dir)
                    .is_err()
            );

            let decoy_file = dir.path().join("victim.jpg");
            std::fs::write(&decoy_file, b"keep").unwrap();
            std::os::unix::fs::symlink(&decoy_file, real_root.join("exported/social/LINK.jpg"))
                .unwrap();
            assert!(
                ensure_no_symlink_components(
                    &real_root,
                    &["exported", "social", "LINK.jpg"],
                    TargetLeafKind::RegularFile,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn is_fatal_storage_error_classifies_storage_failures_and_missing_root() {
        let dir = TempDir::new().unwrap();
        let root = dir.path();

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
        assert!(is_fatal_storage_error(
            root,
            &std::io::Error::from(ErrorKind::BrokenPipe)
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

        let missing = dir.path().join("unmounted");
        assert!(is_fatal_storage_error(
            &missing,
            &std::io::Error::from(ErrorKind::NotFound)
        ));
    }
}
