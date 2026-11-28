# Task 11 implementation record

Updated 2026-11-28 (review fixes included). Branch `feat/shared-clipboard`, based on `main` at `f1f7968` (task 14
merged). Upstream stays unmodified at `58c742452ded3f10a2ce61f60eb4845f18205e29`
(Gliff 0.4.1). No wire extension and no second clipboard protocol: the session reuses
upstream's `gliff_proto::clipboard` messages and rules and `gliff_transport::clipboard`
(`Transfers`, `Jobs`, `Spool`, `list_files`) unchanged. Upstream defines no clipboard
feature flag, so `Hello` still advertises none.

## Layers

| Layer | Role |
| --- | --- |
| `gliff-client-core::clipboard` | Per-session engine adapted from upstream's Linux client `crates/gliff/src/clipboard.rs` (`Bridge`): local offers and serials, revocation, read gating by serial and offered type, file serving with a re-check after opening, remote offers, fetches and progress jobs. Runs in a `LocalSet` like upstream's |
| `gliff-client-core::clipboard::spool` | Materialization of a remote offer's files, adapted from upstream's `fetch_files` with native checks (below) |
| `gliff-client-core::session` | `Driver::attach_clipboard` routes server clipboard messages to the engine (bounded channel) and writes the engine's messages after cancellation, acks and input, one per loop turn; a `Data` chunk over 256 KiB is a protocol error |
| `gliff-mac-core::clipboard` | UniFFI records, `ClipboardDelegate`, the `gliff-clipboard` thread, the per-process cache layout and the sweep of dead processes' directories |
| `SessionRelay` (GliffCore package) | Also the `ClipboardDelegate`: callbacks become `.clipboard` events on the main actor, in order with the session's other events; fetch results also go to a thread-safe `fetched` closure |
| App: `ClipboardCoordinator` | Shared infrastructure only: polls `NSPasteboard.general`'s change count twice a second, knows which session window was made key last (the owner), reads the selection's types and file URLs |
| App: `SessionClipboard` | One per window, owned by its `SessionController`: offers, the server's selection on the pasteboard, lazy providers, transfers and notices |

## Rules

- **Ownership.** The owner is the session window made key last (it stays owner while the
  app is in the background, so copying in Safari and pasting on the remote works). Every
  pasteboard change revokes the local offer in every session; only the owner's session is
  offered the new selection, as upstream offers only to the shown machine. A window that
  becomes key withdraws the previous owner's offer (an empty `Offer` tells its server to
  drop our selection) and offers the current selection to its own session. Only the
  owner's session may put a server selection on the pasteboard.
- **Serials.** Each session's engine starts at serial 1 and never reuses one, even across
  revocations (upstream rule). Requests for another serial, a type not in the offer, or a
  file index not in it are refused with `Abort`. A reconnect is a new session: new engine,
  fresh offers and serials, and the current selection is offered again. The window binds
  a session's clipboard when the session starts, not on `HelloAck`: clipboard events come
  from the clipboard thread and may reach the main actor before `.connected`, and events
  of a replaced session are dropped by its `SessionID` like every other event.
- **Echo.** Every item Gliff writes carries `com.remi-b.gliff-mac.remote-clipboard`; a
  selection with it (also after a clipboard manager republishes it) is never offered to any
  session, and its data is never read to build an offer (that would fetch it back).
- **Trust.** As upstream: an offered item can be read by the server at any time without a
  paste on the Mac. Every read, of an item or of a file, goes to the window first and is
  answered only if sharing is on, the window still owns the pasteboard, the live
  pasteboard's change count still equals the offer's generation, and the selection is
  neither Gliff's nor sensitive. Types, file URLs and data are separate pasteboard reads:
  they count only if the change count is the same before and after, and a TIFF converted
  off the main actor is checked again before it is sent. Settings explains this.
- **Invalidation.** Revocation, withdrawal and opt-out take effect at once in an atomic gate
  shared with the engine, before their command is processed and whether or not it can be
  queued: a request is honoured only while the gate still holds the offer's epoch, and every
  served chunk is checked against it before it reaches the writer. Their commands (and
  cancellations) use a queue that never refuses; offers, reads and fetches use a 64-entry
  one (`Busy` beyond, and a new offer that cannot be queued still voids the previous one).
- **Sensitive selections.** `org.nspasteboard.ConcealedType`, `org.nspasteboard.TransientType`
  and the legacy `com.agilebits.onepassword`, `de.petermaurer.TransientPasteboardType`,
  `com.typeit4me.clipping` and `Pasteboard generator type` markers: offered as nothing
  (which withdraws the previous offer) and never served.
- **Opt-out.** Settings › Clipboard › "Share the clipboard with the server" is now
  functional (`Preferences.shareClipboardKey`, default **on**, as upstream's client). Off:
  the engine withdraws what it offered, cancels fetches, refuses every request and ignores
  the server's offers; Gliff's items leave the pasteboard. A session started with sharing
  off sends no clipboard message at all except the `Abort`s refusing requests.

## Formats

| Mac pasteboard | MIME on the wire |
| --- | --- |
| `public.utf8-plain-text` | `text/plain;charset=utf-8` (upstream adds `text/plain`, `UTF8_STRING`, `STRING`, `TEXT`) |
| `public.html`, `public.rtf` | `text/html`, `text/rtf` (also `application/rtf` from the server) |
| `public.png`, or `public.tiff` converted to PNG off the main actor | `image/png` |
| `public.jpeg`, `com.compuserve.gif` | `image/jpeg`, `image/gif` |
| `public.file-url` items | upstream's file list (relative paths and sizes); bodies from disk |
| From the server only: `public.tiff` derived from PNG/JPEG; other `image/*` through `UTType(mimeType:)` when not dynamic | |

Text from the server is stored as UTF-8, invalid bytes replaced. Anything else (private
types, `application/octet-stream`) is not forwarded; binary data moves as images or files.

## Pasting from the server

macOS asks a lazy `NSPasteboardItemDataProvider` for data synchronously on the main thread.
The fetch runs on the clipboard thread; the main thread waits at most 2 seconds
(`pasteWait`) on a `FetchBoard` the clipboard thread completes directly. A fetch still
running then continues in the background, with progress and Cancel over the remote surface
(upstream's `Jobs`: shown after one second, every 250 ms) and "Still copying… Paste again"
in the status bar; when it completes, its data replaces the lazy items (if nothing else was
copied meanwhile) and "ready: paste again" is shown. A paste therefore blocks the main
thread for at most 2 seconds, never for a whole large transfer.

Files: one pasteboard item per top-level entry, each a lazy `public.file-url`. The first
request fetches every file of the offer into the cache, then all items answer. File
promises (`NSFilePromiseProvider`) are a drag-and-drop mechanism that copy/paste does not
use, so lazy file URLs are the supported equivalent here.

## File materialization

Destination: `~/Library/Caches/com.remi-b.gliff-mac/Clipboard/<pid>/s<session>/<pid>-<n>/`,
a fresh `0700` spool per offer (upstream's `Spool`). Upstream's checks (`validate_files`:
relative, no `.`/`..`, distinct, at most 10,000 entries, 512 KiB of paths, 4 GiB) apply first,
then native ones, at offer time (refused files are not offered locally, with the reason in a
notice) and again before fetching:

- the cache root, the process directory and the session directory are created `0700` and
  checked level by level to be plain directories (not symlinks) before anything is created
  inside them;
- a nested entry's parent must be a directory entry listed before it (no file where a
  directory is expected);
- names differing only by case are refused (APFS is case-insensitive by default); every
  directory and file is created exclusively (`create_dir`, `O_CREAT|O_EXCL`, which fails on
  any existing name and never follows a symlink), so any other collision on this volume,
  such as NFC/NFD spellings, fails the paste instead of overwriting;
- components at most 255 bytes without control characters, relative paths at most 768 bytes;
- the total within `ClipboardOptions.maxFileBytes` (4 GiB, upstream's cap); the cache
  volume's free space, minus what other pastes of the app have reserved, at least the total
  plus `minFreeBytes` (256 MiB), the total being reserved for the paste's duration; and all
  spools of the app (current and retired) within `maxCacheBytes` (8 GiB), before anything
  is fetched;
- each file's size exactly as declared (upstream caps each fetch at the declared size).

A failed or cancelled paste drops its spool at once. A replaced offer keeps its spool for
upstream's 5-minute grace period (an application may still be copying from it); the end of
the session removes the session's whole directory before `onEnded`. Directories of
processes that no longer run are swept when a session attaches its clipboard (upstream's own
sweep reads `/proc`, which macOS lacks, hence the per-process directory). Disk-full during a
transfer (`ENOSPC`) fails with "not enough disk space" and the same cleanup.

## Threads and budgets

- The engine runs on its own `gliff-clipboard` thread per session, never on the network
  runtime or the video delivery thread; its callbacks only post to the main actor.
- The driver writes one clipboard message per loop turn, after flushing acks and handling
  input; upstream's window bounds a transfer to four 256 KiB chunks before an `Ack`, so
  frame acknowledgements and input wait at most one chunk write. A test keeps a transfer's
  window full and checks that input still reaches the server.
- In-memory items are capped at 32 MiB (upstream's `MAX_ITEM`), in both directions. At most
  4 server requests are served at once (more are refused), with at most 64 MiB handed to
  them; at most 8 fetches run at once (`Busy`).
- Server clipboard messages reach the engine through an unbounded queue the session never
  waits on, bounded instead at 1,024 messages and 16 MiB: a server sending more than it was
  asked for ends the session (`Protocol`) rather than holding back frame acks and input.
- Local files: listing refuses symlinks and special files and records each entry's device,
  inode and size; a file is served only if the descriptor opened for it is that same
  regular file, and the stream is capped at the listed size.
- Images are converted (PNG↔TIFF) only up to 64 megapixels, read from their header before
  decoding; conversions never run when the background completion writes the pasteboard,
  only when an application asks for that type.
- Lazy providers are bound to their selection's identity (a per-process token), not only its
  serial, which restarts with each reconnected server.
- Teardown: fetch commands still queued when the session ends are answered
  (`Disconnected`); the end waits up to 5 seconds for the clipboard thread, then closes its
  callback gate (under the lock every callback holds), so no clipboard callback can follow
  `on_ended` even if the thread is late.
- 64 queued commands at most (`Busy` beyond); local reads waiting for the app are dropped
  when their serve ends (abort, revocation or upstream's 30-second idle timeout).

## Dependencies

No dependency was added: the app's `Cargo.lock` is byte-identical to `main`, so the
current-pin compatibility record stays valid (re-recording it needs the Linux CI gate
summaries, unavailable while GitHub Actions is disabled). Free space is read with
`rustix::fs::statvfs` in `gliff-mac-core` (rustix was already a dependency; only its `fs`
feature is enabled) and handed to the engine as a function. The client-core tests use a
small local temporary-directory helper, and the live probe hashes with `/usr/bin/shasum`.

## Tests and gate

The `clipboard` gate runs on Macs and fails `scripts/check.sh` on any failure. It is not yet
*required for qualification*: a newly required gate invalidates the current-pin
compatibility record until it is re-recorded with every gate, including CI's Linux
summaries, which are unavailable while GitHub Actions is disabled. Make it required
(`True` in `scripts/gates.py`) together with the next `scripts/upstream.py record
current-pin`. It runs:

- `cargo test -p gliff-client-core --test clipboard` (25 tests): our driver and engine
  against upstream's server-side `Transfers` behind a mock server over real framing —
  Unicode text and a multi-chunk binary image in both directions, an empty item and a
  refused read, a directory tree with Unicode names, an empty file and directory and a
  nested binary file (symlinks not offered), reuse of a materialized offer, the spool
  removed with the session after its grace retirement, 11 hostile file lists (traversal,
  absolute, case collision, file as parent, unlisted parent, over budget, control
  characters, long names, sized directory, duplicates), an NFC/NFD collision failing without
  overwrite on this volume, the free-space reserve, files longer and shorter than declared,
  cancellation on both sides, a selection replaced mid-transfer, a pending fetch ending with
  the session, revocation of reads in flight and withdrawal, only offered types and files
  readable, unlistable files not offered, opt-out sending nothing but refusals, input not
  held back by a full transfer window, an oversized chunk ending the session.
- `cargo test -p gliff-mac-core clipboard::` (7 tests): attachment rules, the clipboard
  thread finishing and cleaning up before `on_ended` (also when cancelled), the dead-process
  sweep, error sentences.
- The Swift package test `clipboardEventsPrecedeTheEndAndReleaseTheRelay`.
- App tests `SessionClipboardTests` (19) and `ClipboardFormatTests` (5) on a privately named
  `NSPasteboard`: owner-only offers and revocation of the others, switching windows,
  reconnect offering afresh, sensitive markers, file paths, opt-out both ways, read gating
  (type, generation, owner), TIFF served as PNG, lazy remote text fetched once and never
  echoed, background windows not taking the pasteboard, a slow paste continuing in the
  background then becoming concrete, one URL per remote top-level file, failure notices,
  ended/replaced/overwritten selections never served, progress and Cancel, callbacks from a
  replaced session ignored, a server offer reaching the window before `.connected`, and
  the format mapping.

## Live evidence

Omarchy host (Hyprland 0.56, unmodified server at the pin, `--headless --video cpu`), with
`examples/clipboard_probe` through the public bridge API ([summary](evidence/live-clipboard.json)):
`wl-copy`/`wl-paste` stand for Linux applications, and every payload is synthetic (generated
by the probe or read from `/dev/urandom` on the host). The host's clipboard was set to
synthetic text before the session and cleared after; the Mac pasteboard was not used.

```bash
cargo run --locked -p gliff-mac-core --example clipboard_probe -- omarchy-mbp.local remi \
  /Users/remi/.ssh/id_ed25519_omarchy \
  /home/remi/.cache/gliff-mac-live/gliff-server-58c742452ded3f10a2ce61f60eb4845f18205e29.bin \
  build/live/clipboard.json
```

See the summary for the result of each check: Mac → Linux Unicode text, a 0.75 MiB binary
image and a directory tree (Unicode names, empty file and directory, nested binary file)
compared by SHA-256 on the host; revocation (a paste after it gets nothing) and withdrawal
("Nothing is copied"); Linux → Mac Unicode text, a 900 KB binary image and a tree with a
top-level file, compared by SHA-256 and landing inside the cache; cancellation of a 30 MB
transfer and a selection replaced mid-transfer; opt-out (no clipboard message sent, no offer
delivered); and teardown (no pending fetch, read or spool, empty local cache, no server or
SSH process left, no `gliff-` output, no server spool).

## Not verified

- **The app's pasteboard against real applications on a live session** (Finder, TextEdit,
  Preview pasting from and copying to the remote): not run, because it would use the user's
  real Mac clipboard. The pasteboard code is covered by the app tests on a private
  pasteboard, and the bridge path by the live probe. Pending a manual check by the user.
- The 2-second main-thread wait with real applications and slow links, and how pasting
  applications behave when the first paste of a large item returns nothing.
- A real full disk (the free-space reserve and the `ENOSPC` mapping are tested, not an
  actual full volume); Intel hardware.
- Linux clipboard managers or applications other than `wl-clipboard` on the host.

## Known limits

- Copying on one remote host and pasting into another session is not offered (as upstream:
  a Gliff selection is never offered to any session).
- Files pasted from the server live in the cache: an application that keeps only the path
  (rather than copying the file, as Finder does) loses it after the 5-minute grace period of
  a replaced offer, or when the session ends.
- Clipboard managers on the Mac that read every new selection eagerly trigger the fetch of
  the server's text and images, as a paste would.

## Review

An independent review (GPT Sol) of `1680278` raised nine findings; each was checked against
the code, and fixed with regression tests unless noted:

1. Pasteboard metadata and data read across a change — fixed (stable change count around
   every snapshot and read, re-check after an off-main conversion). Tests:
   `dataReadAcrossAChangeIsRefused`.
2. File reads not authorized against the live pasteboard; a full queue could drop a
   withdrawal or opt-out — fixed (file reads go through the window; atomic gate; unrefusable
   queue for invalidations; chunks gated before the writer). Tests:
   `fileReadsAreAllowedOnlyForTheCurrentSelection`, `file_reads_wait_for_the_native_side`,
   `invalidation_takes_effect_even_when_the_queue_is_full`.
3. Served files could change identity after listing — fixed in our adapter (no vendor
   change): descriptor identity check, symlinks and special files refused, stream capped.
   Tests: `a_file_replaced_or_changed_after_listing_is_not_served`,
   `symlinks_and_special_files_are_not_offered`.
4. A full inbound queue could stall the session; unlimited pending serves — fixed (never
   waits, bounded queue ends the session; serve, byte and fetch caps). Tests:
   `a_stalled_engine_never_blocks_the_session`, `concurrent_requests_are_capped`,
   `fetches_are_capped_and_queued_ones_are_answered_at_the_end`.
5. Lazy providers after a focus switch, serial reuse after reconnect — the reuse is fixed
   (providers bound to their selection's token; test
   `aProviderAnswersOnlyForItsOwnSelection`). Keeping the provider active after focusing
   another window is kept on purpose: the selection was copied on that host, stays
   pasteable into Mac applications as upstream keeps its proxy across tab switches, is
   answered only by the session that offered it while it lives, and is never offered to
   another session.
6. Free space not reserved across sessions; no aggregate cache budget; symlinked cache
   ancestors — fixed (process-wide reservation and retained-bytes budget; directory levels
   checked before use). Tests: `the_cache_budget_spans_retained_spools`,
   `a_cache_directory_redirected_by_a_symlink_is_refused`. Directory file descriptors
   (`openat`) were not adopted: the levels are Gliff's own `0700` directories, checked
   before use, and a same-user process that can swap them can already read the cache.
7. Image conversion of a small compressed image to a huge bitmap on the main actor —
   fixed (64-megapixel budget from the header; no conversion when writing concrete data).
   Test: `imagesTooLargeToDecodeAreNotConverted`.
8. Queued fetches unanswered at teardown; callbacks possible after `on_ended` past the
   timeout — fixed (queued fetches answered; callback gate). Tests:
   `fetches_are_capped_and_queued_ones_are_answered_at_the_end`,
   `no_callback_runs_once_the_gate_is_closed`.
9. Live probe could pass a timed-out revocation check or skipped checks — fixed (exit
   status and refusal count required; every expected check must be present).
