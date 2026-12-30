# XMP & IPTC Metadata Interoperability Research

Status: parked (waiting on hands-on Greycard usage before scoping)

## 1. What the Full Standard Specifies

"XMP" consists of two distinct layers:

1. **Container — ISO 16684-1 (XMP):**
   An XML/RDF envelope (`<x:xmpmeta>` → `<rdf:RDF>` → `<rdf:Description>`) defining data types (scalars, unordered `rdf:Bag`, ordered `rdf:Seq`, language-tagged `rdf:Alt`) and requiring tools to **preserve unknown namespaces** when rewriting a file.
2. **Standardized vocabularies inside XMP** (IPTC Photo Metadata Standard + Adobe core schemas):
   - **`dc:` (Dublin Core / ISO 15836):** `dc:title`, `dc:description` (caption), `dc:subject` (flat keywords), `dc:creator`, `dc:rights`.
   - **`xmp:` (XMP Basic):** `xmp:Rating` (`-1` or `0`–`5`), `xmp:Label` (single string), `xmp:CreateDate`, `xmp:ModifyDate`, `xmp:MetadataDate`, `xmp:CreatorTool`.
   - **`photoshop:` (Photoshop legacy bridge):** `photoshop:Headline`, `photoshop:Credit`, `photoshop:Source`, `photoshop:City`, `photoshop:State`, `photoshop:Country`, `photoshop:DateCreated`, `photoshop:Urgency`.
   - **`Iptc4xmpCore:` & `Iptc4xmpExt:` (IPTC Core & Extension):** Creator contact struct, sublocation, model/property releases, persons shown, artwork/organisation shown, digital source type / provenance, etc.
   - **`exif:` / `tiff:` / `aux:`:** Camera/GPS metadata mirrors and overrides.
   - **De-facto (non-ISO) extensions:** `lr:hierarchicalSubject` (nested keywords using `|`, e.g. `Places|Norway|Lofoten`), `mwg-rs:` (Metadata Working Group face regions).

## 2. Real-World Common Subset Across Apps

| Metadata | Standard XMP Tag | Commercial (Lightroom, Capture One, Photo Mechanic) | Linux (darktable, digiKam, Greycard, RawTherapee) | Verdict |
| :--- | :--- | :--- | :--- | :--- |
| **Star rating (0–5)** | `xmp:Rating` | Universal | Universal (RawTherapee reads) | **Rock-solid** |
| **Flat keywords** | `dc:subject` (`rdf:Bag`) | Universal | Universal | **Rock-solid** |
| **Title / Caption / Creator / Rights** | `dc:title`, `dc:description`, `dc:creator`, `dc:rights` | Universal | Universal in DAMs (darktable, digiKam) | **Rock-solid** |
| **Hierarchical keywords** | `lr:hierarchicalSubject` | Lightroom, Photo Mechanic, Capture One (configurable) | darktable, digiKam | **Strong de-facto standard** |
| **Color labels** | `xmp:Label` (string) | Works when names match (`Red`, `Yellow`, `Green`, `Blue`, `Purple`), though Lightroom allows custom text and Capture One has 7 colors | **Split:** Greycard uses `xmp:Label`; darktable allows multiple labels via `darktable:colorlabels` (`0..4`); digiKam adds `digiKam:ColorLabel` | **Fragile / partial** |
| **Pick / Reject flags** | *(none)* | Lightroom catalog / `xmpDM:pick`; Capture One has no pick flag | darktable uses `xmp:Rating = -1` for Reject; digiKam uses `digiKam:PickLabel` | **Not interoperable** |
| **Image edits (crop, exposure, curves)** | *(none)* | Proprietary (`crs:*`, Capture One `.cos`, DxO `.dop`) | Proprietary (`darktable:history`, `.pp3`, `.arp`, Greycard `.gcd`) | **Never interoperable** |

### Takeaway for `iv`

The genuinely universal core across both Linux and commercial apps is small:

- `xmp:Rating` (`0`–`5`)
- `dc:subject` (flat keywords, optionally mirrored to `lr:hierarchicalSubject`)
- `dc:title`, `dc:description`, `dc:creator`, `dc:rights`
- `xmp:Label` (best restricted to standard English color names: `Red`, `Yellow`, `Green`, `Blue`, `Purple`)

Pick/reject flags are not standardized across apps, which reinforces keeping `iv`'s physical **Slots** (`selected/`, `rejected/`, `trash/`) as the culling model rather than mapping `Keep`/`Reject`/`Trash` into XMP flags.

## 3. Sidecar Naming & Format Conventions

Apps also split on *where* XMP lives:

- **Commercial camp (Lightroom, Capture One, Photo Mechanic):**
  - Sidecar name: **`<stem>.xmp`** (e.g., `DSCF0001.xmp`) for RAW files.
  - For **JPEG / TIFF / DNG**, embeds XMP directly inside the image file rather than writing a `.xmp` sidecar.
- **Linux / FOSS camp (darktable, digiKam default, RawTherapee `.pp3`, ART `.arp`):**
  - Sidecar name: **`<filename>.<ext>.xmp`** (e.g., `DSCF0001.RAF.xmp`), avoiding collisions between RAW and JPEG files sharing the same stem.
  - **digiKam** offers a toggle for commercial `<stem>.xmp` compatibility (one mode at a time).
  - **darktable** reads `<stem>.xmp` once on initial import for migration, then writes `<filename>.<ext>.xmp`.
  - **RawTherapee** uses `.pp3` for edits and treats XMP as read-only metadata input.
  - **Greycard** keeps its own edits and sync/merge state in `.gcd` and syncs standard organizational metadata (ratings, labels, keywords) through `.xmp`.

## 4. Open Design Questions for Future `iv` Scoping

1. **Scope:** Stay strictly on the safe common subset (`xmp:Rating`, `xmp:Label`, `dc:title`, `dc:description`, `dc:subject`, plus optional `lr:hierarchicalSubject`) while keeping `iv`-specific preview edits and `exported/` tracking in `.iv.json`.
2. **Foreign namespaces:** Losslessly preserve all unknown XML nodes/namespaces (`darktable:*`, `crs:*`, `Iptc4xmp*`, `digiKam:*`, etc.) on any write.
3. **Sidecar naming strategy:** Choose between `<stem>.xmp`, `<raw>.xmp`, or configurable/auto-detecting existing sidecars without mutating source RAW/JPEG files in place.
4. **Greycard interop details:** Confirm Greycard's exact `.xmp` naming convention, `xmp:Label` vocabulary, and conflict/merge behavior with `.gcd` after hands-on testing.
5. **Slots stay orthogonal:** Do not encode **Shoot** culling **Marks** / **Slots** into XMP ratings or labels.
