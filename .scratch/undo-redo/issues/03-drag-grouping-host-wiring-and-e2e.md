# 03: Interactive drag grouping, host wiring, and e2e tests

Status: ready-for-agent

## Scope

- Return `ViewportOutput { edit_changed: bool, drag_finished: bool }` from `show_photo_viewport` in `src/ui/viewport.rs` (wired to `response.drag_stopped()`) and update callers.
- Add `pub drag_finished: bool` to `CropToolbarOutput` (`straight_resp.drag_stopped()`) and `HistogramOverlayOutput` (`track_resp.drag_stopped()`) in `src/ui/overlays.rs`.
- Emit `WidgetEvent::EndEditDrag` in `src/ui/mod.rs` whenever any of the three surfaces finishes a drag.
- Expose `IvApp::can_undo()` and `IvApp::can_redo()`.
- Add end-to-end tests:
  - `headless_iv_app_undo_redo_across_marks_edits_variants_and_execute_boundary` in `tests/end_to_end_shoot.rs`.
  - `headless_iv_app_ingest_undo_redo_and_enqueue_boundary` in `tests/end_to_end_ingest.rs`.
- Remove the completed undo/redo bullet from `docs/BACKLOG.md` and mark this ticket `done`.

## Verification

- `just fmt && just verify` passes.
