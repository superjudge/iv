# 0003 — Original-Image Safety and Crash Resilience

Status: implemented <!-- draft | approved | implemented | superseded by NNNN -->
Date: 2026-12-19
Author: mjl / Antigravity

## Problem

While `iv` never modifies original image pixels or metadata during viewing, decoding, or export, auditing `src/shoot/execute.rs`, `src/shoot/mod.rs`, and `src/fs_atomic.rs` revealed six concrete durability and safety gaps during `execute_shoot` — especially on external USB SSDs (often formatted exFAT/FAT32 without hard links), sudden device disconnects, and process crashes:

1. **Non-atomic overwrite fallback on `rename` (`src/shoot/execute.rs:115-161`):** On filesystems where `hard_link` returns `Unsupported` or `PermissionDenied` (such as exFAT/FAT32 camera cards and USB SSDs), both `move_file_no_overwrite` and `copy_atomic_then_remove` fall back to `path_exists_no_follow(dst)` followed by plain `std::fs::rename(..., dst)`. On POSIX, `rename` silently overwrites `dst` if a file appears in the TOCTOU window rather than using kernel-atomic no-overwrite (`renameat2` / `renamex_np`).
2. **Destructive rollback on `remove_file(src)` error + unverified cross-device copies (`src/shoot/execute.rs:89-141`):** If `remove_file(src)` fails after `copy_atomic_then_remove` or `hard_link` succeeds (including `NotFound` if `src` vanished externally), both functions unconditionally run `let _ = std::fs::remove_file(dst);`, which can destroy the **only** surviving copy. Cross-device `copy_atomic_then_remove` also relies on `std::io::copy` without verifying written byte count or SHA-256 content digest against `src`, and discards original `mtime`/permissions.
3. **Missing parent-directory `fsync` before unlinking `src` (`src/shoot/execute.rs:120-143`, `src/fs_atomic.rs:61-65`):** Neither `move_file_no_overwrite` nor `copy_atomic_then_remove` syncs `dst_dir` before calling `remove_file(src)` (nor does `fs_atomic::write_bytes_atomic` sync `dir` after `rename`). On sudden USB disconnect or power loss, removing `src` can be persisted before `dst`'s directory entry hits stable storage.
4. **Symlink escapes under `exported/` and slot directories (`src/shoot/execute.rs:443-487`, `src/shoot/mod.rs:109-127, 694-763`):** `run_exports` and `run_cleanup` check filename components with `is_safe_path_component`, and `execute_shoot` follows directory symlinks for `exported/` and slot folders (`selected/`, `rejected/`, `trash/`). A pre-existing symlink inside `exported/` or a symlinked slot directory can cause writes, deletions, or collisions against arbitrary targets (including originals).
5. **Silently ignored pair-move rollback failures (`src/shoot/execute.rs:262-284`):** When moving a JPEG+RAW pair fails or collides on the second file, rolling back the first file discards the `Result` (`let _ = move_file_no_overwrite(...)`), masking data-location divergence from both `.iv.json` and the UI.
6. **Uncoordinated concurrent `execute_shoot` instances and uncheckpointed abort on USB disconnect (`src/shoot/execute.rs:564-578`):** A second `iv` instance running `execute_shoot` on the same shoot can race moves/cleanups/`.iv.json`; mid-batch USB disconnect continues issuing doomed moves/exports across remaining photos instead of failing fast, and `.iv.json` is saved only at the very end of `execute_shoot`.

## Constraints

- **Zero new crate dependencies:** Use only `std` (`std::fs::File::try_lock`, `std::fs::FileTimes`, `std::io`), existing `sha2`, `directories`, and existing `#[cfg(unix)] libc` (no additions to `Cargo.toml`).
- **Cross-platform portability:** Must build and pass `just verify` on Linux, macOS, and Windows (using `#[cfg(target_os = ...)]` / `#[cfg(unix)]` with clean portable fallbacks).
- **View-only shoot cleanliness:** Opening, scanning, browsing, thumbnailing, or closing an unmodified shoot must never create lockfiles, directories, `.iv.json`, or any other file in the shoot folder or user lock directory.
- **Public API & manifest compatibility:**
  - `pub fn execute_shoot(shoot: &mut Shoot, presets: &[ExportPreset], progress: Option<crossbeam_channel::Sender<ExecuteProgress>>) -> Result<ExecuteSummary, ShootError>` keeps its existing signature and behavior for normal runs.
  - `fs_atomic::write_bytes_atomic` keeps allowing symlinks on its target `path` (e.g., symlinked `config.toml` setups).
  - `ADR-0001..0008` remain intact (`MANIFEST_VERSION = 1`, `run_cleanup` before `run_exports` in `execute_shoot`).
- **Shoot-root symlink support:** A shoot root opened via a symlink (`root`) remains valid; symlink rejection applies strictly to subdirectories/files **inside** the shoot (`selected/`, `rejected/`, `trash/`, `exported/...`).
- **Original permission preservation:** `iv` must never `chmod` originals read-only (`0444`) or alter user permissions beyond copying existing metadata on cross-device moves.

## Contracts

### `src/fs_atomic.rs`

```rust
pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()>;

pub(crate) fn write_bytes_atomic(
    path: &Path,
    bytes: &[u8],
    create_parents: bool,
) -> std::io::Result<()>;
```

- `sync_dir(dir)`:
  - _Requires (Pre):_ `dir` points to a directory path (which may itself be accessed through a symlinked shoot root).
  - _Ensures (Post):_ On all platforms, verifies `std::fs::metadata(dir)?.is_dir()`, returning `Err(ErrorKind::NotADirectory)` (or `InvalidInput` where `NotADirectory` is unavailable) if `dir` is a regular file or missing. On Unix (`#[cfg(unix)]`), then opens `dir` read-only and calls `sync_all()`. If the OS/filesystem rejects syncing a directory file descriptor with `ErrorKind::InvalidInput` or `ErrorKind::Unsupported` (`EINVAL`/`ENOTSUP`/`EOPNOTSUPP`), logs at `tracing::debug!` and returns `Ok(())`; all other I/O/device errors (including `NotFound`, `PermissionDenied`, `EIO`, `ENODEV`, `EROFS`) are returned as `Err`.
  - _Unchanged (Frame):_ Does not create, modify, or unlink any files or directory entries.
- `write_bytes_atomic(path, bytes, create_parents)`:
  - _Requires (Pre):_ Same path/filename preconditions as `CR-0002` (`path` has non-empty `file_name` and `parent`).
  - _Ensures (Post):_ Calls `sync_dir(dir)?` **after** `std::fs::rename(&tmp_path, path)` succeeds; never removes `path` if `sync_dir(dir)` returns `Err`. Note: `path` itself may be a symlink (preserving symlinked `config.toml`), so `write_bytes_atomic` does not reject symlink targets.
  - _Unchanged (Frame):_ Existing `.tmp` cleanup on write/sync/rename failure (`CR-0002 INV-1`).

### `src/shoot/mod.rs`

```rust
#[derive(Debug, Error)]
pub enum ShootError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("manifest JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("shoot path is not a directory: {0}")]
    NotADirectory(PathBuf),

    #[error("unsupported manifest version: {0}")]
    UnsupportedManifestVersion(u32),

    #[error("shoot is already being executed by another iv process: {0}")]
    ShootLocked(PathBuf),
}

pub(crate) enum TargetLeafKind {
    Dir,
    RegularFile,
}

pub(crate) fn ensure_no_symlink_components(
    base: &Path,
    rel_components: &[&str],
    leaf_kind: TargetLeafKind,
) -> std::io::Result<()>;
```

- `ensure_no_symlink_components(base, rel_components, leaf_kind)`:
  - _Requires (Pre):_ `rel_components` is a non-empty slice of relative path components; callers already validated untrusted strings with `is_safe_path_component`.
  - _Ensures (Post):_ Walks `base.join(c_0)...join(c_k)` incrementally using `std::fs::symlink_metadata`:
    - Any existing component whose `file_type().is_symlink()` fails with `ErrorKind::InvalidInput` (`"refusing symlink path component: ..."`).
    - Any existing intermediate component (`i + 1 < rel_components.len()`) that is not a directory fails with `ErrorKind::NotADirectory` (or `InvalidInput`).
    - An existing final component (`i + 1 == rel_components.len()`) is checked against `leaf_kind`: requires `ft.is_dir()` for `TargetLeafKind::Dir` and `ft.is_file()` for `TargetLeafKind::RegularFile`, failing with `ErrorKind::InvalidInput` on mismatch.
    - Missing (`NotFound`) intermediate/final components stop walking and return `Ok(())`.
    - `base` itself is **not** inspected with `symlink_metadata`, so symlinked shoot roots work normally.
  - _Unchanged (Frame):_ Performs no filesystem writes, creations, or deletions.
- `Shoot::set_mark(&mut self, index: usize, mark: Mark)`:
  - _Ensures (Post):_ Computes `mark_dirty` as `true` whenever `photo.jpeg_path` slot `!= target`, `photo.raw_path` slot `!= target`, `photo.physical_folder != target`, or `photo.last_executed_folder != Some(target)` — ensuring a split JPEG+RAW pair left across folders by a failed rollback keeps `mark_dirty = true` even if the user reverts `mark` back to `Mark::Unmarked`.
- `Shoot::pending_change_count(&self, presets: &[ExportPreset]) -> usize`:
  - _Requires (Pre):_ None.
  - _Ensures (Post):_ Consistent with `execute_shoot`'s symlink containment:
    - Excludes pending photo moves whenever **any** non-`Root` source slot containing a moving file (`path_folder_slot(&self.root, src)` for JPEG or RAW) OR the non-`Root` target slot (`mark.target_folder()`) fails `ensure_no_symlink_components(&self.root, &[sub], TargetLeafKind::Dir)`.
    - Excludes `stale_exports_to_clean`, `Keep` preset exports (checking both expected output filename and any superseded `existing.filename`), and non-`Keep` export cleanup entries whose `&["exported", preset, filename]` path fails `ensure_no_symlink_components(..., TargetLeafKind::RegularFile)`.
  - _Unchanged (Frame):_ Pure read-only inspection (`&self`); never writes to disk or mutates `self`.

### `src/shoot/execute.rs`

```rust
pub(crate) struct ShootExecuteLock { /* holds locked std::fs::File */ }

pub(crate) fn default_lock_dir() -> PathBuf;

pub(crate) fn acquire_execute_lock(root: &Path) -> Result<ShootExecuteLock, ShootError>;

pub(crate) fn acquire_execute_lock_in(
    lock_dir: &Path,
    root: &Path,
) -> Result<ShootExecuteLock, ShootError>;
```

- Lock contracts:
  - `default_lock_dir()` returns `ProjectDirs::from("", "", "iv").cache_dir().join("locks")`, falling back to `std::env::temp_dir().join(format!("iv-locks-{uid}"))` on Unix (or `iv-locks` on non-Unix) if `ProjectDirs` is unavailable.
  - `acquire_execute_lock(root)`: tries `acquire_execute_lock_in(&default_lock_dir(), root)`; if creating/opening inside the primary lock dir fails with `PermissionDenied` or `ReadOnlyFilesystem`, falls back once to `<temp_dir>/iv-locks[-<uid>]`. Canonicalizes `root` (`fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())`) and hashes canonical path bytes (`path.as_os_str().as_encoded_bytes()`) with SHA-256 to `<hex>.lock`. Validates **both** `lock_dir` and `lock_path`: rejects any pre-existing symlink at `lock_dir` or `lock_path` via `symlink_metadata` (returning `Err(ErrorKind::InvalidInput)`), creates `lock_dir` with `0o700` on Unix (and when using shared `<temp_dir>/iv-locks-<uid>`, verifies via `MetadataExt` that `!is_symlink()`, `is_dir()`, and `uid() == libc::geteuid()`), opens `lock_path` with `read(true).write(true).create(true)` (plus Unix `custom_flags(libc::O_NOFOLLOW)`), and calls `File::try_lock()`.
  - `TryLockError::WouldBlock` maps to `Err(ShootError::ShootLocked(root.to_path_buf()))`; other lock errors map to `Err(ShootError::Io(...))`.
  - Dropping `ShootExecuteLock` closes the file handle (releasing the OS kernel lock) and **never unlinks** `<hex>.lock` (preventing the unlink-while-waiting race).
  - View-only code paths (`open_shoot`, `open_shoot_fast`, `count_shoot_fast`, `scan_library`) never call `acquire_execute_lock`.

```rust
fn place_file_no_overwrite_same_fs(src: &Path, dst: &Path) -> Result<MoveOutcome, std::io::Error>;

fn copy_atomic_then_remove(src: &Path, dst: &Path) -> Result<MoveOutcome, std::io::Error>;

fn move_file_no_overwrite(src: &Path, dst: &Path) -> Result<MoveOutcome, std::io::Error>;

fn is_fatal_storage_error(root: &Path, err: &std::io::Error) -> bool;
```

- `place_file_no_overwrite_same_fs(src, dst)`:
  - _Requires (Pre):_ `src` and `dst` are on the same mount/filesystem (`rename` domain, e.g., `.mvtmp` → `dst` inside `dst_dir`), and caller does not allow overwriting an existing `dst` or dangling symlink.
  - _Ensures (Post):_ Owns `sync_dir` ordering for all same-FS placements: checks `path_exists_no_follow(dst)` first (returning `Ok(MoveOutcome::Collision)` if present, including dangling symlinks).
    1. On Linux (`#[cfg(target_os = "linux")]`), calls `libc::renameat2(AT_FDCWD, c_src, AT_FDCWD, c_dst, libc::RENAME_NOREPLACE)`: on `EEXIST` returns `Ok(MoveOutcome::Collision)`; falls through on `ENOSYS`/`EINVAL`/`EOPNOTSUPP`; returns `Err` on other errno (e.g., `EXDEV`, `EIO`); on success calls `sync_dir(dst_dir)?` (and `sync_dir(src_dir)?` if `src_dir != dst_dir`) and returns `Ok(MoveOutcome::Moved)`.
    2. On macOS (`#[cfg(target_os = "macos")]`), calls `libc::renamex_np(c_src, c_dst, libc::RENAME_EXCL)` with matching semantics (`EEXIST` → `Collision`, `ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`/`EINVAL` → fall through; on success calls `sync_dir(dst_dir)?` and `sync_dir(src_dir)?` if `src_dir != dst_dir`).
    3. When neither kernel no-overwrite rename is available/supported, tries `hard_link(src, dst)` → `sync_dir(dst_dir)?` → `remove_file(src)` (NEVER removing `dst` if `remove_file(src)` fails!) → `sync_dir(src_dir)?` if `src_dir != dst_dir`.
    4. If `hard_link` also returns `Unsupported`/`PermissionDenied`, re-checks `!path_exists_no_follow(dst)` and falls back to `std::fs::rename(src, dst)` followed by `sync_dir(dst_dir)?` (and `sync_dir(src_dir)?` if `src_dir != dst_dir`).
- `copy_atomic_then_remove(src, dst)`:
  - _Requires (Pre):_ Cross-device move fallback where `src` and `dst` reside on different mounts/devices.
  - _Ensures (Post):_
    1. Checks `path_exists_no_follow(dst)` → `Ok(MoveOutcome::Collision)`.
    2. Reads `src` metadata (`src_meta`, `src_len`, `modified()`, `permissions()`) and opens `src` read-only.
    3. Allocates sibling `.{file_name}.{pid}.{seq}.{attempt}.mvtmp` in `dst_dir` with `create_new(true)`.
    4. Streams chunks (`64 KiB` buffer) from `src` to `tmp`, updating SHA-256 hasher `src_hasher` and `written_bytes`, then confirms `written_bytes == src_len` (and 0 trailing bytes left in `src`).
    5. Best-effort preserves timestamps (`File::set_times(FileTimes::new().set_modified(mtime))`) and calls `tmp_file.sync_all()?`, leaving `.mvtmp` writable so `remove_file(&tmp)` works cleanly on Windows NTFS as well as Unix, then closes `tmp_file`.
    6. Re-opens `tmp` read-only, streaming it to compute `(verify_len, verify_hash)` and requiring `(verify_len, verify_hash) == (src_len, src_hash)` (on mismatch: removes `tmp` and returns `Err(InvalidData)` without touching `src` or `dst`).
    7. Calls `place_file_no_overwrite_same_fs(&tmp, dst)` (since `tmp` is in `dst_dir`, this atomically/no-overwrite places `tmp` at `dst` and executes `sync_dir(dst_dir)?`): if `Ok(MoveOutcome::Collision)` or `Err`, removes `tmp` and returns without touching `src`.
    8. Best-effort applies `src_meta.permissions()` verbatim to `dst` after placement (and calls `sync_dir(dst_dir)?` **before** unlinking `src`).
    9. Calls `remove_file(src)`: if `remove_file(src)` fails, **NEVER** deletes `dst`; returns `Err` (caller reconciles / surfaces error while preserving the verified copy at `dst`).
    10. Calls `sync_dir(src_dir)` (if `sync_dir(src_dir)` fails after `remove_file(src)` already succeeded, does **not** touch `dst`, and propagates the error).
- `move_file_no_overwrite(src, dst)`:
  - _Requires (Pre):_ `src` is a source original image path and `dst` is its target slot path.
  - _Ensures (Post):_ Never overwrites any existing file or symlink at `dst`; if `src == dst` returns `Ok(MoveOutcome::Moved)`. Delegates same-FS placement and `sync_dir` ordering directly to `place_file_no_overwrite_same_fs(src, dst)`; if that fails with `ErrorKind::CrossesDevices` (`EXDEV`), delegates to `copy_atomic_then_remove(src, dst)`.
- `is_fatal_storage_error(root, err)`:
  - _Requires (Pre):_ An `std::io::Error` occurred inside `run_moves`, `run_cleanup`, or `run_exports`.
  - _Ensures (Post):_ Returns `true` if `!root.is_dir()` (shoot root unmounted/unplugged), or `matches!(err.kind(), ErrorKind::ReadOnlyFilesystem | ErrorKind::StorageFull | ErrorKind::BrokenPipe)`, or (on `#[cfg(unix)]`) `err.raw_os_error()` is `Some(libc::EIO | libc::ENODEV | libc::ENXIO | libc::EROFS | libc::ENOSPC | libc::ESTALE)`. Returns `false` for per-file `AlreadyExists`, `NotFound` (single vanished file while `root.is_dir()`), `PermissionDenied` on an individual entry, or decode errors.
- `execute_shoot(shoot, presets, progress)`:
  - _Ensures (Post):_
    1. Acquires `ShootExecuteLock` (`_lock = acquire_execute_lock(&shoot.root)?`).
    2. Calls `reconcile_shoot_in_place(shoot)?`.
    3. Runs `run_moves`: before any `create_dir_all` or `move_file_no_overwrite` for a photo's pending moves, checks every non-`Root` source slot containing a pending file (`path_folder_slot(&root, &item.src)`) AND the non-`Root` target slot (`mark.target_folder()`) with `ensure_no_symlink_components(&root, &[sub], TargetLeafKind::Dir)`. On pair-move failure/collision of the second file where rolling back the first file fails, updates `photo.jpeg_path` / `photo.raw_path` to actual on-disk paths, updates `photo.physical_folder` (JPEG slot if `jpeg_path` is `Some`, else RAW slot), keeps `photo.mark_dirty = true` and `shoot.manifest_dirty = true`, and records an explicit error in `summary.errors`. On any fatal storage error (`is_fatal_storage_error`), stops iterating immediately and returns `fatal_err`. If not aborted fatally, checkpoints `shoot.save_if_dirty()` immediately.
    4. Runs `run_cleanup` **only if step 3 did not abort fatally** (validating `exported/<preset>/<filename>` via `ensure_no_symlink_components(..., TargetLeafKind::RegularFile)` and halting remaining cleanups immediately if `is_fatal_storage_error` triggers).
    5. Runs `run_exports` **only if steps 3–4 did not abort fatally** (validating **both** `exported/<preset>/<expected_filename>` AND any superseded `exported/<preset>/<old_filename>` via `ensure_no_symlink_components(..., TargetLeafKind::RegularFile)` before queueing or unlinking, and sharing `abort_flag: AtomicBool` across parallel Rayon workers so any fatal storage error halts queued/running workers before calling `export_photo_atomic` or mutating `exported/`).
    6. If a fatal storage error occurred in step 3, 4, or 5: performs best-effort `if shoot.root.is_dir() { let _ = shoot.save_if_dirty(); }` and returns `Err(ShootError::Io(fatal_err))`.
    7. Otherwise calls `shoot.save_if_dirty()?` and returns `Ok(summary)`.
  - _Unchanged (Frame):_ View-only functions (`open_shoot`, `open_shoot_fast`, `count_shoot_fast`), `Manifest` JSON schema (`MANIFEST_VERSION = 1`), and original pixel/EXIF contents of every photo remain untouched.

### `src/ui/mod.rs`

```rust
// Private ExecuteState channel payload updated from Result<(Shoot, ExecuteSummary), String>
done_rx: Option<crossbeam_channel::Receiver<(Shoot, Result<ExecuteSummary, String>)>>
```

- `IvApp::start_execute` / `IvApp::poll_background`:
  - _Ensures (Post):_ Worker always returns `(shoot_clone, res.map_err(|e| e.to_string()))` across both `Ok` and `Err`. When `poll_background` receives `(shoot_out, Err(err_msg))`, it adopts `shoot_out` **only if** `self.shoot` matches `shoot_out.root` (`shoot_out.root == current.root`), `shoot_out.root.is_dir()`, and `shoot_out != *current` (preventing synthetic panic sentinel `Shoot { root: PathBuf::new(), .. }` from clobbering `self.shoot`, while keeping memory synced with checkpointed `.iv.json` after partial moves on accessible drives), and always sets `self.execute.last_finished_at = None` and `self.execute.last_error = Some(err_msg)`.
  - _Unchanged (Frame):_ `ShootLocked` returns before `reconcile_shoot_in_place` or any move mutates `shoot_clone`, so `self.shoot` state is unaffected on lock contention.

## Domain model & state

This model governs an original image file (`JPEG` or paired `RAW`) owned by a `Shoot` across `execute_shoot` phases and error conditions.

- **Vocabulary & predicates:**
  - `OnlyAtSrc`: Original exists at `src`; `dst` does not exist.
  - `BothVerified`: Verified byte-and-hash identical copy (or hard link) exists at `dst` and `dst_dir` has been `sync_dir`'d, while `src` still exists (e.g., power loss or `remove_file(src)` permission failure after copy).
  - `MovedAtDst`: Original exists at `dst`, `dst_dir` and `src_dir` synced, `src` removed.
  - `AbortedFatal`: Shoot root disconnected or storage reported fatal I/O (`EIO`/`ENODEV`/`ENXIO`/`EROFS`/`ENOSPC`/`ESTALE`/unmounted); all further mutating execute phases are halted.
- **Initial state:** `OnlyAtSrc`, no lock held.
- **Transitions:**
  - `TR-1`: `OnlyAtSrc → BothVerified` on cross-device copy + verify + `sync_dir(dst_dir)` OR same-device `hard_link` + `sync_dir(dst_dir)`.
  - `TR-2`: `OnlyAtSrc → MovedAtDst` on kernel-atomic `RENAME_NOREPLACE` / `RENAME_EXCL` (or portable fallback `rename` only when neither `rename_noreplace` nor `hard_link` is supported) + `sync_dir(dst_dir)` + `sync_dir(src_dir)`.
  - `TR-3`: `BothVerified → MovedAtDst` on `remove_file(src)` success + `sync_dir(src_dir)`, or externally once the leftover `src` copy is removed and `reconcile_shoot_in_place` / `open_shoot` discovers only `dst` (while both `src` and `dst` remain on disk on retry, `run_moves` observes `MoveOutcome::Collision` and preserves both copies).
  - `TR-4 [FORBIDDEN]`: `BothVerified → OnlyAtSrc` by deleting `dst` after `remove_file(src)` returns an error — deleting `dst` when `src` might already be missing or inaccessible is prohibited; leave `BothVerified` intact and surface the error.
  - `TR-5 [FORBIDDEN]`: `OnlyAtSrc → UnlinkSrc` before `dst` passes content verification and `sync_dir(dst_dir)` succeeds.
  - `TR-6 [FORBIDDEN]`: Any execute mutation (`run_moves`, `run_cleanup`, `run_exports`) running without holding `ShootExecuteLock`, or continuing past `AbortedFatal`.
  - `TR-7 [FORBIDDEN]`: Any `run_moves`, `run_cleanup`, or `run_exports` write, rename, or `remove_file` traversing a symlink component inside `shoot.root` (`selected/`, `rejected/`, `trash/`, or `exported/...`).

## Invariants

- **INV-1 (Read-only decode/inspect/export sources):** Every decode, EXIF read, histogram, and export fingerprint/render path opens original camera files read-only; originals are never opened with write/truncate/append access.
- **INV-2 (No overwrite of existing targets):** Moving an original (`move_file_no_overwrite`) never overwrites any pre-existing file, directory, or symlink (including dangling symlinks) at `dst`; kernel-atomic no-overwrite (`RENAME_NOREPLACE` on Linux, `RENAME_EXCL` on macOS) or `hard_link` is used whenever supported by the OS/filesystem.
- **INV-3 (Never zero copies):** Once an original is verified/linked at `dst`, neither `move_file_no_overwrite` nor `copy_atomic_then_remove` ever calls `remove_file(dst)`; failed `remove_file(src)` returns `Err` with the verified copy preserved at `dst`.
- **INV-4 (Verified cross-device moves + timestamp preservation):** `copy_atomic_then_remove` unlinks `src` only after temp-file `write_all` == `src_len`, `sync_all()`, full re-read SHA-256 + length equality verification against `src`, atomic/no-overwrite placement at `dst`, and `sync_dir(dst_dir)`; source `mtime` and permissions are preserved best-effort.
- **INV-5 (Crash-ordered directory syncs):** Both `fs_atomic::write_bytes_atomic` and move operations sync the destination parent directory before returning success (and for two-step `hard_link` / cross-device moves, before `remove_file(src)`), tolerating only `InvalidInput`/`Unsupported` on non-syncable directory FDs.
- **INV-6 (Internal symlink containment with symlinked shoot root preserved):** `execute_shoot` refuses — and `Shoot::pending_change_count` excludes from its pending count — any move or export operation whose path under `shoot.root` traverses a symlink component in `selected/`, `rejected/`, `trash/`, `exported/`, `exported/<preset>/`, or exported leaf files, while continuing to allow `shoot.root` itself (and `config.toml` targets via `write_bytes_atomic`) to be symlinks.
- **INV-7 (Explicit pair-move rollback & disk-truth alignment):** If moving the second file of a JPEG+RAW pair fails and rolling back the first file fails, `run_moves` updates `photo.jpeg_path` / `photo.raw_path` to reflect the actual on-disk file locations, updates `photo.physical_folder` consistently with `pair_candidates` precedence, keeps `photo.mark_dirty = true` (even across subsequent `Shoot::set_mark` calls) and `shoot.manifest_dirty = true`, and pushes a clear error into `summary.errors` instead of ignoring the failure.
- **INV-8 (Single-writer execute lock without polluting shoots or views):** Concurrent `execute_shoot` calls targeting the same canonical `shoot.root` fail immediately with `ShootError::ShootLocked`; lockfiles live in `<cache_dir>/iv/locks/<sha256>.lock` (with `0o700` owner-verified temp fallback only on read-only/unwritable cache dir, refusing symlinked lock dirs or lockfiles); lockfiles are never unlinked; and view-only operations create zero files.
- **INV-9 (Phase-checkpointed `.iv.json` & fail-fast disconnect abort):** `execute_shoot` persists `.iv.json` atomically after `run_moves` (before cleanup/exports begin), skips subsequent phases and aborts immediately on any fatal storage/disconnect error returning `Err(ShootError::Io(...))`, and `IvApp` adopts any post-move `Shoot` progress even on worker `Err` so UI autosave never overwrites checkpointed `.iv.json`.

## Edge cases

### Move & Remove Failure Matrix

| ID     | Same-FS capability            | `dst` state             | `remove_file(src)` / I/O outcome   | Expected behavior                                                                 |
| ------ | ----------------------------- | ----------------------- | ---------------------------------- | --------------------------------------------------------------------------------- |
| —      | `RENAME_NOREPLACE` or `link`  | absent                  | succeeds                           | `dst` present, `dst_dir` & `src_dir` synced, `Ok(MoveOutcome::Moved)`             |
| EDGE-1 | any                           | file or dangling symlink| — (blocked before move)            | `Ok(MoveOutcome::Collision)`, `src` untouched, no `.mvtmp` left                   |
| EDGE-2 | `hard_link` / cross-device    | absent → placed at `dst`| `NotFound` or `PermissionDenied`   | `Err` returned, **`dst` preserved**, caller records error & disk truth            |
| EDGE-3 | cross-device                  | absent                  | `src` mutates/truncates mid-copy   | Length/SHA-256 mismatch aborts, `.mvtmp` removed, `src` untouched, `Err(InvalidData)` |
| EDGE-4 | `hard_link` unsupported (exFAT)| absent                 | `rename` unsupported on kernel? N/A| Falls back to pre-checked `rename` + `sync_dir`; never overwrites `path_exists_no_follow(dst)` |

### Symlink Containment Matrix

| ID     | Path containing symlink                        | Shoot Root is symlink? | Operation                                  | Expected behavior                                                                   |
| ------ | ---------------------------------------------- | ---------------------- | ------------------------------------------ | ----------------------------------------------------------------------------------- |
| EDGE-5 | `shoot.root` itself                            | yes                    | `execute_shoot`, `pending_change_count`    | Allowed normally; `exported/` & slot paths checked relative to `root`               |
| EDGE-6 | `selected/` or `rejected/` or `trash/`         | no                     | `run_moves` (in OR out), `execute_shoot`, `pending_change_count` | Both moving into and moving out of symlinked slot dir fail with explicit `summary.errors` entry (no files moved via symlink, dangling symlink target never created via `create_dir_all`), and move is excluded from `pending_change_count` |
| EDGE-7 | `exported/` or `exported/<preset>/` or leaf    | no                     | `run_exports`, `run_cleanup`, `pending_change_count` | Refused cleanly (`summary.errors`); target not read/written/deleted; skipped in `pending_change_count` |
| —      | `~/.config/iv/config.toml`                     | N/A                    | `fs_atomic::write_bytes_atomic`            | Allowed (`write_bytes_atomic` does not forbid leaf symlinks)                        |

### Single-Axis Edge Cases

- **EDGE-8 (`sync_dir` error discrimination & non-dir rejection):** `sync_dir` returns `Ok(())` when the OS returns `InvalidInput` or `Unsupported` for a directory FD (e.g., certain virtual/exFAT mounts), but rejects regular files on all platforms (including Unix) and propagates `EIO`, `EROFS`, `NotFound`, or `PermissionDenied` as `Err`.
- **EDGE-9 (Cross-device pair move partial rollback failure & mark revert):** When moving `(A.JPG, A.RAF)` across filesystems fails on `A.RAF` and rolling back `A.JPG` back to `src` collides or fails with I/O error, `summary.errors` receives an explicit rollback error, `photo.jpeg_path` reflects `dst`, `photo.raw_path` reflects `src`, `photo.physical_folder` reflects `Selected` (`jpeg_path`'s slot), and `photo.mark_dirty` stays `true` even if the user subsequently calls `set_mark(..., Mark::Unmarked)`.
- **EDGE-10 (Device unplug / `shoot.root` disappearance / `ENOSPC` mid-execute):** Removing `shoot.root` (or returning `EIO`/`ENODEV`/`EROFS`/`ENOSPC`) mid-`run_moves` or mid-`run_exports` halts remaining iterations and skips downstream `run_cleanup` / `run_exports` phases via the fatal guard + shared `AtomicBool` in Rayon exports, skips `save_if_dirty` if `!shoot.root.is_dir()`, and returns `Err(ShootError::Io(_))` while `IvApp` adopts any already-moved `Shoot` state if `shoot.root.is_dir()`.
- **EDGE-11 (Concurrent lock contention vs independent shoots vs view-only open):** A second `execute_shoot` while another handle/process holds `ShootExecuteLock` for the same canonical `shoot.root` (including via two different symlink paths to the same folder) returns `Err(ShootError::ShootLocked(_))` without touching `.iv.json` or any photo; another shoot locks independently; `open_shoot` / `open_shoot_fast` / `count_shoot_fast` succeed cleanly even while locked and write nothing to cache or shoot dirs.
- **EDGE-12 (Unwritable primary lock directory fallback & lock dir/file symlink check):** If `ProjectDirs` lock dir cannot be created/written (`PermissionDenied`/`ReadOnlyFilesystem`), `acquire_execute_lock` falls back to `0o700` owner-verified `<temp_dir>/iv-locks[-<uid>]`; if a pre-placed symlink exists at either `lock_dir` or `<lock_dir>/<hex>.lock` (or temp lock dir is owned by another UID), lock acquisition refuses with `Err`.
- **EDGE-13 (`write_bytes_atomic` when `sync_dir` fails after `rename`):** If `sync_dir(dir)` returns `Err` after `std::fs::rename(&tmp_path, path)` succeeded, `write_bytes_atomic` preserves `path` intact and propagates `Err`.

## Architectural decisions

- **ADR-0009:** Use kernel-atomic no-overwrite rename (`renameat2(..., RENAME_NOREPLACE)` on Linux, `renamex_np(..., RENAME_EXCL)` on macOS) as primary move primitive on same-FS targets before `hard_link` and portable pre-checked `rename`.
  - Context: External SSDs/cards formatted exFAT/FAT32 reject `hard_link`, which previously forced a TOCTOU `path_exists_no_follow` + overwriting `rename` fallback.
  - Consequences: Eliminates same-FS rename overwrite windows on Linux/macOS (including exFAT) with zero new dependencies; other Unix/Windows targets fall back to `hard_link` then pre-checked `rename`.
- **ADR-0010:** Never delete `dst` when `remove_file(src)` fails; verify cross-device copies with full byte-count + SHA-256 re-read and `sync_dir(dst_dir)` before unlinking `src`.
  - Context: Deleting `dst` on any `remove_file(src)` error risks leaving zero surviving copies if `src` vanished externally or permission/transport errors occurred.
  - Consequences: Worst-case partial `remove_file(src)` leaves a verified duplicate (`BothVerified`) plus an explicit error rather than losing data.
- **ADR-0011:** Place advisory/OS `File::try_lock()` shoot execute locks under the user cache directory (`<cache_dir>/iv/locks/<sha256>.lock`) using OS-kernel auto-release semantics, never inside shoot folders and never unlinked.
  - Context: Putting dotfiles inside shoots breaks user cleanliness on view/USB mounts where `flock` support varies, while unlinking lockfiles causes classic unlock races.
  - Consequences: Zero extra files in photo shoots, crash-safe automatic kernel cleanup on `SIGKILL`, and portable locking across exFAT/USB shoot mounts.
- **ADR-0012:** Checkpoint `.iv.json` between `run_moves` and `run_cleanup`/`run_exports` and abort `execute_shoot` fast on fatal storage errors (`is_fatal_storage_error`).
  - Context: Large USB shoots take noticeable time to export after fast same-device moves; an unplug or crash during export would otherwise leave stale move paths unrecorded or flood a dead mount with I/O calls.
  - Consequences: `run_moves` progress is durable before encoding starts, and `execute_shoot` returns `Err(ShootError::Io(_))` promptly when a drive detaches.

## Non-goals

- Detecting or repairing silent flash bit-rot occurring offline inside an already-unplugged drive.
- Preventing external third-party programs or shell commands (`rm`, `mv`, other apps) from deleting or overwriting original files.
- Cross-host / distributed locks across multiple computers mounting the same network share simultaneously.
- Setting POSIX read-only permission bits (`chmod 0444`) on camera originals.
- Implementing a full on-disk pre-move Write-Ahead Journal with pre-hashing of every same-device RAW file (deferred Approach C).

## Open questions

None.

## Verification

`just verify` (`cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo build`, and full `cargo test` suite) must pass with zero warnings and zero skipped tests:
- Unit tests in `src/fs_atomic.rs` for `sync_dir` directory validation / no-file-mutation and `write_bytes_atomic` post-rename behavior.
- Unit & property-style tests in `src/shoot/mod.rs` and `src/shoot/execute.rs` covering:
  - `INV-1..INV-9` and `TR-1..TR-7`, including simulated `remove_file(src)` preservation of `dst`, corrupted/mutated cross-device copy hash abort, `mtime` preservation across `copy_atomic_then_remove`, dangling symlink collision refusal, symlink escapes in `selected/` and `exported/<preset>/`, symlinked `shoot.root` support, pair-move rollback failure reporting and `PhotoItem` disk-truth alignment, same-shoot vs distinct-shoot `ShootExecuteLock` contention (`ShootLocked`), read-only cache-dir fallback, view-only zero-write verification, fatal-error fast abort when `shoot.root` disappears, and move-phase checkpoint `.iv.json` durability.
- Unit tests in `src/ui/tests.rs` verifying `IvApp::poll_background` adopts progressed `Shoot` state on worker `Err` without overwriting checkpointed `.iv.json`.
- Integration regression check via existing `tests/end_to_end_shoot.rs`.

### Traceability

| ID      | Enforced at (type/guard/code) | Verified by (test/check) | Status  |
| ------- | ----------------------------- | ------------------------ | ------- |
| INV-1   | `src/decode/mod.rs`, `src/decode/raw_preview.rs`, `src/export.rs` (read-only opens) | `execute::tests::read_only_originals_remain_intact_across_decode_and_export` | verified |
| INV-2   | `src/shoot/execute.rs` (`rename_noreplace`, `place_file_no_overwrite_same_fs_with`) | `execute::tests::move_file_blocks_file_and_dangling_symlink_collisions_and_cleans_mvtmp` | verified |
| INV-3   | `src/shoot/execute.rs` (`place_file_no_overwrite_same_fs_with`, `copy_atomic_then_remove_with`) | `execute::tests::move_and_copy_never_delete_dst_when_remove_file_src_fails` | verified |
| INV-4   | `src/shoot/execute.rs` (`copy_atomic_then_remove_with`, `sha256_file`) | `execute::tests::copy_atomic_then_remove_verifies_sha256_preserves_metadata_and_cleans_corrupt_tmp` | verified |
| INV-5   | `src/fs_atomic.rs` (`sync_dir`, `write_bytes_atomic`), `src/shoot/execute.rs` (`sync_move_dirs_with`) | `execute::tests::sync_dir_runs_before_src_unlink_and_tr3_reconciles_safely` | verified |
| INV-6   | `src/shoot/mod.rs` (`ensure_no_symlink_components`, `ensure_slot_dir_no_symlink`, `pending_change_count`), `src/shoot/execute.rs` (`run_moves`, `run_exports`, `clean_one_tracked_export`) | `shoot::tests::{ensure_no_symlink_components_enforces_dir_vs_file_and_allows_symlink_base, pending_change_count_excludes_symlinked_slots_and_exports}`, `execute::tests::symlink_containment_blocks_internal_escapes_while_allowing_symlink_root` | verified |
| INV-7   | `src/shoot/mod.rs` (`Shoot::set_mark`), `src/shoot/execute.rs` (`apply_pair_rollback`, `record_partial_moved_pairs`) | `shoot::tests::set_mark_keeps_mark_dirty_for_split_pair_after_revert`, `execute::tests::pair_move_rollback_failure_aligns_disk_truth_and_preserves_dirty_flag` | verified |
| INV-8   | `src/shoot/execute.rs` (`ShootExecuteLock`, `acquire_execute_lock`, `acquire_execute_lock_in`, `execute_shoot`) | `execute::tests::execute_lock_prevents_concurrent_runs_with_cache_fallback_and_symlink_guards` | verified |
| INV-9   | `src/shoot/execute.rs` (`is_fatal_storage_error`, `execute_phases_with`, `run_exports_with`), `src/ui/mod.rs` (`apply_executed_shoot`, `poll_background`) | `execute::tests::fatal_storage_abort_checkpoints_moves_and_skips_downstream_phases`, `ui::tests::poll_background_adopts_progressed_shoot_on_accessible_err_and_ignores_panic_sentinel` | verified |
| TR-1    | `src/shoot/execute.rs` (`place_file_no_overwrite_same_fs_with`, `copy_atomic_then_remove_with`) | `execute::tests::move_and_copy_never_delete_dst_when_remove_file_src_fails` | verified |
| TR-2    | `src/shoot/execute.rs` (`rename_noreplace`, `place_file_no_overwrite_same_fs_with`) | `execute::tests::move_file_blocks_file_and_dangling_symlink_collisions_and_cleans_mvtmp` | verified |
| TR-3    | `src/shoot/execute.rs` (`move_file_no_overwrite`), `src/shoot/mod.rs` (`reconcile_shoot_in_place`) | `execute::tests::sync_dir_runs_before_src_unlink_and_tr3_reconciles_safely` | verified |
| TR-4    | `src/shoot/execute.rs` (`place_file_no_overwrite_same_fs_with`, `copy_atomic_then_remove_with`) | `execute::tests::move_and_copy_never_delete_dst_when_remove_file_src_fails` | verified |
| TR-5    | `src/shoot/execute.rs` (`place_file_no_overwrite_same_fs_with`, `copy_atomic_then_remove_with`) | `execute::tests::sync_dir_runs_before_src_unlink_and_tr3_reconciles_safely` | verified |
| TR-6    | `src/shoot/execute.rs` (`execute_shoot`, `execute_phases_with`, `run_exports_with`) | `execute::tests::execute_lock_prevents_concurrent_runs_with_cache_fallback_and_symlink_guards`, `execute::tests::fatal_storage_abort_checkpoints_moves_and_skips_downstream_phases` | verified |
| TR-7    | `src/shoot/execute.rs` (`run_moves`, `run_exports`, `clean_one_tracked_export`) | `execute::tests::symlink_containment_blocks_internal_escapes_while_allowing_symlink_root` | verified |
| EDGE-1  | `src/shoot/execute.rs` (`path_exists_no_follow`, `move_file_no_overwrite`, `copy_atomic_then_remove_with`) | `execute::tests::move_file_blocks_file_and_dangling_symlink_collisions_and_cleans_mvtmp` | verified |
| EDGE-2  | `src/shoot/execute.rs` (`place_file_no_overwrite_same_fs_with`, `copy_atomic_then_remove_with`) | `execute::tests::move_and_copy_never_delete_dst_when_remove_file_src_fails` | verified |
| EDGE-3  | `src/shoot/execute.rs` (`copy_atomic_then_remove_with`, `sha256_file`) | `execute::tests::copy_atomic_then_remove_verifies_sha256_preserves_metadata_and_cleans_corrupt_tmp` | verified |
| EDGE-4  | `src/shoot/execute.rs` (`place_file_no_overwrite_same_fs_with`) | `execute::tests::move_file_blocks_file_and_dangling_symlink_collisions_and_cleans_mvtmp` | verified |
| EDGE-5  | `src/shoot/mod.rs` (`ensure_no_symlink_components`), `src/shoot/execute.rs` (`execute_shoot`) | `shoot::tests::ensure_no_symlink_components_enforces_dir_vs_file_and_allows_symlink_base`, `execute::tests::symlink_containment_blocks_internal_escapes_while_allowing_symlink_root` | verified |
| EDGE-6  | `src/shoot/mod.rs` (`pending_change_count`), `src/shoot/execute.rs` (`run_moves`) | `shoot::tests::pending_change_count_excludes_symlinked_slots_and_exports`, `execute::tests::symlink_containment_blocks_internal_escapes_while_allowing_symlink_root` | verified |
| EDGE-7  | `src/shoot/mod.rs` (`pending_change_count`), `src/shoot/execute.rs` (`run_exports`, `clean_one_tracked_export`) | `shoot::tests::pending_change_count_excludes_symlinked_slots_and_exports`, `execute::tests::symlink_containment_blocks_internal_escapes_while_allowing_symlink_root` | verified |
| EDGE-8  | `src/fs_atomic.rs` (`sync_dir`, `handle_sync_dir_result`) | `fs_atomic::tests::sync_dir_validates_dirs_and_discriminates_errno_kinds` | verified |
| EDGE-9  | `src/shoot/mod.rs` (`Shoot::set_mark`), `src/shoot/execute.rs` (`apply_pair_rollback`) | `shoot::tests::set_mark_keeps_mark_dirty_for_split_pair_after_revert`, `execute::tests::pair_move_rollback_failure_aligns_disk_truth_and_preserves_dirty_flag` | verified |
| EDGE-10 | `src/shoot/execute.rs` (`is_fatal_storage_error`, `execute_phases_with`, `run_exports_with`), `src/ui/mod.rs` (`poll_background`) | `execute::tests::fatal_storage_abort_checkpoints_moves_and_skips_downstream_phases`, `ui::tests::poll_background_adopts_progressed_shoot_on_accessible_err_and_ignores_panic_sentinel` | verified |
| EDGE-11 | `src/shoot/execute.rs` (`acquire_execute_lock_in`, `execute_shoot`) | `execute::tests::execute_lock_prevents_concurrent_runs_with_cache_fallback_and_symlink_guards` | verified |
| EDGE-12 | `src/shoot/execute.rs` (`ensure_safe_lock_dir`, `acquire_execute_lock_in_inner`, `acquire_execute_lock_with_fallback`) | `execute::tests::execute_lock_prevents_concurrent_runs_with_cache_fallback_and_symlink_guards` | verified |
| EDGE-13 | `src/fs_atomic.rs` (`write_bytes_atomic_with_sync`, `write_bytes_atomic`) | `fs_atomic::tests::write_bytes_atomic_preserves_target_if_sync_dir_fails_and_allows_symlink_target` | verified |
