//! `ytmon-server compact` — reclaim free pages in an existing database file.
//!
//! This is an offline, manual operation and nothing in the server ever calls
//! it: no startup hook, no timer, no retention path, no upgrade step. redb's
//! `Database::compact` takes `&mut Database`, so it cannot run behind the
//! `Arc<Database>` every worker shares, and it needs the file lock to itself —
//! which is also why a running service makes it fail instead of waiting.
//!
//! The schema is untouched: compaction only moves pages around inside the file
//! redb already wrote.

use anyhow::{bail, Context, Result};
use redb::{Builder, DatabaseError};
use std::path::Path;

use crate::db_cache;

/// Free space required, as a multiple of the database's apparent size.
/// Compaction relocates pages and may need temporary room in the same
/// directory, so demanding one more database's worth of space is the honest
/// precondition; anything less and the run is refused up front.
pub(crate) const SPACE_FACTOR: u64 = 2;

#[derive(Debug)]
pub(crate) struct Outcome {
    pub before: u64,
    pub after: u64,
    /// `false` when redb found nothing left to move (already compact).
    pub compacted: bool,
}

impl Outcome {
    pub fn reclaimed(&self) -> u64 {
        self.before.saturating_sub(self.after)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SpaceCheck {
    Enough,
    NotEnough { required: u64, available: u64 },
}

/// Pure decision so the refusal path can be tested without filling a disk.
pub(crate) fn space_check(available: u64, apparent: u64) -> SpaceCheck {
    let required = apparent.saturating_mul(SPACE_FACTOR);
    if available >= required {
        SpaceCheck::Enough
    } else {
        SpaceCheck::NotEnough {
            required,
            available,
        }
    }
}

/// Operator-facing wrapper: print sizes before and after, then return.
pub(crate) fn run_cli(db_path: &str, cache_mb: u32) -> Result<()> {
    let outcome = run(db_path, cache_mb)?;
    println!("database:    {db_path}");
    println!("db_cache_mb: {cache_mb}");
    println!("size before: {} bytes", outcome.before);
    println!("size after:  {} bytes", outcome.after);
    println!("reclaimed:   {} bytes", outcome.reclaimed());
    if outcome.after > outcome.before {
        println!(
            "note: the file grew by {} bytes; a compacted file can round up to whole regions",
            outcome.after - outcome.before
        );
    }
    if !outcome.compacted {
        println!("note: redb reports no further compaction was possible");
    }
    Ok(())
}

pub(crate) fn run(db_path: &str, cache_mb: u32) -> Result<Outcome> {
    let path = Path::new(db_path);
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "{db_path} does not exist; compact only opens an existing database and will not create one"
        ),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot stat database {db_path}"));
        }
    };
    if !meta.is_file() {
        bail!("{db_path} is not a regular file; refusing to compact it");
    }
    let before = meta.len();

    // Check the filesystem before taking the lock: once redb holds it, a space
    // failure would abort mid-operation instead of never starting.
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let available = available_bytes(dir)
        .with_context(|| format!("cannot determine free space on {}", dir.display()))?;
    if let SpaceCheck::NotEnough {
        required,
        available,
    } = space_check(available, before)
    {
        bail!(
            "not enough free space on {}: compact needs {required} bytes ({}x the {before}-byte database), \
             only {available} available, short by {} bytes",
            dir.display(),
            SPACE_FACTOR,
            required - available
        );
    }

    // Probe the permissions the same way redb will need them (read/write, no
    // create). Doing it here means a permission error is reported as such and
    // leaves the directory untouched.
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .with_context(|| format!("cannot open {db_path} read/write"))?;

    let mut builder = Builder::new();
    builder.set_cache_size(db_cache::bytes(cache_mb));
    // Builder::open, never create: a typo in --db must fail, not leave a fresh
    // empty database where the operator expected the real one.
    let mut db = match builder.open(path) {
        Ok(db) => db,
        Err(DatabaseError::DatabaseAlreadyOpen) => bail!(
            "{db_path} is locked: a running ytmon-server holds the DB lock; \
             stop ytmon-server before running compact"
        ),
        Err(e) => return Err(e).with_context(|| format!("cannot open {db_path}")),
    };
    let compacted = db
        .compact()
        .with_context(|| format!("compacting {db_path} failed"))?;
    // Drop the handle (and with it the file lock) before measuring, so the
    // size we report is the final on-disk size, not a cached one.
    drop(db);

    let after = std::fs::metadata(path)
        .with_context(|| format!("cannot stat database {db_path} after compaction"))?
        .len();
    Ok(Outcome {
        before,
        after,
        compacted,
    })
}

/// Bytes available to this process on the filesystem holding `dir`.
#[cfg(unix)]
fn available_bytes(dir: &Path) -> std::io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;

    let c_path = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains a NUL byte")
    })?;
    // SAFETY: `c_path` is a valid NUL-terminated path and `stats` is a properly
    // sized, zeroed out-parameter for statvfs.
    let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut stats) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

#[cfg(not(unix))]
fn available_bytes(_dir: &Path) -> std::io::Result<u64> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "the free-space check is only implemented on unix",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use ytmon_core::{Batch, Sample};

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("ytmon-{tag}-{}-{stamp}.db", std::process::id()))
    }

    #[test]
    fn space_check_refuses_anything_below_two_times_the_file() {
        // Exactly enough must pass; one byte less must not.
        assert_eq!(space_check(2_000, 1_000), SpaceCheck::Enough);
        assert_eq!(space_check(2_001, 1_000), SpaceCheck::Enough);
        assert_eq!(
            space_check(1_999, 1_000),
            SpaceCheck::NotEnough {
                required: 2_000,
                available: 1_999,
            }
        );
        // A 1.15 GB production file needs 2.3 GB free, not 1.15 GB.
        assert_eq!(
            space_check(926 * 1024 * 1024, 1_150 * 1024 * 1024),
            SpaceCheck::NotEnough {
                required: 2 * 1_150 * 1024 * 1024,
                available: 926 * 1024 * 1024,
            }
        );
    }

    #[test]
    fn compact_keeps_every_row_readable() {
        let path = temp_path("compact");
        let db_path = path.to_str().unwrap();

        let store = Store::open(db_path).unwrap();
        let mut batch = Batch::new("ct:413", Some(413), 1);
        for i in 0..200 {
            batch.push(Sample::new("pve.status", 1_000 + i, i as f64));
        }
        store.ingest_passive(&batch).unwrap();
        assert_eq!(
            store.history("ct:413|pve.status", 0, 10_000).unwrap().len(),
            200
        );
        drop(store);

        let outcome = run(db_path, 8).unwrap();
        assert!(outcome.before > 0);
        assert!(outcome.after > 0);
        assert_eq!(
            outcome.after,
            std::fs::metadata(&path).unwrap().len(),
            "reported size must be the on-disk size after compaction"
        );

        // The whole point: reopen with the same Store code and read it back.
        let reopened = Store::open(db_path).unwrap();
        let rows = reopened.history("ct:413|pve.status", 0, 10_000).unwrap();
        assert_eq!(rows.len(), 200);
        assert_eq!(rows.first(), Some(&(1_000, 0.0)));
        assert_eq!(rows.last(), Some(&(1_199, 199.0)));
        drop(reopened);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_database_fails_and_is_not_created() {
        let path = temp_path("compact-missing");
        let err = run(path.to_str().unwrap(), 8).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("does not exist"), "{message}");
        assert!(
            !path.exists(),
            "compact must never create the database it was asked to compact"
        );
    }

    #[test]
    fn locked_database_names_the_running_service() {
        let path = temp_path("compact-locked");
        let db_path = path.to_str().unwrap();
        // Hold the lock the same way the server does: an open Store.
        let holder = Store::open(db_path).unwrap();

        let err = run(db_path, 8).unwrap_err();
        let message = format!("{err:#}");
        assert!(message.contains("locked"), "{message}");
        assert!(message.contains("stop ytmon-server"), "{message}");

        drop(holder);
        // And once the service-like holder is gone the same call succeeds.
        run(db_path, 8).unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn compact_returns_pages_freed_by_pruning() {
        let path = temp_path("compact-prune");
        let db_path = path.to_str().unwrap();

        let store = Store::open(db_path).unwrap();
        let mut batch = Batch::new("ct:413", Some(413), 1);
        for i in 0..20_000 {
            batch.push(Sample::new("pve.status", i, i as f64));
        }
        store.ingest_passive(&batch).unwrap();
        // Prune everything: redb frees the pages but keeps the file size.
        store.prune(100_000, false).unwrap();
        let apparent_before = store.db_apparent_bytes().unwrap();
        drop(store);

        let outcome = run(db_path, 8).unwrap();
        assert!(
            outcome.compacted,
            "pruned pages should give redb work to do"
        );
        assert!(outcome.before >= apparent_before);
        assert!(
            outcome.after < outcome.before,
            "compaction should shrink the file: {} -> {}",
            outcome.before,
            outcome.after
        );

        let reopened = Store::open(db_path).unwrap();
        assert!(
            reopened
                .history("ct:413|pve.status", 0, 100_000)
                .unwrap()
                .is_empty(),
            "pruned rows must stay pruned after compaction"
        );
        drop(reopened);
        let _ = std::fs::remove_file(&path);
    }
}
