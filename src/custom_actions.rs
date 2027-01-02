#[cfg(windows)]
use std::ffi::OsString;
use std::fs;
use std::io;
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

/// Default config file path: `~/.config/nautix/actions.ini`.
pub fn default_actions_path() -> Option<PathBuf> {
    crate::fs_ops::app_config_dir().map(|dir| dir.join("actions.ini"))
}

/// Starter custom actions adapted to the currently detected `SystemCapabilities`
/// (selecting detected clipboard tool `wl-copy`/`xclip`/`xsel` and available editor).
pub fn default_starter_actions_for(caps: &crate::sys_caps::SystemCapabilities) -> Vec<CustomAction> {
    let editor_cmd = ["code", "codium", "zed", "kate", "gedit", "geany"]
        .into_iter()
        .find(|bin| caps.has_bin(bin))
        .map(|bin| format!("{bin} %F || xdg-open %f"))
        .unwrap_or_else(|| "code %F || xdg-open %f".to_owned());

    let clip_stage = match caps.tools.preferred_clipboard_copy_cmd(caps.is_wayland) {
        Some(cmd) => cmd.to_owned(),
        None => "(wl-copy 2>/dev/null || xclip -selection clipboard 2>/dev/null || xsel --clipboard --input 2>/dev/null)".to_owned(),
    };

    vec![
        CustomAction {
            id: "open-in-editor".to_string(),
            name: "Open in Code / Editor".to_string(),
            command: editor_cmd,
            pattern: "*".to_string(),
            on_dirs: true,
            on_files: true,
        },
        CustomAction {
            id: "copy-sha256".to_string(),
            name: "Copy SHA-256 to Clipboard".to_string(),
            command: format!("sha256sum -- %f | sed 's/^\\\\//' | awk '{{print $1}}' | {clip_stage}"),
            pattern: "*".to_string(),
            on_dirs: false,
            on_files: true,
        },
        CustomAction {
            id: "compress-video-h264".to_string(),
            name: "Compress Video (H.264)".to_string(),
            command: "ffmpeg -n -i %f -c:v libx264 -crf 23 -preset medium -c:a aac %f.h264.mp4"
                .to_string(),
            pattern: "*.mp4;*.mkv;*.webm;*.mov;*.avi".to_string(),
            on_dirs: false,
            on_files: true,
        },
    ]
}

/// Starter custom actions provided when `actions.ini` does not exist yet.
pub fn default_starter_actions() -> Vec<CustomAction> {
    default_starter_actions_for(&crate::sys_caps::current())
}

/// Load custom actions from an INI file, returning `default_starter_actions()` if the file does not exist.
/// If an existing file is unreadable or contains invalid UTF-8, preserves a backup copy (when
/// readable) and never wipes the file on load.
pub fn load_actions_from(path: &Path) -> Vec<CustomAction> {
    match fs::read(path) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(content) => parse_actions_ini(&content),
            Err(e) => {
                // Preserve unreadable/non-UTF-8 file as a `.bak` copy before falling back lossily.
                let raw = e.into_bytes();
                let _ = backup_unreadable_file(path, &raw);
                let lossy = String::from_utf8_lossy(&raw);
                let parsed = parse_actions_ini(&lossy);
                if parsed.is_empty() {
                    default_starter_actions()
                } else {
                    parsed
                }
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => default_starter_actions(),
        Err(_) => default_starter_actions(),
    }
}

fn backup_unreadable_file(path: &Path, raw: &[u8]) -> io::Result<()> {
    let mut bak = path.as_os_str().to_os_string();
    bak.push(".bak");
    let bak_path = PathBuf::from(bak);
    if bak_path.exists() {
        return Ok(());
    }
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(bak_path)?;
    io::Write::write_all(&mut f, raw)
}

/// Save custom actions to an INI file atomically, creating parent directories if needed.
/// Refuses to overwrite an existing regular file (or symlink to one) that cannot be read
/// (e.g. mode `000`) to prevent wiping unreadable user config after a fallback load.
pub fn save_actions_to(path: &Path, actions: &[CustomAction]) -> Result<(), String> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => match fs::read(path) {
            Ok(existing) => {
                if std::str::from_utf8(&existing).is_err() {
                    let _ = backup_unreadable_file(path, &existing);
                }
            }
            Err(e) => {
                return Err(format!(
                    "Refusing to overwrite unreadable actions file {}: {e}",
                    path.display()
                ));
            }
        },
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            return Err(format!(
                "Refusing to overwrite unreadable actions file {}: {e}",
                path.display()
            ));
        }
        _ => {}
    }

    let serialized = serialize_actions_ini(actions);
    crate::fs_ops::atomic_write_file(path, serialized.as_bytes())
        .map_err(|e| format!("Failed to write actions file {}: {e}", path.display()))
}

pub(crate) fn parse_actions_ini(content: &str) -> Vec<CustomAction> {
    let mut actions = Vec::new();
    let mut current: Option<CustomAction> = None;

    for raw_line in content.lines() {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }

        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Some(action) = current.take()
                && !action.name.is_empty()
                && !action.command.is_empty()
            {
                actions.push(action);
            }
            let id = trimmed[1..trimmed.len() - 1].trim().to_string();
            if id.is_empty() {
                current = None;
                continue;
            }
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
            && let Some((key, value)) = raw_line.split_once('=')
        {
            let key = key.trim().to_ascii_lowercase();
            // Do NOT `.trim()` value for `name`/`command`/`pattern` so intentional
            // leading/trailing spaces in commands or patterns are preserved on round-trip.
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
        "# nautix custom context-menu actions\n\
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

        patterns
            .iter()
            .any(|pat| crate::fs_ops::matches_glob(&name, pat))
    })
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
pub(crate) fn shell_quote_inner(s: &str) -> String {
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

/// Escape a literal value for inclusion inside a POSIX `${VAR:-...}` parameter expansion word.
pub(crate) fn shell_escape_param_word(s: &str, in_double: bool) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' | '$' | '`' | '"' | '}' => {
                out.push('\\');
                out.push(ch);
            }
            '\'' | ' ' | '\t' | '\n' | '*' | '?' | '[' | ']' | '(' | ')' | ';' | '&' | '|'
            | '<' | '>' | '#' | '~' if !in_double => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Escape `\`, `$`, `` ` ``, and `"` once for an enclosing outer double-quoted layer
/// (such as `` "`...`" `` where the outer double quotes process escapes before the inner shell).
fn escape_for_outer_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '\\' | '$' | '`' | '"' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

fn apply_outer_double_layers(mut s: String, stack: &[ShellFrame]) -> String {
    let bt_layers = stack
        .iter()
        .filter(|f| matches!(f, ShellFrame::Backtick { in_double: true }))
        .count();
    for _ in 0..bt_layers {
        s = escape_for_outer_double(&s);
    }
    s
}

/// POSIX shell quoting/substitution context frame for accurate placeholder expansion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShellFrame {
    SingleQuote,
    DoubleQuote,
    DollarParen,
    ParamExpansion { in_double: bool },
    Backtick { in_double: bool },
    BacktickEscapedDouble,
}

impl ShellFrame {
    fn is_unquoted_context(frame: Option<Self>) -> bool {
        matches!(
            frame,
            None | Some(Self::DollarParen) | Some(Self::Backtick { in_double: false })
        )
    }
}

fn format_single_literal_for_top(val: &str, top: Option<ShellFrame>) -> String {
    match top {
        None
        | Some(ShellFrame::DollarParen)
        | Some(ShellFrame::Backtick { in_double: false })
        | Some(ShellFrame::Backtick { in_double: true }) => shell_quote(val),
        Some(ShellFrame::SingleQuote) => shell_quote_inner(val),
        Some(ShellFrame::DoubleQuote) => format!("\"{}\"", shell_quote(val)),
        Some(ShellFrame::ParamExpansion { in_double }) => shell_escape_param_word(val, in_double),
        Some(ShellFrame::BacktickEscapedDouble) => escape_for_outer_double(val),
    }
}

/// Format a literal value safely for the full active POSIX shell quoting stack (string-display expansion).
pub(crate) fn format_literal_for_ctx(val: &str, stack: &[ShellFrame]) -> String {
    let inner = format_single_literal_for_top(val, stack.last().copied());
    apply_outer_double_layers(inner, stack)
}

/// Format multiple literal values safely for the full active POSIX shell quoting stack.
pub(crate) fn format_many_literals_for_ctx(vals: &[String], stack: &[ShellFrame]) -> String {
    let top = stack.last().copied();
    let inner = match top {
        None
        | Some(ShellFrame::DollarParen)
        | Some(ShellFrame::Backtick { in_double: false })
        | Some(ShellFrame::Backtick { in_double: true }) => vals
            .iter()
            .map(|v| shell_quote(v))
            .collect::<Vec<_>>()
            .join(" "),
        Some(ShellFrame::SingleQuote) => vals
            .iter()
            .map(|v| shell_quote_inner(v))
            .collect::<Vec<_>>()
            .join("' '"),
        Some(ShellFrame::DoubleQuote) => {
            let joined = vals
                .iter()
                .map(|v| shell_quote(v))
                .collect::<Vec<_>>()
                .join(" ");
            format!("\"{joined}\"")
        }
        Some(ShellFrame::ParamExpansion { in_double }) => vals
            .iter()
            .map(|v| shell_escape_param_word(v, in_double))
            .collect::<Vec<_>>()
            .join(" "),
        Some(ShellFrame::BacktickEscapedDouble) => vals
            .iter()
            .map(|v| escape_for_outer_double(v))
            .collect::<Vec<_>>()
            .join(" "),
    };
    apply_outer_double_layers(inner, stack)
}

/// Format a safe shell variable reference (e.g. `_NAUTIX_F`) for the full active POSIX context.
/// Because the untrusted path lives in an env var / positional arg rather than the script text,
/// and enclosing double-quoted backtick layers escape `$`/`"`/`\`/`` ` ``, shell metacharacters
/// can NEVER be parsed or executed by either outer or inner `sh`.
#[cfg(any(unix, test))]
pub(crate) fn format_var_ref_for_ctx(var_name: &str, stack: &[ShellFrame]) -> String {
    let inner = match stack.last().copied() {
        None
        | Some(ShellFrame::DollarParen)
        | Some(ShellFrame::Backtick { in_double: false })
        | Some(ShellFrame::Backtick { in_double: true })
        | Some(ShellFrame::ParamExpansion { in_double: false }) => {
            format!("\"${{{var_name}}}\"")
        }
        Some(ShellFrame::DoubleQuote)
        | Some(ShellFrame::ParamExpansion { in_double: true })
        | Some(ShellFrame::BacktickEscapedDouble) => format!("${{{var_name}}}"),
        Some(ShellFrame::SingleQuote) => format!("'\"${{{var_name}}}\"'"),
    };
    apply_outer_double_layers(inner, stack)
}

/// Format a list of shell variable references (or `"$@"` for positional args) for the full active context.
#[cfg(any(unix, test))]
pub(crate) fn format_many_var_refs_for_ctx(
    var_names: &[String],
    use_at_param: bool,
    stack: &[ShellFrame],
) -> String {
    if !use_at_param && var_names.is_empty() {
        return String::new();
    }
    let top = stack.last().copied();
    let inner = if use_at_param {
        match top {
            None
            | Some(ShellFrame::DollarParen)
            | Some(ShellFrame::Backtick { in_double: false })
            | Some(ShellFrame::Backtick { in_double: true })
            | Some(ShellFrame::ParamExpansion { in_double: false }) => "\"$@\"".to_owned(),
            Some(ShellFrame::DoubleQuote)
            | Some(ShellFrame::ParamExpansion { in_double: true })
            | Some(ShellFrame::BacktickEscapedDouble) => "$*".to_owned(),
            Some(ShellFrame::SingleQuote) => "'\"$@\"'".to_owned(),
        }
    } else {
        match top {
            None
            | Some(ShellFrame::DollarParen)
            | Some(ShellFrame::Backtick { in_double: false })
            | Some(ShellFrame::Backtick { in_double: true })
            | Some(ShellFrame::ParamExpansion { in_double: false }) => var_names
                .iter()
                .map(|v| format!("\"${{{v}}}\""))
                .collect::<Vec<_>>()
                .join(" "),
            Some(ShellFrame::DoubleQuote)
            | Some(ShellFrame::ParamExpansion { in_double: true })
            | Some(ShellFrame::BacktickEscapedDouble) => var_names
                .iter()
                .map(|v| format!("${{{v}}}"))
                .collect::<Vec<_>>()
                .join(" "),
            Some(ShellFrame::SingleQuote) => {
                let inner = var_names
                    .iter()
                    .map(|v| format!("\"${{{v}}}\""))
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("'{inner}'")
            }
        }
    };
    apply_outer_double_layers(inner, stack)
}

/// Single-pass POSIX shell-aware placeholder expander shared by `custom_actions` and `open_with`.
///
/// Tracks nested `'...'`, `"..."`, `$(...)`, `${...}`, and `` `...` `` (including double-quoted
/// backticks with `\"`) and exposes the full active quoting stack to `emit_placeholder`.
pub(crate) fn expand_shell_template<F>(
    template: &str,
    supported_codes: &[char],
    mut emit_placeholder: F,
) -> (String, bool)
where
    F: FnMut(char, &[ShellFrame]) -> String,
{
    let mut out = String::with_capacity(template.len() + 64);
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    let mut stack: Vec<ShellFrame> = Vec::new();
    let mut used_placeholder = false;

    while i < chars.len() {
        let ch = chars[i];
        let top = stack.last().copied();

        // In unquoted word positions (including inside `$(...)`), strip standalone matching
        // quotes around a single placeholder like `"%f"` or `'%F'` before emitting it cleanly.
        if ShellFrame::is_unquoted_context(top)
            && (ch == '"' || ch == '\'')
            && i + 3 < chars.len()
            && chars[i + 1] == '%'
            && supported_codes.contains(&chars[i + 2])
            && chars[i + 3] == ch
        {
            used_placeholder = true;
            out.push_str(&emit_placeholder(chars[i + 2], &stack));
            i += 4;
            continue;
        }

        // Inside double-quoted backticks, strip standalone `\"%f\"` or `'%f'` as well.
        if top == Some(ShellFrame::Backtick { in_double: true }) {
            if ch == '\\'
                && i + 5 < chars.len()
                && chars[i + 1] == '"'
                && chars[i + 2] == '%'
                && supported_codes.contains(&chars[i + 3])
                && chars[i + 4] == '\\'
                && chars[i + 5] == '"'
            {
                used_placeholder = true;
                out.push_str(&emit_placeholder(chars[i + 3], &stack));
                i += 6;
                continue;
            }
            if ch == '\''
                && i + 3 < chars.len()
                && chars[i + 1] == '%'
                && supported_codes.contains(&chars[i + 2])
                && chars[i + 3] == '\''
            {
                used_placeholder = true;
                out.push_str(&emit_placeholder(chars[i + 2], &stack));
                i += 4;
                continue;
            }
        }

        // Placeholder expansion (valid in every quoting context).
        if ch == '%' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if next == '%' {
                out.push('%');
                i += 2;
                continue;
            }
            if supported_codes.contains(&next) {
                used_placeholder = true;
                out.push_str(&emit_placeholder(next, &stack));
                i += 2;
                continue;
            }
        }

        // Update POSIX quote / substitution stack.
        match top {
            Some(ShellFrame::SingleQuote) => {
                if ch == '\'' {
                    stack.pop();
                }
                out.push(ch);
                i += 1;
            }
            Some(ShellFrame::DoubleQuote) => {
                if ch == '\\' && i + 1 < chars.len() {
                    out.push(ch);
                    out.push(chars[i + 1]);
                    i += 2;
                } else if ch == '"' {
                    stack.pop();
                    out.push(ch);
                    i += 1;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                    stack.push(ShellFrame::DollarParen);
                    out.push('$');
                    out.push('(');
                    i += 2;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    stack.push(ShellFrame::ParamExpansion { in_double: true });
                    out.push('$');
                    out.push('{');
                    i += 2;
                } else if ch == '`' {
                    stack.push(ShellFrame::Backtick { in_double: true });
                    out.push(ch);
                    i += 1;
                } else {
                    out.push(ch);
                    i += 1;
                }
            }
            Some(ShellFrame::Backtick { in_double: true }) => {
                if ch == '\\' && i + 1 < chars.len() {
                    let next = chars[i + 1];
                    out.push(ch);
                    out.push(next);
                    if next == '"' {
                        stack.push(ShellFrame::BacktickEscapedDouble);
                    }
                    i += 2;
                } else if ch == '`' {
                    stack.pop();
                    out.push(ch);
                    i += 1;
                } else if ch == '\'' {
                    stack.push(ShellFrame::SingleQuote);
                    out.push(ch);
                    i += 1;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                    stack.push(ShellFrame::DollarParen);
                    out.push('$');
                    out.push('(');
                    i += 2;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    stack.push(ShellFrame::ParamExpansion { in_double: false });
                    out.push('$');
                    out.push('{');
                    i += 2;
                } else {
                    out.push(ch);
                    i += 1;
                }
            }
            Some(ShellFrame::BacktickEscapedDouble) => {
                if ch == '\\' && i + 1 < chars.len() {
                    let next = chars[i + 1];
                    out.push(ch);
                    out.push(next);
                    if next == '"' {
                        stack.pop();
                    }
                    i += 2;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                    stack.push(ShellFrame::DollarParen);
                    out.push('$');
                    out.push('(');
                    i += 2;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    stack.push(ShellFrame::ParamExpansion { in_double: true });
                    out.push('$');
                    out.push('{');
                    i += 2;
                } else if ch == '`' {
                    // Malformed unclosed `\"` before closing backtick: unwind both frames.
                    stack.pop();
                    if stack.last() == Some(&ShellFrame::Backtick { in_double: true }) {
                        stack.pop();
                    }
                    out.push(ch);
                    i += 1;
                } else {
                    out.push(ch);
                    i += 1;
                }
            }
            Some(ShellFrame::ParamExpansion { in_double }) => {
                if ch == '\\' && i + 1 < chars.len() {
                    out.push(ch);
                    out.push(chars[i + 1]);
                    i += 2;
                } else if ch == '}' {
                    stack.pop();
                    out.push(ch);
                    i += 1;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                    stack.push(ShellFrame::DollarParen);
                    out.push('$');
                    out.push('(');
                    i += 2;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    stack.push(ShellFrame::ParamExpansion { in_double });
                    out.push('$');
                    out.push('{');
                    i += 2;
                } else if ch == '`' {
                    stack.push(ShellFrame::Backtick { in_double });
                    out.push(ch);
                    i += 1;
                } else if ch == '\'' && !in_double {
                    stack.push(ShellFrame::SingleQuote);
                    out.push(ch);
                    i += 1;
                } else if ch == '"' && !in_double {
                    stack.push(ShellFrame::DoubleQuote);
                    out.push(ch);
                    i += 1;
                } else {
                    out.push(ch);
                    i += 1;
                }
            }
            None | Some(ShellFrame::DollarParen) | Some(ShellFrame::Backtick { in_double: false }) => {
                if ch == '\\' && i + 1 < chars.len() {
                    out.push(ch);
                    out.push(chars[i + 1]);
                    i += 2;
                } else if ch == '\'' {
                    stack.push(ShellFrame::SingleQuote);
                    out.push(ch);
                    i += 1;
                } else if ch == '"' {
                    stack.push(ShellFrame::DoubleQuote);
                    out.push(ch);
                    i += 1;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '(' {
                    stack.push(ShellFrame::DollarParen);
                    out.push('$');
                    out.push('(');
                    i += 2;
                } else if ch == '$' && i + 1 < chars.len() && chars[i + 1] == '{' {
                    stack.push(ShellFrame::ParamExpansion { in_double: false });
                    out.push('$');
                    out.push('{');
                    i += 2;
                } else if ch == '`' {
                    if top == Some(ShellFrame::Backtick { in_double: false }) {
                        stack.pop();
                    } else {
                        stack.push(ShellFrame::Backtick { in_double: false });
                    }
                    out.push(ch);
                    i += 1;
                } else if ch == '(' && top == Some(ShellFrame::DollarParen) {
                    stack.push(ShellFrame::DollarParen);
                    out.push(ch);
                    i += 1;
                } else if ch == ')' && top == Some(ShellFrame::DollarParen) {
                    stack.pop();
                    out.push(ch);
                    i += 1;
                } else {
                    out.push(ch);
                    i += 1;
                }
            }
        }
    }

    (out, used_placeholder)
}

/// Expand `%f` (first path), `%F` (all paths), `%n` (first filename), `%N` (all filenames),
/// `%d` (current dir), and `%%` (literal `%`) in a single pass with POSIX shell quoting.
/// Tracks nested quotes, `$(...)`, `${...}`, and `` `...` `` to block command injection.
pub fn expand_action_command(command: &str, current_dir: &Path, selected: &[PathBuf]) -> String {
    let (expanded, _) = expand_shell_template(command, &['f', 'F', 'n', 'N', 'd'], |code, ctx| {
        match code {
            'f' => selected
                .first()
                .map(|first| format_literal_for_ctx(&first.to_string_lossy(), ctx))
                .unwrap_or_default(),
            'F' => {
                let vals: Vec<String> = selected
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect();
                format_many_literals_for_ctx(&vals, ctx)
            }
            'n' => selected
                .first()
                .map(|first| {
                    let name = first
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| first.to_string_lossy().into_owned());
                    format_literal_for_ctx(&name, ctx)
                })
                .unwrap_or_default(),
            'N' => {
                let vals: Vec<String> = selected
                    .iter()
                    .map(|p| {
                        p.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.to_string_lossy().into_owned())
                    })
                    .collect();
                format_many_literals_for_ctx(&vals, ctx)
            }
            'd' => format_literal_for_ctx(&current_dir.to_string_lossy(), ctx),
            _ => String::new(),
        }
    });
    expanded
}

/// Build an injection-proof `sh -c` `Command` that passes only the selected paths/names/dir
/// actually referenced by placeholders via positional arguments (`"$@"`) and `OsString`
/// environment variables (avoiding `E2BIG` on large selections).
#[cfg(any(unix, test))]
fn build_action_sh_command(command: &str, current_dir: &Path, selected: &[PathBuf]) -> Command {
    let has_first = !selected.is_empty();
    let mut used_f = false;
    let mut used_big_f = false;
    let mut used_n = false;
    let mut used_big_n = false;
    let mut used_d = false;

    let (script, _) = expand_shell_template(command, &['f', 'F', 'n', 'N', 'd'], |code, stack| {
        match code {
            'f' => {
                if has_first {
                    used_f = true;
                    format_var_ref_for_ctx("_NAUTIX_F", stack)
                } else {
                    String::new()
                }
            }
            'F' => {
                if has_first {
                    used_big_f = true;
                    format_many_var_refs_for_ctx(&[], true, stack)
                } else {
                    String::new()
                }
            }
            'n' => {
                if has_first {
                    used_n = true;
                    format_var_ref_for_ctx("_NAUTIX_N", stack)
                } else {
                    String::new()
                }
            }
            'N' => {
                if has_first {
                    used_big_n = true;
                    let name_vars: Vec<String> =
                        (0..selected.len()).map(|i| format!("_NAUTIX_N_{i}")).collect();
                    format_many_var_refs_for_ctx(&name_vars, false, stack)
                } else {
                    String::new()
                }
            }
            'd' => {
                used_d = true;
                format_var_ref_for_ctx("_NAUTIX_D", stack)
            }
            _ => String::new(),
        }
    });

    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(&script).arg("nautix-action");
    if used_big_f {
        cmd.args(selected);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if used_f && let Some(first) = selected.first() {
        cmd.env("_NAUTIX_F", first.as_os_str());
    }
    if used_n && let Some(first) = selected.first() {
        let first_name = first.file_name().unwrap_or_else(|| first.as_os_str());
        cmd.env("_NAUTIX_N", first_name);
    }
    if used_d {
        cmd.env("_NAUTIX_D", current_dir.as_os_str());
    }
    if used_big_n {
        for (idx, path) in selected.iter().enumerate() {
            let name = path.file_name().unwrap_or_else(|| path.as_os_str());
            cmd.env(format!("_NAUTIX_N_{idx}"), name);
        }
    }
    if current_dir.is_dir() {
        cmd.current_dir(current_dir);
    }
    cmd
}

#[cfg(any(windows, test))]
pub(crate) fn expand_windows_cmd_template<F>(
    template: &str,
    supported_codes: &[char],
    mut emit_placeholder: F,
) -> (String, bool)
where
    F: FnMut(char) -> String,
{
    let mut out = String::with_capacity(template.len() + 32);
    let chars: Vec<char> = template.chars().collect();
    let mut i = 0usize;
    let mut used = false;

    while i < chars.len() {
        let ch = chars[i];
        if (ch == '"' || ch == '\'')
            && i + 3 < chars.len()
            && chars[i + 1] == '%'
            && supported_codes.contains(&chars[i + 2])
            && chars[i + 3] == ch
        {
            used = true;
            out.push_str(&emit_placeholder(chars[i + 2]));
            i += 4;
            continue;
        }
        if ch == '%' && i + 1 < chars.len() {
            let next = chars[i + 1];
            if next == '%' {
                out.push('%');
                i += 2;
                continue;
            }
            if supported_codes.contains(&next) {
                used = true;
                out.push_str(&emit_placeholder(next));
                i += 2;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }

    (out, used)
}

#[cfg(any(windows, test))]
type WindowsActionScript = (String, Vec<(String, usize, bool)>, bool, bool, bool);

#[cfg(any(windows, test))]
fn format_windows_action_script(command: &str, selected_len: usize) -> WindowsActionScript {
    // Returns (script, indexed_vars(name, idx, is_name_only), used_f, used_n, used_d)
    let has_first = selected_len > 0;
    let mut used_f = false;
    let mut used_n = false;
    let mut used_d = false;
    let mut indexed = Vec::new();
    let (script, _) =
        expand_windows_cmd_template(command, &['f', 'F', 'n', 'N', 'd'], |code| match code {
            'f' if has_first => {
                used_f = true;
                "\"%_NAUTIX_F%\"".to_owned()
            }
            'F' if has_first => (0..selected_len)
                .map(|i| {
                    let var = format!("_NAUTIX_F_{i}");
                    indexed.push((var.clone(), i, false));
                    format!("\"%{var}%\"")
                })
                .collect::<Vec<_>>()
                .join(" "),
            'n' if has_first => {
                used_n = true;
                "\"%_NAUTIX_N%\"".to_owned()
            }
            'N' if has_first => (0..selected_len)
                .map(|i| {
                    let var = format!("_NAUTIX_N_{i}");
                    indexed.push((var.clone(), i, true));
                    format!("\"%{var}%\"")
                })
                .collect::<Vec<_>>()
                .join(" "),
            'd' => {
                used_d = true;
                "\"%_NAUTIX_D%\"".to_owned()
            }
            _ => String::new(),
        });
    (script, indexed, used_f, used_n, used_d)
}

#[cfg(windows)]
fn build_action_windows_command(
    command: &str,
    current_dir: &Path,
    selected: &[PathBuf],
) -> Command {
    use std::os::windows::process::CommandExt;

    let (script, indexed, used_f, used_n, used_d) =
        format_windows_action_script(command, selected.len());
    let comspec = std::env::var_os("ComSpec")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| OsString::from("cmd.exe"));
    let mut cmd = Command::new(comspec);
    cmd.raw_arg(format!("/S /C \"{script}\""))
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if used_f && let Some(first) = selected.first() {
        cmd.env("_NAUTIX_F", first.as_os_str());
    }
    if used_n && let Some(first) = selected.first() {
        let name = first.file_name().unwrap_or_else(|| first.as_os_str());
        cmd.env("_NAUTIX_N", name);
    }
    if used_d {
        cmd.env("_NAUTIX_D", current_dir.as_os_str());
    }
    for (var, idx, name_only) in indexed {
        if let Some(p) = selected.get(idx) {
            let val = if name_only {
                p.file_name().unwrap_or_else(|| p.as_os_str())
            } else {
                p.as_os_str()
            };
            cmd.env(var, val);
        }
    }
    if current_dir.is_dir() {
        cmd.current_dir(current_dir);
    }
    cmd
}

/// Expand placeholders in `action.command` and execute it asynchronously via `sh -c` on Unix
/// (or `%ComSpec% /S /C` on Windows) using positional arguments and environment variables.
/// Returns `Ok(expanded_command)` (display preview) on successful spawn.
pub fn expand_and_run_action(
    action: &CustomAction,
    current_dir: &Path,
    selected: &[PathBuf],
) -> Result<String, String> {
    if action.command.trim().is_empty() {
        return Err(format!("Custom action '{}' has an empty command", action.name));
    }

    let expanded_preview = expand_action_command(&action.command, current_dir, selected);
    #[cfg(windows)]
    let mut cmd = build_action_windows_command(&action.command, current_dir, selected);
    #[cfg(not(windows))]
    let mut cmd = build_action_sh_command(&action.command, current_dir, selected);

    crate::fs_ops::spawn_detached(&mut cmd)
        .map_err(|e| format!("Failed to run action '{}': {e}", action.name))?;

    Ok(expanded_preview)
}

fn is_shell_builtin(word: &str) -> bool {
    matches!(
        word,
        "cd" | "echo"
            | "printf"
            | "test"
            | "["
            | "[["
            | "true"
            | "false"
            | "export"
            | "unset"
            | "set"
            | "read"
            | "exit"
            | "return"
            | "shift"
            | "eval"
            | "exec"
            | "command"
            | "builtin"
            | "type"
            | "pwd"
            | "umask"
            | "wait"
            | "kill"
            | "trap"
            | "local"
            | ":"
            | "."
            | "source"
            | "if"
            | "then"
            | "else"
            | "elif"
            | "fi"
            | "for"
            | "in"
            | "do"
            | "done"
            | "while"
            | "until"
            | "case"
            | "esac"
            | "{"
            | "}"
            | "!"
    )
}

fn is_env_assignment(word: &str) -> bool {
    let Some((lhs, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = lhs.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn split_shell_top_level(input: &str, sep: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut paren_depth = 0usize;

    while i < input.len() {
        let rest = &input[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            current.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if ch == '\\' {
            current.push(ch);
            i += ch.len_utf8();
            if let Some(next_ch) = input[i..].chars().next() {
                current.push(next_ch);
                i += next_ch.len_utf8();
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            }
            current.push(ch);
            i += ch.len_utf8();
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                current.push('\'');
                i += 1;
            }
            '"' => {
                in_double = true;
                current.push('"');
                i += 1;
            }
            '(' => {
                paren_depth += 1;
                current.push('(');
                i += 1;
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(')');
                i += 1;
            }
            _ if paren_depth == 0 && rest.starts_with(sep) => {
                // Ensure `|` does not match `||` and `&` does not match `&&`.
                if sep == "|" && rest.starts_with("||") {
                    current.push_str("||");
                    i += 2;
                    continue;
                }
                if sep == "&" && rest.starts_with("&&") {
                    current.push_str("&&");
                    i += 2;
                    continue;
                }
                parts.push(std::mem::take(&mut current));
                i += sep.len();
            }
            _ => {
                current.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    if !current.trim().is_empty() {
        parts.push(current);
    }
    parts
}

fn split_shell_seq(input: &str) -> Vec<String> {
    // Split on top-level `&&`, `;`, and `\n`.
    let mut out = Vec::new();
    for a in split_shell_top_level(input, "&&") {
        for b in split_shell_top_level(&a, ";") {
            for c in split_shell_top_level(&b, "\n") {
                let t = c.trim();
                if !t.is_empty() {
                    out.push(t.to_owned());
                }
            }
        }
    }
    out
}

fn first_shell_words(segment: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_tok = false;

    for ch in segment.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_tok = true;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            has_tok = true;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            has_tok = true;
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                has_tok = true;
            }
            '\'' => {
                in_single = true;
                has_tok = true;
            }
            '"' => {
                in_double = true;
                has_tok = true;
            }
            c if c.is_whitespace() => {
                if has_tok {
                    words.push(std::mem::take(&mut current));
                    has_tok = false;
                }
            }
            c => {
                current.push(c);
                has_tok = true;
            }
        }
    }
    if has_tok {
        words.push(current);
    }
    words
}

fn extract_primary_bin(simple_cmd: &str) -> Option<String> {
    let words = first_shell_words(simple_cmd);
    let mut idx = 0usize;
    let mut skip_next = false;

    while idx < words.len() {
        let w = words[idx].as_str();
        idx += 1;
        if skip_next {
            skip_next = false;
            continue;
        }
        if w.is_empty() {
            continue;
        }
        // Skip redirections like `2>/dev/null`, `>/tmp/out`, `> out`, `< in`.
        if matches!(w, ">" | ">>" | "<" | "2>" | "2>>" | "&>" | "1>") {
            skip_next = true;
            continue;
        }
        if w.starts_with('>')
            || w.starts_with('<')
            || w.contains(">/dev/")
            || w.starts_with("2>")
            || w.starts_with("1>")
            || w.starts_with("&>")
        {
            continue;
        }
        if is_env_assignment(w) {
            continue;
        }
        // Unwrap `env [flags] [VAR=VAL ...] <cmd>` or `command`/`nohup`/`exec` wrappers.
        if w == "env" {
            while idx < words.len() {
                let next = words[idx].as_str();
                if next == "--" {
                    idx += 1;
                    break;
                }
                if matches!(
                    next,
                    "-u" | "--unset" | "-C" | "--chdir" | "-S" | "--split-string"
                ) {
                    idx = (idx + 2).min(words.len());
                    continue;
                }
                if next.starts_with('-') || is_env_assignment(next) {
                    idx += 1;
                    continue;
                }
                break;
            }
            continue;
        }
        if matches!(w, "command" | "nohup" | "exec" | "!") {
            continue;
        }
        if is_shell_builtin(w) || w.starts_with('$') || w.starts_with('%') {
            return None;
        }
        return Some(w.to_owned());
    }
    None
}

fn push_unique_missing(dst: &mut Vec<String>, items: Vec<String>) {
    for item in items {
        if !dst.contains(&item) {
            dst.push(item);
        }
    }
}

fn check_shell_expr(
    expr: &str,
    caps: &crate::sys_caps::SystemCapabilities,
) -> Result<(), Vec<String>> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    let mut missing = Vec::new();
    for seq_part in split_shell_seq(trimmed) {
        let or_branches = split_shell_top_level(&seq_part, "||");
        if or_branches.is_empty() {
            continue;
        }
        let mut branch_ok = false;
        let mut branch_missing = Vec::new();

        for branch in &or_branches {
            let stages = split_shell_top_level(branch, "|");
            let mut stage_missing = Vec::new();
            for stage in stages {
                let st = stage.trim();
                if st.is_empty() {
                    continue;
                }
                if st.starts_with('(') && st.ends_with(')') && st.len() >= 2 {
                    if let Err(sub_missing) = check_shell_expr(&st[1..st.len() - 1], caps) {
                        push_unique_missing(&mut stage_missing, sub_missing);
                    }
                } else if let Some(bin) = extract_primary_bin(st)
                    && !caps.has_bin(&bin)
                {
                    push_unique_missing(&mut stage_missing, vec![bin]);
                }
            }
            if stage_missing.is_empty() {
                branch_ok = true;
                break;
            }
            push_unique_missing(&mut branch_missing, stage_missing);
        }

        if !branch_ok {
            push_unique_missing(&mut missing, branch_missing);
        }
    }

    if missing.is_empty() {
        Ok(())
    } else {
        Err(missing)
    }
}

/// Checks whether the required executables in `action.command` are installed in `caps`.
/// Understands `||` alternatives, `|` pipelines, `&&`/`;` chains, `( ... )` subshells, and `env` prefixes.
/// Returns `Ok(())` if runnable, or `Err(missing_bins)` listing missing executables.
pub fn check_action_availability(
    action: &CustomAction,
    caps: &crate::sys_caps::SystemCapabilities,
) -> Result<(), Vec<String>> {
    check_shell_expr(&action.command, caps)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(filename: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("nautix_custom_actions_test_{nanos}"))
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

        let expanded = expand_action_command(
            "echo %f && ls %F && name=%n && cd %d && echo %%",
            dir,
            &selected,
        );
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
    fn actions_ini_roundtrip_preserves_all_fields_and_spaces() {
        let path = unique_temp_path("actions.ini");
        let actions = vec![
            CustomAction {
                id: "hash-file".into(),
                name: "Copy SHA-256 ".into(),
                command: "sha256sum -- %f | awk '{print $1}' | wl-copy ".into(),
                pattern: "*".into(),
                on_dirs: false,
                on_files: true,
            },
            CustomAction {
                id: "video-h264".into(),
                name: "Compress Video (H.264)".into(),
                command: "ffmpeg -n -i %f -c:v libx264 -crf 23 %f.mp4".into(),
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
    fn unreadable_actions_ini_is_not_silently_wiped_on_save() {
        use std::os::unix::fs::PermissionsExt;

        let path = unique_temp_path("unreadable.ini");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"[custom]\nname=Keep\ncommand=true\n").unwrap();

        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(fs::read(&path).is_err());
            assert!(
                save_actions_to(&path, &default_starter_actions()).is_err(),
                "must refuse to overwrite unreadable existing actions.ini"
            );
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            let preserved = fs::read_to_string(&path).unwrap();
            assert!(preserved.contains("name=Keep"));
        }

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn starter_actions_use_safe_ffmpeg_no_overwrite_and_sha256_double_dash() {
        let starters = default_starter_actions();
        let sha = starters.iter().find(|a| a.id == "copy-sha256").unwrap();
        assert!(
            sha.command.contains("sha256sum -- %f"),
            "copy-sha256 must pass `--` before `%f`: {}",
            sha.command
        );
        let vid = starters
            .iter()
            .find(|a| a.id == "compress-video-h264")
            .unwrap();
        assert!(
            vid.command.contains("ffmpeg -n ") && !vid.command.contains("ffmpeg -y "),
            "compress-video-h264 must not silently overwrite with -y: {}",
            vid.command
        );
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
    fn quoted_placeholders_and_double_quoted_substitutions_block_shell_injection() {
        let dir = Path::new("/tmp/$(echo DIR_PWN)");
        let malicious = vec![PathBuf::from("/tmp/$(id).txt")];

        let dbl = expand_action_command(r#"echo "%f" "%d" "%n""#, dir, &malicious);
        assert_eq!(
            dbl,
            "echo '/tmp/$(id).txt' '/tmp/$(echo DIR_PWN)' '$(id).txt'"
        );

        let sgl = expand_action_command("echo '%f' '%F'", dir, &malicious);
        assert_eq!(sgl, "echo '/tmp/$(id).txt' '/tmp/$(id).txt'");

        // Test ALL double-quoted substitution injection vectors via BOTH `expand_action_command`
        // AND `build_action_sh_command` executed by real `/bin/sh`!
        let cases: &[(&str, &str)] = &[
            (r#"printf '%s' "%f""#, "/tmp/$(id).txt"),
            (r#"printf '%s' "%f.mp4""#, "/tmp/$(id).txt.mp4"),
            (r#"out="$(dirname %f)/out.mp4"; printf '%s' "$out""#, "/tmp/out.mp4"),
            (r#"printf '%s' "$(basename %f)""#, "$(id).txt"),
            (r#"printf '%s' "$(basename "%f")""#, "$(id).txt"),
            (r#"printf '%s' "${UNSET_VAR:-%f}""#, "/tmp/$(id).txt"),
            ("printf '%s' \"`basename %f`\"", "$(id).txt"),
        ];

        for &(template, expected) in cases {
            // 1. String-expanded form must never execute $(id).
            let expanded = expand_action_command(template, dir, &malicious);
            let out_str = Command::new("sh")
                .arg("-c")
                .arg(&expanded)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out_str.stdout),
                expected,
                "expand_action_command failed for template `{template}` -> `{expanded}`"
            );

            // 2. Positional/env execution form must never execute $(id).
            let mut cmd = build_action_sh_command(template, dir, &malicious);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out_exec = cmd.output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out_exec.stdout),
                expected,
                "build_action_sh_command failed for template `{template}`"
            );
        }

        // Also test backticks + $VAR + quotes + braces inside filename via execution path.
        let nasty = vec![PathBuf::from("/tmp/$(touch pwn)`id`$HOME'\"}a.txt")];
        for &(template, expected) in &[
            (r#"printf '%s' "$(basename %f)""#, "$(touch pwn)`id`$HOME'\"}a.txt"),
            (r#"printf '%s' "${UNSET_VAR:-%f}""#, "/tmp/$(touch pwn)`id`$HOME'\"}a.txt"),
            ("printf '%s' \"`basename %f`\"", "$(touch pwn)`id`$HOME'\"}a.txt"),
        ] {
            let mut cmd = build_action_sh_command(template, dir, &nasty);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = cmd.output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                expected,
                "nasty payload failed for `{template}`"
            );
        }
    }

    #[test]
    fn check_action_availability_handles_or_pipe_env_subshell_and_missing_bins() {
        let mut caps = crate::sys_caps::SystemCapabilities::default();
        for b in ["sha256sum", "sed", "awk", "xclip", "xdg-open"] {
            caps.path_bins.insert(b.to_owned());
        }
        caps.tools.xclip = Some(PathBuf::from("/usr/bin/xclip"));

        let make = |cmd: &str| CustomAction {
            id: "t".into(),
            name: "T".into(),
            command: cmd.into(),
            pattern: "*".into(),
            on_dirs: true,
            on_files: true,
        };

        // `||` passes if ANY alternative exists (`code` missing, `xdg-open` present).
        assert_eq!(
            check_action_availability(&make("code %F || xdg-open %f"), &caps),
            Ok(())
        );
        // Pipeline with grouped `(wl-copy || xclip || xsel)` passes when `xclip` exists!
        assert_eq!(
            check_action_availability(
                &make("sha256sum -- %f | sed 's/^\\\\//' | awk '{print $1}' | (wl-copy 2>/dev/null || xclip -selection clipboard 2>/dev/null || xsel --clipboard --input 2>/dev/null)"),
                &caps
            ),
            Ok(())
        );
        // `env` + variable prefix extracts true binary.
        assert_eq!(
            check_action_availability(&make("FOO=1 env BAR=2 xdg-open %f"), &caps),
            Ok(())
        );
        assert_eq!(
            check_action_availability(&make("FOO=1 env -i missing_tool %f"), &caps),
            Err(vec!["missing_tool".to_owned()])
        );
        // Missing `ffmpeg` reported clearly.
        assert_eq!(
            check_action_availability(&make("ffmpeg -n -i %f out.mp4"), &caps),
            Err(vec!["ffmpeg".to_owned()])
        );
        // Pipeline where one stage is missing fails.
        assert_eq!(
            check_action_availability(&make("sha256sum -- %f | nonexistent_pipe"), &caps),
            Err(vec!["nonexistent_pipe".to_owned()])
        );
        // Starter actions adapt clipboard command to detected tool (`xclip`).
        let starters = default_starter_actions_for(&caps);
        let sha = starters.iter().find(|a| a.id == "copy-sha256").unwrap();
        assert!(sha.command.contains("xclip -selection clipboard"));
        assert_eq!(check_action_availability(sha, &caps), Ok(()));
    }

    #[test]
    fn split_shell_top_level_preserves_utf8_characters() {
        let cmd = "xdg-open '/home/用户/résumé — naïve.pdf' || xclip -selection clipboard";
        let parts = split_shell_top_level(cmd, "||");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].trim(), "xdg-open '/home/用户/résumé — naïve.pdf'");
        assert_eq!(parts[1].trim(), "xclip -selection clipboard");

        let mut caps = crate::sys_caps::SystemCapabilities::default();
        caps.path_bins.insert("xdg-open".to_owned());
        let act = CustomAction {
            id: "utf8".to_owned(),
            name: "UTF-8 Action".to_owned(),
            command: cmd.to_owned(),
            pattern: "*".to_owned(),
            on_dirs: true,
            on_files: true,
        };
        assert_eq!(check_action_availability(&act, &caps), Ok(()));
    }

    #[test]
    fn nested_backtick_single_quote_and_dollar_paren_block_injection() {
        let dir = Path::new("/tmp");
        let nasty = vec![PathBuf::from("/tmp/$(echo PWNED)`echo PWN2`'\"}end.txt")];
        let expected_full = "/tmp/$(echo PWNED)`echo PWN2`'\"}end.txt";
        let expected_base = "$(echo PWNED)`echo PWN2`'\"}end.txt";

        for &(tpl, expected) in &[
            ("printf '%s' \"`printf '%s' '%f'`\"", expected_full),
            ("printf '%s' \"`printf '%s' %f`\"", expected_full),
            ("printf '%s' \"`printf '%s' \\\"$(basename %f)\\\"`\"", expected_base),
            ("printf '%s' \"`printf '%s' \\\"$(printf '%s' '%f')\\\"`\"", expected_full),
        ] {
            let expanded = expand_action_command(tpl, dir, &nasty);
            let out_str = Command::new("sh")
                .arg("-c")
                .arg(&expanded)
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out_str.stdout),
                expected,
                "expand_action_command injection in `{tpl}` -> `{expanded}`"
            );

            let mut cmd = build_action_sh_command(tpl, dir, &nasty);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out_exec = cmd.output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out_exec.stdout),
                expected,
                "build_action_sh_command injection in `{tpl}`"
            );
        }
    }

    #[test]
    fn empty_ini_section_does_not_overwrite_previous_action_and_symlink_save_refuses_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let ini = "\
[first]
name=First
command=echo first
[]
name=ShouldIgnore
command=echo evil
[second]
name=Second
command=echo second
";
        let parsed = parse_actions_ini(ini);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "First");
        assert_eq!(parsed[0].command, "echo first");
        assert_eq!(parsed[1].name, "Second");

        let dir = unique_temp_path("symlink_guard").parent().unwrap().to_path_buf();
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.ini");
        let link = dir.join("actions.ini");
        fs::write(&target, b"[keep]\nname=Keep\ncommand=true\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(
                save_actions_to(&link, &default_starter_actions()).is_err(),
                "must refuse to replace symlink pointing to unreadable actions file"
            );
            fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(fs::read_to_string(&target).unwrap().contains("name=Keep"));
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_action_sh_command_trims_unused_env_and_args() {
        let dir = Path::new("/tmp");
        let selected = vec![PathBuf::from("/tmp/a.txt"), PathBuf::from("/tmp/b.txt")];
        let cmd_none = build_action_sh_command("echo hi", dir, &selected);
        assert!(cmd_none.get_envs().count() == 0);
        assert_eq!(cmd_none.get_args().count(), 3); // -c, script, $0

        let cmd_d = build_action_sh_command("ls %d", dir, &selected);
        let keys: Vec<_> = cmd_d.get_envs().map(|(k, _)| k.to_string_lossy().into_owned()).collect();
        assert_eq!(keys, vec!["_NAUTIX_D"]);
        assert_eq!(cmd_d.get_args().count(), 3);

        let cmd_big_f = build_action_sh_command("ls %F", dir, &selected);
        assert_eq!(cmd_big_f.get_envs().count(), 0);
        assert_eq!(cmd_big_f.get_args().count(), 5); // -c, script, $0, a.txt, b.txt

        let (win_script, indexed, uf, un, ud) = format_windows_action_script("copy %f %d", 2);
        assert_eq!(win_script, "copy \"%_NAUTIX_F%\" \"%_NAUTIX_D%\"");
        assert!(uf && !un && ud && indexed.is_empty());

        let (win_multi, idx_multi, uf2, un2, ud2) =
            format_windows_action_script("tool \"%F\" '%n' %N %%literal", 2);
        assert_eq!(
            win_multi,
            "tool \"%_NAUTIX_F_0%\" \"%_NAUTIX_F_1%\" \"%_NAUTIX_N%\" \"%_NAUTIX_N_0%\" \"%_NAUTIX_N_1%\" %literal"
        );
        assert!(!uf2 && un2 && !ud2);
        assert_eq!(idx_multi.len(), 4);

        let (win_empty, idx_empty, uf3, un3, ud3) =
            format_windows_action_script("tool %f %F %n %N %d", 0);
        assert!(!uf3 && !un3 && ud3 && idx_empty.is_empty());
        assert!(win_empty.contains("\"%_NAUTIX_D%\""));

        assert!(is_shell_builtin("cd"));
        assert!(is_shell_builtin("export"));
        assert!(!is_shell_builtin("ffmpeg"));
        assert!(is_env_assignment("FOO=bar"));
        assert!(is_env_assignment("_A1=x"));
        assert!(!is_env_assignment("1BAD=x"));
        assert!(!is_env_assignment("NOEQUALS"));
        assert!(!is_env_assignment("=empty"));
    }

    #[test]
    fn sanitize_section_id_and_ini_escape_and_extract_primary_bin_edges() {
        assert_eq!(sanitize_section_id("my-action_1", 0), "my-action_1");
        assert_eq!(sanitize_section_id("[a]b\nc\r", 2), "abc");
        assert_eq!(sanitize_section_id("", 3), "action-4");
        assert_eq!(sanitize_section_id("   ", 4), "action-5");

        for sample in ["plain", "a\\b", "line1\nline2", "cr\rhere", "mix\\\r\n!"] {
            assert_eq!(unescape_ini_value(&escape_ini_value(sample)), sample);
        }
        assert_eq!(escape_ini_value("a\nb\rc\\d"), r"a\nb\rc\\d");
        assert_eq!(unescape_ini_value("a\\"), "a\\");
        assert_eq!(unescape_ini_value("a\\t"), "a\\t");

        assert_eq!(shell_quote_inner("plain"), "plain");
        assert_eq!(shell_quote_inner("a'b'c"), "a'\\''b'\\''c");

        assert_eq!(
            extract_primary_bin("FOO=1 env -i /usr/bin/jq '.'").as_deref(),
            Some("/usr/bin/jq")
        );
        assert_eq!(
            extract_primary_bin("env -i FOO=1 -- jq '.'").as_deref(),
            Some("jq")
        );
        assert_eq!(
            extract_primary_bin("env -u BAR -C /tmp jq '.'").as_deref(),
            Some("jq")
        );
        assert_eq!(extract_primary_bin("env -u"), None);
        assert_eq!(extract_primary_bin("env -i"), None);
        assert_eq!(extract_primary_bin("env --"), None);
        assert_eq!(
            extract_primary_bin("2>/dev/null >/tmp/out command jq '.'").as_deref(),
            Some("jq")
        );
        assert_eq!(extract_primary_bin(">out jq").as_deref(), Some("jq"));
        assert_eq!(extract_primary_bin("<in jq").as_deref(), Some("jq"));
        assert_eq!(extract_primary_bin("1>out jq").as_deref(), Some("jq"));
        assert_eq!(extract_primary_bin("&>out jq").as_deref(), Some("jq"));
        assert_eq!(extract_primary_bin("2>err jq").as_deref(), Some("jq"));
        assert_eq!(extract_primary_bin("foo>/dev/null jq").as_deref(), Some("jq"));
        assert_eq!(extract_primary_bin("%f"), None);
        assert_eq!(extract_primary_bin("$TOOL arg"), None);
        assert_eq!(extract_primary_bin("echo hi").as_deref(), None);
        assert_eq!(extract_primary_bin("   "), None);
    }
}
