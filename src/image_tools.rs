use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use image::ImageFormat;
use image::imageops::FilterType;

use crate::fs_ops;

const MAX_IMAGE_DIM: u32 = 16_384;
const MAX_IMAGE_ALLOC_BYTES: u64 = 128 * 1024 * 1024;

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
    paths: Vec<PathBuf>,
    cfg: BatchImageConfig,
    cancel: Arc<AtomicBool>,
}

pub struct ImageToolsWorker {
    req_tx: Option<Sender<ImageJob>>,
    res_rx: Receiver<BatchImageReport>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for ImageToolsWorker {
    fn drop(&mut self) {
        self.cancel();
        self.req_tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl ImageToolsWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<ImageJob>();
        let (res_tx, res_rx) = mpsc::channel::<BatchImageReport>();
        let active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));

        let handle = thread::Builder::new()
            .name("rust-fm-image-tools".to_owned())
            .spawn(move || {
                while let Ok(job) = req_rx.recv() {
                    let report =
                        process_images_with_cancel(&job.paths, &job.cfg, &job.cancel);
                    if res_tx.send(report).is_err() {
                        break;
                    }
                    repaint_ctx.request_repaint();
                }
            })
            .expect("failed to spawn image tools worker");

        Self {
            req_tx: Some(req_tx),
            res_rx,
            active_cancel,
            handle: Some(handle),
        }
    }

    pub fn run(&self, paths: Vec<PathBuf>, cfg: BatchImageConfig) {
        self.cancel();
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(Arc::clone(&cancel));
        }
        if let Some(tx) = &self.req_tx {
            let _ = tx.send(ImageJob { paths, cfg, cancel });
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
        let mut latest = None;
        while let Ok(r) = self.res_rx.try_recv() {
            latest = Some(r);
        }
        latest
    }
}

/// Processes a batch of images synchronously (format conversion, aspect-preserving downscale,
/// and 90°/180°/270° rotation). Never overwrites existing files.
#[cfg(test)]
pub fn process_images_sync(paths: &[PathBuf], cfg: &BatchImageConfig) -> BatchImageReport {
    process_images_with_cancel(paths, cfg, &AtomicBool::new(false))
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
        match process_single_image(src, cfg) {
            Ok(dest) => {
                succeeded += 1;
                outputs.push(dest);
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

fn process_single_image(src: &Path, cfg: &BatchImageConfig) -> Result<PathBuf, String> {
    let meta = std::fs::metadata(src).map_err(|e| format!("Cannot inspect image: {e}"))?;
    if !meta.is_file() {
        return Err("Cannot process non-regular file".to_owned());
    }

    let parent_dir = src
        .parent()
        .ok_or_else(|| "Image has no parent directory".to_owned())?;
    let stem = src
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("image");

    let mut reader = image::ImageReader::open(src)
        .map_err(|e| format!("Cannot open image: {e}"))?
        .with_guessed_format()
        .map_err(|e| format!("Cannot detect image format: {e}"))?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_DIM);
    limits.max_image_height = Some(MAX_IMAGE_DIM);
    limits.max_alloc = Some(MAX_IMAGE_ALLOC_BYTES);
    reader.limits(limits);

    let mut img = reader
        .decode()
        .map_err(|e| format!("Cannot decode image: {e}"))?;

    img = match cfg.rotate {
        RotateOp::None => img,
        RotateOp::R90 => img.rotate90(),
        RotateOp::R180 => img.rotate180(),
        RotateOp::R270 => img.rotate270(),
    };

    let max_w = cfg.max_width.filter(|&w| w > 0);
    let max_h = cfg.max_height.filter(|&h| h > 0);
    if max_w.is_some() || max_h.is_some() {
        let limit_w = max_w.unwrap_or(u32::MAX);
        let limit_h = max_h.unwrap_or(u32::MAX);
        if img.width() > limit_w || img.height() > limit_h {
            img = img.resize(limit_w, limit_h, FilterType::Lanczos3);
        }
    }

    let (target_fmt, ext) = resolve_output_format(src, cfg.format);
    let clean_suffix: String = cfg
        .suffix
        .trim()
        .chars()
        .filter(|c| !matches!(c, '/' | '\\' | '\0'))
        .collect();
    let file_name = format!("{stem}{clean_suffix}.{ext}");
    let dest = fs_ops::unique_destination(parent_dir, &file_name);

    if target_fmt == ImageFormat::Jpeg {
        let rgb = image::DynamicImage::ImageRgb8(img.to_rgb8());
        rgb.save_with_format(&dest, ImageFormat::Jpeg)
            .map_err(|e| format!("Failed to save JPEG: {e}"))?;
    } else {
        img.save_with_format(&dest, target_fmt)
            .map_err(|e| format!("Failed to save image: {e}"))?;
    }

    Ok(dest)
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
                _ => (ImageFormat::Png, "png"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-imgtools-test-{tag}-{}-{nanos}",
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
}
