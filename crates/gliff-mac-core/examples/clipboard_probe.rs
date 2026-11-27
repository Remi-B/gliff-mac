//! Live clipboard probe (task 11) through the public bridge API, against an
//! unmodified `gliff-server --headless` on a Linux/Hyprland host.
//!
//! Every payload is synthetic: generated here or from `/dev/urandom` on the
//! host. The Mac pasteboard is not touched (this probe stands in for the
//! app's pasteboard side); on the host, `wl-copy`/`wl-paste` play the Linux
//! applications. The host's clipboard is set to synthetic text before the
//! session starts, so the server's first offer carries nothing of the user's,
//! and cleared at the end. The report holds sizes, hashes and outcomes only.
//!
//! usage: clipboard_probe HOST USER ABSOLUTE_IDENTITY SERVER_PATH REPORT.json

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gliff_mac_core::*;

/// A small JSON value for the report (the workspace has no JSON or hash
/// crate for this one; adding one would change the recorded lockfile).
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(Map),
}

#[derive(Debug, Clone, PartialEq, Default)]
struct Map(Vec<(String, Value)>);

impl Map {
    fn new() -> Self {
        Self::default()
    }
    fn insert(&mut self, key: String, value: Value) {
        self.0.push((key, value));
    }
    fn values(&self) -> impl Iterator<Item = &Value> {
        self.0.iter().map(|(_, v)| v)
    }
}

impl Value {
    fn render(&self, indent: usize, out: &mut String) {
        let pad = |n| " ".repeat(n);
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Number(n) => out.push_str(n),
            Self::String(s) => {
                out.push('"');
                for c in s.chars() {
                    match c {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            Self::Array(items) if items.is_empty() => out.push_str("[]"),
            Self::Array(items) => {
                out.push_str("[\n");
                for (i, item) in items.iter().enumerate() {
                    out.push_str(&pad(indent + 1));
                    item.render(indent + 1, out);
                    out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                out.push_str(&pad(indent));
                out.push(']');
            }
            Self::Object(map) if map.0.is_empty() => out.push_str("{}"),
            Self::Object(map) => {
                out.push_str("{\n");
                for (i, (k, v)) in map.0.iter().enumerate() {
                    out.push_str(&pad(indent + 1));
                    Self::String(k.clone()).render(indent + 1, out);
                    out.push_str(": ");
                    v.render(indent + 1, out);
                    out.push_str(if i + 1 < map.0.len() { ",\n" } else { "\n" });
                }
                out.push_str(&pad(indent));
                out.push('}');
            }
        }
    }
}

impl From<bool> for Value {
    fn from(b: bool) -> Self {
        Self::Bool(b)
    }
}
macro_rules! number {
    ($($t:ty),*) => {$(impl From<$t> for Value {
        fn from(n: $t) -> Self { Self::Number(n.to_string()) }
    })*};
}
number!(u32, u64, usize, i32);
impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Self::String(s.into())
    }
}
impl From<String> for Value {
    fn from(s: String) -> Self {
        Self::String(s)
    }
}
impl From<&String> for Value {
    fn from(s: &String) -> Self {
        Self::String(s.clone())
    }
}
impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(v: Vec<T>) -> Self {
        Self::Array(v.into_iter().map(Into::into).collect())
    }
}
impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(v: Option<T>) -> Self {
        v.map_or(Self::Null, Into::into)
    }
}

macro_rules! json {
    (null) => { Value::Null };
    ({ $($k:literal : $v:expr),* $(,)? }) => {
        // Cloned so a value can still be compared after it is reported.
        Value::Object(Map(vec![$(($k.to_string(), Value::from(($v).clone()))),*]))
    };
    ($e:expr) => { Value::from($e) };
}

// Some fields are only read through `Debug`, in the report.
#[allow(dead_code)]
#[derive(Debug)]
enum Ev {
    Connected,
    Ended(SessionEnd),
    Offer(RemoteClipboardOffer),
    Read(LocalClipboardRead),
    Offered(LocalClipboardOffered),
    Fetched(u64, ClipboardFetchResult),
    Transfer(ClipboardTransfer),
}

struct Delegate {
    events: Mutex<Sender<Ev>>,
    session: Mutex<std::sync::Weak<GliffSession>>,
}

impl Delegate {
    fn send(&self, e: Ev) {
        let _ = self.events.lock().unwrap().send(e);
    }
}

impl SessionDelegate for Delegate {
    fn on_connected(&self, _: ServerHello) {
        self.send(Ev::Connected);
    }
    fn on_video_config(&self, _: VideoConfig) {}
    fn on_frame(&self, frame: EncodedFrame) {
        // No decoder here: acknowledge so the server keeps streaming.
        if let Some(session) = self.session.lock().unwrap().upgrade() {
            let _ = session.report_decode(frame.frame_id, DecodeOutcome::Decoded);
        }
    }
    fn on_cursor_shape(&self, _: CursorShape) {}
    fn on_cursor_position(&self, _: CursorPosition) {}
    fn on_server_error(&self, _: u16, _: String) {}
    fn on_ended(&self, end: SessionEnd) {
        self.send(Ev::Ended(end));
    }
}

impl ClipboardDelegate for Delegate {
    fn on_remote_clipboard_offer(&self, offer: RemoteClipboardOffer) {
        self.send(Ev::Offer(offer));
    }
    fn on_local_clipboard_read(&self, read: LocalClipboardRead) {
        self.send(Ev::Read(read));
    }
    fn on_local_clipboard_offered(&self, offered: LocalClipboardOffered) {
        self.send(Ev::Offered(offered));
    }
    fn on_clipboard_fetch_finished(&self, id: u64, result: ClipboardFetchResult) {
        self.send(Ev::Fetched(id, result));
    }
    fn on_clipboard_transfer(&self, transfer: ClipboardTransfer) {
        self.send(Ev::Transfer(transfer));
    }
}

struct Host {
    target: String,
    identity: String,
}

const ENV: &str = "export XDG_RUNTIME_DIR=/run/user/$(id -u) WAYLAND_DISPLAY=wayland-1; \
     export HYPRLAND_INSTANCE_SIGNATURE=$(ls -t $XDG_RUNTIME_DIR/hypr | head -1); ";

impl Host {
    /// Runs `script` on the host with the compositor environment.
    fn run(&self, script: &str, stdin: &[u8]) -> Vec<u8> {
        let mut child = Command::new("/usr/bin/ssh")
            .args([
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "AddressFamily=inet",
            ])
            .args(["-i", &self.identity, &self.target])
            .arg(format!("{ENV}{script}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("ssh");
        child.stdin.take().unwrap().write_all(stdin).unwrap();
        child.wait_with_output().expect("ssh output").stdout
    }

    fn text(&self, script: &str) -> String {
        String::from_utf8_lossy(&self.run(script, b""))
            .trim()
            .to_owned()
    }
}

fn sha(data: &[u8]) -> String {
    let mut child = Command::new("/usr/bin/shasum")
        .args(["-a", "256"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("shasum");
    child.stdin.take().unwrap().write_all(data).unwrap();
    let out = child.wait_with_output().expect("shasum output").stdout;
    String::from_utf8_lossy(&out)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned()
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u32).wrapping_mul(2654435761) >> 24) as u8 ^ seed)
        .collect()
}

struct Probe {
    session: Arc<GliffSession>,
    events: Receiver<Ev>,
    backlog: Vec<Ev>,
    /// Synthetic local items by mime type, served on request.
    local: BTreeMap<String, Vec<u8>>,
    reads_served: u32,
}

impl Probe {
    /// Waits for an event matching `pred`, serving local reads meanwhile.
    fn wait(&mut self, what: &str, limit: Duration, pred: impl Fn(&Ev) -> bool) -> Option<Ev> {
        if let Some(i) = self.backlog.iter().position(&pred) {
            return Some(self.backlog.remove(i));
        }
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let ev = match self.events.recv_timeout(left) {
                Ok(ev) => ev,
                Err(_) => {
                    eprintln!("timeout waiting for {what}");
                    return None;
                }
            };
            if let Ev::Read(read) = &ev {
                self.serve(read.clone());
            }
            if pred(&ev) {
                return Some(ev);
            }
            if !matches!(ev, Ev::Read(_) | Ev::Transfer(_)) {
                self.backlog.push(ev);
            }
        }
    }

    fn serve(&mut self, read: LocalClipboardRead) {
        // A file read: the app checks its pasteboard; the probe allows it.
        if read.file_index.is_some() {
            self.reads_served += 1;
            return self
                .session
                .allow_local_clipboard_file(read.read_id)
                .unwrap();
        }
        match self.local.get(&read.mime_type) {
            Some(data) => {
                self.reads_served += 1;
                self.session
                    .provide_local_clipboard(read.read_id, data.clone())
                    .unwrap()
            }
            None => self.session.refuse_local_clipboard(read.read_id).unwrap(),
        }
    }

    /// Serves reads for `duration` while a host command runs elsewhere.
    fn pump(&mut self, duration: Duration) {
        let _ = self.wait("nothing", duration, |_| false);
    }

    fn offer(&mut self, generation: u64, items: &[(&str, Vec<u8>)], files: Vec<String>) -> bool {
        self.local = items
            .iter()
            .map(|(m, d)| (m.to_string(), d.clone()))
            .collect();
        self.session
            .offer_local_clipboard(LocalClipboardOffer {
                generation,
                mime_types: self.local.keys().cloned().collect(),
                file_paths: files,
            })
            .unwrap();
        self.wait(
            "offered",
            Duration::from_secs(10),
            |e| matches!(e, Ev::Offered(o) if o.generation == generation),
        )
        .is_some()
    }

    fn remote_offer(
        &mut self,
        pred: impl Fn(&RemoteClipboardOffer) -> bool,
    ) -> Option<RemoteClipboardOffer> {
        match self.wait(
            "remote offer",
            Duration::from_secs(15),
            |e| matches!(e, Ev::Offer(o) if pred(o)),
        ) {
            Some(Ev::Offer(o)) => Some(o),
            _ => None,
        }
    }

    fn fetched(&mut self, id: u64, limit: Duration) -> Option<ClipboardFetchResult> {
        match self.wait(
            "fetch",
            limit,
            |e| matches!(e, Ev::Fetched(i, _) if *i == id),
        ) {
            Some(Ev::Fetched(_, r)) => Some(r),
            _ => None,
        }
    }
}

/// `(relative path, kind, size, sha256)` of every entry under `root`.
fn local_tree(root: &Path) -> Vec<(String, String, u64, String)> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String, u64, String)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir).unwrap().flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let rel = e
                .path()
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let meta = std::fs::symlink_metadata(e.path()).unwrap();
            if meta.is_dir() {
                out.push((rel, "d".into(), 0, String::new()));
                walk(base, &e.path(), out);
            } else {
                let data = std::fs::read(e.path()).unwrap();
                out.push((rel, "f".into(), data.len() as u64, sha(&data)));
            }
        }
    }
    let mut out = Vec::new();
    let name = root.file_name().unwrap().to_string_lossy().into_owned();
    out.push((name.clone(), "d".into(), 0, String::new()));
    walk(root.parent().unwrap(), root, &mut out);
    out.sort();
    out
}

/// The same listing on the host, for the top-level paths of a URI list
/// read from stdin, one `kind<TAB>size<TAB>sha256<TAB>path` line per entry.
const REMOTE_TREE: &str = r#"python3 -c '
import hashlib, os, sys, urllib.parse
out = []
for line in sys.stdin.read().splitlines():
    line = line.strip()
    if not line.startswith("file://"): continue
    top = urllib.parse.unquote(line[7:])
    base = os.path.dirname(top)
    if not os.path.isdir(top):
        data = open(top, "rb").read()
        out.append([os.path.basename(top), "f", len(data), hashlib.sha256(data).hexdigest()])
        continue
    out.append([os.path.basename(top), "d", 0, ""])
    for d, dirs, files in os.walk(top):
        for n in dirs:
            out.append([os.path.relpath(os.path.join(d, n), base), "d", 0, ""])
        for n in files:
            p = os.path.join(d, n)
            data = open(p, "rb").read()
            out.append([os.path.relpath(p, base), "f", len(data), hashlib.sha256(data).hexdigest()])
out.sort()
for path, kind, size, digest in out:
    print("\t".join([kind, str(size), digest, path]))
'"#;

/// The listing as the host prints it.
fn tree_lines(tree: &[(String, String, u64, String)]) -> Vec<String> {
    let mut lines: Vec<String> = tree
        .iter()
        .map(|(p, k, s, h)| format!("{k}\t{s}\t{h}\t{p}"))
        .collect();
    lines.sort();
    lines
}

/// Host output lines, in the same order as `tree_lines`.
fn lines(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    lines.sort();
    lines
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 6 {
        return Err("usage: clipboard_probe HOST USER IDENTITY SERVER_PATH REPORT".into());
    }
    let host = Host {
        target: format!("{}@{}", args[2], args[1]),
        identity: args[3].clone(),
    };
    let work = format!(".cache/gliff-mac-live/clip-{}", std::process::id());
    let mut report = Map::new();
    let mut passed = Map::new();

    let outputs_before = host.text("hyprctl monitors all | grep -c '^Monitor gliff-' || true");
    host.run(
        &format!("mkdir -p {work}; printf 'gliff synthetic start' | wl-copy >/dev/null 2>&1"),
        b"",
    );

    let cache = tempfile::tempdir()?;
    let session = GliffSession::new(
        ConnectionTarget::Ssh {
            host: args[1].clone(),
            user: Some(args[2].clone()),
            port: None,
            identity_file: Some(args[3].clone()),
            server_path: Some(args[4].clone()),
            headless: true,
            output: None,
            video_mode: VideoMode::Cpu,
        },
        SessionOptions {
            chroma: vec![ChromaMode::Single420],
            keymap: String::new(),
            max_in_flight_frames: 64,
            min_in_flight_bytes: 1 << 30,
        },
    )?;
    let (tx, events) = channel();
    let delegate = Arc::new(Delegate {
        events: Mutex::new(tx),
        session: Mutex::new(Arc::downgrade(&session)),
    });
    session.attach_clipboard(
        delegate.clone(),
        ClipboardOptions {
            enabled: true,
            cache_directory: cache.path().to_string_lossy().into_owned(),
            max_file_bytes: 1 << 30,
            min_free_bytes: 1 << 28,
            max_cache_bytes: 1 << 32,
        },
    )?;
    session.start(delegate)?;
    let mut p = Probe {
        session: session.clone(),
        events,
        backlog: Vec::new(),
        local: BTreeMap::new(),
        reads_served: 0,
    };
    let connected = p
        .wait("connected", Duration::from_secs(30), |e| {
            matches!(e, Ev::Connected)
        })
        .is_some();
    passed.insert("connected".into(), json!(connected));
    if !connected {
        return Err("no connection".into());
    }
    // The server's first offer: the synthetic start text.
    let first = p.remote_offer(|o| !o.mime_types.is_empty());
    passed.insert("initial_offer_received".into(), json!(first.is_some()));

    // 1. Mac to Linux: Unicode text.
    let text = "Gliff ✓ macOS→Linux: héllo, 日本語, 🦀\nzweite Zeile\n"
        .as_bytes()
        .to_vec();
    p.offer(1, &[("text/plain;charset=utf-8", text.clone())], vec![]);
    let paste = std::thread::spawn({
        let h = Host {
            target: host.target.clone(),
            identity: host.identity.clone(),
        };
        move || h.run("wl-paste --no-newline --type text/plain", b"")
    });
    p.pump(Duration::from_secs(4));
    let got = paste.join().unwrap();
    report.insert(
        "mac_to_linux_text".into(),
        json!({"bytes": text.len(), "sha256": sha(&text), "pasted_sha256": sha(&got)}),
    );
    passed.insert("mac_to_linux_text".into(), json!(got == text));

    // 2. Mac to Linux: a binary image payload over several chunks.
    let png = pattern(3 * 256 * 1024 + 4321, 7);
    p.offer(2, &[("image/png", png.clone())], vec![]);
    let paste = std::thread::spawn({
        let h = Host {
            target: host.target.clone(),
            identity: host.identity.clone(),
        };
        move || h.text("wl-paste --type image/png | sha256sum | cut -d' ' -f1")
    });
    p.pump(Duration::from_secs(5));
    let pasted = paste.join().unwrap();
    report.insert(
        "mac_to_linux_image".into(),
        json!({"bytes": png.len(), "sha256": sha(&png), "pasted_sha256": pasted}),
    );
    passed.insert("mac_to_linux_image".into(), json!(pasted == sha(&png)));

    // 3. Mac to Linux: a directory with Unicode names, an empty file, an
    // empty directory and a nested binary file.
    let src = tempfile::tempdir()?;
    let root = src.path().join("Dossier été ✓");
    std::fs::create_dir_all(root.join("sub/empty dir"))?;
    std::fs::write(root.join("naïve ✓.txt"), "contenu synthétique ✓\n")?;
    std::fs::write(root.join("empty"), b"")?;
    std::fs::write(root.join("sub/日本.bin"), pattern(300_000, 3))?;
    let expected = local_tree(&root);
    p.offer(
        3,
        &[("text/plain;charset=utf-8", b"Dossier".to_vec())],
        vec![root.to_string_lossy().into_owned()],
    );
    let paste = std::thread::spawn({
        let h = Host {
            target: host.target.clone(),
            identity: host.identity.clone(),
        };
        move || h.text(&format!("wl-paste --type text/uri-list | {REMOTE_TREE}"))
    });
    p.pump(Duration::from_secs(6));
    let remote = lines(&paste.join().unwrap());
    report.insert(
        "mac_to_linux_files".into(),
        json!({"expected": tree_lines(&expected), "pasted": remote.clone()}),
    );
    passed.insert(
        "mac_to_linux_files".into(),
        json!(remote == tree_lines(&expected)),
    );

    // 4. Revocation and withdrawal: nothing readable afterwards.
    p.offer(
        4,
        &[("text/plain;charset=utf-8", b"revoked soon".to_vec())],
        vec![],
    );
    session.revoke_local_clipboard()?;
    let refused_before = session.clipboard_stats().requests_refused;
    let paste = std::thread::spawn({
        let h = Host {
            target: host.target.clone(),
            identity: host.identity.clone(),
        };
        // The exit status follows the output, so a timeout (124) cannot pass
        // for a refusal.
        move || {
            h.run(
                "timeout 10 wl-paste --no-newline --type text/plain 2>/dev/null; echo \"exit=$?\"",
                b"",
            )
        }
    });
    p.pump(Duration::from_secs(3));
    let output = String::from_utf8_lossy(&paste.join().unwrap()).into_owned();
    let (after_revoke, status) = output
        .rsplit_once("exit=")
        .map(|(data, status)| (data.to_owned(), status.trim().to_owned()))
        .unwrap_or_default();
    let refused = session.clipboard_stats().requests_refused - refused_before;
    session.withdraw_local_clipboard()?;
    p.pump(Duration::from_secs(1));
    let types_after_withdraw = host.text("wl-paste --list-types 2>&1 | head -3");
    report.insert("revocation".into(), json!({"bytes_after_revoke": after_revoke.len(), "paste_exit_status": status.clone(), "requests_refused": refused, "types_after_withdraw": types_after_withdraw}));
    passed.insert(
        "revoked_offer_unreadable".into(),
        json!(after_revoke.is_empty() && !status.is_empty() && status != "124" && refused >= 1),
    );
    passed.insert(
        "withdrawn_offer_gone".into(),
        json!(!types_after_withdraw.contains("text/plain")),
    );

    // 5. Linux to Mac: Unicode text.
    let text = "Gliff ✓ Linux→macOS: Ελληνικά, 中文, 🐧\n"
        .as_bytes()
        .to_vec();
    host.run(&format!("cat > {work}/text; wl-copy --type 'text/plain;charset=utf-8' < {work}/text >/dev/null 2>&1"), &text);
    let offer = p.remote_offer(|o| o.mime_types.iter().any(|m| m.starts_with("text/plain")));
    let got = offer.and_then(|o| {
        let id = session
            .fetch_remote_clipboard(o.serial, "text/plain;charset=utf-8".into())
            .ok()?;
        p.fetched(id, Duration::from_secs(10))
    });
    let ok = matches!(&got, Some(ClipboardFetchResult::Data { data }) if *data == text);
    report.insert(
        "linux_to_mac_text".into(),
        json!({"bytes": text.len(), "sha256": sha(&text), "ok": ok}),
    );
    passed.insert("linux_to_mac_text".into(), json!(ok));

    // 6. Linux to Mac: a binary image from /dev/urandom.
    let remote_sha = host.text(&format!(
        "head -c 900000 /dev/urandom > {work}/img; sha256sum {work}/img | cut -d' ' -f1; \
         wl-copy --type image/png < {work}/img >/dev/null 2>&1"
    ));
    let offer = p.remote_offer(|o| o.mime_types.contains(&"image/png".to_string()));
    let started = Instant::now();
    let got = offer.and_then(|o| {
        let id = session
            .fetch_remote_clipboard(o.serial, "image/png".into())
            .ok()?;
        p.fetched(id, Duration::from_secs(20))
    });
    let got_sha = match &got {
        Some(ClipboardFetchResult::Data { data }) => sha(data),
        other => format!("{other:?}"),
    };
    report.insert("linux_to_mac_image".into(), json!({"bytes": 900000, "sha256": remote_sha, "fetched_sha256": got_sha, "elapsed_ms": started.elapsed().as_millis() as u64}));
    passed.insert("linux_to_mac_image".into(), json!(got_sha == remote_sha));

    // 7. Linux to Mac: files and directories into the app cache.
    let tree_script = format!(
        "cd {work} && rm -rf tree && mkdir -p 'tree/Fichiers été ✓/sub/empty dir' && \
         printf 'contenu ✓\\n' > 'tree/Fichiers été ✓/naïve ✓.txt' && : > 'tree/Fichiers été ✓/empty' && \
         head -c 400000 /dev/urandom > 'tree/Fichiers été ✓/sub/日本.bin' && printf 'solo' > 'tree/solo ✓.md' && \
         python3 -c 'import os, urllib.parse; print(\"\".join(\"file://\" + urllib.parse.quote(os.path.abspath(p)) + \"\\r\\n\" for p in [\"tree/Fichiers été ✓\", \"tree/solo ✓.md\"]), end=\"\")' > uris && \
         wl-copy --type text/uri-list < uris >/dev/null 2>&1; cat uris | {REMOTE_TREE}"
    );
    let remote_tree = lines(&host.text(&tree_script));
    let offer = p.remote_offer(|o| o.files.is_some() || o.files_refused.is_some());
    let fetched = offer.as_ref().and_then(|o| {
        let id = session.fetch_remote_files(o.serial).ok()?;
        p.fetched(id, Duration::from_secs(20))
    });
    let mut pasted = Vec::new();
    let mut inside_cache = true;
    if let Some(ClipboardFetchResult::Files { paths }) = &fetched {
        for path in paths {
            let path = PathBuf::from(path);
            inside_cache &= path.starts_with(cache.path());
            if path.is_dir() {
                pasted.extend(local_tree(&path));
            } else {
                let data = std::fs::read(&path)?;
                pasted.push((
                    path.file_name().unwrap().to_string_lossy().into_owned(),
                    "f".into(),
                    data.len() as u64,
                    sha(&data),
                ));
            }
        }
        pasted.sort();
    }
    let live_spools = session.clipboard_stats().live_spools;
    report.insert("linux_to_mac_files".into(), json!({
        "offer_top_level": offer.as_ref().and_then(|o| o.files.as_ref()).map(|f| f.top_level.clone()),
        "expected": remote_tree.clone(), "pasted": tree_lines(&pasted), "inside_cache": inside_cache, "live_spools": live_spools}));
    passed.insert(
        "linux_to_mac_files".into(),
        json!(tree_lines(&pasted) == remote_tree && inside_cache && live_spools == 1),
    );

    // 8. Cancellation of a large transfer, and a selection replaced mid-transfer.
    host.run(&format!("head -c 30000000 /dev/urandom > {work}/big; wl-copy --type image/png < {work}/big >/dev/null 2>&1"), b"");
    let big = p.remote_offer(|o| o.mime_types.contains(&"image/png".to_string()));
    let mut cancel = json!(null);
    let mut replaced = json!(null);
    if let Some(big) = big {
        let id = session.fetch_remote_clipboard(big.serial, "image/png".into())?;
        std::thread::sleep(Duration::from_millis(150));
        session.cancel_clipboard_fetch(id)?;
        let result = p.fetched(id, Duration::from_secs(5));
        p.pump(Duration::from_millis(500));
        let stats = session.clipboard_stats();
        cancel =
            json!({"result": format!("{result:?}"), "active_fetches_after": stats.active_fetches});
        passed.insert(
            "cancelled".into(),
            json!(
                matches!(result, Some(ClipboardFetchResult::Cancelled))
                    && stats.active_fetches == 0
            ),
        );

        let id = session.fetch_remote_clipboard(big.serial, "image/png".into())?;
        std::thread::sleep(Duration::from_millis(150));
        host.run("printf 'replacement ✓' | wl-copy >/dev/null 2>&1", b"");
        let result = p.fetched(id, Duration::from_secs(10));
        let next = p.remote_offer(|o| o.serial > big.serial);
        replaced = json!({"result": format!("{result:?}"), "new_offer": next.is_some()});
        passed.insert(
            "replaced_selection_cancels".into(),
            json!(matches!(result, Some(ClipboardFetchResult::Cancelled)) && next.is_some()),
        );
    }
    report.insert("cancel".into(), cancel);
    report.insert("replaced".into(), replaced);

    // 9. Opt-out: no offer goes out or comes in.
    session.set_clipboard_sharing(false)?;
    p.pump(Duration::from_millis(500));
    let before = session.stats();
    let clip_before = session.clipboard_stats();
    p.offer(
        9,
        &[(
            "text/plain;charset=utf-8",
            b"must not leave the Mac".to_vec(),
        )],
        vec![],
    );
    host.run("printf 'opt-out test ✓' | wl-copy >/dev/null 2>&1", b"");
    let leaked = p.remote_offer(|_| true);
    let types = host.text("wl-paste --list-types 2>&1 | head -3");
    let after = session.stats();
    let clip_after = session.clipboard_stats();
    report.insert(
        "opt_out".into(),
        json!({
        "clipboard_messages_sent": after.clipboard_messages_sent - before.clipboard_messages_sent,
        "clipboard_bytes_sent": after.clipboard_bytes_sent - before.clipboard_bytes_sent,
        "offers_sent": clip_after.offers_sent - clip_before.offers_sent,
        "remote_offer_delivered": leaked.is_some(), "host_types": types}),
    );
    passed.insert(
        "opt_out_silent".into(),
        json!(
            leaked.is_none()
                && after.clipboard_messages_sent == before.clipboard_messages_sent
                && clip_after.offers_sent == clip_before.offers_sent
        ),
    );

    // 10. Teardown.
    report.insert("reads_served".into(), json!(p.reads_served));
    report.insert(
        "session_stats".into(),
        json!({
        "clipboard_messages_received": after.clipboard_messages_received,
        "clipboard_messages_sent": after.clipboard_messages_sent,
        "clipboard_bytes_sent": after.clipboard_bytes_sent,
        "frames_delivered": after.frames_delivered, "acks_sent": after.acks_sent}),
    );
    session.cancel();
    let end = p.wait("end", Duration::from_secs(15), |e| {
        matches!(e, Ev::Ended(_))
    });
    let final_stats = session.clipboard_stats();
    drop(session);
    std::thread::sleep(Duration::from_secs(1));
    let cache_left = walkdir_count(cache.path());
    let servers = host.text("pgrep -f '[g]liff-server.*--stdio' | wc -l");
    let outputs_after = host.text("hyprctl monitors all | grep -c '^Monitor gliff-' || true");
    let server_spools =
        host.text("find ~/.cache/gliff/clipboard -mindepth 1 -maxdepth 1 2>/dev/null | wc -l");
    let local_ssh = String::from_utf8_lossy(
        &Command::new("/usr/bin/pgrep")
            .args(["-f", "[g]liff-server.*--stdio"])
            .output()?
            .stdout,
    )
    .lines()
    .count()
    .to_string();
    host.run(
        &format!("wl-copy --clear >/dev/null 2>&1; rm -rf {work}"),
        b"",
    );
    report.insert("teardown".into(), json!({
        "end": format!("{:?}", end), "active_fetches": final_stats.active_fetches,
        "pending_reads": final_stats.pending_reads, "live_spools": final_stats.live_spools,
        "local_cache_entries": cache_left, "host_servers": servers, "gliff_outputs_before": outputs_before,
        "gliff_outputs_after": outputs_after, "host_server_spools": server_spools, "local_ssh": local_ssh}));
    passed.insert(
        "clean_teardown".into(),
        json!(
            final_stats.active_fetches == 0
                && final_stats.pending_reads == 0
                && final_stats.live_spools == 0
                && cache_left == 0
                && servers == "0"
                && outputs_after == outputs_before
                && local_ssh == "0"
        ),
    );
    // Every check must have run: a skipped one is a failure, not a pass.
    const EXPECTED: [&str; 14] = [
        "connected",
        "initial_offer_received",
        "mac_to_linux_text",
        "mac_to_linux_image",
        "mac_to_linux_files",
        "revoked_offer_unreadable",
        "withdrawn_offer_gone",
        "linux_to_mac_text",
        "linux_to_mac_image",
        "linux_to_mac_files",
        "cancelled",
        "replaced_selection_cancels",
        "opt_out_silent",
        "clean_teardown",
    ];
    for name in EXPECTED {
        if !passed.0.iter().any(|(k, _)| k == name) {
            passed.insert(name.into(), json!(false));
        }
    }
    let all = passed.0.len() == EXPECTED.len() && passed.values().all(|v| v == &json!(true));
    report.insert("passed".into(), Value::Object(passed));
    report.insert("all_passed".into(), json!(all));
    std::fs::write(&args[5], {
        let mut out = String::new();
        Value::Object(report).render(0, &mut out);
        out + "\n"
    })?;
    println!("all passed: {all}");
    if all {
        Ok(())
    } else {
        Err("some checks failed; see the report".into())
    }
}

fn walkdir_count(dir: &Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or(0)
}
