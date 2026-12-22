# 02: Pre-ingest culling, JPEG preview edits, and lazy manifest write

**What to build:** Enable users to browse, cull with `iv`'s four-state marks, and apply full JPEG preview edits (exposure, black/white point, crop, rotate) inside **Ingest** before copying, routing each photo into its corresponding **Slot** (while skipping `Trash`), writing destination `.iv.json` lazily only when edits exist, and confirming before discarding un-executed work.

**Blocked by:** 01: Core mounted Ingest with dry-run Ingest Plan

**Status:** ready-for-agent

- [ ] Inside **Ingest**, users can mark photos `Keep`, `Reject`, `Trash`, or `Unhandled` and filter by **Filter** using the same modal input rules (**Mode** stays `Normal`/`Crop`/`Command`), while keeping the **Ingest Source** strictly read-only.
- [ ] JPEG photos support `iv`'s live GPU preview edits (exposure, black/white point, crop, rotate) during **Ingest**, while RAW-only items remain cull-only via embedded previews.
- [ ] Executing the **Ingest Plan** copies `Keep` into `selected/`, `Unhandled` into `root`, `Reject` into `rejected/`, and skips `Trash` completely (discarding any edits made to skipped photos and reflecting skipped counts in the **Ingest Plan**).
- [ ] Destination `.iv.json` is written or merged lazily only for target **Shoots** where at least one copied photo has non-default edits; otherwise filesystem **Slots** alone encode the cull without creating `.iv.json`.
- [ ] Leaving **Ingest** or closing `iv` while un-executed marks or edits exist prompts for confirmation before discarding in-memory work.
- [ ] Headless **UI Session** tests and end-to-end ingest tests verify mark routing, `Trash` skipping, lazy manifest creation/merging, and discard confirmation, and `just verify` passes.
