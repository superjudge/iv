# 04: Batch selection and Named Shoot ingest

**What to build:** Support mixed-day and multi-day **Ingest Sources** by adding keyboard range/toggle selection in grid and single views so users can ingest a selected batch either by date or into a **Named Shoot** (`<root>/<YYYY>/<YYYY-MM-DD>-<slug>/`), while keeping the zero-selection all-by-date flow as the effortless default.

**Blocked by:** 03: Disposable ingest fingerprint log and re-insert duplicate tracking

**Status:** ready-for-agent

- [ ] With no selection active, executing **Ingest** continues to ingest all remaining un-ingested photos grouped by EXIF date with zero extra steps.
- [ ] Users can select a range or arbitrary subset of photos via keyboard (in grid or single view), optionally cull and edit them, and execute only that selection either by date or as a **Named Shoot** (`<root>/<YYYY>/<YYYY-MM-DD>-<slug>/`, anchored on the batch's earliest capture date).
- [ ] Completed batch items immediately drop out of the un-ingested list (via the ingest log), leaving remaining photos ready for another batch or to stay on the card.
- [ ] Ingesting additional frames into an existing **Named Shoot** merges cleanly into the existing directory, respecting existing **Slots**, `.iv.json` edits, and collision rules.
- [ ] Pure **UI Session** and end-to-end tests verify range/toggle selection, mixed-day split into date + **Named Shoot**, multi-day merge into one **Named Shoot**, and incremental merge of missed frames, and `just verify` passes.
