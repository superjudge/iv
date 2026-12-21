# 05: Migrate pure UI state tests onto `UiSession` and drop private-field pokes

**What to build:** Migrate pure modal, focus, filter, timer, and execute-adoption tests in the UI test suite that previously mutated private desktop shell fields or spawned decode/EXIF threads onto direct in-process **UI Session** seam tests (replace, don't layer), keeping real disk, worker-thread, and `show_ui` frame tests at the desktop shell and end-to-end integration seams.

**Blocked by:** 04: Move manifest flush, deterministic timers, reload, and background adoption into `UiSession`

**Status:** ready-for-agent

- [ ] No UI test mutates private fields on the desktop shell or key router to force modal, sidebar, help, or execute states.
- [ ] Pure modal, focus, filter, edit-guard, timer, reload, and execute-error adoption behaviors are tested solely through `UiSession` (zero temp directories, threads, or sleeps) without redundant duplicate tests layered on top.
- [ ] Real filesystem, worker-thread, `egui` frame rendering, and full end-to-end culling-to-execute-to-flush workflows remain covered through the desktop shell's public interface.
- [ ] `just verify` passes cleanly with zero warnings or regressions.
