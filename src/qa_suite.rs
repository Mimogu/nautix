//! Comprehensive adversarial QA, property-based testing, in-process structured
//! mutation fuzzing, CWE security torture, and concurrency stress suite.

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::symlink;
#[cfg(unix)]
use std::sync::{Arc, atomic::AtomicBool};
#[cfg(unix)]
use std::thread;
#[cfg(unix)]
use std::time::{Duration, Instant};

use proptest::prelude::*;

#[cfg(unix)]
use crate::{cmd_drawer, drives, tags, transfer};
use crate::{
    archives, bulk_rename, checksum, custom_actions, diff, fs_ops, icons, metadata, open_with,
    remote, templates, terminal_panel, theme, thumbs, trash_ops,
};

static QA_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_temp_dir(prefix: &str) -> PathBuf {
    let seq = QA_TMP_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let pid = std::process::id();
    let dir = std::env::temp_dir().join(format!("nautix-qa-{prefix}-{pid}-{seq}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create QA temp dir");
    dir
}

// ============================================================================
// Pillar 1: Big List of Naughty Strings (BLNS) Adversarial Corpus (100+ items)
// ============================================================================

const BLNS: &[&str] = &[
    // Empty, whitespace, invisible/bidi/combining Unicode
    "",
    " ",
    "   ",
    "\t",
    "\t \r\n",
    "\u{00A0}",
    "\u{3000}",
    "\u{FEFF}",
    "\u{FEFF}bom.txt",
    "\u{202E}txt.exe",
    "invoice_\u{202E}cod.exe",
    "\u{202D}ltr_override.txt",
    "\u{200D}",
    "\u{200C}",
    "a\u{200D}b\u{200C}c",
    "soft\u{00AD}hyphen.txt",
    "Z\u{0300}\u{0301}\u{0302}\u{0303}\u{0304}\u{0305}\u{0306}\u{0307}algo",
    "e\u{0301}\u{0327}\u{0308}\u{0336}combining.md",
    "\u{200B}zero_width_space",
    "\u{2066}bidi_isolate\u{2069}",
    // Path traversal, verbatim/UNC, Windows drives, NTFS ADS, trailing dots/spaces
    ".",
    "..",
    "...",
    "....",
    "../",
    r"..\",
    "../../etc/passwd",
    r"..\..\Windows\System32\cmd.exe",
    "/etc/passwd",
    "/etc/shadow",
    r"\\?\C:\Windows\System32",
    r"\\?\UNC\server\share\file.txt",
    r"\\.\PhysicalDrive0",
    r"\\server\share\file",
    r"C:\Windows\System32\cmd.exe",
    "C:/evil",
    "C:rel",
    "d:relative.txt",
    "foo:ads.txt",
    "report.txt:Zone.Identifier:$DATA",
    "trailing.",
    "trailing ",
    "trailing. .",
    "sub/../../escape",
    r"sub\..\..\escape",
    "a/b/c",
    r"a\b\c",
    // Windows reserved DOS device names
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM1",
    "COM2",
    "COM9",
    "LPT1",
    "LPT2",
    "LPT9",
    "con.txt",
    "prn.tar.gz",
    "NUL .txt",
    "aux.tar.gz",
    "com1.log",
    "lpt9.bak",
    // Shell, command, argument, and terminal / PTY escape injections
    "$(id)",
    "$(rm -rf /)",
    "`id`",
    "`whoami`",
    "; rm -rf /",
    "| cat /etc/passwd",
    "&& echo pwned",
    "|| id",
    "a';calc.exe;'b",
    "a\u{2018};calc.exe;\u{2019}b",
    "a\"$(id)\"b",
    "-rf",
    "--exec=sh",
    "--checkpoint-action=exec=sh",
    "-oProxyCommand=id",
    "foo\nbar",
    "foo\r\nbar",
    "foo\rbar",
    "foo\x00bar",
    "\x00",
    "\x07bell",
    "\x08bs",
    "\x1b[31mred\x1b[0m",
    "\x1b[201~evil\r\n",
    "\x1b[200~\x1b[201~nested\x1b[201~",
    "\x1b]7;file://evil.host/etc\x07",
    "\x1b]0;title\x1b\\",
    "\x15rm -rf /\n",
    "\x03\x04\x1a\x7f",
    // INI, XML, JSON, Regex, Glob, URI edge cases
    "[Section]\nkey=val",
    "[Desktop Entry]\nType=Application\nName=Evil\nExec=sh -c $(id)",
    "=",
    "===",
    "#comment",
    ";semi",
    "&#0;",
    "&#x0;",
    "&#x0000;",
    "&#999999999999999;",
    "&lt;&gt;&amp;&quot;&apos;",
    "&unknown;&amp",
    "{\"primary\":\"#ff0000\"}",
    "{\"colors\":{\"dark\":{\"primary\":\"#112233\",\"surface\":\"#000000\"}}}",
    "\"日本\"",
    "\"€€\"",
    "((((a+)+)+)+)+",
    "(a|aa)+$",
    "**/*?*",
    "[a-z",
    "sftp://alice:p@ss/w?o#rd@host.example/dir",
    "smb://DOM;user:secret@server/share",
    "http://user:pass@127.0.0.1:8080/path?q=1#frag",
    "file:///tmp/%2e%2e/%00bad",
    "%2e%2e%2f%25%ZZ",
    // Unicode / i18n / emoji / length boundary payloads
    "日本語ドキュメント.txt",
    "تقرير عربي.md",
    "שלום.txt",
    "한글_테스트.rs",
    "ภาษาไทย.txt",
    "नमस्ते.txt",
    "🚀🔥👨‍👩‍👧‍👦.png",
    "ÄÖÜäöüß_Straße.txt",
    "file_000000000000000000000000000001.txt",
    "file_999999999999999999999999999999999999999.txt",
];

#[test]
fn blns_never_panics_across_all_parsers_and_validators() {
    let ascii_255 = "a".repeat(255);
    let ascii_256 = "a".repeat(256);
    let cjk_100 = "日".repeat(100); // 300 UTF-8 bytes, 100 UTF-16 code units

    let mut payloads: Vec<&str> = BLNS.to_vec();
    payloads.push(&ascii_255);
    payloads.push(&ascii_256);
    payloads.push(&cjk_100);
    assert!(
        payloads.len() >= 100,
        "BLNS corpus must contain 100+ payloads, got {}",
        payloads.len()
    );

    let dummy_home = Path::new("/tmp/qa-home");
    let dummy_dir = Path::new("/tmp/qa-dir");
    let dummy_desktop = Path::new("/tmp/qa-app.desktop");
    let mut screen = terminal_panel::TerminalScreen::new(80, 24);

    for &s in &payloads {
        // fs_ops
        let _ = fs_ops::validate_entry_name(s);
        let _ = fs_ops::validate_entry_name_windows(s);
        let escaped = fs_ops::escape_prefs_value(s);
        assert_eq!(fs_ops::unescape_prefs_value(&escaped), s);
        let _ = fs_ops::compare_natural_ci(s, "file_10.txt");
        let _ = fs_ops::compare_natural_ci("file_2.txt", s);
        let _ = fs_ops::matches_glob(s, "*.txt");
        let _ = fs_ops::matches_glob("sample.txt", s);
        let _ = fs_ops::strip_windows_verbatim_str(s);
        let _ = fs_ops::format_size_with_format(s.len() as u64, true);
        let _ = fs_ops::format_size_with_format(s.len() as u64, false);

        // theme
        let _ = theme::parse_hex_color(s);
        let _ = theme::parse_material_colors_json(s);
        let _ = theme::parse_material_colors_scss(s);
        let _ = theme::parse_kdeglobals_colors(s);
        let _ = theme::parse_pywal_colors_json(s);
        let _ = theme::parse_fehbg_wallpaper_path(s, dummy_home);
        let _ = theme::parse_hyprpaper_wallpaper_path(s, dummy_home);
        let _ = theme::parse_plasma_wallpaper_path(s);

        // remote
        let _ = remote::validate_remote_uri(s);
        let _ = remote::redact_uri_credentials(s);
        let _ = remote::redact_embedded_uris(s);
        let _ = remote::split_uri_credentials(s);
        let _ = remote::is_remote_uri(s);

        // open_with
        let _ = open_with::tokenize_desktop_exec(s);
        let _ = open_with::parse_desktop_entry(s, "qa.desktop", dummy_desktop);

        // custom_actions
        let _ = custom_actions::expand_action_command(s, dummy_dir, &[PathBuf::from(s)]);
        let _ = custom_actions::parse_actions_ini(s);

        // archives
        let _ = archives::validate_member_path(s);
        let _ = archives::validate_symlink_target("sub/link", s);
        let _ = archives::validate_tar_listing(s);
        let _ = archives::validate_bsdtar_listing(s);
        let _ = archives::validate_7z_slt_listing(s);
        let _ = archives::validate_unrar_lt_listing(s);
        let _ = archives::validate_lsar_listing(s);

        // terminal_panel
        screen.process_bytes(s.as_bytes());
        let _ = terminal_panel::parse_osc7_uri(s);
        let _ = terminal_panel::build_sync_cd_command(Path::new(s));
        #[cfg(unix)]
        {
            let (plain_bytes, _) = terminal_panel::TerminalPanel::format_paste_bytes(s, false);
            assert!(
                !plain_bytes.contains(&b'\r')
                    && !plain_bytes.contains(&b'\n')
                    && !plain_bytes.contains(&0x1B),
                "non-bracketed paste leaked CR/LF/ESC for {s:?}"
            );
            let (bracketed_bytes, _) = terminal_panel::TerminalPanel::format_paste_bytes(s, true);
            assert!(bracketed_bytes.starts_with(b"\x1b[200~"));
            assert!(bracketed_bytes.ends_with(b"\x1b[201~"));
            let inner = &bracketed_bytes[6..bracketed_bytes.len() - 6];
            assert!(
                !inner.windows(6).any(|w| w == b"\x1b[201~"),
                "bracketed paste leaked interior end marker for {s:?}"
            );
        }

        // metadata
        let decoded = metadata::decode_xml_entities(s);
        if !s.contains('\0') {
            assert!(
                !decoded.contains('\0'),
                "decode_xml_entities produced NUL for {s:?}"
            );
        }

        // checksum
        let _ = checksum::parse_sha256_line(s);
        let _ = checksum::format_manifest_rel_path(s, true);
        let _ = checksum::format_manifest_rel_path(s, false);

        // icons
        let _ = icons::classify_file(Path::new(s), false, 0o644, false);
        let _ = icons::classify_file(Path::new(s), true, 0o755, true);
    }

    // Security invariants on specific BLNS classes
    for dos in [
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "COM1",
        "COM9",
        "LPT1",
        "LPT9",
        "con.txt",
        "NUL .txt",
        "aux.tar.gz",
        r"a\b",
        "foo:ads.txt",
        "trailing.",
        "trailing ",
    ] {
        assert!(
            fs_ops::validate_entry_name_windows(dos).is_err(),
            "validate_entry_name_windows must reject {dos:?}"
        );
    }
    assert!(fs_ops::validate_entry_name(&ascii_255).is_ok());
    assert!(fs_ops::validate_entry_name(&ascii_256).is_err());
    assert!(fs_ops::validate_entry_name_windows(&cjk_100).is_ok());
    #[cfg(not(windows))]
    assert!(fs_ops::validate_entry_name(&cjk_100).is_err());

    // bulk_rename across BLNS payloads
    let target = [PathBuf::from("/tmp/qa-dir/sample.txt")];
    for &s in payloads.iter().take(40) {
        let cfg = bulk_rename::BulkRenameConfig {
            find: "sample".to_owned(),
            replace: s.to_owned(),
            ..Default::default()
        };
        let plan = bulk_rename::compute_plan(&target, &cfg);
        for row in &plan.rows {
            if row.conflict.is_none() {
                assert!(!row.new_name.contains('/'));
                assert!(!row.new_name.contains('\0'));
                assert_ne!(row.new_name, ".");
                assert_ne!(row.new_name, "..");
            }
        }
    }

    // diff across BLNS lines
    let tmp = unique_temp_dir("blns-diff");
    let left = tmp.join("left.txt");
    let right = tmp.join("right.txt");
    let joined_left = payloads
        .iter()
        .filter(|s| !s.contains('\0'))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    let joined_right = payloads
        .iter()
        .rev()
        .filter(|s| !s.contains('\0'))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&left, joined_left).expect("write left BLNS diff file");
    fs::write(&right, joined_right).expect("write right BLNS diff file");
    let diff_res = diff::compute_file_diff_with_options(&left, &right, diff::DiffOptions::default());
    assert!(diff_res.is_ok(), "diff failed on BLNS text: {diff_res:?}");
    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Pillar 2: Property-Based Tests (`proptest!`, 256 cases each)
// ============================================================================

fn has_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

proptest! {
    #[test]
    fn prop_prefs_escape_roundtrip(s in ".*") {
        let escaped = fs_ops::escape_prefs_value(&s);
        prop_assert!(!escaped.contains('\n'));
        prop_assert!(!escaped.contains('\r'));
        prop_assert_eq!(fs_ops::unescape_prefs_value(&escaped), s);
    }

    #[test]
    fn prop_natural_cmp_strict_total_order(
        a in "[a-zA-Z0-9_ .-]{0,24}|[\\PC]{0,16}",
        b in "[a-zA-Z0-9_ .-]{0,24}|[\\PC]{0,16}",
        c in "[a-zA-Z0-9_ .-]{0,24}|[\\PC]{0,16}",
    ) {
        prop_assert_eq!(fs_ops::compare_natural_ci(&a, &a), Ordering::Equal);
        let ab = fs_ops::compare_natural_ci(&a, &b);
        let ba = fs_ops::compare_natural_ci(&b, &a);
        prop_assert_eq!(ab, ba.reverse());

        let bc = fs_ops::compare_natural_ci(&b, &c);
        let ac = fs_ops::compare_natural_ci(&a, &c);
        if ab != Ordering::Greater && bc != Ordering::Greater {
            prop_assert_ne!(ac, Ordering::Greater);
        }
        if ab == Ordering::Less && bc == Ordering::Less {
            prop_assert_eq!(ac, Ordering::Less);
        }
    }

    #[test]
    fn prop_remote_redact_never_leaks_password_or_panics(
        scheme in prop_oneof![Just("sftp"), Just("smb"), Just("ftp"), Just("dav")],
        user in "[a-z][a-z0-9_]{2,10}",
        pw in "[A-Za-z0-9!$&()*+,-.=~_]{6,18}",
        host in "[a-z]{3,10}\\.example\\.com",
        arbitrary in ".*",
    ) {
        let uri = format!("{scheme}://{user}:{pw}@{host}/data");
        let redacted = remote::redact_uri_credentials(&uri);
        if !host.contains(&pw) && !user.contains(&pw) {
            prop_assert!(
                !redacted.contains(&pw),
                "password leaked in redacted URI: {redacted}"
            );
        }
        let _ = remote::redact_embedded_uris(&arbitrary);
        let embedded = format!("Mount failed for {uri} ({arbitrary})");
        let redacted_embedded = remote::redact_embedded_uris(&embedded);
        if !host.contains(&pw) && !user.contains(&pw) && !arbitrary.contains(&pw) {
            prop_assert!(
                !redacted_embedded.contains(&pw),
                "password leaked in embedded URI: {redacted_embedded}"
            );
        }
    }

    #[test]
    fn prop_archive_member_and_symlink_validators_reject_escapes_and_controls(s in ".*") {
        if archives::validate_member_path(&s).is_ok() {
            prop_assert!(!s.is_empty());
            prop_assert!(!s.starts_with('/'));
            prop_assert!(!s.starts_with('\\'));
            prop_assert!(!has_windows_drive_prefix(&s));
            prop_assert!(!s.bytes().any(|b| b < 0x20 || b == 0x7F));
            for seg in s.split(['/', '\\']) {
                prop_assert_ne!(seg, "..");
                prop_assert!(!seg.contains(':'));
            }
        }
        if archives::validate_symlink_target("link", &s).is_ok() {
            prop_assert!(!s.is_empty());
            prop_assert!(!s.starts_with('/'));
            prop_assert!(!s.starts_with('\\'));
            prop_assert!(!has_windows_drive_prefix(&s));
            prop_assert!(!s.bytes().any(|b| b < 0x20 || b == 0x7F));
            let mut depth = 0usize;
            for seg in s.split(['/', '\\']) {
                if seg.is_empty() || seg == "." {
                    continue;
                }
                prop_assert!(!seg.contains(':'));
                if seg == ".." {
                    prop_assert!(depth > 0, "symlink target escaped root: {s:?}");
                    depth -= 1;
                } else {
                    depth += 1;
                }
            }
        }
    }

    #[test]
    fn prop_terminal_vt100_and_bracketed_paste_invariants(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
        paste in ".*",
    ) {
        let mut screen = terminal_panel::TerminalScreen::new(80, 24);
        screen.process_bytes(&bytes);
        let (row, col) = screen.cursor();
        prop_assert!(row < screen.rows());
        prop_assert!(col <= 80);

        #[cfg(unix)]
        {
            let (bracketed, _) = terminal_panel::TerminalPanel::format_paste_bytes(&paste, true);
            prop_assert!(bracketed.starts_with(b"\x1b[200~"));
            prop_assert!(bracketed.ends_with(b"\x1b[201~"));
            let inner = &bracketed[6..bracketed.len() - 6];
            prop_assert!(!inner.windows(6).any(|w| w == b"\x1b[201~"));

            let (plain, _) = terminal_panel::TerminalPanel::format_paste_bytes(&paste, false);
            prop_assert!(!plain.contains(&b'\r'));
            prop_assert!(!plain.contains(&b'\n'));
            prop_assert!(!plain.contains(&0x1B));
        }
        #[cfg(not(unix))]
        let _ = paste;
    }

    #[test]
    fn prop_theme_hex_and_json_never_panic(s in ".*") {
        let _ = theme::parse_hex_color(&s);
        let _ = theme::parse_material_colors_json(&s);
        let _ = theme::parse_material_colors_scss(&s);
    }

    #[test]
    fn prop_custom_actions_and_desktop_exec_never_panic(
        template in ".*",
        path_str in ".*",
    ) {
        let dir = Path::new("/tmp/qa-actions");
        let _ = custom_actions::expand_action_command(&template, dir, &[PathBuf::from(&path_str)]);
        let _ = open_with::tokenize_desktop_exec(&template);
    }

    #[test]
    fn prop_checksum_parse_invariants(line in ".*") {
        if let Ok((hex, _name)) = checksum::parse_sha256_line(&line) {
            prop_assert_eq!(hex.len(), 64);
            prop_assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }

    #[test]
    fn prop_bulk_rename_never_panics_or_emits_separators(
        find in ".{0,16}",
        replace in ".{0,16}",
        prefix in ".{0,16}",
        suffix in ".{0,16}",
    ) {
        let targets = [
            PathBuf::from("/tmp/qa-rename/alpha.txt"),
            PathBuf::from("/tmp/qa-rename/beta.tar.gz"),
        ];
        let cfg = bulk_rename::BulkRenameConfig {
            find,
            replace,
            prefix,
            suffix,
            ..Default::default()
        };
        let plan = bulk_rename::compute_plan(&targets, &cfg);
        for row in &plan.rows {
            if row.conflict.is_none() {
                prop_assert!(!row.new_name.contains('/'));
                prop_assert!(!row.new_name.contains('\0'));
                prop_assert_ne!(row.new_name.as_str(), ".");
                prop_assert_ne!(row.new_name.as_str(), "..");
            }
        }
    }
}

#[cfg(unix)]
proptest! {
    #[test]
    fn prop_tags_and_trash_percent_roundtrip(
        bytes in prop::collection::vec(1u8..=255u8, 1..96),
    ) {
        let path = PathBuf::from(OsString::from_vec(bytes.clone()));
        let escaped_key = tags::escape_path_key(&path);
        prop_assert_eq!(tags::unescape_path_key(&escaped_key), path.clone());

        let pct = trash_ops::percent_encode_path(&path);
        prop_assert_eq!(trash_ops::percent_decode_bytes(&pct), bytes);
    }
}

// ============================================================================
// Pillar 3: In-Process Structured Mutation Fuzzing (deterministic xorshift64)
// ============================================================================

struct FuzzRng(u64);

impl FuzzRng {
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, upper: usize) -> usize {
        if upper == 0 {
            return 0;
        }
        (self.next_u64() as usize) % upper
    }
}

const FUZZ_MAGIC_TOKENS: &[&[u8]] = &[
    b"\x00",
    b"\n",
    b"\r",
    b"\x1b",
    b"\x1b[",
    b"\x1b]",
    b"..",
    b" -> ",
    b" link to ",
    b"%",
    b"\"",
    b"'",
    b"\\",
    b"C:",
    "\u{00A0}".as_bytes(),
    b"\x1b[201~",
];

fn mutate_bytes(seed: &[u8], rng: &mut FuzzRng) -> Vec<u8> {
    let mut buf = seed.to_vec();
    let ops = 1 + rng.next_usize(4);
    for _ in 0..ops {
        match rng.next_usize(5) {
            // Bit flip
            0 if !buf.is_empty() => {
                let idx = rng.next_usize(buf.len());
                let bit = 1u8 << rng.next_usize(8);
                buf[idx] ^= bit;
            }
            // Byte replace
            1 if !buf.is_empty() => {
                let idx = rng.next_usize(buf.len());
                buf[idx] = (rng.next_u64() & 0xFF) as u8;
            }
            // Insert magic token
            2 => {
                let tok = FUZZ_MAGIC_TOKENS[rng.next_usize(FUZZ_MAGIC_TOKENS.len())];
                let pos = rng.next_usize(buf.len() + 1);
                buf.splice(pos..pos, tok.iter().copied());
            }
            // Slice / truncate
            3 if buf.len() > 1 => {
                let start = rng.next_usize(buf.len());
                let end = start + rng.next_usize(buf.len() - start + 1);
                buf = buf[start..end].to_vec();
            }
            // Duplicate a chunk (bounded to keep fuzzing fast)
            _ if !buf.is_empty() && buf.len() < 512 => {
                let start = rng.next_usize(buf.len());
                let len = (1 + rng.next_usize(buf.len() - start)).min(64);
                let chunk = buf[start..start + len].to_vec();
                let pos = rng.next_usize(buf.len() + 1);
                buf.splice(pos..pos, chunk);
            }
            _ => {}
        }
        if buf.len() > 1024 {
            buf.truncate(1024);
        }
    }
    buf
}

#[test]
fn fuzz_vt100_terminal_parser() {
    let seeds: &[&[u8]] = &[
        b"\x1b[38;2;255;128;0mcolored\x1b[0m\r\n",
        b"\x1b[?1049h\x1b[2J\x1b[1;1Halt\x1b[?1049l",
        b"\x1b]7;file://localhost/tmp/dir%20name\x07",
        b"\x1b]0;window title\x1b\\",
        b"\x1b[?2004hhello\x1b[?2004l",
        b"\x1b[10;20H\x1b[999A\x1b[999B\x1b[999C\x1b[999D",
        b"\x1b[6n\x1b[c\x1b[1;24r\x1bM\x1bD",
    ];
    let mut rng = FuzzRng::new(0xDEAD_BEEF_1337_0001);
    let mut screen = terminal_panel::TerminalScreen::new(80, 24);
    for i in 0..5_000 {
        let seed = seeds[i % seeds.len()];
        let mutated = mutate_bytes(seed, &mut rng);
        screen.process_bytes(&mutated);
        if i % 500 == 0 {
            let cols = 10 + rng.next_usize(120);
            let rows = 4 + rng.next_usize(40);
            screen.resize(cols, rows);
        }
    }
    let (col, row) = screen.cursor();
    assert!(row < screen.rows());
    assert!(col <= 130);
}

#[test]
fn fuzz_archive_listing_validators() {
    let tar_seeds: &[&[u8]] = &[
        b"-rw-r--r-- root/root 12 2026-01-01 00:00 dir/file.txt\n",
        b"lrwxrwxrwx root/root 0 2026-01-01 00:00 a/link -> ../b\n",
        b"hrw-r--r-- root/root 0 2026-01-01 00:00 hard link to dir/file.txt\n",
    ];
    let bsdtar_seeds: &[&[u8]] = &[
        b"-rw-r--r-- 0 user group 123 Jan 1 00:00 dir/file.txt\n",
        b"lrwxrwxrwx 0 user group 0 Jan 1 00:00 sub/l -> target\n",
    ];
    let sevenz_seeds: &[&[u8]] = &[
        b"----------\nPath = dir/file.txt\nMode = -rw-r--r--\n\n",
        b"----------\nPath = sub/link\nSymbolic Link = ../escape\n\n",
    ];
    let unrar_seeds: &[&[u8]] = &[
        b"Name: dir/file.txt\nType: File\nAttributes: -rw-r--r--\n\n",
        b"Name: sub/link\nType: Symbolic Link\nTarget: /etc/passwd\n\n",
    ];
    let lsar_seeds: &[&[u8]] = &[
        b"  0: ----   123  -rw-r--r--  dir/file.txt\n",
        b"  1: l---     0  lrwxrwxrwx  sub/link\n",
    ];

    let mut rng = FuzzRng::new(0xCAFE_BABE_2026_0002);
    for i in 0..2_000 {
        let tar_in = String::from_utf8_lossy(&mutate_bytes(tar_seeds[i % tar_seeds.len()], &mut rng)).into_owned();
        let _ = archives::validate_tar_listing(&tar_in);

        let bsd_in = String::from_utf8_lossy(&mutate_bytes(bsdtar_seeds[i % bsdtar_seeds.len()], &mut rng)).into_owned();
        let _ = archives::validate_bsdtar_listing(&bsd_in);

        let z_in = String::from_utf8_lossy(&mutate_bytes(sevenz_seeds[i % sevenz_seeds.len()], &mut rng)).into_owned();
        let _ = archives::validate_7z_slt_listing(&z_in);

        let rar_in = String::from_utf8_lossy(&mutate_bytes(unrar_seeds[i % unrar_seeds.len()], &mut rng)).into_owned();
        let _ = archives::validate_unrar_lt_listing(&rar_in);

        let lsar_in = String::from_utf8_lossy(&mutate_bytes(lsar_seeds[i % lsar_seeds.len()], &mut rng)).into_owned();
        let _ = archives::validate_lsar_listing(&lsar_in);
    }
}

#[test]
fn fuzz_theme_and_desktop_and_uri_parsers() {
    let json_seed = br##"{"colors":{"dark":{"primary":"#aabbcc","surface":"#111213","on_surface":"#eeeeee"}}}"##;
    let scss_seed = b"$primary: #aabbcc;\n$surface: #111213;\n$on_surface: #eeeeee;\n";
    let kde_seed = b"[Colors:Window]\nBackgroundNormal=30,30,30\nForegroundNormal=240,240,240\n";
    let pywal_seed = br##"{"special":{"background":"#101010","foreground":"#f0f0f0"},"colors":{"color4":"#3366ff"}}"##;
    let desktop_seed = b"[Desktop Entry]\nType=Application\nName=Editor\nExec=editor %F\nMimeType=text/plain;\n";
    let actions_seed = b"[Action]\nname=Open\ncommand=echo %f\ntarget=both\n";
    let uri_seed = b"sftp://alice:s3cr3t@server.example.com:22/home/alice/docs";
    let osc7_seed = b"file://localhost/home/user/My%20Docs";
    let xml_seed = b"hello &amp; &lt;tag&gt; &#65; &#x42; &#0;";
    let prefs_seed = b"theme=dark\nzoom_percent=110\nview_mode=grid\nbookmark=/tmp/a\\nb\n";

    let dummy_desktop = Path::new("/tmp/fuzz.desktop");
    let tmp = unique_temp_dir("fuzz-prefs");
    let prefs_path = tmp.join("prefs.ini");
    let mut rng = FuzzRng::new(0xFACE_FEED_2026_0003);

    for i in 0..2_000 {
        let j = String::from_utf8_lossy(&mutate_bytes(json_seed, &mut rng)).into_owned();
        let _ = theme::parse_material_colors_json(&j);

        let sc = String::from_utf8_lossy(&mutate_bytes(scss_seed, &mut rng)).into_owned();
        let _ = theme::parse_material_colors_scss(&sc);

        let kd = String::from_utf8_lossy(&mutate_bytes(kde_seed, &mut rng)).into_owned();
        let _ = theme::parse_kdeglobals_colors(&kd);

        let pw = String::from_utf8_lossy(&mutate_bytes(pywal_seed, &mut rng)).into_owned();
        let _ = theme::parse_pywal_colors_json(&pw);

        let de = String::from_utf8_lossy(&mutate_bytes(desktop_seed, &mut rng)).into_owned();
        let _ = open_with::parse_desktop_entry(&de, "fuzz.desktop", dummy_desktop);

        let ac = String::from_utf8_lossy(&mutate_bytes(actions_seed, &mut rng)).into_owned();
        let _ = custom_actions::parse_actions_ini(&ac);

        let ur = String::from_utf8_lossy(&mutate_bytes(uri_seed, &mut rng)).into_owned();
        let _ = remote::validate_remote_uri(&ur);
        let _ = remote::redact_uri_credentials(&ur);
        let _ = remote::redact_embedded_uris(&ur);
        let _ = remote::split_uri_credentials(&ur);

        let o7 = String::from_utf8_lossy(&mutate_bytes(osc7_seed, &mut rng)).into_owned();
        let _ = terminal_panel::parse_osc7_uri(&o7);

        let xm = String::from_utf8_lossy(&mutate_bytes(xml_seed, &mut rng)).into_owned();
        let decoded = metadata::decode_xml_entities(&xm);
        if !xm.contains('\0') {
            assert!(!decoded.contains('\0'));
        }

        // Write FmPrefs every 20th iteration (100 disk round-trips) to keep runtime fast
        if i % 20 == 0 {
            let pf = mutate_bytes(prefs_seed, &mut rng);
            let _ = fs::write(&prefs_path, &pf);
            let _ = fs_ops::FmPrefs::load_from(&prefs_path);
        }
    }
    let _ = fs::remove_dir_all(&tmp);
}

// ============================================================================
// Pillar 4: Dedicated CWE Security Torture & Concurrency Stress Suite
// ============================================================================

#[test]
fn cwe22_path_traversal_matrix() {
    // 1. 3-hop archive symlink chain escaping archive root
    let three_hop_escape = "\
lrwxrwxrwx root/root 0 2026-01-01 00:00 a/b/hop1 -> ../hop2\n\
lrwxrwxrwx root/root 0 2026-01-01 00:00 a/hop2 -> ../hop3\n\
lrwxrwxrwx root/root 0 2026-01-01 00:00 hop3 -> ../outside\n";
    assert!(
        archives::validate_tar_listing(three_hop_escape).is_err(),
        "3-hop escaping symlink chain must be rejected"
    );

    // 2. Archive symlink loop (a -> b -> a)
    let symlink_loop = "\
lrwxrwxrwx root/root 0 2026-01-01 00:00 loop_a -> loop_b\n\
lrwxrwxrwx root/root 0 2026-01-01 00:00 loop_b -> loop_a\n";
    assert!(
        archives::validate_tar_listing(symlink_loop).is_err(),
        "symlink loop must be rejected"
    );

    // 3. Windows drive prefixes & NTFS ADS in archives
    for bad in [
        r"C:\Windows\System32\evil.dll",
        "C:/evil.txt",
        "C:relative.txt",
        "dir/file.txt:Zone.Identifier",
        "sub/../../etc/passwd",
        r"sub\..\..\Windows\win.ini",
    ] {
        assert!(
            archives::validate_member_path(bad).is_err(),
            "archive member must reject {bad:?}"
        );
    }

    // 4. trashinfo relative `../` traversal
    let tmp = unique_temp_dir("cwe22");
    let info_file = tmp.join("evil.trashinfo");
    fs::write(
        &info_file,
        "[Trash Info]\nPath=../../etc/passwd\nDeletionDate=2026-01-01T00:00:00\n",
    )
    .expect("write evil trashinfo");
    assert!(
        trash_ops::parse_trashinfo_with_base(&info_file, Some(&tmp)).is_none(),
        "trashinfo with relative ../ must be rejected"
    );

    // 5. templates `..\` and `../` traversal
    let tpl_src = tmp.join("good.txt");
    fs::write(&tpl_src, "hello").expect("write template source");
    let dest_dir = tmp.join("dest");
    fs::create_dir_all(&dest_dir).expect("create dest dir");
    for bad_name in [r"..\escape.txt", "../escape.txt", "..", "."] {
        let tpl = templates::FileTemplate {
            name: bad_name.to_owned(),
            path: tpl_src.clone(),
            extension: "txt".to_owned(),
        };
        assert!(
            templates::create_from_template(&tpl, &dest_dir).is_err(),
            "create_from_template must reject {bad_name:?}"
        );
    }

    // 6. bulk_rename traversal (`../`, `..`, and Windows `..\`)
    let sample = tmp.join("sample.txt");
    fs::write(&sample, "x").expect("write sample");
    for (find_s, bad_replace) in [("sample", "../evil"), ("sample.txt", "..")] {
        let cfg = bulk_rename::BulkRenameConfig {
            find: find_s.to_owned(),
            replace: bad_replace.to_owned(),
            include_extension: true,
            ..Default::default()
        };
        let plan = bulk_rename::compute_plan(std::slice::from_ref(&sample), &cfg);
        assert!(
            plan.has_conflicts || plan.rows.iter().all(|r| r.conflict.is_some()),
            "bulk_rename must flag conflict for {bad_replace:?}"
        );
    }
    assert!(fs_ops::validate_entry_name_windows(r"..\evil.txt").is_err());

    let _ = fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn cwe59_symlink_following_matrix() {
    let tmp = unique_temp_dir("cwe59");

    // 1. atomic_write_file preserves symlinked dotfiles & refuses dangling symlinks
    let real_dotfile = tmp.join("real_config.ini");
    fs::write(&real_dotfile, "old=1\n").expect("write real dotfile");
    let linked_dotfile = tmp.join(".dotfile.ini");
    symlink(&real_dotfile, &linked_dotfile).expect("create dotfile symlink");
    fs_ops::atomic_write_file(&linked_dotfile, b"new=2\n").expect("atomic write through dotfile symlink");
    assert!(
        fs::symlink_metadata(&linked_dotfile)
            .expect("lstat symlink")
            .file_type()
            .is_symlink(),
        "atomic_write_file must preserve symlinked dotfile"
    );
    assert_eq!(
        fs::read_to_string(&real_dotfile).expect("read target"),
        "new=2\n"
    );

    let dangling = tmp.join("dangling.ini");
    symlink(tmp.join("does_not_exist.ini"), &dangling).expect("create dangling symlink");
    assert!(
        fs_ops::atomic_write_file(&dangling, b"bad").is_err(),
        "atomic_write_file must refuse dangling symlink"
    );

    // 2. set_executable and set_unix_mode refuse symlinks
    assert!(fs_ops::set_executable(&linked_dotfile, true).is_err());
    assert!(fs_ops::set_unix_mode(&linked_dotfile, 0o644).is_err());

    // 3. open_nosymlink refuses symlinks
    assert!(fs_ops::open_nosymlink(&linked_dotfile).is_err());

    // 4. extract_archive refuses symlinked archives
    let real_tar = tmp.join("real.tar");
    fs::write(&real_tar, b"not-even-a-tar").expect("write dummy tar");
    let symlink_tar = tmp.join("link.tar");
    symlink(&real_tar, &symlink_tar).expect("create symlinked archive");
    let extract_res =
        archives::extract_archive_with_mode(&symlink_tar, archives::ExtractMode::Here);
    assert!(
        extract_res.is_err(),
        "extract_archive must refuse symlinked archive"
    );

    // 5. .desktop scanner skips symlinked subdirectories
    let apps_root = tmp.join("applications");
    let outside_dir = tmp.join("outside_apps");
    fs::create_dir_all(&apps_root).expect("create apps root");
    fs::create_dir_all(&outside_dir).expect("create outside apps dir");
    fs::write(
        outside_dir.join("evil.desktop"),
        "[Desktop Entry]\nType=Application\nName=Evil\nExec=true\nMimeType=text/plain;\n",
    )
    .expect("write outside desktop file");
    symlink(&outside_dir, apps_root.join("linked_sub")).expect("create symlinked dir");
    let discovered = open_with::scan_desktop_dirs(&[apps_root]);
    assert!(
        discovered.is_empty(),
        "scan_desktop_dirs must skip symlinked subdirectories, found: {discovered:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn cwe78_command_injection_matrix() {
    // 1. custom_actions safely single-quotes nested backticks, $(), and quotes
    let dir = Path::new("/tmp/qa-dir");
    let evil_file = PathBuf::from("/tmp/qa-dir/a'$(id)`whoami`;rm -rf /.txt");
    let expanded = custom_actions::expand_action_command("echo %f", dir, &[evil_file]);
    assert!(
        !expanded.contains("echo /tmp/qa-dir/a'$(id)"),
        "unquoted metacharacters must not appear in expanded command: {expanded}"
    );
    assert!(
        expanded.contains("'\\''"),
        "embedded single quote must be POSIX-escaped: {expanded}"
    );

    // 2. terminal_panel build_sync_cd_command rejects control bytes & fish escapes `\`
    for bad in [
        "/tmp/a\x15b",
        "/tmp/a\nb",
        "/tmp/a\rb",
        "/tmp/a\x1bb",
        "/tmp/a\x03b",
        "/tmp/a\x7fb",
    ] {
        assert!(
            terminal_panel::build_sync_cd_command(Path::new(bad)).is_none(),
            "build_sync_cd_command must reject control byte in {bad:?}"
        );
    }
    let fish_cmd = terminal_panel::build_sync_cd_command_for_shell(
        Path::new(r"/tmp/dir\evil'quote"),
        true,
    )
    .expect("fish cd command");
    let fish_str = String::from_utf8(fish_cmd).expect("valid utf-8 fish cd");
    assert!(
        fish_str.contains(r"\\") && fish_str.contains(r"\'"),
        "fish cd must escape backslash and single quote: {fish_str:?}"
    );

    // 3. remote.rs rejects CR, LF, and NUL in URIs
    for bad_uri in [
        "sftp://host/path\nid",
        "sftp://host/path\rid",
        "sftp://host/path\x00id",
    ] {
        assert!(
            remote::validate_remote_uri(bad_uri).is_err(),
            "validate_remote_uri must reject control char in {bad_uri:?}"
        );
    }

    // 4. open_with::set_default_app rejects control chars, semicolons, and equals
    for (mime, app_id) in [
        ("text/plain\nid", "app.desktop"),
        ("text/plain;evil", "app.desktop"),
        ("text/plain=evil", "app.desktop"),
        ("text/plain", "app.desktop\nid"),
        ("text/plain", "app;evil.desktop"),
        ("text/plain", "app=evil.desktop"),
    ] {
        assert!(
            open_with::set_default_app(mime, app_id).is_err(),
            "set_default_app must reject ({mime:?}, {app_id:?})"
        );
    }
}

#[cfg(unix)]
#[test]
fn cwe400_resource_exhaustion_and_fifo_safety() {
    let tmp = unique_temp_dir("cwe400");

    // 1. Oversized .desktop file (> 1 MiB) skipped cleanly
    let apps_dir = tmp.join("apps");
    fs::create_dir_all(&apps_dir).expect("create apps dir");
    let mut huge_desktop =
        String::from("[Desktop Entry]\nType=Application\nName=Huge\nExec=true\nComment=");
    huge_desktop.push_str(&"A".repeat(1024 * 1024 + 128));
    huge_desktop.push('\n');
    fs::write(apps_dir.join("huge.desktop"), huge_desktop).expect("write huge .desktop");
    assert!(
        open_with::scan_desktop_dirs(&[apps_dir]).is_empty(),
        "oversized .desktop (>1 MiB) must be skipped"
    );

    // 2. Oversized theme JSON (> 1 MiB) skipped cleanly
    let huge_theme = tmp.join("huge_theme.json");
    let mut huge_json = String::from("{\"primary\":\"#112233\",\"pad\":\"");
    huge_json.push_str(&"B".repeat(1024 * 1024 + 128));
    huge_json.push_str("\"}");
    fs::write(&huge_theme, huge_json).expect("write huge theme JSON");
    assert!(
        theme::read_bounded_string(&huge_theme, theme::MAX_THEME_CONFIG_BYTES).is_none(),
        "oversized theme JSON (>1 MiB) must be skipped"
    );

    // 3. FIFO rejected immediately without blocking/hanging
    let fifo_path = tmp.join("trap.fifo");
    let c_fifo =
        std::ffi::CString::new(fifo_path.as_os_str().as_bytes()).expect("valid CString for fifo");
    let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed");

    let regular_file = tmp.join("regular.txt");
    fs::write(&regular_file, "hello\n").expect("write regular file");

    let started = Instant::now();
    assert!(open_with::read_desktop_file_capped(&fifo_path).is_none());
    assert!(theme::read_bounded_string(&fifo_path, theme::MAX_THEME_CONFIG_BYTES).is_none());
    assert!(
        diff::compute_file_diff_with_options(&fifo_path, &regular_file, diff::DiffOptions::default())
            .is_err()
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "FIFO checks must return immediately without hanging"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[cfg(unix)]
#[test]
fn concurrency_atomic_write_and_trash_and_cmd_drawer_stress() {
    let tmp = unique_temp_dir("concurrency");

    // 1. 4 concurrent writers x 25 atomic_write_file calls + live reader integrity check
    let cfg_path = tmp.join("shared_config.ini");
    let initial = format!("thread-0-iter-00-{}\n", "X".repeat(4000));
    let expected_len = initial.len();
    fs_ops::atomic_write_file(&cfg_path, initial.as_bytes()).expect("seed shared config");

    let done = Arc::new(AtomicBool::new(false));
    let reader_path = cfg_path.clone();
    let reader_done = Arc::clone(&done);
    let reader = thread::spawn(move || {
        let mut reads = 0usize;
        while !reader_done.load(AtomicOrdering::Relaxed) {
            if let Ok(content) = fs::read_to_string(&reader_path) {
                assert_eq!(
                    content.len(),
                    expected_len,
                    "observed torn/corrupted read of length {} (expected {expected_len})",
                    content.len()
                );
                assert!(content.starts_with("thread-") && content.ends_with('\n'));
                reads += 1;
            }
        }
        reads
    });

    let mut writers = Vec::new();
    for tid in 0..4usize {
        let p = cfg_path.clone();
        writers.push(thread::spawn(move || {
            for iter in 0..25usize {
                let payload = format!("thread-{tid}-iter-{iter:02}-{}\n", "X".repeat(4000));
                fs_ops::atomic_write_file(&p, payload.as_bytes()).expect("concurrent atomic write");
            }
        }));
    }
    for w in writers {
        w.join().expect("writer thread panicked");
    }
    done.store(true, AtomicOrdering::Relaxed);
    let _ = reader.join().expect("reader thread panicked");

    // 2. 4 threads concurrently trashing distinct files into the same isolated Trash root
    let trash_root = tmp.join("Trash");
    let work_dir = tmp.join("work");
    fs::create_dir_all(&work_dir).expect("create work dir");

    let mut trash_handles = Vec::new();
    for tid in 0..4usize {
        let t_root = trash_root.clone();
        let w_dir = work_dir.clone();
        trash_handles.push(thread::spawn(move || {
            let mut entries = Vec::new();
            for i in 0..5usize {
                let f = w_dir.join(format!("item_{tid}_{i}.txt"));
                let body = format!("payload-{tid}-{i}");
                fs::write(&f, &body).expect("write trashable file");
                let id = trash_ops::trash_item_in(&f, &t_root).expect("trash_item_in");
                entries.push((id, f, body));
            }
            entries
        }));
    }
    for h in trash_handles {
        let entries = h.join().expect("trash worker panicked");
        for (id, orig_path, expected_body) in entries {
            let restored = trash_ops::restore_trash_entry(&id).expect("restore_trash_entry");
            assert_eq!(restored, orig_path);
            assert_eq!(
                fs::read_to_string(&restored).expect("read restored file"),
                expected_body
            );
        }
    }

    // 3. CmdRunner rapid supersede/cancel storm + clean drop with zero hang
    let started = Instant::now();
    {
        let runner = cmd_drawer::CmdRunner::spawn(egui::Context::default());
        for i in 0..15usize {
            let cmd = if i % 2 == 0 {
                format!("echo qa-storm-{i}")
            } else {
                "sleep 5".to_owned()
            };
            runner.run(work_dir.clone(), cmd);
        }
        runner.cancel();
        let _ = runner.drain();
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "CmdRunner storm/cancel/drop took too long: {:?}",
        started.elapsed()
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn fuzz_exif_parser() {
    let mut rng = FuzzRng::new(0xE01F_CAFE_2027);
    let seeds: &[&[u8]] = &[
        // Minimal little-endian TIFF header + 1 IFD entry
        b"II\x2a\x00\x08\x00\x00\x00\x01\x00\x0f\x01\x02\x00\x05\x00\x00\x00\x1a\x00\x00\x00\x00\x00\x00\x00Test\x00",
        // Minimal big-endian TIFF header
        b"MM\x00\x2a\x00\x00\x00\x08\x00\x01\x01\x0f\x00\x02\x00\x00\x00\x05\x00\x00\x00\x1a\x00\x00\x00\x00Test\x00",
        // JPEG SOI + APP1 EXIF header wrapping TIFF
        b"\xff\xd8\xff\xe1\x00\x28Exif\x00\x00II\x2a\x00\x08\x00\x00\x00\x01\x00\x12\x01\x03\x00\x01\x00\x00\x00\x06\x00\x00\x00\x00\x00\x00\x00\xff\xd9",
        // Self-referential IFD loop + huge count
        b"II\x2a\x00\x08\x00\x00\x00\xff\xff\x69\x87\x04\x00\x01\x00\x00\x00\x08\x00\x00\x00\x08\x00\x00\x00",
        // Zero denominator rational
        b"II\x2a\x00\x08\x00\x00\x00\x01\x00\x9a\x82\x05\x00\x01\x00\x00\x00\x1a\x00\x00\x00\x00\x00\x00\x00\x01\x00\x00\x00\x00\x00\x00\x00",
        // Empty / truncated
        b"",
        b"\xff\xd8\xff\xe1\xff\xffExif\x00\x00",
    ];
    for s in seeds {
        let _ = metadata::parse_exif_from_bytes(s);
    }
    for _ in 0..1000 {
        let seed = seeds[rng.next_usize(seeds.len())];
        let mut buf = mutate_bytes(seed, &mut rng);
        if buf.len() > 4096 {
            buf.truncate(4096);
        }
        let _ = metadata::parse_exif_from_bytes(&buf);
    }
}

#[test]
fn fuzz_image_and_png_chunks() {
    let mut rng = FuzzRng::new(0x1337_506E_6700);
    // Forged PNG decompression bomb (100000 x 100000 IHDR) must be rejected by image_decode_limits.
    let bomb_png: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a,
        0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D', b'R',
        0x00, 0x01, 0x86, 0xa0, // width = 100,000
        0x00, 0x01, 0x86, 0xa0, // height = 100,000
        0x08, 0x06, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00,
    ];
    assert!(
        thumbs::decode_image_from_memory_limited(bomb_png).is_err(),
        "forged 100000x100000 PNG IHDR must be rejected by image_decode_limits"
    );

    let seeds: &[&[u8]] = &[
        bomb_png,
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc\xf8\xcf\xc0\x00\x00\x03\x01\x01\x00\x18\xdd\x8d\xb0\x00\x00\x00\x00IEND\xaeB`\x82",
        b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00\xff\xd9",
        b"GIF89a\x01\x00\x01\x00\x80\x00\x00\xff\xff\xff\x00\x00\x00!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;",
        b"BM\x3a\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00\x28\x00\x00\x00\x01\x00\x00\x00\x01\x00\x00\x00\x01\x00\x18\x00\x00\x00\x00\x00\x04\x00\x00\x00",
        b"RIFF\x1a\x00\x00\x00WEBPVP8 \x0e\x00\x00\x00\x30\x01\x00\x9d\x01\x2a\x01\x00\x01\x00",
        b"\x00\x00\x01\x00\x01\x00\x01\x01\x00\x00\x01\x00\x20\x00\x00\x00\x00\x00\x16\x00\x00\x00",
    ];
    for _ in 0..800 {
        let seed = seeds[rng.next_usize(seeds.len())];
        let mut buf = mutate_bytes(seed, &mut rng);
        if buf.len() > 2048 {
            buf.truncate(2048);
        }
        let _ = thumbs::decode_image_from_memory_limited(&buf);
        let _ = thumbs::is_mpeg_ts_bytes(&buf);
    }
    let _ = thumbs::is_mpeg_ts_bytes(&[]);
    let _ = thumbs::is_mpeg_ts_bytes(&[0x47; 377]);
}

#[cfg(unix)]
#[test]
fn fuzz_drives_parsers() {
    let mut rng = FuzzRng::new(0xD81F_E512_3456);
    let gio_seeds = [
        "Drive(0): Pixel 8\n  Type: GProxyDrive\n  Volume(0): Android\n    Type: GProxyVolume\n    activation_root=mtp://Google_Pixel_8_123/\n    ids: usb:001,004\n    Mount(0): Android\n      default_location=mtp://Google_Pixel_8_123/\n",
        "Volume(0): iPhone\n  activation_root=afc://00008110-ABCD/\n  unix-device=/dev/bus/usb/002/009\n",
        "Mount(0): Camera\n  default_location=gphoto2://[usb:001,007]/\n",
        "Mounted /dev/sdb1 at /run/media/user/USB Drive.\n",
        "Error mounting /dev/sdb1: GDBus.Error:org.freedesktop.UDisks2.Error.DeviceBusy: target is busy",
    ];
    for _ in 0..800 {
        let seed = gio_seeds[rng.next_usize(gio_seeds.len())];
        let mut raw = mutate_bytes(seed.as_bytes(), &mut rng);
        if raw.len() > 1024 {
            raw.truncate(1024);
        }
        let text = String::from_utf8_lossy(&raw);
        let _ = drives::parse_gio_portable_volumes(&text, None);
        let _ = drives::parse_usb_bus_dev_from_str(&text);
        let _ = drives::parse_udisksctl_mount_output(&text);
        let _ = drives::translate_drive_error(&text, "mount");
        let _ = drives::is_busy_error(&text);
    }
}

#[cfg(unix)]
#[test]
fn cwe367_toctou_and_transfer_guards() {
    let tmp = unique_temp_dir("cwe367");
    let src_dir = tmp.join("src");
    let dst_dir = tmp.join("dst");
    fs::create_dir_all(&src_dir).expect("create src_dir");
    fs::create_dir_all(&dst_dir).expect("create dst_dir");

    // 1. Source disappears at conflict prompt before Overwrite -> old destination preserved intact.
    let src_file = src_dir.join("notes.txt");
    let dst_file = dst_dir.join("notes.txt");
    fs::write(&src_file, b"new-content").unwrap();
    fs::write(&dst_file, b"old-content").unwrap();
    let mut tx = transfer::ActiveTransfer::spawn(
        transfer::TransferOp::Copy,
        vec![src_file.clone()],
        dst_dir.clone(),
        egui::Context::default(),
    );
    let mut saw_conflict = false;
    for _ in 0..100 {
        if let Some(transfer::TransferEvent::Finished { .. }) = tx.poll() {
            break;
        }
        if tx.pending_conflict.is_some() {
            saw_conflict = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_conflict, "expected conflict prompt for notes.txt");
    let relocated = src_dir.join("relocated.txt");
    fs::rename(&src_file, &relocated).unwrap();
    tx.resolve_conflict(transfer::ConflictAction::Overwrite, false);
    let mut finished = None;
    for _ in 0..100 {
        if let Some(ev) = tx.poll() {
            finished = Some(ev);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    match finished.expect("transfer should finish") {
        transfer::TransferEvent::Finished { ok_count, errors, .. } => {
            assert_eq!(ok_count, 0, "vanished source must produce 0 ok_count");
            assert!(!errors.is_empty(), "vanished source must report an error");
        }
    }
    assert_eq!(fs::read(&dst_file).unwrap(), b"old-content");
    assert_eq!(fs::read(&relocated).unwrap(), b"new-content");

    // 2. Non-empty folder Overwrite (SAFE-04) cannot advertise overwrite or erase dst dir.
    let s_folder = src_dir.join("folder");
    let d_folder = dst_dir.join("folder");
    fs::create_dir_all(&s_folder).unwrap();
    fs::create_dir_all(&d_folder).unwrap();
    fs::write(s_folder.join("a.txt"), b"src-a").unwrap();
    fs::write(d_folder.join("keep.txt"), b"precious").unwrap();
    let mut tx_dir = transfer::ActiveTransfer::spawn(
        transfer::TransferOp::Copy,
        vec![s_folder],
        dst_dir.clone(),
        egui::Context::default(),
    );
    let mut saw_dir_conflict = false;
    for _ in 0..100 {
        if tx_dir.poll().is_some() {
            break;
        }
        if let Some(ref c) = tx_dir.pending_conflict {
            assert!(!c.can_overwrite, "SAFE-04: non-empty folder must never allow Overwrite");
            saw_dir_conflict = true;
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(saw_dir_conflict, "expected folder conflict prompt");
    tx_dir.resolve_conflict(transfer::ConflictAction::Overwrite, true);
    for _ in 0..100 {
        if tx_dir.poll().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read(d_folder.join("keep.txt")).unwrap(), b"precious");

    // 3. Copy/Move into own descendant via symlink alias is refused cleanly.
    let nested = src_dir.join("nested");
    let alias = tmp.join("nested_alias");
    fs::create_dir_all(nested.join("inner")).unwrap();
    symlink(&nested, &alias).unwrap();
    let mut tx_self = transfer::ActiveTransfer::spawn(
        transfer::TransferOp::Move,
        vec![nested.clone()],
        alias.join("inner"),
        egui::Context::default(),
    );
    let mut self_ev = None;
    for _ in 0..100 {
        if let Some(ev) = tx_self.poll() {
            self_ev = Some(ev);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    match self_ev.expect("self-descendant transfer should finish") {
        transfer::TransferEvent::Finished { ok_count, errors, .. } => {
            assert_eq!(ok_count, 0);
            assert!(!errors.is_empty());
        }
    }
    assert!(nested.is_dir());

    let _ = fs::remove_dir_all(&tmp);
}
