use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::ingest::execute::IngestSummary;
use crate::shoot::Shoot;
use crate::shoot::execute::{ExecuteProgress, ExecuteSummary};
use crate::shoot::library::DriveStatus;
use crate::shoot::offline_cache::{
    CachePruneMode, DriveCacheProgress, DriveCacheSummary, PruneSummary, format_bytes_human,
};

use super::super::jobs::{JobId, ShootCacheSummary};
use super::super::sidebar_tree::SidebarTarget;
use super::{CACHE_SUMMARY_TTL, EXECUTE_TOAST_TTL, SessionCommand, SessionEffects, UiSession};

/// Identifier for a completion summary card rendered in the top-right background HUD.
pub type HudSummaryId = u64;

/// Payload rendered inside a [`JobSummaryCard`] in the unified top-right floating HUD.
#[derive(Debug, Clone, PartialEq)]
pub enum JobSummaryPayload {
    Ingest {
        label: String,
        result: Result<IngestSummary, String>,
    },
    Execute {
        label: String,
        result: Result<ExecuteSummary, String>,
    },
    OfflineCacheShoots {
        label: String,
        summary: ShootCacheSummary,
    },
    DriveCache {
        label: String,
        result: Result<DriveCacheSummary, String>,
    },
}

/// Completed job notification displayed in the top-right background HUD.
#[derive(Debug, Clone, PartialEq)]
pub struct JobSummaryCard {
    pub id: HudSummaryId,
    pub payload: JobSummaryPayload,
    pub auto_fade_at: Option<Instant>,
}

/// Outcome delivered by the host execute worker to [`UiSession::adopt_execute_completion`].
#[derive(Debug, Clone, PartialEq)]
pub enum ExecuteCompletion {
    Succeeded {
        shoot: Shoot,
        summary: ExecuteSummary,
    },
    Failed {
        shoot: Shoot,
        error: String,
        root_accessible: bool,
    },
    Disconnected,
}

/// Reason a **Shoot** is currently busy with an active or queued background write job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyShootKind {
    Ingesting,
    Executing,
}

#[derive(Debug, Default)]
pub(super) struct ExecuteUiState {
    pub(super) in_flight: bool,
    pub(super) progress: Option<ExecuteProgress>,
    pub(super) last_summary: Option<ExecuteSummary>,
    pub(super) last_finished_at: Option<Instant>,
    pub(super) last_error: Option<String>,
    pub(super) pending_count: usize,
}

impl UiSession {
    pub fn execute_in_flight(&self) -> bool {
        !self.pending_execute_jobs.is_empty() || self.execute.in_flight
    }

    /// Returns `true` if the currently open **Shoot** is executing in the background.
    pub fn active_shoot_executing(&self) -> bool {
        if !self.pending_execute_jobs.is_empty() {
            self.shoot.as_ref().is_some_and(|s| {
                self.pending_execute_jobs
                    .values()
                    .any(|root| root == &s.root)
            })
        } else {
            self.execute.in_flight
        }
    }

    /// Returns `true` if any background write job (**Ingest** or `:execute`) is running or queued.
    pub fn has_pending_writes(&self) -> bool {
        self.execute_in_flight() || self.ingest_executing()
    }

    /// Returns all **Shoots** currently targeted by active or queued write jobs.
    pub fn busy_shoots(&self) -> BTreeMap<PathBuf, BusyShootKind> {
        let mut out = BTreeMap::new();
        for root in self.pending_execute_jobs.values() {
            out.insert(root.clone(), BusyShootKind::Executing);
        }
        if self.execute.in_flight
            && self.pending_execute_jobs.is_empty()
            && let Some(shoot) = &self.shoot
        {
            out.insert(shoot.root.clone(), BusyShootKind::Executing);
        }
        for batch in self.pending_ingest_batches.values() {
            for shoot in &batch.target_shoots {
                out.insert(shoot.clone(), BusyShootKind::Ingesting);
            }
        }
        out
    }

    /// Returns the busy reason if `path` (or its parent directory) belongs to a busy **Shoot**.
    pub fn busy_shoot_kind(&self, path: &Path) -> Option<BusyShootKind> {
        let busy = self.busy_shoots();
        busy.get(path)
            .copied()
            .or_else(|| path.parent().and_then(|p| busy.get(p).copied()))
    }

    /// Reports a non-blocking status notice when attempting to open a busy **Shoot**.
    pub fn report_busy_shoot(&mut self, kind: BusyShootKind, now: Instant) {
        let msg = match kind {
            BusyShootKind::Ingesting => {
                "Shoot is currently being ingested — wait for copy to finish"
            }
            BusyShootKind::Executing => "Shoot is currently executing — wait for execute to finish",
        };
        self.set_status(msg, now);
    }

    pub fn execute_progress(&self) -> Option<&ExecuteProgress> {
        self.execute.progress.as_ref()
    }

    pub fn execute_last_summary(&self) -> Option<&ExecuteSummary> {
        self.execute.last_summary.as_ref()
    }

    pub fn execute_last_finished_at(&self) -> Option<Instant> {
        self.execute.last_finished_at
    }

    pub fn execute_last_error(&self) -> Option<&str> {
        self.execute.last_error.as_deref()
    }

    pub fn execute_pending_count(&self) -> usize {
        self.execute.pending_count
    }

    pub fn has_execute_toast(&self) -> bool {
        self.execute.in_flight
            || self.execute.last_summary.is_some()
            || self.execute.last_error.is_some()
    }

    pub fn job_summaries(&self) -> &[JobSummaryCard] {
        &self.job_summaries
    }

    pub fn has_hud_overlay(&self, has_active_jobs: bool) -> bool {
        has_active_jobs || !self.job_summaries.is_empty() || self.has_execute_toast()
    }

    pub(super) fn push_job_summary(
        &mut self,
        payload: JobSummaryPayload,
        auto_fade_at: Option<Instant>,
    ) -> HudSummaryId {
        let id = self.next_hud_summary_id;
        self.next_hud_summary_id += 1;
        self.job_summaries.push(JobSummaryCard {
            id,
            payload,
            auto_fade_at,
        });
        id
    }

    pub(super) fn dismiss_ingest_summaries(&mut self) {
        self.job_summaries
            .retain(|c| !matches!(c.payload, JobSummaryPayload::Ingest { .. }));
        if let Some(ing) = &mut self.ingest {
            ing.last_summary = None;
            ing.last_error = None;
        }
    }

    pub(super) fn dismiss_all_job_summaries(&mut self) {
        self.job_summaries.clear();
        self.clear_execute_feedback();
        if let Some(ing) = &mut self.ingest {
            ing.last_summary = None;
            ing.last_error = None;
        }
    }

    pub(super) fn resolve_drive_for_cache(&self, query: Option<&str>) -> Result<usize, String> {
        if self.drives.is_empty() {
            return Err("No Library Roots configured to cache".to_string());
        }
        if let Some(q) = query {
            let trimmed = q.trim();
            if let Some(idx) = self.drives.iter().position(|d| {
                d.name.eq_ignore_ascii_case(trimmed) || d.root_path.to_string_lossy() == trimmed
            }) {
                return Ok(idx);
            }
            let names: Vec<&str> = self
                .drives
                .iter()
                .filter(|d| d.status == DriveStatus::Online)
                .map(|d| d.name.as_str())
                .collect();
            return if names.is_empty() {
                Err(format!(
                    "Library Root '{trimmed}' not found (no online drives)"
                ))
            } else {
                Err(format!(
                    "Library Root '{trimmed}' not found (online: {})",
                    names.join(", ")
                ))
            };
        }

        // Contextual resolution: selected sidebar node -> active online shoot -> sole online drive.
        if let Some(sel) = &self.sidebar.selected_target {
            let idx = match sel {
                SidebarTarget::LibraryRoot(root)
                | SidebarTarget::Directory {
                    root_path: root, ..
                } => self.drives.iter().position(|d| &d.root_path == root),
                SidebarTarget::Shoot(abs) => self
                    .drives
                    .iter()
                    .position(|d| abs.starts_with(&d.root_path)),
                SidebarTarget::IngestSource(_) => None,
            };
            if let Some(i) = idx {
                return Ok(i);
            }
        }
        if !self.is_offline_read_only()
            && let Some(shoot) = &self.shoot
            && let Some(i) = self
                .drives
                .iter()
                .position(|d| shoot.root.starts_with(&d.root_path))
        {
            return Ok(i);
        }
        let online: Vec<usize> = self
            .drives
            .iter()
            .enumerate()
            .filter_map(|(i, d)| (d.status == DriveStatus::Online).then_some(i))
            .collect();
        if online.len() == 1 {
            return Ok(online[0]);
        }
        if online.is_empty() {
            Err("No online Library Roots configured to cache".to_string())
        } else {
            let names: Vec<&str> = online
                .iter()
                .map(|&i| self.drives[i].name.as_str())
                .collect();
            Err(format!(
                "Specify a drive: :cache-drive <{}>",
                names.join("|")
            ))
        }
    }

    pub(super) fn request_cache_drive(
        &mut self,
        query: Option<&str>,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        if self.drive_cache_in_flight.is_some() {
            self.set_status("Drive caching already in progress", now);
            return;
        }
        let idx = match self.resolve_drive_for_cache(query) {
            Ok(i) => i,
            Err(msg) => {
                self.set_status(msg, now);
                return;
            }
        };
        let drive = &self.drives[idx];
        if drive.status == DriveStatus::Offline {
            self.set_status(
                format!(
                    "Library Root '{}' is offline — connect {} to cache",
                    drive.name,
                    drive.root_path.display()
                ),
                now,
            );
            return;
        }
        let drive_name = drive.name.clone();
        let root_path = drive.root_path.clone();
        self.drive_cache_in_flight = Some(root_path.clone());
        self.set_status(format!("Caching offline previews for '{drive_name}'…"), now);
        effects.push_command(SessionCommand::StartDriveCache {
            drive_name,
            root_path,
        });
        effects.repaint = true;
    }

    pub(super) fn request_cache_drive_by_path(
        &mut self,
        root_path: &Path,
        now: Instant,
        effects: &mut SessionEffects,
    ) {
        let key = root_path.to_string_lossy().into_owned();
        self.request_cache_drive(Some(&key), now, effects);
    }

    pub fn update_drive_cache_progress(
        &mut self,
        progress: DriveCacheProgress,
        now: Instant,
    ) -> SessionEffects {
        let msg = if progress.current_shoot.is_empty() {
            format!(
                "Caching '{}' ({}/{})…",
                progress.drive_name, progress.shoots_completed, progress.shoots_total
            )
        } else {
            format!(
                "Caching '{}' ({}/{}): {}",
                progress.drive_name,
                progress.shoots_completed + 1,
                progress.shoots_total,
                progress.current_shoot
            )
        };
        self.set_status(msg, now);
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    pub fn adopt_drive_cache_completion(
        &mut self,
        result: Result<DriveCacheSummary, String>,
        now: Instant,
    ) -> SessionEffects {
        self.drive_cache_in_flight = None;
        let mut effects = SessionEffects {
            repaint: true,
            ..Default::default()
        };
        let (label, auto_fade_at) = match &result {
            Ok(s) => {
                let msg = if s.failed > 0 {
                    format!(
                        "Cached '{}' ({} shoot(s): {} new, {} reused, {} failed)",
                        s.drive_name, s.shoots_indexed, s.generated, s.reused, s.failed
                    )
                } else {
                    format!(
                        "Cached '{}' ({} shoot(s): {} new, {} reused)",
                        s.drive_name, s.shoots_indexed, s.generated, s.reused
                    )
                };
                self.set_status(msg, now);
                (
                    format!("Cache {}", s.drive_name),
                    (s.failed == 0).then_some(now),
                )
            }
            Err(err) => {
                self.set_status(format!("Drive cache failed: {err}"), now);
                ("Drive cache".to_string(), None)
            }
        };
        if auto_fade_at.is_some() {
            effects.merge(SessionEffects {
                repaint_after: Some(CACHE_SUMMARY_TTL + Duration::from_millis(16)),
                ..Default::default()
            });
        }
        self.push_job_summary(
            JobSummaryPayload::DriveCache { label, result },
            auto_fade_at,
        );
        effects
    }

    /// Adopts completion of a post-ingest **Offline Cache** preview job. Clean completions
    /// auto-fade after [`CACHE_SUMMARY_TTL`]; failures stay visible until dismissed.
    pub fn adopt_shoot_cache_completion(
        &mut self,
        label: String,
        summary: ShootCacheSummary,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects {
            repaint: true,
            ..Default::default()
        };
        if summary.cancelled {
            self.set_status(format!("Cancelled {label}"), now);
            return effects;
        }
        let auto_fade_at = (summary.failed == 0).then_some(now);
        if auto_fade_at.is_some() {
            effects.merge(SessionEffects {
                repaint_after: Some(CACHE_SUMMARY_TTL + Duration::from_millis(16)),
                ..Default::default()
            });
        }
        self.push_job_summary(
            JobSummaryPayload::OfflineCacheShoots { label, summary },
            auto_fade_at,
        );
        effects
    }

    pub fn adopt_cache_prune_result(
        &mut self,
        mode: CachePruneMode,
        summary: PruneSummary,
        now: Instant,
    ) -> SessionEffects {
        let label = match mode {
            CachePruneMode::Stale => "Pruned stale cache",
            CachePruneMode::All => "Cleared offline cache",
        };
        self.set_status(
            format!(
                "{label}: {} shoot(s), {} preview(s) ({} reclaimed)",
                summary.shoots_removed,
                summary.previews_removed,
                format_bytes_human(summary.bytes_reclaimed)
            ),
            now,
        );
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    pub fn mark_execute_started(&mut self) {
        self.execute.in_flight = true;
        self.execute.progress = Some(ExecuteProgress {
            stage: "starting".to_string(),
            completed: 0,
            total: 0,
        });
        self.clear_execute_feedback();
    }

    /// Records a newly enqueued **Shoot** `:execute` job returned by `BackgroundJobs::enqueue`.
    pub fn record_execute_job_enqueued(&mut self, job_id: JobId, shoot_root: PathBuf) {
        self.pending_execute_jobs.insert(job_id, shoot_root);
        self.execute.in_flight = true;
        if self.execute.progress.is_none() {
            self.execute.progress = Some(ExecuteProgress {
                stage: "queued".to_string(),
                completed: 0,
                total: 0,
            });
        }
        self.clear_execute_feedback();
    }

    /// Clears a cancelled queued **Shoot** `:execute` job.
    pub fn adopt_execute_job_cancelled(
        &mut self,
        job_id: JobId,
        reason: &str,
        now: Instant,
    ) -> SessionEffects {
        self.pending_execute_jobs.remove(&job_id);
        self.execute.in_flight = !self.pending_execute_jobs.is_empty();
        if !self.execute.in_flight {
            self.execute.progress = None;
        }
        self.set_status(format!("Execute cancelled: {reason}"), now);
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    pub fn update_execute_progress(&mut self, progress: ExecuteProgress) -> SessionEffects {
        self.execute.progress = Some(progress);
        SessionEffects {
            repaint: true,
            ..Default::default()
        }
    }

    /// Adopts completion of a background `:execute` job. If the user navigated away from that
    /// **Shoot**, their active view is left undisturbed and the sidebar refreshes.
    pub fn adopt_execute_job_completion(
        &mut self,
        job_id: Option<JobId>,
        outcome: ExecuteCompletion,
        now: Instant,
    ) -> SessionEffects {
        let mut effects = SessionEffects {
            repaint: true,
            ..Default::default()
        };
        if let Some(id) = job_id {
            self.pending_execute_jobs.remove(&id);
        }
        self.execute.in_flight = !self.pending_execute_jobs.is_empty();
        if !self.execute.in_flight {
            self.execute.progress = None;
        }

        match outcome {
            ExecuteCompletion::Succeeded { shoot, summary } => {
                let label = shoot
                    .root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "Execute".to_string(), |n| format!("Execute {n}"));
                let is_open = self
                    .shoot
                    .as_ref()
                    .is_some_and(|cur| cur.root == shoot.root);
                if is_open {
                    self.apply_executed_shoot(shoot, &mut effects);
                } else if !self.config.library_roots.is_empty() {
                    effects.push_command(SessionCommand::StartLibraryScan);
                }
                let is_clean = summary.conflicts.is_empty() && summary.errors.is_empty();
                self.execute.last_finished_at = if is_clean {
                    effects.merge(SessionEffects {
                        repaint_after: Some(EXECUTE_TOAST_TTL + Duration::from_millis(16)),
                        ..Default::default()
                    });
                    Some(now)
                } else {
                    None
                };
                self.push_job_summary(
                    JobSummaryPayload::Execute {
                        label,
                        result: Ok(summary.clone()),
                    },
                    None,
                );
                self.execute.last_summary = Some(summary);
                self.execute.last_error = None;
            }
            ExecuteCompletion::Failed {
                shoot,
                error,
                root_accessible,
            } => {
                let label = shoot
                    .root
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "Execute".to_string(), |n| format!("Execute {n}"));
                let should_adopt = root_accessible
                    && self
                        .shoot
                        .as_ref()
                        .is_some_and(|cur| shoot.root == cur.root && shoot != *cur);
                if should_adopt {
                    self.apply_executed_shoot(shoot, &mut effects);
                }
                self.push_job_summary(
                    JobSummaryPayload::Execute {
                        label,
                        result: Err(error.clone()),
                    },
                    None,
                );
                self.execute.last_finished_at = None;
                self.execute.last_error = Some(error);
            }
            ExecuteCompletion::Disconnected => {
                let err = "Execute worker disconnected unexpectedly".to_string();
                self.push_job_summary(
                    JobSummaryPayload::Execute {
                        label: "Execute".to_string(),
                        result: Err(err.clone()),
                    },
                    None,
                );
                self.execute.last_finished_at = None;
                self.execute.last_error = Some(err);
            }
        }

        effects
    }

    /// Adopts the completion outcome of an execute run, enforcing CR-0003 INV-9 / EDGE-10 so
    /// accessible progressed `Shoot` state is adopted on error while panic sentinels and unmounted
    /// roots are ignored.
    pub fn adopt_execute_completion(
        &mut self,
        outcome: ExecuteCompletion,
        now: Instant,
    ) -> SessionEffects {
        let oldest_id = self.pending_execute_jobs.keys().next().copied();
        self.adopt_execute_job_completion(oldest_id, outcome, now)
    }

    pub(super) fn clear_execute_feedback(&mut self) {
        self.execute.last_summary = None;
        self.execute.last_finished_at = None;
        self.execute.last_error = None;
    }
}
