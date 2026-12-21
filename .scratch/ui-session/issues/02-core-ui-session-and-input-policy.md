# 02: Core `UiSession` seam for Shoot, Mode, Filter, focus, and input policy

**What to build:** Introduce the pure in-process **UI Session** module owning the active **Shoot**, **Mode**, **Filter**, internal `FocusOwner`, sidebar/grid/help/histogram toggle state, and stateless-mode key router, returning coalesced `SessionEffects` executed by a fixed-order runner on the desktop shell, and moving backslash-peek and `egui` `Tab`/`Ctrl` event consumption behind `InputConsumption::retain_key`.

**Blocked by:** 01: Stateless-mode `KeyRouter` and pure rotation helper

**Status:** ready-for-agent

- [ ] **UI Session** has zero imports or usage of `egui`, threads, channels, filesystem I/O, or the ambient system clock (`Instant::now()`).
- [ ] An internal `FocusOwner` enum (`Help`, `CommandLine`, `Crop`, `Sidebar`, `ZoomedViewport`, `Grid`, `Viewport`) governs keyboard routing, Escape cascading, and modal precedence consistently.
- [ ] Coalesced `SessionEffects` carry optional `ViewportEffect`, `CacheSync` flags, ordered `SessionCommand` items, and repaint hints with a `merge` operation, executed in one fixed dependency order by the desktop shell.
- [ ] The desktop shell holds **UI Session**, viewport state, grid state, and decode cache as disjoint fields and delegates backslash-peek eligibility and `Tab`/`Ctrl` event retention to `UiSession`'s pure input-policy queries (no inline modal checks).
- [ ] Pure in-process tests verify **Mode** transitions, sidebar-vs-`Crop` focus blocking, `:crop` clearing sidebar focus, **Filter** switching/cycling/clamping, Escape cascading, zoom-pan routing, backslash-peek eligibility, and `InputConsumption::retain_key`.
- [ ] `just verify` passes cleanly with the desktop shell's public interface preserved.
