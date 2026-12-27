# File operation checks

Test only in a fresh disposable directory and isolated user profile. Names below are relative to that directory. Keep the existing data set for inspection after a failure. These are release criteria, not promises about the current binary.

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

Rename `one` (contents `first`) to `two`. Create a different `one` containing `second` outside Rust-FM. Undo the rename. Expect a conflict, `one=second`, `two=first`, and a retry after resolving the conflict. Mirror this after a successful undo: recreate `two`, then redo. Include dangling links and concurrent changes. Check that tag mappings and history advance only when the intended operation succeeds.

Inline rename checks occupancy (`src/app.rs:1501–1534`), but undo and redo call `fs::rename` directly (`1845–1862`, `1969–1981`). A preflight check alone leaves a race: use a no-replace operation or safe refusal when the destination must be empty.

## SAFE-03 — don't trash somebody else's changes

Copy a file, then edit the copy, replace it at the same path, or add a child to a newly created folder. Undo. Require a warning or refusal before losing access to any later changes. Choosing Cancel must preserve contents, tags and the undo operation. Unmodified copies should still undo normally. Never equate a matching path with identity.

Verified (headless, 27 Dec 2026): `CreatedItemSnapshot` in `src/app.rs` records size, mtime, Unix `dev`/`ino`, and directory child snapshots (up to 512 entries) across copy, duplicate, new folder, new file, and template creation. `Ctrl+Z` verifies each target before trashing and opens `Modal::ConfirmUndoModifiedCopy` (defaulting focus to Cancel) on any mismatch; Cancel restores the undo entry and preserves file contents and tags. Reference baseline: [KDE KIO](https://github.com/KDE/kio/blob/master/src/widgets/fileundomanager.cpp#L551-L563).
