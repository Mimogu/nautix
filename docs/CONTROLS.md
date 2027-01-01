# Controls audit · 01 Jan 2027

This is a source inventory, not a claim that all bindings work on live Wayland. `src/shortcuts.rs` defines 37 configurable actions (including Dolphin `F4` embedded terminal, `Shift+F4` external terminal, `F7` Folders Tree, `Ctrl+Shift+Y` Sync Other Pane, `Shift+F5`/`Shift+F6` Copy/Move to Other Pane, `Ctrl+Shift+S` Unselect Pattern, and `Ctrl+Alt+V` Adjust View Display Style). Also inspect `src/app.rs::handle_shortcuts` before adding a chord: several common commands are handled separately. The two lists are not interchangeable.

| Area | Defaults in the configurable registry |
|---|---|
| Windows and tabs | Ctrl+T new tab · Ctrl+W close · Ctrl+Shift+T reopen · Ctrl+Alt+P pin · Ctrl+Shift+W new window |
| Create and change | Ctrl+N new folder · Ctrl+Alt+N new file · Ctrl+Shift+D duplicate · F2 rename · Delete Trash · Shift+Delete permanent delete |
| Inspect & Views | Alt+Enter properties · Space Selection Mode · Shift+Space Quick Look · Ctrl+P / F11 preview · Ctrl+U disk usage · Ctrl+Alt+V Adjust View Display Style |
| Navigation & Panes | F3 split (close active pane) · Ctrl+Shift+Y sync other pane · Shift+F5/F6 copy/move to other pane · Ctrl+H hidden · Ctrl+B sidebar · F7 folders tree · F5 refresh · Ctrl+J connect |
| Find & Select | Ctrl+F filter · Ctrl+Shift+F faceted search · Ctrl+Shift+S unselect pattern · Ctrl+Shift+U duplicate finder |
| Tools | Ctrl+Shift+P palette · Ctrl+backtick command drawer · F4 embedded terminal · Shift+F4 external terminal |
| Configuration | Ctrl+, settings · F1 shortcut help · Ctrl+Shift+L theme |

**Keyboard test recipe:** Verify every action from a file pane, then with rename, search, a modal and the shortcut recorder focused. Capture a non-default chord, cancel with Escape, assign, restart, try old and new chords, reset just that action, then reset all. Compare the effective label in menus, tooltips and help with the shortcut that actually fires. Check collisions with both rebinding targets and fixed commands (copy, cut, paste, undo, redo, select all). A single input should never perform two unrelated actions.

**Status update (01 Jan 2027):** `KEY-01`, `KEY-03`, and `KEY-04` plus recorder isolation, MDI `Escape`, dynamic labels, location bar autocomplete (`ArrowUp`/`ArrowDown`/`Tab`/`Enter`/`Escape` with `set_focus_lock_filter`), and Command Palette coverage are verified in headless tests:
- `handle_shortcuts` is gated on `rebinding_action.is_none()` (pressing `Delete` while recording never trashes files) and clears recorder state on Settings close or tab switch.
- Global `CommandDrawer` toggle reads `shortcut_store.chord(ShortcutAction::CommandDrawer)`, `PinCurrentTab` routes through `toggle_pin_tab`, Quick Look guards `ArrowLeft`/`ArrowRight`, fixed shortcuts enforce `!ctrl`/`!alt`/`!shift`, and all 17 MDI floating windows close on consumed `Escape` (cancelling `DuplicateFinder`/`ImageTools` workers; skipped while the embedded PTY terminal is focused).
- Toolbar tooltips, overflow menu, tab bar, Dolphin/Thunar context menus, F1 Help, Settings checkboxes, and Command Palette (all 37 rebindable actions exposed with `in_trash` guards) read dynamic chords from `ShortcutStore`.
- `ShortcutStore::load_from` validates conflicts while preserving saved swaps. Live Wayland pointer/keyboard checks remain open.

## Settings checklist

`src/fs_ops.rs` defines 88 preference fields (including `per_folder_zoom`, default `true`, alongside `confirm_dnd_action`, `show_folders_panel`, `show_recent_files_sidebar`, `show_hidden_places`, and `show_col_{ext,owner,group,link_target,created,rating,comment,tags}`; dead `show_bookmarks_sidebar` and redundant `grid_mode`/`thumb_size` struct fields remain retired with backward-compatible INI load migration), including session state. `src/app.rs` lists nine Material 3 card-based tabs with `theme::m3_switch` toggle rows (`Appearance`, `Behavior`, `Views & Sorting`, `Thumbnails & Preview`, `Sidebar`, `Toolbar`, `Shortcuts`, `Advanced`, and `System`). In a temporary profile, test each tab by pointer and keyboard; change a value, inspect its live effect, restart, then restore defaults and compare with the original profile. Track persisted state outside `FmPrefs` separately.

| Tab | First round-trip to check |
|---|---|
| Appearance | Theme swatch pills, dynamic fontconfig UI/monospace dropdowns (`Auto (<Family>)`), font scale (`0.85×–1.35×` formatted cleanly), row density, grid label lines (2/3); all controls reachable with non-overlapping right scrollbar at `840×560` and `1280×720`. |
| Behavior | Toggle single-click, hover `+`/`✓` selection badges, and confirm focus. Check selection modifiers, Enter and Escape independently, with disposable files. |
| Views & Sorting | Change grouping, hidden columns, sort, and `Remember zoom level per folder` (`per_folder_zoom`, also toggleable via Status Bar zoom `%` right-click menu); switch folders with folder memory and per-folder zoom on and off. |
| Thumbnails & Preview | Toggle Images, Videos, **Audio album covers** (`thumbs_audio`), PDFs, SVGs (with inline missing-tool hints from `sys_caps`), folder previews, and `max_text_preview_kb` (live-refreshes preview). |
| Sidebar | Obsolete `Show Bookmarks` toggle retired (`UI-06`; migrated pins stay under unified `PLACES`). Exposes `Folders Tree Panel (F7)`, `Expand Places section`, `Show Trash in Places`, `Expand Tags`, `Expand Smart Searches`, `Expand Recent Folders`, `Expand Recent Files`, `Expand Drives`, and `Expand Network / Remote`. |
| Toolbar | Hide Terminal, restart, restore it without relying on the hidden button. |
| Shortcuts | Rebind Toggle Hidden, verify recorder blocks `Delete`, reload and reset via the UI. Check the separate shortcuts store. |
| Advanced | Dynamic External Terminal ComboBox (`Auto (<Terminal>)`, detected terminals, `Custom…`), Manage Custom Actions, Clear Thumbnail Cache, Clear Recent Folders (persistent footer `Reset to Defaults` resets fonts, `split_view`, thumbs, and preview). |
| System | Live categorized capability chips for Archives (CLI & GUI), Terminals, GVFS Protocols, Media/PDF/SVG, Search/Git/Diff/Clipboard, and Fonts, plus async `Re-scan System Tools`. |

**Coverage update (31 Dec 2026):** `settings_dialog_all_six_tabs_live_behavior_and_full_prefs_roundtrip`, `modal_focus_skip_disabled_overwrite_queue_and_reset_split_view`, and Xvfb PNG captures at `840×560` verify all eight tabs, `thumbs_audio`, non-overlapping right scrollbar, theme swatch pills, and `reset_settings_to_defaults` (`UI-01`, `UI-06`). Live Wayland pointer/keyboard checks remain open.

### Preference inventory

Every field in `FmPrefs`, grouped by source default. These are not necessarily the values on a particular machine. The right-hand column is **what to test next**, not a pass result.

| Defaults | Field names | Check |
|---|---|---|
| obsidian, 1.0, auto, auto | `theme`, `font_scale`, `ui_font`, `mono_font` | Unavailable font after restart; check fallback and legibility. |
| false, true, true | `show_hidden`, `show_preview`, `show_sidebar` | Compare toggling by menu and shortcut before and after restart. |
| list, 100, true | `view_mode`, `zoom_percent`, `per_folder_zoom` | Legacy `grid_mode` / `thumb_size` INI keys still migrate on load and emit derived keys on save; toggle `per_folder_zoom` between per-folder and global zoom across folders, tabs, and split panes. |
| empty, empty, 0 | `bookmarks`, `session_tabs`, `session_active_tab` | Migrate pins only when appropriate; active tab within restored list. |
| false, none, empty | `split_view`, `split_dir`, `recent_folders` | Missing right-hand directory on restart, recent duplicate handling. |
| name, asc | `sort_col`, `sort_order` | Natural numeric names across tabs and folder overrides. |
| 82, 126, 86 | `size_col_w`, `mod_col_w`, `perms_col_w` | Narrow and wide resize; settings stay in sensible bounds. |
| 210, 300, false | `sidebar_width`, `preview_width`, `disk_usage_mode` | Hide, resize, relaunch; verify background scans stop when disabled. |
| true | `show_places_sidebar`, `show_tags_sidebar`, `show_smart_searches_sidebar` | Distinguish collapsed from hidden; empty sections and custom pins (`show_bookmarks_sidebar` struct field removed; legacy key ignored on load). |
| true | `show_recent_sidebar`, `show_drives_sidebar`, `show_network_sidebar`, `show_trash_sidebar` | Toggle with and without data; check independent results. |
| false | `show_recent_files_sidebar` | Collapsible `RECENT FILES` sidebar section (lazy-loaded on expand and persisted across restarts). |
| 15 | `max_recent_folders` | Test bounds 4 and 30; truncate only the history. |
| false, normal, 3 | `compact_toolbar`, `row_density`, `grid_label_lines` | Long names and large fonts in each layout. |
| true | `show_git_badges`, `show_drive_bars`, `show_video_badges` | Check each flag on an applicable fixture. |
| false, false, true | `single_click_open`, `confirm_trash`, `confirm_permanent_delete` | Confirm and cancel keyboard and mouse paths separately. |
| true, true, last, empty | `restore_session_tabs`, `remember_folder_views`, `startup_mode`, `startup_custom_dir` | Establish precedence for explicit CLI path vs restored session. |
| true | `enable_type_ahead`, `inline_rename_enabled`, `destructive_dialog_focus_confirm`, `double_click_empty_goes_up` | Toggle each in isolation and test focused text inputs. |
| true | `spring_loaded_folders`, `auto_select_created`, `show_toast_notifications`, `show_selection_checkboxes` | No surprise activation or lost keyboard feedback when off. |
| true, true, false | `dirs_first`, `natural_sort`, `case_sensitive_sort` | Mixed case, accented names, dotfiles and numbered files. |
| none, binary, iso | `group_by`, `size_format`, `date_format` | Group headings match sort order; properties agree with list. |
| true | `show_col_type`, `show_col_size`, `show_col_modified`, `show_col_perms` | Responsive hiding must not rewrite explicit visibility choices. |
| true, false, false | `confirm_dnd_action`, `show_folders_panel`, `show_hidden_places` | DnD popup menu (`Shift`/`Ctrl`/`Ctrl+Shift` bypass), `F7` folders tree, hidden places visibility. |
| false | `show_col_ext`, `show_col_owner`, `show_col_group`, `show_col_link_target`, `show_col_created`, `show_col_rating`, `show_col_comment`, `show_col_tags` | Toggle via Details View right-click column header picker or Settings → Views & Sorting. |
| true | `thumbs_enabled`, `thumbs_images`, `thumbs_videos`, `thumbs_audio`, `thumbs_pdfs`, `thumbs_svgs`, `folder_previews` | Check global switch over per-type choices (including embedded audio covers) and cached previews. |
| 25, 64 | `max_thumb_image_mb`, `max_text_preview_kb` | Check just below/at/above limits and truncated multibyte text. |
| auto, empty | `custom_terminal`, `hidden_toolbar_items` | Missing terminal; toolbar recovery and independent reset. |

Serialization uses repeated entries `bookmark`, `session_tab`, `recent` and `hidden_toolbar_item`. Check both the first save and second load. The live state is assembled in `app.rs:869–896`; don't rely only on `FmPrefs::default()`. Also check separate stores for Places, shortcuts, custom actions, tags, smart searches and folder views before treating “reset all” as a literal promise.

## Mouse and drag test map

| Gesture | Current source path | What to check on Wayland |
|---|---|---|
| Mouse back / forward, Ctrl+wheel | `app.rs:3481–3502` | History stays in the intended pane; modal blocks navigation. Zoom changes by a visible step. |
| Single / double / middle click | `app.rs:7272–7290,7798,8118` | Test list, grid and compact with Ctrl/Shift selection and both activation modes. |
| Double-click whitespace | `app.rs:7359–7375` | Parent only if enabled; not when finishing a drag or editing. |
| Folder → PLACES heading | `app.rs::pin_dropped_places` | Pins all valid unique dropped folders in order without moving and reports ignored duplicates/non-folders (`DND-01`, verified headless; verify live Wayland DnD). |
| Place row → place row | `app.rs:5353–5372,6329+` | Reorder, reopen app and verify order. No filesystem move. |
| Files → folder / crumb / place / tree / drive / split / tab | `app.rs::handle_internal_drop` | Internal drop: `Shift` moves, `Ctrl` copies, `Ctrl+Shift` symlinks; no modifier opens Dolphin `Move Here / Copy Here / Link Here / Cancel` popup when `confirm_dnd_action=true`. |
| Details View column header right-click | `app.rs::render_file_list` | Checkbox toggles for all 12 optional columns (`Ext`, `Type`, `Size`, `Modified`, `Created`, `Owner`, `Group`, `Perms`, `Link Target`, `Rating`, `Tags`, `Comment`) + `Reset Column Widths`. |
| Location / breadcrumb bar | `app.rs::render_toolbar`, `fs_ops::list_location_suggestions` | Click any breadcrumb segment to navigate; click empty space or edit icon to pre-select path text; typing surfaces up to 8 (`>= 5`) live directory suggestions with `ArrowUp`/`ArrowDown`+`Enter`, `Tab` completion, click-through guard, and `Escape` revert (verified headless + Xvfb PNG). |
| Hover `+` / `✓` selection badge | `app.rs` Grid / List / Compact | Hover item (`rect_contains_pointer`), click `+` to multi-select without clearing selection or opening; click `✓` to deselect (verified headless + Xvfb PNG across all 3 views). |
| Right-click context menus | `app.rs::render_entry_context_menu`, `render_app_ui`, `render_sidebar` | Compact Material 3 (`246–280px`) rows with 100% crisp vector icons (Entry, Empty-Space, and Sidebar including `Open`, `Create Symlink…`, and Drive `Disk Info…`), aligned submenus, and dynamic shortcuts (verified headless + Xvfb PNG; verify corner placement on Wayland). |
| Sidebar Drive Cards & Disk Info | `app.rs::render_sidebar`, `FloatingKind::DriveProperties` | Click drive to open/mount, click `ℹ` or right-click → `Disk Info…` for full Material 3 storage/inode/device/mount inspector (verified headless + Xvfb PNG). |
| External files → window | `app.rs::handle_os_dropped_files` | Hit-tests hovered split pane, blocks drops in Trash or behind blocking modals; copy unless Shift requests move. Verify live Wayland external drop behavior. |
| Drag over folder | `app.rs::update_spring_loaded_folder` | Works across List, Grid, and Compact with target pane tracking and self-drop guard; hold for 700 ms, leave and cancel on Wayland. |

Keep this inventory synchronized with [the behavior matrix](FEATURE_MATRIX.md). Add a row for every newly discovered input path, especially if it bypasses a shared handler.
