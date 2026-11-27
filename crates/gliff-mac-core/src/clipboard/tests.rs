//! The clipboard facade: options, attachment rules, the clipboard thread's
//! teardown before `on_ended`, and the per-process cache sweep.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;
use crate::session::{GliffSession, SessionDelegate};
use crate::types::*;

/// One log for both delegates, to check their relative order.
type Log = Arc<Mutex<Vec<String>>>;

struct Clip {
    log: Log,
}

impl Drop for Clip {
    fn drop(&mut self) {
        self.log.lock().unwrap().push("clipboard released".into());
    }
}

impl ClipboardDelegate for Clip {
    fn on_remote_clipboard_offer(&self, _: RemoteClipboardOffer) {
        self.log.lock().unwrap().push("offer".into());
    }
    fn on_local_clipboard_read(&self, _: LocalClipboardRead) {}
    fn on_local_clipboard_offered(&self, _: LocalClipboardOffered) {}
    fn on_clipboard_fetch_finished(&self, _: u64, result: ClipboardFetchResult) {
        let thread = std::thread::current().name().unwrap_or("").to_owned();
        self.log
            .lock()
            .unwrap()
            .push(format!("fetch {result:?} on {thread}"));
    }
    fn on_clipboard_transfer(&self, _: ClipboardTransfer) {}
}

struct Session {
    log: Log,
}

impl SessionDelegate for Session {
    fn on_connected(&self, _: ServerHello) {}
    fn on_video_config(&self, _: VideoConfig) {}
    fn on_frame(&self, _: EncodedFrame) {}
    fn on_cursor_shape(&self, _: CursorShape) {}
    fn on_cursor_position(&self, _: CursorPosition) {}
    fn on_server_error(&self, _: u16, _: String) {}
    fn on_ended(&self, end: SessionEnd) {
        self.log.lock().unwrap().push(format!("ended {end:?}"));
    }
}

fn fixture() -> Vec<u8> {
    std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/fixtures/streams/synthetic-single420.gliffstream"
    ))
    .unwrap()
}

fn session() -> Arc<GliffSession> {
    GliffSession::new(
        ConnectionTarget::Replay { stream: fixture() },
        SessionOptions {
            chroma: vec![ChromaMode::Single420],
            keymap: String::new(),
            max_in_flight_frames: 4,
            min_in_flight_bytes: 8 << 20,
        },
    )
    .unwrap()
}

fn options(dir: &std::path::Path, enabled: bool) -> ClipboardOptions {
    ClipboardOptions {
        enabled,
        cache_directory: dir.to_string_lossy().into_owned(),
        max_file_bytes: u64::MAX,
        min_free_bytes: 0,
        max_cache_bytes: u64::MAX,
    }
}

fn wait_for(log: &Log, what: &str) {
    for _ in 0..200 {
        if log.lock().unwrap().iter().any(|l| l.starts_with(what)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("no {what}: {:?}", log.lock().unwrap());
}

#[test]
fn attaching_needs_an_absolute_cache_and_an_unstarted_session() {
    let log: Log = Arc::default();
    let s = session();
    for bad in ["relative/cache", "", "/tmp/a\nb"] {
        let r = s.attach_clipboard(
            Arc::new(Clip { log: log.clone() }),
            ClipboardOptions {
                enabled: true,
                cache_directory: bad.into(),
                max_file_bytes: 1,
                min_free_bytes: 0,
                max_cache_bytes: 1,
            },
        );
        assert!(
            matches!(r, Err(GliffError::InvalidOptions { .. })),
            "{bad:?}"
        );
    }
    // Without a clipboard, its commands are refused.
    assert_eq!(s.set_clipboard_sharing(true), Err(GliffError::NotRunning));
    assert_eq!(
        s.fetch_remote_clipboard(1, "text/plain".into()),
        Err(GliffError::NotRunning)
    );
    assert_eq!(s.clipboard_stats(), ClipboardStats::default());

    let dir = tempfile::tempdir().unwrap();
    s.attach_clipboard(
        Arc::new(Clip { log: log.clone() }),
        options(dir.path(), true),
    )
    .unwrap();
    assert_eq!(
        s.attach_clipboard(
            Arc::new(Clip { log: log.clone() }),
            options(dir.path(), true)
        ),
        Err(GliffError::AlreadyStarted)
    );
    assert!(s.clipboard_stats().enabled);

    let started = session();
    started
        .start(Arc::new(Session { log: log.clone() }))
        .unwrap();
    assert_eq!(
        started.attach_clipboard(
            Arc::new(Clip { log: log.clone() }),
            options(dir.path(), true)
        ),
        Err(GliffError::AlreadyStarted)
    );
    started.cancel();
    wait_for(&log, "ended");
}

#[test]
fn the_clipboard_thread_finishes_and_cleans_up_before_on_ended() {
    let log: Log = Arc::default();
    let dir = tempfile::tempdir().unwrap();
    let s = session();
    s.attach_clipboard(
        Arc::new(Clip { log: log.clone() }),
        options(dir.path(), true),
    )
    .unwrap();
    // Queued before start; answered on the clipboard thread.
    let id = s.fetch_remote_clipboard(9, "text/plain".into()).unwrap();
    s.start(Arc::new(Session { log: log.clone() })).unwrap();
    wait_for(&log, "fetch");
    // Something in the session's spool directory, as a paste would leave.
    let own = dir.path().join(std::process::id().to_string());
    let spool_dirs: Vec<_> = std::fs::read_dir(&own)
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(spool_dirs.len() <= 1);
    // Nobody reports the replayed frames: end it here.
    s.cancel();
    wait_for(&log, "ended");
    let log = log.lock().unwrap().clone();
    assert_eq!(
        log[0], "fetch Failed { error: Replaced } on gliff-clipboard",
        "{log:?} (fetch {id})"
    );
    let released = log.iter().position(|l| l == "clipboard released").unwrap();
    let ended = log.iter().position(|l| l.starts_with("ended")).unwrap();
    assert!(released < ended, "clipboard outlived on_ended: {log:?}");
    assert_eq!(ended, log.len() - 1, "a callback after on_ended: {log:?}");
    assert!(!own.exists(), "the session's cache directory remains");
    assert_eq!(
        s.set_clipboard_sharing(false),
        Err(GliffError::NotRunning),
        "commands after the end"
    );
}

#[test]
fn a_cancelled_session_releases_the_clipboard_too() {
    let log: Log = Arc::default();
    let dir = tempfile::tempdir().unwrap();
    let s = session();
    s.attach_clipboard(
        Arc::new(Clip { log: log.clone() }),
        options(dir.path(), false),
    )
    .unwrap();
    s.start(Arc::new(Session { log: log.clone() })).unwrap();
    s.cancel();
    wait_for(&log, "ended");
    let log = log.lock().unwrap().clone();
    assert_eq!(log, vec!["clipboard released", "ended Cancelled"]);
}

#[test]
fn spools_of_dead_processes_are_swept() {
    let dir = tempfile::tempdir().unwrap();
    let ours = dir.path().join(std::process::id().to_string());
    // pid_max is far below this on macOS and Linux.
    let dead = dir.path().join("99999999");
    let foreign = dir.path().join("not-a-pid");
    let parent = dir
        .path()
        .join(std::os::unix::process::parent_id().to_string());
    for d in [&ours, &dead, &foreign, &parent] {
        std::fs::create_dir_all(d.join("s1/123-0")).unwrap();
        std::fs::write(d.join("s1/123-0/file"), b"x").unwrap();
    }
    sweep_dead_processes(dir.path());
    assert!(ours.exists() && foreign.exists() && parent.exists());
    assert!(!dead.exists());
}

#[test]
fn fetch_errors_read_as_sentences() {
    for (error, expected) in [
        (
            ClipboardFetchError::Replaced,
            "the remote clipboard changed",
        ),
        (
            ClipboardFetchError::NoSpace {
                needed: 3 << 30,
                available: 1 << 20,
            },
            "not enough disk space: 3.0 GiB needed, 1.0 MiB available",
        ),
        (
            ClipboardFetchError::InvalidFiles { reason: "x".into() },
            "unsafe file list: x",
        ),
    ] {
        assert_eq!(clipboard_fetch_error_message(&error), expected);
    }
}

#[test]
fn a_cache_directory_redirected_by_a_symlink_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    let root = dir.path().join("Clipboard");
    std::fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink(&elsewhere, root.join(std::process::id().to_string())).unwrap();
    let log: Log = Arc::default();
    let r = session().attach_clipboard(Arc::new(Clip { log }), options(&root, true));
    assert!(matches!(r, Err(GliffError::InvalidOptions { .. })), "{r:?}");
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
}

#[test]
fn no_callback_runs_once_the_gate_is_closed() {
    use gliff_client_core::clipboard::FetchKind;
    use gliff_client_core::session::{Control, FrameBudget};
    let log: Log = Arc::default();
    let dir = tempfile::tempdir().unwrap();
    let (attached, handle) = Attached::new(
        Arc::new(Clip { log: log.clone() }),
        options(dir.path(), true),
    )
    .unwrap();
    let gate = attached.gate();
    *gate.lock().unwrap() = false;
    let (_control, mut driver) = Control::new(FrameBudget::default());
    let done = attached.spawn(driver.attach_clipboard()).unwrap();
    // Answered on the clipboard thread, but not delivered.
    handle
        .fetch(1, FetchKind::Mime("text/plain".into()))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    drop(driver);
    done.blocking_recv().unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["clipboard released"]);
}
