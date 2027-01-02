<div align="center">
  <img src="assets/nautix.svg" alt="Nautix Logo" width="96" height="96" />

  <h1>Nautix</h1>

  <p>
    <strong>A fast, lightweight, keyboard-first native file manager for Linux &amp; Windows written in Rust.</strong>
  </p>

  <p>
    <img src="https://img.shields.io/badge/Rust-Edition%202024-orange?style=flat-square&logo=rust" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/Platform-Linux%20(X11%20%26%20Wayland)%20%7C%20Windows-blue?style=flat-square" alt="Linux X11 & Wayland and Windows" />
    <img src="https://img.shields.io/badge/GUI-egui%20%2F%20eframe-6366f1?style=flat-square" alt="egui / eframe" />
    <img src="https://img.shields.io/badge/Tests-536%20passing-10b981?style=flat-square" alt="536 tests passing" />
  </p>

  <p>
    <a href="#highlights">Highlights</a> •
    <a href="#adaptive-wallpaper-theme">Adaptive Theme</a> •
    <a href="#screenshots">Screenshots</a> •
    <a href="#platform--environment-support">Platform Support</a> •
    <a href="#installation">Installation</a> •
    <a href="#keyboard-shortcuts">Shortcuts</a> •
    <a href="#safety-guarantees">Safety</a> •
    <a href="#documentation">Docs</a>
  </p>
</div>

<br />

<div align="center">
  <img src="docs/screenshots/hero-obsidian.png" alt="Nautix in Obsidian theme showing Git status badges, Material 3 icons, and the Rich Inspector" width="100%" />
  <br />
  <sub><strong>Obsidian Theme</strong> — List view with Git status badges, Material 3 vector icons, live filesystem watcher, and the Rich Inspector panel.</sub>
</div>

---

## Highlights

Nautix combines the responsiveness of a native Rust GUI with the depth of a desktop power-user file manager — with **zero background indexers**, **zero telemetry**, and **0% idle CPU**.

- **Fast Native GPU UI**: Built on Rust (Edition 2024) and `eframe`/`egui` with smooth scrolling, asynchronous directory loading, streaming cancellable disk usage calculation, and responsive thumbnails.
- **Power-User Workspace**:
  - **Tabs & Split View (`F3`)** with draggable splitter, drag-to-detach tabs, and one-click pane synchronization (`Ctrl+Shift+Y`).
  - **Embedded PTY Terminal (`F4`)** with VT100/ANSI SGR support and bidirectional working-directory sync.
  - **Folders Tree (`F7`)** and unified **Places** sidebar with custom pins, recent files, removable drives, and network mounts.
  - **Rich Inspector (`F11`) & Quick Look (`Shift+Space`)** featuring syntax-highlighted code previews, image/EXIF metadata, multi-page PDF previews, star ratings, comments, tags, and cancellable on-demand SHA-256/MD5 checksum verification.
- **5 Built-In Themes Including Adaptive Wallpaper Sync**: Switch instantly between **Obsidian**, **Midnight**, **Emerald**, **Daylight**, and **Adaptive** (auto-matches your desktop wallpaper / Material You / KDE / pywal / Windows accent colors live). Supports **List**, **Grid**, and **Compact** views, per-folder view/zoom memory, customizable Details columns, and **Selection Mode (`Space`)**.
- **Fully Dynamic Runtime (Zero Mandatory Extras)**: Nautix dynamically loads only what your system has at runtime — **Wayland is not required on X11-only Linux**, X11 is not required on Wayland-only Linux, and Windows builds statically link the MSVC runtime (no Visual C++ Redistributable required). Optional tools (external terminals, archive tools, diff GUIs, MIME defaults, UDisks2, GVFS) are probed automatically (`Settings → System`) and degrade gracefully when absent.
- **Built-In Productivity Tools**: KRename-style token **Bulk Rename**, **Duplicate Finder**, **Inside-File Content Search** (ripgrep-accelerated with pure-Rust fallback), **Smart Search**, **Archive Peek & Auto-Subfolder Extract**, **Non-Destructive Folder Merge**, and **Git Branch & Status Badges**.
- **Multi-Language UTF-8 & NTFS Ready**: Full UTF-8 support across filenames, previews, search, and bulk rename (Chinese, Japanese, Korean, Arabic, Hebrew, Indic, Thai, Emoji) with dynamic system Unicode font fallback on both Linux and Windows. Supports **NTFS** natively on Windows and via `ntfs3` / `ntfs-3g` (`fuseblk`) on Linux with automatic `xattr` → sidecar fallback.
- **Safety & Security First**: Atomic `fsync`-backed config & file writes (`File::sync_all()`), **zero listening network ports**, **zero telemetry**, and a strictly local-only embedded terminal (`F4`).

---

## Adaptive Wallpaper Theme

Select **Adaptive** in the toolbar theme switcher or **Settings → Appearance** (`Ctrl+,`) to automatically match Nautix's Material 3 color palette and folder icons to your current desktop wallpaper and color scheme — with **live auto-reload** whenever your wallpaper changes and **0% idle CPU**.

Nautix automatically detects the best available color source on your platform (with WCAG contrast normalization so text and icons always stay crisp):

| Platform / Setup | Detected Source (in priority order) |
| :--- | :--- |
| **Hyprland / end-4 (`illogical-impulse`) / Quickshell** | `$XDG_STATE_HOME/quickshell/user/generated/colors.json` & `material_colors.scss` (1:1 Material 3 tokens) |
| **Legacy end-4 AGS / standalone `matugen`** | `$XDG_CACHE_HOME/ags/user/generated/material_colors.scss`, `$XDG_CACHE_HOME/matugen/colors.json` |
| **KDE Plasma / Dolphin** | `$XDG_CONFIG_HOME/kdeglobals` (`[Colors:View]`, `[Colors:Window]`, `[Colors:Selection]`) |
| **pywal / wallust** | `$XDG_CACHE_HOME/wal/colors.json` |
| **Any Linux WM/DE (X11 or Wayland)** | Direct wallpaper seed extraction from `quickshell/wallpaper/path.txt`, `~/.fehbg` (`feh`), `nitrogen`, `hyprpaper.conf`, or Plasma wallpaper config |
| **Windows 10 / 11** | Native Win32 Registry wallpaper (`Control Panel\Desktop\WallPaper` / `TranscodedWallpaper`) + system Light/Dark mode (`AppsUseLightTheme`) + DWM Accent Color fallback |

When **Adaptive** is selected, **Settings → Appearance** displays the active detected source (e.g. `Material You (Quickshell)` or `Windows Wallpaper (...)`) alongside a one-click **Refresh** button.

---

## Screenshots

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/screenshots/split-terminal.png" alt="Nautix Midnight theme with Split View and embedded PTY terminal" />
      <br />
      <strong>Midnight Theme</strong> — Split View (<code>F3</code>) + Embedded PTY Terminal (<code>F4</code>)
    </td>
    <td width="50%" align="center">
      <img src="docs/screenshots/daylight-grid.png" alt="Nautix Daylight theme in Grid View with thumbnails" />
      <br />
      <strong>Daylight Theme</strong> — Grid View with thumbnails & Material 3 folder icons
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="docs/screenshots/emerald-theme.png" alt="Nautix Emerald theme with Folders Tree and Inspector" />
      <br />
      <strong>Emerald Theme</strong> — Folders Tree (<code>F7</code>) + Rich Metadata Inspector (<code>F11</code>)
    </td>
    <td width="50%" align="center">
      <img src="docs/screenshots/hero-obsidian.png" alt="Nautix Obsidian theme with Git status and Inspector" />
      <br />
      <strong>Obsidian Theme</strong> — Git integration, free-space meter & per-folder zoom
    </td>
  </tr>
</table>

---

## Platform & Environment Support

Nautix is engineered and verified to run cleanly across Linux (X11-only, Wayland-only, hybrid, or minimal) and Windows 10/11 without forcing unnecessary packages:

| Environment | Status | Notes |
| :--- | :--- | :--- |
| **Pure X11** (i3, XFCE, Openbox, Cinnamon, MATE, Xvfb) | Verified | **Wayland is NOT required.** Dynamically loads X11 (`libX11`) + `xclip`/`xsel` clipboard |
| **Pure Wayland** (Hyprland, Sway, labwc, GNOME, KDE Plasma) | Verified | **X11 is NOT required.** Native Wayland `app_id` (`nautix`), `wl-copy`/`wl-paste`, XDG Portals |
| **Wayland + XWayland** | Verified | Prefers native Wayland with automatic `wl-clipboard` → `xclip` → `xsel` fallback |
| **Minimal / Stripped Linux** (no D-Bus, no GVFS, no optional CLI tools) | Verified | Only hard-links `libc`/`libm`/`libgcc_s`; degrades gracefully across MIME, thumbs, archives, Git & drives |
| **Windows 10 / 11 (x86_64)** | Verified | Native GUI subsystem (zero `cmd.exe` flash), static CRT (no VC++ Redistributable needed), native Recycle Bin, Explorer context menu, `C:\` breadcrumbs & Inno Setup installer |

---

## Installation

### Prebuilt Releases (Recommended)

Download the latest release from [GitHub Releases](https://github.com/Mimogu/nautix/releases):

- **Windows Setup Installer:** `Nautix-<ver>-windows-x86_64-setup.exe` — per-user or system-wide install, install path picker, Start Menu & Desktop shortcuts, optional `PATH` & Explorer *"Open with Nautix"* folder context menu, clean uninstaller, and statically linked runtime (no extra downloads needed).
- **Windows Portable:** `nautix-<ver>-windows-x86_64.exe` — single standalone executable with embedded icon.
- **Linux AppImage:** `Nautix-<ver>-x86_64.AppImage` (`chmod +x` and run on X11 or Wayland).
- **Linux Tarball:** `nautix-<ver>-linux-x86_64.tar.gz` — standalone binary + `.desktop` + `.svg` icon.

### Build from Source

Only install the display server libraries for the session you actually use — **Wayland is optional if you are on X11**, and **X11 is optional if you are on Wayland**.

- **Rust toolchain**: `rustc >= 1.85` (Rust Edition 2024)
- **Arch Linux**:
  ```bash
  # Core (required to compile & render)
  sudo pacman -S --needed base-devel libglvnd libxkbcommon

  # Choose ONLY what you use:
  sudo pacman -S --needed libx11 libxcursor libxi libxrandr   # X11 only
  sudo pacman -S --needed wayland                            # Wayland only
  ```
- **Debian / Ubuntu**:
  ```bash
  # Core (required to compile & render)
  sudo apt install build-essential libgl1-mesa-dev libxkbcommon-dev

  # Choose ONLY what you use:
  sudo apt install libx11-dev libxcursor-dev libxi-dev libxrandr-dev   # X11 only
  sudo apt install libwayland-dev                                     # Wayland only
  ```
- **Optional Linux desktop services** (install only if you want removable-drive mounting, portal trash/open, or MIME defaults): `glib2`, `udisks2`, `xdg-desktop-portal`.

### Build & Install Locally

```bash
git clone https://github.com/Mimogu/nautix.git
cd nautix
cargo build --release --locked
```

Install the binary, desktop launcher, and SVG icon into `~/.local`:

```bash
install -Dm755 target/release/nautix ~/.local/bin/nautix
install -Dm644 assets/nautix.desktop ~/.local/share/applications/nautix.desktop
install -Dm644 assets/nautix.svg ~/.local/share/icons/hicolor/scalable/apps/nautix.svg
update-desktop-database ~/.local/share/applications 2>/dev/null || true
```

> **Arch Linux / AUR:** A complete `PKGBUILD` template and packaging checklist are available in [PACKAGING.md](PACKAGING.md).

### Optional Runtime Tools

Nautix probes optional Linux utilities at startup and degrades gracefully when any tool is absent:

| Tool | Arch Package | Capability |
| :--- | :--- | :--- |
| `ffmpegthumbnailer` / `ffmpeg` | `ffmpegthumbnailer`, `ffmpeg` | Video thumbnails, duration badges, and media metadata |
| `pdftoppm` / `pdfinfo` | `poppler` | PDF thumbnails and multi-page Quick Look |
| `rsvg-convert` | `librsvg` | Crisp SVG thumbnail rendering |
| `rg` | `ripgrep` | High-speed content search (falls back to pure Rust) |
| `wl-copy` / `xclip` | `wl-clipboard` / `xclip` | Wayland / X11 native file-URI clipboard |
| `gvfs` (`gio mount`) | `gvfs`, `gvfs-smb`, `gvfs-mtp` | SFTP, SMB, WebDAV, and MTP/phone mounts |
| `zip`, `unzip`, `zstd`, `7z` | `zip`, `unzip`, `zstd`, `7zip` | Archive creation, auto-subfolder extract, and peek |
| `git` | `git` | Branch status pill and file status badges (`M`, `A`, `?`, `D`) |

---

## Usage

```bash
nautix [OPTIONS] [--] [DIRECTORY|URI]
```

Examples:

```bash
nautix                              # Open $HOME (or restored session tabs)
nautix ~/Projects                   # Open a local directory
nautix sftp://user@host/var/www     # Mount and open a remote SFTP location
nautix mtp://Device_ID/             # Open an MTP portable device
```

Configuration is stored in `~/.config/nautix/` (with automatic zero-data-loss migration from legacy `~/.config/rust-fm/`).

---

## Keyboard Shortcuts

| Shortcut | Action |
| :--- | :--- |
| `F3` | Toggle Split View |
| `F4` | Toggle Embedded PTY Terminal (`Shift+F4` to pop out) |
| `F7` | Toggle Folders Tree sidebar |
| `F11` | Toggle Rich Inspector panel |
| `Space` | Toggle Selection Mode |
| `Shift+Space` | Quick Look preview |
| `Ctrl+T` / `Ctrl+W` | New Tab / Close Tab |
| `Ctrl+L` | Focus Location Bar (with live autocomplete) |
| `Ctrl+F` / `Ctrl+Shift+F` | Filter Bar / Recursive & Content Search |
| `F2` | Rename / Bulk Rename |
| `Alt+Enter` | Properties Inspector (Details, Permissions, Checksums) |
| `Ctrl+Z` / `Ctrl+Shift+Z` | Descriptive Multi-Level Undo / Redo |
| `Ctrl+H` | Toggle Hidden Files |

See [docs/CONTROLS.md](docs/CONTROLS.md) for the complete shortcuts and interactions inventory.

---

## Safety Guarantees

Nautix enforces strict filesystem safety invariants (`SAFE-01` through `SAFE-10`), documented in [docs/SAFETY.md](docs/SAFETY.md):

- **Atomic file exchange & `fsync` durability**: Uses `File::sync_all()` + parent-directory `fsync` on atomic config saves (preserving `0600` permissions and symlinked dotfiles), `.trashinfo` records, clipboard pastes, and file copies/overwrites (`SAFE-01`), with no-replace rename history (`SAFE-02`).
- **Zero listening ports & local-only execution**: Nautix never binds a network server socket and makes zero background network calls; turning off a firewall does not expose Nautix. The embedded terminal (`F4`) and command drawer run strictly locally as your own user.
- **Destructive folder replacement refused (`SAFE-04`)**: Non-empty folders are never silently overwritten — use non-destructive recursive **Merge**, **Skip**, or **Auto-Rename**.
- **Exact FreeDesktop Trash restore (`SAFE-06`)**: Tracks exact `TrashEntryId` records and refuses ambiguous restores.
- **Two-phase bulk-rename rollback (`SAFE-10`)** and **snapshot-verified undo** with Cancel-default confirmation (`SAFE-03`).
- **Hardened external boundaries**: Decompression-bomb limits on image decoding, single-open `0700` private-snapshot archive validation (blocking multi-hop symlink chains, Windows drive-prefix/ADS traversal, control chars, and TOCTOU archive swaps), `-protocol_whitelist file` on FFmpeg/ffprobe, bracketed PTY paste (`?2004`), credential redaction on remote URIs, and native Win32 APIs (zero PowerShell clipboard interpolation) on Windows.

---

## Development & Verification

Run the test suite and lint checks:

```bash
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

### Documentation

- **[docs/FEATURE_MATRIX.md](docs/FEATURE_MATRIX.md)** — End-to-end behavior audit and parity tracking
- **[docs/CONTROLS.md](docs/CONTROLS.md)** — Complete keyboard, mouse, and menu controls inventory
- **[docs/SAFETY.md](docs/SAFETY.md)** — Safety invariants (`SAFE-01..10`) and verification log
- **[PACKAGING.md](PACKAGING.md)** — Dependencies, Arch AUR `PKGBUILD`, and cross-platform audit
- **[ROADMAP.md](ROADMAP.md)** — Completed milestones and next steps
