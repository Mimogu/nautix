<div align="center">
  <img src="assets/nautix.svg" alt="Nautix Logo" width="96" height="96" />

  <h1>Nautix</h1>

  <p>
    <strong>A fast, lightweight, keyboard-first native Linux file manager written in Rust.</strong>
  </p>

  <p>
    <img src="https://img.shields.io/badge/Rust-Edition%202024-orange?style=flat-square&logo=rust" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/Platform-Linux%20(Wayland%20%26%20X11)-blue?style=flat-square&logo=linux" alt="Linux Wayland & X11" />
    <img src="https://img.shields.io/badge/GUI-egui%20%2F%20eframe-6366f1?style=flat-square" alt="egui / eframe" />
    <img src="https://img.shields.io/badge/Tests-433%20passing-10b981?style=flat-square" alt="433 tests passing" />
  </p>

  <p>
    <a href="#highlights">Highlights</a> •
    <a href="#screenshots">Screenshots</a> •
    <a href="#linux-environment-support">Linux Support</a> •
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
- **4 Built-In Themes & Adaptive Views**: Switch instantly between **Obsidian**, **Midnight**, **Emerald**, and **Daylight**. Supports **List**, **Grid**, and **Compact** views, per-folder view/zoom memory, customizable Details columns, and **Selection Mode (`Space`)**.
- **Dynamic Linux Integration**: Automatically detects installed system capabilities at startup (`Settings → System`) — external terminals, archive tools (`.zip`, `.tar.gz`, `.tar.zst`, `.7z`, `.rar`, `.iso`, `ark`), diff GUIs, MIME defaults (`gio`), UDisks2 drives, and GVFS remote/mobile protocols (`sftp://`, `smb://`, `dav://`, `mtp://`, `gphoto2://`).
- **Built-In Productivity Tools**: KRename-style token **Bulk Rename**, **Duplicate Finder**, **Inside-File Content Search** (ripgrep-accelerated with pure-Rust fallback), **Smart Search**, **Archive Peek & Auto-Subfolder Extract**, **Non-Destructive Folder Merge**, and **Git Branch & Status Badges**.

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

## Linux Environment Support

Nautix is engineered and verified to run cleanly across modern and minimal Linux desktop environments without crashes or missing-dependency failures:

| Environment | Status | Notes |
| :--- | :--- | :--- |
| **Pure Wayland** (Hyprland, Sway, labwc, GNOME, KDE Plasma) | Verified | Native Wayland `app_id` (`nautix`), `wl-copy`/`wl-paste` clipboard, XDG Desktop Portals |
| **Wayland + XWayland** | Verified | Prefers native Wayland with automatic `wl-clipboard` → `xclip` → `xsel` fallback |
| **Pure X11** (i3, XFCE, Openbox, Cinnamon, MATE, Xvfb) | Verified | Native X11 windowing, automatic `xclip` → `xsel` clipboard fallback |
| **Minimal / Stripped Linux** (no D-Bus, no GVFS, no optional CLI tools) | Verified | Graceful degradation across MIME open, thumbnails, archives, Git badges, and drives |

---

## Installation

### Prerequisites

- **Rust toolchain**: `rustc >= 1.85` (Rust Edition 2024)
- **Linux system libraries**:
  - **Arch Linux**:
    ```bash
    sudo pacman -S --needed base-devel glib2 libglvnd libxkbcommon wayland libx11 libxcursor libxi libxrandr udisks2 xdg-desktop-portal
    ```
  - **Debian / Ubuntu**:
    ```bash
    sudo apt install build-essential libglib2.0-bin libgl1-mesa-dev libxkbcommon-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev udisks2 xdg-desktop-portal
    ```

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

- **Atomic file exchange** with file-descriptor pre-verification (`SAFE-01`) and no-replace rename history (`SAFE-02`).
- **Destructive folder replacement refused (`SAFE-04`)**: Non-empty folders are never silently overwritten — use non-destructive recursive **Merge**, **Skip**, or **Auto-Rename**.
- **Exact FreeDesktop Trash restore (`SAFE-06`)**: Tracks exact `TrashEntryId` records and refuses ambiguous restores.
- **Two-phase bulk-rename rollback (`SAFE-10`)** and **snapshot-verified undo** with Cancel-default confirmation (`SAFE-03`).
- **Hardened external boundaries**: Decompression-bomb limits on image decoding, pre-extraction path-traversal checks on archives, credential redaction on remote URIs, and private `0700` temporary directories.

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
