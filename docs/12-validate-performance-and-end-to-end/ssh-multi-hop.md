# SSH multi-hop implementation and live validation

Status: implemented and validated on real one- and two-bastion routes on 2026-11-28
([record](implementation-record.md#ssh-multi-hop), [evidence](evidence/ssh-multi-hop.json));
the task stays open for the pending items marked below. Owned by [task 12](README.md),
before task 13's release gate.
Prerequisites: [task 05](../05-implement-ssh-session/README.md)'s transport,
[task 06](../06-create-native-macos-app/README.md)'s app and
[task 10](../10-implement-displays-and-reconnection/README.md)'s lifecycle handling.

## Outcome

Validate the native app through real OpenSSH ProxyJump routes and implement any
missing behavior or corrections needed to preserve upstream Gliff compatibility.
Task 05's direct SSH sessions, effective-config tests and mock process helpers do
not establish live multi-hop support. This task remains open until runtime
evidence is recorded.

## Work

- [x] Establish reproducible routes through one bastion and through at least two
  successive bastions, with an unmodified Gliff server at the destination. Use
  controlled SSH endpoints and a headless display with synthetic content.
  Done by `scripts/live-multihop-check.sh`: two bastion containers and the
  destination's own sshd. The initial run covered 40 scenarios. See the results for
  the review rerun and pending native app checks.
- [ ] Connect through SSH config aliases with distinct hostnames, users, ports
  and identities per hop. Exercise key-file and GUI-agent authentication from a
  Finder-launched app using the normal SSH configuration.
  Aliases with distinct users, ports, identities and host keys per hop, key-file
  authentication and a dedicated ssh-agent configured by `IdentityAgent` work from the
  bridge and from the app launched through LaunchServices. **Pending (human):** the
  user's real GUI agent (1Password prompt) from a Finder-launched app over a route.
- [x] Verify strict known-host checks and noninteractive authentication on every
  hop. Unknown/changed host keys, rejected keys and unavailable agents must give
  actionable errors without relaxing verification or logging credentials.
- [x] Test an unreachable/stalled bastion, cancellation during each hop's startup,
  link loss while streaming, reconnect, manual disconnect and app quit. Confirm
  bounded deadlines and removal of local SSH/proxy processes, workers, callbacks
  and server-side headless outputs.
- [x] Verify real frame delivery, pong/ack pacing, native decode and presentation
  through the route; include a resize and a repeated connect/stop sequence.
- [x] Implement confirmed missing behavior in transport, connection UI or lifecycle
  handling, retain the structured command/security boundaries, and add a regression
  for each defect before rerunning the affected live routes.
  Two defects fixed, each with a regression (see the record); the route-independent
  CPU Dual420 aux-keyframe failure is an upstream defect, drafted in
  [upstream-issues](../upstream-issues/dual420-aux-keyframe-not-idr.md).

## Results (2026-11-28)

Client `f1f7968` plus this branch, macOS 27.0.1 arm64, `/usr/bin/ssh` OpenSSH 10.3p1;
bastions OpenSSH 10.0p2 (Alpine 3.22, Docker 29.9.3); destination OpenSSH 10.6p1,
Hyprland 0.56.2, unmodified gliff-server `58c7424` (headless, synthetic content).

| Check | Result |
| --- | --- |
| Routes `one` (1 bastion) and `two` (2 bastions) stream, resize series, ack for every frame | passed |
| Key files, and a dedicated agent (`IdentityAgent`, no identity files) | passed |
| Unknown / changed host key and rejected key on each hop; no agent | `Setup` error naming no secrets, 35-240 ms, `known_hosts` unchanged |
| A bastion that refuses the next hop (`PermitOpen`) | `Setup`: "A ProxyJump host refused to forward" (was a generic retryable error) |
| Bastion or destination down | `Transport`, under 0.2 s |
| Stalled bastion a, b or destination (connect accepted, no answer) | `Transport` after 10.0 s (`ConnectTimeout`) |
| Cancel while a, b or the destination is stalled, and mid-handshake | `Cancelled` in 10-13 ms; whole chain (3 ssh processes) removed |
| Link loss while streaming at a, b or the destination | `Transport` after 15.2-15.5 s; new session streams after recovery |
| Native app (Debug build, LaunchServices launch) over each route | initial stream, hardware decode, layout resize and orphan check observed. Pending rerun with the revised host-key pin |
| App link loss on route `two` | pending rerun with the fault and restoration timestamps |
| App quit and 5 + 3 relaunches | initial run drained every session. Pending review rerun |
| Repeated connect/stop: 10 (two), 5 (one) | all streamed, stop at most 16 ms |
| Recording and decode over each route | both Single420 recordings passed. Both Dual420 recordings passed in separate runs and failed intermittently. The initial native replays matched the reference |
| Leftovers after every scenario: local ssh/proxy processes, bastion sessions, servers, `gliff-*` outputs | none |
| Printed and logged output scanned for key material, key paths, state path, address | clean |

Pending checks include the user's GUI agent from a Finder launch, the scripted
window resize, Intel and other macOS versions, GPU-encoder routes, real remote
bastions and shaped links. The initial native launches performed a layout resize.
The scripted resize has its own status and leaves the two-hop app scenario pending
when System Events cannot perform it. [Evidence](evidence/ssh-multi-hop.json)

## Deliverables and acceptance

- A repeatable recipe or harness documents route topology, exact client/server/
  OpenSSH versions and dated results, without publishing keys or desktop contents.
- One-bastion and multi-bastion routes both render real remote video in the native
  app, maintain feedback, and pass failure/teardown checks without orphaned work.
- Deterministic regressions run in CI; live routes are included in task 12's
  compatibility report and rerun for SSH-related upstream or adapter changes.
- Missing endpoints or hardware are recorded as unavailable and keep this task
  open. Do not mark it passed based on configuration inspection or simulated acks.
