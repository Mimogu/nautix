# File operation checks

Test only in a fresh disposable directory and isolated user profile. Names below are relative to that directory. Keep the existing data set for inspection after a failure. These are release criteria, not promises about the current binary.

## Adversarial QA, property testing, mutation testing, optimization & v0.1.6 release · 02 January 2027

Environment: Linux, isolated temporary `HOME`, `TMPDIR`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, and `XDG_RUNTIME_DIR` (isolated outside `dbus-run-session`, `WAYLAND_DISPLAY`/`GNOME_KEYRING_CONTROL`/`DBUS_SESSION_BUS_ADDRESS` unset), `CARGO_HOME=/home/mimogu/.cargo`, `cargo-mutants v27.1.0`, `rustc 1.101.0` (`-C instrument-coverage`, `llvm-profdata`, `llvm-cov`), plus full-LTO release build (`lto = true`, `codegen-units = 1`, `opt-level = 3`, `strip = true`).

Commands and results:
- **OSV dependency audit** (`api.osv.dev/v1/querybatch`, 497 crates.io packages in `Cargo.lock`): **0 security CVEs** (`zbus` `5.19.3` & `6.12.0`, `zvariant` `5.15.3`); 5 remaining entries are informational `unmaintained` advisories (`chrono`, `ttf-parser`, `zbus_names`, `zvariant`, `zvariant_derive`).
- `rg -n 'allow\(dead_code\)' src/`: **0 matches**; `desktop-file-validate assets/nautix.desktop`: **PASS**.
- `cargo clippy --offline --locked --all-targets -- -D warnings`: **0 warnings, 0 errors**.
- `cargo clippy --offline --locked --bin nautix -- -D warnings -W clippy::perf -W clippy::redundant_clone -W clippy::needless_collect`: **0 warnings, 0 errors** (eliminated all 8 production `redundant_clone` allocations in `src/app.rs`, added `env -u`/`-C`/`-S` flag-value skipping in `src/custom_actions.rs::extract_primary_bin`, and fixed Preferences → Views & Sorting **Default View** / **Group By** / **Sorting** to clear stale per-folder overrides across all folders rather than only the current folder).
- `RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables -D unused_mut -D unreachable_code" cargo check --offline --locked --all-targets` & `--bin nautix` (with `-W unused_crate_dependencies`): **0 warnings, 0 errors, 0 unused crates**.
- Isolated test suite (`dbus-run-session -- cargo test --offline --locked -- --test-threads=4`): **537 passed, 0 failed, 0 ignored** (up from 503; +34 new tests including `src/qa_suite.rs` with 23 adversarial/property/fuzz/CWE/concurrency tests and `settings_default_view_applies_to_all_folders_and_clears_per_folder_overrides`).
- **LLVM source-based coverage** (`cov_baseline` → `cov_final`):
  - Overall: **81.30% → 82.62%** lines (**+1.32%**), **81.18% → 83.22%** regions (**+2.04%**), **79.51% → 82.54%** functions (**+3.03%**).
  - Key module lifts: `portals.rs` (`69.85% → 81.31%`, +11.46%), `terminal_panel.rs` (`79.00% → 87.21%`, +8.21%), `main.rs` (`67.47% → 74.76%`, +7.29%), `custom_actions.rs` (`79.51% → 85.09%`, +5.58%), `metadata.rs` (`82.19% → 85.21%`, +3.02%), `drives.rs` (`73.56% → 76.08%`, +2.52%), `archives.rs` (`78.51% → 80.85%`, +2.34%), `theme.rs` (`88.78% → 90.60%`, +1.82%), `trash_ops.rs` (`85.11% → 86.08%`, +0.97%), `tags.rs` (`90.08% → 90.99%`, +0.91%), `open_with.rs` (`81.12% → 81.80%`, +0.68%), `remote.rs` (`86.31% → 86.93%`, +0.62%), `fs_ops.rs` (`84.35% → 84.93%`, +0.58%), `qa_suite.rs` (new, `98.64%`).
- **`cargo-mutants` security verification** (baseline run + targeted re-verification):
  - **Batch 1** (`archives.rs`, `open_with.rs`, `terminal_panel.rs` incl. `format_paste_bytes`): **81/81 killed** (71 caught, 10 infinite-loop timeouts, **0 missed**).
  - **Batch 2a** (`fs_ops.rs`, `remote.rs`, `transfer.rs`): 154 tested (100 caught, 2 timeouts, 9 unviable, 43 missed initially — 14 Windows/non-Unix `#[cfg]` stubs, 29 Linux-reachable targets patched via regression tests).
  - **Batch 2b** (`trash_ops.rs`, `custom_actions.rs`): 102 tested (73 caught, 7 timeouts, 2 unviable, 20 missed initially — patched via regression tests).
  - **Batch 2 re-verification** (65 targeted mutants across patched lines): **53 caught, 2 unviable, 10 explained residual** (1 `#[cfg(not(unix))]` `transfer.rs:524` branch, 2 `is_valid_owned_trash_dir` symlink equivalents, 2 fail-closed `NotFound` equivalents, 1 `redact_uri_credentials` `* 1` equivalent, 1 `migrate_legacy_config_if_needed` global-`HOME` wrapper, 1 `atomic_write_file` seq-collision guard, 1 `atomic_write_file` FUSE/VFAT `fsetperm` branch, and `validate_entry_name_windows:213` fixed afterward with an explicit `"cannot be empty"` message assertion).

Remaining observations / risks:
- Fixed the `OpenWith` async-load layout clip bug (`FloatingKind::OpenWith` now reserves stable scroll-area height relative to `available_height` so bottom `Run`/`Cancel` buttons are never clipped when apps arrive asynchronously; `all_phase_b_modals_and_backends_headless_interactive` passes deterministically) and added dedicated scrollbar clearance margins (`right: 14px` in Sidebar & Preview Inspector, `right: 12px` in Entry Context Menu), visually verified across 12 live `Xvfb` PNG captures (Obsidian, Daylight, Split View + Terminal, Settings Views & Sorting, Sidebar Drives, Context Menu).
- Live Wayland compositor, cross-app clipboard/DnD, HiDPI, screen-reader focus, removable-volume Trash, and live phone/server mount checks remain open.

## Full-app security, cross-platform & Issue #3 hardening · 01 January 2027 (v0.1.3)

Environment: Linux, isolated temporary `HOME`, `TMPDIR`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_RUNTIME_DIR` (isolated outside `dbus-run-session`, `WAYLAND_DISPLAY` unset), plus pure-X11 `Xvfb` visual verification (`1280×800`, `LIBGL_ALWAYS_SOFTWARE=1`, no DRI3/Vulkan) and Windows CI + WinApps VM verification.

Commands and results:
- `rg -n 'allow\(dead_code\)' src/`: **0 matches**.
- `cargo clippy --offline --locked --all-targets -- -D warnings`: **0 warnings, 0 errors**.
- `RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables -D unused_mut -D unreachable_code" cargo check --offline --locked --all-targets`: **0 warnings, 0 errors**.
- Isolated test suite (`dbus-run-session -- cargo test --offline --locked -- --test-threads=4`): **503 passed, 0 failed, 0 ignored** (+65 new regression tests).
- `ldd target/debug/nautix`: hard-links only `libc`, `libm`, `libgcc_s` (zero hard-linked X11/Wayland).
- Pure X11 `Xvfb` live render (`Adaptive` theme + CJK/Arabic/Korean/Emoji/leading-`-` filenames): visually verified crisp via `glow` OpenGL fallback.

Key P0/P1/P2 fixes verified:
- **Archive & extraction hardening (`src/archives.rs`)**: Single-open `O_NOFOLLOW` private `0700` snapshot used for both validation and extraction (closes TOCTOU swap); multi-hop symlink chain resolver (`d/a -> ..` + `d/b -> a/../../outside` rejected); Windows drive-prefix (`C:\`, `C:rel`) & NTFS ADS (`:`) rejection; ASCII control-char rejection; fail-closed `zipinfo`/`7z`/`unrar` parsers & duplicate ZIP member check; random-suffix `0700` staging dirs + atomic `rename_no_replace` archive creation; `-p-` / `-n` / `C.UTF-8` locale / shell-quoted `tar -I`.
- **FS safety, durability & non-UTF-8 (`src/fs_ops.rs`, `src/transfer.rs`, `src/trash_ops.rs`, `src/places.rs`, `src/metadata.rs`, `src/image_tools.rs`)**: Real Windows `(volume_serial, file_index)` file IDs, `CreateFileW` `open_nosymlink`/`fd_matches_expected`, `MoveFileExW` `rename_no_replace` + same-file case-only rename; `copy_recursive` `sync_all` + checked `close(2)` + size check before cross-device source deletion; `atomic_write_file` preserving `0600` mode, symlinked dotfiles, and parent-dir `fsync`; lossless non-UTF-8 round-trips in Trash/Restore, `places.ini`, `MetadataStore`, `FolderColorStore`, `duplicate_item`, and `build_terminal_argv`; `image_tools` atomic `rename_no_replace` + `sync_all`.
- **Windows native APIs (`src/fs_ops.rs`, `src/drives.rs`, `src/sys_caps.rs`, `src/cmd_drawer.rs`, `src/theme.rs`, `src/main.rs`, `src/git_status.rs`, `packaging/windows/nautix.iss`)**: Replaced PowerShell clipboard with native Win32 `CF_HDROP`/`CF_UNICODETEXT`/`PNG` (eliminates Unicode-quote injection & OEM mojibake); `GetLogicalDrives`/`GetDriveTypeW`/`GetVolumeInformationW`/`GetDiskFreeSpaceExW`/eject; `PATHEXT` capability scanning + `tar.exe` -> `bsdtar` detection; Job Object process-tree kill in `cmd_drawer` & `run_command_*_with_timeout`; `ColorizationColor` ARGB fix + Windows font dirs; UNC `file://` decoding; verbatim `\\?\` normalization in `git_status`/`thumbs`/`preview`; `nautix.iss` `"%V."` drive-root fix.
- **UI, terminal, search & Open With (`src/app.rs`, `src/terminal_panel.rs`, `src/open_with.rs`, `src/custom_actions.rs`, `src/remote.rs`, `src/dir_loader.rs`)**: DEC `?2004` bracketed paste + `fish` `\` sync escaping; blocking-dialog/popup guards on Command Drawer, Filter Bar, and unfocused Command Palette; global prefs isolation under `remember_folder_views`; Undo/Redo metadata/tag/folder-color snapshots & partial-failure preservation; `.desktop` 1 MiB cap, symlink-dir skip, multi-file `%f`/`%u` & composite `%F`/`%U`; `/proc`/`/sys`/`/dev` skip + search truncation indicator; `remote.rs` bare-host `@`-in-path routing & multi-byte UTF-8 whitespace panic fix; `theme.rs` `parse_hex_color` ASCII guard & cheap wallpaper fingerprint cache.

## Nautix rebrand, dynamic capabilities, folder Merge, per-folder zoom & visual polish · 01 January 2027

Environment: Linux, isolated temporary `HOME`, `TMPDIR`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME` (`mktemp -d` + `EXIT` trap; `CARGO_HOME`/`RUSTUP_HOME` pointed at local offline cache).

Commands and results:
- `rg -n 'allow\(dead_code\)' src/`: **0 matches**.
- `rg -in 'rust[-_ ]?fm|rustfm' src/ assets/ Cargo.toml`: only intentional legacy migration constant (`LEGACY_CONFIG_DIR_NAME = "rust-fm"`), legacy env-var fallbacks (`RUST_FM_THUMB_WORKERS`, `RUST_FM_ISOLATED_TRASH_ONLY`), and migration tests.
- `RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables -D unused_mut -D unreachable_code" cargo check --offline --locked --bin nautix`: **0 warnings, 0 errors**.
- `RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables -D unused_mut -D unreachable_code" cargo check --offline --locked --all-targets`: **0 warnings, 0 errors**.
- `cargo clippy --offline --locked --all-targets -- -D warnings`: **0 warnings, 0 errors**.
- `cargo test --offline --locked -- --test-threads=2`: **432 passed, 0 failed, 0 ignored** (including Wave-2C headless tests covering `per_folder_zoom` enabled vs global across navigation without clobbering global default zoom, non-destructive folder `Merge` conflict dialog preserving `dst` tags with `SAFE-04` Overwrite refused, fail-closed `lsar`/`tar`/`bsdtar`/`unrar` archive validation & `-`-prefixed path sanitization, UTF-8 custom action command splitting, dynamic Compress/Properties live `SetDefaultApp` refresh/Settings `System` tab/ConnectServer GVFS chips/empty-space `"Open Terminal Here (<name>)"`, and narrow `1024×700` Split View Selection Mode & Open With non-overlapping layout).

Remaining live checks (not covered by headless runs): live Wayland compositor input/shortcuts, cross-app clipboard (`OPS-05`), native Wayland fractional HiDPI scaling, screen-reader accessibility labels (`UI-04`), removable-volume Trash (`OPS-04`), external cross-app drag targets (`DND-03`, `DND-04`), and live phone/server mounts (`SYS-02`, `SYS-03`).

## Material 3 overhaul, rich Properties/Disk Info, location autocomplete & dead-code cleanup · 31 December 2026

Environment: Linux, `env -i` isolated temporary `HOME`, `TMPDIR`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, with `DISPLAY`, `WAYLAND_DISPLAY`, and `DBUS_SESSION_BUS_ADDRESS` unset for headless checks (`CARGO_HOME`/`RUSTUP_HOME` pointed at local offline cache), plus real rendered PNG visual verification under Xvfb (`1280×800` and `840×560`).

Commands and results:
- `cargo clippy --offline --locked --all-targets -- -D warnings`: **0 warnings, 0 errors**.
- `RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables -D unused_mut -D unreachable_code" cargo check --offline --locked --all-targets`: **0 warnings, 0 errors** (zero `#[allow(dead_code)]` across `src/`).
- `cargo test --offline --locked -- --test-threads=2`: **234 passed, 0 failed, 0 ignored** (up from 225; +9 new Material 3, icon, theme, metadata, storage, location-autocomplete, Properties/DriveProperties, and compact context-menu regression tests; stabilized `safe07` cancellation with synchronous `TransferHooks::on_progress`).
- `cargo build --offline --locked --release`: **PASS** (`target/release/rust-fm`, 0 warnings, zero new `Cargo.toml`/`Cargo.lock` dependencies).
- Real Xvfb PNG visual audit across **8 Material 3 rendered views** (`01_m3_context_menu_compact`, `02_m3_properties_audio`, `02b_m3_properties_details_perms`, `03_m3_drive_card_and_disk_info`, `04_m3_location_autocomplete`, `05_m3_modern_folders_and_preview`, `06_m3_settings_cards`, `07_m3_daylight_modern`): **8/8 visually verified pixel-clean** after fixing atomic `m3_chip` wrapping, `Disk Info`/`Properties` vertical fit, and Preview Inspector `Type:` consistency caught in Pass 1.

Verified cleanup & feature additions:
- **Dead-code, duplicate & backup hygiene**: Removed leftover `.zenith-swarm/` directory and `/.zenith-swarm/` `.gitignore` entry; verified zero stray/backup files; consolidated duplicated `Sha256`, `shell_quote`, `percent_decode`, `glob_matches_ci`, `natural_cmp_ci`, `is_image_extension`, and `format_video_duration`; removed dead `compress_to_tar_gz`, unused `portals.rs` `ask == false` branches, and redundant `FmPrefs::{grid_mode, thumb_size}` struct fields (preserving INI backward compatibility).
- **Compact 100%-icon context menus (`app.rs`, `icons.rs`)**: Entry/Empty-Space menus bounded to `246–280px` with 100% vector icons across every row (`Open` -> `UiIcon::OpenFile`, `Create Symlink…` / `Paste as Symlink` -> `UiIcon::Link`, `Select All`/`Pattern`/`Invert` -> `UiIcon::SelectAll`, Drive `Disk Info…` -> `UiIcon::Info`, plus full icon Sidebar menus).
- **Material 3 Properties, Disk Info, Sidebar Drives, Preview Inspector & Settings (`app.rs`, `theme.rs`, `fs_ops.rs`, `drives.rs`, `preview.rs`, `thumbs.rs`)**: Modern layered M3 folders & file icons, `m3_card_frame`/`m3_switch`/`m3_chip`/`paint_storage_bar` helpers, tabbed Properties Inspector (General/Details/Permissions/Checksums + friendly Default App + Size on disk + 3-column Timestamps + live Owner/Group/Others `set_unix_mode` + `+x` `set_executable`), enriched `DriveEntry` + dedicated `DriveProperties` Disk Info Inspector (device, mount, fs, model, UUID, mount options, storage & inode bars), and live location bar autocomplete dropdown (`list_location_suggestions`, `>= 5` matches, `ArrowUp`/`ArrowDown`+`Enter`, `Tab` completion).

## UI overhaul, audio covers & P0/P1 stress-audit hardening · 31 December 2026

Environment: Linux, isolated temporary `HOME`, `TMPDIR`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_STATE_HOME`, with `DISPLAY`, `WAYLAND_DISPLAY`, and `DBUS_SESSION_BUS_ADDRESS` unset for headless checks (`CARGO_HOME` pointed at local offline crate cache), plus real rendered PNG visual verification under Xvfb (`1280×800` and `840×560`).

Commands and results:
- `cargo clippy --offline --locked --all-targets -- -D warnings`: **0 warnings, 0 errors**.
- `RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables" cargo check --offline --locked --all-targets`: **0 warnings, 0 errors**.
- `cargo test --offline --locked -- --test-threads=2`: **225 passed, 0 failed, 0 ignored** (up from 184 baseline; +41 new security, safety, audio-cover, WCAG contrast, and interactive UI regression tests).
- `cargo build --offline --locked --release`: **PASS** (0 warnings; zero new `Cargo.toml`/`Cargo.lock` dependencies).
- Real Xvfb PNG visual audit across **9 rendered views** (Obsidian Grid with embedded MP3 album covers + `+`/`✓` multi-select + 3-zone status bar, Dolphin right-click context menu with aligned submenus, click-anywhere pre-selected location bar, List + Split View non-overlapping columns, Compact View inline checkboxes, Daylight light theme contrast + audio preview, compact Settings Thumbnails & Appearance tabs, and compact `840×560` Command Drawer): **all 9 visually verified clean** after fixing 5 layout defects caught in Round 1.

Verified P0/P1 stress-audit & UI fixes:
- **Expanded tree child safety (`app.rs`)**: `ContextAction` and `visible_rects` pass `PathBuf` (never `usize` `idx = 0`), with expanded-child-aware `selected_paths()` and `primary_selected_entry()` (`app::tests::expanded_tree_child_context_action_never_acts_on_entries_zero`).
- **Shortcut recorder isolation (`app.rs`)**: `handle_shortcuts` gates on `rebinding_action.is_none()` and clears recorder state on Settings close/tab switch (`app::tests::shortcut_recorder_blocks_delete_and_clears_on_close`).
- **INI injection & `NaN` float hardening (`fs_ops.rs`, `tags.rs`, `shortcuts.rs`)**: Escaped `\`, `\n`, `\r` in `FmPrefs` and `#`/`;`/`[` keys in `TagStore`; guarded all parsed `f32` values with `is_finite()`; validated conflicts in `ShortcutStore::load_from`.
- **Command & archive security (`custom_actions.rs`, `open_with.rs`, `archives.rs`, `fs_ops.rs`, `checksum.rs`, `remote.rs`, `drives.rs`, `cmd_drawer.rs`, `portals.rs`)**: Fixed quoted `"%f"`/`'%f'` shell injection; added `(dev, ino)` cycle guard + depth cap in `.desktop` scanner; pre-validated archive members (`..`, absolute paths, escaping symlinks/hardlinks) + `--force-local --no-same-owner --no-same-permissions` + `./`-prefixed `7z` args + `Stdio::null()`; fail-closed relative `.sha256` manifest canonicalization + FIFO rejection + 16 MiB cap; masked `set_executable` to read bits (`(mode & 0o444) >> 2`) and refused symlinks; `waitid` before `child.wait()` in `cmd_drawer` (blocks PID-reuse `SIGKILL` race) + bounded line/channel caps; redacted inline credentials in `remote.rs`; unmounted sibling partitions before `power_off` in `drives.rs`; reaped detached GUI child launches (zero zombies).
- **Audio covers & media hardening (`thumbs.rs`, `preview.rs`, `theme.rs`, `icons.rs`)**: Embedded album cover extraction (`MP3`/`FLAC`/`M4A`/`OGG`/`Opus`/etc.) via `ffmpeg` stdout pipe with zero `/tmp`, 5s timeout, `image::Limits` (16384×16384 / 128 MiB), `Thumb::MTime`+`Thumb::Size` freshness check, negative miss cache, `PreviewData::Audio` + `AudioMeta`, WCAG AAA `on_accent`, and WCAG AA Daylight category inks.
- **Interactive UI & MDI (`app.rs`)**: Working `+`/`✓` hover multi-select across Grid/List/Compact, zero-overlap 3-region status bar, click-anywhere pre-selected location bar, Dolphin/Thunar context menus (5-icon top strip removed), MDI `Escape` dismissal & worker cancellation, singleton Smart Search payload replacement, modal focus sync & `pending_modals` queue, and Trash View `confirm_permanent_delete` + error surfacing.

Remaining live checks (not covered by headless or Xvfb single-app runs): live Wayland compositor input/shortcuts, cross-app clipboard (`OPS-05`), native Wayland fractional HiDPI scaling, screen-reader accessibility labels (`UI-04`), removable-volume Trash (`OPS-04`), external cross-app drag targets (`DND-03`, `DND-04`), and large-tree interaction on modest real hardware (`SYS-05`). Still open for `SAFE-01`: edits before source open, indistinguishable filesystem timestamps, concurrent path substitution between verification and cleanup/rollback, and filesystems lacking `renameat2`.

## P0 safety & P1 controls verification · 27 December 2026

Environment: Linux, scratch `CARGO_TARGET_DIR`, isolated temporary `HOME`, `TMPDIR`, `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, with `DISPLAY`, `WAYLAND_DISPLAY`, and `DBUS_SESSION_BUS_ADDRESS` unset (`CARGO_HOME` pointed at local offline crate cache).

Commands and results:
- `cargo clippy --offline --locked --all-targets -- -D warnings`: **0 warnings, 0 errors**.
- `RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables" cargo check --offline --locked --all-targets`: **0 warnings, 0 errors**.
- `cargo test --offline --locked -- --test-threads=2`: **184 passed, 0 failed, 0 ignored** (up from 154 baseline; +30 regression tests).
- `cargo build --offline --locked --release`: **PASS** (0 warnings).

Verified in headless/unit tests:
- **SAFE-03**: `CreatedItemSnapshot` (size, mtime, Unix `dev`/`ino`, and directory children) blocks silent trashing of modified, replaced, or newly populated copy/duplicate/create targets; Cancel preserves file contents, tags, and undo entry; unmodified items undo smoothly (`app::tests::safe03_copy_duplicate_create_undo_protects_modified_replaced_and_nonempty_folders`).
- **SAFE-04**: Non-empty folder destructive replacement remains refused (Skip or Auto-Rename only; `transfer::tests::overwrite_all_cannot_erase_a_directory`).
- **SAFE-05 & OPS-01**: Overwritten items remain distinct from newly created items in transfer completion and undo history; Undo is never advertised on pure overwrites; Redo availability and Command Palette accurately distinguish supported (Rename/BulkRename/Moved) vs unsupported (copy/create, Trash) redo (`app::tests::safe05_ops01_overwrite_undo_separation_and_redo_availability`).
- **SAFE-06**: Atomic `O_CREAT|O_EXCL` `.trashinfo` + `TrashEntryId` capture/restore uniquely identifies two same-path versions trashed within 1 second; path-only fallback explicitly declines ambiguous same-second restoration (`trash_ops::tests::safe06_*`, `app::tests::safe06_trash_undo_restores_exact_version_within_one_second`).
- **SAFE-07 / SAFE-08 / SAFE-09**: Mid-folder cancellation preserves pre-existing files and surfaces structured `TransferReport` partial/cancelled counts; cross-device move source-removal failure preserves both intact copies and reports `unremoved_move_sources` without clearing cut state; self/descendant and symlink-alias targets are refused before conflict prompts and same-dir copy uses a distinct sibling name (`transfer::tests::safe07_*`, `safe08_*`, `safe09_*`).
- **SAFE-10**: Bulk rename uses `rename_no_replace` two-phase staging and two-phase rollback (re-staging before restoring on overlapping cycles), surfaces cleanup errors, and retains recovery paths (`bulk_rename::tests::*`).
- **UI-01 / UI-06 / KEY-01 / KEY-03 / KEY-04 / DND-01 / SYS-07 / TOOL-01**: All verified via dedicated headless UI and persistence tests.

Remaining live checks (not covered by headless runs): live Wayland compositor input/shortcuts, cross-app clipboard (`OPS-05`), HiDPI scaling, live modal/dialog screen-reader focus, removable-volume Trash (`OPS-04`), external drag targets (`DND-03`, `DND-04`), and large-tree interaction on real hardware (`SYS-05`). Also still open for `SAFE-01`: edits before source open, indistinguishable filesystem timestamps, concurrent path substitution between verification and cleanup/rollback, and unsupported filesystems lacking `renameat2`.

## Overwrite recheck · 27 December 2026

Linux: `cargo test --locked --offline --no-run -j2` with a scratch target, then the exact emitted binary `--test-threads=2` under fresh HOME, TMPDIR and XDG directories with display and session bus disconnected. **154 passed, 0 failed.** Includes source edit and cancellation during streaming, destination edits before copy/move, successful move retry, missing source, mixed file/folder conflicts and rename history collisions.

Two new fixture tests failed before the correction. A same-length destination edit (`old` → `abc`) was lost, and a same-length source edit during streaming still published stale `new` bytes over `old`. Tests force different modification times rather than relying on clock resolution.

House policy: check modification and status timestamps before exchange; exclude status time after exchange because the swap itself changes it. Refuse an unsupported exchange rather than retrying an unconditional rename. Metadata is not a content hash. Still open: edits before source open, indistinguishable timestamps, concurrent path substitution between verification and cleanup or rollback, unsupported filesystems, and live dialog behavior.

## Original results · 27 December 2026

**Two release blockers reproduced.** The application code is unchanged. In a temporary copy of the working tree, added two test-only probes (not in the repo). Built offline with `cargo test --offline --locked --no-run -j2`. Ran the resulting test binary with temporary HOME and XDG directories, display variables unset, no session bus and these arguments:

```text
--test-threads=1 audit_ transfer::tests::async_transfer trash_ops::tests:: settings_dialog_all_six_tabs dolphin_places_trees responsive_multi_device_viewports classic_core_keybinds undo_copy_paste_move_duplicate qol_keyboard_dialogs
```

Result: 9 existing tests passed, 2 new probes failed, 140 other tests not run. This checks backend and headless behavior, not live desktop integration. Recreate the probes in the identified test modules before fixing; the `audit_` filter alone does not install them.

- `transfer::tests::audit_failed_overwrite_preserves_old_file`: used `ActiveTransfer::spawn` for Copy, polled to `pending_conflict`, renamed the source and resolved Overwrite with apply-all off. Finished with zero successes and OS error 2. Destination read returned `None` rather than `old`.
- `app::tests::audit_undo_preserves_reused_name`: recorded the completed rename with `push_undo(UndoAction::Rename { from, to })` in a headless app, recreated the old path and invoked `undo_last()`. `one` contained `first` instead of `second`. This tests the history handler directly, not a simulated keyboard gesture.

## SAFE-01 — replacement is a transaction

Create `in/notes` containing `new` and `out/notes` containing `old`. Start copying the former into `out`. At the conflict prompt, move `in/notes` to `in/relocated` in another process. Choose **Overwrite**. Expect a failed transfer, zero successful items, `out/notes` still containing `old` and `in/relocated` containing `new`. Repeat for move. Also test full disk via injected write failure, cancellation mid-copy, and an unrelated file appearing after the prompt.

The worker in `src/transfer.rs:253–334` permanently removes the existing target before opening the source. `copy_file_chunked:368–401` writes directly to the final name. The successful overwrite test at `transfer.rs:501` does not cover source loss. Preferred fix: stage new content beside the target, validate before committing, preserve the old item on failure, clean up only owned temporary files. Do not assume a directory can be atomically replaced like a file. Cross-device move must not remove the source until the replacement is safely committed.

## SAFE-02 — history must not clobber a reused name

Rename `one` (contents `first`) to `two`. Create a different `one` containing `second` outside Nautix. Undo the rename. Expect a conflict, `one=second`, `two=first`, and a retry after resolving the conflict. Mirror this after a successful undo: recreate `two`, then redo. Include dangling links and concurrent changes. Check that tag mappings and history advance only when the intended operation succeeds.

Inline rename checks occupancy (`src/app.rs:1501–1534`), but undo and redo call `fs::rename` directly (`1845–1862`, `1969–1981`). A preflight check alone leaves a race: use a no-replace operation or safe refusal when the destination must be empty.

## SAFE-03 — don't trash somebody else's changes

Copy a file, then edit the copy, replace it at the same path, or add a child to a newly created folder. Undo. Require a warning or refusal before losing access to any later changes. Choosing Cancel must preserve contents, tags and the undo operation. Unmodified copies should still undo normally. Never equate a matching path with identity.

Verified (headless, 27 Dec 2026): `CreatedItemSnapshot` in `src/app.rs` records size, mtime, Unix `dev`/`ino`, and directory child snapshots (up to 512 entries) across copy, duplicate, new folder, new file, and template creation. `Ctrl+Z` verifies each target before trashing and opens `Modal::ConfirmUndoModifiedCopy` (defaulting focus to Cancel) on any mismatch; Cancel restores the undo entry and preserves file contents and tags. Reference baseline: [KDE KIO](https://github.com/KDE/kio/blob/master/src/widgets/fileundomanager.cpp#L551-L563).
