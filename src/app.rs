use crate::clipboard::{self, ClipboardBackend};
#[cfg(test)]
use crate::clipboard::{SimClipboard, SimHandle};
use crate::editor::{self, Editor, EditorResult};
use crate::grid;
use crate::model::Snippet;
use crate::storage::{self, Config};
use crate::store::Store;
use crate::theme::Theme;
use crate::vault::{self, VaultMeta, VaultState};
use eframe::egui;
#[cfg(test)]
use std::collections::HashSet;
use std::sync::mpsc;
use zeroize::Zeroize;

/// Prefix of the banner message for a failed SQLite snippet write. Shared so a later
/// successful snippet save can retire exactly its own error and nothing else.
const SNIPPETS_SAVE_ERROR: &str = "Couldn't save snippets";
/// Prefix of the banner message for a failed SQLite settings write.
const CONFIG_SAVE_ERROR: &str = "Couldn't save settings";
/// Red used for the warning banner and the delete-confirmation button.
const WARNING_COLOR: egui::Color32 = egui::Color32::from_rgb(0xef, 0x44, 0x44);
/// Characters of a snippet body shown in a card's preview line.
const PREVIEW_CHARS: usize = 220;
/// Window (seconds) after which a still-current protected clipboard copy is cleared.
const CLIPBOARD_SECURITY_WINDOW_SECS: f64 = clipboard::SECURITY_WINDOW_SECS;

/// Per-snippet data derived from the snippet's own text: the lowercase forms the
/// search filter matches against, and the collapsed one-line card preview.
///
/// These used to be recomputed inside the render loop, which meant lowercasing
/// every snippet body and re-collapsing every visible preview on *every* frame —
/// egui repaints on each mouse move, so a large library re-walked all of its text
/// dozens of times a second. They only change when a snippet changes, so they are
/// cached here and rebuilt by [`CopyIt::rebuild_derived`].
struct Derived {
    title_lower: String,
    category_lower: String,
    description_lower: String,
    body_lower: String,
    preview: String,
}

impl Derived {
    fn new(s: &Snippet) -> Self {
        // A protected snippet's plaintext never touches these caches: its body is
        // empty on disk/in memory, and even if a stray value leaked in here the
        // derived text would be what search matches — so force it empty. The
        // preview is always the masked hint, regardless of unlock state.
        let protected = s.protection.is_some();
        let body_lower = if protected {
            String::new()
        } else {
            s.body.to_lowercase()
        };
        let preview = if protected {
            vault::masked_preview(s.protection.as_ref().map(|p| p.hint.as_str()).unwrap_or(""))
        } else {
            preview_text(&s.body, PREVIEW_CHARS)
        };
        Derived {
            title_lower: s.title.to_lowercase(),
            category_lower: s.category.to_lowercase(),
            description_lower: s.description.to_lowercase(),
            body_lower,
            preview,
        }
    }

    /// True when the snippet matches an already-lowercased, already-trimmed query.
    fn matches(&self, query_lower: &str) -> bool {
        self.title_lower.contains(query_lower)
            || self.description_lower.contains(query_lower)
            || self.body_lower.contains(query_lower)
            || self.category_lower.contains(query_lower)
    }
}

/// Memoized result of the search/category filter: the indices into `snippets` of
/// the cards that are currently visible, plus the inputs they were computed from.
///
/// The filter only has to run when the query, the category selection, or the
/// library itself changes. Without this the grid rebuilt the whole index list —
/// scanning every snippet's title, body and category — on every repaint.
#[derive(Default)]
struct FilterCache {
    indices: Vec<usize>,
    search: String,
    category: String,
    generation: u64,
    valid: bool,
}

impl FilterCache {
    /// True when the cached indices still describe the given inputs.
    fn is_current(&self, search: &str, category: &str, generation: u64) -> bool {
        self.valid
            && self.generation == generation
            && self.search == search
            && self.category == category
    }
}

/// Main application state and UI coordinator.
/// Maintains the full snippet library, handles search/filter/category logic,
/// manages the editor modal, drag-and-drop reordering, clipboard operations,
/// and persists all changes to disk automatically after mutations.
pub struct CopyIt {
    snippets: Vec<Snippet>, // Full snippet library; order is preserved and user-draggable
    derived: Vec<Derived>, // Cached lowercase text + card preview, one entry per snippet (same order)
    generation: u64, // Bumped whenever `snippets`/`derived` change; invalidates the filter cache
    filter: FilterCache, // Memoized indices of the snippets visible under the current search/category
    next_id: u64,        // Next ID to assign to a new snippet; incremented on creation
    store: Store,        // Persistence seam: where data lives and how it's loaded/saved
    categories: Vec<String>, // Sorted, deduplicated list of all known categories
    search: String,      // Active search query; filters snippets by title/body/category
    category_filter: String, // "All" or a specific category; filters visible snippets
    theme: Theme,        // Currently selected theme; visuals are applied at startup and on change
    editor: Option<Editor>, // Modal editor state; None when no editor is open
    copied: Option<(u64, f64)>, // (id, time) for the transient "Copied" feedback (1.2s visibility)
    drag: Option<DragState>, // In-progress drag operation; None when idle
    adding_header_category: bool, // True when the user is typing a new category in the top bar
    new_header_category: String, // Input buffer for the new category name in the top bar
    category_error: Option<String>, // Validation error for the new category (e.g., "All" is reserved)
    save_error: Vec<String>,        // File I/O error messages to display at the top
    vault: VaultState,              // Session lock state; starts locked on every launch
    vault_meta: Option<VaultMeta>, // KDF salt + canary loaded from config.json; None until first protect
    vault_prompt: Option<VaultPrompt>, // Unlock / create-vault modal; None when closed
    any_protected: bool,           // Cached from rebuild_derived; used in UI vault indicator
    vault_work: Option<VaultWork>,
    vault_work_gen: u64,
    theme_raw: Option<String>, // Preserves original theme string when parse fails
    startup_error: Option<String>,
    /// Clipboard backend (Sim in tests; Windows backend in production). The only
    /// retained state for a protected copy is its scheduled clear deadline + the
    /// clipboard sequence token captured at copy time (never the plaintext).
    pub(crate) clipboard: Box<dyn ClipboardBackend>,
    /// When Some, a protected copy is awaiting its security-window clear.
    protected_copy: Option<ProtectedCopyGuard>,
    _instance_lock: Option<std::fs::File>, // Holds the file lock handle for single-instance
}

/// Remembers a pending clear of a protected clipboard copy: when it expires we
/// clear ONLY if the clipboard still holds CopyIt's own copy (sequence unchanged).
#[derive(Clone, Copy)]
struct ProtectedCopyGuard {
    expires_at: f64,
    sequence: u64,
}

/// Vault KDF work running off the UI thread. One job at a time; stale results are discarded.
enum VaultWorkKind {
    Unlock,
    Create,
}

enum VaultWorkOutput {
    Unlocked(zeroize::Zeroizing<[u8; 32]>),
    Created(VaultMeta, zeroize::Zeroizing<[u8; 32]>),
}

struct VaultWork {
    gen: u64,
    kind: VaultWorkKind,
    pending: Option<PendingVaultAction>,
    rx: mpsc::Receiver<Result<VaultWorkOutput, vault::VaultError>>,
}

fn spawn_vault_unlock(
    password: String,
    meta: VaultMeta,
) -> mpsc::Receiver<Result<VaultWorkOutput, vault::VaultError>> {
    let (tx, rx) = mpsc::channel();
    let work = move || {
        let mut pw = password;
        let res = vault::verify_password(&pw, &meta)
            .map(|key| VaultWorkOutput::Unlocked(zeroize::Zeroizing::new(key)));
        pw.zeroize();
        let _ = tx.send(res);
    };
    // Deterministic immediate execution for tests/sim; thread for production.
    if cfg!(any(test, feature = "sim")) {
        work();
    } else {
        std::thread::spawn(work);
    }
    rx
}

fn spawn_vault_create(
    password: String,
) -> mpsc::Receiver<Result<VaultWorkOutput, vault::VaultError>> {
    let (tx, rx) = mpsc::channel();
    let work = move || {
        let mut pw = password;
        let res = vault::create_vault(&pw)
            .map(|(meta, key)| VaultWorkOutput::Created(meta, zeroize::Zeroizing::new(key)));
        pw.zeroize();
        let _ = tx.send(res);
    };
    if cfg!(any(test, feature = "sim")) {
        work();
    } else {
        std::thread::spawn(work);
    }
    rx
}

/// Tracks an in-progress drag operation. Initialized when the user clicks and holds on a card,
/// but remains in a "pre-drag" state until the pointer moves >4px (to avoid accidental
/// drags from single clicks). Once `dragging` becomes true, visual feedback (insertion
/// line, ghost box) appears to guide the user to a drop location. The threshold prevents
/// accidental reordering when the user simply clicks a card to interact with its buttons.
///
/// Only the stable `snippet_id` is retained — never the index the card had at drag
/// start. An index captured then and used at drop time would be stale if the library
/// changed in between (a delete would move the wrong card, or panic on a
/// now-out-of-bounds `Vec::remove`).
///
/// The threshold, drop hit-testing, and gap math all live in `grid.rs`; this app-level
/// wrapper keeps the id and pointer position and defers geometry to the grid module.
type DragState = grid::DragMachine;

/// User action triggered from card interaction (Copy or Edit button click).
/// Used to defer action handling until after UI rendering to avoid borrowing conflicts.
enum Action {
    Copy(u64), // User clicked Copy button on a snippet; copy its body to clipboard
    Edit(u64), // User clicked Edit button on a snippet; open editor modal
}

/// What the vault prompt was opened for: does the vault exist to unlock, or must
/// the user create it first (first-ever protect)?
#[derive(Clone, Copy, PartialEq)]
enum VaultPromptMode {
    /// Verify an existing vault's password to proceed.
    Unlock,
    /// No vault exists yet; collect a password + confirmation and create one.
    Create,
}

/// The action suspended behind the vault prompt. Copy/Edit carry the card id; the
/// editor is folded in for the first-ever-protect flow so the save can run once
/// the vault exists (and is restored on cancel so nothing is lost).
enum PendingVaultAction {
    Copy(u64),
    Edit(u64),
    ProtectSave(Editor),
}

/// State of the unlock / create-vault modal: password fields, an inline error,
/// and the action to run once the vault is available.
struct VaultPrompt {
    mode: VaultPromptMode,
    password: String,
    /// Password confirmation; only used in `Create` mode.
    confirm: String,
    /// Inline error (wrong password, mismatched confirmation, ...).
    error: Option<String>,
    pending: Option<PendingVaultAction>,
}

impl Drop for VaultPrompt {
    fn drop(&mut self) {
        self.password.zeroize();
        self.confirm.zeroize();
    }
}

impl VaultPrompt {
    fn unlock_for(pending: PendingVaultAction) -> Self {
        VaultPrompt {
            mode: VaultPromptMode::Unlock,
            password: String::new(),
            confirm: String::new(),
            error: None,
            pending: Some(pending),
        }
    }

    fn create_for(pending: PendingVaultAction) -> Self {
        VaultPrompt {
            mode: VaultPromptMode::Create,
            password: String::new(),
            confirm: String::new(),
            error: None,
            pending: Some(pending),
        }
    }

    fn unlock_with_no_pending() -> Self {
        VaultPrompt {
            mode: VaultPromptMode::Unlock,
            password: String::new(),
            confirm: String::new(),
            error: None,
            pending: None,
        }
    }
}

/// Layout and response data returned from rendering a single snippet card.
/// Separates the card frame's bounding rect from the button responses, used for
/// drag-and-drop interaction detection and click handling.
struct CardWidgets {
    frame_rect: egui::Rect, // Bounding rectangle of the entire card frame (includes padding)
    copy: egui::Response,   // Response from the Copy button; checked for clicks
    edit: egui::Response,   // Response from the Edit button; checked for clicks
}

impl CopyIt {
    /// Creates a new CopyIt instance on app launch: opens the real store, runs
    /// the one-time legacy migration, then constructs the app via
    /// [`Self::from_store`].
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (dir, init_error) = storage::ensure_data_dir();
        let store = Store::at(dir.clone());
        let exe = std::env::current_exe().ok();
        let fallback = exe
            .as_deref()
            .and_then(std::path::Path::parent)
            .filter(|p| *p != dir);
        let mut instance_lock = None;
        let snapshot = (|| -> std::io::Result<_> {
            if let Some(e) = init_error {
                return Err(e);
            }
            let file = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(".copyit.lock"))?;
            file.try_lock().map_err(|e| match e {
                std::fs::TryLockError::WouldBlock => {
                    std::io::Error::other("CopyIt is already open. Close the other window first.")
                }
                std::fs::TryLockError::Error(e) => e,
            })?;
            instance_lock = Some(file);
            store.initialize(fallback)
        })();
        let mut app = Self::from_snapshot(store, &cc.egui_ctx, snapshot);
        app._instance_lock = instance_lock;
        app.clipboard = clipboard::for_window(cc);
        app
    }

    /// Tests and simulations use only explicit fixture directories.
    #[cfg(any(test, feature = "sim"))]
    pub fn from_store(store: Store, ctx: &egui::Context) -> Self {
        let snapshot = store.initialize(None);
        Self::from_snapshot(store, ctx, snapshot)
    }

    fn from_snapshot(
        store: Store,
        ctx: &egui::Context,
        snapshot: std::io::Result<crate::store::Snapshot>,
    ) -> Self {
        let (mut snippets, mut config, save_error, startup_error) = match snapshot {
            Ok(snapshot) => (snapshot.snippets, snapshot.config, snapshot.notices, None),
            Err(e) => (
                Vec::new(),
                Config::default(),
                Vec::new(),
                Some(format!("{}: {e}", store.db_path().display())),
            ),
        };
        for s in &mut snippets {
            s.category = storage::canonical_category(&s.category);
        }
        config.categories = storage::sanitize_categories(&config.categories);
        config.add_categories(snippets.iter().map(|s| s.category.as_str()));
        for s in &mut snippets {
            if let Some(category) = config
                .categories
                .iter()
                .find(|c| storage::same_category(c, &s.category))
            {
                s.category.clone_from(category);
            }
        }

        let theme_raw = if config.theme.is_empty() {
            None
        } else {
            Some(config.theme.clone())
        };
        let theme = config.theme.parse::<Theme>().unwrap_or(Theme::Dark);
        ctx.set_visuals(theme.visuals());

        // The vault metadata travels with the config; the session starts locked
        // every launch (the key is memory-only and never persisted).
        let vault_meta = config.vault.clone();

        // The next id is derived from the (deduplicated) library with a check for a
        // saturated id space, so a hand-edited `id == u64::MAX` can't wrap the
        // new-snippet counter to 0 and collide with an existing id.
        let next_id = next_snippet_id(&snippets);
        let derived = snippets.iter().map(Derived::new).collect();
        let any_protected = snippets.iter().any(|s| s.protection.is_some());

        Self {
            snippets,
            derived,
            generation: 0,
            filter: FilterCache::default(),
            next_id,
            store,
            categories: config.categories,
            search: String::new(),
            category_filter: "All".to_string(),
            theme,
            editor: None,
            copied: None,
            drag: None,
            adding_header_category: false,
            new_header_category: String::new(),
            category_error: None,
            save_error,
            vault: VaultState::new(),
            vault_meta,
            vault_prompt: None,
            any_protected,
            vault_work: None,
            vault_work_gen: 0,
            theme_raw,
            clipboard: clipboard::platform_default(),
            protected_copy: None,
            startup_error,
            _instance_lock: None,
        }
    }

    /// Recomputes the per-snippet derived text caches and invalidates the filter cache.
    /// Called from [`Self::snippets_changed`] after every mutation of `snippets`, which is
    /// what keeps `derived` index-aligned with `snippets`.
    fn rebuild_derived(&mut self) {
        self.derived.clear();
        self.derived.reserve(self.snippets.len());
        self.derived.extend(self.snippets.iter().map(Derived::new));
        self.any_protected = self.snippets.iter().any(|s| s.protection.is_some());
        self.generation = self.generation.wrapping_add(1);
        self.filter.valid = false;
    }

    /// The single entry point for "the library changed": refreshes the derived caches
    /// and persists the new library. Every add/edit/delete/reorder goes through here, so
    /// `derived` can never drift out of sync with `snippets`.
    fn snippets_changed(&mut self) {
        self.rebuild_derived();
        self.save_snippets();
    }

    /// Returns the indices of the snippets visible under the current search and
    /// category filter, recomputing them only when one of the inputs (or the library)
    /// has changed. Ownership of the buffer is handed to the caller for the rest of the
    /// frame so the render loop can borrow `self` mutably; [`Self::restore_filtered`]
    /// puts it back, keeping its allocation for the next frame.
    fn take_filtered(&mut self) -> Vec<usize> {
        if !self
            .filter
            .is_current(&self.search, &self.category_filter, self.generation)
        {
            // Trim so a query of only spaces behaves like an empty one.
            let query = self.search.trim().to_lowercase();
            let all_categories = self.category_filter == "All";
            let category = self.category_filter.as_str();
            let snippets = &self.snippets;

            let mut indices = std::mem::take(&mut self.filter.indices);
            indices.clear();
            indices.extend(
                self.derived
                    .iter()
                    .enumerate()
                    .filter(|(i, d)| {
                        (all_categories || snippets[*i].category == category)
                            && (query.is_empty() || d.matches(&query))
                    })
                    .map(|(i, _)| i),
            );

            self.filter.indices = indices;
            self.filter.search.clear();
            self.filter.search.push_str(&self.search);
            self.filter.category.clear();
            self.filter.category.push_str(&self.category_filter);
            self.filter.generation = self.generation;
        }
        // The cache is only trusted while it actually holds the buffer: marking it
        // invalid on the way out means a second `take_filtered` before the matching
        // restore recomputes, instead of handing back an empty (i.e. "no cards") list.
        self.filter.valid = false;
        std::mem::take(&mut self.filter.indices)
    }

    /// Returns the buffer handed out by [`Self::take_filtered`] so its allocation is
    /// reused next frame. A mutation later in the same frame bumps `generation`, which
    /// makes the restored indices stale-checked (not trusted) on the following frame.
    fn restore_filtered(&mut self, filtered: Vec<usize>) {
        self.filter.indices = filtered;
        // Trustworthy again — `is_current` still re-checks the query, the category and
        // the generation, so a mutation made later in this frame invalidates it anyway.
        self.filter.valid = true;
    }

    /// Persists the full snippet library to the canonical SQLite database in the stable data directory.
    /// Updates save_error if an I/O error occurs; the error is shown in the top bar.
    /// If a corrupt legacy snippets.json could not be backed up, never writes over the
    /// only remaining original: refuse and surface the recovery error instead.
    fn save_snippets(&mut self) {
        if self.startup_error.is_some() {
            return;
        }
        match self.store.save_snippets(&self.snippets) {
            Ok(()) => self.clear_save_error(SNIPPETS_SAVE_ERROR),
            Err(e) => self.push_save_error_once(format!("{SNIPPETS_SAVE_ERROR}: {e}")),
        }
    }

    /// Persists the config (categories, theme selection, and vault metadata) to
    /// the canonical SQLite database.
    /// Returns an error if the write fails; the caller decides how to surface it.
    /// If a corrupt legacy config.json could not be backed up, never writes over
    /// the only remaining original: refuse and surface the recovery error instead.
    fn save_config(&mut self) -> std::io::Result<()> {
        if self.startup_error.is_some() {
            return Err(std::io::Error::other("library is unavailable"));
        }
        let theme_str = if let Some(ref raw) = self.theme_raw {
            if raw.parse::<Theme>().is_err() {
                raw.clone()
            } else {
                self.theme.to_string()
            }
        } else {
            self.theme.to_string()
        };
        let config = Config {
            categories: self.categories.clone(),
            theme: theme_str,
            vault: self.vault_meta.clone(),
        };
        let result = self.store.save_config(&config);
        match &result {
            Ok(()) => self.clear_save_error(CONFIG_SAVE_ERROR),
            Err(e) => self.push_save_error_once(format!("{CONFIG_SAVE_ERROR}: {e}")),
        }
        result
    }

    /// Retires the warning banner only when it is reporting a failure of the kind that
    /// just succeeded. Clearing it unconditionally let an incidental config write (say,
    /// switching themes) hide the fact that the snippet library still isn't on disk.
    fn clear_save_error(&mut self, prefix: &str) {
        self.save_error.retain(|e| !e.starts_with(prefix));
    }

    /// Appends `message` to the warning banner unless an identical entry is already
    /// shown. Repeated failures (every refused save re-raises its error) must not grow
    /// duplicate copies of the same message across frames or actions.
    fn push_save_error_once(&mut self, message: String) {
        if !self.save_error.contains(&message) {
            self.save_error.push(message);
        }
    }

    /// Clears the inline category warning as soon as the user starts editing
    /// the category input, so the error doesn't linger while they correct it.
    fn clear_category_error_on_input_change(&mut self, previous: &str) {
        if self.new_header_category != previous {
            self.category_error = None;
        }
    }

    /// Normalizes `raw`, adds it to the canonical list if it isn't already
    /// present (case-insensitive), persists the config, and returns the
    /// canonical form (or an existing match if one collides).
    fn add_category(&mut self, raw: &str) -> String {
        let cat = storage::normalize_category(raw);
        if storage::is_reserved_category(&cat) {
            return String::new();
        }
        if let Some(existing) = self
            .categories
            .iter()
            .find(|c| storage::same_category(c, &cat))
        {
            return existing.clone();
        }
        self.categories.push(cat.clone());
        self.categories.sort();
        let _ = self.save_config();
        cat
    }

    /// Applies the `EditorOutcome::Save` outcome: normalizes the category (falling back
    /// to "Uncategorized" if blank), updates or inserts the snippet (encrypting the body
    /// when "Protect this snippet" is checked), and persists the library. Factored out
    /// of `update()` so tests can drive it without a UI context.
    ///
    /// Encryption requires an unlocked vault with persisted metadata; the UI guarantees
    /// that (checkbox disabled while locked, create-vault prompt before the first-ever
    /// protect), so reaching this with protect on and no key is a bug — refuse the save
    /// rather than silently writing plaintext that was supposed to be protected.
    fn apply_save(&mut self, mut ed: Editor) {
        let category = {
            let canonical = self.add_category(&ed.category);
            if canonical.is_empty() {
                self.add_category("Uncategorized")
            } else {
                canonical
            }
        };
        let title = ed.title.trim().to_string();

        // Encrypt the body up front (fresh nonce, hint fixed now). On failure the
        // whole save is refused: partial writes would leave the card protected with
        // ciphertext under a key/no vault state that can never decrypt it.
        let protection = if ed.protect {
            match self.vault.key() {
                Some(key) => match vault::encrypt_body(key, &ed.body) {
                    Ok(p) => Some(p),
                    Err(e) => {
                        self.save_error.push(format!(
                            "Couldn't protect a snippet: the vault failed ({e})"
                        ));
                        self.editor = Some(ed);
                        return;
                    }
                },
                None => {
                    self.save_error
                        .push("Couldn't protect a snippet: the vault isn't unlocked".to_string());
                    self.editor = Some(ed);
                    return;
                }
            }
        } else {
            None
        };
        let will_protect = protection.is_some();
        let description = std::mem::take(&mut ed.description);

        if let Some(id) = ed.id {
            if let Some(s) = self.snippets.iter_mut().find(|s| s.id == id) {
                s.title = title;
                s.description = description;
                s.category = category;
                s.protection = protection;
                if will_protect {
                    // The secret lives only in the ciphertext; the plaintext body
                    // is empty on disk.
                    s.body.clear();
                } else {
                    // The editor is closing, so its buffer can be moved instead of
                    // copied — snippet bodies can be large.
                    s.body = std::mem::take(&mut ed.body);
                }
            } else {
                self.save_error.push(format!(
                    "Snippet with id {id} not found; it may have been deleted"
                ));
            }
        } else {
            // The cursor is always a free id (it mirrors the library's max, or a scanned
            // free id). Use it, then advance it to the next free id from the updated
            // library — recomputing avoids `cursor + 1` landing on an existing id when
            // the id space is non-contiguous (e.g. a hand-edited `id == u64::MAX`), and
            // can never wrap to 0 and collide.
            let id = self.next_id;
            let body = if will_protect {
                String::new()
            } else {
                std::mem::take(&mut ed.body)
            };
            self.snippets.push(Snippet {
                id,
                title,
                description,
                category,
                body,
                protection,
            });
            self.next_id = next_snippet_id(&self.snippets);
        }
        self.snippets_changed();
    }

    /// Entrance for an editor Save. A save with protection on must first make sure
    /// the vault exists and is unlocked: no vault yet → route through the
    /// create-vault prompt (which precedes the save); vault locked → route through
    /// the unlock prompt. Plaintext saves never touch the vault.
    fn handle_editor_save(&mut self, ed: Editor) {
        if !ed.protect {
            self.apply_save(ed);
            return;
        }
        if self.vault_meta.is_none() {
            // First-ever protect: create the vault (password + confirmation) before
            // anything is written. The editor rides along in the pending action.
            self.vault_prompt = Some(VaultPrompt::create_for(PendingVaultAction::ProtectSave(ed)));
        } else if self.vault.is_locked() {
            self.vault_prompt = Some(VaultPrompt::unlock_for(PendingVaultAction::ProtectSave(ed)));
        } else {
            self.apply_save(ed);
        }
    }

    /// Copies a snippet's body to the clipboard. Protected snippets are decrypted on
    /// demand; an AEAD failure refuses the copy, names the card in the warning banner,
    /// and leaves the file untouched.
    ///
    /// A protected copy is placed via the clipboard backend and, because its plaintext
    /// would otherwise live on the clipboard forever, a best-effort clear is scheduled
    /// after a fixed security window — but only if the clipboard still holds CopyIt's own
    /// copy (proved by an unchanged sequence token). A plaintext copy uses the normal
    /// persistent clipboard path and is never auto-cleared.
    #[allow(clippy::needless_return)] // the `return` in the Err arm is required to skip the non-backend path
    fn copy_snippet(&mut self, id: u64, ctx: &egui::Context, now: f64) {
        let Some(s) = self.snippets.iter().find(|s| s.id == id) else {
            return;
        };
        let is_protected = s.protection.is_some();
        let mut text = match &s.protection {
            None => s.body.clone(),
            Some(p) => {
                let Some(key) = self.vault.key() else {
                    self.save_error
                        .push("Couldn't copy: the vault is locked, unlock it first".to_string());
                    return;
                };
                match vault::decrypt_body(key, p) {
                    Ok(plaintext) => plaintext,
                    Err(e) => {
                        self.save_error.push(format!(
                            "Couldn't copy \"{}\": the protected snippet can't be decrypted ({e})",
                            s.title
                        ));
                        return;
                    }
                }
            }
        };
        // In tests/sim, route every copy through the deterministic backend so the harness
        // can observe clipboard content without touching the real system clipboard. In the
        // shipped product, only protected copies use the backend (so they can be auto-cleared);
        // unprotected copies keep egui's normal persistent clipboard behavior.
        let use_backend = is_protected || cfg!(test) || cfg!(feature = "sim");
        if use_backend {
            let result = self.clipboard.set_text(&text);
            if is_protected {
                text.zeroize();
            }
            match result {
                Ok(sequence) => {
                    self.clear_save_error("Couldn't place");
                    self.copied = Some((id, now));
                    ctx.request_repaint();
                    self.protected_copy =
                        sequence
                            .filter(|_| is_protected)
                            .map(|sequence| ProtectedCopyGuard {
                                expires_at: now + CLIPBOARD_SECURITY_WINDOW_SECS,
                                sequence,
                            });
                    if is_protected && sequence.is_none() {
                        self.push_save_error_once("Copied, but automatic clipboard clearing is unavailable. Replace the clipboard content when finished.".into());
                    }
                }
                Err(e) => self.push_save_error_once(format!(
                    "Couldn't place the {}copy on the clipboard ({e}). Try again.",
                    if is_protected { "protected " } else { "" }
                )),
            }
        } else {
            ctx.output_mut(|o| o.copied_text = text);
            self.copied = Some((id, now));
            ctx.request_repaint();
        }
    }

    /// Each frame: if a scheduled protected-copy clear is due, clear the clipboard only
    /// when it still holds CopyIt's own copy (sequence unchanged). If the user or another
    /// app changed the clipboard in the meantime, do nothing — never clobber newer content.
    fn tick_clipboard(&mut self, now: f64) {
        let Some(guard) = self.protected_copy else {
            return;
        };
        if now >= guard.expires_at && self.clipboard.clear_if_current(guard.sequence).is_ok() {
            self.protected_copy = None;
        }
    }

    /// Locks the vault and (best-effort) clears a still-current protected clipboard copy
    /// immediately, so a locked vault never leaves secrets on the clipboard.
    fn lock_vault(&mut self) {
        self.vault.lock();
        if let Some(guard) = self.protected_copy.as_mut() {
            guard.expires_at = 0.0;
        }
        self.tick_clipboard(0.0);
    }

    /// Opens the editor on a snippet. Protected snippets are decrypted first so the
    /// editor shows the plaintext body (the protection is kept on the editor's
    /// checkbox). An AEAD failure refuses the edit with a warning banner.
    fn edit_snippet(&mut self, id: u64) {
        if self.editor.is_some() {
            return;
        }
        let Some(s) = self.snippets.iter().find(|s| s.id == id) else {
            return;
        };
        let editor = match &s.protection {
            None => Editor::from_snippet(s, &self.categories),
            Some(p) => {
                let Some(key) = self.vault.key() else {
                    self.save_error
                        .push("Couldn't edit: the vault is locked, unlock it first".to_string());
                    return;
                };
                match vault::decrypt_body(key, p) {
                    Ok(plaintext) => {
                        let mut ed = Editor::from_snippet(s, &self.categories);
                        ed.body = plaintext;
                        ed
                    }
                    Err(e) => {
                        self.save_error.push(format!(
                            "Couldn't edit \"{}\": the protected snippet can't be decrypted ({e})",
                            s.title
                        ));
                        return;
                    }
                }
            }
        };
        self.editor = Some(editor);
    }

    /// Routes a single card action: protected + locked → open the unlock prompt with
    /// the action pending; everything else acts immediately. The gating predicate is
    /// `editor::card_action_requires_vault` (pure, unit-tested).
    fn dispatch_action(&mut self, action: Action, ctx: &egui::Context, now: f64) {
        if self.editor.is_some() || self.vault_prompt.is_some() {
            return;
        }
        match action {
            Action::Copy(id) => {
                let protected = self
                    .snippets
                    .iter()
                    .any(|s| s.id == id && s.protection.is_some());
                if editor::card_action_requires_vault(protected, self.vault.is_unlocked()) {
                    self.vault_prompt = Some(VaultPrompt::unlock_for(PendingVaultAction::Copy(id)));
                } else {
                    self.copy_snippet(id, ctx, now);
                }
            }
            Action::Edit(id) => {
                let protected = self
                    .snippets
                    .iter()
                    .any(|s| s.id == id && s.protection.is_some());
                if editor::card_action_requires_vault(protected, self.vault.is_unlocked()) {
                    self.vault_prompt = Some(VaultPrompt::unlock_for(PendingVaultAction::Edit(id)));
                } else {
                    self.edit_snippet(id);
                }
            }
        }
    }

    /// Runs the action suspended behind a vault prompt once the vault is available.
    fn run_pending_vault_action(
        &mut self,
        pending: PendingVaultAction,
        ctx: &egui::Context,
        now: f64,
    ) {
        match pending {
            PendingVaultAction::Copy(id) => self.copy_snippet(id, ctx, now),
            PendingVaultAction::Edit(id) => self.edit_snippet(id),
            PendingVaultAction::ProtectSave(ed) => self.apply_save(ed),
        }
    }

    /// Creates the vault from a validated password: derives the key, keeps the
    /// metadata in memory, and persists the SQLite config transactionally. Returns an error
    /// (and rolls the in-memory state back) if the config write fails — protecting a
    /// card under a vault that would vanish on relaunch would destroy the secret.
    #[allow(dead_code)]
    fn create_vault_and_unlock(&mut self, password: &str) -> Result<(), String> {
        let (meta, key) = vault::create_vault(password).map_err(|e| e.to_string())?;
        self.vault_meta = Some(meta);
        self.vault.unlock_with_key(key);
        if let Err(e) = self.save_config() {
            self.vault_meta = None;
            self.vault.lock();
            return Err(format!("{CONFIG_SAVE_ERROR}: {e}"));
        }
        Ok(())
    }

    /// Handles the outcome of the unlock / create-vault modal after the user clicked
    /// its submit button. The KDF is now off the UI thread: validated submissions
    /// spawn a bounded worker (one at a time) and keep the modal open in a busy
    /// state; the result is polled in `poll_vault_work`. Stale/canceled results are
    /// discarded without running pending actions. Returns `Some(prompt)` while the
    /// modal should stay open (busy or inline error), `None` when it succeeded and
    /// closed (pending action already run). `prompt` is owned so the caller can put
    /// it back or drop it.
    fn handle_vault_prompt(
        &mut self,
        mut prompt: VaultPrompt,
        ctx: &egui::Context,
        _now: f64,
    ) -> Option<VaultPrompt> {
        // One job at a time: duplicate submits while busy are ignored.
        if self.vault_work.is_some() {
            return Some(prompt);
        }
        match prompt.mode {
            VaultPromptMode::Create => {
                if prompt.password.is_empty() {
                    prompt.error = Some("Password can't be empty".to_string());
                    return Some(prompt);
                }
                if prompt.password.chars().count() < vault::MIN_VAULT_PASSWORD_LEN {
                    prompt.error = Some(format!(
                        "Password must be at least {} characters",
                        vault::MIN_VAULT_PASSWORD_LEN
                    ));
                    return Some(prompt);
                }
                if prompt.password != prompt.confirm {
                    prompt.error = Some("Passwords don't match".to_string());
                    return Some(prompt);
                }
                let pending = prompt.pending.take();
                let pw = std::mem::take(&mut prompt.password);
                prompt.confirm.zeroize();
                let gen = self.vault_work_gen.wrapping_add(1);
                self.vault_work_gen = gen;
                let rx = spawn_vault_create(pw);
                self.vault_work = Some(VaultWork {
                    gen,
                    kind: VaultWorkKind::Create,
                    pending,
                    rx,
                });
                prompt.error = None;
                ctx.request_repaint();
                Some(prompt)
            }
            VaultPromptMode::Unlock => {
                let Some(meta) = self.vault_meta.clone() else {
                    prompt.error = Some(
                        "No vault exists yet — check \"Protect this snippet\" to create one"
                            .to_string(),
                    );
                    return Some(prompt);
                };
                let pending = prompt.pending.take();
                let pw = std::mem::take(&mut prompt.password);
                let gen = self.vault_work_gen.wrapping_add(1);
                self.vault_work_gen = gen;
                let rx = spawn_vault_unlock(pw, meta);
                self.vault_work = Some(VaultWork {
                    gen,
                    kind: VaultWorkKind::Unlock,
                    pending,
                    rx,
                });
                prompt.error = None;
                ctx.request_repaint();
                Some(prompt)
            }
        }
    }

    /// Polls the off-thread vault KDF work, handling completion without a busy loop.
    /// Called once per frame from `ui`. A canceled/stale result never executes a
    /// pending action or leaves the vault unlocked; persistence failures on create
    /// roll back in-memory key/meta. Requests a repaint while work is outstanding.
    fn poll_vault_work(&mut self, ctx: &egui::Context, now: f64) {
        if self.vault_work.is_none() {
            return;
        }
        let gen = self.vault_work_gen;
        // Stale/canceled: the prompt was closed (user hit Cancel/close). Discard
        // the pending action but still need to wait for the worker to finish so we
        // don't leak a thread; we keep polling until the channel delivers, then
        // drop the result without unlocking.
        let prompt_exists = self.vault_prompt.is_some();
        let ready = {
            let w = self.vault_work.as_ref().unwrap();
            w.rx.try_recv()
        };
        match ready {
            Ok(Ok(output)) => {
                let work = self.vault_work.take().unwrap();
                // Stale generation or canceled prompt: discard without side effects.
                if work.gen != gen || !prompt_exists {
                    // If it was a successful create, its key was already produced but
                    // we must not install it; just drop. The worker's password was
                    // zeroized at send time.
                    ctx.request_repaint();
                    return;
                }
                match (work.kind, output) {
                    (VaultWorkKind::Create, VaultWorkOutput::Created(meta, key)) => {
                        self.vault_meta = Some(meta);
                        self.vault.unlock_with_key(*key);
                        if let Err(e) = self.save_config() {
                            self.vault_meta = None;
                            self.vault.lock();
                            if let Some(p) = self.vault_prompt.as_mut() {
                                p.error = Some(format!("{CONFIG_SAVE_ERROR}: {e}"));
                                // Keep pending for retry.
                                if work.pending.is_some() {
                                    p.pending = work.pending;
                                }
                            }
                            ctx.request_repaint();
                            return;
                        }
                        let pending = work.pending;
                        self.vault_prompt = None;
                        if let Some(p) = pending {
                            self.run_pending_vault_action(p, ctx, now);
                        }
                    }
                    (VaultWorkKind::Unlock, VaultWorkOutput::Unlocked(key)) => {
                        self.vault.unlock_with_key(*key);
                        let pending = work.pending;
                        self.vault_prompt = None;
                        if let Some(p) = pending {
                            self.run_pending_vault_action(p, ctx, now);
                        }
                    }
                    _ => {
                        // Mismatched kind/output: keep prompt open with error.
                        if let Some(p) = self.vault_prompt.as_mut() {
                            p.error = Some("Internal vault error".to_string());
                        }
                    }
                }
                ctx.request_repaint();
            }
            Ok(Err(e)) => {
                let mut work = self.vault_work.take().unwrap();
                if work.gen != gen || !prompt_exists {
                    ctx.request_repaint();
                    return;
                }
                if let Some(p) = self.vault_prompt.as_mut() {
                    let msg = match &e {
                        vault::VaultError::Encoding(_) => {
                            "Vault data is corrupt — cannot unlock".to_string()
                        }
                        _ if matches!(work.kind, VaultWorkKind::Create) => e.to_string(),
                        _ => "Wrong password. Try again.".to_string(),
                    };
                    p.error = Some(msg);
                    // Keep pending for retry.
                    if work.pending.is_some() {
                        p.pending = work.pending.take();
                    }
                }
                ctx.request_repaint();
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(33));
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                let work = self.vault_work.take().unwrap();
                if work.gen == gen {
                    if let Some(p) = self.vault_prompt.as_mut() {
                        p.error = Some("Vault operation was interrupted. Try again.".into());
                        p.pending = work.pending;
                    }
                }
                ctx.request_repaint();
            }
        }
    }

    /// Applies the `EditorOutcome::AddCategory` outcome: registers the new category and,
    /// if its name is unusable (blank or the reserved "All"), keeps the inline form open
    /// with an explanatory error instead of silently discarding the input. Returns the
    /// editor state to store back. Factored out of `update()` so tests can drive it
    /// without a UI context.
    fn apply_add_category(&mut self, name: String, mut ed: Editor) -> Editor {
        let canonical = self.add_category(&name);
        if !canonical.is_empty() {
            ed.category = canonical;
            ed.new_category.clear();
            ed.adding_category = false;
            ed.category_error = None;
        } else {
            ed.adding_category = true;
            ed.category_error = Some(if name.trim().is_empty() {
                "Category can't be blank".to_string()
            } else {
                "\"All\" is reserved and can't be used as a category".to_string()
            });
        }
        ed
    }

    /// Moves the snippet identified by `snippet_id` to a new position in the full list, respecting
    /// the drag-and-drop user's intended placement within the *filtered* (visible) subset.
    /// The `target_filtered_gap` is a gap index into the *filtered* (visible after search/category filter)
    /// subset, but self.snippets is the *full* unfiltered list. This function converts the filtered
    /// gap to an absolute index in self.snippets, accounting for the fact that removing the origin
    /// shifts indices of everything after it. Edge cases: if `target_filtered_gap == filtered.len()`,
    /// the card is dropped after the last visible card. The adjustment (`t > origin_index ? t - 1 : t`)
    /// handles the index shift caused by removal. Automatically persists the reordered list to disk.
    ///
    /// The origin is looked up by id at drop time rather than trusting an index captured at
    /// drag start, so a library that changed mid-drag reorders the right card or nothing at all.
    fn reorder(&mut self, snippet_id: u64, target_filtered_gap: usize, filtered: &[usize]) {
        if filtered.is_empty() {
            return;
        }
        let Some(origin_index) = self.snippets.iter().position(|s| s.id == snippet_id) else {
            return; // The dragged snippet is gone (e.g. deleted mid-drag); nothing to move.
        };
        let snippet = self.snippets.remove(origin_index);
        let target_abs = if target_filtered_gap == 0 {
            let mut t = filtered[0];
            if t > origin_index {
                t -= 1; // Adjust for removal of origin_index
            }
            t
        } else if target_filtered_gap < filtered.len() {
            let mut t = filtered[target_filtered_gap];
            if t > origin_index {
                t -= 1; // Adjust for removal of origin_index
            }
            t
        } else {
            // Dropped after the last filtered card: insert after it
            let mut t = filtered[filtered.len() - 1];
            if t > origin_index {
                t -= 1; // Adjust for removal of origin_index
            }
            t + 1
        };
        let target_abs = target_abs.min(self.snippets.len());
        self.snippets.insert(target_abs, snippet);
        if target_abs == origin_index {
            return;
        }
        if origin_index < self.derived.len() {
            let d = self.derived.remove(origin_index);
            let insert_at = target_abs.min(self.derived.len());
            self.derived.insert(insert_at, d);
        }
        self.generation = self.generation.wrapping_add(1);
        self.filter.valid = false;
        self.save_snippets();
    }

    /// Renders a single snippet card with all visual elements: title (strong, truncated), category badge
    /// (color-coded), preview text (collapsed to single line), and action buttons (Copy, Edit).
    /// The Copy button shows a "Copied" confirmation checkmark for 1.2 seconds after the user clicks it.
    /// If is_dragged is true, the card is faded out (40% opacity) to provide clear visual feedback that
    /// it is being dragged. Dimensions are shared with the grid's hit-testing.
    /// Returns the frame rect and button responses for subsequent drag/click detection and action dispatch.
    /// Actions are added to the actions vector (deferred processing) rather than handled immediately.
    fn card(
        &self,
        ui: &mut egui::Ui,
        idx: usize,
        width: f32,
        now: f64,
        actions: &mut Vec<Action>,
        is_dragged: bool,
    ) -> CardWidgets {
        let s = &self.snippets[idx];
        let card_h = grid::CARD_INNER_H;

        // The preview is cached per snippet; fall back to computing it only if the
        // caches somehow got out of step, so a stale index can never panic or blank
        // a card in a release build.
        debug_assert_eq!(self.derived.len(), self.snippets.len());
        let fallback_preview;
        let preview: &str = match self.derived.get(idx) {
            Some(d) => &d.preview,
            None => {
                // A protected snippet never renders its body even in this fallback.
                fallback_preview = match &s.protection {
                    Some(p) => vault::masked_preview(&p.hint),
                    None => preview_text(&s.body, PREVIEW_CHARS),
                };
                &fallback_preview
            }
        };

        if is_dragged {
            ui.set_opacity(0.4);
        }

        let frame = egui::Frame::group(ui.style())
            .rounding(egui::Rounding::same(8.0))
            .inner_margin(egui::Margin::same(10.0))
            .fill(ui.visuals().extreme_bg_color)
            .show(ui, |ui| {
                ui.set_width(width);
                ui.set_height(card_h);

                ui.vertical(|ui| {
                    // Header: title (left) + copy button (top-right)
                    let copy_resp = ui
                        .horizontal(|ui| {
                            let recently = self
                                .copied
                                .is_some_and(|(cid, t)| cid == s.id && now - t < 1.2);
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let resp = ui.add(
                                    egui::Button::new(if recently {
                                        "\u{2714} Copied"
                                    } else {
                                        "Copy"
                                    })
                                    .min_size(egui::vec2(70.0, 22.0)),
                                );
                                resp.widget_info(|| {
                                    egui::WidgetInfo::labeled(
                                        egui::WidgetType::Button,
                                        format!(
                                            "{} {}",
                                            if recently { "Copied" } else { "Copy" },
                                            s.title
                                        ),
                                    )
                                });
                                if resp.clicked() {
                                    actions.push(Action::Copy(s.id));
                                }
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&s.title).strong().size(15.0),
                                            )
                                            .truncate(true),
                                        )
                                        .on_hover_text(&s.title);
                                    },
                                );
                                resp
                            })
                            .inner
                        })
                        .inner;

                    ui.horizontal(|ui| {
                        if s.protection.is_some() {
                            badge(ui, "PROTECTED", egui::Color32::from_rgb(0xa9, 0x7b, 0x00));
                            ui.add_space(6.0);
                        }
                        badge(ui, &s.category, category_color(&s.category));
                    });

                    ui.add_space(6.0);

                    // Preview + Edit pinned to the bottom
                    let edit_resp = ui
                        .with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                            let resp =
                                ui.add(egui::Button::new("Edit").min_size(egui::vec2(45.0, 22.0)));
                            resp.widget_info(|| {
                                egui::WidgetInfo::labeled(
                                    egui::WidgetType::Button,
                                    format!("Edit {}", s.title),
                                )
                            });
                            if resp.clicked() {
                                actions.push(Action::Edit(s.id));
                            }
                            ui.add_space(4.0);
                            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                let mut preview = egui::text::LayoutJob::simple(
                                    preview.to_owned(),
                                    egui::TextStyle::Body.resolve(ui.style()),
                                    ui.visuals().text_color(),
                                    ui.available_width(),
                                );
                                preview.wrap.max_rows = 3;
                                ui.add(egui::Label::new(preview).wrap(true));
                            });
                            resp
                        })
                        .inner;

                    (copy_resp, edit_resp)
                })
                .inner
            });

        if is_dragged {
            ui.set_opacity(1.0);
        }

        let frame_rect = frame.response.rect;
        let (copy, edit) = frame.inner;
        CardWidgets {
            frame_rect,
            copy,
            edit,
        }
    }

    /// Lays out the responsive card grid inside the scroll area and returns the column
    /// count together with the screen-space rect of *every* filtered card.
    ///
    /// Only the rows that intersect the viewport (plus one row of overscan) are actually
    /// built; the rest are replaced by blank space of exactly the same height. A library
    /// of hundreds of snippets used to construct every card — text layout, galleys,
    /// interaction ids — on every repaint, including the ones scrolled far out of sight.
    ///
    /// The returned rects cover the skipped cards too: the grid is uniform, so their
    /// geometry is computed from the grid origin rather than harvested from the layout.
    /// Drag-and-drop therefore still sees the whole grid and can drop onto an off-screen
    /// gap exactly as before. Card rects are already in absolute screen space (see the
    /// note in `update`), so they need no further translation.
    ///
    /// Collected interactions are appended to `actions` / `drag_start` / `hover_cursor`
    /// instead of being applied here, so the caller can act on them once the grid's
    /// borrow of `self` has ended.
    fn card_grid(
        &self,
        ui: &mut egui::Ui,
        filtered: &[usize],
        now: f64,
        actions: &mut Vec<Action>,
        drag_start: &mut Option<(u64, egui::Pos2)>,
        hover_cursor: &mut Option<egui::CursorIcon>,
    ) -> (usize, Vec<egui::Rect>) {
        egui::Frame::none()
            .inner_margin(egui::Margin::symmetric(grid::GRID_MARGIN_X, 0.0))
            .show(ui, |ui| {
                let avail = ui.available_width();
                let cols = grid::cols_for(avail);

                let origin = ui.cursor().min;
                let rows = filtered.len().div_ceil(cols);
                let card_rects: Vec<egui::Rect> = (0..filtered.len())
                    .map(|i| {
                        grid::grid_card_rect(
                            i,
                            cols,
                            origin,
                            grid::CARD_W,
                            grid::CARD_H,
                            grid::CARD_SPACING,
                        )
                    })
                    .collect();

                let (first_row, last_row) =
                    grid::visible_rows(ui.clip_rect(), origin.y, grid::ROW_PITCH, rows);
                // Reserve the height of the rows above the viewport.
                if first_row > 0 {
                    ui.add_space(first_row as f32 * grid::ROW_PITCH);
                }

                for row_start in (first_row..=last_row).map(|r| r * cols) {
                    let row_end = (row_start + cols).min(filtered.len());
                    let row = &filtered[row_start..row_end];
                    // Key each row's widget ids on the row itself. egui otherwise derives
                    // them from a per-parent counter, which would make every id inside the
                    // grid depend on how many rows above the viewport were skipped — so a
                    // card's buttons would change identity as the user scrolled.
                    ui.push_id(row_start, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                            for (row_offset, &idx) in row.iter().enumerate() {
                                let is_dragged = self.drag.as_ref().is_some_and(|d| {
                                    d.is_dragging() && d.snippet_id() == self.snippets[idx].id
                                });

                                let drag_id = ui.id().with("card_drag").with(idx);
                                let expected_rect = egui::Rect::from_min_size(
                                    ui.cursor().min,
                                    egui::vec2(grid::CARD_W, grid::CARD_H),
                                );
                                let drag_resp =
                                    ui.interact(expected_rect, drag_id, egui::Sense::drag());

                                let widgets = self.card(
                                    ui,
                                    idx,
                                    grid::CARD_INNER_W,
                                    now,
                                    actions,
                                    is_dragged,
                                );

                                debug_assert!(
                                    card_rects
                                        .get(row_start + row_offset)
                                        .is_some_and(
                                            |r| r.min.distance(widgets.frame_rect.min) < 0.5
                                        ),
                                    "computed card rect must match the rendered one"
                                );

                                let pointer_over_buttons =
                                    widgets.copy.hovered() || widgets.edit.hovered();

                                // Initiate drag only if: pointer is not over buttons, no active drag, and drag sensor triggered
                                if drag_resp.drag_started()
                                    && !pointer_over_buttons
                                    && self.drag.is_none()
                                {
                                    if let Some(pos) = drag_resp.interact_pointer_pos() {
                                        *drag_start = Some((self.snippets[idx].id, pos));
                                    }
                                }

                                if drag_resp.hovered()
                                    && self.drag.is_none()
                                    && !pointer_over_buttons
                                {
                                    *hover_cursor = Some(egui::CursorIcon::Grab);
                                }

                                if row_offset + 1 < row.len() {
                                    ui.add_space(grid::CARD_SPACING);
                                }
                            }
                        });
                    });
                    ui.add_space(grid::CARD_SPACING);
                }

                // Reserve the height of the rows below the viewport, so the scrollbar
                // still spans the whole library.
                if last_row + 1 < rows {
                    ui.add_space((rows - 1 - last_row) as f32 * grid::ROW_PITCH);
                }

                (cols, card_rects)
            })
            .inner
    }
}

impl eframe::App for CopyIt {
    /// Main UI render loop called once per frame by eframe. Delegates to
    /// [`Self::ui`], so the harness and the real window run the identical code.
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.lock_vault();
    }
}

impl CopyIt {
    #[cfg(any(test, feature = "sim"))]
    pub(crate) fn lock_clipboard_for_sim(&mut self) {
        self.lock_vault();
    }

    #[cfg(any(test, feature = "sim"))]
    pub(crate) fn sim_contains_open_secret(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|ed| ed.protect || ed.was_protected)
    }

    /// Renders the entire UI once per frame against a bare `egui::Context`:
    ///   the top bar (search, category filter, theme selector, new button),
    ///   the responsive grid of snippet cards, and the editor modal if open.
    /// Handles all user input: search/filter/category management, copy/edit/delete
    /// actions, drag-and-drop reordering with visual insertion lines, and theme
    /// switching. eframe's `update` delegates here, and the simulation harness
    /// drives this same function headlessly through `egui::Context::run`.
    pub fn ui(&mut self, ctx: &egui::Context) {
        if let Some(error) = &self.startup_error {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("Couldn't open the library");
                ui.label(error);
                ui.label("No changes can be saved. Back up your data before attempting a repair, then reopen CopyIt.");
            });
            return;
        }
        let now = ctx.input(|i| i.time);
        if let Some((_, copied_at)) = self.copied {
            if now - copied_at >= 1.2 {
                self.copied = None;
            } else {
                ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                    1.2 - (now - copied_at),
                ));
            }
        }
        // Best-effort clear of a protected clipboard copy whose security window elapsed;
        // only clears what CopyIt itself still owns (sequence check inside).
        self.tick_clipboard(now);
        if let Some(guard) = self.protected_copy {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                (guard.expires_at - now).max(0.25),
            ));
        }
        // Apply completion after handling dialog input, so Cancel wins on this frame.
        let poll_vault = self.vault_work.is_some();
        let previous_theme = self.theme;
        let dialog_open = self.editor.is_some() || self.vault_prompt.is_some();
        let focus_search = !dialog_open
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
        let escape_dialog = dialog_open
            && !ctx.memory(|m| m.any_popup_open())
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        // The visuals are *not* rebuilt here every frame: `Theme::visuals()` constructs a
        // whole `egui::Visuals` (and `set_visuals` clones the context style) for a value
        // that only changes when the user picks a different theme. `CopyIt::new` applies
        // the loaded theme once, and the theme selector below re-applies it on change.

        self.toolbar(ctx, previous_theme, dialog_open, focus_search);
        self.library_grid(ctx, now, dialog_open);
        self.editor_window(ctx, escape_dialog);
        self.vault_window(ctx, now, escape_dialog);
        if poll_vault {
            self.poll_vault_work(ctx, now);
        }
    }

    fn toolbar(
        &mut self,
        ctx: &egui::Context,
        previous_theme: Theme,
        dialog_open: bool,
        focus_search: bool,
    ) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.set_enabled(!dialog_open);
            ui.horizontal_wrapped(|ui| {
                ui.heading("CopyIt");
                if ui.button("+ New").clicked() && self.editor.is_none() {
                    let mut editor = Editor::blank(&self.categories);
                    if self.category_filter != "All" {
                        editor.category.clone_from(&self.category_filter);
                    }
                    self.editor = Some(editor);
                }
                let search_width = if ui.available_width() > 780.0 {
                    260.0
                } else {
                    184.0
                };
                let search_box = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.search)
                            .id(egui::Id::new("library-search"))
                            .hint_text("Search title, text, category\u{2026}")
                            .desired_width(search_width),
                    )
                    .on_hover_text("Search snippets (Ctrl+F)");
                if focus_search {
                    search_box.request_focus();
                }
                if !self.search.is_empty() && ui.button("Clear").clicked() {
                    self.search.clear();
                    search_box.request_focus();
                }

                // Category filter (and inline category creation).
                let mut filter_selected = self.category_filter.clone();
                let mut start_adding_category = false;
                egui::ComboBox::from_id_source("cat_filter")
                    .selected_text(truncate_chars(&self.category_filter, 22))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut filter_selected, "All".to_string(), "All");
                        for c in &self.categories {
                            ui.selectable_value(&mut filter_selected, c.clone(), c);
                        }
                        ui.separator();
                        if ui.button("+ Add new category").clicked() {
                            ui.close_menu();
                            start_adding_category = true;
                        }
                    });
                if start_adding_category {
                    self.adding_header_category = true;
                    self.new_header_category.clear();
                    self.category_error = None;
                } else if filter_selected != self.category_filter {
                    self.category_filter = filter_selected;
                    self.adding_header_category = false;
                    self.new_header_category.clear();
                    self.category_error = None;
                }
                egui::ComboBox::from_id_source("theme_select")
                    .selected_text(self.theme.name())
                    .show_ui(ui, |ui| {
                        for t in Theme::all() {
                            ui.selectable_value(&mut self.theme, *t, t.name());
                        }
                    });
                if self.theme != previous_theme {
                    self.theme_raw = None;
                    ctx.set_visuals(self.theme.visuals());
                    ctx.request_repaint();
                    let _ = self.save_config();
                }
                if self.vault_meta.is_some() || self.any_protected {
                    if self.vault.is_locked() {
                        if ui
                            .button("Vault locked")
                            .on_hover_text("Unlock the vault")
                            .clicked()
                        {
                            self.vault_prompt = Some(VaultPrompt::unlock_with_no_pending());
                        }
                    } else {
                        ui.label("Vault unlocked");
                        if ui.button("Lock Vault").clicked() {
                            self.lock_vault();
                        }
                    }
                }
            });
            if self.adding_header_category {
                ui.horizontal_wrapped(|ui| {
                    let previous_category = self.new_header_category.clone();
                    let input = ui.add(
                        egui::TextEdit::singleline(&mut self.new_header_category)
                            .hint_text("New category")
                            .desired_width(160.0),
                    );
                    if input.gained_focus() {
                        ctx.request_repaint();
                    }
                    self.clear_category_error_on_input_change(&previous_category);
                    // Only treat Enter as "submit" when it was typed into *this* field.
                    // A bare `key_pressed(Enter)` also fired for Enter pressed in the
                    // search box or the editor modal, submitting behind the user's back.
                    let enter_pressed =
                        input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Add").clicked() || enter_pressed {
                        let raw = self.new_header_category.trim().to_string();
                        if raw.eq_ignore_ascii_case("all") {
                            self.category_error = Some(
                                "\"All\" is reserved and can't be used as a category".to_string(),
                            );
                        } else if !raw.is_empty() {
                            let canonical = self.add_category(&raw);
                            if !canonical.is_empty() {
                                self.category_filter = canonical;
                                self.adding_header_category = false;
                                self.new_header_category.clear();
                                self.category_error = None;
                            }
                        } else {
                            self.adding_header_category = false;
                            self.new_header_category.clear();
                            self.category_error = None;
                        }
                    }
                    if ui.button("Cancel").clicked()
                        || (!dialog_open && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                    {
                        self.adding_header_category = false;
                        self.new_header_category.clear();
                        self.category_error = None;
                    }
                    if let Some(err) = &self.category_error {
                        ui.colored_label(ui.visuals().error_fg_color, err);
                    }
                });
            }
            // Borrow the message instead of cloning it every frame; the dismiss click is
            // recorded in a local and applied after the closure releases the borrow.
            if !self.save_error.is_empty() {
                ui.add_space(4.0);
                let mut dismissed = false;
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    let joined = self.save_error.join("\n");
                    ui.colored_label(ui.visuals().error_fg_color, format!("\u{26A0} {joined}"));
                    // Startup notices (e.g. a recovered corrupt file) are not tied to a
                    // later successful save, so give the user a way to acknowledge them.
                    if ui.small_button("Dismiss").clicked() {
                        dismissed = true;
                    }
                });
                if dismissed {
                    self.save_error.retain(|e| {
                        e.starts_with(SNIPPETS_SAVE_ERROR) || e.starts_with(CONFIG_SAVE_ERROR)
                    });
                }
                let retry_snippets = self
                    .save_error
                    .iter()
                    .any(|e| e.starts_with(SNIPPETS_SAVE_ERROR));
                let retry_settings = self
                    .save_error
                    .iter()
                    .any(|e| e.starts_with(CONFIG_SAVE_ERROR));
                if (retry_snippets || retry_settings) && ui.button("Retry save").clicked() {
                    if retry_snippets {
                        self.save_snippets();
                    }
                    if retry_settings {
                        let _ = self.save_config();
                    }
                }
            }
            ui.add_space(6.0);
        });
    }

    fn library_grid(&mut self, ctx: &egui::Context, now: f64, dialog_open: bool) {
        // Visible-card indices come from the memoized filter: the scan over every
        // snippet's title/body/category only reruns when the query, the category
        // selection, or the library itself changes — not on every repaint.
        let filter_changed =
            self.filter.search != self.search || self.filter.category != self.category_filter;
        let filtered = self.take_filtered();

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.set_enabled(!dialog_open && self.editor.is_none() && self.vault_prompt.is_none());
            if !ui.is_enabled() {
                self.drag = None;
            }
            if filtered.is_empty() {
                // No cards are on screen, so there is nothing to drop onto and the
                // drag-handling code below is skipped entirely. Abandon any drag now;
                // leaving one live would wedge `self.drag` as `Some` forever and block
                // every future drag.
                self.drag = None;
                ui.add_space(40.0);
                ui.vertical_centered(|ui| {
                    if self.snippets.is_empty()
                        && self.search.is_empty()
                        && self.category_filter == "All"
                    {
                        ui.label(
                            egui::RichText::new(
                                "Your library is empty. Click \"+ New\" to add your first snippet.",
                            )
                            .weak(),
                        );
                    } else {
                        ui.label("No snippets match your search or filter.");
                        if ui.button("Clear search and category").clicked() {
                            self.search.clear();
                            self.category_filter = "All".into();
                        }
                    }
                });
                return;
            }

            let mut actions: Vec<Action> = Vec::new();
            let mut drag_start: Option<(u64, egui::Pos2)> = None;
            let mut hover_cursor: Option<egui::CursorIcon> = None;

            let mut scroll = egui::ScrollArea::vertical().auto_shrink([false; 2]);
            if filter_changed {
                scroll = scroll.vertical_scroll_offset(0.0);
                self.drag = None;
            }
            let scroll_output = scroll.show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                ui.add_space(grid::GRID_TOP_SPACE);
                self.card_grid(
                    ui,
                    &filtered,
                    now,
                    &mut actions,
                    &mut drag_start,
                    &mut hover_cursor,
                )
            });

            // Process normal click actions. Protected cards are gated here: while
            // the vault is locked the action is parked behind the unlock prompt
            // instead of acting.
            for a in actions {
                self.dispatch_action(a, ctx, now);
            }

            // Start a new drag if requested.
            if let Some((id, pos)) = drag_start {
                self.drag = Some(DragState::begin(id, pos));
            }

            // Card rects collected inside a ScrollArea are ALREADY in screen space:
            // the scroll area places its content Ui at `inner_rect.min - offset`, so
            // every widget rect below it is absolute and scroll-adjusted. Translating
            // them again (by that same origin) shifted all drop geometry down by the
            // height of the top bar, and further off with every pixel scrolled — the
            // insertion line and the chosen drop slot no longer matched the cursor.
            let card_screen_rects: &[egui::Rect] = &scroll_output.inner.1;
            let grid_area = scroll_output.inner_rect;
            let cols = scroll_output.inner.0;

            // C2-01: Cancel drag if pointer is lost (e.g., window lost focus, Alt-Tab)
            if self.drag.is_some()
                && !ctx.input(|i| i.pointer.any_down())
                && ctx.input(|i| i.pointer.interact_pos().is_none())
            {
                self.drag = None;
            }

            // Update drag threshold: the machine promotes itself to a real
            // drag once the pointer has moved far enough past the start.
            if let Some(drag) = &mut self.drag {
                if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                    drag.pointer(pos);
                }
            }

            // Draw drag visuals and handle drop.
            if self.drag.as_ref().is_some_and(|d| d.is_dragging()) {
                let pointer_pos = ctx.input(|i| i.pointer.interact_pos());
                let pointer_released = ctx.input(|i| i.pointer.primary_released());
                let pointer_moved = ctx.input(|i| i.pointer.delta().length_sq() > 0.0);

                hover_cursor = Some(egui::CursorIcon::Grabbing);

                if let Some(pointer) = pointer_pos {
                    let gap = grid::nearest_gap(
                        pointer,
                        card_screen_rects,
                        cols,
                        grid::CARD_SPACING,
                        grid::CARD_W,
                    );
                    grid::draw_insertion_line(
                        ctx,
                        gap,
                        card_screen_rects,
                        cols,
                        grid::CARD_SPACING,
                        grid::CARD_W,
                        grid::CARD_H,
                    );

                    // Hollow ghost box following the cursor.
                    let ghost_rect = egui::Rect::from_min_size(
                        pointer + egui::vec2(8.0, 8.0),
                        egui::vec2(grid::CARD_W, grid::CARD_H),
                    );
                    let painter = ctx.layer_painter(egui::LayerId::new(
                        egui::Order::Tooltip,
                        egui::Id::new("drag_ghost"),
                    ));
                    painter.rect_stroke(
                        ghost_rect,
                        egui::Rounding::same(8.0),
                        egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(0x60, 0xb0, 0xff)),
                    );
                }

                if pointer_released {
                    // Consume the machine regardless of where the release
                    // happened; only a drop inside the grid reorders.
                    let drag_ctx = grid::DragContext {
                        grid_area,
                        card_rects: card_screen_rects,
                        cols,
                    };
                    let dropped = self
                        .drag
                        .take()
                        .and_then(|drag| pointer_pos.map(|p| drag.release(p, &drag_ctx)));
                    if let Some(Some((id, gap))) = dropped {
                        self.reorder(id, gap, &filtered);
                    }
                } else if pointer_moved {
                    ctx.request_repaint();
                }
            } else if ctx.input(|i| i.pointer.primary_released()) {
                // Released before crossing the drag threshold: cancel.
                self.drag = None;
            }

            if let Some(cursor) = hover_cursor {
                ctx.output_mut(|o| o.cursor_icon = cursor);
            }
        });

        // Hand the index buffer back so its allocation is reused next frame.
        self.restore_filtered(filtered);
    }

    fn editor_window(&mut self, ctx: &egui::Context, escape_dialog: bool) {
        if self.editor.is_some() {
            let mut ed = self.editor.take().unwrap();
            // Borrowed, not cloned: the whole category list used to be duplicated on
            // every frame the editor was open.
            let categories = &self.categories;
            let mut window_open = !escape_dialog;
            let mut result = EditorResult::None;
            let title = if ed.id.is_some() {
                "Edit snippet"
            } else {
                "New snippet"
            };

            // Keep the modal on-screen even for very long snippets: cap the
            // window height to a fraction of the viewport, and make only the
            // Content editor scroll internally.
            let screen_height = ctx.screen_rect().height();
            let max_window_height = screen_height * 0.85;
            let reserved_for_fixed = if ed.adding_category { 272.0 } else { 240.0 };
            let max_content_height = (max_window_height - reserved_for_fixed).max(54.0);
            let body_id = egui::Id::new("snippet-editor-body");
            let title_id = egui::Id::new("snippet-editor-title");
            let description_id = egui::Id::new("snippet-editor-description");

            egui::Window::new(title)
                .collapsible(false)
                .resizable(true)
                .default_width((ctx.screen_rect().width() - 64.0).min(540.0))
                .max_height(max_window_height)
                .open(&mut window_open)
                .show(ctx, |ui| {
                    // Keep the header row width-constrained so the window stays
                    // a compact, centered dialog (~540px) instead of stretching
                    // to fill the whole application window.
                    ui.horizontal(|ui| {
                        ui.vertical(|ui| {
                            ui.label("Title");
                            let title = ui.add(egui::TextEdit::singleline(&mut ed.title)
                                .id(title_id).desired_width(260.0).char_limit(200));
                            if ed.focus_title { title.request_focus(); ed.focus_title = false; }
                        });

                        ui.add_space(12.0);

                        ui.vertical(|ui| {
                            ui.label("Category");
                            let display = if ed.adding_category {
                                "+ Add new category".to_string()
                            } else {
                                truncate_chars(&ed.category, 22)
                            };
                            egui::ComboBox::from_id_source("cat_select")
                                .width(160.0)
                                .selected_text(display)
                                .show_ui(ui, |ui| {
                                    for c in categories {
                                        if ui.selectable_value(&mut ed.category, c.clone(), c).clicked() {
                                            ed.adding_category = false;
                                        }
                                    }
                                    ui.separator();
                                    if ui.button("+ Add new category").clicked() {
                                        ed.adding_category = true;
                                        ui.close_menu();
                                    }
                                });
                        });
                    });
                    if ed.adding_category {
                        ui.horizontal(|ui| {
                                let previous_category = ed.new_category.clone();
                                let input = ui.add(
                                    egui::TextEdit::singleline(&mut ed.new_category)
                                        .hint_text("New category")
                                        .desired_width(120.0),
                                );
                                let enter_pressed = input.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                if (ui.button("Add").clicked() || enter_pressed)
                                    && !ed.new_category.trim().is_empty()
                                {
                                    result = EditorResult::AddCategory(ed.new_category.clone());
                                }
                                // Clear the inline-category warning as the user edits the
                                // field, so the error doesn't linger while they fix it.
                                if ed.new_category != previous_category {
                                    ed.category_error = None;
                                }
                                if ui.button("Cancel category").clicked() {
                                    ed.adding_category = false;
                                    ed.new_category.clear();
                                    ed.category_error = None;
                                }
                        });
                        if let Some(err) = &ed.category_error {
                            ui.colored_label(ui.visuals().error_fg_color, err);
                        }
                    }
                    ui.add_space(6.0);
                    ui.label("Description (optional)");
                    egui::ScrollArea::vertical().id_source("description-scroll")
                        .auto_shrink([false, true]).max_height(38.0).show(ui, |ui| {
                            ui.add(egui::TextEdit::multiline(&mut ed.description)
                                .id(description_id).desired_rows(2).desired_width(f32::INFINITY)
                                .char_limit(500)).on_hover_text("Searchable in CopyIt and shown in the browser extension. Descriptions are not encrypted.");
                        });
                    ui.add_space(6.0);

                    ui.label("Content");
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, true])
                        .max_height(max_content_height)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut ed.body)
                                    .id(body_id).desired_width(f32::INFINITY)
                                    .desired_rows(12)
                                    .font(egui::TextStyle::Monospace)
                                    .char_limit(100_000),
                            );
                        });
                    ui.add_space(10.0);

                    ui.scope(|ui| {
                        let visuals = ui.visuals_mut();
                        visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0_f32, visuals.weak_text_color());
                        ui.checkbox(&mut ed.protect, "Protect this snippet")
                            .on_hover_text("Encrypts the content. Title, category, description and the preview hint remain visible.");
                    });
                    ui.add_space(6.0);

                    ui.horizontal(|ui| {
                        let can_save = !ed.title.trim().is_empty() && !ed.adding_category;
                        if ui
                            .add_enabled(can_save, egui::Button::new("Save"))
                            .clicked()
                        {
                            result = EditorResult::Save;
                        }
                        if ui.button("Cancel").clicked() {
                            result = EditorResult::Cancel;
                        }

                        if ed.id.is_some() {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if !ed.confirm_delete {
                                        if ui.button("Delete").clicked() {
                                            ed.confirm_delete = true;
                                        }
                                    } else if ui
                                        .button(
                                            egui::RichText::new("\u{26A0} Confirm delete")
                                                .color(WARNING_COLOR),
                                        )
                                        .clicked()
                                    {
                                        result = EditorResult::Delete;
                                    }
                                },
                            );
                        }
                    });
                });

            if !window_open
                || matches!(
                    result,
                    EditorResult::Save | EditorResult::Cancel | EditorResult::Delete
                )
            {
                for id in [body_id, title_id, description_id] {
                    ctx.data_mut(|data| data.remove::<egui::text_edit::TextEditState>(id));
                }
            }
            // Pure transition: the button click plus the window's open/close flag
            // decide what happens next; the app only applies the outcome.
            match editor::decide(result, ed, window_open) {
                editor::EditorOutcome::Save(ed) => self.handle_editor_save(ed),
                editor::EditorOutcome::Delete(id) => {
                    self.snippets.retain(|s| s.id != id);
                    self.snippets_changed();
                }
                editor::EditorOutcome::Close => {}
                editor::EditorOutcome::AddCategory(name, ed) => {
                    self.editor = Some(self.apply_add_category(name, ed));
                }
                editor::EditorOutcome::Keep(ed) => {
                    self.editor = Some(ed);
                }
            }
        }
    }

    fn vault_window(&mut self, ctx: &egui::Context, now: f64, escape_dialog: bool) {
        if let Some(mut prompt) = self.vault_prompt.take() {
            let mut window_open = true;
            let mut submit = false;
            let mut cancel = escape_dialog;
            let busy = self.vault_work.is_some();
            let password_id = egui::Id::new("vault-password");
            let confirm_id = egui::Id::new("vault-confirm");
            let title = match prompt.mode {
                VaultPromptMode::Create => "Create vault password",
                VaultPromptMode::Unlock => "Unlock vault",
            };

            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .default_width(380.0)
                .open(&mut window_open)
                .show(ctx, |ui| {
                    let explain = match prompt.mode {
                        VaultPromptMode::Create => {
                            "This app keeps protected snippets encrypted with a vault \
                             password — one password for all protected cards. Choose one \
                             below; it cannot be recovered if forgotten and is never stored."
                        }
                        VaultPromptMode::Unlock => "Unlock to copy or edit protected snippets.",
                    };
                    ui.label(explain);
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.label("Password");
                        let password_input = ui.add_enabled(
                            !busy,
                            egui::TextEdit::singleline(&mut prompt.password)
                                .id(password_id)
                                .password(true)
                                .desired_width(220.0),
                        );
                        let focus_once = egui::Id::new("vault-password-initial-focus");
                        if !busy
                            && !ctx.data_mut(|d| d.get_temp::<bool>(focus_once).unwrap_or(false))
                        {
                            password_input.request_focus();
                            ctx.data_mut(|d| d.insert_temp(focus_once, true));
                        }
                        let enter_pressed = password_input.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if enter_pressed && matches!(prompt.mode, VaultPromptMode::Unlock) {
                            submit = true;
                        } else if enter_pressed {
                            ctx.memory_mut(|m| m.request_focus(confirm_id));
                        }
                    });
                    if matches!(prompt.mode, VaultPromptMode::Create) {
                        ui.horizontal(|ui| {
                            ui.label("Confirm");
                            let confirm_input = ui.add_enabled(
                                !busy,
                                egui::TextEdit::singleline(&mut prompt.confirm)
                                    .id(confirm_id)
                                    .password(true)
                                    .desired_width(220.0),
                            );
                            let enter_pressed = confirm_input.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if enter_pressed {
                                submit = true;
                            }
                        });
                    }
                    if busy {
                        ui.colored_label(egui::Color32::from_rgb(0x38, 0xb2, 0xac), "Working…");
                    }
                    if let Some(err) = &prompt.error {
                        ui.colored_label(WARNING_COLOR, err);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let button_label = match prompt.mode {
                            VaultPromptMode::Create => "Create vault",
                            VaultPromptMode::Unlock => "Unlock",
                        };
                        ui.add_enabled_ui(!busy, |ui| {
                            if ui.button(button_label).clicked() {
                                submit = true;
                            }
                        });
                        if ui.button("Cancel").clicked() {
                            cancel = true;
                        }
                    });
                });

            if cancel {
                window_open = false;
            }

            if !window_open || (submit && !busy) {
                ctx.data_mut(|d| {
                    for id in [password_id, confirm_id] {
                        d.remove::<egui::text_edit::TextEditState>(id);
                    }
                    d.remove::<bool>(egui::Id::new("vault-password-initial-focus"));
                });
            }
            if !window_open {
                self.vault_work_gen = self.vault_work_gen.wrapping_add(1);
                // Cancelled: if an editor was parked here (first-ever protect),
                // hand it back so the user keeps their draft. While a KDF job is
                // in flight its pending holds the draft, so check there too.
                if let Some(work) = self.vault_work.as_mut() {
                    if let Some(PendingVaultAction::ProtectSave(ed)) = work.pending.take() {
                        self.editor = Some(ed);
                    }
                }
                if let Some(PendingVaultAction::ProtectSave(ed)) = prompt.pending.take() {
                    self.editor = Some(ed);
                }
            } else if submit {
                if let Some(kept) = self.handle_vault_prompt(prompt, ctx, now) {
                    self.vault_prompt = Some(kept);
                }
            } else {
                self.vault_prompt = Some(prompt);
            }
        }
    }
}

/// Finds the smallest positive id not present in `snippets`. Only used once the
/// sequential id space is exhausted (every id up to `u64::MAX` is taken), which in
/// practice means the library holds a hand-edited `id == u64::MAX`.
fn next_free_id_from_1(snippets: &[Snippet]) -> u64 {
    (1u64..)
        .find(|id| !snippets.iter().any(|s| s.id == *id))
        .unwrap_or(0)
}

/// Exercises the historical duplicate-ID policy; SQLite migration now rejects duplicates.
#[cfg(test)]
fn dedup_snippet_ids(snippets: &mut [Snippet]) {
    let mut seen: HashSet<u64> = HashSet::new();
    for i in 0..snippets.len() {
        if seen.insert(snippets[i].id) {
            continue;
        }
        snippets[i].id = next_snippet_id(snippets);
        seen.insert(snippets[i].id);
    }
}

/// Picks the id for a brand-new snippet: the largest existing id plus one. If the largest
/// id is `u64::MAX`, one more would either wrap to 0 (in release) or saturate back to
/// `u64::MAX` — both collide — so fall back to scanning from 1 for the first free id.
fn next_snippet_id(snippets: &[Snippet]) -> u64 {
    let max_id = snippets.iter().map(|s| s.id).max().unwrap_or(0);
    if max_id == u64::MAX {
        next_free_id_from_1(snippets)
    } else {
        max_id + 1
    }
}

/// Truncates a string to a maximum number of characters, adding an ellipsis if truncated.
/// Counts Unicode characters, not bytes, to correctly handle multi-byte characters.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let mut t: String = s.chars().take(max.saturating_sub(1)).collect();
        t.push('\u{2026}');
        t
    } else {
        s.to_string()
    }
}

/// Collapses a snippet body into a single-line preview: splits on whitespace, joins with
/// single spaces, and truncates to `max` characters. Used to display a short preview in
/// each card.
///
/// Collapsing stops as soon as the next word would overflow the preview, so a long,
/// white-space-separated body costs about the same to render as a one-line one instead of
/// being copied whole. The one case that can't be shortcut is a single token longer than
/// `max` (a base64 blob with no spaces, say): the first word is always gathered, but only
/// a prefix of it is copied — just enough to overflow `max` so `truncate_chars` can clip
/// it with an ellipsis — never the token in full.
fn preview_text(body: &str, max: usize) -> String {
    let mut collapsed = String::new();
    let mut chars = 0usize;
    for word in body.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
            chars += 1;
        }
        let word_chars = word.chars().count();
        if chars + word_chars > max {
            // This word would overflow the preview: copy only a prefix large enough to
            // push the total past `max`, so `truncate_chars` below clips it with an
            // ellipsis. A giant token is never copied in full.
            let room = max.saturating_add(1).saturating_sub(chars);
            collapsed.push_str(&word.chars().take(room).collect::<String>());
            break;
        }
        collapsed.push_str(word);
        chars += word_chars;
    }
    truncate_chars(&collapsed, max)
}

/// Deterministically maps a category name to a color from a 6-color palette via hashing.
/// Same category name always maps to the same color. Used to visually distinguish categories in badges.
fn category_color(cat: &str) -> egui::Color32 {
    let palette = [
        egui::Color32::from_rgb(0x3b, 0x82, 0xf6),
        egui::Color32::from_rgb(0x8b, 0x5c, 0xf6),
        egui::Color32::from_rgb(0x10, 0xb9, 0x81),
        egui::Color32::from_rgb(0xf5, 0x9e, 0x0b),
        egui::Color32::from_rgb(0xef, 0x44, 0x44),
        egui::Color32::from_rgb(0x06, 0xb6, 0xd4),
    ];
    let mut h: usize = 0;
    for b in cat.bytes() {
        h = h.wrapping_mul(31).wrapping_add(b as usize);
    }
    palette[h % palette.len()]
}

/// The lock indicator a protected card always shows. Plain text on purpose: the
/// padlock glyph (U+1F512) is not guaranteed to render in egui's default fonts,
/// so a small colored "PROTECTED" tag is used instead. The chip must be visually
/// distinct from the (hash-colored) category badge.
fn badge(ui: &mut egui::Ui, label: &str, background: egui::Color32) {
    // Badge fills stay the same in every theme; use the same high-contrast ink.
    egui::Frame::none()
        .fill(background)
        .rounding(egui::Rounding::same(4.0))
        .inner_margin(egui::Margin::symmetric(5.0, 2.0))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(label)
                        .small()
                        .color(egui::Color32::BLACK),
                )
                .truncate(true),
            );
        });
}

/// Unit tests for grid layout and drag-and-drop logic.
/// Validates that card positioning, gap detection, and insertion line rendering work correctly
/// across different grid configurations (single and multi-card layouts).
#[cfg(test)]
mod layout_tests {
    use super::*;
    use crate::grid::{
        gap_point, grid_card_rect, nearest_gap, visible_rows, CARD_H, CARD_SPACING, CARD_W,
        GRID_TOP_SPACE, ROW_PITCH,
    };
    use crate::model::Protection;

    /// Builds an app whose data files live in a throwaway temp directory, so tests that
    /// exercise the auto-save paths never write into the repository or clobber real user data.
    /// The fixture is materialized into the temp store first, then loaded through
    /// [`CopyIt::from_store`] — the same construction path the app and the simulation
    /// harness use.
    fn test_app(name: &str, snippets: Vec<Snippet>, categories: Vec<String>) -> CopyIt {
        let dir = std::env::temp_dir().join(format!("copyit-app-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp data dir");
        let store = Store::at(dir.clone());
        let vault = snippets
            .iter()
            .any(|s| s.protection.is_some())
            .then(|| VaultMeta {
                salt: "test-placeholder".into(),
                nonce: String::new(),
                canary: String::new(),
            });
        store
            .write_fixture(
                &snippets,
                &Config {
                    categories,
                    theme: "Dark".into(),
                    vault,
                },
            )
            .expect("seed fixture config");
        let ctx = egui::Context::default();
        CopyIt::from_store(store, &ctx)
    }

    fn snippet(id: u64, category: &str) -> Snippet {
        Snippet {
            id,
            title: format!("Snippet {id}"),
            description: String::new(),
            category: category.to_string(),
            body: format!("body {id}"),
            protection: None,
        }
    }

    /// Builds a protected snippet directly (dummy nonce/ciphertext — fine for the
    /// Derived/card tests, which never decrypt).
    fn protected_snippet(id: u64, category: &str, hint: &str) -> Snippet {
        Snippet {
            id,
            title: format!("Secret {id}"),
            description: String::new(),
            category: category.to_string(),
            body: String::new(),
            protection: Some(Protection {
                hint: hint.to_string(),
                nonce: "bm9uY2U=".into(),
                ciphertext: "Y2lwaGVy".into(),
            }),
        }
    }

    /// Snippet ids in stored order — the thing drag-and-drop reordering has to get right.
    fn ids(app: &CopyIt) -> Vec<u64> {
        app.snippets.iter().map(|s| s.id).collect()
    }

    #[test]
    fn real_card_rects_and_gaps() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let app = test_app(
            "card-rects",
            vec![snippet(1, "Git"), snippet(2, "Git")],
            vec!["Git".into()],
        );
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                    let mut actions = Vec::new();
                    let w1 = app.card(ui, 0, 300.0, 0.0, &mut actions, false).frame_rect;
                    ui.add_space(12.0);
                    let w2 = app.card(ui, 1, 300.0, 0.0, &mut actions, false).frame_rect;
                    assert!((w1.width() - 320.0).abs() < 0.1);
                    assert!((w1.height() - CARD_H).abs() < 0.1);
                    let gap = w2.left() - w1.right();
                    assert!((gap - 12.0).abs() < 0.1, "gap = {}", gap);
                    let midpoint = (w1.right() + w2.left()) * 0.5;
                    assert!((midpoint - (w1.right() + gap * 0.5)).abs() < 0.1);
                });
            });
        });
    }

    #[test]
    fn grid_rects_and_gaps() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let mut cols_out = 0;
        let mut rects_out: Vec<egui::Rect> = Vec::new();
        let _ = ctx.run(input, |ctx| {
            egui::TopBottomPanel::top("top_test").show(ctx, |ui| {
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.heading("CopyIt");
                    ui.add_space(16.0);
                    ui.label("Search");
                    ui.add(egui::TextEdit::singleline(&mut String::new()).desired_width(260.0));
                    ui.add_space(12.0);
                    ui.label("Category");
                    ui.add_space(12.0);
                    ui.label("Theme");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let _ = ui.button("New");
                    });
                });
                ui.add_space(6.0);
            });
            egui::CentralPanel::default().show(ctx, |ui| {
                let scroll = egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                        ui.add_space(4.0);

                        let card_inner_w = 300.0_f32;
                        let card_inner_h = 168.0_f32;
                        let card_frame_margin = 20.0_f32;
                        let card_w = card_inner_w + card_frame_margin;
                        let spacing = 12.0_f32;
                        let margin_x = 18.0_f32;

                        egui::Frame::none()
                            .inner_margin(egui::Margin::symmetric(margin_x, 0.0))
                            .show(ui, |ui| {
                                let avail = ui.available_width();
                                let cols = ((avail / (card_w + spacing)).floor() as usize).max(1);
                                let mut rects: Vec<egui::Rect> = Vec::new();
                                let indices: Vec<usize> = (0..7).collect();
                                for row in indices.chunks(cols) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                                        for _ in row {
                                            let resp = egui::Frame::group(ui.style())
                                                .rounding(egui::Rounding::same(8.0))
                                                .inner_margin(egui::Margin::same(10.0))
                                                .fill(ui.visuals().extreme_bg_color)
                                                .show(ui, |ui| {
                                                    ui.set_width(card_inner_w);
                                                    ui.set_height(card_inner_h);
                                                });
                                            rects.push(resp.response.rect);
                                            ui.add_space(spacing);
                                        }
                                    });
                                    ui.add_space(spacing);
                                }
                                (cols, rects)
                            })
                            .inner
                    });
                cols_out = scroll.inner.0;
                rects_out = scroll.inner.1.clone();
            });
        });

        assert_eq!(cols_out, 2);
        for r in &rects_out {
            assert!((r.width() - 320.0).abs() < 0.1);
            assert!((r.height() - 188.0).abs() < 0.1);
        }
        for g in 1..rects_out.len() {
            if g % cols_out != 0 {
                let a = &rects_out[g - 1];
                let b = &rects_out[g];
                let gap = b.left() - a.right();
                let midpoint = (a.right() + b.left()) * 0.5;
                assert!((gap - 12.0).abs() < 0.1, "vertical gap {} = {}", g, gap);
                assert!((midpoint - (a.right() + gap * 0.5)).abs() < 0.1);
            } else {
                let a = &rects_out[g - 1];
                let b = &rects_out[g];
                let gap = b.top() - a.bottom();
                let midpoint = (a.bottom() + b.top()) * 0.5;
                assert!((gap - 12.0).abs() < 0.1, "horizontal gap {} = {}", g, gap);
                assert!((midpoint - (a.bottom() + gap * 0.5)).abs() < 0.1);
            }
        }
    }

    #[test]
    fn real_card_grid_rects_and_gaps() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let app = test_app(
            "card-grid",
            vec![
                snippet(1, "Git"),
                snippet(2, "Git"),
                snippet(3, "Prompt"),
                snippet(4, "Prompt"),
            ],
            vec!["Git".into(), "Prompt".into()],
        );
        let filtered: Vec<usize> = (0..app.snippets.len()).collect();
        let mut rects_out: Vec<egui::Rect> = Vec::new();
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let scroll = egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                        ui.add_space(4.0);

                        let card_inner_w = 300.0_f32;
                        let card_frame_margin = 20.0_f32;
                        let card_w = card_inner_w + card_frame_margin;
                        let spacing = 12.0_f32;
                        let margin_x = 18.0_f32;

                        egui::Frame::none()
                            .inner_margin(egui::Margin::symmetric(margin_x, 0.0))
                            .show(ui, |ui| {
                                let avail = ui.available_width();
                                let cols = ((avail / (card_w + spacing)).floor() as usize).max(1);
                                let mut rects: Vec<egui::Rect> = Vec::new();
                                for row in filtered.chunks(cols) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                                        for &idx in row {
                                            let mut actions = Vec::new();
                                            let widgets = app.card(
                                                ui,
                                                idx,
                                                card_inner_w,
                                                0.0,
                                                &mut actions,
                                                false,
                                            );
                                            rects.push(widgets.frame_rect);
                                            ui.add_space(spacing);
                                        }
                                    });
                                    ui.add_space(spacing);
                                }
                                (cols, rects)
                            })
                            .inner
                    });
                rects_out = scroll.inner.1.clone();
                assert_eq!(scroll.inner.0, 2);
            });
        });

        assert_eq!(rects_out.len(), 4);
        for r in &rects_out {
            assert!((r.width() - 320.0).abs() < 0.1);
            assert!((r.height() - CARD_H).abs() < 0.1);
        }
        let v_gap = rects_out[1].left() - rects_out[0].right();
        let v_mid = (rects_out[0].right() + rects_out[1].left()) * 0.5;
        assert!((v_gap - 12.0).abs() < 0.1, "vertical gap = {}", v_gap);
        assert!((v_mid - (rects_out[0].right() + v_gap * 0.5)).abs() < 0.1);
        let h_gap = rects_out[2].top() - rects_out[0].bottom();
        let h_mid = (rects_out[0].bottom() + rects_out[2].top()) * 0.5;
        assert!((h_gap - 12.0).abs() < 0.1, "horizontal gap = {}", h_gap);
        assert!((h_mid - (rects_out[0].bottom() + h_gap * 0.5)).abs() < 0.1);
    }

    #[test]
    fn insertion_line_positions_are_centered_and_clear() {
        // Replicates the exact grid layout and checks that gap_point / line math
        // produces a point centered in the gap with clearance from both cards.
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let mut rects: Vec<egui::Rect> = Vec::new();
        let mut cols = 0;
        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let scroll = egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                        ui.add_space(4.0);

                        let card_inner_w = 300.0_f32;
                        let card_frame_margin = 20.0_f32;
                        let card_w = card_inner_w + card_frame_margin;
                        let card_inner_h = 168.0_f32;
                        let spacing = 12.0_f32;
                        let margin_x = 18.0_f32;

                        let (c, rs) = egui::Frame::none()
                            .inner_margin(egui::Margin::symmetric(margin_x, 0.0))
                            .show(ui, |ui| {
                                let avail = ui.available_width();
                                let c = ((avail / (card_w + spacing)).floor() as usize).max(1);
                                let mut rs: Vec<egui::Rect> = Vec::new();
                                let indices: Vec<usize> = (0..7).collect();
                                for row in indices.chunks(c) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                                        for _ in row {
                                            let resp = egui::Frame::group(ui.style())
                                                .rounding(egui::Rounding::same(8.0))
                                                .inner_margin(egui::Margin::same(10.0))
                                                .fill(ui.visuals().extreme_bg_color)
                                                .show(ui, |ui| {
                                                    ui.set_width(card_inner_w);
                                                    ui.set_height(card_inner_h);
                                                });
                                            rs.push(resp.response.rect);
                                            ui.add_space(spacing);
                                        }
                                    });
                                    ui.add_space(spacing);
                                }
                                (c, rs)
                            })
                            .inner;
                        (c, rs)
                    });
                cols = scroll.inner.0;
                rects = scroll.inner.1.clone();
            });
        });

        assert_eq!(cols, 2);
        let spacing = 12.0_f32;
        let clearance = 4.0_f32;
        let stroke_width = 2.0_f32;

        for g in 1..rects.len() {
            let pointer = if g % cols != 0 {
                // Vertical gap: pointer in the middle of the gap.
                let a = &rects[g - 1];
                let b = &rects[g];
                let x = (a.right() + b.left()) * 0.5;
                let y = a.center().y;
                egui::pos2(x, y)
            } else {
                // Horizontal gap: pointer in the middle of the gap, under the left column.
                let a = &rects[g - 1];
                let b = &rects[g];
                let x = a.center().x;
                let y = (a.bottom() + b.top()) * 0.5;
                egui::pos2(x, y)
            };
            let p = gap_point(g, &rects, cols, spacing, 320.0, pointer);

            if g % cols != 0 {
                let a = &rects[g - 1];
                let b = &rects[g];
                let gap = b.left() - a.right();
                let expected_x = a.right() + gap * 0.5;
                assert!(
                    (p.x - expected_x).abs() < 0.1,
                    "vertical gap {} x = {}, expected {}",
                    g,
                    p.x,
                    expected_x
                );
                assert!((p.y - a.center().y).abs() < 0.1);
                // 2px vertical line centered in x must not intersect either card.
                let line_rect = egui::Rect::from_min_max(
                    egui::pos2(p.x - stroke_width * 0.5, p.y - 60.0),
                    egui::pos2(p.x + stroke_width * 0.5, p.y + 60.0),
                );
                assert!(
                    !line_rect.intersects(*a),
                    "vertical line intersects left card"
                );
                assert!(
                    !line_rect.intersects(*b),
                    "vertical line intersects right card"
                );
                assert!(p.x > a.right() + clearance - stroke_width * 0.5);
                assert!(p.x < b.left() - clearance + stroke_width * 0.5);
            } else {
                let a = &rects[g - 1];
                let b = &rects[g];
                let gap = b.top() - a.bottom();
                let expected_y = a.bottom() + gap * 0.5;
                assert!(
                    (p.y - expected_y).abs() < 0.1,
                    "horizontal gap {} y = {}, expected {}",
                    g,
                    p.y,
                    expected_y
                );
                // 2px horizontal line centered in y must not intersect either card.
                let line_rect = egui::Rect::from_min_max(
                    egui::pos2(p.x - 112.0, p.y - stroke_width * 0.5),
                    egui::pos2(p.x + 112.0, p.y + stroke_width * 0.5),
                );
                assert!(
                    !line_rect.intersects(*a),
                    "horizontal line intersects above card"
                );
                assert!(
                    !line_rect.intersects(*b),
                    "horizontal line intersects below card"
                );
                assert!(p.y > a.bottom() + clearance - stroke_width * 0.5);
                assert!(p.y < b.top() - clearance + stroke_width * 0.5);
            }
        }
    }

    /// Runs a single frame of the real card grid in a 1000x700 window at the given
    /// scroll offset. Returns the number of paint shapes the frame emitted (a proxy for
    /// how many cards were actually built), the rects the grid reported for every card,
    /// the scroll area's content size, and the column count.
    fn run_grid(app: &CopyIt, scroll_offset: f32) -> (usize, Vec<egui::Rect>, egui::Vec2, usize) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let filtered: Vec<usize> = (0..app.snippets.len()).collect();
        let mut rects = Vec::new();
        let mut content_size = egui::Vec2::ZERO;
        let mut cols = 0;

        let output = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                let scroll = egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .vertical_scroll_offset(scroll_offset)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                        ui.add_space(grid::GRID_TOP_SPACE);
                        let mut actions = Vec::new();
                        let mut drag_start = None;
                        let mut hover_cursor = None;
                        app.card_grid(
                            ui,
                            &filtered,
                            0.0,
                            &mut actions,
                            &mut drag_start,
                            &mut hover_cursor,
                        )
                    });
                cols = scroll.inner.0;
                rects = scroll.inner.1.clone();
                content_size = scroll.content_size;
            });
        });

        (output.shapes.len(), rects, content_size, cols)
    }

    /// The grid must only build the cards near the viewport, while still reporting the
    /// geometry of the whole library and reserving its full scroll height.
    #[test]
    fn card_grid_only_builds_the_rows_in_view() {
        let small = test_app(
            "grid-small",
            (1..=40).map(|i| snippet(i, "Git")).collect(),
            vec!["Git".into()],
        );
        let large = test_app(
            "grid-large",
            (1..=400).map(|i| snippet(i, "Git")).collect(),
            vec!["Git".into()],
        );

        let (small_shapes, small_rects, small_content, cols) = run_grid(&small, 0.0);
        let (large_shapes, large_rects, large_content, large_cols) = run_grid(&large, 0.0);
        assert_eq!(cols, 3);
        assert_eq!(large_cols, cols);

        // Every card is accounted for, on-screen or not.
        assert_eq!(small_rects.len(), 40);
        assert_eq!(large_rects.len(), 400);

        // The scroll range still spans the whole library.
        let expected_height = |n: usize| GRID_TOP_SPACE + n.div_ceil(cols) as f32 * ROW_PITCH;
        assert!(
            (small_content.y - expected_height(40)).abs() < 1.0,
            "content height {} != {}",
            small_content.y,
            expected_height(40)
        );
        assert!(
            (large_content.y - expected_height(400)).abs() < 1.0,
            "content height {} != {}",
            large_content.y,
            expected_height(400)
        );

        // Ten times the library, but the same viewport: the frame's paint work must stay
        // roughly constant. Without virtualization the 400-snippet grid emitted ten times
        // the shapes of the 40-snippet one.
        assert!(
            large_shapes <= small_shapes * 3 / 2,
            "large grid emitted {large_shapes} shapes vs {small_shapes} for a tenth of the library"
        );
        assert!(
            small_shapes > 20,
            "the visible cards must actually be painted"
        );

        // Scrolled deep into the library, cards are still painted (i.e. the visible band
        // follows the viewport instead of staying at the top)...
        let deep_offset = 60.0 * ROW_PITCH;
        let (deep_shapes, deep_rects, _, _) = run_grid(&large, deep_offset);
        assert!(
            deep_shapes >= small_shapes / 2,
            "scrolled grid emitted only {deep_shapes} shapes"
        );

        // ...and the reported geometry is a uniform grid whose rows are ROW_PITCH apart,
        // shifted by the scroll offset.
        for (i, r) in deep_rects.iter().enumerate() {
            assert!((r.width() - CARD_W).abs() < 0.1);
            assert!((r.height() - CARD_H).abs() < 0.1);
            let expected = grid_card_rect(i, cols, deep_rects[0].min, CARD_W, CARD_H, CARD_SPACING);
            assert!(
                r.min.distance(expected.min) < 0.1,
                "card {i} at {:?}",
                r.min
            );
        }
        assert!(
            (deep_rects[0].min.y - (large_rects[0].min.y - deep_offset)).abs() < 1.0,
            "scrolling must shift the grid geometry by the scroll offset"
        );

        // Drag-and-drop can still target a gap on a row that was never laid out: the
        // pointer sits in the row-boundary gap after card 150.
        let gap_index = 150;
        let above = deep_rects[gap_index - 2];
        let below = deep_rects[gap_index];
        let pointer = egui::pos2(above.center().x, (above.bottom() + below.top()) * 0.5);
        assert_eq!(
            nearest_gap(pointer, &deep_rects, cols, CARD_SPACING, CARD_W),
            gap_index,
            "an off-screen gap must still be a valid drop target"
        );
    }

    /// The grid only lays out the rows in view, so the rects it hands to the
    /// drag-and-drop code are computed from the grid origin instead of harvested from
    /// the layout. Those computed rects must match what an actually-rendered card gets,
    /// or every drop target would be off.
    #[test]
    fn computed_grid_rects_match_rendered_cards() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };
        let app = test_app(
            "computed-rects",
            (1..=7).map(|i| snippet(i, "Git")).collect(),
            vec!["Git".into()],
        );
        let filtered: Vec<usize> = (0..app.snippets.len()).collect();

        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false; 2])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                        ui.add_space(4.0);

                        let card_inner_w = grid::CARD_INNER_W;
                        let card_w = CARD_W;
                        let card_h = CARD_H;
                        let spacing = CARD_SPACING;

                        egui::Frame::none()
                            .inner_margin(egui::Margin::symmetric(18.0, 0.0))
                            .show(ui, |ui| {
                                let avail = ui.available_width();
                                let cols = ((avail / (card_w + spacing)).floor() as usize).max(1);
                                let origin = ui.cursor().min;
                                assert_eq!(cols, 3);

                                for (i, chunk_start) in
                                    (0..filtered.len()).step_by(cols).enumerate()
                                {
                                    let row = &filtered
                                        [chunk_start..(chunk_start + cols).min(filtered.len())];
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                                        for (offset, &idx) in row.iter().enumerate() {
                                            let mut actions = Vec::new();
                                            let rendered = app
                                                .card(
                                                    ui,
                                                    idx,
                                                    card_inner_w,
                                                    0.0,
                                                    &mut actions,
                                                    false,
                                                )
                                                .frame_rect;
                                            let computed = grid_card_rect(
                                                i * cols + offset,
                                                cols,
                                                origin,
                                                card_w,
                                                card_h,
                                                spacing,
                                            );
                                            assert!(
                                                rendered.min.distance(computed.min) < 0.1
                                                    && rendered.max.distance(computed.max) < 0.1,
                                                "card {} rendered at {:?}, computed {:?}",
                                                i * cols + offset,
                                                rendered,
                                                computed,
                                            );
                                            ui.add_space(spacing);
                                        }
                                    });
                                    ui.add_space(spacing);
                                }
                            });
                    });
            });
        });
    }

    /// Row virtualization must cover everything the viewport can show (plus a row of
    /// overscan) and never hand back a range outside the grid.
    #[test]
    fn visible_rows_covers_the_viewport_and_stays_in_bounds() {
        let row_pitch = 200.0_f32;
        let origin_y = 100.0_f32;
        let rows = 50;

        // Scrolled to the top: starts at row 0, reaches past the bottom of the viewport.
        let clip = egui::Rect::from_min_max(egui::pos2(0.0, 100.0), egui::pos2(1000.0, 700.0));
        let (first, last) = visible_rows(clip, origin_y, row_pitch, rows);
        assert_eq!(first, 0);
        assert!(last >= 3, "viewport spans 3 rows, got last = {last}");
        assert!(last < rows);

        // Scrolled into the middle: the visible band is covered with overscan on both
        // sides, and rows far above/below are skipped.
        let clip = egui::Rect::from_min_max(egui::pos2(0.0, 2100.0), egui::pos2(1000.0, 2700.0));
        let (first, last) = visible_rows(clip, origin_y, row_pitch, rows);
        assert!((8..=9).contains(&first), "first = {first}");
        assert!(last >= 13, "last = {last}");
        assert!(first > 0, "rows above the viewport must be skipped");
        assert!(last < rows - 1, "rows below the viewport must be skipped");

        // Every row of the grid is reachable by some scroll position.
        for row in 0..rows {
            let y = origin_y + row as f32 * row_pitch;
            let clip = egui::Rect::from_min_max(egui::pos2(0.0, y), egui::pos2(1000.0, y + 10.0));
            let (first, last) = visible_rows(clip, origin_y, row_pitch, rows);
            assert!(
                first <= row && row <= last,
                "row {row} not rendered for its own scroll position ({first}..={last})"
            );
            assert!(last < rows);
        }

        // Degenerate inputs fall back to rendering everything rather than nothing.
        assert_eq!(visible_rows(clip, origin_y, 0.0, rows), (0, rows - 1));
        assert_eq!(visible_rows(clip, f32::NAN, row_pitch, rows), (0, rows - 1));
        assert_eq!(visible_rows(clip, origin_y, row_pitch, 1), (0, 0));
        assert_eq!(visible_rows(clip, origin_y, row_pitch, 0), (0, 0));
    }

    /// The filter is memoized: it must return the same indices the old
    /// scan-every-frame code did, and it must be recomputed when the query, the
    /// category, or the library changes.
    #[test]
    fn filter_cache_matches_a_fresh_scan_and_invalidates_on_change() {
        let mut app = test_app(
            "filter-cache",
            vec![
                Snippet {
                    id: 1,
                    title: "Rebase onto main".into(),
                    description: String::new(),
                    category: "Git".into(),
                    body: "git rebase origin/MAIN".into(),
                    protection: None,
                },
                Snippet {
                    id: 2,
                    title: "Summarize".into(),
                    description: String::new(),
                    category: "Prompt".into(),
                    body: "Summarize the following text".into(),
                    protection: None,
                },
                Snippet {
                    id: 3,
                    title: "Stash".into(),
                    description: String::new(),
                    category: "Git".into(),
                    body: "git stash pop".into(),
                    protection: None,
                },
            ],
            vec!["Git".into(), "Prompt".into()],
        );

        // Reference implementation: the un-cached filter this replaced.
        let expected = |app: &CopyIt| -> Vec<usize> {
            let q = app.search.trim().to_lowercase();
            app.snippets
                .iter()
                .enumerate()
                .filter(|(_, s)| {
                    (app.category_filter == "All" || s.category == app.category_filter)
                        && (q.is_empty()
                            || s.title.to_lowercase().contains(&q)
                            || s.body.to_lowercase().contains(&q)
                            || s.category.to_lowercase().contains(&q))
                })
                .map(|(i, _)| i)
                .collect()
        };
        let check = |app: &mut CopyIt| {
            let want = expected(app);
            let got = app.take_filtered();
            assert_eq!(
                got, want,
                "search {:?} / cat {:?}",
                app.search, app.category_filter
            );
            app.restore_filtered(got);
        };

        check(&mut app); // everything

        // Taking the buffer twice without restoring it must not report "no matches".
        let first = app.take_filtered();
        let second = app.take_filtered();
        assert_eq!(
            first, second,
            "a checked-out cache must be recomputed, not reused"
        );
        app.restore_filtered(second);

        // A cached result must not survive a changed query...
        app.search = "GIT".into(); // case-insensitive, matches bodies and the category
        check(&mut app);
        app.search = "  summarize  ".into(); // trimmed
        check(&mut app);
        app.search = "   ".into(); // whitespace-only behaves like empty
        check(&mut app);
        assert_eq!(app.take_filtered().len(), 3);
        let restored = vec![0, 1, 2];
        app.restore_filtered(restored);

        // ...a changed category filter...
        app.search.clear();
        app.category_filter = "Git".into();
        check(&mut app);
        assert_eq!(app.take_filtered(), vec![0, 2]);
        app.restore_filtered(vec![0, 2]);

        // ...or a changed library. Reordering keeps ids and derived data aligned.
        app.category_filter = "All".into();
        app.reorder(1, 3, &[0, 1, 2]);
        assert_eq!(ids(&app), vec![2, 3, 1]);
        check(&mut app);
        app.search = "rebase".into();
        assert_eq!(
            app.take_filtered(),
            vec![2],
            "the moved card is still findable"
        );
        app.restore_filtered(vec![2]);

        // Deriving must track edits to a snippet's text, not just its position.
        app.snippets[2].body = "git rebase --abort".into();
        app.snippets[2].title = "Abort".into();
        app.snippets_changed();
        app.search = "abort".into();
        check(&mut app);
        assert_eq!(app.take_filtered(), vec![2]);
    }

    /// Card previews are cached; they must still collapse whitespace, truncate with an
    /// ellipsis, and count characters rather than bytes.
    #[test]
    fn preview_text_collapses_and_truncates() {
        assert_eq!(preview_text("  git   stash \n pop  ", 220), "git stash pop");
        assert_eq!(preview_text("", 220), "");

        let long = "word ".repeat(400);
        let preview = preview_text(&long, 10);
        assert_eq!(preview.chars().count(), 10);
        assert!(preview.ends_with('\u{2026}'));
        assert!(preview.starts_with("word word"));

        // Multi-byte characters are counted as characters.
        let unicode = "\u{00e9}".repeat(50);
        assert_eq!(preview_text(&unicode, 10).chars().count(), 10);
        assert_eq!(preview_text(&unicode, 100), unicode);

        // The cached preview is what the card renders.
        let app = test_app(
            "preview-cache",
            vec![Snippet {
                id: 1,
                title: "T".into(),
                description: String::new(),
                category: "Git".into(),
                body: "  first    line\nsecond line  ".into(),
                protection: None,
            }],
            vec!["Git".into()],
        );
        assert_eq!(app.derived[0].preview, "first line second line");
        assert_eq!(app.derived[0].body_lower, "  first    line\nsecond line  ");
    }

    /// A single gigantic token (no spaces) must be clipped to the preview width, not
    /// copied in full — the early-exit savings only apply to white-space-separated bodies.
    #[test]
    fn preview_text_clips_a_single_gigantic_token() {
        let blob = "A".repeat(1_000_000);
        let preview = preview_text(&blob, PREVIEW_CHARS);
        assert_eq!(preview.chars().count(), PREVIEW_CHARS);
        assert!(preview.ends_with('\u{2026}'));
        assert!(preview.starts_with('A'));

        // A huge token after a normal word stops the collapse at the boundary too.
        let preview = preview_text(&format!("git {blob}"), PREVIEW_CHARS);
        assert_eq!(preview.chars().count(), PREVIEW_CHARS);
        assert!(preview.ends_with('\u{2026}'));
    }

    #[test]
    fn sanitize_categories_drops_reserved_and_normalizes() {
        // "all" is the exact collision CORR-001 was meant to eliminate: without
        // sanitization it becomes a dropdown entry indistinguishable from the "All" filter.
        let raw = vec![
            "all".to_string(),
            "  GIT ".to_string(),
            "git".to_string(),
            "".to_string(),
            "Prompt".to_string(),
        ];
        let clean = storage::sanitize_categories(&raw);
        assert_eq!(clean, vec!["Git".to_string(), "Prompt".to_string()]);
        assert!(!clean.iter().any(|c| c.eq_ignore_ascii_case("all")));
        assert!(!clean.iter().any(|c| c.is_empty()));
    }

    #[test]
    fn next_snippet_id_never_wraps_to_zero() {
        assert_eq!(next_snippet_id(&[]), 1);
        assert_eq!(next_snippet_id(&[snippet(1, "Git")]), 2);
        assert_eq!(next_snippet_id(&[snippet(5, "Git")]), 6);

        // A hand-edited `id == u64::MAX` must not wrap to 0 (which would collide): scan
        // from 1 upward for the first id not present in the library.
        let saturated = vec![snippet(u64::MAX, "Git"), snippet(2, "Git")];
        assert_eq!(next_snippet_id(&saturated), 1);
        assert_eq!(next_free_id_from_1(&saturated), 1);
    }

    /// Deleting a snippet by id removes every snippet bearing that id, so duplicate ids
    /// loaded from hand-edited JSON must be reassigned at load — otherwise one Delete
    /// clears all copies.
    #[test]
    fn dedup_snippet_ids_keeps_the_first_and_reassigns_duplicates() {
        let mut lib = vec![
            snippet(1, "Git"),
            snippet(1, "Git"),
            snippet(2, "Prompt"),
            snippet(2, "Prompt"),
        ];
        dedup_snippet_ids(&mut lib);
        assert_eq!(lib[0].id, 1, "first occurrence of 1 is kept");
        assert_eq!(lib[2].id, 2, "first occurrence of 2 is kept");
        let ids: Vec<u64> = lib.iter().map(|s| s.id).collect();
        let mut uniq = ids.clone();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), lib.len(), "every id must stay unique");
        assert_eq!(
            uniq,
            vec![1, 2, 3, 4],
            "duplicates get fresh ids from the sequence"
        );
    }

    #[test]
    fn dedup_snippet_ids_handles_a_saturated_id_space_without_wrapping() {
        let mut lib = vec![snippet(u64::MAX, "Git"), snippet(u64::MAX, "Git")];
        dedup_snippet_ids(&mut lib);
        assert_eq!(lib[0].id, u64::MAX);
        assert_eq!(lib[1].id, 1, "must not wrap to 0 on a saturated id space");
    }

    /// The editor Save outcome, applied to a real app, adds the snippet, registers the
    /// category, and persists the library to disk.
    #[test]
    fn apply_save_adds_a_new_snippet_and_persists() {
        let mut app = test_app("apply-save-add", vec![], vec!["Git".into()]);
        let mut ed = Editor::blank(&app.categories);
        ed.title = "New prompt".into();
        ed.category = "Git".into();
        ed.body = "some body".into();
        app.apply_save(ed);

        assert_eq!(ids(&app), vec![1]);
        assert_eq!(app.snippets[0].title, "New prompt");
        assert_eq!(app.snippets[0].body, "some body");
        assert!(app.save_error.is_empty());
        match app.store.load_snippets() {
            storage::Load::Loaded(snips) => {
                assert_eq!(snips.len(), 1);
                assert_eq!(snips[0].title, "New prompt");
            }
            _ => panic!("saved library should load back"),
        }
    }

    #[test]
    fn apply_save_updates_an_existing_snippet() {
        let mut app = test_app(
            "apply-save-update",
            vec![snippet(1, "Git")],
            vec!["Git".into()],
        );
        let mut ed = Editor::from_snippet(&app.snippets[0], &app.categories);
        ed.title = "Renamed".into();
        ed.body = "new body".into();
        ed.category = "Prompt".into();
        app.apply_save(ed);

        assert_eq!(ids(&app), vec![1], "editing must not change the id");
        assert_eq!(app.snippets[0].title, "Renamed");
        assert_eq!(app.snippets[0].body, "new body");
        assert_eq!(app.snippets[0].category, "Prompt");
        assert!(app.categories.contains(&"Prompt".to_string()));
    }

    #[test]
    fn apply_add_category_registers_a_valid_category() {
        let mut app = test_app("apply-add-cat-valid", vec![], vec!["Git".into()]);
        let ed = Editor::blank(&app.categories);
        let ed = app.apply_add_category("Docker".into(), ed);
        assert!(!ed.adding_category);
        assert_eq!(ed.category, "Docker");
        assert!(ed.category_error.is_none());
        assert!(app.categories.contains(&"Docker".to_string()));
    }

    /// New snippets minted after a hand-edited `id == u64::MAX` saturates the sequential
    /// id space must never wrap to 0 or collide with an existing id.
    #[test]
    fn apply_save_mints_unique_ids_across_a_saturated_library() {
        let mut app = test_app(
            "apply-save-saturated",
            vec![snippet(u64::MAX, "Git"), snippet(2, "Git")],
            vec!["Git".into()],
        );
        // next_id is derived at load: the first free id is 1 (the library has MAX and 2).
        assert_eq!(app.next_id, 1);

        let mut ed = Editor::blank(&app.categories);
        ed.title = "First".into();
        ed.body = "b".into();
        app.apply_save(ed);
        assert_eq!(app.snippets[2].id, 1);

        let mut ed = Editor::blank(&app.categories);
        ed.title = "Second".into();
        ed.body = "b".into();
        app.apply_save(ed);
        // The advanced cursor is the next free id (3), not 2 — which is already in the
        // library, so a naive `cursor + 1` would collide.
        assert_eq!(app.snippets[3].id, 3);

        let mut ids: Vec<u64> = app.snippets.iter().map(|s| s.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), app.snippets.len(), "no id collisions");
    }

    /// The inline "Add new category" form must not silently swallow a reserved name: it
    /// keeps the form open and explains why, mirroring the top bar's error.
    #[test]
    fn apply_add_category_rejects_reserved_names_with_an_error() {
        let mut app = test_app("apply-add-cat-all", vec![], vec!["Git".into()]);
        let ed = Editor::blank(&app.categories);
        let ed = app.apply_add_category("all".into(), ed);
        assert!(ed.adding_category, "the form must stay open");
        assert_eq!(
            ed.category_error.as_deref(),
            Some("\"All\" is reserved and can't be used as a category")
        );
        assert!(!app.categories.iter().any(|c| c.eq_ignore_ascii_case("all")));

        // A blank name is rejected too, with its own message.
        let ed = app.apply_add_category("   ".into(), ed);
        assert!(ed.adding_category);
        assert_eq!(
            ed.category_error.as_deref(),
            Some("Category can't be blank")
        );
    }

    #[test]
    fn add_category_normalizes_and_dedups() {
        let mut app = test_app("add-category", vec![], vec!["Git".into(), "Prompt".into()]);
        assert_eq!(app.add_category("  git "), "Git"); // existing, case-insensitive
        assert_eq!(app.add_category("werner"), "Werner"); // new
        assert_eq!(app.add_category("Werner"), "Werner"); // duplicate
        assert!(app.categories.contains(&"Werner".to_string()));
        assert_eq!(app.categories.len(), 3);

        assert_eq!(app.add_category("all"), "");
        assert_eq!(app.add_category("All"), "");
        assert_eq!(app.add_category("ALL"), "");
        assert!(!app.categories.iter().any(|c| c.eq_ignore_ascii_case("all")));
        assert_eq!(app.categories.len(), 3);
    }

    #[test]
    fn uncategorized_fallback_is_registered_in_categories() {
        let mut app = test_app("uncategorized", vec![], vec![]);
        // Mirrors the Save-path category resolution in `update()`: a blank
        // `ed.category` (reachable via `Editor::blank` when `categories` is
        // empty) must fall back to "Uncategorized" AND register it.
        let ed_category = "";
        let category = {
            let canonical = app.add_category(ed_category);
            if canonical.is_empty() {
                app.add_category("Uncategorized")
            } else {
                canonical
            }
        };
        assert_eq!(category, "Uncategorized");
        assert!(app.categories.contains(&"Uncategorized".to_string()));
    }

    #[test]
    fn category_error_clears_when_input_changes() {
        let mut app = test_app("category-error-clears", vec![], vec!["Git".into()]);
        app.adding_header_category = true;
        app.new_header_category = "al".into();
        app.category_error = Some("\"All\" is reserved and can't be used as a category".into());

        let previous = app.new_header_category.clone();
        app.new_header_category.push('l');
        app.clear_category_error_on_input_change(&previous);
        assert!(app.category_error.is_none());
    }

    #[test]
    fn category_error_lingers_when_input_unchanged() {
        let mut app = test_app("category-error-lingers", vec![], vec!["Git".into()]);
        app.adding_header_category = true;
        app.new_header_category = "all".into();
        app.category_error = Some("\"All\" is reserved and can't be used as a category".into());

        let previous = app.new_header_category.clone();
        app.clear_category_error_on_input_change(&previous);
        assert!(app.category_error.is_some());
    }

    /// Regression test for the drag-and-drop hit-testing bug.
    ///
    /// Rects harvested from inside a `ScrollArea` are already absolute screen
    /// coordinates with the scroll offset applied. The drag code used to translate them
    /// again by `inner_rect.min - state.offset`, so every gap the drop logic compared the
    /// cursor against sat one top-bar-height too low — and drifted further with every
    /// pixel scrolled. This pins the coordinate space in both scroll positions.
    #[test]
    fn scroll_area_card_rects_are_already_in_screen_space() {
        let spacing = 12.0_f32;
        let top_space = 4.0_f32;
        let margin_x = 18.0_f32;

        for scroll_offset in [0.0_f32, 150.0_f32] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::pos2(0.0, 0.0),
                    egui::vec2(1000.0, 400.0),
                )),
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                // A top panel makes the CentralPanel start well below y = 0, which is
                // exactly what the bogus translation was silently adding back in.
                egui::TopBottomPanel::top("top_probe").show(ctx, |ui| {
                    ui.add_space(6.0);
                    ui.heading("CopyIt");
                    ui.add_space(6.0);
                });
                egui::CentralPanel::default().show(ctx, |ui| {
                    let scroll = egui::ScrollArea::vertical()
                        .auto_shrink([false; 2])
                        .vertical_scroll_offset(scroll_offset)
                        .show(ui, |ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(0.0, 0.0);
                            ui.add_space(top_space);
                            egui::Frame::none()
                                .inner_margin(egui::Margin::symmetric(margin_x, 0.0))
                                .show(ui, |ui| {
                                    let mut rects = Vec::new();
                                    for _ in 0..6 {
                                        let resp = egui::Frame::group(ui.style())
                                            .inner_margin(egui::Margin::same(10.0))
                                            .show(ui, |ui| {
                                                ui.set_width(300.0);
                                                ui.set_height(168.0);
                                            });
                                        rects.push(resp.response.rect);
                                        ui.add_space(spacing);
                                    }
                                    rects
                                })
                                .inner
                        });

                    let rects = &scroll.inner;
                    assert_eq!(scroll.state.offset.y, scroll_offset);

                    // The untranslated rect already accounts for the panel origin, the
                    // frame margins, and the scroll offset.
                    let expected_first = egui::pos2(
                        scroll.inner_rect.min.x + margin_x,
                        scroll.inner_rect.min.y + top_space - scroll_offset,
                    );
                    assert!(
                        rects[0].min.distance(expected_first) < 0.1,
                        "offset {scroll_offset}: first card at {:?}, expected {expected_first:?}",
                        rects[0].min,
                    );
                    // Applying the old translation would have moved the cards away from
                    // where they are actually painted.
                    let stale_shift = (scroll.inner_rect.min - scroll.state.offset).to_vec2();
                    assert!(
                        stale_shift.length() > 1.0,
                        "the scenario must be one where the old translation was non-trivial"
                    );
                    assert!(
                        rects[0].translate(stale_shift).min.distance(expected_first) > 1.0,
                        "offset {scroll_offset}: translating again must be wrong"
                    );

                    // A pointer parked in the gap between cards 1 and 2 must select gap 2.
                    let cols = 1;
                    let pointer = egui::pos2(
                        rects[0].center().x,
                        (rects[1].bottom() + rects[2].top()) * 0.5,
                    );
                    assert_eq!(
                        nearest_gap(pointer, rects, cols, spacing, 320.0),
                        2,
                        "offset {scroll_offset}: drop target must match the cursor"
                    );

                    // With the old translation the insertion line was always painted
                    // `stale_shift` away from the gap it claimed to mark. Once that shift
                    // exceeds half a row's pitch — which happens as soon as the grid is
                    // scrolled — the *chosen drop slot* moves too, and the card lands in
                    // the wrong place.
                    let shifted: Vec<egui::Rect> =
                        rects.iter().map(|r| r.translate(stale_shift)).collect();
                    let row_pitch = rects[1].top() - rects[0].top();
                    let stale_gap = nearest_gap(pointer, &shifted, cols, spacing, 320.0);
                    if stale_shift.y.abs() > row_pitch * 0.5 {
                        assert_ne!(
                            stale_gap, 2,
                            "offset {scroll_offset}: the old translation must land on the wrong gap"
                        );
                    }
                });
            });
        }
    }

    #[test]
    fn reorder_moves_the_dragged_card_within_the_full_list() {
        let mut app = test_app(
            "reorder-all",
            vec![
                snippet(1, "Git"),
                snippet(2, "Git"),
                snippet(3, "Git"),
                snippet(4, "Git"),
            ],
            vec!["Git".into()],
        );
        let filtered: Vec<usize> = (0..4).collect();

        // Drop the first card into the gap between cards 2 and 3.
        app.reorder(1, 2, &filtered);
        assert_eq!(ids(&app), vec![2, 1, 3, 4]);

        // Drop it past the end.
        app.reorder(1, 4, &filtered);
        assert_eq!(ids(&app), vec![2, 3, 4, 1]);

        // Drop it back at the front.
        app.reorder(1, 0, &filtered);
        assert_eq!(ids(&app), vec![1, 2, 3, 4]);

        // A gap adjacent to the dragged card itself is a no-op, not an off-by-one.
        app.reorder(2, 1, &filtered);
        assert_eq!(ids(&app), vec![1, 2, 3, 4]);
        app.reorder(2, 2, &filtered);
        assert_eq!(ids(&app), vec![1, 2, 3, 4]);
    }

    #[test]
    fn reorder_respects_a_filtered_view_of_the_library() {
        // Visible cards are ids 1, 3, 5 (indices 0, 2, 4 of the full list).
        let mut app = test_app(
            "reorder-filtered",
            vec![
                snippet(1, "Git"),
                snippet(2, "Prompt"),
                snippet(3, "Git"),
                snippet(4, "Prompt"),
                snippet(5, "Git"),
            ],
            vec!["Git".into(), "Prompt".into()],
        );
        let filtered = vec![0usize, 2, 4];

        // Drag the first visible card (id 1) into the last visible gap.
        app.reorder(1, 3, &filtered);
        assert_eq!(ids(&app), vec![2, 3, 4, 5, 1]);
        // Hidden snippets keep their relative position to their visible neighbours.
        let visible: Vec<u64> = app
            .snippets
            .iter()
            .filter(|s| s.category == "Git")
            .map(|s| s.id)
            .collect();
        assert_eq!(visible, vec![3, 5, 1]);
    }

    /// A drag holds only the snippet id, so a library that changed mid-drag can't make the
    /// drop move the wrong card — or panic on an out-of-bounds `Vec::remove`.
    #[test]
    fn reorder_ignores_a_snippet_that_disappeared_mid_drag() {
        let mut app = test_app(
            "reorder-missing",
            vec![snippet(1, "Git"), snippet(2, "Git")],
            vec!["Git".into()],
        );
        app.reorder(99, 0, &[0, 1]);
        assert_eq!(ids(&app), vec![1, 2]);

        // An empty filtered view has no gaps to drop into either.
        app.reorder(1, 0, &[]);
        assert_eq!(ids(&app), vec![1, 2]);
    }

    /// A successful config write (switching themes, say) must not retire a banner that is
    /// still reporting an unsaved snippet library.
    #[test]
    fn a_successful_save_only_clears_its_own_error() {
        let mut app = test_app(
            "save-error-scope",
            vec![snippet(1, "Git")],
            vec!["Git".into()],
        );

        app.save_error
            .push(format!("{SNIPPETS_SAVE_ERROR}: disk full"));
        let _ = app.save_config();
        assert!(
            app.save_error
                .iter()
                .any(|e| e == "Couldn't save snippets: disk full"),
            "a config write must not hide a snippet-save failure"
        );

        app.save_snippets();
        assert!(
            app.save_error.is_empty(),
            "the snippet save clears its own error"
        );

        // Startup notices about recovered data files survive until dismissed.
        app.save_error
            .push("snippets.json couldn't be read".to_string());
        app.save_snippets();
        let _ = app.save_config();
        assert!(!app.save_error.is_empty());
    }

    /// Saves must be crash-safe: a failed write leaves the previous file intact.
    #[test]
    fn saving_replaces_the_library_atomically() {
        let mut app = test_app(
            "atomic-save",
            vec![snippet(1, "Git"), snippet(2, "Git")],
            vec!["Git".into()],
        );
        app.save_snippets();
        assert!(app.save_error.is_empty());

        let dir = app.store.snippets_path.parent().unwrap().to_path_buf();
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );

        match app.store.load_snippets() {
            storage::Load::Loaded(snippets) => {
                assert_eq!(
                    snippets.iter().map(|s| s.id).collect::<Vec<_>>(),
                    vec![1, 2]
                );
            }
            _ => panic!("saved library should load back"),
        }
    }

    /// Regression test: a very long snippet body must not make the editor
    /// window grow past the screen. Only the Content area should scroll.
    #[test]
    fn editor_window_height_is_clamped_for_long_content() {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            )),
            ..Default::default()
        };

        let mut title = String::from("Long snippet");
        let mut category = String::from("Git");
        let mut body: String = (0..500)
            .map(|i| {
                format!("Line {i}: Lorem ipsum dolor sit amet, consectetur adipiscing elit.\n")
            })
            .collect();

        let _ = ctx.run(input, |ctx| {
            egui::CentralPanel::default().show(ctx, |_ui| {
                let screen_height = ctx.screen_rect().height();
                let max_window_height = screen_height * 0.85;
                let reserved_for_fixed = 170.0;
                let max_content_height = (max_window_height - reserved_for_fixed).max(120.0);

                let resp = egui::Window::new("New snippet")
                    .collapsible(false)
                    .resizable(true)
                    .default_width(540.0)
                    .max_height(max_window_height)
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label("Title");
                                ui.add(egui::TextEdit::singleline(&mut title).desired_width(280.0));
                            });

                            ui.add_space(12.0);

                            ui.vertical(|ui| {
                                ui.label("Category");
                                let mut selected = category.clone();
                                egui::ComboBox::from_id_source("cat_select_test")
                                    .width(180.0)
                                    .selected_text(category.clone())
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut selected,
                                            "Git".to_string(),
                                            "Git",
                                        );
                                    });
                                category = selected;
                            });
                        });
                        ui.add_space(6.0);

                        ui.label("Content");
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, true])
                            .max_height(max_content_height)
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut body)
                                        .desired_width(f32::INFINITY)
                                        .desired_rows(12)
                                        .font(egui::TextStyle::Monospace),
                                );
                            });
                        ui.add_space(10.0);

                        ui.horizontal(|ui| {
                            let _ = ui.button("Save");
                            let _ = ui.button("Cancel");
                        });
                    });

                let rect = resp.unwrap().response.rect;
                assert!(
                    rect.height() <= max_window_height + 1.0,
                    "editor window height {} should not exceed max {}",
                    rect.height(),
                    max_window_height
                );
                assert!(
                    rect.bottom() <= screen_height + 1.0,
                    "editor window bottom {} should not exceed screen height {}",
                    rect.bottom(),
                    screen_height
                );
            });
        });
    }

    // ---- Vault / protected-snippet tests ----
    //
    // Renamed import so the Engine trait methods (encode/decode) are reachable when
    // a test needs to tamper with a ciphertext's bytes.
    use base64::Engine as _;

    /// Builds an app with one REAL protected snippet: the vault password is `pw`,
    /// `body` is encrypted under the derived key at setup, and the vault metadata is
    /// installed in memory (the app itself still starts locked — tests unlock it
    /// explicitly). The on-disk `config.json` has no vault section (a fresh library),
    /// matching a first-protect scenario.
    fn protected_test_app(name: &str, body: &str) -> (CopyIt, VaultMeta, [u8; 32]) {
        let (meta, key) = vault::create_vault("password1").unwrap();
        let protection = vault::encrypt_body(&key, body).unwrap();
        let mut app = test_app(
            name,
            vec![Snippet {
                id: 1,
                title: "Secret".into(),
                description: String::new(),
                category: "Git".into(),
                body: String::new(),
                protection: Some(protection),
            }],
            vec!["Git".into()],
        );
        app.vault_meta = Some(meta.clone());
        (app, meta, key)
    }

    /// Installs a deterministic `SimClipboard` backend into the app and returns its shared
    /// observer handle so tests can assert/control clipboard contents without touching the
    /// real system clipboard.
    #[allow(dead_code)] // test-support helper; some test builds don't call it
    fn with_sim_clipboard(app: &mut CopyIt) -> SimHandle {
        let (backend, handle) = SimClipboard::new();
        app.clipboard = Box::new(backend);
        handle
    }

    fn input_frame() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(400.0, 300.0),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn search_never_matches_protected_bodies_but_matches_title_and_category() {
        let mut app = test_app(
            "search-protected",
            vec![
                snippet(1, "Git"),
                Snippet {
                    id: 2,
                    title: "AWS prod key".into(),
                    description: String::new(),
                    category: "Secrets".into(),
                    body: String::new(),
                    protection: Some(Protection {
                        hint: "ghp_x".into(),
                        nonce: "n".into(),
                        ciphertext: "c".into(),
                    }),
                },
            ],
            vec!["Git".into(), "Secrets".into()],
        );

        // The hint is cleartext metadata, not searchable text.
        app.search = "ghp_x".into();
        assert_eq!(
            app.take_filtered(),
            Vec::<usize>::new(),
            "hint must never enter search"
        );
        app.restore_filtered(Vec::new());
        // Title and category stay searchable.
        app.search = "AWS".into();
        assert_eq!(app.take_filtered(), vec![1], "title still matches");
        app.restore_filtered(vec![1]);
        app.search = "Secrets".into();
        assert_eq!(app.take_filtered(), vec![1], "category still matches");
        app.restore_filtered(vec![1]);
    }

    #[test]
    fn masked_preview_follows_the_hint_rule_for_protected_cards() {
        let app = test_app(
            "masked-preview",
            vec![
                protected_snippet(1, "Git", "ghp_x"),
                protected_snippet(2, "Git", ""),
            ],
            vec!["Git".into()],
        );
        assert_eq!(
            app.derived[0].preview,
            "ghp_x\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"
        );
        assert_eq!(
            app.derived[1].preview,
            "\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}\u{2022}"
        );
        // Protected bodies are never indexed, whatever the stored hint is.
        assert_eq!(app.derived[0].body_lower, "");
        assert_eq!(app.derived[1].body_lower, "");
    }

    #[test]
    fn protected_cards_stay_masked_while_unlocked() {
        let (mut app, _, key) = protected_test_app("stay-masked", "a long secret body");
        assert!(app.vault.is_locked());
        assert_eq!(app.derived[0].body_lower, "");
        assert_eq!(app.derived[0].preview, vault::masked_preview("a lon"));
        app.vault.unlock_with_key(key);
        assert!(app.vault.is_unlocked());
        // Unlocking skips prompts; it must not change what the grid renders.
        assert_eq!(app.derived[0].body_lower, "");
        assert_eq!(app.derived[0].preview, vault::masked_preview("a lon"));
    }

    #[test]
    fn locked_copy_and_edit_prompt_instead_of_acting() {
        let (mut app, _, _) = protected_test_app("locked-gate", "a long secret body");
        assert!(app.vault.is_locked());
        let ctx = egui::Context::default();

        let _ = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        assert!(
            app.vault_prompt.is_some(),
            "copying a protected card while locked opens the unlock prompt"
        );
        let prompt = app.vault_prompt.as_ref().unwrap();
        assert!(matches!(prompt.mode, VaultPromptMode::Unlock));
        assert!(matches!(prompt.pending, Some(PendingVaultAction::Copy(1))));
        assert!(app.copied.is_none(), "nothing may be copied while locked");
        app.vault_prompt = None;

        let _ = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Edit(1), ctx, 0.0);
        });
        assert!(
            app.vault_prompt.is_some(),
            "editing a protected card while locked opens the unlock prompt"
        );
        assert!(matches!(
            app.vault_prompt.as_ref().unwrap().pending,
            Some(PendingVaultAction::Edit(1))
        ));
        assert!(
            app.editor.is_none(),
            "the editor must not open while locked"
        );
    }

    #[test]
    fn unlocked_copy_places_plaintext_on_the_clipboard() {
        let (mut app, _, key) = protected_test_app("unlocked-copy", "super secret value");
        let handle = with_sim_clipboard(&mut app);
        app.vault.unlock_with_key(key);
        let ctx = egui::Context::default();
        let output = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        // In tests every copy routes through the deterministic backend, so observe the
        // placed text via the shared handle rather than egui's `copied_text`.
        assert_eq!(handle.text(), "super secret value");
        assert_eq!(app.copied, Some((1, 0.0)));
        assert!(app.vault_prompt.is_none());
        let _ = output;
    }

    #[test]
    fn unlocked_edit_opens_with_the_decrypted_body() {
        let (mut app, _, key) = protected_test_app("unlocked-edit", "secret edit body");
        app.vault.unlock_with_key(key);
        let ctx = egui::Context::default();
        app.dispatch_action(Action::Edit(1), &ctx, 0.0);
        let ed = app.editor.as_ref().expect("editor opens");
        assert_eq!(ed.id, Some(1));
        assert_eq!(ed.body, "secret edit body");
        assert!(ed.protect, "the checkbox reflects the card's protection");
    }

    #[test]
    fn wrong_password_changes_nothing() {
        let (mut app, _, _) = protected_test_app("wrong-pw", "a long secret body");
        let ctx = egui::Context::default();
        let mut prompt = VaultPrompt::unlock_for(PendingVaultAction::Copy(1));
        prompt.password = "wrong".into();
        let kept = app
            .handle_vault_prompt(prompt, &ctx, 0.0)
            .expect("modal stays open (busy) on submit");
        // KDF is now off the UI thread: the prompt stays open with no inline error
        // until the worker finishes. In tests the worker runs immediately.
        assert!(kept.error.is_none(), "busy: no error yet");
        app.vault_prompt = Some(kept);
        app.poll_vault_work(&ctx, 0.0);
        let kept = app
            .vault_prompt
            .as_ref()
            .expect("modal stays open on a wrong password");
        assert_eq!(kept.error.as_deref(), Some("Wrong password. Try again."));
        assert!(app.vault.is_locked(), "wrong password must not unlock");
        assert!(
            matches!(kept.pending, Some(PendingVaultAction::Copy(1))),
            "the pending action survives the failed attempt"
        );
        assert!(app.copied.is_none());
    }

    #[test]
    fn aead_failure_with_valid_canary_shows_banner_and_leaves_file_untouched() {
        let (mut app, _, key) = protected_test_app("aead-fail", "a long secret body");
        app.vault.unlock_with_key(key);
        // Tamper the card's ciphertext (the canary stays valid, so the vault unlocks).
        let protection = app.snippets[0].protection.as_mut().unwrap();
        let mut bytes = base64::engine::general_purpose::STANDARD
            .decode(&protection.ciphertext)
            .unwrap();
        bytes[0] ^= 0xff;
        protection.ciphertext = base64::engine::general_purpose::STANDARD.encode(&bytes);

        let db = crate::sqlite::db_path_for(app.store.snippets_path.parent().unwrap());
        let file_before = std::fs::read(&db).unwrap();
        let ctx = egui::Context::default();
        let output = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        assert_eq!(
            output.platform_output.copied_text, "",
            "a failed decrypt must not copy anything"
        );
        assert!(app.copied.is_none());
        let banner = app.save_error.join("\n");
        assert!(banner.contains("Secret"), "banner names the card: {banner}");
        assert!(banner.contains("can't be decrypted"));
        assert_eq!(
            std::fs::read(&db).unwrap(),
            file_before,
            "the failed decrypt must leave the file untouched"
        );
    }

    #[test]
    fn protect_stores_ciphertext_and_censors_the_card() {
        let (meta, key) = vault::create_vault("password1").unwrap();
        let mut app = test_app("protect-save", vec![], vec!["Git".into()]);
        app.vault_meta = Some(meta);
        app.vault.unlock_with_key(key);
        let mut ed = Editor::blank(&app.categories);
        ed.title = "Secret".into();
        ed.body = "a secret body long enough".into();
        ed.protect = true;
        app.apply_save(ed);

        assert_eq!(app.snippets.len(), 1);
        let s = &app.snippets[0];
        assert!(s.protection.is_some());
        assert!(s.body.is_empty(), "the plaintext body is empty on disk");
        assert_eq!(s.protection.as_ref().unwrap().hint, "a sec");
        // The card is censored.
        assert_eq!(app.derived[0].body_lower, "");
        assert_eq!(app.derived[0].preview, vault::masked_preview("a sec"));
        // On disk: ciphertext only, no plaintext.
        let db = crate::sqlite::db_path_for(app.store.snippets_path.parent().unwrap());
        let raw_bytes = std::fs::read(&db).unwrap();
        let raw = String::from_utf8_lossy(&raw_bytes);
        assert!(!raw.contains("a secret body long enough"), "secret on disk");
        // Round-trips through the store.
        match app.store.load_snippets() {
            storage::Load::Loaded(snips) => {
                assert!(snips[0].protection.is_some());
                assert!(snips[0].body.is_empty());
            }
            _ => panic!("saved library should load back"),
        }
    }

    #[test]
    fn unprotect_restores_plaintext() {
        let (mut app, _, key) = protected_test_app("unprotect", "a secret body long enough");
        app.vault.unlock_with_key(key);
        let mut ed = Editor::from_snippet(&app.snippets[0], &app.categories);
        assert!(
            ed.protect,
            "the checkbox starts checked on a protected card"
        );
        ed.protect = false;
        ed.body = "now plaintext".into();
        app.apply_save(ed);

        assert!(app.snippets[0].protection.is_none());
        assert_eq!(app.snippets[0].body, "now plaintext");
        assert_eq!(app.derived[0].body_lower, "now plaintext");
        // On disk: the body is restored as plaintext and the vault is dropped.
        match app.store.load_snippets() {
            storage::Load::Loaded(snips) => {
                assert!(snips[0].protection.is_none());
                assert_eq!(snips[0].body, "now plaintext");
            }
            _ => panic!("saved library should load back"),
        }
    }

    #[test]
    fn first_protect_creates_the_config_vault() {
        let mut app = test_app("first-protect", vec![], vec!["Git".into()]);
        assert!(app.vault_meta.is_none());

        let mut ed = Editor::blank(&app.categories);
        ed.title = "Secret".into();
        ed.body = "a secret body long enough".into();
        ed.protect = true;

        // Saving with protect on and no vault routes to the create-vault prompt
        // BEFORE anything is persisted.
        app.handle_editor_save(ed);
        let prompt = app.vault_prompt.take().expect("create prompt opens");
        assert!(matches!(prompt.mode, VaultPromptMode::Create));
        assert!(matches!(
            prompt.pending,
            Some(PendingVaultAction::ProtectSave(_))
        ));
        assert!(
            app.snippets.is_empty(),
            "nothing saved before the vault exists"
        );

        // Password too short: inline error, no vault, nothing persisted.
        let mut prompt = prompt;
        prompt.password = "short".into();
        prompt.confirm = "short".into();
        let ctx = egui::Context::default();
        let kept = app
            .handle_vault_prompt(prompt, &ctx, 0.0)
            .expect("a short password keeps the modal open");
        assert!(kept
            .error
            .as_ref()
            .unwrap()
            .contains("at least 8 characters"));
        assert!(app.vault_meta.is_none());
        assert!(app.snippets.is_empty());

        // Mismatched confirmation: inline error, no vault, nothing persisted.
        let mut prompt = kept;
        prompt.password = "password1".into();
        prompt.confirm = "different".into();
        let kept = app
            .handle_vault_prompt(prompt, &ctx, 0.0)
            .expect("a mismatch keeps the modal open");
        assert_eq!(kept.error.as_deref(), Some("Passwords don't match"));
        assert!(app.vault_meta.is_none());
        assert!(app.snippets.is_empty());

        // Matching passwords: vault created and persisted, the pending save runs.
        let mut prompt = kept;
        prompt.password = "password1".into();
        prompt.confirm = "password1".into();
        prompt.error = None;
        let kept = app
            .handle_vault_prompt(prompt, &ctx, 0.0)
            .expect("busy after submit");
        assert!(kept.error.is_none());
        app.vault_prompt = Some(kept);
        app.poll_vault_work(&ctx, 0.0);
        assert!(
            app.vault_prompt.is_none(),
            "modal closes on success after poll"
        );
        assert!(app.vault.is_unlocked());
        assert!(app.vault_meta.is_some());
        assert_eq!(app.snippets.len(), 1);
        assert!(app.snippets[0].protection.is_some());
        assert!(app.snippets[0].body.is_empty());

        // `config.json` now carries the vault section.
        match app.store.load_config() {
            storage::Load::Loaded(config) => {
                assert!(config.vault.is_some(), "first protect persists the vault");
            }
            _ => panic!("config should load"),
        }
    }

    #[test]
    fn lock_relocks_and_drops_the_key() {
        let (mut app, _, key) = protected_test_app("lock-relock", "a long secret body");
        app.vault.unlock_with_key(key);
        assert!(app.vault.is_unlocked());
        app.vault.lock();
        assert!(app.vault.is_locked());
        assert!(app.vault.key().is_none());
        // After locking, protected actions prompt again.
        app.dispatch_action(Action::Copy(1), &egui::Context::default(), 0.0);
        assert!(app.vault_prompt.is_some());
    }

    #[test]
    fn blocked_startup_never_creates_a_database_or_renames_corrupt_input() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        std::fs::write(&store.snippets_path, b"invalid legacy data").unwrap();
        let ctx = egui::Context::default();
        let mut app = CopyIt::from_store(store.clone(), &ctx);
        assert!(app
            .startup_error
            .as_ref()
            .unwrap()
            .contains("snippets.json"));
        assert!(app.snippets.is_empty());
        assert!(app.save_config().is_err());
        app.save_snippets();
        assert!(!store.db_path().exists());
        assert_eq!(
            std::fs::read(store.snippets_path).unwrap(),
            b"invalid legacy data"
        );
    }

    fn fail_settings_write(app: &CopyIt) {
        let conn = rusqlite::Connection::open(app.store.db_path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER reject_settings BEFORE DELETE ON categories
            BEGIN SELECT RAISE(ABORT, 'simulated failed settings write'); END;",
        )
        .unwrap();
    }

    // ===== Workstream 2: settings persistence failures are non-silent =====

    /// A failed settings write must produce a visible warning (the in-memory change
    /// stays active but is not durable), never a silent discard.
    #[test]
    fn config_save_failures_are_surfaced_not_swallowed() {
        let mut app = test_app(
            "config-failure-visible",
            vec![snippet(1, "Git")],
            vec!["Git".into()],
        );
        fail_settings_write(&app);

        app.theme_raw = None;
        app.theme = Theme::Nord;
        let _ = app.save_config();
        assert!(
            app.save_error
                .iter()
                .any(|m| m.starts_with(CONFIG_SAVE_ERROR)),
            "a failed theme write must be surfaced"
        );

        let canonical = app.add_category("prompt");
        assert_eq!(canonical, "Prompt");
        assert!(
            app.save_error
                .iter()
                .any(|m| m.starts_with(CONFIG_SAVE_ERROR)),
            "a failed category write must be surfaced"
        );
    }

    /// Repeated failures must not grow duplicate copies of the same warning in the
    /// banner: every refused save re-raises its error, but identical text is deduped.
    #[test]
    fn repeated_save_failures_dont_duplicate_banner_entries() {
        let mut app = test_app("banner-dedup", vec![snippet(1, "Git")], vec!["Git".into()]);
        // Simulate removal of the active DB after startup; saves must not recreate it.
        std::fs::remove_file(app.store.db_path()).unwrap();
        for _ in 0..3 {
            app.save_snippets();
            let _ = app.save_config();
        }
        let snips = app
            .save_error
            .iter()
            .filter(|m| m.starts_with(SNIPPETS_SAVE_ERROR))
            .count();
        let cfg = app
            .save_error
            .iter()
            .filter(|m| m.starts_with(CONFIG_SAVE_ERROR))
            .count();
        assert_eq!(snips, 1, "snippets refusal shown once, got {snips}");
        assert_eq!(cfg, 1, "config refusal shown once, got {cfg}");
    }

    /// A later successful save retires only its own class of error: a successful config
    /// write must not clear snippet-save errors or recovery notices.
    #[test]
    fn successful_config_save_retires_only_its_own_error() {
        let mut app = test_app(
            "retire-config-only",
            vec![snippet(1, "Git")],
            vec!["Git".into()],
        );
        app.save_error
            .push(format!("{CONFIG_SAVE_ERROR}: disk full"));
        app.save_error
            .push(format!("{SNIPPETS_SAVE_ERROR}: disk full"));
        app.save_error
            .push("snippets.json couldn't be read (recovered)".to_string());

        let _ = app.save_config();
        assert!(
            !app.save_error
                .iter()
                .any(|m| m.starts_with(CONFIG_SAVE_ERROR)),
            "config error retired"
        );
        assert!(
            app.save_error
                .iter()
                .any(|m| m.starts_with(SNIPPETS_SAVE_ERROR)),
            "snippet error retained"
        );
        assert!(
            app.save_error
                .iter()
                .any(|m| m.contains("couldn't be read")),
            "recovery notice retained"
        );
    }

    #[test]
    fn failed_settings_write_does_not_partially_commit_the_theme() {
        let mut app = test_app(
            "theme-rollback",
            vec![snippet(1, "Git")],
            vec!["Git".into()],
        );
        fail_settings_write(&app);
        app.theme = Theme::Nord;
        assert!(app.save_config().is_err());
        assert_eq!(app.store.initialize(None).unwrap().config.theme, "Dark");
    }

    // ===== Workstream 5: protected clipboard bounded lifetime =====

    /// A protected copy is placed immediately; its scheduled clear fires only if the
    /// clipboard still holds CopyIt's own copy (sequence unchanged).
    #[test]
    fn protected_copy_expiry_clears_only_its_own_content() {
        let (mut app, _, key) = protected_test_app("clip-expire", "super secret value");
        let handle = with_sim_clipboard(&mut app);
        app.vault.unlock_with_key(key);

        let ctx = egui::Context::default();
        let _output = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        assert_eq!(handle.text(), "super secret value");
        assert!(
            app.protected_copy.is_some(),
            "a timed clear should be scheduled"
        );

        // Before expiry nothing is cleared.
        app.tick_clipboard(0.0);
        assert_eq!(handle.text(), "super secret value");

        // At expiry, still our copy -> cleared.
        let expires = app.protected_copy.unwrap().expires_at + 1.0;
        app.tick_clipboard(expires);
        assert!(handle.text().is_empty(), "our copy is cleared at expiry");
        assert!(app.protected_copy.is_none());
    }

    #[test]
    fn locking_retains_the_guard_until_a_contended_clear_succeeds() {
        let (mut app, _, key) = protected_test_app("clip-contended", "synthetic protected body");
        let handle = with_sim_clipboard(&mut app);
        app.vault.unlock_with_key(key);
        let ctx = egui::Context::default();
        app.copy_snippet(1, &ctx, 0.0);
        handle.set_fail_writes(true);
        app.lock_vault();
        assert!(app.vault.is_locked() && app.protected_copy.is_some());
        handle.set_fail_writes(false);
        app.tick_clipboard(0.25);
        assert!(app.protected_copy.is_none() && handle.text().is_empty());
    }

    #[test]
    fn keyboard_search_and_escape_editor_work_at_minimum_window_size() {
        let ctx = egui::Context::default();
        let mut app = test_app(
            "keyboard-dialog",
            vec![snippet(1, "Git")],
            vec!["Git".into()],
        );
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let frame = |modifiers, events| egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(560.0, 400.0),
            )),
            modifiers,
            events,
            ..Default::default()
        };
        let command = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let _ = ctx.run(frame(command, vec![key(egui::Key::F, command)]), |ctx| {
            app.ui(ctx)
        });
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(egui::Id::new("library-search"))
        );
        app.edit_snippet(1);
        let _ = ctx.run(frame(egui::Modifiers::NONE, vec![]), |ctx| app.ui(ctx));
        assert_eq!(
            ctx.memory(|m| m.focused()),
            Some(egui::Id::new("snippet-editor-title"))
        );
        let _ = ctx.run(
            frame(
                egui::Modifiers::NONE,
                vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
            ),
            |ctx| app.ui(ctx),
        );
        assert!(app.editor.is_none());
        assert_eq!(
            app.store.initialize(None).unwrap().snippets[0].title,
            "Snippet 1"
        );
    }

    #[test]
    fn canceled_vault_completion_does_not_unlock_a_new_prompt() {
        let (mut app, _, key) = protected_test_app("cancel-stale", "synthetic protected body");
        let ctx = egui::Context::default();
        let (tx, rx) = mpsc::channel();
        app.vault_prompt = Some(VaultPrompt::unlock_for(PendingVaultAction::Copy(1)));
        app.vault_work = Some(VaultWork {
            gen: app.vault_work_gen,
            kind: VaultWorkKind::Unlock,
            pending: None,
            rx,
        });
        let mut input = input_frame();
        input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let _ = ctx.run(input, |ctx| app.ui(ctx));
        assert!(app.vault_prompt.is_none() && app.vault_work.is_some());
        app.vault_prompt = Some(VaultPrompt::unlock_with_no_pending());
        assert!(tx
            .send(Ok(VaultWorkOutput::Unlocked(zeroize::Zeroizing::new(key))))
            .is_ok());
        app.poll_vault_work(&ctx, 0.0);
        assert!(app.vault_prompt.is_some() && app.vault_work.is_none() && app.vault.is_locked());
    }

    /// If the user or another app copies something new before the window elapses, the
    /// scheduled clear does nothing - newer content is never clobbered.
    #[test]
    fn clipboard_overwritten_before_expiry_is_left_alone() {
        let (mut app, _, key) = protected_test_app("clip-overwrite", "super secret value");
        let handle = with_sim_clipboard(&mut app);
        app.vault.unlock_with_key(key);

        let ctx = egui::Context::default();
        let _ = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        assert_eq!(handle.text(), "super secret value");

        handle.overwrite("user pasted something else");
        let expires = app.protected_copy.unwrap().expires_at + 1.0;
        app.tick_clipboard(expires);
        assert_eq!(
            handle.text(),
            "user pasted something else",
            "newer content kept"
        );
    }

    /// Locking the vault clears a still-current protected copy early.
    #[test]
    fn locking_the_vault_clears_the_current_protected_copy() {
        let (mut app, _, key) = protected_test_app("clip-lock", "super secret value");
        let handle = with_sim_clipboard(&mut app);
        app.vault.unlock_with_key(key);

        let ctx = egui::Context::default();
        let _ = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        assert_eq!(handle.text(), "super secret value");
        assert!(app.protected_copy.is_some());

        app.lock_vault();
        assert!(
            handle.text().is_empty(),
            "lock clears the still-current copy"
        );
        assert!(app.protected_copy.is_none());
    }

    /// An ordinary (unprotected) copy is placed and is never scheduled for auto-clear.
    /// (In tests, all copies route through the deterministic backend, so the
    /// expectation mirrors production's persistent-clipboard behavior.)
    #[test]
    fn unprotected_copy_has_no_security_timeout() {
        let mut app = test_app(
            "clip-unprotected",
            vec![snippet(1, "Git")],
            vec!["Git".into()],
        );
        let handle = with_sim_clipboard(&mut app);
        let ctx = egui::Context::default();
        let output = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        assert_eq!(
            handle.text(),
            "body 1",
            "the copy is placed on the clipboard"
        );
        assert!(
            app.protected_copy.is_none(),
            "no security timeout scheduled"
        );
        let _ = output;
    }

    /// A clipboard backend failure is surfaced once and never fatal.
    #[test]
    fn clipboard_failure_is_surfaced_non_fatal() {
        let (mut app, _, key) = protected_test_app("clip-fail", "super secret value");
        let handle = with_sim_clipboard(&mut app);
        handle.set_fail_writes(true);
        app.vault.unlock_with_key(key);

        let ctx = egui::Context::default();
        let _ = ctx.run(input_frame(), |ctx| {
            app.dispatch_action(Action::Copy(1), ctx, 0.0);
        });
        assert!(
            handle.text().is_empty(),
            "nothing was placed on the clipboard"
        );
        assert!(
            app.protected_copy.is_none(),
            "no clear scheduled on failure"
        );
        assert!(
            app.save_error
                .iter()
                .any(|m| m.contains("protected copy on the clipboard")),
            "backend failure is surfaced"
        );
    }
}
