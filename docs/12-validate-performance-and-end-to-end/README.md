# 12 — validate-performance-and-end-to-end

Status: **In Review** for internal use. [2026-11-28 report](report-2026-11-28.md). Dependencies:
[03](../03-automate-upstream-sync-and-compatibility/README.md),
[08](../08-render-full-chroma-metal/README.md),
[09](../09-implement-remote-input/README.md),
[10](../10-implement-displays-and-reconnection/README.md),
[11](../11-implement-shared-clipboard/README.md).

## Outcome

Produce reproducible evidence that the native client works with real upstream
servers and stays responsive under load. Convert observations into explicit
release budgets rather than inventing unmeasured latency/FPS claims.

## Work

- [x] Assemble a matrix of supported macOS versions, Apple Silicon/Intel hardware,
  initial release/current pin/candidate server, CPU/GPU encoding, Single420/Dual420,
  mirror/headless, display scale, and supported keyboard layouts. The report lists
  runtime coverage and unavailable cases.
- [x] Provide fixture/replay checks runnable without a compositor, native decoder/
  Metal integration checks on Macs, and a separate live Linux/Hyprland acceptance
  script/manual recipe. Local acceptance passed. The compositor lock stopped the
  controlled live run.
- [ ] Complete the dedicated [SSH multi-hop implementation and live validation
  task](ssh-multi-hop.md): real one-/multi-bastion routes, per-hop security and
  authentication, native video, failure/cleanup tests and required implementation
  corrections. Record unavailable routes and keep this subtask open until verified.
  Status 2026-11-28: routes validated live ([record](implementation-record.md#ssh-multi-hop));
  only human-verifiable items (Finder GUI-agent prompt) and the platform/GPU matrix remain.
- [ ] Measure first-frame time, decode/presentation latency, input response, FPS,
  compressed/FFI bandwidth, frame queue/byte counts, CPU/GPU use and memory. Document
  clock methodology using a monotonic clock per host.
- [x] Investigate startup quality, encoder behavior and presentation scaling using
  the [video quality investigation](video-quality.md), including a comparison
  with the upstream reference decoder. The original GUI comparison is unavailable.
- [ ] Baseline 1080p and high-resolution/Retina workloads, static text, rapid scroll,
  colour patterns and long sessions over LAN and shaped slow/high-latency links.
  Set reviewed p50/p95 and memory/queue budgets from those baselines before release.
- [x] Inject delayed main/aux output, corrupt/truncated input, config churn, link
  drops, disk pressure, simultaneous clipboard load and cancellation. Validate
  bounded queues and recovery in the local gate. The SSH record documents real
  route link loss.
- [ ] Compare full-chroma reconstruction and scaling against independent upstream
  reference fixtures; measure bridge copies before adding unsafe optimizations.
- [ ] Exercise one real upstream change when available and a full pin rollback,
  connecting task 03's automation to all implemented acceptance gates. The v0.4.3
  rehearsal and rollback passed in a scratch source tree. Gitlink staging and live
  qualification remain open.

## Deliverables and acceptance

- A dated compatibility/performance report with exact app/server/toolchain/lockfile
  provenance and reproducible commands/fixtures. Record unavailable hardware and
  live scenarios in the internal review.
- The reviewed budgets are met without progressive memory growth, orphaned tasks,
  stuck keys, colour corruption or clipboard leakage across ownership changes.
- Every implemented feature survives repeated connect/disconnect, sleep/wake,
  resize and failure recovery. Local release controls remain usable under load.
- SSH multi-hop acceptance includes real routes and regression-covered corrections
  described in [the dedicated subtask](ssh-multi-hop.md), beyond task 05's mocks.
- Local gates enforce deterministic regressions. CI is disabled, and this report
  covers internal use. Run the documented hardware suite before broader release claims.
