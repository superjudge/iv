# 01: Commands, Ctrl+Shift key support, and keybindings

Status: ready-for-agent

## Scope

- Add `Action::Undo(usize)` and `Action::Redo(usize)` to `src/ui/command.rs` with `:undo [N]` and `:redo [N]` parsing (rejecting `0`), `canonical_command`, `description`, and `CommandSpec` entries.
- Extend `src/ui/keymap.rs` to support `C-S-<ch>` keybindings across `normalize_event_key`, `parse_key_sequence`, `format_display_token`, and `wants_ctrl_shift_key`.
- Multiply `Action::Undo` and `Action::Redo` by the active Vi `[count]` in `KeyRouter::finalize_action`.
- Update default keybindings:
  - `Mode::Normal`: `u` → `Undo(1)`, `C-r` → `Redo(1)`, `U` → `SetMark(Unmarked)`, `C-z` → `Undo(1)`, `C-S-z` → `Redo(1)`.
  - `Mode::Crop`: `C-z` → `Undo(1)`, `C-S-z` → `Redo(1)`.
- Update `InputConsumption::retain_key` in `src/ui/session/mod.rs` to preserve `Ctrl+Shift` keys, and add temporary no-op dispatch arms for `Action::Undo(_)` and `Action::Redo(_)`.
- Update the existing `u` → `:unmark` keymap test and add unit tests for command parsing, `C-S-z`, `3u`, `2C-r`, config remapping, and `wants_ctrl_shift_key`.

## Verification

- `just fmt && just verify` passes.
