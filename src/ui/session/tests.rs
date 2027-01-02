use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::super::jobs::{IngestItemQueueState, ShootCacheSummary};
use super::super::keymap::{Action, Filter, KeyEvent, Mode, VariantAction};
use super::super::sidebar_tree::SidebarTarget;
use super::*;
use crate::config::Config;
use crate::decode::ExifHeader;
use crate::ingest::IngestScan;
use crate::ingest::detect::DetectedIngestSource;
use crate::ingest::execute::IngestSummary;
use crate::ingest::history::IngestDisposition;
use crate::ingest::plan::{IngestPlan, IngestTargetMode, IngestTargetRoot};
use crate::model::{EditParams, ExifSummary, FolderSlot, Mark};
use crate::shoot::execute::ExecuteSummary;
use crate::shoot::library::{DriveStatus, LibraryDriveState};
use crate::shoot::offline_cache::{
    CachePruneMode, DriveCacheProgress, DriveCacheSummary, PruneSummary,
};
use crate::shoot::{PhotoItem, Shoot, ShootCounts};

fn key(k: &str) -> KeyEvent {
    KeyEvent {
        key: k.to_string(),
        ctrl: false,
        shift: false,
        alt: false,
    }
}

fn ctrl(k: &str) -> KeyEvent {
    KeyEvent {
        key: k.to_string(),
        ctrl: true,
        shift: false,
        alt: false,
    }
}

fn make_photo(stem: &str, has_jpeg: bool, mark: Mark, edit: EditParams) -> PhotoItem {
    PhotoItem {
        key: stem.to_lowercase(),
        stem: stem.to_string(),
        variant_id: None,
        jpeg_path: has_jpeg.then(|| PathBuf::from(format!("/shoot/{stem}.JPG"))),
        raw_path: Some(PathBuf::from(format!("/shoot/{stem}.RAF"))),
        physical_folder: FolderSlot::Root,
        mark,
        last_executed_folder: None,
        mark_dirty: false,
        capture_time: None,
        exif: ExifSummary::default(),
        edit,
        exports: BTreeMap::new(),
    }
}

fn make_shoot(photos: Vec<PhotoItem>) -> Shoot {
    Shoot {
        root: PathBuf::from("/shoot"),
        photos,
        manifest_dirty: false,
        had_manifest_on_disk: false,
        stale_exports_to_clean: Vec::new(),
        next_variant_ids: BTreeMap::new(),
    }
}

fn t0() -> SessionCtx {
    SessionCtx::at(Instant::now())
}

#[test]
fn mode_transitions_and_exit_crop_preserve_command_buffer_and_pending_chords() {
    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let shoot = make_shoot(vec![
        make_photo("IMG_1", true, Mark::Unmarked, EditParams::default()),
        make_photo("IMG_2", false, Mark::Unmarked, EditParams::default()),
    ]);
    let mut session = UiSession::with_shoot(Config::default(), shoot);

    // Normal -> Crop on JPEG photo
    let fx = session.handle_key_event(key("c"), ctx);
    assert_eq!(session.mode(), Mode::Crop);
    assert_eq!(fx.viewport, Some(ViewportEffect::Reset));

    // Escape exits Crop -> Normal
    session.handle_key_event(key("Escape"), ctx);
    assert_eq!(session.mode(), Mode::Normal);

    // Normal -> Command -> :bogus -> Normal with status message
    session.handle_key_event(key(":"), ctx);
    assert_eq!(session.mode(), Mode::Command);
    for ch in ["b", "o", "g", "u", "s"] {
        session.handle_key_event(key(ch), ctx);
    }
    session.handle_key_event(key("Enter"), ctx);
    assert_eq!(session.mode(), Mode::Normal);
    assert_eq!(session.status_message(), Some("Unknown command: bogus"));

    // RAW-only photo rejects EnterCrop from Command mode and settles in Normal
    session.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(session.active_photo().unwrap().stem, "IMG_2");
    session.handle_key_event(key(":"), ctx);
    assert_eq!(session.mode(), Mode::Command);
    session.apply_action(Action::EnterCrop, ctx);
    assert_eq!(session.mode(), Mode::Normal);
    assert!(
        session
            .status_message()
            .is_some_and(|m| m.contains("RAW-only"))
    );

    // CloseCropToolbar preserves Command buffer
    session.handle_key_event(key(":"), ctx);
    session.handle_key_event(key("o"), ctx);
    assert_eq!(session.mode(), Mode::Command);
    assert_eq!(session.command_buffer(), "o");
    session.apply_widget(WidgetEvent::CloseCropToolbar, now);
    assert_eq!(session.mode(), Mode::Command);
    assert_eq!(session.command_buffer(), "o");

    // CloseCropToolbar preserves Normal pending leader chord
    session.handle_key_event(key("Escape"), ctx);
    assert_eq!(session.mode(), Mode::Normal);
    session.handle_key_event(key(" "), ctx);
    assert_eq!(session.pending_sequence(), "<leader>");
    session.apply_widget(WidgetEvent::CloseCropToolbar, now);
    assert_eq!(session.pending_sequence(), "<leader>");

    // Empty shoot rejects EnterCrop cleanly
    let mut empty_session = UiSession::new(Config::default(), None, Vec::new(), false);
    empty_session.apply_action(Action::EnterCrop, ctx);
    assert_eq!(empty_session.mode(), Mode::Normal);
    assert_eq!(
        empty_session.status_message(),
        Some("No photo selected to crop")
    );
}

#[test]
fn sidebar_focus_blocks_c_key_while_command_crop_clears_sidebar_focus() {
    let ctx = t0();
    let shoot = make_shoot(vec![make_photo(
        "IMG_1",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut session = UiSession::with_shoot(Config::default(), shoot);
    session.apply_action(Action::ShowSidebar, ctx);
    assert!(session.sidebar_open());
    assert!(session.sidebar_focused());

    // Pressing 'c' while sidebar is focused is blocked and keeps sidebar focus.
    session.handle_key_event(key("c"), ctx);
    assert_eq!(session.mode(), Mode::Normal);
    assert!(session.sidebar_focused());

    // Edit actions are also suppressed while sidebar owns focus.
    let edit_fx = session.apply_action(Action::RotateCw, ctx);
    assert!(edit_fx.is_empty());

    // ':crop' from Command mode clears sidebar focus and enters Crop.
    for ch in [":", "c", "r", "o", "p", "Enter"] {
        session.handle_key_event(key(ch), ctx);
    }
    assert_eq!(session.mode(), Mode::Crop);
    assert!(!session.sidebar_focused());
}

#[test]
fn filter_switching_cycling_clamping_and_crop_auto_exit() {
    let ctx = t0();
    let shoot = make_shoot(vec![
        make_photo("A_JPEG", true, Mark::Keep, EditParams::default()),
        make_photo("B_RAW", false, Mark::Unmarked, EditParams::default()),
        make_photo("C_JPEG", true, Mark::Reject, EditParams::default()),
    ]);
    let mut session = UiSession::with_shoot(Config::default(), shoot);

    // Enter Crop on A_JPEG, then switch to Unhandled (only B_RAW matches) -> exits Crop.
    session.handle_key_event(key("c"), ctx);
    assert_eq!(session.mode(), Mode::Crop);
    let fx = session.apply_action(Action::SetFilter(Filter::Unhandled), ctx);
    assert_eq!(session.filter(), Filter::Unhandled);
    assert_eq!(session.active_photo().unwrap().stem, "B_RAW");
    assert_eq!(session.mode(), Mode::Normal);
    assert_eq!(fx.viewport, Some(ViewportEffect::Reset));
    assert!(fx.cache.active_exif);
    assert!(fx.cache.decode_window);

    // Cycle through all remaining filters in canonical order.
    session.apply_action(Action::CycleFilter, ctx);
    assert_eq!(session.filter(), Filter::Kept);
    assert_eq!(session.active_photo().unwrap().stem, "A_JPEG");

    session.apply_action(Action::CycleFilter, ctx);
    assert_eq!(session.filter(), Filter::Rejected);
    assert_eq!(session.active_photo().unwrap().stem, "C_JPEG");

    // Trash has no matching photos -> active_idx becomes None and Crop exits if active.
    session.handle_key_event(key("c"), ctx);
    assert_eq!(session.mode(), Mode::Crop);
    session.apply_action(Action::CycleFilter, ctx);
    assert_eq!(session.filter(), Filter::Trash);
    assert!(session.active_photo().is_none());
    assert_eq!(session.mode(), Mode::Normal);

    // Wrapping back to All selects the first photo again.
    session.apply_action(Action::CycleFilter, ctx);
    assert_eq!(session.filter(), Filter::All);
    assert_eq!(session.active_photo().unwrap().stem, "A_JPEG");
}

#[test]
fn escape_cascades_in_strict_priority_order() {
    let now = Instant::now();
    let zoomed_ctx = SessionCtx {
        now,
        active_dims: (3, 2),
        zoom_toggle: true,
        is_zoomed: true,
    };
    let unzoomed_ctx = SessionCtx::at(now);
    let shoot = make_shoot(vec![make_photo(
        "IMG_1",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut session = UiSession::with_shoot(Config::default(), shoot);

    // Layer everything: Crop + Sidebar open/focused + Zoom + Command + Help.
    session.handle_key_event(key("c"), unzoomed_ctx);
    session.apply_action(Action::ShowSidebar, unzoomed_ctx);
    session.handle_key_event(key(":"), zoomed_ctx);
    session.apply_widget(WidgetEvent::ToggleHelp, now);

    // 1. Help closes first.
    session.apply_action(Action::ExitToNormal, zoomed_ctx);
    assert!(!session.help_open());
    assert_eq!(session.mode(), Mode::Command);

    // 2. Command exits to Normal without dropping sidebar focus.
    session.apply_action(Action::ExitToNormal, zoomed_ctx);
    assert_eq!(session.mode(), Mode::Normal);
    assert!(session.sidebar_focused());

    // 3. Sidebar unfocuses next.
    session.apply_action(Action::ExitToNormal, zoomed_ctx);
    assert!(!session.sidebar_focused());

    // 4. Zoom resets next.
    let fx_zoom = session.apply_action(Action::ExitToNormal, zoomed_ctx);
    assert_eq!(fx_zoom.viewport, Some(ViewportEffect::Reset));

    // 5. Crop exits to Normal when unzoomed.
    session.handle_key_event(key("c"), unzoomed_ctx);
    assert_eq!(session.mode(), Mode::Crop);
    session.apply_action(Action::ExitToNormal, unzoomed_ctx);
    assert_eq!(session.mode(), Mode::Normal);
}

#[test]
fn zoomed_viewport_routes_directional_keys_to_pan_and_ignores_paging() {
    let now = Instant::now();
    let zoomed_ctx = SessionCtx {
        now,
        active_dims: (3, 2),
        zoom_toggle: true,
        is_zoomed: true,
    };
    let shoot = make_shoot(vec![
        make_photo("A", true, Mark::Unmarked, EditParams::default()),
        make_photo("B", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut session = UiSession::with_shoot(Config::default(), shoot);

    // ToggleZoom emits ViewportEffect::ToggleZoom.
    let toggle_fx = session.apply_action(Action::ToggleZoom, SessionCtx::at(now));
    assert_eq!(toggle_fx.viewport, Some(ViewportEffect::ToggleZoom));

    // h/j/k/l and counts emit PanBy without switching photos.
    let right = session.handle_key_event(key("l"), zoomed_ctx);
    assert_eq!(right.viewport, Some(ViewportEffect::PanBy([-0.08, 0.0])));
    assert_eq!(session.active_photo().unwrap().stem, "A");

    let left = session.handle_key_event(key("h"), zoomed_ctx);
    assert_eq!(left.viewport, Some(ViewportEffect::PanBy([0.08, 0.0])));

    let down = session.handle_key_event(key("j"), zoomed_ctx);
    assert_eq!(down.viewport, Some(ViewportEffect::PanBy([0.0, -0.08])));

    let up = session.handle_key_event(key("k"), zoomed_ctx);
    assert_eq!(up.viewport, Some(ViewportEffect::PanBy([0.0, 0.08])));

    // Count prefix scales pan step.
    assert!(session.handle_key_event(key("3"), zoomed_ctx).is_empty());
    let scaled = session.handle_key_event(key("Left"), zoomed_ctx);
    assert_eq!(scaled.viewport, Some(ViewportEffect::PanBy([0.24, 0.0])));
    assert_eq!(session.active_photo().unwrap().stem, "A");

    // PageDown / PageUp are no-ops while zoomed.
    assert!(session.handle_key_event(ctrl("d"), zoomed_ctx).is_empty());
    assert!(session.handle_key_event(ctrl("u"), zoomed_ctx).is_empty());
}

#[test]
fn backslash_peek_eligibility_and_state() {
    let ctx = t0();
    let edited = EditParams {
        exposure_ev: 0.5,
        ..Default::default()
    };
    let shoot = make_shoot(vec![
        make_photo("EDITED", true, Mark::Unmarked, edited),
        make_photo("PLAIN", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut session = UiSession::with_shoot(Config::default(), shoot);

    assert!(session.can_peek_backslash(false));
    assert!(session.is_peeking_original(false, true));
    assert!(!session.is_peeking_original(false, false));

    // Text edit focus disables peek.
    assert!(!session.can_peek_backslash(true));
    assert!(!session.is_peeking_original(true, true));

    // Grid view disables is_peeking_original even when can_peek_backslash is true.
    session.apply_action(Action::ToggleGrid, ctx);
    assert!(session.can_peek_backslash(false));
    assert!(!session.is_peeking_original(false, true));
    session.apply_action(Action::ToggleGrid, ctx);

    // Help modal disables peek.
    session.apply_widget(WidgetEvent::ToggleHelp, ctx.now);
    assert!(!session.can_peek_backslash(false));
    session.apply_widget(WidgetEvent::CloseHelp, ctx.now);

    // Command mode disables peek.
    session.handle_key_event(key(":"), ctx);
    assert!(!session.can_peek_backslash(false));
    session.handle_key_event(key("Escape"), ctx);

    // Identity edit reports false for is_peeking_original.
    session.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(session.active_photo().unwrap().stem, "PLAIN");
    assert!(!session.is_peeking_original(false, true));

    // Backslash as leader or localleader disables peek.
    let mut leader_cfg = Config::default();
    leader_cfg.ux.leader = "\\".to_string();
    let leader_session = UiSession::new(leader_cfg, None, Vec::new(), false);
    assert!(!leader_session.can_peek_backslash(false));

    let mut local_cfg = Config::default();
    local_cfg.ux.localleader = "\\".to_string();
    let local_session = UiSession::new(local_cfg, None, Vec::new(), false);
    assert!(!local_session.can_peek_backslash(false));
}

#[test]
fn input_consumption_retain_key_matches_modal_and_sidebar_precedence() {
    let ctx = t0();
    let shoot = make_shoot(vec![make_photo(
        "IMG_1",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut session = UiSession::with_shoot(Config::default(), shoot);

    let tab = KeyRetentionQuery {
        is_tab: true,
        ascii_char: None,
        ctrl: false,
        alt: false,
        shift: false,
        command: false,
    };
    let ctrl_d = KeyRetentionQuery {
        is_tab: false,
        ascii_char: Some('d'),
        ctrl: true,
        alt: false,
        shift: false,
        command: false,
    };
    let ctrl_x = KeyRetentionQuery {
        is_tab: false,
        ascii_char: Some('x'),
        ctrl: true,
        alt: false,
        shift: false,
        command: false,
    };

    // Inactive when not in Command and no keys pressed.
    let idle = session.input_consumption(false, false);
    assert!(!idle.should_filter());
    assert!(idle.retain_key(tab));
    assert!(idle.retain_key(ctrl_d));

    // Normal mode with sidebar closed retains Tab, consumes bound Ctrl+d, retains unbound Ctrl+x.
    let closed = session.input_consumption(false, true);
    assert!(closed.should_filter());
    assert!(closed.retain_key(tab));
    assert!(!closed.retain_key(ctrl_d));
    assert!(closed.retain_key(ctrl_x));

    // Normal mode with sidebar open consumes Tab.
    session.apply_action(Action::ShowSidebar, ctx);
    let open = session.input_consumption(false, true);
    assert!(!open.retain_key(tab));
    assert!(!open.retain_key(ctrl_d));

    // Help open retains Tab and bound Ctrl+d.
    session.apply_widget(WidgetEvent::ToggleHelp, ctx.now);
    let help = session.input_consumption(false, true);
    assert!(help.retain_key(tab));
    assert!(help.retain_key(ctrl_d));
    session.apply_widget(WidgetEvent::CloseHelp, ctx.now);

    // Command mode consumes Tab and Ctrl keys when entered/active.
    session.handle_key_event(key(":"), ctx);
    let cmd = session.input_consumption(true, true);
    assert!(!cmd.retain_key(tab));
    assert!(!cmd.retain_key(ctrl_d));
    assert!(!cmd.retain_key(ctrl_x));
}

#[test]
fn session_effects_merge_coalesces_viewport_cache_commands_and_repaint_deadline() {
    let mut a = SessionEffects {
        viewport: Some(ViewportEffect::PanBy([0.1, -0.2])),
        cache: CacheSync {
            active_exif: true,
            ..Default::default()
        },
        commands: vec![SessionCommand::FlushManifest],
        repaint: false,
        repaint_after: Some(Duration::from_millis(250)),
    };
    let b = SessionEffects {
        viewport: Some(ViewportEffect::PanBy([0.05, 0.3])),
        cache: CacheSync {
            decode_window: true,
            pending_count: true,
            ..Default::default()
        },
        commands: vec![SessionCommand::StartExecute],
        repaint: true,
        repaint_after: Some(Duration::from_millis(50)),
    };
    a.merge(b);
    match a.viewport {
        Some(ViewportEffect::PanBy([x, y])) => {
            assert!((x - 0.15).abs() < 1e-6, "got x={x}");
            assert!((y - 0.1).abs() < 1e-6, "got y={y}");
        }
        other => panic!("expected PanBy, got {other:?}"),
    }
    assert!(a.cache.active_exif && a.cache.decode_window && a.cache.pending_count);
    assert!(!a.cache.clear_all_caches);
    assert_eq!(
        a.commands,
        vec![SessionCommand::FlushManifest, SessionCommand::StartExecute]
    );
    assert!(a.repaint);
    assert_eq!(a.repaint_after, Some(Duration::from_millis(50)));

    // Reset supersedes PanBy in either order.
    let mut pan_then_reset = SessionEffects {
        viewport: Some(ViewportEffect::PanBy([0.2, 0.2])),
        ..Default::default()
    };
    pan_then_reset.merge(SessionEffects {
        viewport: Some(ViewportEffect::Reset),
        ..Default::default()
    });
    assert_eq!(pan_then_reset.viewport, Some(ViewportEffect::Reset));

    let mut reset_then_pan = SessionEffects {
        viewport: Some(ViewportEffect::Reset),
        ..Default::default()
    };
    reset_then_pan.merge(SessionEffects {
        viewport: Some(ViewportEffect::PanBy([0.2, 0.2])),
        ..Default::default()
    });
    assert_eq!(reset_then_pan.viewport, Some(ViewportEffect::Reset));
}

#[test]
fn marking_handles_filter_ejection_fallback_auto_advance_and_counts() {
    use crate::shoot::ShootCounts;
    use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let shoot = make_shoot(vec![
        make_photo("P0", true, Mark::Unmarked, EditParams::default()),
        make_photo("P1", true, Mark::Unmarked, EditParams::default()),
        make_photo("P2", true, Mark::Unmarked, EditParams::default()),
    ]);
    let drive = LibraryDriveState {
        name: "Lib".to_string(),
        root_path: PathBuf::from("/"),
        status: DriveStatus::Online,
        shoots: vec![ShootSummary {
            abs_path: PathBuf::from("/shoot"),
            rel_path: "shoot".to_string(),
            counts: ShootCounts::default(),
        }],
    };

    // 1. In Unhandled filter, marking P1 Keep ejects it and selects next matching (P2).
    let mut s = UiSession::new(Config::default(), None, vec![drive], false);
    s.adopt_opened_shoot(shoot, Some(1), false);
    s.apply_action(Action::SetFilter(Filter::Unhandled), ctx);
    let fx = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "P2");
    assert_eq!(fx.viewport, Some(ViewportEffect::Reset));
    assert!(fx.cache.active_exif && fx.cache.decode_window);
    assert_eq!(s.last_edit_at(), Some(now));
    assert!(s.shoot().unwrap().manifest_dirty);
    assert!(s.shoot().unwrap().photos[1].mark_dirty);
    assert_eq!(s.drives()[0].shoots[0].counts.kept, 1);
    assert_eq!(s.drives()[0].shoots[0].counts.unhandled, 2);
    assert_eq!(
        s.execute_pending_count(),
        s.shoot().unwrap().pending_change_count(&s.config().presets)
    );

    // 2. Marking last matching photo (P2) ejects it and falls back to previous (P0).
    s.apply_action(Action::SetMark(Mark::Reject), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "P0");

    // 3. Marking the final remaining matching photo leaves active_photo as None.
    s.apply_action(Action::SetMark(Mark::Trash), ctx);
    assert!(s.active_photo().is_none());

    // 4. auto_advance_on_mark advances in single view, not in grid view.
    let mut adv_cfg = Config::default();
    adv_cfg.ux.auto_advance_on_mark = true;
    let adv_shoot = make_shoot(vec![
        make_photo("A", true, Mark::Unmarked, EditParams::default()),
        make_photo("B", true, Mark::Unmarked, EditParams::default()),
        make_photo("C", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut adv = UiSession::with_shoot(adv_cfg, adv_shoot);
    adv.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(adv.active_photo().unwrap().stem, "B");
    adv.apply_action(Action::ToggleGrid, ctx);
    adv.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(adv.active_photo().unwrap().stem, "B");

    // 5. auto_advance_on_mark = false stays on same photo in single view.
    let mut no_adv_cfg = Config::default();
    no_adv_cfg.ux.auto_advance_on_mark = false;
    let no_adv_shoot = make_shoot(vec![
        make_photo("A", true, Mark::Unmarked, EditParams::default()),
        make_photo("B", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut no_adv = UiSession::with_shoot(no_adv_cfg, no_adv_shoot);
    no_adv.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(no_adv.active_photo().unwrap().stem, "A");
}

#[test]
fn geometry_and_tone_edits_use_supplied_active_dims_and_clamp_bounds() {
    use crate::model::{AspectPreset, NormalizedTransform};

    let now = Instant::now();
    let dims = (3000, 2000);
    let ctx = SessionCtx {
        now,
        active_dims: dims,
        zoom_toggle: false,
        is_zoomed: false,
    };
    let shoot = make_shoot(vec![make_photo(
        "LANDSCAPE",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);

    s.apply_action(Action::SetAspect(AspectPreset::Ratio16x9), ctx);
    s.apply_action(Action::AdjustStraighten(8.0), ctx);
    s.apply_action(Action::RotateCw, ctx);
    let edit = s.active_photo().unwrap().edit;
    assert_eq!(edit.rotate_90, 1);
    let tf = NormalizedTransform::from_edit(dims.0, dims.1, &edit);
    for (u, v) in [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
        let [su, sv] = tf.output_uv_to_source_uv(u, v);
        assert!((-1e-4..=1.0 + 1e-4).contains(&su));
        assert!((-1e-4..=1.0 + 1e-4).contains(&sv));
    }

    s.apply_action(Action::CycleAspect, ctx);
    assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
    s.apply_action(Action::SetAspect(AspectPreset::Ratio4x5), ctx);
    s.apply_action(Action::FlipAspect, ctx);
    assert!(s.active_photo().unwrap().edit.aspect_portrait);
    s.apply_action(Action::RotateCcw, ctx);
    assert_eq!(s.active_photo().unwrap().edit.rotate_90, 0);

    // Tone clamping and resets.
    s.apply_action(Action::AdjustExposure(10.0), ctx);
    assert!((s.active_photo().unwrap().edit.exposure_ev - 6.0).abs() < 1e-4);
    s.apply_action(Action::AdjustExposure(-20.0), ctx);
    assert!((s.active_photo().unwrap().edit.exposure_ev + 6.0).abs() < 1e-4);
    s.apply_action(Action::SetBlackPoint(12), ctx);
    s.apply_action(Action::AdjustBlackPoint(4), ctx);
    assert_eq!(s.active_photo().unwrap().edit.black_level_u8(), 16);
    s.apply_action(Action::SetWhitePoint(240), ctx);
    s.apply_action(Action::AdjustWhitePoint(-4), ctx);
    assert_eq!(s.active_photo().unwrap().edit.white_level_u8(), 236);
    s.apply_action(Action::ResetLevels, ctx);
    assert_eq!(s.active_photo().unwrap().edit.black_level_u8(), 0);
    assert_eq!(s.active_photo().unwrap().edit.white_level_u8(), 255);
    s.apply_action(Action::ResetCrop, ctx);
    assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
    assert!(s.active_photo().unwrap().edit.is_full_crop());
    s.apply_action(Action::ResetEdits, ctx);
    assert!(s.active_photo().unwrap().edit.is_identity());
}

#[test]
fn raw_only_and_in_flight_guards_reject_edits_auto_levels_and_quit() {
    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let shoot = make_shoot(vec![
        make_photo("JPEG", true, Mark::Unmarked, EditParams::default()),
        make_photo("RAW_ONLY", false, Mark::Unmarked, EditParams::default()),
    ]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);

    // Execute-in-flight rejects mark, edit, SetEdit, AutoLevels, and Quit.
    s.mark_execute_started();
    s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Unmarked);
    s.apply_action(Action::AdjustExposure(0.5), ctx);
    s.apply_widget(
        WidgetEvent::SetEdit(EditParams {
            exposure_ev: 0.5,
            ..Default::default()
        }),
        now,
    );
    let auto_fx = s.apply_action(Action::AutoLevels, ctx);
    assert!(auto_fx.commands.is_empty());
    let quit_fx = s.apply_action(Action::Quit, ctx);
    assert!(quit_fx.commands.is_empty());
    assert!(s.status_message().is_some_and(|m| m.contains("Execute")));
    assert!(s.active_photo().unwrap().edit.is_identity());

    // Normal Quit emits FlushManifest before CloseWindow.
    s.adopt_execute_completion(ExecuteCompletion::Disconnected, now);
    let ok_quit = s.apply_action(Action::Quit, ctx);
    assert_eq!(
        ok_quit.commands,
        vec![SessionCommand::FlushManifest, SessionCommand::CloseWindow]
    );

    // RAW-only photo rejects edits, 'c', '<localleader>c', and AutoLevels without emitting ComputeAutoLevels.
    s.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "RAW_ONLY");
    s.handle_key_event(key("c"), ctx);
    assert_eq!(s.mode(), Mode::Normal);
    assert!(s.status_message().is_some_and(|m| m.contains("RAW-only")));
    s.handle_key_event(key(","), ctx);
    s.handle_key_event(key("c"), ctx);
    assert_eq!(s.mode(), Mode::Normal);
    s.apply_action(Action::RotateCw, ctx);
    assert!(s.active_photo().unwrap().edit.is_identity());
    let raw_auto = s.apply_action(Action::AutoLevels, ctx);
    assert!(raw_auto.commands.is_empty());
    assert!(s.status_message().is_some_and(|m| m.contains("RAW-only")));
    s.apply_auto_levels(Some((10, 240)), now);
    assert!(s.active_photo().unwrap().edit.is_identity());

    // Entering Crop on JPEG then marking Keep + filtering Unhandled onto RAW-only auto-exits Crop.
    s.handle_key_event(key("h"), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "JPEG");
    s.handle_key_event(key("c"), ctx);
    assert_eq!(s.mode(), Mode::Crop);
    s.apply_action(Action::SetMark(Mark::Keep), ctx);
    s.apply_action(Action::SetFilter(Filter::Unhandled), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "RAW_ONLY");
    assert_eq!(s.mode(), Mode::Normal);

    // RAW-only edit guard preserves Command buffer and Normal pending chords.
    s.handle_key_event(key(":"), ctx);
    s.handle_key_event(key("q"), ctx);
    s.apply_action(Action::AutoLevels, ctx);
    assert_eq!(s.mode(), Mode::Command);
    assert_eq!(s.command_buffer(), "q");
    s.handle_key_event(key("Escape"), ctx);
    s.handle_key_event(key(" "), ctx);
    s.apply_action(Action::RotateCw, ctx);
    assert_eq!(s.pending_sequence(), "<leader>");
}

#[test]
fn auto_levels_preflight_and_result_application() {
    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let shoot = make_shoot(vec![make_photo(
        "IMG",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);

    // Preflight emits ComputeAutoLevels.
    let fx = s.apply_action(Action::AutoLevels, ctx);
    assert_eq!(fx.commands, vec![SessionCommand::ComputeAutoLevels]);

    // None result informs user to wait for decode without modifying edit.
    s.apply_auto_levels(None, now);
    assert!(
        s.status_message()
            .is_some_and(|m| m.contains("Wait for photo to decode"))
    );
    assert!(s.active_photo().unwrap().edit.is_identity());

    // Some((b, w)) updates black and white points and marks last_edit_at.
    s.apply_auto_levels(Some((20, 230)), now);
    assert_eq!(s.active_photo().unwrap().edit.black_level_u8(), 20);
    assert_eq!(s.active_photo().unwrap().edit.white_level_u8(), 230);
    assert_eq!(s.last_edit_at(), Some(now));
}

#[test]
fn apply_widget_routes_panels_overlays_and_layout_metrics() {
    let now = Instant::now();
    let shoot = make_shoot(vec![
        make_photo("IMG_0", true, Mark::Unmarked, EditParams::default()),
        make_photo("IMG_1", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut s = UiSession::new(
        Config::default(),
        Some("bad config".into()),
        Vec::new(),
        true,
    );
    s.adopt_opened_shoot(shoot, Some(0), false);
    s.apply_action(Action::ShowSidebar, SessionCtx::at(now));

    assert_eq!(s.config_error(), Some("bad config"));
    s.apply_widget(WidgetEvent::DismissConfigError, now);
    assert!(s.config_error().is_none());

    s.adopt_execute_completion(ExecuteCompletion::Disconnected, now);
    assert!(s.has_execute_toast());
    s.apply_widget(WidgetEvent::DismissExecuteToast, now);
    assert!(!s.has_execute_toast());

    s.apply_widget(WidgetEvent::SetSidebarVisibleRows(12), now);
    s.apply_widget(WidgetEvent::SetGridCols(5), now);

    let open_fx = s.apply_widget(WidgetEvent::SidebarOpenShoot(PathBuf::from("/other")), now);
    assert_eq!(
        open_fx.commands,
        vec![
            SessionCommand::FlushManifest,
            SessionCommand::OpenTarget {
                path: PathBuf::from("/other"),
                hide_sidebar: false,
            },
        ]
    );
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/other")));

    let refresh_fx = s.apply_widget(WidgetEvent::SidebarRefreshLibrary, now);
    assert_eq!(
        refresh_fx.commands,
        vec![
            SessionCommand::ScanIngestSources,
            SessionCommand::ReloadCurrent,
        ]
    );

    s.apply_widget(WidgetEvent::EnterCropFromStatusBar, now);
    assert_eq!(s.mode(), Mode::Crop);
    assert!(!s.sidebar_focused());
    s.apply_widget(WidgetEvent::SetStraightenDragging(true), now);
    assert!(s.straighten_dragging());
    s.apply_widget(WidgetEvent::CloseCropToolbar, now);
    assert_eq!(s.mode(), Mode::Normal);
    assert!(!s.straighten_dragging());

    s.apply_widget(WidgetEvent::ToggleHistogram, now);
    assert!(s.histogram_open());
    s.apply_widget(WidgetEvent::ToggleHistogramMode, now);
    assert_eq!(s.histogram_mode(), HistogramMode::LumaOnly);
    let auto_fx = s.apply_widget(WidgetEvent::RequestAutoLevels, now);
    assert_eq!(auto_fx.commands, vec![SessionCommand::ComputeAutoLevels]);
    s.apply_widget(WidgetEvent::CloseHistogram, now);
    assert!(!s.histogram_open());

    s.apply_widget(WidgetEvent::ToggleGrid, now);
    assert!(s.grid_view());
    let click_fx = s.apply_widget(WidgetEvent::GridClickPhoto(1), now);
    assert_eq!(s.active_photo().unwrap().stem, "IMG_1");
    assert!(click_fx.cache.active_exif && click_fx.cache.decode_window);
    let single_fx = s.apply_widget(WidgetEvent::GridOpenSingle, now);
    assert!(!s.grid_view());
    assert_eq!(single_fx.viewport, Some(ViewportEffect::Reset));

    s.apply_widget(WidgetEvent::SidebarCollapse, now);
    assert!(!s.sidebar_open());
    assert!(!s.sidebar_focused());

    let edited = EditParams {
        exposure_ev: 0.75,
        ..Default::default()
    };
    s.apply_widget(WidgetEvent::SetEdit(edited), now);
    assert_eq!(s.active_photo().unwrap().edit.exposure_ev, 0.75);
}

#[test]
fn tick_handles_debounce_status_and_toast_ttls_deterministically() {
    let t0 = Instant::now();
    let shoot = make_shoot(vec![make_photo(
        "IMG",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);

    // Idle tick produces no effects.
    assert!(s.tick(t0).is_empty());

    // Arm all three timers at t0: autosave (300ms), clean execute toast (3s), status (5s).
    s.apply_action(Action::SetMark(Mark::Keep), SessionCtx::at(t0));
    s.apply_action(Action::StatusMessage("hello".into()), SessionCtx::at(t0));
    s.adopt_execute_completion(
        ExecuteCompletion::Succeeded {
            shoot: s.shoot().unwrap().clone(),
            summary: ExecuteSummary::default(),
        },
        t0,
    );

    // Before 300ms: no flush, shortest deadline is autosave debounce.
    let fx_early = s.tick(t0 + Duration::from_millis(100));
    assert!(fx_early.commands.is_empty());
    assert!(!fx_early.repaint);
    assert_eq!(fx_early.repaint_after, Some(Duration::from_millis(205)));
    assert_eq!(s.status_message(), Some("hello"));
    assert!(s.execute_last_summary().is_some());

    // At 300ms: FlushManifest fires; toast & status still alive.
    let fx_flush = s.tick(t0 + AUTO_SAVE_DEBOUNCE);
    assert_eq!(fx_flush.commands, vec![SessionCommand::FlushManifest]);
    assert!(s.last_edit_at().is_none());
    assert!(s.execute_last_summary().is_some());
    assert_eq!(s.status_message(), Some("hello"));

    // At 3s: clean execute toast expires; status still alive.
    let fx_toast = s.tick(t0 + EXECUTE_TOAST_TTL);
    assert!(fx_toast.repaint);
    assert!(s.execute_last_summary().is_none());
    assert_eq!(s.status_message(), Some("hello"));

    // At 5s: status message expires.
    let fx_status = s.tick(t0 + STATUS_MSG_TTL);
    assert!(fx_status.repaint);
    assert!(s.status_message().is_none());

    // Toast containing conflicts/errors stays sticky indefinitely.
    s.adopt_execute_completion(
        ExecuteCompletion::Succeeded {
            shoot: s.shoot().unwrap().clone(),
            summary: ExecuteSummary {
                errors: vec!["disk full".into()],
                ..Default::default()
            },
        },
        t0,
    );
    let fx_sticky = s.tick(t0 + Duration::from_secs(60));
    assert!(fx_sticky.is_empty());
    assert!(s.execute_last_summary().is_some());
}

#[test]
fn take_dirty_manifest_and_record_manifest_save_result_sync_state() {
    use crate::shoot::ShootCounts;
    use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

    let now = Instant::now();
    let drive = LibraryDriveState {
        name: "Lib".to_string(),
        root_path: PathBuf::from("/"),
        status: DriveStatus::Online,
        shoots: vec![ShootSummary {
            abs_path: PathBuf::from("/shoot"),
            rel_path: "shoot".to_string(),
            counts: ShootCounts::default(),
        }],
    };
    let shoot = make_shoot(vec![make_photo(
        "A",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut s = UiSession::new(Config::default(), None, vec![drive], false);
    s.adopt_opened_shoot(shoot, Some(0), true);

    // Clean shoot yields None.
    assert!(s.take_dirty_manifest().is_none());

    // Marking dirties manifest and arms debounce.
    s.apply_action(Action::SetMark(Mark::Keep), SessionCtx::at(now));
    let (root, manifest) = s.take_dirty_manifest().expect("dirty manifest");
    assert_eq!(root, PathBuf::from("/shoot"));
    assert!(s.last_edit_at().is_none());
    assert_eq!(manifest.photos.len(), 1);

    // Error keeps manifest dirty and surfaces status message.
    s.record_manifest_save_result(&root, Err("read-only".into()), now);
    assert!(s.shoot().unwrap().manifest_dirty);
    assert!(
        s.status_message()
            .is_some_and(|m| m.contains("Failed to save .iv.json: read-only"))
    );

    // Success clears dirty, sets had_manifest_on_disk, and syncs drive counts.
    s.record_manifest_save_result(&root, Ok(()), now);
    assert!(!s.shoot().unwrap().manifest_dirty);
    assert!(s.shoot().unwrap().had_manifest_on_disk);
    assert_eq!(s.drives()[0].shoots[0].counts.kept, 1);
}

#[test]
fn apply_reload_result_preserves_edge_17_generation_and_status_priority() {
    let now = Instant::now();

    // EDGE-17: no shoot open must NOT bump decode_generation.
    let mut s = UiSession::new(Config::default(), None, Vec::new(), true);
    let fx_empty = s.apply_reload_result(Some((Config::default(), None)), None, now);
    assert!(!fx_empty.cache.bump_decode_generation);
    assert!(fx_empty.cache.clear_all_caches);
    assert!(fx_empty.cache.reset_exif_scan);
    assert_eq!(s.status_message(), Some("Config reloaded"));

    // Keymap warning overrides plain reload status.
    let mut bad_keymap = Config::default();
    bad_keymap
        .ux
        .keymap
        .insert("<nope>".to_string(), "next".to_string());
    let _ = s.apply_reload_result(Some((bad_keymap, None)), None, now);
    assert!(
        s.status_message()
            .is_some_and(|m| m.starts_with("Keymap warning:"))
    );

    // Config error overrides keymap warning.
    let _ = s.apply_reload_result(
        Some((Config::default(), Some("bad toml".into()))),
        None,
        now,
    );
    assert_eq!(
        s.status_message(),
        Some("Config reload error (using defaults)")
    );

    // Shoot error overrides config error.
    let _ = s.apply_reload_result(
        Some((Config::default(), Some("bad toml".into()))),
        Some(Err("io error".into())),
        now,
    );
    assert_eq!(s.status_message(), Some("Reload failed: io error"));

    // Shoot reload with config vs without config.
    let shoot = make_shoot(vec![
        make_photo("A", true, Mark::Unmarked, EditParams::default()),
        make_photo("B", true, Mark::Unmarked, EditParams::default()),
    ]);
    let fx_both = s.apply_reload_result(
        Some((Config::default(), None)),
        Some(Ok(shoot.clone())),
        now,
    );
    assert!(fx_both.cache.bump_decode_generation);
    assert!(fx_both.cache.decode_window);
    assert_eq!(s.status_message(), Some("Shoot and config reloaded"));

    let _ = s.apply_reload_result(None, Some(Ok(shoot)), now);
    assert_eq!(s.status_message(), Some("Shoot reloaded"));

    // Library roots configured triggers StartLibraryScan when sidebar open.
    let mut lib_cfg = Config::default();
    lib_cfg.library_roots.push(crate::config::LibraryRoot {
        name: "Lib".into(),
        path: PathBuf::from("/lib"),
        ingest_default: false,
    });
    let fx_lib = s.apply_reload_result(Some((lib_cfg, None)), None, now);
    assert!(fx_lib.commands.contains(&SessionCommand::StartLibraryScan));

    // Execute in flight blocks reload.
    s.mark_execute_started();
    let fx_blocked = s.apply_reload_result(Some((Config::default(), None)), None, now);
    assert!(fx_blocked.commands.is_empty());
    assert_eq!(s.status_message(), Some("Execute in progress"));
}

#[test]
fn lazy_exif_deduplicates_and_batch_adoption_preserves_active_photo_across_resort() {
    use chrono::NaiveDate;

    let t_early = NaiveDate::from_ymd_opt(2026, 12, 13)
        .unwrap()
        .and_hms_opt(8, 0, 0)
        .unwrap();
    let t_late = NaiveDate::from_ymd_opt(2026, 12, 13)
        .unwrap()
        .and_hms_opt(12, 0, 0)
        .unwrap();

    let shoot = make_shoot(vec![
        make_photo("A_LATE", true, Mark::Unmarked, EditParams::default()),
        make_photo("B_EARLY", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);

    // Lazy request fires once per key.
    let (key_a, _) = s.take_active_exif_request().expect("first request");
    assert_eq!(key_a, "a_late");
    assert!(s.take_active_exif_request().is_none());
    s.apply_active_exif(
        &key_a,
        ExifHeader {
            capture_time: Some(t_late),
            orientation: 1,
            gps: None,
            summary: ExifSummary {
                make: Some("FUJIFILM".into()),
                ..Default::default()
            },
        },
    );
    assert_eq!(
        s.active_photo().unwrap().exif.make.as_deref(),
        Some("FUJIFILM")
    );

    // Stale root batch is ignored.
    let stale_fx = s.adopt_exif_batch(
        Path::new("/wrong-root"),
        vec![(
            "b_early".into(),
            ExifHeader {
                capture_time: Some(t_early),
                orientation: 1,
                gps: None,
                summary: ExifSummary::default(),
            },
        )],
    );
    assert!(stale_fx.is_empty());

    // Matching root batch re-sorts chronologically and keeps active photo on A_LATE (idx 1).
    let ok_fx = s.adopt_exif_batch(
        Path::new("/shoot"),
        vec![(
            "b_early".into(),
            ExifHeader {
                capture_time: Some(t_early),
                orientation: 1,
                gps: None,
                summary: ExifSummary::default(),
            },
        )],
    );
    assert!(ok_fx.cache.decode_window && ok_fx.repaint);
    assert_eq!(s.shoot().unwrap().photos[0].stem, "B_EARLY");
    assert_eq!(s.shoot().unwrap().photos[1].stem, "A_LATE");
    assert_eq!(s.active_photo().unwrap().stem, "A_LATE");
    assert_eq!(s.active_idx(), Some(1));
}

#[test]
fn library_scan_adoption_and_disconnect_update_scanning_state() {
    use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

    let mut s = UiSession::new(Config::default(), None, Vec::new(), true);
    s.mark_library_scan_started();
    assert!(s.library_scanning());

    s.mark_library_scan_disconnected();
    assert!(!s.library_scanning());

    s.mark_library_scan_started();
    let fx = s.adopt_library_scan(vec![LibraryDriveState {
        name: "Lib".into(),
        root_path: PathBuf::from("/"),
        status: DriveStatus::Online,
        shoots: vec![ShootSummary {
            abs_path: PathBuf::from("/shoot"),
            rel_path: "shoot".into(),
            counts: crate::shoot::ShootCounts::default(),
        }],
    }]);
    assert!(fx.repaint);
    assert!(!s.library_scanning());
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::LibraryRoot(PathBuf::from("/")))
    );
    assert_eq!(s.sidebar_tree_rows().len(), 2);
    assert_eq!(
        s.sidebar_tree_rows()[1].target,
        SidebarTarget::Shoot(PathBuf::from("/shoot"))
    );
}

#[test]
fn adopt_execute_completion_enforces_cr0003_inv9_and_edge10_rules() {
    let now = Instant::now();
    let shoot = make_shoot(vec![make_photo(
        "A",
        true,
        Mark::Keep,
        EditParams::default(),
    )]);
    let mut s = UiSession::with_shoot(Config::default(), shoot.clone());

    // 1. Panic sentinel (empty root) is ignored.
    s.mark_execute_started();
    let fx1 = s.adopt_execute_completion(
        ExecuteCompletion::Failed {
            shoot: Shoot {
                root: PathBuf::new(),
                photos: Vec::new(),
                manifest_dirty: false,
                had_manifest_on_disk: false,
                stale_exports_to_clean: Vec::new(),
                next_variant_ids: BTreeMap::new(),
            },
            error: "panic".into(),
            root_accessible: true,
        },
        now,
    );
    assert!(!fx1.cache.bump_decode_generation);
    assert_eq!(s.shoot().unwrap().root, PathBuf::from("/shoot"));
    assert_eq!(s.execute_last_error(), Some("panic"));
    assert!(s.execute_last_finished_at().is_none());

    // 2. Wrong root is ignored.
    let mut wrong_root = shoot.clone();
    wrong_root.root = PathBuf::from("/other");
    let fx2 = s.adopt_execute_completion(
        ExecuteCompletion::Failed {
            shoot: wrong_root,
            error: "wrong".into(),
            root_accessible: true,
        },
        now,
    );
    assert!(!fx2.cache.bump_decode_generation);

    // 3. Unchanged shoot is not re-adopted.
    let fx3 = s.adopt_execute_completion(
        ExecuteCompletion::Failed {
            shoot: shoot.clone(),
            error: "unchanged".into(),
            root_accessible: true,
        },
        now,
    );
    assert!(!fx3.cache.bump_decode_generation);

    // 4. Unmounted root (`root_accessible: false`) is NOT adopted even if progressed.
    let mut progressed = shoot.clone();
    progressed.photos[0].physical_folder = FolderSlot::Selected;
    progressed.photos[0].last_executed_folder = Some(FolderSlot::Selected);
    let fx4 = s.adopt_execute_completion(
        ExecuteCompletion::Failed {
            shoot: progressed.clone(),
            error: "ENODEV".into(),
            root_accessible: false,
        },
        now,
    );
    assert!(!fx4.cache.bump_decode_generation);
    assert_eq!(
        s.shoot().unwrap().photos[0].physical_folder,
        FolderSlot::Root
    );

    // 5. Accessible progressed shoot IS adopted on error, preventing subsequent flush clobber.
    progressed.manifest_dirty = false;
    progressed.photos[0].mark_dirty = false;
    let fx5 = s.adopt_execute_completion(
        ExecuteCompletion::Failed {
            shoot: progressed.clone(),
            error: "ENOSPC".into(),
            root_accessible: true,
        },
        now,
    );
    assert!(fx5.cache.bump_decode_generation && fx5.cache.decode_window);
    assert_eq!(
        s.shoot().unwrap().photos[0].physical_folder,
        FolderSlot::Selected
    );
    assert!(!s.shoot().unwrap().photos[0].mark_dirty);
    assert!(!s.shoot().unwrap().manifest_dirty);
    assert!(s.take_dirty_manifest().is_none());
    assert_eq!(s.execute_last_error(), Some("ENOSPC"));
    assert!(s.execute_last_finished_at().is_none());

    // 6. Clean success arms toast auto-dismiss timer.
    let fx6 = s.adopt_execute_completion(
        ExecuteCompletion::Succeeded {
            shoot: progressed,
            summary: ExecuteSummary::default(),
        },
        now,
    );
    assert!(fx6.cache.bump_decode_generation);
    assert_eq!(s.execute_last_finished_at(), Some(now));
    assert!(s.execute_last_error().is_none());

    // 7. Disconnected sets error and clears in-flight.
    s.mark_execute_started();
    s.adopt_execute_completion(ExecuteCompletion::Disconnected, now);
    assert!(!s.execute_in_flight());
    assert_eq!(
        s.execute_last_error(),
        Some("Execute worker disconnected unexpectedly")
    );
}

#[test]
fn adopt_empty_shoot_from_crop_mode_resets_to_normal_mode() {
    let ctx = t0();
    let shoot = make_shoot(vec![make_photo(
        "IMG_1",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);
    s.handle_key_event(key("c"), ctx);
    assert_eq!(s.mode(), Mode::Crop);

    let empty = Shoot {
        root: PathBuf::from("/empty"),
        photos: Vec::new(),
        manifest_dirty: false,
        had_manifest_on_disk: false,
        stale_exports_to_clean: Vec::new(),
        next_variant_ids: BTreeMap::new(),
    };
    s.adopt_opened_shoot(empty, None, false);
    assert!(s.active_photo().is_none());
    assert_eq!(s.mode(), Mode::Normal);

    s.handle_key_event(key("v"), ctx);
    assert!(s.grid_view());
    s.handle_key_event(key(":"), ctx);
    assert_eq!(s.mode(), Mode::Command);
}

#[test]
fn sidebar_keyboard_navigation_paging_focus_and_toggling() {
    use crate::shoot::ShootCounts;
    use crate::shoot::library::{DriveStatus, LibraryDriveState, ShootSummary};

    let ctx = t0();
    let online_shoots: Vec<ShootSummary> = (0..25usize)
        .map(|i| ShootSummary {
            abs_path: PathBuf::from(format!("/lib/shoot_{i:02}")),
            rel_path: format!("shoot_{i:02}"),
            counts: ShootCounts::default(),
        })
        .collect();
    let drives = vec![
        LibraryDriveState {
            name: "Online".into(),
            root_path: PathBuf::from("/lib"),
            status: DriveStatus::Online,
            shoots: online_shoots,
        },
        LibraryDriveState {
            name: "Offline".into(),
            root_path: PathBuf::from("/offline"),
            status: DriveStatus::Offline,
            shoots: vec![ShootSummary {
                abs_path: PathBuf::from("/offline/hidden"),
                rel_path: "hidden".into(),
                counts: ShootCounts::default(),
            }],
        },
    ];

    let mut s = UiSession::new(Config::default(), None, drives, true);
    assert!(s.sidebar_open() && s.sidebar_focused());
    assert_eq!(s.online_shoot_paths().len(), 25);
    // Online root starts expanded 1 level; row 0 is the root node, followed by shoot_00..shoot_24,
    // then the collapsed offline root node.
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
    );

    // j/k/gg/G navigation traverses visible tree rows (including collapsed offline root).
    s.handle_key_event(key("j"), ctx);
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_00")));
    s.handle_key_event(key("j"), ctx);
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_01")));
    s.handle_key_event(key("k"), ctx);
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_00")));
    s.handle_key_event(key("G"), ctx);
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::LibraryRoot(PathBuf::from("/offline")))
    );
    s.handle_key_event(key("g"), ctx);
    s.handle_key_event(key("g"), ctx);
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
    );

    // Ctrl+d / Ctrl+u half-page paging (default last_visible_rows = 20 -> step 10).
    s.handle_key_event(ctrl("d"), ctx);
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_09")));
    s.handle_key_event(ctrl("d"), ctx);
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_19")));
    s.handle_key_event(ctrl("u"), ctx);
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_09")));

    // Enter emits [FlushManifest, OpenTarget { hide_sidebar: true }].
    let enter_fx = s.handle_key_event(key("Enter"), ctx);
    assert_eq!(
        enter_fx.commands,
        vec![
            SessionCommand::FlushManifest,
            SessionCommand::OpenTarget {
                path: PathBuf::from("/lib/shoot_09"),
                hide_sidebar: true,
            },
        ]
    );
    let mut shoot_10 = make_shoot(vec![
        make_photo("A", true, Mark::Unmarked, EditParams::default()),
        make_photo("B", true, Mark::Unmarked, EditParams::default()),
    ]);
    shoot_10.root = PathBuf::from("/lib/shoot_09");
    s.adopt_opened_shoot(shoot_10, Some(0), true);
    assert!(!s.sidebar_open() && !s.sidebar_focused());

    // 'j' now moves photos in viewport.
    s.handle_key_event(key("j"), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "B");

    // Ctrl+w reopens and focuses hidden sidebar; 'l' opens keeping sidebar visible.
    s.handle_key_event(ctrl("w"), ctx);
    assert!(s.sidebar_open() && s.sidebar_focused());
    s.handle_key_event(key("k"), ctx);
    let l_fx = s.handle_key_event(key("l"), ctx);
    assert_eq!(
        l_fx.commands,
        vec![
            SessionCommand::FlushManifest,
            SessionCommand::OpenTarget {
                path: PathBuf::from("/lib/shoot_08"),
                hide_sidebar: false,
            },
        ]
    );
    let mut shoot_09 = make_shoot(vec![make_photo(
        "IMG_09",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    shoot_09.root = PathBuf::from("/lib/shoot_08");
    s.adopt_opened_shoot(shoot_09, Some(0), false);
    assert!(s.sidebar_open() && !s.sidebar_focused());

    // Tab focuses sidebar, Escape unfocuses keeping it open, 's' toggles it closed/open.
    s.handle_key_event(key("Tab"), ctx);
    assert!(s.sidebar_focused());
    s.handle_key_event(key("Escape"), ctx);
    assert!(s.sidebar_open() && !s.sidebar_focused());
    s.handle_key_event(key("s"), ctx);
    assert!(!s.sidebar_open() && !s.sidebar_focused());
    s.handle_key_event(key("s"), ctx);
    assert!(s.sidebar_open() && s.sidebar_focused());
}

#[test]
fn interactive_commands_and_remapped_normal_and_crop_keymaps_drive_session() {
    let ctx = t0();
    let shoot = make_shoot(
        (0..4usize)
            .map(|i| {
                make_photo(
                    &format!("IMG_{i}"),
                    true,
                    Mark::Unmarked,
                    EditParams::default(),
                )
            })
            .collect(),
    );
    let mut cfg = Config::default();
    cfg.ux.auto_advance_on_mark = false;
    cfg.ux.keymap.insert("<C-n>".into(), ":next 2".into());
    cfg.ux.crop_keymap.insert("s".into(), "aspect 1:1".into());
    let mut s = UiSession::with_shoot(cfg, shoot);

    let run_cmd = |s: &mut UiSession, cmd: &str| {
        s.handle_key_event(key(":"), ctx);
        for ch in cmd.chars() {
            s.handle_key_event(key(&ch.to_string()), ctx);
        }
        s.handle_key_event(key("Enter"), ctx);
    };

    s.handle_key_event(ctrl("n"), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "IMG_2");

    run_cmd(&mut s, "keep");
    assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);

    run_cmd(&mut s, "sidebar show");
    assert!(s.sidebar_open() && s.sidebar_focused());

    run_cmd(&mut s, "sidebar hide");
    assert!(!s.sidebar_open() && !s.sidebar_focused());

    run_cmd(&mut s, "exposure +0.2");
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.2).abs() < 1e-4);

    s.handle_key_event(key("c"), ctx);
    assert_eq!(s.mode(), Mode::Crop);
    s.handle_key_event(key("s"), ctx);
    assert_eq!(
        s.active_photo().unwrap().edit.aspect,
        crate::model::AspectPreset::Ratio1x1
    );
}

#[test]
fn crop_mode_transitions_with_unbound_c_and_escape_work_via_widgets() {
    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let shoot = make_shoot(vec![
        make_photo("IMG_1", true, Mark::Unmarked, EditParams::default()),
        make_photo("RAW_ONLY", false, Mark::Unmarked, EditParams::default()),
    ]);
    let mut cfg = Config::default();
    cfg.ux.keymap.insert("c".into(), "nop".into());
    cfg.ux.crop_keymap.insert("Escape".into(), "nop".into());
    let mut s = UiSession::with_shoot(cfg, shoot);

    s.apply_action(Action::ShowSidebar, ctx);
    assert!(s.sidebar_focused());
    s.apply_widget(WidgetEvent::EnterCropFromStatusBar, now);
    assert_eq!(s.mode(), Mode::Crop);
    assert!(!s.sidebar_focused());

    s.apply_widget(WidgetEvent::CloseCropToolbar, now);
    assert_eq!(s.mode(), Mode::Normal);

    // CloseCropToolbar preserves Command buffer and Normal pending leader chord.
    s.handle_key_event(key(":"), ctx);
    s.handle_key_event(key("o"), ctx);
    s.apply_widget(WidgetEvent::CloseCropToolbar, now);
    assert_eq!(s.mode(), Mode::Command);
    assert_eq!(s.command_buffer(), "o");

    s.apply_action(Action::ExitToNormal, ctx);
    s.handle_key_event(key(" "), ctx);
    assert_eq!(s.pending_sequence(), "<leader>");
    s.apply_widget(WidgetEvent::CloseCropToolbar, now);
    assert_eq!(s.pending_sequence(), "<leader>");
}

#[test]
fn crop_aspect_cycles_from_active_photo_and_command_escape_preserves_sidebar_focus() {
    use crate::model::AspectPreset;

    let ctx = t0();
    let shoot = make_shoot(vec![
        make_photo("A", true, Mark::Unmarked, EditParams::default()),
        make_photo("B", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);

    s.handle_key_event(key("c"), ctx);
    assert_eq!(s.mode(), Mode::Crop);
    for expected in [
        AspectPreset::Original,
        AspectPreset::Ratio4x5,
        AspectPreset::Ratio1x1,
        AspectPreset::Ratio4x3,
        AspectPreset::Ratio3x2,
        AspectPreset::Ratio16x9,
        AspectPreset::Free,
    ] {
        s.handle_key_event(key("c"), ctx);
        assert_eq!(s.active_photo().unwrap().edit.aspect, expected);
    }

    // Switching from A (16:9) to B (Free) starts cycling from B's Free.
    s.apply_action(Action::SetAspect(AspectPreset::Ratio16x9), ctx);
    s.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "B");
    assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
    s.handle_key_event(key("c"), ctx);
    assert_eq!(
        s.active_photo().unwrap().edit.aspect,
        AspectPreset::Original
    );

    // After :crop reset, cycling restarts from Free -> Original.
    s.apply_action(Action::ResetCrop, ctx);
    assert_eq!(s.active_photo().unwrap().edit.aspect, AspectPreset::Free);
    s.handle_key_event(key("c"), ctx);
    assert_eq!(
        s.active_photo().unwrap().edit.aspect,
        AspectPreset::Original
    );

    // Escape in Command mode exits Command without dropping sidebar focus.
    s.handle_key_event(key("Escape"), ctx);
    assert_eq!(s.mode(), Mode::Normal);
    s.apply_action(Action::ShowSidebar, ctx);
    assert!(s.sidebar_focused());
    s.handle_key_event(key(":"), ctx);
    assert_eq!(s.mode(), Mode::Command);
    s.handle_key_event(key("Escape"), ctx);
    assert_eq!(s.mode(), Mode::Normal);
    assert!(s.sidebar_focused());
}

#[test]
fn ingest_session_handles_open_replan_modal_escape_and_execute_guards() {
    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let mut cfg = Config::default();
    cfg.library_roots.push(crate::config::LibraryRoot {
        name: "Current".into(),
        path: PathBuf::from("/mnt/current"),
        ingest_default: true,
    });
    let mut s = UiSession::new(cfg, None, Vec::new(), true);

    let card = PathBuf::from("/mnt/sd");
    let fx_open = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);
    assert!(s.ingest_open());
    assert!(!s.sidebar_open());
    assert!(fx_open.commands.contains(&SessionCommand::OpenIngest {
        path: Some(card.clone()),
    }));

    let roots = vec![
        IngestTargetRoot {
            config_index: 0,
            name: "Archive".into(),
            path: PathBuf::from("/mnt/archive"),
            ingest_default: false,
        },
        IngestTargetRoot {
            config_index: 1,
            name: "Current".into(),
            path: PathBuf::from("/mnt/current"),
            ingest_default: true,
        },
    ];
    let scan = IngestScan {
        source_label: "sd".into(),
        source_root: Some(card.clone()),
        items: Vec::new(),
        video_count: 1,
        video_examples: vec!["CLIP.MOV".into()],
        mtp_storages: Vec::new(),
        active_mtp_storage_id: None,
    };
    let fx_scan = s.adopt_ingest_scan(&card, Ok(scan), roots, BTreeMap::new(), now);
    assert_eq!(s.ingest().unwrap().selected_root_idx, Some(1));
    assert!(fx_scan.commands.contains(&SessionCommand::ReplanIngest {
        target_root_name: "Current".into(),
        target_root_path: PathBuf::from("/mnt/current"),
    }));

    // Switching target root emits ReplanIngest.
    let fx_switch = s.apply_widget(WidgetEvent::IngestSelectRoot(0), now);
    assert_eq!(s.ingest().unwrap().selected_root_idx, Some(0));
    assert!(fx_switch.commands.contains(&SessionCommand::ReplanIngest {
        target_root_name: "Archive".into(),
        target_root_path: PathBuf::from("/mnt/archive"),
    }));

    // Adopt an executable plan, open modal via :execute, close via Escape.
    s.adopt_ingest_plan(IngestPlan {
        target_root_name: "Archive".into(),
        target_root_path: PathBuf::from("/mnt/archive"),
        shoots: Vec::new(),
        total_items_to_copy: 1,
        total_files_to_copy: 1,
        total_bytes_to_copy: 100,
        available_bytes: Some(10_000),
        already_present_count: 0,
        excluded_handled_count: 0,
        selected_batch_count: None,
        target_mode: IngestTargetMode::ByDate,
        trash_skipped_count: 0,
        mtime_fallback_count: 0,
        renames: Vec::new(),
        video_count: 1,
        video_examples: vec!["CLIP.MOV".into()],
        refusals: Vec::new(),
    });
    let _ = s.apply_action(Action::Execute, ctx);
    assert!(s.ingest().unwrap().plan_modal_open);
    let _ = s.apply_action(Action::ExitToNormal, ctx);
    assert!(!s.ingest().unwrap().plan_modal_open);

    // Confirm starts ingest execution and queues the background batch.
    let _ = s.apply_widget(WidgetEvent::IngestOpenPlanModal, now);
    let fx_exec = s.apply_widget(WidgetEvent::IngestConfirmExecute, now);
    assert!(
        fx_exec
            .commands
            .iter()
            .any(|c| matches!(c, SessionCommand::EnqueueIngest { .. }))
    );
    s.record_ingest_job_enqueued(
        1,
        PathBuf::from("/card"),
        PathBuf::from("/mnt/archive"),
        vec![PathBuf::from("/mnt/archive/2026/2026-12-22")],
        vec!["dcim/100/img1".into()],
    );
    assert!(s.ingest_executing());

    // Quit still blocks while background ingest writes are pending, while IngestClose
    // and Reload are non-blocking.
    let fx_quit = s.apply_action(Action::Quit, ctx);
    assert!(fx_quit.commands.is_empty());
    let fx_reload = s.apply_action(Action::Reload, ctx);
    assert_eq!(fx_reload.commands, vec![SessionCommand::ReloadCurrent]);
    let _ = s.apply_widget(WidgetEvent::IngestClose, now);
    assert!(!s.ingest_open());
    assert!(s.ingest_executing());

    // Completion clears executing flag and triggers library scan + replan.
    let fx_done = s.adopt_ingest_completion(
        Ok(IngestSummary {
            shoots_touched: vec![PathBuf::from("/mnt/archive/2026/2026-12-22")],
            items_copied: 1,
            files_copied: 1,
            bytes_copied: 100,
            skipped_existing: 0,
            trash_skipped: 0,
            renamed: 0,
            manifests_written: 0,
            recorded_outcomes: Vec::new(),
            errors: Vec::new(),
        }),
        now,
    );
    assert!(!s.ingest_executing());
    assert!(fx_done.commands.contains(&SessionCommand::StartLibraryScan));

    // Quit succeeds now.
    let fx_quit_ok = s.apply_action(Action::Quit, ctx);
    assert!(fx_quit_ok.commands.contains(&SessionCommand::CloseWindow));
}

#[test]
fn ingest_pre_culling_edits_raw_guard_replan_and_discard_confirmation() {
    use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
    let card = PathBuf::from("/mnt/sd");
    let _ = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);

    let scan = IngestScan {
        source_label: "SD".into(),
        source_root: Some(card.clone()),
        items: vec![
            IngestItem {
                id: "dcim/100/a".into(),
                rel_dir: PathBuf::from("DCIM/100"),
                stem: "A".into(),
                jpeg: Some(IngestFileRef {
                    path: card.join("DCIM/100/A.JPG"),
                    file_name: "A.JPG".into(),
                    size_bytes: 100,
                    mtime: None,
                    mtp_handle: None,
                }),
                raw: None,
                capture_time: None,
                date_source: IngestDateSource::FileMtime,
                exif: Default::default(),
                total_bytes: 100,
                fingerprint: "fp-a".into(),
            },
            IngestItem {
                id: "dcim/100/b_raw".into(),
                rel_dir: PathBuf::from("DCIM/100"),
                stem: "B_RAW".into(),
                jpeg: None,
                raw: Some(IngestFileRef {
                    path: card.join("DCIM/100/B_RAW.RAF"),
                    file_name: "B_RAW.RAF".into(),
                    size_bytes: 200,
                    mtime: None,
                    mtp_handle: None,
                }),
                capture_time: None,
                date_source: IngestDateSource::FileMtime,
                exif: Default::default(),
                total_bytes: 200,
                fingerprint: "fp-b".into(),
            },
            IngestItem {
                id: "dcim/100/c".into(),
                rel_dir: PathBuf::from("DCIM/100"),
                stem: "C".into(),
                jpeg: Some(IngestFileRef {
                    path: card.join("DCIM/100/C.JPG"),
                    file_name: "C.JPG".into(),
                    size_bytes: 100,
                    mtime: None,
                    mtp_handle: None,
                }),
                raw: None,
                capture_time: None,
                date_source: IngestDateSource::FileMtime,
                exif: Default::default(),
                total_bytes: 100,
                fingerprint: "fp-c".into(),
            },
        ],
        video_count: 0,
        video_examples: Vec::new(),
        mtp_storages: Vec::new(),
        active_mtp_storage_id: None,
    };
    let roots = vec![IngestTargetRoot {
        config_index: 0,
        name: "Main".into(),
        path: PathBuf::from("/mnt/main"),
        ingest_default: true,
    }];
    let fx_scan = s.adopt_ingest_scan(&card, Ok(scan), roots, BTreeMap::new(), now);
    assert!(fx_scan.cache.decode_window);
    assert!(fx_scan.cache.bump_decode_generation);
    assert_eq!(s.active_photo().unwrap().stem, "A");
    assert!(!s.ingest_has_unexecuted_changes());

    // Edit active JPEG (exposure + crop rotate), mark Keep (auto-advances to B_RAW).
    let _ = s.apply_action(Action::EnterCrop, ctx);
    assert_eq!(s.mode(), Mode::Crop);
    let _ = s.apply_action(Action::AdjustExposure(0.5), ctx);
    let _ = s.apply_action(Action::RotateCw, ctx);
    assert_eq!(s.active_photo().unwrap().edit.exposure_ev, 0.5);
    assert_eq!(s.active_photo().unwrap().edit.rotate_90, 1);
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert!(s.ingest_has_unexecuted_changes());
    assert!(s.take_dirty_manifest().is_none());
    assert!(s.last_edit_at().is_none());

    // Auto-advanced onto RAW-only photo -> Crop mode exited and editing blocked!
    assert_eq!(s.active_photo().unwrap().stem, "B_RAW");
    assert_eq!(s.mode(), Mode::Normal);
    let _ = s.apply_action(Action::EnterCrop, ctx);
    assert_eq!(s.mode(), Mode::Normal);
    let _ = s.apply_action(Action::AdjustExposure(1.0), ctx);
    assert!(s.active_photo().unwrap().edit.is_identity());
    let _ = s.apply_action(Action::AutoLevels, ctx);
    assert!(s.status_message().unwrap().contains("RAW-only"));

    // Mark B_RAW Trash and filter to Kept -> only A visible.
    let _ = s.apply_action(Action::SetMark(Mark::Trash), ctx);
    let _ = s.apply_action(Action::SetFilter(Filter::Kept), ctx);
    assert_eq!(s.filtered_indices(), vec![0]);
    assert_eq!(s.active_photo().unwrap().stem, "A");
    let _ = s.apply_action(Action::SetFilter(Filter::All), ctx);

    // Execute replans stale drafts and opens modal; stray mark key is blocked while modal open.
    let fx_plan = s.apply_action(Action::Execute, ctx);
    assert!(s.ingest().unwrap().plan_modal_open);
    assert!(fx_plan.commands.contains(&SessionCommand::ReplanIngest {
        target_root_name: "Main".into(),
        target_root_path: PathBuf::from("/mnt/main"),
    }));
    let _ = s.handle_key_event(key("x"), ctx);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
    let _ = s.apply_action(Action::ExitToNormal, ctx);
    assert!(!s.ingest().unwrap().plan_modal_open);

    // Discard guard intercepts Close, Quit, OpenPath, and OpenIngest; Escape cancels.
    let _ = s.apply_widget(WidgetEvent::IngestClose, now);
    assert_eq!(
        s.ingest().unwrap().pending_discard,
        Some(PendingIngestDiscard::CloseIngest)
    );
    let _ = s.apply_action(Action::ExitToNormal, ctx);
    assert!(s.ingest().unwrap().pending_discard.is_none());
    assert!(s.ingest_open());

    let fx_quit = s.apply_action(Action::Quit, ctx);
    assert!(fx_quit.commands.is_empty());
    assert_eq!(
        s.ingest().unwrap().pending_discard,
        Some(PendingIngestDiscard::QuitApp)
    );
    let _ = s.apply_widget(WidgetEvent::IngestCancelDiscard, now);

    let fx_open = s.apply_action(Action::OpenPath(PathBuf::from("/other")), ctx);
    assert!(fx_open.commands.is_empty());
    assert!(matches!(
        s.ingest().unwrap().pending_discard,
        Some(PendingIngestDiscard::OpenShoot { .. })
    ));
    let fx_confirm = s.apply_widget(WidgetEvent::IngestConfirmDiscard, now);
    assert!(fx_confirm.commands.contains(&SessionCommand::OpenTarget {
        path: PathBuf::from("/other"),
        hide_sidebar: false,
    }));
}

#[test]
fn ingest_hides_handled_items_reveals_on_toggle_and_allows_remarking_skipped_trash() {
    use crate::ingest::history::IngestHistoryEntry;
    use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
    let card = PathBuf::from("/mnt/sd");
    let _ = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);

    let make_item = |name: &str, fp: &str| IngestItem {
        id: format!("dcim/100/{}", name.to_ascii_lowercase()),
        rel_dir: PathBuf::from("DCIM/100"),
        stem: name.into(),
        jpeg: Some(IngestFileRef {
            path: card.join(format!("DCIM/100/{name}.JPG")),
            file_name: format!("{name}.JPG"),
            size_bytes: 100,
            mtime: None,
            mtp_handle: None,
        }),
        raw: None,
        capture_time: None,
        date_source: IngestDateSource::FileMtime,
        exif: Default::default(),
        total_bytes: 100,
        fingerprint: fp.into(),
    };
    let scan = IngestScan {
        source_label: "SD".into(),
        source_root: Some(card.clone()),
        items: vec![
            make_item("OLD_COPY", "fp-1"),
            make_item("OLD_TRASH", "fp-2"),
            make_item("NEW_ONE", "fp-3"),
        ],
        video_count: 0,
        video_examples: Vec::new(),
        mtp_storages: Vec::new(),
        active_mtp_storage_id: None,
    };
    let mut handled = BTreeMap::new();
    handled.insert("dcim/100/old_copy".into(), IngestDisposition::Copied);
    handled.insert("dcim/100/old_trash".into(), IngestDisposition::SkippedTrash);
    let roots = vec![IngestTargetRoot {
        config_index: 0,
        name: "Main".into(),
        path: PathBuf::from("/mnt/main"),
        ingest_default: true,
    }];
    let _ = s.adopt_ingest_scan(&card, Ok(scan), roots, handled, now);

    // Handled items are hidden by default; active photo lands directly on NEW_ONE.
    assert_eq!(s.filtered_indices(), vec![2]);
    assert_eq!(s.active_photo().unwrap().stem, "NEW_ONE");
    assert!(!s.ingest_has_unexecuted_changes());

    // Reveal toggle exposes all 3, with OLD_TRASH initialized as Mark::Trash (still clean!).
    let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
    assert_eq!(s.filtered_indices(), vec![0, 1, 2]);
    assert_eq!(s.ingest().unwrap().photos[1].mark, Mark::Trash);
    assert!(!s.ingest_has_unexecuted_changes());

    // User changes mind on OLD_TRASH -> marks Keep -> leaves excluded_item_ids() and dirties session!
    let _ = s.apply_widget(WidgetEvent::GridClickPhoto(1), now);
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert!(s.ingest_has_unexecuted_changes());
    assert!(
        !s.ingest()
            .unwrap()
            .excluded_item_ids()
            .contains("dcim/100/old_trash")
    );

    // Completion updates handled_dispositions so newly handled items hide when show_handled is false.
    let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
    let _ = s.adopt_ingest_completion(
        Ok(IngestSummary {
            shoots_touched: vec![PathBuf::from("/mnt/main/2026/2026-12-22")],
            items_copied: 1,
            files_copied: 1,
            bytes_copied: 100,
            skipped_existing: 0,
            trash_skipped: 0,
            renamed: 0,
            manifests_written: 0,
            recorded_outcomes: vec![(
                "fp-2".into(),
                IngestHistoryEntry {
                    disposition: IngestDisposition::Copied,
                    target_shoot: None,
                    resolved_stem: None,
                },
            )],
            errors: Vec::new(),
        }),
        now,
    );
    assert!(!s.ingest_has_unexecuted_changes());
    assert_eq!(s.filtered_indices(), vec![2]);
}

#[test]
fn ingest_batch_selection_range_and_named_shoot_commands() {
    use crate::ingest::history::IngestHistoryEntry;
    use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
    let card = PathBuf::from("/mnt/sd");
    let _ = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);

    let make_item = |name: &str, fp: &str| IngestItem {
        id: format!("dcim/100/{}", name.to_ascii_lowercase()),
        rel_dir: PathBuf::from("DCIM/100"),
        stem: name.into(),
        jpeg: Some(IngestFileRef {
            path: card.join(format!("DCIM/100/{name}.JPG")),
            file_name: format!("{name}.JPG"),
            size_bytes: 100,
            mtime: None,
            mtp_handle: None,
        }),
        raw: None,
        capture_time: None,
        date_source: IngestDateSource::FileMtime,
        exif: Default::default(),
        total_bytes: 100,
        fingerprint: fp.into(),
    };
    let scan = IngestScan {
        source_label: "SD".into(),
        source_root: Some(card.clone()),
        items: vec![
            make_item("P1", "fp-1"),
            make_item("P2", "fp-2"),
            make_item("P3", "fp-3"),
            make_item("P4", "fp-4"),
        ],
        video_count: 0,
        video_examples: Vec::new(),
        mtp_storages: Vec::new(),
        active_mtp_storage_id: None,
    };
    let roots = vec![IngestTargetRoot {
        config_index: 0,
        name: "Main".into(),
        path: PathBuf::from("/mnt/main"),
        ingest_default: true,
    }];
    let _ = s.adopt_ingest_scan(&card, Ok(scan), roots, BTreeMap::new(), now);

    // Toggle P1 with `m`, start range at P3 with `V`, move to P4 -> P1, P3, P4 selected.
    let _ = s.handle_key_event(key("m"), ctx);
    assert_eq!(s.ingest().unwrap().selected_count(), 1);
    let _ = s.apply_action(Action::MoveNext(2), ctx);
    let _ = s.handle_key_event(key("V"), ctx);
    assert!(s.ingest().unwrap().range_selection_active());
    let _ = s.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(s.ingest().unwrap().selected_count(), 3);
    assert!(s.ingest().unwrap().is_selected("dcim/100/p1"));
    assert!(!s.ingest().unwrap().is_selected("dcim/100/p2"));
    assert!(s.ingest().unwrap().is_selected("dcim/100/p3"));
    assert!(s.ingest().unwrap().is_selected("dcim/100/p4"));

    // Escape clears range anchor first, then clears selection.
    let _ = s.apply_action(Action::ExitToNormal, ctx);
    assert!(!s.ingest().unwrap().range_selection_active());
    assert_eq!(s.ingest().unwrap().selected_count(), 3);
    let _ = s.apply_action(Action::ExitToNormal, ctx);
    assert_eq!(s.ingest().unwrap().selected_count(), 0);

    // Invalid Named Shoot slug surfaces error; valid slug replans cleanly.
    let _ = s.apply_action(Action::SetIngestNamedShoot(Some("../bad".into())), ctx);
    assert!(s.ingest().unwrap().slug_error.is_some());
    let fx_slug = s.apply_action(
        Action::SetIngestNamedShoot(Some("Lofoten Trip".into())),
        ctx,
    );
    assert_eq!(
        s.ingest().unwrap().target_mode,
        IngestTargetMode::NamedShoot {
            slug: "lofoten-trip".into(),
            anchor_date: None
        }
    );
    assert!(fx_slug.commands.contains(&SessionCommand::ReplanIngest {
        target_root_name: "Main".into(),
        target_root_path: PathBuf::from("/mnt/main"),
    }));

    // Mark P2 Keep (outside batch) and select P1 for batch completion -> P2 stays dirty!
    let _ = s.apply_action(Action::JumpFirst, ctx);
    let _ = s.handle_key_event(key("m"), ctx); // select P1
    let _ = s.apply_action(Action::MoveNext(1), ctx); // move to P2
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert!(s.ingest_has_unexecuted_changes());

    let _ = s.adopt_ingest_completion(
        Ok(IngestSummary {
            shoots_touched: vec![PathBuf::from("/mnt/main/2026/2026-12-22-lofoten-trip")],
            items_copied: 1,
            files_copied: 1,
            bytes_copied: 100,
            skipped_existing: 0,
            trash_skipped: 0,
            renamed: 0,
            manifests_written: 0,
            recorded_outcomes: vec![(
                "fp-1".into(),
                IngestHistoryEntry {
                    disposition: IngestDisposition::Copied,
                    target_shoot: None,
                    resolved_stem: None,
                },
            )],
            errors: Vec::new(),
        }),
        now,
    );
    assert_eq!(s.ingest().unwrap().selected_count(), 0);
    // P2 still carries an un-executed Keep mark, so discard protection remains armed.
    assert!(s.ingest_has_unexecuted_changes());
    // Named Shoot slug stays set for incremental missed-frame merges.
    assert!(matches!(
        s.ingest().unwrap().target_mode,
        IngestTargetMode::NamedShoot { .. }
    ));

    let fx_clear = s.apply_action(Action::SetIngestNamedShoot(None), ctx);
    assert_eq!(s.ingest().unwrap().target_mode, IngestTargetMode::ByDate);
    assert!(fx_clear.commands.contains(&SessionCommand::ReplanIngest {
        target_root_name: "Main".into(),
        target_root_path: PathBuf::from("/mnt/main"),
    }));
}

#[test]
fn sidebar_navigates_activates_refreshes_and_disconnects_ingest_sources() {
    use crate::config::LibraryRoot;
    use crate::shoot::library::ShootSummary;

    let ctx = t0();
    let mut cfg = Config::default();
    cfg.library_roots.push(LibraryRoot {
        name: "Main".into(),
        path: PathBuf::from("/lib"),
        ingest_default: false,
    });
    let drives = vec![LibraryDriveState {
        name: "Main".into(),
        root_path: PathBuf::from("/lib"),
        status: DriveStatus::Online,
        shoots: vec![ShootSummary {
            abs_path: PathBuf::from("/lib/shoot_a"),
            rel_path: "shoot_a".into(),
            counts: ShootCounts::default(),
        }],
    }];
    let mut s = UiSession::new(cfg, None, Vec::new(), true);
    let _ = s.adopt_detected_sources(vec![
        DetectedIngestSource {
            label: "EOS_DIGITAL".into(),
            root_path: PathBuf::from("/media/EOS_DIGITAL"),
            photo_count: 12,
            video_count: 1,
            kind: crate::ingest::detect::IngestSourceKind::Mounted,
        },
        DetectedIngestSource {
            label: "FUJI_X100".into(),
            root_path: PathBuf::from("/media/FUJI_X100"),
            photo_count: 4,
            video_count: 0,
            kind: crate::ingest::detect::IngestSourceKind::Mounted,
        },
    ]);
    let _ = s.adopt_library_scan(drives);

    // Initial selection lands on the first detected source and stays there when drives load.
    assert_eq!(
        s.sidebar_selected_source(),
        Some(Path::new("/media/EOS_DIGITAL"))
    );
    assert_eq!(s.sidebar_selected_path(), None);

    // j steps across sources, LibraryRoot("/lib"), and into online shoot_a.
    s.handle_key_event(key("j"), ctx);
    assert_eq!(
        s.sidebar_selected_source(),
        Some(Path::new("/media/FUJI_X100"))
    );
    s.handle_key_event(key("j"), ctx);
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
    );
    s.handle_key_event(key("j"), ctx);
    assert_eq!(s.sidebar_selected_path(), Some(Path::new("/lib/shoot_a")));
    assert_eq!(s.sidebar_selected_source(), None);

    // k steps back up to LibraryRoot, then second source; Enter opens it via OpenIngest.
    s.handle_key_event(key("k"), ctx);
    s.handle_key_event(key("k"), ctx);
    let enter_fx = s.handle_key_event(key("Enter"), ctx);
    assert!(enter_fx.commands.contains(&SessionCommand::OpenIngest {
        path: Some(PathBuf::from("/media/FUJI_X100")),
    }));
    assert!(!s.sidebar_open());
    assert_eq!(
        s.ingest().and_then(|i| i.source_path.as_deref()),
        Some(Path::new("/media/FUJI_X100"))
    );

    // Re-focus sidebar and press 'r' to trigger source + library scan without rotating.
    s.apply_action(Action::SwitchFocus, ctx);
    assert!(s.sidebar_open() && s.sidebar_focused());
    let refresh_fx = s.handle_key_event(key("r"), ctx);
    assert!(
        refresh_fx
            .commands
            .contains(&SessionCommand::ScanIngestSources)
    );
    assert!(
        refresh_fx
            .commands
            .contains(&SessionCommand::StartLibraryScan)
    );

    // Disconnect all sources; stale source selection advances cleanly to the first tree row.
    let _ = s.adopt_detected_sources(Vec::new());
    assert_eq!(s.sidebar_selected_source(), None);
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::LibraryRoot(PathBuf::from("/lib")))
    );

    // Mouse/widget activation on a source emits OpenIngest as well.
    let w_fx = s.apply_widget(
        WidgetEvent::SidebarOpenIngestSource(PathBuf::from("/media/NEW_CARD")),
        ctx.now,
    );
    assert!(w_fx.commands.contains(&SessionCommand::OpenIngest {
        path: Some(PathBuf::from("/media/NEW_CARD")),
    }));
}

#[test]
fn sidebar_tree_expand_collapse_vi_navigation_and_offline_notice() {
    use crate::shoot::library::ShootSummary;

    let ctx = t0();
    let drives = vec![
        LibraryDriveState {
            name: "Main".into(),
            root_path: PathBuf::from("/lib"),
            status: DriveStatus::Online,
            shoots: vec![
                ShootSummary {
                    rel_path: "2020/2020-05-01".into(),
                    abs_path: PathBuf::from("/lib/2020/2020-05-01"),
                    counts: ShootCounts::default(),
                },
                ShootSummary {
                    rel_path: "2026/2026-12-22-lofoten".into(),
                    abs_path: PathBuf::from("/lib/2026/2026-12-22-lofoten"),
                    counts: ShootCounts {
                        total: 5,
                        unhandled: 3,
                        kept: 2,
                        rejected: 0,
                        trashed: 0,
                    },
                },
            ],
        },
        LibraryDriveState {
            name: "Archive2019".into(),
            root_path: PathBuf::from("/archive2019"),
            status: DriveStatus::Offline,
            shoots: vec![ShootSummary {
                rel_path: "2019/2019-08-01-alps".into(),
                abs_path: PathBuf::from("/archive2019/2019/2019-08-01-alps"),
                counts: ShootCounts {
                    total: 8,
                    unhandled: 0,
                    kept: 8,
                    rejected: 0,
                    trashed: 0,
                },
            }],
        },
    ];

    let mut s = UiSession::new(Config::default(), None, drives, true);
    // Online root starts expanded one level (Main, 2020/, 2026/); offline root starts collapsed.
    assert_eq!(s.sidebar_tree_rows().len(), 4);

    // Move to 2026/, press 'l' to expand, 'l' again to drill into first child, 'l' to open keeping sidebar.
    s.handle_key_event(key("j"), ctx); // 2020/
    s.handle_key_event(key("j"), ctx); // 2026/
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::Directory {
            root_path: PathBuf::from("/lib"),
            rel_dir: "2026".into(),
        })
    );
    s.handle_key_event(key("l"), ctx); // expand 2026/
    assert_eq!(s.sidebar_tree_rows().len(), 5);
    s.handle_key_event(key("l"), ctx); // step into 2026-12-22-lofoten
    assert_eq!(
        s.sidebar_selected_path(),
        Some(Path::new("/lib/2026/2026-12-22-lofoten"))
    );

    // 'h' jumps to parent directory (2026/), second 'h' collapses 2026/.
    s.handle_key_event(key("h"), ctx);
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::Directory {
            root_path: PathBuf::from("/lib"),
            rel_dir: "2026".into(),
        })
    );
    s.handle_key_event(key("h"), ctx);
    assert_eq!(s.sidebar_tree_rows().len(), 4);

    // Jump to collapsed offline root, expand with Enter, expand 2019/, activate offline shoot.
    s.handle_key_event(key("G"), ctx);
    assert_eq!(
        s.sidebar_selected_target(),
        Some(&SidebarTarget::LibraryRoot(PathBuf::from("/archive2019")))
    );
    s.handle_key_event(key("Enter"), ctx); // expand Archive2019
    s.handle_key_event(key("j"), ctx); // 2019/
    s.handle_key_event(key("Enter"), ctx); // expand 2019/
    s.handle_key_event(key("j"), ctx); // 2019-08-01-alps
    let off_fx = s.handle_key_event(key("Enter"), ctx);
    assert!(off_fx.commands.contains(&SessionCommand::FlushManifest));
    assert!(
        !off_fx
            .commands
            .iter()
            .any(|c| matches!(c, SessionCommand::OpenTarget { .. }))
    );
    let notice = s
        .offline_shoot_notice()
        .expect("offline notice should be set");
    assert_eq!(notice.drive_name, "Archive2019");
    assert_eq!(
        notice.abs_path,
        PathBuf::from("/archive2019/2019/2019-08-01-alps")
    );
    assert!(!s.sidebar_open());
    let status = s.status_message().unwrap_or("");
    assert!(status.contains("Archive2019"), "status={status}");
    assert!(status.contains("offline"), "status={status}");
}

#[test]
fn sidebar_fuzzy_jump_filters_navigates_and_expands_ancestors() {
    use crate::shoot::library::ShootSummary;

    let ctx = t0();
    let drives = vec![
        LibraryDriveState {
            name: "Main".into(),
            root_path: PathBuf::from("/lib"),
            status: DriveStatus::Online,
            shoots: vec![
                ShootSummary {
                    rel_path: "2020/2020-05-01-city".into(),
                    abs_path: PathBuf::from("/lib/2020/2020-05-01-city"),
                    counts: ShootCounts::default(),
                },
                ShootSummary {
                    rel_path: "2026/2026-12-22-lofoten".into(),
                    abs_path: PathBuf::from("/lib/2026/2026-12-22-lofoten"),
                    counts: ShootCounts::default(),
                },
            ],
        },
        LibraryDriveState {
            name: "Archive2019".into(),
            root_path: PathBuf::from("/archive2019"),
            status: DriveStatus::Offline,
            shoots: vec![ShootSummary {
                rel_path: "2019/2019-08-01-alps".into(),
                abs_path: PathBuf::from("/archive2019/2019/2019-08-01-alps"),
                counts: ShootCounts::default(),
            }],
        },
    ];

    let mut s = UiSession::new(Config::default(), None, drives, false);
    assert!(!s.sidebar_open());

    // '/' opens sidebar in fuzzy filter mode.
    s.handle_key_event(key("/"), ctx);
    assert!(s.sidebar_open() && s.sidebar_filter_active());
    assert_eq!(s.sidebar_fuzzy_matches().len(), 3);

    // InputConsumption blocks widget key leakage while filtering.
    let cons = s.input_consumption(false, false);
    assert!(cons.should_filter());
    assert!(!cons.retain_key(KeyRetentionQuery {
        is_tab: true,
        ascii_char: None,
        ctrl: false,
        alt: false,
        shift: false,
        command: false,
    }));

    // Navigate matches with Ctrl+n / Down / Ctrl+p / Up.
    s.handle_key_event(ctrl("n"), ctx);
    assert_eq!(s.sidebar_filter_selected_idx(), 1);
    s.handle_key_event(key("Down"), ctx);
    assert_eq!(s.sidebar_filter_selected_idx(), 2);
    s.handle_key_event(ctrl("p"), ctx);
    assert_eq!(s.sidebar_filter_selected_idx(), 1);

    // Type "lof" and press Enter -> expands 2026/ and opens lofoten shoot.
    for ch in ["l", "o", "f"] {
        s.handle_key_event(key(ch), ctx);
    }
    assert_eq!(s.sidebar_filter_query(), "lof");
    assert_eq!(s.sidebar_fuzzy_matches().len(), 1);
    let fx = s.handle_key_event(key("Enter"), ctx);
    assert!(!s.sidebar_filter_active());
    assert!(fx.commands.contains(&SessionCommand::OpenTarget {
        path: PathBuf::from("/lib/2026/2026-12-22-lofoten"),
        hide_sidebar: true,
    }));
    assert!(s.sidebar_tree_rows().iter().any(|r| {
        r.target == SidebarTarget::Shoot(PathBuf::from("/lib/2026/2026-12-22-lofoten"))
    }));

    // ':jump alps' jumps directly to the offline shoot and sets offline notice.
    let off_fx = s.apply_action(Action::JumpShoot(Some("alps".into())), ctx);
    assert!(off_fx.repaint);
    assert_eq!(s.sidebar_fuzzy_matches().len(), 1);
    s.handle_key_event(key("Enter"), ctx);
    assert_eq!(
        s.offline_shoot_notice().map(|n| n.drive_name.as_str()),
        Some("Archive2019")
    );
    // Ancestors of the offline shoot were expanded automatically.
    assert!(s.sidebar_tree_rows().iter().any(|r| {
        r.target == SidebarTarget::Shoot(PathBuf::from("/archive2019/2019/2019-08-01-alps"))
    }));

    // Escape cancels filter without losing sidebar focus.
    s.handle_key_event(key("/"), ctx);
    s.handle_key_event(key("x"), ctx);
    s.handle_key_event(key("Escape"), ctx);
    assert!(s.sidebar_open() && s.sidebar_focused() && !s.sidebar_filter_active());
    assert_eq!(s.sidebar_filter_query(), "");
}

#[test]
fn offline_shoot_supports_all_filters_and_blocks_all_mutations() {
    let ctx = t0();
    let notice = OfflineShootNotice {
        drive_name: "TravelSSD".into(),
        root_path: PathBuf::from("/mnt/travel"),
        rel_path: "2026/2026-12-22".into(),
        abs_path: PathBuf::from("/mnt/travel/2026/2026-12-22"),
        counts: ShootCounts {
            total: 4,
            unhandled: 1,
            kept: 1,
            rejected: 1,
            trashed: 1,
        },
    };
    let shoot = make_shoot(vec![
        make_photo("U", true, Mark::Unmarked, EditParams::default()),
        make_photo(
            "K",
            true,
            Mark::Keep,
            EditParams {
                exposure_ev: 0.5,
                ..Default::default()
            },
        ),
        make_photo("R", true, Mark::Reject, EditParams::default()),
        make_photo("T", true, Mark::Trash, EditParams::default()),
    ]);

    let mut s = UiSession::new(Config::default(), None, Vec::new(), true);
    let fx = s.adopt_offline_shoot(shoot, notice, true, ctx.now);
    assert!(fx.repaint);
    assert!(s.is_offline_read_only());
    assert!(!s.sidebar_open());
    assert_eq!(s.execute_pending_count(), 0);
    assert!(fx.cache.decode_window);
    assert!(!fx.cache.active_exif);

    // All 5 filters work offline.
    for (filter, expected_stem) in [
        (Filter::All, "U"),
        (Filter::Unhandled, "U"),
        (Filter::Kept, "K"),
        (Filter::Rejected, "R"),
        (Filter::Trash, "T"),
    ] {
        let f_fx = s.apply_action(Action::SetFilter(filter), ctx);
        assert!(!f_fx.cache.active_exif);
        assert_eq!(s.active_photo().unwrap().stem, expected_stem);
    }
    s.apply_action(Action::SetFilter(Filter::Kept), ctx);
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.5).abs() < 1e-4);

    // Every mutating operation is blocked with a clear message naming the disconnected root.
    let mutating_actions = [
        Action::SetMark(Mark::Trash),
        Action::AdjustExposure(0.2),
        Action::RotateCw,
        Action::AdjustStraighten(1.0),
        Action::AutoLevels,
        Action::ResetEdits,
        Action::EnterCrop,
        Action::Execute,
    ];
    for action in mutating_actions {
        let m_fx = s.apply_action(action, ctx);
        assert!(
            !m_fx.commands.contains(&SessionCommand::StartExecute),
            "execute must stay blocked offline"
        );
        assert!(
            !m_fx.commands.contains(&SessionCommand::ComputeAutoLevels),
            "auto levels must stay blocked offline"
        );
        let msg = s.status_message().unwrap_or("");
        assert!(msg.contains("TravelSSD"), "msg={msg}");
        assert!(msg.contains("read-only"), "msg={msg}");
    }
    assert_eq!(s.mode(), Mode::Normal);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.5).abs() < 1e-4);
    assert!(!s.shoot().unwrap().manifest_dirty);
    assert!(s.take_dirty_manifest().is_none());

    s.apply_widget(
        WidgetEvent::SetEdit(EditParams {
            exposure_ev: 2.0,
            ..Default::default()
        }),
        ctx.now,
    );
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.5).abs() < 1e-4);
}

#[test]
fn cache_drive_and_cache_prune_commands_resolve_and_report_status() {
    let ctx = t0();
    let drives = vec![
        LibraryDriveState {
            name: "OnlineA".into(),
            root_path: PathBuf::from("/mnt/a"),
            status: DriveStatus::Online,
            shoots: Vec::new(),
        },
        LibraryDriveState {
            name: "OfflineB".into(),
            root_path: PathBuf::from("/mnt/b"),
            status: DriveStatus::Offline,
            shoots: Vec::new(),
        },
    ];
    let mut s = UiSession::new(Config::default(), None, drives, true);

    // Explicit offline drive rejected with clear message.
    let fx_off = s.apply_action(Action::CacheDrive(Some("OfflineB".into())), ctx);
    assert!(fx_off.commands.is_empty());
    assert!(s.status_message().unwrap_or("").contains("offline"));

    // Contextual :cache-drive resolves to selected online root.
    let fx_on = s.apply_action(Action::CacheDrive(None), ctx);
    assert_eq!(
        fx_on.commands,
        vec![SessionCommand::StartDriveCache {
            drive_name: "OnlineA".into(),
            root_path: PathBuf::from("/mnt/a"),
        }]
    );
    assert_eq!(s.drive_cache_in_flight(), Some(Path::new("/mnt/a")));

    // Second request while in flight is rejected cleanly.
    let fx_busy = s.apply_action(Action::CacheDrive(Some("OnlineA".into())), ctx);
    assert!(fx_busy.commands.is_empty());
    assert!(
        s.status_message()
            .unwrap_or("")
            .contains("already in progress")
    );

    // Progress + completion update status and clear in-flight flag.
    let _ = s.update_drive_cache_progress(
        DriveCacheProgress {
            drive_name: "OnlineA".into(),
            root_path: PathBuf::from("/mnt/a"),
            shoots_completed: 1,
            shoots_total: 3,
            current_shoot: "2026/2026-01-01".into(),
        },
        ctx.now,
    );
    assert!(s.status_message().unwrap_or("").contains("2/3"));
    let _ = s.adopt_drive_cache_completion(
        Ok(DriveCacheSummary {
            drive_name: "OnlineA".into(),
            root_path: PathBuf::from("/mnt/a"),
            shoots_indexed: 3,
            generated: 10,
            reused: 2,
            failed: 0,
        }),
        ctx.now,
    );
    assert!(s.drive_cache_in_flight().is_none());
    assert!(s.status_message().unwrap_or("").contains("10 new"));

    // :cache-prune emits PruneOfflineCache and reports reclaimed summary.
    let fx_prune = s.apply_action(Action::CachePrune(CachePruneMode::All), ctx);
    assert_eq!(
        fx_prune.commands,
        vec![SessionCommand::PruneOfflineCache {
            mode: CachePruneMode::All
        }]
    );
    let _ = s.adopt_cache_prune_result(
        CachePruneMode::All,
        PruneSummary {
            shoots_removed: 2,
            previews_removed: 8,
            bytes_reclaimed: 2048,
        },
        ctx.now,
    );
    assert!(s.status_message().unwrap_or("").contains("2.0 KB"));
}

#[test]
fn fifo_ingest_enqueue_hides_locks_resets_slug_and_restores_on_cancel_or_error() {
    use crate::ingest::plan::{PlannedIngestItem, PlannedIngestShoot};
    use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let mut s = UiSession::new(Config::default(), None, Vec::new(), false);
    let _ = s.apply_action(Action::OpenIngest(Some(PathBuf::from("/card"))), ctx);

    let make_item = |id: &str, stem: &str, fp: &str| IngestItem {
        id: id.into(),
        rel_dir: PathBuf::from("DCIM/100"),
        stem: stem.into(),
        jpeg: Some(IngestFileRef {
            path: PathBuf::from(format!("/card/DCIM/100/{stem}.JPG")),
            file_name: format!("{stem}.JPG"),
            size_bytes: 100,
            mtime: None,
            mtp_handle: None,
        }),
        raw: None,
        capture_time: None,
        date_source: IngestDateSource::Exif,
        exif: ExifSummary::default(),
        total_bytes: 100,
        fingerprint: fp.into(),
    };
    let scan = IngestScan {
        source_label: "CARD".into(),
        source_root: Some(PathBuf::from("/card")),
        items: vec![
            make_item("dcim/100/a", "A", "fp_a"),
            make_item("dcim/100/b", "B", "fp_b"),
            make_item("dcim/100/c", "C", "fp_c"),
        ],
        video_count: 0,
        video_examples: Vec::new(),
        mtp_storages: Vec::new(),
        active_mtp_storage_id: None,
    };
    let _ = s.adopt_ingest_scan(
        Path::new("/card"),
        Ok(scan),
        vec![IngestTargetRoot {
            config_index: 0,
            name: "Main".into(),
            path: PathBuf::from("/mnt/main"),
            ingest_default: true,
        }],
        BTreeMap::new(),
        now,
    );

    // Toggle Grid, set Named Shoot slug, select A and B, and confirm batch 1.
    let _ = s.apply_action(Action::ToggleGrid, ctx);
    let _ = s.apply_action(Action::SetIngestNamedShoot(Some("trip".into())), ctx);
    s.adopt_ingest_plan(IngestPlan {
        target_root_name: "Main".into(),
        target_root_path: PathBuf::from("/mnt/main"),
        shoots: vec![PlannedIngestShoot {
            shoot_rel_path: "2026/2026-12-22-trip".into(),
            shoot_abs_path: PathBuf::from("/mnt/main/2026/2026-12-22-trip"),
            items: vec!["dcim/100/a", "dcim/100/b"]
                .into_iter()
                .enumerate()
                .map(|(i, id)| PlannedIngestItem {
                    item_id: id.into(),
                    fingerprint: if i == 0 { "fp_a".into() } else { "fp_b".into() },
                    original_stem: if i == 0 { "A".into() } else { "B".into() },
                    resolved_stem: if i == 0 { "A".into() } else { "B".into() },
                    slot: FolderSlot::Root,
                    mark: Mark::Unmarked,
                    edit: EditParams::default(),
                    capture_time: None,
                    exif: ExifSummary::default(),
                    date_source: IngestDateSource::Exif,
                    files_to_copy: Vec::new(),
                    already_present: false,
                    skipped_trash: false,
                })
                .collect(),
            root_slot_count: 2,
            selected_slot_count: 0,
            rejected_slot_count: 0,
            trash_skipped_count: 0,
            already_present_count: 0,
            will_write_manifest: false,
        }],
        total_items_to_copy: 2,
        total_files_to_copy: 2,
        total_bytes_to_copy: 200,
        available_bytes: Some(100_000),
        already_present_count: 0,
        excluded_handled_count: 0,
        selected_batch_count: Some(2),
        target_mode: IngestTargetMode::NamedShoot {
            slug: "trip".into(),
            anchor_date: None,
        },
        trash_skipped_count: 0,
        mtime_fallback_count: 0,
        renames: Vec::new(),
        video_count: 0,
        video_examples: Vec::new(),
        refusals: Vec::new(),
    });

    let fx_enq = s.apply_widget(WidgetEvent::IngestConfirmExecute, now);
    assert!(
        fx_enq
            .commands
            .iter()
            .any(|c| matches!(c, SessionCommand::EnqueueIngest { .. }))
    );
    // Slug resets to ByDate, selection clears, Grid mode is preserved, and A & B hide immediately.
    assert!(s.grid_view());
    let ing = s.ingest().unwrap();
    assert_eq!(ing.target_mode, IngestTargetMode::ByDate);
    assert!(ing.slug_input.is_empty());
    assert_eq!(ing.selected_count(), 0);
    assert_eq!(s.filtered_indices(), vec![2]); // only C visible

    s.record_ingest_job_enqueued(
        1,
        PathBuf::from("/card"),
        PathBuf::from("/mnt/main"),
        vec![PathBuf::from("/mnt/main/2026/2026-12-22-trip")],
        vec!["dcim/100/a".into(), "dcim/100/b".into()],
    );
    s.mark_ingest_job_started(1);
    assert_eq!(
        s.ingest().unwrap().in_flight_state_for("dcim/100/a"),
        Some(IngestItemQueueState::Ingesting)
    );

    // With Show handled ON, A is visible but locked against mark/edit/select.
    let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
    assert_eq!(s.filtered_indices(), vec![0, 1, 2]);
    let _ = s.apply_widget(WidgetEvent::GridClickPhoto(0), now);
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    let _ = s.apply_action(Action::AdjustExposure(0.5), ctx);
    let _ = s.apply_action(Action::ToggleSelect, ctx);
    assert_eq!(s.ingest().unwrap().photos[0].mark, Mark::Unmarked);
    assert!(s.ingest().unwrap().photos[0].edit.is_identity());
    assert_eq!(s.ingest().unwrap().selected_count(), 0);

    // Partial completion: A succeeds, B fails -> B restores to un-ingested view; post-ingest cache enqueued.
    let fx_done = s.adopt_ingest_job_completion(
        Some(1),
        PathBuf::from("/mnt/main"),
        &["dcim/100/a".into(), "dcim/100/b".into()],
        Ok(IngestSummary {
            shoots_touched: vec![PathBuf::from("/mnt/main/2026/2026-12-22-trip")],
            items_copied: 1,
            files_copied: 1,
            bytes_copied: 100,
            skipped_existing: 0,
            trash_skipped: 0,
            renamed: 0,
            manifests_written: 0,
            recorded_outcomes: vec![(
                "fp_a".into(),
                crate::ingest::history::IngestHistoryEntry {
                    disposition: IngestDisposition::Copied,
                    target_shoot: Some(PathBuf::from("/mnt/main/2026/2026-12-22-trip")),
                    resolved_stem: Some("A".into()),
                },
            )],
            errors: vec!["B failed".into()],
        }),
        now,
    );
    assert!(
        fx_done
            .commands
            .iter()
            .any(|c| matches!(c, SessionCommand::EnqueuePostIngestCache { .. }))
    );
    let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, now);
    assert_eq!(s.filtered_indices(), vec![1, 2]); // B restored alongside C

    // Cancelling a queued batch restores its items immediately.
    s.record_ingest_job_enqueued(
        2,
        PathBuf::from("/card"),
        PathBuf::from("/mnt/main"),
        Vec::new(),
        vec!["dcim/100/c".into()],
    );
    s.ingest
        .as_mut()
        .unwrap()
        .in_flight_items
        .insert("dcim/100/c".into(), IngestItemQueueState::Queued);
    assert_eq!(s.filtered_indices(), vec![1]);
    let _ = s.adopt_ingest_job_cancelled(2, &["dcim/100/c".into()], "Cancelled", now);
    assert_eq!(s.filtered_indices(), vec![1, 2]);
}

#[test]
fn non_blocking_navigation_busy_shoots_execute_adoption_and_quit_guards() {
    let now = Instant::now();
    let ctx = SessionCtx::at(now);
    let shoot_a_root = PathBuf::from("/lib/2026/shoot-a");
    let shoot_b_root = PathBuf::from("/lib/2026/shoot-b");
    let shoot_c_root = PathBuf::from("/lib/2026/shoot-c");
    let mut shoot_a = make_shoot(vec![make_photo(
        "A1",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    shoot_a.root = shoot_a_root.clone();
    let mut shoot_b = make_shoot(vec![make_photo(
        "B1",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    shoot_b.root = shoot_b_root.clone();

    let mut cfg = Config::default();
    cfg.library_roots.push(crate::config::LibraryRoot {
        name: "Main".into(),
        path: PathBuf::from("/lib"),
        ingest_default: true,
    });
    let mut s = UiSession::with_shoot(cfg, shoot_a.clone());

    // Start :execute on shoot-a -> shoot-a is read-only and busy.
    s.record_execute_job_enqueued(10, shoot_a_root.clone());
    assert!(s.active_shoot_executing());
    assert_eq!(
        s.busy_shoot_kind(&shoot_a_root),
        Some(BusyShootKind::Executing)
    );
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Unmarked);

    // Switching to shoot-b succeeds non-blockingly!
    let fx_open_b = s.apply_widget(WidgetEvent::SidebarOpenShoot(shoot_b_root.clone()), now);
    assert!(fx_open_b.commands.iter().any(|c| matches!(
        c,
        SessionCommand::OpenTarget { path, .. } if path == &shoot_b_root
    )));
    s.adopt_opened_shoot(shoot_b.clone(), Some(0), false);
    assert!(!s.active_shoot_executing());
    // Marks/edits and queuing :execute on shoot-b all succeed while shoot-a runs.
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
    let fx_exec_b = s.apply_action(Action::Execute, ctx);
    assert!(fx_exec_b.commands.contains(&SessionCommand::StartExecute));
    s.record_execute_job_enqueued(11, shoot_b_root.clone());

    // Attempting to re-open busy shoot-a is refused with a non-blocking status message.
    let fx_open_a = s.apply_widget(WidgetEvent::SidebarOpenShoot(shoot_a_root.clone()), now);
    assert!(fx_open_a.commands.is_empty());
    assert!(s.status_message().is_some_and(|m| m.contains("executing")));

    // Completing shoot-a while viewing shoot-b leaves shoot-b untouched and triggers library scan.
    let fx_done_a = s.adopt_execute_job_completion(
        Some(10),
        ExecuteCompletion::Succeeded {
            shoot: shoot_a,
            summary: ExecuteSummary::default(),
        },
        now,
    );
    assert_eq!(s.shoot().unwrap().root, shoot_b_root);
    assert!(
        fx_done_a
            .commands
            .contains(&SessionCommand::StartLibraryScan)
    );
    assert!(s.active_shoot_executing()); // shoot-b still executing

    // Completing shoot-b while viewing shoot-b adopts updated shoot seamlessly.
    let mut shoot_b_after = shoot_b.clone();
    shoot_b_after.photos[0].mark = Mark::Keep;
    let _ = s.adopt_execute_job_completion(
        Some(11),
        ExecuteCompletion::Succeeded {
            shoot: shoot_b_after,
            summary: ExecuteSummary::default(),
        },
        now,
    );
    assert!(!s.execute_in_flight());
    assert_eq!(s.shoot().unwrap().photos[0].mark, Mark::Keep);

    // Ingest targeting shoot-c greys/refuses shoot-c, allows shoot-b, and blocks Quit.
    s.record_ingest_job_enqueued(
        20,
        PathBuf::from("/card"),
        PathBuf::from("/lib"),
        vec![shoot_c_root.clone()],
        vec!["dcim/100/x".into()],
    );
    assert_eq!(
        s.busy_shoot_kind(&shoot_c_root),
        Some(BusyShootKind::Ingesting)
    );
    let fx_open_c = s.apply_widget(WidgetEvent::SidebarOpenShoot(shoot_c_root), now);
    assert!(fx_open_c.commands.is_empty());
    assert!(s.status_message().is_some_and(|m| m.contains("ingested")));
    let fx_quit_ing = s.apply_action(Action::Quit, ctx);
    assert!(fx_quit_ing.commands.is_empty());

    // Clearing pending writes allows Quit immediately even if a disposable cache job is running.
    let _ = s.adopt_ingest_job_cancelled(20, &["dcim/100/x".into()], "Cancelled", now);
    s.drive_cache_in_flight = Some(PathBuf::from("/lib"));
    let fx_quit_cache = s.apply_action(Action::Quit, ctx);
    assert!(
        fx_quit_cache
            .commands
            .contains(&SessionCommand::CloseWindow)
    );
}

#[test]
fn hud_summaries_auto_fade_clean_cache_stack_writes_and_dismiss_via_escape_or_continue() {
    let t0 = Instant::now();
    let ctx = SessionCtx::at(t0);
    let mut s = UiSession::new(Config::default(), None, Vec::new(), false);

    // Clean cache summaries auto-fade after CACHE_SUMMARY_TTL; failed cache stays.
    let _ = s.adopt_shoot_cache_completion(
        "Caching s1".into(),
        ShootCacheSummary {
            shoots_cached: 1,
            generated: 2,
            reused: 0,
            failed: 0,
            cancelled: false,
        },
        t0,
    );
    let _ = s.adopt_drive_cache_completion(
        Ok(DriveCacheSummary {
            drive_name: "Main".into(),
            root_path: PathBuf::from("/lib"),
            shoots_indexed: 1,
            generated: 1,
            reused: 0,
            failed: 1,
        }),
        t0,
    );
    assert_eq!(s.job_summaries().len(), 2);
    let fx_tick = s.tick(t0 + CACHE_SUMMARY_TTL);
    assert!(fx_tick.repaint);
    assert_eq!(s.job_summaries().len(), 1); // failed drive cache persists

    // Write summaries (Ingest & Execute) stack without auto-fading.
    let _ = s.adopt_ingest_job_completion(
        None,
        PathBuf::from("/lib"),
        &[],
        Ok(IngestSummary::default()),
        t0,
    );
    let _ = s.adopt_execute_job_completion(
        None,
        ExecuteCompletion::Succeeded {
            shoot: make_shoot(Vec::new()),
            summary: ExecuteSummary::default(),
        },
        t0,
    );
    assert_eq!(s.job_summaries().len(), 3);
    let _ = s.tick(t0 + CACHE_SUMMARY_TTL + Duration::from_secs(60));
    assert_eq!(s.job_summaries().len(), 3);

    // Continue browsing dismisses only the targeted ingest summary card.
    let ing_id = s
        .job_summaries()
        .iter()
        .find(|c| matches!(c.payload, JobSummaryPayload::Ingest { .. }))
        .unwrap()
        .id;
    let _ = s.apply_widget(WidgetEvent::IngestContinueBrowsing(ing_id), t0);
    assert_eq!(s.job_summaries().len(), 2);

    // Esc in normal viewport dismisses remaining stacked summaries.
    let fx_esc = s.apply_action(Action::ExitToNormal, ctx);
    assert!(fx_esc.repaint);
    assert!(s.job_summaries().is_empty());
}

fn make_gallery(kind: crate::shoot::GalleryKind, rel: &str, names: &[&str]) -> ReadOnlyGallery {
    ReadOnlyGallery {
        kind,
        rel_path: rel.to_string(),
        abs_path: PathBuf::from(format!("/shoot/{rel}")),
        photos: names
            .iter()
            .map(|name| {
                let mut p = make_photo(
                    name.trim_end_matches(".jpg"),
                    true,
                    Mark::Unmarked,
                    EditParams::default(),
                );
                p.key = name.to_lowercase();
                p.jpeg_path = Some(PathBuf::from(format!("/shoot/{rel}/{name}")));
                p
            })
            .collect(),
    }
}

#[test]
fn gallery_switching_preserves_positions_and_filter_and_escape_stays_inside() {
    use crate::shoot::GalleryKind;

    let shoot = make_shoot(vec![
        make_photo("S1", true, Mark::Keep, EditParams::default()),
        make_photo("S2", true, Mark::Unmarked, EditParams::default()),
        make_photo("S3", true, Mark::Keep, EditParams::default()),
    ]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);
    let ctx = t0();

    let fx = s.adopt_shoot_galleries(
        vec![
            make_gallery(
                GalleryKind::Delivered,
                "delivered/juliana/HIGHRES",
                &["001.jpg", "002.jpg", "003.jpg"],
            ),
            make_gallery(
                GalleryKind::Exported,
                "exported/social",
                &["a.jpg", "b.jpg"],
            ),
        ],
        None,
    );
    assert!(fx.is_empty());
    assert!(!s.is_gallery_open());

    // Filter Shoot to Kept and move to S3.
    let _ = s.apply_action(Action::SetFilter(Filter::Kept), ctx);
    let _ = s.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "S3");

    // Cycle Next into delivered/juliana/HIGHRES and advance to 002.jpg.
    let _ = s.apply_action(Action::SwitchGallery(GalleryTarget::Next), ctx);
    assert_eq!(
        s.active_gallery_rel_path(),
        Some("delivered/juliana/HIGHRES")
    );
    assert!(s.is_view_read_only());
    assert_eq!(s.filtered_indices(), vec![0, 1, 2]);
    let _ = s.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(s.active_photo().unwrap().key, "002.jpg");

    // Escape stays inside the gallery.
    let _ = s.apply_action(Action::ExitToNormal, ctx);
    assert_eq!(
        s.active_gallery_rel_path(),
        Some("delivered/juliana/HIGHRES")
    );

    // Filter changes are rejected without altering the Shoot's Kept filter.
    let _ = s.apply_action(Action::SetFilter(Filter::Rejected), ctx);
    assert_eq!(s.filter(), Filter::Kept);

    // Cycle Next -> exported/social, then Prev -> delivered/juliana/HIGHRES (remembers 002.jpg).
    let _ = s.apply_action(Action::SwitchGallery(GalleryTarget::Next), ctx);
    assert_eq!(s.active_gallery_rel_path(), Some("exported/social"));
    let _ = s.apply_action(Action::MoveNext(1), ctx);
    assert_eq!(s.active_photo().unwrap().key, "b.jpg");

    let _ = s.apply_action(Action::SwitchGallery(GalleryTarget::Prev), ctx);
    assert_eq!(s.active_photo().unwrap().key, "002.jpg");

    // Named match (suffix + substring) and return to Shoot preserving Kept + S3.
    let _ = s.apply_action(
        Action::SwitchGallery(GalleryTarget::Named("social".into())),
        ctx,
    );
    assert_eq!(s.active_gallery_rel_path(), Some("exported/social"));
    assert_eq!(s.active_photo().unwrap().key, "b.jpg");

    let _ = s.apply_widget(WidgetEvent::SelectShootView, ctx.now);
    assert!(!s.is_gallery_open());
    assert_eq!(s.filter(), Filter::Kept);
    assert_eq!(s.active_photo().unwrap().stem, "S3");
}

#[test]
fn gallery_blocks_all_mutations_and_supports_lazy_exif_without_dirtying_manifest() {
    use crate::shoot::GalleryKind;

    let shoot = make_shoot(vec![make_photo(
        "OWN",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut s = UiSession::with_shoot(Config::default(), shoot);
    let ctx = t0();
    let _ = s.adopt_shoot_galleries(
        vec![make_gallery(
            GalleryKind::Delivered,
            "delivered/anna",
            &["001.jpg", "002.jpg"],
        )],
        None,
    );
    let _ = s.apply_widget(WidgetEvent::SelectGallery("delivered/anna".into()), ctx.now);
    assert!(s.is_gallery_open());

    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    let _ = s.apply_action(Action::EnterCrop, ctx);
    assert_eq!(s.mode(), Mode::Normal);
    let _ = s.apply_action(Action::AdjustExposure(0.5), ctx);
    let _ = s.apply_action(Action::RotateCw, ctx);
    let _ = s.apply_action(Action::AutoLevels, ctx);
    let _ = s.apply_auto_levels(Some((10, 240)), ctx.now);
    let _ = s.apply_widget(
        WidgetEvent::SetEdit(EditParams {
            exposure_ev: 1.0,
            ..Default::default()
        }),
        ctx.now,
    );
    let exec_fx = s.apply_action(Action::Execute, ctx);
    assert!(exec_fx.commands.is_empty());
    assert!(s.active_photo().unwrap().edit.is_identity());
    assert_eq!(s.active_photo().unwrap().mark, Mark::Unmarked);
    assert!(!s.shoot().unwrap().manifest_dirty);
    assert!(s.take_dirty_manifest().is_none());

    // Lazy EXIF hydrates only the gallery item using a namespaced key.
    let (ns_key, _path) = s.take_active_exif_request().unwrap();
    assert!(ns_key.starts_with("gallery:delivered/anna\0"));
    assert!(s.take_active_exif_request().is_none());
    s.apply_active_exif(
        &ns_key,
        ExifHeader {
            orientation: 1,
            capture_time: None,
            gps: None,
            summary: ExifSummary {
                make: Some("FUJIFILM".into()),
                ..Default::default()
            },
        },
    );
    assert_eq!(
        s.active_photo().unwrap().exif.make.as_deref(),
        Some("FUJIFILM")
    );
    assert!(!s.shoot().unwrap().manifest_dirty);
}

#[test]
fn gallery_auto_opens_delivered_only_shoot_and_refreshes_cleanly() {
    use crate::shoot::GalleryKind;

    let mut s = UiSession::with_shoot(Config::default(), make_shoot(Vec::new()));
    let fx = s.adopt_shoot_galleries(
        vec![
            make_gallery(
                GalleryKind::Delivered,
                "delivered/juliana/HIGHRES",
                &["001.jpg", "002.jpg", "003.jpg"],
            ),
            make_gallery(GalleryKind::Exported, "exported/social", &["001.jpg"]),
        ],
        None,
    );
    assert!(fx.repaint);
    assert_eq!(
        s.active_gallery_rel_path(),
        Some("delivered/juliana/HIGHRES")
    );
    let _ = s.apply_action(Action::MoveNext(2), t0());
    assert_eq!(s.active_idx(), Some(2));

    // Refresh shrinking gallery clamps index cleanly.
    let _ = s.refresh_shoot_galleries(vec![make_gallery(
        GalleryKind::Delivered,
        "delivered/juliana/HIGHRES",
        &["001.jpg"],
    )]);
    assert_eq!(s.active_idx(), Some(0));

    // Refresh removing active gallery returns to Shoot view.
    let fx_gone = s.refresh_shoot_galleries(Vec::new());
    assert!(fx_gone.repaint);
    assert!(!s.is_gallery_open());

    // Direct initial target jump matches prefix and exact target file.
    let fx_jump = s.adopt_shoot_galleries(
        vec![make_gallery(
            GalleryKind::Delivered,
            "delivered/juliana/HIGHRES",
            &["001.jpg", "002.jpg"],
        )],
        Some((
            "delivered/juliana",
            Some(Path::new("/shoot/delivered/juliana/HIGHRES/002.jpg")),
        )),
    );
    assert!(fx_jump.repaint);
    assert_eq!(
        s.active_gallery_rel_path(),
        Some("delivered/juliana/HIGHRES")
    );
    assert_eq!(s.active_photo().unwrap().key, "002.jpg");
}

#[test]
fn variant_commands_shared_mark_auto_advance_and_guards() {
    let shoot = make_shoot(vec![
        make_photo(
            "A",
            true,
            Mark::Unmarked,
            EditParams {
                exposure_ev: 0.4,
                ..Default::default()
            },
        ),
        make_photo("B", false, Mark::Unmarked, EditParams::default()),
    ]);
    let mut cfg = Config::default();
    cfg.ux.auto_advance_on_mark = true;
    let mut s = UiSession::with_shoot(cfg, shoot);
    let ctx = t0();

    // Duplicate clones edits and focuses _01.
    let _ = s.apply_action(Action::Variant(VariantAction::Duplicate), ctx);
    assert_eq!(s.active_idx(), Some(1));
    assert_eq!(s.active_photo().unwrap().variant_id, Some(1));
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.4).abs() < 1e-4);

    // Editing _01 does not change Primary A.
    let _ = s.apply_action(Action::AdjustExposure(0.3), ctx);
    assert!((s.shoot().unwrap().photos[0].edit.exposure_ev - 0.4).abs() < 1e-4);
    assert!((s.shoot().unwrap().photos[1].edit.exposure_ev - 0.7).abs() < 1e-4);

    // Original starts unedited and focuses _02.
    let _ = s.apply_action(Action::Variant(VariantAction::NewFromOriginal), ctx);
    assert_eq!(s.active_idx(), Some(2));
    assert_eq!(s.active_photo().unwrap().variant_id, Some(2));
    assert!(s.active_photo().unwrap().edit.is_identity());

    // Marking Primary A propagates to all siblings and auto-advances past _01 and _02 straight to B!
    let _ = s.apply_action(Action::JumpFirst, ctx);
    assert_eq!(s.active_idx(), Some(0));
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(s.shoot().unwrap().photos[0].mark, Mark::Keep);
    assert_eq!(s.shoot().unwrap().photos[1].mark, Mark::Keep);
    assert_eq!(s.shoot().unwrap().photos[2].mark, Mark::Keep);
    assert_eq!(s.active_photo().unwrap().stem, "B");

    // RAW-only photo B rejects variant creation.
    let _ = s.apply_action(Action::Variant(VariantAction::Duplicate), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 4);
    assert!(s.status_message().unwrap_or("").contains("RAW-only"));

    // Primary delete is refused; Variant delete succeeds.
    let _ = s.apply_action(Action::JumpFirst, ctx);
    let _ = s.apply_action(Action::Variant(VariantAction::Delete), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 4);
    assert!(
        s.status_message()
            .unwrap_or("")
            .contains("Primary photo cannot be deleted")
    );
    let _ = s.apply_action(Action::MoveNext(1), ctx);
    let _ = s.apply_action(Action::Variant(VariantAction::Delete), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 3);
    assert_eq!(s.active_idx(), Some(0));

    // Lazy EXIF on Primary propagates to sibling Variant without re-requesting.
    let (exif_key, _path) = s.take_active_exif_request().unwrap();
    assert_eq!(exif_key, "a");
    s.apply_active_exif(
        &exif_key,
        ExifHeader {
            orientation: 1,
            capture_time: None,
            gps: None,
            summary: ExifSummary {
                make: Some("FUJIFILM".into()),
                ..Default::default()
            },
        },
    );
    assert_eq!(
        s.shoot().unwrap().photos[1].exif.make.as_deref(),
        Some("FUJIFILM")
    );
    let _ = s.apply_action(Action::MoveNext(1), ctx);
    assert!(s.take_active_exif_request().is_none());

    // Read-Only Gallery blocks variant creation/deletion.
    let _ = s.adopt_shoot_galleries(
        vec![make_gallery(
            crate::shoot::GalleryKind::Delivered,
            "delivered/juliana",
            &["001.jpg"],
        )],
        None,
    );
    let _ = s.apply_action(Action::SwitchGallery(GalleryTarget::Next), ctx);
    let _ = s.apply_action(Action::Variant(VariantAction::Duplicate), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 3);
}

#[test]
fn undo_redo_marks_shared_variants_filter_relaxation_and_counts() {
    let t0 = Instant::now();
    let ctx = SessionCtx::at(t0);
    let shoot = make_shoot(vec![
        make_photo("DSCF0001", true, Mark::Unmarked, EditParams::default()),
        make_photo("DSCF0002", true, Mark::Unmarked, EditParams::default()),
        make_photo("DSCF0003", true, Mark::Unmarked, EditParams::default()),
    ]);
    let mut cfg = Config::default();
    cfg.ux.auto_advance_on_mark = true;
    let mut s = UiSession::with_shoot(cfg, shoot);

    // Duplicate DSCF0001 so it has a Variant (_01) sharing its Mark.
    let _ = s.apply_action(Action::Variant(VariantAction::Duplicate), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 4);
    assert!(s.can_undo());
    assert!(!s.can_redo());

    // Mark Primary DSCF0001 Keep (propagates to _01 and auto-advances to DSCF0002).
    let _ = s.apply_action(Action::JumpFirst, ctx);
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(s.shoot().unwrap().photos[0].mark, Mark::Keep);
    assert_eq!(s.shoot().unwrap().photos[1].mark, Mark::Keep);
    assert_eq!(s.active_photo().unwrap().stem, "DSCF0002");

    // Filter to Kept (DSCF0001 + _01 visible, DSCF0002 hidden -> jumps to DSCF0001).
    let _ = s.apply_action(Action::SetFilter(Filter::Kept), ctx);
    assert_eq!(s.active_photo().unwrap().stem, "DSCF0001");

    // Undoing Mark Keep restores Unmarked on both Primary & Variant and relaxes Kept -> All!
    let _ = s.apply_action(Action::Undo(1), ctx);
    assert_eq!(s.shoot().unwrap().photos[0].mark, Mark::Unmarked);
    assert_eq!(s.shoot().unwrap().photos[1].mark, Mark::Unmarked);
    assert_eq!(s.active_photo().unwrap().stem, "DSCF0001");
    assert_eq!(s.filter(), Filter::All);
    assert!(
        s.status_message()
            .unwrap_or("")
            .contains("Undid: Mark Keep (DSCF0001)")
    );

    // Keep Filter when restored item still matches it (All stays All, or Unhandled stays Unhandled).
    let _ = s.apply_action(Action::SetFilter(Filter::Unhandled), ctx);
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    let _ = s.apply_action(Action::SetFilter(Filter::Kept), ctx);
    let _ = s.apply_action(Action::Undo(1), ctx);
    assert_eq!(s.filter(), Filter::All);

    // Redo restores Keep and focuses DSCF0001.
    let _ = s.apply_action(Action::Redo(1), ctx);
    assert_eq!(s.shoot().unwrap().photos[0].mark, Mark::Keep);
    assert_eq!(s.shoot().unwrap().photos[1].mark, Mark::Keep);
    assert!(
        s.status_message()
            .unwrap_or("")
            .contains("Redid: Mark Keep (DSCF0001)")
    );

    // Filter to Kept, undo Variant duplicate? First mark DSCF0002 Keep so Kept keeps DSCF0002 too.
    let _ = s.apply_action(Action::MoveNext(1), ctx);
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    let _ = s.apply_action(Action::SetMark(Mark::Reject), ctx);
    let _ = s.apply_action(Action::Undo(2), ctx);
    assert_eq!(s.shoot().unwrap().photos[2].mark, Mark::Unmarked);
    assert!(
        s.status_message()
            .unwrap_or("")
            .contains("Undid 2 changes (last:")
    );
    let _ = s.apply_action(Action::Redo(2), ctx);
    assert_eq!(s.shoot().unwrap().photos[2].mark, Mark::Reject);
    assert!(
        s.status_message()
            .unwrap_or("")
            .contains("Redid 2 changes (last:")
    );

    // Empty redo reports concise message.
    let _ = s.apply_action(Action::Redo(1), ctx);
    assert_eq!(s.status_message(), Some("Nothing to redo"));
}

#[test]
fn undo_redo_edit_coalescing_drag_seal_fingerprints_and_crop_mode() {
    use crate::shoot::manifest::ExportRecord;

    let t0 = Instant::now();
    let mut p = make_photo("IMG1", true, Mark::Keep, EditParams::default());
    p.physical_folder = FolderSlot::Selected;
    p.last_executed_folder = Some(FolderSlot::Selected);
    p.exports.insert(
        "social".to_string(),
        ExportRecord {
            filename: "IMG1.jpg".to_string(),
            fingerprint: "fp-orig".to_string(),
        },
    );
    let p2 = make_photo("IMG2", true, Mark::Unmarked, EditParams::default());
    let mut s = UiSession::with_shoot(Config::default(), make_shoot(vec![p, p2]));

    // Rapid exposure tweaks within 500 ms coalesce into 1 entry.
    let _ = s.apply_action(Action::AdjustExposure(0.1), SessionCtx::at(t0));
    let _ = s.apply_action(
        Action::AdjustExposure(0.2),
        SessionCtx::at(t0 + Duration::from_millis(200)),
    );
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.3).abs() < 1e-4);
    assert_eq!(s.active_photo().unwrap().exports["social"].fingerprint, "");

    // After 600 ms, another exposure tweak starts a new entry.
    let _ = s.apply_action(
        Action::AdjustExposure(0.2),
        SessionCtx::at(t0 + Duration::from_millis(800)),
    );
    // Simulate auto-save flushing .iv.json; undo history must survive and re-dirty manifest!
    let _ = s.take_dirty_manifest().unwrap();
    let root = s.shoot().unwrap().root.clone();
    s.record_manifest_save_result(&root, Ok(()), t0 + Duration::from_millis(1200));
    assert!(!s.shoot().unwrap().manifest_dirty);

    let _ = s.apply_action(
        Action::Undo(1),
        SessionCtx::at(t0 + Duration::from_millis(1300)),
    );
    assert!(s.shoot().unwrap().manifest_dirty);
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.3).abs() < 1e-4);

    // Undoing the first coalesced entry restores 0.0 AND original export fingerprint!
    let _ = s.apply_action(
        Action::Undo(1),
        SessionCtx::at(t0 + Duration::from_millis(1400)),
    );
    assert!((s.active_photo().unwrap().edit.exposure_ev - 0.0).abs() < 1e-4);
    assert_eq!(
        s.active_photo().unwrap().exports["social"].fingerprint,
        "fp-orig"
    );

    // Drag edits coalesce across >500ms until EndEditDrag seals them.
    let e1 = EditParams {
        straighten_deg: 1.0,
        ..Default::default()
    };
    let mut e2 = e1;
    e2.straighten_deg = 2.5;
    let _ = s.apply_widget(WidgetEvent::SetEdit(e1), t0 + Duration::from_secs(2));
    let _ = s.apply_widget(WidgetEvent::SetEdit(e2), t0 + Duration::from_secs(4));
    let _ = s.apply_widget(WidgetEvent::EndEditDrag, t0 + Duration::from_secs(4));

    // Dragging back to identity pops no-op entry cleanly.
    let mut e3 = e2;
    e3.straighten_deg = 4.0;
    let _ = s.apply_widget(WidgetEvent::SetEdit(e3), t0 + Duration::from_secs(5));
    let _ = s.apply_widget(WidgetEvent::SetEdit(e2), t0 + Duration::from_secs(5));
    let _ = s.apply_widget(WidgetEvent::EndEditDrag, t0 + Duration::from_secs(5));
    let _ = s.apply_action(Action::Undo(1), SessionCtx::at(t0 + Duration::from_secs(5)));
    assert!((s.active_photo().unwrap().edit.straighten_deg - 0.0).abs() < 1e-4);

    // Discrete edits (RotateCw) never coalesce.
    let _ = s.apply_action(
        Action::RotateCw,
        SessionCtx::at(t0 + Duration::from_secs(6)),
    );
    let _ = s.apply_action(
        Action::RotateCw,
        SessionCtx::at(t0 + Duration::from_secs(6)),
    );
    let _ = s.apply_action(Action::Undo(1), SessionCtx::at(t0 + Duration::from_secs(6)));
    assert_eq!(s.active_photo().unwrap().edit.rotate_90, 1);

    // Crop mode stays active when undoing/redoing an edit on the same photo,
    // and exits when undo jumps to another photo.
    let _ = s.apply_action(
        Action::MoveNext(1),
        SessionCtx::at(t0 + Duration::from_secs(7)),
    );
    let _ = s.apply_action(
        Action::EnterCrop,
        SessionCtx::at(t0 + Duration::from_secs(7)),
    );
    assert_eq!(s.mode(), Mode::Crop);
    let _ = s.apply_action(
        Action::AdjustStraighten(1.5),
        SessionCtx::at(t0 + Duration::from_secs(7)),
    );
    let _ = s.apply_action(Action::Undo(1), SessionCtx::at(t0 + Duration::from_secs(7)));
    assert_eq!(s.mode(), Mode::Crop);
    let _ = s.apply_action(Action::Undo(1), SessionCtx::at(t0 + Duration::from_secs(7)));
    assert_eq!(s.active_photo().unwrap().stem, "IMG1");
    assert_eq!(s.mode(), Mode::Normal);
}

#[test]
fn undo_redo_variant_delete_restores_position_and_only_new_stale_exports() {
    use crate::shoot::manifest::ExportRecord;

    let t0 = Instant::now();
    let ctx = SessionCtx::at(t0);
    let mut shoot = make_shoot(vec![
        make_photo("IMG1", true, Mark::Keep, EditParams::default()),
        make_photo("IMG2", true, Mark::Unmarked, EditParams::default()),
    ]);
    shoot
        .stale_exports_to_clean
        .push(("social".to_string(), "PRE_EXISTING.jpg".to_string()));
    let mut s = UiSession::with_shoot(Config::default(), shoot);

    // Create a variant and give it a tracked export.
    let _ = s.apply_action(Action::Variant(VariantAction::Duplicate), ctx);
    assert_eq!(s.active_idx(), Some(1));
    s.shoot.as_mut().unwrap().photos[1].exports.insert(
        "social".to_string(),
        ExportRecord {
            filename: "IMG1_01.jpg".to_string(),
            fingerprint: "fp1".to_string(),
        },
    );

    // Delete the variant -> queues IMG1_01.jpg while preserving PRE_EXISTING.jpg.
    let _ = s.apply_action(Action::Variant(VariantAction::Delete), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 2);
    assert_eq!(
        s.shoot().unwrap().stale_exports_to_clean,
        vec![
            ("social".to_string(), "PRE_EXISTING.jpg".to_string()),
            ("social".to_string(), "IMG1_01.jpg".to_string()),
        ]
    );

    // Undo Delete -> reinserts IMG1_01 at index 1 and removes only IMG1_01.jpg from stale queue!
    let _ = s.apply_action(Action::Undo(1), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 3);
    assert_eq!(s.shoot().unwrap().photos[1].variant_id, Some(1));
    assert_eq!(s.active_idx(), Some(1));
    assert_eq!(
        s.shoot().unwrap().stale_exports_to_clean,
        vec![("social".to_string(), "PRE_EXISTING.jpg".to_string())]
    );

    // Redo Delete -> removes it again and re-queues IMG1_01.jpg.
    let _ = s.apply_action(Action::Redo(1), ctx);
    assert_eq!(s.shoot().unwrap().photos.len(), 2);
    assert_eq!(
        s.shoot().unwrap().stale_exports_to_clean,
        vec![
            ("social".to_string(), "PRE_EXISTING.jpg".to_string()),
            ("social".to_string(), "IMG1_01.jpg".to_string()),
        ]
    );
}

#[test]
fn undo_redo_boundaries_guards_and_ingest_history() {
    use crate::ingest::history::IngestDisposition;

    let t0 = Instant::now();
    let ctx = SessionCtx::at(t0);
    let shoot = make_shoot(vec![make_photo(
        "IMG1",
        true,
        Mark::Unmarked,
        EditParams::default(),
    )]);
    let mut s = UiSession::with_shoot(Config::default(), shoot.clone());

    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert!(s.can_undo());

    // Reload clears history when shoot_reloaded is true.
    let _ = s.apply_reload_result(None, Some(Ok(shoot.clone())), t0);
    assert!(!s.can_undo());

    // Execute completion clears history.
    let _ = s.apply_action(Action::SetMark(Mark::Reject), ctx);
    assert!(s.can_undo());
    let _ = s.adopt_execute_job_completion(
        None,
        ExecuteCompletion::Succeeded {
            shoot: shoot.clone(),
            summary: ExecuteSummary::default(),
        },
        t0,
    );
    assert!(!s.can_undo());

    // Opening another shoot clears history.
    let _ = s.apply_action(Action::SetMark(Mark::Trash), ctx);
    assert!(s.can_undo());
    let _ = s.adopt_opened_shoot(shoot.clone(), Some(0), false);
    assert!(!s.can_undo());

    // In-flight execute blocks undo/redo.
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    s.record_execute_job_enqueued(42, shoot.root.clone());
    assert!(!s.can_undo());
    let _ = s.apply_action(Action::Undo(1), ctx);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
    let _ = s.adopt_execute_job_completion(
        Some(42),
        ExecuteCompletion::Failed {
            shoot: shoot.clone(),
            error: "unmounted".into(),
            root_accessible: false,
        },
        t0,
    );
    assert!(s.can_undo());

    // Reconciled execute failure replacing active Shoot clears history cleanly.
    s.record_execute_job_enqueued(43, shoot.root.clone());
    let _ = s.adopt_execute_job_completion(
        Some(43),
        ExecuteCompletion::Failed {
            shoot: shoot.clone(),
            error: "boom".into(),
            root_accessible: true,
        },
        t0,
    );
    assert!(!s.can_undo());

    // Ingest undo/redo restores prev_ingest_disposition and clears on close.
    use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

    let card = PathBuf::from("/card");
    let _ = s.apply_action(Action::OpenIngest(Some(card.clone())), ctx);
    let scan = IngestScan {
        source_root: Some(card.clone()),
        source_label: "CARD".into(),
        items: vec![IngestItem {
            id: "dcim/100/card1".into(),
            rel_dir: PathBuf::from("DCIM/100"),
            stem: "CARD1".into(),
            jpeg: Some(IngestFileRef {
                path: card.join("DCIM/100/CARD1.JPG"),
                file_name: "CARD1.JPG".into(),
                size_bytes: 10,
                mtime: None,
                mtp_handle: None,
            }),
            raw: None,
            capture_time: None,
            date_source: IngestDateSource::FileMtime,
            exif: ExifSummary::default(),
            total_bytes: 10,
            fingerprint: "fp-card1".into(),
        }],
        video_count: 0,
        video_examples: Vec::new(),
        mtp_storages: Vec::new(),
        active_mtp_storage_id: None,
    };
    let mut handled = BTreeMap::new();
    handled.insert("dcim/100/card1".into(), IngestDisposition::Copied);
    let _ = s.adopt_ingest_scan(&card, Ok(scan), Vec::new(), handled, t0);
    let _ = s.apply_widget(WidgetEvent::IngestToggleShowHandled, t0);
    assert_eq!(s.active_idx(), Some(0));

    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Keep);
    assert!(
        !s.ingest()
            .unwrap()
            .handled_dispositions
            .contains_key("dcim/100/card1")
    );
    let _ = s.apply_action(Action::Undo(1), ctx);
    assert_eq!(s.active_photo().unwrap().mark, Mark::Unmarked);
    assert_eq!(
        s.ingest()
            .unwrap()
            .handled_dispositions
            .get("dcim/100/card1")
            .copied(),
        Some(IngestDisposition::Copied)
    );
    let _ = s.apply_widget(WidgetEvent::IngestClose, t0);
    assert!(!s.ingest_open());
    assert_eq!(s.ingest_history.undo_len(), 0);
}

#[test]
fn mtp_ingest_session_handles_busy_gvfs_retry_storage_switch_discard_and_lazy_exif() {
    use crate::ingest::mtp::MtpStorageInfo;
    use crate::ingest::{IngestDateSource, IngestFileRef, IngestItem};

    let t0 = Instant::now();
    let ctx = SessionCtx::at(t0);
    let mut s = UiSession::new(Config::default(), None, Vec::new(), false);

    // Open bare "mtp" shorthand.
    let fx_open = s.apply_action(Action::OpenIngest(Some(PathBuf::from("mtp"))), ctx);
    assert!(fx_open.commands.iter().any(|c| matches!(
        c,
        SessionCommand::OpenIngest { path: Some(p) } if p == &PathBuf::from("mtp")
    )));

    // Simulate GVFS busy error against canonical mtp://GR4-0001 URI.
    let uri = PathBuf::from("mtp://GR4-0001");
    let _ = s.adopt_ingest_scan_busy(
        &uri,
        "RICOH GR IV Monochrome is mounted by GVFS".into(),
        vec!["mtp://RICOH_GR_IV_001/".into()],
        t0,
    );
    assert!(s.ingest().unwrap().scan_busy);
    assert_eq!(
        s.ingest().unwrap().source_path.as_deref(),
        Some(uri.as_path())
    );
    assert_eq!(
        s.ingest().unwrap().scan_busy_gvfs_uris,
        vec!["mtp://RICOH_GR_IV_001/"]
    );

    // Release GVFS & retry emits the expected command and clears busy state.
    let fx_retry = s.apply_widget(WidgetEvent::IngestReleaseGvfsAndRetry, t0);
    assert!(
        fx_retry
            .commands
            .contains(&SessionCommand::ReleaseGvfsAndRetryIngest {
                source_path: uri.clone(),
                gvfs_uris: vec!["mtp://RICOH_GR_IV_001/".into()],
            })
    );
    assert!(!s.ingest().unwrap().scan_busy);
    assert!(s.ingest().unwrap().scanning);

    // Adopt dual-storage scan (Internal Memory + microSD).
    let storages = vec![
        MtpStorageInfo {
            id: 1,
            label: "Internal Memory".into(),
            free_bytes: 40_000,
            total_bytes: 53_000,
            has_dcim: true,
        },
        MtpStorageInfo {
            id: 2,
            label: "microSD".into(),
            free_bytes: 100_000,
            total_bytes: 128_000,
            has_dcim: true,
        },
    ];
    let scan = IngestScan {
        source_label: "RICOH GR IV Monochrome (Internal Memory)".into(),
        source_root: Some(uri.clone()),
        items: vec![IngestItem {
            id: "dcim/100ricoh/r0000001".into(),
            rel_dir: PathBuf::from("DCIM/100RICOH"),
            stem: "R0000001".into(),
            jpeg: Some(IngestFileRef {
                path: PathBuf::from("/tmp/cache/101_R0000001.JPG"),
                file_name: "R0000001.JPG".into(),
                size_bytes: 123,
                mtime: None,
                mtp_handle: Some(101),
            }),
            raw: None,
            capture_time: None,
            date_source: IngestDateSource::Unknown,
            exif: ExifSummary::default(),
            total_bytes: 123,
            fingerprint: "fp-mtp-1".into(),
        }],
        video_count: 0,
        video_examples: Vec::new(),
        mtp_storages: storages,
        active_mtp_storage_id: Some(1),
    };
    let _ = s.adopt_ingest_scan(&uri, Ok(scan), Vec::new(), BTreeMap::new(), t0);
    assert!(s.ingest().unwrap().is_mtp);
    assert_eq!(s.ingest().unwrap().active_mtp_storage_id, Some(1));
    assert_eq!(s.ingest().unwrap().mtp_storages.len(), 2);

    // Lazy EXIF hydration updates photo.exif without dirtying unexecuted state.
    s.apply_ingest_exif(
        "dcim/100ricoh/r0000001",
        ExifHeader {
            orientation: 1,
            capture_time: None,
            gps: None,
            summary: ExifSummary {
                make: Some("RICOH".into()),
                ..Default::default()
            },
        },
    );
    assert_eq!(
        s.active_photo().unwrap().exif.make.as_deref(),
        Some("RICOH")
    );
    assert!(!s.ingest_has_unexecuted_changes());

    // Pre-ingest mark + switching storage triggers discard guard; cancel preserves work.
    let _ = s.apply_action(Action::SetMark(Mark::Keep), ctx);
    assert!(s.can_undo());
    let fx_switch = s.apply_widget(WidgetEvent::IngestSelectMtpStorage(2), t0);
    assert!(fx_switch.commands.is_empty());
    assert_eq!(
        s.ingest().unwrap().pending_discard,
        Some(PendingIngestDiscard::SwitchMtpStorage(2))
    );
    let _ = s.apply_widget(WidgetEvent::IngestCancelDiscard, t0);
    assert_eq!(s.ingest().unwrap().active_mtp_storage_id, Some(1));
    assert!(s.can_undo());

    // Confirming discard clears history and emits ScanMtpStorage(2).
    let _ = s.apply_widget(WidgetEvent::IngestSelectMtpStorage(2), t0);
    let fx_confirm = s.apply_widget(WidgetEvent::IngestConfirmDiscard, t0);
    assert!(
        fx_confirm
            .commands
            .contains(&SessionCommand::ScanMtpStorage {
                source_path: uri,
                storage_id: 2,
            })
    );
    assert_eq!(s.ingest().unwrap().active_mtp_storage_id, Some(2));
    assert!(!s.can_undo());
}
