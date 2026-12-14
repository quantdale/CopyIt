# AGENTS.md — CopyIt

This is the single authoritative guide for agents working on **CopyIt** (`quantdale/CopyIt`), a native Windows desktop utility (Rust + `egui`/`eframe` 0.27) for storing scripts and AI prompts as fast, copyable tiles in a single `.exe` with no WebView or runtime dependencies.

## Development Philosophy: Product First, Engineering Second

1. **Vision over prescription** — Understand how effortless, fast, and tactile CopyIt should feel in daily desktop workflows; exercise independent judgment instead of mechanically following checklists.
2. **Creative autonomy** — Think ambitiously about card ergonomics, search/filtering speed, themes, visual clarity, and desktop UX; make bold decisions without waiting for approval on ordinary creative or implementation choices.
3. **Exceptional design** — Reject generic, cramped, cookie-cutter utility UIs. Study great native desktop tools, refine typography, spacing, and visual hierarchy, and craft a distinctive, calm identity.
4. **Experience over metrics** — Judge success by how fast, intuitive, and dependable CopyIt feels in real use—not by commit counts, test counts, or documentation volume.
5. **Radical transformation** — Nothing about the existing UI or internal layout is sacred. Freely rewrite, replace, simplify, or remove inadequate screens or abstractions; preserve user data, security invariants, and valuable outcomes, not legacy code.
6. **Product discovery before engineering hardening** — Build, run (`cargo run`), experience, critique, and refine the actual desktop app rapidly. During isolated creative exploration, avoid exhaustive upfront planning, heavy OpenSpec ceremonies, full simulation campaigns, and excessive documentation. Once a strong product direction is established, harden and qualify it without compromising its identity.
7. **Deep independent thinking** — Be relentlessly self-critical. Challenge your own layout, keyboard flow, and visual decisions; do not settle for technically passing but mediocre results.
8. **Efficient autonomy** — Use available tools, skills, design references, and subagents opportunistically. Parallelize independent work and keep durable context (`CONTEXT.md`) lightweight to prevent context rot.
9. **Quality over quota conservation** — Do not compromise meaningful product quality to conserve available usage.

> **Scope discipline:** Apply ambition where it elevates the product; keep routine bug fixes focused.

## Experimental Exploration vs. Production Hardening

- **Experimental product development (isolated branches/prototypes):** Iterate rapidly with `cargo run` (debug console enabled) and test UX ideas directly in the live window. Defer full simulation campaigns and release packaging until the product direction is proven.
- **Production integration & hardening (merging to `main` / release):** Run `cargo fmt -- --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked --all-targets`, and `cargo test --locked --bin copyit sim_journeys -- --test-threads 1`. Before building `target\release\copyit.exe`, close any running `copyit.exe` (Windows locks the hardlinked release binary) and note workspace rules against silently replacing a user's active desktop shortcut binary.

## Architecture & Commands

- **Modules (`src/`):** `main.rs` (window + `--simulate` entry), `app.rs` (`CopyIt::ui(ctx)` + `Derived`/`FilterCache`), `editor.rs` (pure modal state/transitions), `grid.rs` (virtualized card geometry + `DragMachine`), `model.rs` (`Snippet`, `Protection`), `store.rs` (persistence seam + legacy migration), `sqlite.rs` (canonical shared V1 SQLite schema/queries), `storage.rs` (legacy JSON migration + category helpers + `write_atomic`), `vault.rs` (pure crypto + session lock), `theme.rs` (37 `egui::Visuals` themes), `seed.rs`, `sim/` (in-process headless/headed simulation under `cfg(any(test, feature = "sim"))`).
- **Commands:** `cargo run` (debug), `cargo check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo test --bin copyit sim_journeys -- --test-threads 1`, `cargo build --release` (`opt-level = "z"`, LTO, stripped, `windows_subsystem = "windows"`).

## Essential Safeguards (Always Enforce)

### Canonical Storage & Cross-Repo Compatibility
- **Single source of truth:** Live data lives in `%APPDATA%\CopyIt\copyit.db` (SQLite V1 schema, WAL, foreign keys, 3 s busy timeout), shared byte-for-byte with `quantdale/CopyIt-brwsr-ext/native-host`. Never add live JSON/SQLite dual writes.
- **Legacy migration safety:** `snippets.json` / `config.json` are one-time migration inputs only. Keep `Load::{Loaded, Missing, Corrupt}` distinct (never treat corrupt data as missing or overwrite it) and write files atomically via `write_atomic()`.
- **Test isolation:** Never point tests or simulations at real `%APPDATA%\CopyIt`; always use `test_app()` / `Store::at(<temp_dir>)`.
- **Instance & migration locking:** `CopyIt::new()` acquires the desktop instance lock before initialization; `Store::initialize` acquires `migration.lock` shared with the browser native host.

### Vault, Privacy & Clipboard Security
- **Offline & encrypted at rest:** Zero network access. Protected snippets use Argon2id (m = 19 MiB, t = 2, p = 1) + XChaCha20-Poly1305 AEAD with fresh nonces and canary verification (`MIN_VAULT_PASSWORD_LEN = 8` for new vaults). Derived keys live in memory only and start `Locked` on every launch.
- **No plaintext leakage:** Protected bodies never enter the SQLite plaintext `body` column, `Derived.body_lower`, search index, previews, or simulation snapshots/captures.
- **Protected clipboard clearing:** Protected copies use the window-owned Win32 backend, verify the clipboard sequence under lock, and clear after ~30 s, on lock, and on normal exit.

### Performance & Code Gotchas
- **Cache discipline:** Every `self.snippets` mutation must go through `CopyIt::snippets_changed()` (rebuilds `Derived`, bumps `generation`, saves). Restore `take_filtered()` via `restore_filtered()`.
- **Virtualization & geometry:** Change card dimensions only via `grid.rs` constants; give each row an explicit `ui.push_id(row_start, …)`; `ScrollArea` rects are already in absolute screen coordinates (never double-translate). `DragMachine` tracks snippets by stable `id`, never index.
- **egui / eframe:** Pinned to `egui`/`eframe` 0.27; apply `ctx.set_visuals()` only on startup/theme change; never add an inherent `CopyIt::save` method (shadows `eframe::App::save`).
- **UI polish:** Cut taglines, helper text, and secondary labels—if a screen needs them to make sense, fix the layout. Elevate UX, DX, and AX together without breaking invariants.
