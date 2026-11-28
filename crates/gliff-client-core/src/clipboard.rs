//! The shared clipboard of one session (task 11).
//!
//! Adapted from upstream `crates/gliff/src/clipboard.rs` (`Bridge`): the
//! same offer, serial and revocation rules, without its GTK half. The wire
//! messages, chunking, ack window, size caps, spool directory and progress
//! jobs are upstream's `gliff_proto::clipboard` and
//! `gliff_transport::clipboard`, used unchanged; there is no second clipboard
//! protocol here.
//!
//! The engine runs on one thread inside a tokio `LocalSet`, as upstream's
//! does (its transfer engine is `Rc`-based). The session driver hands it the
//! server's clipboard messages and writes the engine's outbound messages
//! after its own control and frame feedback. The native side talks to it
//! through a [`ClipboardHandle`] (commands, any thread, never blocking) and
//! receives [`Event`]s on the engine thread.
//!
//! Local to server: the native side reports each local selection with
//! [`Command::OfferLocal`]; the engine lists its files off the thread, gives
//! it a fresh serial and sends the offer. A server request against the
//! current serial becomes [`Event::LocalRead`]; the native side answers it
//! with [`Command::ProvideLocal`]. A file is served from disk here. Every
//! local change first revokes the current offer, so nothing copied earlier
//! stays readable.
//!
//! Server to local: a server offer becomes [`Event::RemoteOffer`]. A paste
//! fetches one item ([`Command::Fetch`]) into memory, bounded by upstream's
//! `MAX_ITEM`, or every file of the offer into a private spool directory
//! (see [`spool`]). A replaced offer cancels the fetches made against it.
//!
//! Sharing can be switched off at any time: the engine then withdraws what
//! it offered, cancels its fetches, refuses every request and ignores the
//! server's offers. Started disabled, it sends nothing at all except the
//! `Abort`s that refuse requests.

pub mod spool;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bytes::Bytes;
use gliff_proto::clipboard::{
    forwardable_mimes, is_file_mime, resolve_mime, top_level, CHUNK, MAX_ITEM,
};
use gliff_proto::{ClipboardFile, ClipboardItem, ClipboardMsg};
use gliff_transport::clipboard::files::{list_files, LocalFiles};
use gliff_transport::clipboard::progress::{describe, describe_files, describe_mime, Jobs};
pub use gliff_transport::clipboard::progress::{Progress, State as ProgressState};
use gliff_transport::clipboard::{
    ChunkSink, ChunkSource, Event as PeerEvent, Outbound, ReadSource, TransferError, Transfers,
};
use tokio::sync::{mpsc, OnceCell};

use crate::session::ControlError;
use spool::{Materialized, SpoolError};

/// Commands carrying data waiting for the engine (offers, reads, fetches);
/// beyond this one fails with `Busy`. Revocation, withdrawal, opt-out and
/// cancellation use an unbounded queue and never fail.
pub const COMMAND_QUEUE: usize = 64;
/// Server clipboard messages and payload bytes waiting for the engine. The
/// session never waits for the engine: a server that exceeds this ends the
/// session (upstream's ack window keeps a well-behaved one far below it).
pub const PEER_QUEUE_MESSAGES: u64 = 1024;
pub const PEER_QUEUE_BYTES: u64 = 16 << 20;
/// Server requests served at once; more are refused.
pub const MAX_SERVES: usize = 4;
/// Bytes handed to serves and not yet sent, across this session's serves.
pub const MAX_SERVE_BYTES: u64 = 64 << 20;
/// Fetches running at once; more fail with `Busy`.
pub const MAX_FETCHES: usize = 8;

/// The configuration of one session's clipboard.
#[derive(Debug, Clone)]
pub struct ClipboardConfig {
    /// Whether sharing starts enabled ([`Command::SetEnabled`] changes it).
    pub enabled: bool,
    /// Where this session's spool directories are created: a private,
    /// per-session directory in the app's cache, removed with the session.
    pub spool_dir: PathBuf,
    /// Largest sum of file sizes accepted from one offer; at most upstream's
    /// `MAX_FILES_TOTAL`.
    pub max_file_bytes: u64,
    /// Free space that must remain on the cache volume after a file paste.
    pub min_free_bytes: u64,
    /// Most bytes all sessions of this process keep in spools at once,
    /// retired ones included.
    pub max_cache_bytes: u64,
    /// Bytes available to this user on the volume holding a directory
    /// (`statvfs` on the native side).
    pub free_space: fn(&std::path::Path) -> io::Result<u64>,
}

/// What a remote offer's file list holds, for the native side.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilesSummary {
    /// The top-level names, in offer order: one pasted item each.
    pub top_level: Vec<String>,
    pub entries: u32,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchKind {
    /// One in-memory item by mime type.
    Mime(String),
    /// Every file of the offer.
    Files,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The offer was replaced or withdrawn, or never existed.
    Replaced,
    /// Sharing is switched off.
    Disabled,
    /// The server refused or aborted the transfer.
    Refused,
    /// Over the item cap or the file budget.
    TooLarge,
    /// Too many fetches at once.
    Busy,
    /// Pasted files already fill the clipboard cache budget.
    CacheFull {
        limit: u64,
    },
    /// The cache volume lacks room for the files plus the reserve.
    NoSpace {
        needed: u64,
        available: u64,
    },
    /// The offer's file metadata is unsafe or inconsistent.
    InvalidFiles(String),
    /// No progress for upstream's idle timeout.
    Timeout,
    /// The session ended.
    Disconnected,
    Io(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Replaced => write!(f, "the remote clipboard changed"),
            Self::Disabled => write!(f, "clipboard sharing is off"),
            Self::Refused => write!(f, "the server refused the transfer"),
            Self::TooLarge => write!(f, "the item is larger than the clipboard limit"),
            Self::Busy => write!(f, "too many clipboard transfers at once"),
            Self::CacheFull { limit } => write!(
                f,
                "earlier pasted files fill the clipboard cache ({}); paste them again later",
                gliff_transport::clipboard::progress::human_bytes(*limit)
            ),
            Self::NoSpace { needed, available } => write!(
                f,
                "not enough disk space: {} needed, {} available",
                gliff_transport::clipboard::progress::human_bytes(*needed),
                gliff_transport::clipboard::progress::human_bytes(*available)
            ),
            Self::InvalidFiles(reason) => write!(f, "unsafe file list: {reason}"),
            Self::Timeout => write!(f, "the transfer stopped making progress"),
            Self::Disconnected => write!(f, "the session ended"),
            Self::Io(message) => write!(f, "{message}"),
        }
    }
}

fn is_disk_full(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::StorageFull || e.raw_os_error() == Some(28)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchResult {
    Data(Vec<u8>),
    /// Absolute paths of the top-level entries, in offer order.
    Files(Vec<PathBuf>),
    Failed(FetchError),
    Cancelled,
}

/// What the native side must act on, on the engine thread, in order.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// The server's selection changed. Empty mime types and no files mean
    /// it was cleared or holds nothing forwardable.
    RemoteOffer {
        serial: u32,
        mime_types: Vec<String>,
        files: Option<FilesSummary>,
        /// Why the offer's files are not offered locally.
        files_refused: Option<String>,
    },
    /// The server reads `mime_type`, or the file at `file` (an index into
    /// the offer's paths), from the local offer of `generation`. Answer an
    /// item with [`Command::ProvideLocal`] and a file with
    /// [`Command::AllowFile`] (or `ProvideLocal` with `None` to refuse),
    /// after checking the live pasteboard still holds that offer.
    LocalRead {
        read_id: u64,
        mime_type: String,
        file: Option<u32>,
        generation: u64,
    },
    /// The local offer of `generation` went to the server.
    LocalOffered {
        generation: u64,
        serial: u32,
        mime_types: u32,
        files: u32,
        /// Why its files were not offered (too many, too large, unreadable).
        files_refused: Option<String>,
    },
    /// Exactly once per accepted fetch.
    FetchFinished { fetch_id: u64, result: FetchResult },
    /// A fetch lasting longer than upstream's quiet period, at its cadence,
    /// then its final state.
    Progress {
        fetch_id: u64,
        progress: Progress,
        detail: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    SetEnabled(bool),
    /// The local selection changed to these mime types and files. Revokes
    /// the current offer first; empty lists withdraw it.
    OfferLocal {
        generation: u64,
        mime_types: Vec<String>,
        paths: Vec<PathBuf>,
    },
    /// The local clipboard changed to something not offered (the server's
    /// own selection): refuse requests against the current offer.
    RevokeLocal,
    /// The session no longer owns the local clipboard: revoke, and tell the
    /// server to drop what it advertised for us.
    WithdrawLocal,
    /// The bytes of a [`Event::LocalRead`], or `None` to refuse it.
    ProvideLocal {
        read_id: u64,
        data: Option<Vec<u8>>,
    },
    /// The file of a [`Event::LocalRead`] may be served.
    AllowFile(u64),
    Fetch {
        fetch_id: u64,
        serial: u32,
        kind: FetchKind,
    },
    CancelFetch(u64),
}

/// Counters and gauges for tests and diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClipboardStats {
    pub offers_sent: u64,
    pub empty_offers_sent: u64,
    pub offers_received: u64,
    pub reads_requested: u64,
    pub requests_refused: u64,
    pub fetches_started: u64,
    pub fetches_finished: u64,
    /// Fetches accepted and not finished, now.
    pub active_fetches: u64,
    /// Local reads waiting for the native side, now.
    pub pending_reads: u64,
    /// Spool directories on disk, now.
    pub live_spools: u64,
    pub enabled: bool,
}

#[derive(Default)]
pub struct Counters {
    offers_sent: AtomicU64,
    empty_offers_sent: AtomicU64,
    offers_received: AtomicU64,
    reads_requested: AtomicU64,
    requests_refused: AtomicU64,
    fetches_started: AtomicU64,
    fetches_finished: AtomicU64,
    active_fetches: AtomicU64,
    pending_reads: AtomicU64,
    pub(crate) live_spools: AtomicU64,
    enabled: AtomicU64,
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

/// What the native side has invalidated, visible to the engine at once,
/// before (and whether or not) the command saying so is processed: a local
/// offer is served only while sharing is on and no revocation, withdrawal or
/// newer offer happened since it was made, checked again before each chunk.
#[derive(Debug, Default)]
pub struct Gate {
    disabled: std::sync::atomic::AtomicBool,
    epoch: AtomicU64,
}

impl Gate {
    fn invalidate(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn allows(&self, epoch: u64) -> bool {
        !self.disabled.load(Ordering::Acquire) && self.epoch.load(Ordering::Acquire) == epoch
    }
}

/// The engine's ends of [`ClipboardHandle`].
pub struct Commands {
    /// Each with the gate's epoch for an offer (0 otherwise).
    data: mpsc::Receiver<(Command, u64)>,
    control: mpsc::UnboundedReceiver<Command>,
    gate: Arc<Gate>,
}

/// The thread-safe side of one session's clipboard. Every method returns at
/// once; results arrive as [`Event`]s.
pub struct ClipboardHandle {
    data: mpsc::Sender<(Command, u64)>,
    control: mpsc::UnboundedSender<Command>,
    gate: Arc<Gate>,
    next_fetch: AtomicU64,
    counters: Arc<Counters>,
}

impl ClipboardHandle {
    /// A handle and the command receiver for [`run`].
    pub fn new(enabled: bool) -> (Self, Commands, Arc<Counters>) {
        let (data, data_rx) = mpsc::channel(COMMAND_QUEUE);
        let (control, control_rx) = mpsc::unbounded_channel();
        let gate = Arc::new(Gate::default());
        gate.disabled.store(!enabled, Ordering::Release);
        let counters = Arc::new(Counters::default());
        counters.enabled.store(enabled as u64, Ordering::Relaxed);
        (
            Self {
                data,
                control,
                gate: gate.clone(),
                next_fetch: AtomicU64::new(1),
                counters: counters.clone(),
            },
            Commands {
                data: data_rx,
                control: control_rx,
                gate,
            },
            counters,
        )
    }

    /// Queue a command. Invalidations take effect in the gate first, and
    /// go through a queue that never refuses them.
    pub fn send(&self, command: Command) -> Result<(), ControlError> {
        let closed = || ControlError::NotRunning;
        match command {
            Command::SetEnabled(enabled) => {
                self.gate.disabled.store(!enabled, Ordering::Release);
                self.gate.invalidate();
                self.control.send(command).map_err(|_| closed())
            }
            Command::RevokeLocal | Command::WithdrawLocal => {
                self.gate.invalidate();
                self.control.send(command).map_err(|_| closed())
            }
            Command::CancelFetch(_) => self.control.send(command).map_err(|_| closed()),
            Command::OfferLocal { .. } => {
                // The previous offer is invalid from now on, even if this
                // one cannot be queued; this one is valid until the next.
                let epoch = self.gate.invalidate();
                self.try_data(command, epoch)
            }
            other => self.try_data(other, 0),
        }
    }

    fn try_data(&self, command: Command, epoch: u64) -> Result<(), ControlError> {
        self.data.try_send((command, epoch)).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => ControlError::Busy,
            mpsc::error::TrySendError::Closed(_) => ControlError::NotRunning,
        })
    }

    /// Start a fetch; its outcome arrives as [`Event::FetchFinished`] with
    /// the returned id.
    pub fn fetch(&self, serial: u32, kind: FetchKind) -> Result<u64, ControlError> {
        let fetch_id = self.next_fetch.fetch_add(1, Ordering::Relaxed);
        self.send(Command::Fetch {
            fetch_id,
            serial,
            kind,
        })?;
        Ok(fetch_id)
    }

    pub fn stats(&self) -> ClipboardStats {
        let c = &self.counters;
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        ClipboardStats {
            offers_sent: get(&c.offers_sent),
            empty_offers_sent: get(&c.empty_offers_sent),
            offers_received: get(&c.offers_received),
            reads_requested: get(&c.reads_requested),
            requests_refused: get(&c.requests_refused),
            fetches_started: get(&c.fetches_started),
            fetches_finished: get(&c.fetches_finished),
            active_fetches: get(&c.active_fetches),
            pending_reads: get(&c.pending_reads),
            live_spools: get(&c.live_spools),
            enabled: get(&c.enabled) != 0,
        }
    }
}

/// Server clipboard messages queued for the engine, shared with the driver,
/// which never waits for room: over budget, it ends the session instead.
#[derive(Debug, Default)]
pub struct InboundBudget {
    messages: AtomicU64,
    bytes: AtomicU64,
}

impl InboundBudget {
    /// Count a message of `len` payload bytes in; false when over budget.
    pub fn admit(&self, len: usize) -> bool {
        let messages = self.messages.fetch_add(1, Ordering::AcqRel) + 1;
        let bytes = self.bytes.fetch_add(len as u64, Ordering::AcqRel) + len as u64;
        messages <= PEER_QUEUE_MESSAGES && bytes <= PEER_QUEUE_BYTES
    }

    pub fn release(&self, len: usize) {
        self.messages.fetch_sub(1, Ordering::AcqRel);
        self.bytes.fetch_sub(len as u64, Ordering::AcqRel);
    }
}

/// The engine's ends of the session driver's clipboard link.
pub struct PeerLink {
    /// Server messages, with the `Data` payload (empty otherwise).
    pub from_server: mpsc::UnboundedReceiver<(ClipboardMsg, Bytes)>,
    pub budget: Arc<InboundBudget>,
    /// Messages for the server; the driver writes them.
    pub to_server: Outbound,
}

/// Run one session's clipboard until the driver drops its end of `link`.
/// Must run inside a `LocalSet`. Every fetch still pending or queued at the
/// end is finished with [`FetchError::Disconnected`]; spools are removed
/// when the `LocalSet` is dropped.
pub async fn run(
    config: ClipboardConfig,
    link: PeerLink,
    commands: Commands,
    counters: Arc<Counters>,
    events: impl Fn(Event) + 'static,
) {
    let PeerLink {
        mut from_server,
        budget,
        to_server,
    } = link;
    let Commands {
        mut data,
        mut control,
        gate,
    } = commands;
    let engine = Engine::new(config, to_server, counters, gate, Rc::new(events));
    let (mut data_open, mut control_open) = (true, true);
    loop {
        tokio::select! {
            biased;
            // Invalidations first, ahead of offers and reads queued earlier.
            command = control.recv(), if control_open => match command {
                Some(command) => engine.on_command(command, 0),
                None => control_open = false,
            },
            msg = from_server.recv() => match msg {
                Some((msg, payload)) => {
                    budget.release(payload.len());
                    engine.on_peer_msg(msg, payload);
                }
                None => break,
            },
            command = data.recv(), if data_open => match command {
                Some((command, epoch)) => engine.on_command(command, epoch),
                None => data_open = false,
            },
        }
    }
    // Answer every fetch still queued: its id was handed out.
    data.close();
    control.close();
    while let Ok((command, _)) = data.try_recv() {
        if let Command::Fetch { fetch_id, .. } = command {
            engine.refuse_fetch(fetch_id, FetchError::Disconnected);
        }
    }
    engine.shutdown();
}

/// One server request being served (or awaiting the native side), counted
/// against [`MAX_SERVES`] and [`MAX_SERVE_BYTES`] until dropped.
struct Slot {
    serves: Rc<Cell<usize>>,
    bytes: Rc<Cell<u64>>,
    held: Rc<Cell<u64>>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.serves.set(self.serves.get() - 1);
        self.bytes.set(self.bytes.get() - self.held.get());
    }
}

/// A served item's source, checked against the gate before each chunk, so
/// nothing of a revoked or disabled offer is handed to the writer after the
/// native side said so, even before the engine processed the command.
struct Gated<S> {
    inner: S,
    gate: Arc<Gate>,
    epoch: u64,
    pending: Option<Bytes>,
    _slot: Slot,
}

impl<S: ChunkSource> ChunkSource for Gated<S> {
    async fn next(&mut self) -> io::Result<Option<Bytes>> {
        if !self.gate.allows(self.epoch) {
            return Err(io::Error::other("the local offer was revoked"));
        }
        let mut chunk = match self.pending.take() {
            Some(chunk) => chunk,
            None => match self.inner.next().await? {
                Some(chunk) => chunk,
                None => return Ok(None),
            },
        };
        if chunk.len() > CHUNK {
            self.pending = Some(chunk.split_off(CHUNK));
        }
        Ok(Some(chunk))
    }
}

/// A local read waiting for the native side.
enum PendingRead {
    Item {
        reply: mpsc::Sender<io::Result<Bytes>>,
        held: Rc<Cell<u64>>,
    },
    File {
        id: u32,
        serial: u32,
        index: usize,
        slot: Slot,
    },
}

/// What a listed file or directory was, to check that the one opened to
/// serve it is the same.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    dev: u64,
    ino: u64,
    len: u64,
    dir: bool,
}

/// Identities of the listed paths; symlinks and special files are refused.
fn identities(files: &LocalFiles) -> Result<Vec<Identity>, String> {
    use std::os::unix::fs::MetadataExt;
    files
        .entries
        .iter()
        .zip(&files.paths)
        .map(|(entry, path)| {
            let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                return Err("symbolic links are not shared".into());
            }
            if entry.dir != meta.is_dir() || (!entry.dir && !meta.is_file()) {
                return Err("only regular files and directories are shared".into());
            }
            if !entry.dir && meta.len() != entry.size {
                return Err("a file changed while it was listed".into());
            }
            Ok(Identity {
                dev: meta.dev(),
                ino: meta.ino(),
                len: meta.len(),
                dir: entry.dir,
            })
        })
        .collect()
}

/// Opens a listed file and checks, on the open descriptor, that it is still
/// the regular file that was listed (same device, inode and size), so a
/// path replaced by another file or a symlink since is never served. The
/// stream is capped at the listed size.
async fn open_listed(
    path: &std::path::Path,
    listed: Identity,
) -> io::Result<ReadSource<tokio::io::Take<tokio::fs::File>>> {
    use std::os::unix::fs::MetadataExt;
    use tokio::io::AsyncReadExt;
    let file = tokio::fs::File::open(path).await?;
    let meta = file.metadata().await?;
    if listed.dir
        || !meta.is_file()
        || meta.dev() != listed.dev
        || meta.ino() != listed.ino
        || meta.len() != listed.len
    {
        return Err(io::Error::other("the file changed since it was copied"));
    }
    Ok(ReadSource(file.take(listed.len)))
}

struct PendingFetch {
    job: u32,
    serial: u32,
}

#[derive(Default)]
struct Remote {
    serial: Option<u32>,
    files: Vec<ClipboardFile>,
    /// The files once materialized; filled at most once per offer.
    materialized: Rc<OnceCell<Rc<Materialized>>>,
}

struct Engine {
    transfers: Transfers,
    jobs: Jobs,
    events: Rc<dyn Fn(Event)>,
    counters: Arc<Counters>,
    config: ClipboardConfig,
    enabled: Cell<bool>,
    gate: Arc<Gate>,
    /// The gate epoch of the current local offer.
    offer_epoch: Cell<u64>,
    // The local selection, as upstream's `Bridge`.
    /// None while nothing local is offered. Shared with file opens in
    /// flight, which check it again before serving.
    local_serial: Rc<Cell<Option<u32>>>,
    /// Kept across revocations so a new offer never reuses a serial.
    last_serial: Cell<u32>,
    local_mimes: RefCell<Vec<String>>,
    local_files: RefCell<LocalFiles>,
    local_ids: RefCell<Vec<Identity>>,
    local_generation: Cell<u64>,
    /// Bumped per offer and revocation, so a slow file listing for a stale
    /// offer is dropped.
    offer_token: Rc<Cell<u64>>,
    /// Whether the last offer sent was non-empty: a withdrawal then sends an
    /// empty one, and otherwise nothing.
    advertised: Rc<Cell<bool>>,
    reads: RefCell<HashMap<u64, PendingRead>>,
    next_read: Cell<u64>,
    serves: Rc<Cell<usize>>,
    serve_bytes: Rc<Cell<u64>>,
    // The server's selection.
    remote: RefCell<Remote>,
    fetches: Rc<RefCell<HashMap<u64, PendingFetch>>>,
}

impl Engine {
    fn new(
        config: ClipboardConfig,
        out: Outbound,
        counters: Arc<Counters>,
        gate: Arc<Gate>,
        events: Rc<dyn Fn(Event)>,
    ) -> Rc<Self> {
        let fetches: Rc<RefCell<HashMap<u64, PendingFetch>>> = Rc::default();
        let jobs = {
            let fetches = fetches.clone();
            let events = events.clone();
            Jobs::new(move |job, progress| {
                let fetch_id = fetches
                    .borrow()
                    .iter()
                    .find_map(|(id, f)| (f.job == job).then_some(*id));
                if let Some(fetch_id) = fetch_id {
                    let detail = describe(&progress);
                    events(Event::Progress {
                        fetch_id,
                        progress,
                        detail,
                    });
                }
            })
        };
        let enabled = config.enabled;
        Rc::new(Self {
            transfers: Transfers::new(out, gliff_transport::clipboard::Side::Client),
            jobs,
            events,
            counters,
            config,
            enabled: Cell::new(enabled),
            gate,
            offer_epoch: Cell::new(0),
            local_serial: Rc::new(Cell::new(None)),
            last_serial: Cell::new(0),
            local_mimes: RefCell::default(),
            local_files: RefCell::default(),
            local_ids: RefCell::default(),
            local_generation: Cell::new(0),
            offer_token: Rc::new(Cell::new(0)),
            advertised: Rc::new(Cell::new(false)),
            reads: RefCell::default(),
            next_read: Cell::new(1),
            serves: Rc::new(Cell::new(0)),
            serve_bytes: Rc::new(Cell::new(0)),
            remote: RefCell::default(),
            fetches,
        })
    }

    fn emit(&self, event: Event) {
        (self.events)(event);
    }

    fn on_peer_msg(self: &Rc<Self>, msg: ClipboardMsg, payload: Bytes) {
        match self.transfers.on_msg(msg, payload) {
            Some(PeerEvent::Offer {
                serial,
                mime_types,
                files,
            }) => self.on_remote_offer(serial, mime_types, files),
            Some(PeerEvent::Request { id, serial, item }) => self.on_request(id, serial, item),
            None => {}
        }
    }

    fn refuse(&self, id: u32) {
        bump(&self.counters.requests_refused);
        self.transfers.refuse(id);
    }

    /// Whether the current local offer may still be served.
    fn offer_current(&self, serial: u32) -> bool {
        self.enabled.get()
            && self.local_serial.get() == Some(serial)
            && self.gate.allows(self.offer_epoch.get())
    }

    fn slot(&self) -> Option<Slot> {
        if self.serves.get() >= MAX_SERVES {
            return None;
        }
        self.serves.set(self.serves.get() + 1);
        Some(Slot {
            serves: self.serves.clone(),
            bytes: self.serve_bytes.clone(),
            held: Rc::new(Cell::new(0)),
        })
    }

    fn gated<S: ChunkSource>(&self, inner: S, slot: Slot) -> Gated<S> {
        Gated {
            inner,
            gate: self.gate.clone(),
            epoch: self.offer_epoch.get(),
            pending: None,
            _slot: slot,
        }
    }

    fn on_request(self: &Rc<Self>, id: u32, serial: u32, item: ClipboardItem) {
        if !self.offer_current(serial) {
            self.refuse(id);
            return;
        }
        self.prune_reads();
        let read_id = self.next_read.get();
        let generation = self.local_generation.get();
        match item {
            ClipboardItem::Mime(requested) => {
                // Only the offer's own types: the local clipboard may hold
                // others deliberately left out (sensitive or unsupported).
                let Some(actual) =
                    resolve_mime(&requested, &self.local_mimes.borrow()).map(str::to_owned)
                else {
                    self.refuse(id);
                    return;
                };
                // At most MAX_SERVES at once, whatever ids the server picks.
                let Some(slot) = self.slot() else {
                    self.refuse(id);
                    return;
                };
                self.next_read.set(read_id + 1);
                let (reply, source) = mpsc::channel::<io::Result<Bytes>>(2);
                let held = slot.held.clone();
                self.reads
                    .borrow_mut()
                    .insert(read_id, PendingRead::Item { reply, held });
                self.transfers.serve(id, self.gated(source, slot));
                self.note_read();
                self.emit(Event::LocalRead {
                    read_id,
                    mime_type: actual,
                    file: None,
                    generation,
                });
            }
            ClipboardItem::File(index) => {
                let index = index as usize;
                let is_file = self
                    .local_ids
                    .borrow()
                    .get(index)
                    .is_some_and(|identity| !identity.dir);
                if !is_file {
                    self.refuse(id);
                    return;
                }
                let Some(slot) = self.slot() else {
                    self.refuse(id);
                    return;
                };
                self.next_read.set(read_id + 1);
                // The native side checks the live pasteboard first.
                self.reads.borrow_mut().insert(
                    read_id,
                    PendingRead::File {
                        id,
                        serial,
                        index,
                        slot,
                    },
                );
                self.note_read();
                self.emit(Event::LocalRead {
                    read_id,
                    mime_type: String::new(),
                    file: Some(index as u32),
                    generation,
                });
            }
        }
    }

    fn note_read(&self) {
        bump(&self.counters.reads_requested);
        self.counters
            .pending_reads
            .store(self.reads.borrow().len() as u64, Ordering::Relaxed);
    }

    fn allow_file(self: &Rc<Self>, read_id: u64) {
        let pending = self.reads.borrow_mut().remove(&read_id);
        self.prune_reads();
        let Some(PendingRead::File {
            id,
            serial,
            index,
            slot,
        }) = pending
        else {
            return;
        };
        let listed = self.local_ids.borrow().get(index).copied();
        let path = self.local_files.borrow().paths.get(index).cloned();
        let (Some(listed), Some(path)) = (listed, path) else {
            self.refuse(id);
            return;
        };
        if !self.offer_current(serial) {
            self.refuse(id);
            return;
        }
        let engine = self.clone();
        tokio::task::spawn_local(async move {
            let opened = open_listed(&path, listed).await;
            // A revocation while the file opened has nothing to abort yet,
            // so it is caught here instead.
            if !engine.offer_current(serial) {
                engine.refuse(id);
                return;
            }
            match opened {
                Ok(source) => engine.transfers.serve(id, engine.gated(source, slot)),
                Err(_) => engine.refuse(id),
            }
        });
    }

    /// Forget reads whose serve ended (aborted, timed out or revoked).
    fn prune_reads(&self) {
        self.reads.borrow_mut().retain(|_, read| match read {
            PendingRead::Item { reply, .. } => !reply.is_closed(),
            PendingRead::File { .. } => true,
        });
        self.counters
            .pending_reads
            .store(self.reads.borrow().len() as u64, Ordering::Relaxed);
    }

    fn on_command(self: &Rc<Self>, command: Command, epoch: u64) {
        match command {
            Command::SetEnabled(enabled) => self.set_enabled(enabled),
            Command::OfferLocal {
                generation,
                mime_types,
                paths,
            } => self.offer_local(epoch, generation, mime_types, paths),
            Command::AllowFile(read_id) => self.allow_file(read_id),
            Command::RevokeLocal => self.revoke_local(),
            Command::WithdrawLocal => self.withdraw_local(),
            Command::ProvideLocal { read_id, data } => self.provide_local(read_id, data),
            Command::Fetch {
                fetch_id,
                serial,
                kind,
            } => self.fetch(fetch_id, serial, kind),
            Command::CancelFetch(fetch_id) => {
                let job = self.fetches.borrow().get(&fetch_id).map(|f| f.job);
                if let Some(job) = job {
                    self.jobs.cancel(job);
                    self.finish_fetch(fetch_id, FetchResult::Cancelled);
                }
            }
        }
    }

    fn set_enabled(self: &Rc<Self>, enabled: bool) {
        if self.enabled.replace(enabled) == enabled {
            return;
        }
        self.counters
            .enabled
            .store(enabled as u64, Ordering::Relaxed);
        if !enabled {
            self.withdraw_local();
            self.cancel_fetches(|_| true, FetchResult::Failed(FetchError::Disabled));
            self.replace_remote(None, Vec::new());
        }
    }

    // MARK: Local selection (upstream `Bridge::on_ui`)

    fn revoke_local(&self) {
        self.offer_token.set(self.offer_token.get() + 1);
        self.local_serial.set(None);
        self.local_mimes.borrow_mut().clear();
        *self.local_files.borrow_mut() = LocalFiles::default();
        self.local_ids.borrow_mut().clear();
        // Dropping the replies ends the serves reading them.
        self.reads.borrow_mut().clear();
        self.counters.pending_reads.store(0, Ordering::Relaxed);
        self.transfers.abort_serving();
    }

    fn withdraw_local(&self) {
        self.revoke_local();
        if self.advertised.replace(false) {
            self.send_offer(Vec::new(), Vec::new());
        }
    }

    fn send_offer(&self, mime_types: Vec<String>, files: Vec<ClipboardFile>) -> u32 {
        let serial = self.last_serial.get().wrapping_add(1);
        self.last_serial.set(serial);
        let empty = mime_types.is_empty() && files.is_empty();
        if empty {
            bump(&self.counters.empty_offers_sent);
        } else {
            bump(&self.counters.offers_sent);
        }
        let transfers = self.transfers.clone();
        tokio::task::spawn_local(async move {
            let _ = transfers
                .send(ClipboardMsg::Offer {
                    serial,
                    mime_types,
                    files,
                })
                .await;
        });
        serial
    }

    fn offer_local(
        self: &Rc<Self>,
        epoch: u64,
        generation: u64,
        mime_types: Vec<String>,
        paths: Vec<PathBuf>,
    ) {
        self.revoke_local();
        // Disabled, or already superseded by a later revocation or offer.
        if !self.enabled.get() || !self.gate.allows(epoch) {
            return;
        }
        let offered = forwardable_mimes(&mime_types);
        if offered.is_empty() && paths.is_empty() {
            // Nothing forwardable (or a sensitive selection): only tell the
            // server to drop what it still advertises for us.
            if self.advertised.replace(false) {
                self.send_offer(Vec::new(), Vec::new());
            }
            return;
        }
        let token = self.offer_token.get();
        let engine = self.clone();
        tokio::task::spawn_local(async move {
            let (files, ids, files_refused) = if paths.is_empty() {
                (LocalFiles::default(), Vec::new(), None)
            } else {
                // The walk reads metadata for up to 10,000 entries: off the
                // engine thread, as upstream does. Each path's identity is
                // kept, so the one served is the one listed.
                let listed = tokio::task::spawn_blocking(move || {
                    let files = list_files(&paths).map_err(|e| e.to_string())?;
                    let ids = identities(&files)?;
                    Ok::<_, String>((files, ids))
                })
                .await;
                match listed {
                    Ok(Ok((files, ids))) => (files, ids, None),
                    Ok(Err(e)) => (LocalFiles::default(), Vec::new(), Some(e)),
                    Err(_) => (
                        LocalFiles::default(),
                        Vec::new(),
                        Some("listing failed".into()),
                    ),
                }
            };
            if engine.offer_token.get() != token
                || !engine.enabled.get()
                || !engine.gate.allows(epoch)
            {
                return; // superseded while we were listing
            }
            if offered.is_empty() && files.entries.is_empty() {
                if engine.advertised.replace(false) {
                    engine.send_offer(Vec::new(), Vec::new());
                }
                return;
            }
            let entries = files.entries.clone();
            let file_count = entries.len() as u32;
            *engine.local_mimes.borrow_mut() = mime_types;
            *engine.local_files.borrow_mut() = files;
            *engine.local_ids.borrow_mut() = ids;
            engine.local_generation.set(generation);
            engine.offer_epoch.set(epoch);
            let mime_count = offered.len() as u32;
            let serial = engine.send_offer(offered, entries);
            engine.local_serial.set(Some(serial));
            engine.advertised.set(true);
            engine.emit(Event::LocalOffered {
                generation,
                serial,
                mime_types: mime_count,
                files: file_count,
                files_refused,
            });
        });
    }

    fn provide_local(&self, read_id: u64, data: Option<Vec<u8>>) {
        let pending = self.reads.borrow_mut().remove(&read_id);
        self.prune_reads();
        let (reply, held) = match pending {
            Some(PendingRead::Item { reply, held }) => (reply, held),
            // A file read answered with data or a refusal: refused.
            Some(PendingRead::File { id, .. }) => {
                self.refuse(id);
                return;
            }
            None => return,
        };
        let len = data.as_ref().map_or(0, |d| d.len() as u64);
        let item = match data {
            Some(_) if len > MAX_ITEM => {
                Err(io::Error::other("clipboard item over the size limit"))
            }
            Some(_) if self.serve_bytes.get() + len > MAX_SERVE_BYTES => {
                Err(io::Error::other("too many clipboard bytes being served"))
            }
            Some(data) => {
                held.set(len);
                self.serve_bytes.set(self.serve_bytes.get() + len);
                Ok(Bytes::from(data))
            }
            None => Err(io::Error::other("the local clipboard refused the read")),
        };
        tokio::task::spawn_local(async move {
            // Dropping `reply` afterwards ends the item.
            let _ = reply.send(item).await;
        });
    }

    // MARK: Server selection

    fn on_remote_offer(&self, serial: u32, mime_types: Vec<String>, files: Vec<ClipboardFile>) {
        if !self.enabled.get() {
            return;
        }
        bump(&self.counters.offers_received);
        // Fetches against the previous offer are obsolete.
        self.cancel_fetches(|f| f.serial != serial, FetchResult::Cancelled);
        let mime_types: Vec<String> = mime_types
            .into_iter()
            .filter(|m| !is_file_mime(m))
            .collect();
        let (files, summary, files_refused) = if files.is_empty() {
            (Vec::new(), None, None)
        } else {
            match spool::check_offer(&files, self.config.max_file_bytes) {
                Ok(()) => {
                    let (_, total) = describe_files(&files);
                    let summary = FilesSummary {
                        top_level: top_level(&files).map(|f| f.path.clone()).collect(),
                        entries: files.len() as u32,
                        total_bytes: total.unwrap_or(0),
                    };
                    (files, Some(summary), None)
                }
                Err(reason) => (Vec::new(), None, Some(reason)),
            }
        };
        self.replace_remote(Some(serial), files);
        self.emit(Event::RemoteOffer {
            serial,
            mime_types,
            files: summary,
            files_refused,
        });
    }

    fn replace_remote(&self, serial: Option<u32>, files: Vec<ClipboardFile>) {
        let previous = std::mem::replace(
            &mut *self.remote.borrow_mut(),
            Remote {
                serial,
                files,
                ..Remote::default()
            },
        );
        // An application just handed paths into the old spool may still be
        // copying them: keep it for upstream's grace period.
        if let Some(materialized) = previous.materialized.get() {
            spool::retire(materialized.clone());
        }
    }

    fn cancel_fetches(&self, which: impl Fn(&PendingFetch) -> bool, result: FetchResult) {
        let ids: Vec<(u64, u32)> = self
            .fetches
            .borrow()
            .iter()
            .filter(|(_, f)| which(f))
            .map(|(id, f)| (*id, f.job))
            .collect();
        for (fetch_id, job) in ids {
            self.jobs.cancel(job);
            self.finish_fetch(fetch_id, result.clone());
        }
    }

    /// The single place a fetch ends: exactly one event per fetch.
    fn finish_fetch(&self, fetch_id: u64, result: FetchResult) {
        let removed = self.fetches.borrow_mut().remove(&fetch_id).is_some();
        if removed {
            self.counters
                .active_fetches
                .store(self.fetches.borrow().len() as u64, Ordering::Relaxed);
            bump(&self.counters.fetches_finished);
            self.emit(Event::FetchFinished { fetch_id, result });
        }
    }

    /// Answer a fetch that never ran.
    fn refuse_fetch(&self, fetch_id: u64, error: FetchError) {
        bump(&self.counters.fetches_started);
        bump(&self.counters.fetches_finished);
        self.emit(Event::FetchFinished {
            fetch_id,
            result: FetchResult::Failed(error),
        });
    }

    fn fetch(self: &Rc<Self>, fetch_id: u64, serial: u32, kind: FetchKind) {
        let refuse = |error| self.refuse_fetch(fetch_id, error);
        if !self.enabled.get() {
            return refuse(FetchError::Disabled);
        }
        if self.fetches.borrow().len() >= MAX_FETCHES {
            return refuse(FetchError::Busy);
        }
        if self.remote.borrow().serial != Some(serial) {
            return refuse(FetchError::Replaced);
        }
        bump(&self.counters.fetches_started);
        let engine = Rc::downgrade(self);
        let transfers = self.transfers.clone();
        let job = match kind {
            FetchKind::Mime(mime_type) => {
                self.jobs
                    .run(describe_mime(&mime_type), None, move |meter| async move {
                        let sink = SharedSink::default();
                        let r = transfers
                            .fetch(
                                ClipboardItem::Mime(mime_type),
                                serial,
                                meter.wrap(sink.clone()),
                                Some(MAX_ITEM),
                            )
                            .await;
                        let result = match &r {
                            Ok(_) => FetchResult::Data(sink.take()),
                            Err(e) => FetchResult::Failed(clone_error(e)),
                        };
                        if let Some(engine) = engine.upgrade() {
                            engine.finish_fetch(fetch_id, result);
                        }
                        r.map(|_| ())
                    })
            }
            FetchKind::Files => {
                let (files, cell) = {
                    let remote = self.remote.borrow();
                    (remote.files.clone(), remote.materialized.clone())
                };
                if files.is_empty() {
                    return refuse(FetchError::Replaced);
                }
                let (label, total) = describe_files(&files);
                let config = self.config.clone();
                let counters = self.counters.clone();
                self.jobs.run(label, total, move |meter| async move {
                    let r = cell
                        .get_or_try_init(|| async {
                            spool::materialize(
                                &transfers, &files, serial, &config, &counters, &meter,
                            )
                            .await
                            .map(Rc::new)
                        })
                        .await;
                    let (result, outcome) = match r {
                        Ok(m) => (FetchResult::Files(m.paths.clone()), Ok(())),
                        Err(SpoolError::Fetch(e)) => {
                            let error = clone_error(&e);
                            (FetchResult::Failed(error), Err(e))
                        }
                        Err(e) => {
                            let error = FetchError::from(e);
                            let message = error.to_string();
                            (
                                FetchResult::Failed(error),
                                Err(TransferError::Io(io::Error::other(message))),
                            )
                        }
                    };
                    if let Some(engine) = engine.upgrade() {
                        engine.finish_fetch(fetch_id, result);
                    }
                    outcome
                })
            }
        };
        self.fetches
            .borrow_mut()
            .insert(fetch_id, PendingFetch { job, serial });
        self.counters
            .active_fetches
            .store(self.fetches.borrow().len() as u64, Ordering::Relaxed);
    }

    fn shutdown(&self) {
        self.cancel_fetches(|_| true, FetchResult::Failed(FetchError::Disconnected));
        self.reads.borrow_mut().clear();
        self.counters.pending_reads.store(0, Ordering::Relaxed);
    }
}

fn clone_error(e: &TransferError) -> FetchError {
    use gliff_proto::clipboard::ChunkError;
    match e {
        TransferError::Aborted => FetchError::Refused,
        TransferError::PeerGone => FetchError::Disconnected,
        TransferError::Timeout => FetchError::Timeout,
        TransferError::Chunk(ChunkError::OverCap(_)) => FetchError::TooLarge,
        TransferError::Chunk(e) => FetchError::Io(format!("bad transfer: {e}")),
        TransferError::Io(e) if is_disk_full(e) => FetchError::NoSpace {
            needed: 0,
            available: 0,
        },
        TransferError::Io(e) => FetchError::Io(e.to_string()),
    }
}

/// An in-memory sink whose bytes stay readable after the fetch consumed it.
#[derive(Clone, Default)]
struct SharedSink(Rc<RefCell<Vec<u8>>>);

impl SharedSink {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.0.borrow_mut())
    }
}

impl ChunkSink for SharedSink {
    async fn write(&mut self, chunk: Bytes) -> io::Result<()> {
        self.0.borrow_mut().extend_from_slice(&chunk);
        Ok(())
    }

    async fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}
