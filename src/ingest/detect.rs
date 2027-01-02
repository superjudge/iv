use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::decode::{is_jpeg_ext, is_raw_ext};

use super::is_video_ext;

/// Transport kind of a discovered **Ingest Source**.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IngestSourceKind {
    #[default]
    Mounted,
    Mtp,
}

/// A mounted volume or passive USB MTP/PTP device discovered as a candidate **Ingest Source**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedIngestSource {
    pub label: String,
    pub root_path: PathBuf,
    pub photo_count: usize,
    pub video_count: usize,
    pub kind: IngestSourceKind,
}

/// A parsed mount table entry (from `/proc/mounts` on Linux).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountEntry {
    pub device: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
}

/// Decodes octal escape sequences (such as `\040`, `\011`, `\012`, `\134`) in `/proc/mounts`.
pub fn unescape_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'7').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let val = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(val);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses Linux `/proc/mounts` content into structured [`MountEntry`] values.
pub fn parse_proc_mounts(content: &str) -> Vec<MountEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split_ascii_whitespace();
        let (Some(device), Some(mount_point), Some(fs_type)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        entries.push(MountEntry {
            device: unescape_mount_path(device),
            mount_point: PathBuf::from(unescape_mount_path(mount_point)),
            fs_type: fs_type.to_string(),
        });
    }
    entries
}

/// Returns `true` when `entry` represents a plausible mounted camera card or removable volume.
pub fn is_candidate_ingest_mount(entry: &MountEntry) -> bool {
    const IGNORED_FS_TYPES: &[&str] = &[
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "tmpfs",
        "cgroup",
        "cgroup2",
        "pstore",
        "bpf",
        "tracefs",
        "debugfs",
        "securityfs",
        "configfs",
        "fusectl",
        "mqueue",
        "hugetlbfs",
        "ramfs",
        "overlay",
        "squashfs",
        "autofs",
        "nsfs",
        "efivarfs",
        "rpc_pipefs",
        "nfsd",
        "binfmt_misc",
        "fuse.portal",
        "fuse.gvfsd-fuse",
    ];
    const ALLOWED_FS_TYPES: &[&str] = &[
        "vfat", "exfat", "fat", "msdos", "ntfs", "ntfs3", "fuseblk", "ext2", "ext3", "ext4",
        "btrfs", "xfs", "hfs", "hfsplus", "apfs", "udf", "iso9660",
    ];

    let fs_lower = entry.fs_type.to_ascii_lowercase();
    if IGNORED_FS_TYPES.contains(&fs_lower.as_str()) {
        return false;
    }
    if !ALLOWED_FS_TYPES.contains(&fs_lower.as_str()) {
        return false;
    }

    let path = entry.mount_point.as_path();
    let exact_ignored = [
        "/", "/boot", "/efi", "/home", "/var", "/usr", "/tmp", "/etc", "/nix", "/snap", "/proc",
        "/sys", "/dev", "/opt",
    ];
    if exact_ignored.iter().any(|p| path == Path::new(p)) {
        return false;
    }

    let prefix_ignored = [
        "/boot",
        "/efi",
        "/var",
        "/usr",
        "/nix",
        "/snap",
        "/proc",
        "/sys",
        "/dev",
        "/opt",
        "/run/credentials",
        "/run/user",
    ];
    !prefix_ignored.iter().any(|p| path.starts_with(p))
}

fn find_dcim_dir(mount_path: &Path) -> Option<PathBuf> {
    let exact = mount_path.join("DCIM");
    if exact.is_dir() {
        return Some(exact);
    }
    let lower = mount_path.join("dcim");
    if lower.is_dir() {
        return Some(lower);
    }
    let entries = fs::read_dir(mount_path).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().eq_ignore_ascii_case("dcim") {
            let path = entry.path();
            if path.is_dir() {
                return Some(path);
            }
        }
    }
    None
}

fn count_dcim_media(
    dir: &Path,
    dcim_root: &Path,
    visited: &mut HashSet<PathBuf>,
    photo_pairs: &mut HashSet<(String, String)>,
    video_count: &mut usize,
) {
    let canonical = match fs::canonicalize(dir) {
        Ok(p) => p,
        Err(_) => return,
    };
    if !visited.insert(canonical) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name_os = entry.file_name();
        let name = name_os.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            count_dcim_media(&path, dcim_root, visited, photo_pairs, video_count);
            continue;
        }
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if is_jpeg_ext(ext) || is_raw_ext(ext) {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let rel_dir = path
                .parent()
                .and_then(|p| p.strip_prefix(dcim_root).ok())
                .map(|p| p.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default();
            photo_pairs.insert((rel_dir, stem.to_ascii_lowercase()));
        } else if is_video_ext(ext) {
            *video_count += 1;
        }
    }
}

/// Inspects a single directory for a `DCIM/` folder and counts distinct photos and videos without reading EXIF.
pub fn inspect_ingest_source_dir(mount_path: &Path) -> Option<DetectedIngestSource> {
    if !mount_path.is_dir() {
        return None;
    }
    let dcim_dir = find_dcim_dir(mount_path)?;

    let mut visited = HashSet::new();
    let mut photo_pairs = HashSet::new();
    let mut video_count = 0usize;
    count_dcim_media(
        &dcim_dir,
        &dcim_dir,
        &mut visited,
        &mut photo_pairs,
        &mut video_count,
    );

    let label = mount_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| mount_path.display().to_string());

    Some(DetectedIngestSource {
        label,
        root_path: mount_path.to_path_buf(),
        photo_count: photo_pairs.len(),
        video_count,
        kind: IngestSourceKind::Mounted,
    })
}

/// Inspects candidate mount paths, deduplicating and sorting discovered **Ingest Sources**.
pub fn detect_ingest_sources_from_paths(paths: &[PathBuf]) -> Vec<DetectedIngestSource> {
    let mut seen = HashSet::new();
    let mut sources = Vec::new();
    for path in paths {
        let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if !seen.insert(canonical) {
            continue;
        }
        if let Some(source) = inspect_ingest_source_dir(path) {
            sources.push(source);
        }
    }
    sources.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.root_path.cmp(&b.root_path))
    });
    sources
}

/// Scans mounted volumes on the current platform for camera cards / removable storage with `DCIM/`.
pub fn detect_mounted_ingest_sources() -> Vec<DetectedIngestSource> {
    #[cfg(target_os = "linux")]
    {
        let Ok(content) = fs::read_to_string("/proc/mounts") else {
            return Vec::new();
        };
        let paths: Vec<PathBuf> = parse_proc_mounts(&content)
            .into_iter()
            .filter(is_candidate_ingest_mount)
            .map(|e| e.mount_point)
            .collect();
        detect_ingest_sources_from_paths(&paths)
    }

    #[cfg(target_os = "macos")]
    {
        let Ok(entries) = fs::read_dir("/Volumes") else {
            return Vec::new();
        };
        let paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        detect_ingest_sources_from_paths(&paths)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn unescape_mount_path_decodes_octal_escapes() {
        assert_eq!(
            unescape_mount_path("/media/user/FUJI\\040CARD"),
            "/media/user/FUJI CARD"
        );
        assert_eq!(
            unescape_mount_path("/mnt/a\\011b\\012c\\134d"),
            "/mnt/a\tb\nc\\d"
        );
        // Non-octal or truncated backslash sequences are preserved verbatim.
        assert_eq!(unescape_mount_path("/mnt/x\\999y\\12"), "/mnt/x\\999y\\12");
    }

    #[test]
    fn parse_and_filter_proc_mounts_keeps_only_removable_candidates() {
        let content = "\
proc /proc proc rw,nosuid,nodev,noexec,relatime 0 0
sysfs /sys sysfs rw,nosuid,nodev,noexec,relatime 0 0
/dev/nvme0n1p2 / ext4 rw,relatime 0 0
/dev/nvme0n1p1 /boot/efi vfat rw,relatime 0 0
/dev/nvme0n1p3 /home ext4 rw,relatime 0 0
tmpfs /run/user/1000 tmpfs rw,nosuid,nodev,relatime 0 0
/dev/sda1 /media/user/EOS\\040DIGITAL vfat rw,nosuid,nodev,relatime 0 0
/dev/sdb1 /run/media/user/FUJI_X100 exfat rw,nosuid,nodev,relatime 0 0
/dev/sdc1 /mnt/backup ext4 rw,relatime 0 0
/dev/loop0 /snap/core/1234 squashfs ro,nodev,relatime 0 0
overlay /var/lib/docker/overlay2 overlay rw 0 0
portal /run/user/1000/doc fuse.portal rw 0 0
gvfsd-fuse /run/user/1000/gvfs fuse.gvfsd-fuse rw 0 0
/dev/sdd1 /var/cache/data ext4 rw 0 0
";
        let entries = parse_proc_mounts(content);
        assert_eq!(entries.len(), 14);
        assert_eq!(
            entries[6].mount_point,
            PathBuf::from("/media/user/EOS DIGITAL")
        );

        let kept: Vec<String> = entries
            .into_iter()
            .filter(is_candidate_ingest_mount)
            .map(|e| e.mount_point.to_string_lossy().into_owned())
            .collect();

        assert_eq!(
            kept,
            vec![
                "/media/user/EOS DIGITAL",
                "/run/media/user/FUJI_X100",
                "/mnt/backup",
            ]
        );
    }

    #[test]
    fn inspect_and_detect_sources_counts_pairs_videos_and_filters_non_dcim() {
        let tmp = TempDir::new().unwrap();

        let card_a = tmp.path().join("FUJI_CARD");
        let sub_a = card_a.join("DCIM").join("100_FUJI");
        fs::create_dir_all(&sub_a).unwrap();
        fs::write(sub_a.join("DSCF0001.JPG"), b"jpg").unwrap();
        fs::write(sub_a.join("DSCF0001.RAF"), b"raf").unwrap();
        fs::write(sub_a.join("DSCF0002.raf"), b"raf2").unwrap();
        fs::write(sub_a.join("DSCF0003.MP4"), b"vid").unwrap();
        fs::write(sub_a.join(".DSCF9999.JPG"), b"hidden").unwrap();

        // Same stem in a different subfolder counts as a distinct photo.
        let sub_b = card_a.join("DCIM").join("101_FUJI");
        fs::create_dir_all(&sub_b).unwrap();
        fs::write(sub_b.join("DSCF0001.jpg"), b"jpg_other_dir").unwrap();

        // Lowercase dcim/ is also accepted.
        let card_b = tmp.path().join("alpha_card");
        fs::create_dir_all(card_b.join("dcim")).unwrap();
        fs::write(card_b.join("dcim").join("IMG_0001.JPEG"), b"jpg").unwrap();

        // Mount without DCIM/ is ignored.
        let plain_drive = tmp.path().join("BACKUP_DRIVE");
        fs::create_dir_all(plain_drive.join("documents")).unwrap();
        fs::write(plain_drive.join("documents").join("note.txt"), b"hi").unwrap();

        let missing = tmp.path().join("DOES_NOT_EXIST");

        // Duplicate entry for card_a should be deduplicated.
        let sources = detect_ingest_sources_from_paths(&[
            card_a.clone(),
            card_a.clone(),
            plain_drive,
            card_b.clone(),
            missing,
        ]);

        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].label, "alpha_card");
        assert_eq!(sources[0].root_path, card_b);
        assert_eq!(sources[0].photo_count, 1);
        assert_eq!(sources[0].video_count, 0);

        assert_eq!(sources[1].label, "FUJI_CARD");
        assert_eq!(sources[1].root_path, card_a);
        assert_eq!(sources[1].photo_count, 3);
        assert_eq!(sources[1].video_count, 1);
    }
}
