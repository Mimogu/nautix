use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PREVIEW_DIM: u32 = 1024;
const MAX_DIR_PREVIEW_COUNT: usize = 10_000;

pub struct PreviewRequest {
    pub generation: u64,
    pub path: PathBuf,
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
    Image { width: u32, height: u32, rgba: Vec<u8> },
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
                    let data = load_preview(&latest.path);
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

    pub fn request(&self, generation: u64, path: PathBuf) {
        let _ = self.tx.send(PreviewRequest { generation, path });
    }

    pub fn poll(&self) -> Option<PreviewResponse> {
        let mut latest = None;
        while let Ok(res) = self.rx.try_recv() {
            latest = Some(res);
        }
        latest
    }
}

fn load_preview(path: &Path) -> PreviewData {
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

    load_text_preview(path, meta.len())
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
    }
}

fn load_text_preview(path: &Path, file_len: u64) -> PreviewData {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) => return PreviewData::Error(format!("Cannot open file: {e}")),
    };

    let mut buf = Vec::with_capacity((file_len as usize).min(MAX_TEXT_BYTES));
    let mut handle = file.by_ref().take((MAX_TEXT_BYTES + 1) as u64);
    if let Err(e) = handle.read_to_end(&mut buf) {
        return PreviewData::Error(format!("Read error: {e}"));
    }

    let truncated = buf.len() > MAX_TEXT_BYTES;
    if truncated {
        buf.truncate(MAX_TEXT_BYTES);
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
}
