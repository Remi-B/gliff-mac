//! The clipboard half of the FFI (task 11): records, the delegate, and the
//! session's clipboard thread.
//!
//! Each session with an attached clipboard runs `gliff_client_core`'s engine
//! on its own `gliff-clipboard` thread (a current-thread runtime and a
//! `LocalSet`, as upstream's engine requires), separate from the network
//! runtime and the video delivery thread. Callbacks run on that thread and
//! must return promptly. The thread ends when the session's driver does: every
//! fetch still pending is finished, the session's spool directory is
//! removed, the delegate is released, and only then does the session deliver
//! `on_ended`, so no clipboard callback ever follows it.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gliff_client_core::clipboard::{
    self as core, ClipboardConfig, Commands, Counters, Event, FetchError, FetchResult, PeerLink,
    ProgressState,
};
use gliff_proto::clipboard::MAX_FILES_TOTAL;
use tokio::sync::oneshot;

use crate::types::GliffError;

/// How a session shares the clipboard.
#[derive(Debug, Clone, uniffi::Record)]
pub struct ClipboardOptions {
    /// Whether sharing starts on; `set_clipboard_sharing` changes it.
    pub enabled: bool,
    /// An absolute directory in the app's cache. Pasted files are spooled in
    /// a private per-session directory below it, removed with the session.
    pub cache_directory: String,
    /// Largest total of one offer's files; at most 4 GiB (upstream's cap).
    #[uniffi(default = 4294967296)]
    pub max_file_bytes: u64,
    /// Free space left on the cache volume after a file paste.
    #[uniffi(default = 268435456)]
    pub min_free_bytes: u64,
    /// Most bytes of pasted files the whole app keeps in its cache at once
    /// (replaced selections stay for five minutes).
    #[uniffi(default = 8589934592)]
    pub max_cache_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RemoteClipboardFiles {
    /// One pasted item per top-level name, in offer order.
    pub top_level: Vec<String>,
    pub entries: u32,
    pub total_bytes: u64,
}

/// The server's selection. No mime types and no files: it was cleared.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct RemoteClipboardOffer {
    pub serial: u32,
    pub mime_types: Vec<String>,
    pub files: Option<RemoteClipboardFiles>,
    /// Why the offer's files cannot be pasted here (unsafe or over budget).
    pub files_refused: Option<String>,
}

/// The local selection the native side offers, identified by `generation`
/// (the pasteboard change count).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LocalClipboardOffer {
    pub generation: u64,
    pub mime_types: Vec<String>,
    /// Absolute paths of copied files and directories.
    pub file_paths: Vec<String>,
}

/// The server reads an item or a file of the local offer `generation`.
/// Check that the live pasteboard still holds that offer, then answer an
/// item with `provide_local_clipboard` and a file with
/// `allow_local_clipboard_file`, or refuse with `refuse_local_clipboard`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LocalClipboardRead {
    pub read_id: u64,
    /// One of the offer's own mime types; empty for a file.
    pub mime_type: String,
    pub generation: u64,
    /// For a file: its index in the offer's file list.
    #[uniffi(default = None)]
    pub file_index: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct LocalClipboardOffered {
    pub generation: u64,
    pub serial: u32,
    pub mime_types: u32,
    pub files: u32,
    pub files_refused: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ClipboardFetchError {
    /// The remote clipboard changed or was withdrawn.
    Replaced,
    Disabled,
    Refused,
    TooLarge,
    Busy,
    CacheFull {
        limit: u64,
    },
    NoSpace {
        needed: u64,
        available: u64,
    },
    InvalidFiles {
        reason: String,
    },
    Timeout,
    Disconnected,
    Io {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ClipboardFetchResult {
    Data {
        data: Vec<u8>,
    },
    /// Absolute paths of the pasted top-level items, in offer order.
    Files {
        paths: Vec<String>,
    },
    Failed {
        error: ClipboardFetchError,
    },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum ClipboardTransferState {
    Running,
    Done,
    Cancelled,
    Failed { message: String },
}

/// A fetch lasting more than a second, as upstream reports it.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ClipboardTransfer {
    pub fetch_id: u64,
    /// What is pasted: "text", "PNG image", a file name or "3 items".
    pub label: String,
    pub done: u64,
    pub total: Option<u64>,
    pub percent: Option<u32>,
    /// "12.0 MiB of 40.0 MiB, 3.1 MiB/s".
    pub detail: String,
    pub state: ClipboardTransferState,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, uniffi::Record)]
pub struct ClipboardStats {
    pub enabled: bool,
    pub offers_sent: u64,
    pub empty_offers_sent: u64,
    pub offers_received: u64,
    pub reads_requested: u64,
    pub requests_refused: u64,
    pub fetches_started: u64,
    pub fetches_finished: u64,
    pub active_fetches: u64,
    pub pending_reads: u64,
    pub live_spools: u64,
}

/// Receives one session's clipboard events on its clipboard thread, in
/// order, never after `SessionDelegate::on_ended`. Return promptly.
#[uniffi::export(with_foreign)]
pub trait ClipboardDelegate: Send + Sync {
    fn on_remote_clipboard_offer(&self, offer: RemoteClipboardOffer);
    fn on_local_clipboard_read(&self, read: LocalClipboardRead);
    fn on_local_clipboard_offered(&self, offered: LocalClipboardOffered);
    /// Exactly once per fetch id returned by the session.
    fn on_clipboard_fetch_finished(&self, fetch_id: u64, result: ClipboardFetchResult);
    fn on_clipboard_transfer(&self, transfer: ClipboardTransfer);
}

/// A short sentence for a failed fetch, for the user.
#[uniffi::export]
pub fn clipboard_fetch_error_message(error: &ClipboardFetchError) -> String {
    core_error(error.clone()).to_string()
}

fn core_error(e: ClipboardFetchError) -> FetchError {
    match e {
        ClipboardFetchError::Replaced => FetchError::Replaced,
        ClipboardFetchError::Disabled => FetchError::Disabled,
        ClipboardFetchError::Refused => FetchError::Refused,
        ClipboardFetchError::TooLarge => FetchError::TooLarge,
        ClipboardFetchError::Busy => FetchError::Busy,
        ClipboardFetchError::CacheFull { limit } => FetchError::CacheFull { limit },
        ClipboardFetchError::NoSpace { needed, available } => {
            FetchError::NoSpace { needed, available }
        }
        ClipboardFetchError::InvalidFiles { reason } => FetchError::InvalidFiles(reason),
        ClipboardFetchError::Timeout => FetchError::Timeout,
        ClipboardFetchError::Disconnected => FetchError::Disconnected,
        ClipboardFetchError::Io { message } => FetchError::Io(message),
    }
}

impl From<FetchError> for ClipboardFetchError {
    fn from(e: FetchError) -> Self {
        match e {
            FetchError::Replaced => Self::Replaced,
            FetchError::Disabled => Self::Disabled,
            FetchError::Refused => Self::Refused,
            FetchError::TooLarge => Self::TooLarge,
            FetchError::Busy => Self::Busy,
            FetchError::CacheFull { limit } => Self::CacheFull { limit },
            FetchError::NoSpace { needed, available } => Self::NoSpace { needed, available },
            FetchError::InvalidFiles(reason) => Self::InvalidFiles { reason },
            FetchError::Timeout => Self::Timeout,
            FetchError::Disconnected => Self::Disconnected,
            FetchError::Io(message) => Self::Io { message },
        }
    }
}

impl From<core::ClipboardStats> for ClipboardStats {
    fn from(s: core::ClipboardStats) -> Self {
        Self {
            enabled: s.enabled,
            offers_sent: s.offers_sent,
            empty_offers_sent: s.empty_offers_sent,
            offers_received: s.offers_received,
            reads_requested: s.reads_requested,
            requests_refused: s.requests_refused,
            fetches_started: s.fetches_started,
            fetches_finished: s.fetches_finished,
            active_fetches: s.active_fetches,
            pending_reads: s.pending_reads,
            live_spools: s.live_spools,
        }
    }
}

fn path_string(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

fn dispatch(delegate: &dyn ClipboardDelegate, event: Event) {
    match event {
        Event::RemoteOffer {
            serial,
            mime_types,
            files,
            files_refused,
        } => delegate.on_remote_clipboard_offer(RemoteClipboardOffer {
            serial,
            mime_types,
            files: files.map(|f| RemoteClipboardFiles {
                top_level: f.top_level,
                entries: f.entries,
                total_bytes: f.total_bytes,
            }),
            files_refused,
        }),
        Event::LocalRead {
            read_id,
            mime_type,
            file,
            generation,
        } => delegate.on_local_clipboard_read(LocalClipboardRead {
            read_id,
            mime_type,
            generation,
            file_index: file,
        }),
        Event::LocalOffered {
            generation,
            serial,
            mime_types,
            files,
            files_refused,
        } => delegate.on_local_clipboard_offered(LocalClipboardOffered {
            generation,
            serial,
            mime_types,
            files,
            files_refused,
        }),
        Event::FetchFinished { fetch_id, result } => delegate.on_clipboard_fetch_finished(
            fetch_id,
            match result {
                FetchResult::Data(data) => ClipboardFetchResult::Data { data },
                FetchResult::Files(paths) => ClipboardFetchResult::Files {
                    paths: paths.into_iter().map(path_string).collect(),
                },
                FetchResult::Failed(error) => ClipboardFetchResult::Failed {
                    error: error.into(),
                },
                FetchResult::Cancelled => ClipboardFetchResult::Cancelled,
            },
        ),
        Event::Progress {
            fetch_id,
            progress,
            detail,
        } => delegate.on_clipboard_transfer(ClipboardTransfer {
            fetch_id,
            label: progress.label.clone(),
            done: progress.done,
            total: progress.total,
            percent: progress.percent(),
            detail,
            state: match progress.state {
                ProgressState::Running => ClipboardTransferState::Running,
                ProgressState::Done => ClipboardTransferState::Done,
                ProgressState::Cancelled => ClipboardTransferState::Cancelled,
                ProgressState::Failed(message) => ClipboardTransferState::Failed { message },
            },
        }),
    }
}

/// A clipboard attached to a session that has not started yet.
pub(crate) struct Attached {
    delegate: Arc<dyn ClipboardDelegate>,
    config: ClipboardConfig,
    commands: Commands,
    counters: Arc<Counters>,
    /// Held while a callback runs; once false, no callback starts again.
    open: Arc<Mutex<bool>>,
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

impl Attached {
    pub(crate) fn new(
        delegate: Arc<dyn ClipboardDelegate>,
        options: ClipboardOptions,
    ) -> Result<(Self, core::ClipboardHandle), GliffError> {
        let root = PathBuf::from(&options.cache_directory);
        if !root.is_absolute() || options.cache_directory.chars().any(char::is_control) {
            return Err(GliffError::InvalidOptions {
                message: "the clipboard cache directory must be an absolute path".into(),
            });
        }
        sweep_dead_processes(&root);
        let spool_dir = root
            .join(std::process::id().to_string())
            .join(format!("s{}", NEXT_SESSION.fetch_add(1, Ordering::Relaxed)));
        private_dirs(&root, &spool_dir).map_err(|_| GliffError::InvalidOptions {
            message: "the clipboard cache directory is not a private plain directory".into(),
        })?;
        let (handle, commands, counters) = core::ClipboardHandle::new(options.enabled);
        Ok((
            Self {
                delegate,
                config: ClipboardConfig {
                    enabled: options.enabled,
                    spool_dir,
                    max_file_bytes: options.max_file_bytes.min(MAX_FILES_TOTAL),
                    min_free_bytes: options.min_free_bytes,
                    max_cache_bytes: options.max_cache_bytes,
                    free_space: available_bytes,
                },
                commands,
                counters,
                open: Arc::new(Mutex::new(true)),
            },
            handle,
        ))
    }

    /// The callback gate: once set to false (under its lock), no clipboard
    /// callback runs again, whatever the thread still does.
    pub(crate) fn gate(&self) -> Arc<Mutex<bool>> {
        self.open.clone()
    }

    /// Run the engine on its own thread; the receiver fires once it has
    /// stopped, cleaned up and released the delegate.
    pub(crate) fn spawn(self, link: PeerLink) -> std::io::Result<oneshot::Receiver<()>> {
        let (done_tx, done_rx) = oneshot::channel();
        std::thread::Builder::new()
            .name("gliff-clipboard".into())
            .spawn(move || {
                let Self {
                    delegate,
                    config,
                    commands,
                    counters,
                    open,
                } = self;
                let spool_dir = config.spool_dir.clone();
                if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    let local = tokio::task::LocalSet::new();
                    let events = delegate.clone();
                    local.block_on(
                        &rt,
                        core::run(config, link, commands, counters, move |event| {
                            let open = open.lock().unwrap_or_else(|e| e.into_inner());
                            if *open {
                                dispatch(events.as_ref(), event)
                            }
                        }),
                    );
                    // Dropping the set drops retired spools and serves.
                    drop(local);
                    rt.shutdown_timeout(Duration::from_secs(2));
                }
                let _ = std::fs::remove_dir_all(&spool_dir);
                if let Some(parent) = spool_dir.parent() {
                    // Only once empty: other sessions of this process may
                    // still use it.
                    let _ = std::fs::remove_dir(parent);
                }
                drop(delegate);
                let _ = done_tx.send(());
            })?;
        Ok(done_rx)
    }
}

/// Creates the cache root and the session's directory (`0700` for the parts
/// Gliff owns) and checks that none of them is a symlink or another kind of
/// file, so spools cannot be redirected elsewhere.
fn private_dirs(root: &Path, session: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    let plain = |dir: &Path| -> std::io::Result<()> {
        if std::fs::symlink_metadata(dir)?.is_dir() {
            Ok(())
        } else {
            Err(std::io::Error::other("not a plain directory"))
        }
    };
    std::fs::create_dir_all(root)?;
    plain(root)?;
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    // Each level is checked before anything is created inside it.
    for dir in [session.parent().unwrap_or(root), session] {
        match builder.create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        plain(dir)?;
    }
    Ok(())
}

/// Bytes available to this user on the volume holding `dir`.
fn available_bytes(dir: &Path) -> std::io::Result<u64> {
    let stat = rustix::fs::statvfs(dir)?;
    Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Remove the per-process spool directories of processes that no longer
/// run (a killed app never cleans up). Upstream's own sweep reads `/proc`,
/// which macOS lacks, so each process gets its own directory.
fn sweep_dead_processes(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let ours = std::process::id();
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == ours || pid == 0 {
            continue;
        }
        let alive = match rustix::process::Pid::from_raw(pid as i32) {
            // EPERM: it runs, as another user.
            Some(p) => !matches!(
                rustix::process::test_kill_process(p),
                Err(rustix::io::Errno::SRCH)
            ),
            None => true,
        };
        if !alive {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests;
