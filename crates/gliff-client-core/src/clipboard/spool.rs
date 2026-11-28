//! Materializing a remote offer's files in the app's cache.
//!
//! Adapted from upstream `gliff_transport::clipboard::files::fetch_files`,
//! which validates the offer (`validate_files`: safe relative paths, no
//! duplicates, entry and size caps) and streams each file through the
//! transfer engine with its declared size as the cap. Native checks added
//! here, for a macOS volume and a hostile peer:
//!
//! - every nested entry's parent is a directory entry listed before it, so a
//!   file can never stand where a directory is expected;
//! - names that differ only by case are refused (APFS is case-insensitive by
//!   default), and every entry is created exclusively (`create_dir`, and
//!   `O_CREAT | O_EXCL`, which fails on any existing name, a symlink
//!   included), so any other collision, such as Unicode normalization, fails
//!   the paste instead of overwriting an earlier file;
//! - components of at most 255 bytes without control characters, and a
//!   bounded relative path;
//! - the configured byte budget and the free space of the cache volume
//!   (plus a reserve) are checked before anything is fetched, counting the
//!   bytes other pastes of this process have reserved; and all spools of the
//!   process, retired ones included, stay within an aggregate cache budget;
//! - a failed or cancelled paste removes its spool at once.
//!
//! The spool itself is upstream's `Spool` (a fresh `0700` directory, removed
//! when dropped), created under the session's own cache directory.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use gliff_proto::clipboard::{safe_relative_path, top_level, validate_files};
use gliff_proto::{ClipboardFile, ClipboardItem};
use gliff_transport::clipboard::files::{Spool, SPOOL_GRACE};
use gliff_transport::clipboard::progress::Meter;
use gliff_transport::clipboard::{TransferError, Transfers, WriteSink};

use super::{ClipboardConfig, Counters, FetchError};

/// Longest name component macOS file systems accept.
pub const MAX_COMPONENT_BYTES: usize = 255;
/// Longest relative path accepted, leaving room for the cache prefix within
/// `PATH_MAX` (1024).
pub const MAX_RELATIVE_PATH_BYTES: usize = 768;

/// A spool directory, counted while it exists on disk.
pub struct TrackedSpool {
    spool: Spool,
    counters: Arc<Counters>,
}

impl TrackedSpool {
    pub fn create(base: &Path, counters: &Arc<Counters>) -> io::Result<Self> {
        let spool = Spool::create_in(base)?;
        counters.live_spools.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            spool,
            counters: counters.clone(),
        })
    }

    pub fn dir(&self) -> &Path {
        self.spool.dir()
    }
}

impl Drop for TrackedSpool {
    fn drop(&mut self) {
        // `Spool`'s own drop removes the directory right after this.
        self.counters.live_spools.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Bytes being fetched into spools by every session of this process.
static RESERVED: AtomicU64 = AtomicU64::new(0);
/// Bytes held in finished spools (current or retired) of this process.
static RETAINED: AtomicU64 = AtomicU64::new(0);

/// A paste's share of `RESERVED`, given back when it ends.
struct Reservation(u64);

impl Drop for Reservation {
    fn drop(&mut self) {
        RESERVED.fetch_sub(self.0, Ordering::AcqRel);
    }
}

/// An offer's files on disk: the spool and its top-level paths.
pub struct Materialized {
    pub spool: TrackedSpool,
    pub paths: Vec<PathBuf>,
    bytes: u64,
}

impl Drop for Materialized {
    fn drop(&mut self) {
        RETAINED.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[derive(Debug)]
pub enum SpoolError {
    Fetch(TransferError),
    Invalid(String),
    NoSpace { needed: u64, available: u64 },
    CacheFull { limit: u64 },
    Io(io::Error),
}

impl From<SpoolError> for FetchError {
    fn from(e: SpoolError) -> Self {
        match e {
            SpoolError::Fetch(e) => super::clone_error(&e),
            SpoolError::Invalid(reason) => Self::InvalidFiles(reason),
            SpoolError::NoSpace { needed, available } => Self::NoSpace { needed, available },
            SpoolError::CacheFull { limit } => Self::CacheFull { limit },
            SpoolError::Io(e) if super::is_disk_full(&e) => Self::NoSpace {
                needed: 0,
                available: 0,
            },
            SpoolError::Io(e) => Self::Io(e.to_string()),
        }
    }
}

/// Keep a replaced offer's files for upstream's grace period, so an
/// application just handed their paths can still copy them. The end of the
/// session drops the task, and the spool, earlier.
pub fn retire(materialized: Rc<Materialized>) {
    tokio::task::spawn_local(async move {
        tokio::time::sleep(SPOOL_GRACE).await;
        drop(materialized);
    });
}

/// Whether a remote offer's file list may be materialized here: upstream's
/// rules, then the native ones above. Returns the reason for a refusal.
pub fn check_offer(files: &[ClipboardFile], max_bytes: u64) -> Result<(), String> {
    validate_files(files).map_err(|e| e.to_string())?;
    let total: u64 = files.iter().map(|f| f.size).sum();
    if total > max_bytes {
        return Err(format!(
            "files total {total} bytes, over the budget of {max_bytes}"
        ));
    }
    let mut kinds: HashMap<&str, bool> = HashMap::new();
    let mut folded = HashSet::new();
    for f in files {
        if f.path.len() > MAX_RELATIVE_PATH_BYTES {
            return Err(format!("path of {} bytes is too long", f.path.len()));
        }
        for component in f.path.split('/') {
            if component.len() > MAX_COMPONENT_BYTES {
                return Err("a name is longer than 255 bytes".into());
            }
            if component.chars().any(char::is_control) {
                return Err("a name contains control characters".into());
            }
        }
        if !folded.insert(f.path.to_lowercase()) {
            return Err(format!(
                "{:?} differs from another name only by case",
                f.path
            ));
        }
        if let Some((parent, _)) = f.path.rsplit_once('/') {
            if kinds.get(parent) != Some(&true) {
                return Err(format!("{:?} is not inside a listed directory", f.path));
            }
        }
        kinds.insert(&f.path, f.dir);
    }
    Ok(())
}

/// Stream every entry of the offer `serial` into a new spool under the
/// session's directory, after checking it, its budget and the free space.
pub async fn materialize(
    transfers: &Transfers,
    files: &[ClipboardFile],
    serial: u32,
    config: &ClipboardConfig,
    counters: &Arc<Counters>,
    meter: &Meter,
) -> Result<Materialized, SpoolError> {
    check_offer(files, config.max_file_bytes).map_err(SpoolError::Invalid)?;
    let spool = TrackedSpool::create(&config.spool_dir, counters).map_err(SpoolError::Io)?;
    let total: u64 = files.iter().map(|f| f.size).sum();
    // Reserve first, so two pastes cannot both count the same free space.
    let others = RESERVED.fetch_add(total, Ordering::AcqRel);
    let _reservation = Reservation(total);
    if RETAINED
        .load(Ordering::Acquire)
        .saturating_add(others)
        .saturating_add(total)
        > config.max_cache_bytes
    {
        return Err(SpoolError::CacheFull {
            limit: config.max_cache_bytes,
        });
    }
    let needed = total.saturating_add(config.min_free_bytes);
    let available = (config.free_space)(spool.dir())
        .map_err(SpoolError::Io)?
        .saturating_sub(others);
    if available < needed {
        return Err(SpoolError::NoSpace { needed, available });
    }
    for (i, f) in files.iter().enumerate() {
        let rel = safe_relative_path(&f.path).expect("checked");
        let dest = spool.dir().join(rel);
        if f.dir {
            std::fs::create_dir(&dest).map_err(collision)?;
            continue;
        }
        // `create_new` is O_CREAT | O_EXCL: it never opens an existing
        // name and never follows a symlink.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&dest)
            .map_err(collision)?;
        let got = transfers
            .fetch(
                ClipboardItem::File(i as u32),
                serial,
                meter.wrap(WriteSink(tokio::fs::File::from_std(file))),
                Some(f.size),
            )
            .await
            .map_err(SpoolError::Fetch)?;
        if got != f.size {
            return Err(SpoolError::Fetch(TransferError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("got {got} of {} bytes", f.size),
            ))));
        }
    }
    let paths = top_level(files)
        .map(|f| {
            spool
                .dir()
                .join(safe_relative_path(&f.path).expect("checked"))
        })
        .collect();
    RETAINED.fetch_add(total, Ordering::AcqRel);
    Ok(Materialized {
        spool,
        paths,
        bytes: total,
    })
}

fn collision(e: io::Error) -> SpoolError {
    if e.kind() == io::ErrorKind::AlreadyExists {
        SpoolError::Invalid("two names map to the same file on this volume".into())
    } else {
        SpoolError::Io(e)
    }
}
