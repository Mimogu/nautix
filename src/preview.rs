use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const MAX_TEXT_BYTES: usize = 64 * 1024;
const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PREVIEW_DIM: u32 = 1024;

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
                item_count: iter.count(),
            },
            Err(e) => PreviewData::Error(format!("Cannot read directory: {e}")),
        };
    }

    if is_image_extension(path) {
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

fn decode_image_preview(path: &Path) -> PreviewData {
    let img = match image::open(path) {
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
