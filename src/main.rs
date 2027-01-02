#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod archives;
mod bulk_rename;
mod checksum;
mod cmd_drawer;
mod content_search;
mod custom_actions;
mod diff;
mod dir_loader;
mod drives;
mod duplicates;
mod folder_tree;
mod fs_ops;
mod git_status;
mod icons;
mod image_tools;
mod metadata;
mod open_with;
mod places;
mod portals;
mod preview;
mod remote;
mod shortcuts;
mod smart_search;
mod sys_caps;
mod tags;
mod templates;
mod terminal_panel;
mod theme;
mod thumbs;
mod transfer;
mod trash_ops;
mod watcher;
#[cfg(test)]
mod qa_suite;

use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui;

#[cfg(windows)]
fn attach_parent_console_for_cli() {
    // GUI-subsystem (`windows_subsystem = "windows"`) binaries have no console by default.
    // Attach to the parent terminal only when stdout isn't already redirected to a file/pipe,
    // so `--help`/`--version` works in cmd.exe/PowerShell without disturbing redirection.
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const FILE_TYPE_UNKNOWN: u32 = 0;
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetFileType(h_file: isize) -> u32;
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h == 0 || h == -1 || GetFileType(h) == FILE_TYPE_UNKNOWN {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

fn write_stdout_line(line: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn print_usage() {
    #[cfg(windows)]
    attach_parent_console_for_cli();
    write_stdout_line("Usage: nautix [OPTIONS] [--] [DIRECTORY|URI]");
    write_stdout_line("");
    write_stdout_line(
        "Nautix — lightweight native Linux & Windows GUI file manager written in Rust with egui/eframe.",
    );
    write_stdout_line("");
    write_stdout_line("Arguments:");
    write_stdout_line(
        "  DIRECTORY|URI    Start directory, file, or remote/device URI (sftp://, smb://, mtp://, ...) (default: home directory)",
    );
    write_stdout_line("");
    write_stdout_line("Options:");
    write_stdout_line("  -h, --help       Print this help and exit");
    write_stdout_line("  -V, --version    Print version and exit");
}

fn platform_root_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(drive) = std::env::var_os("SystemDrive")
            .and_then(|v| v.into_string().ok())
            .map(|s| s.trim().trim_end_matches(['\\', '/']).to_owned())
            .filter(|s| !s.is_empty())
        {
            return PathBuf::from(format!("{drive}\\"));
        }
        PathBuf::from(r"C:\")
    }
    #[cfg(not(windows))]
    {
        PathBuf::from("/")
    }
}

enum CliOutcome {
    Help,
    Version,
    Run {
        start_dir: Option<PathBuf>,
        remote_uri: Option<String>,
    },
}

#[cfg(unix)]
fn decode_file_uri_bytes(raw: &[u8]) -> Option<PathBuf> {
    let rest = if let Some(r) = raw.strip_prefix(b"file://localhost") {
        r
    } else {
        raw.strip_prefix(b"file://")?
    };
    if !rest.starts_with(b"/") {
        return None;
    }
    let mut decoded = Vec::with_capacity(rest.len());
    let mut i = 0usize;
    while i < rest.len() {
        if rest[i] == b'%'
            && i + 2 < rest.len()
            && let Ok(hex) = std::str::from_utf8(&rest[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            decoded.push(val);
            i += 3;
            continue;
        }
        decoded.push(rest[i]);
        i += 1;
    }
    Some(PathBuf::from(OsString::from_vec(decoded)))
}

#[cfg(any(not(unix), test))]
fn decode_windows_file_uri_bytes(raw: &[u8]) -> Option<String> {
    let localhost_prefix = b"file://localhost/";
    let (is_unc, rest) =
        if raw.len() >= localhost_prefix.len() && raw[..localhost_prefix.len()].eq_ignore_ascii_case(localhost_prefix) {
            (false, &raw[localhost_prefix.len()..])
        } else if let Some(r) = raw.strip_prefix(b"file:///") {
            (false, r)
        } else {
            let r = raw.strip_prefix(b"file://")?;
            if r.is_empty() || r.starts_with(b"/") {
                return None;
            }
            (true, r)
        };

    let mut decoded = Vec::with_capacity(rest.len());
    let mut i = 0usize;
    while i < rest.len() {
        if rest[i] == b'%'
            && i + 2 < rest.len()
            && let Ok(hex) = std::str::from_utf8(&rest[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            decoded.push(val);
            i += 3;
            continue;
        }
        decoded.push(rest[i]);
        i += 1;
    }
    let s = String::from_utf8(decoded).ok()?;
    if s.is_empty() {
        return None;
    }
    let normalized = s.replace('/', "\\");
    if is_unc {
        if !s.contains('/') {
            return None;
        }
        return Some(format!("\\\\{normalized}"));
    }
    if normalized.starts_with('\\') {
        // `file:////server/share/dir` -> `\\server\share\dir`
        return Some(format!("\\{normalized}"));
    }
    Some(normalized)
}

#[cfg(not(unix))]
fn decode_file_uri_bytes(raw: &[u8]) -> Option<PathBuf> {
    decode_windows_file_uri_bytes(raw).map(PathBuf::from)
}

fn resolve_cli_path(arg: &OsStr, cwd: &Path) -> Option<PathBuf> {
    let parsed = {
        #[cfg(unix)]
        {
            let raw_bytes = arg.as_bytes();
            if raw_bytes.starts_with(b"file://") {
                decode_file_uri_bytes(raw_bytes)?
            } else {
                PathBuf::from(arg)
            }
        }
        #[cfg(not(unix))]
        {
            if let Some(s) = arg.to_str()
                && s.starts_with("file://")
            {
                decode_file_uri_bytes(s.as_bytes())?
            } else {
                PathBuf::from(arg)
            }
        }
    };
    if parsed.as_os_str().is_empty() {
        return None;
    }

    let abs = if parsed.is_absolute() {
        parsed
    } else {
        cwd.join(&parsed)
    };
    let canonical = fs_ops::strip_windows_verbatim_path(std::fs::canonicalize(&abs).unwrap_or(abs));

    if canonical.is_dir() {
        Some(canonical)
    } else if canonical.is_file() {
        canonical
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
    } else {
        None
    }
}

fn validate_portable_uri(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URI is empty".to_owned());
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("URI contains whitespace or control characters".to_owned());
    }
    let Some((_, rest)) = trimmed.split_once("://") else {
        return Err("missing '://' separator".to_owned());
    };
    if rest.is_empty() {
        return Err("missing device host/identifier".to_owned());
    }
    Ok(trimmed.to_owned())
}

fn parse_cli_args<I>(args: I, cwd: &Path) -> (CliOutcome, Vec<String>)
where
    I: IntoIterator<Item = OsString>,
{
    let mut start_dir: Option<PathBuf> = None;
    let mut remote_uri: Option<String> = None;
    let mut warnings = Vec::new();
    let mut positional_only = false;

    for arg in args {
        if !positional_only {
            if arg == "--" {
                positional_only = true;
                continue;
            }
            if arg == "-h" || arg == "--help" {
                return (CliOutcome::Help, warnings);
            }
            if arg == "-V" || arg == "--version" {
                return (CliOutcome::Version, warnings);
            }
            let starts_with_dash = {
                #[cfg(unix)]
                {
                    arg.as_bytes().starts_with(b"-") && arg.as_bytes().len() > 1
                }
                #[cfg(not(unix))]
                {
                    arg.to_str().is_some_and(|s| s.starts_with('-') && s.len() > 1)
                }
            };
            if starts_with_dash {
                warnings.push(format!(
                    "nautix: ignoring unknown option '{}'",
                    arg.to_string_lossy()
                ));
                continue;
            }
        }

        if let Some(arg_str) = arg.to_str()
            && (remote::is_remote_uri(arg_str) || drives::is_gvfs_portable_uri(arg_str))
        {
            if drives::is_gvfs_portable_uri(arg_str) {
                match validate_portable_uri(arg_str) {
                    Ok(clean) => remote_uri = Some(clean),
                    Err(e) => warnings.push(format!(
                        "nautix: invalid portable URI '{}': {e}",
                        arg_str.escape_debug()
                    )),
                }
            } else {
                match remote::validate_remote_uri(arg_str) {
                    Ok(clean) => remote_uri = Some(clean),
                    Err(e) => warnings.push(format!(
                        "nautix: invalid remote URI '{}': {e}",
                        remote::redact_uri_credentials(arg_str)
                    )),
                }
            }
            continue;
        }

        if let Some(resolved) = resolve_cli_path(&arg, cwd) {
            start_dir = Some(resolved);
        } else {
            warnings.push(format!(
                "nautix: path does not exist or is not accessible: {}",
                arg.to_string_lossy()
            ));
        }
    }

    (
        CliOutcome::Run {
            start_dir,
            remote_uri,
        },
        warnings,
    )
}

fn load_app_icon() -> Option<egui::IconData> {
    const ICON_ICO: &[u8] = include_bytes!("../assets/nautix.ico");
    let image = image::load_from_memory_with_format(ICON_ICO, image::ImageFormat::Ico).ok()?;
    let rgba = image.into_rgba8();
    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn should_fallback_to_glow(primary_renderer: eframe::Renderer, creator_ran: bool) -> bool {
    primary_renderer != eframe::Renderer::Glow && !creator_ran
}

fn main() -> eframe::Result {
    let cwd = std::env::current_dir().unwrap_or_else(|_| platform_root_dir());
    let (outcome, warnings) = parse_cli_args(std::env::args_os().skip(1), &cwd);
    for w in warnings {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "{w}");
    }

    let (explicit_start_dir, startup_remote_uri) = match outcome {
        CliOutcome::Help => {
            print_usage();
            return Ok(());
        }
        CliOutcome::Version => {
            #[cfg(windows)]
            attach_parent_console_for_cli();
            write_stdout_line(&format!("Nautix {}", env!("CARGO_PKG_VERSION")));
            return Ok(());
        }
        CliOutcome::Run {
            start_dir,
            remote_uri,
        } => (start_dir, remote_uri),
    };
    let fallback_dir = dirs::home_dir().unwrap_or_else(platform_root_dir);

    let build_options = |renderer: eframe::Renderer| {
        let mut viewport = egui::ViewportBuilder::default()
            .with_inner_size([1240.0, 780.0])
            .with_min_inner_size([740.0, 460.0])
            .with_app_id("nautix");
        if let Some(icon) = load_app_icon() {
            viewport = viewport.with_icon(icon);
        }
        let mut wgpu_setup = eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle();
        wgpu_setup.power_preference = eframe::egui_wgpu::wgpu::PowerPreference::from_env()
            .unwrap_or(eframe::egui_wgpu::wgpu::PowerPreference::LowPower);
        wgpu_setup.device_descriptor = Arc::new(|adapter| {
            let base_limits = if adapter.get_info().backend == eframe::egui_wgpu::wgpu::Backend::Gl
            {
                eframe::egui_wgpu::wgpu::Limits::downlevel_webgl2_defaults()
            } else {
                eframe::egui_wgpu::wgpu::Limits::default()
            };
            eframe::egui_wgpu::wgpu::DeviceDescriptor {
                label: Some("nautix wgpu device"),
                required_limits: eframe::egui_wgpu::wgpu::Limits {
                    max_texture_dimension_2d: 8192,
                    ..base_limits
                },
                memory_hints: eframe::egui_wgpu::wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            }
        });
        eframe::NativeOptions {
            viewport,
            renderer,
            depth_buffer: 0,
            stencil_buffer: 0,
            multisampling: 0,
            wgpu_options: eframe::egui_wgpu::WgpuConfiguration {
                wgpu_setup: eframe::egui_wgpu::WgpuSetup::CreateNew(wgpu_setup),
                ..Default::default()
            },
            clipboard_shortcuts: cfg!(not(windows)),
            ..Default::default()
        }
    };

    let primary_renderer = match std::env::var("NAUTIX_RENDERER")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "gl" | "glow" | "opengl" => eframe::Renderer::Glow,
        _ => eframe::Renderer::Wgpu,
    };

    let start_dir_fb = explicit_start_dir.clone();
    let fallback_dir_fb = fallback_dir.clone();
    let remote_uri_fb = startup_remote_uri.clone();

    let creator_ran = Arc::new(AtomicBool::new(false));
    let creator_ran_primary = Arc::clone(&creator_ran);

    let first_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eframe::run_native(
            "Nautix",
            build_options(primary_renderer),
            Box::new(move |cc| {
                creator_ran_primary.store(true, Ordering::SeqCst);
                Ok(Box::new(app::NautixApp::new(
                    cc,
                    explicit_start_dir,
                    fallback_dir,
                    startup_remote_uri,
                )))
            }),
        )
    }));

    let fallback_reason = match first_res {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(err)) => {
            if should_fallback_to_glow(primary_renderer, creator_ran.load(Ordering::SeqCst)) {
                err.to_string()
            } else {
                return Err(err);
            }
        }
        Err(payload) => {
            if should_fallback_to_glow(primary_renderer, creator_ran.load(Ordering::SeqCst)) {
                payload
                    .downcast_ref::<&str>()
                    .map(|s| (*s).to_owned())
                    .or_else(|| payload.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "panic during wgpu initialization".to_owned())
            } else {
                std::panic::resume_unwind(payload);
            }
        }
    };

    eprintln!(
        "nautix: wgpu initialization failed ({fallback_reason}); falling back to OpenGL (glow)"
    );
    eframe::run_native(
        "Nautix",
        build_options(eframe::Renderer::Glow),
        Box::new(move |cc| {
            Ok(Box::new(app::NautixApp::new(
                cc,
                start_dir_fb,
                fallback_dir_fb,
                remote_uri_fb,
            )))
        }),
    )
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
            "nautix-main-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cli_resolves_relative_files_dirs_file_uris_and_double_dash() {
        let dir = unique_temp_dir("cli");
        let canon_dir = std::fs::canonicalize(&dir).unwrap();
        let file = dir.join("Cargo.toml");
        std::fs::write(&file, "[package]\n").unwrap();
        let spaced = dir.join("My Folder");
        std::fs::create_dir(&spaced).unwrap();
        let dash_dir = dir.join("-dash-dir");
        std::fs::create_dir(&dash_dir).unwrap();

        // Bare relative file arg opens canonical CWD, NEVER "".
        let (outcome, warnings) = parse_cli_args([OsString::from("Cargo.toml")], &dir);
        assert!(warnings.is_empty());
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: Some(p),
                remote_uri: None
            } if p == canon_dir
        ));

        // Relative dir "." canonicalizes cleanly.
        let (outcome, _) = parse_cli_args([OsString::from(".")], &dir);
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: Some(p),
                remote_uri: None
            } if p == canon_dir
        ));

        // file://localhost/... with percent-encoded spaces decodes cleanly.
        let uri = format!("file://localhost{}/My%20Folder", canon_dir.display());
        let (outcome, warnings) = parse_cli_args([OsString::from(uri)], &dir);
        assert!(warnings.is_empty());
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: Some(p),
                remote_uri: None
            } if p == canon_dir.join("My Folder")
        ));

        // `--` allows opening a directory whose name starts with `-`.
        let (outcome, warnings) =
            parse_cli_args([OsString::from("--"), OsString::from("-dash-dir")], &dir);
        assert!(warnings.is_empty());
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: Some(p),
                remote_uri: None
            } if p == canon_dir.join("-dash-dir")
        ));

        // Remote & portable URIs route to startup remote_uri without local path errors.
        let (outcome, warnings) =
            parse_cli_args([OsString::from("sftp://alice@box.local/var/www")], &dir);
        assert!(warnings.is_empty());
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: None,
                remote_uri: Some(u)
            } if u == "sftp://alice@box.local/var/www"
        ));

        let (outcome, warnings) =
            parse_cli_args([OsString::from("mtp://SAMSUNG_Android/")], &dir);
        assert!(warnings.is_empty());
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: None,
                remote_uri: Some(u)
            } if u == "mtp://SAMSUNG_Android/"
        ));

        let (outcome, warnings) =
            parse_cli_args([OsString::from("gphoto2://Canon_EOS/")], &dir);
        assert!(warnings.is_empty());
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: None,
                remote_uri: Some(u)
            } if u == "gphoto2://Canon_EOS/"
        ));

        // Invalid remote URI warns cleanly and redacts inline credentials.
        let (outcome, warnings) =
            parse_cli_args([OsString::from("sftp://alice:s3cr3t@:22/")], &dir);
        assert!(matches!(
            outcome,
            CliOutcome::Run {
                start_dir: None,
                remote_uri: None
            }
        ));
        assert_eq!(warnings.len(), 1);
        assert!(!warnings[0].contains("s3cr3t"));

        // Invalid portable URIs with control chars or whitespace are rejected cleanly.
        for bad in ["mtp://foo\nbar", "gphoto2://bad\0uri", "afc://bad space/"] {
            let (outcome, warnings) = parse_cli_args([OsString::from(bad)], &dir);
            assert!(
                matches!(
                    outcome,
                    CliOutcome::Run {
                        start_dir: None,
                        remote_uri: None
                    }
                ),
                "Expected invalid portable URI {bad:?} to be rejected"
            );
            assert_eq!(warnings.len(), 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn embedded_app_icon_decodes_256x256_rgba() {
        let icon = load_app_icon().expect("assets/nautix.ico should decode cleanly");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        assert!(icon.rgba.iter().skip(3).step_by(4).any(|&a| a == 255));
        assert!(icon.rgba.iter().skip(3).step_by(4).any(|&a| a == 0));
    }

    #[test]
    fn windows_file_uri_decodes_local_localhost_and_unc_paths() {
        assert_eq!(
            decode_windows_file_uri_bytes(b"file:///C:/Users/Alice/My%20Docs").as_deref(),
            Some(r"C:\Users\Alice\My Docs")
        );
        assert_eq!(
            decode_windows_file_uri_bytes(b"file://localhost/C:/Projects/rust-fm").as_deref(),
            Some(r"C:\Projects\rust-fm")
        );
        assert_eq!(
            decode_windows_file_uri_bytes(b"file://server/share/My%20Dir").as_deref(),
            Some(r"\\server\share\My Dir")
        );
        assert_eq!(
            decode_windows_file_uri_bytes(b"file://localhostname/share/dir").as_deref(),
            Some(r"\\localhostname\share\dir")
        );
        assert_eq!(
            decode_windows_file_uri_bytes(b"file:////nas/media/photos").as_deref(),
            Some(r"\\nas\media\photos")
        );
        assert_eq!(decode_windows_file_uri_bytes(b"file://server"), None);
        assert_eq!(decode_windows_file_uri_bytes(b"file://"), None);
    }

    #[test]
    fn glow_fallback_guard_prevents_double_init() {
        assert!(should_fallback_to_glow(eframe::Renderer::Wgpu, false));
        assert!(!should_fallback_to_glow(eframe::Renderer::Wgpu, true));
        assert!(!should_fallback_to_glow(eframe::Renderer::Glow, false));
        assert!(!should_fallback_to_glow(eframe::Renderer::Glow, true));
    }

    #[test]
    fn cli_flags_unknown_options_missing_paths_and_edge_uris() {
        let dir = unique_temp_dir("cli-edges");
        assert!(platform_root_dir().is_absolute());

        let (h, w) = parse_cli_args([OsString::from("-h")], &dir);
        assert!(matches!(h, CliOutcome::Help) && w.is_empty());
        let (h2, w2) = parse_cli_args([OsString::from("--help")], &dir);
        assert!(matches!(h2, CliOutcome::Help) && w2.is_empty());
        let (v, wv) = parse_cli_args([OsString::from("-V")], &dir);
        assert!(matches!(v, CliOutcome::Version) && wv.is_empty());
        let (v2, wv2) = parse_cli_args([OsString::from("--version")], &dir);
        assert!(matches!(v2, CliOutcome::Version) && wv2.is_empty());

        let (unk, wu) = parse_cli_args(
            [OsString::from("--unknown-flag"), OsString::from("definitely-missing-entry")],
            &dir,
        );
        assert!(matches!(
            unk,
            CliOutcome::Run {
                start_dir: None,
                remote_uri: None
            }
        ));
        assert_eq!(wu.len(), 2);
        assert!(wu[0].contains("ignoring unknown option"));
        assert!(wu[1].contains("does not exist"));

        // Portable URI validator edges.
        assert!(validate_portable_uri("").is_err());
        assert!(validate_portable_uri("mtp-no-scheme").is_err());
        assert!(validate_portable_uri("mtp://").is_err());
        assert!(validate_portable_uri("mtp://bad\nuri").is_err());
        assert_eq!(
            validate_portable_uri("  mtp://Device_1/  ").unwrap(),
            "mtp://Device_1/"
        );

        // Unix & Windows file URI decoding edges.
        #[cfg(unix)]
        {
            assert_eq!(decode_file_uri_bytes(b"file://not-slash"), None);
            assert_eq!(
                decode_file_uri_bytes(b"file:///tmp/100%ZZok%20dir"),
                Some(PathBuf::from("/tmp/100%ZZok dir"))
            );
            assert_eq!(
                decode_file_uri_bytes(b"file:///tmp/raw%FFbyte"),
                Some(PathBuf::from(OsString::from_vec(b"/tmp/raw\xffbyte".to_vec())))
            );
            assert_eq!(resolve_cli_path(OsStr::new("file://badhost/x"), &dir), None);
        }
        assert_eq!(decode_windows_file_uri_bytes(b"file:///"), None);
        assert_eq!(decode_windows_file_uri_bytes(b"file:///bad%FF"), None);
        assert_eq!(
            decode_windows_file_uri_bytes(b"FILE://LOCALHOST/C:/Temp/%ZZ"),
            Some(r"C:\Temp\%ZZ".to_owned())
        );

        // Single `-` is treated as positional (not an unknown flag).
        let (_, w_dash) = parse_cli_args([OsString::from("-")], &dir);
        assert_eq!(w_dash.len(), 1);
        assert!(w_dash[0].contains("does not exist"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
