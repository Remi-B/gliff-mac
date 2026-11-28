//! The session clipboard end to end over an in-memory link: our driver and
//! clipboard engine on one side, upstream's server-side transfer engine
//! (`gliff_transport::clipboard::Transfers`, `Side::Server`) behind a mock
//! server on the other, exchanging real framed `ClientMsg`/`ServerMsg`s.

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use gliff_client_core::clipboard::{
    self, ClipboardConfig, ClipboardHandle, Command, Event, FetchError, FetchKind, FetchResult,
};
use gliff_client_core::session::{
    self, Control, Delivery, FrameBudget, FrameOutcome, InputCommand, SessionConfig,
};
use gliff_client_core::video::DecoderSupport;
use gliff_proto::clipboard::{CHUNK, TEXT_MIMES};
use gliff_proto::{
    ClientMsg, ClipboardFile, ClipboardItem, ClipboardMsg, Greeting, OutputInfo, ServerMsg,
    SessionInfo, PROTOCOL_VERSION,
};
use gliff_transport::clipboard::files::{list_files, open_source};
use gliff_transport::clipboard::{
    outbound_channel, Event as PeerEvent, MemorySink, ReadSource, Side, TransferError, Transfers,
};
use gliff_transport::Framed;
use tokio::sync::mpsc;
use tokio::task::LocalSet;

const WAIT: Duration = Duration::from_secs(5);

/// Temporary directories removed when dropped (the app workspace has no
/// `tempfile` dependency for this crate).
mod tempfile {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU32, Ordering};

    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn tempdir() -> std::io::Result<TempDir> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "gliff-clipboard-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&dir)?;
        Ok(TempDir(dir))
    }
}

/// Plenty of room: the free-space reserve is tested on its own.
fn plenty(_: &Path) -> io::Result<u64> {
    Ok(u64::MAX / 2)
}

fn run<F: std::future::Future>(f: F) -> F::Output {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    LocalSet::new().block_on(&rt, f)
}

/// What the mock server read from the client, clipboard messages only.
#[derive(Debug, Clone, PartialEq)]
enum Seen {
    Clip(ClipboardMsg),
    Key,
}

struct Harness {
    handle: ClipboardHandle,
    events: mpsc::UnboundedReceiver<Event>,
    /// Events read while waiting for another one, oldest first.
    backlog: Vec<Event>,
    /// Upstream's server-side engine.
    server: Transfers,
    server_events: mpsc::UnboundedReceiver<PeerEvent>,
    /// Raw messages for the mock server to write, bypassing its engine.
    raw: mpsc::UnboundedSender<(ServerMsg, Bytes)>,
    seen: Rc<RefCell<Vec<Seen>>>,
    control: Arc<Control>,
    deliveries: mpsc::Receiver<Delivery>,
    session: tokio::task::JoinHandle<
        Result<session::SessionEnd, gliff_client_core::events::SessionError>,
    >,
    engine: tokio::task::JoinHandle<()>,
    spool_dir: PathBuf,
    _cache: tempfile::TempDir,
}

fn start(enabled: bool, tweak: impl FnOnce(&mut ClipboardConfig)) -> Harness {
    let cache = tempfile::tempdir().unwrap();
    let mut config = ClipboardConfig {
        enabled,
        spool_dir: cache.path().join("session"),
        max_file_bytes: 64 << 20,
        min_free_bytes: 0,
        max_cache_bytes: 1 << 40,
        free_space: plenty,
    };
    tweak(&mut config);
    let spool_dir = config.spool_dir.clone();
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);

    // The mock server: HelloAck, then its engine's messages and raw ones out,
    // clipboard messages in.
    let (server_out, mut server_out_rx) = outbound_channel();
    let server = Transfers::new(server_out, Side::Server);
    let (server_events_tx, server_events) = mpsc::unbounded_channel();
    let (raw, mut raw_rx) = mpsc::unbounded_channel::<(ServerMsg, Bytes)>();
    let seen: Rc<RefCell<Vec<Seen>>> = Rc::default();
    {
        let (rd, wr) = tokio::io::split(server_io);
        let server = server.clone();
        let seen = seen.clone();
        tokio::task::spawn_local(async move {
            let mut reader = Framed::new(rd);
            let mut writer = Framed::new(wr);
            assert!(matches!(
                reader.read_msg::<Greeting>().await.unwrap(),
                Greeting::Hello { .. }
            ));
            writer
                .write_msg(&ServerMsg::HelloAck {
                    version: PROTOCOL_VERSION,
                    session: SessionInfo {
                        headless: true,
                        output: "gliff-1".into(),
                    },
                    outputs: vec![OutputInfo {
                        name: "gliff-1".into(),
                        width: 64,
                        height: 64,
                        scale_milli: 1000,
                    }],
                    features: vec![],
                })
                .await
                .unwrap();
            tokio::task::spawn_local(async move {
                loop {
                    let (msg, payload) = tokio::select! {
                        Some((m, p)) = server_out_rx.recv() => (ServerMsg::from(m), p),
                        Some(raw) = raw_rx.recv() => raw,
                        else => break,
                    };
                    if writer
                        .write_msg_with_payloads(&msg, &[&payload])
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            loop {
                let msg = match reader.read_msg::<ClientMsg>().await {
                    Ok(m) => m,
                    Err(_) => break,
                };
                match msg.into_clipboard() {
                    Ok(clip) => {
                        let payload = match &clip {
                            ClipboardMsg::Data { data_len, .. } => {
                                reader.read_payload(*data_len).await.unwrap()
                            }
                            _ => Bytes::new(),
                        };
                        seen.borrow_mut().push(Seen::Clip(clip.clone()));
                        if let Some(ev) = server.on_msg(clip, payload) {
                            let _ = server_events_tx.send(ev);
                        }
                    }
                    Err(ClientMsg::Key { .. }) => seen.borrow_mut().push(Seen::Key),
                    Err(ClientMsg::Bye) => break,
                    Err(_) => {}
                }
            }
        });
    }

    // The client: driver and clipboard engine.
    let (control, mut driver) = Control::new(FrameBudget::default());
    let link = driver.attach_clipboard();
    let (handle, commands, counters) = ClipboardHandle::new(enabled);
    let (events_tx, events) = mpsc::unbounded_channel();
    let engine =
        tokio::task::spawn_local(clipboard::run(config, link, commands, counters, move |e| {
            let _ = events_tx.send(e);
        }));
    let (deliveries, deliveries_rx) = mpsc::channel::<Delivery>(32);
    let (rd, wr) = tokio::io::split(client_io);
    let session = tokio::task::spawn_local(session::run(
        rd,
        wr,
        SessionConfig {
            support: DecoderSupport::h264(&[gliff_proto::ChromaMode::Single420]),
            keymap: String::new(),
            budget: FrameBudget::default(),
            drain_on_close: false,
        },
        driver,
        deliveries,
    ));
    Harness {
        handle,
        events,
        backlog: Vec::new(),
        server,
        server_events,
        raw,
        seen,
        control,
        deliveries: deliveries_rx,
        session,
        engine,
        spool_dir,
        _cache: cache,
    }
}

impl Harness {
    async fn event(&mut self, what: &str, pred: impl Fn(&Event) -> bool) -> Event {
        if let Some(i) = self.backlog.iter().position(&pred) {
            return self.backlog.remove(i);
        }
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            match tokio::time::timeout_at(deadline, self.events.recv()).await {
                Ok(Some(e)) if pred(&e) => return e,
                Ok(Some(e)) => self.backlog.push(e),
                _ => panic!("no {what}"),
            }
        }
    }

    async fn server_event(&mut self) -> PeerEvent {
        tokio::time::timeout(WAIT, self.server_events.recv())
            .await
            .expect("no server event")
            .unwrap()
    }

    async fn finished(&mut self, fetch_id: u64) -> FetchResult {
        match self
            .event(
                "fetch result",
                |e| matches!(e, Event::FetchFinished { fetch_id: id, .. } if *id == fetch_id),
            )
            .await
        {
            Event::FetchFinished { result, .. } => result,
            _ => unreachable!(),
        }
    }

    fn offer_local(&self, generation: u64, mimes: &[&str], paths: Vec<PathBuf>) {
        self.handle
            .send(Command::OfferLocal {
                generation,
                mime_types: mimes.iter().map(|m| m.to_string()).collect(),
                paths,
            })
            .unwrap();
    }

    /// The server takes the clipboard: an offer through its own engine.
    async fn server_offer(&self, serial: u32, mimes: &[&str], files: Vec<ClipboardFile>) {
        self.server
            .send(ClipboardMsg::Offer {
                serial,
                mime_types: mimes.iter().map(|m| m.to_string()).collect(),
                files,
            })
            .await
            .unwrap();
    }

    async fn remote_offer(&mut self) -> Event {
        self.event("remote offer", |e| matches!(e, Event::RemoteOffer { .. }))
            .await
    }

    fn clip_seen(&self) -> Vec<ClipboardMsg> {
        self.seen
            .borrow()
            .iter()
            .filter_map(|s| match s {
                Seen::Clip(m) => Some(m.clone()),
                Seen::Key => None,
            })
            .collect()
    }

    async fn end(self) -> (Vec<Event>, PathBuf) {
        self.control.cancel();
        let _ = tokio::time::timeout(WAIT, self.session).await.unwrap();
        tokio::time::timeout(WAIT, self.engine)
            .await
            .unwrap()
            .unwrap();
        let mut events = self.events;
        let mut rest = self.backlog;
        while let Ok(e) = events.try_recv() {
            rest.push(e);
        }
        (rest, self.spool_dir)
    }
}

fn file(path: &str, size: u64, dir: bool) -> ClipboardFile {
    ClipboardFile {
        path: path.into(),
        size,
        dir,
    }
}

/// The server answers its next request with `source`.
async fn answer_next(h: &mut Harness, data: Vec<u8>) -> (u32, ClipboardItem) {
    match h.server_event().await {
        PeerEvent::Request { id, item, .. } => {
            h.server.serve(id, ReadSource(io::Cursor::new(data)));
            (id, item)
        }
        other => panic!("expected a request, got {other:?}"),
    }
}

#[test]
fn unicode_text_goes_from_mac_to_server_on_request() {
    run(async {
        let mut h = start(true, |_| {});
        h.offer_local(7, &["text/plain;charset=utf-8"], vec![]);
        let PeerEvent::Offer {
            serial,
            mime_types,
            files,
        } = h.server_event().await
        else {
            panic!("no offer")
        };
        assert_eq!(serial, 1);
        assert_eq!(
            mime_types,
            TEXT_MIMES.iter().map(|m| m.to_string()).collect::<Vec<_>>()
        );
        assert!(files.is_empty());
        h.event("offered", |e| {
            matches!(
                e,
                Event::LocalOffered {
                    generation: 7,
                    serial: 1,
                    ..
                }
            )
        })
        .await;

        let text = "héllo ✓ 日本語 🦀\nzweite Zeile";
        let server = h.server.clone();
        let fetch = tokio::task::spawn_local(async move {
            let sink = MemorySinkShared::default();
            let got = server
                .fetch(
                    ClipboardItem::Mime("UTF8_STRING".into()),
                    1,
                    sink.clone(),
                    None,
                )
                .await;
            (got, sink.take())
        });
        // Any text flavour resolves to the offered one.
        let Event::LocalRead {
            read_id,
            mime_type,
            generation,
            ..
        } = h
            .event("read", |e| matches!(e, Event::LocalRead { .. }))
            .await
        else {
            unreachable!()
        };
        assert_eq!(
            (mime_type.as_str(), generation),
            ("text/plain;charset=utf-8", 7)
        );
        h.handle
            .send(Command::ProvideLocal {
                read_id,
                data: Some(text.as_bytes().to_vec()),
            })
            .unwrap();
        let (got, bytes) = fetch.await.unwrap();
        assert_eq!(got.unwrap(), text.len() as u64);
        assert_eq!(bytes, text.as_bytes());
        assert_eq!(h.handle.stats().pending_reads, 0);
        h.end().await;
    });
}

/// A fetch sink whose bytes the test reads afterwards.
#[derive(Clone, Default)]
struct MemorySinkShared(Rc<RefCell<Vec<u8>>>);

impl MemorySinkShared {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.0.borrow_mut())
    }
}

impl gliff_transport::clipboard::ChunkSink for MemorySinkShared {
    async fn write(&mut self, chunk: Bytes) -> io::Result<()> {
        self.0.borrow_mut().extend_from_slice(&chunk);
        Ok(())
    }
    async fn finish(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

#[test]
fn a_binary_image_larger_than_a_chunk_goes_both_ways() {
    run(async {
        let mut h = start(true, |_| {});
        // Mac to server: 3 chunks and a bit, through the ack window.
        let png = pattern(3 * CHUNK + 1234, 3);
        h.offer_local(1, &["image/png"], vec![]);
        assert!(matches!(
            h.server_event().await,
            PeerEvent::Offer { serial: 1, .. }
        ));
        let server = h.server.clone();
        let fetch = tokio::task::spawn_local(async move {
            let sink = MemorySinkShared::default();
            let r = server
                .fetch(
                    ClipboardItem::Mime("image/png".into()),
                    1,
                    sink.clone(),
                    None,
                )
                .await;
            (r, sink.take())
        });
        let Event::LocalRead { read_id, .. } = h
            .event("read", |e| matches!(e, Event::LocalRead { .. }))
            .await
        else {
            unreachable!()
        };
        h.handle
            .send(Command::ProvideLocal {
                read_id,
                data: Some(png.clone()),
            })
            .unwrap();
        let (r, bytes) = fetch.await.unwrap();
        r.unwrap();
        assert_eq!(bytes, png);
        let chunks = h
            .clip_seen()
            .iter()
            .filter(|m| matches!(m, ClipboardMsg::Data { .. }))
            .count();
        assert_eq!(chunks, 5, "four full chunks, the rest, then done");

        // Server to Mac.
        let jpeg = pattern(2 * CHUNK + 77, 9);
        h.server_offer(4, &["image/jpeg", "text/uri-list"], vec![])
            .await;
        let Event::RemoteOffer {
            serial,
            mime_types,
            files,
            ..
        } = h.remote_offer().await
        else {
            unreachable!()
        };
        assert_eq!(
            (serial, mime_types, files),
            (4, vec!["image/jpeg".to_string()], None)
        );
        let fetch_id = h
            .handle
            .fetch(4, FetchKind::Mime("image/jpeg".into()))
            .unwrap();
        let (_, item) = answer_next(&mut h, jpeg.clone()).await;
        assert_eq!(item, ClipboardItem::Mime("image/jpeg".into()));
        assert_eq!(h.finished(fetch_id).await, FetchResult::Data(jpeg));
        assert_eq!(h.handle.stats().active_fetches, 0);
        h.end().await;
    });
}

#[test]
fn an_empty_item_and_a_refused_read_end_cleanly() {
    run(async {
        let mut h = start(true, |_| {});
        h.offer_local(1, &["text/plain"], vec![]);
        h.server_event().await;
        for refuse in [false, true] {
            let server = h.server.clone();
            let fetch = tokio::task::spawn_local(async move {
                server
                    .fetch(
                        ClipboardItem::Mime("text/plain".into()),
                        1,
                        MemorySink::default(),
                        None,
                    )
                    .await
            });
            let Event::LocalRead { read_id, .. } = h
                .event("read", |e| matches!(e, Event::LocalRead { .. }))
                .await
            else {
                unreachable!()
            };
            let data = (!refuse).then(Vec::new);
            h.handle
                .send(Command::ProvideLocal { read_id, data })
                .unwrap();
            let r = fetch.await.unwrap();
            if refuse {
                assert!(matches!(r, Err(TransferError::Aborted)), "{r:?}");
            } else {
                assert_eq!(r.unwrap(), 0);
            }
        }
        h.end().await;
    });
}

/// A directory tree with an empty file, a nested one and Unicode names.
/// Each file's relative path and contents.
type Contents = Vec<(String, Vec<u8>)>;

fn source_tree() -> (tempfile::TempDir, Vec<PathBuf>, Contents) {
    let src = tempfile::tempdir().unwrap();
    let root = src.path().join("Photos été");
    std::fs::create_dir_all(root.join("sub/empty dir")).unwrap();
    let contents = vec![
        (
            "Photos été/naïve ✓.txt".to_string(),
            "contenu ✓".as_bytes().to_vec(),
        ),
        (
            "Photos été/sub/big.bin".to_string(),
            pattern(CHUNK + 999, 5),
        ),
        ("Photos été/empty".to_string(), Vec::new()),
        ("日本.md".to_string(), b"# solo".to_vec()),
    ];
    for (rel, data) in &contents {
        std::fs::write(src.path().join(rel), data).unwrap();
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("/", root.join("loop")).unwrap();
    let roots = vec![root, src.path().join("日本.md")];
    (src, roots, contents)
}

/// The server serves every file request from `local`, forever. The test no
/// longer reads server events afterwards.
fn serve_files(h: &mut Harness, local: gliff_transport::clipboard::files::LocalFiles) {
    let server = h.server.clone();
    let mut events = std::mem::replace(&mut h.server_events, rx_placeholder());
    tokio::task::spawn_local(async move {
        while let Some(ev) = events.recv().await {
            if let PeerEvent::Request { id, item, .. } = ev {
                match local.path_for(&item) {
                    Some(path) => server.serve(id, open_source(path).await.unwrap()),
                    None => server.refuse(id),
                }
            }
        }
    });
}

fn rx_placeholder() -> mpsc::UnboundedReceiver<PeerEvent> {
    mpsc::unbounded_channel().1
}

#[test]
fn copied_directories_and_files_from_the_server_land_in_the_spool() {
    run(async {
        let mut h = start(true, |_| {});
        let (_src, roots, contents) = source_tree();
        let local = list_files(&roots).unwrap();
        h.server_offer(2, &["text/plain"], local.entries.clone())
            .await;
        let Event::RemoteOffer {
            files,
            files_refused,
            ..
        } = h.remote_offer().await
        else {
            unreachable!()
        };
        let files = files.expect("files offered");
        assert_eq!(files_refused, None);
        assert_eq!(files.top_level, vec!["Photos été", "日本.md"]);
        assert_eq!(
            files.total_bytes,
            contents.iter().map(|(_, d)| d.len() as u64).sum::<u64>()
        );
        serve_files(&mut h, local);
        let fetch_id = h.handle.fetch(2, FetchKind::Files).unwrap();
        let FetchResult::Files(paths) = h.finished(fetch_id).await else {
            panic!("files not fetched")
        };
        assert_eq!(paths.len(), 2);
        for p in &paths {
            assert!(
                p.starts_with(&h.spool_dir),
                "{p:?} outside the session spool"
            );
        }
        let spool = paths[0].parent().unwrap().to_path_buf();
        for (rel, data) in &contents {
            assert_eq!(&std::fs::read(spool.join(rel)).unwrap(), data, "{rel}");
        }
        assert!(spool.join("Photos été/sub/empty dir").is_dir());
        assert!(
            !spool.join("Photos été/loop").exists(),
            "symlinks are not offered"
        );
        assert_eq!(h.handle.stats().live_spools, 1);
        // A second paste of the same offer reuses the files.
        let again = h.handle.fetch(2, FetchKind::Files).unwrap();
        assert_eq!(h.finished(again).await, FetchResult::Files(paths.clone()));
        assert_eq!(h.handle.stats().live_spools, 1);
        // A new selection keeps the old spool for upstream's grace period.
        h.server_offer(3, &["text/plain"], vec![]).await;
        h.remote_offer().await;
        assert!(spool.exists());
        h.end().await;
    });
}

#[test]
fn the_spool_is_removed_with_the_session() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let local = LocalSet::new();
    let (spool, src) = local.block_on(&rt, async {
        let mut h = start(true, |_| {});
        let (src, roots, _) = source_tree();
        let files = list_files(&roots).unwrap();
        h.server_offer(1, &[], files.entries.clone()).await;
        h.remote_offer().await;
        serve_files(&mut h, files);
        let id = h.handle.fetch(1, FetchKind::Files).unwrap();
        let FetchResult::Files(paths) = h.finished(id).await else {
            panic!()
        };
        // Replaced, so only the grace period keeps it.
        h.server_offer(2, &["text/plain"], vec![]).await;
        h.remote_offer().await;
        let spool = paths[0].parent().unwrap().to_path_buf();
        assert!(spool.exists());
        let handle_stats = h.handle.stats();
        assert_eq!(handle_stats.live_spools, 1);
        // Keep the tree alive until here.
        h.end().await;
        (spool, src)
    });
    drop(local);
    assert!(!spool.exists(), "retired spool outlived its session");
    drop(src);
}

#[test]
fn hostile_file_metadata_is_never_materialized() {
    run(async {
        let mut h = start(true, |c| c.max_file_bytes = 1 << 20);
        let long = "x".repeat(256);
        let cases: Vec<Vec<ClipboardFile>> = vec![
            vec![file("../escape", 1, false)],
            vec![file("/etc/passwd", 1, false)],
            vec![file("a/../../b", 1, false)],
            vec![file("Readme", 1, false), file("README", 1, false)],
            vec![file("a", 1, false), file("a/b", 1, false)],
            vec![file("orphan/b", 1, false)],
            vec![file("big", 2 << 20, false)],
            vec![file("new\nline", 1, false)],
            vec![file(&long, 1, false)],
            vec![file("d", 5, true)],
            vec![file("x", 1, false), file("x", 1, false)],
        ];
        for (serial, files) in (10..).zip(cases) {
            h.server_offer(serial, &[], files.clone()).await;
            let Event::RemoteOffer {
                files: summary,
                files_refused,
                ..
            } = h.remote_offer().await
            else {
                unreachable!()
            };
            assert_eq!(summary, None, "{files:?} accepted");
            assert!(files_refused.is_some(), "{files:?}");
            let id = h.handle.fetch(serial, FetchKind::Files).unwrap();
            assert_eq!(
                h.finished(id).await,
                FetchResult::Failed(FetchError::Replaced),
                "{files:?}"
            );
        }
        assert_eq!(h.handle.stats().live_spools, 0);
        assert!(!h.spool_dir.exists() || std::fs::read_dir(&h.spool_dir).unwrap().count() == 0);
        // The server never got a request for any of them.
        assert!(!h
            .clip_seen()
            .iter()
            .any(|m| matches!(m, ClipboardMsg::Request { .. })));
        h.end().await;
    });
}

/// Whether `dir` treats NFC and NFD spellings of a name as one file, as
/// APFS does.
fn normalization_insensitive(dir: &Path) -> bool {
    let nfc = dir.join("\u{e9}");
    std::fs::write(&nfc, b"").unwrap();
    let same = dir.join("e\u{301}").exists();
    std::fs::remove_file(nfc).unwrap();
    same
}

#[test]
fn names_colliding_on_this_volume_fail_without_overwriting() {
    run(async {
        let mut h = start(true, |_| {});
        if !normalization_insensitive(h._cache.path()) {
            eprintln!("volume is normalization-sensitive; collision case not applicable");
            h.end().await;
            return;
        }
        let files = vec![file("\u{e9}", 3, false), file("e\u{301}", 3, false)];
        h.server_offer(1, &[], files).await;
        let Event::RemoteOffer { files: summary, .. } = h.remote_offer().await else {
            unreachable!()
        };
        assert!(
            summary.is_some(),
            "distinct byte strings pass the offer check"
        );
        let server = h.server.clone();
        let mut events = std::mem::replace(&mut h.server_events, rx_placeholder());
        tokio::task::spawn_local(async move {
            while let Some(PeerEvent::Request { id, .. }) = events.recv().await {
                server.serve(id, ReadSource(io::Cursor::new(b"abc".to_vec())));
            }
        });
        let id = h.handle.fetch(1, FetchKind::Files).unwrap();
        let result = h.finished(id).await;
        assert!(
            matches!(result, FetchResult::Failed(FetchError::InvalidFiles(_))),
            "{result:?}"
        );
        assert_eq!(h.handle.stats().live_spools, 0, "failed spool kept");
        h.end().await;
    });
}

#[test]
fn disk_budget_and_wrong_sizes_fail_and_clean_up() {
    run(async {
        // Not enough room for the reserve.
        let mut h = start(true, |c| {
            c.free_space = |_| Ok(1 << 20);
            c.min_free_bytes = 2 << 20;
        });
        h.server_offer(1, &[], vec![file("a", 10, false)]).await;
        h.remote_offer().await;
        let id = h.handle.fetch(1, FetchKind::Files).unwrap();
        let result = h.finished(id).await;
        assert!(
            matches!(result, FetchResult::Failed(FetchError::NoSpace { needed, available }) if needed > available),
            "{result:?}"
        );
        assert!(result_message(&result).contains("not enough disk space"));
        assert_eq!(h.handle.stats().live_spools, 0);
        h.end().await;

        // A file longer, then shorter, than declared.
        let mut h = start(true, |_| {});
        for (serial, served, expected) in [
            (1u32, b"more than declared".to_vec(), "too large"),
            (2, b"x".to_vec(), "io"),
        ] {
            h.server_offer(serial, &[], vec![file("f", 5, false)]).await;
            h.remote_offer().await;
            let id = h.handle.fetch(serial, FetchKind::Files).unwrap();
            answer_next(&mut h, served).await;
            let result = h.finished(id).await;
            match expected {
                "too large" => assert_eq!(result, FetchResult::Failed(FetchError::TooLarge)),
                _ => assert!(
                    matches!(result, FetchResult::Failed(FetchError::Io(_))),
                    "{result:?}"
                ),
            }
            assert_eq!(h.handle.stats().live_spools, 0);
        }
        h.end().await;
    });
}

fn result_message(r: &FetchResult) -> String {
    match r {
        FetchResult::Failed(e) => e.to_string(),
        _ => String::new(),
    }
}

/// Answer the next request with a source that never ends.
async fn stall_next(h: &mut Harness) -> mpsc::Sender<io::Result<Bytes>> {
    let PeerEvent::Request { id, .. } = h.server_event().await else {
        panic!("no request")
    };
    let (tx, rx) = mpsc::channel(2);
    h.server.serve(id, rx);
    tx.send(Ok(Bytes::from_static(b"partial"))).await.unwrap();
    tx
}

#[test]
fn a_cancelled_fetch_aborts_on_both_sides() {
    run(async {
        let mut h = start(true, |_| {});
        h.server_offer(5, &["image/png"], vec![]).await;
        h.remote_offer().await;
        let id = h
            .handle
            .fetch(5, FetchKind::Mime("image/png".into()))
            .unwrap();
        let source = stall_next(&mut h).await;
        assert_eq!(h.handle.stats().active_fetches, 1);
        h.handle.send(Command::CancelFetch(id)).unwrap();
        assert_eq!(h.finished(id).await, FetchResult::Cancelled);
        // The server stops reading its source.
        tokio::time::timeout(WAIT, source.closed()).await.unwrap();
        assert!(h
            .clip_seen()
            .iter()
            .any(|m| matches!(m, ClipboardMsg::Abort { id } if id % 2 == 1)));
        let stats = h.handle.stats();
        assert_eq!((stats.active_fetches, stats.live_spools), (0, 0));
        // Cancelling again, or an unknown id, does nothing.
        h.handle.send(Command::CancelFetch(id)).unwrap();
        let (rest, _) = h.end().await;
        assert!(!rest
            .iter()
            .any(|e| matches!(e, Event::FetchFinished { .. })));
    });
}

#[test]
fn a_replaced_selection_cancels_obsolete_fetches() {
    run(async {
        let mut h = start(true, |_| {});
        h.server_offer(1, &["text/plain"], vec![]).await;
        h.remote_offer().await;
        let old = h
            .handle
            .fetch(1, FetchKind::Mime("text/plain".into()))
            .unwrap();
        let _source = stall_next(&mut h).await;
        h.server_offer(2, &["text/plain"], vec![]).await;
        h.remote_offer().await;
        assert_eq!(h.finished(old).await, FetchResult::Cancelled);
        let stale = h
            .handle
            .fetch(1, FetchKind::Mime("text/plain".into()))
            .unwrap();
        assert_eq!(
            h.finished(stale).await,
            FetchResult::Failed(FetchError::Replaced)
        );
        let current = h
            .handle
            .fetch(2, FetchKind::Mime("text/plain".into()))
            .unwrap();
        answer_next(&mut h, b"new".to_vec()).await;
        assert_eq!(
            h.finished(current).await,
            FetchResult::Data(b"new".to_vec())
        );
        h.end().await;
    });
}

#[test]
fn a_pending_fetch_ends_with_the_session() {
    run(async {
        let mut h = start(true, |_| {});
        h.server_offer(1, &["text/plain"], vec![]).await;
        h.remote_offer().await;
        let id = h
            .handle
            .fetch(1, FetchKind::Mime("text/plain".into()))
            .unwrap();
        let _source = stall_next(&mut h).await;
        let handle_stats = &h.handle;
        assert_eq!(handle_stats.stats().active_fetches, 1);
        let (rest, _) = h.end().await;
        assert!(rest.contains(&Event::FetchFinished {
            fetch_id: id,
            result: FetchResult::Failed(FetchError::Disconnected),
        }));
    });
}

#[test]
fn revocation_refuses_requests_and_aborts_reads_in_flight() {
    run(async {
        let mut h = start(true, |_| {});
        h.offer_local(1, &["text/plain"], vec![]);
        h.server_event().await;
        let server = h.server.clone();
        let fetch = tokio::task::spawn_local(async move {
            server
                .fetch(
                    ClipboardItem::Mime("text/plain".into()),
                    1,
                    MemorySink::default(),
                    None,
                )
                .await
        });
        h.event("read", |e| matches!(e, Event::LocalRead { .. }))
            .await;
        assert_eq!(h.handle.stats().pending_reads, 1);
        // The Mac clipboard now holds the server's own selection.
        h.handle.send(Command::RevokeLocal).unwrap();
        let r = fetch.await.unwrap();
        assert!(matches!(r, Err(TransferError::Aborted)), "{r:?}");
        let server = h.server.clone();
        let r = server
            .fetch(
                ClipboardItem::Mime("text/plain".into()),
                1,
                MemorySink::default(),
                None,
            )
            .await;
        assert!(matches!(r, Err(TransferError::Aborted)), "{r:?}");
        assert_eq!(h.handle.stats().pending_reads, 0);
        // A revocation alone sends nothing; a withdrawal tells the server.
        assert!(!h
            .clip_seen()
            .iter()
            .any(|m| matches!(m, ClipboardMsg::Offer { mime_types, .. } if mime_types.is_empty())));
        h.offer_local(2, &["text/plain"], vec![]);
        assert!(matches!(
            h.server_event().await,
            PeerEvent::Offer { serial: 2, .. }
        ));
        h.handle.send(Command::WithdrawLocal).unwrap();
        let PeerEvent::Offer {
            serial,
            mime_types,
            files,
        } = h.server_event().await
        else {
            panic!()
        };
        assert_eq!((serial, mime_types.len(), files.len()), (3, 0, 0));
        // Withdrawing again sends nothing more.
        h.handle.send(Command::WithdrawLocal).unwrap();
        h.offer_local(4, &["text/plain"], vec![]);
        assert!(matches!(
            h.server_event().await,
            PeerEvent::Offer { serial: 4, .. }
        ));
        // A request against an older serial is refused.
        let r = h
            .server
            .fetch(
                ClipboardItem::Mime("text/plain".into()),
                2,
                MemorySink::default(),
                None,
            )
            .await;
        assert!(matches!(r, Err(TransferError::Aborted)), "{r:?}");
        h.end().await;
    });
}

#[test]
fn only_offered_types_and_files_can_be_read() {
    run(async {
        let mut h = start(true, |_| {});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note ✓.txt");
        std::fs::write(&path, b"served from disk").unwrap();
        h.offer_local(1, &["text/plain;charset=utf-8"], vec![path]);
        let PeerEvent::Offer { serial, files, .. } = h.server_event().await else {
            panic!()
        };
        assert_eq!(files, vec![file("note ✓.txt", 16, false)]);
        for item in [
            ClipboardItem::Mime("image/png".into()),
            ClipboardItem::Mime("text/uri-list".into()),
            ClipboardItem::File(1),
        ] {
            let r = h
                .server
                .fetch(item.clone(), serial, MemorySink::default(), None)
                .await;
            assert!(matches!(r, Err(TransferError::Aborted)), "{item:?}: {r:?}");
        }
        let data = fetch_file(&mut h, serial, 0, true).await.unwrap();
        assert_eq!(data, b"served from disk");
        h.end().await;
    });
}

/// The server fetches file `index`; the native side allows (or refuses)
/// the read once asked.
async fn fetch_file(
    h: &mut Harness,
    serial: u32,
    index: u32,
    allow: bool,
) -> Result<Vec<u8>, TransferError> {
    let server = h.server.clone();
    let fetch = tokio::task::spawn_local(async move {
        let sink = MemorySinkShared::default();
        let r = server
            .fetch(ClipboardItem::File(index), serial, sink.clone(), None)
            .await;
        r.map(|_| sink.take())
    });
    let Event::LocalRead {
        read_id,
        file,
        mime_type,
        ..
    } = h
        .event("file read", |e| {
            matches!(e, Event::LocalRead { file: Some(_), .. })
        })
        .await
    else {
        unreachable!()
    };
    assert_eq!((file, mime_type.as_str()), (Some(index), ""));
    let command = if allow {
        Command::AllowFile(read_id)
    } else {
        Command::ProvideLocal {
            read_id,
            data: None,
        }
    };
    h.handle.send(command).unwrap();
    fetch.await.unwrap()
}

#[test]
fn file_reads_wait_for_the_native_side() {
    run(async {
        let mut h = start(true, |_| {});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, b"abc").unwrap();
        h.offer_local(1, &[], vec![path]);
        h.server_event().await;
        let refused = fetch_file(&mut h, 1, 0, false).await;
        assert!(
            matches!(refused, Err(TransferError::Aborted)),
            "{refused:?}"
        );
        assert_eq!(fetch_file(&mut h, 1, 0, true).await.unwrap(), b"abc");
        assert_eq!(h.handle.stats().pending_reads, 0);
        h.end().await;
    });
}

#[test]
fn a_file_replaced_or_changed_after_listing_is_not_served() {
    run(async {
        let mut h = start(true, |_| {});
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.txt"), dir.path().join("b.txt"));
        std::fs::write(&a, b"listed").unwrap();
        std::fs::write(&b, b"listed").unwrap();
        h.offer_local(1, &[], vec![a.clone(), b.clone()]);
        h.server_event().await;
        // Same name, another file (another inode), and a symlink.
        let other = dir.path().join("other");
        std::fs::write(&other, b"secret").unwrap();
        std::fs::rename(&other, &a).unwrap();
        // Same inode, grown.
        std::fs::write(&b, b"listed and more").unwrap();
        for index in [0, 1] {
            let r = fetch_file(&mut h, 1, index, true).await;
            assert!(matches!(r, Err(TransferError::Aborted)), "{index}: {r:?}");
        }
        std::fs::remove_file(&a).unwrap();
        std::os::unix::fs::symlink(&b, &a).unwrap();
        let r = fetch_file(&mut h, 1, 0, true).await;
        assert!(matches!(r, Err(TransferError::Aborted)), "symlink: {r:?}");
        h.end().await;
    });
}

#[test]
fn symlinks_and_special_files_are_not_offered() {
    run(async {
        let mut h = start(true, |_| {});
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::write(&target, b"x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        h.offer_local(1, &["text/plain"], vec![link]);
        let Event::LocalOffered {
            files,
            files_refused,
            ..
        } = h
            .event("offered", |e| matches!(e, Event::LocalOffered { .. }))
            .await
        else {
            unreachable!()
        };
        assert_eq!(files, 0);
        assert_eq!(
            files_refused.as_deref(),
            Some("symbolic links are not shared")
        );
        h.end().await;
    });
}

#[test]
fn invalidation_takes_effect_even_when_the_queue_is_full() {
    run(async {
        let mut h = start(true, |_| {});
        h.offer_local(1, &["text/plain"], vec![]);
        h.server_event().await;
        // Fill the data queue before the engine runs again.
        let mut busy = false;
        for read_id in 1000.. {
            if h.handle
                .send(Command::ProvideLocal {
                    read_id,
                    data: None,
                })
                .is_err()
            {
                busy = true;
                break;
            }
        }
        assert!(busy);
        // A newer offer that cannot be queued still voids the old one.
        assert!(h
            .handle
            .send(Command::OfferLocal {
                generation: 2,
                mime_types: vec!["text/plain".into()],
                paths: vec![],
            })
            .is_err());
        let r = h
            .server
            .fetch(
                ClipboardItem::Mime("text/plain".into()),
                1,
                MemorySink::default(),
                None,
            )
            .await;
        assert!(matches!(r, Err(TransferError::Aborted)), "{r:?}");
        // Revocation and opt-out never fail, full queue or not.
        h.handle.send(Command::RevokeLocal).unwrap();
        h.handle.send(Command::SetEnabled(false)).unwrap();
        h.end().await;
    });
}

#[test]
fn concurrent_requests_are_capped() {
    run(async {
        let mut h = start(true, |_| {});
        h.offer_local(1, &["text/plain"], vec![]);
        h.server_event().await;
        let mut fetches = Vec::new();
        for _ in 0..clipboard::MAX_SERVES + 2 {
            let server = h.server.clone();
            fetches.push(tokio::task::spawn_local(async move {
                server
                    .fetch(
                        ClipboardItem::Mime("text/plain".into()),
                        1,
                        MemorySink::default(),
                        None,
                    )
                    .await
            }));
        }
        let mut refused = 0;
        // Requests arrive in order: the first MAX_SERVES hold the slots.
        for fetch in fetches.split_off(clipboard::MAX_SERVES) {
            refused += matches!(fetch.await.unwrap(), Err(TransferError::Aborted)) as usize;
        }
        assert_eq!(refused, 2, "requests beyond the cap were not refused");
        assert_eq!(h.handle.stats().pending_reads, clipboard::MAX_SERVES as u64);
        h.end().await;
    });
}

#[test]
fn fetches_are_capped_and_queued_ones_are_answered_at_the_end() {
    run(async {
        let mut h = start(true, |_| {});
        h.server_offer(1, &["text/plain"], vec![]).await;
        h.remote_offer().await;
        let ids: Vec<u64> = (0..clipboard::MAX_FETCHES + 1)
            .map(|_| {
                h.handle
                    .fetch(1, FetchKind::Mime("text/plain".into()))
                    .unwrap()
            })
            .collect();
        let last = *ids.last().unwrap();
        assert_eq!(
            h.finished(last).await,
            FetchResult::Failed(FetchError::Busy)
        );
        // Queued and never processed: still answered once.
        let queued: Vec<u64> = (0..3)
            .map(|_| {
                h.handle
                    .fetch(1, FetchKind::Mime("text/plain".into()))
                    .unwrap()
            })
            .collect();
        let (rest, _) = h.end().await;
        for id in ids[..clipboard::MAX_FETCHES].iter().chain(&queued) {
            let answers = rest
                .iter()
                .filter(|e| matches!(e, Event::FetchFinished { fetch_id, .. } if fetch_id == id))
                .count();
            assert_eq!(answers, 1, "fetch {id}");
        }
    });
}

#[test]
fn the_cache_budget_spans_retained_spools() {
    run(async {
        let mut h = start(true, |c| c.max_cache_bytes = 4);
        h.server_offer(1, &[], vec![file("big", 5, false)]).await;
        h.remote_offer().await;
        let id = h.handle.fetch(1, FetchKind::Files).unwrap();
        let result = h.finished(id).await;
        assert_eq!(
            result,
            FetchResult::Failed(FetchError::CacheFull { limit: 4 })
        );
        assert_eq!(h.handle.stats().live_spools, 0);
        h.end().await;
    });
}

#[test]
fn a_stalled_engine_never_blocks_the_session() {
    run(async {
        // A server that floods clipboard messages at a client whose engine
        // does not run: the session ends instead of waiting.
        let (client_io, server_io) = tokio::io::duplex(1 << 20);
        tokio::task::spawn_local(async move {
            let (rd, wr) = tokio::io::split(server_io);
            let mut reader = Framed::new(rd);
            let mut writer = Framed::new(wr);
            let _ = reader.read_msg::<Greeting>().await;
            let _ = writer
                .write_msg(&ServerMsg::HelloAck {
                    version: PROTOCOL_VERSION,
                    session: SessionInfo {
                        headless: true,
                        output: "gliff-1".into(),
                    },
                    outputs: vec![],
                    features: vec![],
                })
                .await;
            for id in 0..(clipboard::PEER_QUEUE_MESSAGES as u32 + 10) {
                if writer
                    .write_msg(&ServerMsg::ClipboardAbort { id })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            std::future::pending::<()>().await;
        });
        let (_control, mut driver) = Control::new(FrameBudget::default());
        let _link = driver.attach_clipboard();
        let (deliveries, mut rx) = mpsc::channel::<Delivery>(32);
        tokio::task::spawn_local(async move { while rx.recv().await.is_some() {} });
        let (rd, wr) = tokio::io::split(client_io);
        let result = tokio::time::timeout(
            WAIT,
            session::run(
                rd,
                wr,
                SessionConfig {
                    support: DecoderSupport::h264(&[gliff_proto::ChromaMode::Single420]),
                    keymap: String::new(),
                    budget: FrameBudget::default(),
                    drain_on_close: false,
                },
                driver,
                deliveries,
            ),
        )
        .await
        .expect("the session waited for the clipboard engine");
        assert!(
            matches!(
                result,
                Err(gliff_client_core::events::SessionError::ClipboardOverload)
            ),
            "{result:?}"
        );
    });
}

#[test]
fn files_over_the_upstream_caps_are_not_offered() {
    run(async {
        let mut h = start(true, |_| {});
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("gone");
        h.offer_local(3, &["text/plain"], vec![missing]);
        let Event::LocalOffered {
            files,
            files_refused,
            ..
        } = h
            .event("offered", |e| matches!(e, Event::LocalOffered { .. }))
            .await
        else {
            unreachable!()
        };
        assert_eq!(files, 0);
        assert!(files_refused.is_some());
        let PeerEvent::Offer {
            files, mime_types, ..
        } = h.server_event().await
        else {
            panic!()
        };
        assert!(files.is_empty() && !mime_types.is_empty());
        h.end().await;
    });
}

#[test]
fn opt_out_sends_no_offers_or_bodies() {
    run(async {
        let mut h = start(false, |_| {});
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret.txt");
        std::fs::write(&path, b"secret").unwrap();
        h.offer_local(1, &["text/plain"], vec![path.clone()]);
        h.handle.send(Command::WithdrawLocal).unwrap();
        // The server offers and asks anyway.
        h.server_offer(1, &["text/plain"], vec![]).await;
        for item in [
            ClipboardItem::Mime("text/plain".into()),
            ClipboardItem::File(0),
        ] {
            for serial in [0, 1] {
                let r = h
                    .server
                    .fetch(item.clone(), serial, MemorySink::default(), None)
                    .await;
                assert!(matches!(r, Err(TransferError::Aborted)), "{r:?}");
            }
        }
        let id = h
            .handle
            .fetch(1, FetchKind::Mime("text/plain".into()))
            .unwrap();
        assert_eq!(
            h.finished(id).await,
            FetchResult::Failed(FetchError::Disabled)
        );
        let seen = h.clip_seen();
        assert!(
            seen.iter().all(|m| matches!(m, ClipboardMsg::Abort { .. })),
            "opt-out sent more than refusals: {seen:?}"
        );
        assert_eq!(h.control.stats().clipboard_bytes_sent, 0);
        let stats = h.handle.stats();
        assert_eq!(
            (
                stats.offers_sent,
                stats.empty_offers_sent,
                stats.offers_received
            ),
            (0, 0, 0)
        );
        assert!(!stats.enabled);

        // Switched on, then off again: the offer is withdrawn and a fetch
        // in flight fails.
        h.handle.send(Command::SetEnabled(true)).unwrap();
        h.offer_local(2, &["text/plain"], vec![path]);
        assert!(matches!(
            h.server_event().await,
            PeerEvent::Offer { serial: 1, .. }
        ));
        h.server_offer(2, &["text/plain"], vec![]).await;
        h.remote_offer().await;
        let id = h
            .handle
            .fetch(2, FetchKind::Mime("text/plain".into()))
            .unwrap();
        let _source = stall_next(&mut h).await;
        h.handle.send(Command::SetEnabled(false)).unwrap();
        assert_eq!(
            h.finished(id).await,
            FetchResult::Failed(FetchError::Disabled)
        );
        let PeerEvent::Offer {
            mime_types, files, ..
        } = h.server_event().await
        else {
            panic!()
        };
        assert!(mime_types.is_empty() && files.is_empty());
        let r = h
            .server
            .fetch(
                ClipboardItem::Mime("text/plain".into()),
                1,
                MemorySink::default(),
                None,
            )
            .await;
        assert!(matches!(r, Err(TransferError::Aborted)));
        h.end().await;
    });
}

async fn next_frame(deliveries: &mut mpsc::Receiver<Delivery>) -> u64 {
    tokio::time::timeout(WAIT, async {
        loop {
            if let Delivery::Frame(frame) = deliveries.recv().await.expect("session ended") {
                return frame.frame_id;
            }
        }
    })
    .await
    .expect("video waited behind the clipboard")
}

#[test]
fn clipboard_backpressure_preserves_video_and_input_then_cancels() {
    run(async {
        let mut h = start(true, |_| {});
        h.offer_local(1, &["image/png"], vec![]);
        h.server_event().await;
        // The server reads into a sink that never drains, so the transfer
        // stays open with a full window.
        let (stuck_tx, _stuck_rx) = mpsc::channel::<Bytes>(1);
        let server = h.server.clone();
        tokio::task::spawn_local(async move {
            let _ = server
                .fetch(ClipboardItem::Mime("image/png".into()), 1, stuck_tx, None)
                .await;
        });
        let Event::LocalRead { read_id, .. } = h
            .event("read", |e| matches!(e, Event::LocalRead { .. }))
            .await
        else {
            unreachable!()
        };
        h.handle
            .send(Command::ProvideLocal {
                read_id,
                data: Some(pattern(16 * CHUNK, 1)),
            })
            .unwrap();
        tokio::time::timeout(WAIT, async {
            while !h
                .seen
                .borrow()
                .iter()
                .any(|s| matches!(s, Seen::Clip(ClipboardMsg::Data { .. })))
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the clipboard became active");
        h.raw
            .send((
                ServerMsg::StreamConfig {
                    codec: gliff_proto::Codec::H264,
                    chroma: gliff_proto::ChromaMode::Single420,
                    pipeline: None,
                    width: 64,
                    height: 64,
                    scale_milli: 1000,
                    extradata: vec![],
                    aux_extradata: None,
                    view_width: 64,
                    view_height: 64,
                    fps_cap: 60,
                },
                Bytes::new(),
            ))
            .unwrap();
        // Annex B headers are enough for this transport test. Hold the
        // first four leases to fill the default native frame window.
        const IDR: &[u8] = &[0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 1, 0x65, 3];
        for frame_id in 0..5 {
            h.raw
                .send((
                    ServerMsg::VideoFrame {
                        frame_id,
                        pts_us: frame_id * 1_000,
                        keyframe: true,
                        damage: vec![],
                        data_len: IDR.len() as u32,
                        aux_len: 0,
                    },
                    Bytes::from_static(IDR),
                ))
                .unwrap();
        }
        for expected in 0..4 {
            assert_eq!(next_frame(&mut h.deliveries).await, expected);
        }
        assert_eq!(h.control.stats().in_flight_frames, 4);
        // Give the session task a chance to deliver a fifth frame before
        // asserting that the frame window holds it back.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(h.deliveries.try_recv().is_err());
        h.control
            .send_input(InputCommand::Key {
                keycode: 30,
                pressed: true,
            })
            .unwrap();
        h.control.report(0, FrameOutcome::Decoded).unwrap();
        assert_eq!(next_frame(&mut h.deliveries).await, 4);
        assert_eq!(h.control.stats().acks_sent, 1);
        assert_eq!(h.control.stats().peak_in_flight_frames, 4);
        assert_eq!(
            h.control.stats().peak_in_flight_bytes,
            (4 * IDR.len()) as u64
        );
        let seen = tokio::time::timeout(WAIT, async {
            loop {
                if h.seen.borrow().contains(&Seen::Key) {
                    break h.seen.borrow().clone();
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("input waited behind the clipboard");
        let chunks = seen
            .iter()
            .filter(|s| matches!(s, Seen::Clip(ClipboardMsg::Data { .. })))
            .count();
        assert!(
            chunks < 16,
            "the window did not bound the transfer ({chunks} chunks)"
        );
        let control = h.control.clone();
        let (_, spool) = h.end().await;
        assert!(!control.is_running());
        assert_eq!(control.stats().in_flight_frames, 0);
        assert!(!spool.exists());
    });
}

#[test]
fn an_oversized_chunk_ends_the_session() {
    run(async {
        let h = start(true, |_| {});
        h.raw
            .send((
                ServerMsg::ClipboardData {
                    id: 1,
                    offset: 0,
                    data_len: CHUNK as u32 + 1,
                    done: false,
                },
                Bytes::from(vec![0u8; CHUNK + 1]),
            ))
            .unwrap();
        let result = tokio::time::timeout(WAIT, h.session)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(result, Err(gliff_client_core::events::SessionError::ClipboardChunk(n)) if n as usize == CHUNK + 1),
            "{result:?}"
        );
        tokio::time::timeout(WAIT, h.engine).await.unwrap().unwrap();
    });
}
