# Behavior audit · 27 December 2026

Updated 27 Dec 2026 after P0 safety, P1 controls/persistence, and performance batch (`184 passed, 0 failed` isolated headless suite; see [safety notes](SAFETY.md)). Source locations are relative to `src/` and may drift. This is a prioritized sample, **not** exhaustive parity. A reference describes an example, not a requirement to match its default. A dash means a Rust-FM requirement or an open question, not an upstream claim.

**Evidence:** Risk = unsafe path in source; Partial = a concrete limitation; Code = handler located, not verified live; Probe = workflow requires investigation; Failed = reproduced failure (see [safety notes](SAFETY.md)). Promote only the tested scope to Verified with a dated test or live record. Use Deferred / Excluded with a reason for rejected features. P0 protects data, P1 covers everyday use, P2 is optional refinement, P3 specialist tooling.

## Operations and recovery

| ID | Priority / evidence | Reference and local observation | Acceptance check |
|---|---|---|---|
| SAFE-01 | P0 Verified (headless) | T1 · `transfer.rs` staged replacement with fd pre-verification and atomic `renameat2(RENAME_EXCHANGE)`; `replace_file()` rolls back on any mismatch | Same-size edits and same-inode swaps rejected; source/destination edits detected during copy and move; per-item errors aggregated |
| SAFE-02 | P0 Verified (headless) | — · `app.rs` rename history uses no-replace; `rename_history_preserves_reused_names_and_allows_retry` | Occupied undo target and dangling symlink redo target preserved; retry both |
| SAFE-03 | P0 Verified (headless) | K1 · 27 Dec 2026 `CreatedItemSnapshot` (size, mtime, Unix `dev`/`ino`, dir children) + `Modal::ConfirmUndoModifiedCopy` (Cancel-default); `safe03_copy_duplicate_create_undo_protects_modified_replaced_and_nonempty_folders` | Edit, replace, or populate folder → Ctrl+Z warns; Cancel preserves bytes, tags, and undo entry; unmodified undoes smoothly. Live modal check open. |
| SAFE-04 | P0 Verified (headless) | T1 · 27 Dec 2026 `overwrite_all_cannot_erase_a_directory`; approved policy: non-empty folder replacement stays refused (Skip / Auto-Rename only) | Nested file preserved after file-level apply-all; verify disabled action live. |
| SAFE-05 | P0 Verified (headless) | K1 · 27 Dec 2026 `app.rs` keeps overwritten items distinct from newly created items, never advertises Undo when restoration is impossible; `safe05_ops01_overwrite_undo_separation_and_redo_availability` | Pure overwrite clears undo & suppresses toast Undo; mixed batch scopes undo to new items only. Verify in live UI. |
| SAFE-06 | P0 Verified (headless) | X · 27 Dec 2026 `trash_ops.rs` atomic `TrashEntryId` capture/restore + `app.rs` exact Trash undo; `trash_ops::tests::safe06_*` & `app::tests::safe06_trash_undo_restores_exact_version_within_one_second` | Two same-path versions trashed within 1s restore exact v2 then v1; ambiguous path-only fallback explicitly declined. |
| SAFE-07 | P0 Verified (headless) | — · 27 Dec 2026 `transfer.rs` deterministic traversal + `TransferReport` surfaced in `app.rs`; `safe07_mid_folder_cancellation_preserves_preexisting_and_reports_partial` | Mid-folder cancel preserves pre-existing files and reports completed/skipped/partial/remaining entries. |
| SAFE-08 | P0 Verified (headless) | — · 27 Dec 2026 `transfer.rs` `MoveOutcome::CopiedSourceNotRemoved` + `UnremovedMoveSource` surfaced in `app.rs` without clearing cut state; `safe08_cross_device_move_source_removal_failure_preserves_intact_copy` | Cross-device source-removal failure keeps both intact copies and distinguishes copied-but-not-removed from completed move. |
| SAFE-09 | P0 Verified (headless) | — · 27 Dec 2026 `transfer.rs` canonical self/descendant & symlink-alias checks before conflict handling; `safe09_self_descendant_aliases_refused_before_conflict_and_same_dir_copy_uses_sibling` | Nested/alias destinations refused before conflict prompt; same-directory copy uses distinct sibling name. |
| SAFE-10 | P0 Verified (headless) | — · 27 Dec 2026 `bulk_rename.rs` no-replace two-phase staging & two-phase rollback retaining recovery paths; `bulk_rename::tests::*` | Swap failure restores every original byte, surfaces cleanup failures, and retains recovery paths. |
| OPS-01 | P1 Verified (headless) | W · 27 Dec 2026 `can_undo()`, `can_redo()`, `UndoAction::supports_redo()`, `PaletteAction::Redo`, `last_undo_not_redoable`, `ApplyBulkRename` via `push_undo`; `safe05_ops01_overwrite_undo_separation_and_redo_availability` | Rename/Move redo supported; Copy/Trash undo accurately reports redo unsupported in status & Command Palette. |
| OPS-02 | P1 Code | N1 · `app.rs:16941–17015` confirmation focus is configurable | On disposable files test Shift+Delete, arrows, Enter, Escape and both saved defaults. Never let a second keypress affect the next item. |
| OPS-03 | P1 Code | T1 · `app.rs:8851–8919`, `transfer.rs:268–307` default focus Auto-Rename | Check sizes, paths and timestamps. Try Skip, Cancel and Auto-Rename with two conflicts; a new batch must forget the previous choice. |
| OPS-04 | P1 Partial | X · `trash_ops.rs:23–43,140–165` list/count read the home Trash | Test restore with occupied original name and missing metadata. Audit removable-volume Trash separately; never assume empty global Trash from a home-only count. |
| OPS-05 | P1 Probe | Y · `app.rs:3064–3073`, `fs_ops.rs:1872–1918` URI list and app-local cut state | Copy and cut across two apps using spaces and Unicode. Replace clipboard externally. No stale cut may move unrelated files; check skipped items. |

## Navigation and daily use

See [controls inventory](CONTROLS.md) for exact gestures, all configurable defaults and the eight settings tabs.

| ID | Priority / evidence | Reference and local observation | Acceptance check |
|---|---|---|---|
| NAV-01 | P1 Code | D · `app.rs:1564–1583,3142–3153` F3 and other-pane transfers | Navigate independently, transfer in both directions, close split while right active; verify destination, selection and history. |
| NAV-02 | P1 Code | T2 · `app.rs:3481–3502,4544–4575` side buttons and history | Navigate A→B→C, go back twice and forward. Check each tab and ensure a modal blocks background navigation. |
| NAV-03 | P1 Probe | D · `app.rs:2042–2054,2169–2176,4413` closed-tab stack stores directory | With two tabs open, pin one and verify middle-click leaves it open. Unpin it, middle-click to close, then reopen with Ctrl+Shift+T. Repeat with a missing directory and check the other tab is unchanged. |
| NAV-04 | P1 Code | T3 · `app.rs:3532–3559` type-ahead buffer expires at 1.2 s | Type a prefix, wait, type another. Check visual feedback, repeated initials and no selection changes while editing. |
| NAV-05 | P1 Probe | T3 · `app.rs:3175–3181,7272–7290` selection and activation | Ctrl-select, Shift-range, then drag one selected item. Verify the full intended set and no unintentional open across three views. |
| DND-01 | P1 Verified (headless) | T2 · 27 Dec 2026 `app.rs::pin_dropped_places` pins all valid unique dropped folders in order and reports ignored duplicates/non-folders; `dnd01_drop_multiple_folders_onto_places_pins_all_and_reports_ignored` | Multi-folder drop + duplicate + file pins all unique folders in order without moving; live Wayland DnD check open. |
| DND-02 | P1 Code | T2 · `app.rs:5353–5389,6329+` row reorder and file transfer use different payloads | Differentiate “Pin”, “Reorder”, “Copy to” and “Move to” before release; check reorder persists and middle-click opens a tab. |
| DND-03 | P1 Partial | T3 · `app.rs:3097–3113,6430–6434` external drop uses active directory; internal drop hit-tests | Drag externally over inactive pane and folder. Show exact target and action. Decide modifier policy explicitly rather than silently adopting partition defaults. |
| DND-04 | P1 Probe | T3 · `app.rs:1349–1365,4413` spring folders vs tab targets | Hover folder, then another tab, scroll at edge, Escape. Record which targets activate; cancellation never transfers. |
| KEY-01 | P1 Verified (headless) | T4, W · 27 Dec 2026 `shortcuts.rs` `find_conflict`/`try_set`/`set_or_swap`/`try_reset` + `app.rs` conflict banner, Swap Bindings, Cancel, single-action Reset; `shortcuts::tests::*` & `dolphin_places_trees_groupby_checkboxes_and_shortcuts_headless` | Detects configurable & fixed collisions, swaps or cancels safely, resets one action without resetting others. Live Wayland check open. |
| KEY-02 | P1 Probe | W · `shortcuts.rs:213,221,224`, `app.rs` both Ctrl+N and Ctrl+Shift+N create folders; F3 splits, Ctrl+F filters | Document aliases and differences from Explorer. Ensure help reflects rebinding and text fields own editing shortcuts. |
| KEY-03 | P1 Verified (headless) | — · 27 Dec 2026 dynamic `CycleTheme` shortcut labels in toolbar tooltip, F1 help, and Command Palette; `key03_cycle_theme_labels_reflect_default_and_remapped_shortcut` | Fresh profile shows `Ctrl+Shift+L` (no `Ctrl+Shift+M`) in all 3 places; remapping updates all 3 and cycles once. |
| KEY-04 | P1 Verified (headless) | — · 27 Dec 2026 `Ctrl+Shift+H` reserved for Properties + Checksums in `FIXED_APP_CHORDS` and restricted from plain `Shift+H`; `dolphin_places_trees_groupby_checkboxes_and_shortcuts_headless` | Conflicting `Ctrl+Shift+H` rebind rejected; non-conflicting rebind persists across restart with both actions accessible. |
| UI-01 | P1 Verified (headless) | — · 27 Dec 2026 responsive Settings rail + `settings_dialog_all_six_tabs_live_behavior_and_full_prefs_roundtrip` | All 8 tabs (including Toolbar & Shortcuts) verified clickable at 1200×780 (1.0×) and 800×520 (1.25×) with prefs round-trip & reset. Live check open. |
| UI-02 | P1 Probe | — · `app.rs:12779,14134,17471` menu and viewport handling | Open item and empty-space menus at all corners at 640×480 and 1280×720. Reach last item by keyboard and mouse without clipping. |
| UI-03 | P1 Code | — · `app.rs:16397–16423`, `fs_ops.rs:1190` sidebar width | Drag width, release, resize, hide/show and relaunch; distinguish temporary window constraints from saved preference. |
| UI-04 | P1 Probe | — · `app.rs:14198–14223` dialog focus | Reach all enabled actions without mouse; show focus in both themes, dismiss only topmost dialog, return focus to original pane. Check screen reader labels live. |
| UI-05 | P2 Probe | — · `fs_ops.rs:1254–1334` theme, font and sidebar visibility defaults | Empty profile: unused tags should not take space. Add/remove last tag and verify overrides, font scaling and contrast after restart. |
| UI-06 | P1 Verified (headless) | — · 27 Dec 2026 approved policy: retired obsolete `Show Bookmarks` toggle from Settings → Sidebar; legacy `show_bookmarks_sidebar` tolerated/ignored on load while migrated pins stay under unified Places; `settings_dialog_all_six_tabs_live_behavior_and_full_prefs_roundtrip` & `fs_ops::tests::*` | `Show Bookmarks` absent in Settings → Sidebar; `Show Places` and migrated custom pins preserved. |

## Search, views, advanced operations and integration

| ID | Priority / evidence | Reference and local observation | Acceptance check |
|---|---|---|---|
| FIND-01 | P1 Partial | N2 · `dir_loader.rs:237`, `fs_ops.rs:1170–1252` no equivalent global recursive scope field | Distinguish filter, name search and content search. Check mounted folders and cancellation before deciding on a local-only default. |
| FIND-02 | P1 Code | — · `content_search.rs:21–39,115,236` helper and fallback | Same fixtures with and without helper: compare hidden files, binary files, result cap, spaces and line numbers. |
| VIEW-01 | P1 Code | C · `fs_ops.rs:315,1254–1334`, `app.rs:15579,17609–17640` | Sort 2/10 and mixed case with folders first on/off. Switch tabs, show hidden, group and restore per-folder choices. |
| VIEW-02 | P1 Partial | M, L · `fs_ops.rs:1238–1251` type and size limits, no explicit local-only thumbnail preference | Exercise cached vs new previews on a simulated slow mount. Check disabled categories do not launch expensive helpers. |
| VIEW-03 | P1 Probe | — · `preview.rs:282–310`, `app.rs:15445` generation-tagged preview requests | Rapidly step text→image→PDF→corrupt file. Never show stale content; close Quick Look with Escape. |
| ARC-01 | P1 Partial | F · `archives.rs:20–56,75,176`, `fs_ops.rs:782–790,828` 7z creation vs ZIP/TAR extraction filter | Create, peek and extract ZIP and 7z separately. Preserve nested bytes; explain unsupported formats and missing helpers before execution. |
| TOOL-01 | P2 Verified (headless) | B · 27 Dec 2026 `diff.rs` metadata + streaming byte/line cap (`DEFAULT_MAX_DIFF_BYTES = 2 MiB`) and binary detection + `app.rs` Diff modal banners; `diff::tests::*` & `tool01_diff_modal_displays_truncation_and_binary_notices` | Large/binary files never freeze; modal visibly displays binary detection, truncation reason, and file sizes. Binary diff viewer remains optional. |
| TOOL-02 | P2 Code | — · `checksum.rs:82–135` manifest writer and verifier | Verify unchanged, altered and missing files separately; refuse an entry outside the manifest directory. |
| TOOL-03 | P2 Code | — · `custom_actions.rs:224,291,307,378` selection matching and expansion | With an inert argument recorder verify spaces, quotes, multiple selections and no execution when cancelled. |
| SYS-01 | P1 Probe | — · `fs_ops.rs:389,777`, `transfer.rs:396–399` permission handling | Check executable bit, symlink target and permission failure. Distinguish owner display from owner editing. |
| SYS-02 | P1 Code | — · `drives.rs:305–324,567–582` normal vs forced actions | Simulate busy drive, cancel, retry. Never select force by default; no live unmount in automated tests. |
| SYS-03 | P1 Code | — · `remote.rs:107–163` URI validation and mount discovery | Reject invalid URI, simulate disconnect and missing service; no stuck spinner or credentials in status. |
| SYS-04 | P1 Code | — · `open_with.rs:191–265,552` default and one-off launches | Mock handlers. Open once must not alter default. Failed association changes must not report success. |
| SYS-05 | P1 Probe | — · `dir_loader.rs:37–92`, `watcher.rs:47–83` background load and watcher | Navigate quickly through a large tree in both panes. Measure responsiveness and peak memory; stale results and events must not replace active view. |
| SYS-06 | P1 Probe | — · `fs_ops.rs:1345,1560`, `app.rs:2042` session state | Restart with renamed or unavailable tabs, invalid preferences and a read-only config path. Preserve usable settings and report persistence failures. |
| SYS-07 | P1 Verified (headless) | — · 27 Dec 2026 atomic `fs_ops::atomic_write_file` across all 7 stores + non-dismissive `⚠ Not saved` top banner with `Retry` in `app.rs`; `sys07_persistence_save_errors_surface_retry_and_recover` & module save-error tests | Directory-at-path failure surfaces persistent warning + Retry; restoring access & clicking Retry saves and reloads cleanly. |

## Reference register

Public documentation and source samples read 27 Dec 2026. Branch links can change; record an exact revision before depending on a particular version. No comparison application was exercised live in this pass.

- K1 [KDE KIO undo](https://github.com/KDE/kio/blob/master/src/widgets/fileundomanager.cpp#L551-L563): checks modification time and asks before undoing a changed copy.
- D [Dolphin](https://userbase.kde.org/Dolphin/File_Management): independent split views, tabs and folder view options.
- T1 [Thunar transfers](https://github.com/xfce-mirror/thunar/blob/master/thunar/thunar-transfer-job.c#L628-L642): optional partial-copy policy; see also conflict choices around line 872. Not evidence of guaranteed rollback.
- T2 [Thunar side pane](https://docs.xfce.org/xfce/thunar/the-file-manager-window): drag folders from main area to add shortcuts; reorder and rename.
- T3 [Thunar interactions](https://docs.xfce.org/xfce/thunar/working-with-files-and-folders): partition-sensitive move/copy, tab hover, incremental selection.
- T4 [Thunar preferences](https://docs.xfce.org/xfce/thunar/preferences): shortcuts and click behavior.
- X [FreeDesktop Trash](https://specifications.freedesktop.org/trash/latest/): unique Trash entries, associated metadata and optional per-volume locations.
- N1 [GNOME Files deletion](https://help.gnome.org/users/gnome-help/stable/files-delete.html.en): recoverable Trash vs permanent deletion.
- N2 [Nautilus schema](https://github.com/GNOME/nautilus/blob/main/data/org.gnome.nautilus.gschema.xml#L86-L90): local-only, always or never recurse.
- M [Nemo schema](https://github.com/linuxmint/nemo/blob/master/libnemo-private/org.nemo.gschema.xml#L257-L264) and L [PCManFM-Qt preferences](https://github.com/lxqt/pcmanfm-qt/blob/master/pcmanfm/preferences.ui#L661-L664): local-only thumbnail controls.
- C [COSMIC Files config](https://github.com/pop-os/cosmic-files/blob/master/src/config.rs#L314-L321): folders first and hidden visibility.
- F [Files interaction tests](https://github.com/files-community/Files/blob/main/tests/Files.InteractionTests/Tests/ArchiveTests.cs#L45-L58): ZIP and 7z round trips.
- B [Double Commander binary viewer](https://github.com/doublecmd/doublecmd/blob/master/src/ubinarydiffviewer.pas): separate binary comparison view.
- Y [Yazi keymap](https://github.com/sxyazi/yazi/blob/main/yazi-config/preset/keymap-default.toml#L68-L71): cut/copy, paste and force-paste are distinct.
- W [Windows shortcuts](https://support.microsoft.com/en-us/windows/keyboard-shortcuts-in-windows-dcc61a57-8ff0-cffe-9796-cb9706c75eec): undo, redo, F2, F3 and Ctrl+Shift+N. Compare familiarity, not default-key uniformity.
