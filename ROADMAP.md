# Rust-FM: what to do next

**27 Dec 2026 · P0 safety & P1 everyday controls verified (headless), pending live Wayland sign-off.** [Behavior matrix](docs/FEATURE_MATRIX.md) · [Controls inventory](docs/CONTROLS.md) · [Safety & verification log](docs/SAFETY.md)

**Verification status (27 Dec 2026):** Isolated headless test suite (`184 passed, 0 failed`), `cargo clippy --offline --locked --all-targets -- -D warnings` (`0 warnings`), strict unused check (`RUSTFLAGS="-D dead_code -D unused_imports -D unused_variables" cargo check --offline --locked --all-targets`, `0 warnings`), and `cargo build --offline --locked --release` all pass. Live Wayland desktop integration checks remain open before public release.

## Work in order

1. **Protect existing data — DONE (headless) · SAFE-01..10.** Staged atomic file exchange with fd pre-verification (`SAFE-01`), no-replace rename history (`SAFE-02`), snapshot-verified copy/duplicate/create undo with Cancel-default confirmation (`SAFE-03`), refused non-empty folder replacement (`SAFE-04`), distinct overwrite/creation undo & redo reporting (`SAFE-05`, `OPS-01`), exact FreeDesktop `TrashEntryId` capture/restore with ambiguous-restore refusal (`SAFE-06`), mid-folder cancellation reporting (`SAFE-07`), cross-device unremoved-source preservation (`SAFE-08`), pre-conflict self/descendant symlink-alias checks (`SAFE-09`), and two-phase no-replace bulk-rename rollback (`SAFE-10`).
2. **Everyday controls & persistence — DONE (headless).** Retired obsolete `Show Bookmarks` switch (`UI-06`), verified all 8 Settings tabs clickable at small viewport & 1.25× font scale (`UI-01`), dynamic `CycleTheme` shortcut labels (`KEY-03`), shortcut conflict detection / Swap / single-action Reset without `Ctrl+Shift+H` shadowing (`KEY-01`, `KEY-04`), multi-folder drop pinning onto `PLACES` (`DND-01`), atomic persistence writes with non-dismissive `Not saved` banner & Retry (`SYS-07`), bounded binary-safe Diff modal (`TOOL-01`), and hot-path rendering/thumbnail LRU optimizations.
3. **Live Wayland & desktop-integration gate (NEXT ACTION).** Exercise live Wayland input, multi-app clipboard (`OPS-05`), display scaling, external drag-and-drop (`DND-03`, `DND-04`), menu corner placement (`UI-02`), keyboard dialog/screen-reader focus (`UI-04`), missing external helpers, and large-directory navigation (`SYS-05`) on modest hardware.
4. **Remaining P1 probes & packaging review.** Complete remaining `Probe` / `Partial` rows in [the behavior matrix](docs/FEATURE_MATRIX.md) (removable-volume Trash `OPS-04`, recursive search scope `FIND-01`, local-only thumbnail policy `VIEW-02`, archive helper coverage `ARC-01`, session recovery `SYS-06`). Review [PACKAGING.md](PACKAGING.md) before any AUR/GitHub publication.

## Scope and decisions

The audit compares real workflows rather than counting menus. Reference behavior is evidence, not a mandate. Keep the user's keyboard-first confirmation preference visible and configurable. Never turn a failed Trash request into permanent deletion. Treat optional features as proposals until their benefit justifies cost. Do not add a background indexer, permanent telemetry or always-on scans as a shortcut to parity.

- **Non-empty folder replacement policy (approved):** Destructive folder replacement stays **refused** (Skip or Auto-Rename only; never erase an existing folder on Overwrite or file-level “Apply to all”).
- **Sidebar Bookmarks toggle (`UI-06`, approved):** The obsolete `Show Bookmarks` toggle is **retired** from Settings → Sidebar; legacy `show_bookmarks_sidebar` keys are tolerated/ignored on load while migrated custom pins remain intact under unified `PLACES`.
