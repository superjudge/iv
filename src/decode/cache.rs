use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};

use crate::decode::{DecodedImage, decode_photo_file};

const FULL_CACHE_CAPACITY: usize = 12;
const THUMB_CACHE_CAPACITY: usize = 512;
const PREFETCH_BEFORE: usize = 2;
const PREFETCH_AFTER: usize = 5;

struct LruCache<V> {
    capacity: usize,
    next_seq: u64,
    entries: HashMap<PathBuf, (u64, V)>,
    order: BTreeMap<u64, PathBuf>,
}

impl<V> LruCache<V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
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
        Some(&entry.1)
    }

    fn peek(&self, key: &Path) -> Option<&V> {
        self.entries.get(key).map(|(_, v)| v)
    }

    fn insert(&mut self, key: PathBuf, value: V) {
        if self.capacity == 0 {
            return;
        }
        let new_seq = self.alloc_seq();
        if let Some((old_seq, old_val)) = self.entries.get_mut(&key) {
            self.order.remove(old_seq);
            *old_seq = new_seq;
            *old_val = value;
            self.order.insert(new_seq, key);
            return;
        }

        while self.entries.len() >= self.capacity {
            let Some((_, oldest_key)) = self.order.pop_first() else {
                break;
            };
            self.entries.remove(&oldest_key);
        }

        self.order.insert(new_seq, key.clone());
        self.entries.insert(key, (new_seq, value));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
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
    current_generation: u64,
    current_window_paths: HashSet<PathBuf>,
    full_cache: LruCache<Arc<DecodedImage>>,
    thumb_cache: LruCache<(u32, Arc<DecodedImage>)>,
    failed_full: HashMap<PathBuf, String>,
    failed_thumbs: HashMap<(PathBuf, u32), String>,
    full_queue: Vec<FullJob>,
    thumb_queue: VecDeque<ThumbJob>,
    in_flight_full: HashSet<PathBuf>,
    in_flight_thumbs: HashSet<(PathBuf, u32)>,
    next_job_seq: u64,
}

impl CacheState {
    fn new(full_cap: usize, thumb_cap: usize) -> Self {
        Self {
            shutdown: false,
            current_generation: 0,
            current_window_paths: HashSet::new(),
            full_cache: LruCache::new(full_cap),
            thumb_cache: LruCache::new(thumb_cap),
            failed_full: HashMap::new(),
            failed_thumbs: HashMap::new(),
            full_queue: Vec::new(),
            thumb_queue: VecDeque::new(),
            in_flight_full: HashSet::new(),
            in_flight_thumbs: HashSet::new(),
            next_job_seq: 0,
        }
    }

    fn pop_next_job(&mut self) -> Option<WorkerJob> {
        let current_gen = self.current_generation;
        self.full_queue
            .retain(|job| job.generation >= current_gen);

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
            return Some(WorkerJob::Full(job));
        }

        if let Some(job) = self.thumb_queue.pop_front() {
            self.in_flight_thumbs
                .insert((job.path.clone(), job.max_edge));
            return Some(WorkerJob::Thumb(job));
        }

        None
    }
}

struct DecodeShared {
    state: Mutex<CacheState>,
    condvar: Condvar,
    has_updates: AtomicBool,
}

/// Background decode pool and bounded LRU cache for full-resolution frames and grid thumbnails.
pub struct DecodeCache {
    shared: Arc<DecodeShared>,
    workers: Vec<JoinHandle<()>>,
}

impl DecodeCache {
    /// Creates a new decode cache backed by `worker_threads` background worker threads.
    pub fn new(worker_threads: usize) -> Self {
        Self::with_capacities(worker_threads, FULL_CACHE_CAPACITY, THUMB_CACHE_CAPACITY)
    }

    fn with_capacities(worker_threads: usize, full_cap: usize, thumb_cap: usize) -> Self {
        let count = worker_threads.max(1);
        let shared = Arc::new(DecodeShared {
            state: Mutex::new(CacheState::new(full_cap, thumb_cap)),
            condvar: Condvar::new(),
            has_updates: AtomicBool::new(false),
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

    /// Requests decoding of the active photo and prefetching of neighbors in `[i-2 .. i+5]`.
    pub fn request_window(&self, generation: u64, active_idx: usize, paths: &[Option<PathBuf>]) {
        let mut state = self.shared.state.lock().unwrap();
        if generation < state.current_generation {
            return;
        }
        state.current_generation = generation;
        state.full_queue.clear();
        state.current_window_paths.clear();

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
            let mut state = self.shared.state.lock().unwrap();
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

fn worker_loop(shared: Arc<DecodeShared>) {
    loop {
        let job = {
            let mut state = shared.state.lock().unwrap();
            loop {
                if state.shutdown {
                    return;
                }
                if let Some(job) = state.pop_next_job() {
                    break job;
                }
                state = shared.condvar.wait(state).unwrap();
            }
        };

        match job {
            WorkerJob::Full(job) => process_full_job(&shared, job),
            WorkerJob::Thumb(job) => process_thumb_job(&shared, job),
        }
    }
}

fn process_full_job(shared: &DecodeShared, job: FullJob) {
    let decoded = decode_photo_file(&job.path);

    let mut state = shared.state.lock().unwrap();
    state.in_flight_full.remove(&job.path);

    match decoded {
        Ok(img) => {
            state.failed_full.remove(&job.path);
            if job.generation >= state.current_generation
                || state.current_window_paths.contains(&job.path)
            {
                state.full_cache.insert(job.path, Arc::new(img));
                shared.has_updates.store(true, Ordering::Release);
            }
        }
        Err(err) => {
            tracing::warn!(
                path = %job.path.display(),
                error = %err,
                "background photo decode failed"
            );
            state.failed_full.insert(job.path, err.to_string());
            shared.has_updates.store(true, Ordering::Release);
        }
    }
}

fn process_thumb_job(shared: &DecodeShared, job: ThumbJob) {
    let cached_full = {
        let state = shared.state.lock().unwrap();
        state.full_cache.peek(&job.path).cloned()
    };

    let thumb_res = match cached_full {
        Some(full) => Ok(downscale_thumbnail(&full, job.max_edge)),
        None => decode_photo_file(&job.path).map(|full| downscale_thumbnail(&full, job.max_edge)),
    };

    let mut state = shared.state.lock().unwrap();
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
            state
                .failed_thumbs
                .insert((job.path, job.max_edge), err.to_string());
            shared.has_updates.store(true, Ordering::Release);
        }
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

    if let Ok(src_view) = ImageRef::new(src.width, src.height, &src.rgba[..expected_len], PixelType::U8x4)
    {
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
}
