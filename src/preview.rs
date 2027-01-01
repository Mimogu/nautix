use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const MAX_IMAGE_FILE_BYTES: u64 = 25 * 1024 * 1024;
const MAX_PREVIEW_DIM: u32 = 1024;
const MAX_DIR_PREVIEW_COUNT: usize = 10_000;
const PDF_PREVIEW_DPI: u32 = 140;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoMeta {
    pub duration_secs: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub fps: Option<f32>,
    pub bitrate: Option<u64>,
}

impl VideoMeta {
    pub fn formatted_resolution(&self) -> Option<String> {
        Some(format!("{}x{}", self.width?, self.height?))
    }

    pub fn formatted_bitrate(&self) -> Option<String> {
        format_bitrate_bps(self.bitrate?)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageMeta {
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub color_type: String,
}

fn friendly_image_format(fmt: Option<image::ImageFormat>) -> String {
    match fmt {
        Some(image::ImageFormat::Png) => "PNG".to_owned(),
        Some(image::ImageFormat::Jpeg) => "JPEG".to_owned(),
        Some(image::ImageFormat::Gif) => "GIF".to_owned(),
        Some(image::ImageFormat::WebP) => "WebP".to_owned(),
        Some(image::ImageFormat::Bmp) => "BMP".to_owned(),
        Some(image::ImageFormat::Ico) => "ICO".to_owned(),
        Some(other) => format!("{other:?}"),
        None => "Unknown".to_owned(),
    }
}

fn friendly_color_type(ct: image::ColorType) -> String {
    match ct {
        image::ColorType::L8 => "Grayscale 8-bit".to_owned(),
        image::ColorType::La8 => "Grayscale+Alpha 8-bit".to_owned(),
        image::ColorType::Rgb8 => "RGB 8-bit".to_owned(),
        image::ColorType::Rgba8 => "RGBA 8-bit".to_owned(),
        image::ColorType::L16 => "Grayscale 16-bit".to_owned(),
        image::ColorType::La16 => "Grayscale+Alpha 16-bit".to_owned(),
        image::ColorType::Rgb16 => "RGB 16-bit".to_owned(),
        image::ColorType::Rgba16 => "RGBA 16-bit".to_owned(),
        image::ColorType::Rgb32F => "RGB 32-bit Float".to_owned(),
        image::ColorType::Rgba32F => "RGBA 32-bit Float".to_owned(),
        other => format!("{other:?}"),
    }
}

fn is_local_regular_file(path: &Path) -> bool {
    !crate::fs_ops::is_gvfs_path(path)
        && fs::metadata(path).ok().is_some_and(|m| m.is_file())
}

/// Instant header-only image metadata probe (dimensions, format, color type) with zero pixel decode.
pub fn probe_image_meta(path: &Path) -> Option<ImageMeta> {
    use image::ImageDecoder;

    if !is_local_regular_file(path) {
        return None;
    }

    let mut reader = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let fmt = reader.format();
    let format = friendly_image_format(fmt);
    reader.limits(crate::thumbs::image_decode_limits());

    if let Ok(decoder) = reader.into_decoder() {
        let (width, height) = decoder.dimensions();
        if width == 0 || height == 0 {
            return None;
        }
        let color_type = friendly_color_type(decoder.color_type());
        return Some(ImageMeta {
            width,
            height,
            format,
            color_type,
        });
    }

    // Fallback to header-only `into_dimensions()` if decoder construction failed.
    let mut fallback = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    fallback.limits(crate::thumbs::image_decode_limits());
    let (width, height) = fallback.into_dimensions().ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    Some(ImageMeta {
        width,
        height,
        format,
        color_type: "Unknown".to_owned(),
    })
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioMeta {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub year: Option<String>,
    pub genre: Option<String>,
    pub track: Option<String>,
    pub duration_secs: Option<f64>,
    pub bitrate: Option<u64>,
    pub codec: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u32>,
}

impl AudioMeta {
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.artist.is_none()
            && self.album.is_none()
            && self.year.is_none()
            && self.genre.is_none()
            && self.track.is_none()
            && self.duration_secs.is_none()
            && self.bitrate.is_none()
            && self.codec.is_none()
            && self.sample_rate.is_none()
            && self.channels.is_none()
    }

    pub fn formatted_bitrate(&self) -> Option<String> {
        format_bitrate_bps(self.bitrate?)
    }

    pub fn formatted_sample_rate(&self) -> Option<String> {
        let hz = self.sample_rate?;
        if hz >= 1_000 {
            if hz.is_multiple_of(1_000) {
                Some(format!("{} kHz", hz / 1_000))
            } else {
                Some(format!("{:.1} kHz", hz as f64 / 1_000.0))
            }
        } else {
            Some(format!("{hz} Hz"))
        }
    }

    /// Formats concise technical metadata chips (`duration`, `codec`, `bitrate`, `sample_rate`, `channels`).
    pub fn summary_chips(&self) -> Vec<String> {
        let mut chips = Vec::new();
        if let Some(dur) = self.duration_secs {
            chips.push(format_duration(dur));
        }
        if let Some(codec) = &self.codec {
            chips.push(codec.to_uppercase());
        }
        if let Some(br) = self.formatted_bitrate() {
            chips.push(br);
        }
        if let Some(sr) = self.formatted_sample_rate() {
            chips.push(sr);
        }
        if let Some(ch) = self.channels {
            let label = match ch {
                1 => "Mono".to_owned(),
                2 => "Stereo".to_owned(),
                6 => "5.1".to_owned(),
                8 => "7.1".to_owned(),
                n => format!("{n} ch"),
            };
            chips.push(label);
        }
        chips
    }
}

fn format_bitrate_bps(bps: u64) -> Option<String> {
    if bps == 0 {
        return None;
    }
    if bps >= 1_000_000 {
        Some(format!("{:.1} Mbps", bps as f64 / 1_000_000.0))
    } else if bps >= 1_000 {
        Some(format!("{} kbps", bps / 1_000))
    } else {
        Some(format!("{bps} bps"))
    }
}

pub(crate) fn format_duration_hms(secs: f64, pad_minutes: bool) -> String {
    let total = secs.max(0.0).round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else if pad_minutes {
        format!("{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn format_duration(secs: f64) -> String {
    format_duration_hms(secs, true)
}

/// Probes video/media metadata (duration, resolution, codecs, fps) via `ffprobe`
/// using explicit `[STREAM]`/`[FORMAT]` wrappers, `file:` input safety, and hard timeout.
pub fn probe_video_meta(path: &Path) -> Option<VideoMeta> {
    if !is_local_regular_file(path) {
        return None;
    }
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-show_entries",
        "format=duration,bit_rate:stream=codec_type,codec_name,width,height,r_frame_rate:stream_disposition=attached_pic",
        "-of",
        "default=noprint_wrappers=0",
    ])
    .arg(crate::thumbs::ffmpeg_file_input(path));

    let bytes = crate::thumbs::run_output_with_timeout(
        &mut cmd,
        crate::thumbs::SUBPROCESS_TIMEOUT,
        crate::thumbs::MAX_SUBPROCESS_TEXT_BYTES,
    )?;
    let text = String::from_utf8_lossy(&bytes);
    parse_video_meta_ffprobe(&text)
}

fn parse_video_meta_ffprobe(text: &str) -> Option<VideoMeta> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Stream,
        Format,
    }

    let mut meta = VideoMeta::default();
    let mut section = Section::None;
    let mut cur_type = String::new();
    let mut cur_codec = Option::<String>::None;
    let mut cur_w = Option::<u32>::None;
    let mut cur_h = Option::<u32>::None;
    let mut cur_fps = Option::<f32>::None;
    let mut cur_attached_pic = false;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        match line {
            "[STREAM]" => {
                section = Section::Stream;
                cur_type.clear();
                cur_codec = None;
                cur_w = None;
                cur_h = None;
                cur_fps = None;
                cur_attached_pic = false;
                continue;
            }
            "[/STREAM]" => {
                if section == Section::Stream {
                    if cur_type == "video" && !cur_attached_pic && meta.video_codec.is_none() {
                        meta.video_codec = cur_codec.take();
                        meta.width = cur_w.take();
                        meta.height = cur_h.take();
                        meta.fps = cur_fps.take();
                    } else if cur_type == "audio" && meta.audio_codec.is_none() {
                        meta.audio_codec = cur_codec.take();
                    }
                }
                section = Section::None;
                continue;
            }
            "[FORMAT]" => {
                section = Section::Format;
                continue;
            }
            "[/FORMAT]" => {
                section = Section::None;
                continue;
            }
            _ => {}
        }

        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() || val == "N/A" {
            continue;
        }

        match section {
            Section::Stream => match key {
                "codec_type" => cur_type = val.to_owned(),
                "codec_name" => cur_codec = Some(val.to_owned()),
                "width" => {
                    if let Ok(n) = val.parse::<u32>()
                        && n > 0
                    {
                        cur_w = Some(n);
                    }
                }
                "height" => {
                    if let Ok(n) = val.parse::<u32>()
                        && n > 0
                    {
                        cur_h = Some(n);
                    }
                }
                "r_frame_rate" => {
                    if let Some((num, den)) = val.split_once('/')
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
                "DISPOSITION:attached_pic" => {
                    cur_attached_pic = val == "1";
                }
                _ => {}
            },
            Section::Format => match key {
                "duration" => {
                    if let Ok(d) = val.parse::<f64>()
                        && d.is_finite()
                        && d >= 0.0
                    {
                        meta.duration_secs = Some(d);
                    }
                }
                "bit_rate" => {
                    if let Ok(b) = val.parse::<u64>()
                        && b > 0
                    {
                        meta.bitrate = Some(b);
                    }
                }
                _ => {}
            },
            Section::None => {}
        }
    }

    if meta.duration_secs.is_none() && meta.video_codec.is_none() && meta.width.is_none() {
        None
    } else {
        Some(meta)
    }
}

/// Probes audio metadata (title, artist, album, year, genre, track, duration, bitrate, codec,
/// sample rate, channels) via `ffprobe` with explicit `[STREAM]`/`[FORMAT]` wrappers, `file:`
/// input safety, and timeout.
pub fn probe_audio_meta(path: &Path) -> Option<AudioMeta> {
    if !is_local_regular_file(path) {
        return None;
    }
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-show_entries",
        "format=duration,bit_rate:format_tags=title,artist,album,date,year,genre,track:stream=codec_type,codec_name,sample_rate,channels:stream_tags=title,artist,album,date,year,genre,track",
        "-of",
        "default=noprint_wrappers=0",
    ])
    .arg(crate::thumbs::ffmpeg_file_input(path));

    let bytes = crate::thumbs::run_output_with_timeout(
        &mut cmd,
        crate::thumbs::SUBPROCESS_TIMEOUT,
        crate::thumbs::MAX_SUBPROCESS_TEXT_BYTES,
    )?;
    let text = String::from_utf8_lossy(&bytes);
    parse_audio_meta_ffprobe(&text)
}

fn parse_audio_meta_ffprobe(text: &str) -> Option<AudioMeta> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        None,
        Stream,
        Format,
    }

    let mut meta = AudioMeta::default();
    let mut section = Section::None;
    let mut cur_type = String::new();
    let mut cur_codec = Option::<String>::None;
    let mut cur_sr = Option::<u32>::None;
    let mut cur_ch = Option::<u32>::None;
    let mut stream_title = Option::<String>::None;
    let mut stream_artist = Option::<String>::None;
    let mut stream_album = Option::<String>::None;
    let mut stream_year = Option::<String>::None;
    let mut stream_genre = Option::<String>::None;
    let mut stream_track = Option::<String>::None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        match line {
            "[STREAM]" => {
                section = Section::Stream;
                cur_type.clear();
                cur_codec = None;
                cur_sr = None;
                cur_ch = None;
                stream_title = None;
                stream_artist = None;
                stream_album = None;
                stream_year = None;
                stream_genre = None;
                stream_track = None;
                continue;
            }
            "[/STREAM]" => {
                if section == Section::Stream && cur_type == "audio" {
                    if meta.codec.is_none() {
                        meta.codec = cur_codec.take();
                        meta.sample_rate = cur_sr.take();
                        meta.channels = cur_ch.take();
                    }
                    if meta.title.is_none() {
                        meta.title = stream_title.take();
                    }
                    if meta.artist.is_none() {
                        meta.artist = stream_artist.take();
                    }
                    if meta.album.is_none() {
                        meta.album = stream_album.take();
                    }
                    if meta.year.is_none() {
                        meta.year = stream_year.take();
                    }
                    if meta.genre.is_none() {
                        meta.genre = stream_genre.take();
                    }
                    if meta.track.is_none() {
                        meta.track = stream_track.take();
                    }
                }
                section = Section::None;
                continue;
            }
            "[FORMAT]" => {
                section = Section::Format;
                continue;
            }
            "[/FORMAT]" => {
                section = Section::None;
                continue;
            }
            _ => {}
        }

        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if val.is_empty() || val == "N/A" {
            continue;
        }

        match section {
            Section::Stream => {
                if let Some(tag_key) = key.strip_prefix("TAG:") {
                    match tag_key.to_ascii_lowercase().as_str() {
                        "title" => stream_title = Some(val.to_owned()),
                        "artist" => stream_artist = Some(val.to_owned()),
                        "album" => stream_album = Some(val.to_owned()),
                        "year" => stream_year = Some(val.to_owned()),
                        "date" => {
                            if stream_year.is_none() {
                                stream_year = Some(val.to_owned());
                            }
                        }
                        "genre" => stream_genre = Some(val.to_owned()),
                        "track" => stream_track = Some(val.to_owned()),
                        _ => {}
                    }
                } else {
                    match key {
                        "codec_type" => cur_type = val.to_owned(),
                        "codec_name" => cur_codec = Some(val.to_owned()),
                        "sample_rate" => {
                            if let Ok(sr) = val.parse::<u32>()
                                && sr > 0
                            {
                                cur_sr = Some(sr);
                            }
                        }
                        "channels" => {
                            if let Ok(ch) = val.parse::<u32>()
                                && ch > 0
                            {
                                cur_ch = Some(ch);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Section::Format => {
                if let Some(tag_key) = key.strip_prefix("TAG:") {
                    match tag_key.to_ascii_lowercase().as_str() {
                        "title" => meta.title = Some(val.to_owned()),
                        "artist" => meta.artist = Some(val.to_owned()),
                        "album" => meta.album = Some(val.to_owned()),
                        "year" => meta.year = Some(val.to_owned()),
                        "date" => {
                            if meta.year.is_none() {
                                meta.year = Some(val.to_owned());
                            }
                        }
                        "genre" => meta.genre = Some(val.to_owned()),
                        "track" => meta.track = Some(val.to_owned()),
                        _ => {}
                    }
                } else {
                    match key {
                        "duration" => {
                            if let Ok(d) = val.parse::<f64>()
                                && d.is_finite()
                                && d >= 0.0
                            {
                                meta.duration_secs = Some(d);
                            }
                        }
                        "bit_rate" => {
                            if let Ok(b) = val.parse::<u64>()
                                && b > 0
                            {
                                meta.bitrate = Some(b);
                            }
                        }
                        _ => {}
                    }
                }
            }
            Section::None => {}
        }
    }

    if meta.is_empty() {
        None
    } else {
        Some(meta)
    }
}

pub struct PreviewRequest {
    pub generation: u64,
    pub path: PathBuf,
    pub max_text_bytes: usize,
    pub pdf_page: Option<usize>,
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
    Audio {
        cover_width: u32,
        cover_height: u32,
        cover_rgba: Vec<u8>,
        meta: AudioMeta,
    },
    Pdf {
        page: usize,
        total_pages: usize,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    },
    Binary { reason: String },
    Error(String),
}

struct QueuedPreviewRequest {
    seq: u64,
    req: PreviewRequest,
}

pub struct PreviewWorker {
    tx: Option<Sender<QueuedPreviewRequest>>,
    rx: Receiver<PreviewResponse>,
    latest_seq: Arc<AtomicU64>,
}

impl Drop for PreviewWorker {
    fn drop(&mut self) {
        // Cooperatively cancel any in-flight preview work before closing the channel.
        self.latest_seq.fetch_add(1, Ordering::AcqRel);
        self.tx.take();
    }
}

impl PreviewWorker {
    /// Spawns the background preview worker thread, returning an error if OS thread creation fails.
    pub fn try_spawn(repaint_ctx: egui::Context) -> std::io::Result<Self> {
        let (req_tx, req_rx) = mpsc::channel::<QueuedPreviewRequest>();
        let (res_tx, res_rx) = mpsc::channel::<PreviewResponse>();
        let latest_seq = Arc::new(AtomicU64::new(0));
        let worker_seq = Arc::clone(&latest_seq);

        thread::Builder::new()
            .name("nautix-preview".to_owned())
            .spawn(move || {
                while let Ok(mut latest) = req_rx.recv() {
                    // Discard stale queued requests so rapid arrow-key navigation stays instant.
                    while let Ok(newer) = req_rx.try_recv() {
                        latest = newer;
                    }
                    let req_seq = latest.seq;
                    let is_cancelled = || worker_seq.load(Ordering::Acquire) != req_seq;
                    if is_cancelled() {
                        continue;
                    }
                    let Some(data) = load_preview_with_limit_cancellable(
                        &latest.req.path,
                        latest.req.max_text_bytes,
                        latest.req.pdf_page,
                        &is_cancelled,
                    ) else {
                        continue;
                    };
                    if is_cancelled() {
                        continue;
                    }
                    let _ = res_tx.send(PreviewResponse {
                        generation: latest.req.generation,
                        path: latest.req.path,
                        data,
                    });
                    repaint_ctx.request_repaint();
                }
            })?;

        Ok(Self {
            tx: Some(req_tx),
            rx: res_rx,
            latest_seq,
        })
    }

    /// Spawns the background preview worker thread, degrading gracefully without panicking
    /// if OS thread creation fails.
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        Self::try_spawn(repaint_ctx).unwrap_or_else(|_| {
            let (_res_tx, res_rx) = mpsc::channel::<PreviewResponse>();
            Self {
                tx: None,
                rx: res_rx,
                latest_seq: Arc::new(AtomicU64::new(0)),
            }
        })
    }

    /// Cooperatively cancels any in-flight or queued preview load.
    pub fn cancel(&self) {
        self.latest_seq.fetch_add(1, Ordering::AcqRel);
    }

    pub fn request_with_limit(&self, generation: u64, path: PathBuf, max_text_bytes: usize) {
        let seq = self.latest_seq.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(tx) = &self.tx {
            let _ = tx.send(QueuedPreviewRequest {
                seq,
                req: PreviewRequest {
                    generation,
                    path,
                    max_text_bytes: max_text_bytes.clamp(8 * 1024, 1024 * 1024),
                    pdf_page: None,
                },
            });
        }
    }

    pub fn request_pdf_page(
        &self,
        generation: u64,
        path: PathBuf,
        page: usize,
        max_bytes: usize,
    ) {
        let seq = self.latest_seq.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some(tx) = &self.tx {
            let _ = tx.send(QueuedPreviewRequest {
                seq,
                req: PreviewRequest {
                    generation,
                    path,
                    max_text_bytes: max_bytes.clamp(8 * 1024, 1024 * 1024),
                    pdf_page: Some(page.max(1)),
                },
            });
        }
    }

    pub fn poll(&self) -> Option<PreviewResponse> {
        let mut latest = None;
        while let Ok(res) = self.rx.try_recv() {
            latest = Some(res);
        }
        latest
    }
}

/// Returns total page count of a PDF document via `pdfinfo` (`--` safe, timed out).
pub fn probe_pdf_page_count(path: &Path) -> Option<usize> {
    if !is_local_regular_file(path) {
        return None;
    }
    let mut cmd = Command::new("pdfinfo");
    cmd.arg("--").arg(path);
    let bytes = crate::thumbs::run_output_with_timeout(
        &mut cmd,
        crate::thumbs::SUBPROCESS_TIMEOUT,
        crate::thumbs::MAX_SUBPROCESS_TEXT_BYTES,
    )?;
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Pages:")
            && let Ok(n) = rest.trim().parse::<usize>()
            && n > 0
        {
            return Some(n);
        }
    }
    None
}

enum PdfRenderOutcome {
    Rendered(image::RgbaImage),
    DecodeLimitExceeded,
    SubprocessFailed,
}

fn resolve_pdf_render_with_fallback(
    page: usize,
    primary: PdfRenderOutcome,
    fallback: impl FnOnce() -> Option<image::RgbaImage>,
) -> Option<image::RgbaImage> {
    match primary {
        PdfRenderOutcome::Rendered(rgba) => Some(rgba),
        PdfRenderOutcome::DecodeLimitExceeded if page == 1 => fallback(),
        PdfRenderOutcome::DecodeLimitExceeded | PdfRenderOutcome::SubprocessFailed => None,
    }
}

fn render_pdf_page_outcome(path: &Path, page: usize, dpi: u32) -> PdfRenderOutcome {
    if !is_local_regular_file(path) {
        return PdfRenderOutcome::SubprocessFailed;
    }
    let page = page.max(1);
    let page_str = page.to_string();

    let mut cmd = Command::new("pdftoppm");
    cmd.args(["-png", "-f", &page_str, "-l", &page_str, "-r"])
        .arg(dpi.to_string())
        .arg("--")
        .arg(path);

    let Some(bytes) = crate::thumbs::run_output_with_timeout(
        &mut cmd,
        crate::thumbs::SUBPROCESS_TIMEOUT,
        crate::thumbs::MAX_SUBPROCESS_IMAGE_BYTES,
    ) else {
        return PdfRenderOutcome::SubprocessFailed;
    };
    if bytes.is_empty() {
        return PdfRenderOutcome::SubprocessFailed;
    }
    let img = match crate::thumbs::decode_image_from_memory_limited(&bytes) {
        Ok(img) => img,
        Err(image::ImageError::Limits(_)) => return PdfRenderOutcome::DecodeLimitExceeded,
        Err(_) => return PdfRenderOutcome::SubprocessFailed,
    };
    let resized = if img.width() > MAX_PREVIEW_DIM || img.height() > MAX_PREVIEW_DIM {
        img.thumbnail(MAX_PREVIEW_DIM, MAX_PREVIEW_DIM)
    } else {
        img
    };
    PdfRenderOutcome::Rendered(resized.to_rgba8())
}

fn load_preview_with_limit_cancellable(
    path: &Path,
    max_text_bytes: usize,
    pdf_page: Option<usize>,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<PreviewData> {
    if is_cancelled() {
        return None;
    }

    let on_gvfs = crate::fs_ops::is_gvfs_path(path);

    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return Some(PreviewData::Error(format!("Cannot inspect file: {e}"))),
    };

    if meta.is_dir() {
        return Some(match fs::read_dir(path) {
            Ok(iter) => {
                let mut count = 0usize;
                for _ in iter.take(MAX_DIR_PREVIEW_COUNT) {
                    count += 1;
                    if count.is_multiple_of(256) && is_cancelled() {
                        return None;
                    }
                }
                PreviewData::Directory { item_count: count }
            }
            Err(e) => PreviewData::Error(format!("Cannot read directory: {e}")),
        });
    }

    if !meta.is_file() {
        return Some(PreviewData::Binary {
            reason: "Special file (no preview).".to_owned(),
        });
    }

    if crate::thumbs::is_thumbnailable_image(path)
        || (!is_known_non_image_extension(path) && !on_gvfs && has_image_magic(path))
    {
        if meta.len() > MAX_IMAGE_FILE_BYTES {
            return Some(PreviewData::Binary {
                reason: "Image is larger than 25 MiB preview limit.".to_owned(),
            });
        }
        if is_cancelled() {
            return None;
        }
        return Some(decode_image_preview(path));
    }

    if crate::thumbs::is_thumbnailable_audio(path) {
        if on_gvfs {
            return Some(PreviewData::Binary {
                reason: "Audio preview skipped on remote mount.".to_owned(),
            });
        }
        let audio_meta = probe_audio_meta(path).unwrap_or_default();
        if is_cancelled() {
            return None;
        }
        let cover = crate::thumbs::extract_audio_cover(path, 512);
        if let Some(rgba) = cover {
            let (cover_width, cover_height) = rgba.dimensions();
            return Some(PreviewData::Audio {
                cover_width,
                cover_height,
                cover_rgba: rgba.into_raw(),
                meta: audio_meta,
            });
        }
        if !audio_meta.is_empty() {
            return Some(PreviewData::Audio {
                cover_width: 0,
                cover_height: 0,
                cover_rgba: Vec::new(),
                meta: audio_meta,
            });
        }
        return Some(PreviewData::Binary {
            reason: "Audio file (could not read artwork or metadata).".to_owned(),
        });
    }

    if crate::thumbs::is_thumbnailable_video(path) {
        if on_gvfs {
            return Some(PreviewData::Binary {
                reason: "Video preview skipped on remote mount.".to_owned(),
            });
        }
        let video_meta = probe_video_meta(path);
        if is_cancelled() {
            return None;
        }
        if let Some(rgba) = crate::thumbs::extract_video_frame(path, 512) {
            let (width, height) = rgba.dimensions();
            return Some(PreviewData::Image {
                width,
                height,
                rgba: rgba.into_raw(),
                video_meta,
            });
        }
        return Some(PreviewData::Binary {
            reason: "Video file (could not extract preview frame).".to_owned(),
        });
    }

    if crate::thumbs::is_thumbnailable_pdf(path) {
        if on_gvfs {
            return Some(PreviewData::Binary {
                reason: "PDF preview skipped on remote mount.".to_owned(),
            });
        }
        let total_pages = probe_pdf_page_count(path).unwrap_or(1).max(1);
        if is_cancelled() {
            return None;
        }
        let page = pdf_page.unwrap_or(1).clamp(1, total_pages);
        // Never re-spawn `pdftoppm` via `extract_pdf_page` when the primary `pdftoppm`
        // call timed out or errored; only fall back on page 1 if 140 DPI exceeded decode limits.
        let primary = render_pdf_page_outcome(path, page, PDF_PREVIEW_DPI);
        let rendered = resolve_pdf_render_with_fallback(page, primary, || {
            if is_cancelled() {
                None
            } else {
                crate::thumbs::extract_pdf_page(path, 640)
            }
        });
        if let Some(rgba) = rendered {
            let (width, height) = rgba.dimensions();
            return Some(PreviewData::Pdf {
                page,
                total_pages,
                width,
                height,
                rgba: rgba.into_raw(),
            });
        }
        return Some(PreviewData::Binary {
            reason: "PDF document (could not render preview).".to_owned(),
        });
    }

    if crate::thumbs::is_thumbnailable_svg(path) {
        if !on_gvfs
            && let Some(rgba) = crate::thumbs::extract_svg_image(path, 640)
        {
            let (width, height) = rgba.dimensions();
            return Some(PreviewData::Image {
                width,
                height,
                rgba: rgba.into_raw(),
                video_meta: None,
            });
        }
        if is_cancelled() {
            return None;
        }
        return Some(load_text_preview(path, meta.len(), max_text_bytes));
    }

    if is_cancelled() {
        return None;
    }
    Some(load_text_preview(path, meta.len(), max_text_bytes))
}

/// Returns `true` for well-known non-image extensions so previewing text, code, audio, video,
/// PDF, SVG, or archive files avoids an unnecessary `File::open` + header read syscall.
fn is_known_non_image_extension(path: &Path) -> bool {
    if crate::thumbs::is_thumbnailable_audio(path)
        || crate::thumbs::is_thumbnailable_video(path)
        || crate::thumbs::is_thumbnailable_pdf(path)
        || crate::thumbs::is_thumbnailable_svg(path)
        || is_code_extension(path)
    {
        return true;
    }
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    [
        "txt", "log", "csv", "tsv", "ini", "conf", "cfg", "env", "lock", "diff", "patch", "rst",
        "org", "rtf", "tex", "doc", "docx", "odt", "ods", "odp", "xls", "xlsx", "ppt", "pptx",
        "zip", "tar", "gz", "tgz", "xz", "zst", "bz2", "7z", "rar", "lz4", "deb", "rpm",
        "appimage", "iso", "img", "so", "a", "o", "rlib", "rmeta", "d", "pyc", "class", "jar",
        "wasm", "sqlite", "db", "ttf", "otf", "woff", "woff2", "sha256", "sha512", "md5", "sig",
        "asc", "mid", "midi",
    ]
    .iter()
    .any(|e| ext.eq_ignore_ascii_case(e))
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
    let mut reader = match reader.with_guessed_format() {
        Ok(r) => r,
        Err(e) => return PreviewData::Error(format!("Cannot detect image format: {e}")),
    };
    reader.limits(crate::thumbs::image_decode_limits());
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

    let mut buf = Vec::with_capacity((file_len as usize).min(max_text_bytes + 1));
    let mut handle = file.by_ref().take((max_text_bytes + 1) as u64);
    if let Err(e) = handle.read_to_end(&mut buf) {
        return PreviewData::Error(format!("Read error: {e}"));
    }

    let truncated = buf.len() > max_text_bytes;
    if truncated {
        buf.truncate(max_text_bytes);
        // Trim any incomplete trailing UTF-8 sequence split by the byte cap.
        if let Err(err) = std::str::from_utf8(&buf)
            && err.error_len().is_none()
        {
            buf.truncate(err.valid_up_to());
        }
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

// ---------------------------------------------------------------------------
// Zero-dependency per-line code syntax highlighter
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyntaxKind {
    Plain,
    Keyword,
    StringLit,
    Comment,
    Number,
    TypeName,
    Function,
    MacroOrAttr,
}

pub fn is_code_extension(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    lang_from_ext(ext) != Lang::Other
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Python,
    JsTs,
    CCpp,
    Go,
    Json,
    Toml,
    Yaml,
    Shell,
    Html,
    Css,
    Sql,
    Markdown,
    Other,
}

fn lang_from_ext(ext: &str) -> Lang {
    let trimmed = ext.trim_start_matches('.');
    if trimmed.len() > 12 || !trimmed.is_ascii() {
        return Lang::Other;
    }
    let mut lower = [0u8; 12];
    for (dst, &b) in lower.iter_mut().zip(trimmed.as_bytes()) {
        *dst = b.to_ascii_lowercase();
    }
    let key = std::str::from_utf8(&lower[..trimmed.len()]).unwrap_or("");
    match key {
        "rs" => Lang::Rust,
        "py" | "pyi" => Lang::Python,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" => Lang::JsTs,
        "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" => Lang::CCpp,
        "go" => Lang::Go,
        "json" | "jsonc" => Lang::Json,
        "toml" => Lang::Toml,
        "yaml" | "yml" => Lang::Yaml,
        "sh" | "bash" | "zsh" | "fish" => Lang::Shell,
        "html" | "htm" | "xml" | "svg" => Lang::Html,
        "css" | "scss" => Lang::Css,
        "sql" => Lang::Sql,
        "md" | "markdown" => Lang::Markdown,
        _ => Lang::Other,
    }
}

fn push_tok(out: &mut Vec<(SyntaxKind, String)>, kind: SyntaxKind, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some((prev_kind, prev_text)) = out.last_mut()
        && *prev_kind == kind
    {
        prev_text.push_str(text);
        return;
    }
    out.push((kind, text.to_owned()));
}

pub fn highlight_line(ext: &str, line: &str) -> Vec<(SyntaxKind, String)> {
    let lang = lang_from_ext(ext);
    if line.is_empty() {
        return Vec::new();
    }
    if lang == Lang::Other {
        return vec![(SyntaxKind::Plain, line.to_owned())];
    }

    let trimmed = line.trim_start();
    let indent_len = line.len() - trimmed.len();
    let mut out = Vec::new();

    // Whole-line / prefix constructs.
    match lang {
        Lang::Markdown => {
            if trimmed.starts_with('#') {
                push_tok(&mut out, SyntaxKind::Plain, &line[..indent_len]);
                push_tok(&mut out, SyntaxKind::Keyword, trimmed);
                return out;
            }
            if trimmed.starts_with('>') {
                push_tok(&mut out, SyntaxKind::Plain, &line[..indent_len]);
                push_tok(&mut out, SyntaxKind::Comment, trimmed);
                return out;
            }
        }
        Lang::Rust if trimmed.starts_with("#[") || trimmed.starts_with("#![") => {
            push_tok(&mut out, SyntaxKind::Plain, &line[..indent_len]);
            push_tok(&mut out, SyntaxKind::MacroOrAttr, trimmed);
            return out;
        }
        Lang::CCpp if trimmed.starts_with('#') => {
            push_tok(&mut out, SyntaxKind::Plain, &line[..indent_len]);
            push_tok(&mut out, SyntaxKind::MacroOrAttr, trimmed);
            return out;
        }
        Lang::Toml if trimmed.starts_with('[') => {
            push_tok(&mut out, SyntaxKind::Plain, &line[..indent_len]);
            if let Some(comment_idx) = trimmed.find('#') {
                push_tok(&mut out, SyntaxKind::MacroOrAttr, &trimmed[..comment_idx]);
                push_tok(&mut out, SyntaxKind::Comment, &trimmed[comment_idx..]);
            } else {
                push_tok(&mut out, SyntaxKind::MacroOrAttr, trimmed);
            }
            return out;
        }
        _ => {}
    }

    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let rest = &line[i..];

        // Line comments.
        if (matches!(lang, Lang::Rust | Lang::JsTs | Lang::CCpp | Lang::Go | Lang::Json)
            && rest.starts_with("//"))
            || (matches!(lang, Lang::Python | Lang::Toml | Lang::Yaml | Lang::Shell)
                && rest.starts_with('#'))
            || (lang == Lang::Sql && rest.starts_with("--"))
        {
            push_tok(&mut out, SyntaxKind::Comment, rest);
            break;
        }

        // Inline block comments /* ... */ or HTML <!-- ... -->.
        if matches!(lang, Lang::Rust | Lang::JsTs | Lang::CCpp | Lang::Go | Lang::Css)
            && rest.starts_with("/*")
        {
            let end = rest[2..]
                .find("*/")
                .map(|p| i + 2 + p + 2)
                .unwrap_or(len);
            push_tok(&mut out, SyntaxKind::Comment, &line[i..end]);
            i = end;
            continue;
        }
        if lang == Lang::Html && rest.starts_with("<!--") {
            let end = rest[4..]
                .find("-->")
                .map(|p| i + 4 + p + 3)
                .unwrap_or(len);
            push_tok(&mut out, SyntaxKind::Comment, &line[i..end]);
            i = end;
            continue;
        }

        let b = bytes[i];

        // Decorators / CSS at-rules / Shell variables.
        if matches!(lang, Lang::Python | Lang::JsTs | Lang::Css) && b == b'@' {
            let mut end = i + 1;
            while end < len && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'-' | b'.')) {
                end += 1;
            }
            push_tok(&mut out, SyntaxKind::MacroOrAttr, &line[i..end]);
            i = end;
            continue;
        }
        if lang == Lang::Shell && b == b'$' {
            let mut end = i + 1;
            if end < len && bytes[end] == b'{' {
                if let Some(close) = line[end..].find('}') {
                    end += close + 1;
                } else {
                    end = len;
                }
            } else {
                while end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                    end += 1;
                }
            }
            push_tok(&mut out, SyntaxKind::MacroOrAttr, &line[i..end]);
            i = end;
            continue;
        }

        // HTML tags.
        if lang == Lang::Html && b == b'<' {
            let mut end = i + 1;
            if end < len && bytes[end] == b'/' {
                end += 1;
            }
            while end < len && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'-' | b'_' | b':')) {
                end += 1;
            }
            if end > i + 1 {
                push_tok(&mut out, SyntaxKind::Keyword, &line[i..end]);
                i = end;
                continue;
            }
        }

        // String / char / backtick literals.
        let is_quote = match lang {
            Lang::Rust => b == b'"',
            Lang::Sql => b == b'\'',
            Lang::Markdown => b == b'`',
            Lang::JsTs | Lang::Go => matches!(b, b'"' | b'\'' | b'`'),
            _ => matches!(b, b'"' | b'\''),
        };
        if is_quote {
            let quote = b;
            let mut end = i + 1;
            while end < len {
                if bytes[end] == b'\\' && end + 1 < len {
                    end += 2;
                    continue;
                }
                if bytes[end] == quote {
                    end += 1;
                    break;
                }
                end += 1;
            }
            // In JSON, `"key":` is highlighted as a key (TypeName).
            let kind = if lang == Lang::Json && line[end..].trim_start().starts_with(':') {
                SyntaxKind::TypeName
            } else {
                SyntaxKind::StringLit
            };
            push_tok(&mut out, kind, &line[i..end]);
            i = end;
            continue;
        }

        // Numbers.
        if b.is_ascii_digit()
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let mut end = i + 1;
            while end < len
                && (bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'.' | b'_'))
            {
                end += 1;
            }
            push_tok(&mut out, SyntaxKind::Number, &line[i..end]);
            i = end;
            continue;
        }

        // Identifiers, keywords, types, functions, macros, config keys.
        if b.is_ascii_alphabetic() || b == b'_' {
            let mut end = i + 1;
            while end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            let word = &line[i..end];
            let after = &line[end..];

            // Rust macro invocation `foo!`.
            if lang == Lang::Rust && after.starts_with('!') && !after.starts_with("!=") {
                push_tok(&mut out, SyntaxKind::MacroOrAttr, &line[i..end + 1]);
                i = end + 1;
                continue;
            }

            let kind = if (matches!(lang, Lang::Toml) && after.trim_start().starts_with('='))
                || (matches!(lang, Lang::Yaml | Lang::Css) && after.trim_start().starts_with(':'))
            {
                SyntaxKind::TypeName
            } else if is_keyword(lang, word) {
                SyntaxKind::Keyword
            } else if is_builtin_type(lang, word) {
                SyntaxKind::TypeName
            } else if after.trim_start().starts_with('(') {
                SyntaxKind::Function
            } else if matches!(lang, Lang::Rust | Lang::Python | Lang::JsTs | Lang::CCpp | Lang::Go)
                && word.bytes().next().is_some_and(|c| c.is_ascii_uppercase())
                && word.bytes().any(|c| c.is_ascii_lowercase())
            {
                SyntaxKind::TypeName
            } else {
                SyntaxKind::Plain
            };
            push_tok(&mut out, kind, word);
            i = end;
            continue;
        }

        // Advance by one full UTF-8 char.
        let ch_len = rest.chars().next().map_or(1, char::len_utf8);
        push_tok(&mut out, SyntaxKind::Plain, &line[i..i + ch_len]);
        i += ch_len;
    }

    out
}

fn is_keyword(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            word,
            "as" | "async"
                | "await"
                | "break"
                | "const"
                | "continue"
                | "crate"
                | "dyn"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "fn"
                | "for"
                | "if"
                | "impl"
                | "in"
                | "let"
                | "loop"
                | "match"
                | "mod"
                | "move"
                | "mut"
                | "pub"
                | "ref"
                | "return"
                | "self"
                | "Self"
                | "static"
                | "struct"
                | "super"
                | "trait"
                | "true"
                | "type"
                | "unsafe"
                | "use"
                | "where"
                | "while"
        ),
        Lang::Python => matches!(
            word,
            "and" | "as"
                | "assert"
                | "async"
                | "await"
                | "break"
                | "class"
                | "continue"
                | "def"
                | "del"
                | "elif"
                | "else"
                | "except"
                | "False"
                | "finally"
                | "for"
                | "from"
                | "global"
                | "if"
                | "import"
                | "in"
                | "is"
                | "lambda"
                | "None"
                | "nonlocal"
                | "not"
                | "or"
                | "pass"
                | "raise"
                | "return"
                | "True"
                | "try"
                | "while"
                | "with"
                | "yield"
        ),
        Lang::JsTs => matches!(
            word,
            "async" | "await"
                | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "continue"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "export"
                | "extends"
                | "false"
                | "finally"
                | "for"
                | "from"
                | "function"
                | "if"
                | "implements"
                | "import"
                | "in"
                | "instanceof"
                | "interface"
                | "let"
                | "new"
                | "null"
                | "of"
                | "private"
                | "protected"
                | "public"
                | "readonly"
                | "return"
                | "static"
                | "super"
                | "switch"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "type"
                | "typeof"
                | "undefined"
                | "var"
                | "void"
                | "while"
                | "yield"
        ),
        Lang::CCpp => matches!(
            word,
            "auto" | "break"
                | "case"
                | "catch"
                | "class"
                | "const"
                | "constexpr"
                | "continue"
                | "default"
                | "delete"
                | "do"
                | "else"
                | "enum"
                | "extern"
                | "false"
                | "for"
                | "if"
                | "inline"
                | "namespace"
                | "new"
                | "nullptr"
                | "private"
                | "protected"
                | "public"
                | "return"
                | "sizeof"
                | "static"
                | "struct"
                | "switch"
                | "template"
                | "this"
                | "throw"
                | "true"
                | "try"
                | "typedef"
                | "typename"
                | "union"
                | "using"
                | "virtual"
                | "void"
                | "volatile"
                | "while"
        ),
        Lang::Go => matches!(
            word,
            "break" | "case"
                | "chan"
                | "const"
                | "continue"
                | "default"
                | "defer"
                | "else"
                | "fallthrough"
                | "false"
                | "for"
                | "func"
                | "go"
                | "goto"
                | "if"
                | "import"
                | "interface"
                | "map"
                | "nil"
                | "package"
                | "range"
                | "return"
                | "select"
                | "struct"
                | "switch"
                | "true"
                | "type"
                | "var"
        ),
        Lang::Json | Lang::Toml | Lang::Yaml => matches!(word, "true" | "false" | "null"),
        Lang::Shell => matches!(
            word,
            "case" | "do"
                | "done"
                | "elif"
                | "else"
                | "esac"
                | "exit"
                | "export"
                | "false"
                | "fi"
                | "for"
                | "function"
                | "if"
                | "in"
                | "local"
                | "return"
                | "set"
                | "then"
                | "true"
                | "unset"
                | "while"
        ),
        Lang::Sql => [
            "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE",
            "CREATE", "TABLE", "DROP", "ALTER", "JOIN", "LEFT", "RIGHT", "INNER", "OUTER", "ON",
            "AND", "OR", "NOT", "NULL", "AS", "ORDER", "BY", "GROUP", "HAVING", "LIMIT", "OFFSET",
            "DISTINCT", "UNION", "INDEX", "PRIMARY", "KEY",
        ]
        .iter()
        .any(|kw| word.eq_ignore_ascii_case(kw)),
        Lang::Html | Lang::Css | Lang::Markdown | Lang::Other => false,
    }
}

fn is_builtin_type(lang: Lang, word: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            word,
            "bool" | "char"
                | "str"
                | "u8"
                | "u16"
                | "u32"
                | "u64"
                | "u128"
                | "usize"
                | "i8"
                | "i16"
                | "i32"
                | "i64"
                | "i128"
                | "isize"
                | "f32"
                | "f64"
                | "String"
                | "Vec"
                | "Option"
                | "Result"
                | "Path"
                | "PathBuf"
        ),
        Lang::CCpp => matches!(
            word,
            "bool" | "char" | "short" | "int" | "long" | "float" | "double" | "unsigned"
                | "signed" | "size_t" | "uint8_t" | "uint32_t" | "uint64_t" | "int32_t" | "int64_t"
        ),
        Lang::Go => matches!(
            word,
            "bool" | "byte" | "error" | "float32" | "float64" | "int" | "int32" | "int64" | "rune"
                | "string" | "uint" | "uint32" | "uint64"
        ),
        Lang::JsTs => matches!(word, "string" | "number" | "boolean" | "any" | "unknown" | "never"),
        Lang::Python => matches!(word, "int" | "str" | "float" | "bool" | "list" | "dict" | "set" | "tuple"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    const MAX_TEXT_BYTES: usize = 64 * 1024;

    fn load_preview(path: &Path) -> PreviewData {
        load_preview_with_limit(path, MAX_TEXT_BYTES, None)
    }

    fn load_preview_with_limit(
        path: &Path,
        max_text_bytes: usize,
        pdf_page: Option<usize>,
    ) -> PreviewData {
        load_preview_with_limit_cancellable(path, max_text_bytes, pdf_page, &|| false)
            .unwrap_or(PreviewData::Empty)
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("nautix-preview-test-{label}-{nanos}-{seq}"));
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
        fs::write(&small, "hello nautix\nsecond line").unwrap();

        match load_preview(&small) {
            PreviewData::Text { content, truncated } => {
                assert_eq!(content, "hello nautix\nsecond line");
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

        // Multibyte UTF-8 truncation must not emit a trailing U+FFFD replacement character.
        let utf8_file = tmp.path().join("utf8.txt");
        fs::write(&utf8_file, "日".repeat(4000)).unwrap();
        match load_preview_with_limit(&utf8_file, 100, None) {
            PreviewData::Text { content, truncated } => {
                assert!(truncated);
                assert!(!content.contains('\u{FFFD}'));
                assert_eq!(content.len(), 99);
            }
            _ => panic!("expected clean UTF-8 truncated preview"),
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
                assert_eq!(vm.formatted_resolution().as_deref(), Some("640x360"));
                assert!(vm.duration_secs.is_some_and(|d| d > 0.5));
                assert!(vm.video_codec.as_deref() == Some("h264"));
                assert!(vm.bitrate.is_some_and(|b| b > 0));
                assert!(vm.formatted_bitrate().is_some());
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
            worker.request_with_limit(generation, target.clone(), MAX_TEXT_BYTES);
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

    #[test]
    fn pdf_multipage_page1_and_page2_preview() {
        let tmp = TempDir::new("pdf-multipage");
        // Valid 2-page PDF with distinct page geometries:
        // Page 1: landscape 240x120; Page 2: portrait 120x240.
        let pdf_bytes = b"%PDF-1.4\n\
1 0 obj << /Type /Catalog /Pages 2 0 R >> endobj\n\
2 0 obj << /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >> endobj\n\
3 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 240 120] >> endobj\n\
4 0 obj << /Type /Page /Parent 2 0 R /MediaBox [0 0 120 240] >> endobj\n\
xref\n0 5\n\
0000000000 65535 f \n\
0000000009 00000 n \n\
0000000058 00000 n \n\
0000000123 00000 n \n\
0000000192 00000 n \n\
trailer << /Size 5 /Root 1 0 R >>\n\
startxref\n261\n%%EOF\n";
        let pdf_path = tmp.path().join("two_page.pdf");
        fs::write(&pdf_path, pdf_bytes).unwrap();

        assert_eq!(probe_pdf_page_count(&pdf_path), Some(2));

        match load_preview_with_limit(&pdf_path, MAX_TEXT_BYTES, Some(1)) {
            PreviewData::Pdf {
                page,
                total_pages,
                width,
                height,
                rgba,
            } => {
                assert_eq!(page, 1);
                assert_eq!(total_pages, 2);
                assert!(width > height, "page 1 should be landscape ({width}x{height})");
                assert_eq!(rgba.len(), (width * height * 4) as usize);
            }
            other => panic!(
                "expected Pdf preview for page 1, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        match load_preview_with_limit(&pdf_path, MAX_TEXT_BYTES, Some(2)) {
            PreviewData::Pdf {
                page,
                total_pages,
                width,
                height,
                rgba,
            } => {
                assert_eq!(page, 2);
                assert_eq!(total_pages, 2);
                assert!(height > width, "page 2 should be portrait ({width}x{height})");
                assert_eq!(rgba.len(), (width * height * 4) as usize);
            }
            other => panic!(
                "expected Pdf preview for page 2, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[test]
    fn syntax_highlighter_tokens_across_languages() {
        assert!(is_code_extension(Path::new("main.rs")));
        assert!(is_code_extension(Path::new("script.py")));
        assert!(is_code_extension(Path::new("Cargo.toml")));
        assert!(is_code_extension(Path::new("data.json")));
        assert!(!is_code_extension(Path::new("notes.txt")));

        // Rust: keyword, function, type, macro, string, number, comment
        let rust_toks = highlight_line("rs", r#"pub fn demo(x: u32) { println!("hi"); // 42 }"#);
        assert!(rust_toks.iter().any(|(k, t)| *k == SyntaxKind::Keyword && t == "pub"));
        assert!(rust_toks.iter().any(|(k, t)| *k == SyntaxKind::Keyword && t == "fn"));
        assert!(rust_toks.iter().any(|(k, t)| *k == SyntaxKind::Function && t == "demo"));
        assert!(rust_toks.iter().any(|(k, t)| *k == SyntaxKind::TypeName && t == "u32"));
        assert!(rust_toks.iter().any(|(k, t)| *k == SyntaxKind::MacroOrAttr && t == "println!"));
        assert!(rust_toks.iter().any(|(k, t)| *k == SyntaxKind::StringLit && t == "\"hi\""));
        assert!(rust_toks.iter().any(|(k, t)| *k == SyntaxKind::Comment && t.starts_with("//")));

        // Python: keyword, function, number, string, comment
        let py_toks = highlight_line("py", "def greet(n=3): return 'ok' # done");
        assert!(py_toks.iter().any(|(k, t)| *k == SyntaxKind::Keyword && t == "def"));
        assert!(py_toks.iter().any(|(k, t)| *k == SyntaxKind::Function && t == "greet"));
        assert!(py_toks.iter().any(|(k, t)| *k == SyntaxKind::Number && t == "3"));
        assert!(py_toks.iter().any(|(k, t)| *k == SyntaxKind::StringLit && t == "'ok'"));
        assert!(py_toks.iter().any(|(k, t)| *k == SyntaxKind::Comment && t == "# done"));

        // JSON: key (TypeName), string, number, boolean keyword
        let json_toks = highlight_line("json", r#"  "enabled": true, "count": 42"#);
        assert!(json_toks.iter().any(|(k, t)| *k == SyntaxKind::TypeName && t == "\"enabled\""));
        assert!(json_toks.iter().any(|(k, t)| *k == SyntaxKind::Keyword && t == "true"));
        assert!(json_toks.iter().any(|(k, t)| *k == SyntaxKind::Number && t == "42"));

        // TOML: section header, key/value
        let toml_hdr = highlight_line("toml", "[dependencies]");
        assert_eq!(toml_hdr, vec![(SyntaxKind::MacroOrAttr, "[dependencies]".to_owned())]);
        let toml_kv = highlight_line("toml", r#"edition = "2024" # rust"#);
        assert!(toml_kv.iter().any(|(k, t)| *k == SyntaxKind::TypeName && t == "edition"));
        assert!(toml_kv.iter().any(|(k, t)| *k == SyntaxKind::StringLit && t == "\"2024\""));
        assert!(toml_kv.iter().any(|(k, t)| *k == SyntaxKind::Comment && t == "# rust"));
    }

    #[test]
    fn video_and_audio_ffprobe_parsers_respect_stream_boundaries() {
        let video_out = "\
[STREAM]
codec_name=bin_data
codec_type=data
[/STREAM]
[STREAM]
codec_name=mjpeg
codec_type=video
width=500
height=500
DISPOSITION:attached_pic=1
[/STREAM]
[STREAM]
codec_name=h264
codec_type=video
width=1920
height=1080
r_frame_rate=30000/1001
DISPOSITION:attached_pic=0
[/STREAM]
[STREAM]
codec_name=aac
codec_type=audio
[/STREAM]
[FORMAT]
duration=125.4
bit_rate=4200000
[/FORMAT]
";
        let vm = parse_video_meta_ffprobe(video_out).expect("parsed video meta");
        assert_eq!(vm.video_codec.as_deref(), Some("h264"));
        assert_eq!(vm.width, Some(1920));
        assert_eq!(vm.height, Some(1080));
        assert_eq!(vm.audio_codec.as_deref(), Some("aac"));
        assert_eq!(vm.bitrate, Some(4_200_000));
        assert!(vm.duration_secs.is_some_and(|d| (d - 125.4).abs() < 0.01));
        assert!(vm.fps.is_some_and(|f| (f - 29.97).abs() < 0.1));

        let audio_out = "\
[STREAM]
codec_name=mjpeg
codec_type=video
[/STREAM]
[STREAM]
codec_name=flac
codec_type=audio
sample_rate=48000
channels=2
TAG:TITLE=Stream Fallback Title
TAG:GENRE=Electronic
[/STREAM]
[FORMAT]
duration=214.5
bit_rate=960000
TAG:TITLE=Real Format Title
TAG:ARTIST=The Artist
TAG:ALBUM=The Album
TAG:date=2024
TAG:track=3/12
[/FORMAT]
";
        let am = parse_audio_meta_ffprobe(audio_out).expect("parsed audio meta");
        assert_eq!(am.codec.as_deref(), Some("flac"));
        assert_eq!(am.sample_rate, Some(48_000));
        assert_eq!(am.channels, Some(2));
        assert_eq!(am.title.as_deref(), Some("Real Format Title"));
        assert_eq!(am.artist.as_deref(), Some("The Artist"));
        assert_eq!(am.album.as_deref(), Some("The Album"));
        assert_eq!(am.year.as_deref(), Some("2024"));
        assert_eq!(am.genre.as_deref(), Some("Electronic"));
        assert_eq!(am.track.as_deref(), Some("3/12"));
        assert_eq!(am.formatted_bitrate().as_deref(), Some("960 kbps"));
        assert_eq!(am.formatted_sample_rate().as_deref(), Some("48 kHz"));
        let chips = am.summary_chips();
        assert!(chips.contains(&"03:35".to_owned()));
        assert!(chips.contains(&"FLAC".to_owned()));
        assert!(chips.contains(&"960 kbps".to_owned()));
        assert!(chips.contains(&"48 kHz".to_owned()));
        assert!(chips.contains(&"Stereo".to_owned()));
    }

    #[test]
    fn probe_image_meta_reads_headers_without_full_decode() {
        let tmp = TempDir::new("img-meta");

        let png_path = tmp.path().join("photo.png");
        let rgba = image::RgbaImage::from_pixel(320, 180, image::Rgba([20, 80, 220, 255]));
        rgba.save_with_format(&png_path, image::ImageFormat::Png).unwrap();
        let pm = probe_image_meta(&png_path).expect("probe PNG header");
        assert_eq!(pm.width, 320);
        assert_eq!(pm.height, 180);
        assert_eq!(pm.format, "PNG");
        assert_eq!(pm.color_type, "RGBA 8-bit");

        let jpg_path = tmp.path().join("cover.jpg");
        let rgb = image::RgbImage::from_pixel(128, 96, image::Rgb([180, 60, 40]));
        rgb.save_with_format(&jpg_path, image::ImageFormat::Jpeg).unwrap();
        let jm = probe_image_meta(&jpg_path).expect("probe JPEG header");
        assert_eq!(jm.width, 128);
        assert_eq!(jm.height, 96);
        assert_eq!(jm.format, "JPEG");
        assert_eq!(jm.color_type, "RGB 8-bit");

        // Extensionless PNG still guessed from magic bytes
        let extless = tmp.path().join("raw_png");
        fs::copy(&png_path, &extless).unwrap();
        let em = probe_image_meta(&extless).expect("probe extensionless PNG");
        assert_eq!(em.format, "PNG");
        assert_eq!((em.width, em.height), (320, 180));

        // Non-image returns None cleanly
        let txt = tmp.path().join("notes.txt");
        fs::write(&txt, "just plain text").unwrap();
        assert!(probe_image_meta(&txt).is_none());
    }

    #[test]
    fn audio_preview_loads_cover_art_and_metadata() {
        let tmp = TempDir::new("audio-preview");
        let cover = tmp.path().join("art.png");
        let img = image::RgbaImage::from_pixel(64, 64, image::Rgba([40, 140, 240, 255]));
        img.save_with_format(&cover, image::ImageFormat::Png).unwrap();

        let mp3 = tmp.path().join("-demo:track.mp3");
        let ok = std::process::Command::new("ffmpeg")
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
            .arg(&cover)
            .args([
                "-t",
                "1",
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
                "-metadata",
                "title=Styx Helix",
                "-metadata",
                "artist=MYTH & ROID",
                "-metadata",
                "album=Single",
                "-metadata",
                "date=2016",
                "-metadata",
                "genre=Anime",
                "-metadata",
                "track=1/4",
                "-disposition:v:0",
                "attached_pic",
            ])
            .arg(&mp3)
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return;
        }

        match load_preview(&mp3) {
            PreviewData::Audio {
                cover_width,
                cover_height,
                cover_rgba,
                meta,
            } => {
                assert_eq!((cover_width, cover_height), (64, 64));
                assert_eq!(cover_rgba.len(), (cover_width * cover_height * 4) as usize);
                assert_eq!(meta.title.as_deref(), Some("Styx Helix"));
                assert_eq!(meta.artist.as_deref(), Some("MYTH & ROID"));
                assert_eq!(meta.album.as_deref(), Some("Single"));
                assert_eq!(meta.year.as_deref(), Some("2016"));
                assert_eq!(meta.genre.as_deref(), Some("Anime"));
                assert_eq!(meta.track.as_deref(), Some("1/4"));
                assert_eq!(meta.codec.as_deref(), Some("mp3"));
                assert_eq!(meta.sample_rate, Some(44_100));
                assert_eq!(meta.channels, Some(2));
                assert!(meta.duration_secs.is_some_and(|d| d >= 0.5));
            }
            other => panic!(
                "expected Audio preview, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        assert!(is_known_non_image_extension(Path::new("notes.txt")));
        assert!(is_known_non_image_extension(Path::new("song.mp3")));
        assert!(is_known_non_image_extension(Path::new("main.rs")));
        assert!(!is_known_non_image_extension(Path::new("extensionless")));
        assert!(!is_known_non_image_extension(Path::new("mystery.dat")));
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).expect("valid fifo path");
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed for {}", path.display());
    }

    #[test]
    fn typescript_ts_previews_as_text_while_mpeg_ts_previews_as_video() {
        let tmp = TempDir::new("ts-preview");

        // TypeScript `.ts` file must fall through to text preview, never video.
        let ts_code = tmp.path().join("component.ts");
        let src = "export interface User { id: number; name: string; }\nexport const ok = true;\n";
        fs::write(&ts_code, src).unwrap();

        match load_preview(&ts_code) {
            PreviewData::Text { content, truncated } => {
                assert_eq!(content, src);
                assert!(!truncated);
            }
            other => panic!(
                "TypeScript .ts must preview as Text, got {:?}",
                std::mem::discriminant(&other)
            ),
        }

        // Syntax highlighting works for TypeScript `.ts`.
        let toks = highlight_line("ts", "export const count: number = 42;");
        assert!(toks.iter().any(|(k, t)| *k == SyntaxKind::Keyword && t == "export"));
        assert!(toks.iter().any(|(k, t)| *k == SyntaxKind::TypeName && t == "number"));

        // Real MPEG-TS `.ts` video clip (if ffmpeg is available) previews as Video Image.
        let mpeg_ts = tmp.path().join("clip.ts");
        let ok = std::process::Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=320x180:rate=15",
                "-c:v",
                "mpeg2video",
                "-f",
                "mpegts",
            ])
            .arg(&mpeg_ts)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            assert!(crate::thumbs::is_thumbnailable_video(&mpeg_ts));
            match load_preview(&mpeg_ts) {
                PreviewData::Image {
                    width,
                    height,
                    video_meta,
                    ..
                } => {
                    assert!(width > 0 && height > 0);
                    assert!(video_meta.is_some());
                }
                other => panic!(
                    "real MPEG-TS .ts must preview as Image(video), got {:?}",
                    std::mem::discriminant(&other)
                ),
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn probes_and_preview_skip_fifos_and_gvfs_without_blocking() {
        let tmp = TempDir::new("fifo-gvfs");
        let png_fifo = tmp.path().join("trap.png");
        let mp4_fifo = tmp.path().join("trap.mp4");
        let mp3_fifo = tmp.path().join("trap.mp3");
        let pdf_fifo = tmp.path().join("trap.pdf");
        make_fifo(&png_fifo);
        make_fifo(&mp4_fifo);
        make_fifo(&mp3_fifo);
        make_fifo(&pdf_fifo);

        let start = std::time::Instant::now();
        assert!(probe_image_meta(&png_fifo).is_none());
        assert!(probe_video_meta(&mp4_fifo).is_none());
        assert!(probe_audio_meta(&mp3_fifo).is_none());
        assert!(probe_pdf_page_count(&pdf_fifo).is_none());
        assert!(!matches!(
            render_pdf_page_outcome(&pdf_fifo, 1, PDF_PREVIEW_DPI),
            PdfRenderOutcome::Rendered(_)
        ));
        assert!(matches!(load_preview(&png_fifo), PreviewData::Binary { .. }));
        assert!(matches!(load_preview(&mp4_fifo), PreviewData::Binary { .. }));
        assert!(matches!(load_preview(&pdf_fifo), PreviewData::Binary { .. }));

        // GVFS paths must also be skipped immediately without spawning subprocesses.
        let gvfs_png = Path::new("/run/user/1000/gvfs/sftp:host=nas/img.png");
        let gvfs_mp4 = Path::new("/run/user/1000/gvfs/mtp:host=phone/clip.mp4");
        let gvfs_mp3 = Path::new("/run/user/1000/gvfs/smb-share:server=nas,share=s/song.mp3");
        let gvfs_pdf = Path::new("/run/user/1000/gvfs/sftp:host=nas/manual.pdf");
        assert!(probe_image_meta(gvfs_png).is_none());
        assert!(probe_video_meta(gvfs_mp4).is_none());
        assert!(probe_audio_meta(gvfs_mp3).is_none());
        assert!(probe_pdf_page_count(gvfs_pdf).is_none());
        assert!(!matches!(
            render_pdf_page_outcome(gvfs_pdf, 1, PDF_PREVIEW_DPI),
            PdfRenderOutcome::Rendered(_)
        ));

        // Real files placed under $XDG_RUNTIME_DIR/gvfs/... must also skip media/PDF probes.
        if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            let gvfs_dir = rt
                .join("gvfs")
                .join(format!("nautix-preview-gvfs-{}", std::process::id()));
            if fs::create_dir_all(&gvfs_dir).is_ok() {
                let real_png = gvfs_dir.join("photo.png");
                let real_mp4 = gvfs_dir.join("clip.mp4");
                let real_mp3 = gvfs_dir.join("song.mp3");
                let real_pdf = gvfs_dir.join("doc.pdf");
                let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([1, 2, 3, 255]));
                img.save_with_format(&real_png, image::ImageFormat::Png).unwrap();
                fs::write(&real_mp4, b"fake video").unwrap();
                fs::write(&real_mp3, b"fake audio").unwrap();
                fs::write(&real_pdf, b"%PDF-1.4\n").unwrap();

                assert!(probe_image_meta(&real_png).is_none());
                assert!(probe_video_meta(&real_mp4).is_none());
                assert!(probe_audio_meta(&real_mp3).is_none());
                assert!(probe_pdf_page_count(&real_pdf).is_none());
                assert!(!matches!(
                    render_pdf_page_outcome(&real_pdf, 1, PDF_PREVIEW_DPI),
                    PdfRenderOutcome::Rendered(_)
                ));
                assert!(matches!(load_preview(&real_mp4), PreviewData::Binary { .. }));
                assert!(matches!(load_preview(&real_mp3), PreviewData::Binary { .. }));
                assert!(matches!(load_preview(&real_pdf), PreviewData::Binary { .. }));

                let _ = fs::remove_dir_all(&gvfs_dir);
            }
        }

        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "FIFO and GVFS probes must return immediately"
        );
    }

    #[test]
    fn pdf_subprocess_failure_does_not_double_spawn_fallback_and_worker_try_spawn_cancels() {
        use std::sync::atomic::AtomicUsize;

        // SubprocessFailed (timeout/error) on page 1 must NOT invoke fallback pdftoppm.
        let fallback_calls = AtomicUsize::new(0);
        let res = resolve_pdf_render_with_fallback(1, PdfRenderOutcome::SubprocessFailed, || {
            fallback_calls.fetch_add(1, Ordering::Relaxed);
            Some(image::RgbaImage::new(4, 4))
        });
        assert!(res.is_none());
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 0);

        // DecodeLimitExceeded on page 1 MAY invoke fallback; on page 2 it must NOT.
        let res_limit_p1 =
            resolve_pdf_render_with_fallback(1, PdfRenderOutcome::DecodeLimitExceeded, || {
                fallback_calls.fetch_add(1, Ordering::Relaxed);
                Some(image::RgbaImage::new(4, 4))
            });
        assert!(res_limit_p1.is_some());
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 1);

        let res_limit_p2 =
            resolve_pdf_render_with_fallback(2, PdfRenderOutcome::DecodeLimitExceeded, || {
                fallback_calls.fetch_add(1, Ordering::Relaxed);
                Some(image::RgbaImage::new(4, 4))
            });
        assert!(res_limit_p2.is_none());
        assert_eq!(fallback_calls.load(Ordering::Relaxed), 1);

        // Real corrupt PDF reports SubprocessFailed directly.
        let tmp = TempDir::new("corrupt-pdf");
        let bad_pdf = tmp.path().join("broken.pdf");
        fs::write(&bad_pdf, b"not a pdf").unwrap();
        assert!(matches!(
            render_pdf_page_outcome(&bad_pdf, 1, PDF_PREVIEW_DPI),
            PdfRenderOutcome::SubprocessFailed
        ));

        // PreviewWorker::try_spawn succeeds and cooperative cancel drops stale work cleanly.
        let worker = PreviewWorker::try_spawn(egui::Context::default())
            .expect("try_spawn should succeed");
        let note = tmp.path().join("note.txt");
        fs::write(&note, "hello cancel").unwrap();
        worker.request_with_limit(1, note.clone(), MAX_TEXT_BYTES);
        worker.cancel();
        worker.request_with_limit(2, note, MAX_TEXT_BYTES);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut got_gen2 = false;
        while std::time::Instant::now() < deadline {
            if let Some(resp) = worker.poll()
                && resp.generation == 2
            {
                assert!(matches!(resp.data, PreviewData::Text { .. }));
                got_gen2 = true;
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(got_gen2, "worker should deliver generation 2 after cancel");
    }
}
