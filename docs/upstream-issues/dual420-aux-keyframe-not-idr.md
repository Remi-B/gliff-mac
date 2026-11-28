# CPU Dual420 keyframe with a predicted auxiliary stream

- **Repository** [omacom/gliff](https://github.com/omacom/gliff)
- **Status** Reproduced on v0.4.3 (`9d93732ae3fd4319e071feeecf38ab2cfc19edfc`).
  The server fix is committed locally as `6f1581a` on `fix/dual420-aux-keyframe`.
  The live evidence below ran on its first version (`c0285db`); review only changed
  what happens when OpenH264 gives no valid IDR, a path no live run reached.
  Internal only for now: the patch lives in a local clone of omacom/gliff and has
  not been proposed to the official repository; the issue and PR drafts below are
  kept for later.
- **Origin** Found during [task 08](../08-render-full-chroma-metal/implementation-record.md)
  and seen again during [task 12](../12-validate-performance-and-end-to-end/ssh-multi-hop.md).
  Direct SSH reproduces the problem.
- **Client contract** Every stream carried by a frame flagged `keyframe: true`
  must carry SPS and PPS before an IDR. The macOS recorder and client continue
  to enforce this when parsing the wire payload.

## Reproduce

Run a private build of Gliff v0.4.3 on a Linux host with Hyprland. From a
gliff-mac checkout with its pinned submodule initialized, build the recorder
and run the batch driver. Replace `HOST` and the remote server path.

```sh
cargo build --release --locked --manifest-path tools/fixture-gen/Cargo.toml
scripts/live-resize-batch.py HOST /absolute/path/to/gliff-server \
  --case 1800x1120@1 --case 1600x1000@1 --case 1280x800@2 --case 1440x900@3 \
  --runs 8 --duration 6 --tail-frames 3 --out build/live/dual420-keyframe/reproduce
```

These are the unpatched baseline's parameters. The patched batches used
`--duration 8 --tail-frames 2` and `--duration 12 --tail-frames 1` (see each
batch in the evidence JSON). Each `WIDTHxHEIGHT@N` requests a resize after `N`
decoded frames. A passing session must negotiate the requested video pipeline
and chroma, decode a keyframe at the requested size, and decode at least
`--tail-frames` frames in that generation (default 2). The recorder validates every flagged
keyframe and the batch replays the capture through the reference decoder.
It writes the per-session logs, recordings, replay manifests and batch JSON
under `--out`. Use `--ssh-arg=OPTION` repeatedly for host-specific SSH options.
The remote server runs with `--stdio --headless --video cpu --full-chroma`.

The original recorder can reproduce the problem in a single session.

```sh
tools/fixture-gen/target/release/gliff-fixture-gen record \
  --chroma dual420 --frames 12 --duration 10 --out /tmp/resize.gliffstream \
  --resize-after 1 --resize 1800x1120 \
  --command ssh -T HOST /absolute/path/to/gliff-server \
  --stdio --headless --video cpu --full-chroma
```

Look for `keyframe N lacks in-band SPS/PPS before its IDR in the aux stream`.
The unit test `a_luma_scene_change_keyframes_both_streams` is deterministic and
runs without a compositor. It switches between two solid grayscale pictures so
only the main encoder sees the scene change.

## Evidence

The live runs used Arch Linux x86_64, Hyprland 0.56.2 and headless outputs
over direct SSH. Both builds used the v0.4.3 lockfile and ran under a private
cache directory. The four resize cases above cover requests after one, two
or three decoded frames.

| Build and pipeline | Sessions | Complete | Invalid auxiliary keyframe | Other incomplete or failed |
| --- | ---: | ---: | ---: | ---: |
| v0.4.3 CPU Dual420 | 32 | 4 | 9 (28%) | 19 |
| Patched CPU Dual420, at least two resized frames | 60 | 41 | 0 | 19 |
| Patched CPU Dual420, first resized frame | 24 | 23 | 0 | 1 |
| Patched GPU Dual420 | 8 | 7 | 0 | 1 |
| Patched CPU Single420 | 6 | 6 | 0 | 0 |

Seven of the nine unpatched failures occurred before the recorder received
the new configuration. Two occurred after it. The original recorder used a
total frame cap and stopped early in some sessions. The corrected-server
batches used a minimum of two or one frames in the resized generation.
The observed rejection rates therefore describe these batches and their
respective recording windows.

A session counts as complete only if its recording replays at the expected
size, chroma and pipeline. Short captures and transport or recording
failures are listed separately in the evidence. None of the 19 other patched
CPU Dual420 failures shows a server error: 12 sessions never received the new
configuration within the window, 2 got one resized frame (under the minimum
of two), 3 produced no decodable frame, 1 failed to resolve the host over SSH
and 1 timed out after `Bye`.

An unpatched 1920×1080 → 1800×1120 session with alternating grayscale on its
headless output produced a valid IDR pair at frame 2, the first frame of the
new configuration. The same configuration failed at frame 6. Its main NAL
types were `[7, 8, 5, 5, 5, 5]` and its auxiliary NAL types were
`[1, 1, 1, 1]`. The patched 1800×1120 run decoded 12 frames in the
resized configuration, including four valid IDR pairs. Across the 64
complete patched CPU Dual420 batch sessions, 159 flagged frames passed the
two-stream contract and decoded.
[Batch results and wire metadata](evidence/dual420-aux-keyframe.json)

The regression fails on the v0.4.3 encoder with those four auxiliary type-1
slices. After the fix, a fresh decoder can decode the scene-change pair with
no previous pictures. A second test verifies full IDR pairs on startup, an
explicit keyframe request and a bitrate/framerate rebuild.

## Proposed upstream PR

**Title** Synchronize CPU Dual420 keyframes with the main H.264 IDR

### Problem

The software pipeline passes the main OpenH264 encoder's frame type straight
through to the `VideoFrame` keyframe flag. OpenH264 can insert an IDR in
response to a scene change in luma while the auxiliary encoder keeps
encoding predicted slices. After resize, this can happen even after a valid
first IDR pair at the new size. We reproduced the same mismatch with a
steady-size grayscale transition, so resize or concurrent encoder rebuild
is unnecessary for this failure.

A Dual420 picture is a random-access point only when both streams carry
in-band SPS and PPS before an IDR. A client which joins or resets its decoding
state at the flagged picture needs both reference chains.

### Change

Encode the main picture first. When it is an IDR with in-band SPS/PPS, force
the auxiliary encoder to produce an IDR for the same picture and validate
its output. Flag the pair as a keyframe only when both streams are IDRs with
in-band SPS/PPS; treat a non-IDR I picture as a non-keyframe. If OpenH264 does
not deliver a requested or reported IDR with its parameter sets, send the pair
as a delta frame and force a keyframe on the next frame instead of ending the
session.

Each main scene-change IDR now costs an aux IDR as well: a one-off bitrate and
latency peak, the price of a correct random-access point.

### Validation

- `cargo test --locked -p gliff-sw` passes 22 tests.
- A synthetic luma-only scene change reproduces the false flag on v0.4.3,
  then decodes from a fresh Dual420 decoder with the fix.
- Startup, explicit keyframe requests and rate rebuilds produce IDR pairs.
- Direct SSH to Hyprland with four resize sizes yielded 9 auxiliary
  keyframe violations in 32 unpatched CPU Dual420 attempts, including two
  after the resized configuration. The patched server completed 64 CPU
  Dual420 resize sessions across 84 attempts with zero violations. In the
  controlled grayscale replay, the patched server decoded 12 frames after
  resize and four valid IDR pairs in that configuration.
- The patched GPU Dual420 path completed seven resize sessions and the
  patched CPU Single420 path completed six. The remaining GPU recording
  stopped before getting a frame in the resized configuration.
