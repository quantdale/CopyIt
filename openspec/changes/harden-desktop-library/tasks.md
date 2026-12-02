## 1. Safety and persistence

- [x] Verify baseline and reconcile the desktop branch with the native-host contract.
- [x] Make first-time initialization and settings writes failure-safe; cover corrupt, unsupported, partial, and contended stores.
- [x] Fix Windows clipboard ownership and vault cancellation; cover clipboard overwrite and contention in tests.
- [x] Update the desktop lockfile for the actionable SQLite and URL advisories.

## 2. Desktop workflows

- [x] Restore description editing and filtering; make no-results recovery actionable.
- [x] Improve toolbar, keyboard interaction, and card preview density without redesigning the product.
- [x] Restore headed simulations, isolate reports per run, and redact protected-editor and clipboard payloads from those reports.
- [x] Complete Windows validation, visual QA, and cross-repository interoperability smoke tests.

Windows checks covered the default and minimum window in light and dark states, keyboard focus and dismissal, and desktop-to-native-host database access with a synthetic fixture. The smoke test exercised native messaging directly, not Chrome or Edge. OS clipboard and Windows Narrator were not driven end-to-end.
