## ADDED Requirements

### Requirement: Publish a verified canonical library

The desktop SHALL coordinate first-time initialization with the native host and SHALL publish only a verified database. It SHALL leave unreadable legacy input untouched, not create defaults in its place, and not write to databases with unsupported schema versions.

#### Scenario: Corrupt settings accompany valid snippets

- **WHEN** the canonical database is absent and the legacy configuration cannot be read
- **THEN** startup shows a recovery error, leaves both legacy files untouched, and does not create the canonical database

#### Scenario: Legacy data imports

- **WHEN** valid legacy data is imported
- **THEN** the installed database preserves snippet IDs, order, description, protection, vault metadata, and theme, and records the input hashes before attempting to archive the originals

### Requirement: Find and edit snippet metadata

The editor SHALL allow optional descriptions. Search SHALL match descriptions case-insensitively and SHALL not match decrypted protected bodies. When the search and filter return no matches, the user SHALL be able to clear both.

#### Scenario: Edit and search after restart

- **WHEN** a user saves a description, reopens the library, and searches for it
- **THEN** the snippet is found without revealing its protected body

### Requirement: Protect clipboard ownership and pending actions

The desktop SHALL check protected-copy ownership while holding the clipboard open before clearing and SHALL discard the result of cancelled vault requests.

#### Scenario: A later copy supersedes the protected copy

- **WHEN** another clipboard entry replaces CopyIt's protected copy before expiry
- **THEN** CopyIt does not clear the later entry

#### Scenario: Unlock is cancelled while deriving the key

- **WHEN** the user dismisses a busy unlock dialog and opens another dialog before the first worker finishes
- **THEN** the stale completion neither unlocks the vault nor runs the cancelled action
