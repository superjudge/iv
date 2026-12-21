# iv

A keyboard-driven photo culling and lightweight editing tool for managing local shoots of RAW/JPEG photos.

## Language

**Shoot**:
A directory of photos managed by `iv`, containing its source files across **Slots**, its manifest (`.iv.json`), and its `exported/` outputs.
_Avoid_: Folder, project, library entry

**Slot**:
One of the four physical directories inside a **Shoot** (`root`, `selected/`, `rejected/`, `trash/`) where a photo's source files live.
_Avoid_: Folder slot, bucket

**Shoot Plan**:
The safety-validated set of actionable moves, **Stale Export** cleanups, and preset exports—plus any refusals or conflicts—derived from a **Shoot** and enabled export presets.
_Avoid_: Pending changes, work list

**Stale Export**:
A tracked export file under `exported/` that no longer belongs on disk—either orphaned (its photo disappeared) or superseded (the photo is no longer kept, became RAW-only, or changed export format).
_Avoid_: Orphan export, old export
