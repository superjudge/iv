use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime};

use crate::config::LibraryRoot;
use crate::fs_atomic::{TargetLeafKind, ensure_no_symlink_components, sha256_file};
use crate::model::{EditParams, ExifSummary, FolderSlot, Mark};

use super::{IngestDateSource, IngestFileRef, IngestItem, IngestScan};

/// In-memory pre-ingest mark and preview edit staged for a scanned [`IngestItem`].
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IngestItemDraft {
    pub mark: Mark,
    pub edit: EditParams,
}

/// How planned **Ingest** items are grouped into destination **Shoots**.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum IngestTargetMode {
    /// Group each item by its EXIF capture date into `<YYYY>/<YYYY-MM-DD>/`.
    #[default]
    ByDate,
    /// Group the entire batch into one **Named Shoot** `<YYYY>/<YYYY-MM-DD>-<slug>/`
    /// anchored on `anchor_date` (or the batch's earliest capture date when `None`).
    NamedShoot {
        slug: String,
        anchor_date: Option<NaiveDate>,
    },
}

/// Normalizes and validates a human slug for a **Named Shoot** (`YYYY-MM-DD-<slug>`).
pub fn normalize_shoot_slug(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Named Shoot slug cannot be empty".to_string());
    }
    if trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('\0')
        || trimmed.contains("..")
        || trimmed.starts_with('.')
    {
        return Err(format!(
            "invalid Named Shoot slug {raw:?}: path separators, '..', and leading '.' are not allowed"
        ));
    }

    let mut slug = String::with_capacity(trimmed.len());
    let mut prev_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_whitespace() {
            if !slug.is_empty() && !prev_dash {
                slug.push('-');
                prev_dash = true;
            }
        } else if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            let lower = ch.to_ascii_lowercase();
            if lower == '-' {
                if !slug.is_empty() && !prev_dash {
                    slug.push('-');
                    prev_dash = true;
                }
            } else {
                slug.push(lower);
                prev_dash = false;
            }
        } else {
            return Err(format!(
                "invalid Named Shoot slug {raw:?}: use ASCII letters, digits, '-', '_', or spaces"
            ));
        }
    }

    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() || !crate::fs_atomic::is_safe_path_component(&slug) {
        return Err(format!("invalid Named Shoot slug {raw:?}"));
    }
    Ok(slug)
}

/// Online **Library Root** eligible to receive ingested **Shoots**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestTargetRoot {
    pub config_index: usize,
    pub name: String,
    pub path: PathBuf,
    pub ingest_default: bool,
}

/// Filters configured **Library Roots** to those currently accessible on disk.
pub fn online_ingest_roots(roots: &[LibraryRoot]) -> Vec<IngestTargetRoot> {
    roots
        .iter()
        .enumerate()
        .filter(|(_, root)| root.path.is_dir())
        .map(|(idx, root)| IngestTargetRoot {
            config_index: idx,
            name: root.name.clone(),
            path: root.path.clone(),
            ingest_default: root.ingest_default,
        })
        .collect()
}

/// Selects the default index within `online`: first root with `ingest_default = true`, else `0`.
pub fn default_ingest_root_index(online: &[IngestTargetRoot]) -> Option<usize> {
    if online.is_empty() {
        return None;
    }
    online.iter().position(|r| r.ingest_default).or(Some(0))
}

/// Queries available free space in bytes on the filesystem containing `path` (or nearest existing ancestor).
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        let mut cursor = path;
        while !cursor.exists() {
            cursor = cursor.parent()?;
        }
        let c_path = CString::new(cursor.as_os_str().as_encoded_bytes()).ok()?;
        // SAFETY: `c_path` is a valid NUL-terminated path and `stat` is initialized by `statvfs`.
        let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
        if rc != 0 {
            return None;
        }
        #[allow(clippy::unnecessary_cast)]
        let block_size = if stat.f_frsize > 0 {
            stat.f_frsize as u64
        } else {
            stat.f_bsize as u64
        };
        #[allow(clippy::unnecessary_cast)]
        Some((stat.f_bavail as u64).saturating_mul(block_size))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// A single source-to-destination copy entry inside an [`IngestPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedIngestFile {
    pub source: IngestFileRef,
    pub dest_path: PathBuf,
    pub dest_file_name: String,
    pub is_jpeg: bool,
}

/// Planned placement for a single [`IngestItem`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedIngestItem {
    pub item_id: String,
    pub fingerprint: String,
    pub original_stem: String,
    pub resolved_stem: String,
    pub slot: FolderSlot,
    pub mark: Mark,
    pub edit: EditParams,
    pub capture_time: Option<NaiveDateTime>,
    pub exif: ExifSummary,
    pub date_source: IngestDateSource,
    pub files_to_copy: Vec<PlannedIngestFile>,
    pub already_present: bool,
    pub skipped_trash: bool,
}

/// All items grouped into one target **Shoot** (`<YYYY>/<YYYY-MM-DD>`).
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedIngestShoot {
    pub shoot_rel_path: String,
    pub shoot_abs_path: PathBuf,
    pub items: Vec<PlannedIngestItem>,
    pub root_slot_count: usize,
    pub selected_slot_count: usize,
    pub rejected_slot_count: usize,
    pub trash_skipped_count: usize,
    pub already_present_count: usize,
    pub will_write_manifest: bool,
}

/// Record of an automatic filename collision disambiguation (`_2`, `_3`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestRename {
    pub shoot_rel_path: String,
    pub original_stem: String,
    pub resolved_stem: String,
    pub reason: String,
}

/// Safety condition preventing execution of an [`IngestPlan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IngestRefusal {
    TargetRootOffline(PathBuf),
    InsufficientSpace {
        required_bytes: u64,
        available_bytes: u64,
    },
    UnsafePath(String),
}

/// Safety-validated dry-run plan derived from an [`IngestScan`] and a target **Library Root**.
#[derive(Debug, Clone, PartialEq)]
pub struct IngestPlan {
    pub target_root_name: String,
    pub target_root_path: PathBuf,
    pub shoots: Vec<PlannedIngestShoot>,
    pub total_items_to_copy: usize,
    pub total_files_to_copy: usize,
    pub total_bytes_to_copy: u64,
    pub available_bytes: Option<u64>,
    pub already_present_count: usize,
    pub excluded_handled_count: usize,
    pub selected_batch_count: Option<usize>,
    pub target_mode: IngestTargetMode,
    pub trash_skipped_count: usize,
    pub mtime_fallback_count: usize,
    pub renames: Vec<IngestRename>,
    pub video_count: usize,
    pub video_examples: Vec<String>,
    pub refusals: Vec<IngestRefusal>,
}

impl IngestPlan {
    /// Returns `true` when there are no refusals and at least one file to copy or `Trash`-skip.
    pub fn is_executable(&self) -> bool {
        self.refusals.is_empty() && (self.total_files_to_copy > 0 || self.trash_skipped_count > 0)
    }
}

/// Builds a dry-run [`IngestPlan`] using today's local date as fallback and live disk free space.
pub fn plan_ingest(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
) -> IngestPlan {
    let empty = BTreeMap::new();
    plan_ingest_with_drafts(scan, target_root_name, target_root_path, &empty)
}

/// Builds a dry-run [`IngestPlan`] incorporating staged pre-ingest marks and JPEG preview edits.
pub fn plan_ingest_with_drafts(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
) -> IngestPlan {
    let fallback_today = Local::now().date_naive();
    let avail = available_disk_bytes(target_root_path);
    plan_ingest_with_drafts_and_options(
        scan,
        target_root_name,
        target_root_path,
        drafts,
        fallback_today,
        avail,
    )
}

/// Builds a dry-run [`IngestPlan`] with explicit fallback date and free-space budget (for deterministic tests).
pub fn plan_ingest_with_options(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    fallback_today: NaiveDate,
    available_bytes: Option<u64>,
) -> IngestPlan {
    let empty = BTreeMap::new();
    plan_ingest_with_drafts_and_options(
        scan,
        target_root_name,
        target_root_path,
        &empty,
        fallback_today,
        available_bytes,
    )
}

/// Builds a dry-run [`IngestPlan`] incorporating staged drafts and excluded already-handled IDs.
pub fn plan_ingest_with_drafts_and_exclusions(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
    excluded_item_ids: &HashSet<String>,
) -> IngestPlan {
    let fallback_today = Local::now().date_naive();
    let avail = available_disk_bytes(target_root_path);
    plan_ingest_with_drafts_exclusions_and_options(
        scan,
        target_root_name,
        target_root_path,
        drafts,
        excluded_item_ids,
        fallback_today,
        avail,
    )
}

/// Builds a dry-run [`IngestPlan`] with staged drafts, explicit fallback date, and free-space budget.
pub fn plan_ingest_with_drafts_and_options(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
    fallback_today: NaiveDate,
    available_bytes: Option<u64>,
) -> IngestPlan {
    let empty_excluded = HashSet::new();
    plan_ingest_with_drafts_exclusions_and_options(
        scan,
        target_root_name,
        target_root_path,
        drafts,
        &empty_excluded,
        fallback_today,
        available_bytes,
    )
}

/// Destination filename and space reservations held by running or queued **Ingest** jobs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IngestReservations {
    /// Lowercased destination filenames already claimed inside each target **Shoot** directory.
    pub reserved_names_by_shoot: BTreeMap<PathBuf, HashSet<String>>,
    /// Total bytes already committed per target **Library Root** path.
    pub reserved_bytes_by_root: BTreeMap<PathBuf, u64>,
}

impl IngestReservations {
    /// Records destination filenames and byte totals from `plan`.
    pub fn record_plan(&mut self, plan: &IngestPlan) {
        if plan.total_bytes_to_copy > 0 {
            *self
                .reserved_bytes_by_root
                .entry(plan.target_root_path.clone())
                .or_insert(0) += plan.total_bytes_to_copy;
        }
        for shoot in &plan.shoots {
            let entry = self
                .reserved_names_by_shoot
                .entry(shoot.shoot_abs_path.clone())
                .or_default();
            for item in &shoot.items {
                for f in &item.files_to_copy {
                    entry.insert(f.dest_file_name.to_ascii_lowercase());
                }
            }
        }
    }

    /// Merges `other` into `self`.
    pub fn merge(&mut self, other: &Self) {
        for (root, bytes) in &other.reserved_bytes_by_root {
            *self.reserved_bytes_by_root.entry(root.clone()).or_insert(0) += *bytes;
        }
        for (shoot, names) in &other.reserved_names_by_shoot {
            self.reserved_names_by_shoot
                .entry(shoot.clone())
                .or_default()
                .extend(names.iter().cloned());
        }
    }
}

/// Builds a dry-run [`IngestPlan`] for an optional selected batch and [`IngestTargetMode`].
pub fn plan_ingest_batch(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
    excluded_item_ids: &HashSet<String>,
    selected_item_ids: Option<&HashSet<String>>,
    target_mode: &IngestTargetMode,
) -> IngestPlan {
    plan_ingest_batch_with_reservations(
        scan,
        target_root_name,
        target_root_path,
        drafts,
        excluded_item_ids,
        selected_item_ids,
        target_mode,
        &IngestReservations::default(),
    )
}

/// Builds a dry-run [`IngestPlan`] accounting for filename and disk-space reservations held by
/// currently running or queued **Ingest** batches.
#[allow(clippy::too_many_arguments)]
pub fn plan_ingest_batch_with_reservations(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
    excluded_item_ids: &HashSet<String>,
    selected_item_ids: Option<&HashSet<String>>,
    target_mode: &IngestTargetMode,
    reservations: &IngestReservations,
) -> IngestPlan {
    let fallback_today = Local::now().date_naive();
    let avail = available_disk_bytes(target_root_path);
    plan_ingest_batch_with_reservations_and_options(
        scan,
        target_root_name,
        target_root_path,
        drafts,
        excluded_item_ids,
        selected_item_ids,
        target_mode,
        reservations,
        fallback_today,
        avail,
    )
}

/// Builds a dry-run [`IngestPlan`] with staged drafts, history exclusions, explicit fallback date,
/// and free-space budget.
pub fn plan_ingest_with_drafts_exclusions_and_options(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
    excluded_item_ids: &HashSet<String>,
    fallback_today: NaiveDate,
    available_bytes: Option<u64>,
) -> IngestPlan {
    plan_ingest_batch_with_options(
        scan,
        target_root_name,
        target_root_path,
        drafts,
        excluded_item_ids,
        None,
        &IngestTargetMode::ByDate,
        fallback_today,
        available_bytes,
    )
}

/// Builds a dry-run [`IngestPlan`] with full control over drafts, exclusions, batch selection,
/// target grouping mode, fallback date, and free-space budget.
#[allow(clippy::too_many_arguments)]
pub fn plan_ingest_batch_with_options(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
    excluded_item_ids: &HashSet<String>,
    selected_item_ids: Option<&HashSet<String>>,
    target_mode: &IngestTargetMode,
    fallback_today: NaiveDate,
    available_bytes: Option<u64>,
) -> IngestPlan {
    plan_ingest_batch_with_reservations_and_options(
        scan,
        target_root_name,
        target_root_path,
        drafts,
        excluded_item_ids,
        selected_item_ids,
        target_mode,
        &IngestReservations::default(),
        fallback_today,
        available_bytes,
    )
}

/// Builds a dry-run [`IngestPlan`] with full control over drafts, exclusions, batch selection,
/// target grouping mode, cross-batch reservations, fallback date, and free-space budget.
#[allow(clippy::too_many_arguments)]
pub fn plan_ingest_batch_with_reservations_and_options(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
    drafts: &BTreeMap<String, IngestItemDraft>,
    excluded_item_ids: &HashSet<String>,
    selected_item_ids: Option<&HashSet<String>>,
    target_mode: &IngestTargetMode,
    reservations: &IngestReservations,
    fallback_today: NaiveDate,
    available_bytes: Option<u64>,
) -> IngestPlan {
    let reserved_root_bytes = reservations
        .reserved_bytes_by_root
        .get(target_root_path)
        .copied()
        .unwrap_or(0);
    let effective_available_bytes = available_bytes.map(|a| a.saturating_sub(reserved_root_bytes));

    let mut plan = IngestPlan {
        target_root_name: target_root_name.to_string(),
        target_root_path: target_root_path.to_path_buf(),
        shoots: Vec::new(),
        total_items_to_copy: 0,
        total_files_to_copy: 0,
        total_bytes_to_copy: 0,
        available_bytes: effective_available_bytes,
        already_present_count: 0,
        excluded_handled_count: 0,
        selected_batch_count: None,
        target_mode: target_mode.clone(),
        trash_skipped_count: 0,
        mtime_fallback_count: 0,
        renames: Vec::new(),
        video_count: scan.video_count,
        video_examples: scan.video_examples.clone(),
        refusals: Vec::new(),
    };

    if !target_root_path.is_dir() {
        plan.refusals.push(IngestRefusal::TargetRootOffline(
            target_root_path.to_path_buf(),
        ));
        return plan;
    }

    let filter_by_selection = selected_item_ids.filter(|set| !set.is_empty());
    let mut eligible: Vec<&IngestItem> = Vec::new();
    for item in &scan.items {
        if excluded_item_ids.contains(&item.id) {
            plan.excluded_handled_count += 1;
            continue;
        }
        if let Some(selected) = filter_by_selection
            && !selected.contains(&item.id)
        {
            continue;
        }
        eligible.push(item);
    }
    if filter_by_selection.is_some() {
        plan.selected_batch_count = Some(eligible.len());
    }

    let shoot_targets: Vec<(String, String, Vec<&IngestItem>)> = match target_mode {
        IngestTargetMode::ByDate => {
            let mut groups: BTreeMap<NaiveDate, Vec<&IngestItem>> = BTreeMap::new();
            for item in eligible {
                let date = item.capture_date(fallback_today);
                groups.entry(date).or_default().push(item);
            }
            groups
                .into_iter()
                .map(|(date, items)| {
                    let year_str = format!("{:04}", date.year());
                    let dir_str =
                        format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day());
                    (year_str, dir_str, items)
                })
                .collect()
        }
        IngestTargetMode::NamedShoot { slug, anchor_date } => {
            let norm_slug = match normalize_shoot_slug(slug) {
                Ok(s) => s,
                Err(err) => {
                    plan.refusals.push(IngestRefusal::UnsafePath(err));
                    return plan;
                }
            };
            plan.target_mode = IngestTargetMode::NamedShoot {
                slug: norm_slug.clone(),
                anchor_date: *anchor_date,
            };
            if eligible.is_empty() {
                Vec::new()
            } else {
                let earliest = anchor_date
                    .or_else(|| {
                        eligible
                            .iter()
                            .filter(|item| {
                                drafts.get(&item.id).is_none_or(|d| d.mark != Mark::Trash)
                            })
                            .map(|item| item.capture_date(fallback_today))
                            .min()
                    })
                    .or_else(|| {
                        eligible
                            .iter()
                            .map(|item| item.capture_date(fallback_today))
                            .min()
                    })
                    .unwrap_or(fallback_today);
                let year_str = format!("{:04}", earliest.year());
                let dir_str = format!(
                    "{:04}-{:02}-{:02}-{norm_slug}",
                    earliest.year(),
                    earliest.month(),
                    earliest.day()
                );
                vec![(year_str, dir_str, eligible)]
            }
        }
    };

    for (year_str, dir_str, items) in shoot_targets {
        let shoot_rel_path = format!("{year_str}/{dir_str}");
        let shoot_abs_path = target_root_path.join(&shoot_rel_path);

        if let Err(err) = ensure_no_symlink_components(
            target_root_path,
            &[year_str.as_str(), dir_str.as_str()],
            TargetLeafKind::Dir,
        ) {
            plan.refusals.push(IngestRefusal::UnsafePath(format!(
                "{shoot_rel_path}: {err}"
            )));
            continue;
        }

        let existing_files = scan_existing_shoot_files(&shoot_abs_path);
        let mut reserved_names: HashSet<String> = reservations
            .reserved_names_by_shoot
            .get(&shoot_abs_path)
            .cloned()
            .unwrap_or_default();

        let mut planned_shoot = PlannedIngestShoot {
            shoot_rel_path: shoot_rel_path.clone(),
            shoot_abs_path: shoot_abs_path.clone(),
            items: Vec::new(),
            root_slot_count: 0,
            selected_slot_count: 0,
            rejected_slot_count: 0,
            trash_skipped_count: 0,
            already_present_count: 0,
            will_write_manifest: false,
        };

        for item in items {
            let draft = drafts.get(&item.id).cloned().unwrap_or_default();
            if draft.mark == Mark::Trash {
                planned_shoot.trash_skipped_count += 1;
                plan.trash_skipped_count += 1;
                planned_shoot.items.push(PlannedIngestItem {
                    item_id: item.id.clone(),
                    fingerprint: item.fingerprint.clone(),
                    original_stem: item.stem.clone(),
                    resolved_stem: item.stem.clone(),
                    slot: FolderSlot::Trash,
                    mark: Mark::Trash,
                    edit: EditParams::default(),
                    capture_time: item.capture_time,
                    exif: item.exif.clone(),
                    date_source: item.date_source,
                    files_to_copy: Vec::new(),
                    already_present: false,
                    skipped_trash: true,
                });
                continue;
            }

            let slot = match draft.mark {
                Mark::Keep => FolderSlot::Selected,
                Mark::Reject => FolderSlot::Rejected,
                Mark::Unmarked => FolderSlot::Root,
                Mark::Trash => unreachable!(),
            };
            let effective_edit = if item.jpeg.is_some() {
                draft.edit
            } else {
                EditParams::default()
            };
            let dest_dir = slot_dir(&shoot_abs_path, slot);
            let planned_item = plan_item_in_shoot(
                &shoot_rel_path,
                &dest_dir,
                item,
                slot,
                draft.mark,
                effective_edit,
                &existing_files,
                &mut reserved_names,
                &mut plan.renames,
            );

            if planned_item.date_source != IngestDateSource::Exif {
                plan.mtime_fallback_count += 1;
            }
            if planned_item.already_present {
                planned_shoot.already_present_count += 1;
                plan.already_present_count += 1;
            } else if !planned_item.files_to_copy.is_empty() {
                plan.total_items_to_copy += 1;
                plan.total_files_to_copy += planned_item.files_to_copy.len();
                plan.total_bytes_to_copy += planned_item
                    .files_to_copy
                    .iter()
                    .map(|f| f.source.size_bytes)
                    .sum::<u64>();
                if !planned_item.edit.is_identity() {
                    planned_shoot.will_write_manifest = true;
                }
                match slot {
                    FolderSlot::Root => planned_shoot.root_slot_count += 1,
                    FolderSlot::Selected => planned_shoot.selected_slot_count += 1,
                    FolderSlot::Rejected => planned_shoot.rejected_slot_count += 1,
                    FolderSlot::Trash => {}
                }
            }

            planned_shoot.items.push(planned_item);
        }

        plan.shoots.push(planned_shoot);
    }

    if let Some(avail) = effective_available_bytes
        && plan.total_bytes_to_copy > avail
    {
        plan.refusals.push(IngestRefusal::InsufficientSpace {
            required_bytes: plan.total_bytes_to_copy,
            available_bytes: avail,
        });
    }

    plan
}

fn slot_dir(shoot_abs_path: &Path, slot: FolderSlot) -> PathBuf {
    match slot.subdir_name() {
        Some(sub) => shoot_abs_path.join(sub),
        None => shoot_abs_path.to_path_buf(),
    }
}

fn scan_existing_shoot_files(shoot_abs_path: &Path) -> BTreeMap<String, PathBuf> {
    let mut map = BTreeMap::new();
    for slot in [
        FolderSlot::Selected,
        FolderSlot::Rejected,
        FolderSlot::Trash,
        FolderSlot::Root,
    ] {
        let dir = slot_dir(shoot_abs_path, slot);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() && !ft.is_symlink() {
                continue;
            }
            let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            map.entry(lower).or_insert_with(|| entry.path());
        }
    }
    map
}

fn file_ext_preserving_case(file_name: &str) -> &str {
    file_name.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("")
}

fn make_filename(stem: &str, ext: &str) -> String {
    if ext.is_empty() {
        stem.to_string()
    } else {
        format!("{stem}.{ext}")
    }
}

fn files_have_identical_content(src: &IngestFileRef, dst_path: &Path) -> bool {
    let Ok(dst_meta) = std::fs::metadata(dst_path) else {
        return false;
    };
    if !dst_meta.is_file() || dst_meta.len() != src.size_bytes {
        return false;
    }
    let Ok((src_len, src_hash)) = sha256_file(&src.path) else {
        return false;
    };
    let Ok((dst_len, dst_hash)) = sha256_file(dst_path) else {
        return false;
    };
    src_len == dst_len && src_hash == dst_hash
}

#[allow(clippy::too_many_arguments)]
fn plan_item_in_shoot(
    shoot_rel_path: &str,
    dest_dir: &Path,
    item: &IngestItem,
    slot: FolderSlot,
    mark: Mark,
    edit: EditParams,
    existing_files: &BTreeMap<String, PathBuf>,
    reserved_names: &mut HashSet<String>,
    renames: &mut Vec<IngestRename>,
) -> PlannedIngestItem {
    let mut members: Vec<(&IngestFileRef, bool)> = Vec::with_capacity(2);
    if let Some(jpeg) = &item.jpeg {
        members.push((jpeg, true));
    }
    if let Some(raw) = &item.raw {
        members.push((raw, false));
    }

    // Evaluate whether each member is new, identical to an existing disk file, or colliding.
    let mut all_identical_on_disk = !members.is_empty();
    let mut has_collision = false;
    let mut collision_reason = String::new();
    let mut skip_identical = vec![false; members.len()];

    for (idx, (file, _)) in members.iter().enumerate() {
        let candidate_name = make_filename(&item.stem, file_ext_preserving_case(&file.file_name));
        let lower = candidate_name.to_ascii_lowercase();

        if reserved_names.contains(&lower) {
            all_identical_on_disk = false;
            has_collision = true;
            collision_reason = format!("duplicate filename {candidate_name} in ingest batch");
            break;
        }
        if let Some(existing_path) = existing_files.get(&lower) {
            if files_have_identical_content(file, existing_path) {
                skip_identical[idx] = true;
            } else {
                all_identical_on_disk = false;
                has_collision = true;
                collision_reason = format!(
                    "existing file {} in target shoot has different content",
                    existing_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or(candidate_name)
                );
                break;
            }
        } else {
            all_identical_on_disk = false;
        }
    }

    if all_identical_on_disk {
        return PlannedIngestItem {
            item_id: item.id.clone(),
            fingerprint: item.fingerprint.clone(),
            original_stem: item.stem.clone(),
            resolved_stem: item.stem.clone(),
            slot,
            mark,
            edit,
            capture_time: item.capture_time,
            exif: item.exif.clone(),
            date_source: item.date_source,
            files_to_copy: Vec::new(),
            already_present: true,
            skipped_trash: false,
        };
    }

    let resolved_stem = if has_collision {
        let mut suffix = 2u32;
        loop {
            let candidate_stem = format!("{}_{suffix}", item.stem);
            let reserved_conflict = members.iter().any(|(file, _)| {
                let candidate_name =
                    make_filename(&candidate_stem, file_ext_preserving_case(&file.file_name));
                reserved_names.contains(&candidate_name.to_ascii_lowercase())
            });
            if !reserved_conflict {
                let matches_existing_disambiguated = members.iter().all(|(file, _)| {
                    let candidate_name =
                        make_filename(&candidate_stem, file_ext_preserving_case(&file.file_name));
                    let lower = candidate_name.to_ascii_lowercase();
                    existing_files.get(&lower).is_some_and(|existing_path| {
                        files_have_identical_content(file, existing_path)
                    })
                });
                if matches_existing_disambiguated {
                    return PlannedIngestItem {
                        item_id: item.id.clone(),
                        fingerprint: item.fingerprint.clone(),
                        original_stem: item.stem.clone(),
                        resolved_stem: candidate_stem,
                        slot,
                        mark,
                        edit,
                        capture_time: item.capture_time,
                        exif: item.exif.clone(),
                        date_source: item.date_source,
                        files_to_copy: Vec::new(),
                        already_present: true,
                        skipped_trash: false,
                    };
                }

                let clear = members.iter().all(|(file, _)| {
                    let candidate_name =
                        make_filename(&candidate_stem, file_ext_preserving_case(&file.file_name));
                    let lower = candidate_name.to_ascii_lowercase();
                    !existing_files.contains_key(&lower)
                });
                if clear {
                    renames.push(IngestRename {
                        shoot_rel_path: shoot_rel_path.to_string(),
                        original_stem: item.stem.clone(),
                        resolved_stem: candidate_stem.clone(),
                        reason: collision_reason,
                    });
                    break candidate_stem;
                }
            }
            suffix += 1;
        }
    } else {
        item.stem.clone()
    };

    let mut files_to_copy = Vec::new();
    for (idx, (file, is_jpeg)) in members.into_iter().enumerate() {
        if !has_collision && skip_identical[idx] {
            continue;
        }
        let dest_file_name =
            make_filename(&resolved_stem, file_ext_preserving_case(&file.file_name));
        reserved_names.insert(dest_file_name.to_ascii_lowercase());
        files_to_copy.push(PlannedIngestFile {
            source: file.clone(),
            dest_path: dest_dir.join(&dest_file_name),
            dest_file_name,
            is_jpeg,
        });
    }

    PlannedIngestItem {
        item_id: item.id.clone(),
        fingerprint: item.fingerprint.clone(),
        original_stem: item.stem.clone(),
        resolved_stem,
        slot,
        mark,
        edit,
        capture_time: item.capture_time,
        exif: item.exif.clone(),
        date_source: item.date_source,
        files_to_copy,
        already_present: false,
        skipped_trash: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ingest::tests::{make_exif_jpeg, make_minimal_fuji_raf};
    use crate::ingest::{IngestSource, MountedIngestSource};
    use tempfile::TempDir;

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn default_ingest_root_prefers_flagged_online_root() {
        let dir = TempDir::new().unwrap();
        let r1 = dir.path().join("r1");
        let r2 = dir.path().join("r2");
        let offline = dir.path().join("offline");
        std::fs::create_dir_all(&r1).unwrap();
        std::fs::create_dir_all(&r2).unwrap();

        let roots = vec![
            LibraryRoot {
                name: "Archive".into(),
                path: r1,
                ingest_default: false,
            },
            LibraryRoot {
                name: "Offline".into(),
                path: offline,
                ingest_default: true,
            },
            LibraryRoot {
                name: "Current".into(),
                path: r2,
                ingest_default: true,
            },
        ];

        let online = online_ingest_roots(&roots);
        assert_eq!(online.len(), 2);
        assert_eq!(default_ingest_root_index(&online), Some(1));
        assert_eq!(online[1].name, "Current");
    }

    #[test]
    fn plans_date_shoots_skips_identical_and_suffixes_collisions_on_both_pair_files() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();

        let jpg_same = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
        let jpg_diff = make_exif_jpeg(24, 16, "2026:12:22 09:00:00");
        let raf_diff = make_minimal_fuji_raf(&jpg_diff);
        let jpg_other_day = make_exif_jpeg(16, 16, "2026:12:23 11:00:00");

        write_file(&card.join("DCIM/100_FUJI/SAME0001.JPG"), &jpg_same);
        write_file(&card.join("DCIM/100_FUJI/COLL0002.JPG"), &jpg_diff);
        write_file(&card.join("DCIM/100_FUJI/COLL0002.RAF"), &raf_diff);
        write_file(&card.join("DCIM/100_FUJI/NEXT0003.JPG"), &jpg_other_day);

        // Existing identical file in selected/ -> skipped
        write_file(
            &lib.join("2026/2026-12-22/selected/SAME0001.JPG"),
            &jpg_same,
        );
        // Existing content-different file in rejected/ -> collision forces _2 on BOTH JPG + RAF
        write_file(
            &lib.join("2026/2026-12-22/rejected/COLL0002.JPG"),
            b"different-jpg",
        );

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_options(&scan, "Main", &lib, fallback, Some(100_000_000));

        assert!(plan.is_executable());
        assert_eq!(plan.shoots.len(), 2);
        assert_eq!(plan.shoots[0].shoot_rel_path, "2026/2026-12-22");
        assert_eq!(plan.shoots[1].shoot_rel_path, "2026/2026-12-23");
        assert_eq!(plan.already_present_count, 1);
        assert_eq!(plan.total_items_to_copy, 2);
        assert_eq!(plan.total_files_to_copy, 3);
        assert_eq!(plan.renames.len(), 1);
        assert_eq!(plan.renames[0].original_stem, "COLL0002");
        assert_eq!(plan.renames[0].resolved_stem, "COLL0002_2");

        let coll_item = plan.shoots[0]
            .items
            .iter()
            .find(|i| i.original_stem == "COLL0002")
            .unwrap();
        let dest_names: Vec<_> = coll_item
            .files_to_copy
            .iter()
            .map(|f| f.dest_file_name.as_str())
            .collect();
        assert_eq!(dest_names, vec!["COLL0002_2.JPG", "COLL0002_2.RAF"]);
    }

    #[test]
    fn insufficient_free_space_refuses_plan() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();
        let jpg = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
        write_file(&card.join("DCIM/100_FUJI/A.JPG"), &jpg);

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_options(&scan, "Main", &lib, fallback, Some(1));

        assert!(!plan.is_executable());
        assert!(matches!(
            plan.refusals.as_slice(),
            [IngestRefusal::InsufficientSpace { .. }]
        ));
    }

    #[test]
    fn same_stem_across_subfolders_disambiguates_second_item_in_same_shoot() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();

        let jpg_a = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
        let jpg_b = make_exif_jpeg(24, 16, "2026:12:22 09:00:00");
        write_file(&card.join("DCIM/100_FUJI/DSCF0001.JPG"), &jpg_a);
        write_file(&card.join("DCIM/101_FUJI/DSCF0001.JPG"), &jpg_b);

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_options(&scan, "Main", &lib, fallback, Some(100_000_000));

        assert_eq!(plan.shoots.len(), 1);
        assert_eq!(plan.total_items_to_copy, 2);
        assert_eq!(plan.renames.len(), 1);
        assert_eq!(plan.renames[0].resolved_stem, "DSCF0001_2");
    }

    #[test]
    fn plan_routes_marks_to_slots_skips_trash_and_tracks_lazy_manifest_flag() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();

        let jpg_keep = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
        let jpg_reject = make_exif_jpeg(16, 16, "2026:12:22 08:01:00");
        let jpg_trash = make_exif_jpeg(16, 16, "2026:12:22 08:02:00");
        let jpg_unmarked = make_exif_jpeg(16, 16, "2026:12:22 08:03:00");
        let raf_only = make_minimal_fuji_raf(&make_exif_jpeg(16, 16, "2026:12:22 08:04:00"));
        let jpg_edited = make_exif_jpeg(16, 16, "2026:12:23 09:00:00");

        write_file(&card.join("DCIM/100_FUJI/A_KEEP.JPG"), &jpg_keep);
        write_file(&card.join("DCIM/100_FUJI/B_REJ.JPG"), &jpg_reject);
        write_file(&card.join("DCIM/100_FUJI/C_TRASH.JPG"), &jpg_trash);
        write_file(&card.join("DCIM/100_FUJI/D_ROOT.JPG"), &jpg_unmarked);
        write_file(&card.join("DCIM/100_FUJI/E_RAW.RAF"), &raf_only);
        write_file(&card.join("DCIM/100_FUJI/F_EDIT.JPG"), &jpg_edited);

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let mut drafts = BTreeMap::new();
        drafts.insert(
            "dcim/100_fuji/a_keep".to_string(),
            IngestItemDraft {
                mark: Mark::Keep,
                edit: EditParams::default(),
            },
        );
        drafts.insert(
            "dcim/100_fuji/b_rej".to_string(),
            IngestItemDraft {
                mark: Mark::Reject,
                edit: EditParams::default(),
            },
        );
        drafts.insert(
            "dcim/100_fuji/c_trash".to_string(),
            IngestItemDraft {
                mark: Mark::Trash,
                edit: EditParams {
                    exposure_ev: 1.5,
                    ..Default::default()
                },
            },
        );
        drafts.insert(
            "dcim/100_fuji/e_raw".to_string(),
            IngestItemDraft {
                mark: Mark::Keep,
                edit: EditParams {
                    exposure_ev: 1.0,
                    ..Default::default()
                },
            },
        );
        drafts.insert(
            "dcim/100_fuji/f_edit".to_string(),
            IngestItemDraft {
                mark: Mark::Keep,
                edit: EditParams {
                    exposure_ev: 0.5,
                    rotate_90: 1,
                    ..Default::default()
                },
            },
        );

        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_drafts_and_options(
            &scan,
            "Main",
            &lib,
            &drafts,
            fallback,
            Some(100_000_000),
        );

        assert!(plan.is_executable());
        assert_eq!(plan.trash_skipped_count, 1);
        assert_eq!(plan.total_items_to_copy, 5);
        assert_eq!(plan.total_files_to_copy, 5);

        // Day 1: culling marks only (+ ignored edit on Trash & RAW-only) -> no manifest write!
        let day1 = &plan.shoots[0];
        assert_eq!(day1.shoot_rel_path, "2026/2026-12-22");
        assert_eq!(day1.selected_slot_count, 2);
        assert_eq!(day1.rejected_slot_count, 1);
        assert_eq!(day1.root_slot_count, 1);
        assert_eq!(day1.trash_skipped_count, 1);
        assert!(!day1.will_write_manifest);

        let trashed = day1
            .items
            .iter()
            .find(|i| i.original_stem == "C_TRASH")
            .unwrap();
        assert!(trashed.skipped_trash);
        assert!(trashed.files_to_copy.is_empty());
        assert!(trashed.edit.is_identity());

        let raw_item = day1
            .items
            .iter()
            .find(|i| i.original_stem == "E_RAW")
            .unwrap();
        assert!(raw_item.edit.is_identity());

        // Day 2: edited JPEG -> manifest will be written lazily.
        let day2 = &plan.shoots[1];
        assert_eq!(day2.shoot_rel_path, "2026/2026-12-23");
        assert_eq!(day2.selected_slot_count, 1);
        assert!(day2.will_write_manifest);
    }

    #[test]
    fn trash_only_batch_is_executable_and_does_not_reserve_filename() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();

        let jpg_1 = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
        let jpg_2 = make_exif_jpeg(24, 16, "2026:12:22 09:00:00");
        write_file(&card.join("DCIM/100_FUJI/DUP.JPG"), &jpg_1);
        write_file(&card.join("DCIM/101_FUJI/DUP.JPG"), &jpg_2);

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let mut drafts = BTreeMap::new();
        drafts.insert(
            "dcim/100_fuji/dup".to_string(),
            IngestItemDraft {
                mark: Mark::Trash,
                edit: Default::default(),
            },
        );
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let plan = plan_ingest_with_drafts_and_options(
            &scan,
            "Main",
            &lib,
            &drafts,
            fallback,
            Some(100_000_000),
        );
        assert!(plan.is_executable());
        assert_eq!(plan.trash_skipped_count, 1);
        // Because the first DUP was Trash-skipped, the second DUP keeps its original name!
        assert!(plan.renames.is_empty());
        assert_eq!(plan.total_files_to_copy, 1);
    }

    #[test]
    fn exclusions_hide_handled_items_and_cleared_cache_recognizes_disambiguated_on_disk_files() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();

        let jpg_orig = make_exif_jpeg(16, 16, "2026:12:22 08:00:00");
        let jpg_rollover_saved = make_exif_jpeg(24, 16, "2026:12:22 09:00:00");
        let jpg_rollover_new = make_exif_jpeg(32, 16, "2026:12:22 10:00:00");

        write_file(&card.join("DCIM/100_FUJI/IMG.JPG"), &jpg_orig);
        write_file(&card.join("DCIM/101_FUJI/IMG.JPG"), &jpg_rollover_saved);
        write_file(&card.join("DCIM/102_FUJI/IMG.JPG"), &jpg_rollover_new);

        // Existing files across different slots, including previously disambiguated IMG_2.JPG!
        write_file(&lib.join("2026/2026-12-22/trash/IMG.JPG"), &jpg_orig);
        write_file(
            &lib.join("2026/2026-12-22/selected/IMG_2.JPG"),
            &jpg_rollover_saved,
        );

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();

        // With empty exclusions (cleared cache), 4-slot check skips IMG (in trash/) and IMG_2 (in selected/)!
        let plan_cleared =
            plan_ingest_with_options(&scan, "Main", &lib, fallback, Some(100_000_000));
        assert_eq!(plan_cleared.already_present_count, 2);
        assert_eq!(plan_cleared.total_items_to_copy, 1);
        assert_eq!(plan_cleared.renames.len(), 1);
        assert_eq!(plan_cleared.renames[0].resolved_stem, "IMG_3");

        // With exclusions active, handled item is excluded before planning.
        let mut excluded = HashSet::new();
        excluded.insert("dcim/100_fuji/img".to_string());
        let plan_excl = plan_ingest_with_drafts_exclusions_and_options(
            &scan,
            "Main",
            &lib,
            &BTreeMap::new(),
            &excluded,
            fallback,
            Some(100_000_000),
        );
        assert_eq!(plan_excl.excluded_handled_count, 1);
        assert_eq!(plan_excl.already_present_count, 1);
        assert_eq!(plan_excl.total_items_to_copy, 1);
    }

    #[test]
    fn normalize_shoot_slug_accepts_valid_slugs_and_rejects_unsafe_input() {
        assert_eq!(
            normalize_shoot_slug("Lofoten Trip"),
            Ok("lofoten-trip".into())
        );
        assert_eq!(
            normalize_shoot_slug("  wedding -- 01  "),
            Ok("wedding-01".into())
        );
        assert_eq!(
            normalize_shoot_slug("winter_2026.1"),
            Ok("winter_2026.1".into())
        );

        for bad in [
            "", "   ", "../evil", "a/b", "a\\b", ".hidden", "bad!", "a..b",
        ] {
            assert!(
                normalize_shoot_slug(bad).is_err(),
                "expected slug {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn batch_selection_and_named_shoot_group_multiday_and_merge_incrementally() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("LIB");
        std::fs::create_dir_all(&lib).unwrap();

        let priv_1 = make_exif_jpeg(16, 16, "2026:12:20 07:00:00");
        let trip_1 = make_exif_jpeg(16, 16, "2026:12:20 08:00:00");
        let trip_2 = make_exif_jpeg(24, 16, "2026:12:21 09:00:00");
        let priv_2 = make_exif_jpeg(16, 16, "2026:12:21 10:00:00");
        write_file(&card.join("DCIM/100_FUJI/PRIV_1.JPG"), &priv_1);
        write_file(&card.join("DCIM/100_FUJI/TRIP_1.JPG"), &trip_1);
        write_file(&card.join("DCIM/100_FUJI/TRIP_2.JPG"), &trip_2);
        write_file(&card.join("DCIM/100_FUJI/PRIV_2.JPG"), &priv_2);

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
        let mut selected = HashSet::new();
        selected.insert("dcim/100_fuji/trip_1".to_string());
        selected.insert("dcim/100_fuji/trip_2".to_string());

        let mode = IngestTargetMode::NamedShoot {
            slug: "Lofoten Trip".into(),
            anchor_date: None,
        };
        let plan = plan_ingest_batch_with_options(
            &scan,
            "Main",
            &lib,
            &BTreeMap::new(),
            &HashSet::new(),
            Some(&selected),
            &mode,
            fallback,
            Some(100_000_000),
        );

        assert!(plan.is_executable());
        assert_eq!(plan.selected_batch_count, Some(2));
        assert_eq!(plan.shoots.len(), 1);
        assert_eq!(
            plan.shoots[0].shoot_rel_path,
            "2026/2026-12-20-lofoten-trip"
        );
        assert_eq!(plan.total_items_to_copy, 2);

        // Existing TRIP_1 in selected/ of that Named Shoot is recognized on incremental merge.
        write_file(
            &lib.join("2026/2026-12-20-lofoten-trip/selected/TRIP_1.JPG"),
            &trip_1,
        );
        let plan_merge = plan_ingest_batch_with_options(
            &scan,
            "Main",
            &lib,
            &BTreeMap::new(),
            &HashSet::new(),
            Some(&selected),
            &mode,
            fallback,
            Some(100_000_000),
        );
        assert_eq!(plan_merge.already_present_count, 1);
        assert_eq!(plan_merge.total_items_to_copy, 1);
    }

    #[test]
    fn reservations_disambiguate_cross_batch_filename_collisions_and_deduct_free_space() {
        let dir = TempDir::new().unwrap();
        let card = dir.path().join("CARD");
        let lib = dir.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();

        let jpg_1 = make_exif_jpeg(16, 16, "2026:12:20 08:00:00");
        let jpg_2 = make_exif_jpeg(24, 16, "2026:12:20 09:00:00");
        write_file(&card.join("DCIM/100_FUJI/DSCF0001.JPG"), &jpg_1);
        write_file(&card.join("DCIM/101_FUJI/DSCF0001.JPG"), &jpg_2);

        let scan = MountedIngestSource::new(card).scan().unwrap();
        let id_1 = scan
            .items
            .iter()
            .find(|i| i.rel_dir == Path::new("DCIM/100_FUJI"))
            .unwrap()
            .id
            .clone();
        let id_2 = scan
            .items
            .iter()
            .find(|i| i.rel_dir == Path::new("DCIM/101_FUJI"))
            .unwrap()
            .id
            .clone();
        let fallback = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();

        let mut sel1 = HashSet::new();
        sel1.insert(id_1);
        let plan1 = plan_ingest_batch_with_reservations_and_options(
            &scan,
            "Main",
            &lib,
            &BTreeMap::new(),
            &HashSet::new(),
            Some(&sel1),
            &IngestTargetMode::ByDate,
            &IngestReservations::default(),
            fallback,
            Some(100_000),
        );
        assert!(plan1.is_executable());
        assert_eq!(plan1.renames.len(), 0);

        let mut reservations = IngestReservations::default();
        reservations.record_plan(&plan1);

        let mut sel2 = HashSet::new();
        sel2.insert(id_2);
        let plan2 = plan_ingest_batch_with_reservations_and_options(
            &scan,
            "Main",
            &lib,
            &BTreeMap::new(),
            &HashSet::new(),
            Some(&sel2),
            &IngestTargetMode::ByDate,
            &reservations,
            fallback,
            Some(plan1.total_bytes_to_copy + 10_000),
        );
        assert!(plan2.is_executable());
        assert_eq!(plan2.renames.len(), 1);
        assert_eq!(plan2.renames[0].resolved_stem, "DSCF0001_2");
        assert_eq!(plan2.available_bytes, Some(10_000));

        // Combined bytes exceed tight free-space budget -> InsufficientSpace refusal.
        let tight_plan = plan_ingest_batch_with_reservations_and_options(
            &scan,
            "Main",
            &lib,
            &BTreeMap::new(),
            &HashSet::new(),
            Some(&sel2),
            &IngestTargetMode::ByDate,
            &reservations,
            fallback,
            Some(plan1.total_bytes_to_copy + 1),
        );
        assert!(!tight_plan.is_executable());
        assert!(
            tight_plan
                .refusals
                .iter()
                .any(|r| matches!(r, IngestRefusal::InsufficientSpace { .. }))
        );
    }
}
