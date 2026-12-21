# Coding Standards

Judgement-call conventions checked during code review. Mechanical rules stay in `rustfmt` and `clippy --all-targets -- -D warnings`.

## Cross-Platform RAII Drop Order

When pairing an open `std::fs::File` with an unlink-on-drop cleanup guard (such as `TempPathGuard`), declare and return the guard *before* the `File` (`(TempPathGuard, File)`). Rust drops locals in reverse declaration order, guaranteeing the file handle closes before `remove_file` runs on early `?` returns—avoiding silent sharing-violation leaks on Windows.

## Glossary Fidelity

Use canonical terms from `GLOSSARY.md` (`Shoot`, `Slot`, `Shoot Plan`, `Stale Export`, `UI Session`, `Mode`, `Filter`) in new types, diagnostics, and comments. Avoid synonyms listed under `_Avoid_`.

## Consistent Module Encapsulation

Within a module, pick one visibility style for sibling structs (either private fields with getters or `pub(crate)` fields) rather than mixing both without a clear invariant requiring encapsulation.

## Test Hygiene

Delete unused bindings in tests instead of silencing them with `let _ = ...`.
