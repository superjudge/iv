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

**UI Session**:
The headless interaction state of `iv`—owning the active **Shoot**, **Mode**, **Filter**, focus, viewport state, sidebar state, and execute status—that consumes inputs and emits effects without `egui` or threads.
_Avoid_: App state, controller

**Mode**:
One of the three modal input states (`Normal`, `Crop`, `Command`) governing how keystrokes are interpreted.

**Filter**:
The visibility predicate (`All`, `Unhandled`, `Kept`, `Rejected`, `Trash`) narrowing which photos in the active **Shoot** are navigable.

**Library Root**:
A configured storage location (local directory or external drive mount point) containing **Shoots**, tracked as online or offline.
_Avoid_: Drive, volume, catalog

**Named Shoot**:
A **Shoot** with a human slug appended to its capture date, as distinct from an unnamed date-only **Shoot**.
_Avoid_: Job, project, catalogue

**Ingest**:
The workflow of copying photos—along with optional pre-ingest marks and edits—from a read-only **Ingest Source** into one or more **Shoots** under a **Library Root**.
_Avoid_: Download, import

**Ingest Source**:
A read-only media source (such as a mounted camera card or local folder) scanned for photos during **Ingest**.
_Avoid_: Card, camera folder

**Ingest Plan**:
The safety-validated dry-run set of target **Shoots**, **Slot** destinations, filename disambiguations, free-space checks, and warnings derived before copying during **Ingest**.
_Avoid_: Download queue, import list

**Offline Cache**:
Disposable local storage holding shoot summaries, photo metadata, and previews so disconnected **Library Roots** remain visually browsable read-only.
_Avoid_: Catalog, database

**Read-Only Gallery**:
An online-only, non-cullable image folder discovered under a **Shoot**'s `delivered/` (co-photographer or external deliveries) or `exported/` (preset or legacy exports) subtree.
_Avoid_: Protected folder, sub-shoot, virtual album

**Mark**:
The staged culling state on a photo (`Unmarked`, `Keep`, `Reject`, `Trash`) that maps to its target **Slot** on `:execute`.

**Primary**:
The base photo entry in a **Shoot** (`<stem>.<ext>` on export). It can be edited, reset, or marked, and cannot be deleted as a **Variant**.

**Variant**:
An additional independent non-destructive edit copy of a photo (`_01`, `_02`, … on export), sharing the **Primary**'s source files, **Mark**, and physical **Slot**, with its own edits and tracked exports.
_Avoid_: Virtual copy, duplicate file, clone
