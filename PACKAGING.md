# Packaging & Cross-Platform Guide for `nautix` (Nautix)

This document covers build/runtime dependencies, Arch Linux AUR packaging (`PKGBUILD` + `.desktop` + `.svg`), and a complete module-by-module Windows portability audit based on the current Nautix codebase.

---

## 1. Build & Runtime Dependencies

### Build Dependencies
- **Rust toolchain**: `rust >= 1.85` (Rust **Edition 2024**, `cargo`)
- **Linux system libraries** (for `eframe` / `egui` Wayland + X11 + OpenGL/glow):
  - Arch Linux: `gcc-libs`, `glibc`, `libxkbcommon`, `wayland`, `libx11`, `libxcursor`, `libxi`, `libxrandr`, `libglvnd`
  - Debian/Ubuntu: `build-essential`, `libxkbcommon-dev`, `libwayland-dev`, `libx11-dev`, `libxcursor-dev`, `libxi-dev`, `libxrandr-dev`, `libgl1-mesa-dev`

### Runtime Dependencies (Minimal & Dynamic)
Nautix only hard-links `glibc`, `libm`, and `libgcc_s` on Linux; display backends (`libX11` vs `libwayland-client`) and GPU libraries are loaded dynamically (`dlopen`) at runtime so **X11-only users never need Wayland** and **Wayland-only users never need X11**.

| Dependency | Arch Package | Purpose |
| :--- | :--- | :--- |
| GPU / Keyboard | `libglvnd`, `libxkbcommon` | Native GPU rendering (`eframe`/`wgpu`) and keyboard handling |
| Display Server (pick your session) | `libx11` (X11) **or** `wayland` (Wayland) | Loaded dynamically via `dlopen` based on active session |

### Optional Desktop Services & Runtime Tools (Graceful Degradation)
Nautix dynamically detects installed Linux desktop services and CLI/GUI tools at startup (`src/sys_caps.rs`) and never crashes if any optional service or tool is absent; each feature falls back cleanly or disables only that capability:

| Tool / Binary | Arch Package | Feature & Module |
| :--- | :--- | :--- |
| GLib / GIO | `glib2` | `gio info` MIME detection, `gio mime` default apps, `gio launch` (`src/open_with.rs`, `src/fs_ops.rs`, `src/remote.rs`) |
| D-Bus / XDG Desktop Portals | `xdg-desktop-portal` | Portal `OpenFile` / `Trash` integration (`src/portals.rs` via `ashpd`) |
| UDisks2 | `udisks2` | Removable drive detection, mount, unmount, and safe power-off (`src/drives.rs`) |
| `ffmpegthumbnailer` | `ffmpegthumbnailer` | Fast video thumbnail generation (`src/thumbs.rs`; falls back to `ffmpeg`) |
| `ffmpeg`, `ffprobe` | `ffmpeg` | Video thumbnail fallback, video duration badges, media preview metadata (`src/thumbs.rs`, `src/preview.rs`) |
| `pdftoppm`, `pdfinfo` | `poppler` | PDF thumbnails & multi-page PDF preview/Quick Look (`src/thumbs.rs`, `src/preview.rs`) |
| `rsvg-convert` | `librsvg` | Crisp SVG thumbnail rendering (`src/thumbs.rs`) |
| `rg` (ripgrep) | `ripgrep` | High-speed inside-file content search (`src/content_search.rs`; has pure-Rust fallback) |
| `wl-copy` / `wl-paste` | `wl-clipboard` | Wayland native clipboard & file-URI copy/paste (`src/fs_ops.rs`) |
| `xclip` | `xclip` | X11 clipboard fallback (`src/fs_ops.rs`) |
| `gvfs` (`gio mount`) | `gvfs`, `gvfs-smb`, `gvfs-mtp` | Network & phone mounts (`sftp://`, `smb://`, `dav://`, `mtp://`) (`src/remote.rs`) |
| `xdg-open`, `xdg-mime` | `xdg-utils` | Fallback app launcher & default-app setter when `gio` is unavailable (`src/fs_ops.rs`, `src/open_with.rs`) |
| `zip`, `unzip` | `zip`, `unzip` | `.zip` creation, extraction, and archive peek (`src/archives.rs`, `src/fs_ops.rs`) |
| `tar`, `zstd` | `tar`, `zstd` | `.tar.gz` / `.tar.zst` archive creation, extraction, and peek (`src/archives.rs`, `src/fs_ops.rs`) |
| `7z` | `7zip` (or `p7zip`) | `.7z` archive creation, extraction, and peek (`src/archives.rs`) |
| `git` | `git` | Status badges (`M`, `A`, `?`, `D`) and status-bar branch pill (`src/git_status.rs`) |

---

## 2. Arch Linux AUR `PKGBUILD` & `.desktop` Spec

Nautix publishes two AUR packages:
- **`nautix-bin`** (`x86_64`): Installs the prebuilt GitHub Release binary directly (zero compilation, no Rust/Cargo required; `provides=('nautix')`, `conflicts=('nautix')`).
- **`nautix`** (`x86_64`, `aarch64`): Builds from the tagged source tarball with `cargo build --frozen --release`.

### `PKGBUILD` Template (AUR — `nautix` from source)
```bash
# Maintainer: Mimogu <https://github.com/Mimogu>
pkgname=nautix
pkgver=0.1.8
pkgrel=1
pkgdesc="Nautix — lightweight native Linux GUI file manager written in Rust with egui/eframe"
arch=('x86_64' 'aarch64')
url="https://github.com/Mimogu/nautix"
license=('MIT')
depends=(
  'gcc-libs'
  'glibc'
  'libglvnd'
  'libxkbcommon'
)
makedepends=(
  'cargo'
  'rust'
)
optdepends=(
  'wayland: native Wayland display backend (not needed on X11-only systems)'
  'libx11: native X11 display backend (not needed on Wayland-only systems)'
  'glib2: gio MIME detection, default apps, and desktop app launching'
  'udisks2: removable drive detection, mount, unmount, and safe eject'
  'xdg-desktop-portal: XDG Desktop Portal OpenFile and Trash integration'
  'ffmpegthumbnailer: fast video thumbnails'
  'ffmpeg: video thumbnail fallback, duration badges, and media metadata'
  'poppler: PDF thumbnails and multi-page PDF Quick Look'
  'librsvg: SVG thumbnail rendering'
  'ripgrep: accelerated inside-file content search'
  'wl-clipboard: Wayland clipboard integration'
  'xclip: X11 clipboard integration'
  'gvfs: SFTP/SMB/WebDAV/MTP network & phone mounts'
  'xdg-utils: fallback file opener and MIME manager'
  'zip: create .zip archives'
  'unzip: extract and peek .zip archives'
  'zstd: .tar.zst archive compression and extraction'
  '7zip: .7z archive compression, extraction, and peek'
  'git: repository branch pill and file status badges'
)
source=("${pkgname}-${pkgver}.tar.gz::${url}/archive/refs/tags/v${pkgver}.tar.gz")
sha256sums=('SKIP')

prepare() {
  cd "${srcdir}/${pkgname}-${pkgver}"
  export RUSTUP_TOOLCHAIN=stable
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
  cd "${srcdir}/${pkgname}-${pkgver}"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  cargo build --frozen --release
}

check() {
  cd "${srcdir}/${pkgname}-${pkgver}"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  cargo test --frozen
}

package() {
  cd "${srcdir}/${pkgname}-${pkgver}"
  install -Dm755 "target/release/${pkgname}" "${pkgdir}/usr/bin/${pkgname}"
  install -Dm644 "assets/${pkgname}.desktop" "${pkgdir}/usr/share/applications/${pkgname}.desktop"
  install -Dm644 "assets/${pkgname}.svg" "${pkgdir}/usr/share/icons/hicolor/scalable/apps/${pkgname}.svg"
  if [[ -f LICENSE ]]; then
    install -Dm644 LICENSE "${pkgdir}/usr/share/licenses/${pkgname}/LICENSE"
  fi
}
```

### Desktop Entry Spec (`assets/nautix.desktop`)
```ini
[Desktop Entry]
Type=Application
Name=Nautix
GenericName=File Manager
Comment=Fast native Rust file manager for Linux
Exec=nautix %U
TryExec=nautix
Icon=nautix
Terminal=false
Categories=System;FileTools;FileManager;
MimeType=inode/directory;
StartupNotify=true
StartupWMClass=nautix
```

---

## 3. Cross-Platform (`#[cfg(unix)]` / `#[cfg(windows)]`) Readiness Checklist

### Already 100% Platform-Agnostic Modules (14 / 28)
These modules use only `std` + cross-platform crates (`egui`, `image`, `chrono`, `dirs`, `md5`, `regex`, `notify-debouncer-mini`) and require **no** OS-specific changes:
- `src/bulk_rename.rs`
- `src/checksum.rs`
- `src/content_search.rs` (pure-Rust fallback already works everywhere; `rg` works on Windows too)
- `src/diff.rs`
- `src/dir_loader.rs`
- `src/duplicates.rs`
- `src/git_status.rs` (`git` works on both Linux and Windows)
- `src/icons.rs`
- `src/image_tools.rs`
- `src/preview.rs` (core image/text/syntax highlighter is cross-platform; `ffprobe`/`pdftoppm`/`pdfinfo` are optional PATH binaries)
- `src/tags.rs`
- `src/templates.rs`
- `src/main.rs` (only normalize `file:///` prefix handling for Windows drive letters like `file:///C:/...`)

### `Cargo.toml` Target Dependency Split
Move Linux-only crates under `[target.'cfg(unix)'.dependencies]` and add Windows crates under `[target.'cfg(windows)'.dependencies]`:

```toml
[target.'cfg(unix)'.dependencies]
udisks2 = "0.4"
ashpd = { version = "0.14", default-features = false, features = ["async-io", "open_uri", "trash"] }
libc = "0.2"

[target.'cfg(windows)'.dependencies]
windows-sys = { version = "0.59", features = [
  "Win32_Foundation",
  "Win32_Storage_FileSystem",
  "Win32_System_JobObjects",
  "Win32_System_Threading",
  "Win32_UI_Shell",
] }
arboard = "3"
```

### Module-by-Module Linux Audit & Windows Replacement Matrix

| Module | Current Linux-Specific APIs / Paths | Windows Replacement (`#[cfg(windows)]`) |
| :--- | :--- | :--- |
| **`src/drives.rs`** | `udisks2` D-Bus proxies (`BlockProxy`, `FilesystemProxy`, `DriveProxy`), `udisksctl`, `umount`, `/proc/mounts`, `/proc/partitions`, `/dev/*`, `/run/media/*` | Enumerate drive letters with `GetLogicalDrives` + `GetDriveTypeW` + `GetVolumeInformationW` + `GetDiskFreeSpaceExW`; eject removable media via `IOCTL_STORAGE_EJECT_MEDIA` (`DeviceIoControl`). |
| **`src/portals.rs`** | `ashpd::desktop::open_uri::OpenFileRequest`, `ashpd::desktop::trash::trash_file` | Replace with `ShellExecuteW` (`"open"` verb) for opening files and `trash::delete` (which already uses `IFileOperation` / `SHFileOperationW` on Windows). |
| **`src/open_with.rs`** | `gio info`, `gio mime`, `gio launch`, `xdg-mime`, `.desktop` dirs (`~/.local/share/applications`, `/usr/share/applications`, Flatpak exports), `sh -c` | Launch via `ShellExecuteW` or `rundll32.exe shell32.dll,OpenAs_RunDLL <path>` for native "Open With…"; query file associations via `AssocQueryStringW` / registry `HKCR`. |
| **`src/fs_ops.rs`** | `std::os::unix::fs::PermissionsExt`, `std::os::unix::ffi::OsStrExt`, `std::os::unix::fs::symlink`, `libc::statvfs`, `/proc/mounts`, `gio`/`xdg-open`, `wl-copy`/`wl-paste`/`xclip`, `tar`/`unzip` | Gate Unix mode bits behind `#[cfg(unix)]` (display Windows `FILE_ATTRIBUTE_*` flags on Windows); use `GetDiskFreeSpaceExW` instead of `libc::statvfs`; use `std::os::windows::fs::{symlink_file, symlink_dir}`; use `arboard` / `clipboard-win` for clipboard; use `ShellExecuteW` for opening files and `wt.exe`/`powershell.exe`/`cmd.exe` for "Open Terminal Here". |
| **`src/cmd_drawer.rs`** | `std::os::unix::process::CommandExt` (`setsid`/process group), `libc::kill(-pgid, SIGKILL)`, `sh -c` | Spawn via `cmd.exe /C` (or `pwsh.exe -Command`) attached to a Win32 **Job Object** (`CreateJobObjectW` + `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` + `AssignProcessToJobObject`) so `cancel()` and `Drop` cleanly terminate the entire child process tree. |
| **`src/custom_actions.rs`** | `sh -c` with POSIX single-quote escaping (`shell_quote`) | Under `#[cfg(windows)]`, execute via `cmd.exe /C` or `powershell.exe -NoProfile -Command` with Windows argument quoting (`"` escaping) and provide Windows-appropriate starter defaults. |
| **`src/remote.rs`** | `libc::geteuid()`, `/run/user/<uid>/gvfs`, `gio mount` | Support UNC paths (`\\server\share`) and mapped network drives via `WNetAddConnection2W` / `WNetCancelConnection2W` (or `net use`). |
| **`src/thumbs.rs`** | `std::os::unix::fs::{OpenOptionsExt, PermissionsExt}` (0600/0700 cache permissions), `~/.cache/thumbnails/large`, `~/.cache/nautix/folder-thumbs`, `ffmpegthumbnailer`/`rsvg-convert`/`pdftoppm` | Use `dirs::cache_dir().join("nautix").join("thumbnails")` without Unix `mode()` flags; keep pure-Rust `image` decoding for images and optional PATH lookup for `ffmpeg`/`pdftoppm`. |
| **`src/trash_ops.rs`** | FreeDesktop `$XDG_DATA_HOME/Trash` (`~/.local/share/Trash/info` & `files`) parsing | On Windows, `trash::os_limited::list()` / `restore_all()` / `purge_all()` from the `trash` crate already abstracts the Windows Recycle Bin (`IShellItem` / `SHFileOperationW`). |
| **`src/transfer.rs`** | `std::os::unix::fs::symlink` | Gate with `#[cfg(windows)]` calling `std::os::windows::fs::symlink_dir` / `symlink_file` (falling back to regular copy if Developer Mode / symlink privilege is absent). |
| **`src/watcher.rs`** | `std::os::unix::fs::MetadataExt` (inode/dev/ctime change fingerprint) | Use portable `metadata.len()` + `metadata.modified()` (+ `creation_time()` via `std::os::windows::fs::MetadataExt`) alongside `notify-debouncer-mini` (which natively uses `ReadDirectoryChangesW` on Windows). |
| **`src/smart_search.rs`** | `std::os::unix::fs::PermissionsExt` (`meta.permissions().mode()`) | Gate `mode` extraction behind `#[cfg(unix)]`, defaulting to `0` on `#[cfg(windows)]`. |
| **`src/theme.rs`** | Linux font scan paths (`/usr/share/fonts/*`, `~/.local/share/fonts`) | Add `#[cfg(windows)]` scan of `%WINDIR%\Fonts` and `%LOCALAPPDATA%\Microsoft\Windows\Fonts` (`Segoe UI`, `Cascadia Code`, `Consolas`, `Inter`, `JetBrains Mono`). |
| **`src/archives.rs`** | CLI `zip`, `unzip`, `tar`, `7z` | Windows 10/11 ships built-in `bsdtar` (`tar.exe` supports `.zip`, `.tar.gz`, `.tar.zst`!), or replace with pure-Rust `zip` + `flate2` + `tar` crates for zero external binary requirements. |

### Recommended Porting Order for Windows
1. Split `Cargo.toml` dependencies with `[target.'cfg(unix)'.dependencies]` and `[target.'cfg(windows)'.dependencies]`.
2. Add `#[cfg(unix)]` / `#[cfg(windows)]` shims in `fs_ops.rs`, `smart_search.rs`, `transfer.rs`, `thumbs.rs`, `watcher.rs`, and `theme.rs` (small, mechanical changes).
3. Implement Windows backends for `drives.rs`, `portals.rs`, `open_with.rs`, `trash_ops.rs`, `cmd_drawer.rs`, and `remote.rs`.
4. Add a `.github/workflows/ci.yml` matrix running `cargo check` and `cargo test` on both `ubuntu-latest` and `windows-latest`.
