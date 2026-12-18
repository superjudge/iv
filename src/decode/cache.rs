use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

use crate::decode::{DecodedImage, decode_photo_file};

const FULL_CACHE_CAPACITY: usize = 10;
const FULL_CACHE_MAX_BYTES: usize = 768 * 1024 * 1024;
const THUMB_CACHE_CAPACITY: usize = 512;
const PREFETCH_BEFORE: usize = 2;
const PREFETCH_AFTER: usize = 3;

struct LruCache<V> {
    capacity: usize,
    max_bytes: Option<usize>,
    total_bytes: usize,
    next_seq: u64,
    entries: HashMap<PathBuf, (u64, usize, V)>,
    order: BTreeMap<u64, PathBuf>,
}

impl<V> LruCache<V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            max_bytes: None,
            total_bytes: 0,
            next_seq: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn with_byte_budget(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity,
            max_bytes: Some(max_bytes),
            total_bytes: 0,
            next_seq: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    fn get(&mut self, key: &Path) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        let new_seq = self.alloc_seq();
        let entry = self.entries.get_mut(key)?;
        let old_seq = entry.0;
        entry.0 = new_seq;
        self.order.remove(&old_seq);
        self.order.insert(new_seq, key.to_path_buf());
        Some(&entry.2)
    }

    fn peek(&self, key: &Path) -> Option<&V> {
        self.entries.get(key).map(|(_, _, v)| v)
    }

    fn insert(&mut self, key: PathBuf, value: V) {
        self.insert_with_options(key, value, 0, None, 0);
    }

    fn insert_with_options(
        &mut self,
        key: PathBuf,
        value: V,
        size_bytes: usize,
        protected: Option<&Path>,
        min_entries: usize,
    ) {
        if self.capacity == 0 {
            return;
        }
        let new_seq = self.alloc_seq();
        if let Some((old_seq, old_bytes, old_val)) = self.entries.get_mut(&key) {
            self.order.remove(old_seq);
            self.total_bytes = self.total_bytes.saturating_sub(*old_bytes);
            *old_seq = new_seq;
            *old_bytes = size_bytes;
            *old_val = value;
            self.total_bytes = self.total_bytes.saturating_add(size_bytes);
            self.order.insert(new_seq, key.clone());
        } else {
            self.total_bytes = self.total_bytes.saturating_add(size_bytes);
            self.order.insert(new_seq, key.clone());
            self.entries
                .insert(key.clone(), (new_seq, size_bytes, value));
        }

        loop {
            let over_count = self.entries.len() > self.capacity;
            let over_bytes = self
                .max_bytes
                .is_some_and(|mb| self.total_bytes > mb && self.entries.len() > min_entries);
            if !over_count && !over_bytes {
                break;
            }
            let evict_entry = self
                .order
                .iter()
                .find(|(_, candidate)| {
                    candidate.as_path() != key.as_path()
                        && protected.is_none_or(|prot| candidate.as_path() != prot)
                })
                .map(|(&seq, candidate)| (seq, candidate.clone()));
            let Some((evict_seq, evict_key)) = evict_entry else {
                break;
            };
            self.order.remove(&evict_seq);
            if let Some((_, evicted_bytes, _)) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted_bytes);
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

struct FullJob {
    path: PathBuf,
    generation: u64,
    priority: usize,
    seq: u64,
}

struct ThumbJob {
    path: PathBuf,
    max_edge: u32,
}

enum WorkerJob {
    Full(FullJob),
    Thumb(ThumbJob),
}

struct CacheState {
    shutdown: bool,
    worker_count: usize,
    current_generation: u64,
    cache_epoch: u64,
    active_workers: usize,
    active_path: Option<PathBuf>,
    current_window_paths: HashSet<PathBuf>,
    full_cache: LruCache<Arc<DecodedImage>>,
    thumb_cache: LruCache<(u32, Arc<DecodedImage>)>,
    failed_full: HashMap<PathBuf, String>,
    failed_thumbs: HashMap<(PathBuf, u32), String>,
    full_queue: Vec<FullJob>,
    thumb_queue: VecDeque<ThumbJob>,
    in_flight_full: HashSet<PathBuf>,
    in_flight_prefetch: HashSet<PathBuf>,
    in_flight_thumbs: HashSet<(PathBuf, u32)>,
    next_job_seq: u64,
}

impl CacheState {
    fn new(worker_count: usize, full_cap: usize, full_max_bytes: usize, thumb_cap: usize) -> Self {
        Self {
            shutdown: false,
            worker_count: worker_count.max(1),
            current_generation: 0,
            cache_epoch: 0,
            active_workers: 0,
            active_path: None,
            current_window_paths: HashSet::new(),
            full_cache: LruCache::with_byte_budget(full_cap, full_max_bytes),
            thumb_cache: LruCache::new(thumb_cap),
            failed_full: HashMap::new(),
            failed_thumbs: HashMap::new(),
            full_queue: Vec::new(),
            thumb_queue: VecDeque::new(),
            in_flight_full: HashSet::new(),
            in_flight_prefetch: HashSet::new(),
            in_flight_thumbs: HashSet::new(),
            next_job_seq: 0,
        }
    }

    fn pop_next_job(&mut self) -> Option<(WorkerJob, u64)> {
        let current_gen = self.current_generation;
        self.full_queue.retain(|job| job.generation >= current_gen);

        // Active-photo priority lane: always runs immediately, never blocked by background jobs.
        if let Some(active_idx) = self
            .full_queue
            .iter()
            .enumerate()
            .filter(|(_, job)| {
                job.priority == 0 || self.active_path.as_deref() == Some(job.path.as_path())
            })
            .min_by_key(|(_, j)| (j.priority, j.seq))
            .map(|(idx, _)| idx)
        {
            let job = self.full_queue.swap_remove(active_idx);
            self.in_flight_full.insert(job.path.clone());
            self.active_workers += 1;
            return Some((WorkerJob::Full(job), self.cache_epoch));
        }

        // Active-first gating: hold prefetches and thumbnails while the active photo is decoding.
        if self
            .active_path
            .as_deref()
            .is_some_and(|p| self.in_flight_full.contains(p))
        {
            return None;
        }

        // Reserve at least one worker slot for immediate active-photo decodes on multi-worker pools.
        let max_bg_in_flight = self.worker_count.saturating_sub(1).max(1);
        let bg_in_flight = self.in_flight_prefetch.len() + self.in_flight_thumbs.len();
        if bg_in_flight >= max_bg_in_flight {
            return None;
        }

        if !self.full_queue.is_empty() {
            let best_idx = self
                .full_queue
                .iter()
                .enumerate()
                .min_by_key(|(_, j)| (j.priority, j.seq))
                .map(|(idx, _)| idx)
                .unwrap();
            let job = self.full_queue.swap_remove(best_idx);
            self.in_flight_full.insert(job.path.clone());
            self.in_flight_prefetch.insert(job.path.clone());
            self.active_workers += 1;
            return Some((WorkerJob::Full(job), self.cache_epoch));
        }

        if let Some(job) = self.thumb_queue.pop_front() {
            self.in_flight_thumbs
                .insert((job.path.clone(), job.max_edge));
            self.active_workers += 1;
            return Some((WorkerJob::Thumb(job), self.cache_epoch));
        }

        None
    }
}

type RepaintCallback = Arc<dyn Fn() + Send + Sync>;

struct DecodeShared {
    state: Mutex<CacheState>,
    condvar: Condvar,
    has_updates: AtomicBool,
    repaint_cb: Mutex<Option<RepaintCallback>>,
}

impl DecodeShared {
    fn notify_repaint(&self) {
        let cb = self.repaint_cb.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}

/// Background decode pool and bounded LRU cache for full-resolution frames and grid thumbnails.
pub struct DecodeCache {
    shared: Arc<DecodeShared>,
    workers: Vec<JoinHandle<()>>,
}

impl DecodeCache {
    /// Creates a new decode cache backed by `worker_threads` background worker threads.
    pub fn new(worker_threads: usize) -> Self {
        Self::with_capacities_and_bytes(
            worker_threads,
            FULL_CACHE_CAPACITY,
            FULL_CACHE_MAX_BYTES,
            THUMB_CACHE_CAPACITY,
        )
    }

    #[cfg(test)]
    fn with_capacities(worker_threads: usize, full_cap: usize, thumb_cap: usize) -> Self {
        Self::with_capacities_and_bytes(worker_threads, full_cap, FULL_CACHE_MAX_BYTES, thumb_cap)
    }

    fn with_capacities_and_bytes(
        worker_threads: usize,
        full_cap: usize,
        full_max_bytes: usize,
        thumb_cap: usize,
    ) -> Self {
        let count = worker_threads.max(1);
        let shared = Arc::new(DecodeShared {
            state: Mutex::new(CacheState::new(count, full_cap, full_max_bytes, thumb_cap)),
            condvar: Condvar::new(),
            has_updates: AtomicBool::new(false),
            repaint_cb: Mutex::new(None),
        });

        let mut workers = Vec::with_capacity(count);
        for idx in 0..count {
            let shared_clone = Arc::clone(&shared);
            let handle = std::thread::Builder::new()
                .name(format!("iv-decode-{idx}"))
                .spawn(move || worker_loop(shared_clone))
                .expect("failed to spawn decode worker thread");
            workers.push(handle);
        }

        Self { shared, workers }
    }

    /// Registers a callback invoked on background decode or thumbnail completion to wake the UI.
    pub fn set_repaint_callback(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.shared.repaint_cb.lock().unwrap() = Some(cb);
    }

    /// Requests decoding of the active photo and prefetching of neighbors in `[i-2 .. i+3]`.
    pub fn request_window(&self, generation: u64, active_idx: usize, paths: &[Option<PathBuf>]) {
        let mut state = self.shared.state.lock().unwrap();
        if generation < state.current_generation {
            return;
        }
        state.current_generation = generation;
        state.full_queue.clear();
        state.current_window_paths.clear();
        state.active_path = paths.get(active_idx).and_then(|p| p.clone());

        if paths.is_empty() {
            return;
        }

        let start = active_idx.saturating_sub(PREFETCH_BEFORE);
        let end = active_idx
            .saturating_add(PREFETCH_AFTER)
            .min(paths.len() - 1);
        if start > end {
            return;
        }

        let mut indices: Vec<usize> = (start..=end).collect();
        indices.sort_by_key(|&idx| {
            let dist = idx.abs_diff(active_idx);
            let side = if idx >= active_idx { 0usize } else { 1usize };
            (dist, side)
        });

        let mut queued_paths = HashSet::new();
        for (priority, idx) in indices.into_iter().enumerate() {
            let Some(Some(path)) = paths.get(idx) else {
                continue;
            };
            state.current_window_paths.insert(path.clone());

            if state.full_cache.get(path).is_some() || state.failed_full.contains_key(path) {
                continue;
            }
            if state.in_flight_full.contains(path) || !queued_paths.insert(path.clone()) {
                continue;
            }

            let seq = state.next_job_seq;
            state.next_job_seq += 1;
            state.full_queue.push(FullJob {
                path: path.clone(),
                generation,
                priority,
                seq,
            });
        }

        if !state.full_queue.is_empty() {
            self.shared.condvar.notify_all();
        }
    }

    /// Clears cached full-resolution frames, pending full-res queue, and pending thumb queue (e.g. when switching shoots).
    pub fn clear_full_cache(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.full_cache.clear();
        state.full_queue.clear();
        state.thumb_queue.clear();
        state.current_window_paths.clear();
        state.active_path = None;
    }

    /// Ensures `path` is queued for full-resolution decode if missing from cache, failures,
    /// in-flight jobs, and pending queue (e.g. if evicted while still active in the UI).
    pub fn ensure_full_requested(&self, generation: u64, path: &Path) {
        let mut state = self.shared.state.lock().unwrap();
        if state.full_cache.peek(path).is_some()
            || state.failed_full.contains_key(path)
            || state.in_flight_full.contains(path)
            || state.full_queue.iter().any(|j| j.path == path)
        {
            return;
        }
        state.current_generation = state.current_generation.max(generation);
        let gen_id = state.current_generation;
        state.active_path = Some(path.to_path_buf());
        state.current_window_paths.insert(path.to_path_buf());
        let seq = state.next_job_seq;
        state.next_job_seq += 1;
        state.full_queue.push(FullJob {
            path: path.to_path_buf(),
            generation: gen_id,
            priority: 0,
            seq,
        });
        self.shared.condvar.notify_all();
    }

    /// Returns a cached full-resolution image if already decoded.
    pub fn get_full(&self, path: &Path) -> Option<Arc<DecodedImage>> {
        let mut state = self.shared.state.lock().unwrap();
        state.full_cache.get(path).cloned()
    }

    /// Returns the cached terminal decode error message if `path` failed full-res decoding.
    pub fn get_full_error(&self, path: &Path) -> Option<String> {
        let state = self.shared.state.lock().unwrap();
        state.failed_full.get(path).cloned()
    }

    /// Requests asynchronous thumbnail decoding/downscaling so `max(w, h) <= max_edge`.
    pub fn request_thumbnail(&self, path: PathBuf, max_edge: u32) {
        let mut state = self.shared.state.lock().unwrap();
        if let Some((cached_edge, _)) = state.thumb_cache.get(&path)
            && *cached_edge == max_edge
        {
            return;
        }
        let key = (path.clone(), max_edge);
        if state.failed_thumbs.contains_key(&key)
            || state.in_flight_thumbs.contains(&key)
            || state
                .thumb_queue
                .iter()
                .any(|j| j.path == path && j.max_edge == max_edge)
        {
            return;
        }

        state.thumb_queue.push_back(ThumbJob { path, max_edge });
        self.shared.condvar.notify_one();
    }

    /// Returns `true` if thumbnail generation for `(path, max_edge)` already failed.
    pub fn is_thumb_failed(&self, path: &Path, max_edge: u32) -> bool {
        let state = self.shared.state.lock().unwrap();
        !state.failed_thumbs.is_empty()
            && state
                .failed_thumbs
                .contains_key(&(path.to_path_buf(), max_edge))
    }

    /// Clears cached decode failures so previously broken files can be retried (e.g. on `:reload`).
    pub fn clear_failures(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.failed_full.clear();
        state.failed_thumbs.clear();
    }

    /// Clears all cached frames, thumbnails, failures, and queues, bumping the internal epoch
    /// so in-flight pre-reload worker completions are discarded without mutating `current_generation`.
    pub fn clear_all(&self) {
        let mut state = self.shared.state.lock().unwrap();
        state.full_cache.clear();
        state.thumb_cache.clear();
        state.failed_full.clear();
        state.failed_thumbs.clear();
        state.full_queue.clear();
        state.thumb_queue.clear();
        state.in_flight_full.clear();
        state.in_flight_prefetch.clear();
        state.in_flight_thumbs.clear();
        state.current_window_paths.clear();
        state.active_path = None;
        state.cache_epoch = state.cache_epoch.saturating_add(1);
    }

    /// Returns `true` while any worker is active (including pending `notify_repaint()`) or queued work exists.
    pub fn has_pending_work(&self) -> bool {
        let state = self.shared.state.lock().unwrap();
        state.active_workers > 0 || !state.full_queue.is_empty() || !state.thumb_queue.is_empty()
    }

    /// Returns a cached thumbnail image if already generated.
    pub fn get_thumbnail(&self, path: &Path) -> Option<Arc<DecodedImage>> {
        let mut state = self.shared.state.lock().unwrap();
        state.thumb_cache.get(path).map(|(_, img)| Arc::clone(img))
    }

    /// Returns `true` if new decoded frames or thumbnails arrived since the last poll.
    pub fn poll_updates(&self) -> bool {
        self.shared.has_updates.swap(false, Ordering::AcqRel)
    }
}

impl Drop for DecodeCache {
    fn drop(&mut self) {
        {
            let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.shutdown = true;
            state.full_queue.clear();
            state.thumb_queue.clear();
            self.shared.condvar.notify_all();
        }
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

struct ActiveWorkerGuard<'a>(&'a DecodeShared);

impl Drop for ActiveWorkerGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active_workers = state.active_workers.saturating_sub(1);
        if !state.full_queue.is_empty() || !state.thumb_queue.is_empty() {
            self.0.condvar.notify_all();
        }
    }
}

fn worker_loop(shared: Arc<DecodeShared>) {
    loop {
        let (job, job_epoch) = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if state.shutdown {
                    return;
                }
                if let Some(item) = state.pop_next_job() {
                    break item;
                }
                state = shared.condvar.wait(state).unwrap();
            }
        };

        let _guard = ActiveWorkerGuard(&shared);
        match job {
            WorkerJob::Full(job) => process_full_job(&shared, job, job_epoch),
            WorkerJob::Thumb(job) => process_thumb_job(&shared, job, job_epoch),
        }
    }
}

fn format_panic_payload(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("decoder panicked: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("decoder panicked: {s}")
    } else {
        "decoder panicked: unknown panic".to_string()
    }
}

fn decode_photo_catch_unwind(path: &Path) -> Result<DecodedImage, String> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| decode_photo_file(path))) {
        Ok(Ok(img)) => Ok(img),
        Ok(Err(err)) => Err(err.to_string()),
        Err(payload) => Err(format_panic_payload(payload)),
    }
}

fn record_full_job_outcome(
    shared: &DecodeShared,
    path: PathBuf,
    decoded: Result<DecodedImage, String>,
    job_epoch: u64,
) {
    let (updated, should_wake) = {
        let mut state = shared.state.lock().unwrap();
        if job_epoch != state.cache_epoch {
            if let Err(err) = decoded {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "discarding stale-epoch background photo decode error"
                );
            }
            (
                false,
                !state.full_queue.is_empty() || !state.thumb_queue.is_empty(),
            )
        } else {
            state.in_flight_full.remove(&path);
            state.in_flight_prefetch.remove(&path);

            let updated = if state.current_window_paths.contains(&path) {
                match decoded {
                    Ok(img) => {
                        state.failed_full.remove(&path);
                        let size_bytes = img.rgba.len();
                        let protected = state.active_path.clone();
                        state.full_cache.insert_with_options(
                            path,
                            Arc::new(img),
                            size_bytes,
                            protected.as_deref(),
                            2,
                        );
                        shared.has_updates.store(true, Ordering::Release);
                        true
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "background photo decode failed"
                        );
                        state.failed_full.insert(path, err);
                        shared.has_updates.store(true, Ordering::Release);
                        true
                    }
                }
            } else {
                if let Err(err) = decoded {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "discarding off-window background photo decode error"
                    );
                }
                false
            };
            (
                updated,
                !state.full_queue.is_empty() || !state.thumb_queue.is_empty(),
            )
        }
    };
    if should_wake {
        shared.condvar.notify_all();
    }
    if updated {
        shared.notify_repaint();
    }
}

fn process_full_job(shared: &DecodeShared, job: FullJob, job_epoch: u64) {
    let decoded = decode_photo_catch_unwind(&job.path);
    record_full_job_outcome(shared, job.path, decoded, job_epoch);
}

fn process_thumb_job(shared: &DecodeShared, job: ThumbJob, job_epoch: u64) {
    let cached_full = {
        let state = shared.state.lock().unwrap();
        if job_epoch != state.cache_epoch {
            return;
        }
        state.full_cache.peek(&job.path).cloned()
    };

    let thumb_res = match cached_full {
        Some(full) => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            downscale_thumbnail(&full, job.max_edge)
        })) {
            Ok(thumb) => Ok(thumb),
            Err(payload) => Err(format_panic_payload(payload)),
        },
        None => match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decode_photo_file(&job.path).map(|full| downscale_thumbnail(&full, job.max_edge))
        })) {
            Ok(Ok(thumb)) => Ok(thumb),
            Ok(Err(err)) => Err(err.to_string()),
            Err(payload) => Err(format_panic_payload(payload)),
        },
    };

    let (updated, should_wake) = {
        let mut state = shared.state.lock().unwrap();
        if job_epoch != state.cache_epoch {
            if let Err(err) = thumb_res {
                tracing::warn!(
                    path = %job.path.display(),
                    error = %err,
                    "discarding stale-epoch background thumbnail error"
                );
            }
            (
                false,
                !state.full_queue.is_empty() || !state.thumb_queue.is_empty(),
            )
        } else {
            state
                .in_flight_thumbs
                .remove(&(job.path.clone(), job.max_edge));

            match thumb_res {
                Ok(thumb) => {
                    state
                        .failed_thumbs
                        .remove(&(job.path.clone(), job.max_edge));
                    state
                        .thumb_cache
                        .insert(job.path, (job.max_edge, Arc::new(thumb)));
                    shared.has_updates.store(true, Ordering::Release);
                }
                Err(err) => {
                    tracing::warn!(
                        path = %job.path.display(),
                        error = %err,
                        "background thumbnail generation failed"
                    );
                    state.failed_thumbs.insert((job.path, job.max_edge), err);
                    shared.has_updates.store(true, Ordering::Release);
                }
            }
            (
                true,
                !state.full_queue.is_empty() || !state.thumb_queue.is_empty(),
            )
        }
    };
    if should_wake {
        shared.condvar.notify_all();
    }
    if updated {
        shared.notify_repaint();
    }
}

fn downscale_thumbnail(src: &DecodedImage, max_edge: u32) -> DecodedImage {
    let expected_len = src.width as usize * src.height as usize * 4;
    if max_edge == 0 || src.width == 0 || src.height == 0 || src.rgba.len() < expected_len {
        return src.clone();
    }

    let long_edge = src.width.max(src.height);
    if long_edge <= max_edge {
        return src.clone();
    }

    let (dst_w, dst_h) = if src.width >= src.height {
        let h = ((f64::from(src.height) * f64::from(max_edge)) / f64::from(src.width))
            .round()
            .max(1.0) as u32;
        (max_edge, h)
    } else {
        let w = ((f64::from(src.width) * f64::from(max_edge)) / f64::from(src.height))
            .round()
            .max(1.0) as u32;
        (w, max_edge)
    };

    if let Ok(src_view) = ImageRef::new(
        src.width,
        src.height,
        &src.rgba[..expected_len],
        PixelType::U8x4,
    ) {
        let mut dst_view = Image::new(dst_w, dst_h, PixelType::U8x4);
        let mut resizer = Resizer::new();
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
        if resizer.resize(&src_view, &mut dst_view, &options).is_ok() {
            return DecodedImage {
                width: dst_w,
                height: dst_h,
                rgba: dst_view.into_vec(),
            };
        }
    }

    src.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jpeg_encoder::{ColorType, Encoder};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    fn write_solid_jpeg(path: &Path, w: u16, h: u16, rgb: [u8; 3]) {
        let mut pixels = Vec::with_capacity(usize::from(w) * usize::from(h) * 3);
        for _ in 0..(usize::from(w) * usize::from(h)) {
            pixels.extend_from_slice(&rgb);
        }
        let mut out = Vec::new();
        let encoder = Encoder::new(&mut out, 90);
        encoder.encode(&pixels, w, h, ColorType::Rgb).unwrap();
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn prefetches_active_and_neighbor_window_and_generates_thumbnails() {
        let dir = TempDir::new().unwrap();
        let paths: Vec<PathBuf> = (0..4)
            .map(|i| {
                let p = dir.path().join(format!("IMG_{i}.JPG"));
                write_solid_jpeg(&p, 640, 320, [40 * (i as u8 + 1), 100, 180]);
                p
            })
            .collect();
        let opt_paths: Vec<Option<PathBuf>> = paths.iter().cloned().map(Some).collect();

        let cache = DecodeCache::new(2);
        cache.request_window(1, 1, &opt_paths);
        cache.request_thumbnail(paths[0].clone(), 256);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_update = false;
        loop {
            if cache.poll_updates() {
                saw_update = true;
            }
            let all_full_ready = paths.iter().all(|p| cache.get_full(p).is_some());
            let thumb_ready = cache.get_thumbnail(&paths[0]).is_some();
            if all_full_ready && thumb_ready {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for background decode cache"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(saw_update);
        for p in &paths {
            let full = cache.get_full(p).unwrap();
            assert_eq!((full.width, full.height), (640, 320));
        }
        let thumb = cache.get_thumbnail(&paths[0]).unwrap();
        assert!(thumb.width.max(thumb.height) <= 256);
        assert_eq!((thumb.width, thumb.height), (256, 128));
    }

    #[test]
    fn drops_stale_generations_prioritizes_active_and_bounds_lru() {
        let dir = TempDir::new().unwrap();
        let paths: Vec<PathBuf> = (0..10)
            .map(|i| {
                let p = dir.path().join(format!("P_{i}.JPG"));
                write_solid_jpeg(&p, 160, 120, [20 * (i as u8 + 1), 80, 140]);
                p
            })
            .collect();
        let opt_paths: Vec<Option<PathBuf>> = paths.iter().cloned().map(Some).collect();

        // Bounded full-res capacity of 4, 1 worker thread for deterministic queuing
        let cache = DecodeCache::with_capacities(1, 4, 8);
        cache.request_window(1, 0, &opt_paths);
        // Immediately supersede with generation 2 centered at index 9
        cache.request_window(2, 9, &opt_paths);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = cache.shared.state.lock().unwrap();
            let idle = state.full_queue.is_empty() && state.in_flight_full.is_empty();
            if idle && state.full_cache.peek(&paths[9]).is_some() {
                assert!(state.full_cache.len() <= 4);
                break;
            }
            drop(state);
            assert!(Instant::now() < deadline, "timed out waiting for gen 2");
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(cache.get_full(&paths[9]).is_some());
        assert!(cache.get_full(&paths[7]).is_some());
        assert!(cache.get_full(&paths[8]).is_some());
    }

    #[test]
    fn failed_decodes_are_cached_without_requeue_until_cleared() {
        let dir = TempDir::new().unwrap();
        let bad_jpg = dir.path().join("CORRUPT.JPG");
        std::fs::write(&bad_jpg, b"not a valid jpeg payload").unwrap();

        let cache = DecodeCache::new(1);
        cache.request_window(1, 0, &[Some(bad_jpg.clone())]);
        cache.request_thumbnail(bad_jpg.clone(), 320);

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let full_err = cache.get_full_error(&bad_jpg);
            let thumb_failed = cache.is_thumb_failed(&bad_jpg, 320);
            if full_err.is_some() && thumb_failed {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for failed decode to be recorded"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        assert!(cache.poll_updates());
        assert!(cache.get_full(&bad_jpg).is_none());
        assert!(cache.get_thumbnail(&bad_jpg).is_none());

        // Re-requesting the failed path must NOT re-queue full or thumbnail jobs.
        cache.request_window(2, 0, &[Some(bad_jpg.clone())]);
        cache.request_thumbnail(bad_jpg.clone(), 320);
        {
            let state = cache.shared.state.lock().unwrap();
            assert!(state.full_queue.is_empty());
            assert!(state.in_flight_full.is_empty());
            assert!(state.thumb_queue.is_empty());
            assert!(state.in_flight_thumbs.is_empty());
        }

        // Clearing failures (e.g. on :reload) allows a fixed file to decode on retry.
        write_solid_jpeg(&bad_jpg, 128, 64, [10, 200, 30]);
        cache.clear_failures();
        assert!(cache.get_full_error(&bad_jpg).is_none());
        assert!(!cache.is_thumb_failed(&bad_jpg, 320));

        cache.request_window(3, 0, &[Some(bad_jpg.clone())]);
        cache.request_thumbnail(bad_jpg.clone(), 320);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if cache.get_full(&bad_jpg).is_some() && cache.get_thumbnail(&bad_jpg).is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "timed out after clear_failures");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn active_photo_is_protected_from_byte_eviction_and_off_window_completions_are_dropped() {
        let dir = TempDir::new().unwrap();
        let active_path = dir.path().join("ACTIVE.JPG");
        let n1 = dir.path().join("N1.JPG");
        let n2 = dir.path().join("N2.JPG");
        let off_window = dir.path().join("OFF_WINDOW.JPG");

        // 100x100 RGBA = 40,000 bytes each; byte budget = 85,000 bytes (fits 2 frames).
        let make_img = |val: u8| DecodedImage {
            width: 100,
            height: 100,
            rgba: vec![val; 100 * 100 * 4],
        };

        let cache = DecodeCache::with_capacities_and_bytes(1, 10, 85_000, 16);
        let paths = vec![
            Some(active_path.clone()),
            Some(n1.clone()),
            Some(n2.clone()),
        ];
        cache.request_window(1, 0, &paths);

        // Mark all three as in-flight and feed completions directly via record_full_job_outcome.
        {
            let mut state = cache.shared.state.lock().unwrap();
            state.full_queue.clear();
            state.in_flight_full.insert(active_path.clone());
            state.in_flight_full.insert(n1.clone());
            state.in_flight_full.insert(n2.clone());
            state.in_flight_full.insert(off_window.clone());
        }

        // Complete active_path first (oldest seq), then n1 and n2 (exceeding 85,000 byte budget).
        record_full_job_outcome(&cache.shared, active_path.clone(), Ok(make_img(10)), 0);
        record_full_job_outcome(&cache.shared, n1.clone(), Ok(make_img(20)), 0);
        record_full_job_outcome(&cache.shared, n2.clone(), Ok(make_img(30)), 0);
        // Stale off-window completion must be discarded without polluting full_cache.
        record_full_job_outcome(&cache.shared, off_window.clone(), Ok(make_img(40)), 0);

        // active_path must remain cached (protected) while n1 (oldest evictable) was evicted.
        assert!(cache.get_full(&active_path).is_some());
        assert!(cache.get_full(&n1).is_none());
        assert!(cache.get_full(&n2).is_some());
        assert!(cache.get_full(&off_window).is_none());
        let state = cache.shared.state.lock().unwrap();
        assert!(state.full_cache.total_bytes() <= 85_000);
    }

    #[test]
    fn ensure_full_requested_recovers_missing_active_photo_and_invokes_repaint_cb() {
        use std::sync::atomic::AtomicUsize;

        let dir = TempDir::new().unwrap();
        let img_path = dir.path().join("RECOVER.JPG");
        write_solid_jpeg(&img_path, 64, 48, [120, 40, 200]);

        let cache = DecodeCache::new(1);
        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = Arc::clone(&repaints);
        cache.set_repaint_callback(Arc::new(move || {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        }));

        // Simulate missing active photo not present in full_cache / queue / in_flight.
        cache.ensure_full_requested(5, &img_path);

        let deadline = Instant::now() + Duration::from_secs(5);
        while cache.get_full(&img_path).is_none() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for ensure_full_requested"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(repaints.load(Ordering::Relaxed) >= 1);
        assert!(cache.poll_updates());
    }

    #[test]
    fn caught_worker_panic_records_failure_and_clears_in_flight() {
        let dir = TempDir::new().unwrap();
        let bad_path = dir.path().join("PANIC.JPG");

        let cache = DecodeCache::new(1);
        {
            let mut state = cache.shared.state.lock().unwrap();
            state.current_window_paths.insert(bad_path.clone());
            state.in_flight_full.insert(bad_path.clone());
        }

        let panic_res: Result<DecodedImage, String> =
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> DecodedImage {
                panic!("simulated decoder crash");
            })) {
                Ok(img) => Ok(img),
                Err(payload) => Err(format_panic_payload(payload)),
            };

        record_full_job_outcome(&cache.shared, bad_path.clone(), panic_res, 0);

        let err = cache
            .get_full_error(&bad_path)
            .expect("panic must record error");
        assert!(err.contains("decoder panicked: simulated decoder crash"));
        let state = cache.shared.state.lock().unwrap();
        assert!(!state.in_flight_full.contains(&bad_path));
    }

    #[test]
    fn active_first_gating_holds_prefetches_until_active_completes_and_reserves_active_slot() {
        let mut state = CacheState::new(3, 10, 10_000_000, 16);
        let active_p = PathBuf::from("active.jpg");
        let n1 = PathBuf::from("n1.jpg");
        let n2 = PathBuf::from("n2.jpg");
        let n3 = PathBuf::from("n3.jpg");
        let thumb_p = PathBuf::from("thumb.jpg");

        state.current_generation = 1;
        state.active_path = Some(active_p.clone());
        state.full_queue.push(FullJob {
            path: n1.clone(),
            generation: 1,
            priority: 1,
            seq: 1,
        });
        state.full_queue.push(FullJob {
            path: n2.clone(),
            generation: 1,
            priority: 2,
            seq: 2,
        });
        state.full_queue.push(FullJob {
            path: n3.clone(),
            generation: 1,
            priority: 3,
            seq: 3,
        });
        state.full_queue.push(FullJob {
            path: active_p.clone(),
            generation: 1,
            priority: 0,
            seq: 0,
        });
        state.thumb_queue.push_back(ThumbJob {
            path: thumb_p.clone(),
            max_edge: 256,
        });

        // 1. Active photo pops first regardless of push order.
        match state.pop_next_job() {
            Some((WorkerJob::Full(job), _)) => assert_eq!(job.path, active_p),
            _ => panic!("expected active full job first"),
        }
        assert!(state.in_flight_full.contains(&active_p));
        assert!(!state.in_flight_prefetch.contains(&active_p));

        // 2. While active photo is in flight, prefetches and thumbs are held back.
        assert!(state.pop_next_job().is_none());

        // 3. Once active finishes, up to worker_count - 1 (= 2) background jobs run concurrently.
        state.in_flight_full.remove(&active_p);
        match state.pop_next_job() {
            Some((WorkerJob::Full(job), _)) => assert_eq!(job.path, n1),
            _ => panic!("expected prefetch n1"),
        }
        match state.pop_next_job() {
            Some((WorkerJob::Full(job), _)) => assert_eq!(job.path, n2),
            _ => panic!("expected prefetch n2"),
        }
        // 3rd worker slot remains reserved for sudden active-photo navigation.
        assert!(state.pop_next_job().is_none());

        // 4. Even with all 2 background slots busy, a newly queued active photo pops immediately!
        let new_active = PathBuf::from("new_active.jpg");
        state.active_path = Some(new_active.clone());
        state.full_queue.push(FullJob {
            path: new_active.clone(),
            generation: 2,
            priority: 0,
            seq: 4,
        });
        state.current_generation = 2;
        match state.pop_next_job() {
            Some((WorkerJob::Full(job), _)) => assert_eq!(job.path, new_active),
            _ => panic!("expected new active photo to preempt into reserved slot"),
        }
    }

    #[test]
    fn clear_full_cache_also_clears_pending_thumb_queue() {
        let dir = TempDir::new().unwrap();
        let cache = DecodeCache::new(1);
        {
            let mut state = cache.shared.state.lock().unwrap();
            // Hold a fake active in-flight job so the worker stays gated and doesn't drain thumb_queue.
            let blocker = dir.path().join("BLOCKER.JPG");
            state.active_path = Some(blocker.clone());
            state.in_flight_full.insert(blocker);
        }
        cache.request_thumbnail(dir.path().join("A.JPG"), 256);
        assert_eq!(cache.shared.state.lock().unwrap().thumb_queue.len(), 1);

        cache.clear_full_cache();
        let state = cache.shared.state.lock().unwrap();
        assert!(state.thumb_queue.is_empty());
        assert!(state.full_queue.is_empty());
        assert!(state.active_path.is_none());
    }

    // CR-0001 INV-8, INV-9, EDGE-17, EDGE-18
    #[test]
    fn clear_all_discards_stale_epoch_workers_preserves_generation_and_suppresses_off_window_repaint()
     {
        use std::sync::atomic::AtomicUsize;

        let dir = TempDir::new().unwrap();
        let old_path = dir.path().join("IMG.JPG");
        let off_path = dir.path().join("OFF.JPG");
        let cache = DecodeCache::new(1);
        let repaints = Arc::new(AtomicUsize::new(0));
        let repaints_cb = Arc::clone(&repaints);
        cache.set_repaint_callback(Arc::new(move || {
            repaints_cb.fetch_add(1, Ordering::Relaxed);
        }));

        let old_epoch = {
            let mut state = cache.shared.state.lock().unwrap();
            state.current_generation = 2;
            state.current_window_paths.insert(old_path.clone());
            state.in_flight_full.insert(old_path.clone());
            state.in_flight_thumbs.insert((old_path.clone(), 320));
            state.cache_epoch
        };

        // Off-window Ok and Err completions must emit zero repaints and not pollute cache/failures.
        record_full_job_outcome(
            &cache.shared,
            off_path.clone(),
            Ok(DecodedImage {
                width: 4,
                height: 4,
                rgba: vec![9; 64],
            }),
            old_epoch,
        );
        record_full_job_outcome(
            &cache.shared,
            off_path.clone(),
            Err("off-window err".to_string()),
            old_epoch,
        );
        assert_eq!(repaints.load(Ordering::Relaxed), 0);
        assert!(cache.get_full(&off_path).is_none());
        assert!(cache.get_full_error(&off_path).is_none());
        assert!(!cache.poll_updates());

        // clear_all bumps cache_epoch, clears queues/caches, and leaves current_generation intact.
        cache.clear_all();
        let new_gen = cache.shared.state.lock().unwrap().current_generation;
        assert_eq!(new_gen, 2);

        // Pre-reload in-flight full completion (old_epoch) must be discarded cleanly.
        record_full_job_outcome(
            &cache.shared,
            old_path.clone(),
            Ok(DecodedImage {
                width: 4,
                height: 4,
                rgba: vec![111; 64],
            }),
            old_epoch,
        );
        assert!(cache.get_full(&old_path).is_none());
        assert_eq!(repaints.load(Ordering::Relaxed), 0);

        // Pre-reload thumbnail job (old_epoch) must be discarded by process_thumb_job too.
        write_solid_jpeg(&old_path, 32, 32, [10, 20, 30]);
        process_thumb_job(
            &cache.shared,
            ThumbJob {
                path: old_path.clone(),
                max_edge: 16,
            },
            old_epoch,
        );
        assert!(cache.get_thumbnail(&old_path).is_none());
        assert_eq!(repaints.load(Ordering::Relaxed), 0);
        assert!(!cache.has_pending_work());
    }
}
