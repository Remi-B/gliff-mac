//! The session object and its delegate.
//!
//! Threads: the driver runs on a shared two-thread Tokio runtime and never
//! calls Swift. Each started session owns one delivery thread that calls the
//! delegate, in wire order, and ends with exactly one `on_ended`; the
//! delegate is released right after. A slow callback stalls the driver
//! through a bounded channel and the in-flight frame budget, not memory.

use std::sync::{Arc, Mutex, OnceLock};

use gliff_client_core::clipboard::{ClipboardHandle, Command, FetchKind};
use gliff_client_core::session::{self as core, Control, Delivery, Driver, FrameOutcome};
use tokio::runtime::Runtime;
use tokio::sync::mpsc;

use crate::clipboard::{
    Attached, ClipboardDelegate, ClipboardOptions, ClipboardStats, LocalClipboardOffer,
};
use crate::types::*;

/// How long the end of a session waits for its clipboard thread to clean up.
const CLIPBOARD_TEARDOWN: std::time::Duration = std::time::Duration::from_secs(5);

/// Deliveries queued between the driver and the delivery thread. Frames
/// are bounded separately by the in-flight budget.
const DELIVERY_QUEUE: usize = 32;

/// Receives one session's events on its delivery thread, never on the
/// network thread or the main thread. Callbacks run one at a time, in wire
/// order; a callback must return promptly and hop to the main actor for UI
/// state. No callback follows `on_ended`.
#[uniffi::export(with_foreign)]
pub trait SessionDelegate: Send + Sync {
    fn on_connected(&self, hello: ServerHello);
    /// Before the first frame of its revision. `rebuild` replaces the
    /// decoder; frames of older generations are discarded by the bridge.
    fn on_video_config(&self, config: VideoConfig);
    /// Report every frame with `GliffSession::report_decode` when the
    /// decoder completes it, whatever the outcome; no more frames arrive
    /// while the in-flight budget is used up.
    fn on_frame(&self, frame: EncodedFrame);
    fn on_cursor_shape(&self, shape: CursorShape);
    fn on_cursor_position(&self, position: CursorPosition);
    /// A recoverable server error; the server ends the session after it.
    fn on_server_error(&self, code: u16, message: String);
    fn on_ended(&self, end: SessionEnd);
}

pub(crate) fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("gliff-net")
            .enable_all()
            .build()
            .expect("cannot start the Gliff network runtime")
    })
}

pub(crate) enum Item {
    Delivery(Delivery),
    Ended(SessionEnd),
}

impl From<Delivery> for Item {
    fn from(d: Delivery) -> Self {
        Self::Delivery(d)
    }
}

/// One connection attempt. Start it once; create a new session to reconnect.
#[derive(uniffi::Object)]
pub struct GliffSession {
    config: core::SessionConfig,
    terminal: Arc<Mutex<Option<SessionState>>>,
    control: Arc<Control>,
    /// Taken by `start`.
    pending: Mutex<Option<(ConnectionTarget, Driver)>>,
    /// Set by `attach_clipboard`; the engine starts with the session.
    clipboard_pending: Mutex<Option<Attached>>,
    clipboard: OnceLock<ClipboardHandle>,
}

#[uniffi::export]
impl GliffSession {
    /// Validate the target and options; nothing is started yet.
    #[uniffi::constructor]
    pub fn new(target: ConnectionTarget, options: SessionOptions) -> Result<Arc<Self>, GliffError> {
        target.validate()?;
        // SSH and replay advertise the configured chroma modes: `ChromaMode`
        // only has the two the native decoder implements (Dual420 since
        // task 08, Single420), so nothing else can reach the server.
        let config = options.to_core()?;
        let (control, driver) = Control::new(config.budget);
        Ok(Arc::new(Self {
            config,
            terminal: Arc::new(Mutex::new(None)),
            control,
            pending: Mutex::new(Some((target, driver))),
            clipboard_pending: Mutex::new(None),
            clipboard: OnceLock::new(),
        }))
    }

    /// Start the session; events go to `delegate` until `on_ended`.
    pub fn start(&self, delegate: Arc<dyn SessionDelegate>) -> Result<(), GliffError> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let Some((target, mut driver)) = pending.take() else {
            return Err(GliffError::AlreadyStarted);
        };
        let clipboard_done = match self
            .clipboard_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            Some(attached) => {
                let gate = attached.gate();
                let done = attached.spawn(driver.attach_clipboard()).map_err(|e| {
                    GliffError::Transport {
                        message: format!("cannot start the clipboard thread: {e}"),
                    }
                })?;
                Some((done, gate))
            }
            None => None,
        };
        let (tx, rx) = mpsc::channel(DELIVERY_QUEUE);
        let control = self.control.clone();
        std::thread::Builder::new()
            .name("gliff-delivery".into())
            .spawn(move || deliver(rx, delegate, control))
            .map_err(|e| GliffError::Transport {
                message: format!("cannot start the delivery thread: {e}"),
            })?;
        let mut config = self.config.clone();
        let control = self.control.clone();
        let terminal = self.terminal.clone();
        runtime().spawn(async move {
            let end = match target {
                ConnectionTarget::Replay { stream } => {
                    config.drain_on_close = true;
                    match core::run(
                        std::io::Cursor::new(stream),
                        tokio::io::sink(),
                        config,
                        driver,
                        tx.clone(),
                    )
                    .await
                    {
                        Ok(core::SessionEnd::Closed) => SessionEnd::Closed,
                        Ok(core::SessionEnd::Cancelled) => SessionEnd::Cancelled,
                        Err(e) => SessionEnd::Failed { error: e.into() },
                    }
                }
                target => crate::ssh::run(target, config, driver, tx.clone(), control).await,
            };
            // The driver is gone, so the clipboard engine is stopping: wait
            // for its cleanup, so no clipboard callback follows `on_ended`.
            // If it takes longer than the bound, close its callback gate:
            // a callback still running completes, and none starts after.
            if let Some((done, gate)) = clipboard_done {
                let _ = tokio::time::timeout(CLIPBOARD_TEARDOWN, done).await;
                *gate.lock().unwrap_or_else(|e| e.into_inner()) = false;
            }
            *terminal.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(if matches!(end, SessionEnd::Failed { .. }) {
                    SessionState::Failed
                } else {
                    SessionState::Closed
                });
            // The delivery thread drains until this item, so it always
            // arrives and is the last callback.
            let _ = tx.send(Item::Ended(end)).await;
        });
        Ok(())
    }

    /// Report a delivered frame's decode outcome. Acks are written in
    /// `frame_id` order, so report every frame, including failures.
    pub fn report_decode(&self, frame_id: u64, outcome: DecodeOutcome) -> Result<(), GliffError> {
        Ok(self.control.report(frame_id, outcome.into())?)
    }

    /// Queue input for the server. Fails with `Busy` rather than buffering
    /// without bound, and with `NotRunning` after the session ended.
    pub fn send_input(&self, event: InputEvent) -> Result<(), GliffError> {
        Ok(self.control.send_input(event.into())?)
    }

    /// Stop the session. Idempotent and non-blocking: queued events are
    /// dropped and `on_ended(Cancelled)` follows (unless it already ended).
    pub fn cancel(&self) {
        self.control.cancel();
    }

    pub fn state(&self) -> SessionState {
        if let Some(state) = *self.terminal.lock().unwrap_or_else(|e| e.into_inner()) {
            return state;
        }
        if self.control.is_cancelled() || !self.control.is_running() {
            return SessionState::Stopping;
        }
        if self.control.generation() > 0 {
            return SessionState::Streaming;
        }
        if self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            SessionState::Connecting
        } else {
            SessionState::Handshaking
        }
    }

    pub fn stats(&self) -> SessionStats {
        self.control.stats().into()
    }

    /// Share the clipboard with this session (task 11). Call once, before
    /// `start`; clipboard events then go to `delegate` on the session's
    /// clipboard thread, never after `SessionDelegate::on_ended`.
    pub fn attach_clipboard(
        &self,
        delegate: Arc<dyn ClipboardDelegate>,
        options: ClipboardOptions,
    ) -> Result<(), GliffError> {
        let started = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
        if started || self.clipboard.get().is_some() {
            return Err(GliffError::AlreadyStarted);
        }
        let (attached, handle) = Attached::new(delegate, options)?;
        *self
            .clipboard_pending
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(attached);
        let _ = self.clipboard.set(handle);
        Ok(())
    }

    /// Switch sharing on or off. Off withdraws the local offer, cancels
    /// fetches, refuses every request and ignores the server's offers.
    pub fn set_clipboard_sharing(&self, enabled: bool) -> Result<(), GliffError> {
        self.clipboard_command(Command::SetEnabled(enabled))
    }

    /// The local selection changed: revoke the current offer, then offer
    /// this one (empty lists only withdraw).
    pub fn offer_local_clipboard(&self, offer: LocalClipboardOffer) -> Result<(), GliffError> {
        self.clipboard_command(Command::OfferLocal {
            generation: offer.generation,
            mime_types: offer.mime_types,
            paths: offer.file_paths.into_iter().map(Into::into).collect(),
        })
    }

    /// The local clipboard now holds something not to offer, such as the
    /// server's own selection: refuse requests against the current offer.
    pub fn revoke_local_clipboard(&self) -> Result<(), GliffError> {
        self.clipboard_command(Command::RevokeLocal)
    }

    /// This session no longer owns the local clipboard: revoke and tell
    /// the server to drop what it advertised for us.
    pub fn withdraw_local_clipboard(&self) -> Result<(), GliffError> {
        self.clipboard_command(Command::WithdrawLocal)
    }

    pub fn provide_local_clipboard(&self, read_id: u64, data: Vec<u8>) -> Result<(), GliffError> {
        self.clipboard_command(Command::ProvideLocal {
            read_id,
            data: Some(data),
        })
    }

    /// Serve the file of a `LocalClipboardRead` (its `file_index` is set),
    /// once the live pasteboard was checked to still hold its offer.
    pub fn allow_local_clipboard_file(&self, read_id: u64) -> Result<(), GliffError> {
        self.clipboard_command(Command::AllowFile(read_id))
    }

    pub fn refuse_local_clipboard(&self, read_id: u64) -> Result<(), GliffError> {
        self.clipboard_command(Command::ProvideLocal {
            read_id,
            data: None,
        })
    }

    /// Fetch one item of the remote offer `serial` into memory (at most
    /// 32 MiB). The result arrives once, with the returned id.
    pub fn fetch_remote_clipboard(
        &self,
        serial: u32,
        mime_type: String,
    ) -> Result<u64, GliffError> {
        Ok(self
            .clipboard_handle()?
            .fetch(serial, FetchKind::Mime(mime_type))?)
    }

    /// Fetch every file of the remote offer `serial` into the cache.
    pub fn fetch_remote_files(&self, serial: u32) -> Result<u64, GliffError> {
        Ok(self.clipboard_handle()?.fetch(serial, FetchKind::Files)?)
    }

    pub fn cancel_clipboard_fetch(&self, fetch_id: u64) -> Result<(), GliffError> {
        self.clipboard_command(Command::CancelFetch(fetch_id))
    }

    pub fn clipboard_stats(&self) -> ClipboardStats {
        self.clipboard
            .get()
            .map(|h| h.stats().into())
            .unwrap_or_default()
    }
}

impl GliffSession {
    fn clipboard_handle(&self) -> Result<&ClipboardHandle, GliffError> {
        self.clipboard.get().ok_or(GliffError::NotRunning)
    }

    fn clipboard_command(&self, command: Command) -> Result<(), GliffError> {
        Ok(self.clipboard_handle()?.send(command)?)
    }
}

impl Drop for GliffSession {
    /// Dropping the last reference cancels a running session. It does not
    /// wait: the delivery thread may be the one dropping it.
    fn drop(&mut self) {
        self.control.cancel();
    }
}

fn deliver(
    mut rx: mpsc::Receiver<Item>,
    delegate: Arc<dyn SessionDelegate>,
    control: Arc<Control>,
) {
    while let Some(item) = rx.blocking_recv() {
        let delivery = match item {
            Item::Ended(end) => {
                delegate.on_ended(end);
                return;
            }
            Item::Delivery(delivery) => delivery,
        };
        if control.is_cancelled() {
            continue;
        }
        match delivery {
            Delivery::HelloAck {
                session,
                outputs,
                features,
            } => delegate.on_connected(ServerHello {
                headless: session.headless,
                output: session.output,
                outputs: outputs
                    .into_iter()
                    .map(|o| OutputInfo {
                        name: o.name,
                        width: o.width,
                        height: o.height,
                        scale_milli: o.scale_milli,
                    })
                    .collect(),
                features,
            }),
            Delivery::Config(config) => delegate.on_video_config(config.into()),
            Delivery::Frame(frame)
                if !control.should_deliver(frame.frame_id, frame.generation, frame.keyframe) =>
            {
                // A newer configuration replaced this decoder generation, or
                // the reference was lost and this predicted frame cannot
                // decode before the next keyframe.
                let _ = control.report(frame.frame_id, FrameOutcome::Discarded);
            }
            Delivery::Frame(frame) => {
                control.count_delivered();
                delegate.on_frame(frame.into());
            }
            Delivery::CursorShape {
                id,
                width,
                height,
                hot_x,
                hot_y,
                argb,
            } => delegate.on_cursor_shape(CursorShape {
                id,
                width,
                height,
                hot_x,
                hot_y,
                argb: argb.map(|a| a.to_vec()),
            }),
            Delivery::CursorPos {
                x,
                y,
                shape_id,
                visible,
            } => delegate.on_cursor_position(CursorPosition {
                x,
                y,
                shape_id,
                visible,
            }),
            Delivery::ServerError { code, message } => delegate.on_server_error(code, message),
        }
    }
    // The driver task stopped without reporting (it panicked).
    delegate.on_ended(SessionEnd::Failed {
        error: GliffError::Protocol {
            message: "the session task stopped unexpectedly".into(),
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Since task 08 an SSH session advertises the native decoder's modes
    /// as configured, Dual420 included, instead of forcing Single420.
    #[test]
    fn ssh_targets_advertise_the_configured_chroma_modes() {
        let target = ConnectionTarget::Ssh {
            host: "host".into(),
            user: None,
            port: None,
            server_path: None,
            identity_file: None,
            headless: true,
            output: None,
            video_mode: VideoMode::Auto,
        };
        for chroma in [
            vec![ChromaMode::Dual420, ChromaMode::Single420],
            vec![ChromaMode::Single420],
        ] {
            let options = SessionOptions {
                chroma: chroma.clone(),
                keymap: String::new(),
                max_in_flight_frames: 4,
                min_in_flight_bytes: 8 << 20,
            };
            let session = GliffSession::new(target.clone(), options).unwrap();
            let expected: Vec<_> = chroma
                .iter()
                .map(|mode| match mode {
                    ChromaMode::Single420 => gliff_proto::ChromaMode::Single420,
                    ChromaMode::Dual420 => gliff_proto::ChromaMode::Dual420,
                })
                .collect();
            assert_eq!(session.config.support.chroma, expected);
            assert_eq!(
                session.config.support.codecs,
                vec![gliff_proto::Codec::H264]
            );
        }
    }
}
