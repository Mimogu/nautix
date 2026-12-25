use std::cmp::Ordering;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

use chrono::{DateTime, Local};

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mode: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Size,
    Modified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

impl SortOrder {
    pub fn toggle(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }
}

pub fn read_directory(
    dir: &Path,
    show_hidden: bool,
    filter: &str,
    sort_col: SortColumn,
    sort_order: SortOrder,
) -> Result<Vec<FileEntry>, String> {
    let read_dir = fs::read_dir(dir).map_err(|e| format!("Cannot open {}: {e}", dir.display()))?;
    let filter_lower = filter.trim().to_lowercase();
    let mut entries = Vec::new();

    for entry_res in read_dir {
        let Ok(entry) = entry_res else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !filter_lower.is_empty() && !name.to_lowercase().contains(&filter_lower) {
            continue;
        }

        // Use symlink_metadata so broken symlinks still appear safely.
        let sym_meta = fs::symlink_metadata(&path).ok();
        let is_symlink = sym_meta
            .as_ref()
            .is_some_and(|m| m.file_type().is_symlink());

        // For symlinks, follow target to know whether it points to a directory.
        let meta = if is_symlink {
            fs::metadata(&path).ok().or(sym_meta)
        } else {
            sym_meta
        };

        let (is_dir, size, modified, mode) = match meta {
            Some(m) => (
                m.is_dir(),
                if m.is_dir() { 0 } else { m.len() },
                m.modified().ok(),
                m.permissions().mode(),
            ),
            None => (false, 0, None, 0),
        };

        entries.push(FileEntry {
            path,
            name,
            is_dir,
            is_symlink,
            size,
            modified,
            mode,
        });
    }

    sort_entries(&mut entries, sort_col, sort_order);
    Ok(entries)
}

pub fn compare_natural_ci(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut ia = 0;
    let mut ib = 0;

    while ia < ab.len() && ib < bb.len() {
        if ab[ia].is_ascii_digit() && bb[ib].is_ascii_digit() {
            let a_start = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let b_start = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }

            let a_run = &ab[a_start..ia];
            let b_run = &bb[b_start..ib];

            let a_lz = a_run.iter().take_while(|&&c| c == b'0').count();
            let b_lz = b_run.iter().take_while(|&&c| c == b'0').count();
            let a_sig = &a_run[a_lz..];
            let b_sig = &b_run[b_lz..];

            let ord = a_sig
                .len()
                .cmp(&b_sig.len())
                .then_with(|| a_sig.cmp(b_sig))
                .then_with(|| a_lz.cmp(&b_lz));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ca = ab[ia].to_ascii_lowercase();
            let cb = bb[ib].to_ascii_lowercase();
            let ord = ca.cmp(&cb);
            if ord != Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }

    (ab.len() - ia)
        .cmp(&(bb.len() - ib))
        .then_with(|| a.cmp(b))
}

pub fn sort_entries(entries: &mut [FileEntry], col: SortColumn, order: SortOrder) {
    entries.sort_by(|a, b| {
        // Always keep folders grouped above files.
        match (a.is_dir, b.is_dir) {
            (true, false) => return Ordering::Less,
            (false, true) => return Ordering::Greater,
            _ => {}
        }

        let ord = match col {
            SortColumn::Name => compare_natural_ci(&a.name, &b.name),
            SortColumn::Size => a
                .size
                .cmp(&b.size)
                .then_with(|| compare_natural_ci(&a.name, &b.name)),
            SortColumn::Modified => a
                .modified
                .cmp(&b.modified)
                .then_with(|| compare_natural_ci(&a.name, &b.name)),
        };

        match order {
            SortOrder::Asc => ord,
            SortOrder::Desc => ord.reverse(),
        }
    });
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    format!("{val:.1} {}", UNITS[idx])
}

pub fn format_permissions(mode: u32, is_dir: bool, is_symlink: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_symlink {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    });
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 0o7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

pub fn format_modified(time: Option<SystemTime>) -> String {
    match time {
        Some(t) => {
            let dt: DateTime<Local> = t.into();
            dt.format("%Y-%m-%d %H:%M").to_string()
        }
        None => "-".to_owned(),
    }
}

fn split_stem_and_ext(file_name: &str) -> (&str, Option<&str>) {
    const COMPOUND_EXTS: &[&str] = &[".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar.lz4"];

    for compound in COMPOUND_EXTS {
        if file_name.len() > compound.len() {
            let split_at = file_name.len() - compound.len();
            if file_name.is_char_boundary(split_at) {
                let (stem, tail) = file_name.split_at(split_at);
                if !stem.is_empty() && tail.eq_ignore_ascii_case(compound) {
                    return (stem, Some(&tail[1..]));
                }
            }
        }
    }

    let path_obj = Path::new(file_name);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    let ext = path_obj.extension().and_then(|s| s.to_str());
    (stem, ext)
}

/// Returns a non-colliding destination path inside `target_dir` for `file_name`.
pub fn unique_destination(target_dir: &Path, file_name: &str) -> PathBuf {
    let candidate = target_dir.join(file_name);
    if !candidate.exists() && fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }

    let (stem, ext) = split_stem_and_ext(file_name);

    for n in 1u32..10_000 {
        let suffix = if n == 1 {
            " (copy)".to_owned()
        } else {
            format!(" (copy {n})")
        };
        let new_name = match ext {
            Some(e) if !stem.is_empty() => format!("{stem}{suffix}.{e}"),
            _ => format!("{file_name}{suffix}"),
        };
        let next = target_dir.join(new_name);
        if !next.exists() && fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    target_dir.join(format!("{file_name}.copy"))
}

fn is_same_or_descendant(src: &Path, dst: &Path) -> bool {
    let Ok(canon_src) = fs::canonicalize(src) else {
        return false;
    };
    for ancestor in dst.ancestors() {
        if let Ok(canon_anc) = fs::canonicalize(ancestor) {
            return canon_anc.starts_with(&canon_src);
        }
    }
    false
}

pub fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let link_target = fs::read_link(src)?;
        std::os::unix::fs::symlink(link_target, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        // Prevent copying a directory inside itself.
        if is_same_or_descendant(src, dst) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot copy a folder into itself",
            ));
        }

        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_dst = dst.join(entry.file_name());
            copy_recursive(&entry.path(), &child_dst)?;
        }
        fs::set_permissions(dst, meta.permissions())?;
        Ok(())
    } else if meta.is_file() {
        fs::copy(src, dst)?;
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Cannot copy special file: {}", src.display()),
        ))
    }
}

pub fn move_item(src: &Path, dst: &Path) -> io::Result<()> {
    if src == dst {
        return Ok(());
    }
    if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && is_same_or_descendant(src, dst) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot move a folder into itself",
        ));
    }
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            // EXDEV: cross-device link; fall back to copy + remove.
            copy_recursive(src, dst)?;
            delete_permanently(src)
        }
        Err(e) => Err(e),
    }
}

pub fn trash_item(path: &Path) -> Result<(), String> {
    trash::delete(path).or_else(|direct_err| {
        crate::portals::trash_via_portal(path)
            .map_err(|portal_err| format!("Trash failed for {}: {direct_err} ({portal_err})", path.display()))
    })
}

pub fn delete_permanently(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

pub fn open_with_default_app(path: &Path) -> Result<(), String> {
    Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to launch xdg-open: {e}"))?;
    Ok(())
}

/// Detect user-relevant mounted filesystems from `/proc/mounts`.
pub fn detect_mounts() -> Vec<(String, PathBuf)> {
    let Ok(content) = fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    let mut mounts = Vec::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let (Some(dev), Some(raw_mount), Some(fs_type)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };

        if !dev.starts_with("/dev/") && fs_type != "fuse.sshfs" && fs_type != "cifs" && fs_type != "nfs"
        {
            continue;
        }
        let mount_str = unescape_mount_path(raw_mount);
        let path = PathBuf::from(&mount_str);

        if mount_str == "/" {
            mounts.push(("Root (/)".to_owned(), path));
        } else if mount_str.starts_with("/run/media/")
            || mount_str.starts_with("/media/")
            || mount_str.starts_with("/mnt/")
        {
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| mount_str.clone());
            mounts.push((label, path));
        }
    }
    mounts
}

fn unescape_mount_path(raw: &str) -> String {
    raw.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = PathBuf::from("/var/tmp/pip-scratch/opencode")
            .join(format!("rust-fm-test-{label}-{nanos}-{seq}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn formats_sizes_and_permissions() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1024 * 1024 * 3 / 2), "1.5 MiB");
        assert_eq!(format_permissions(0o755, true, false), "drwxr-xr-x");
        assert_eq!(format_permissions(0o644, false, false), "-rw-r--r--");
        assert_eq!(format_permissions(0o777, false, true), "lrwxrwxrwx");
    }

    #[test]
    fn unique_destination_avoids_overwrite() {
        let dir = make_temp_dir("unique");
        let first = dir.join("notes.txt");
        fs::write(&first, "hi").unwrap();

        let second = unique_destination(&dir, "notes.txt");
        assert_eq!(second.file_name().unwrap(), "notes (copy).txt");
        fs::write(&second, "hi2").unwrap();

        let third = unique_destination(&dir, "notes.txt");
        assert_eq!(third.file_name().unwrap(), "notes (copy 2).txt");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_destination_handles_compound_archives_and_dotfiles() {
        let dir = make_temp_dir("unique-compound");

        for ext in [".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar.lz4"] {
            let name = format!("backup{ext}");
            fs::write(dir.join(&name), "archive").unwrap();

            let first_copy = unique_destination(&dir, &name);
            assert_eq!(
                first_copy.file_name().unwrap(),
                format!("backup (copy){ext}").as_str()
            );
            fs::write(&first_copy, "archive2").unwrap();

            let second_copy = unique_destination(&dir, &name);
            assert_eq!(
                second_copy.file_name().unwrap(),
                format!("backup (copy 2){ext}").as_str()
            );
        }

        fs::write(dir.join(".bashrc"), "export PATH=$PATH").unwrap();
        let dot_copy = unique_destination(&dir, ".bashrc");
        assert_eq!(dot_copy.file_name().unwrap(), ".bashrc (copy)");
        fs::write(&dot_copy, "copy").unwrap();
        let dot_copy_2 = unique_destination(&dir, ".bashrc");
        assert_eq!(dot_copy_2.file_name().unwrap(), ".bashrc (copy 2)");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn natural_ci_sorting_orders_numbers_and_breaks_case_ties_deterministically() {
        assert_eq!(
            compare_natural_ci("file2.txt", "file10.txt"),
            Ordering::Less
        );
        assert_eq!(
            compare_natural_ci("file10.txt", "file2.txt"),
            Ordering::Greater
        );
        assert_eq!(
            compare_natural_ci("file1.txt", "file01.txt"),
            Ordering::Less
        );
        assert_eq!(
            compare_natural_ci("file00.txt", "file1.txt"),
            Ordering::Less
        );
        assert_eq!(compare_natural_ci("0", "00"), Ordering::Less);
        assert_eq!(compare_natural_ci("Alpha", "alpha"), Ordering::Less);
        assert_eq!(compare_natural_ci("alpha", "Alpha"), Ordering::Greater);
        assert_eq!(compare_natural_ci("alpha", "alpha"), Ordering::Equal);
        assert_eq!(
            compare_natural_ci("File2.txt", "file10.txt"),
            Ordering::Less
        );

        let mut names = vec![
            "file10.txt",
            "file2.txt",
            "File1.txt",
            "file01.txt",
            "file1.txt",
            "Alpha.txt",
            "alpha.txt",
            "beta.txt",
        ];
        names.sort_by(|a, b| compare_natural_ci(a, b));
        assert_eq!(
            names,
            vec![
                "Alpha.txt",
                "alpha.txt",
                "beta.txt",
                "File1.txt",
                "file1.txt",
                "file01.txt",
                "file2.txt",
                "file10.txt",
            ]
        );

        // Verify strict total order properties (antisymmetry + transitivity).
        let samples = [
            "", "!", "0", "00", "1", "01", "2", "002", "10", "A", "a", "A1", "a1", "a01", "a2",
            "a10", "a-1", "a_1", "~",
        ];
        for &x in &samples {
            assert_eq!(compare_natural_ci(x, x), Ordering::Equal);
            for &y in &samples {
                let xy = compare_natural_ci(x, y);
                let yx = compare_natural_ci(y, x);
                assert_eq!(xy, yx.reverse());
                for &z in &samples {
                    let yz = compare_natural_ci(y, z);
                    let xz = compare_natural_ci(x, z);
                    if xy == Ordering::Less && yz == Ordering::Less {
                        assert_eq!(xz, Ordering::Less, "transitivity failed for {x}, {y}, {z}");
                    }
                }
            }
        }
    }

    #[test]
    fn copy_and_move_reject_self_subdirectory_and_preserve_dir_mode() {
        let dir = make_temp_dir("self-copy");
        let src_dir = dir.join("parent");
        let sub_dir = src_dir.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("item.txt"), "data").unwrap();
        fs::set_permissions(&src_dir, fs::Permissions::from_mode(0o750)).unwrap();

        let copy_into_child = copy_recursive(&src_dir, &src_dir.join("copy"));
        assert_eq!(
            copy_into_child.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let copy_into_nested = copy_recursive(&src_dir, &src_dir.join("sub").join("deep").join("copy"));
        assert_eq!(
            copy_into_nested.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let move_into_child = move_item(&src_dir, &src_dir.join("moved"));
        assert_eq!(
            move_into_child.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let move_into_nested = move_item(&src_dir, &src_dir.join("sub").join("deep").join("moved"));
        assert_eq!(
            move_into_nested.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let dst_dir = dir.join("parent_copy");
        copy_recursive(&src_dir, &dst_dir).unwrap();
        assert_eq!(
            fs::metadata(&dst_dir).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("sub").join("item.txt")).unwrap(),
            "data"
        );

        // Special files (FIFOs) must return Unsupported instead of blocking.
        let fifo_path = dir.join("test.fifo");
        if Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .is_ok_and(|s| s.success())
        {
            let fifo_err = copy_recursive(&fifo_path, &dir.join("fifo_copy")).unwrap_err();
            assert_eq!(fifo_err.kind(), io::ErrorKind::Unsupported);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_move_and_directory_sorting() {
        let dir = make_temp_dir("ops");
        fs::create_dir(dir.join("beta_dir")).unwrap();
        fs::write(dir.join("alpha.txt"), "hello").unwrap();
        fs::write(dir.join(".hidden"), "secret").unwrap();

        let visible = read_directory(&dir, false, "", SortColumn::Name, SortOrder::Asc).unwrap();
        assert_eq!(visible.len(), 2);
        // Folder must come before file even though 'b' > 'a'.
        assert_eq!(visible[0].name, "beta_dir");
        assert_eq!(visible[1].name, "alpha.txt");

        let with_hidden = read_directory(&dir, true, "", SortColumn::Name, SortOrder::Asc).unwrap();
        assert_eq!(with_hidden.len(), 3);

        let copied = dir.join("alpha_copy.txt");
        copy_recursive(&dir.join("alpha.txt"), &copied).unwrap();
        assert_eq!(fs::read_to_string(&copied).unwrap(), "hello");

        let moved = dir.join("alpha_moved.txt");
        move_item(&copied, &moved).unwrap();
        assert!(!copied.exists());
        assert_eq!(fs::read_to_string(&moved).unwrap(), "hello");

        let _ = fs::remove_dir_all(&dir);
    }
}
