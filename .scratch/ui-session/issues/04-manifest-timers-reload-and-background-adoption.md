# 04: Move manifest flush, deterministic timers, reload, and background adoption into `UiSession`

**What to build:** Move dirty-manifest export and save-result reconciliation (`take_dirty_manifest` / `record_manifest_save_result`), unified deterministic `tick(now)` (autosave debounce, status TTL, execute-toast TTL, repaint deadlines), lazy EXIF deduplication and batch adoption, library scan adoption, `:reload` adoption (`EDGE-17` generation monotonicity and status priority), and CR-0003 execute-completion adoption (with caller-checked `root_accessible: bool`) into **UI Session**, leaving the desktop shell as a thin `egui`, disk-I/O, and worker adapter with no mutable **Shoot** escape hatch.

**Blocked by:** 03: Move marking, edits, `AutoLevels` gating, and widget feedback into `UiSession`

**Status:** ready-for-agent

- [ ] **UI Session** never exposes `&mut Shoot`; manifest flushing uses `take_dirty_manifest` and `record_manifest_save_result`, preserving drive-count syncing on success and status error reporting on failure.
- [ ] Unified `tick(now)` deterministically fires manifest flush at `300 ms` debounce, expires status messages after `5 s`, auto-dismisses clean execute toasts after `3 s`, keeps error/conflict toasts sticky, and computes the next repaint deadline without calling `Instant::now()`.
- [ ] `:reload` adoption preserves `decode_generation` when no **Shoot** is open (`EDGE-17`), reloads UX keymap settings, and keeps status-message priority identical.
- [ ] Lazy active EXIF deduplication prevents repeated reads per photo key, and background EXIF batch adoption ignores stale **Shoot** roots and preserves the active photo by key across chronological re-sorting.
- [ ] `adopt_execute_completion` adopts a progressed **Shoot** on error if and only if `root_accessible`, root matches the current **Shoot**, and state changed—ignoring panic sentinels and unmounted roots (CR-0003 INV-9 / EDGE-10).
- [ ] Pure in-process tests cover every timer, reload, EXIF, library-scan, manifest-flush, and execute-adoption case deterministically with zero `sleep` calls, threads, or temp directories.
- [ ] `just verify` passes cleanly.
