## Decisions

- Keep the V1 schema unchanged. Stage the first database in a same-directory rollback-journal file and verify readback before non-clobbering installation. Cooperate with the native host's `migration.lock` (`fs2`). Archive only the actual inputs after successful installation. A malformed database or legacy input is a blocking state, not an empty or seeded library.
- Persist settings as one transaction. Normal writes open an existing verified-version database without CREATE. Reconciliation remains snapshot-based because the desktop owns library edits; it binds no variable-length SQL and does not rewrite unchanged rows.
- Keep the desktop tile identity and existing themes. Borrow 1Password's grouping of creation and search and Memotron's distinct filtered-empty state, not their window layouts. Use concise controls, inline metadata editing, more useful previews, and a width-aware toolbar.
- Use the app window as Win32 clipboard owner. Capture generation before releasing the clipboard lock, and re-check inside the lock before expiry. Do not change the vault encryption format. Clipboard history and previously unprotected database pages/backups are not retroactively revocable.
- Keep headless journey assertions distinct from headed visual evidence. The headed CLI runs the automated steps in-process, then captures the actual Windows viewport at its final state.
