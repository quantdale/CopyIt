## Why

Desktop startup can publish a partial SQLite database and retire legacy sources even if a required write failed. The desktop is also missing the description workflow already supported by the shared schema. The protected-copy UI can report failures or risk erasing newer clipboard content because ownership is not checked under the clipboard lock.

## What Changes

- Publish and verify the SQLite library under the native host's migration lock; leave invalid and unsupported inputs untouched and show explicit recovery instead of defaults.
- Save settings atomically and refuse to recreate a missing canonical database on ordinary edits.
- Add description editing and search, responsive toolbar controls, a no-results reset, and keyboard entry and dismissal for common tasks.
- Fix protected clipboard ownership and vault dialog cancellation. Keep the shared V1 SQL schema and encryption contract.
- Restore headed simulation builds; extend functional tests; remove quadratic drag hit testing.

## Capabilities

### New Capabilities

- `desktop-library`: Safe startup and the desktop add/edit/search/copy flows backed by the shared V1 library.

### Modified Capabilities

None; historical unarchived changes remain unchanged.

## Impact

Desktop Rust, Windows clipboard and UI, shared SQLite interoperability, dependency and CI gates. No separate live data store or browser-extension UI changes.
