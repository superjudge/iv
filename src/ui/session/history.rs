use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::ingest::history::IngestDisposition;
use crate::model::{EditParams, Mark};
use crate::shoot::PhotoItem;

pub(super) const UNDO_HISTORY_LIMIT: usize = 200;
pub(super) const UNDO_COALESCE_WINDOW: Duration = Duration::from_millis(500);

/// Key determining whether consecutive edit mutations may coalesce into a single undo entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CoalesceKey {
    Exposure,
    Straighten,
    BlackPoint,
    WhitePoint,
    DragEdit,
}

/// Human-readable label for a photo (e.g. `DSCF0001` or `DSCF0001_01` for a **Variant**).
pub(super) fn photo_label(photo: &PhotoItem) -> String {
    photo.export_stem()
}

pub(super) fn mark_label(mark: Mark) -> &'static str {
    match mark {
        Mark::Unmarked => "Unmark",
        Mark::Keep => "Keep",
        Mark::Reject => "Reject",
        Mark::Trash => "Trash",
    }
}

/// Reversible staged mutation recorded in `UiSession`'s chronological undo/redo timeline.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum UndoOp {
    Mark {
        photo_key: String,
        label: String,
        before: Mark,
        after: Mark,
        /// For **Ingest**: prior disposition removed from `handled_dispositions`, if any.
        prev_ingest_disposition: Option<IngestDisposition>,
    },
    Edit {
        photo_key: String,
        label: String,
        action_name: &'static str,
        before: EditParams,
        after: EditParams,
        /// For **Shoot**: prior export fingerprints cleared by `Shoot::set_edit`.
        before_fingerprints: Vec<(String, String)>,
        /// For **Ingest**: prior disposition removed from `handled_dispositions`, if any.
        prev_ingest_disposition: Option<IngestDisposition>,
    },
    CreateVariant {
        photo_key: String,
        label: String,
        item: Box<PhotoItem>,
        insert_idx: usize,
        prev_focus_key: String,
    },
    DeleteVariant {
        photo_key: String,
        label: String,
        item: Box<PhotoItem>,
        removed_idx: usize,
        fallback_focus_key: String,
        /// Newly queued `(preset, filename)` pairs added to `Shoot::stale_exports_to_clean`.
        queued_stale_exports: Vec<(String, String)>,
    },
}

impl UndoOp {
    pub(super) fn photo_key(&self) -> &str {
        match self {
            UndoOp::Mark { photo_key, .. }
            | UndoOp::Edit { photo_key, .. }
            | UndoOp::CreateVariant { photo_key, .. }
            | UndoOp::DeleteVariant { photo_key, .. } => photo_key,
        }
    }

    pub(super) fn describe(&self) -> String {
        match self {
            UndoOp::Mark { label, after, .. } => {
                format!("Mark {} ({label})", mark_label(*after))
            }
            UndoOp::Edit {
                label, action_name, ..
            } => format!("{action_name} ({label})"),
            UndoOp::CreateVariant { label, .. } => format!("New variant ({label})"),
            UndoOp::DeleteVariant { label, .. } => format!("Delete variant ({label})"),
        }
    }

    fn is_noop(&self) -> bool {
        match self {
            UndoOp::Mark {
                before,
                after,
                prev_ingest_disposition,
                ..
            } => before == after && prev_ingest_disposition.is_none(),
            UndoOp::Edit {
                before,
                after,
                prev_ingest_disposition,
                ..
            } => before == after && prev_ingest_disposition.is_none(),
            UndoOp::CreateVariant { .. } | UndoOp::DeleteVariant { .. } => false,
        }
    }
}

/// One entry in [`UndoHistory`] with optional coalescing metadata.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct UndoEntry {
    pub(super) op: UndoOp,
    pub(super) coalesce_key: Option<CoalesceKey>,
    pub(super) recorded_at: Instant,
    pub(super) sealed: bool,
}

/// Bounded chronological undo/redo stack with drag and rapid-burst coalescing.
#[derive(Debug, Default)]
pub(super) struct UndoHistory {
    undo: VecDeque<UndoEntry>,
    redo: Vec<UndoEntry>,
}

impl UndoHistory {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
    }

    pub(super) fn undo_len(&self) -> usize {
        self.undo.len()
    }

    pub(super) fn redo_len(&self) -> usize {
        self.redo.len()
    }

    pub(super) fn seal_top(&mut self) {
        if let Some(top) = self.undo.back_mut() {
            top.sealed = true;
        }
    }

    pub(super) fn push(&mut self, op: UndoOp, coalesce_key: Option<CoalesceKey>, now: Instant) {
        self.redo.clear();

        let can_coalesce = coalesce_key.is_some()
            && self.undo.back().is_some_and(|top| {
                if top.sealed || top.coalesce_key != coalesce_key {
                    return false;
                }
                if top.op.photo_key() != op.photo_key() {
                    return false;
                }
                if !matches!((&top.op, &op), (UndoOp::Edit { .. }, UndoOp::Edit { .. })) {
                    return false;
                }
                if coalesce_key == Some(CoalesceKey::DragEdit) {
                    true
                } else {
                    now.saturating_duration_since(top.recorded_at) < UNDO_COALESCE_WINDOW
                }
            });

        if can_coalesce
            && let (
                Some(top),
                UndoOp::Edit {
                    after,
                    prev_ingest_disposition,
                    ..
                },
            ) = (self.undo.back_mut(), &op)
            && let UndoOp::Edit {
                after: top_after,
                prev_ingest_disposition: top_prev_disp,
                ..
            } = &mut top.op
        {
            *top_after = *after;
            if top_prev_disp.is_none() && prev_ingest_disposition.is_some() {
                *top_prev_disp = *prev_ingest_disposition;
            }
            top.recorded_at = now;
            if top.op.is_noop() {
                self.undo.pop_back();
            }
            return;
        }

        if op.is_noop() {
            return;
        }

        if let Some(top) = self.undo.back_mut() {
            top.sealed = true;
        }
        self.undo.push_back(UndoEntry {
            op,
            coalesce_key,
            recorded_at: now,
            sealed: coalesce_key.is_none(),
        });
        while self.undo.len() > UNDO_HISTORY_LIMIT {
            self.undo.pop_front();
        }
    }

    pub(super) fn pop_undo(&mut self) -> Option<UndoEntry> {
        self.undo.pop_back()
    }

    pub(super) fn push_redo(&mut self, mut entry: UndoEntry) {
        entry.sealed = true;
        self.redo.push(entry);
    }

    pub(super) fn pop_redo(&mut self) -> Option<UndoEntry> {
        self.redo.pop()
    }

    pub(super) fn push_undo_entry(&mut self, mut entry: UndoEntry) {
        entry.sealed = true;
        self.undo.push_back(entry);
        while self.undo.len() > UNDO_HISTORY_LIMIT {
            self.undo.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit_op(key: &str, before_ev: f32, after_ev: f32, action_name: &'static str) -> UndoOp {
        let before = EditParams {
            exposure_ev: before_ev,
            ..Default::default()
        };
        let after = EditParams {
            exposure_ev: after_ev,
            ..Default::default()
        };
        UndoOp::Edit {
            photo_key: key.to_string(),
            label: key.to_string(),
            action_name,
            before,
            after,
            before_fingerprints: Vec::new(),
            prev_ingest_disposition: None,
        }
    }

    #[test]
    fn coalesces_within_window_and_pops_noop_on_revert() {
        let t0 = Instant::now();
        let mut h = UndoHistory::new();
        h.push(
            edit_op("a", 0.0, 0.2, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0,
        );
        h.push(
            edit_op("a", 0.2, 0.5, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0 + Duration::from_millis(200),
        );
        assert_eq!(h.undo_len(), 1);
        let entry = h.pop_undo().unwrap();
        if let UndoOp::Edit { before, after, .. } = entry.op {
            assert_eq!(before.exposure_ev, 0.0);
            assert_eq!(after.exposure_ev, 0.5);
        } else {
            panic!("expected edit op");
        }

        // Reverting to initial value within the coalesce window pops the entry as a no-op.
        h.push(
            edit_op("a", 0.0, 0.3, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0,
        );
        h.push(
            edit_op("a", 0.3, 0.0, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0 + Duration::from_millis(100),
        );
        assert_eq!(h.undo_len(), 0);
    }

    #[test]
    fn splits_coalescing_on_window_timeout_seal_key_or_photo() {
        let t0 = Instant::now();
        let mut h = UndoHistory::new();
        h.push(
            edit_op("a", 0.0, 0.1, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0,
        );
        h.push(
            edit_op("a", 0.1, 0.2, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0 + Duration::from_millis(600),
        );
        assert_eq!(h.undo_len(), 2);

        h.seal_top();
        h.push(
            edit_op("a", 0.2, 0.3, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0 + Duration::from_millis(650),
        );
        assert_eq!(h.undo_len(), 3);

        h.push(
            edit_op("b", 0.0, 0.1, "Exposure"),
            Some(CoalesceKey::Exposure),
            t0 + Duration::from_millis(700),
        );
        assert_eq!(h.undo_len(), 4);

        // Discrete edits never coalesce
        h.push(
            edit_op("b", 0.1, 0.2, "Reset edits"),
            None,
            t0 + Duration::from_millis(710),
        );
        h.push(
            edit_op("b", 0.2, 0.3, "Reset edits"),
            None,
            t0 + Duration::from_millis(720),
        );
        assert_eq!(h.undo_len(), 6);
    }

    #[test]
    fn drag_edit_coalesces_beyond_500ms_until_sealed() {
        let t0 = Instant::now();
        let mut h = UndoHistory::new();
        h.push(
            edit_op("a", 0.0, 0.1, "Edit"),
            Some(CoalesceKey::DragEdit),
            t0,
        );
        h.push(
            edit_op("a", 0.1, 0.4, "Edit"),
            Some(CoalesceKey::DragEdit),
            t0 + Duration::from_secs(3),
        );
        assert_eq!(h.undo_len(), 1);
        h.seal_top();
        h.push(
            edit_op("a", 0.4, 0.5, "Edit"),
            Some(CoalesceKey::DragEdit),
            t0 + Duration::from_secs(3) + Duration::from_millis(50),
        );
        assert_eq!(h.undo_len(), 2);
    }

    #[test]
    fn caps_history_at_limit_and_clears_redo_on_new_push() {
        let t0 = Instant::now();
        let mut h = UndoHistory::new();
        for i in 0..(UNDO_HISTORY_LIMIT + 15) {
            h.push(
                edit_op("a", i as f32 * 0.01, (i + 1) as f32 * 0.01, "Exposure"),
                None,
                t0,
            );
        }
        assert_eq!(h.undo_len(), UNDO_HISTORY_LIMIT);

        let popped = h.pop_undo().unwrap();
        h.push_redo(popped);
        assert_eq!(h.redo_len(), 1);

        h.push(edit_op("a", 1.0, 1.1, "Exposure"), None, t0);
        assert_eq!(h.redo_len(), 0);
    }
}
