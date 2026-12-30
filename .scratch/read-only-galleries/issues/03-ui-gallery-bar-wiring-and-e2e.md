# 03 — Top gallery pill bar, host wiring, e2e tests, and docs

Status: ready-for-agent

## Goal

Render the conditional top **Read-Only Gallery** pill bar, wire `IvApp` gallery scanning/refresh/read-only guards, add end-to-end tests, update `GLOSSARY.md`, and retire the backlog item per [spec.md](../spec.md).

## Acceptance Criteria

- [ ] `show_gallery_bar` in `src/ui/overlays.rs` renders clickable `[Shoot (N)]`, `delivered/...`, and `exported/...` pills with a `READ-ONLY` badge when viewing a gallery.
- [ ] `StatusBarState` shows `READ-ONLY`, hides filter & mark chips, and shows gallery-specific disabled hover text when viewing a gallery.
- [ ] `IvApp::open_target_with_sidebar` resolves direct `delivered/`/`exported/` paths via `resolve_gallery_target` and adopts galleries on normal open.
- [ ] `IvApp::reload_current` and `JobOutcome::Execute` completion refresh the **Shoot**'s galleries.
- [ ] Histogram remains viewable (interactive levels disabled), viewport edits blocked, and window title indicates `[Read-Only]` in a gallery.
- [ ] End-to-end tests in `tests/end_to_end_shoot.rs` cover `delivered/` + `exported/` browsing, `delivered/`-only shoots, direct path opening, read-only zero-write invariant, and gallery refresh after `:execute`.
- [ ] `GLOSSARY.md` defines **Read-Only Gallery** and `docs/BACKLOG.md` retires the item.
