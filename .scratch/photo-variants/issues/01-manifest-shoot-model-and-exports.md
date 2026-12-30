# 01 — Manifest, Shoot model, and export planning

Status: ready-for-agent

## Goal

Add **Primary** / **Variant** data model, `.iv.json` `version: 1 | 2` persistence, shared-mark & move syncing, `<stem>_{id:02}` export naming with collision refusal, and stale cleanup per [spec.md](../spec.md).

## Acceptance Criteria

- [ ] `MANIFEST_VERSION_VARIANTS = 2`, `VariantRecord`, optional `variants` / `next_variant_id` on `PhotoRecord`, and `load_manifest` accepting `1 | 2`.
- [ ] `PhotoItem::variant_id`, `source_key()`, `export_stem()`, `variant_suffix()`, `variant_group_badge()`, and `Shoot::next_variant_ids`.
- [ ] `Shoot::create_variant` / `Shoot::delete_variant` with monotonic IDs, Primary delete refusal, and stale cleanup queueing.
- [ ] `Shoot::counts()` counts physical photos only; `Shoot::set_mark` mirrors marks across sibling variants; `compare_photos` keeps siblings grouped after their **Primary**.
- [ ] `plan_moves` skips variants and mirrors moved/in-place/rollback state to sibling variants.
- [ ] `plan_exports_with` claims Primary filenames first and refuses colliding variant filenames via `PlanRefusal::ExportFilenameCollision`.
- [ ] Unit tests in `manifest.rs`, `shoot/mod.rs`, `plan.rs`, and `execute.rs` pass.
