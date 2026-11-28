# 11 — implement-shared-clipboard

Status: in review; implemented on upstream's transfer engine with Rust, bridge and app
tests and a live check against the unmodified server on the Omarchy host (see the
[implementation record](implementation-record.md)). Pasting with real Mac applications in
the app is left to the user's manual check. Dependencies: [05](../05-implement-ssh-session/README.md),
[06](../06-create-native-macos-app/README.md),
[10](../10-implement-displays-and-reconnection/README.md).

## Outcome

Integrate NSPasteboard with upstream's existing on-demand transfer engine for
bidirectional text, images and copied files. Preserve session ownership and cancel
obsolete transfers instead of inventing a second clipboard protocol.

## Work

- [x] Adapt NSPasteboard types and change counts to upstream MIME offers/serials.
  Reuse `gliff-transport` transfer flow control, acknowledgments, limits and file
  spool rules. Expose app-owned callback/command records across UniFFI.
- [x] Implement on-demand text first, then images and copied files/directories with
  lazy providers/file promises where supported. Specify MIME/UTI conversion,
  file-URL semantics and behavior when another application requests data.
- [x] Forward only the active session's local clipboard offer and permit remote
  offers to take ownership only for that session. Withdraw/revoke offers on copy,
  switch, disconnect and capture-policy changes. Prevent copy echo loops.
- [x] Implement sharing opt-out, sensitive pasteboard-type filtering, clear trust
  behavior and cancellation. Advertised content can be requested by the connected
  host without an explicit local paste; reflect upstream's trust model in settings.
- [x] Validate paths and metadata before file materialization; handle traversal,
  collisions, symlinks, size/disk limits and cleanup using the existing transfer
  engine plus native checks. Use the app cache location, not hard-coded Linux paths.
- [x] Add progress/cancel UI for long transfers and bounded background I/O. Do not
  block the main actor or permit clipboard traffic to starve control/frame feedback.
- [x] On reconnect, begin fresh offers and serial ownership; abort pending reads
  and remove obsolete providers safely. Never serve data for a revoked selection.

## Deliverables and acceptance

- macOS ↔ Linux tests cover Unicode text, image formats, binary payloads, empty
  files, directories, Unicode names, cancellation and interrupted/replaced selections.
- A stale/inactive session cannot read clipboard content; opt-out sends no offers
  or clipboard bodies. Sensitive selections remain excluded.
- Malformed file metadata cannot escape the cache destination or exhaust configured
  budgets. Disk-full/provider failure produces a useful error and cleanup.
- Progress/cancel and reconnect tests leave no pending pasteboard callbacks,
  incomplete transfer workers or unexpected retained file data.

Results: the acceptance items above are covered by the `clipboard` gate (Rust tests against
upstream's server-side engine, bridge and app tests) and by the live probe
([evidence](evidence/live-clipboard.json)); what remains unverified is listed in the
[implementation record](implementation-record.md#not-verified). One deviation: AppKit asks
a lazy pasteboard provider for data synchronously on the main thread, so a paste of the
server's selection waits there for at most 2 seconds; a longer transfer continues in the
background with progress and Cancel, then replaces the lazy item.

From task 06: the `shareClipboard` preference (`Preferences.shareClipboardKey`) in
Settings is now functional, on by default. Clipboard ownership belongs to the window's
`SessionController`, never global.
