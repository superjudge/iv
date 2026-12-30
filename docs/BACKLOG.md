# `iv` Backlog

- **Optional standard XMP metadata support (Greycard / darktable / Lightroom interop):** Investigate lazily reading and writing standardized `.xmp` metadata (`xmp:Rating`, `xmp:Label`, `dc:title`, `dc:description`, `dc:subject`) while preserving all foreign XML namespaces, keeping physical **Slots** as the culling model (so XMP ratings/labels stay orthogonal rather than encoding `Keep`/`Reject`/`Trash`), and keeping `iv`-specific preview edits and `exported/` tracking in `.iv.json`.
- **Multiple edit copies (variants) per photo:** Allow creating multiple independent edits from the same original photo in a **Shoot** (e.g. several different crops or adjustments from one source image) without duplicating the original files, with each variant tracked and exportable independently.
- **Command palette & runtime `:map` (follow-up):** Optional interactive fuzzy command palette and runtime `:map` / `:unmap` commands on top of the unified command registry.
