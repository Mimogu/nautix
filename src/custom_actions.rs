use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomAction {
    pub id: String,
    pub name: String,
    pub command: String,
    pub pattern: String,
    pub on_dirs: bool,
    pub on_files: bool,
}

/// Default config file path: `~/.config/rust-fm/actions.ini`.
pub fn default_actions_path() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("rust-fm").join("actions.ini"))
}

/// Starter custom actions provided when `actions.ini` does not exist yet.
pub fn default_starter_actions() -> Vec<CustomAction> {
    vec![
        CustomAction {
            id: "open-in-editor".to_string(),
            name: "Open in Code / Editor".to_string(),
            command: "code %F || xdg-open %f".to_string(),
            pattern: "*".to_string(),
            on_dirs: true,
            on_files: true,
        },
        CustomAction {
            id: "copy-sha256".to_string(),
            name: "Copy SHA-256 to Clipboard".to_string(),
            command: "sha256sum %f | awk '{print $1}' | (wl-copy 2>/dev/null || xclip -selection clipboard 2>/dev/null || xsel --clipboard --input 2>/dev/null)".to_string(),
            pattern: "*".to_string(),
            on_dirs: false,
            on_files: true,
        },
        CustomAction {
            id: "compress-video-h264".to_string(),
            name: "Compress Video (H.264)".to_string(),
            command: "ffmpeg -y -i %f -c:v libx264 -crf 23 -preset medium -c:a aac %f.h264.mp4"
                .to_string(),
            pattern: "*.mp4;*.mkv;*.webm;*.mov;*.avi".to_string(),
            on_dirs: false,
            on_files: true,
        },
    ]
}

/// Load custom actions from an INI file, returning `default_starter_actions()` if the file does not exist.
pub fn load_actions_from(path: &Path) -> Vec<CustomAction> {
    if !path.exists() {
        return default_starter_actions();
    }

    let Ok(content) = fs::read_to_string(path) else {
        return default_starter_actions();
    };

    parse_actions_ini(&content)
}

/// Save custom actions to an INI file atomically, creating parent directories if needed.
pub fn save_actions_to(path: &Path, actions: &[CustomAction]) -> Result<(), String> {
    let serialized = serialize_actions_ini(actions);
    crate::fs_ops::atomic_write_file(path, serialized.as_bytes())
        .map_err(|e| format!("Failed to write actions file {}: {e}", path.display()))
}

fn parse_actions_ini(content: &str) -> Vec<CustomAction> {
    let mut actions = Vec::new();
    let mut current: Option<CustomAction> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') && line.len() > 2 {
            if let Some(action) = current.take()
                && !action.name.is_empty()
                && !action.command.is_empty()
            {
                actions.push(action);
            }
            let id = line[1..line.len() - 1].trim().to_string();
            current = Some(CustomAction {
                id,
                name: String::new(),
                command: String::new(),
                pattern: "*".to_string(),
                on_dirs: false,
                on_files: true,
            });
            continue;
        }

        if let Some(ref mut action) = current
            && let Some((key, value)) = line.split_once('=')
        {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim();
            match key.as_str() {
                "name" => action.name = unescape_ini_value(value),
                "command" => action.command = unescape_ini_value(value),
                "pattern" => {
                    let p = unescape_ini_value(value);
                    action.pattern = if p.is_empty() { "*".to_string() } else { p };
                }
                "on_dirs" => action.on_dirs = parse_bool(value),
                "on_files" => action.on_files = parse_bool(value),
                _ => {}
            }
        }
    }

    if let Some(action) = current
        && !action.name.is_empty()
        && !action.command.is_empty()
    {
        actions.push(action);
    }

    actions
}

fn serialize_actions_ini(actions: &[CustomAction]) -> String {
    let mut out = String::from(
        "# rust-fm custom context-menu actions\n\
         # Placeholders: %f (first path), %F (all paths), %n (first filename), %d (current dir)\n\n",
    );

    for (idx, action) in actions.iter().enumerate() {
        let id = sanitize_section_id(&action.id, idx);
        out.push('[');
        out.push_str(&id);
        out.push_str("]\n");
        out.push_str("name=");
        out.push_str(&escape_ini_value(&action.name));
        out.push('\n');
        out.push_str("command=");
        out.push_str(&escape_ini_value(&action.command));
        out.push('\n');
        out.push_str("pattern=");
        out.push_str(&escape_ini_value(if action.pattern.trim().is_empty() {
            "*"
        } else {
            &action.pattern
        }));
        out.push('\n');
        out.push_str("on_dirs=");
        out.push_str(if action.on_dirs { "true" } else { "false" });
        out.push('\n');
        out.push_str("on_files=");
        out.push_str(if action.on_files { "true" } else { "false" });
        out.push_str("\n\n");
    }

    out
}

fn sanitize_section_id(id: &str, idx: usize) -> String {
    let cleaned: String = id
        .trim()
        .chars()
        .filter(|&c| c != '[' && c != ']' && c != '\n' && c != '\r')
        .collect();
    if cleaned.is_empty() {
        format!("action-{}", idx + 1)
    } else {
        cleaned
    }
}

fn escape_ini_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_ini_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn parse_bool(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

/// Check whether `action` applies to all selected `(path, is_dir)` entries.
pub fn matches_selection(action: &CustomAction, entries: &[(PathBuf, bool)]) -> bool {
    if entries.is_empty() || (!action.on_dirs && !action.on_files) {
        return false;
    }

    let patterns: Vec<&str> = action
        .pattern
        .split(';')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();

    entries.iter().all(|(path, is_dir)| {
        if *is_dir && !action.on_dirs {
            return false;
        }
        if !*is_dir && !action.on_files {
            return false;
        }

        if patterns.is_empty() || patterns.contains(&"*") {
            return true;
        }

        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());

        patterns.iter().any(|pat| glob_matches_ci(pat, &name))
    })
}

/// Case-insensitive glob matcher supporting `*` and `?` wildcards.
fn glob_matches_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s_idx) = star_idx {
            pi = s_idx + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

/// POSIX single-quote shell escaping safe for spaces, quotes, and all shell metacharacters.
pub fn shell_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Single-quote escape body (without surrounding `'...'`), safe inside an already-open single-quoted string.
fn shell_quote_inner(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out
}

fn format_placeholder_values(
    code: char,
    current_dir: &Path,
    selected: &[PathBuf],
    in_single: bool,
    in_double: bool,
) -> String {
    let quote_one = |val: &str| -> String {
        if in_single {
            shell_quote_inner(val)
        } else if in_double {
            format!("\"{}\"", shell_quote(val))
        } else {
            shell_quote(val)
        }
    };
    let quote_many = |vals: Vec<String>| -> String {
        if in_single {
            vals.iter()
                .map(|v| shell_quote_inner(v))
                .collect::<Vec<_>>()
                .join("' '")
        } else if in_double {
            let joined = vals
                .iter()
                .map(|v| shell_quote(v))
                .collect::<Vec<_>>()
                .join(" ");
            format!("\"{joined}\"")
        } else {
            vals.iter()
                .map(|v| shell_quote(v))
                .collect::<Vec<_>>()
                .join(" ")
        }
    };

    match code {
        'f' => selected
            .first()
            .map(|first| quote_one(&first.to_string_lossy()))
            .unwrap_or_default(),
        'F' => quote_many(
            selected
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        ),
        'n' => selected
            .first()
            .map(|first| {
                let name = first
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| first.to_string_lossy().into_owned());
                quote_one(&name)
            })
            .unwrap_or_default(),
        'N' => quote_many(
            selected
                .iter()
                .map(|p| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.to_string_lossy().into_owned())
                })
                .collect(),
        ),
        'd' => quote_one(&current_dir.to_string_lossy()),
        _ => String::new(),
    }
}

/// Expand `%f` (first path), `%F` (all paths), `%n` (first filename), `%N` (all filenames),
/// `%d` (current dir), and `%%` (literal `%`) in a single pass with POSIX shell quoting.
/// Surrounding matching quotes around placeholders (e.g. `"%f"`, `'%f'`) are stripped before
/// emitting single-quoted values to prevent shell command substitution injection.
pub fn expand_action_command(command: &str, current_dir: &Path, selected: &[PathBuf]) -> String {
    let mut out = String::with_capacity(command.len() + 64);
    let chars: Vec<char> = command.chars().collect();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];

        // Outside quotes, detect standalone quoted placeholders like `"%f"` or `'%F'` and
        // strip the surrounding quotes before emitting the safely single-quoted expansion.
        if !in_single
            && !in_double
            && (ch == '"' || ch == '\'')
            && i + 3 < chars.len()
            && chars[i + 1] == '%'
            && matches!(chars[i + 2], 'f' | 'F' | 'n' | 'N' | 'd')
            && chars[i + 3] == ch
        {
            out.push_str(&format_placeholder_values(
                chars[i + 2],
                current_dir,
                selected,
                false,
                false,
            ));
            i += 4;
            continue;
        }

        if ch == '\\' && !in_single && i + 1 < chars.len() {
            out.push(ch);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }

        if ch == '\'' && !in_double {
            in_single = !in_single;
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == '"' && !in_single {
            in_double = !in_double;
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == '%' && i + 1 < chars.len() {
            let next = chars[i + 1];
            match next {
                '%' => {
                    out.push('%');
                    i += 2;
                    continue;
                }
                'f' | 'F' | 'n' | 'N' | 'd' => {
                    out.push_str(&format_placeholder_values(
                        next,
                        current_dir,
                        selected,
                        in_single,
                        in_double,
                    ));
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        out.push(ch);
        i += 1;
    }

    out
}

/// Expand placeholders in `action.command` and execute it asynchronously via `sh -c`.
/// Returns `Ok(expanded_command)` on successful spawn.
pub fn expand_and_run_action(
    action: &CustomAction,
    current_dir: &Path,
    selected: &[PathBuf],
) -> Result<String, String> {
    if action.command.trim().is_empty() {
        return Err(format!("Custom action '{}' has an empty command", action.name));
    }

    let expanded = expand_action_command(&action.command, current_dir, selected);

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&expanded)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if current_dir.is_dir() {
        cmd.current_dir(current_dir);
    }

    crate::fs_ops::spawn_detached(&mut cmd)
        .map_err(|e| format!("Failed to run action '{}': {e}", action.name))?;

    Ok(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(filename: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("rust_fm_custom_actions_test_{nanos}"))
            .join(filename)
    }

    #[test]
    fn shell_quote_handles_spaces_quotes_and_metacharacters() {
        assert_eq!(shell_quote("simple.txt"), "'simple.txt'");
        assert_eq!(shell_quote("my file.txt"), "'my file.txt'");
        assert_eq!(shell_quote("don't.txt"), "'don'\\''t.txt'");
        assert_eq!(
            shell_quote("$(rm -rf /); `id` | $HOME"),
            "'$(rm -rf /); `id` | $HOME'"
        );
    }

    #[test]
    fn expand_action_command_single_pass_and_safe_escaping() {
        let dir = Path::new("/home/user/My Dir");
        let selected = vec![
            PathBuf::from("/home/user/My Dir/it's %d $(bad).png"),
            PathBuf::from("/home/user/My Dir/second file.jpg"),
        ];

        let expanded = expand_action_command("echo %f && ls %F && name=%n && cd %d && echo %%", dir, &selected);
        assert_eq!(
            expanded,
            "echo '/home/user/My Dir/it'\\''s %d $(bad).png' \
&& ls '/home/user/My Dir/it'\\''s %d $(bad).png' '/home/user/My Dir/second file.jpg' \
&& name='it'\\''s %d $(bad).png' \
&& cd '/home/user/My Dir' \
&& echo %"
        );
    }

    #[test]
    fn glob_and_selection_matching_respects_types_and_patterns() {
        let img_action = CustomAction {
            id: "img".into(),
            name: "Optimize Image".into(),
            command: "optipng %F".into(),
            pattern: "*.png;*.jpg;*.jpeg".into(),
            on_dirs: false,
            on_files: true,
        };

        assert!(matches_selection(
            &img_action,
            &[
                (PathBuf::from("/tmp/a.PNG"), false),
                (PathBuf::from("/tmp/b.jpg"), false),
            ]
        ));
        assert!(!matches_selection(
            &img_action,
            &[(PathBuf::from("/tmp/a.png"), true)]
        ));
        assert!(!matches_selection(
            &img_action,
            &[
                (PathBuf::from("/tmp/a.png"), false),
                (PathBuf::from("/tmp/notes.txt"), false),
            ]
        ));
        assert!(!matches_selection(&img_action, &[]));

        let dir_only = CustomAction {
            id: "dir".into(),
            name: "Open Terminal Here".into(),
            command: "kitty --directory %f".into(),
            pattern: "*".into(),
            on_dirs: true,
            on_files: false,
        };

        assert!(matches_selection(
            &dir_only,
            &[(PathBuf::from("/tmp/project"), true)]
        ));
        assert!(!matches_selection(
            &dir_only,
            &[(PathBuf::from("/tmp/file.txt"), false)]
        ));
    }

    #[test]
    fn actions_ini_roundtrip_preserves_all_fields() {
        let path = unique_temp_path("actions.ini");
        let actions = vec![
            CustomAction {
                id: "hash-file".into(),
                name: "Copy SHA-256".into(),
                command: "sha256sum %f | awk '{print $1}' | wl-copy".into(),
                pattern: "*".into(),
                on_dirs: false,
                on_files: true,
            },
            CustomAction {
                id: "video-h264".into(),
                name: "Compress Video (H.264)".into(),
                command: "ffmpeg -i %f -c:v libx264 -crf 23 %f.mp4".into(),
                pattern: "*.mp4;*.mkv;*.mov".into(),
                on_dirs: false,
                on_files: true,
            },
            CustomAction {
                id: "editor".into(),
                name: "Open in Editor".into(),
                command: "code --new-window %F".into(),
                pattern: "*".into(),
                on_dirs: true,
                on_files: true,
            },
        ];

        save_actions_to(&path, &actions).expect("save should succeed");
        let loaded = load_actions_from(&path);
        assert_eq!(loaded, actions);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn load_actions_from_missing_file_returns_starter_defaults() {
        let missing = unique_temp_path("does_not_exist.ini");
        let loaded = load_actions_from(&missing);
        assert!(loaded.len() >= 3);
        assert!(loaded.iter().any(|a| a.id == "open-in-editor"));
        assert!(loaded.iter().any(|a| a.id == "copy-sha256"));
        assert!(loaded.iter().any(|a| a.id == "compress-video-h264"));
    }

    #[test]
    fn expand_and_run_action_executes_safely_with_special_chars() {
        let dir = unique_temp_path("run_test");
        fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("out.txt");
        let weird_file = dir.join("a 'b' $HOME.txt");

        let action = CustomAction {
            id: "echo-test".into(),
            name: "Echo Test".into(),
            command: format!("printf '%s' %n > {}", shell_quote(&marker.to_string_lossy())),
            pattern: "*".into(),
            on_dirs: false,
            on_files: true,
        };

        let expanded = expand_and_run_action(&action, &dir, std::slice::from_ref(&weird_file))
            .expect("spawn should succeed");
        assert!(expanded.contains("'a '\\''b'\\'' $HOME.txt'"));

        // Wait briefly for the tiny sh command to finish writing the marker.
        for _ in 0..40 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }

        let written = fs::read_to_string(&marker).unwrap_or_default();
        assert_eq!(written, "a 'b' $HOME.txt");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_actions_save_reports_error_on_directory_and_readonly_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir_target = unique_temp_path("actions.ini");
        fs::create_dir_all(&dir_target).unwrap();
        let actions = default_starter_actions();
        assert!(save_actions_to(&dir_target, &actions).is_err());

        let base = dir_target.parent().unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let ro = base.join("ro");
            fs::create_dir_all(&ro).unwrap();
            let file = ro.join("actions.ini");
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(save_actions_to(&file, &actions).is_err());

            fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
            save_actions_to(&file, &actions).expect("retry should succeed");
            assert_eq!(load_actions_from(&file), actions);
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn quoted_placeholders_block_shell_injection() {
        let dir = Path::new("/tmp/$(echo DIR_PWN)");
        let malicious = vec![PathBuf::from("/tmp/$(id).txt")];

        let dbl = expand_action_command(r#"echo "%f" "%d" "%n""#, dir, &malicious);
        assert_eq!(
            dbl,
            "echo '/tmp/$(id).txt' '/tmp/$(echo DIR_PWN)' '$(id).txt'"
        );

        let sgl = expand_action_command("echo '%f' '%F'", dir, &malicious);
        assert_eq!(sgl, "echo '/tmp/$(id).txt' '/tmp/$(id).txt'");

        // Execute via real `sh -c` to prove `$(...)` is printed literally and never executed.
        let out_dbl = Command::new("sh")
            .arg("-c")
            .arg(expand_action_command(r#"printf '%s' "%f""#, dir, &malicious))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out_dbl.stdout), "/tmp/$(id).txt");

        let out_embedded = Command::new("sh")
            .arg("-c")
            .arg(expand_action_command(r#"printf '%s' "%f.mp4""#, dir, &malicious))
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out_embedded.stdout),
            "/tmp/$(id).txt.mp4"
        );
    }
}
