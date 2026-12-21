# Repository Agent Instructions

## Semantic Versioning

- `Cargo.toml` (`package.version`) is the single source of truth for `iv`'s version (surfaced by both `iv --version` and the GUI).
- Before merging a branch into `main` or cutting a release, evaluate the changes since the last version bump and proactively **suggest** the appropriate Semantic Versioning (`MAJOR.MINOR.PATCH`) increment with a brief rationale:
  - **PATCH (`x.y.Z`):** Bug fixes, stability/performance improvements, UI polish, documentation updates, and internal refactors that do not add user-facing features or break compatibility.
  - **MINOR (`x.Y.0`):** Backwards-compatible new user-facing features (new commands, keybindings, UI controls, status bar metadata, export options, or config keys with defaults). While on `0.y.z`, breaking changes to config, manifest, or CLI behavior may also use a MINOR bump with an explicit note.
  - **MAJOR (`X.0.0`):** Breaking changes to `config.toml`, `.iv.json`, CLI flags, or shoot folder conventions once `1.0.0` is reached (or when declaring `1.0.0` stable).
- Always suggest the version bump to the user rather than modifying `Cargo.toml` silently, unless the user explicitly asks to bump the version.

## Verification

Run `just verify` before committing (format check, strict Clippy, build, and full test suite). See `Justfile`.

## Agent skills

### Issue tracker

Issues and specs are tracked as local markdown files under `.scratch/<feature>/`. See `docs/agents/issue-tracker.md`.

### Triage labels

Default five canonical roles (`needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context (`GLOSSARY.md` and `docs/adr/` at the repo root). See `docs/agents/domain.md`.
