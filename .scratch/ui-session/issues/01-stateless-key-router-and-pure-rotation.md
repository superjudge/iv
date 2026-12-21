# 01: Stateless-mode `KeyRouter` and pure rotation helper

**What to build:** Make the Vi key router stateless with respect to **Mode** and aspect preset, extract the pure 90-degree rotation step away from `egui` overlays, and make the desktop shell the sole owner of **Mode** with zero shadow-aspect syncing or speculative `Crop` rollbacks.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] The Vi key router no longer stores an internal `mode` field or a shadow `current_aspect` field, and `set_aspect` / `enter_crop` / `exit_to_normal` state mirrors are removed.
- [ ] Key translation and `Ctrl`-key lookup accept the caller-supplied **Mode** directly, passing `Action::EnterCrop` and `Action::CycleAspect` through without unilaterally switching **Mode** or mutating aspect state.
- [ ] All manual aspect-sync calls and speculative `EnterCrop` rollback logic are removed from the desktop shell, while existing **Mode** transitions (blocking `c` in a focused sidebar, allowing `:crop` to clear sidebar focus, exiting `Crop` **Mode** without clobbering `Command` buffers or pending chords) behave identically.
- [ ] The pure 90-degree rotation step helper lives outside the `egui` overlay rendering module so headless UI transitions have no dependency on `egui` overlays.
- [ ] Existing key router tests, UI tests, end-to-end tests, and `just verify` pass cleanly.
