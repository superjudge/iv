# 02: Undo history engine and UI Session integration

Status: ready-for-agent

## Scope

- Create `src/ui/session/history.rs` with `UNDO_HISTORY_LIMIT = 200`, `UNDO_COALESCE_WINDOW = 500ms`, `CoalesceKey`, `UndoOp` (`Mark`, `Edit`, `CreateVariant`, `DeleteVariant`), `UndoEntry`, and `UndoHistory` (coalescing, no-op pop, seal, cap, push/pop undo & redo, clear).
- Add `WidgetEvent::EndEditDrag`, `shoot_history`, `ingest_history`, `can_undo()`, and `can_redo()` to `UiSession` in `src/ui/session/mod.rs`.
- Record mutations in `src/ui/session/shoot.rs` and `src/ui/session/ingest.rs` (`mark_active_photo`, `mutate_active_edit`, `apply_auto_levels`, `set_active_edit_direct`, `handle_variant_action`).
- Seal active coalesced entries on navigation (`move_in_filtered`, `jump_filtered`, `GridClickPhoto`, `switch_gallery`) and `WidgetEvent::EndEditDrag`.
- Clear `shoot_history` on shoot open/switch (online or offline), `apply_executed_shoot`, and `apply_reload_result` (when `shoot_reloaded`).
- Clear `ingest_history` on `adopt_ingest_scan`, ingest close/discard, and `IngestConfirmExecute` when enqueued.
- Implement `perform_undo` / `perform_redo` with read-only and execute-in-flight guards, exact restoration (including **Variant** sorted reinsert, **Primary** mark/slot sync, `prev_ingest_disposition`, and `queued_stale_exports`), **Filter** relaxation to `Filter::All` only when hidden, **Mode::Crop** retention/exit, dirty/timestamp/count syncing, and concise status messages.
- Add unit tests in `src/ui/session/history.rs` and `src/ui/session/tests.rs`.

## Verification

- `just fmt && just verify` passes.
