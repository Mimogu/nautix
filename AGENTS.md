# Rust-FM development

Read [the roadmap](ROADMAP.md) and the relevant rows of [the behavior audit](docs/FEATURE_MATRIX.md) before changing the app. Check `git status --short` first: the working tree may include work not in HEAD, including whole modules. Preserve it. Do not install a binary, publish or commit without authorization.

The goal is a lightweight, predictable Linux desktop file manager. Don't wait for the user to discover common behaviors. For the workflow being changed:

1. Check Dolphin and Thunar first, then a specialist reference when useful. Record a source URL and what it actually shows. Separate house decisions from reference behavior. Don't import their defaults blindly.
2. Trace each entry point (keyboard, mouse, menus, drag, second pane) through the actual handler to the filesystem or persisted result. Check focus, cancellation, errors, collisions, narrow layouts and restart. Turn newly discovered gaps into stable IDs in the audit, not just chat suggestions.
3. Reproduce defects in disposable fixtures before fixing. Isolate home, settings, clipboard, Trash and desktop services. Never exercise deletion, mount changes, association changes or remote operations on the user's real data. Compare file contents, not just success messages.
4. Keep changes scoped to the approved batch. Add a regression test per defect; run relevant checks and record command, date, environment, results and remaining live checks. UI rendering alone does not verify click, keyboard or persistence behavior.
5. Update the audit and the next action in the roadmap. Report new risks, not just passing test counts. Keep excluded features with reasons. Ask before changing destructive defaults or introducing new dependencies.

For distribution and platform notes see [PACKAGING.md](PACKAGING.md). Linux behavior is the primary target; a Windows comparison is not a commitment to port.
