# 07: Offline Cache previews and read-only offline Shoot browsing

**What to build:** Introduce the disposable **Offline Cache** storing ~1024 px unedited WebP previews (including extracted embedded previews for RAW-only photos) alongside cached `EditParams`, `Mark`, and `ExifSummary`, populated passively when opening an online **Shoot**, so offline **Shoots** open read-only inside `iv`'s existing grid and single-photo views with live GPU-rendered edits.

**Blocked by:** 06: Collapsible sidebar directory tree and quick Shoot jump

**Status:** ready-for-agent

- [ ] Opening/browsing an online **Shoot** passively populates the disposable **Offline Cache** with ~1024 px unedited WebP previews (from source JPEGs or extracted embedded previews for RAW-only items) and cached per-photo metadata (`EditParams`, `Mark`, `ExifSummary`, capture time).
- [ ] Opening a cached offline **Shoot** from the sidebar tree loads it read-only in `iv`'s existing grid and single-photo views, supporting all **Filters** (`All`, `Unhandled`, `Kept`, `Rejected`, `Trash`) and rendering cached `EditParams` live on the GPU without re-encoding thumbnails when edits change online.
- [ ] Offline **Shoots** display a clear banner naming the disconnected **Library Root** and block all mutating operations (marking, cropping/editing, manifest writes, and execute) with clear status feedback.
- [ ] Opening an offline **Shoot** whose previews have not yet been cached shows a clear placeholder naming the **Library Root** to connect and suggesting `:cache-drive`.
- [ ] Deleting the entire **Offline Cache** directory never breaks `iv` or loses any user data.
- [ ] Tests cover WebP preview generation (JPEG + RAW-only), read-only **UI Session** mutation guards, GPU edit rendering on cached previews, uncached placeholder state, and cache-wipe resilience, and `just verify` passes.
