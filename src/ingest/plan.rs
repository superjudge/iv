use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use chrono::{Datelike, Local, NaiveDate};

use crate::config::LibraryRoot;
use crate::fs_atomic::{TargetLeafKind, ensure_no_symlink_components, sha256_file};
use crate::model::FolderSlot;

use super::{IngestDateSource, IngestFileRef, IngestItem, IngestScan};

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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedIngestItem {
    pub item_id: String,
    pub original_stem: String,
    pub resolved_stem: String,
    pub slot: FolderSlot,
    pub date_source: IngestDateSource,
    pub files_to_copy: Vec<PlannedIngestFile>,
    pub already_present: bool,
}

/// All items grouped into one target **Shoot** (`<YYYY>/<YYYY-MM-DD>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedIngestShoot {
    pub shoot_rel_path: String,
    pub shoot_abs_path: PathBuf,
    pub items: Vec<PlannedIngestItem>,
    pub root_slot_count: usize,
    pub selected_slot_count: usize,
    pub rejected_slot_count: usize,
    pub already_present_count: usize,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngestPlan {
    pub target_root_name: String,
    pub target_root_path: PathBuf,
    pub shoots: Vec<PlannedIngestShoot>,
    pub total_items_to_copy: usize,
    pub total_files_to_copy: usize,
    pub total_bytes_to_copy: u64,
    pub available_bytes: Option<u64>,
    pub already_present_count: usize,
    pub mtime_fallback_count: usize,
    pub renames: Vec<IngestRename>,
    pub video_count: usize,
    pub video_examples: Vec<String>,
    pub refusals: Vec<IngestRefusal>,
}

impl IngestPlan {
    /// Returns `true` when there are no refusals and at least one file to copy.
    pub fn is_executable(&self) -> bool {
        self.refusals.is_empty() && self.total_files_to_copy > 0
    }
}

/// Builds a dry-run [`IngestPlan`] using today's local date as fallback and live disk free space.
pub fn plan_ingest(
    scan: &IngestScan,
    target_root_name: &str,
    target_root_path: &Path,
) -> IngestPlan {
    let fallback_today = Local::now().date_naive();
    let avail = available_disk_bytes(target_root_path);
    plan_ingest_with_options(
        scan,
        target_root_name,
        target_root_path,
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
    let mut plan = IngestPlan {
        target_root_name: target_root_name.to_string(),
        target_root_path: target_root_path.to_path_buf(),
        shoots: Vec::new(),
        total_items_to_copy: 0,
        total_files_to_copy: 0,
        total_bytes_to_copy: 0,
        available_bytes,
        already_present_count: 0,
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

    let mut groups: BTreeMap<NaiveDate, Vec<&IngestItem>> = BTreeMap::new();
    for item in &scan.items {
        let date = item.capture_date(fallback_today);
        groups.entry(date).or_default().push(item);
    }

    for (date, items) in groups {
        let year_str = format!("{:04}", date.year());
        let date_str = format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day());
        let shoot_rel_path = format!("{year_str}/{date_str}");
        let shoot_abs_path = target_root_path.join(&shoot_rel_path);

        if let Err(err) = ensure_no_symlink_components(
            target_root_path,
            &[year_str.as_str(), date_str.as_str()],
            TargetLeafKind::Dir,
        ) {
            plan.refusals.push(IngestRefusal::UnsafePath(format!(
                "{shoot_rel_path}: {err}"
            )));
            continue;
        }

        let existing_files = scan_existing_shoot_files(&shoot_abs_path);
        let mut reserved_names: HashSet<String> = HashSet::new();

        let mut planned_shoot = PlannedIngestShoot {
            shoot_rel_path: shoot_rel_path.clone(),
            shoot_abs_path: shoot_abs_path.clone(),
            items: Vec::new(),
            root_slot_count: 0,
            selected_slot_count: 0,
            rejected_slot_count: 0,
            already_present_count: 0,
        };

        for item in items {
            let slot = FolderSlot::Root;
            let dest_dir = slot_dir(&shoot_abs_path, slot);
            let planned_item = plan_item_in_shoot(
                &shoot_rel_path,
                &dest_dir,
                item,
                slot,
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

    if let Some(avail) = available_bytes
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

fn plan_item_in_shoot(
    shoot_rel_path: &str,
    dest_dir: &Path,
    item: &IngestItem,
    slot: FolderSlot,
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
            original_stem: item.stem.clone(),
            resolved_stem: item.stem.clone(),
            slot,
            date_source: item.date_source,
            files_to_copy: Vec::new(),
            already_present: true,
        };
    }

    let resolved_stem = if has_collision {
        let mut suffix = 2u32;
        loop {
            let candidate_stem = format!("{}_{suffix}", item.stem);
            let clear = members.iter().all(|(file, _)| {
                let candidate_name =
                    make_filename(&candidate_stem, file_ext_preserving_case(&file.file_name));
                let lower = candidate_name.to_ascii_lowercase();
                !reserved_names.contains(&lower) && !existing_files.contains_key(&lower)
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
        original_stem: item.stem.clone(),
        resolved_stem,
        slot,
        date_source: item.date_source,
        files_to_copy,
        already_present: false,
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
}
