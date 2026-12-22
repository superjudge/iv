# 08: On-demand drive caching (:cache-drive), Ingest cache hook, and pruning (:cache-prune)

**What to build:** Complete the **Offline Cache** lifecycle by passively populating previews during **Ingest**, adding an explicit `:cache-drive` command and sidebar trigger to background-index an entire connected **Library Root** on demand, preserving disconnected **Library Roots** without automatic LRU eviction, auto-pruning removed items when a **Library Root** is online, and adding `:cache-prune`.

**Blocked by:** 01: Core mounted Ingest with dry-run Ingest Plan, 07: Offline Cache previews and read-only offline Shoot browsing

**Status:** ready-for-agent

- [ ] Completing an **Ingest** passively populates **Offline Cache** previews and metadata for the newly copied **Shoots** so they remain browsable immediately even if the external **Library Root** is disconnected afterward.
- [ ] `:cache-drive` (and a matching sidebar trigger on online **Library Roots**) runs background indexing with progress/status reporting for all uncached **Shoots** on that **Library Root**, while startup never auto-crawls newly mounted drives.
- [ ] Disconnected **Library Roots** are never automatically LRU-evicted from the **Offline Cache** when other drives are browsed.
- [ ] Scanning or opening an online **Library Root** automatically prunes stale **Offline Cache** entries for photos or **Shoots** that no longer exist on disk.
- [ ] `:cache-prune` lets the user manually reclaim or clear **Offline Cache** storage on demand with a clear summary status message.
- [ ] Tests cover passive ingest caching, background `:cache-drive` completion/progress, non-eviction of offline roots, online stale-entry pruning, and `:cache-prune`, and `just verify` passes.
