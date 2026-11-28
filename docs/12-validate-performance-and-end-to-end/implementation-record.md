# Task 12 implementation record

The [2026-11-28 report](report-2026-11-28.md) records the encoder matrix,
native presentation measurements, regression gate, candidate rehearsal and
unavailable scenarios. Its [evidence](evidence/performance.json) contains
per-case metrics and exact provenance.

The SSH multi-hop subtask originally used branch `task/ssh-multi-hop`, cut from
`feat/validation-and-performance` (equal to `main` at `f1f7968`). Upstream stays
unmodified at `58c742452ded3f10a2ce61f60eb4845f18205e29` (Gliff 0.4.1).

## SSH multi-hop

Updated 2026-11-28. Spec: [ssh-multi-hop.md](ssh-multi-hop.md). Evidence:
[evidence/ssh-multi-hop.json](evidence/ssh-multi-hop.json). Harness:
`scripts/live-multihop-check.sh` (Python in `scripts/live_multihop.py`), documented in
[development.md](../development.md#live-ssh-multi-hop-validation).

### Routes

```
Mac -> bastion a (Docker, user alpha, :22201) -> bastion b (Docker, user beta, :22202) -> HOST sshd (:22) -> gliff-server --stdio --headless
Mac ->                                           bastion b (published on 127.0.0.1:22202)  -> HOST sshd (:22)
```

Bastion a may only open b and b only the destination (`PermitOpen`), so a route that skips
a hop fails (checked). Each hop has its own user, port, throwaway ed25519 identity and
host key; known hosts, identities and aliases live in a private config the session
includes through `GLIFF_SSH_CONFIG`. HOST's firewall admits only port 22 and `sudo` was
not used, so the destination is its own sshd with one temporary line added to
`~/.ssh/authorized_keys`. Setup records the destination and exact line before writing
it and obtains the host key over the verified helper SSH connection. Teardown removes
the recorded line from that destination and reports failures. Faults are injected by pausing/stopping
containers and by `iptables` rules inside bastion b (DROP for a stall, RST for a refusal).
Distinct users on the destination are not possible without root: it is `remi` with its own
key. Bastions are containers on the Mac, not separate machines.

### Test hook

`gliff-mac-core` has a Cargo feature `test-ssh-config`, off by default and set only for the
probes and, through `GLIFF_BRIDGE_FEATURES`, for a Debug app built for the harness. With it,
`GLIFF_SSH_CONFIG` (absolute path, no quotes or control characters) replaces `~/.ssh/config`
in the session policy file, for the session and for the orphaned-monitor commands
(`ssh::session_policy`). Without the feature the variable is not read. The command
construction, strict known hosts, batch mode, forwarding bans and process-group teardown
are unchanged. Release builds reject generated bindings for a feature-enabled bridge.
The linked bridge also reports whether the hook is present, and the Release app checks
it on startup. `display_probe` gained `connect` and `cancel MS` scenarios, `-` for user and
identity (left to the configuration or agent) and a `pongs` counter.

### Results

The initial run covered 40 default scenarios. Its two-hop app result included a
pending scripted resize, and its reconnect assertion could match an earlier stream.
The review reran all 36 CLI scenarios with the verified host-key pin. Thirty-four
passed in the full run, including agent-only authentication, all six host-key
refusals, cancellation and all three link-loss probes. Both Dual420 recordings
passed in separate runs and failed intermittently with recorder exit code 1.
The review did not establish the cause of those failures. The final credential
scans were clean and teardown completed. All four native app scenarios remain
pending rerun in a GUI session with permission for the scripted resize.
The review also isolated the feature-enabled probe in its own Cargo target directory
after a concurrent default-feature build replaced the executable in the shared
directory. The evidence records the review results and identifies observations
from the initial run. Locally, `scripts/check.sh` passed 21 gates with four
unavailable, the feature-on Rust tests and Python compile check passed, and a
feature-enabled Swift package built in Debug and was rejected in Release.
[Results table](ssh-multi-hop.md#results-2026-11-28)

Other observations from the initial run:

- Each hop is bounded by the policy's `ConnectTimeout 10`: a stall at any of the three
  hosts is reported after 10.0 s, well inside the 20 s startup limit; cancelling during
  any hop's startup removes the whole ssh chain (outer ssh and both ProxyJump helpers) in
  10-13 ms.
- The driver's silence limit ends a stalled stream after 15.2-15.5 s at every
  hop. The CLI probe starts a new stream after the route is restored. No `gliff-server` or `gliff-*` output remained on the
  host after any scenario, including killed routes (the server sees EOF once the route
  is released).
- Real frames: 3-4 frames and their acks per probe run, 700-1680 frames and acks in app
  sessions, Dual420 and Single420. Sessions recorded over each route decode natively
  (4 of 4 frames, VideoToolbox hardware, Metal output equal to the CPU reference, manifest
  hashes equal).
- The app (LaunchServices launch, `GliffDebugAutoConnect`, Debug build with the hook)
  streams over both routes, performs the window-layout resize, runs the orphaned-monitor
  check through the same route (`0 found`), quits with `quit: sessions ended cleanly` and
  leaves no ssh process.
- Nothing printed by the probes or logged by the app contained key material, key or state
  paths or the destination address (scan in `check`).

### Defects fixed

1. **Jump-host failures were unclassified.** A bastion that cannot or may not open the next
   hop prints `channel N: open failed: administratively prohibited` or `connect failed:
   Name does not resolve` on stderr. `ssh::diagnostic` mapped the first to the generic
   retryable "SSH connection or remote server ended" (so a configuration refusal would be
   retried five times) and missed the second. Now a prohibited forward is a `Setup` error
   ("A ProxyJump host refused to forward the connection. Check the jump chain and that
   host's AllowTcpForwarding and PermitOpen settings."), an unresolvable or refused jump
   target is a `Transport` error that names ProxyJump hosts, and the host key and
   authentication messages say they may concern any hop. Regression:
   `diagnostics_are_actionable_and_redacted` covers real OpenSSH diagnostics and
   banner text that must stay retryable.
2. **The orphaned-monitor commands ignored the session's configuration source.** They
   built their own policy from `~/.ssh/config`, which would diverge from the session if
   the configuration source ever differed (it did with the test hook: the check failed over
   the route). Both now use one `ssh::session_policy`.

Added without a defect: `two_bastion_chain_applies_the_policy_to_every_hop` (a
`ProxyJump a,b` chain keeps the policy and each hop's own user, port and identity, and OpenSSH
nests the chain with `-J` and `-F`) and `user_config_defaults_and_only_accepts_safe_absolute_overrides`.

### Open findings

- **CPU Dual420 aux keyframe (upstream, not route-specific).** About 3 of 40 app launches
  failed after the window's first resize with `Incompatible server: Keyframe N lacks in-band
  SPS/PPS before its IDR in the aux stream`, including one of eight direct launches
  without any bastion; the recorder reproduces it (3 of 3 at 1800x1120) and shows the
  aux access unit of a flagged keyframe containing only non-IDR slices (`[1, 1, 1, 1]`).
  This is the task 08 finding ([record](../08-render-full-chroma-metal/implementation-record.md));
  the strict client check stays, a draft is in
  [upstream-issues](../upstream-issues/dual420-aux-keyframe-not-idr.md), and the compatibility
  policy decision remains open. The harness counts such launches and relaunches.
- The session is not retried after it (it is an incompatible-server failure), which is
  consistent with task 10's rules.

### Pending

- Finder-launched app through the user's real GUI agent (1Password approval): a human step.
- Intel Macs and other macOS versions; GPU-encoder routes (recordings used `--video cpu`);
  bastions on other machines; shaped or high-latency links.
- Run the native app through the revised two-hop outage assertion and scripted window
  resize. Recovery now requires `reconnecting(waiting)` after the fault and a new
  streaming session after restoration. The resize has its own pending status when
  System Events cannot perform it.
- Run the harness again for SSH-related upstream or adapter changes (task 12 compatibility
  report).

### Cleanup

`teardown` verifies the private state marker, the recorded Docker IDs and their run
labels before removing resources. It also cleans up the dedicated ssh-agent and the
exact authorization line. Cleanup retains the state if a recorded resource cannot
be removed. The shared Omarchy lock covered setup, the live checks and teardown.
The review reruns used headless sessions with synthetic content.

## Review of the quality and performance work

An Opus review of the Metal, acceptance and evidence commits found nothing
blocking: the coverage-averaging shader is correct for reductions up to 2:1, 1:1
stays bit-exact, no session-core queue or expiry code changed, and the evidence
tables match `evidence/performance.json`. Fixed after review:

- The `--duration` recorder now kills its ssh child when the remote side does not
  exit within 5 s after `Bye`, and the per-frame timing field is named
  `reference_decode_ms` (it measures the reference decode).
- The clipboard backpressure test waits briefly before asserting that the frame
  window holds back a fifth frame, so that assertion cannot pass vacuously.
- Evidence and report SHAs point at the rebased commits; the measured sources
  are unchanged by the rebase.

Open follow-ups, not blocking internal use:

- Reductions beyond 2:1 (for example 4K in a ~1440 px non-Retina window) still
  use bilinear sampling; a wider footprint loop or mipmaps would extend the fix.
- The stroke test covers horizontal scaling only; add a 2:1 checkerboard and an
  odd target size (64→33) for vertical averaging and edge clamping.
- Averaging runs on sRGB-encoded values, as bilinear did before.
- Some checklist items were met with internal-use wording: bounded queues rather
  than a long-session memory soak, and the upstream reference decoder (OpenH264
  0.9.9 in `fixture-gen`; the pinned server uses 0.9.8) rather than the original
  Linux client. Proposed budgets come from 5 cases on one Mac and need owner review.
