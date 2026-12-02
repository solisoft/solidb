//! Which engine a data directory is opened with.
//!
//! solistore is the only engine. A directory records it in its `ENGINE`
//! file, written before the engine creates anything and carried by
//! checkpoints. RocksDB, the engine of 2.x directories, is no longer built
//! in (after 3.3.0): a directory that is RocksDB's — marked so, or holding
//! RocksDB's `OPTIONS-*` files from before the marker existed — is refused
//! with the way to convert it, and nothing of it is changed. A directory
//! that holds a database of no known kind is refused rather than guessed
//! at.

use std::fmt;
use std::path::Path;

use super::{Kv, KvError};

const ENGINE_FILE: &str = "ENGINE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineKind {
    Rocksdb,
    Solistore,
}

impl EngineKind {
    pub fn as_str(self) -> &'static str {
        match self {
            EngineKind::Rocksdb => "rocksdb",
            EngineKind::Solistore => "solistore",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "rocksdb" => Some(EngineKind::Rocksdb),
            "solistore" => Some(EngineKind::Solistore),
            _ => None,
        }
    }
}

impl fmt::Display for EngineKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl EngineKind {
    /// The engine of a new directory.
    pub fn default_for_new() -> Self {
        EngineKind::Solistore
    }
}

/// The engine for a new directory.
fn configured() -> Result<EngineKind, KvError> {
    named(std::env::var("SOLIDB_ENGINE").ok().as_deref())
}

/// The engine `SOLIDB_ENGINE` asks for, given its value: solistore, the
/// only one there is; `rocksdb` is refused with why.
fn named(variable: Option<&str>) -> Result<EngineKind, KvError> {
    match variable.map(str::trim) {
        None | Some("") | Some("solistore") => Ok(EngineKind::Solistore),
        Some("rocksdb") => Err(KvError::new(
            "SOLIDB_ENGINE=rocksdb: RocksDB is no longer supported after SoliDB 3.3.0; \
             new directories use solistore (leave SOLIDB_ENGINE unset)"
                .to_string(),
        )),
        Some(name) => Err(KvError::new(format!(
            "SOLIDB_ENGINE={name}: expected \"solistore\""
        ))),
    }
}

/// The engine recorded for `path`, if the directory already holds a database.
pub(super) fn recorded(path: &Path) -> Result<Option<EngineKind>, KvError> {
    match std::fs::read_to_string(path.join(ENGINE_FILE)) {
        // An empty file is one that was created and never reached the disk:
        // through 2.14.0 the marker was written without an fsync, and a
        // power loss soon after a directory's creation left it there
        // (card #863). It says nothing, as if it were absent.
        Ok(name) if name.trim().is_empty() => unmarked(path),
        Ok(name) => EngineKind::parse(&name).map(Some).ok_or_else(|| {
            KvError::new(format!(
                "{}: unknown storage engine {:?}",
                path.join(ENGINE_FILE).display(),
                name.trim()
            ))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => unmarked(path),
        Err(e) => Err(KvError::new(format!(
            "{}: {e}",
            path.join(ENGINE_FILE).display()
        ))),
    }
}

/// What a directory without a marker holds: RocksDB's when its `OPTIONS-*`
/// files are there, nothing when it holds no database, and otherwise a
/// database this cannot name.
fn unmarked(path: &Path) -> Result<Option<EngineKind>, KvError> {
    let rocks_options = std::fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with("OPTIONS-"))
        })
        .unwrap_or(false);
    if rocks_options {
        Ok(Some(EngineKind::Rocksdb))
    } else if path.join("CURRENT").exists() {
        Err(KvError::new(format!(
            "{} holds a database but no {ENGINE_FILE} file naming its engine",
            path.display()
        )))
    } else {
        Ok(None)
    }
}

/// Write the marker so that it is either absent or whole after a power
/// loss: to a file of its own, fsynced, renamed into place, and the
/// directory fsynced.
pub(super) fn record(path: &Path, kind: EngineKind) -> Result<(), KvError> {
    let file = path.join(ENGINE_FILE);
    if std::fs::read_to_string(&file).is_ok_and(|name| !name.trim().is_empty()) {
        return Ok(());
    }
    let io = |at: &Path, e: std::io::Error| KvError::new(format!("{}: {e}", at.display()));
    std::fs::create_dir_all(path).map_err(|e| io(path, e))?;
    let tmp = path.join(format!("{ENGINE_FILE}.tmp"));
    {
        use std::io::Write;
        let mut out = std::fs::File::create(&tmp).map_err(|e| io(&tmp, e))?;
        out.write_all(format!("{kind}\n").as_bytes())
            .and_then(|()| out.sync_all())
            .map_err(|e| io(&tmp, e))?;
    }
    std::fs::rename(&tmp, &file).map_err(|e| io(&file, e))?;
    // The new name is in the directory: that has to reach the disk too. A
    // directory cannot be opened as a file on Windows.
    #[cfg(unix)]
    std::fs::File::open(path)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| io(path, e))?;
    Ok(())
}

fn open_with(path: &Path, solistore: impl FnOnce() -> Result<Kv, KvError>) -> Result<Kv, KvError> {
    let kind = match recorded(path)? {
        Some(kind) => kind,
        None => configured()?,
    };
    if kind == EngineKind::Rocksdb {
        return Err(KvError::new(format!(
            "{} holds a RocksDB database, which SoliDB no longer opens (RocksDB support \
             ended after 3.3.0). Stop the server, run `solidb-migrate-engine {}` from \
             SoliDB 3.3 or earlier (it converts the directory to solistore in place), \
             then start this version",
            path.display(),
            path.display()
        )));
    }
    // Before the engine creates anything: a directory that holds an
    // engine's files then always says whose they are. Recorded afterwards,
    // a power loss between the two left a database no start could name.
    record(path, kind)?;
    let kv = solistore()?;
    record(path, kind)?;
    Ok(kv)
}

/// Open (or create) the main database at `path` with every existing column
/// family, creating those in `required` that are missing.
pub fn open(path: &Path, required: &[&str]) -> Result<Kv, KvError> {
    open_with(path, || super::solistore::open(path, required))
}

/// Open (or create) the replication log's database at `path`.
pub fn open_sync_log(path: &Path) -> Result<Kv, KvError> {
    open_with(path, || super::solistore::open_sync_log(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 3.0 (card #992): a RocksDB directory, marked or not, is refused with
    /// what to do about it, and nothing of it is changed.
    #[test]
    fn a_rocksdb_directory_is_refused_with_the_way_to_migrate() {
        for marked in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            if marked {
                write_engine(dir.path(), "rocksdb");
            } else {
                std::fs::write(dir.path().join("OPTIONS-000007"), b"").unwrap();
            }
            let err = open(dir.path(), &[]).err().expect("refused");
            assert!(err.to_string().contains("solidb-migrate-engine"), "{err}");
            assert!(!dir.path().join("CURRENT").exists());
        }
    }

    fn write_engine(dir: &Path, name: &str) {
        std::fs::write(dir.join(ENGINE_FILE), format!("{name}\n")).unwrap();
    }

    /// The marker is there before the engine has created anything, in a
    /// directory that does not exist yet too.
    #[test]
    fn a_new_directory_is_marked_before_its_engine_opens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fresh");
        let kind = configured().unwrap();
        let seen = std::cell::Cell::new(None);
        let look = || {
            seen.set(Some(recorded(&path).unwrap()));
            Err(KvError::new("stop here".to_string()))
        };
        assert!(open_with(&path, look).is_err());
        assert_eq!(seen.get(), Some(Some(kind)));
    }

    #[test]
    fn a_new_directory_is_solistore_and_rocksdb_is_refused() {
        assert_eq!(named(None).unwrap(), EngineKind::Solistore);
        assert_eq!(named(Some("  ")).unwrap(), EngineKind::Solistore);
        assert_eq!(named(Some("solistore")).unwrap(), EngineKind::Solistore);
        let err = named(Some("rocksdb")).unwrap_err().to_string();
        assert!(err.contains("no longer supported"), "{err}");
        assert!(named(Some("leveldb")).is_err());
    }

    #[test]
    fn a_solistore_directory_opens_as_solistore_and_reopens_with_its_data() {
        let dir = tempfile::tempdir().unwrap();
        write_engine(dir.path(), "solistore");
        {
            let kv = open(dir.path(), &["x"]).unwrap();
            assert_eq!(kv.engine_kind(), EngineKind::Solistore);
            let cf = kv.cf_handle("x").unwrap();
            let mut batch = crate::KvBatch::default();
            batch.put_cf(&cf, b"k", b"v");
            kv.write_opt(batch, &crate::KvWriteOptions::synced())
                .unwrap();
            kv.put(b"meta", b"1").unwrap();
        }
        let kv = open(dir.path(), &["x"]).unwrap();
        let cf = kv.cf_handle("x").unwrap();
        assert_eq!(kv.get_cf(&cf, b"k").unwrap().as_deref(), Some(&b"v"[..]));
        assert_eq!(kv.get(b"meta").unwrap().as_deref(), Some(&b"1"[..]));
        let target = dir.path().join("checkpoint");
        kv.checkpoint(&target).unwrap();
        assert_eq!(recorded(&target).unwrap(), Some(EngineKind::Solistore));
    }

    #[test]
    fn an_unmarked_database_of_unknown_kind_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("CURRENT"), "MANIFEST-000001\n").unwrap();
        assert!(recorded(dir.path()).is_err());
        assert!(open(dir.path(), &[]).is_err());
    }

    #[test]
    fn an_unknown_engine_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_engine(dir.path(), "leveldb");
        assert!(open(dir.path(), &[]).is_err());
    }
}
