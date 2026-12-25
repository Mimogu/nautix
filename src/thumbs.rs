use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_THUMB_FILE_BYTES: u64 = 25 * 1024 * 1024;
const THUMB_DIM: u32 = 128;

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
    },
    Failed {
        path: PathBuf,
    },
}

pub struct ThumbnailWorker {
    tx: Sender<ThumbRequest>,
    rx: Receiver<ThumbResult>,
}

impl ThumbnailWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<ThumbRequest>();
        let (res_tx, res_rx) = mpsc::channel::<ThumbResult>();

        thread::Builder::new()
            .name("rust-fm-thumbs".to_owned())
            .spawn(move || {
                let cache_dir = freedesktop_normal_cache_dir();
                if let Some(dir) = &cache_dir {
                    let _ = fs::create_dir_all(dir);
                }

                while let Ok(req) = req_rx.recv() {
                    let result = generate_or_load_thumb(&req.path, req.modified, cache_dir.as_deref());
                    if res_tx.send(result).is_err() {
                        break;
                    }
                    repaint_ctx.request_repaint();
                }
            })
            .expect("failed to spawn thumbnail worker thread");

        Self {
            tx: req_tx,
            rx: res_rx,
        }
    }

    pub fn request(&self, path: PathBuf, modified: Option<SystemTime>) {
        let _ = self.tx.send(ThumbRequest { path, modified });
    }

    pub fn drain(&self) -> Vec<ThumbResult> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

pub fn is_thumbnailable_image(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
    )
}

/// Returns `$XDG_CACHE_HOME/thumbnails/normal` per the Freedesktop Thumbnail Managing Standard.
pub fn freedesktop_normal_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|d| d.join("thumbnails").join("normal"))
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

/// Computes the `<md5>.png` cache filename for a file path per Freedesktop Thumbnail Managing Standard.
pub fn thumbnail_cache_filename(path: &Path) -> String {
    let canon = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let uri = canonical_file_uri(&canon);
    let digest = md5::compute(uri.as_bytes());
    format!("{digest:x}.png")
}

fn generate_or_load_thumb(
    path: &Path,
    src_modified: Option<SystemTime>,
    cache_dir: Option<&Path>,
) -> ThumbResult {
    let Ok(meta) = fs::metadata(path) else {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    };
    if meta.len() > MAX_THUMB_FILE_BYTES {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    }

    let cache_path = cache_dir.map(|dir| dir.join(thumbnail_cache_filename(path)));

    // Try Freedesktop thumbnail cache hit first if it is at least as fresh as the source file.
    if let Some(cp) = &cache_path
        && is_cache_fresh(cp, src_modified.or_else(|| meta.modified().ok()))
        && let Ok(img) = image::open(cp)
    {
        let rgba = img.to_rgba8();
        let (width, height) = rgba.dimensions();
        return ThumbResult::Ready {
            path: path.to_path_buf(),
            width,
            height,
            rgba: rgba.into_raw(),
        };
    }

    // Cache miss: decode source image, scale to 128x128 max, and save atomically to cache.
    let Ok(img) = image::open(path) else {
        return ThumbResult::Failed {
            path: path.to_path_buf(),
        };
    };
    let thumb = img.thumbnail(THUMB_DIM, THUMB_DIM);

    if let Some(cp) = &cache_path
        && let Some(parent) = cp.parent()
    {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = parent.join(format!(".rust-fm-{}-{nanos}.png", std::process::id()));
        if thumb.save(&tmp).is_ok() {
            let _ = fs::rename(&tmp, cp);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }

    let rgba = thumb.to_rgba8();
    let (width, height) = rgba.dimensions();
    ThumbResult::Ready {
        path: path.to_path_buf(),
        width,
        height,
        rgba: rgba.into_raw(),
    }
}

fn is_cache_fresh(cache_path: &Path, src_modified: Option<SystemTime>) -> bool {
    let Ok(cache_meta) = fs::metadata(cache_path) else {
        return false;
    };
    let Ok(cache_mtime) = cache_meta.modified() else {
        return false;
    };
    match src_modified {
        Some(src_m) => cache_mtime >= src_m,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_freedesktop_file_uri_and_md5() {
        let uri = canonical_file_uri(Path::new("/home/user/my photo #1.png"));
        assert_eq!(uri, "file:///home/user/my%20photo%20%231.png");

        let name = thumbnail_cache_filename(Path::new("/nonexistent/test.png"));
        assert!(name.ends_with(".png"));
        assert_eq!(name.len(), 36); // 32 hex chars + ".png"
    }
}
