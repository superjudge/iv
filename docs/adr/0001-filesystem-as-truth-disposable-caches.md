# Filesystem as truth with disposable caches

As `iv` expands to cover **Ingest** and multi-drive **Offline Cache** browsing across disconnected **Library Roots**, the filesystem (directory layout and **Slots**) plus per-**Shoot** `.iv.json` remains the sole source of truth. All cross-drive state (shoot summaries, ingest history, and offline previews) lives strictly in disposable, rebuildable local caches, and offline **Shoots** remain strictly read-only.

## Considered Options

- **Centralized catalog database (e.g., SQLite DAM storing tags, virtual albums, and queued offline edits):** Rejected because it introduces sync and conflict hazards when drives disconnect or files change outside `iv`, and undermines `iv`'s restraint-first simplicity.

## Consequences

- Offline **Shoots** cannot be culled or edited until their **Library Root** reconnects.
- Cross-shoot photo search, tags, and virtual albums remain out of scope.
- Wiping `~/.cache/iv/` never loses user work.
