# Headless output outlives its server

- **Repository:** [`omacom/gliff`](https://github.com/omacom/gliff)
- **Issue title:** Headless `gliff-<pid>` outputs can survive server exit in Hyprland
- **Status:** local fix on `fix/headless-output-cleanup` at
  `a5df411` (after review), based on Gliff 0.4.3
  (`9d93732`).
  Internal only for now: the patch lives in a local clone of omacom/gliff and has
  not been proposed to the official repository; the issue and PR drafts below are
  kept for later.
- **Origin:** macOS task [14](../14-clean-up-orphan-monitors/README.md).

## Issue body

In virtual display mode, `gliff-server` creates a Hyprland output named
`gliff-<pid>`. An orphaned output can still receive workspaces and windows even
though its client is gone.

On Gliff 0.4.3 and Hyprland 0.56.2, a normal disconnect removes an enabled output.
`SIGTERM` and `SIGKILL` both leave it behind, and starting another 0.4.3 session
leaves the old output in place. When a monitor switch disables the output first,
Hyprland reports `output not found` from `hyprctl output remove` with exit code 0.
The disabled output remains in `hyprctl -j monitors all` and becomes visible again
when re-enabled. Omarchy's monitor daemon can trigger this sequence during display
reconfiguration.

To reproduce, connect a client to `gliff-server --stdio --headless --video cpu
--capture shm`, find the session's `gliff-<pid>` output, then try either sequence:

1. Send `SIGKILL` to that server. Connect a new headless session and list the
   monitors with `hyprctl -j monitors all`.
2. Disable the session's headless output with
   `hyprctl eval 'hl.monitor({ output = "gliff-<pid>", disabled = true })'`.
   Wait until the monitor list reports `disabled: true`, then disconnect.
   List the outputs again, and set `disabled = false` with the same rule.

We expect an orderly exit to remove its output even if disabled. A subsequent
headless startup should recover the previous session's output after a forced kill
while preserving other sessions.

## Upstream PR draft

**Title:** Clean up headless outputs on shutdown and next startup

### Summary

- Handle `SIGTERM`, `SIGINT` (Ctrl-C under `--listen`) and `SIGHUP` (an
  `ssh -t` hang-up) by dropping the session in order, and log the signal. A
  blocked stdio read no longer delays process exit after teardown.
- Re-enable a disabled output when needed and verify removal against
  `monitors all`. Retry transient commands and monitor queries and log failures. The existing teardown order
  joins the capture, input and DPMS threads before removing the output.
- Record ownership before creation in the compositor instance's runtime
  directory. A file lock held for the lifetime of each output protects active
  sessions. The next headless session reaps unlocked markers. The startup lock
  protects registration and reaping from concurrent startups. A live legacy
  server with a reused PID is also checked before removal.
- Keep the marker of an output whose creation request timed out and that never
  appeared: if the compositor creates it late, the next startup still reaps it.

### Scope

A monitor disable can permanently stop its Wayland capture source. Resuming in the
same session would require reopening capture and rebinding input. This change
keeps the existing session-end and client-reconnect path and makes teardown
reliable when a disable stops the session.

Automatic recovery covers marked outputs from builds with this fix and requires a
shared, writable runtime directory for the Hyprland instance. A broad
`gliff-<pid>` scan could mistake a server in another PID namespace for an orphan.
A read-only instance directory still permits ordinary teardown. The macOS app
keeps its orphan cleanup for existing servers and older unmarked outputs. Revisit
it once all supported hosts have the fixed server, writable instance directories,
and any pre-upgrade outputs have been removed.

Known limits:

- A live pre-fix server is recognised by an argv0 starting with `gliff-server`.
  A renamed 0.4.3 server that reuses the PID of an orphan marker could lose its
  output; an unrelated `gliff-server` with that PID keeps the orphan for a later
  startup. Both need PID reuse onto a stale marker.
- Startup takes the registry lock without a deadline and a failing removal is
  retried for up to 10 s per marker, so concurrent headless startups are
  serialized and a signal during reaping is handled once reaping ends.

### Verification

Live on Omarchy with Hyprland 0.56.2 and its Lua configuration. Each case opens
a real headless stdio session and waits for `HelloAck`, `StreamConfig`, and a
`Pong` before manipulating its output. Only the test processes and their
headless outputs are used.

Each of the five cases ran three times per build.

| Case | Gliff 0.4.3 | Patched server |
| --- | --- | --- |
| Normal disconnect | Output removed | Output removed |
| `SIGTERM`, client stdin open | Output left behind | Server exits cleanly and removes output |
| `SIGKILL`, then new headless session | Old output stays | Old output removed at startup, including one disabled orphan. A second live session survives each sweep |
| Output disabled when the session ends | Output stays disabled and returns on re-enable | Output removed and subsequent re-enable does not restore it |
| Disable and re-enable during a session | Capture stops and the output returns | Capture stops, the server exits while client stdin is open, and the output stays gone |

An unmarked orphan from 0.4.3 survived patched startup as intended. The test
output was then removed explicitly. No test output or server remained, and the
physical monitor had the same mode, layout and active workspace before and after
both series.

`cargo test --locked -p gliff-server -p hypr-ipc` passed all 54 tests after review
(new tests cover marker reservation, a refused creation, a name already in use
and an unconfirmed output). Formatting
passed. Clippy with `-D warnings` passed for the two changed crates with
`--no-deps`. With dependency checking enabled, Clippy 1.90 also checks an
unchanged `gliff-vk` dependency and stops at its existing
`undocumented_unsafe_blocks` finding in `crates/gliff-vk/src/image.rs:595`.

---

## Local evidence

The [live records](evidence/headless-output-live.json) include the revisions,
per-PID output states, process exit statuses and server logs. The test harness
and complete Cargo logs from the run are in `build/headless-output-cleanup/`
in this worktree.
