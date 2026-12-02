//! Owns the canonical SQLite location and first-launch initialization. Legacy
//! inputs are never edited by the desktop, and are retired only after verification.

use crate::model::Snippet;
use crate::sqlite;
#[cfg(any(test, feature = "sim"))]
use crate::storage::Load;
use crate::storage::{self, Config, Load as LegacyLoad};
#[cfg(any(test, feature = "sim"))]
use rusqlite::Connection;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Store {
    pub snippets_path: PathBuf,
    pub config_path: PathBuf,
}

pub struct Snapshot {
    pub snippets: Vec<Snippet>,
    pub config: Config,
    pub notices: Vec<String>,
}

impl Store {
    pub fn at(dir: PathBuf) -> Self {
        Self {
            snippets_path: dir.join("snippets.json"),
            config_path: dir.join("config.json"),
        }
    }

    fn dir(&self) -> &Path {
        self.snippets_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
    }

    pub fn db_path(&self) -> PathBuf {
        sqlite::db_path_for(self.dir())
    }

    /// Serialize initialization with the browser host. A reader never observes
    /// a half-built canonical database, including on a fresh seed-only launch.
    pub fn initialize(&self, fallback: Option<&Path>) -> io::Result<Snapshot> {
        let db = self.db_path();
        if db.try_exists()? {
            return self.read_snapshot();
        }
        let _lock = migration_lock(self.dir(), Duration::from_secs(3))?;
        if db.try_exists()? {
            return self.read_snapshot();
        }

        let legacy_snippets = legacy_at::<Vec<Snippet>>(&self.snippets_path, fallback)?;
        let legacy_config = legacy_at::<Config>(&self.config_path, fallback)?;
        let migrated = legacy_snippets.is_some() || legacy_config.is_some();
        let (mut snippets, snippets_source) = match legacy_snippets {
            Some((value, source)) => (value, Some(source)),
            None if migrated => (Vec::new(), None),
            None => (crate::seed::defaults(), None),
        };
        let (mut config, config_source) = match legacy_config {
            Some((value, source)) => (value, Some(source)),
            None => (Config::from_snippets(&snippets), None),
        };
        if config.vault.is_none() && snippets.iter().any(|s| s.protection.is_some()) {
            return Err(io::Error::other("Legacy protected snippets have no vault settings. Restore the matching config.json before restarting CopyIt."));
        }
        for snippet in &mut snippets {
            snippet.category = storage::canonical_category(&snippet.category);
            if snippet.protection.is_some() {
                use zeroize::Zeroize;
                snippet.body.zeroize();
            }
        }
        config.categories = storage::sanitize_categories(&config.categories);
        config.add_categories(snippets.iter().map(|s| s.category.as_str()));
        if config.theme.is_empty() {
            config.theme = "Dark".into();
        }

        let temp = tempfile::Builder::new()
            .prefix(".copyit-desktop-")
            .tempfile_in(self.dir())?
            .into_temp_path();
        let conn = sqlite::open_new(&temp).map_err(to_io)?;
        sqlite::reconcile_snippets(&conn, &snippets).map_err(to_io)?;
        sqlite::save_config(&conn, &config).map_err(to_io)?;
        let time = epoch_nanos().to_string();
        for (key, value) in [
            (
                "source_kind",
                if migrated { "migrated" } else { "fresh-seeded" },
            ),
            ("migrated_at", time.as_str()),
            ("source_snippets_sha256", source_hash(&snippets_source)),
            ("source_config_sha256", source_hash(&config_source)),
        ] {
            conn.execute(
                "INSERT INTO migration_meta (key, value) VALUES (?1, ?2)",
                [key, value],
            )
            .map_err(to_io)?;
        }
        let integrity: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(to_io)?;
        if integrity != "ok"
            || sqlite::load_all_snippets(&conn).map_err(to_io)? != snippets
            || sqlite::load_config(&conn).map_err(to_io)?.as_ref() != Some(&config)
        {
            return Err(io::Error::other(
                "Could not verify the new CopyIt database; legacy files were not touched",
            ));
        }
        drop(conn);
        OpenOptions::new().write(true).open(&temp)?.sync_all()?;
        temp.persist_noclobber(&db).map_err(io::Error::from)?;
        let mut snapshot = self.read_snapshot()?;
        for source in [snippets_source, config_source].into_iter().flatten() {
            if let Err(e) = source.back_up() {
                snapshot.notices.push(format!(
                    "Imported data, but couldn't archive {}: {e}. The original was left in place.",
                    source.path.display()
                ));
            }
        }
        Ok(snapshot)
    }

    fn read_snapshot(&self) -> io::Result<Snapshot> {
        let conn = sqlite::open_read_only(&self.db_path()).map_err(to_io)?;
        let tx = conn.unchecked_transaction().map_err(to_io)?;
        let snippets = sqlite::load_all_snippets(&tx).map_err(to_io)?;
        let config = sqlite::load_config(&tx).map_err(to_io)?
            .ok_or_else(|| io::Error::other("The database is missing settings. Keep the database and any legacy backups before attempting recovery."))?;
        if config.vault.is_none() && snippets.iter().any(|s| s.protection.is_some()) {
            return Err(io::Error::other(
                "The database contains protected snippets but is missing its vault settings.",
            ));
        }
        tx.commit().map_err(to_io)?;
        Ok(Snapshot {
            snippets,
            config,
            notices: Vec::new(),
        })
    }

    #[cfg(any(test, feature = "sim"))]
    pub fn load_snippets(&self) -> Load<Vec<Snippet>> {
        self.inspect(|conn| sqlite::load_all_snippets(conn).map(Some))
    }

    #[cfg(any(test, feature = "sim"))]
    pub fn load_config(&self) -> Load<Config> {
        self.inspect(sqlite::load_config)
    }

    #[cfg(any(test, feature = "sim"))]
    fn inspect<T>(&self, read: impl FnOnce(&Connection) -> rusqlite::Result<Option<T>>) -> Load<T> {
        let path = self.db_path();
        match path.try_exists() {
            Ok(true) => match sqlite::open_read_only(&path).and_then(|conn| read(&conn)) {
                Ok(Some(data)) => Load::Loaded(data),
                Ok(None) => Load::Missing,
                Err(e) => Load::Corrupt(e.to_string()),
            },
            Ok(false) => Load::Missing,
            Err(e) => Load::Corrupt(e.to_string()),
        }
    }

    #[cfg(any(test, feature = "sim"))]
    pub fn write_fixture(&self, snippets: &[Snippet], config: &Config) -> io::Result<()> {
        let db = self.db_path();
        let conn = if db.try_exists()? {
            sqlite::open_existing(&db)
        } else {
            sqlite::open_new(&db)
        }
        .map_err(to_io)?;
        sqlite::reconcile_snippets(&conn, snippets).map_err(to_io)?;
        sqlite::save_config(&conn, config).map_err(to_io)
    }

    pub fn save_snippets(&self, snippets: &[Snippet]) -> io::Result<()> {
        let conn = sqlite::open_existing(&self.db_path()).map_err(to_io)?;
        sqlite::reconcile_snippets(&conn, snippets).map_err(to_io)
    }

    pub fn save_config(&self, config: &Config) -> io::Result<()> {
        let conn = sqlite::open_existing(&self.db_path()).map_err(to_io)?;
        sqlite::save_config(&conn, config).map_err(to_io)
    }
}

fn to_io(e: rusqlite::Error) -> io::Error {
    io::Error::other(e)
}

fn epoch_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn migration_lock(dir: &Path, budget: Duration) -> io::Result<File> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("migration.lock"))?;
    let deadline = Instant::now() + budget;
    loop {
        // The native host uses this same fs2 lock, on the same file.
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => return Ok(lock),
            Err(e) if e.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "Another CopyIt component is initializing the library. Restart CopyIt shortly."));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e),
        }
    }
}

struct Source {
    path: PathBuf,
    hash: String,
}

impl Source {
    fn back_up(&self) -> io::Result<()> {
        let filename = self
            .path
            .file_name()
            .ok_or_else(|| io::Error::other("legacy file has no name"))?;
        let mut name = filename.to_os_string();
        name.push(format!(".legacy-backup-{}", epoch_nanos()));
        let backup = self.path.with_file_name(name);
        // Claim the destination without replacing an older backup. The hard link
        // preserves the original bytes even if removing the source name fails.
        std::fs::hard_link(&self.path, backup)?;
        std::fs::remove_file(&self.path)
    }
}

fn source_hash(source: &Option<Source>) -> &str {
    source.as_ref().map_or("none", |s| s.hash.as_str())
}

fn legacy_at<T: serde::de::DeserializeOwned>(
    primary: &Path,
    fallback: Option<&Path>,
) -> io::Result<Option<(T, Source)>> {
    let secondary = fallback
        .zip(primary.file_name())
        .map(|(dir, name)| dir.join(name));
    for path in std::iter::once(primary).chain(secondary.as_deref()).take(2) {
        match storage::read_legacy(path) {
            LegacyLoad::Loaded((value, hash)) => {
                return Ok(Some((
                    value,
                    Source {
                        path: path.to_owned(),
                        hash,
                    },
                )))
            }
            LegacyLoad::Missing => (),
            LegacyLoad::Corrupt(reason) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{} couldn't be read: {reason}. The original was left untouched.",
                        path.display()
                    ),
                ))
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_initialization_seeds_once_and_does_not_reseed_a_deleted_library() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        assert_eq!(store.initialize(None).unwrap().snippets.len(), 6);
        store.save_snippets(&[]).unwrap();
        assert!(store.initialize(None).unwrap().snippets.is_empty());
    }

    #[test]
    fn legacy_import_reads_the_old_exe_directory_and_ignores_json_afterwards() {
        let dir = tempfile::tempdir().unwrap();
        let old = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let legacy = Store::at(old.path().into());
        let snippets = crate::seed::defaults();
        crate::storage::save(&legacy.snippets_path, &snippets).unwrap();
        let original = std::fs::read(&legacy.snippets_path).unwrap();
        std::fs::write(&store.config_path, r#"{"theme":"Nord"}"#).unwrap();
        let snapshot = store.initialize(Some(old.path())).unwrap();
        assert_eq!(snapshot.snippets, snippets);
        assert_eq!(snapshot.config.theme, "Nord");
        let backup = std::fs::read_dir(old.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(std::fs::read(backup).unwrap(), original);
        assert!(!legacy.snippets_path.exists());
        std::fs::write(&store.snippets_path, "broken").unwrap();
        assert_eq!(store.initialize(None).unwrap().snippets, snippets);
    }

    #[test]
    fn corrupt_config_with_valid_snippets_preserves_both_and_blocks_creation() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        std::fs::write(&store.snippets_path, "[]").unwrap();
        std::fs::write(&store.config_path, "broken").unwrap();
        assert!(store
            .initialize(None)
            .err()
            .unwrap()
            .to_string()
            .contains("config.json"));
        assert!(!store.db_path().exists());
        assert_eq!(std::fs::read(&store.config_path).unwrap(), b"broken");
        assert_eq!(std::fs::read(&store.snippets_path).unwrap(), b"[]");
    }

    #[test]
    fn failed_import_never_publishes_a_partial_database() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        let mut snippets = crate::seed::defaults();
        snippets[1].id = snippets[0].id;
        crate::storage::save(&store.snippets_path, &snippets).unwrap();
        let original = std::fs::read(&store.snippets_path).unwrap();
        assert!(store.initialize(None).is_err());
        assert!(!store.db_path().exists());
        assert_eq!(std::fs::read(&store.snippets_path).unwrap(), original);
    }

    #[test]
    fn desktop_respects_the_native_host_lock() {
        let dir = tempfile::tempdir().unwrap();
        let held = migration_lock(dir.path(), Duration::ZERO).unwrap();
        assert_eq!(
            migration_lock(dir.path(), Duration::ZERO)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);
        assert!(migration_lock(dir.path(), Duration::ZERO).is_ok());
    }

    #[test]
    fn future_schema_and_non_database_are_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().into());
        std::fs::write(store.db_path(), b"not a database").unwrap();
        assert!(store.initialize(None).is_err());
        assert!(store.save_snippets(&[]).is_err());
        assert_eq!(std::fs::read(store.db_path()).unwrap(), b"not a database");
        std::fs::remove_file(store.db_path()).unwrap();
        store.initialize(None).unwrap();
        let conn = Connection::open(store.db_path()).unwrap();
        conn.execute("UPDATE schema_migrations SET version = 2", [])
            .unwrap();
        assert!(store.initialize(None).is_err());
        assert!(store.save_config(&Config::default()).is_err());
        let journal: String = conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(journal, "delete", "refusal must not change journal mode");
    }
}
