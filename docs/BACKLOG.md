# `iv` Backlog

- **Optional standard XMP metadata support (Greycard / darktable / Lightroom interop):** Investigate lazily reading and writing standardized `.xmp` metadata (`xmp:Rating`, `xmp:Label`, `dc:title`, `dc:description`, `dc:subject`) while preserving all foreign XML namespaces, keeping physical **Slots** as the culling model (so XMP ratings/labels stay orthogonal rather than encoding `Keep`/`Reject`/`Trash`), and keeping `iv`-specific preview edits and `exported/` tracking in `.iv.json`.
- **Command palette & runtime `:map` (follow-up):** Optional interactive fuzzy command palette and runtime `:map` / `:unmap` commands on top of the unified command registry.
- **Complete undo/redo semantics for all operations:** Investigate a unified undo/redo history stack covering culling **Marks**, non-destructive edits, crop/straighten, and **Variant** creation/deletion (including interaction with auto-save and `:execute` boundaries).
