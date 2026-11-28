//! Transport-independent session driver.
//!
//! [`run`] owns one connection's reader and writer: it sends `Hello`, answers
//! `Ping` first, hands configurations and frames to the native side in wire
//! order, writes one `FrameAck` per accepted frame in `frame_id` order once
//! the native decoder reports it, forwards input and stops on cancellation.
//! The native side talks to it only through [`Control`], which is
//! thread-safe and never blocks: decode reports, input and cancellation.
//!
//! Back-pressure instead of loss: frames handed out and not yet reported are
//! "in flight". When the in-flight count or byte budget is reached the driver
//! stops reading, so the transport (the ssh pipe) fills up and the server
//! paces itself, as rule 8 of the session contract specifies. Other
//! deliveries go through a bounded channel, so a slow consumer stalls the
//! reader rather than growing memory.
//!
//! Liveness: once streaming, a server that has said nothing for
//! [`PING_AFTER`] gets a `Ping`, and one silent for [`SILENCE_LIMIT`] while
//! the driver was willing to read has stalled: the session fails with a
//! timeout, which the app treats as a lost link. The server pings only once
//! at startup and sends frames only on damage, so silence alone is normal.
//!
//! Clipboard (task 11): with [`Driver::attach_clipboard`], the server's
//! clipboard messages go to the session's clipboard engine
//! ([`crate::clipboard`]) through a bounded channel, and the engine's own
//! messages are written after cancellation, acks and input in each turn of
//! the loop. Upstream's ack window bounds them to a few 256 KiB chunks per
//! transfer, so clipboard traffic never holds back frame feedback for more
//! than one chunk. Without it, clipboard messages are read and ignored.
//!
//! The SSH transport is added by task 05; the driver itself is the same for
//! a recorded stream and a live server.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use gliff_proto::{
    Axis, ClientCaps, ClientMsg, ClipboardMsg, OutputInfo, SessionInfo, PROTOCOL_VERSION,
};
use gliff_transport::Framed;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch, Notify};

use crate::clipboard::{InboundBudget, PeerLink};
use crate::events::{ServerEvent, ServerReader, SessionError};
use crate::video::{DecoderSupport, EncodedFrame, FrameDisposition, VideoConfig, MAX_DECODE};

/// How long a cancelled session may spend telling the server `Bye`.
const BYE_TIMEOUT: Duration = Duration::from_secs(1);
/// Input messages waiting for the writer; beyond this `send_input` fails.
pub const INPUT_QUEUE: usize = 256;
/// Server silence after which a streaming client sends `Ping`.
pub const PING_AFTER: Duration = Duration::from_secs(5);
/// Server silence, while the driver reads, that ends the session.
pub const SILENCE_LIMIT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub support: DecoderSupport,
    /// XKB keymap text, or empty for the server's default (US) map.
    pub keymap: String,
    pub budget: FrameBudget,
    /// When the server stream ends, wait for the frames still in flight to
    /// be reported and ack them before returning. For a recorded stream,
    /// whose writer outlives its reader; a live server is gone by then.
    pub drain_on_close: bool,
}

/// The in-flight frame bound: frames handed to the native side whose decode
/// has not been reported yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameBudget {
    pub max_frames: usize,
    /// Byte budget floor; it grows to twice the largest keyframe seen.
    pub min_bytes: u64,
}

impl Default for FrameBudget {
    /// The contract's initial values: 4 frames, 8 MiB.
    fn default() -> Self {
        Self {
            max_frames: 4,
            min_bytes: 8 << 20,
        }
    }
}

/// Input the native side sends; coordinates are in the remote's logical
/// space, key codes are Linux evdev codes.
#[derive(Debug, Clone, PartialEq)]
pub enum InputCommand {
    Key {
        keycode: u32,
        pressed: bool,
    },
    PointerMotion {
        x: f64,
        y: f64,
    },
    PointerButton {
        button: u32,
        pressed: bool,
    },
    PointerAxis {
        horizontal: bool,
        value: f64,
        discrete: Option<i32>,
        stop: bool,
    },
    Resize {
        width: u32,
        height: u32,
        scale: f32,
    },
    /// The local keymap changed since `Hello`: XKB text, as in
    /// [`SessionConfig::keymap`]. Send it before keys from the new map.
    Keymap {
        keymap: String,
    },
}

impl InputCommand {
    fn into_msg(self) -> ClientMsg {
        match self {
            Self::Key { keycode, pressed } => ClientMsg::Key { keycode, pressed },
            Self::PointerMotion { x, y } => ClientMsg::PointerMotion { x, y },
            Self::PointerButton { button, pressed } => ClientMsg::PointerButton { button, pressed },
            Self::PointerAxis {
                horizontal,
                value,
                discrete,
                stop,
            } => ClientMsg::PointerAxis {
                axis: if horizontal {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                },
                value,
                discrete,
                stop,
            },
            Self::Resize {
                width,
                height,
                scale,
            } => ClientMsg::Resize {
                width,
                height,
                scale,
            },
            Self::Keymap { keymap } => ClientMsg::Keymap { keymap },
        }
    }
}

/// What the driver hands to the native side, in wire order.
#[derive(Debug, Clone, PartialEq)]
pub enum Delivery {
    HelloAck {
        session: SessionInfo,
        outputs: Vec<OutputInfo>,
        features: Vec<String>,
    },
    Config(VideoConfig),
    /// Report it with [`Control::report`] once decoded, failed or discarded.
    Frame(EncodedFrame),
    CursorShape {
        id: u32,
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        argb: Option<bytes::Bytes>,
    },
    CursorPos {
        x: f64,
        y: f64,
        shape_id: u32,
        visible: bool,
    },
    /// A recoverable server error; the server closes the session after it.
    ServerError {
        code: u16,
        message: String,
    },
}

/// How a session ended without an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// The server closed the stream between messages.
    Closed,
    Cancelled,
}

/// What became of a frame handed to the native side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    Decoded,
    /// The native decoder failed: the reference is lost and a keyframe is
    /// requested, unless the frame belongs to an older generation.
    Failed,
    /// Never decoded: an older generation's frame or a cancelled session.
    Discarded,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ControlError {
    #[error("the session is not running")]
    NotRunning,
    #[error("the input queue is full")]
    Busy,
    #[error("frame {0} is not awaiting a decode report")]
    UnknownFrame(u64),
}

/// Counters for tests, diagnostics and later statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub configs: u64,
    /// Frames handed to the decoder (see [`Control::count_delivered`]).
    pub frames_delivered: u64,
    /// Frames acked without decoding: awaiting a keyframe, older generation
    /// or cancelled.
    pub frames_dropped: u64,
    pub frames_failed: u64,
    pub acks_sent: u64,
    pub keyframe_requests: u64,
    pub pongs_sent: u64,
    pub inputs_sent: u64,
    pub peak_in_flight_frames: u64,
    pub peak_in_flight_bytes: u64,
    /// Liveness pings sent after server silence.
    pub pings_sent: u64,
    /// Frames handed out and not yet reported, now: queue pressure.
    pub in_flight_frames: u64,
    /// From a frame's admission to its decode report, in microseconds.
    pub decode_delay_last_us: u64,
    pub decode_delay_max_us: u64,
    /// Clipboard messages read from the server and written to it, and the
    /// payload bytes written (task 11).
    pub clipboard_messages_received: u64,
    pub clipboard_messages_sent: u64,
    pub clipboard_bytes_sent: u64,
}

#[derive(Default)]
struct Counters {
    configs: AtomicU64,
    frames_delivered: AtomicU64,
    frames_dropped: AtomicU64,
    frames_failed: AtomicU64,
    acks_sent: AtomicU64,
    keyframe_requests: AtomicU64,
    pongs_sent: AtomicU64,
    inputs_sent: AtomicU64,
    peak_in_flight_frames: AtomicU64,
    peak_in_flight_bytes: AtomicU64,
    pings_sent: AtomicU64,
    decode_delay_last_us: AtomicU64,
    decode_delay_max_us: AtomicU64,
    clipboard_messages_received: AtomicU64,
    clipboard_messages_sent: AtomicU64,
    clipboard_bytes_sent: AtomicU64,
}

fn bump(counter: &AtomicU64) {
    counter.fetch_add(1, Ordering::Relaxed);
}

/// Frames handed out, in `frame_id` order, until acknowledged.
struct Flight {
    entries: VecDeque<Entry>,
    bytes: u64,
    budget: FrameBudget,
    largest_keyframe: u64,
    lose_reference: bool,
    running: bool,
    /// The last server message read, or the last time the driver could not
    /// read because the in-flight budget was used up.
    heard: tokio::time::Instant,
}

struct Entry {
    frame_id: u64,
    generation: u32,
    bytes: u64,
    outcome: Option<FrameOutcome>,
    admitted: tokio::time::Instant,
}

impl Flight {
    fn byte_budget(&self) -> u64 {
        self.budget
            .min_bytes
            .max(self.largest_keyframe.saturating_mul(2))
    }

    fn has_capacity(&self) -> bool {
        self.entries.len() < self.budget.max_frames && self.bytes < self.byte_budget()
    }
}

/// The thread-safe side of one session. Every method returns at once.
pub struct Control {
    cancel: watch::Sender<bool>,
    flight: Mutex<Flight>,
    /// Wakes the driver: a report completed an ack, or capacity opened.
    wake: Notify,
    input: mpsc::Sender<ClientMsg>,
    generation: AtomicU32,
    /// Set by a reference loss, cleared by the next delivered keyframe.
    reference_lost: AtomicBool,
    /// The last keyframe delivered: older frames cannot lose the reference.
    last_keyframe: AtomicU64,
    counters: Counters,
    started: AtomicBool,
    connected: AtomicBool,
}

/// The driver's half of a [`Control`], consumed by [`run`].
pub struct Driver {
    control: Arc<Control>,
    input: mpsc::Receiver<ClientMsg>,
    clipboard: Option<ClipboardPort>,
}

/// The driver's ends of the clipboard link.
struct ClipboardPort {
    /// Unbounded, so the session never waits for the engine; `budget`
    /// bounds it instead.
    to_engine: mpsc::UnboundedSender<(ClipboardMsg, Bytes)>,
    budget: Arc<InboundBudget>,
    from_engine: mpsc::Receiver<(ClipboardMsg, Bytes)>,
}

impl Driver {
    /// Route clipboard messages to a clipboard engine; its ends are returned
    /// for [`crate::clipboard::run`]. They close when the session ends.
    pub fn attach_clipboard(&mut self) -> PeerLink {
        let (to_engine, from_server) = mpsc::unbounded_channel();
        let (to_server, from_engine) = gliff_transport::clipboard::outbound_channel();
        let budget = Arc::new(InboundBudget::default());
        self.clipboard = Some(ClipboardPort {
            to_engine,
            budget: budget.clone(),
            from_engine,
        });
        PeerLink {
            from_server,
            budget,
            to_server,
        }
    }
}

impl Control {
    pub fn new(budget: FrameBudget) -> (Arc<Self>, Driver) {
        let (input_tx, input_rx) = mpsc::channel(INPUT_QUEUE);
        let control = Arc::new(Self {
            cancel: watch::Sender::new(false),
            flight: Mutex::new(Flight {
                entries: VecDeque::new(),
                bytes: 0,
                budget,
                largest_keyframe: 0,
                lose_reference: false,
                running: true,
                heard: tokio::time::Instant::now(),
            }),
            wake: Notify::new(),
            input: input_tx,
            generation: AtomicU32::new(0),
            reference_lost: AtomicBool::new(false),
            last_keyframe: AtomicU64::new(0),
            counters: Counters::default(),
            started: AtomicBool::new(false),
            connected: AtomicBool::new(false),
        });
        let driver = Driver {
            control: control.clone(),
            input: input_rx,
            clipboard: None,
        };
        (control, driver)
    }

    fn flight(&self) -> MutexGuard<'_, Flight> {
        // A panic while holding the lock leaves consistent data: every
        // critical section is a few field updates.
        self.flight.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop the session. Idempotent; the driver writes `Bye` and returns.
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    /// Whether the driver is still running (or not started yet).
    pub fn is_running(&self) -> bool {
        self.flight().running
    }

    /// The current decoder generation; frames of older ones are discarded.
    pub fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }

    /// Report what became of a delivered frame. The ack is written once
    /// every earlier frame has been reported too.
    pub fn report(&self, frame_id: u64, outcome: FrameOutcome) -> Result<(), ControlError> {
        let mut flight = self.flight();
        if !flight.running {
            return Err(ControlError::NotRunning);
        }
        let current = self.generation();
        let entry = flight
            .entries
            .iter_mut()
            .find(|e| e.frame_id == frame_id && e.outcome.is_none())
            .ok_or(ControlError::UnknownFrame(frame_id))?;
        entry.outcome = Some(outcome);
        let stale = entry.generation != current;
        let delay = entry.admitted.elapsed().as_micros() as u64;
        self.counters
            .decode_delay_last_us
            .store(delay, Ordering::Relaxed);
        self.counters
            .decode_delay_max_us
            .fetch_max(delay, Ordering::Relaxed);
        match outcome {
            FrameOutcome::Decoded => {}
            FrameOutcome::Failed => bump(&self.counters.frames_failed),
            FrameOutcome::Discarded => bump(&self.counters.frames_dropped),
        }
        // A failed or abandoned frame of the current generation leaves the
        // decoder without a valid reference. It does not matter for a
        // replaced generation, a cancelled session, a loss already being
        // recovered, or a frame older than the last keyframe delivered.
        let lost = outcome != FrameOutcome::Decoded
            && !stale
            && !self.is_cancelled()
            && !self.reference_lost.load(Ordering::Acquire)
            && frame_id >= self.last_keyframe.load(Ordering::Acquire);
        if lost {
            flight.lose_reference = true;
            self.reference_lost.store(true, Ordering::Release);
        }
        drop(flight);
        self.wake.notify_one();
        Ok(())
    }

    /// Whether a frame waiting for delivery should still reach the decoder:
    /// not when a newer generation replaced its decoder, nor when it is a
    /// predicted frame after a reference loss (until the next keyframe).
    /// Report the frame `Discarded` when this returns false.
    pub fn should_deliver(&self, frame_id: u64, generation: u32, keyframe: bool) -> bool {
        if generation < self.generation() {
            return false;
        }
        if keyframe {
            self.last_keyframe.store(frame_id, Ordering::Release);
            self.reference_lost.store(false, Ordering::Release);
            return true;
        }
        !self.reference_lost.load(Ordering::Acquire)
    }

    /// Count a frame actually handed to the decoder. Frames of a replaced
    /// generation are reported `Discarded` instead.
    pub fn count_delivered(&self) {
        bump(&self.counters.frames_delivered);
    }

    /// Queue an input message for the server.
    pub fn send_input(&self, input: InputCommand) -> Result<(), ControlError> {
        if !self.is_running() || self.is_cancelled() {
            return Err(ControlError::NotRunning);
        }
        self.input.try_send(input.into_msg()).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => ControlError::Busy,
            mpsc::error::TrySendError::Closed(_) => ControlError::NotRunning,
        })
    }

    pub fn stats(&self) -> Stats {
        let in_flight_frames = self.flight().entries.len() as u64;
        let c = &self.counters;
        let get = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Stats {
            configs: get(&c.configs),
            frames_delivered: get(&c.frames_delivered),
            frames_dropped: get(&c.frames_dropped),
            frames_failed: get(&c.frames_failed),
            acks_sent: get(&c.acks_sent),
            keyframe_requests: get(&c.keyframe_requests),
            pongs_sent: get(&c.pongs_sent),
            inputs_sent: get(&c.inputs_sent),
            peak_in_flight_frames: get(&c.peak_in_flight_frames),
            peak_in_flight_bytes: get(&c.peak_in_flight_bytes),
            pings_sent: get(&c.pings_sent),
            in_flight_frames,
            decode_delay_last_us: get(&c.decode_delay_last_us),
            decode_delay_max_us: get(&c.decode_delay_max_us),
            clipboard_messages_received: get(&c.clipboard_messages_received),
            clipboard_messages_sent: get(&c.clipboard_messages_sent),
            clipboard_bytes_sent: get(&c.clipboard_bytes_sent),
        }
    }

    /// When the server was last heard from, counting time the driver chose
    /// not to read as heard: the decode watchdog covers that.
    fn heard(&self) -> tokio::time::Instant {
        let mut flight = self.flight();
        if !flight.has_capacity() {
            flight.heard = tokio::time::Instant::now();
        }
        flight.heard
    }

    fn mark_heard(&self) {
        self.flight().heard = tokio::time::Instant::now();
    }

    fn admit(&self, frame_id: u64, generation: u32, bytes: u64, outcome: Option<FrameOutcome>) {
        let mut flight = self.flight();
        flight.entries.push_back(Entry {
            frame_id,
            generation,
            bytes,
            outcome,
            admitted: tokio::time::Instant::now(),
        });
        flight.bytes += bytes;
        let c = &self.counters;
        c.peak_in_flight_frames
            .fetch_max(flight.entries.len() as u64, Ordering::Relaxed);
        c.peak_in_flight_bytes
            .fetch_max(flight.bytes, Ordering::Relaxed);
    }

    /// Pop the reported prefix: the frames to ack now, in order, and
    /// whether a decode failure needs a keyframe.
    fn take_ready(&self) -> (Vec<u64>, bool) {
        let mut flight = self.flight();
        let mut acks = Vec::new();
        while flight.entries.front().is_some_and(|e| e.outcome.is_some()) {
            let entry = flight.entries.pop_front().expect("checked");
            flight.bytes -= entry.bytes;
            acks.push(entry.frame_id);
        }
        (acks, std::mem::take(&mut flight.lose_reference))
    }

    pub fn connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    pub fn finish(&self) {
        let mut flight = self.flight();
        flight.running = false;
        flight.entries.clear();
        flight.bytes = 0;
    }
}

/// Run one session over `reader`/`writer` until the server closes, an error
/// occurs or [`Control::cancel`] is called. Deliveries are sent in wire
/// order; `deliveries` should be bounded.
pub async fn run<R, W, T>(
    reader: R,
    writer: W,
    config: SessionConfig,
    driver: Driver,
    deliveries: mpsc::Sender<T>,
) -> Result<SessionEnd, SessionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    T: From<Delivery>,
{
    let Driver {
        control,
        input,
        clipboard,
    } = driver;
    let started = control.started.swap(true, Ordering::AcqRel);
    assert!(!started, "a Control drives one session");
    let mut session = Session {
        reader: ServerReader::new(
            Progress {
                inner: reader,
                control: control.clone(),
            },
            config.support.clone(),
        ),
        writer: Framed::new(writer),
        control: control.clone(),
        input,
        clipboard,
        cancel: control.cancel.subscribe(),
        deliveries,
        writing: false,
        pinged: None,
    };
    // Cancellation also interrupts a write blocked on a peer that stopped
    // reading, so teardown never waits on the network beyond BYE_TIMEOUT.
    let mut cancel = control.cancel.subscribe();
    let result = tokio::select! {
        biased;
        _ = cancel.wait_for(|c| *c) => Ok(SessionEnd::Cancelled),
        message = async {
            let start = tokio::time::Instant::now();
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if control.generation() == 0 && start.elapsed() >= Duration::from_secs(20) {
                    break "server startup exceeded 20 seconds before its first stream configuration";
                }
                if control.flight().entries.front().is_some_and(|e| e.admitted.elapsed() >= Duration::from_secs(15)) {
                    break "native decode stalled for 15 seconds";
                }
                if control.generation() > 0 && control.heard().elapsed() >= SILENCE_LIMIT {
                    break "the server stopped responding for 15 seconds";
                }
            }
        } => Err(gliff_transport::Error::from(std::io::Error::new(std::io::ErrorKind::TimedOut, message)).into()),
        result = session.drive(&config) => result,
    };
    // After an interrupted write the stream is mid-frame: a Bye would be
    // garbage, and closing is all that is left.
    if matches!(result, Ok(SessionEnd::Cancelled)) && !session.writing {
        let _ = tokio::time::timeout(BYE_TIMEOUT, session.writer.write_msg(&ClientMsg::Bye)).await;
    }
    control.finish();
    result
}

/// Counts every byte read as hearing from the server, so a large message
/// arriving slowly over a weak link is not mistaken for silence.
struct Progress<R> {
    inner: R,
    control: Arc<Control>,
}

impl<R: AsyncRead + Unpin> AsyncRead for Progress<R> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
        if matches!(poll, std::task::Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.control.mark_heard();
        }
        poll
    }
}

struct Session<R, W, T> {
    reader: ServerReader<Progress<R>>,
    writer: Framed<W>,
    control: Arc<Control>,
    input: mpsc::Receiver<ClientMsg>,
    clipboard: Option<ClipboardPort>,
    cancel: watch::Receiver<bool>,
    deliveries: mpsc::Sender<T>,
    /// A write is in progress; still set if cancellation interrupted it.
    writing: bool,
    /// The last liveness ping sent.
    pinged: Option<tokio::time::Instant>,
}

/// The driver stopped because of cancellation.
struct Cancelled;

/// What woke the driver.
enum Step {
    Cancel,
    Wake,
    Input(ClientMsg),
    Clipboard(ClipboardMsg, Bytes),
    Event(Result<ServerEvent, SessionError>),
    Ping,
}

impl<R, W, T> Session<R, W, T>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    T: From<Delivery>,
{
    async fn drive(&mut self, config: &SessionConfig) -> Result<SessionEnd, SessionError> {
        let (max_width, max_height) = MAX_DECODE;
        let hello = ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            keymap: config.keymap.clone(),
            caps: ClientCaps {
                codecs: config.support.codecs.clone(),
                max_width,
                max_height,
                chroma: config.support.chroma.clone(),
                // Only behaviours this client implements; none yet.
                features: Vec::new(),
            },
        };
        tokio::time::timeout(Duration::from_secs(20), self.write(&hello))
            .await
            .map_err(|_| {
                SessionError::Transport(gliff_transport::Error::from(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "Hello write timed out",
                )))
            })??;
        loop {
            if *self.cancel.borrow() {
                return Ok(SessionEnd::Cancelled);
            }
            self.flush().await?;
            let can_read = self.control.flight().has_capacity();
            // Ping a silent server once streaming, at most every PING_AFTER.
            let streaming = self.control.generation() > 0;
            let quiet_since = self
                .control
                .heard()
                .max(self.pinged.unwrap_or(self.control.heard()));
            let clipboard_out = self.clipboard.as_mut().map(|c| &mut c.from_engine);
            let step = tokio::select! {
                biased;
                _ = self.cancel.wait_for(|c| *c) => Step::Cancel,
                _ = self.control.wake.notified() => Step::Wake,
                Some(msg) = self.input.recv() => Step::Input(msg),
                // After acks (flushed above) and input, one message per turn.
                Some((msg, payload)) = async {
                    match clipboard_out {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => Step::Clipboard(msg, payload),
                event = self.reader.next_event(), if can_read => Step::Event(event),
                _ = tokio::time::sleep_until(quiet_since + PING_AFTER), if streaming => Step::Ping,
            };
            match step {
                Step::Cancel => return Ok(SessionEnd::Cancelled),
                Step::Wake => {}
                Step::Ping => {
                    let t = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |d| d.as_millis() as u64);
                    self.write(&ClientMsg::Ping { t }).await?;
                    self.pinged = Some(tokio::time::Instant::now());
                    bump(&self.control.counters.pings_sent);
                }
                Step::Input(msg) => {
                    self.write(&msg).await?;
                    bump(&self.control.counters.inputs_sent);
                }
                Step::Clipboard(msg, payload) => {
                    let msg = ClientMsg::from(msg);
                    self.writing = true;
                    self.writer
                        .write_msg_with_payloads(&msg, &[&payload])
                        .await?;
                    self.writing = false;
                    let c = &self.control.counters;
                    bump(&c.clipboard_messages_sent);
                    c.clipboard_bytes_sent
                        .fetch_add(payload.len() as u64, Ordering::Relaxed);
                }
                Step::Event(Err(SessionError::Transport(gliff_transport::Error::Closed))) => {
                    return self.close(config.drain_on_close).await;
                }
                Step::Event(event) => {
                    let event = event?;
                    self.control.mark_heard();
                    if self.handle(event).await?.is_err() {
                        return Ok(SessionEnd::Cancelled);
                    }
                }
            }
        }
    }

    async fn close(&mut self, drain: bool) -> Result<SessionEnd, SessionError> {
        if !drain {
            return Ok(SessionEnd::Closed);
        }
        loop {
            self.flush().await?;
            if self.control.flight().entries.is_empty() {
                return Ok(SessionEnd::Closed);
            }
            let cancelled = tokio::select! {
                biased;
                _ = self.cancel.wait_for(|c| *c) => true,
                _ = self.control.wake.notified() => false,
            };
            if cancelled {
                return Ok(SessionEnd::Cancelled);
            }
        }
    }

    /// Write the acks that are ready and a keyframe request after a decode
    /// failure.
    async fn flush(&mut self) -> Result<(), SessionError> {
        let (acks, lost) = self.control.take_ready();
        for frame_id in acks {
            let decoded_at_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64);
            self.write(&ClientMsg::FrameAck {
                frame_id,
                decoded_at_ms,
            })
            .await?;
            bump(&self.control.counters.acks_sent);
        }
        if lost && self.reader.tracker_mut().lose_reference() {
            self.request_keyframe().await?;
        }
        Ok(())
    }

    async fn write(&mut self, msg: &ClientMsg) -> Result<(), SessionError> {
        self.writing = true;
        self.writer.write_msg(msg).await?;
        self.writing = false;
        Ok(())
    }

    async fn request_keyframe(&mut self) -> Result<(), SessionError> {
        self.write(&ClientMsg::RequestKeyframe).await?;
        bump(&self.control.counters.keyframe_requests);
        Ok(())
    }

    async fn handle(&mut self, event: ServerEvent) -> Result<Result<(), Cancelled>, SessionError> {
        let delivery = match event {
            ServerEvent::Ping { t } => {
                self.write(&ClientMsg::Pong { t }).await?;
                bump(&self.control.counters.pongs_sent);
                return Ok(Ok(()));
            }
            ServerEvent::Pong { .. } => return Ok(Ok(())),
            // To the clipboard engine, if any; upstream defines no
            // clipboard feature to advertise.
            ServerEvent::Clipboard { msg, data } => {
                bump(&self.control.counters.clipboard_messages_received);
                let Some(port) = &self.clipboard else {
                    return Ok(Ok(()));
                };
                // Never waits: frame acks, pongs and input go on. A server
                // flooding a stalled engine ends the session instead.
                let data = data.unwrap_or_default();
                if !port.budget.admit(data.len()) {
                    return Err(SessionError::ClipboardOverload);
                }
                // An engine that stopped is not an error for the video.
                let len = data.len();
                if port.to_engine.send((msg, data)).is_err() {
                    port.budget.release(len);
                }
                return Ok(Ok(()));
            }
            ServerEvent::HelloAck {
                session,
                outputs,
                features,
            } => {
                self.control.connected.store(true, Ordering::Release);
                Delivery::HelloAck {
                    session,
                    outputs,
                    features,
                }
            }
            ServerEvent::Config(config) => {
                if config.rebuild {
                    self.control
                        .generation
                        .store(config.generation, Ordering::Release);
                }
                bump(&self.control.counters.configs);
                Delivery::Config(config)
            }
            ServerEvent::Frame(FrameDisposition::AwaitKeyframe {
                frame_id,
                request_keyframe,
            }) => {
                let generation = self.control.generation();
                self.control
                    .admit(frame_id, generation, 0, Some(FrameOutcome::Discarded));
                bump(&self.control.counters.frames_dropped);
                self.flush().await?;
                if request_keyframe {
                    self.request_keyframe().await?;
                }
                return Ok(Ok(()));
            }
            ServerEvent::Frame(FrameDisposition::Decode(frame)) => {
                let bytes = (frame.main.len() + frame.aux.as_ref().map_or(0, |a| a.len())) as u64;
                if frame.keyframe {
                    let mut flight = self.control.flight();
                    flight.largest_keyframe = flight.largest_keyframe.max(bytes);
                }
                self.control
                    .admit(frame.frame_id, frame.generation, bytes, None);
                Delivery::Frame(frame)
            }
            ServerEvent::CursorShape {
                id,
                width,
                height,
                hot_x,
                hot_y,
                argb,
            } => Delivery::CursorShape {
                id,
                width,
                height,
                hot_x,
                hot_y,
                argb,
            },
            ServerEvent::CursorPos {
                x,
                y,
                shape_id,
                visible,
            } => Delivery::CursorPos {
                x,
                y,
                shape_id,
                visible,
            },
            ServerEvent::Error { code, message } => Delivery::ServerError { code, message },
        };
        // A slow consumer stalls the reader here; cancellation still wins.
        tokio::select! {
            biased;
            _ = self.cancel.wait_for(|c| *c) => Ok(Err(Cancelled)),
            sent = self.deliveries.send(T::from(delivery)) => Ok(sent.map_err(|_| Cancelled)),
        }
    }
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    #[tokio::test(start_paused = true)]
    async fn hello_ack_without_configuration_still_has_a_startup_deadline() {
        use tokio::io::AsyncWriteExt;
        let fixture = std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/streams/synthetic-single420.gliffstream"),
        )
        .unwrap();
        let header_len = u32::from_le_bytes(fixture[..4].try_into().unwrap()) as usize;
        let (client, mut peer) = tokio::io::duplex(4096);
        peer.write_all(&fixture[..8 + header_len]).await.unwrap();
        let (reader, writer) = tokio::io::split(client);
        let (control, driver) = Control::new(FrameBudget::default());
        let (tx, _rx) = mpsc::channel::<Delivery>(32);
        let config = SessionConfig {
            support: DecoderSupport::h264(&[gliff_proto::ChromaMode::Single420]),
            keymap: String::new(),
            budget: FrameBudget::default(),
            drain_on_close: false,
        };
        let error = run(reader, writer, config, driver, tx).await.unwrap_err();
        assert!(control.connected());
        assert_eq!(control.generation(), 0);
        assert!(error
            .to_string()
            .contains("before its first stream configuration"));
        assert!(!control.is_running());
    }

    #[tokio::test(start_paused = true)]
    async fn unreported_native_frame_fails_after_fifteen_seconds() {
        let (reader, _peer) = tokio::io::duplex(1);
        let (control, driver) = Control::new(FrameBudget::default());
        control.connected.store(true, Ordering::Release);
        control.admit(1, 0, 1, None);
        let (tx, _rx) = mpsc::channel::<Delivery>(32);
        let config = SessionConfig {
            support: DecoderSupport::h264(&[gliff_proto::ChromaMode::Single420]),
            keymap: String::new(),
            budget: FrameBudget::default(),
            drain_on_close: false,
        };
        let start = tokio::time::Instant::now();
        let error = run(reader, tokio::io::sink(), config, driver, tx)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("native decode stalled"));
        assert!(start.elapsed() >= Duration::from_secs(15));
        assert!(start.elapsed() < Duration::from_secs(16));
        assert!(!control.is_running());
    }
    #[tokio::test(start_paused = true)]
    async fn blocked_hello_and_silent_peer_have_bounded_startup() {
        for blocked in [true, false] {
            let (reader, _peer) = tokio::io::duplex(1);
            let (writer, _sink) = tokio::io::duplex(1);
            let (control, driver) = Control::new(FrameBudget::default());
            let (tx, _rx) = mpsc::channel::<Delivery>(32);
            let config = SessionConfig {
                support: DecoderSupport::h264(&[gliff_proto::ChromaMode::Single420]),
                keymap: String::new(),
                budget: FrameBudget::default(),
                drain_on_close: false,
            };
            let result = if blocked {
                run(reader, writer, config, driver, tx).await
            } else {
                run(reader, tokio::io::sink(), config, driver, tx).await
            };
            assert!(
                matches!(result, Err(SessionError::Transport(gliff_transport::Error::Io(ref error))) if error.kind() == std::io::ErrorKind::TimedOut)
            );
            assert!(!control.is_running());
        }
    }
}
