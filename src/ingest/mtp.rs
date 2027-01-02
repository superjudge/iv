use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::NaiveDateTime;
use futures::executor::block_on;
use mtp_rs::mtp::{
    ByteRange, DateTime as MtpDateTime, MtpDevice, MtpDeviceInfo, ObjectHandle, Storage,
};
use sha2::{Digest, Sha256};

use crate::decode::{is_jpeg_ext, is_raw_ext};
use crate::fs_atomic::{
    CopyOutcome, MoveOutcome, copy_file_atomic_no_overwrite, create_unique_temp_file,
    move_file_no_overwrite, normalized_parent, sync_dir,
};
use crate::model::ExifSummary;

use super::detect::{DetectedIngestSource, IngestSourceKind};
use super::{
    IngestCopyOutcome, IngestDateSource, IngestError, IngestFileRef, IngestItem, IngestScan,
    IngestSource, MAX_VIDEO_EXAMPLES, compare_ingest_items, is_video_ext,
};

/// URI scheme prefix identifying native MTP/PTP **Ingest Sources**.
pub const MTP_URI_SCHEME: &str = "mtp://";

static NEXT_SESSION_NONCE: AtomicU64 = AtomicU64::new(1);

/// Returns `true` when `path` refers to bare `"mtp"` shorthand or an `mtp://` source URI.
pub fn is_mtp_source_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let trimmed = raw.trim();
    trimmed.eq_ignore_ascii_case("mtp")
        || trimmed.starts_with(MTP_URI_SCHEME)
        || trimmed.starts_with("mtp:")
}

/// Formats a canonical `mtp://<device_key>` URI path.
pub fn format_mtp_uri(device_key: &str) -> PathBuf {
    PathBuf::from(format!("{MTP_URI_SCHEME}{device_key}"))
}

/// Parses an MTP source path:
/// - `Some(None)` for bare `"mtp"` shorthand (open first connected device)
/// - `Some(Some(key))` for `mtp://<key>` or `mtp:<key>`
/// - `None` for regular filesystem paths
pub fn parse_mtp_device_key(path: &Path) -> Option<Option<&str>> {
    let raw = path.to_str()?.trim();
    if raw.eq_ignore_ascii_case("mtp") {
        return Some(None);
    }
    if let Some(rest) = raw
        .strip_prefix(MTP_URI_SCHEME)
        .or_else(|| raw.strip_prefix("mtp:"))
    {
        let key = rest.trim().trim_end_matches('/');
        if key.is_empty() {
            return Some(None);
        }
        return Some(Some(key));
    }
    None
}

/// Parses a PTP/MTP datetime string (`YYYYMMDDTHHMMSS[.s][Z|±HHMM]`) into local wall-clock time.
pub fn parse_mtp_datetime(raw: &str) -> Option<NaiveDateTime> {
    let s = raw.trim();
    if s.len() < 15 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes.get(8).copied()? != b'T' && bytes.get(8).copied()? != b't' {
        return None;
    }
    let year: i32 = s.get(0..4)?.parse().ok()?;
    let month: u32 = s.get(4..6)?.parse().ok()?;
    let day: u32 = s.get(6..8)?.parse().ok()?;
    let hour: u32 = s.get(9..11)?.parse().ok()?;
    let minute: u32 = s.get(11..13)?.parse().ok()?;
    let second: u32 = s.get(13..15)?.parse().ok()?;
    chrono::NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, minute, second)
}

fn mtp_dt_to_naive(dt: MtpDateTime) -> Option<NaiveDateTime> {
    chrono::NaiveDate::from_ymd_opt(i32::from(dt.year), u32::from(dt.month), u32::from(dt.day))?
        .and_hms_opt(
            u32::from(dt.hour),
            u32::from(dt.minute),
            u32::from(dt.second),
        )
}

/// Extracts conflicting `mtp://` and `gphoto2://` URIs from `gio mount -l` output.
pub fn parse_gio_mtp_mounts(output: &str) -> Vec<String> {
    let mut uris = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        let candidate = trimmed
            .strip_prefix("default_location=")
            .or_else(|| trimmed.strip_prefix("activation_root="))
            .map(str::trim)
            .or_else(|| {
                if let Some(idx) = trimmed
                    .find("mtp://")
                    .or_else(|| trimmed.find("gphoto2://"))
                {
                    let rest = &trimmed[idx..];
                    let uri = rest.split_whitespace().next().unwrap_or(rest);
                    Some(uri.trim_end_matches(&[')', ',', ';'][..]))
                } else {
                    None
                }
            });
        if let Some(uri) = candidate
            && (uri.starts_with("mtp://") || uri.starts_with("gphoto2://"))
            && !uris.iter().any(|existing| existing == uri)
        {
            uris.push(uri.to_string());
        }
    }
    uris
}

fn list_gvfs_mtp_mounts() -> Vec<String> {
    let Ok(out) = std::process::Command::new("gio")
        .args(["mount", "-l"])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&out.stdout);
    parse_gio_mtp_mounts(&text)
}

/// Passive USB descriptor snapshot for a connected MTP/PTP device (no interface claim).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtpDeviceDescriptor {
    pub device_key: String,
    pub label: String,
    pub manufacturer: String,
    pub model: String,
    pub serial: Option<String>,
    pub location_id: u64,
    pub vendor_id: u16,
    pub product_id: u16,
}

impl MtpDeviceDescriptor {
    fn from_mtp_info(info: &MtpDeviceInfo) -> Self {
        let manufacturer = info
            .manufacturer
            .as_deref()
            .unwrap_or("")
            .trim()
            .to_string();
        let model = info.product.as_deref().unwrap_or("").trim().to_string();
        let label = format_device_label(&manufacturer, &model, info.vendor_id, info.product_id);
        let serial = info
            .serial_number
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let device_key = serial
            .clone()
            .unwrap_or_else(|| format!("usb-{}", info.location_id));
        Self {
            device_key,
            label,
            manufacturer,
            model,
            serial,
            location_id: info.location_id,
            vendor_id: info.vendor_id,
            product_id: info.product_id,
        }
    }

    pub fn fingerprint_device_id(&self) -> &str {
        self.serial
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(self.model.as_str())
    }
}

fn format_device_label(manufacturer: &str, model: &str, vid: u16, pid: u16) -> String {
    match (manufacturer.is_empty(), model.is_empty()) {
        (true, true) => format!("MTP Device ({vid:04x}:{pid:04x})"),
        (false, true) => manufacturer.to_string(),
        (true, false) => model.to_string(),
        (false, false) => {
            if model
                .to_ascii_lowercase()
                .starts_with(&manufacturer.to_ascii_lowercase())
            {
                model.to_string()
            } else {
                format!("{manufacturer} {model}")
            }
        }
    }
}

/// Summary of one storage exposed by an MTP/PTP device (e.g., Internal Memory or microSD).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtpStorageInfo {
    pub id: u64,
    pub label: String,
    pub free_bytes: u64,
    pub total_bytes: u64,
    pub has_dcim: bool,
}

/// Metadata for one file or folder reported by `GetObjectInfo` without downloading file bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtpObjectMeta {
    pub handle: u64,
    pub parent_handle: u64,
    pub storage_id: u64,
    pub file_name: String,
    pub rel_dir: PathBuf,
    pub is_folder: bool,
    pub size_bytes: u64,
    pub capture_time: Option<NaiveDateTime>,
}

/// Error returned when opening an MTP/PTP USB session fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtpOpenError {
    pub message: String,
    pub busy: bool,
    pub gvfs_uris: Vec<String>,
}

impl std::fmt::Display for MtpOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// Active single-owner MTP/PTP session (strictly read-only operations).
pub trait MtpSession: Send {
    fn device_descriptor(&self) -> &MtpDeviceDescriptor;
    fn list_storages(&mut self) -> Result<Vec<MtpStorageInfo>, IngestError>;
    fn scan_storage(&mut self, storage_id: u64) -> Result<Vec<MtpObjectMeta>, IngestError>;
    fn get_thumbnail(&mut self, handle: u64) -> Result<Option<Vec<u8>>, IngestError>;
    fn download_object_to_writer(
        &mut self,
        handle: u64,
        dst: &mut dyn Write,
    ) -> Result<u64, IngestError>;
}

/// Backend abstraction over USB MTP/PTP discovery, session opening, and GVFS mount release.
pub trait MtpBackend: Send + Sync + 'static {
    fn list_devices(&self) -> Vec<MtpDeviceDescriptor>;
    fn open_device(&self, device_key: Option<&str>) -> Result<Box<dyn MtpSession>, MtpOpenError>;
    fn release_gvfs_mounts(&self, uris: &[String]) -> Result<(), String>;
}

/// Production backend backed by pure-Rust `mtp-rs` (`nusb`).
#[derive(Debug, Default)]
pub struct RealMtpBackend;

impl MtpBackend for RealMtpBackend {
    fn list_devices(&self) -> Vec<MtpDeviceDescriptor> {
        let Ok(devices) = MtpDevice::list_devices() else {
            return Vec::new();
        };
        devices
            .iter()
            .map(MtpDeviceDescriptor::from_mtp_info)
            .collect()
    }

    fn open_device(&self, device_key: Option<&str>) -> Result<Box<dyn MtpSession>, MtpOpenError> {
        let infos = MtpDevice::list_devices().map_err(|e| MtpOpenError {
            message: format!("Failed to enumerate USB MTP devices: {e}"),
            busy: false,
            gvfs_uris: Vec::new(),
        })?;
        let target = match device_key {
            Some(key) => infos
                .iter()
                .find(|info| {
                    let desc = MtpDeviceDescriptor::from_mtp_info(info);
                    desc.device_key == key
                        || desc.serial.as_deref() == Some(key)
                        || format!("usb-{}", info.location_id) == key
                })
                .ok_or_else(|| MtpOpenError {
                    message: format!("MTP device '{key}' is no longer connected"),
                    busy: false,
                    gvfs_uris: Vec::new(),
                })?,
            None => infos.first().ok_or_else(|| MtpOpenError {
                message: "No MTP device connected".to_string(),
                busy: false,
                gvfs_uris: Vec::new(),
            })?,
        };
        let desc = MtpDeviceDescriptor::from_mtp_info(target);
        let open_res = if let Some(serial) = target
            .serial_number
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            block_on(MtpDevice::open_by_serial(serial))
        } else {
            block_on(MtpDevice::open_by_location(target.location_id))
        };

        let device = open_res.map_err(|err| map_mtp_open_error(&desc, err))?;
        Ok(Box::new(RealMtpSession {
            desc,
            device,
            active_storage: None,
        }))
    }

    fn release_gvfs_mounts(&self, uris: &[String]) -> Result<(), String> {
        let mut errors = Vec::new();
        for uri in uris {
            let out = std::process::Command::new("gio")
                .args(["mount", "-u", uri])
                .output()
                .map_err(|e| format!("Failed to run 'gio mount -u': {e}"))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let detail = if !stderr.is_empty() { stderr } else { stdout };
                errors.push(format!("{uri}: {detail}"));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

fn map_mtp_open_error(desc: &MtpDeviceDescriptor, err: mtp_rs::Error) -> MtpOpenError {
    let raw = err.to_string();
    let lower = raw.to_ascii_lowercase();
    let busy = matches!(err, mtp_rs::Error::ExclusiveAccess | mtp_rs::Error::Busy)
        || lower.contains("busy")
        || lower.contains("claimed")
        || lower.contains("exclusive");
    if busy {
        let gvfs_uris = list_gvfs_mtp_mounts();
        let message = if gvfs_uris.is_empty() {
            format!(
                "{} is busy (claimed by another process). Close any file manager or camera app using it and retry.",
                desc.label
            )
        } else {
            format!(
                "{} is currently mounted by GVFS. Release GVFS to open it in iv.",
                desc.label
            )
        };
        return MtpOpenError {
            message,
            busy: true,
            gvfs_uris,
        };
    }
    if matches!(err, mtp_rs::Error::PermissionDenied) {
        return MtpOpenError {
            message: format!(
                "Permission denied opening {} (check Linux udev/uaccess rules for USB imaging devices).",
                desc.label
            ),
            busy: false,
            gvfs_uris: Vec::new(),
        };
    }
    MtpOpenError {
        message: format!("Failed to open {}: {raw}", desc.label),
        busy: false,
        gvfs_uris: Vec::new(),
    }
}

struct RealMtpSession {
    desc: MtpDeviceDescriptor,
    device: MtpDevice,
    active_storage: Option<Storage>,
}

impl RealMtpSession {
    fn find_storage(&self, storage_id: u64) -> Result<Storage, IngestError> {
        let storages = block_on(self.device.storages()).map_err(map_mtp_err)?;
        storages
            .into_iter()
            .find(|s| s.id().0 == storage_id)
            .ok_or_else(|| {
                IngestError::SourceNotFound(format_mtp_uri(&format!(
                    "{}/storage-{storage_id}",
                    self.desc.device_key
                )))
            })
    }

    fn walk_folder(
        storage: &Storage,
        parent: Option<ObjectHandle>,
        rel_dir: &Path,
        storage_id: u64,
        visited: &mut HashSet<u64>,
        out: &mut Vec<MtpObjectMeta>,
    ) -> Result<(), IngestError> {
        let objects = block_on(storage.list_objects(parent)).map_err(map_mtp_err)?;
        for obj in objects {
            let handle = obj.handle.0;
            let parent_handle = obj.parent.0;
            if obj.is_folder() {
                if obj.filename.starts_with('.') || !visited.insert(handle) {
                    continue;
                }
                let child_dir = rel_dir.join(&obj.filename);
                Self::walk_folder(
                    storage,
                    Some(obj.handle),
                    &child_dir,
                    storage_id,
                    visited,
                    out,
                )?;
            } else {
                if obj.filename.starts_with('.') {
                    continue;
                }
                let capture_time = obj.created.or(obj.modified).and_then(mtp_dt_to_naive);
                out.push(MtpObjectMeta {
                    handle,
                    parent_handle,
                    storage_id,
                    file_name: obj.filename,
                    rel_dir: rel_dir.to_path_buf(),
                    is_folder: false,
                    size_bytes: obj.size,
                    capture_time,
                });
            }
        }
        Ok(())
    }
}

fn map_mtp_err(err: mtp_rs::Error) -> IngestError {
    match err {
        mtp_rs::Error::Disconnected | mtp_rs::Error::NoDevice => {
            IngestError::SourceNotFound(PathBuf::from(MTP_URI_SCHEME))
        }
        other => IngestError::Io(std::io::Error::other(format!("MTP error: {other}"))),
    }
}

impl MtpSession for RealMtpSession {
    fn device_descriptor(&self) -> &MtpDeviceDescriptor {
        &self.desc
    }

    fn list_storages(&mut self) -> Result<Vec<MtpStorageInfo>, IngestError> {
        let storages = block_on(self.device.storages()).map_err(map_mtp_err)?;
        let mut out = Vec::with_capacity(storages.len());
        for storage in storages {
            let info = storage.info();
            let top = block_on(storage.list_objects(None)).unwrap_or_default();
            let has_dcim = top
                .iter()
                .any(|o| o.is_folder() && o.filename.eq_ignore_ascii_case("dcim"));
            let label = if !info.description.trim().is_empty() {
                info.description.trim().to_string()
            } else if !info.volume_identifier.trim().is_empty() {
                info.volume_identifier.trim().to_string()
            } else {
                format!("Storage {}", storage.id().0)
            };
            out.push(MtpStorageInfo {
                id: storage.id().0,
                label,
                free_bytes: info.free_space,
                total_bytes: info.total_capacity,
                has_dcim,
            });
        }
        Ok(out)
    }

    fn scan_storage(&mut self, storage_id: u64) -> Result<Vec<MtpObjectMeta>, IngestError> {
        let storage = self.find_storage(storage_id)?;
        let top = block_on(storage.list_objects(None)).map_err(map_mtp_err)?;
        let dcim_folder = top
            .iter()
            .find(|o| o.is_folder() && o.filename.eq_ignore_ascii_case("dcim"));
        let mut visited = HashSet::new();
        let mut out = Vec::new();
        if let Some(dcim) = dcim_folder {
            visited.insert(dcim.handle.0);
            Self::walk_folder(
                &storage,
                Some(dcim.handle),
                Path::new(&dcim.filename),
                storage_id,
                &mut visited,
                &mut out,
            )?;
        } else {
            for obj in top {
                if obj.filename.starts_with('.') {
                    continue;
                }
                if obj.is_folder() {
                    if !visited.insert(obj.handle.0) {
                        continue;
                    }
                    let child_dir = PathBuf::from(&obj.filename);
                    Self::walk_folder(
                        &storage,
                        Some(obj.handle),
                        &child_dir,
                        storage_id,
                        &mut visited,
                        &mut out,
                    )?;
                } else {
                    let capture_time = obj.created.or(obj.modified).and_then(mtp_dt_to_naive);
                    out.push(MtpObjectMeta {
                        handle: obj.handle.0,
                        parent_handle: obj.parent.0,
                        storage_id,
                        file_name: obj.filename,
                        rel_dir: PathBuf::new(),
                        is_folder: false,
                        size_bytes: obj.size,
                        capture_time,
                    });
                }
            }
        }
        self.active_storage = Some(storage);
        Ok(out)
    }

    fn get_thumbnail(&mut self, handle: u64) -> Result<Option<Vec<u8>>, IngestError> {
        if self.active_storage.is_none() {
            let Some(s) = block_on(self.device.storages())
                .map_err(map_mtp_err)?
                .into_iter()
                .next()
            else {
                return Ok(None);
            };
            self.active_storage = Some(s);
        }
        let storage = self.active_storage.as_ref().expect("active storage set");
        match block_on(storage.thumbnail(ObjectHandle(handle))) {
            Ok(bytes) if !bytes.is_empty() => Ok(Some(bytes)),
            Ok(_) => Ok(None),
            Err(
                mtp_rs::Error::Unsupported
                | mtp_rs::Error::InvalidData { .. }
                | mtp_rs::Error::NotFound,
            ) => Ok(None),
            Err(other) => Err(map_mtp_err(other)),
        }
    }

    fn download_object_to_writer(
        &mut self,
        handle: u64,
        dst: &mut dyn Write,
    ) -> Result<u64, IngestError> {
        if self.active_storage.is_none() {
            let Some(s) = block_on(self.device.storages())
                .map_err(map_mtp_err)?
                .into_iter()
                .next()
            else {
                return Err(IngestError::SourceNotFound(PathBuf::from(MTP_URI_SCHEME)));
            };
            self.active_storage = Some(s);
        }
        let storage = self.active_storage.as_ref().expect("active storage set");
        let mut dl = block_on(storage.download(ObjectHandle(handle), ByteRange::Full))
            .map_err(map_mtp_err)?;
        let mut total = 0u64;
        while let Some(chunk_res) = block_on(dl.next_chunk()) {
            let chunk = chunk_res.map_err(map_mtp_err)?;
            dst.write_all(&chunk)?;
            total += chunk.len() as u64;
        }
        Ok(total)
    }
}

/// Result of opening and scanning an MTP **Ingest Source**.
#[derive(Debug, Clone)]
pub struct MtpOpenScanResult {
    pub source_uri: PathBuf,
    pub scan: IngestScan,
}

/// Failure outcome of opening or scanning an MTP **Ingest Source**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtpScanError {
    pub message: String,
    pub busy: bool,
    pub gvfs_uris: Vec<String>,
}

impl From<MtpOpenError> for MtpScanError {
    fn from(err: MtpOpenError) -> Self {
        Self {
            message: err.message,
            busy: err.busy,
            gvfs_uris: err.gvfs_uris,
        }
    }
}

impl From<IngestError> for MtpScanError {
    fn from(err: IngestError) -> Self {
        Self {
            message: err.to_string(),
            busy: false,
            gvfs_uris: Vec::new(),
        }
    }
}

/// Asynchronous preview/thumbnail events drained by `IvApp::poll_background`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MtpHostEvent {
    ThumbReady { item_id: String, path: PathBuf },
    ThumbFailed { item_id: String },
    FullReady { item_id: String, path: PathBuf },
    FullFailed { item_id: String, error: String },
}

enum ControlCmd {
    OpenAndScan {
        device_key: Option<String>,
        storage_id: Option<u64>,
        reply: crossbeam_channel::Sender<Result<MtpOpenScanResult, MtpScanError>>,
    },
    ReleaseGvfs {
        uris: Vec<String>,
        reply: crossbeam_channel::Sender<Result<(), String>>,
    },
    CloseSession,
}

enum InteractiveCmd {
    FetchThumb {
        generation: u64,
        item_id: String,
        handle: u64,
        dst_path: PathBuf,
    },
    FetchFull {
        generation: u64,
        item_id: String,
        handle: u64,
        dst_path: PathBuf,
        expected_size: u64,
    },
}

struct CopyCmd {
    handle: u64,
    cached_preview_path: PathBuf,
    expected_size: u64,
    dst_path: PathBuf,
    reply: crossbeam_channel::Sender<Result<IngestCopyOutcome, IngestError>>,
}

struct PrefetchCmd {
    generation: u64,
    item_id: String,
    handle: u64,
    dst_path: PathBuf,
    expected_size: u64,
}

#[derive(Default)]
struct QueueState {
    shutdown: bool,
    generation: u64,
    active_copies: usize,
    control: VecDeque<ControlCmd>,
    interactive: VecDeque<InteractiveCmd>,
    copies: VecDeque<CopyCmd>,
    prefetch: VecDeque<PrefetchCmd>,
}

enum NextWork {
    Shutdown,
    Control(ControlCmd),
    Interactive(InteractiveCmd),
    Copy(CopyCmd),
    Prefetch(PrefetchCmd),
}

struct WorkerShared {
    backend: Arc<dyn MtpBackend>,
    queue: Mutex<QueueState>,
    cv: Condvar,
    events_tx: crossbeam_channel::Sender<MtpHostEvent>,
    events_rx: crossbeam_channel::Receiver<MtpHostEvent>,
    preview_root: PathBuf,
    active_cache_dir: Mutex<Option<PathBuf>>,
    repaint_cb: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

fn default_mtp_preview_root() -> PathBuf {
    if let Some(proj) = directories::ProjectDirs::from("", "", "iv") {
        proj.cache_dir().join("mtp_previews")
    } else {
        std::env::temp_dir().join("iv-mtp-previews")
    }
}

fn sanitize_cache_filename(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Computes the deterministic zero-download metadata fingerprint for an MTP item.
pub fn compute_mtp_fingerprint(
    device_id: &str,
    storage_label: &str,
    rel_dir: &Path,
    file_name: &str,
    size_bytes: u64,
    capture_time: Option<NaiveDateTime>,
) -> String {
    let mut hasher = Sha256::new();
    let rel = rel_dir.to_string_lossy().replace('\\', "/");
    let ts = capture_time
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S").to_string())
        .unwrap_or_default();
    let payload = format!("mtp|{device_id}|{storage_label}|{rel}/{file_name}|{size_bytes}|{ts}");
    hasher.update(payload.as_bytes());
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

struct MtpPairBuilder {
    jpeg: Option<(String, IngestFileRef)>,
    raw: Option<(String, IngestFileRef)>,
}

/// Builds an [`IngestScan`] from `GetObjectInfo` metadata without downloading any file bytes.
pub fn build_mtp_ingest_scan(
    device: &MtpDeviceDescriptor,
    storages: &[MtpStorageInfo],
    active_storage_id: u64,
    objects: Vec<MtpObjectMeta>,
    cache_dir: &Path,
) -> IngestScan {
    let storage_label = storages
        .iter()
        .find(|s| s.id == active_storage_id)
        .map(|s| s.label.as_str())
        .unwrap_or("Storage");

    let mut grouped: BTreeMap<(PathBuf, String), MtpPairBuilder> = BTreeMap::new();
    let mut video_count = 0usize;
    let mut video_examples = Vec::new();
    let full_dir = cache_dir.join("full");

    for obj in objects {
        if obj.is_folder {
            continue;
        }
        let path_for_ext = Path::new(&obj.file_name);
        let Some(ext) = path_for_ext.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if is_video_ext(ext) {
            video_count += 1;
            if video_examples.len() < MAX_VIDEO_EXAMPLES {
                video_examples.push(obj.file_name);
            }
            continue;
        }
        let is_jpeg = is_jpeg_ext(ext);
        let is_raw = !is_jpeg && is_raw_ext(ext);
        if !is_jpeg && !is_raw {
            continue;
        }
        let Some(stem) = path_for_ext
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let preview_path = full_dir.join(format!(
            "{}_{}",
            obj.handle,
            sanitize_cache_filename(&obj.file_name)
        ));
        let file_ref = IngestFileRef {
            path: preview_path,
            file_name: obj.file_name,
            size_bytes: obj.size_bytes,
            mtime: obj.capture_time,
            mtp_handle: Some(obj.handle),
        };
        let key = (obj.rel_dir.clone(), stem.to_ascii_lowercase());
        let builder = grouped.entry(key).or_insert(MtpPairBuilder {
            jpeg: None,
            raw: None,
        });
        if is_jpeg {
            builder.jpeg = Some((stem, file_ref));
        } else {
            builder.raw = Some((stem, file_ref));
        }
    }

    let mut items: Vec<IngestItem> = grouped
        .into_iter()
        .map(|((rel_dir, stem_lower), builder)| {
            let stem = builder
                .jpeg
                .as_ref()
                .or(builder.raw.as_ref())
                .map(|(s, _)| s.clone())
                .unwrap_or_else(|| stem_lower.clone());
            let jpeg = builder.jpeg.map(|(_, f)| f);
            let raw = builder.raw.map(|(_, f)| f);
            let primary = jpeg.as_ref().or(raw.as_ref()).expect("non-empty pair");
            let capture_time = primary.mtime.or_else(|| raw.as_ref().and_then(|r| r.mtime));
            let date_source = if capture_time.is_some() {
                IngestDateSource::Exif
            } else {
                IngestDateSource::Unknown
            };
            let total_bytes = jpeg.as_ref().map_or(0, |f| f.size_bytes)
                + raw.as_ref().map_or(0, |f| f.size_bytes);
            let fingerprint = compute_mtp_fingerprint(
                device.fingerprint_device_id(),
                storage_label,
                &rel_dir,
                &primary.file_name,
                primary.size_bytes,
                capture_time,
            );
            let rel_prefix = rel_dir
                .to_string_lossy()
                .replace('\\', "/")
                .to_ascii_lowercase();
            let id = if rel_prefix.is_empty() {
                stem_lower
            } else {
                format!("{rel_prefix}/{stem_lower}")
            };
            IngestItem {
                id,
                rel_dir,
                stem,
                jpeg,
                raw,
                capture_time,
                date_source,
                exif: ExifSummary::default(),
                total_bytes,
                fingerprint,
            }
        })
        .collect();

    items.sort_by(compare_ingest_items);

    let source_label = if storages.len() >= 2 {
        format!("{} ({storage_label})", device.label)
    } else {
        device.label.clone()
    };

    IngestScan {
        source_label,
        source_root: Some(format_mtp_uri(&device.device_key)),
        items,
        video_count,
        video_examples,
        mtp_storages: storages.to_vec(),
        active_mtp_storage_id: Some(active_storage_id),
    }
}

fn choose_default_storage_id(storages: &[MtpStorageInfo]) -> Option<u64> {
    storages
        .iter()
        .find(|s| s.has_dcim)
        .or_else(|| storages.first())
        .map(|s| s.id)
}

fn stream_download_to_path_atomic(
    session: &mut dyn MtpSession,
    handle: u64,
    dst: &Path,
) -> Result<u64, IngestError> {
    if dst.exists() {
        return Ok(std::fs::metadata(dst).map_or(0, |m| m.len()));
    }
    let parent = normalized_parent(dst).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let leaf = dst
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("mtp-dl"));
    let (mut tmp_guard, mut tmp_file) = create_unique_temp_file(parent, leaf, "tmp")?;
    let written = session.download_object_to_writer(handle, &mut tmp_file)?;
    tmp_file.flush()?;
    tmp_file.sync_all()?;
    drop(tmp_file);
    match move_file_no_overwrite(tmp_guard.path(), dst)? {
        MoveOutcome::Moved => {
            tmp_guard.disarm();
            let _ = sync_dir(parent);
            Ok(written)
        }
        MoveOutcome::Collision => Ok(written),
    }
}

fn copy_object_atomic(
    session: Option<&mut Box<dyn MtpSession>>,
    handle: u64,
    cached_preview_path: &Path,
    expected_size: u64,
    dst: &Path,
) -> Result<IngestCopyOutcome, IngestError> {
    if dst.exists() {
        return Ok(IngestCopyOutcome::Collision);
    }
    // Reuse already-fetched local full preview if exact size matches (zero extra USB transfer).
    if let Ok(meta) = std::fs::metadata(cached_preview_path)
        && meta.is_file()
        && meta.len() == expected_size
    {
        return match copy_file_atomic_no_overwrite(cached_preview_path, dst)? {
            CopyOutcome::Copied(bytes) => Ok(IngestCopyOutcome::Copied(bytes)),
            CopyOutcome::Collision => Ok(IngestCopyOutcome::Collision),
        };
    }

    let Some(session) = session else {
        return Err(IngestError::SourceNotFound(PathBuf::from(MTP_URI_SCHEME)));
    };
    let parent = normalized_parent(dst).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let leaf = dst
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("mtp-copy"));
    let (mut tmp_guard, mut tmp_file) = create_unique_temp_file(parent, leaf, "tmp")?;
    let written = session.download_object_to_writer(handle, &mut tmp_file)?;
    tmp_file.flush()?;
    tmp_file.sync_all()?;
    drop(tmp_file);
    match move_file_no_overwrite(tmp_guard.path(), dst)? {
        MoveOutcome::Moved => {
            tmp_guard.disarm();
            let _ = sync_dir(parent);
            Ok(IngestCopyOutcome::Copied(written))
        }
        MoveOutcome::Collision => Ok(IngestCopyOutcome::Collision),
    }
}

fn replace_active_cache_dir(shared: &WorkerShared) -> PathBuf {
    let nonce = NEXT_SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let dir = shared.preview_root.join(format!("s-{ts}-{nonce}"));
    let mut guard = shared.active_cache_dir.lock().unwrap();
    if let Some(old) = guard.replace(dir.clone()) {
        let _ = std::fs::remove_dir_all(old);
    }
    dir
}

fn notify_repaint(shared: &WorkerShared) {
    if let Some(cb) = shared.repaint_cb.lock().unwrap().as_ref() {
        cb();
    }
}

fn run_worker_loop(shared: Arc<WorkerShared>) {
    let mut session: Option<Box<dyn MtpSession>> = None;

    loop {
        let work = {
            let mut q = shared.queue.lock().unwrap();
            loop {
                if q.shutdown {
                    break NextWork::Shutdown;
                }
                if let Some(cmd) = q.control.pop_front() {
                    break NextWork::Control(cmd);
                }
                if let Some(cmd) = q.interactive.pop_front() {
                    break NextWork::Interactive(cmd);
                }
                if let Some(cmd) = q.copies.pop_front() {
                    break NextWork::Copy(cmd);
                }
                if q.active_copies == 0
                    && let Some(cmd) = q.prefetch.pop_front()
                {
                    break NextWork::Prefetch(cmd);
                }
                q = shared.cv.wait(q).unwrap();
            }
        };

        match work {
            NextWork::Shutdown => break,
            NextWork::Control(ControlCmd::CloseSession) => {
                session = None;
                let mut guard = shared.active_cache_dir.lock().unwrap();
                if let Some(old) = guard.take() {
                    let _ = std::fs::remove_dir_all(old);
                }
            }
            NextWork::Control(ControlCmd::ReleaseGvfs { uris, reply }) => {
                session = None;
                let res = shared.backend.release_gvfs_mounts(&uris);
                let _ = reply.send(res);
            }
            NextWork::Control(ControlCmd::OpenAndScan {
                device_key,
                storage_id,
                reply,
            }) => {
                let res = (|| -> Result<MtpOpenScanResult, MtpScanError> {
                    let need_open = match (&session, device_key.as_deref()) {
                        (Some(s), Some(k)) => s.device_descriptor().device_key != k,
                        (Some(_), None) => false,
                        (None, _) => true,
                    };
                    if need_open {
                        session = None;
                        session = Some(shared.backend.open_device(device_key.as_deref())?);
                    }
                    let sess = session.as_mut().expect("session opened");
                    let storages = sess.list_storages()?;
                    let chosen_id = storage_id
                        .filter(|id| storages.iter().any(|s| s.id == *id))
                        .or_else(|| choose_default_storage_id(&storages))
                        .ok_or_else(|| MtpScanError {
                            message: "MTP device exposes no storages".to_string(),
                            busy: false,
                            gvfs_uris: Vec::new(),
                        })?;
                    let objects = sess.scan_storage(chosen_id)?;
                    let cache_dir = replace_active_cache_dir(&shared);
                    let scan = build_mtp_ingest_scan(
                        sess.device_descriptor(),
                        &storages,
                        chosen_id,
                        objects,
                        &cache_dir,
                    );
                    let source_uri = format_mtp_uri(&sess.device_descriptor().device_key);
                    Ok(MtpOpenScanResult { source_uri, scan })
                })();
                let _ = reply.send(res);
                notify_repaint(&shared);
            }
            NextWork::Interactive(InteractiveCmd::FetchThumb {
                generation,
                item_id,
                handle,
                dst_path,
            }) => {
                if shared.queue.lock().unwrap().generation != generation {
                    continue;
                }
                if dst_path.is_file() {
                    let _ = shared.events_tx.send(MtpHostEvent::ThumbReady {
                        item_id,
                        path: dst_path,
                    });
                    notify_repaint(&shared);
                    continue;
                }
                let Some(sess) = session.as_mut() else {
                    let _ = shared.events_tx.send(MtpHostEvent::ThumbFailed { item_id });
                    continue;
                };
                match sess.get_thumbnail(handle) {
                    Ok(Some(bytes)) => {
                        if let Some(parent) = normalized_parent(&dst_path) {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if std::fs::write(&dst_path, bytes).is_ok() {
                            let _ = shared.events_tx.send(MtpHostEvent::ThumbReady {
                                item_id,
                                path: dst_path,
                            });
                        } else {
                            let _ = shared.events_tx.send(MtpHostEvent::ThumbFailed { item_id });
                        }
                    }
                    _ => {
                        let _ = shared.events_tx.send(MtpHostEvent::ThumbFailed { item_id });
                    }
                }
                notify_repaint(&shared);
            }
            NextWork::Interactive(InteractiveCmd::FetchFull {
                generation,
                item_id,
                handle,
                dst_path,
                expected_size,
            }) => {
                if shared.queue.lock().unwrap().generation != generation {
                    continue;
                }
                if let Ok(meta) = std::fs::metadata(&dst_path)
                    && meta.is_file()
                    && meta.len() == expected_size
                {
                    let _ = shared.events_tx.send(MtpHostEvent::FullReady {
                        item_id,
                        path: dst_path,
                    });
                    notify_repaint(&shared);
                    continue;
                }
                let Some(sess) = session.as_mut() else {
                    let _ = shared.events_tx.send(MtpHostEvent::FullFailed {
                        item_id,
                        error: "MTP device disconnected".to_string(),
                    });
                    continue;
                };
                match stream_download_to_path_atomic(sess.as_mut(), handle, &dst_path) {
                    Ok(_) => {
                        let _ = shared.events_tx.send(MtpHostEvent::FullReady {
                            item_id,
                            path: dst_path,
                        });
                    }
                    Err(err) => {
                        let _ = shared.events_tx.send(MtpHostEvent::FullFailed {
                            item_id,
                            error: err.to_string(),
                        });
                    }
                }
                notify_repaint(&shared);
            }
            NextWork::Copy(cmd) => {
                let res = copy_object_atomic(
                    session.as_mut(),
                    cmd.handle,
                    &cmd.cached_preview_path,
                    cmd.expected_size,
                    &cmd.dst_path,
                );
                let _ = cmd.reply.send(res);
            }
            NextWork::Prefetch(cmd) => {
                if shared.queue.lock().unwrap().generation != cmd.generation {
                    continue;
                }
                if let Ok(meta) = std::fs::metadata(&cmd.dst_path)
                    && meta.is_file()
                    && meta.len() == cmd.expected_size
                {
                    let _ = shared.events_tx.send(MtpHostEvent::FullReady {
                        item_id: cmd.item_id,
                        path: cmd.dst_path,
                    });
                    notify_repaint(&shared);
                    continue;
                }
                let Some(sess) = session.as_mut() else {
                    continue;
                };
                if stream_download_to_path_atomic(sess.as_mut(), cmd.handle, &cmd.dst_path).is_ok()
                {
                    let _ = shared.events_tx.send(MtpHostEvent::FullReady {
                        item_id: cmd.item_id,
                        path: cmd.dst_path,
                    });
                    notify_repaint(&shared);
                }
            }
        }
    }
}

/// Shared single-owner MTP device host with a 4-tier priority queue and disposable preview cache.
pub struct MtpHost {
    shared: Arc<WorkerShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Default for MtpHost {
    fn default() -> Self {
        Self::new(Arc::new(RealMtpBackend))
    }
}

impl MtpHost {
    /// Creates an [`MtpHost`] using `backend` and the default disposable cache directory.
    pub fn new(backend: Arc<dyn MtpBackend>) -> Self {
        Self::with_preview_root(backend, default_mtp_preview_root())
    }

    /// Creates an [`MtpHost`] storing temporary previews under `preview_root` (ideal for tests).
    pub fn with_preview_root(backend: Arc<dyn MtpBackend>, preview_root: PathBuf) -> Self {
        let (events_tx, events_rx) = crossbeam_channel::unbounded();
        let shared = Arc::new(WorkerShared {
            backend,
            queue: Mutex::new(QueueState::default()),
            cv: Condvar::new(),
            events_tx,
            events_rx,
            preview_root,
            active_cache_dir: Mutex::new(None),
            repaint_cb: Mutex::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("iv-mtp-worker".to_string())
            .spawn(move || run_worker_loop(worker_shared))
            .expect("failed to spawn MTP worker thread");
        Self {
            shared,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Installs a UI repaint callback invoked after async MTP preview/scan completions.
    pub fn set_repaint_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.shared.repaint_cb.lock().unwrap() = Some(cb);
    }

    /// Passively enumerates connected MTP/PTP devices without claiming any USB interface.
    pub fn detect_mtp_sources(&self) -> Vec<DetectedIngestSource> {
        self.shared
            .backend
            .list_devices()
            .into_iter()
            .map(|d| DetectedIngestSource {
                label: d.label,
                root_path: format_mtp_uri(&d.device_key),
                photo_count: 0,
                video_count: 0,
                kind: IngestSourceKind::Mtp,
            })
            .collect()
    }

    /// Returns the local disposable thumbnail cache path for an MTP object handle, if a session is open.
    pub fn thumb_cache_path(&self, handle: u64) -> Option<PathBuf> {
        let dir = self.shared.active_cache_dir.lock().unwrap().clone()?;
        Some(dir.join("thumb").join(format!("{handle}.jpg")))
    }

    /// Advances the preview generation and clears stale queued interactive/prefetch requests.
    pub fn bump_generation(&self) -> u64 {
        let mut q = self.shared.queue.lock().unwrap();
        q.generation = q.generation.wrapping_add(1);
        q.interactive.clear();
        q.prefetch.clear();
        q.generation
    }

    pub fn current_generation(&self) -> u64 {
        self.shared.queue.lock().unwrap().generation
    }

    /// Updates whether background copy batches are active (pausing background prefetch).
    pub fn set_copy_active(&self, active: bool) {
        let mut q = self.shared.queue.lock().unwrap();
        q.active_copies = usize::from(active);
        if active {
            q.prefetch.clear();
        }
        self.shared.cv.notify_one();
    }

    /// Opens `device_key` (or first connected device if `None`) and scans `storage_id`
    /// (auto-selecting the first storage containing `DCIM/` when `None`).
    pub fn open_and_scan_sync(
        &self,
        device_key: Option<String>,
        storage_id: Option<u64>,
    ) -> Result<MtpOpenScanResult, MtpScanError> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        {
            let mut q = self.shared.queue.lock().unwrap();
            q.generation = q.generation.wrapping_add(1);
            q.interactive.clear();
            q.prefetch.clear();
            q.control.push_back(ControlCmd::OpenAndScan {
                device_key,
                storage_id,
                reply: tx,
            });
            self.shared.cv.notify_one();
        }
        rx.recv().map_err(|_| MtpScanError {
            message: "MTP worker stopped".to_string(),
            busy: false,
            gvfs_uris: Vec::new(),
        })?
    }

    /// Releases conflicting GVFS mounts via `gio mount -u`.
    pub fn release_gvfs_sync(&self, uris: Vec<String>) -> Result<(), String> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        {
            let mut q = self.shared.queue.lock().unwrap();
            q.control
                .push_back(ControlCmd::ReleaseGvfs { uris, reply: tx });
            self.shared.cv.notify_one();
        }
        rx.recv()
            .unwrap_or_else(|_| Err("MTP worker stopped".to_string()))
    }

    /// Closes the active MTP session and removes its disposable preview cache.
    pub fn close_session(&self) {
        let mut q = self.shared.queue.lock().unwrap();
        q.generation = q.generation.wrapping_add(1);
        q.interactive.clear();
        q.prefetch.clear();
        q.control.push_back(ControlCmd::CloseSession);
        self.shared.cv.notify_one();
    }

    /// Queues an interactive PTP `GetThumb` fetch (priority 2).
    pub fn request_thumb(&self, item_id: String, handle: u64) -> Option<PathBuf> {
        let dst_path = self.thumb_cache_path(handle)?;
        let mut q = self.shared.queue.lock().unwrap();
        let generation = q.generation;
        q.interactive.push_back(InteractiveCmd::FetchThumb {
            generation,
            item_id,
            handle,
            dst_path: dst_path.clone(),
        });
        self.shared.cv.notify_one();
        Some(dst_path)
    }

    /// Queues an interactive full-resolution preview download for the active photo (priority 2).
    pub fn request_full_interactive(
        &self,
        item_id: String,
        handle: u64,
        dst_path: PathBuf,
        expected_size: u64,
    ) {
        let mut q = self.shared.queue.lock().unwrap();
        let generation = q.generation;
        q.interactive.push_front(InteractiveCmd::FetchFull {
            generation,
            item_id,
            handle,
            dst_path,
            expected_size,
        });
        self.shared.cv.notify_one();
    }

    /// Queues a background `[i-1 .. i+1]` preview prefetch (priority 4; ignored while copying).
    pub fn request_full_prefetch(
        &self,
        item_id: String,
        handle: u64,
        dst_path: PathBuf,
        expected_size: u64,
    ) {
        let mut q = self.shared.queue.lock().unwrap();
        if q.active_copies > 0 {
            return;
        }
        let generation = q.generation;
        q.prefetch.push_back(PrefetchCmd {
            generation,
            item_id,
            handle,
            dst_path,
            expected_size,
        });
        self.shared.cv.notify_one();
    }

    /// Copies one MTP object into `dst_path` at priority 3 (reusing local cached preview when exact size matches).
    pub fn copy_object_sync(
        &self,
        handle: u64,
        cached_preview_path: PathBuf,
        expected_size: u64,
        dst_path: PathBuf,
    ) -> Result<IngestCopyOutcome, IngestError> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        {
            let mut q = self.shared.queue.lock().unwrap();
            q.copies.push_back(CopyCmd {
                handle,
                cached_preview_path,
                expected_size,
                dst_path,
                reply: tx,
            });
            self.shared.cv.notify_one();
        }
        rx.recv()
            .map_err(|_| IngestError::Io(std::io::Error::other("MTP worker stopped during copy")))?
    }

    /// Drains pending preview/thumbnail completion events without blocking.
    pub fn poll_events(&self) -> Vec<MtpHostEvent> {
        self.shared.events_rx.try_iter().collect()
    }
}

impl Drop for MtpHost {
    fn drop(&mut self) {
        {
            let mut q = self.shared.queue.lock().unwrap();
            q.shutdown = true;
            self.shared.cv.notify_all();
        }
        if let Some(handle) = self.worker.lock().unwrap().take() {
            let _ = handle.join();
        }
        if let Some(dir) = self.shared.active_cache_dir.lock().unwrap().take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// [`IngestSource`] adapter delegating reads and copies to the shared serialized [`MtpHost`].
pub struct MtpIngestSource {
    host: Arc<MtpHost>,
    source_uri: PathBuf,
    label: String,
    storage_id: Option<u64>,
}

impl MtpIngestSource {
    pub fn new(
        host: Arc<MtpHost>,
        source_uri: PathBuf,
        label: String,
        storage_id: Option<u64>,
    ) -> Self {
        Self {
            host,
            source_uri,
            label,
            storage_id,
        }
    }
}

impl IngestSource for MtpIngestSource {
    fn label(&self) -> String {
        self.label.clone()
    }

    fn root_path(&self) -> Option<&Path> {
        Some(&self.source_uri)
    }

    fn scan(&self) -> Result<IngestScan, IngestError> {
        let key = parse_mtp_device_key(&self.source_uri)
            .flatten()
            .map(str::to_string);
        self.host
            .open_and_scan_sync(key, self.storage_id)
            .map(|r| r.scan)
            .map_err(|e| IngestError::Io(std::io::Error::other(e.message)))
    }

    fn copy_file_to(
        &self,
        file: &IngestFileRef,
        dst: &Path,
    ) -> Result<IngestCopyOutcome, IngestError> {
        let Some(handle) = file.mtp_handle else {
            return Err(IngestError::InvalidPlan(format!(
                "missing MTP object handle for '{}'",
                file.file_name
            )));
        };
        self.host.copy_object_sync(
            handle,
            file.path.clone(),
            file.size_bytes,
            dst.to_path_buf(),
        )
    }
}

/// Mock MTP/PTP backend simulating cameras like the Ricoh GR IV Monochrome for deterministic tests.
#[derive(Debug, Default)]
pub struct MockMtpBackend {
    state: Arc<Mutex<MockMtpState>>,
}

#[derive(Debug, Default)]
struct MockMtpState {
    devices: Vec<MockMtpDevice>,
    busy_gvfs_uris: Vec<String>,
    pub get_thumb_calls: usize,
    pub download_calls: HashMap<u64, usize>,
    pub release_gvfs_calls: usize,
}

#[derive(Debug, Clone)]
pub struct MockMtpDevice {
    pub descriptor: MtpDeviceDescriptor,
    pub storages: Vec<MockMtpStorage>,
}

#[derive(Debug, Clone)]
pub struct MockMtpStorage {
    pub info: MtpStorageInfo,
    pub objects: Vec<(MtpObjectMeta, Vec<u8>, Option<Vec<u8>>)>,
}

impl MockMtpBackend {
    pub fn new(devices: Vec<MockMtpDevice>) -> Self {
        Self {
            state: Arc::new(Mutex::new(MockMtpState {
                devices,
                ..Default::default()
            })),
        }
    }

    pub fn set_busy_gvfs_uris(&self, uris: Vec<String>) {
        self.state.lock().unwrap().busy_gvfs_uris = uris;
    }

    pub fn get_thumb_calls(&self) -> usize {
        self.state.lock().unwrap().get_thumb_calls
    }

    pub fn download_calls_for(&self, handle: u64) -> usize {
        self.state
            .lock()
            .unwrap()
            .download_calls
            .get(&handle)
            .copied()
            .unwrap_or(0)
    }

    pub fn total_download_calls(&self) -> usize {
        self.state.lock().unwrap().download_calls.values().sum()
    }

    pub fn release_gvfs_calls(&self) -> usize {
        self.state.lock().unwrap().release_gvfs_calls
    }
}

struct MockMtpSession {
    state: Arc<Mutex<MockMtpState>>,
    device_index: usize,
    desc: MtpDeviceDescriptor,
}

impl MtpBackend for MockMtpBackend {
    fn list_devices(&self) -> Vec<MtpDeviceDescriptor> {
        self.state
            .lock()
            .unwrap()
            .devices
            .iter()
            .map(|d| d.descriptor.clone())
            .collect()
    }

    fn open_device(&self, device_key: Option<&str>) -> Result<Box<dyn MtpSession>, MtpOpenError> {
        let st = self.state.lock().unwrap();
        let (idx, dev) = match device_key {
            Some(k) => st
                .devices
                .iter()
                .enumerate()
                .find(|(_, d)| d.descriptor.device_key == k)
                .ok_or_else(|| MtpOpenError {
                    message: format!("MTP device '{k}' not found"),
                    busy: false,
                    gvfs_uris: Vec::new(),
                })?,
            None => st
                .devices
                .iter()
                .enumerate()
                .next()
                .ok_or_else(|| MtpOpenError {
                    message: "No MTP device connected".to_string(),
                    busy: false,
                    gvfs_uris: Vec::new(),
                })?,
        };
        if !st.busy_gvfs_uris.is_empty() {
            return Err(MtpOpenError {
                message: format!(
                    "{} is currently mounted by GVFS. Release GVFS to open it in iv.",
                    dev.descriptor.label
                ),
                busy: true,
                gvfs_uris: st.busy_gvfs_uris.clone(),
            });
        }
        Ok(Box::new(MockMtpSession {
            state: Arc::clone(&self.state),
            device_index: idx,
            desc: dev.descriptor.clone(),
        }))
    }

    fn release_gvfs_mounts(&self, _uris: &[String]) -> Result<(), String> {
        let mut st = self.state.lock().unwrap();
        st.release_gvfs_calls += 1;
        st.busy_gvfs_uris.clear();
        Ok(())
    }
}

impl MtpSession for MockMtpSession {
    fn device_descriptor(&self) -> &MtpDeviceDescriptor {
        &self.desc
    }

    fn list_storages(&mut self) -> Result<Vec<MtpStorageInfo>, IngestError> {
        let st = self.state.lock().unwrap();
        Ok(st.devices[self.device_index]
            .storages
            .iter()
            .map(|s| s.info.clone())
            .collect())
    }

    fn scan_storage(&mut self, storage_id: u64) -> Result<Vec<MtpObjectMeta>, IngestError> {
        let st = self.state.lock().unwrap();
        let storage = st.devices[self.device_index]
            .storages
            .iter()
            .find(|s| s.info.id == storage_id)
            .ok_or_else(|| IngestError::SourceNotFound(PathBuf::from(MTP_URI_SCHEME)))?;
        Ok(storage.objects.iter().map(|(m, _, _)| m.clone()).collect())
    }

    fn get_thumbnail(&mut self, handle: u64) -> Result<Option<Vec<u8>>, IngestError> {
        let mut st = self.state.lock().unwrap();
        st.get_thumb_calls += 1;
        for storage in &st.devices[self.device_index].storages {
            if let Some((_, _, thumb)) = storage.objects.iter().find(|(m, _, _)| m.handle == handle)
            {
                return Ok(thumb.clone());
            }
        }
        Ok(None)
    }

    fn download_object_to_writer(
        &mut self,
        handle: u64,
        dst: &mut dyn Write,
    ) -> Result<u64, IngestError> {
        let bytes = {
            let mut st = self.state.lock().unwrap();
            *st.download_calls.entry(handle).or_insert(0) += 1;
            let mut found = None;
            for storage in &st.devices[self.device_index].storages {
                if let Some((_, data, _)) =
                    storage.objects.iter().find(|(m, _, _)| m.handle == handle)
                {
                    found = Some(data.clone());
                    break;
                }
            }
            found.ok_or_else(|| IngestError::SourceNotFound(PathBuf::from(MTP_URI_SCHEME)))?
        };
        dst.write_all(&bytes)?;
        Ok(bytes.len() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn sample_gr4_backend() -> Arc<MockMtpBackend> {
        let dt = parse_mtp_datetime("20270102T093000").unwrap();
        let jpg_bytes = b"jpeg-bytes-12345".to_vec();
        let dng_bytes = b"dng-bytes-67890123".to_vec();
        let thumb_bytes = b"thumb-jpg".to_vec();

        Arc::new(MockMtpBackend::new(vec![MockMtpDevice {
            descriptor: MtpDeviceDescriptor {
                device_key: "GR4-0001".into(),
                label: "RICOH GR IV Monochrome".into(),
                manufacturer: "RICOH".into(),
                model: "GR IV Monochrome".into(),
                serial: Some("GR4-0001".into()),
                location_id: 7,
                vendor_id: 0x05ca,
                product_id: 0x0401,
            },
            storages: vec![
                MockMtpStorage {
                    info: MtpStorageInfo {
                        id: 0x0001_0001,
                        label: "Empty Card".into(),
                        free_bytes: 1_000,
                        total_bytes: 2_000,
                        has_dcim: false,
                    },
                    objects: Vec::new(),
                },
                MockMtpStorage {
                    info: MtpStorageInfo {
                        id: 0x0002_0001,
                        label: "Internal Memory".into(),
                        free_bytes: 40_000_000_000,
                        total_bytes: 53_000_000_000,
                        has_dcim: true,
                    },
                    objects: vec![
                        (
                            MtpObjectMeta {
                                handle: 101,
                                parent_handle: 10,
                                storage_id: 0x0002_0001,
                                file_name: "R0000001.JPG".into(),
                                rel_dir: PathBuf::from("DCIM/100RICOH"),
                                is_folder: false,
                                size_bytes: jpg_bytes.len() as u64,
                                capture_time: Some(dt),
                            },
                            jpg_bytes.clone(),
                            Some(thumb_bytes),
                        ),
                        (
                            MtpObjectMeta {
                                handle: 102,
                                parent_handle: 10,
                                storage_id: 0x0002_0001,
                                file_name: "R0000001.DNG".into(),
                                rel_dir: PathBuf::from("DCIM/100RICOH"),
                                is_folder: false,
                                size_bytes: dng_bytes.len() as u64,
                                capture_time: Some(dt),
                            },
                            dng_bytes,
                            None,
                        ),
                    ],
                },
            ],
        }]))
    }

    #[test]
    fn parses_mtp_uris_datetimes_and_gio_mounts() {
        assert!(is_mtp_source_path(Path::new("mtp")));
        assert!(is_mtp_source_path(Path::new("mtp://GR4-0001")));
        assert!(!is_mtp_source_path(Path::new("/mnt/card")));

        assert_eq!(parse_mtp_device_key(Path::new("mtp")), Some(None));
        assert_eq!(
            parse_mtp_device_key(Path::new("mtp://GR4-0001")),
            Some(Some("GR4-0001"))
        );
        assert_eq!(parse_mtp_device_key(Path::new("/mnt/card")), None);

        assert_eq!(
            parse_mtp_datetime("20270102T093015.5+0100")
                .unwrap()
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            "2027-01-02 09:30:15"
        );
        assert!(parse_mtp_datetime("bad").is_none());

        let gio_out = "\
Mount(0): RICOH GR IV -> mtp://RICOH_GR_IV_001/\n\
  Type: GProxyMount\n\
  activation_root=gphoto2://[usb:001,005]/\n";
        assert_eq!(
            parse_gio_mtp_mounts(gio_out),
            vec!["mtp://RICOH_GR_IV_001/", "gphoto2://[usb:001,005]/"]
        );
    }

    #[test]
    fn host_handles_gvfs_busy_retry_zero_download_scan_and_cached_copy_reuse() {
        let backend = sample_gr4_backend();
        backend.set_busy_gvfs_uris(vec!["mtp://RICOH_GR_IV_001/".into()]);
        let tmp = TempDir::new().unwrap();
        let host = Arc::new(MtpHost::with_preview_root(
            backend.clone(),
            tmp.path().join("cache"),
        ));

        // Passive detection finds device without opening or hitting GVFS busy.
        let detected = host.detect_mtp_sources();
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].kind, IngestSourceKind::Mtp);
        assert_eq!(detected[0].label, "RICOH GR IV Monochrome");

        // First open fails with busy + GVFS URI.
        let err = host.open_and_scan_sync(None, None).unwrap_err();
        assert!(err.busy);
        assert_eq!(err.gvfs_uris, vec!["mtp://RICOH_GR_IV_001/"]);

        // Release GVFS and re-scan -> auto-selects Internal Memory (has DCIM), zero downloads!
        host.release_gvfs_sync(err.gvfs_uris).unwrap();
        assert_eq!(backend.release_gvfs_calls(), 1);

        let opened = host.open_and_scan_sync(None, None).unwrap();
        assert_eq!(opened.scan.active_mtp_storage_id, Some(0x0002_0001));
        assert_eq!(opened.scan.items.len(), 1);
        assert!(opened.scan.items[0].jpeg.is_some());
        assert!(opened.scan.items[0].raw.is_some());
        assert_eq!(backend.total_download_calls(), 0);

        // Fetch full preview for JPEG (handle 101) -> 1 USB download.
        let jpg_ref = opened.scan.items[0].jpeg.clone().unwrap();
        host.request_full_interactive(
            opened.scan.items[0].id.clone(),
            101,
            jpg_ref.path.clone(),
            jpg_ref.size_bytes,
        );
        let mut ready = false;
        for _ in 0..100 {
            if host
                .poll_events()
                .iter()
                .any(|e| matches!(e, MtpHostEvent::FullReady { .. }))
            {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(ready);
        assert_eq!(backend.download_calls_for(101), 1);

        // Copying JPEG reuses cached preview (still 1 USB download!).
        let dst_jpg = tmp.path().join("out/R0000001.JPG");
        let outcome = host
            .copy_object_sync(
                101,
                jpg_ref.path.clone(),
                jpg_ref.size_bytes,
                dst_jpg.clone(),
            )
            .unwrap();
        assert_eq!(outcome, IngestCopyOutcome::Copied(jpg_ref.size_bytes));
        assert_eq!(backend.download_calls_for(101), 1);
        assert_eq!(std::fs::read(&dst_jpg).unwrap(), b"jpeg-bytes-12345");

        // Copying DNG downloads directly from USB once.
        let dng_ref = opened.scan.items[0].raw.clone().unwrap();
        let dst_dng = tmp.path().join("out/R0000001.DNG");
        let outcome_dng = host
            .copy_object_sync(102, dng_ref.path, dng_ref.size_bytes, dst_dng.clone())
            .unwrap();
        assert_eq!(outcome_dng, IngestCopyOutcome::Copied(dng_ref.size_bytes));
        assert_eq!(backend.download_calls_for(102), 1);
        assert_eq!(std::fs::read(&dst_dng).unwrap(), b"dng-bytes-67890123");
    }

    #[test]
    fn fingerprint_is_deterministic_and_storage_scoped() {
        let dt = parse_mtp_datetime("20270102T093000");
        let fp1 = compute_mtp_fingerprint(
            "GR4-0001",
            "Internal Memory",
            Path::new("DCIM/100RICOH"),
            "R0000001.JPG",
            1000,
            dt,
        );
        let fp2 = compute_mtp_fingerprint(
            "GR4-0001",
            "Internal Memory",
            Path::new("DCIM/100RICOH"),
            "R0000001.JPG",
            1000,
            dt,
        );
        let fp_sd = compute_mtp_fingerprint(
            "GR4-0001",
            "microSD",
            Path::new("DCIM/100RICOH"),
            "R0000001.JPG",
            1000,
            dt,
        );
        assert_eq!(fp1, fp2);
        assert_ne!(fp1, fp_sd);
    }
}
