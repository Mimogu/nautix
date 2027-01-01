use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::io::{Cursor, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_THUMB_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PENDING_QUEUE: usize = 512;
const THUMB_DIM: u32 = 256;
const MAX_NEGATIVE_AUDIO_CACHE: usize = 2048;

pub(crate) const SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const MAX_SUBPROCESS_IMAGE_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const MAX_SUBPROCESS_TEXT_BYTES: usize = 2 * 1024 * 1024;

/// Default entry cap for the worker's in-memory decoded thumbnail LRU cache.
pub const DEFAULT_MAX_CACHED_THUMBS: usize = 512;
/// Default RGBA memory budget (64 MiB) for the worker's in-memory decoded thumbnail LRU cache.
pub const DEFAULT_MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;

static MAX_THUMB_IMAGE_BYTES: AtomicU64 = AtomicU64::new(MAX_THUMB_FILE_BYTES);

pub fn max_thumb_image_bytes() -> u64 {
    MAX_THUMB_IMAGE_BYTES.load(Ordering::Relaxed)
}

pub fn set_max_thumb_image_bytes(bytes: u64) {
    MAX_THUMB_IMAGE_BYTES.store(bytes.clamp(1024 * 1024, 200 * 1024 * 1024), Ordering::Relaxed);
}

/// Decompression-bomb guard limits applied to all image decodes in thumbnails and previews.
pub(crate) fn image_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(16_384);
    limits.max_image_height = Some(16_384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    limits
}

pub(crate) fn decode_image_from_memory_limited(
    bytes: &[u8],
) -> Result<image::DynamicImage, image::ImageError> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(image_decode_limits());
    reader.decode()
}

fn decode_image_file_limited(path: &Path) -> Result<image::DynamicImage, image::ImageError> {
    let mut reader = image::ImageReader::open(path)?.with_guessed_format()?;
    reader.limits(image_decode_limits());
    reader.decode()
}

/// Formats a filesystem path as a literal `file:<canonical_path>` argument for `ffmpeg`,
/// `ffprobe`, and `ffmpegthumbnailer`, neutralizing `-`-prefixed and `proto:` filenames.
pub(crate) fn ffmpeg_file_input(path: &Path) -> OsString {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut arg = OsString::from("file:");
    arg.push(canon.as_os_str());
    arg
}

/// Runs an external command in its own process group with a hard wall-clock timeout
/// and capped stdout capture. Never deadlocks on large stdout output, kills the full
/// process group (`killpg`) on timeout, and never hangs on grandchild pipe FDs.
pub(crate) fn run_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Option<Vec<u8>> {
    crate::fs_ops::run_command_output_with_timeout(cmd, timeout, max_stdout_bytes)
}

/// Runs an external command in its own process group with a hard wall-clock timeout,
/// discarding stdout/stderr and killing the full process group on timeout.
fn run_status_with_timeout(cmd: &mut Command, timeout: Duration) -> bool {
    crate::fs_ops::run_command_status_with_timeout(cmd, timeout)
}

/// Private `0700` temporary directory with guaranteed RAII cleanup on drop.
struct PrivateTempDir {
    path: PathBuf,
}

impl PrivateTempDir {
    fn new(prefix: &str) -> std::io::Result<Self> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(std::env::temp_dir);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!(
            "rust-fm-{prefix}-{}-{seq}-{nanos}",
            std::process::id()
        ));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

type AudioNegKey = (PathBuf, Option<i64>, u64);

struct AudioNegativeCache {
    entries: HashMap<AudioNegKey, u64>,
    clock: u64,
}

impl AudioNegativeCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            clock: 0,
        }
    }

    fn contains(&mut self, key: &AudioNegKey) -> bool {
        if let Some(tick) = self.entries.get_mut(key) {
            self.clock = self.clock.wrapping_add(1);
            *tick = self.clock;
            true
        } else {
            false
        }
    }

    fn insert(&mut self, key: AudioNegKey) {
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(key, self.clock);
        while self.entries.len() > MAX_NEGATIVE_AUDIO_CACHE {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, tick)| **tick)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    fn remove_for_path(&mut self, path: &Path) {
        self.entries.retain(|(p, _, _), _| p != path);
    }
}

fn audio_negative_cache() -> &'static Mutex<AudioNegativeCache> {
    static CACHE: OnceLock<Mutex<AudioNegativeCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(AudioNegativeCache::new()))
}

fn is_audio_negatively_cached(path: &Path, mtime_secs: Option<i64>, size: u64) -> bool {
    let key = (path.to_path_buf(), mtime_secs, size);
    audio_negative_cache()
        .lock()
        .is_ok_and(|mut cache| cache.contains(&key))
}

fn record_audio_negative_miss(path: &Path, mtime_secs: Option<i64>, size: u64) {
    if let Ok(mut cache) = audio_negative_cache().lock() {
        cache.insert((path.to_path_buf(), mtime_secs, size));
    }
}

fn clear_audio_negative_miss(path: &Path) {
    if let Ok(mut cache) = audio_negative_cache().lock() {
        cache.remove_for_path(path);
    }
}

#[derive(Clone)]
struct CachedThumb {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    duration: Option<String>,
    src_mtime: Option<SystemTime>,
    src_size: Option<u64>,
    folder_previews: Option<bool>,
}

struct WorkerMemCache {
    cache: BoundedThumbCache<CachedThumb>,
    folder_epoch: u64,
}

impl WorkerMemCache {
    fn new() -> Self {
        Self {
            cache: BoundedThumbCache::with_defaults(),
            folder_epoch: FOLDER_PREVIEWS_EPOCH.load(Ordering::Acquire),
        }
    }

    fn sync_folder_epoch(&mut self) {
        let current = FOLDER_PREVIEWS_EPOCH.load(Ordering::Acquire);
        if self.folder_epoch != current {
            self.cache.retain(|_, entry| entry.folder_previews.is_none());
            self.folder_epoch = current;
        }
    }
}

struct LruEntry<V> {
    value: V,
    byte_size: usize,
    last_used: u64,
}

/// Bounded LRU cache keyed by file path that enforces BOTH an entry count limit and
/// an approximate RGBA memory byte limit so large media directories cannot grow RAM unboundedly.
pub struct BoundedThumbCache<V> {
    entries: HashMap<PathBuf, LruEntry<V>>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    clock: u64,
}

impl<V> BoundedThumbCache<V> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            clock: 0,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_MAX_CACHED_THUMBS, DEFAULT_MAX_CACHE_BYTES)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[cfg(test)]
    pub fn peek(&self, path: &Path) -> Option<&V> {
        self.entries.get(path).map(|e| &e.value)
    }

    pub fn get(&mut self, path: &Path) -> Option<&V> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some(entry) = self.entries.get_mut(path) {
            entry.last_used = tick;
            Some(&entry.value)
        } else {
            None
        }
    }

    pub fn insert(&mut self, path: PathBuf, value: V, byte_size: usize) {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        if let Some(old) = self.entries.insert(
            path,
            LruEntry {
                value,
                byte_size,
                last_used: tick,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
        }
        self.total_bytes = self.total_bytes.saturating_add(byte_size);
        self.evict_to_budget(|_, _| false);
    }

    /// Evicts least-recently-used entries until both `len() <= max_entries` and
    /// `total_bytes() <= max_bytes`, skipping any entry for which `protect(path, value)` is true.
    pub fn evict_to_budget(&mut self, protect: impl Fn(&Path, &V) -> bool) -> usize {
        let mut evicted = 0usize;
        while self.entries.len() > self.max_entries || self.total_bytes > self.max_bytes {
            let victim = self
                .entries
                .iter()
                .filter(|(p, e)| !protect(p.as_path(), &e.value))
                .min_by_key(|(_, e)| e.last_used)
                .map(|(p, _)| p.clone());
            let Some(victim_path) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_path) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
                evicted += 1;
            }
        }
        evicted
    }

    /// Retains only entries for which `keep(path, value)` returns `true`, updating byte accounting.
    pub fn retain(&mut self, mut keep: impl FnMut(&Path, &V) -> bool) -> usize {
        let mut removed = 0usize;
        let mut bytes_removed = 0usize;
        self.entries.retain(|p, e| {
            if keep(p.as_path(), &e.value) {
                true
            } else {
                removed += 1;
                bytes_removed = bytes_removed.saturating_add(e.byte_size);
                false
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(bytes_removed);
        removed
    }
}
/// Number of thumbnail worker threads, derived from available CPU cores.
/// Clamped to 1..=4 so low-end dual-core machines aren't oversubscribed
/// while high-core machines still get parallelism. Override via
/// `RUST_FM_THUMB_WORKERS` for testing or special workloads.
fn thumb_worker_count() -> usize {
    let env = std::env::var("RUST_FM_THUMB_WORKERS").ok().and_then(|v| v.parse().ok());
    let detected = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    env.unwrap_or(detected).clamp(1, 4)
}
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const FAIL_APP_DIR: &str = "rust-fm";

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);
static FOLDER_PREVIEWS_ENABLED: AtomicBool = AtomicBool::new(true);
static FOLDER_PREVIEWS_EPOCH: AtomicU64 = AtomicU64::new(0);

pub fn folder_previews_enabled() -> bool {
    FOLDER_PREVIEWS_ENABLED.load(Ordering::Acquire)
}

pub fn set_folder_previews_enabled(enabled: bool) {
    let prev = FOLDER_PREVIEWS_ENABLED.swap(enabled, Ordering::AcqRel);
    if prev != enabled {
        FOLDER_PREVIEWS_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}

const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

pub struct ThumbRequest {
    pub path: PathBuf,
    pub modified: Option<SystemTime>,
}

pub enum ThumbResult {
    Ready {
        path: PathBuf,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        duration: Option<String>,
    },
    Failed {
        path: PathBuf,
    },
}

struct QueueState {
    pending: VecDeque<ThumbRequest>,
    closed: bool,
}

pub struct ThumbnailWorker {
    queue: Arc<(Mutex<QueueState>, Condvar)>,
    mem_cache: Arc<Mutex<WorkerMemCache>>,
    rx: Receiver<ThumbResult>,
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.closed = true;
            state.pending.clear();
            cvar.notify_all();
        }
    }
}

impl ThumbnailWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let queue = Arc::new((
            Mutex::new(QueueState {
                pending: VecDeque::new(),
                closed: false,
            }),
            Condvar::new(),
        ));
        let (res_tx, res_rx) = mpsc::channel::<ThumbResult>();

        let cache_dir = freedesktop_large_cache_dir();
        let fail_dir = freedesktop_fail_cache_dir();
        if let Some(dir) = &cache_dir {
            let _ = ensure_dir_0700(dir);
        }
        if let Some(dir) = &fail_dir {
            let _ = ensure_dir_0700(dir);
        }

        let mem_cache = Arc::new(Mutex::new(WorkerMemCache::new()));

        for worker_idx in 0..thumb_worker_count() {
            let queue = Arc::clone(&queue);
            let res_tx = res_tx.clone();
            let repaint_ctx = repaint_ctx.clone();
            let cache_dir = cache_dir.clone();
            let fail_dir = fail_dir.clone();
            let mem_cache = Arc::clone(&mem_cache);

            let _ = thread::Builder::new()
                .name(format!("rust-fm-thumbs-{worker_idx}"))
                .spawn(move || {
                    loop {
                        let req = {
                            let (lock, cvar) = &*queue;
                            let Ok(mut state) = lock.lock() else {
                                break;
                            };
                            while state.pending.is_empty() && !state.closed {
                                match cvar.wait(state) {
                                    Ok(guard) => state = guard,
                                    Err(_) => return,
                                }
                            }
                            if state.closed {
                                break;
                            }
                            state.pending.pop_back()
                        };

                        let Some(req) = req else {
                            continue;
                        };

                        let req_meta = fs::metadata(&req.path).ok();
                        let is_dir = req_meta.as_ref().is_some_and(|m| m.is_dir());
                        let req_size = req_meta
                            .as_ref()
                            .filter(|m| !m.is_dir())
                            .map(|m| m.len());
                        let epoch_at_start = FOLDER_PREVIEWS_EPOCH.load(Ordering::Acquire);
                        let expected_folder_mode = is_dir.then(folder_previews_enabled);

                        // Check bounded in-memory LRU cache first when mtime, size, and folder mode match.
                        let mem_hit = req.modified.and_then(|req_mtime| {
                            let mut state = mem_cache.lock().ok()?;
                            state.sync_folder_epoch();
                            let entry = state.cache.get(&req.path)?;
                            if entry.src_mtime == Some(req_mtime)
                                && entry.src_size == req_size
                                && entry.folder_previews == expected_folder_mode
                            {
                                Some(ThumbResult::Ready {
                                    path: req.path.clone(),
                                    width: entry.width,
                                    height: entry.height,
                                    rgba: entry.rgba.clone(),
                                    duration: entry.duration.clone(),
                                })
                            } else {
                                None
                            }
                        });

                        let result = if let Some(hit) = mem_hit {
                            hit
                        } else {
                            let computed = generate_or_load_thumb_with_mode(
                                &req.path,
                                req.modified,
                                cache_dir.as_deref(),
                                fail_dir.as_deref(),
                                expected_folder_mode.unwrap_or_else(folder_previews_enabled),
                            );
                            if let ThumbResult::Ready {
                                ref path,
                                width,
                                height,
                                ref rgba,
                                ref duration,
                            } = computed
                                && let Ok(mut state) = mem_cache.lock()
                            {
                                state.sync_folder_epoch();
                                // Avoid caching a directory render that raced with a toggle.
                                let still_valid_dir_mode = !is_dir
                                    || (FOLDER_PREVIEWS_EPOCH.load(Ordering::Acquire)
                                        == epoch_at_start
                                        && expected_folder_mode == Some(folder_previews_enabled()));
                                if still_valid_dir_mode {
                                    let byte_size = rgba.len();
                                    state.cache.insert(
                                        path.clone(),
                                        CachedThumb {
                                            width,
                                            height,
                                            rgba: rgba.clone(),
                                            duration: duration.clone(),
                                            src_mtime: req.modified,
                                            src_size: req_size,
                                            folder_previews: expected_folder_mode,
                                        },
                                        byte_size,
                                    );
                                }
                            }
                            computed
                        };
                        if res_tx.send(result).is_err() {
                            break;
                        }
                        repaint_ctx.request_repaint();
                    }
                });
        }

        Self {
            queue,
            mem_cache,
            rx: res_rx,
        }
    }

    pub fn request(&self, path: PathBuf, modified: Option<SystemTime>) {
        if let Ok(mut state) = self.mem_cache.lock() {
            state.sync_folder_epoch();
        }
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            enqueue_dedup(&mut state.pending, ThumbRequest { path, modified });
            cvar.notify_one();
        }
    }

    /// Enqueues a low-priority prefetch request at the bottom of the LIFO queue so
    /// visible tiles requested via `request()` always take priority.
    pub fn request_prefetch(&self, path: PathBuf, modified: Option<SystemTime>) {
        if let Ok(mut state) = self.mem_cache.lock() {
            state.sync_folder_epoch();
        }
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            enqueue_prefetch(&mut state.pending, ThumbRequest { path, modified });
            cvar.notify_one();
        }
    }

    /// Clears queued (not yet started) thumbnail requests, e.g. after navigating folders.
    pub fn clear_pending(&self) {
        let (lock, _) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.pending.clear();
        }
    }

    pub fn drain(&self) -> Vec<ThumbResult> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

fn enqueue_dedup(pending: &mut VecDeque<ThumbRequest>, req: ThumbRequest) {
    if let Some(pos) = pending.iter().position(|queued| queued.path == req.path) {
        pending.remove(pos);
    }
    while pending.len() >= MAX_PENDING_QUEUE {
        pending.pop_front();
    }
    pending.push_back(req);
}

fn enqueue_prefetch(pending: &mut VecDeque<ThumbRequest>, req: ThumbRequest) {
    if pending.len() >= MAX_PENDING_QUEUE || pending.iter().any(|queued| queued.path == req.path) {
        return;
    }
    pending.push_front(req);
}

pub fn is_thumbnailable_image(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    ["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico"]
        .iter()
        .any(|e| ext.eq_ignore_ascii_case(e))
}

fn is_local_regular_file(path: &Path) -> bool {
    !crate::fs_ops::is_gvfs_path(path)
        && fs::metadata(path).ok().is_some_and(|m| m.is_file())
}

/// Checks whether a byte prefix carries MPEG-2 Transport Stream sync bytes (`0x47`)
/// at 188-byte packet boundaries (offsets 0, 188, and 376 when at least 377 bytes are present).
pub(crate) fn is_mpeg_ts_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 189
        && bytes[0] == 0x47
        && bytes[188] == 0x47
        && (bytes.len() < 377 || bytes[376] == 0x47)
}

/// Sniffs whether a `.ts` file on disk is an MPEG-2 Transport Stream rather than TypeScript source.
/// Guards against GVFS stalls and special files (FIFOs/devices).
pub(crate) fn is_mpeg_ts_file(path: &Path) -> bool {
    if crate::fs_ops::is_gvfs_path(path) {
        return false;
    }
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() < 189 {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 377];
    let mut filled = 0;
    while filled < buf.len() {
        match std::io::Read::read(&mut file, &mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    is_mpeg_ts_bytes(&buf[..filled])
}

pub fn is_thumbnailable_video(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    if ext.eq_ignore_ascii_case("ts") {
        return is_mpeg_ts_file(path);
    }
    [
        "mp4", "mkv", "webm", "mov", "avi", "m4v", "flv", "wmv", "ogv", "mts", "m2ts",
        "3gp", "mpg", "mpeg",
    ]
    .iter()
    .any(|e| ext.eq_ignore_ascii_case(e))
}

pub fn is_thumbnailable_audio(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    [
        "mp3", "flac", "m4a", "aac", "ogg", "opus", "wav", "wma", "aiff", "wv", "ape", "alac",
    ]
    .iter()
    .any(|e| ext.eq_ignore_ascii_case(e))
}

pub fn is_thumbnailable_pdf(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

pub fn is_thumbnailable_svg(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
}

pub fn is_thumbnailable_media(path: &Path) -> bool {
    is_thumbnailable_image(path) || is_thumbnailable_video(path)
}

pub fn is_thumbnailable(path: &Path) -> bool {
    is_thumbnailable_media(path)
        || is_thumbnailable_audio(path)
        || is_thumbnailable_pdf(path)
        || is_thumbnailable_svg(path)
}

/// Extracts embedded album cover art from an audio file (MP3 ID3 APIC, FLAC PICTURE,
/// M4A `covr`, OGG/Opus `METADATA_BLOCK_PICTURE`, etc.) directly via `ffmpeg` stdout pipe
/// with zero temporary files, `file:` protocol safety, hard timeout, and `image::Limits`.
pub fn extract_audio_cover(path: &Path, max_dim: u32) -> Option<image::RgbaImage> {
    if crate::fs_ops::is_gvfs_path(path) {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime_secs = meta.modified().ok().map(system_time_to_unix_secs);
    let size = meta.len();
    if is_audio_negatively_cached(path, mtime_secs, size) {
        return None;
    }
    let res = extract_audio_cover_uncached(path, max_dim);
    if res.is_none() {
        record_audio_negative_miss(path, mtime_secs, size);
    } else {
        clear_audio_negative_miss(path);
    }
    res
}

fn extract_audio_cover_uncached(path: &Path, max_dim: u32) -> Option<image::RgbaImage> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-i"])
        .arg(ffmpeg_file_input(path))
        .args([
            "-an",
            "-map",
            "0:v:0",
            "-vframes",
            "1",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-",
        ]);
    let bytes = run_output_with_timeout(&mut cmd, SUBPROCESS_TIMEOUT, MAX_SUBPROCESS_IMAGE_BYTES)?;
    if bytes.is_empty() {
        return None;
    }
    let img = decode_image_from_memory_limited(&bytes).ok()?;
    let resized = if img.width() > max_dim || img.height() > max_dim {
        img.thumbnail(max_dim, max_dim)
    } else {
        img
    };
    Some(resized.to_rgba8())
}

/// Renders the first page of a PDF document scaled to fit within `max_dim x max_dim` via
/// `pdftoppm` streamed directly to stdout (zero temp files, `--` option terminator, timeout).
pub fn extract_pdf_page(path: &Path, max_dim: u32) -> Option<image::RgbaImage> {
    if !is_local_regular_file(path) {
        return None;
    }
    let mut cmd = Command::new("pdftoppm");
    cmd.args(["-png", "-f", "1", "-l", "1", "-scale-to"])
        .arg(max_dim.to_string())
        .arg("--")
        .arg(path);
    let bytes = run_output_with_timeout(&mut cmd, SUBPROCESS_TIMEOUT, MAX_SUBPROCESS_IMAGE_BYTES)?;
    if bytes.is_empty() {
        return None;
    }
    let img = decode_image_from_memory_limited(&bytes).ok()?;
    let resized = if img.width() > max_dim || img.height() > max_dim {
        img.thumbnail(max_dim, max_dim)
    } else {
        img
    };
    Some(resized.to_rgba8())
}

/// Rasterizes an SVG file scaled to fit within `max_dim x max_dim` via `rsvg-convert`.
pub fn extract_svg_image(path: &Path, max_dim: u32) -> Option<image::RgbaImage> {
    if !is_local_regular_file(path) {
        return None;
    }
    let mut cmd = Command::new("rsvg-convert");
    cmd.arg("-w")
        .arg(max_dim.to_string())
        .arg("-h")
        .arg(max_dim.to_string())
        .arg("--keep-aspect-ratio")
        .arg("--")
        .arg(path);
    let bytes = run_output_with_timeout(&mut cmd, SUBPROCESS_TIMEOUT, MAX_SUBPROCESS_IMAGE_BYTES)?;
    if bytes.is_empty() {
        return None;
    }
    let img = decode_image_from_memory_limited(&bytes).ok()?;
    let resized = if img.width() > max_dim || img.height() > max_dim {
        img.thumbnail(max_dim, max_dim)
    } else {
        img
    };
    Some(resized.to_rgba8())
}

/// Extracts a single representative video frame scaled to fit within `max_dim x max_dim`.
///
/// Uses `ffmpegthumbnailer` as the fast primary backend, falling back to `ffmpeg`
/// (at 1s, then 0s for sub-second clips) if `ffmpegthumbnailer` is unavailable or fails.
pub fn extract_video_frame(path: &Path, max_dim: u32) -> Option<image::RgbaImage> {
    if !is_local_regular_file(path) {
        return None;
    }
    if let Some(img) = extract_video_frame_ffmpegthumbnailer(path, max_dim) {
        return Some(img);
    }
    extract_video_frame_ffmpeg(path, max_dim, "1")
        .or_else(|| extract_video_frame_ffmpeg(path, max_dim, "0"))
}

fn extract_video_frame_ffmpegthumbnailer(path: &Path, max_dim: u32) -> Option<image::RgbaImage> {
    let tmp_dir = PrivateTempDir::new("vthumb").ok()?;
    let tmp_png = tmp_dir.path().join("frame.png");

    let mut cmd = Command::new("ffmpegthumbnailer");
    cmd.arg("-i")
        .arg(ffmpeg_file_input(path))
        .arg("-o")
        .arg(&tmp_png)
        .arg("-s")
        .arg(max_dim.to_string())
        .arg("-t")
        .arg("10%")
        .arg("-c")
        .arg("png")
        .arg("-P")
        .arg("file");

    if !run_status_with_timeout(&mut cmd, SUBPROCESS_TIMEOUT) {
        return None;
    }
    let bytes = fs::read(&tmp_png).ok()?;
    if bytes.is_empty() || bytes.len() > MAX_SUBPROCESS_IMAGE_BYTES {
        return None;
    }
    let img = decode_image_from_memory_limited(&bytes).ok()?;
    let resized = if img.width() > max_dim || img.height() > max_dim {
        img.thumbnail(max_dim, max_dim)
    } else {
        img
    };
    Some(resized.to_rgba8())
}

fn extract_video_frame_ffmpeg(
    path: &Path,
    max_dim: u32,
    seek_secs: &str,
) -> Option<image::RgbaImage> {
    let scale_filter = format!(
        "scale='min({max_dim},iw)':'min({max_dim},ih)':force_original_aspect_ratio=decrease"
    );
    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-nostdin")
        .arg("-v")
        .arg("error")
        .arg("-ss")
        .arg(seek_secs)
        .arg("-i")
        .arg(ffmpeg_file_input(path))
        .arg("-frames:v")
        .arg("1")
        .arg("-vf")
        .arg(&scale_filter)
        .arg("-f")
        .arg("image2pipe")
        .arg("-vcodec")
        .arg("png")
        .arg("pipe:1");

    let bytes = run_output_with_timeout(&mut cmd, SUBPROCESS_TIMEOUT, MAX_SUBPROCESS_IMAGE_BYTES)?;
    if bytes.is_empty() {
        return None;
    }
    let img = decode_image_from_memory_limited(&bytes).ok()?;
    let resized = if img.width() > max_dim || img.height() > max_dim {
        img.thumbnail(max_dim, max_dim)
    } else {
        img
    };
    Some(resized.to_rgba8())
}

/// Signed distance to an axis-aligned rounded rectangle (negative inside, positive outside).
fn sdf_rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> f32 {
    let cx = (x0 + x1) * 0.5;
    let cy = (y0 + y1) * 0.5;
    let hx = ((x1 - x0) * 0.5 - r).max(0.0);
    let hy = ((y1 - y0) * 0.5 - r).max(0.0);
    let dx = (x - cx).abs() - hx;
    let dy = (y - cy).abs() - hy;
    let out = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inside = dx.max(dy).min(0.0);
    out + inside - r
}

/// Anti-aliased coverage in `0.0..=1.0` from a signed distance value.
fn aa_coverage(sdf: f32) -> f32 {
    (0.5 - sdf).clamp(0.0, 1.0)
}

/// Draws an anti-aliased line segment onto `dst` using distance-to-segment coverage.
fn draw_aa_segment(
    dst: &mut image::RgbaImage,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
    color: image::Rgba<u8>,
) {
    let (w, h) = dst.dimensions();
    let half = thickness * 0.5;
    let pad = half + 1.5;
    let min_x = (x0.min(x1) - pad).floor().max(0.0) as u32;
    let max_x = (x0.max(x1) + pad).ceil().min((w.saturating_sub(1)) as f32) as u32;
    let min_y = (y0.min(y1) - pad).floor().max(0.0) as u32;
    let max_y = (y0.max(y1) + pad).ceil().min((h.saturating_sub(1)) as f32) as u32;

    let vx = x1 - x0;
    let vy = y1 - y0;
    let len_sq = vx * vx + vy * vy;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let t = if len_sq > 1e-6 {
                (((px - x0) * vx + (py - y0) * vy) / len_sq).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let dx = px - (x0 + t * vx);
            let dy = py - (y0 + t * vy);
            let dist = (dx * dx + dy * dy).sqrt() - half;
            let cov = aa_coverage(dist);
            if cov > 0.0 {
                let a = (f32::from(color[3]) * cov).round() as u8;
                if a > 0 {
                    blend_pixel(dst, x, y, image::Rgba([color[0], color[1], color[2], a]));
                }
            }
        }
    }
}

fn draw_aa_circle(
    dst: &mut image::RgbaImage,
    cx: f32,
    cy: f32,
    radius: f32,
    color: image::Rgba<u8>,
) {
    let (w, h) = dst.dimensions();
    let pad = radius + 1.5;
    let min_x = (cx - pad).floor().max(0.0) as u32;
    let max_x = (cx + pad).ceil().min((w.saturating_sub(1)) as f32) as u32;
    let min_y = (cy - pad).floor().max(0.0) as u32;
    let max_y = (cy + pad).ceil().min((h.saturating_sub(1)) as f32) as u32;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = x as f32 + 0.5 - cx;
            let dy = y as f32 + 0.5 - cy;
            let cov = aa_coverage((dx * dx + dy * dy).sqrt() - radius);
            if cov > 0.0 {
                let a = (f32::from(color[3]) * cov).round() as u8;
                if a > 0 {
                    blend_pixel(dst, x, y, image::Rgba([color[0], color[1], color[2], a]));
                }
            }
        }
    }
}

fn draw_aa_rounded_stroke(
    dst: &mut image::RgbaImage,
    bounds: [f32; 4],
    r: f32,
    thickness: f32,
    color: image::Rgba<u8>,
) {
    let [x0, y0, x1, y1] = bounds;
    let (w, h) = dst.dimensions();
    let half = thickness * 0.5;
    let pad = half + 1.5;
    let min_x = (x0 - pad).floor().max(0.0) as u32;
    let max_x = (x1 + pad).ceil().min((w.saturating_sub(1)) as f32) as u32;
    let min_y = (y0 - pad).floor().max(0.0) as u32;
    let max_y = (y1 + pad).ceil().min((h.saturating_sub(1)) as f32) as u32;
    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let d = sdf_rounded_rect(x as f32 + 0.5, y as f32 + 0.5, x0, y0, x1, y1, r).abs() - half;
            let cov = aa_coverage(d);
            if cov > 0.0 {
                let a = (f32::from(color[3]) * cov).round() as u8;
                if a > 0 {
                    blend_pixel(dst, x, y, image::Rgba([color[0], color[1], color[2], a]));
                }
            }
        }
    }
}

fn paint_raster_folder_emblem(
    dst: &mut image::RgbaImage,
    emblem: crate::icons::FolderEmblem,
    cx: f32,
    cy: f32,
    side: f32,
    color: image::Rgba<u8>,
) {
    use crate::icons::FolderEmblem;
    let h = side * 0.5;
    let stroke = (side * 0.095).clamp(2.2, 6.0);
    let x0 = cx - h;
    let x1 = cx + h;
    let y0 = cy - h;
    let y1 = cy + h;

    match emblem {
        FolderEmblem::Desktop => {
            let screen_bot = y1 - side * 0.26;
            draw_aa_rounded_stroke(dst, [x0, y0, x1, screen_bot], side * 0.12, stroke, color);
            draw_aa_segment(dst, cx, screen_bot, cx, y1, stroke, color);
            draw_aa_segment(dst, cx - side * 0.26, y1, cx + side * 0.26, y1, stroke, color);
        }
        FolderEmblem::Documents => {
            let dx0 = x0 + side * 0.12;
            let dx1 = x1 - side * 0.12;
            draw_aa_rounded_stroke(dst, [dx0, y0, dx1, y1], side * 0.10, stroke, color);
            let lx = dx0 + (dx1 - dx0) * 0.22;
            let rx = dx1 - (dx1 - dx0) * 0.22;
            for (i, frac) in [0.34, 0.54, 0.74].iter().enumerate() {
                let y = y0 + side * frac;
                let end_x = if i == 2 { rx - (rx - lx) * 0.25 } else { rx };
                draw_aa_segment(dst, lx, y, end_x, y, stroke * 0.82, color);
            }
        }
        FolderEmblem::Downloads => {
            let tray_y = y1 - side * 0.24;
            draw_aa_segment(dst, cx, y0, cx, tray_y - side * 0.10, stroke, color);
            draw_aa_segment(dst, cx - side * 0.26, tray_y - side * 0.34, cx, tray_y - side * 0.08, stroke, color);
            draw_aa_segment(dst, cx + side * 0.26, tray_y - side * 0.34, cx, tray_y - side * 0.08, stroke, color);
            draw_aa_segment(dst, x0, tray_y, x0, y1, stroke, color);
            draw_aa_segment(dst, x0, y1, x1, y1, stroke, color);
            draw_aa_segment(dst, x1, y1, x1, tray_y, stroke, color);
        }
        FolderEmblem::Pictures => {
            draw_aa_rounded_stroke(dst, [x0, y0, x1, y1], side * 0.12, stroke, color);
            draw_aa_circle(dst, x0 + side * 0.30, y0 + side * 0.32, side * 0.095, color);
            draw_aa_segment(dst, x0 + side * 0.14, y1 - side * 0.18, x0 + side * 0.44, y0 + side * 0.50, stroke * 0.85, color);
            draw_aa_segment(dst, x0 + side * 0.44, y0 + side * 0.50, x0 + side * 0.64, y0 + side * 0.68, stroke * 0.85, color);
            draw_aa_segment(dst, x0 + side * 0.64, y0 + side * 0.68, x0 + side * 0.80, y0 + side * 0.48, stroke * 0.85, color);
            draw_aa_segment(dst, x0 + side * 0.80, y0 + side * 0.48, x1 - side * 0.12, y1 - side * 0.18, stroke * 0.85, color);
        }
        FolderEmblem::Music => {
            let nx1 = x0 + side * 0.34;
            let nx2 = x0 + side * 0.78;
            let top1 = y0 + side * 0.22;
            let top2 = y0 + side * 0.10;
            let bot1 = y1 - side * 0.20;
            let bot2 = y1 - side * 0.28;
            draw_aa_segment(dst, nx1, bot1, nx1, top1, stroke, color);
            draw_aa_segment(dst, nx2, bot2, nx2, top2, stroke, color);
            draw_aa_segment(dst, nx1, top1, nx2, top2, stroke * 1.25, color);
            let hr = side * 0.145;
            draw_aa_circle(dst, nx1 - hr * 0.45, bot1, hr, color);
            draw_aa_circle(dst, nx2 - hr * 0.45, bot2, hr, color);
        }
        FolderEmblem::Videos => {
            draw_aa_rounded_stroke(dst, [x0, y0, x1, y1], side * 0.14, stroke, color);
            let ps = side * 0.23;
            draw_aa_segment(dst, cx - ps * 0.55, cy - ps, cx - ps * 0.55, cy + ps, stroke, color);
            draw_aa_segment(dst, cx - ps * 0.55, cy - ps, cx + ps * 1.0, cy, stroke, color);
            draw_aa_segment(dst, cx - ps * 0.55, cy + ps, cx + ps * 1.0, cy, stroke, color);
        }
        FolderEmblem::Code => {
            let ch = side * 0.26;
            draw_aa_segment(dst, x0 + side * 0.34, cy - ch, x0 + side * 0.08, cy, stroke, color);
            draw_aa_segment(dst, x0 + side * 0.08, cy, x0 + side * 0.34, cy + ch, stroke, color);
            draw_aa_segment(dst, x1 - side * 0.34, cy - ch, x1 - side * 0.08, cy, stroke, color);
            draw_aa_segment(dst, x1 - side * 0.08, cy, x1 - side * 0.34, cy + ch, stroke, color);
            draw_aa_segment(dst, cx + side * 0.08, cy - ch * 1.1, cx - side * 0.08, cy + ch * 1.1, stroke * 0.88, color);
        }
        FolderEmblem::Git => {
            let lx = x0 + side * 0.28;
            let rx = x1 - side * 0.24;
            let nr = side * 0.12;
            let ty = y0 + nr + 2.0;
            let by = y1 - nr - 2.0;
            let fy = y0 + side * 0.34;
            draw_aa_segment(dst, lx, ty + nr, lx, by - nr, stroke, color);
            draw_aa_segment(dst, lx, cy + side * 0.08, rx, cy - side * 0.04, stroke, color);
            draw_aa_segment(dst, rx, cy - side * 0.04, rx, fy + nr, stroke, color);
            draw_aa_circle(dst, lx, ty, nr, color);
            draw_aa_circle(dst, lx, by, nr, color);
            draw_aa_circle(dst, rx, fy, nr, color);
        }
    }
}

/// Renders a modern Material 3 / Breeze-style layered rounded folder icon into an `RgbaImage`.
///
/// Features a curved sloped folder tab, subtly darker back flap, soft bottom drop shadow,
/// inner sheet peek, smooth vertical tonal gradient on the front pocket with top highlight sheen,
/// and an optional subtle debossed watermark emblem for recognized folder names.
fn render_folder_icon(size: u32) -> image::RgbaImage {
    render_folder_icon_with_emblem(size, None)
}

fn render_folder_icon_with_emblem(
    size: u32,
    emblem: Option<crate::icons::FolderEmblem>,
) -> image::RgbaImage {
    let mut img = image::RgbaImage::new(size, size);
    let s = size as f32;

    let x0 = s * 0.05;
    let x1 = s * 0.95;
    let tab_top = s * 0.095;
    let shoulder_y = s * 0.205;
    let front_top = s * 0.275;
    let bottom_y = s * 0.925;
    let rad = (s * 0.075).max(3.0);
    let tab_rad = (s * 0.055).max(2.5);
    let tab_flat_end = s * 0.41;
    let tab_slope_end = s * 0.53;

    // Back-flap palette (subtly darker saturated Breeze/M3 blue)
    let back_top = [78.0f32, 128.0, 212.0];
    let back_bot = [62.0f32, 108.0, 188.0];
    // Front-pocket vertical gradient palette (crisp modern Material 3 blue)
    let front_hi = [126.0f32, 178.0, 252.0];
    let front_lo = [84.0f32, 138.0, 224.0];

    for y in 0..size {
        let fy = y as f32 + 0.5;
        for x in 0..size {
            let fx = x as f32 + 0.5;

            // 1. Soft bottom drop shadow
            let sd_shadow = sdf_rounded_rect(
                fx,
                fy,
                x0 + s * 0.03,
                bottom_y - s * 0.08,
                x1 - s * 0.03,
                bottom_y + s * 0.042,
                rad,
            );
            if sd_shadow < 4.5 {
                let falloff = (1.0 - (sd_shadow.max(0.0) / 4.5)).powi(2);
                let sa = (58.0 * falloff).round() as u8;
                if sa > 0 {
                    blend_pixel(&mut img, x, y, image::Rgba([8, 14, 28, sa]));
                }
            }

            // 2. Back flap + curved sloped folder tab
            let tab_slope_t = ((fx - tab_flat_end) / (tab_slope_end - tab_flat_end)).clamp(0.0, 1.0);
            // Smoothstep curve for graceful Material 3 / Breeze tab shoulder
            let smooth_t = tab_slope_t * tab_slope_t * (3.0 - 2.0 * tab_slope_t);
            let local_top = tab_top + (shoulder_y - tab_top) * smooth_t;

            let sd_back_body = sdf_rounded_rect(fx, fy, x0, shoulder_y, x1, bottom_y, rad);
            let sd_tab_box = sdf_rounded_rect(fx, fy, x0, tab_top, tab_slope_end, bottom_y, tab_rad);
            let sd_tab_curved = sd_tab_box.max(local_top - fy);
            let sd_back = sd_back_body.min(sd_tab_curved);
            let cov_back = aa_coverage(sd_back);
            if cov_back > 0.0 {
                let t = ((fy - tab_top) / (bottom_y - tab_top)).clamp(0.0, 1.0);
                let r = (back_top[0] + (back_bot[0] - back_top[0]) * t).round() as u8;
                let g = (back_top[1] + (back_bot[1] - back_top[1]) * t).round() as u8;
                let b = (back_top[2] + (back_bot[2] - back_top[2]) * t).round() as u8;
                let a = (255.0 * cov_back).round() as u8;
                blend_pixel(&mut img, x, y, image::Rgba([r, g, b, a]));
            }

            // 3. Subtle inner sheet peek between back flap and front pocket
            let sd_sheet = sdf_rounded_rect(
                fx,
                fy,
                x0 + s * 0.06,
                shoulder_y + s * 0.035,
                x1 - s * 0.06,
                front_top + s * 0.08,
                (rad * 0.45).max(2.0),
            );
            let cov_sheet = aa_coverage(sd_sheet);
            if cov_sheet > 0.0 {
                let a = (68.0 * cov_sheet).round() as u8;
                if a > 0 {
                    blend_pixel(&mut img, x, y, image::Rgba([244, 248, 255, a]));
                }
            }

            // 4. Crisp rounded front body with vertical gradient, top highlight sheen & bottom rim
            let sd_front = sdf_rounded_rect(fx, fy, x0, front_top, x1, bottom_y, rad);
            let cov_front = aa_coverage(sd_front);
            if cov_front > 0.0 {
                let t = ((fy - front_top) / (bottom_y - front_top)).clamp(0.0, 1.0);
                let mut r = front_hi[0] + (front_lo[0] - front_hi[0]) * t;
                let mut g = front_hi[1] + (front_lo[1] - front_hi[1]) * t;
                let mut b = front_hi[2] + (front_lo[2] - front_hi[2]) * t;

                // Subtle top specular highlight sheen along the front lip
                let top_dist = fy - front_top;
                if top_dist >= 0.0 && top_dist < s * 0.03 && fx > x0 + rad * 0.5 && fx < x1 - rad * 0.5 {
                    let sheen = (1.0 - top_dist / (s * 0.03)) * 0.28;
                    r = (r + (255.0 - r) * sheen).min(255.0);
                    g = (g + (255.0 - g) * sheen).min(255.0);
                    b = (b + (255.0 - b) * sheen).min(255.0);
                }

                // Subtle bottom lip shadow anchor
                let bot_dist = bottom_y - fy;
                if bot_dist >= 0.0 && bot_dist < s * 0.035 {
                    let shade = (1.0 - bot_dist / (s * 0.035)) * 0.22;
                    r *= 1.0 - shade;
                    g *= 1.0 - shade;
                    b *= 1.0 - shade;
                }

                let a = (255.0 * cov_front).round() as u8;
                blend_pixel(
                    &mut img,
                    x,
                    y,
                    image::Rgba([r.round() as u8, g.round() as u8, b.round() as u8, a]),
                );
            }
        }
    }

    // 5. Optional subtle debossed watermark emblem centered on the front body
    if let Some(kind) = emblem
        && size >= 48
    {
        let side = (bottom_y - front_top) * 0.44;
        let cx = s * 0.5;
        let cy = (front_top + bottom_y) * 0.51;
        paint_raster_folder_emblem(
            &mut img,
            kind,
            cx,
            cy + (s * 0.008).max(1.0),
            side,
            image::Rgba([210, 232, 255, 65]),
        );
        paint_raster_folder_emblem(&mut img, kind, cx, cy, side, image::Rgba([38, 72, 138, 165]));
    }

    img
}

const MAX_COLLAGE_TOTAL_ATTEMPTS: usize = 12;
const MAX_COLLAGE_SUBPROCESS_ATTEMPTS: usize = 2;
const COLLAGE_TIME_BUDGET: Duration = Duration::from_millis(1500);

fn try_load_cached_child_thumb(path: &Path, cache_dir: Option<&Path>) -> Option<image::RgbaImage> {
    let dir = cache_dir?;
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let (uri, filename) = canonical_uri_and_filename(path);
    let cp = dir.join(filename);
    let cache_meta = fs::metadata(&cp).ok()?;
    if cache_meta.len() > MAX_THUMB_FILE_BYTES {
        return None;
    }
    let bytes = fs::read(&cp).ok()?;
    let chunks = read_png_text_chunks(&bytes)?;
    if !is_cache_fresh_chunks(
        &chunks,
        cache_meta.modified().ok(),
        meta.modified().ok(),
        Some(meta.len()),
        Some(uri.as_str()),
        None,
    ) {
        return None;
    }
    let img = decode_image_from_memory_limited(&bytes).ok()?;
    Some(img.to_rgba8())
}

fn render_folder_collage_icon_with_mode(
    dir: &Path,
    size: u32,
    cache_dir: Option<&Path>,
    fail_dir: Option<&Path>,
    collages_enabled: bool,
) -> image::RgbaImage {
    let emblem = crate::icons::folder_emblem_for_path(dir);
    if !collages_enabled || size < 32 || crate::fs_ops::is_gvfs_path(dir) {
        return render_folder_icon_with_emblem(size, emblem);
    }

    let Ok(read_dir) = fs::read_dir(dir) else {
        return render_folder_icon_with_emblem(size, emblem);
    };

    // Prioritize fast in-process raster images (tier 0) before external-subprocess media
    // (tier 1) so folders full of corrupt/slow videos never starve valid images or stall workers.
    let mut candidates: Vec<(u8, String, PathBuf)> = Vec::new();
    for entry in read_dir.take(40).flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if is_thumbnailable_image(&path) {
            candidates.push((0, name.to_ascii_lowercase(), path));
        } else if is_thumbnailable(&path) {
            candidates.push((1, name.to_ascii_lowercase(), path));
        }
    }

    if candidates.is_empty() {
        return render_folder_icon_with_emblem(size, emblem);
    }
    candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));

    let started = std::time::Instant::now();
    let mut tiles: Vec<image::RgbaImage> = Vec::with_capacity(4);
    let mut total_attempts = 0usize;
    let mut subprocess_attempts = 0usize;

    for (tier, _, child_path) in candidates {
        if tiles.len() >= 4 || total_attempts >= MAX_COLLAGE_TOTAL_ATTEMPTS {
            break;
        }
        if started.elapsed() >= COLLAGE_TIME_BUDGET {
            break;
        }

        // For non-image media, use already-cached thumbnails first without spawning subprocesses.
        if tier > 0 {
            if let Some(img) = try_load_cached_child_thumb(&child_path, cache_dir) {
                tiles.push(img);
                continue;
            }
            if subprocess_attempts >= MAX_COLLAGE_SUBPROCESS_ATTEMPTS {
                continue;
            }
            // Skip known-bad items without burning subprocess budget if a fresh fail marker exists.
            if let Some(fd) = fail_dir
                && let Ok(meta) = fs::metadata(&child_path)
            {
                let (uri, filename) = canonical_uri_and_filename(&child_path);
                if is_fail_marker_fresh(
                    &fd.join(filename),
                    meta.modified().ok(),
                    Some(meta.len()),
                    Some(uri.as_str()),
                ) {
                    continue;
                }
            }
            subprocess_attempts += 1;
        }

        total_attempts += 1;
        if let ThumbResult::Ready {
            width,
            height,
            rgba,
            ..
        } = generate_or_load_thumb(&child_path, None, cache_dir, fail_dir)
            && let Some(img) = image::RgbaImage::from_raw(width, height, rgba)
        {
            tiles.push(img);
        }
    }

    if tiles.is_empty() {
        return render_folder_icon_with_emblem(size, emblem);
    }

    let mut base = render_folder_icon(size);

    let s = size as f32;
    let body_x0 = (s * 0.09).round() as u32;
    let body_x1 = (s * 0.91).round() as u32;
    let body_y0 = (s * 0.30).round() as u32;
    let body_y1 = (s * 0.90).round() as u32;
    let body_w = body_x1.saturating_sub(body_x0);
    let body_h = body_y1.saturating_sub(body_y0);
    let gap = (size / 32).max(4);
    let border = 2u32;

    let slots: Vec<(u32, u32, u32, u32)> = match tiles.len() {
        1 => {
            let inset = gap / 2;
            vec![(
                body_x0 + inset,
                body_y0,
                body_w.saturating_sub(inset * 2),
                body_h,
            )]
        }
        2 => {
            let cell_w = body_w.saturating_sub(gap) / 2;
            vec![
                (body_x0, body_y0, cell_w, body_h),
                (body_x0 + cell_w + gap, body_y0, cell_w, body_h),
            ]
        }
        _ => {
            let cell_w = body_w.saturating_sub(gap) / 2;
            let cell_h = body_h.saturating_sub(gap) / 2;
            vec![
                (body_x0, body_y0, cell_w, cell_h),
                (body_x0 + cell_w + gap, body_y0, cell_w, cell_h),
                (body_x0, body_y0 + cell_h + gap, cell_w, cell_h),
                (
                    body_x0 + cell_w + gap,
                    body_y0 + cell_h + gap,
                    cell_w,
                    cell_h,
                ),
            ]
        }
    };

    for (tile, (rx, ry, rw, rh)) in tiles.iter().zip(slots) {
        composite_framed_tile(&mut base, tile, rx, ry, rw, rh, border);
    }

    base
}

fn composite_framed_tile(
    dst: &mut image::RgbaImage,
    src: &image::RgbaImage,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
    border: u32,
) {
    if rw <= border * 2 || rh <= border * 2 {
        return;
    }
    let (dst_w, dst_h) = dst.dimensions();
    let frame_color = image::Rgba([16, 22, 34, 215]);

    // Draw subtle dark translucent border around the card.
    for y in ry..(ry + rh).min(dst_h) {
        for x in rx..(rx + rw).min(dst_w) {
            let on_border =
                x < rx + border || x >= rx + rw - border || y < ry + border || y >= ry + rh - border;
            if on_border {
                blend_pixel(dst, x, y, frame_color);
            }
        }
    }

    let inner_x = rx + border;
    let inner_y = ry + border;
    let inner_w = rw - border * 2;
    let inner_h = rh - border * 2;

    // Center-crop source to match inner aspect ratio, then resize crisply.
    let (sw, sh) = src.dimensions();
    if sw == 0 || sh == 0 {
        return;
    }
    let target_ratio = inner_w as f32 / inner_h as f32;
    let src_ratio = sw as f32 / sh as f32;
    let (crop_x, crop_y, crop_w, crop_h) = if src_ratio > target_ratio {
        let cw = ((sh as f32 * target_ratio).round() as u32).clamp(1, sw);
        ((sw - cw) / 2, 0, cw, sh)
    } else {
        let ch = ((sw as f32 / target_ratio).round() as u32).clamp(1, sh);
        (0, (sh - ch) / 2, sw, ch)
    };

    let cropped = image::imageops::crop_imm(src, crop_x, crop_y, crop_w, crop_h).to_image();
    let scaled = image::imageops::resize(
        &cropped,
        inner_w,
        inner_h,
        image::imageops::FilterType::Triangle,
    );

    for dy in 0..inner_h {
        let ty = inner_y + dy;
        if ty >= dst_h {
            break;
        }
        for dx in 0..inner_w {
            let tx = inner_x + dx;
            if tx >= dst_w {
                break;
            }
            let px = *scaled.get_pixel(dx, dy);
            blend_pixel(dst, tx, ty, px);
        }
    }
}

fn blend_pixel(dst: &mut image::RgbaImage, x: u32, y: u32, color: image::Rgba<u8>) {
    let prev = dst.get_pixel(x, y);
    let ca = color[3] as f32 / 255.0;
    let pa = prev[3] as f32 / 255.0;
    let out_a = ca + pa * (1.0 - ca);
    if out_a > 0.0 {
        let inv_ca = 1.0 - ca;
        let r = (color[0] as f32 * ca + prev[0] as f32 * pa * inv_ca) / out_a;
        let g = (color[1] as f32 * ca + prev[1] as f32 * pa * inv_ca) / out_a;
        let b = (color[2] as f32 * ca + prev[2] as f32 * pa * inv_ca) / out_a;
        let a = (out_a * 255.0).round() as u8;
        dst.put_pixel(
            x,
            y,
            image::Rgba([r.round() as u8, g.round() as u8, b.round() as u8, a]),
        );
    }
}

/// Formats a video duration in seconds as `M:SS` (e.g. `0:05`, `2:14`) or `H:MM:SS` (`1:05:09`).
pub fn format_video_duration(secs: f64) -> String {
    crate::preview::format_duration_hms(secs, false)
}

/// Probes formatted video duration via `ffprobe` for video thumbnail duration pills.
pub fn probe_video_duration(path: &Path) -> Option<String> {
    if !is_local_regular_file(path) {
        return None;
    }
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
    ])
    .arg(ffmpeg_file_input(path));
    let bytes = run_output_with_timeout(&mut cmd, SUBPROCESS_TIMEOUT, MAX_SUBPROCESS_TEXT_BYTES)?;
    let text = String::from_utf8_lossy(&bytes);
    let secs = text.trim().parse::<f64>().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some(format_video_duration(secs))
    } else {
        None
    }
}

/// Returns `$XDG_CACHE_HOME/thumbnails/large` (256px) per the Freedesktop Thumbnail Managing Standard.
pub fn freedesktop_large_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("thumbnails").join("large"))
}

/// Returns `$XDG_CACHE_HOME/thumbnails/fail/rust-fm` per the Freedesktop Thumbnail Managing Standard.
fn freedesktop_fail_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("thumbnails").join("fail").join(FAIL_APP_DIR))
}

/// Returns an app-private cache directory for folder preview thumbnails so directory PNGs
/// never pollute the shared Freedesktop `~/.cache/thumbnails/large` cache.
fn folder_cache_dir_for(cache_dir: &Path) -> PathBuf {
    let is_freedesktop_thumb_subdir = cache_dir
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("thumbnails");
    if is_freedesktop_thumb_subdir
        && let Some(cache_root) = cache_dir.parent().and_then(|p| p.parent())
    {
        return cache_root.join(FAIL_APP_DIR).join("folder-thumbs");
    }
    cache_dir.join("rust-fm-folders")
}

fn folder_cache_filename(base_filename: &str, collages_enabled: bool) -> String {
    let stem = base_filename.strip_suffix(".png").unwrap_or(base_filename);
    let suffix = if collages_enabled { "collage" } else { "plain" };
    format!("{stem}-{suffix}.png")
}

/// Encodes a canonical file path as a `file://` URI per RFC 3986 / Freedesktop spec.
pub fn canonical_file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    let mut uri = String::with_capacity(7 + bytes.len() * 2);
    uri.push_str("file://");
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

fn canonical_uri_and_filename(path: &Path) -> (String, String) {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let uri = canonical_file_uri(&canon);
    let digest = md5::compute(uri.as_bytes());
    let filename = format!("{digest:x}.png");
    (uri, filename)
}

fn ensure_dir_0700(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;

    let mut cur = dir.parent();
    while let Some(parent) = cur {
        let Some(name) = parent.file_name().and_then(|n| n.to_str()) else {
            break;
        };
        if name == "fail" || name == "thumbnails" || name == FAIL_APP_DIR {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            if name == "thumbnails" || name == FAIL_APP_DIR {
                break;
            }
            cur = parent.parent();
        } else {
            break;
        }
    }
    Ok(())
}

fn write_bytes_atomic_0600(dest: &Path, data: &[u8]) -> std::io::Result<()> {
    let Some(parent) = dest.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "destination path has no parent directory",
        ));
    };
    ensure_dir_0700(parent)?;

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".rust-fm-{}-{seq}-{nanos}.png",
        std::process::id()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(data)?;
        file.flush()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }

    Ok(())
}

fn system_time_to_unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => {
            let d = e.duration();
            let secs = d.as_secs() as i64;
            if d.subsec_nanos() > 0 {
                -(secs + 1)
            } else {
                -secs
            }
        }
    }
}

fn crc32_ieee(parts: &[&[u8]]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for part in parts {
        for &b in *part {
            let idx = ((crc ^ u32::from(b)) & 0xFF) as usize;
            crc = (crc >> 8) ^ CRC32_TABLE[idx];
        }
    }
    crc ^ 0xFFFF_FFFF
}

fn append_png_text_chunk(out: &mut Vec<u8>, keyword: &str, value: &str) {
    let kw = keyword.as_bytes();
    let val = value.as_bytes();
    if kw.is_empty() || kw.len() > 79 || kw.contains(&0) || val.contains(&0) {
        return;
    }
    let Some(data_len) = kw
        .len()
        .checked_add(1)
        .and_then(|n| n.checked_add(val.len()))
    else {
        return;
    };
    let Ok(len_u32) = u32::try_from(data_len) else {
        return;
    };
    if len_u32 > 0x7FFF_FFFF {
        return;
    }

    let chunk_type = b"tEXt";
    let crc = crc32_ieee(&[chunk_type, kw, &[0u8], val]);

    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(kw);
    out.push(0u8);
    out.extend_from_slice(val);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn inject_png_text_chunks(png: &[u8], entries: &[(&str, &str)]) -> Option<Vec<u8>> {
    if png.len() < PNG_SIGNATURE.len() || png[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        return None;
    }

    let extra_cap: usize = entries
        .iter()
        .map(|(k, v)| 12 + k.len() + 1 + v.len())
        .sum();
    let mut out = Vec::with_capacity(png.len().saturating_add(extra_cap));
    out.extend_from_slice(&PNG_SIGNATURE);

    let mut offset = PNG_SIGNATURE.len();
    while offset < png.len() {
        let header_end = offset.checked_add(8)?;
        if header_end > png.len() {
            return None;
        }
        let len = u32::from_be_bytes(png[offset..offset + 4].try_into().ok()?) as usize;
        let chunk_type = &png[offset + 4..offset + 8];
        let data_end = header_end.checked_add(len)?;
        let chunk_end = data_end.checked_add(4)?;
        if chunk_end > png.len() {
            return None;
        }

        if chunk_type == b"IEND" {
            for &(k, v) in entries {
                append_png_text_chunk(&mut out, k, v);
            }
            out.extend_from_slice(&png[offset..chunk_end]);
            return Some(out);
        }

        let skip_existing = if chunk_type == b"tEXt" {
            let data = &png[header_end..data_end];
            data.iter()
                .position(|&b| b == 0)
                .and_then(|nul| std::str::from_utf8(&data[..nul]).ok())
                .is_some_and(|kw| entries.iter().any(|&(k, _)| k == kw))
        } else {
            false
        };

        if !skip_existing {
            out.extend_from_slice(&png[offset..chunk_end]);
        }
        offset = chunk_end;
    }

    None
}

fn decode_latin1(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        s.to_owned()
    } else {
        bytes.iter().map(|&b| b as char).collect()
    }
}

fn read_png_text_chunks(png: &[u8]) -> Option<Vec<(String, String)>> {
    if png.len() < PNG_SIGNATURE.len() || png[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        return None;
    }

    let mut chunks = Vec::new();
    let mut offset = PNG_SIGNATURE.len();
    while offset < png.len() {
        let header_end = offset.checked_add(8)?;
        if header_end > png.len() {
            return None;
        }
        let len = u32::from_be_bytes(png[offset..offset + 4].try_into().ok()?) as usize;
        let chunk_type = &png[offset + 4..offset + 8];
        let data_end = header_end.checked_add(len)?;
        let chunk_end = data_end.checked_add(4)?;
        if chunk_end > png.len() {
            return None;
        }

        if chunk_type == b"tEXt" {
            let data = &png[header_end..data_end];
            let stored_crc = u32::from_be_bytes(png[data_end..chunk_end].try_into().ok()?);
            if stored_crc == crc32_ieee(&[chunk_type, data])
                && let Some(nul) = data.iter().position(|&b| b == 0)
            {
                let key = decode_latin1(&data[..nul]);
                let val = decode_latin1(&data[nul + 1..]);
                chunks.push((key, val));
            }
        }

        if chunk_type == b"IEND" {
            return Some(chunks);
        }

        offset = chunk_end;
    }

    None
}

fn png_text_value<'a>(chunks: &'a [(String, String)], key: &str) -> Option<&'a str> {
    chunks
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn is_cache_fresh_chunks(
    chunks: &[(String, String)],
    cache_mtime: Option<SystemTime>,
    src_modified: Option<SystemTime>,
    src_size: Option<u64>,
    expected_uri: Option<&str>,
    expected_folder_collage: Option<bool>,
) -> bool {
    if let (Some(thumb_uri), Some(expected)) = (png_text_value(chunks, "Thumb::URI"), expected_uri)
        && thumb_uri != expected
    {
        return false;
    }

    if let Some(expected_collage) = expected_folder_collage {
        let expected_tag = if expected_collage { "1" } else { "0" };
        if png_text_value(chunks, "Thumb::FolderCollage") != Some(expected_tag) {
            return false;
        }
    }

    if let (Some(size_str), Some(expected_size)) = (png_text_value(chunks, "Thumb::Size"), src_size)
    {
        let Ok(thumb_size) = size_str.trim().parse::<u64>() else {
            return false;
        };
        if thumb_size != expected_size {
            return false;
        }
    }

    if let Some(mtime_str) = png_text_value(chunks, "Thumb::MTime") {
        let Ok(thumb_secs) = mtime_str.trim().parse::<i64>() else {
            return false;
        };
        return match src_modified {
            Some(src_m) => thumb_secs == system_time_to_unix_secs(src_m),
            None => true,
        };
    }

    let Some(cm) = cache_mtime else {
        return false;
    };
    match src_modified {
        Some(src_m) => cm >= src_m,
        None => true,
    }
}

fn is_fail_marker_fresh(
    fail_path: &Path,
    src_modified: Option<SystemTime>,
    src_size: Option<u64>,
    expected_uri: Option<&str>,
) -> bool {
    let Some(src_m) = src_modified else {
        return false;
    };
    let Ok(meta) = fs::metadata(fail_path) else {
        return false;
    };
    if meta.len() > MAX_THUMB_FILE_BYTES {
        return false;
    }
    let Ok(bytes) = fs::read(fail_path) else {
        return false;
    };
    let Some(chunks) = read_png_text_chunks(&bytes) else {
        return false;
    };
    if let (Some(fail_uri), Some(expected)) = (png_text_value(&chunks, "Thumb::URI"), expected_uri)
        && fail_uri != expected
    {
        return false;
    }
    if let (Some(size_str), Some(expected_size)) = (png_text_value(&chunks, "Thumb::Size"), src_size)
    {
        let Ok(fail_size) = size_str.trim().parse::<u64>() else {
            return false;
        };
        if fail_size != expected_size {
            return false;
        }
    }
    let Some(mtime_str) = png_text_value(&chunks, "Thumb::MTime") else {
        return false;
    };
    let Ok(fail_secs) = mtime_str.trim().parse::<i64>() else {
        return false;
    };
    fail_secs == system_time_to_unix_secs(src_m)
}

fn write_fail_marker(
    fail_path: &Path,
    uri: &str,
    src_mtime_secs: Option<i64>,
    src_size: Option<u64>,
) {
    let blank = image::DynamicImage::ImageRgba8(image::RgbaImage::new(1, 1));
    let mut png_bytes = Vec::new();
    if blank
        .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .is_err()
    {
        return;
    }

    let mtime_str = src_mtime_secs.map(|s| s.to_string());
    let size_str = src_size.map(|s| s.to_string());
    let mut entries: Vec<(&str, &str)> = vec![("Thumb::URI", uri)];
    if let Some(m) = &mtime_str {
        entries.push(("Thumb::MTime", m.as_str()));
    }
    if let Some(sz) = &size_str {
        entries.push(("Thumb::Size", sz.as_str()));
    }

    if let Some(injected) = inject_png_text_chunks(&png_bytes, &entries) {
        let _ = write_bytes_atomic_0600(fail_path, &injected);
    }
}

fn generate_or_load_thumb(
    path: &Path,
    src_modified: Option<SystemTime>,
    cache_dir: Option<&Path>,
    fail_dir: Option<&Path>,
) -> ThumbResult {
    generate_or_load_thumb_with_mode(
        path,
        src_modified,
        cache_dir,
        fail_dir,
        folder_previews_enabled(),
    )
}

fn generate_or_load_thumb_with_mode(
    path: &Path,
    src_modified: Option<SystemTime>,
    cache_dir: Option<&Path>,
    fail_dir: Option<&Path>,
    folder_collages_enabled: bool,
) -> ThumbResult {
    let on_gvfs = crate::fs_ops::is_gvfs_path(path);
    // Avoid spawning external thumbnailer subprocesses (ffmpeg/ffprobe/pdftoppm/rsvg-convert)
    // on half-duplex GVFS FUSE mounts (MTP/SFTP/SMB).
    if on_gvfs
        && (is_thumbnailable_video(path)
            || is_thumbnailable_audio(path)
            || is_thumbnailable_pdf(path)
            || is_thumbnailable_svg(path))
    {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    }

    let Ok(meta) = fs::metadata(path) else {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    };
    let is_dir = meta.is_dir();
    if is_dir && on_gvfs {
        // Skip crawling directories on GVFS mounts for folder-preview collages.
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    }
    if !is_dir && !meta.is_file() {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    }
    let is_video = !is_dir && is_thumbnailable_video(path);
    let is_audio = !is_dir && is_thumbnailable_audio(path);
    let is_pdf = !is_dir && is_thumbnailable_pdf(path);
    let is_svg = !is_dir && is_thumbnailable_svg(path);
    // Videos, audio, and PDFs are decoded via external tools without loading the whole file
    // into RAM, so only enforce the configured image byte cap on raw image/SVG files.
    let img_byte_cap = max_thumb_image_bytes();
    if !is_dir && !is_video && !is_audio && !is_pdf && meta.len() > img_byte_cap {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    }

    let (uri, filename) = canonical_uri_and_filename(path);
    let src_mtime = src_modified.or_else(|| meta.modified().ok());
    let src_mtime_secs = src_mtime.map(system_time_to_unix_secs);
    let src_size = if is_dir { None } else { Some(meta.len()) };
    let expected_folder_collage = is_dir.then_some(folder_collages_enabled);

    let cache_path = cache_dir.map(|dir| {
        if is_dir {
            folder_cache_dir_for(dir)
                .join(folder_cache_filename(&filename, folder_collages_enabled))
        } else {
            dir.join(&filename)
        }
    });
    let fail_path = if is_dir {
        None
    } else {
        fail_dir.map(|dir| dir.join(&filename))
    };

    // Try disk thumbnail cache hit first if fresh via Thumb::URI + Thumb::MTime + Thumb::Size
    // (+ Thumb::FolderCollage for directories).
    // Parse PNG tEXt chunks once to check freshness and extract video duration in one pass.
    if let Some(cp) = &cache_path
        && let Ok(cache_meta) = fs::metadata(cp)
        && cache_meta.len() <= MAX_THUMB_FILE_BYTES
        && let Ok(bytes) = fs::read(cp)
        && let Some(chunks) = read_png_text_chunks(&bytes)
        && is_cache_fresh_chunks(
            &chunks,
            cache_meta.modified().ok(),
            src_mtime,
            src_size,
            Some(uri.as_str()),
            expected_folder_collage,
        )
        && let Ok(img) = decode_image_from_memory_limited(&bytes)
    {
        let duration = png_text_value(&chunks, "Thumb::VideoDuration").map(str::to_owned);
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        return ThumbResult::Ready {
            path: path.to_path_buf(),
            width,
            height,
            rgba: rgba.into_raw(),
            duration,
        };
    }

    // Fast in-memory negative miss hit for audio files known to lack embedded cover art.
    if is_audio && is_audio_negatively_cached(path, src_mtime_secs, meta.len()) {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    }

    // Skip re-decoding corrupt or artless files while a matching fail marker is current.
    if let Some(fp) = &fail_path
        && is_fail_marker_fresh(fp, src_mtime, src_size, Some(uri.as_str()))
    {
        if is_audio {
            record_audio_negative_miss(path, src_mtime_secs, meta.len());
        }
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    }

    // Cache miss: render folder icon/collage, extract audio/video/pdf/svg, or decode source image.
    let mut duration: Option<String> = None;
    let rgba = if is_dir {
        render_folder_collage_icon_with_mode(
            path,
            THUMB_DIM,
            cache_dir,
            fail_dir,
            folder_collages_enabled,
        )
    } else if is_audio {
        let Some(cover) = extract_audio_cover_uncached(path, THUMB_DIM) else {
            record_audio_negative_miss(path, src_mtime_secs, meta.len());
            if let Some(fp) = &fail_path {
                write_fail_marker(fp, &uri, src_mtime_secs, src_size);
            }
            return ThumbResult::Failed {
                path: path.to_path_buf(),
            };
        };
        clear_audio_negative_miss(path);
        cover
    } else if is_video {
        let Some(frame) = extract_video_frame(path, THUMB_DIM) else {
            if let Some(fp) = &fail_path {
                write_fail_marker(fp, &uri, src_mtime_secs, src_size);
            }
            return ThumbResult::Failed {
                path: path.to_path_buf(),
            };
        };
        duration = probe_video_duration(path);
        frame
    } else if is_pdf {
        let Some(page) = extract_pdf_page(path, THUMB_DIM) else {
            if let Some(fp) = &fail_path {
                write_fail_marker(fp, &uri, src_mtime_secs, src_size);
            }
            return ThumbResult::Failed {
                path: path.to_path_buf(),
            };
        };
        page
    } else if is_svg {
        let Some(raster) = extract_svg_image(path, THUMB_DIM) else {
            if let Some(fp) = &fail_path {
                write_fail_marker(fp, &uri, src_mtime_secs, src_size);
            }
            return ThumbResult::Failed {
                path: path.to_path_buf(),
            };
        };
        raster
    } else {
        let Ok(img) = decode_image_file_limited(path) else {
            if let Some(fp) = &fail_path {
                write_fail_marker(fp, &uri, src_mtime_secs, src_size);
            }
            return ThumbResult::Failed {
                path: path.to_path_buf(),
            };
        };
        let resized = if img.width() > THUMB_DIM || img.height() > THUMB_DIM {
            img.thumbnail(THUMB_DIM, THUMB_DIM)
        } else {
            img
        };
        resized.to_rgba8()
    };
    let (width, height) = rgba.dimensions();

    if let Some(cp) = &cache_path {
        let mut png_bytes = Vec::new();
        if rgba
            .write_to(&mut Cursor::new(&mut png_bytes), image::ImageFormat::Png)
            .is_ok()
        {
            let mtime_str = src_mtime_secs.map(|s| s.to_string());
            let size_str = src_size.map(|sz| sz.to_string());
            let mut entries: Vec<(&str, &str)> = vec![("Thumb::URI", uri.as_str())];
            if let Some(m) = &mtime_str {
                entries.push(("Thumb::MTime", m.as_str()));
            }
            if let Some(sz) = &size_str {
                entries.push(("Thumb::Size", sz.as_str()));
            }
            if let Some(collage_flag) = expected_folder_collage {
                entries.push((
                    "Thumb::FolderCollage",
                    if collage_flag { "1" } else { "0" },
                ));
            }
            if let Some(d) = &duration {
                entries.push(("Thumb::VideoDuration", d.as_str()));
            }

            if let Some(injected) = inject_png_text_chunks(&png_bytes, &entries) {
                let _ = write_bytes_atomic_0600(cp, &injected);
            }
        }
    }

    if let Some(fp) = &fail_path {
        let _ = fs::remove_file(fp);
    }

    ThumbResult::Ready {
        path: path.to_path_buf(),
        width,
        height,
        rgba: rgba.into_raw(),
        duration,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;
    use std::time::Duration;

    static FOLDER_PREVIEW_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct ScratchDir {
        path: PathBuf,
    }

    impl ScratchDir {
        fn new(label: &str) -> Self {
            let base = std::env::temp_dir();
            fs::create_dir_all(&base).expect("create scratch base");
            let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = base.join(format!(
                "rust-fm-thumbs-test-{label}-{}-{seq}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create test scratch dir");
            Self { path }
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn thumbnail_cache_filename(path: &Path) -> String {
        canonical_uri_and_filename(path).1
    }

    fn is_cache_fresh_bytes(
        png_bytes: &[u8],
        cache_mtime: Option<SystemTime>,
        src_modified: Option<SystemTime>,
        src_size: Option<u64>,
    ) -> bool {
        let Some(chunks) = read_png_text_chunks(png_bytes) else {
            return false;
        };
        is_cache_fresh_chunks(&chunks, cache_mtime, src_modified, src_size, None, None)
    }

    fn make_solid_png_bytes(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(width, height, image::Rgba(rgba));
        let mut bytes = Vec::new();
        img.write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
            .expect("encode test PNG");
        bytes
    }

    #[test]
    fn encodes_freedesktop_file_uri_and_md5() {
        let uri = canonical_file_uri(Path::new("/home/user/my photo #1.png"));
        assert_eq!(uri, "file:///home/user/my%20photo%20%231.png");

        let name = thumbnail_cache_filename(Path::new("/nonexistent/test.png"));
        assert!(name.ends_with(".png"));
        assert_eq!(name.len(), 36); // 32 hex chars + ".png"
    }

    #[test]
    fn crc32_matches_ieee_vectors() {
        assert_eq!(crc32_ieee(&[b"123456789"]), 0xCBF4_3926);
        assert_eq!(crc32_ieee(&[b"IEND"]), 0xAE42_6082);
    }

    #[test]
    fn lifo_dedup_queue_replaces_older_and_pops_newest_first() {
        let t1 = UNIX_EPOCH + Duration::from_secs(100);
        let t2 = UNIX_EPOCH + Duration::from_secs(200);
        let mut pending = VecDeque::new();

        enqueue_dedup(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/a.png"),
                modified: Some(t1),
            },
        );
        enqueue_dedup(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/b.png"),
                modified: Some(t1),
            },
        );
        enqueue_dedup(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/c.png"),
                modified: Some(t1),
            },
        );
        // Newer request for a.png replaces the older queued duplicate and moves to top (LIFO).
        enqueue_dedup(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/a.png"),
                modified: Some(t2),
            },
        );

        assert_eq!(pending.len(), 3);

        let first = pending.pop_back().unwrap();
        assert_eq!(first.path, PathBuf::from("/img/a.png"));
        assert_eq!(first.modified, Some(t2));

        let second = pending.pop_back().unwrap();
        assert_eq!(second.path, PathBuf::from("/img/c.png"));

        let third = pending.pop_back().unwrap();
        assert_eq!(third.path, PathBuf::from("/img/b.png"));
        assert!(pending.is_empty());
    }

    #[test]
    fn png_text_inject_extract_and_decode_with_image_crate() {
        let raw = make_solid_png_bytes(4, 3, [12, 34, 56, 255]);
        let injected = inject_png_text_chunks(
            &raw,
            &[
                ("Thumb::URI", "file:///tmp/sample%201.png"),
                ("Thumb::MTime", "1735123456"),
                ("Thumb::Size", "4242"),
            ],
        )
        .expect("inject tEXt chunks");

        let chunks = read_png_text_chunks(&injected).expect("read tEXt chunks");
        assert_eq!(
            png_text_value(&chunks, "Thumb::URI"),
            Some("file:///tmp/sample%201.png")
        );
        assert_eq!(png_text_value(&chunks, "Thumb::MTime"), Some("1735123456"));
        assert_eq!(png_text_value(&chunks, "Thumb::Size"), Some("4242"));

        // Verify the injected PNG is fully valid and decodable by the `image` crate.
        let decoded = image::load_from_memory(&injected)
            .expect("decode injected PNG")
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (4, 3));
        assert_eq!(decoded.get_pixel(0, 0).0, [12, 34, 56, 255]);

        // Re-injecting an existing key replaces it cleanly.
        let updated = inject_png_text_chunks(&injected, &[("Thumb::MTime", "1735999999")])
            .expect("re-inject Thumb::MTime");
        let updated_chunks = read_png_text_chunks(&updated).expect("read updated chunks");
        assert_eq!(
            png_text_value(&updated_chunks, "Thumb::MTime"),
            Some("1735999999")
        );
        assert_eq!(
            updated_chunks
                .iter()
                .filter(|(k, _)| k == "Thumb::MTime")
                .count(),
            1
        );

        // Invalid/truncated PNG input returns None.
        assert!(inject_png_text_chunks(b"not a png", &[("Thumb::MTime", "1")]).is_none());
        assert!(read_png_text_chunks(&injected[..16]).is_none());
    }

    #[test]
    fn cache_permissions_and_mtime_invalidation() {
        let scratch = ScratchDir::new("cache-mtime");
        let normal_dir = scratch.path.join("thumbnails").join("normal");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);
        let src_path = scratch.path.join("photo.png");

        let red_png = make_solid_png_bytes(512, 256, [255, 0, 0, 255]);
        fs::write(&src_path, &red_png).expect("write red source image");

        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_700_000_010);

        let res1 = generate_or_load_thumb(
            &src_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        match res1 {
            ThumbResult::Ready {
                width,
                height,
                rgba,
                ..
            } => {
                assert_eq!((width, height), (256, 128));
                assert_eq!(&rgba[..4], &[255, 0, 0, 255]);
            }
            ThumbResult::Failed { .. } => panic!("expected Ready thumbnail"),
        }

        // Verify 0o700 directory permissions and 0o600 cached file permissions.
        assert_eq!(
            fs::metadata(&normal_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(normal_dir.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let cache_file = normal_dir.join(thumbnail_cache_filename(&src_path));
        assert!(cache_file.exists());
        assert_eq!(
            fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let cached_bytes = fs::read(&cache_file).expect("read cached PNG");
        let chunks = read_png_text_chunks(&cached_bytes).expect("read cached tEXt chunks");
        let expected_uri = canonical_file_uri(&fs::canonicalize(&src_path).unwrap());
        assert_eq!(
            png_text_value(&chunks, "Thumb::URI"),
            Some(expected_uri.as_str())
        );
        assert_eq!(
            png_text_value(&chunks, "Thumb::MTime"),
            Some("1700000000")
        );
        assert_eq!(
            png_text_value(&chunks, "Thumb::Size"),
            Some(red_png.len().to_string().as_str())
        );
        assert!(image::load_from_memory(&cached_bytes).is_ok());

        // Overwrite source with a DIFFERENT-sized green image while keeping the same mtime (t1):
        // Thumb::Size mismatch MUST invalidate the cache and decode the new green image.
        let green_png = make_solid_png_bytes(16, 16, [0, 255, 0, 255]);
        assert_ne!(green_png.len(), red_png.len());
        fs::write(&src_path, &green_png).expect("write green source image");

        let size_invalidated = generate_or_load_thumb(
            &src_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        match size_invalidated {
            ThumbResult::Ready { rgba, .. } => {
                assert_eq!(&rgba[..4], &[0, 255, 0, 255]);
            }
            ThumbResult::Failed { .. } => panic!("expected size-invalidated Ready thumbnail"),
        }

        // Overwrite source with corrupt bytes of the EXACT same length while keeping t1:
        // must hit cache (same Thumb::MTime AND Thumb::Size) and return cached green pixels.
        let same_size_garbage = vec![b'X'; green_png.len()];
        fs::write(&src_path, &same_size_garbage).expect("write same-size placeholder");
        let hit = generate_or_load_thumb(
            &src_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        match hit {
            ThumbResult::Ready { rgba, .. } => {
                assert_eq!(&rgba[..4], &[0, 255, 0, 255]);
            }
            ThumbResult::Failed { .. } => panic!("expected cached Ready hit"),
        }

        // Restore a valid blue PNG and query with a DIFFERENT mtime (t2): must invalidate and decode blue.
        let blue_png = make_solid_png_bytes(16, 16, [0, 0, 255, 255]);
        fs::write(&src_path, &blue_png).expect("write blue source image");
        let invalidated = generate_or_load_thumb(
            &src_path,
            Some(t2),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        match invalidated {
            ThumbResult::Ready { rgba, .. } => {
                assert_eq!(&rgba[..4], &[0, 0, 255, 255]);
            }
            ThumbResult::Failed { .. } => panic!("expected regenerated Ready thumbnail"),
        }

        let updated_bytes = fs::read(&cache_file).expect("read updated cached PNG");
        let updated_chunks = read_png_text_chunks(&updated_bytes).expect("read updated chunks");
        assert_eq!(
            png_text_value(&updated_chunks, "Thumb::MTime"),
            Some("1700000010")
        );

        // Fallback when Thumb::MTime is absent: uses cache_mtime >= src_mtime.
        let plain_png = make_solid_png_bytes(8, 8, [0, 0, 255, 255]);
        assert!(is_cache_fresh_bytes(&plain_png, Some(t2), Some(t1), Some(42)));
        assert!(is_cache_fresh_bytes(&plain_png, Some(t1), Some(t1), Some(42)));
        assert!(!is_cache_fresh_bytes(&plain_png, Some(t1), Some(t2), Some(42)));
    }

    #[test]
    fn corrupt_image_writes_fail_marker_and_skips_redecode_until_mtime_changes() {
        let scratch = ScratchDir::new("fail-marker");
        let normal_dir = scratch.path.join("thumbnails").join("normal");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);
        let img_path = scratch.path.join("broken.png");

        fs::write(&img_path, b"corrupted image payload").expect("write corrupt file");
        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_001_000);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_700_001_050);

        let first = generate_or_load_thumb(
            &img_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        assert!(matches!(first, ThumbResult::Failed { .. }));

        // Verify fail dir 0o700 and fail marker 0o600 + 1x1 RGBA PNG + tEXt metadata.
        assert_eq!(
            fs::metadata(&fail_dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let fail_file = fail_dir.join(thumbnail_cache_filename(&img_path));
        assert!(fail_file.exists());
        assert_eq!(
            fs::metadata(&fail_file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let fail_bytes = fs::read(&fail_file).expect("read fail marker");
        let fail_img = image::load_from_memory(&fail_bytes)
            .expect("decode fail marker PNG")
            .to_rgba8();
        assert_eq!(fail_img.dimensions(), (1, 1));

        let fail_chunks = read_png_text_chunks(&fail_bytes).expect("read fail marker chunks");
        let expected_uri = canonical_file_uri(&fs::canonicalize(&img_path).unwrap());
        assert_eq!(
            png_text_value(&fail_chunks, "Thumb::URI"),
            Some(expected_uri.as_str())
        );
        assert_eq!(
            png_text_value(&fail_chunks, "Thumb::MTime"),
            Some("1700001000")
        );

        // Replace with a valid PNG of the SAME byte size while keeping mtime t1:
        // fail marker must short-circuit and skip re-decoding.
        let valid_png = make_solid_png_bytes(128, 128, [10, 20, 30, 255]);
        // Re-seed corrupt file with exact same length as valid_png to verify same-size fail-marker hit.
        let same_len_corrupt = vec![b'!'; valid_png.len()];
        fs::write(&img_path, &same_len_corrupt).expect("write sized corrupt file");
        let first_sized = generate_or_load_thumb(
            &img_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        assert!(matches!(first_sized, ThumbResult::Failed { .. }));

        fs::write(&img_path, &valid_png).expect("replace with valid PNG");

        let skipped = generate_or_load_thumb(
            &img_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        assert!(matches!(skipped, ThumbResult::Failed { .. }));

        // Update mtime (t2): fail marker is stale, so file decodes and fail marker is cleaned up.
        let recovered = generate_or_load_thumb(
            &img_path,
            Some(t2),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        match recovered {
            ThumbResult::Ready {
                width,
                height,
                rgba,
                ..
            } => {
                assert_eq!((width, height), (128, 128));
                assert_eq!(&rgba[..4], &[10, 20, 30, 255]);
            }
            ThumbResult::Failed { .. } => panic!("expected Ready after mtime change"),
        }
        assert!(!fail_file.exists());
        assert!(normal_dir.join(thumbnail_cache_filename(&img_path)).exists());
    }

    #[test]
    fn folder_thumbnail_generated_and_cached_with_mtime_invalidation() {
        let _guard = FOLDER_PREVIEW_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set_folder_previews_enabled(true);

        let scratch = ScratchDir::new("folder-thumb");
        let normal_dir = scratch.path.join("thumbnails").join("normal");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);
        let folder_path = scratch.path.join("my_folder");
        fs::create_dir_all(&folder_path).expect("create test folder");

        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_002_000);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_700_002_100);

        let res = generate_or_load_thumb(
            &folder_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        match res {
            ThumbResult::Ready {
                width,
                height,
                rgba,
                ..
            } => {
                assert_eq!((width, height), (THUMB_DIM, THUMB_DIM));
                // Folder icons are alpha-blended: a center pixel should be opaque folder blue,
                // not transparent black.
                let i = ((THUMB_DIM / 2) as usize * width as usize + (THUMB_DIM / 2) as usize) * 4;
                let center = &rgba[i..i + 4];
                assert_ne!(center, &[0, 0, 0, 0]);
                assert!(center[3] > 0);
                assert!(!fail_file_for(&fail_dir, &folder_path).exists());
            }
            ThumbResult::Failed { .. } => panic!("folder should always yield a Ready icon"),
        }

        // Folder thumbnails must live in app-private folder-thumbs, NOT shared Freedesktop cache.
        let shared_cache_file = normal_dir.join(thumbnail_cache_filename(&folder_path));
        assert!(
            !shared_cache_file.exists(),
            "folder thumbnail must not pollute shared Freedesktop cache"
        );
        let base_name = thumbnail_cache_filename(&folder_path);
        let cache_file =
            folder_cache_dir_for(&normal_dir).join(folder_cache_filename(&base_name, true));
        assert!(cache_file.exists());
        assert_eq!(
            fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Same mtime: cache hit (same icon bytes).
        let hit = generate_or_load_thumb(
            &folder_path,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        match hit {
            ThumbResult::Ready { rgba, .. } => {
                let cached = fs::read(&cache_file).expect("read cached folder PNG");
                let cached_img = image::load_from_memory(&cached)
                    .expect("decode cached folder PNG")
                    .to_rgba8();
                assert_eq!(rgba[..4], cached_img.get_pixel(0, 0).0);
            }
            ThumbResult::Failed { .. } => panic!("expected cached Ready folder thumbnail"),
        }

        // New mtime: still Ready (regenerated icon), since folder icons never fail.
        let refreshed = generate_or_load_thumb(
            &folder_path,
            Some(t2),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        assert!(matches!(refreshed, ThumbResult::Ready { .. }));

        // Non-existent path yields Failed.
        let missing = scratch.path.join("does_not_exist");
        let missing_res = generate_or_load_thumb(
            &missing,
            Some(t1),
            Some(&normal_dir),
            Some(&fail_dir),
        );
        assert!(matches!(missing_res, ThumbResult::Failed { .. }));
    }

    fn fail_file_for(fail_dir: &Path, path: &Path) -> PathBuf {
        fail_dir.join(thumbnail_cache_filename(path))
    }

    fn generate_test_video(path: &Path, duration_secs: &str, extra_args: &[&str]) -> bool {
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-nostdin")
            .arg("-v")
            .arg("error")
            .arg("-y")
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg(format!("testsrc=duration={duration_secs}:size=320x180:rate=15"))
            .args(extra_args)
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd.status().is_ok_and(|s| s.success()) && path.exists()
    }

    #[test]
    fn video_extension_detection_covers_all_common_formats() {
        for ext in [
            "mp4", "MP4", "mkv", "webm", "mov", "avi", "m4v", "flv", "wmv", "ogv", "mts",
            "m2ts", "3gp", "mpg", "mpeg",
        ] {
            let p = PathBuf::from(format!("/tmp/clip.{ext}"));
            assert!(is_thumbnailable_video(&p), "expected video for .{ext}");
            assert!(is_thumbnailable_media(&p), "expected media for .{ext}");
            assert!(!is_thumbnailable_image(&p), "should not be image for .{ext}");
        }
        // `.ts` requires MPEG-TS sync-byte sniffing so TypeScript files are never misclassified.
        assert!(!is_thumbnailable_video(Path::new("/nonexistent/app.ts")));
        for ext in ["png", "jpg", "jpeg", "gif", "webp", "bmp", "ico"] {
            let p = PathBuf::from(format!("/tmp/photo.{ext}"));
            assert!(is_thumbnailable_image(&p));
            assert!(is_thumbnailable_media(&p));
            assert!(!is_thumbnailable_video(&p));
        }
        for ext in ["txt", "rs", "pdf", "tar", "mp3", "flac", "bin"] {
            let p = PathBuf::from(format!("/tmp/file.{ext}"));
            assert!(!is_thumbnailable_media(&p));
        }
    }

    #[test]
    fn pdf_and_svg_thumbnail_detection_and_svg_extraction() {
        assert!(is_thumbnailable_pdf(Path::new("/tmp/doc.pdf")));
        assert!(is_thumbnailable(Path::new("/tmp/doc.pdf")));
        assert!(is_thumbnailable_svg(Path::new("/tmp/logo.svg")));
        assert!(is_thumbnailable(Path::new("/tmp/logo.svg")));

        let scratch = ScratchDir::new("svg-thumb");
        let svg = scratch.path.join("badge.svg");
        fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="120"><rect width="120" height="120" rx="16" fill="#6ca2ff"/></svg>"##,
        )
        .unwrap();
        let img = extract_svg_image(&svg, 128).expect("rsvg-convert should rasterize SVG");
        assert!(img.width() > 0 && img.width() <= 128);
        assert!(img.height() > 0 && img.height() <= 128);
    }

    #[test]
    fn video_thumbnail_extraction_across_formats_and_short_clips() {
        let scratch = ScratchDir::new("video-formats");
        let normal_dir = scratch.path.join("thumbnails").join("normal");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);

        let cases: &[(&str, &str, &[&str])] = &[
            ("sample.mp4", "2", &["-c:v", "libx264", "-pix_fmt", "yuv420p"]),
            ("sample.mkv", "2", &["-c:v", "mpeg4"]),
            ("sample.webm", "2", &["-c:v", "libvpx"]),
            ("sample.mov", "2", &["-c:v", "mpeg4"]),
            ("sample.avi", "2", &["-c:v", "mpeg4"]),
            ("ultra_short.mp4", "0.2", &["-c:v", "libx264", "-pix_fmt", "yuv420p"]),
        ];

        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_010_000);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_700_010_050);

        for &(filename, dur, args) in cases {
            let vpath = scratch.path.join(filename);
            assert!(
                generate_test_video(&vpath, dur, args),
                "ffmpeg failed to generate {filename}"
            );

            let res = generate_or_load_thumb(&vpath, Some(t1), Some(&normal_dir), Some(&fail_dir));
            match res {
                ThumbResult::Ready {
                    width,
                    height,
                    rgba,
                    ..
                } => {
                    assert!(width > 0 && width <= THUMB_DIM, "{filename} width={width}");
                    assert!(height > 0 && height <= THUMB_DIM, "{filename} height={height}");
                    assert_eq!(rgba.len(), (width * height * 4) as usize);
                    assert!(
                        rgba.as_chunks::<4>()
                            .0
                            .iter()
                            .any(|px| px[3] > 0 && (px[0] > 0 || px[1] > 0 || px[2] > 0)),
                        "{filename} thumbnail was completely blank"
                    );
                }
                ThumbResult::Failed { .. } => panic!("expected Ready thumbnail for {filename}"),
            }

            // Verify Freedesktop cache file + 0o600 permissions + tEXt chunks
            let cache_file = normal_dir.join(thumbnail_cache_filename(&vpath));
            assert!(cache_file.exists(), "missing cache file for {filename}");
            assert_eq!(
                fs::metadata(&cache_file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let cached_bytes = fs::read(&cache_file).unwrap();
            let chunks = read_png_text_chunks(&cached_bytes).unwrap();
            assert_eq!(png_text_value(&chunks, "Thumb::MTime"), Some("1700010000"));

            // Cache hit on same mtime
            let hit = generate_or_load_thumb(&vpath, Some(t1), Some(&normal_dir), Some(&fail_dir));
            assert!(matches!(hit, ThumbResult::Ready { .. }));

            // Cache invalidation on new mtime
            let regen = generate_or_load_thumb(&vpath, Some(t2), Some(&normal_dir), Some(&fail_dir));
            assert!(matches!(regen, ThumbResult::Ready { .. }));
            let updated_chunks = read_png_text_chunks(&fs::read(&cache_file).unwrap()).unwrap();
            assert_eq!(
                png_text_value(&updated_chunks, "Thumb::MTime"),
                Some("1700010050")
            );
        }
    }

    #[test]
    fn corrupt_video_writes_fail_marker_and_recovers_on_mtime_change() {
        let scratch = ScratchDir::new("corrupt-video");
        let normal_dir = scratch.path.join("thumbnails").join("normal");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);
        let vpath = scratch.path.join("broken_clip.mp4");

        fs::write(&vpath, b"not a valid mp4 container").unwrap();
        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_020_000);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_700_020_100);

        let first = generate_or_load_thumb(&vpath, Some(t1), Some(&normal_dir), Some(&fail_dir));
        assert!(matches!(first, ThumbResult::Failed { .. }));
        assert!(fail_file_for(&fail_dir, &vpath).exists());

        // Replace with valid video, keep same mtime -> size change invalidates fail marker, OR
        // same size + same mtime -> short-circuited by fail marker.
        assert!(generate_test_video(
            &vpath,
            "1",
            &["-c:v", "libx264", "-pix_fmt", "yuv420p"]
        ));
        let valid_bytes = fs::read(&vpath).unwrap();
        // Write corrupt bytes of identical length to test same-mtime+same-size fail marker hit.
        fs::write(&vpath, vec![0u8; valid_bytes.len()]).unwrap();
        assert!(matches!(
            generate_or_load_thumb(&vpath, Some(t1), Some(&normal_dir), Some(&fail_dir)),
            ThumbResult::Failed { .. }
        ));
        fs::write(&vpath, &valid_bytes).unwrap();
        let skipped = generate_or_load_thumb(&vpath, Some(t1), Some(&normal_dir), Some(&fail_dir));
        assert!(matches!(skipped, ThumbResult::Failed { .. }));

        // Bump mtime -> recovers cleanly and deletes fail marker
        let recovered =
            generate_or_load_thumb(&vpath, Some(t2), Some(&normal_dir), Some(&fail_dir));
        assert!(matches!(recovered, ThumbResult::Ready { .. }));
        assert!(!fail_file_for(&fail_dir, &vpath).exists());
    }

    #[test]
    fn massive_parallel_thumbnail_worker_stress_60_mixed_items() {
        let scratch = ScratchDir::new("massive-worker");
        let mut expected_ready = Vec::new();
        let mut expected_failed = Vec::new();

        // 25 valid images
        for i in 0..25u8 {
            let p = scratch.path.join(format!("photo_{i:02}.png"));
            let bytes = make_solid_png_bytes(160, 120, [i.wrapping_mul(10), 120, 200, 255]);
            fs::write(&p, bytes).unwrap();
            expected_ready.push(p);
        }

        // 15 valid videos (re-use 1 generated mp4 copied 15 times so test runs fast!)
        let master_vid = scratch.path.join("master_video.mp4");
        assert!(generate_test_video(
            &master_vid,
            "1",
            &["-c:v", "libx264", "-pix_fmt", "yuv420p"]
        ));
        for i in 0..15 {
            let ext = match i % 3 {
                0 => "mp4",
                1 => "mkv",
                _ => "mov",
            };
            let p = scratch.path.join(format!("video_{i:02}.{ext}"));
            fs::copy(&master_vid, &p).unwrap();
            expected_ready.push(p);
        }
        let _ = fs::remove_file(&master_vid);

        // 10 directories
        for i in 0..10 {
            let d = scratch.path.join(format!("folder_{i:02}"));
            fs::create_dir(&d).unwrap();
            expected_ready.push(d);
        }

        // 10 corrupt files (5 images + 5 videos)
        for i in 0..5 {
            let p = scratch.path.join(format!("bad_img_{i}.png"));
            fs::write(&p, b"corrupt png").unwrap();
            expected_failed.push(p);

            let v = scratch.path.join(format!("bad_vid_{i}.mp4"));
            fs::write(&v, b"corrupt mp4").unwrap();
            expected_failed.push(v);
        }

        let total = expected_ready.len() + expected_failed.len();
        assert_eq!(total, 60);

        let worker = ThumbnailWorker::spawn(egui::Context::default());
        let now = Some(SystemTime::now());
        // Enqueue all 60 items (plus duplicates to exercise concurrent dedup)
        for p in expected_ready.iter().chain(expected_failed.iter()) {
            worker.request(p.clone(), now);
        }
        for p in expected_ready.iter().take(10) {
            worker.request(p.clone(), now);
        }

        let mut ready_paths = std::collections::HashSet::new();
        let mut failed_paths = std::collections::HashSet::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);

        while ready_paths.len() + failed_paths.len() < total
            && std::time::Instant::now() < deadline
        {
            for res in worker.drain() {
                match res {
                    ThumbResult::Ready {
                        path,
                        width,
                        height,
                        rgba,
                        ..
                    } => {
                        assert!(width > 0 && height > 0);
                        assert_eq!(rgba.len(), (width * height * 4) as usize);
                        ready_paths.insert(path);
                    }
                    ThumbResult::Failed { path } => {
                        failed_paths.insert(path);
                    }
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(
            ready_paths.len(),
            expected_ready.len(),
            "expected all 50 ready thumbs, got {}",
            ready_paths.len()
        );
        assert_eq!(
            failed_paths.len(),
            expected_failed.len(),
            "expected all 10 failed thumbs, got {}",
            failed_paths.len()
        );
    }

    #[test]
    fn pdf_multipage_and_corrupt_thumbnail_extraction() {
        let scratch = ScratchDir::new("pdf-extract");
        // Minimal valid 2-page PDF document
        let pdf_bytes = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 150] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 200 150] >> endobj\n\
xref\n0 5\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
0000000123 00000 n \n\
0000000192 00000 n \n\
trailer << /Size 5 /Root 1 0 R >>\n\
startxref\n261\n%%EOF\n";
        let pdf_path = scratch.path.join("sample.pdf");
        fs::write(&pdf_path, pdf_bytes).unwrap();

        let img = extract_pdf_page(&pdf_path, 128)
            .expect("pdftoppm must rasterize valid 2-page PDF");
        assert!(img.width() > 0 && img.width() <= 128);
        assert!(img.height() > 0 && img.height() <= 128);

        let corrupt_pdf = scratch.path.join("broken.pdf");
        fs::write(&corrupt_pdf, b"not a valid pdf file").unwrap();
        assert!(extract_pdf_page(&corrupt_pdf, 128).is_none());
    }

    #[test]
    fn formats_video_duration_and_caches_in_png_text_chunk() {
        assert_eq!(format_video_duration(0.0), "0:00");
        assert_eq!(format_video_duration(5.2), "0:05");
        assert_eq!(format_video_duration(134.0), "2:14");
        assert_eq!(format_video_duration(3909.0), "1:05:09");

        let scratch = ScratchDir::new("video-duration-cache");
        let large_dir = scratch.path.join("thumbnails").join("large");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);
        let vpath = scratch.path.join("clip_dur.mp4");
        assert!(generate_test_video(
            &vpath,
            "5",
            &["-c:v", "libx264", "-pix_fmt", "yuv420p"]
        ));

        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_030_000);
        let res = generate_or_load_thumb(&vpath, Some(t1), Some(&large_dir), Some(&fail_dir));
        match res {
            ThumbResult::Ready {
                width,
                height,
                duration,
                ..
            } => {
                assert_eq!(width, 256);
                assert!(height > 0 && height <= 256);
                assert_eq!(duration.as_deref(), Some("0:05"));
            }
            ThumbResult::Failed { .. } => panic!("expected Ready video thumbnail"),
        }

        // Verify Thumb::VideoDuration chunk is persisted in cached PNG.
        let cache_file = large_dir.join(thumbnail_cache_filename(&vpath));
        let cached_bytes = fs::read(&cache_file).unwrap();
        let chunks = read_png_text_chunks(&cached_bytes).unwrap();
        assert_eq!(
            png_text_value(&chunks, "Thumb::VideoDuration"),
            Some("0:05")
        );

        // Overwrite source with corrupt bytes of the EXACT same length while keeping mtime t1:
        // cache hit must still return "0:05" with zero ffprobe invocation.
        let orig_len = fs::metadata(&vpath).unwrap().len() as usize;
        fs::write(&vpath, vec![0u8; orig_len]).unwrap();
        let hit = generate_or_load_thumb(&vpath, Some(t1), Some(&large_dir), Some(&fail_dir));
        match hit {
            ThumbResult::Ready { duration, .. } => {
                assert_eq!(duration.as_deref(), Some("0:05"));
            }
            ThumbResult::Failed { .. } => panic!("expected cached Ready hit with duration"),
        }
    }

    #[test]
    fn request_prefetch_stays_below_visible_and_promotes_when_visible() {
        let t1 = UNIX_EPOCH + Duration::from_secs(100);
        let mut pending = VecDeque::new();

        // Visible item A queued first.
        enqueue_dedup(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/visible_a.png"),
                modified: Some(t1),
            },
        );
        // Prefetch items B and C queued at bottom (low priority).
        enqueue_prefetch(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/prefetch_b.png"),
                modified: Some(t1),
            },
        );
        enqueue_prefetch(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/prefetch_c.png"),
                modified: Some(t1),
            },
        );
        // Prefetching an already-visible item must NOT demote it.
        enqueue_prefetch(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/visible_a.png"),
                modified: Some(t1),
            },
        );

        // Top of LIFO stack must still be visible_a.
        assert_eq!(
            pending.back().map(|r| r.path.as_path()),
            Some(Path::new("/img/visible_a.png"))
        );

        // Promoting prefetch_b to visible moves it to the top.
        enqueue_dedup(
            &mut pending,
            ThumbRequest {
                path: PathBuf::from("/img/prefetch_b.png"),
                modified: Some(t1),
            },
        );
        assert_eq!(pending.pop_back().unwrap().path, PathBuf::from("/img/prefetch_b.png"));
        assert_eq!(pending.pop_back().unwrap().path, PathBuf::from("/img/visible_a.png"));
        assert_eq!(pending.pop_back().unwrap().path, PathBuf::from("/img/prefetch_c.png"));
        assert!(pending.is_empty());
    }

    #[test]
    fn pending_queue_is_bounded_and_bounded_lru_cache_evicts_by_entries_and_bytes() {
        let mut pending = VecDeque::new();
        for i in 0..(MAX_PENDING_QUEUE + 120) {
            enqueue_dedup(
                &mut pending,
                ThumbRequest {
                    path: PathBuf::from(format!("/img/{i}.png")),
                    modified: None,
                },
            );
        }
        assert_eq!(pending.len(), MAX_PENDING_QUEUE);
        // Most recent visible item stays on top
        assert_eq!(
            pending.back().unwrap().path,
            PathBuf::from(format!("/img/{}.png", MAX_PENDING_QUEUE + 119))
        );

        // BoundedThumbCache enforces both entry cap and byte cap with LRU ordering
        let mut cache = BoundedThumbCache::new(3, 1000);
        let a = PathBuf::from("/a.png");
        let b = PathBuf::from("/b.png");
        let c = PathBuf::from("/c.png");
        let d = PathBuf::from("/d.png");

        cache.insert(a.clone(), "a", 300);
        cache.insert(b.clone(), "b", 300);
        cache.insert(c.clone(), "c", 300);
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.total_bytes(), 900);

        // Touch `a` so `b` becomes least-recently-used.
        assert_eq!(cache.get(&a), Some(&"a"));
        cache.insert(d.clone(), "d", 300);
        assert_eq!(cache.len(), 3);
        assert!(cache.peek(&b).is_none(), "LRU entry b should be evicted");
        assert!(cache.peek(&a).is_some());
        assert!(cache.peek(&c).is_some());
        assert!(cache.peek(&d).is_some());

        // Byte budget eviction: inserting a 700-byte entry evicts oldest entries until <= 1000 bytes.
        let big = PathBuf::from("/big.png");
        cache.insert(big.clone(), "big", 700);
        assert!(cache.total_bytes() <= 1000);
        assert!(cache.peek(&big).is_some());
    }

    #[test]
    fn folder_collage_thumbnail_composites_child_images_into_folder_icon() {
        let _guard = FOLDER_PREVIEW_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("folder-collage");
        let cache_dir = scratch.path.join("thumbnails").join("large");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);

        let album = scratch.path.join("album");
        fs::create_dir_all(&album).unwrap();
        fs::write(
            album.join("01_red.png"),
            make_solid_png_bytes(64, 64, [240, 20, 20, 255]),
        )
        .unwrap();
        fs::write(
            album.join("02_green.png"),
            make_solid_png_bytes(64, 64, [20, 220, 20, 255]),
        )
        .unwrap();
        fs::write(
            album.join("03_blue.png"),
            make_solid_png_bytes(64, 64, [20, 40, 240, 255]),
        )
        .unwrap();
        fs::write(
            album.join("04_yellow.png"),
            make_solid_png_bytes(64, 64, [240, 220, 20, 255]),
        )
        .unwrap();

        set_folder_previews_enabled(true);
        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_040_000);
        let res = generate_or_load_thumb(&album, Some(t1), Some(&cache_dir), Some(&fail_dir));
        let (width, height, rgba) = match res {
            ThumbResult::Ready {
                width,
                height,
                rgba,
                ..
            } => (width, height, rgba),
            ThumbResult::Failed { .. } => panic!("expected Ready folder collage"),
        };
        assert_eq!((width, height), (256, 256));
        let collage = image::RgbaImage::from_raw(width, height, rgba).unwrap();

        // Sample the center of each of the 4 quadrants inside the folder body:
        // body_x: 23..233, body_y: 77..230 -> TL~(73, 113), TR~(182, 113), BL~(73, 193), BR~(182, 193)
        let tl = collage.get_pixel(73, 113).0;
        let tr = collage.get_pixel(182, 113).0;
        let bl = collage.get_pixel(73, 193).0;
        let br = collage.get_pixel(182, 193).0;

        assert!(tl[0] > 200 && tl[1] < 50 && tl[2] < 50, "top-left should be red: {tl:?}");
        assert!(tr[1] > 180 && tr[0] < 50 && tr[2] < 50, "top-right should be green: {tr:?}");
        assert!(bl[2] > 200 && bl[0] < 50 && bl[1] < 70, "bottom-left should be blue: {bl:?}");
        assert!(br[0] > 200 && br[1] > 180 && br[2] < 50, "bottom-right should be yellow: {br:?}");

        // Empty folder still produces the modern layered folder blue icon.
        let empty = scratch.path.join("empty_folder");
        fs::create_dir_all(&empty).unwrap();
        let empty_img = render_folder_collage_icon_with_mode(
            &empty,
            256,
            Some(&cache_dir),
            Some(&fail_dir),
            true,
        );
        let plain_ref = render_folder_icon(256);
        let center = empty_img.get_pixel(128, 150).0;
        assert_eq!(center, plain_ref.get_pixel(128, 150).0);
        assert!(center[2] > center[1] && center[1] > center[0] && center[3] == 255, "center={center:?}");
        // Top-right above back flap shoulder should stay transparent (curved folder tab silhouette).
        assert_eq!(empty_img.get_pixel(220, 32).0[3], 0);

        // Recognized folder name (Music) renders a subtle watermark distinct from plain folder.
        let music_dir = scratch.path.join("Music");
        fs::create_dir_all(&music_dir).unwrap();
        let music_img = render_folder_collage_icon_with_mode(
            &music_dir,
            256,
            Some(&cache_dir),
            Some(&fail_dir),
            true,
        );
        assert_ne!(music_img.as_raw(), empty_img.as_raw());

        // Disabling folder previews produces plain folder icon even for non-empty album.
        set_folder_previews_enabled(false);
        let disabled_img = render_folder_collage_icon_with_mode(
            &album,
            256,
            Some(&cache_dir),
            Some(&fail_dir),
            false,
        );
        assert_eq!(disabled_img.get_pixel(73, 113).0, plain_ref.get_pixel(73, 113).0);
        set_folder_previews_enabled(true);
    }

    #[test]
    fn audio_extension_detection_covers_all_supported_formats() {
        for ext in [
            "mp3", "MP3", "flac", "FLAC", "m4a", "aac", "ogg", "opus", "wav", "wma", "aiff",
            "wv", "ape", "alac",
        ] {
            let p = PathBuf::from(format!("/tmp/track.{ext}"));
            assert!(is_thumbnailable_audio(&p), "expected audio for .{ext}");
            assert!(is_thumbnailable(&p), "expected thumbnailable for .{ext}");
            assert!(!is_thumbnailable_image(&p));
            assert!(!is_thumbnailable_video(&p));
        }
        assert!(!is_thumbnailable_audio(Path::new("/tmp/photo.png")));
        assert!(!is_thumbnailable_audio(Path::new("/tmp/clip.mp4")));
        assert!(!is_thumbnailable_audio(Path::new("/tmp/readme.txt")));
    }

    #[test]
    fn audio_cover_extraction_cache_freshness_and_negative_cache() {
        let scratch = ScratchDir::new("audio-cover");
        let cache_dir = scratch.path.join("thumbnails").join("large");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);

        // Create a vivid red cover PNG and embed it into an MP3 with a tricky `-`-prefixed name.
        let cover_png = scratch.path.join("cover.png");
        fs::write(&cover_png, make_solid_png_bytes(128, 128, [235, 30, 40, 255])).unwrap();

        let mp3_with_cover = scratch.path.join("-song:with_cover.mp3");
        let ok = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=stereo",
                "-i",
            ])
            .arg(&cover_png)
            .args([
                "-t",
                "0.5",
                "-map",
                "0:a",
                "-map",
                "1:v",
                "-c:a",
                "libmp3lame",
                "-c:v",
                "mjpeg",
                "-id3v2_version",
                "3",
                "-disposition:v:0",
                "attached_pic",
            ])
            .arg(&mp3_with_cover)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            // Gracefully skip if ffmpeg/libmp3lame is unavailable in minimal environments.
            return;
        }

        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_050_000);
        let t2 = UNIX_EPOCH + Duration::from_secs(1_700_050_060);
        let res = generate_or_load_thumb(
            &mp3_with_cover,
            Some(t1),
            Some(&cache_dir),
            Some(&fail_dir),
        );
        match res {
            ThumbResult::Ready {
                width,
                height,
                rgba,
                ..
            } => {
                assert_eq!((width, height), (128, 128));
                // JPEG round-trip preserves strong red channel Dominance
                assert!(rgba[0] > 180 && rgba[1] < 80 && rgba[2] < 80, "px={:?}", &rgba[..4]);
            }
            ThumbResult::Failed { .. } => panic!("expected embedded audio cover thumbnail"),
        }

        // Verify FreeDesktop cache PNG + Thumb::MTime + Thumb::Size written cleanly.
        let cache_file = cache_dir.join(thumbnail_cache_filename(&mp3_with_cover));
        assert!(cache_file.exists());
        let cached_bytes = fs::read(&cache_file).unwrap();
        let chunks = read_png_text_chunks(&cached_bytes).unwrap();
        assert_eq!(png_text_value(&chunks, "Thumb::MTime"), Some("1700050000"));
        assert_eq!(
            png_text_value(&chunks, "Thumb::Size"),
            Some(fs::metadata(&mp3_with_cover).unwrap().len().to_string().as_str())
        );

        // Cache hit on same mtime + size
        assert!(matches!(
            generate_or_load_thumb(&mp3_with_cover, Some(t1), Some(&cache_dir), Some(&fail_dir)),
            ThumbResult::Ready { .. }
        ));

        // Now test audio WITHOUT cover art -> negative in-memory cache prevents re-spawning ffmpeg.
        let mp3_no_cover = scratch.path.join("no_cover.mp3");
        let ok_plain = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=44100:cl=stereo",
                "-t",
                "0.5",
                "-c:a",
                "libmp3lame",
            ])
            .arg(&mp3_no_cover)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok_plain, "ffmpeg should generate plain mp3");

        let no_cover_size = fs::metadata(&mp3_no_cover).unwrap().len();
        let miss = generate_or_load_thumb(&mp3_no_cover, Some(t1), None, None);
        assert!(matches!(miss, ThumbResult::Failed { .. }));
        assert!(is_audio_negatively_cached(
            &mp3_no_cover,
            Some(system_time_to_unix_secs(t1)),
            no_cover_size
        ));

        // Different mtime or different size misses negative cache cleanly.
        assert!(!is_audio_negatively_cached(
            &mp3_no_cover,
            Some(system_time_to_unix_secs(t2)),
            no_cover_size
        ));
        assert!(!is_audio_negatively_cached(
            &mp3_no_cover,
            Some(system_time_to_unix_secs(t1)),
            no_cover_size + 1
        ));

        // Replacing artless MP3 with cover-bearing MP3 (different size/mtime) extracts cover cleanly!
        fs::copy(&mp3_with_cover, &mp3_no_cover).unwrap();
        let recovered = generate_or_load_thumb(
            &mp3_no_cover,
            Some(t2),
            Some(&cache_dir),
            Some(&fail_dir),
        );
        assert!(matches!(recovered, ThumbResult::Ready { .. }));
    }

    #[test]
    fn worker_drop_clears_pending_queue_immediately() {
        let worker = ThumbnailWorker::spawn(egui::Context::default());
        let queue_ref = Arc::clone(&worker.queue);
        for i in 0..100 {
            worker.request(PathBuf::from(format!("/nonexistent/queued_{i}.png")), None);
        }
        drop(worker);
        let (lock, _) = &*queue_ref;
        let state = lock.lock().unwrap();
        assert!(state.closed);
        assert!(state.pending.is_empty());
    }

    #[test]
    fn run_output_with_timeout_kills_grandchild_holding_stdout_open() {
        let scratch = ScratchDir::new("timeout-grandchild");
        let pid_file = scratch.path.join("grandchild.pid");

        // Case 1: parent and grandchild both sleep holding stdout/stderr open.
        let start = std::time::Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "sleep 30 & echo $! > \"$1\"; exec sleep 30",
            "sh",
            pid_file.to_str().unwrap(),
        ]);
        let res = run_output_with_timeout(&mut cmd, Duration::from_millis(150), 1024);
        let elapsed = start.elapsed();

        assert!(res.is_none(), "timed-out command must return None");
        assert!(
            elapsed < Duration::from_secs(2),
            "must not hang on grandchild holding stdout open; took {elapsed:?}"
        );

        if let Ok(pid_text) = fs::read_to_string(&pid_file)
            && let Ok(gpid) = pid_text.trim().parse::<libc::pid_t>()
        {
            // Give the kernel a brief moment to finish tearing down SIGKILL'd grandchild.
            let deadline = std::time::Instant::now() + Duration::from_millis(500);
            while std::time::Instant::now() < deadline {
                let alive = unsafe { libc::kill(gpid, 0) } == 0;
                if !alive {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            assert_ne!(
                unsafe { libc::kill(gpid, 0) },
                0,
                "grandchild process {gpid} must be terminated by killpg"
            );
        }

        // Case 2: direct child exits quickly while background grandchild holds stdout open.
        let start2 = std::time::Instant::now();
        let mut cmd2 = Command::new("sh");
        cmd2.args(["-c", "sleep 30 & printf 'partial'"]);
        let res2 = run_output_with_timeout(&mut cmd2, Duration::from_millis(150), 1024);
        let elapsed2 = start2.elapsed();
        assert!(res2.is_none());
        assert!(
            elapsed2 < Duration::from_secs(2),
            "exited parent with grandchild holding stdout must not hang; took {elapsed2:?}"
        );

        // Case 3: run_status_with_timeout kills hung process group cleanly.
        let start3 = std::time::Instant::now();
        let mut cmd3 = Command::new("sh");
        cmd3.args(["-c", "sleep 30 & exec sleep 30"]);
        assert!(!run_status_with_timeout(&mut cmd3, Duration::from_millis(150)));
        assert!(start3.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn gvfs_paths_skip_folder_collage_and_external_thumbnailers() {
        let _guard = FOLDER_PREVIEW_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let gvfs_video = Path::new("/run/user/1000/gvfs/mtp:host=phone/DCIM/clip.mp4");
        let gvfs_audio = Path::new("/run/user/1000/gvfs/mtp:host=phone/Music/track.mp3");
        let gvfs_pdf = Path::new("/run/user/1000/gvfs/sftp:host=box/docs/manual.pdf");
        let gvfs_svg = Path::new("/run/user/1000/gvfs/smb-share:server=nas,share=s/logo.svg");

        assert!(extract_video_frame(gvfs_video, 256).is_none());
        assert!(probe_video_duration(gvfs_video).is_none());
        assert!(extract_audio_cover(gvfs_audio, 256).is_none());
        assert!(extract_pdf_page(gvfs_pdf, 256).is_none());
        assert!(extract_svg_image(gvfs_svg, 256).is_none());

        assert!(matches!(
            generate_or_load_thumb(gvfs_video, None, None, None),
            ThumbResult::Failed { .. }
        ));
        assert!(matches!(
            generate_or_load_thumb(gvfs_pdf, None, None, None),
            ThumbResult::Failed { .. }
        ));

        // When XDG_RUNTIME_DIR is a writable isolated temp dir, verify a real folder under
        // $XDG_RUNTIME_DIR/gvfs/... containing a PNG does NOT get crawled for a collage.
        if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            let gvfs_dir = rt
                .join("gvfs")
                .join(format!("rust-fm-thumb-gvfs-{}", std::process::id()));
            if fs::create_dir_all(&gvfs_dir).is_ok() {
                let png = make_solid_png_bytes(64, 64, [255, 0, 0, 255]);
                fs::write(gvfs_dir.join("red.png"), &png).unwrap();
                assert!(crate::fs_ops::is_gvfs_path(&gvfs_dir));

                set_folder_previews_enabled(true);
                let rendered = render_folder_collage_icon_with_mode(&gvfs_dir, 64, None, None, true);
                let plain = render_folder_icon_with_emblem(
                    64,
                    crate::icons::folder_emblem_for_path(&gvfs_dir),
                );
                assert_eq!(
                    rendered.as_raw(),
                    plain.as_raw(),
                    "GVFS folder must render plain icon without crawling child media"
                );
                assert!(matches!(
                    generate_or_load_thumb(&gvfs_dir, None, None, None),
                    ThumbResult::Failed { .. }
                ));

                let _ = fs::remove_dir_all(&gvfs_dir);
            }
        }
    }

    fn make_fifo(path: &Path) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).expect("valid fifo path");
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed for {}", path.display());
    }

    #[test]
    fn ts_sniffing_distinguishes_typescript_from_mpeg_ts_and_guards_fifo_gvfs() {
        let scratch = ScratchDir::new("ts-sniff");

        // Short & long TypeScript files must NEVER be classified as video.
        let short_ts = scratch.path.join("index.ts");
        fs::write(&short_ts, "export const answer: number = 42;\n").unwrap();
        assert!(!is_thumbnailable_video(&short_ts));
        assert!(!is_thumbnailable(&short_ts));

        // Even a >500-byte TypeScript file starting with 'G' (0x47) must not trigger false positive.
        let long_ts = scratch.path.join("Graph.ts");
        let mut ts_src = String::from("Graph.register('node', () => true);\n");
        while ts_src.len() < 600 {
            ts_src.push_str("export function helper(x: number): number { return x + 1; }\n");
        }
        fs::write(&long_ts, &ts_src).unwrap();
        assert!(!is_thumbnailable_video(&long_ts));

        // Synthetic 3-packet MPEG-TS (0x47 at 0, 188, 376) IS recognized as video.
        let mut mpeg_ts_bytes = vec![0u8; 188 * 3];
        mpeg_ts_bytes[0] = 0x47;
        mpeg_ts_bytes[188] = 0x47;
        mpeg_ts_bytes[376] = 0x47;
        let bin_ts = scratch.path.join("broadcast.ts");
        fs::write(&bin_ts, &mpeg_ts_bytes).unwrap();
        assert!(is_thumbnailable_video(&bin_ts));
        assert!(is_thumbnailable(&bin_ts));

        // Missing third sync byte in a >= 377 byte file is rejected.
        let mut bad_third = mpeg_ts_bytes.clone();
        bad_third[376] = 0x00;
        let bad_ts = scratch.path.join("corrupt.ts");
        fs::write(&bad_ts, &bad_third).unwrap();
        assert!(!is_thumbnailable_video(&bad_ts));

        // 2-packet MPEG-TS (189..376 bytes with 0x47 at 0 and 188) is accepted.
        let mut two_pkt = vec![0u8; 188 * 2];
        two_pkt[0] = 0x47;
        two_pkt[188] = 0x47;
        assert!(is_mpeg_ts_bytes(&two_pkt));
        assert!(!is_mpeg_ts_bytes(&two_pkt[..188]));

        // FIFO named `.ts` must return false immediately without opening/blocking.
        let fifo_ts = scratch.path.join("pipe.ts");
        make_fifo(&fifo_ts);
        let start = std::time::Instant::now();
        assert!(!is_thumbnailable_video(&fifo_ts));
        assert!(start.elapsed() < Duration::from_secs(1));

        // GVFS `.ts` path must return false immediately.
        assert!(!is_thumbnailable_video(Path::new(
            "/run/user/1000/gvfs/sftp:host=dev/src/app.ts"
        )));
    }

    #[test]
    fn extractors_reject_fifos_immediately_without_blocking() {
        let scratch = ScratchDir::new("fifo-guards");
        let pdf_fifo = scratch.path.join("doc.pdf");
        let svg_fifo = scratch.path.join("icon.svg");
        let vid_fifo = scratch.path.join("clip.mp4");
        let aud_fifo = scratch.path.join("song.mp3");
        make_fifo(&pdf_fifo);
        make_fifo(&svg_fifo);
        make_fifo(&vid_fifo);
        make_fifo(&aud_fifo);

        let start = std::time::Instant::now();
        assert!(extract_pdf_page(&pdf_fifo, 128).is_none());
        assert!(extract_svg_image(&svg_fifo, 128).is_none());
        assert!(extract_video_frame(&vid_fifo, 128).is_none());
        assert!(probe_video_duration(&vid_fifo).is_none());
        assert!(extract_audio_cover(&aud_fifo, 128).is_none());
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "FIFO guards must return immediately without spawning subprocesses"
        );
    }

    #[test]
    fn is_cache_fresh_chunks_rejects_mismatched_uri_and_folder_collage_tag() {
        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_060_000);
        let chunks = vec![
            ("Thumb::URI".to_owned(), "file:///tmp/photo_a.png".to_owned()),
            ("Thumb::MTime".to_owned(), "1700060000".to_owned()),
            ("Thumb::Size".to_owned(), "1234".to_owned()),
        ];

        assert!(is_cache_fresh_chunks(
            &chunks,
            Some(t1),
            Some(t1),
            Some(1234),
            Some("file:///tmp/photo_a.png"),
            None,
        ));
        assert!(
            !is_cache_fresh_chunks(
                &chunks,
                Some(t1),
                Some(t1),
                Some(1234),
                Some("file:///tmp/photo_b.png"),
                None,
            ),
            "mismatched Thumb::URI must be rejected"
        );

        // Folder collage tag check requires exact match.
        let mut dir_chunks = chunks.clone();
        dir_chunks.push(("Thumb::FolderCollage".to_owned(), "1".to_owned()));
        assert!(is_cache_fresh_chunks(
            &dir_chunks,
            Some(t1),
            Some(t1),
            None,
            Some("file:///tmp/photo_a.png"),
            Some(true),
        ));
        assert!(!is_cache_fresh_chunks(
            &dir_chunks,
            Some(t1),
            Some(t1),
            None,
            Some("file:///tmp/photo_a.png"),
            Some(false),
        ));
        assert!(
            !is_cache_fresh_chunks(
                &chunks,
                Some(t1),
                Some(t1),
                None,
                Some("file:///tmp/photo_a.png"),
                Some(true),
            ),
            "missing Thumb::FolderCollage must be rejected for directory entries"
        );
    }

    #[test]
    fn folder_preview_toggle_separates_disk_cache_and_evicts_worker_mem_cache() {
        let _guard = FOLDER_PREVIEW_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = ScratchDir::new("folder-toggle-cache");
        let shared_large = scratch.path.join("thumbnails").join("large");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);

        let album = scratch.path.join("album");
        fs::create_dir_all(&album).unwrap();
        let photo = album.join("01_red.png");
        fs::write(&photo, make_solid_png_bytes(64, 64, [240, 20, 20, 255])).unwrap();

        let t1 = UNIX_EPOCH + Duration::from_secs(1_700_070_000);
        let plain_ref = render_folder_icon(THUMB_DIM);

        // 1. Enabled -> renders collage and writes ONLY to app-private folder-thumbs (not shared).
        set_folder_previews_enabled(true);
        let enabled_res =
            generate_or_load_thumb(&album, Some(t1), Some(&shared_large), Some(&fail_dir));
        let enabled_rgba = match enabled_res {
            ThumbResult::Ready { rgba, .. } => rgba,
            ThumbResult::Failed { .. } => panic!("expected collage Ready"),
        };
        assert_ne!(enabled_rgba, *plain_ref.as_raw());
        assert!(
            !shared_large.join(thumbnail_cache_filename(&album)).exists(),
            "shared Freedesktop cache must not contain folder PNGs"
        );

        // 2. Disabled with SAME mtime -> returns plain icon immediately (no stale collage!).
        set_folder_previews_enabled(false);
        let disabled_res =
            generate_or_load_thumb(&album, Some(t1), Some(&shared_large), Some(&fail_dir));
        let disabled_rgba = match disabled_res {
            ThumbResult::Ready { rgba, .. } => rgba,
            ThumbResult::Failed { .. } => panic!("expected plain Ready"),
        };
        assert_eq!(disabled_rgba, *plain_ref.as_raw());

        // 3. Verify ThumbnailWorker mem_cache evicts directory entries on toggle while keeping files.
        let worker = ThumbnailWorker::spawn(egui::Context::default());

        let wait_for = |target: &Path| -> Vec<u8> {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while std::time::Instant::now() < deadline {
                for res in worker.drain() {
                    if let ThumbResult::Ready { path, rgba, .. } = res
                        && path == target
                    {
                        return rgba;
                    }
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("timed out waiting for thumbnail of {}", target.display());
        };

        set_folder_previews_enabled(true);
        worker.request(photo.clone(), Some(t1));
        let _ = wait_for(&photo);
        worker.request(album.clone(), Some(t1));
        let worker_collage = wait_for(&album);
        assert_ne!(worker_collage, *plain_ref.as_raw());

        // Toggle OFF -> mem_cache directory entry must be evicted while file entry stays cached.
        set_folder_previews_enabled(false);
        worker.request(album.clone(), Some(t1));
        let worker_plain = wait_for(&album);
        assert_eq!(worker_plain, *plain_ref.as_raw());
        {
            let state = worker.mem_cache.lock().unwrap();
            assert!(
                state.cache.peek(&photo).is_some(),
                "file thumbnail must remain in mem_cache after folder preview toggle"
            );
        }

        // Toggle back ON -> immediately returns collage again with same mtime!
        set_folder_previews_enabled(true);
        worker.request(album.clone(), Some(t1));
        let worker_collage_again = wait_for(&album);
        assert_ne!(worker_collage_again, *plain_ref.as_raw());
    }

    #[test]
    fn folder_collage_bounds_bad_videos_and_prioritizes_valid_images() {
        let _guard = FOLDER_PREVIEW_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set_folder_previews_enabled(true);

        let scratch = ScratchDir::new("folder-collage-bounded");
        let cache_dir = scratch.path.join("thumbnails").join("large");
        let fail_dir = scratch.path.join("thumbnails").join("fail").join(FAIL_APP_DIR);
        let mixed = scratch.path.join("mixed_media");
        fs::create_dir_all(&mixed).unwrap();

        // Alphabetically-earlier corrupt videos that would previously starve images & stall worker.
        for i in 0..10 {
            fs::write(mixed.join(format!("00_bad_{i:02}.mp4")), b"not a valid video").unwrap();
        }
        // Valid red image sorted alphabetically AFTER the corrupt videos.
        fs::write(
            mixed.join("zz_good.png"),
            make_solid_png_bytes(64, 64, [240, 20, 20, 255]),
        )
        .unwrap();

        let start = std::time::Instant::now();
        let collage = render_folder_collage_icon_with_mode(
            &mixed,
            256,
            Some(&cache_dir),
            Some(&fail_dir),
            true,
        );
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(6),
            "bounded collage should finish quickly; took {elapsed:?}"
        );
        // Single-tile slot covers center of folder body -> should contain red pixels from zz_good.png.
        let px = collage.get_pixel(128, 150).0;
        assert!(
            px[0] > 200 && px[1] < 60 && px[2] < 60,
            "valid image should be prioritized over corrupt videos; got {px:?}"
        );
    }
}
