//! `ytmon-server compact` — reclaim free pages in an existing database file.
//!
//! This is an offline, manual operation and nothing in the server ever calls
//! it: no startup hook, no timer, no retention path, no upgrade step. redb's
//! `Database::compact` takes `&mut Database`, so it cannot run behind the
//! `Arc<Database>` every worker shares, and it needs the file lock to itself —
//! which is also why a running service makes it fail instead of waiting.
//!
//! Compaction is *in place*: redb relocates pages into the holes pruning left
//! (`redb-2.6.4/src/db.rs:501-560` loops `compact_pages` until no progress;
//! there is no full temporary copy of the database). It still commits many
//! times while running, so it must not be interrupted: killing it or losing
//! power mid-run can leave a database that needs `repair` (redb's own TODO at
//! `compact()` says as much). Hence: service stopped, no Ctrl-C, no reboot,
//! start the service again only after it returns.
//!
//! The schema is untouched: compaction only moves pages around inside the file
//! redb already wrote.

use anyhow::{bail, Context, Result};
use redb::{Builder, DatabaseError};
use std::path::Path;

use crate::db_cache;

/// Extra free space compaction needs on the database's filesystem, on top of
/// the room the file itself already occupies: 20% of the database + 128 MiB.
///
/// Measured, not assumed. Sampling `metadata().len()` every ~100 µs while
/// compacting pruned databases from 1.6 MB to 68 MB (including a 596-series /
/// 67 MB file with half its rows pruned away, so live pages had to be
/// relocated) showed a peak of exactly the pre-compaction length for every
/// file above ~4 MB. The only growth ever seen was +2 MiB — one redb region —
/// on a 1.6 MB file, i.e. absolute, not proportional. 20% + 128 MiB is ~64x
/// that worst case and leaves room for allocator rounding on a large,
/// fragmented file. If redb ever switches to copy-then-replace, re-measure.
pub(crate) const SPACE_HEADROOM_DIVISOR: u64 = 5; // 20 %
pub(crate) const SPACE_HEADROOM_BYTES: u64 = 128 * 1024 * 1024;

/// Free space the pre-check demands for a database of `apparent` bytes.
pub(crate) fn required_free_bytes(apparent: u64) -> u64 {
    apparent / SPACE_HEADROOM_DIVISOR + SPACE_HEADROOM_BYTES
}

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
    let required = required_free_bytes(apparent);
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

    // Check the filesystem before taking the lock: redb grows the file by whole
    // regions while relocating pages, and discovering a full disk mid-run would
    // leave a half-compacted database behind.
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
            "not enough free space for compact on {}: needs {required} bytes free, {available} available \
             (short by {}); stop ytmon-server first — compaction relocates pages in place and must not \
             be interrupted",
            dir.display(),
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
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;
    use ytmon_core::{Batch, Sample};

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("ytmon-{tag}-{}-{stamp}.db", std::process::id()))
    }

    /// Sample the file length from a second thread while `op` runs. The growth
    /// redb can cause is region-sized (2 MiB) and persists for whole commits,
    /// so a ~100 µs poll catches it; the assertion has 128 MiB of slack anyway.
    fn peak_size_during(path: &Path, op: impl FnOnce() -> Outcome) -> (Outcome, u64) {
        let stop = Arc::new(AtomicBool::new(false));
        let peak = Arc::new(AtomicU64::new(0));
        let (stop_sampler, peak_sampler, sampled) =
            (stop.clone(), peak.clone(), path.to_path_buf());
        let sampler = std::thread::spawn(move || {
            while !stop_sampler.load(Ordering::Relaxed) {
                if let Ok(meta) = std::fs::metadata(&sampled) {
                    peak_sampler.fetch_max(meta.len(), Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_micros(100));
            }
        });
        let outcome = op();
        stop.store(true, Ordering::Relaxed);
        sampler.join().unwrap();
        (outcome, peak.load(Ordering::Relaxed))
    }

    #[test]
    fn space_check_uses_the_measured_headroom_budget() {
        // Budget: 20% of the file + 128 MiB, not a second copy of the file.
        assert_eq!(required_free_bytes(0), SPACE_HEADROOM_BYTES);
        assert_eq!(required_free_bytes(1_000), 200 + SPACE_HEADROOM_BYTES);
        // Exactly the budget passes; one byte less is refused.
        assert_eq!(
            space_check(required_free_bytes(1_000), 1_000),
            SpaceCheck::Enough
        );
        assert_eq!(
            space_check(required_free_bytes(1_000) - 1, 1_000),
            SpaceCheck::NotEnough {
                required: required_free_bytes(1_000),
                available: required_free_bytes(1_000) - 1,
            }
        );
        // CT1166: 1.15 GB database, 926 MB free. The old 2x rule refused this
        // (needs 2.3 GB); the measured budget is ~358 MiB, so it fits.
        let ct1166_free = 926 * 1024 * 1024;
        let ct1166_db = 1_150 * 1024 * 1024;
        assert_eq!(
            space_check(ct1166_free, ct1166_db),
            SpaceCheck::Enough,
            "budget is {} bytes",
            required_free_bytes(ct1166_db)
        );
        assert!(required_free_bytes(ct1166_db) < 384 * 1024 * 1024);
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
    fn compact_shrinks_a_pruned_database_within_the_space_budget() {
        let path = temp_path("compact-shrink");
        let db_path = path.to_str().unwrap();

        // 100 series x 500 points, then drop the older half: redb frees those
        // pages but keeps the file size. 14 days of retention keeps ts >= 250.
        let store = Store::open(db_path).unwrap();
        let mut batch = Batch::new("ct:413", Some(413), 1);
        for t in 0..500i64 {
            for m in 0..100 {
                batch.push(Sample::new(format!("pve.m{m}"), t, t as f64 + m as f64));
            }
        }
        store.ingest_passive(&batch).unwrap();
        let pruned = store.prune(250 + 14 * 86_400, false).unwrap();
        assert_eq!(pruned.raw_rows, 100 * 250);
        let before = store.db_apparent_bytes().unwrap();
        drop(store);

        let (outcome, peak) = peak_size_during(&path, || run(db_path, 8).unwrap());
        assert!(
            outcome.compacted,
            "pruned pages should give redb work to do"
        );
        assert!(outcome.before >= before);
        assert!(
            outcome.after < outcome.before,
            "compaction should shrink the file: {} -> {}",
            outcome.before,
            outcome.after
        );

        // The file may round up to whole regions while pages are relocated,
        // but never by more than the budget the pre-check demands.
        let budget = required_free_bytes(outcome.before);
        assert!(
            peak <= outcome.before + budget,
            "compaction peak {peak} exceeded before + budget ({} + {budget})",
            outcome.before
        );
        println!(
            "compact peak ratio {:.4}: {} -> {peak} bytes, budget {budget}",
            peak as f64 / outcome.before as f64,
            outcome.before
        );

        // The half that survived retention is still readable, the pruned half
        // is gone.
        let reopened = Store::open(db_path).unwrap();
        for m in [0usize, 99] {
            let rows = reopened
                .history(&format!("ct:413|pve.m{m}"), 0, 1_000)
                .unwrap();
            assert_eq!(rows.len(), 250, "series pve.m{m}");
            assert_eq!(rows.first(), Some(&(250, 250.0 + m as f64)));
            assert_eq!(rows.last(), Some(&(499, 499.0 + m as f64)));
        }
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
}
