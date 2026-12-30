# 02 — Offline Cache variant support

Status: ready-for-agent

## Goal

Persist **Variant** `EditParams` in the **Offline Cache** while reusing the single ~1024 px WebP preview per physical photo (`source_key()`) per [spec.md](../spec.md).

## Acceptance Criteria

- [ ] `OfflinePhotoEntry` adds optional `variant_id: Option<u32>`.
- [ ] `cache_shoot_previews_with_progress` keys preview files on `source_key()` and reuses the preview across sibling variants without re-encoding.
- [ ] `sync_shoot_metadata_to_offline_cache` syncs variant additions, edits, and deletions.
- [ ] `load_offline_shoot` restores `variant_id` and populates `Shoot::next_variant_ids`.
- [ ] Unit test verifies 1 WebP file on disk for a photo with 2 variants and distinct `EditParams` roundtripping.
