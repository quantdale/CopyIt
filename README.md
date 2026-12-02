# CopyIt

A fast, lightweight Windows desktop app to store your scripts and AI prompts as
copyable tiles. Built in Rust with `egui`/`eframe` — it compiles to a single
native `.exe` with no runtime, no WebView, and no installer.

## Features

- Tile/card grid: **title**, **category badge**, **preview**, and a **Copy button** (top-right of each card).
- One-click copy to the clipboard, with a brief "Copied" confirmation.
- Search titles, descriptions, categories, and unprotected content. Press **Ctrl+F** to focus search.
- Category filter dropdown.
- 37 selectable color themes (Dark, Light, Nord, Dracula, Solarized, Gruvbox, Catppuccin, Tokyo Night, One Dark/Light, Monokai, GitHub, Ayu, Rose Pine, Everforest, Material, Kanagawa, Night Owl, Zenburn, Synthwave '84, Cobalt2, Horizon, and more).
- Add, edit, delete, and drag to reorder snippets. Optional descriptions also appear in the browser extension.
- Password-protected snippets: tick **Protect this snippet** to encrypt the content. The card stays masked even while the vault is unlocked. Unlock to copy or edit the full content.
- Data stored in the canonical SQLite database (`copyit.db`) in the stable per-user folder `%APPDATA%\CopyIt`, shared byte-for-byte with the CopyIt browser native host. Legacy `snippets.json`/`config.json` files are imported once, verified, and preserved as backups; there is no live JSON/SQLite dual-write.

## Build (on Windows)

1. Install [Rust via rustup](https://rustup.rs) and the Visual Studio C++ build tools. `rust-toolchain.toml` pins the Windows build to Rust 1.93.1.
2. In this folder, run:

   ```powershell
   cargo build --release
   ```

3. Your executable is at:

   ```
   target\release\copyit.exe
   ```

   Run that `.exe` from wherever you like. On first launch it creates
   `%APPDATA%\CopyIt\copyit.db`, pre-seeded with a few Git scripts and AI
   prompts. If legacy JSON data exists, it is migrated once and retained as a
   recoverable backup. Edit, add, or delete freely — changes save automatically.

Debug builds show a console; the release runs as a GUI app without a console window.

## Where's my data?

`copyit.db` lives in `%APPDATA%\CopyIt\` — a stable folder tied to your
Windows user account, not to wherever `copyit.exe` happens to be. That means
recompiling, moving the `.exe`, or running a fresh build all see the same
data. Close both desktop CopyIt and the browser popup before copying the data folder for a backup; do not copy a live database and its changing sidecars independently.

On upgrade, the desktop checks the stable folder first, then the folder containing the running `.exe`, for legacy JSON. If a source is unreadable or the database cannot be opened, CopyIt leaves the existing files in place and shows an error instead of using a replacement library. Back up those files before attempting repairs. A successful import attempts to archive the sources as `*.legacy-backup-*`; if archiving fails, the original stays in place. The SQLite database remains the only live store.

Want a card to stay secret? Tick **Protect this snippet** in the Add/Edit dialog. Its body
is stored only as ciphertext (XChaCha20-Poly1305, key derived from your vault password with
Argon2id), and the card shows a short hint plus bullets instead of the text. Copying or
editing a protected card asks for the vault password once per session; the top bar shows
**Vault locked/unlocked** with a **Lock** button to drop the key from memory.

## Notes

- Pinned to `eframe`/`egui` **0.27** for a stable, well-tested API surface.
- Release profile is tuned for a small binary and fast startup
  (`opt-level = "z"`, LTO, stripped).
- **No password recovery.** Forget the vault password and protected bodies are unrecoverable. Title, category, and description are not encrypted. The card can show the first five characters of the body after leading whitespace as a hint. Protecting a previously plaintext snippet does not erase old backups, database history, or clipboard history.
- **Vault passwords must be at least 8 characters.** Shorter passwords are rejected at creation time.
- **Single writer.** A second desktop window cannot open or change the library while the first holds its instance lock.
- **Protected Copy is best-effort (30 s).** The card's Copy button places plaintext on the Windows clipboard. CopyIt attempts to clear its own entry after about 30 seconds, on vault lock, or on normal app exit. It does not clear newer entries and cannot revoke clipboard history or text copied manually from the editor.
- Unprotected snippets remain plaintext in SQLite, so the "don't store credentials" rule applies to *unprotected* cards. An older JSON-only version cannot read the new database; do not downgrade after migrating or protecting data without a verified backup.

## For contributors

The UI is exercised by an in-process simulation suite that drives the real CopyIt UI
headlessly — the same code a user runs, pumped frame by frame with synthesized input. Run
the journeys headlessly (this is what CI does):

```powershell
cargo test --bin copyit sim_journeys -- --test-threads 1
```

To watch one journey in the real window (local only — requires the `sim` cargo feature):

```powershell
cargo run --features sim -- --simulate first-run-explorer --seed 42 --capture-only
```

Omit `--capture-only` to keep the window open, or add `--min-window` to capture at the 560×400 minimum. Journey input is simulated in-process; the screenshot is rendered by the real Windows window. Journeys use temporary fixture stores and never use the real `%APPDATA%\CopyIt` library. Reports are written under `sim-report/` in the working directory.
