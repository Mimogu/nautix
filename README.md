<div align="center">
  <img src="assets/nautix.svg" alt="Nautix Logo" width="96" height="96" />

  <h1>Nautix</h1>

  <p>
    <strong>A fast, lightweight, keyboard-first native file manager for Linux &amp; Windows — written in Rust.</strong>
  </p>

  <p>
    <a href="https://github.com/Mimogu/nautix/releases/latest"><img src="https://img.shields.io/github/v/release/Mimogu/nautix?style=flat-square&color=6366f1&label=Release" alt="Latest Release" /></a>
    <a href="https://aur.archlinux.org/packages/nautix-bin"><img src="https://img.shields.io/aur/version/nautix-bin?style=flat-square&color=1793d1&logo=archlinux&logoColor=white&label=AUR%20(bin)" alt="AUR nautix-bin version" /></a>
    <a href="https://aur.archlinux.org/packages/nautix"><img src="https://img.shields.io/aur/version/nautix?style=flat-square&color=1793d1&logo=archlinux&logoColor=white&label=AUR%20(src)" alt="AUR nautix version" /></a>
    <a href="https://github.com/Mimogu/nautix/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/Mimogu/nautix/ci.yml?branch=main&style=flat-square&label=CI" alt="CI Status" /></a>
    <img src="https://img.shields.io/badge/Tests-538%20passing-10b981?style=flat-square" alt="538 tests passing" />
    <img src="https://img.shields.io/badge/Rust-Edition%202024-f97316?style=flat-square&logo=rust&logoColor=white" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/Platform-Linux%20(X11%20%26%20Wayland)%20%7C%20Windows-0ea5e9?style=flat-square" alt="Linux X11 & Wayland and Windows" />
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-64748b?style=flat-square" alt="MIT License" /></a>
  </p>

  <p>
    <a href="#highlights">Highlights</a> •
    <a href="#screenshots">Screenshots</a> •
    <a href="#performance--resource-footprint">Performance</a> •
    <a href="#installation">Install</a> •
    <a href="#adaptive-wallpaper-theme">Adaptive Theme</a> •
    <a href="#usage--keyboard-shortcuts">Shortcuts</a> •
    <a href="#safety--verification">Safety</a> •
    <a href="#development--documentation">Docs</a>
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

Nautix pairs native Rust GPU performance with the workflow depth of a desktop power-user file manager — with **zero background indexers**, **zero telemetry**, **zero listening network ports**, and **0% idle CPU**.

<table>
  <tr>
    <td width="50%" valign="top">
      <h3>Workspace &amp; Navigation</h3>
      <ul>
        <li><strong>Tabs &amp; Split View (<code>F3</code>)</strong> with draggable splitter, quick Swap/Sync/Close pane header actions, drag-to-detach floating windows, and pane sync (<code>Ctrl+Shift+Y</code>).</li>
        <li><strong>Embedded PTY Terminal (<code>F4</code>)</strong> &amp; <strong>Command Drawer</strong> with VT100/ANSI SGR, DEC <code>?2004</code> bracketed paste, and bidirectional CWD sync.</li>
        <li><strong>Folders Tree (<code>F7</code>) &amp; Places</strong> with custom pins, recent files, custom folder colors, removable drives, and SFTP/SMB/MTP mounts.</li>
        <li><strong>List, Grid &amp; Compact Views</strong> with Dolphin-style smooth scrolling, per-folder view/zoom memory, <strong>Disk Usage Mode</strong>, and <strong>Selection Mode (<code>Space</code>)</strong>.</li>
      </ul>
    </td>
    <td width="50%" valign="top">
      <h3>Built-In Power Tools</h3>
      <ul>
        <li><strong>Rich Inspector (<code>F11</code>) &amp; Quick Look (<code>Shift+Space</code>)</strong> — syntax-highlighted previews, EXIF, multi-page PDF, album art, ratings, tags, comments &amp; SHA-256/MD5 verifier.</li>
        <li><strong>Bulk Rename, Batch Image Tools &amp; Diff Viewer</strong> — KRename-style token preview with two-phase rollback, batch resize/convert/rotate/EXIF-strip, and side-by-side file diffing.</li>
        <li><strong>Command Palette, Search &amp; Dedupe</strong> — instant action search, inside-file content search (ripgrep + pure-Rust fallback), faceted Smart Search, and Duplicate Finder.</li>
        <li><strong>Archives, Templates, Custom Actions &amp; Git</strong> — Archive Peek, auto-subfolder extract, non-destructive folder <strong>Merge</strong>, file templates, user scripts, and live Git branch/status badges.</li>
      </ul>
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <h3>Themes &amp; Dynamic Runtime</h3>
      <ul>
        <li><strong>5 Built-In Themes</strong>: <em>Obsidian</em>, <em>Midnight</em>, <em>Emerald</em>, <em>Daylight</em>, and live <strong>Adaptive</strong> wallpaper/Material You sync.</li>
        <li><strong>Minimal Dynamic Linking</strong>: hard-links only <code>libc</code>/<code>libm</code>/<code>libgcc_s</code> on Linux (<strong>Wayland is optional on X11</strong> and vice versa) and statically links the MSVC CRT on Windows.</li>
        <li><strong>Full UTF-8 &amp; NTFS Support</strong>: CJK, Arabic, Hebrew, Indic, Thai, and Emoji font fallback plus automatic <code>xattr</code> → sidecar fallback on NTFS.</li>
      </ul>
    </td>
    <td width="50%" valign="top">
      <h3>Safety &amp; Security First</h3>
      <ul>
        <li><strong>Atomic <code>fsync</code> Durability</strong> on config saves, <code>.trashinfo</code>, pastes, and staged file overwrites (<code>SAFE-01</code>).</li>
        <li><strong>No Silent Destruction</strong>: non-empty folder replacement is always refused (<code>SAFE-04</code>); snapshot-verified Undo warns before touching modified items (<code>SAFE-03</code>).</li>
        <li><strong>Hardened Parsers &amp; Sandboxed Boundaries</strong>: private <code>0700</code> archive snapshot validation, image decompression-bomb caps, credential redaction, and native Win32 APIs on Windows.</li>
      </ul>
    </td>
  </tr>
</table>

---

## Screenshots

<table>
  <tr>
    <td width="50%" align="center">
      <img src="docs/screenshots/split-terminal.png" alt="Nautix Midnight theme with Split View and embedded PTY terminal" />
      <br />
      <strong>Midnight</strong> — Split View (<code>F3</code>) + Embedded PTY Terminal (<code>F4</code>)
    </td>
    <td width="50%" align="center">
      <img src="docs/screenshots/daylight-grid.png" alt="Nautix Daylight theme in Grid View with thumbnails" />
      <br />
      <strong>Daylight</strong> — Grid View with thumbnails &amp; Material 3 icons
    </td>
  </tr>
  <tr>
    <td width="50%" align="center">
      <img src="docs/screenshots/emerald-theme.png" alt="Nautix Emerald theme with Folders Tree and Inspector" />
      <br />
      <strong>Emerald</strong> — Folders Tree (<code>F7</code>) + Rich Inspector (<code>F11</code>)
    </td>
    <td width="50%" align="center">
      <img src="docs/screenshots/adaptive-theme.png" alt="Nautix Adaptive theme syncing live with Material You desktop wallpaper colors" />
      <br />
      <strong>Adaptive</strong> — Live Material You / wallpaper color sync + Rich Inspector
    </td>
  </tr>
</table>

---

## Performance & Resource Footprint

Nautix is engineered to stay out of the way of your CPU, GPU, and battery:

- **100% reactive rendering**: `0.00%` idle CPU and `0` idle context switches/sec — zero polling loops when you aren't interacting.
- **Lazy on-demand worker pools**: Heavy background subsystems (thumbnails, content search, duplicate finder, batch image tools, disk-usage walker, command drawer, portals, and GVFS directory lane) spawn **zero OS threads** until you actually invoke them.
- **Low-power GPU & bounded caches**: Defaults `wgpu` to `PowerPreference::LowPower` (respects `WGPU_POWER_PREF`) + `MemoryHints::MemoryUsage` with unused depth/stencil/MSAA buffers disabled, and caps thumbnail memory at `24 MiB` worker LRU / `200` GPU textures.

| Metric (measured on Linux x86_64, full-LTO release) | Result |
| :--- | :--- |
| **Cold startup to window map** | **~59–62 ms** (`wgpu` / `glow`) |
| **Idle CPU (8 s window)** | **0.0 ms (0.00% of 1 core, 0.0 wakeups/s)** |
| **Idle memory (native Wayland GPU)** | **~34 MiB** Private Dirty / **~58 MiB** PSS |
| **Dynamic shared libraries (`ldd`)** | **3** (`libc`, `libm`, `libgcc_s`) |

---

## Installation

### Arch Linux (AUR)

Install the **prebuilt binary** (instant, no Rust toolchain required, `x86_64`):

```bash
yay -S nautix-bin
# or
paru -S nautix-bin
```

Or compile **from source** (`x86_64` & `aarch64`):

```bash
yay -S nautix
# or
paru -S nautix
```

### Prebuilt Releases (Linux & Windows)

Download the latest release from [**GitHub Releases**](https://github.com/Mimogu/nautix/releases/latest):

| Platform | Artifact | Notes |
| :--- | :--- | :--- |
| **Windows (Installer)** | `Nautix-<ver>-windows-x86_64-setup.exe` | Per-user or system-wide Inno Setup installer, shortcuts, optional `PATH` & Explorer context menu; static CRT (zero VC++ Redist needed) |
| **Windows (Portable)** | `nautix-<ver>-windows-x86_64.exe` | Single standalone executable with embedded icon |
| **Linux (Tarball)** | `nautix-<ver>-linux-x86_64.tar.gz` | Standalone binary + `nautix.desktop` + `nautix.svg` + `LICENSE` |
| **Checksums** | `SHA256SUMS.txt` | Verify with `sha256sum -c --ignore-missing SHA256SUMS.txt` |

### Build from Source

Only install display libraries for the session you use (**Wayland is not required on X11**, and **X11 is not required on Wayland**). Requires `rustc >= 1.85` (Rust Edition 2024).

<details>
<summary><strong>Linux build dependencies &amp; local install commands</strong></summary>

- **Arch Linux:**
  ```bash
  sudo pacman -S --needed base-devel libglvnd libxkbcommon
  # Choose ONLY your display server:
  sudo pacman -S --needed libx11 libxcursor libxi libxrandr   # X11
  sudo pacman -S --needed wayland                            # Wayland
  ```
- **Debian / Ubuntu:**
  ```bash
  sudo apt install build-essential libgl1-mesa-dev libxkbcommon-dev
  # Choose ONLY your display server:
  sudo apt install libx11-dev libxcursor-dev libxi-dev libxrandr-dev   # X11
  sudo apt install libwayland-dev                                     # Wayland
  ```
- **Compile & install to `~/.local`:**
  ```bash
  git clone https://github.com/Mimogu/nautix.git
  cd nautix
  cargo build --release --locked

  install -Dm755 target/release/nautix ~/.local/bin/nautix
  install -Dm644 assets/nautix.desktop ~/.local/share/applications/nautix.desktop
  install -Dm644 assets/nautix.svg ~/.local/share/icons/hicolor/scalable/apps/nautix.svg
  update-desktop-database ~/.local/share/applications 2>/dev/null || true
  ```

</details>

<details>
<summary><strong>Optional Linux runtime tools (auto-probed at startup; graceful fallback when absent)</strong></summary>

| Tool | Arch Package | Capability |
| :--- | :--- | :--- |
| `glib2` (`gio`) | `glib2` | MIME detection, default apps, app launching |
| `udisks2` / `xdg-desktop-portal` | `udisks2`, `xdg-desktop-portal` | Removable-drive mount/eject, portal Open/Trash |
| `ffmpegthumbnailer` / `ffmpeg` | `ffmpegthumbnailer`, `ffmpeg` | Video thumbnails, duration badges, audio covers & media metadata |
| `pdftoppm` / `pdfinfo` | `poppler` | PDF thumbnails and multi-page Quick Look |
| `rsvg-convert` | `librsvg` | Crisp SVG thumbnail rendering |
| `rg` | `ripgrep` | Accelerated inside-file content search (pure-Rust fallback built in) |
| `wl-copy` / `xclip` | `wl-clipboard` / `xclip` | Wayland / X11 native file-URI clipboard |
| `gvfs` (`gio mount`) | `gvfs`, `gvfs-smb`, `gvfs-mtp` | SFTP, SMB, WebDAV, and MTP/PTP/AFC phone mounts |
| `zip`, `unzip`, `zstd`, `7z` | `zip`, `unzip`, `zstd`, `7zip` | Archive creation, auto-subfolder extraction, and peek |
| `git` | `git` | Branch status pill and file status badges (`M`, `A`, `?`, `D`) |

</details>

---

## Adaptive Wallpaper Theme

Select **Adaptive** in the toolbar theme switcher or **Settings → Appearance** (`Ctrl+,`) to automatically sync Nautix's Material 3 palette and folder icons with your desktop wallpaper and color scheme — reloading live with **0% idle CPU** and WCAG contrast normalization.

| Platform / Desktop | Detected Source (priority order) |
| :--- | :--- |
| **Hyprland / end-4 (`illogical-impulse`) / Quickshell** | `$XDG_STATE_HOME/quickshell/user/generated/colors.json` & `material_colors.scss` |
| **Legacy AGS / standalone `matugen`** | `$XDG_CACHE_HOME/ags/user/generated/material_colors.scss`, `$XDG_CACHE_HOME/matugen/colors.json` |
| **KDE Plasma / Dolphin** | `$XDG_CONFIG_HOME/kdeglobals` (`[Colors:View]`, `[Colors:Window]`, `[Colors:Selection]`) |
| **pywal / wallust** | `$XDG_CACHE_HOME/wal/colors.json` |
| **Any Linux WM/DE (X11 or Wayland)** | Wallpaper seed extraction from Quickshell, `~/.fehbg`, `nitrogen`, `hyprpaper.conf`, or Plasma config |
| **Windows 10 / 11** | Native Win32 Registry wallpaper + `AppsUseLightTheme` + DWM Accent Color fallback |

---

## Platform & Environment Support

| Environment | Status | Details |
| :--- | :---: | :--- |
| **Pure X11** (i3, XFCE, Openbox, Cinnamon, MATE, Xvfb) | Verified | Wayland not required; dynamic `libX11` + `xclip`/`xsel` + `glow` OpenGL fallback |
| **Pure Wayland** (Hyprland, Sway, labwc, GNOME, Plasma) | Verified | X11 not required; native `app_id` (`nautix`), `wl-clipboard`, XDG Portals |
| **Minimal / Stripped Linux** (no D-Bus, no GVFS) | Verified | Hard-links only `libc`/`libm`/`libgcc_s`; optional capabilities degrade cleanly |
| **Windows 10 / 11 (x86_64)** | Verified | Native GUI subsystem (zero console flash), static CRT, Win32 clipboard/drives/Recycle Bin |

---

## Usage & Keyboard Shortcuts

```bash
nautix                              # Open $HOME (or restored session tabs)
nautix ~/Projects                   # Open a local directory
nautix sftp://user@host/var/www     # Mount and open a remote SFTP location
nautix mtp://Device_ID/             # Open an MTP portable device
```

Config lives in `~/.config/nautix/` (with automatic zero-data-loss migration from legacy `~/.config/rust-fm/`).

| Shortcut | Action | Shortcut | Action |
| :--- | :--- | :--- | :--- |
| `F3` | Toggle Split View | `Space` | Toggle Selection Mode |
| `F4` / `Shift+F4` | Embedded PTY Terminal / Pop out | `Shift+Space` | Quick Look Preview |
| `F7` | Toggle Folders Tree | `F11` | Toggle Rich Inspector |
| `Ctrl+T` / `Ctrl+W` | New Tab / Close Tab | `Ctrl+L` | Focus Location Bar (autocomplete) |
| `Ctrl+F` / `Ctrl+Shift+F` | Filter Bar / Content Search | `F2` | Rename / Bulk Rename |
| `Alt+Enter` | Properties & Checksums | `Ctrl+Z` / `Ctrl+Shift+Z` | Multi-Level Undo / Redo |
| `Ctrl+H` | Toggle Hidden Files | `Ctrl+,` | Settings |

See [docs/CONTROLS.md](docs/CONTROLS.md) for the complete shortcuts and interactions reference.

---

## Safety & Verification

Nautix enforces explicit filesystem safety invariants (`SAFE-01` through `SAFE-10`), continuously verified in CI and logged in [docs/SAFETY.md](docs/SAFETY.md):

- **Atomic file exchange & `fsync` durability (`SAFE-01`, `SAFE-02`)**: Staged replacement with `File::sync_all()` and parent-directory `fsync` across config saves (preserving `0600` mode and symlinked dotfiles), `.trashinfo` records, clipboard pastes, and overwrites; no-replace rename history.
- **Zero silent data loss (`SAFE-03`, `SAFE-04`, `SAFE-06`, `SAFE-10`)**: Non-empty folder overwrite is always refused (use non-destructive recursive **Merge**, **Skip**, or **Auto-Rename**); snapshot-verified Undo warns before trashing modified copies; exact FreeDesktop `TrashEntryId` restores; two-phase bulk-rename rollback.
- **Hardened security boundaries**: Single-open `O_NOFOLLOW` `0700` archive snapshot validation (blocking multi-hop symlink chains, Windows drive prefixes/ADS, and control characters), `image::Limits` decompression-bomb caps, `-protocol_whitelist file` on FFmpeg/ffprobe, DEC `?2004` bracketed paste, and remote URI credential redaction.
- **Adversarial QA & continuous verification**: **538** isolated tests passing (including `proptest` property tests, BLNS torture matrices, CWE-22/59/78/367/400 checks, and deterministic mutation fuzzers for VT100, EXIF, PNG/image chunks, archive listings, and drive/URI/desktop parsers), **0** known OSV security CVEs, **82.62%** LLVM line coverage, `cargo-mutants` security verification, `0` clippy `-D warnings`, and `0` `#[allow(dead_code)]`.

---

## Development & Documentation

```bash
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

- **[docs/FEATURE_MATRIX.md](docs/FEATURE_MATRIX.md)** — End-to-end behavior audit and parity tracking
- **[docs/CONTROLS.md](docs/CONTROLS.md)** — Complete keyboard, mouse, and menu controls inventory
- **[docs/SAFETY.md](docs/SAFETY.md)** — Safety invariants (`SAFE-01..10`) and verification log
- **[PACKAGING.md](PACKAGING.md)** — Dependencies, Arch AUR `PKGBUILD`, and cross-platform guide
- **[ROADMAP.md](ROADMAP.md)** — Completed milestones and next steps
