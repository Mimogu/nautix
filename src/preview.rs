use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

#[cfg(test)]
const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PREVIEW_DIM: u32 = 1024;
const MAX_DIR_PREVIEW_COUNT: usize = 10_000;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoMeta {
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub fps: Option<f32>,
}

pub fn format_duration(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

/// Probes video/media metadata (duration, resolution, codecs, fps) via `ffprobe`.
pub fn probe_video_meta(path: &Path) -> Option<VideoMeta> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration:stream=codec_type,codec_name,width,height,r_frame_rate",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut meta = VideoMeta::default();
    let mut cur_stream_type = String::new();
    let mut cur_codec = Option::<String>::None;
    let mut cur_w = Option::<u32>::None;
    let mut cur_h = Option::<u32>::None;
    let mut cur_fps = Option::<f32>::None;

    let flush_stream = |stype: &str,
                        codec: &mut Option<String>,
                        w: &mut Option<u32>,
                        h: &mut Option<u32>,
                        fps: &mut Option<f32>,
                        meta: &mut VideoMeta| {
        if stype == "video" && meta.video_codec.is_none() {
            meta.video_codec = codec.take();
            meta.width = w.take();
            meta.height = h.take();
            meta.fps = fps.take();
        } else if stype == "audio" && meta.audio_codec.is_none() {
            meta.audio_codec = codec.take();
        }
        *codec = None;
        *w = None;
        *h = None;
        *fps = None;
    };

    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let v = v.trim();
        match k.trim() {
            "codec_name" => {
                // `codec_name` starts a new stream block in ffprobe default output
                if !cur_stream_type.is_empty() {
                    flush_stream(
                        &cur_stream_type,
                        &mut cur_codec,
                        &mut cur_w,
                        &mut cur_h,
                        &mut cur_fps,
                        &mut meta,
                    );
                    cur_stream_type.clear();
                }
                if !v.is_empty() && v != "N/A" {
                    cur_codec = Some(v.to_owned());
                }
            }
            "codec_type" => {
                cur_stream_type = v.to_owned();
            }
            "width" => {
                if let Ok(n) = v.parse::<u32>()
                    && n > 0
                {
                    cur_w = Some(n);
                }
            }
            "height" => {
                if let Ok(n) = v.parse::<u32>()
                    && n > 0
                {
                    cur_h = Some(n);
                }
            }
            "r_frame_rate" => {
                if let Some((num, den)) = v.split_once('/')
                    && let (Ok(n), Ok(d)) = (num.parse::<f32>(), den.parse::<f32>())
                    && d > 0.0
                    && n > 0.0
                {
                    let rate = n / d;
                    if rate <= 240.0 {
                        cur_fps = Some(rate);
                    }
                }
            }
            "duration" => {
                if !cur_stream_type.is_empty() {
                    flush_stream(
                        &cur_stream_type,
                        &mut cur_codec,
                        &mut cur_w,
                        &mut cur_h,
                        &mut cur_fps,
                        &mut meta,
                    );
                    cur_stream_type.clear();
                }
                if let Ok(d) = v.parse::<f64>()
                    && d.is_finite()
                    && d >= 0.0
                {
                    meta.duration_secs = Some(d);
                }
            }
            _ => {}
        }
    }
    if !cur_stream_type.is_empty() {
        flush_stream(
            &cur_stream_type,
            &mut cur_codec,
            &mut cur_w,
            &mut cur_h,
            &mut cur_fps,
            &mut meta,
        );
    }

    if meta.duration_secs.is_none() && meta.video_codec.is_none() && meta.width.is_none() {
        None
    } else {
        Some(meta)
    }
}

pub struct PreviewRequest {
    pub generation: u64,
    pub path: PathBuf,
    pub max_text_bytes: usize,
}

pub struct PreviewResponse {
    pub generation: u64,
    pub path: PathBuf,
    pub data: PreviewData,
}

pub enum PreviewData {
    Empty,
    Loading,
    Directory { item_count: usize },
    Text { content: String, truncated: bool },
    Image {
        width: u32,
        height: u32,
        rgba: Vec<u8>,
        video_meta: Option<VideoMeta>,
    },
    Binary { reason: String },
    Error(String),
}

pub struct PreviewWorker {
    tx: Sender<PreviewRequest>,
    rx: Receiver<PreviewResponse>,
}

impl PreviewWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<PreviewRequest>();
        let (res_tx, res_rx) = mpsc::channel::<PreviewResponse>();

        thread::Builder::new()
            .name("rust-fm-preview".to_owned())
            .spawn(move || {
                while let Ok(mut latest) = req_rx.recv() {
                    // Discard stale queued requests so rapid arrow-key navigation stays instant.
                    while let Ok(newer) = req_rx.try_recv() {
                        latest = newer;
                    }
                    let data = load_preview_with_limit(&latest.path, latest.max_text_bytes);
                    let _ = res_tx.send(PreviewResponse {
                        generation: latest.generation,
                        path: latest.path,
                        data,
                    });
                    repaint_ctx.request_repaint();
                }
            })
            .expect("failed to spawn preview worker thread");

        Self {
            tx: req_tx,
            rx: res_rx,
        }
    }

    #[cfg(test)]
    pub fn request(&self, generation: u64, path: PathBuf) {
        self.request_with_limit(generation, path, MAX_TEXT_BYTES);
    }

    pub fn request_with_limit(&self, generation: u64, path: PathBuf, max_text_bytes: usize) {
        let _ = self.tx.send(PreviewRequest {
            generation,
            path,
            max_text_bytes: max_text_bytes.clamp(8 * 1024, 1024 * 1024),
        });
    }

    pub fn poll(&self) -> Option<PreviewResponse> {
        let mut latest = None;
        while let Ok(res) = self.rx.try_recv() {
            latest = Some(res);
        }
        latest
    }
}

#[cfg(test)]
fn load_preview(path: &Path) -> PreviewData {
    load_preview_with_limit(path, MAX_TEXT_BYTES)
}

fn load_preview_with_limit(path: &Path, max_text_bytes: usize) -> PreviewData {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return PreviewData::Error(format!("Cannot inspect file: {e}")),
    };

    if meta.is_dir() {
        return match fs::read_dir(path) {
            Ok(iter) => PreviewData::Directory {
                item_count: iter.take(MAX_DIR_PREVIEW_COUNT).count(),
            },
            Err(e) => PreviewData::Error(format!("Cannot read directory: {e}")),
        };
    }

    if !meta.is_file() {
        return PreviewData::Binary {
            reason: "Special file (no preview).".to_owned(),
        };
    }

    if is_image_extension(path) || has_image_magic(path) {
        if meta.len() > MAX_IMAGE_FILE_BYTES {
            return PreviewData::Binary {
                reason: "Image is larger than 25 MiB preview limit.".to_owned(),
            };
        }
        return decode_image_preview(path);
    }

    if crate::thumbs::is_thumbnailable_video(path) {
        let video_meta = probe_video_meta(path);
        if let Some(rgba) = crate::thumbs::extract_video_frame(path, 512) {
            let (width, height) = rgba.dimensions();
            return PreviewData::Image {
                width,
                height,
                rgba: rgba.into_raw(),
                video_meta,
            };
        }
        return PreviewData::Binary {
            reason: "Video file (could not extract preview frame).".to_owned(),
        };
    }

    if crate::thumbs::is_thumbnailable_pdf(path) {
        if let Some(rgba) = crate::thumbs::extract_pdf_page(path, 640) {
            let (width, height) = rgba.dimensions();
            return PreviewData::Image {
                width,
                height,
                rgba: rgba.into_raw(),
                video_meta: None,
            };
        }
        return PreviewData::Binary {
            reason: "PDF document (could not render preview).".to_owned(),
        };
    }

    if crate::thumbs::is_thumbnailable_svg(path) {
        if let Some(rgba) = crate::thumbs::extract_svg_image(path, 640) {
            let (width, height) = rgba.dimensions();
            return PreviewData::Image {
                width,
                height,
                rgba: rgba.into_raw(),
                video_meta: None,
            };
        }
        return load_text_preview(path, meta.len(), max_text_bytes);
    }

    load_text_preview(path, meta.len(), max_text_bytes)
}

fn is_image_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
    )
}

fn has_image_magic(path: &Path) -> bool {
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let mut header = [0u8; 16];
    let mut filled = 0;
    while filled < header.len() {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        }
    }
    is_image_magic(&header[..filled])
}

fn is_image_magic(bytes: &[u8]) -> bool {
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return true;
    }
    // JPEG: FF D8 FF
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    // GIF: GIF87a or GIF89a
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return true;
    }
    // WebP: RIFF....WEBP
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return true;
    }
    // BMP: "BM" header with zeroed reserved fields (bytes 6..10) to avoid matching plain text
    if bytes.len() >= 14 && &bytes[0..2] == b"BM" && bytes[6..10] == [0, 0, 0, 0] {
        return true;
    }
    false
}

fn decode_image_preview(path: &Path) -> PreviewData {
    let reader = match image::ImageReader::open(path) {
        Ok(r) => r,
        Err(e) => return PreviewData::Error(format!("Cannot open image: {e}")),
    };
    let reader = match reader.with_guessed_format() {
        Ok(r) => r,
        Err(e) => return PreviewData::Error(format!("Cannot detect image format: {e}")),
    };
    let img = match reader.decode() {
        Ok(i) => i,
        Err(e) => return PreviewData::Error(format!("Image decode failed: {e}")),
    };

    let resized = if img.width() > MAX_PREVIEW_DIM || img.height() > MAX_PREVIEW_DIM {
        img.thumbnail(MAX_PREVIEW_DIM, MAX_PREVIEW_DIM)
    } else {
        img
    };

    let rgba = resized.to_rgba8();
    let (width, height) = rgba.dimensions();
    PreviewData::Image {
        width,
        height,
        rgba: rgba.into_raw(),
        video_meta: None,
    }
}

fn load_text_preview(path: &Path, file_len: u64, max_text_bytes: usize) -> PreviewData {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return PreviewData::Error(format!("Cannot open file: {e}")),
    };

    let mut buf = Vec::with_capacity((file_len as usize).min(max_text_bytes));
    let mut handle = file.by_ref().take((max_text_bytes + 1) as u64);
    if let Err(e) = handle.read_to_end(&mut buf) {
        return PreviewData::Error(format!("Read error: {e}"));
    }

    let truncated = buf.len() > max_text_bytes;
    if truncated {
        buf.truncate(max_text_bytes);
    }

    // Heuristic: NUL byte indicates binary content.
    if buf.iter().take(4096).any(|&b| b == 0) {
        return PreviewData::Binary {
            reason: "Binary file (no text preview).".to_owned(),
        };
    }

    let content = String::from_utf8_lossy(&buf).into_owned();
    PreviewData::Text { content, truncated }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = PathBuf::from("/var/tmp/pip-scratch/opencode")
                .join(format!("rust-fm-preview-test-{label}-{nanos}-{seq}"));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn text_preview_loads_and_truncates_large_files() {
        let tmp = TempDir::new("text");
        let small = tmp.path().join("hello.txt");
        fs::write(&small, "hello rust-fm\nsecond line").unwrap();

        match load_preview(&small) {
            PreviewData::Text { content, truncated } => {
                assert_eq!(content, "hello rust-fm\nsecond line");
                assert!(!truncated);
            }
            _ => panic!("expected text preview for small file"),
        }

        let large = tmp.path().join("large.log");
        fs::write(&large, "a".repeat(MAX_TEXT_BYTES + 128)).unwrap();
        match load_preview(&large) {
            PreviewData::Text { content, truncated } => {
                assert_eq!(content.len(), MAX_TEXT_BYTES);
                assert!(truncated);
            }
            _ => panic!("expected truncated text preview for large file"),
        }
    }

    #[test]
    fn binary_nul_byte_detection() {
        let tmp = TempDir::new("binary");
        let bin = tmp.path().join("data.bin");
        fs::write(&bin, b"ELF\x00\x01\x02\x03binary payload").unwrap();

        match load_preview(&bin) {
            PreviewData::Binary { reason } => {
                assert!(reason.contains("Binary"));
            }
            _ => panic!("expected binary preview for NUL-containing file"),
        }
    }

    #[test]
    fn directory_preview_caps_entry_count() {
        let tmp = TempDir::new("dircap");
        let total = MAX_DIR_PREVIEW_COUNT + 25;
        for i in 0..total {
            File::create(tmp.path().join(format!("f{i}"))).unwrap();
        }

        match load_preview(tmp.path()) {
            PreviewData::Directory { item_count } => {
                assert_eq!(item_count, MAX_DIR_PREVIEW_COUNT);
            }
            _ => panic!("expected directory preview"),
        }
    }

    #[test]
    fn extensionless_png_detected_by_magic_bytes() {
        let tmp = TempDir::new("magic-png");
        let png_path = tmp.path().join("extensionless_image");
        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([10, 20, 30, 255]));
        img.save_with_format(&png_path, image::ImageFormat::Png)
            .unwrap();

        match load_preview(&png_path) {
            PreviewData::Image {
                width,
                height,
                rgba,
                ..
            } => {
                assert_eq!(width, 4);
                assert_eq!(height, 3);
                assert_eq!(rgba.len(), (width * height * 4) as usize);
            }
            _ => panic!("expected image preview for extensionless PNG"),
        }
    }

    #[test]
    fn magic_byte_sniffer_recognizes_supported_image_headers() {
        assert!(is_image_magic(b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR"));
        assert!(is_image_magic(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]));
        assert!(is_image_magic(b"GIF87a\x01\x00\x01\x00"));
        assert!(is_image_magic(b"GIF89a\x01\x00\x01\x00"));
        assert!(is_image_magic(b"RIFF\x24\x00\x00\x00WEBPVP8 "));
        assert!(is_image_magic(
            b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00\x28\x00"
        ));
        assert!(!is_image_magic(b"BM plain text file starting with BM"));
        assert!(!is_image_magic(b"hello world"));
        assert!(!is_image_magic(b""));
    }

    #[test]
    fn video_preview_extracts_large_frame_and_corrupt_video_falls_back() {
        let tmp = TempDir::new("video-preview");
        let vid = tmp.path().join("demo_clip.mp4");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1.5:size=640x360:rate=15",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&vid)
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "ffmpeg must generate demo_clip.mp4");

        match load_preview(&vid) {
            PreviewData::Image {
                width,
                height,
                rgba,
                video_meta,
            } => {
                assert!(width > 128 && width <= 512, "width={width}");
                assert!(height > 0 && height <= 512, "height={height}");
                assert_eq!(rgba.len(), (width * height * 4) as usize);
                let vm = video_meta.expect("ffprobe should return video metadata");
                assert_eq!(vm.width, Some(640));
                assert_eq!(vm.height, Some(360));
                assert!(vm.duration_secs.is_some_and(|d| d > 0.5));
                assert!(vm.video_codec.as_deref() == Some("h264"));
            }
            other => panic!("expected video Image preview, got {:?}", std::mem::discriminant(&other)),
        }

        assert_eq!(format_duration(65.0), "01:05");
        assert_eq!(format_duration(3661.0), "1:01:01");

        // SVG raster preview via rsvg-convert
        let svg = tmp.path().join("icon.svg");
        fs::write(
            &svg,
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><circle cx="32" cy="32" r="28" fill="#4f9eff"/></svg>"##,
        )
        .unwrap();
        match load_preview(&svg) {
            PreviewData::Image { width, height, rgba, .. } => {
                assert!(width > 0 && height > 0);
                assert_eq!(rgba.len(), (width * height * 4) as usize);
            }
            other => panic!("expected SVG Image preview, got {:?}", std::mem::discriminant(&other)),
        }

        let corrupt = tmp.path().join("corrupt.mp4");
        fs::write(&corrupt, b"corrupted video bytes").unwrap();
        match load_preview(&corrupt) {
            PreviewData::Binary { reason } => {
                assert!(reason.contains("Video"));
            }
            other => panic!("expected Binary fallback for corrupt video, got {:?}", std::mem::discriminant(&other)),
        }
    }

    #[test]
    fn massive_preview_worker_rapid_navigation_stress() {
        let tmp = TempDir::new("rapid-nav");
        let mut files = Vec::new();
        for i in 0..40 {
            let p = tmp.path().join(format!("doc_{i:02}.txt"));
            fs::write(&p, format!("Line 1 of document {i}\nContent payload.")).unwrap();
            files.push(p);
        }

        let worker = PreviewWorker::spawn(egui::Context::default());
        for generation in 1..=100u64 {
            let target = &files[(generation as usize) % files.len()];
            worker.request(generation, target.clone());
        }

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut got_latest = false;
        while std::time::Instant::now() < deadline {
            if let Some(resp) = worker.poll()
                && resp.generation == 100
            {
                assert!(matches!(resp.data, PreviewData::Text { .. }));
                got_latest = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(got_latest, "preview worker did not deliver latest generation 100");
    }
}
