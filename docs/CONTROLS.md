# Controls audit · 27 Dec 2026

This is a source inventory, not a claim that all bindings work. `src/shortcuts.rs:39–69,208–239` defines 29 configurable actions. Also inspect `src/app.rs::handle_shortcuts` before adding a chord: several common commands are handled separately. The two lists are not interchangeable.

| Area | Defaults in the configurable registry |
|---|---|
| Windows and tabs | Ctrl+T new tab · Ctrl+W close · Ctrl+Shift+T reopen · Ctrl+Alt+P pin · Ctrl+Shift+W new window |
| Create and change | Ctrl+N new folder · Ctrl+Alt+N new file · Ctrl+Shift+D duplicate · F2 rename · Delete Trash · Shift+Delete permanent delete |
| Inspect | Alt+Enter properties · Space Quick Look · Ctrl+P preview · Ctrl+U disk usage |
| Navigation | F3 split · Ctrl+H hidden · Ctrl+B sidebar · F5 refresh · Ctrl+J connect |
| Find | Ctrl+F filter · Ctrl+Shift+F search · Ctrl+Shift+U duplicate finder |
| Tools | Ctrl+Shift+P palette · Ctrl+backtick command drawer · F4 terminal |
| Configuration | Ctrl+, settings · F1 shortcut help · Ctrl+Shift+L theme |

**Keyboard test recipe:** Verify every action from a file pane, then with rename, search, a modal and the shortcut recorder focused. Capture a non-default chord, cancel with Escape, assign, restart, try old and new chords, reset just that action, then reset all. Compare the effective label in menus, tooltips and help with the shortcut that actually fires. Check collisions with both rebinding targets and fixed commands (copy, cut, paste, undo, redo, select all). A single input should never perform two unrelated actions.

**Status update (27 Dec 2026):** `KEY-01`, `KEY-03`, and `KEY-04` are verified in headless tests (`184 passed, 0 failed`): toolbar tooltip, F1 help, and Command Palette read configured chords dynamically (default `Ctrl+Shift+L`, no hardcoded `Ctrl+Shift+M`); `Ctrl+Shift+H` is reserved for Properties + Checksums in `FIXED_APP_CHORDS` and no longer collides with plain `Shift+H` type-ahead; Settings → Shortcuts detects conflicts, offers Swap Bindings / Cancel, and supports single-action Reset. The registry still sits alongside fixed handlers in `app.rs::handle_shortcuts` (`Ctrl+Shift+N` new folder, `Ctrl+S` pattern selection, `Ctrl+I` invert, `Ctrl+G` compare, `F9` sidebar, `F11` preview, `Ctrl+Y`/`Ctrl+Shift+Z` redo); test aliases separately on live Wayland.

## Settings checklist

`src/fs_ops.rs:1170–1334` defines 75 preference fields, including session state, not 75 user-facing switches. Read/write paths start at `1345` and `1560`. `src/app.rs:10629–10636` lists eight tabs. In a temporary profile, test each tab by pointer and keyboard; change a value, inspect its live effect, restart, then restore defaults and compare with the original profile. Track persisted state outside `FmPrefs` separately.

| Tab | First round-trip to check |
|---|---|
| Appearance | Increase font scale; all controls must remain reachable, including Reset, at 1280×720. |
| Behavior | Toggle single-click and confirm focus. Check selection modifiers, Enter and Escape independently, with disposable files. |
| Views & Sorting | Change grouping, hidden columns and sort, switch folders with folder memory on and off. |
| Thumbnails & Preview | Disable videos, leave images enabled. Check cached and fresh files, limits and preview behavior separately. |
| Sidebar | Obsolete `Show Bookmarks` toggle retired (`UI-06`; migrated pins stay under unified `PLACES`). Resize, shrink window, expand again and restart. The narrow layout must not destroy the chosen width. |
| Toolbar | Hide Terminal, restart, restore it without relying on the hidden button. |
| Shortcuts | Rebind Toggle Hidden, reload and reset via the UI. Check the separate shortcuts store. |
| Advanced | Choose a nonexistent terminal in a throwaway profile. Expect an actionable error and a path back to Auto. |

**Coverage update (27 Dec 2026):** `settings_dialog_all_six_tabs_live_behavior_and_full_prefs_roundtrip` now clicks all eight tabs (including `Toolbar` and `Shortcuts`) at both `1200×780` (`1.0×` font) and `800×520` (`1.25×` font) and asserts `Show Bookmarks` is absent (`UI-01`, `UI-06`). Live Wayland pointer/keyboard checks remain open.

### Preference inventory

Every field in `FmPrefs`, grouped by source default. These are not necessarily the values on a particular machine. The right-hand column is **what to test next**, not a pass result.

| Defaults | Field names | Check |
|---|---|---|
| obsidian, 1.0, auto, auto | `theme`, `font_scale`, `ui_font`, `mono_font` | Unavailable font after restart; check fallback and legibility. |
| false, true, true | `show_hidden`, `show_preview`, `show_sidebar` | Compare toggling by menu and shortcut before and after restart. |
| list, false, 100, 112 | `view_mode`, `grid_mode`, `zoom_percent`, `thumb_size` | Old grid flag and thumbnail size migrate; new keys take precedence. |
| empty, empty, 0 | `bookmarks`, `session_tabs`, `session_active_tab` | Migrate pins only when appropriate; active tab within restored list. |
| false, none, empty | `split_view`, `split_dir`, `recent_folders` | Missing right-hand directory on restart, recent duplicate handling. |
| name, asc | `sort_col`, `sort_order` | Natural numeric names across tabs and folder overrides. |
| 82, 126, 86 | `size_col_w`, `mod_col_w`, `perms_col_w` | Narrow and wide resize; settings stay in sensible bounds. |
| 210, 300, false | `sidebar_width`, `preview_width`, `disk_usage_mode` | Hide, resize, relaunch; verify background scans stop when disabled. |
| true | `show_places_sidebar`, `show_bookmarks_sidebar`, `show_tags_sidebar`, `show_smart_searches_sidebar` | Distinguish collapsed from hidden; empty sections and custom pins. |
| true | `show_recent_sidebar`, `show_drives_sidebar`, `show_network_sidebar`, `show_trash_sidebar` | Toggle with and without data; check independent results. |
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
| true | `thumbs_enabled`, `thumbs_images`, `thumbs_videos`, `thumbs_pdfs`, `thumbs_svgs`, `folder_previews` | Check global switch over per-type choices and cached previews. |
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
| Files → place row / pane header / folder row | `app.rs:5373–5383,6430–6434,7030–7036` | Internal drop: Ctrl copies, otherwise moves. Verify exact destination and feedback before release. |
| External files → window | `app.rs:3097–3113` | Active directory receives copy unless Shift requests move. Check inactive pane, hovered folder and Places; don't assume internal hit testing applies. |
| Drag over folder | `app.rs:1351,10811` | With spring loading on, hold for 700 ms, leave and cancel. Repeat disabled. No accidental transfer. |

Keep this inventory synchronized with [the behavior matrix](FEATURE_MATRIX.md). Add a row for every newly discovered input path, especially if it bypasses a shared handler.
