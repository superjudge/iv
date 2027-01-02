use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use crate::config::{ExportPreset, LibraryRoot};
use crate::fs_atomic::is_fatal_storage_error;
use crate::ingest::execute::{IngestProgress, IngestSummary, execute_ingest_with_history};
use crate::ingest::mtp::{MtpHost, MtpIngestSource, is_mtp_source_path};
use crate::ingest::plan::{IngestPlan, IngestReservations};
use crate::ingest::{IngestError, MountedIngestSource};
use crate::shoot::execute::{ExecuteProgress, execute_shoot};
use crate::shoot::library::{ShootSummary, scan_library};
use crate::shoot::offline_cache::{
    DriveCacheProgress, DriveCacheSummary, ShootCacheProgress, cache_library_drive,
    cache_shoot_previews_with_progress,
};
use crate::shoot::{Shoot, open_shoot};

use super::session::ExecuteCompletion;

/// Stable identifier assigned to every job managed by [`BackgroundJobs`].
pub type JobId = u64;

/// Category of an explicit long-running background job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Ingest,
    Execute,
    OfflineCacheShoot,
    DriveCache,
}

impl JobKind {
    /// Returns `true` for filesystem-mutating write jobs prioritized ahead of cache jobs.
    pub fn is_write(self) -> bool {
        matches!(self, Self::Ingest | Self::Execute)
    }

    /// Returns `true` for disposable **Offline Cache** jobs.
    pub fn is_cache(self) -> bool {
        matches!(self, Self::OfflineCacheShoot | Self::DriveCache)
    }
}

/// Generic progress snapshot emitted by any running background job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobProgress {
    pub stage: String,
    pub completed: usize,
    pub total: usize,
}

/// Read-only view of an active or queued job for HUD rendering and busy-shoot derivation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSnapshot {
    pub id: JobId,
    pub kind: JobKind,
    pub label: String,
    pub cancellable: bool,
    pub running: bool,
    pub progress: Option<JobProgress>,
    pub target_shoots: Vec<PathBuf>,
    pub source_path: Option<PathBuf>,
    pub target_root_path: Option<PathBuf>,
}

/// Summary counters returned after caching previews for one or more **Shoots**.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShootCacheSummary {
    pub shoots_cached: usize,
    pub generated: usize,
    pub reused: usize,
    pub failed: usize,
    pub cancelled: bool,
}

/// Which storage dependency failed fatally during an **Ingest** job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatalIngestScope {
    Source,
    TargetRoot,
    Both,
}

/// Queue state of a single **Ingest** photo belonging to an active or queued batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IngestItemQueueState {
    Queued,
    Ingesting,
}

/// Concrete work specification submitted to [`BackgroundJobs::enqueue`].
#[derive(Debug, Clone)]
pub enum JobSpec {
    Ingest {
        source_path: PathBuf,
        source_label: String,
        plan: Box<IngestPlan>,
        history_path: PathBuf,
        item_keys: Vec<String>,
    },
    Execute {
        shoot: Shoot,
        presets: Vec<ExportPreset>,
    },
    OfflineCacheShoots {
        cache_dir: PathBuf,
        target_root_path: PathBuf,
        shoot_roots: Vec<PathBuf>,
        label: String,
    },
    DriveCache {
        cache_dir: PathBuf,
        library_cache_path: PathBuf,
        drive_name: String,
        root_path: PathBuf,
        shoots: Vec<ShootSummary>,
    },
}

fn shoot_display_name(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .map_or_else(|| path.display().to_string(), ToString::to_string)
}

fn cache_shoots_label(shoot_roots: &[PathBuf]) -> String {
    match shoot_roots {
        [] => "Caching previews".to_string(),
        [only] => format!("Caching {}", shoot_display_name(only)),
        many => format!("Caching previews ({} shoots)", many.len()),
    }
}

impl JobSpec {
    pub fn kind(&self) -> JobKind {
        match self {
            Self::Ingest { .. } => JobKind::Ingest,
            Self::Execute { .. } => JobKind::Execute,
            Self::OfflineCacheShoots { .. } => JobKind::OfflineCacheShoot,
            Self::DriveCache { .. } => JobKind::DriveCache,
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Ingest {
                source_label, plan, ..
            } => {
                if source_label.is_empty() {
                    format!("Ingest ({} files)", plan.total_files_to_copy)
                } else {
                    format!("Ingest {source_label}")
                }
            }
            Self::Execute { shoot, .. } => format!("Execute {}", shoot_display_name(&shoot.root)),
            Self::OfflineCacheShoots { label, .. } => label.clone(),
            Self::DriveCache { drive_name, .. } => format!("Cache {drive_name}"),
        }
    }

    pub fn target_shoots(&self) -> Vec<PathBuf> {
        match self {
            Self::Ingest { plan, .. } => plan
                .shoots
                .iter()
                .filter(|s| s.items.iter().any(|i| !i.files_to_copy.is_empty()))
                .map(|s| s.shoot_abs_path.clone())
                .collect(),
            Self::Execute { shoot, .. } => vec![shoot.root.clone()],
            Self::OfflineCacheShoots { shoot_roots, .. } => shoot_roots.clone(),
            Self::DriveCache { .. } => Vec::new(),
        }
    }

    pub fn source_path(&self) -> Option<PathBuf> {
        match self {
            Self::Ingest { source_path, .. } => Some(source_path.clone()),
            _ => None,
        }
    }

    pub fn target_root_path(&self) -> Option<PathBuf> {
        match self {
            Self::Ingest { plan, .. } => Some(plan.target_root_path.clone()),
            Self::OfflineCacheShoots {
                target_root_path, ..
            } => Some(target_root_path.clone()),
            Self::DriveCache { root_path, .. } => Some(root_path.clone()),
            Self::Execute { .. } => None,
        }
    }

    pub fn ingest_item_keys(&self) -> Vec<String> {
        match self {
            Self::Ingest { item_keys, .. } => item_keys.clone(),
            _ => Vec::new(),
        }
    }
}

/// Terminal result payload produced by a completed background job.
#[derive(Debug, Clone)]
pub enum JobOutcome {
    Ingest {
        source_path: PathBuf,
        target_root_path: PathBuf,
        item_keys: Vec<String>,
        result: Result<IngestSummary, String>,
        fatal_scope: Option<FatalIngestScope>,
    },
    Execute {
        shoot_root: PathBuf,
        completion: ExecuteCompletion,
    },
    OfflineCacheShoots {
        shoot_roots: Vec<PathBuf>,
        summary: ShootCacheSummary,
    },
    DriveCache {
        drive_name: String,
        root_path: PathBuf,
        result: Result<DriveCacheSummary, String>,
        cancelled: bool,
    },
}

/// Asynchronous event stream drained by the UI thread via [`BackgroundJobs::poll`].
#[derive(Debug, Clone)]
pub enum JobEvent {
    Started {
        id: JobId,
        kind: JobKind,
        label: String,
    },
    Progress {
        id: JobId,
        kind: JobKind,
        label: String,
        target_root_path: Option<PathBuf>,
        progress: JobProgress,
    },
    Completed {
        id: JobId,
        kind: JobKind,
        label: String,
        outcome: JobOutcome,
    },
    Cancelled {
        id: JobId,
        kind: JobKind,
        label: String,
        reason: String,
        restored_ingest_keys: Vec<String>,
    },
}

/// Abstraction seam for running background jobs, allowing deterministic tests without disk I/O.
pub trait JobExecutor: Send + Sync + 'static {
    fn run(
        &self,
        spec: JobSpec,
        cancel: Arc<AtomicBool>,
        on_progress: &mut dyn FnMut(JobProgress),
    ) -> JobOutcome;
}

/// Production [`JobExecutor`] invoking `execute_ingest_with_history`, `execute_shoot`,
/// `cache_shoot_previews_with_progress`, and `cache_library_drive`.
pub struct RealJobExecutor {
    mtp_host: Arc<MtpHost>,
}

impl Default for RealJobExecutor {
    fn default() -> Self {
        Self {
            mtp_host: Arc::new(MtpHost::default()),
        }
    }
}

impl RealJobExecutor {
    pub fn new(mtp_host: Arc<MtpHost>) -> Self {
        Self { mtp_host }
    }
}

impl JobExecutor for RealJobExecutor {
    fn run(
        &self,
        spec: JobSpec,
        cancel: Arc<AtomicBool>,
        on_progress: &mut dyn FnMut(JobProgress),
    ) -> JobOutcome {
        match spec {
            JobSpec::Ingest {
                source_path,
                source_label,
                plan,
                history_path,
                item_keys,
            } => {
                let target_root_path = plan.target_root_path.clone();
                let source_for_worker = source_path.clone();
                let label_for_worker = source_label;
                let mtp_host_for_worker = Arc::clone(&self.mtp_host);
                let plan_for_worker = plan.clone();
                let is_mtp = is_mtp_source_path(&source_path);
                if is_mtp {
                    self.mtp_host.set_copy_active(true);
                }
                let (tx, rx) = crossbeam_channel::unbounded::<IngestProgress>();
                let worker = std::thread::spawn(move || {
                    if is_mtp {
                        let source = MtpIngestSource::new(
                            mtp_host_for_worker,
                            source_for_worker,
                            label_for_worker,
                            None,
                        );
                        execute_ingest_with_history(
                            &source,
                            &plan_for_worker,
                            Some(tx),
                            Some(&history_path),
                        )
                    } else {
                        let source = MountedIngestSource::new(source_for_worker);
                        execute_ingest_with_history(
                            &source,
                            &plan_for_worker,
                            Some(tx),
                            Some(&history_path),
                        )
                    }
                });
                while let Ok(p) = rx.recv() {
                    on_progress(JobProgress {
                        stage: p.stage,
                        completed: p.completed,
                        total: p.total,
                    });
                }
                let join_res = worker.join();
                if is_mtp {
                    self.mtp_host.set_copy_active(false);
                }
                match join_res {
                    Ok(Ok(summary)) => JobOutcome::Ingest {
                        source_path,
                        target_root_path,
                        item_keys,
                        result: Ok(summary),
                        fatal_scope: None,
                    },
                    Ok(Err(err)) => {
                        let fatal_source = matches!(&err, IngestError::SourceNotFound(_))
                            || (!is_mtp && !source_path.is_dir());
                        let fatal_target = matches!(
                            &err,
                            IngestError::Io(io_err) if is_fatal_storage_error(&target_root_path, io_err)
                        ) || !target_root_path.is_dir();
                        let fatal_scope = match (fatal_source, fatal_target) {
                            (true, true) => Some(FatalIngestScope::Both),
                            (true, false) => Some(FatalIngestScope::Source),
                            (false, true) => Some(FatalIngestScope::TargetRoot),
                            (false, false) => None,
                        };
                        JobOutcome::Ingest {
                            source_path,
                            target_root_path,
                            item_keys,
                            result: Err(err.to_string()),
                            fatal_scope,
                        }
                    }
                    Err(_) => JobOutcome::Ingest {
                        source_path,
                        target_root_path,
                        item_keys,
                        result: Err("ingest worker panicked".to_string()),
                        fatal_scope: None,
                    },
                }
            }
            JobSpec::Execute { mut shoot, presets } => {
                let shoot_root = shoot.root.clone();
                let (tx, rx) = crossbeam_channel::unbounded::<ExecuteProgress>();
                let worker = std::thread::spawn(move || {
                    let res = execute_shoot(&mut shoot, &presets, Some(tx));
                    (res, shoot)
                });
                while let Ok(p) = rx.recv() {
                    on_progress(JobProgress {
                        stage: p.stage,
                        completed: p.completed,
                        total: p.total,
                    });
                }
                let completion = match worker.join() {
                    Ok((Ok(summary), shoot_out)) => ExecuteCompletion::Succeeded {
                        shoot: shoot_out,
                        summary,
                    },
                    Ok((Err(err), shoot_out)) => {
                        let root_accessible = shoot_out.root.is_dir();
                        ExecuteCompletion::Failed {
                            shoot: shoot_out,
                            error: err.to_string(),
                            root_accessible,
                        }
                    }
                    Err(_) => ExecuteCompletion::Disconnected,
                };
                JobOutcome::Execute {
                    shoot_root,
                    completion,
                }
            }
            JobSpec::OfflineCacheShoots {
                cache_dir,
                target_root_path,
                shoot_roots,
                ..
            } => {
                let mut opened_shoots = Vec::with_capacity(shoot_roots.len());
                let mut total_photos = 0usize;
                for root in &shoot_roots {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(opened) = open_shoot(root) {
                        total_photos += opened.photos.len();
                        opened_shoots.push(opened);
                    }
                }
                let mut summary = ShootCacheSummary::default();
                let mut completed_before = 0usize;

                if !cancel.load(Ordering::Relaxed) && total_photos > 0 {
                    on_progress(JobProgress {
                        stage: "Caching previews…".to_string(),
                        completed: 0,
                        total: total_photos,
                    });
                }

                for opened in &opened_shoots {
                    if cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let (tx, rx) = crossbeam_channel::unbounded::<ShootCacheProgress>();
                    let cache_dir_c = cache_dir.clone();
                    let target_root_c = target_root_path.clone();
                    let shoot_c = opened.clone();
                    let cancel_c = Arc::clone(&cancel);
                    let worker = std::thread::spawn(move || {
                        cache_shoot_previews_with_progress(
                            &cache_dir_c,
                            Some(&target_root_c),
                            &shoot_c,
                            Some(&cancel_c),
                            Some(&tx),
                        )
                    });
                    while let Ok(p) = rx.recv() {
                        on_progress(JobProgress {
                            stage: p.stage,
                            completed: completed_before + p.completed,
                            total: total_photos.max(1),
                        });
                    }
                    if let Ok(stats) = worker.join() {
                        summary.shoots_cached += 1;
                        summary.generated += stats.generated;
                        summary.reused += stats.reused;
                        summary.failed += stats.failed;
                    } else {
                        summary.failed += 1;
                    }
                    completed_before += opened.photos.len();
                }

                summary.cancelled = cancel.load(Ordering::Relaxed);
                JobOutcome::OfflineCacheShoots {
                    shoot_roots,
                    summary,
                }
            }
            JobSpec::DriveCache {
                cache_dir,
                library_cache_path,
                drive_name,
                root_path,
                shoots,
            } => {
                let (tx, rx) = crossbeam_channel::unbounded::<DriveCacheProgress>();
                let drive_name_w = drive_name.clone();
                let root_path_w = root_path.clone();
                let cancel_w = Arc::clone(&cancel);
                let worker = std::thread::spawn(move || {
                    let effective_shoots = if shoots.is_empty() {
                        let root = LibraryRoot {
                            name: drive_name_w.clone(),
                            path: root_path_w.clone(),
                            ingest_default: false,
                        };
                        scan_library(&[root], &library_cache_path)
                            .into_iter()
                            .next()
                            .map(|d| d.shoots)
                            .unwrap_or_default()
                    } else {
                        shoots
                    };
                    cache_library_drive(
                        &cache_dir,
                        &drive_name_w,
                        &root_path_w,
                        &effective_shoots,
                        Some(&cancel_w),
                        Some(&tx),
                    )
                });
                while let Ok(p) = rx.recv() {
                    let stage = if p.current_shoot.is_empty() {
                        format!("Indexed {} shoot(s)", p.shoots_completed)
                    } else {
                        p.current_shoot
                    };
                    on_progress(JobProgress {
                        stage,
                        completed: p.shoots_completed,
                        total: p.shoots_total,
                    });
                }
                let result = worker
                    .join()
                    .map_err(|_| "drive cache worker panicked".to_string());
                JobOutcome::DriveCache {
                    drive_name,
                    root_path,
                    result,
                    cancelled: cancel.load(Ordering::Relaxed),
                }
            }
        }
    }
}

struct QueuedJob {
    id: JobId,
    spec: JobSpec,
    ingest_reservations: Option<IngestReservations>,
}

impl QueuedJob {
    fn new(id: JobId, spec: JobSpec) -> Self {
        let ingest_reservations = match &spec {
            JobSpec::Ingest { plan, .. } => {
                let mut res = IngestReservations::default();
                res.record_plan(plan);
                Some(res)
            }
            _ => None,
        };
        Self {
            id,
            spec,
            ingest_reservations,
        }
    }

    fn snapshot(&self) -> JobSnapshot {
        JobSnapshot {
            id: self.id,
            kind: self.spec.kind(),
            label: self.spec.label(),
            cancellable: true,
            running: false,
            progress: None,
            target_shoots: self.spec.target_shoots(),
            source_path: self.spec.source_path(),
            target_root_path: self.spec.target_root_path(),
        }
    }
}

struct ActiveJob {
    id: JobId,
    kind: JobKind,
    label: String,
    cancel: Arc<AtomicBool>,
    progress: Option<JobProgress>,
    target_shoots: Vec<PathBuf>,
    source_path: Option<PathBuf>,
    target_root_path: Option<PathBuf>,
    ingest_item_keys: Vec<String>,
    ingest_reservations: Option<IngestReservations>,
}

impl ActiveJob {
    fn snapshot(&self) -> JobSnapshot {
        JobSnapshot {
            id: self.id,
            kind: self.kind,
            label: self.label.clone(),
            cancellable: self.kind.is_cache(),
            running: true,
            progress: self.progress.clone(),
            target_shoots: self.target_shoots.clone(),
            source_path: self.source_path.clone(),
            target_root_path: self.target_root_path.clone(),
        }
    }
}

struct QueueState {
    write_queue: VecDeque<QueuedJob>,
    cache_queue: VecDeque<QueuedJob>,
    active: Option<ActiveJob>,
    shutdown: bool,
}

/// Prioritized single-worker background job runner shared by **Ingest**, **Shoot** `:execute`,
/// post-ingest **Offline Cache** generation, and `:cache-drive`.
///
/// Write jobs (**Ingest**, `:execute`) run sequentially in FIFO order ahead of **Offline Cache**
/// jobs to avoid disk contention on external drives.
pub struct BackgroundJobs {
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    executor: Arc<dyn JobExecutor>,
    event_tx: crossbeam_channel::Sender<JobEvent>,
    event_rx: crossbeam_channel::Receiver<JobEvent>,
    egui_ctx: Option<egui::Context>,
    worker: Option<JoinHandle<()>>,
    next_id: JobId,
}

impl BackgroundJobs {
    pub fn new(egui_ctx: Option<egui::Context>) -> Self {
        Self::with_executor(egui_ctx, Arc::new(RealJobExecutor::default()))
    }

    pub fn with_mtp_host(egui_ctx: Option<egui::Context>, mtp_host: Arc<MtpHost>) -> Self {
        Self::with_executor(egui_ctx, Arc::new(RealJobExecutor::new(mtp_host)))
    }

    pub fn with_executor(egui_ctx: Option<egui::Context>, executor: Arc<dyn JobExecutor>) -> Self {
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        Self {
            shared: Arc::new((
                Mutex::new(QueueState {
                    write_queue: VecDeque::new(),
                    cache_queue: VecDeque::new(),
                    active: None,
                    shutdown: false,
                }),
                Condvar::new(),
            )),
            executor,
            event_tx,
            event_rx,
            egui_ctx,
            worker: None,
            next_id: 1,
        }
    }

    fn ensure_worker_spawned(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let executor = Arc::clone(&self.executor);
        let tx = self.event_tx.clone();
        let ctx = self.egui_ctx.clone();
        let handle = std::thread::Builder::new()
            .name("iv-bg-jobs".to_string())
            .spawn(move || {
                worker_loop(shared, executor, tx, ctx);
            })
            .expect("failed to spawn background jobs thread");
        self.worker = Some(handle);
    }

    fn emit_event(&self, event: JobEvent) {
        let _ = self.event_tx.send(event);
        if let Some(ctx) = &self.egui_ctx {
            ctx.request_repaint();
        }
    }

    /// Enqueues `spec` and returns its [`JobId`]. Duplicate queued **Offline Cache** requests
    /// targeting the same `shoot_root` coalesce into a single job.
    pub fn enqueue(&mut self, spec: JobSpec) -> JobId {
        self.ensure_worker_spawned();
        let (lock, cv) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());

        if let JobSpec::OfflineCacheShoots {
            cache_dir,
            target_root_path,
            shoot_roots,
            label,
        } = spec
        {
            let mut already_queued = std::collections::HashSet::new();
            let mut covering_id: Option<JobId> = None;
            let mut matching_idx: Option<usize> = None;

            for (idx, q) in guard.cache_queue.iter().enumerate() {
                if let JobSpec::OfflineCacheShoots {
                    cache_dir: q_dir,
                    target_root_path: q_root,
                    shoot_roots: q_shoots,
                    ..
                } = &q.spec
                {
                    for s in q_shoots {
                        already_queued.insert(s.clone());
                        if covering_id.is_none() && shoot_roots.contains(s) {
                            covering_id = Some(q.id);
                        }
                    }
                    if matching_idx.is_none() && q_dir == &cache_dir && q_root == &target_root_path
                    {
                        matching_idx = Some(idx);
                    }
                }
            }

            let mut new_shoots = Vec::new();
            for s in shoot_roots {
                if !already_queued.contains(&s) && !new_shoots.contains(&s) {
                    new_shoots.push(s);
                }
            }

            if new_shoots.is_empty()
                && let Some(id) = covering_id
            {
                return id;
            }

            if let Some(idx) = matching_idx
                && let JobSpec::OfflineCacheShoots {
                    shoot_roots: q_shoots,
                    label: q_label,
                    ..
                } = &mut guard.cache_queue[idx].spec
            {
                q_shoots.extend(new_shoots);
                *q_label = cache_shoots_label(q_shoots);
                return guard.cache_queue[idx].id;
            }

            if new_shoots.is_empty() {
                // Nothing to cache (empty shoot list).
                let id = self.next_id;
                self.next_id += 1;
                return id;
            }

            let id = self.next_id;
            self.next_id += 1;
            let final_label = if label.is_empty() {
                cache_shoots_label(&new_shoots)
            } else {
                label
            };
            guard.cache_queue.push_back(QueuedJob::new(
                id,
                JobSpec::OfflineCacheShoots {
                    cache_dir,
                    target_root_path,
                    shoot_roots: new_shoots,
                    label: final_label,
                },
            ));
            cv.notify_one();
            drop(guard);
            if let Some(ctx) = &self.egui_ctx {
                ctx.request_repaint();
            }
            return id;
        }

        let id = self.next_id;
        self.next_id += 1;
        let is_write = spec.kind().is_write();
        let queued = QueuedJob::new(id, spec);
        if is_write {
            guard.write_queue.push_back(queued);
        } else {
            guard.cache_queue.push_back(queued);
        }
        cv.notify_one();
        drop(guard);
        if let Some(ctx) = &self.egui_ctx {
            ctx.request_repaint();
        }
        id
    }

    /// Cancels a queued job or a running disposable cache job.
    ///
    /// Returns `false` if `id` is unknown or corresponds to a running write job.
    pub fn cancel(&mut self, id: JobId) -> bool {
        let (lock, _) = &*self.shared;
        let mut cancelled_event: Option<JobEvent> = None;
        let mut matched = false;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard.write_queue.iter().position(|j| j.id == id) {
                let job = guard.write_queue.remove(pos).unwrap();
                cancelled_event = Some(JobEvent::Cancelled {
                    id: job.id,
                    kind: job.spec.kind(),
                    label: job.spec.label(),
                    reason: "Cancelled".to_string(),
                    restored_ingest_keys: job.spec.ingest_item_keys(),
                });
                matched = true;
            } else if let Some(pos) = guard.cache_queue.iter().position(|j| j.id == id) {
                let job = guard.cache_queue.remove(pos).unwrap();
                cancelled_event = Some(JobEvent::Cancelled {
                    id: job.id,
                    kind: job.spec.kind(),
                    label: job.spec.label(),
                    reason: "Cancelled".to_string(),
                    restored_ingest_keys: Vec::new(),
                });
                matched = true;
            } else if let Some(active) = &guard.active
                && active.id == id
                && active.kind.is_cache()
            {
                active.cancel.store(true, Ordering::Relaxed);
                matched = true;
            }
        }
        if let Some(ev) = cancelled_event {
            self.emit_event(ev);
        }
        matched
    }

    /// Cancels all queued **Offline Cache** jobs and signals cancellation to an active cache job.
    pub fn cancel_all_cache_jobs(&mut self) {
        let (lock, _) = &*self.shared;
        let mut events = Vec::new();
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(job) = guard.cache_queue.pop_front() {
                events.push(JobEvent::Cancelled {
                    id: job.id,
                    kind: job.spec.kind(),
                    label: job.spec.label(),
                    reason: "Cancelled".to_string(),
                    restored_ingest_keys: Vec::new(),
                });
            }
            if let Some(active) = &guard.active
                && active.kind.is_cache()
            {
                active.cancel.store(true, Ordering::Relaxed);
            }
        }
        for ev in events {
            self.emit_event(ev);
        }
    }

    /// Drains all pending [`JobEvent`]s without blocking.
    pub fn poll(&self) -> Vec<JobEvent> {
        self.event_rx.try_iter().collect()
    }

    /// Returns snapshots of the active job followed by queued write and cache jobs.
    pub fn snapshots(&self) -> Vec<JobSnapshot> {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(
            usize::from(guard.active.is_some()) + guard.write_queue.len() + guard.cache_queue.len(),
        );
        if let Some(active) = &guard.active {
            out.push(active.snapshot());
        }
        for j in &guard.write_queue {
            out.push(j.snapshot());
        }
        for j in &guard.cache_queue {
            out.push(j.snapshot());
        }
        out
    }

    /// Returns merged filename and free-space reservations across all active and queued
    /// **Ingest** jobs.
    pub fn ingest_reservations(&self) -> IngestReservations {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = IngestReservations::default();
        if let Some(active) = &guard.active
            && let Some(res) = &active.ingest_reservations
        {
            out.merge(res);
        }
        for job in &guard.write_queue {
            if let Some(res) = &job.ingest_reservations {
                out.merge(res);
            }
        }
        out
    }

    /// Returns the queue state (`Ingesting` / `Queued`) for every item belonging to active or
    /// queued **Ingest** jobs whose source matches `source_path`.
    pub fn ingest_item_states_for_source(
        &self,
        source_path: &Path,
    ) -> BTreeMap<String, IngestItemQueueState> {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = BTreeMap::new();
        for job in &guard.write_queue {
            if job.spec.kind() == JobKind::Ingest
                && job.spec.source_path().as_deref() == Some(source_path)
            {
                for key in job.spec.ingest_item_keys() {
                    out.insert(key, IngestItemQueueState::Queued);
                }
            }
        }
        if let Some(active) = &guard.active
            && active.kind == JobKind::Ingest
            && active.source_path.as_deref() == Some(source_path)
        {
            for key in &active.ingest_item_keys {
                out.insert(key.clone(), IngestItemQueueState::Ingesting);
            }
        }
        out
    }

    /// Returns `true` if any write job (**Ingest** or `:execute`) is running or queued.
    pub fn has_pending_writes(&self) -> bool {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.active.as_ref().is_some_and(|a| a.kind.is_write()) || !guard.write_queue.is_empty()
    }

    /// Returns `true` if any job (write or cache) is running or queued.
    pub fn has_any_active_or_queued(&self) -> bool {
        let (lock, _) = &*self.shared;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.active.is_some() || !guard.write_queue.is_empty() || !guard.cache_queue.is_empty()
    }

    /// Requests worker shutdown, cancels disposable cache jobs, and joins the worker thread.
    pub fn shutdown_and_join(&mut self) {
        self.cancel_all_cache_jobs();
        {
            let (lock, cv) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cv.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for BackgroundJobs {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

fn worker_loop(
    shared: Arc<(Mutex<QueueState>, Condvar)>,
    executor: Arc<dyn JobExecutor>,
    event_tx: crossbeam_channel::Sender<JobEvent>,
    egui_ctx: Option<egui::Context>,
) {
    let send_ev = |ev: JobEvent| {
        let _ = event_tx.send(ev);
        if let Some(ctx) = &egui_ctx {
            ctx.request_repaint();
        }
    };

    loop {
        let (lock, cv) = &*shared;
        let (job, cancel) = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(next) = guard
                    .write_queue
                    .pop_front()
                    .or_else(|| guard.cache_queue.pop_front())
                {
                    let cancel = Arc::new(AtomicBool::new(false));
                    guard.active = Some(ActiveJob {
                        id: next.id,
                        kind: next.spec.kind(),
                        label: next.spec.label(),
                        cancel: Arc::clone(&cancel),
                        progress: None,
                        target_shoots: next.spec.target_shoots(),
                        source_path: next.spec.source_path(),
                        target_root_path: next.spec.target_root_path(),
                        ingest_item_keys: next.spec.ingest_item_keys(),
                        ingest_reservations: next.ingest_reservations.clone(),
                    });
                    break (next, cancel);
                }
                if guard.shutdown {
                    return;
                }
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        let id = job.id;
        let kind = job.spec.kind();
        let label = job.spec.label();
        let target_root_path = job.spec.target_root_path();

        send_ev(JobEvent::Started {
            id,
            kind,
            label: label.clone(),
        });

        let mut on_progress = |progress: JobProgress| {
            {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = &mut guard.active
                    && active.id == id
                {
                    active.progress = Some(progress.clone());
                }
            }
            send_ev(JobEvent::Progress {
                id,
                kind,
                label: label.clone(),
                target_root_path: target_root_path.clone(),
                progress,
            });
        };

        let outcome = executor.run(job.spec, Arc::clone(&cancel), &mut on_progress);
        let was_cancelled = kind.is_cache() && cancel.load(Ordering::Relaxed);

        let mut cascaded_events = Vec::new();
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.active = None;
            if let JobOutcome::Ingest {
                source_path,
                target_root_path: failed_root,
                fatal_scope: Some(scope),
                ..
            } = &outcome
            {
                let mut kept = VecDeque::with_capacity(guard.write_queue.len());
                while let Some(queued) = guard.write_queue.pop_front() {
                    let depends_on_source =
                        matches!(scope, FatalIngestScope::Source | FatalIngestScope::Both)
                            && queued.spec.source_path().as_deref() == Some(source_path.as_path());
                    let depends_on_target =
                        matches!(scope, FatalIngestScope::TargetRoot | FatalIngestScope::Both)
                            && queued.spec.target_root_path().as_deref()
                                == Some(failed_root.as_path());
                    if queued.spec.kind() == JobKind::Ingest
                        && (depends_on_source || depends_on_target)
                    {
                        cascaded_events.push(JobEvent::Cancelled {
                            id: queued.id,
                            kind: queued.spec.kind(),
                            label: queued.spec.label(),
                            reason: "Cancelled after fatal storage error".to_string(),
                            restored_ingest_keys: queued.spec.ingest_item_keys(),
                        });
                    } else {
                        kept.push_back(queued);
                    }
                }
                guard.write_queue = kept;
            }
        }

        if was_cancelled {
            send_ev(JobEvent::Cancelled {
                id,
                kind,
                label,
                reason: "Cancelled".to_string(),
                restored_ingest_keys: Vec::new(),
            });
        } else {
            send_ev(JobEvent::Completed {
                id,
                kind,
                label,
                outcome,
            });
        }
        for ev in cascaded_events {
            send_ev(ev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shoot::execute::ExecuteSummary;
    use std::time::{Duration, Instant};

    struct MockExecutor {
        order: Arc<Mutex<Vec<String>>>,
        started_tx: crossbeam_channel::Sender<String>,
        gate_rx: crossbeam_channel::Receiver<()>,
        fatal_on_label: Option<(String, FatalIngestScope)>,
    }

    impl JobExecutor for MockExecutor {
        fn run(
            &self,
            spec: JobSpec,
            cancel: Arc<AtomicBool>,
            on_progress: &mut dyn FnMut(JobProgress),
        ) -> JobOutcome {
            let label = spec.label();
            self.order.lock().unwrap().push(label.clone());
            let _ = self.started_tx.send(label.clone());
            let _ = self.gate_rx.recv();
            on_progress(JobProgress {
                stage: format!("done {label}"),
                completed: 1,
                total: 1,
            });
            match spec {
                JobSpec::Ingest {
                    source_path,
                    plan,
                    item_keys,
                    ..
                } => {
                    let fatal_scope = self
                        .fatal_on_label
                        .as_ref()
                        .filter(|(l, _)| l == &label)
                        .map(|(_, s)| *s);
                    let result = if fatal_scope.is_some() {
                        Err("storage error".to_string())
                    } else {
                        Ok(IngestSummary::default())
                    };
                    JobOutcome::Ingest {
                        source_path,
                        target_root_path: plan.target_root_path,
                        item_keys,
                        result,
                        fatal_scope,
                    }
                }
                JobSpec::Execute { shoot, .. } => JobOutcome::Execute {
                    shoot_root: shoot.root.clone(),
                    completion: ExecuteCompletion::Succeeded {
                        shoot,
                        summary: ExecuteSummary::default(),
                    },
                },
                JobSpec::OfflineCacheShoots { shoot_roots, .. } => JobOutcome::OfflineCacheShoots {
                    shoot_roots,
                    summary: ShootCacheSummary {
                        shoots_cached: 1,
                        cancelled: cancel.load(Ordering::Relaxed),
                        ..Default::default()
                    },
                },
                JobSpec::DriveCache {
                    drive_name,
                    root_path,
                    ..
                } => JobOutcome::DriveCache {
                    drive_name: drive_name.clone(),
                    root_path: root_path.clone(),
                    result: Ok(DriveCacheSummary {
                        drive_name,
                        root_path,
                        shoots_indexed: 1,
                        generated: 1,
                        reused: 0,
                        failed: 0,
                    }),
                    cancelled: cancel.load(Ordering::Relaxed),
                },
            }
        }
    }

    fn dummy_shoot(name: &str) -> Shoot {
        Shoot {
            root: PathBuf::from(name),
            photos: Vec::new(),
            manifest_dirty: false,
            had_manifest_on_disk: false,
            stale_exports_to_clean: Vec::new(),
            next_variant_ids: std::collections::BTreeMap::new(),
        }
    }

    fn dummy_ingest(label: &str, src: &str, target_root: &str, keys: &[&str]) -> JobSpec {
        JobSpec::Ingest {
            source_path: PathBuf::from(src),
            source_label: label.to_string(),
            plan: Box::new(IngestPlan {
                target_root_name: "Root".to_string(),
                target_root_path: PathBuf::from(target_root),
                target_mode: crate::ingest::plan::IngestTargetMode::ByDate,
                shoots: Vec::new(),
                total_items_to_copy: 0,
                total_files_to_copy: 0,
                total_bytes_to_copy: 0,
                available_bytes: None,
                already_present_count: 0,
                excluded_handled_count: 0,
                selected_batch_count: None,
                trash_skipped_count: 0,
                mtime_fallback_count: 0,
                video_count: 0,
                video_examples: Vec::new(),
                renames: Vec::new(),
                refusals: Vec::new(),
            }),
            history_path: PathBuf::from("/tmp/history.json"),
            item_keys: keys.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    fn dummy_cache_shoots(shoots: &[&str], root: &str) -> JobSpec {
        JobSpec::OfflineCacheShoots {
            cache_dir: PathBuf::from("/tmp/cache"),
            target_root_path: PathBuf::from(root),
            shoot_roots: shoots.iter().map(PathBuf::from).collect(),
            label: String::new(),
        }
    }

    fn wait_for_events(jobs: &BackgroundJobs, min_completed_or_cancelled: usize) -> Vec<JobEvent> {
        let mut all = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            all.extend(jobs.poll());
            let terminal = all
                .iter()
                .filter(|e| matches!(e, JobEvent::Completed { .. } | JobEvent::Cancelled { .. }))
                .count();
            if terminal >= min_completed_or_cancelled {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        all
    }

    #[test]
    fn writes_run_in_fifo_order_ahead_of_queued_cache_jobs() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (gate_tx, gate_rx) = crossbeam_channel::unbounded();
        let exec = Arc::new(MockExecutor {
            order: Arc::clone(&order),
            started_tx,
            gate_rx,
            fatal_on_label: None,
        });
        let mut jobs = BackgroundJobs::with_executor(None, exec);

        jobs.enqueue(JobSpec::Execute {
            shoot: dummy_shoot("W1"),
            presets: Vec::new(),
        });
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "Execute W1"
        );

        jobs.enqueue(JobSpec::DriveCache {
            cache_dir: PathBuf::from("/tmp/c"),
            library_cache_path: PathBuf::from("/tmp/lc"),
            drive_name: "CacheA".to_string(),
            root_path: PathBuf::from("/mnt/a"),
            shoots: Vec::new(),
        });
        jobs.enqueue(JobSpec::Execute {
            shoot: dummy_shoot("W2"),
            presets: Vec::new(),
        });
        jobs.enqueue(JobSpec::DriveCache {
            cache_dir: PathBuf::from("/tmp/c"),
            library_cache_path: PathBuf::from("/tmp/lc"),
            drive_name: "CacheB".to_string(),
            root_path: PathBuf::from("/mnt/b"),
            shoots: Vec::new(),
        });
        jobs.enqueue(JobSpec::Execute {
            shoot: dummy_shoot("W3"),
            presets: Vec::new(),
        });

        for _ in 0..5 {
            gate_tx.send(()).unwrap();
        }
        let events = wait_for_events(&jobs, 5);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, JobEvent::Completed { .. }))
                .count(),
            5
        );
        assert_eq!(
            *order.lock().unwrap(),
            vec![
                "Execute W1",
                "Execute W2",
                "Execute W3",
                "Cache CacheA",
                "Cache CacheB"
            ]
        );
    }

    #[test]
    fn duplicate_queued_shoot_cache_requests_coalesce() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (gate_tx, gate_rx) = crossbeam_channel::unbounded();
        let exec = Arc::new(MockExecutor {
            order,
            started_tx,
            gate_rx,
            fatal_on_label: None,
        });
        let mut jobs = BackgroundJobs::with_executor(None, exec);

        jobs.enqueue(JobSpec::Execute {
            shoot: dummy_shoot("W1"),
            presets: Vec::new(),
        });
        let _ = started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let id1 = jobs.enqueue(dummy_cache_shoots(&["/lib/s1", "/lib/s2"], "/lib"));
        let id2 = jobs.enqueue(dummy_cache_shoots(&["/lib/s2", "/lib/s3"], "/lib"));
        let id3 = jobs.enqueue(dummy_cache_shoots(&["/lib/s1"], "/lib"));
        assert_eq!(id1, id2);
        assert_eq!(id1, id3);

        let snaps = jobs.snapshots();
        assert_eq!(snaps.len(), 2);
        assert_eq!(
            snaps[1].target_shoots,
            vec![
                PathBuf::from("/lib/s1"),
                PathBuf::from("/lib/s2"),
                PathBuf::from("/lib/s3"),
            ]
        );

        gate_tx.send(()).unwrap();
        gate_tx.send(()).unwrap();
        let events = wait_for_events(&jobs, 2);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, JobEvent::Completed { .. }))
                .count(),
            2
        );
    }

    #[test]
    fn cancelling_queued_ingest_and_running_cache_emits_cancelled_events() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (gate_tx, gate_rx) = crossbeam_channel::unbounded();
        let exec = Arc::new(MockExecutor {
            order,
            started_tx,
            gate_rx,
            fatal_on_label: None,
        });
        let mut jobs = BackgroundJobs::with_executor(None, exec);

        let write_id = jobs.enqueue(dummy_ingest("B1", "/card", "/lib", &["k1"]));
        let _ = started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Active write cannot be cancelled.
        assert!(!jobs.cancel(write_id));

        let queued_id = jobs.enqueue(dummy_ingest("B2", "/card", "/lib", &["k2", "k3"]));
        assert!(jobs.cancel(queued_id));

        let cache_id = jobs.enqueue(dummy_cache_shoots(&["/lib/s1"], "/lib"));
        gate_tx.send(()).unwrap(); // finish B1
        assert_eq!(
            started_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            "Caching s1"
        );
        // Active cache job IS cancellable.
        assert!(jobs.cancel(cache_id));
        gate_tx.send(()).unwrap(); // let mock cache unwind

        let events = wait_for_events(&jobs, 3);
        let cancelled: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                JobEvent::Cancelled {
                    id,
                    restored_ingest_keys,
                    ..
                } => Some((*id, restored_ingest_keys.clone())),
                _ => None,
            })
            .collect();
        assert!(cancelled.contains(&(queued_id, vec!["k2".to_string(), "k3".to_string()])));
        assert!(cancelled.contains(&(cache_id, Vec::new())));
    }

    #[test]
    fn fatal_ingest_storage_error_cascade_cancels_dependent_queued_batches() {
        // Test Source scope: cancels same source, keeps different source (even same target root).
        {
            let order = Arc::new(Mutex::new(Vec::new()));
            let (started_tx, started_rx) = crossbeam_channel::unbounded();
            let (gate_tx, gate_rx) = crossbeam_channel::unbounded();
            let exec = Arc::new(MockExecutor {
                order: Arc::clone(&order),
                started_tx,
                gate_rx,
                fatal_on_label: Some(("Ingest B1".to_string(), FatalIngestScope::Source)),
            });
            let mut jobs = BackgroundJobs::with_executor(None, exec);

            jobs.enqueue(dummy_ingest("B1", "/cardA", "/lib1", &["a1"]));
            let _ = started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let b2 = jobs.enqueue(dummy_ingest("B2", "/cardA", "/lib2", &["a2"]));
            jobs.enqueue(dummy_ingest("B3", "/cardB", "/lib1", &["b3"]));
            jobs.enqueue(dummy_ingest("B4", "/cardC", "/lib2", &["c4"]));

            gate_tx.send(()).unwrap();
            gate_tx.send(()).unwrap();
            gate_tx.send(()).unwrap();
            let events = wait_for_events(&jobs, 4);
            assert!(events.iter().any(|e| matches!(
                e,
                JobEvent::Cancelled { id, restored_ingest_keys, .. }
                if *id == b2 && restored_ingest_keys == &vec!["a2".to_string()]
            )));
            assert_eq!(
                *order.lock().unwrap(),
                vec!["Ingest B1", "Ingest B3", "Ingest B4"]
            );
        }

        // Test TargetRoot scope: cancels same target root, keeps different target root.
        {
            let order = Arc::new(Mutex::new(Vec::new()));
            let (started_tx, started_rx) = crossbeam_channel::unbounded();
            let (gate_tx, gate_rx) = crossbeam_channel::unbounded();
            let exec = Arc::new(MockExecutor {
                order: Arc::clone(&order),
                started_tx,
                gate_rx,
                fatal_on_label: Some(("Ingest T1".to_string(), FatalIngestScope::TargetRoot)),
            });
            let mut jobs = BackgroundJobs::with_executor(None, exec);

            jobs.enqueue(dummy_ingest("T1", "/cardA", "/lib1", &["t1"]));
            let _ = started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let t2 = jobs.enqueue(dummy_ingest("T2", "/cardB", "/lib1", &["t2"]));
            jobs.enqueue(dummy_ingest("T3", "/cardA", "/lib2", &["t3"]));

            gate_tx.send(()).unwrap();
            gate_tx.send(()).unwrap();
            let events = wait_for_events(&jobs, 3);
            assert!(events.iter().any(|e| matches!(
                e,
                JobEvent::Cancelled { id, restored_ingest_keys, .. }
                if *id == t2 && restored_ingest_keys == &vec!["t2".to_string()]
            )));
            assert_eq!(*order.lock().unwrap(), vec!["Ingest T1", "Ingest T3"]);
        }
    }

    #[test]
    fn shutdown_cancels_cache_jobs_and_joins_cleanly() {
        let order = Arc::new(Mutex::new(Vec::new()));
        let (started_tx, started_rx) = crossbeam_channel::unbounded();
        let (gate_tx, gate_rx) = crossbeam_channel::unbounded();
        let exec = Arc::new(MockExecutor {
            order,
            started_tx,
            gate_rx,
            fatal_on_label: None,
        });
        let mut jobs = BackgroundJobs::with_executor(None, exec);
        jobs.enqueue(dummy_cache_shoots(&["/lib/s1"], "/lib"));
        let _ = started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        jobs.enqueue(dummy_cache_shoots(&["/lib/s2"], "/lib"));
        gate_tx.send(()).unwrap();
        jobs.shutdown_and_join();
        assert!(!jobs.has_any_active_or_queued());
    }
}
