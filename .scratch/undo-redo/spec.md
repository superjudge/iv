# Complete Undo/Redo

Status: approved

## Overview

Introduce a unified, in-memory, bounded undo/redo timeline for staged mutations in both **Shoot** and **Ingest** workflows inside the **UI Session**. Users can undo and redo culling **Marks**, non-destructive edits (exposure, levels, auto-levels, crop, straighten, rotate, resets), and **Variant** creation/deletion using familiar Vim (`u`, `C-r`, `[count]`) and GUI (`C-z`, `C-S-z`) bindings as well as `:undo [N]` and `:redo [N]` commands.

## Decisions

### 1. Scope & Hard Boundaries
- Track all staged in-memory mutations in:
  - **Shoot**: **Marks**, all `EditParams` changes (interactive drags, crop, straighten, rotate, exposure, levels, auto-levels, resets), and **Variant** create/delete.
  - **Ingest**: pre-ingest **Marks** and edits.
- Keep separate histories per context (`shoot_history` and `ingest_history`) inside `UiSession`.
- Hard boundaries clear the relevant history:
  - **Shoot**: opening/switching a **Shoot** (online or offline), completing `:execute` (`apply_executed_shoot`), and `:reload` when the **Shoot** is reloaded.
  - **Ingest**: scanning/opening a new **Ingest Source**, closing/discarding **Ingest**, and enqueuing an **Ingest** batch (FIFO).
- Read-only contexts (**Read-Only Gallery**, offline **Shoot**) and in-flight `:execute` ignore undo/redo mutations cleanly.

### 2. Granularity & Focus
- Single chronological timeline per active **Shoot** (or **Ingest**).
- Undoing or redoing an entry automatically focuses the affected item (including its specific **Variant**).

### 3. Keybindings & Commands
- Commands: `:undo [N]` and `:redo [N]` where `N` is an optional positive integer (`N >= 1`; `0` is rejected).
- Default **Mode::Normal** bindings:
  - `u` → `:undo`
  - `C-r` → `:redo`
  - `U` → `:unmark` (shifted from `u`)
  - `C-z` → `:undo`
  - `C-S-z` → `:redo`
- Default **Mode::Crop** bindings:
  - `C-z` → `:undo`
  - `C-S-z` → `:redo`
- All bindings remain remappable via `config.toml`.
- Vi `[count]` prefix multiplies `u` / `C-r` (e.g., `3u`, `2C-r`).

### 4. Coalescing
- Coalesce interactive mouse drags into one entry per drag, sealed when the drag ends (`drag_stopped()` → `WidgetEvent::EndEditDrag`), on navigation, or on any other action.
- Coalesce rapid (`< 500 ms`) same-kind incremental tweaks (`Exposure`, `Straighten`, `BlackPoint`, `WhitePoint`) on the same item.
- If a coalesced entry's `after` state equals its `before` state (e.g., dragging back to the start), pop it as a no-op so no empty step remains.
- Discrete operations (**Mark**, 90° rotate, aspect preset/flip, `ResetCrop`, `ResetLevels`, `ResetEdits`, `AutoLevels`, **Variant** create/delete) never coalesce.

### 5. Persistence & Capacity
- In-memory only; capped at `200` entries (`UNDO_HISTORY_LIMIT = 200`), evicting the oldest entries first.
- Survives 300 ms `.iv.json` auto-saves; undoing/redoing dirties the manifest again (`manifest_dirty = true`, refreshes `last_edit_at`) so the restored state auto-saves naturally.
- Pushing any new mutation clears the redo stack.

### 6. Filter Visibility
- Keep the active **Filter** when the restored item still matches it.
- Relax to `Filter::All` only if the restored item would otherwise be hidden by the active **Filter**.

### 7. Mode::Crop Behavior
- Stay in `Mode::Crop` when undoing/redoing an edit on the currently focused editable photo.
- Exit `Mode::Crop` to `Mode::Normal` when undo/redo jumps to a different photo or restores an uneditable item.

### 8. Feedback
- Concise status messages:
  - Single entry: `"Undid: <description> (<label>)"` / `"Redid: <description> (<label>)"`
  - Multiple entries (`N > 1`): `"Undid N changes (last: <description> (<label>))"` / `"Redid N changes (last: <description> (<label>))"`
  - Empty stack: `"Nothing to undo"` / `"Nothing to redo"`
