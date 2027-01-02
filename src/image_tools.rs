use std::ffi::{OsStr, OsString};
use std::fs::{self, OpenOptions};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat};

const MAX_IMAGE_DIM: u32 = 16_384;
const MAX_IMAGE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;
static IMG_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    KeepOriginal,
    Png,
    Jpeg,
    WebP,
    Bmp,
}

impl OutputFormat {
    pub const ALL: [OutputFormat; 5] = [
        OutputFormat::KeepOriginal,
        OutputFormat::Png,
        OutputFormat::Jpeg,
        OutputFormat::WebP,
        OutputFormat::Bmp,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::KeepOriginal => "Keep Original",
            Self::Png => "PNG (.png)",
            Self::Jpeg => "JPEG (.jpg)",
            Self::WebP => "WebP (.webp)",
            Self::Bmp => "BMP (.bmp)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RotateOp {
    None,
    R90,
    R180,
    R270,
}

impl RotateOp {
    pub const ALL: [RotateOp; 4] = [
        RotateOp::None,
        RotateOp::R90,
        RotateOp::R180,
        RotateOp::R270,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::R90 => "90° CW",
            Self::R180 => "180°",
            Self::R270 => "270° CW",
        }
    }
}

#[derive(Clone, Debug)]
pub struct BatchImageConfig {
    pub format: OutputFormat,
    pub max_width: Option<u32>,
    pub max_height: Option<u32>,
    pub rotate: RotateOp,
    pub suffix: String,
}

#[derive(Clone, Debug)]
pub struct BatchImageReport {
    pub succeeded: usize,
    pub failed: Vec<(PathBuf, String)>,
    pub outputs: Vec<PathBuf>,
}

struct ImageJob {
    generation: u64,
    paths: Vec<PathBuf>,
    cfg: BatchImageConfig,
    cancel: Arc<AtomicBool>,
}

struct LazyImageState {
    req_tx: Sender<ImageJob>,
    handle: thread::JoinHandle<()>,
}

pub struct ImageToolsWorker {
    repaint_ctx: egui::Context,
    res_tx: Sender<(u64, BatchImageReport)>,
    res_rx: Receiver<(u64, BatchImageReport)>,
    latest_gen: Arc<AtomicU64>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    state: Mutex<Option<LazyImageState>>,
}

impl Drop for ImageToolsWorker {
    fn drop(&mut self) {
        self.cancel();
        if let Ok(mut guard) = self.state.lock()
            && let Some(st) = guard.take()
        {
            drop(st.req_tx);
            let _ = st.handle.join();
        }
    }
}

impl ImageToolsWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (res_tx, res_rx) = mpsc::channel::<(u64, BatchImageReport)>();
        Self {
            repaint_ctx,
            res_tx,
            res_rx,
            latest_gen: Arc::new(AtomicU64::new(0)),
            active_cancel: Arc::new(Mutex::new(None)),
            state: Mutex::new(None),
        }
    }

    pub fn run(&self, paths: Vec<PathBuf>, cfg: BatchImageConfig) {
        let generation = self.latest_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.cancel();
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(Arc::clone(&cancel));
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.is_none() {
            let (req_tx, req_rx) = mpsc::channel::<ImageJob>();
            let res_tx = self.res_tx.clone();
            let worker_gen = Arc::clone(&self.latest_gen);
            let repaint_ctx = self.repaint_ctx.clone();
            if let Ok(handle) = thread::Builder::new()
                .name("nautix-image-tools".to_owned())
                .spawn(move || {
                    while let Ok(mut job) = req_rx.recv() {
                        // Coalesce bursty runs and process only the latest batch request.
                        while let Ok(newer) = req_rx.try_recv() {
                            job = newer;
                        }
                        if worker_gen.load(Ordering::SeqCst) != job.generation
                            || job.cancel.load(Ordering::Relaxed)
                        {
                            continue;
                        }
                        let report =
                            process_images_with_cancel(&job.paths, &job.cfg, &job.cancel);
                        if worker_gen.load(Ordering::SeqCst) != job.generation {
                            continue;
                        }
                        if res_tx.send((job.generation, report)).is_err() {
                            break;
                        }
                        repaint_ctx.request_repaint();
                    }
                })
            {
                *state = Some(LazyImageState { req_tx, handle });
            }
        }
        if let Some(st) = state.as_ref() {
            let _ = st.req_tx.send(ImageJob {
                generation,
                paths,
                cfg,
                cancel,
            });
        }
    }

    pub fn cancel(&self) {
        if let Ok(guard) = self.active_cancel.lock()
            && let Some(flag) = guard.as_ref()
        {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn poll(&self) -> Option<BatchImageReport> {
        let current = self.latest_gen.load(Ordering::SeqCst);
        let mut latest = None;
        while let Ok((generation, r)) = self.res_rx.try_recv() {
            if generation == current {
                latest = Some(r);
            }
        }
        latest
    }
}

fn process_images_with_cancel(
    paths: &[PathBuf],
    cfg: &BatchImageConfig,
    cancel: &AtomicBool,
) -> BatchImageReport {
    let mut succeeded = 0usize;
    let mut failed = Vec::new();
    let mut outputs = Vec::new();

    for src in paths {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        match process_single_image(src, cfg, cancel) {
            Ok(Some(dest)) => {
                succeeded += 1;
                outputs.push(dest);
            }
            Ok(None) => {
                // Cancelled mid-image cleanly without leaving partial output.
                break;
            }
            Err(err) => {
                failed.push((src.clone(), err));
            }
        }
    }

    BatchImageReport {
        succeeded,
        failed,
        outputs,
    }
}

fn process_single_image(
    src: &Path,
    cfg: &BatchImageConfig,
    cancel: &AtomicBool,
) -> Result<Option<PathBuf>, String> {
    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if crate::fs_ops::is_gvfs_path(src) {
        return Err("Cannot process images directly on a GVFS remote mount".to_owned());
    }

    let meta = fs::metadata(src).map_err(|e| format!("Cannot inspect image: {e}"))?;
    if !meta.is_file() {
        return Err("Cannot process non-regular file".to_owned());
    }

    let parent_dir = src
        .parent()
        .ok_or_else(|| "Image has no parent directory".to_owned())?;
    let stem_os = src
        .file_stem()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| OsStr::new("image"));

    let mut reader = image::ImageReader::open(src)
        .map_err(|e| format!("Cannot open image: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("Cannot detect image format: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);
    reader.limits(limits);

    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if crate::fs_ops::is_gvfs_path(src) {
        return Err("Cannot process images directly on a GVFS remote mount".to_owned());
    }

    let mut img = reader
        .decode()
        .map_err(|e| format!("Cannot decode image: {e}"))?;

    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if crate::fs_ops::is_gvfs_path(src) {
        return Err("Cannot process images directly on a GVFS remote mount".to_owned());
    }

    img = match cfg.rotate {
        RotateOp::None => img,
        RotateOp::R90 => img.rotate90(),
        RotateOp::R180 => img.rotate180(),
        RotateOp::R270 => img.rotate270(),
    };

    let max_w = cfg.max_width.filter(|&w| w > 0);
    let max_h = cfg.max_height.filter(|&h| h > 0);
    if max_w.is_some() || max_h.is_some() {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let limit_w = max_w.unwrap_or(u32::MAX);
        let limit_h = max_h.unwrap_or(u32::MAX);
        if img.width() > limit_w || img.height() > limit_h {
            img = img.resize(limit_w, limit_h, FilterType::Lanczos3);
        }
    }

    if cancel.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if crate::fs_ops::is_gvfs_path(src) {
        return Err("Cannot process images directly on a GVFS remote mount".to_owned());
    }

    let (target_fmt, ext) = resolve_output_format(src, cfg.format);
    let normalized = normalize_for_format(img, target_fmt)?;

    let clean_suffix = cfg.suffix.trim();
    let mut stem_with_suffix = OsString::from(stem_os);
    stem_with_suffix.push(clean_suffix);
    validate_output_filename(clean_suffix, &stem_with_suffix, ext)?;

    let dest = save_image_atomic(parent_dir, &stem_with_suffix, ext, &normalized, target_fmt)?;
    Ok(Some(dest))
}

#[cfg(any(windows, test))]
fn validate_windows_output_name(name: &str) -> Result<(), String> {
    if name.chars().any(|c| {
        matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) <= 0x1F
    }) {
        return Err("Output filename contains forbidden Windows character".to_owned());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("Output filename cannot end with '.' or space on Windows".to_owned());
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err("Output filename is reserved on Windows".to_owned());
    }
    if name.encode_utf16().count() > 255 {
        return Err("Output filename exceeds 255 UTF-16 code units".to_owned());
    }
    Ok(())
}

fn validate_output_filename(
    suffix: &str,
    stem_with_suffix: &OsStr,
    ext: &str,
) -> Result<(), String> {
    if suffix.chars().any(|c| matches!(c, '/' | '\\' | '\0')) {
        return Err("Suffix cannot contain '/', '\\\\', or NUL".to_owned());
    }
    let mut final_name = OsString::from(stem_with_suffix);
    if !ext.is_empty() {
        final_name.push(".");
        final_name.push(ext);
    }
    if final_name.is_empty() || final_name == OsStr::new(".") || final_name == OsStr::new("..") {
        return Err("Invalid output filename".to_owned());
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let bytes = final_name.as_bytes();
        if bytes.iter().any(|&b| b == b'/' || b == 0) {
            return Err("Output filename cannot contain '/' or NUL".to_owned());
        }
        if bytes.len() > 255 {
            return Err("Output filename exceeds 255 bytes".to_owned());
        }
    }
    #[cfg(windows)]
    {
        let name = final_name.to_string_lossy();
        validate_windows_output_name(&name)?;
    }
    #[cfg(not(any(unix, windows)))]
    {
        let name = final_name.to_string_lossy();
        if name.chars().any(|c| matches!(c, '/' | '\\' | '\0')) {
            return Err("Output filename cannot contain path separators or NUL".to_owned());
        }
        if name.len() > 255 {
            return Err("Output filename exceeds 255 bytes".to_owned());
        }
    }
    Ok(())
}

fn flatten_to_rgb8_on_white(img: &DynamicImage) -> image::RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = image::RgbImage::new(w, h);
    for (dst_px, src_px) in out.pixels_mut().zip(rgba.pixels()) {
        let [r, g, b, a] = src_px.0;
        let alpha = u16::from(a);
        let inv = 255u16 - alpha;
        let blend = |c: u8| -> u8 { ((u16::from(c) * alpha + 255 * inv + 127) / 255) as u8 };
        *dst_px = image::Rgb([blend(r), blend(g), blend(b)]);
    }
    out
}

fn normalize_for_format(img: DynamicImage, fmt: ImageFormat) -> Result<DynamicImage, String> {
    match fmt {
        ImageFormat::Jpeg => Ok(DynamicImage::ImageRgb8(flatten_to_rgb8_on_white(&img))),
        ImageFormat::WebP => {
            if img.color().has_alpha() {
                Ok(DynamicImage::ImageRgba8(img.to_rgba8()))
            } else {
                Ok(DynamicImage::ImageRgb8(img.to_rgb8()))
            }
        }
        ImageFormat::Bmp => {
            if matches!(img, DynamicImage::ImageLuma8(_)) {
                Ok(img)
            } else if img.color().has_alpha() {
                Ok(DynamicImage::ImageRgba8(img.to_rgba8()))
            } else {
                Ok(DynamicImage::ImageRgb8(img.to_rgb8()))
            }
        }
        ImageFormat::Gif => Ok(DynamicImage::ImageRgba8(img.to_rgba8())),
        ImageFormat::Ico => {
            if img.width() > 256 || img.height() > 256 {
                return Err(format!(
                    "ICO format supports dimensions up to 256×256 (got {}×{})",
                    img.width(),
                    img.height()
                ));
            }
            Ok(DynamicImage::ImageRgba8(img.to_rgba8()))
        }
        ImageFormat::Png => match img {
            DynamicImage::ImageRgb32F(_) => Ok(DynamicImage::ImageRgb16(img.to_rgb16())),
            DynamicImage::ImageRgba32F(_) => Ok(DynamicImage::ImageRgba16(img.to_rgba16())),
            other => Ok(other),
        },
        _ => Ok(img),
    }
}

fn candidate_dest_path(
    parent_dir: &Path,
    stem_with_suffix: &OsStr,
    ext: &str,
    attempt: u32,
) -> PathBuf {
    let mut name = OsString::from(stem_with_suffix);
    if attempt == 1 {
        name.push(" (copy)");
    } else if attempt > 1 && attempt < 10_000 {
        name.push(format!(" (copy {attempt})"));
    } else if attempt >= 10_000 {
        let seq = IMG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        name.push(format!(".copy-{}-{seq}", std::process::id()));
    }
    name.push(".");
    name.push(ext);
    parent_dir.join(name)
}

fn save_image_atomic(
    parent_dir: &Path,
    stem_with_suffix: &OsStr,
    ext: &str,
    img: &DynamicImage,
    fmt: ImageFormat,
) -> Result<PathBuf, String> {
    let (tmp_path, file) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = IMG_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let cand = parent_dir.join(format!(".nautix-img.{}.{seq}.tmp", std::process::id()));
            match OpenOptions::new().write(true).create_new(true).open(&cand) {
                Ok(f) => {
                    created = Some((cand, f));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Failed to create temporary output file: {e}")),
            }
        }
        created.ok_or_else(|| {
            "Failed to create temporary output file: too many name collisions".to_owned()
        })?
    };

    let write_res = (|| -> Result<(), String> {
        let mut writer = BufWriter::new(file);
        img.write_to(&mut writer, fmt)
            .map_err(|e| format!("Failed to encode image: {e}"))?;
        let file = writer
            .into_inner()
            .map_err(|e| format!("Failed to flush encoded image: {}", e.error()))?;
        if let Err(e) = file.sync_all()
            && !crate::fs_ops::is_nonfatal_fs_attr_error(&e)
        {
            return Err(format!("Failed to sync encoded image: {e}"));
        }
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    for attempt in 0u32..10_064 {
        let dest = candidate_dest_path(parent_dir, stem_with_suffix, ext, attempt);
        match crate::fs_ops::rename_no_replace(&tmp_path, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(format!("Failed to finalize saved image: {e}"));
            }
        }
    }

    let _ = fs::remove_file(&tmp_path);
    Err("Failed to finalize saved image: could not allocate unique filename".to_owned())
}

fn resolve_output_format(src: &Path, fmt: OutputFormat) -> (ImageFormat, &'static str) {
    match fmt {
        OutputFormat::Png => (ImageFormat::Png, "png"),
        OutputFormat::Jpeg => (ImageFormat::Jpeg, "jpg"),
        OutputFormat::WebP => (ImageFormat::WebP, "webp"),
        OutputFormat::Bmp => (ImageFormat::Bmp, "bmp"),
        OutputFormat::KeepOriginal => {
            let ext = src
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase);
            match ext.as_deref() {
                Some("jpg" | "jpeg") => (ImageFormat::Jpeg, "jpg"),
                Some("webp") => (ImageFormat::WebP, "webp"),
                Some("bmp") => (ImageFormat::Bmp, "bmp"),
                Some("gif") => (ImageFormat::Gif, "gif"),
                Some("ico") => (ImageFormat::Ico, "ico"),
                _ => (ImageFormat::Png, "png"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn process_images_sync(paths: &[PathBuf], cfg: &BatchImageConfig) -> BatchImageReport {
        process_images_with_cancel(paths, cfg, &AtomicBool::new(false))
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-imgtools-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    fn write_sample_rgba_png(path: &Path, w: u32, h: u32) {
        let img = image::RgbaImage::from_pixel(w, h, image::Rgba([40, 120, 220, 180]));
        img.save_with_format(path, ImageFormat::Png).unwrap();
    }

    #[test]
    fn converts_png_to_jpeg_webp_and_bmp() {
        let dir = unique_temp_dir("convert");
        let src = dir.join("sample.png");
        write_sample_rgba_png(&src, 64, 32);

        for (fmt, expected_ext) in [
            (OutputFormat::Jpeg, "jpg"),
            (OutputFormat::WebP, "webp"),
            (OutputFormat::Bmp, "bmp"),
        ] {
            let cfg = BatchImageConfig {
                format: fmt,
                max_width: None,
                max_height: None,
                rotate: RotateOp::None,
                suffix: "_out".to_owned(),
            };
            let report = process_images_sync(std::slice::from_ref(&src), &cfg);
            assert_eq!(report.succeeded, 1, "failed for {expected_ext}: {:?}", report.failed);
            assert!(report.failed.is_empty());
            let out = &report.outputs[0];
            assert_eq!(out.extension().and_then(|e| e.to_str()), Some(expected_ext));
            let decoded = image::open(out).expect("converted image must decode");
            assert_eq!((decoded.width(), decoded.height()), (64, 32));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resizes_proportionally_rotates_and_never_overwrites() {
        let dir = unique_temp_dir("resize-rot");
        let src = dir.join("photo.png");
        write_sample_rgba_png(&src, 200, 100);

        // Proportional resize 200x100 -> max_width 100 => 100x50.
        let resize_cfg = BatchImageConfig {
            format: OutputFormat::KeepOriginal,
            max_width: Some(100),
            max_height: None,
            rotate: RotateOp::None,
            suffix: String::new(),
        };
        let r1 = process_images_sync(std::slice::from_ref(&src), &resize_cfg);
        assert_eq!(r1.succeeded, 1);
        assert_ne!(r1.outputs[0], src, "must not overwrite original file");
        let d1 = image::open(&r1.outputs[0]).unwrap();
        assert_eq!((d1.width(), d1.height()), (100, 50));

        // 90° CW rotation: 200x100 -> 100x200.
        let rot90 = BatchImageConfig {
            format: OutputFormat::Png,
            max_width: None,
            max_height: None,
            rotate: RotateOp::R90,
            suffix: "_r90".to_owned(),
        };
        let r2 = process_images_sync(std::slice::from_ref(&src), &rot90);
        assert_eq!(r2.succeeded, 1);
        let d2 = image::open(&r2.outputs[0]).unwrap();
        assert_eq!((d2.width(), d2.height()), (100, 200));

        // 180° rotation: 200x100 -> 200x100.
        let rot180 = BatchImageConfig {
            format: OutputFormat::Png,
            max_width: None,
            max_height: None,
            rotate: RotateOp::R180,
            suffix: "_r180".to_owned(),
        };
        let r3 = process_images_sync(std::slice::from_ref(&src), &rot180);
        assert_eq!(r3.succeeded, 1);
        let d3 = image::open(&r3.outputs[0]).unwrap();
        assert_eq!((d3.width(), d3.height()), (200, 100));

        // 270° CW rotation: 200x100 -> 100x200.
        let rot270 = BatchImageConfig {
            format: OutputFormat::Png,
            max_width: None,
            max_height: None,
            rotate: RotateOp::R270,
            suffix: "_r270".to_owned(),
        };
        let r4 = process_images_sync(std::slice::from_ref(&src), &rot270);
        assert_eq!(r4.succeeded, 1);
        let d4 = image::open(&r4.outputs[0]).unwrap();
        assert_eq!((d4.width(), d4.height()), (100, 200));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_fifo_and_respects_cancel_flag() {
        let dir = unique_temp_dir("safety-cancel");
        let img1 = dir.join("one.png");
        let img2 = dir.join("two.png");
        write_sample_rgba_png(&img1, 16, 16);
        write_sample_rgba_png(&img2, 16, 16);

        let cfg = BatchImageConfig {
            format: OutputFormat::Png,
            max_width: None,
            max_height: None,
            rotate: RotateOp::None,
            suffix: "_out".to_owned(),
        };

        // Pre-set cancel flag stops before processing any images.
        let cancel = AtomicBool::new(true);
        let cancelled = process_images_with_cancel(&[img1.clone(), img2.clone()], &cfg, &cancel);
        assert_eq!(cancelled.succeeded, 0);
        assert!(cancelled.outputs.is_empty());

        // Worker cancel() method is callable cleanly.
        let worker = ImageToolsWorker::spawn(egui::Context::default());
        worker.cancel();

        // FIFO is rejected cleanly without blocking.
        let fifo = dir.join("img.fifo");
        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            let rep = process_images_sync(std::slice::from_ref(&fifo), &cfg);
            assert_eq!(rep.succeeded, 0);
            assert_eq!(rep.failed.len(), 1);
            assert!(rep.failed[0].1.contains("non-regular"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalizes_grayscale_and_16bit_for_webp_and_bmp_and_composites_jpeg_on_white() {
        let dir = unique_temp_dir("color-norm");

        // Grayscale L8, Grayscale+Alpha La8, and 16-bit L16 / Rgba16 PNG inputs.
        let gray_l8 = dir.join("gray_l8.png");
        image::GrayImage::from_pixel(16, 16, image::Luma([128]))
            .save_with_format(&gray_l8, ImageFormat::Png)
            .unwrap();

        let gray_la8 = dir.join("gray_la8.png");
        image::GrayAlphaImage::from_pixel(16, 16, image::LumaA([200, 128]))
            .save_with_format(&gray_la8, ImageFormat::Png)
            .unwrap();

        let img_16 = dir.join("rgb16.png");
        image::ImageBuffer::<image::Rgb<u16>, Vec<u16>>::from_pixel(
            16,
            16,
            image::Rgb([40_000, 20_000, 10_000]),
        )
        .save_with_format(&img_16, ImageFormat::Png)
        .unwrap();

        for fmt in [OutputFormat::WebP, OutputFormat::Bmp] {
            let cfg = BatchImageConfig {
                format: fmt,
                max_width: None,
                max_height: None,
                rotate: RotateOp::None,
                suffix: "_conv".to_owned(),
            };
            let rep = process_images_sync(
                &[gray_l8.clone(), gray_la8.clone(), img_16.clone()],
                &cfg,
            );
            assert_eq!(rep.succeeded, 3, "expected all 3 to convert to {fmt:?}: {:?}", rep.failed);
            assert!(rep.failed.is_empty());
            for out in &rep.outputs {
                assert!(fs::metadata(out).unwrap().len() > 0);
                let dec = image::open(out).expect("converted output must decode");
                assert_eq!((dec.width(), dec.height()), (16, 16));
            }
        }

        // Transparent RGBA -> JPEG must composite over white (not black).
        let transparent = dir.join("trans.png");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([0, 0, 0, 0]))
            .save_with_format(&transparent, ImageFormat::Png)
            .unwrap();
        let jpg_cfg = BatchImageConfig {
            format: OutputFormat::Jpeg,
            max_width: None,
            max_height: None,
            rotate: RotateOp::None,
            suffix: "_jpg".to_owned(),
        };
        let rep_jpg = process_images_sync(std::slice::from_ref(&transparent), &jpg_cfg);
        assert_eq!(rep_jpg.succeeded, 1);
        let decoded_jpg = image::open(&rep_jpg.outputs[0]).unwrap().to_rgb8();
        let px = decoded_jpg.get_pixel(8, 8).0;
        assert!(
            px[0] >= 250 && px[1] >= 250 && px[2] >= 250,
            "transparent pixel saved to JPEG must composite over white, got {px:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn keep_original_preserves_gif_ico_non_utf8_stem_and_atomic_save_leaves_no_zero_byte_file() {
        use std::os::unix::ffi::OsStrExt;

        let dir = unique_temp_dir("gif-ico-atomic");

        // .gif KeepOriginal stays .gif
        let src_gif = dir.join("anim.gif");
        image::RgbaImage::from_pixel(16, 16, image::Rgba([10, 200, 30, 255]))
            .save_with_format(&src_gif, ImageFormat::Gif)
            .unwrap();
        let keep_cfg = BatchImageConfig {
            format: OutputFormat::KeepOriginal,
            max_width: None,
            max_height: None,
            rotate: RotateOp::None,
            suffix: "_out".to_owned(),
        };
        let r_gif = process_images_sync(std::slice::from_ref(&src_gif), &keep_cfg);
        assert_eq!(r_gif.succeeded, 1, "gif KeepOriginal failed: {:?}", r_gif.failed);
        assert_eq!(r_gif.outputs[0].extension().and_then(|e| e.to_str()), Some("gif"));

        // .ico KeepOriginal stays .ico when <= 256x256
        let src_ico = dir.join("icon.ico");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([200, 50, 50, 255]))
            .save_with_format(&src_ico, ImageFormat::Ico)
            .unwrap();
        let r_ico = process_images_sync(std::slice::from_ref(&src_ico), &keep_cfg);
        assert_eq!(r_ico.succeeded, 1, "ico KeepOriginal failed: {:?}", r_ico.failed);
        assert_eq!(r_ico.outputs[0].extension().and_then(|e| e.to_str()), Some("ico"));

        // Oversized image saved to ICO errors cleanly and leaves NO 0-byte dest or temp file.
        let big_ico_src = dir.join("too_big.ico");
        image::RgbaImage::from_pixel(300, 300, image::Rgba([1, 2, 3, 255]))
            .save_with_format(&big_ico_src, ImageFormat::Png)
            .unwrap();
        let r_big = process_images_sync(std::slice::from_ref(&big_ico_src), &keep_cfg);
        assert_eq!(r_big.succeeded, 0);
        assert_eq!(r_big.failed.len(), 1);
        assert!(!dir.join("too_big_out.ico").exists(), "failed encode must not leave 0-byte dest");
        let stray_tmps: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".nautix-img."))
            .collect();
        assert!(stray_tmps.is_empty(), "failed encode must not leave stray temp files: {stray_tmps:?}");

        // Non-UTF-8 stem preserved in output filename.
        let raw_src = dir.join(OsStr::from_bytes(b"img_\xff_stem.png"));
        write_sample_rgba_png(&raw_src, 16, 16);
        let r_raw = process_images_sync(std::slice::from_ref(&raw_src), &keep_cfg);
        assert_eq!(r_raw.succeeded, 1);
        let expected_name = OsStr::from_bytes(b"img_\xff_stem_out.png");
        assert_eq!(r_raw.outputs[0].file_name(), Some(expected_name));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_suffix_gvfs_windows_names_and_unique_fallback() {
        // GVFS paths must be rejected immediately.
        let cfg = BatchImageConfig {
            format: OutputFormat::Png,
            max_width: None,
            max_height: None,
            rotate: RotateOp::None,
            suffix: "_out".to_owned(),
        };
        let gvfs = PathBuf::from("/run/user/1000/gvfs/sftp:host=example/photo.png");
        let rep = process_images_sync(std::slice::from_ref(&gvfs), &cfg);
        assert_eq!(rep.succeeded, 0);
        assert!(rep.failed[0].1.contains("GVFS"));

        // Invalid suffixes rejected.
        assert!(validate_output_filename("a/b", OsStr::new("imga/b"), "png").is_err());
        assert!(validate_output_filename(r"a\b", OsStr::new(r"imga\b"), "png").is_err());
        assert!(validate_output_filename("a\0b", OsStr::new("imga\0b"), "png").is_err());

        // Windows reserved/forbidden/trailing/length checks.
        for bad in ["CON.png", "aux.jpg", "a:b.png", "a?.png", "a.png.", "a.png "] {
            assert!(
                validate_windows_output_name(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
        assert!(validate_windows_output_name(&format!("{}.png", "x".repeat(255))).is_err());
        assert!(validate_windows_output_name("photo_out.png").is_ok());

        // Fallback past 10_000 produces unique PID/seq names rather than fixed `.copy`.
        let dir = Path::new("/tmp");
        let f1 = candidate_dest_path(dir, OsStr::new("img"), "png", 10_000);
        let f2 = candidate_dest_path(dir, OsStr::new("img"), "png", 10_001);
        assert_ne!(f1, f2);
        assert!(f1.to_string_lossy().contains(&format!(".copy-{}-", std::process::id())));
    }

    #[test]
    fn save_image_atomic_retries_temp_collisions_and_never_overwrites_existing_dest() {
        let dir = unique_temp_dir("atomic-retry");
        let existing_dest = dir.join("existing.png");
        fs::write(&existing_dest, b"ORIGINAL_BYTES_KEEP_ME").unwrap();

        // Pre-create the next several temp file names to force AlreadyExists retries.
        let next_seq = IMG_TMP_SEQ.load(Ordering::Relaxed);
        let mut blockers = Vec::new();
        for offset in 0..4u64 {
            let blocker = dir.join(format!(
                ".nautix-img.{}.{}.tmp",
                std::process::id(),
                next_seq.wrapping_add(offset)
            ));
            fs::write(&blocker, b"blocker").unwrap();
            blockers.push(blocker);
        }

        let img = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([10, 20, 30, 255]),
        ));
        let saved = save_image_atomic(&dir, OsStr::new("existing"), "png", &img, ImageFormat::Png)
            .expect("save_image_atomic must retry past temp-file collisions");

        assert_ne!(saved, existing_dest, "must never overwrite existing destination");
        assert_eq!(
            fs::read(&existing_dest).unwrap(),
            b"ORIGINAL_BYTES_KEEP_ME",
            "existing destination contents must remain intact"
        );
        let decoded = image::open(&saved).expect("saved image must be valid PNG");
        assert_eq!((decoded.width(), decoded.height()), (8, 8));

        let _ = fs::remove_dir_all(&dir);
    }
}
