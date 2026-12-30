# 04 — Grid crop previews, status bar badges, e2e tests, and docs

Status: ready-for-agent

## Goal

Render live edited/cropped thumbnails and variant badges in Grid View, show variant badges in the status bar and window title, add end-to-end coverage, update `GLOSSARY.md`, and retire the backlog item per [spec.md](../spec.md).

## Acceptance Criteria

- [ ] `GridState` caches thumbnails by `GridThumbKey` (path + edit parameters), renders non-identity edits via `export::render_to_rgba`, and shows a compact variant badge.
- [ ] `StatusBarState::variant_badge` displays `[pos/total]` / `[pos/total · _01]` and window title includes `_01` suffix on variants.
- [ ] End-to-end test in `tests/end_to_end_shoot.rs` exercises create/edit/crop/grid/mark/auto-advance/execute/v2 manifest/offline cache/delete/stale cleanup.
- [ ] `GLOSSARY.md` defines **Mark**, **Primary**, and **Variant**.
- [ ] `docs/BACKLOG.md` retires the variants item while retaining the new undo/redo item.
