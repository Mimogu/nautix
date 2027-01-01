use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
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
            command: "sha256sum -- %f | sed 's/^\\\\//' | awk '{print $1}' | (wl-copy 2>/dev/null || xclip -selection clipboard 2>/dev/null || xsel --clipboard --input 2>/dev/null)".to_string(),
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
/// Refuses to overwrite an existing regular file that cannot be read (e.g. mode `000`) to
/// prevent wiping unreadable user config after a fallback load.
pub fn save_actions_to(path: &Path, actions: &[CustomAction]) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.is_file()
    {
        match fs::read(path) {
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
        }
    }

    let serialized = serialize_actions_ini(actions);
    crate::fs_ops::atomic_write_file(path, serialized.as_bytes())
        .map_err(|e| format!("Failed to write actions file {}: {e}", path.display()))
}

fn parse_actions_ini(content: &str) -> Vec<CustomAction> {
    let mut actions = Vec::new();
    let mut current: Option<CustomAction> = None;

    for raw_line in content.lines() {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }

        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
            if let Some(action) = current.take()
                && !action.name.is_empty()
                && !action.command.is_empty()
            {
                actions.push(action);
            }
            let id = trimmed[1..trimmed.len() - 1].trim().to_string();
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

/// Escape a literal value inside a double-quoted backtick substitution (`` "`cmd %f`" ``).
/// Outer double quotes process `\"`, `\$`, `\``, `\\` before the inner backtick shell parses
/// the command, so we escape those characters for the outer layer while single-quoting for
/// the inner command.
pub(crate) fn shell_escape_double_backtick(s: &str, in_inner_double: bool) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    if in_inner_double {
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\\\\\"),
                '$' => out.push_str("\\\\\\$"),
                '`' => out.push_str("\\\\\\`"),
                '"' => out.push_str("\\\\\\\""),
                _ => out.push(ch),
            }
        }
    } else {
        out.push('\'');
        for ch in s.chars() {
            match ch {
                '\'' => out.push_str("'\\\\''"),
                '\\' => out.push_str("\\\\"),
                '$' => out.push_str("\\$"),
                '`' => out.push_str("\\`"),
                '"' => out.push_str("\\\""),
                _ => out.push(ch),
            }
        }
        out.push('\'');
    }
    out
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

/// Format a literal value safely for the current POSIX shell context (string-display expansion).
pub(crate) fn format_literal_for_ctx(val: &str, ctx: Option<ShellFrame>) -> String {
    match ctx {
        None | Some(ShellFrame::DollarParen) | Some(ShellFrame::Backtick { in_double: false }) => {
            shell_quote(val)
        }
        Some(ShellFrame::SingleQuote) => shell_quote_inner(val),
        Some(ShellFrame::DoubleQuote) => format!("\"{}\"", shell_quote(val)),
        Some(ShellFrame::ParamExpansion { in_double }) => shell_escape_param_word(val, in_double),
        Some(ShellFrame::Backtick { in_double: true }) => shell_escape_double_backtick(val, false),
        Some(ShellFrame::BacktickEscapedDouble) => shell_escape_double_backtick(val, true),
    }
}

/// Format multiple literal values safely for the current POSIX shell context.
pub(crate) fn format_many_literals_for_ctx(vals: &[String], ctx: Option<ShellFrame>) -> String {
    match ctx {
        None | Some(ShellFrame::DollarParen) | Some(ShellFrame::Backtick { in_double: false }) => {
            vals.iter()
                .map(|v| shell_quote(v))
                .collect::<Vec<_>>()
                .join(" ")
        }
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
        Some(ShellFrame::Backtick { in_double: true }) => vals
            .iter()
            .map(|v| shell_escape_double_backtick(v, false))
            .collect::<Vec<_>>()
            .join(" "),
        Some(ShellFrame::BacktickEscapedDouble) => vals
            .iter()
            .map(|v| shell_escape_double_backtick(v, true))
            .collect::<Vec<_>>()
            .join(" "),
    }
}

/// Format a safe shell variable reference (e.g. `_RUST_FM_F`) for the current POSIX context.
/// Because the untrusted path lives in an env var / positional arg rather than the script text,
/// shell metacharacters (`$(...)`, backticks, `$VAR`, quotes, newlines, non-UTF-8 bytes) can
/// NEVER be parsed or executed by `sh`.
pub(crate) fn format_var_ref_for_ctx(var_name: &str, ctx: Option<ShellFrame>) -> String {
    match ctx {
        None
        | Some(ShellFrame::DollarParen)
        | Some(ShellFrame::Backtick { in_double: false })
        | Some(ShellFrame::ParamExpansion { in_double: false }) => {
            format!("\"${{{var_name}}}\"")
        }
        Some(ShellFrame::DoubleQuote)
        | Some(ShellFrame::ParamExpansion { in_double: true })
        | Some(ShellFrame::BacktickEscapedDouble) => format!("${{{var_name}}}"),
        Some(ShellFrame::Backtick { in_double: true }) => format!("\\\"${{{var_name}}}\\\""),
        Some(ShellFrame::SingleQuote) => format!("'\"${{{var_name}}}\"'"),
    }
}

/// Format a list of shell variable references (or `"$@"` for positional args) for the current context.
pub(crate) fn format_many_var_refs_for_ctx(
    var_names: &[String],
    use_at_param: bool,
    ctx: Option<ShellFrame>,
) -> String {
    if !use_at_param && var_names.is_empty() {
        return String::new();
    }
    if use_at_param {
        return match ctx {
            None
            | Some(ShellFrame::DollarParen)
            | Some(ShellFrame::Backtick { in_double: false })
            | Some(ShellFrame::ParamExpansion { in_double: false }) => "\"$@\"".to_owned(),
            Some(ShellFrame::DoubleQuote)
            | Some(ShellFrame::ParamExpansion { in_double: true })
            | Some(ShellFrame::BacktickEscapedDouble) => "$*".to_owned(),
            Some(ShellFrame::Backtick { in_double: true }) => "\\\"$@\\\"".to_owned(),
            Some(ShellFrame::SingleQuote) => "'\"$@\"'".to_owned(),
        };
    }

    match ctx {
        None
        | Some(ShellFrame::DollarParen)
        | Some(ShellFrame::Backtick { in_double: false })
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
        Some(ShellFrame::Backtick { in_double: true }) => var_names
            .iter()
            .map(|v| format!("\\\"${{{v}}}\\\""))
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
}

/// Single-pass POSIX shell-aware placeholder expander shared by `custom_actions` and `open_with`.
///
/// Tracks nested `'...'`, `"..."`, `$(...)`, `${...}`, and `` `...` `` (including double-quoted
/// backticks with `\"`) so placeholders inside `out="$(dirname %f)/out.mp4"`,
/// `notify-send "$(basename "%f")"`, `"${X:-%f}"`, or `` "`basename %f`" `` are expanded in the
/// true active quoting context.
pub(crate) fn expand_shell_template<F>(
    template: &str,
    supported_codes: &[char],
    mut emit_placeholder: F,
) -> (String, bool)
where
    F: FnMut(char, Option<ShellFrame>) -> String,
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
            out.push_str(&emit_placeholder(chars[i + 2], top));
            i += 4;
            continue;
        }

        // Inside double-quoted backticks, strip standalone `\"%f\"` as well.
        if top == Some(ShellFrame::Backtick { in_double: true })
            && ch == '\\'
            && i + 5 < chars.len()
            && chars[i + 1] == '"'
            && chars[i + 2] == '%'
            && supported_codes.contains(&chars[i + 3])
            && chars[i + 4] == '\\'
            && chars[i + 5] == '"'
        {
            used_placeholder = true;
            out.push_str(&emit_placeholder(chars[i + 3], top));
            i += 6;
            continue;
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
                out.push_str(&emit_placeholder(next, top));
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

/// Build an injection-proof `sh -c` `Command` that passes all selected paths/names/dir via
/// positional arguments (`"$@"`) and `OsString` environment variables rather than interpolating
/// untrusted filename bytes into the shell script string.
fn build_action_sh_command(command: &str, current_dir: &Path, selected: &[PathBuf]) -> Command {
    let mut name_vars = Vec::with_capacity(selected.len());
    let mut envs: Vec<(String, OsString)> = Vec::new();

    if let Some(first) = selected.first() {
        envs.push(("_RUST_FM_F".to_owned(), first.as_os_str().to_os_string()));
        let first_name = first
            .file_name()
            .unwrap_or_else(|| first.as_os_str())
            .to_os_string();
        envs.push(("_RUST_FM_N".to_owned(), first_name));
    }
    envs.push((
        "_RUST_FM_D".to_owned(),
        current_dir.as_os_str().to_os_string(),
    ));

    for (idx, path) in selected.iter().enumerate() {
        let var = format!("_RUST_FM_N_{idx}");
        let name = path
            .file_name()
            .unwrap_or_else(|| path.as_os_str())
            .to_os_string();
        name_vars.push(var.clone());
        envs.push((var, name));
    }

    let has_first = !selected.is_empty();
    let (script, _) = expand_shell_template(command, &['f', 'F', 'n', 'N', 'd'], |code, ctx| {
        match code {
            'f' => {
                if has_first {
                    format_var_ref_for_ctx("_RUST_FM_F", ctx)
                } else {
                    String::new()
                }
            }
            'F' => {
                if has_first {
                    format_many_var_refs_for_ctx(&[], true, ctx)
                } else {
                    String::new()
                }
            }
            'n' => {
                if has_first {
                    format_var_ref_for_ctx("_RUST_FM_N", ctx)
                } else {
                    String::new()
                }
            }
            'N' => format_many_var_refs_for_ctx(&name_vars, false, ctx),
            'd' => format_var_ref_for_ctx("_RUST_FM_D", ctx),
            _ => String::new(),
        }
    });

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&script)
        .arg("rust-fm-action")
        .args(selected)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    // Keep any unused byte-safety check clean.
    let _ = current_dir.as_os_str().as_bytes();
    if current_dir.is_dir() {
        cmd.current_dir(current_dir);
    }
    cmd
}

/// Expand placeholders in `action.command` and execute it asynchronously via `sh -c`
/// using positional arguments and environment variables (never interpolating untrusted filenames
/// into the executed shell code).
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
    let mut cmd = build_action_sh_command(&action.command, current_dir, selected);

    crate::fs_ops::spawn_detached(&mut cmd)
        .map_err(|e| format!("Failed to run action '{}': {e}", action.name))?;

    Ok(expanded_preview)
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
}
