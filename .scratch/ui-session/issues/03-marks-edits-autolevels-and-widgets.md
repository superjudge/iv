# 03: Move marking, edits, `AutoLevels` gating, and widget feedback into `UiSession`

**What to build:** Move photo marking (with **Filter**-ejection neighbor fallback and `auto_advance_on_mark`), geometry and tone edit mutations (taking caller-supplied `active_dims`), RAW-only and execute-in-flight edit guards, `AutoLevels` preflight gating (`ComputeAutoLevels` command plus `apply_auto_levels`), and panel/overlay widget callbacks (`apply_widget(WidgetEvent, now)`) into **UI Session**, retiring the separate desktop shell actions module.

**Blocked by:** 02: Core `UiSession` seam for Shoot, Mode, Filter, focus, and input policy

**Status:** ready-for-agent

- [ ] Photo marking preserves active-selection fallback (next matching photo, else previous) when leaving the active **Filter**, and respects `auto_advance_on_mark` outside grid view.
- [ ] Geometry edits (90-degree rotation, straighten clamping, aspect preset selection, aspect flip) take caller-supplied upright `active_dims` (default `(3, 2)`) and never reach into the decode cache.
- [ ] RAW-only and execute-in-flight guards reject marks/edits and `AutoLevels` inside **UI Session** without emitting `ComputeAutoLevels`, exiting `Crop` **Mode** cleanly without disturbing `Command` buffers or pending chords.
- [ ] Status bar, sidebar, grid, crop toolbar, histogram, help modal, toast dismissal, config-error dismissal, and layout metric updates flow into **UI Session** through one `apply_widget(WidgetEvent, now)` method rather than scattered field mutations.
- [ ] The superseded desktop shell actions module is removed with zero behavior loss, and pure in-process tests cover marking, filter ejection, auto-advance, edit clamping, RAW-only/in-flight guards, `AutoLevels` gating, and widget events.
- [ ] `just verify` passes cleanly.
