# Video quality investigation and optimization

Status: **In Review**. The controlled offline encoder matrix and native replay
are complete. The controlled LAN comparison is unavailable while Hyprland is
locked. See the [2026-11-28 report](report-2026-11-28.md) for results and limits.

## Observations

On 2026-10-31, the user tested the macOS connection selector against Omarchy:
CPU mode appeared sharp; GPU mode initially showed degraded quality and became
sharp after the stream stabilized. These are subjective observations, not a
measured comparison or proof that every CPU/Dual420 path works. Separate live
tests reproduced a CPU Dual420 auxiliary keyframe contract failure; see the
[task 08 record](../08-render-full-chroma-metal/implementation-record.md).

Earlier synthetic probes suggested both encoding at low bitrate and fractional
bilinear scaling can reduce text sharpness. Their synthetic pattern, encoder
settings and modeled scaling do not establish the cause of the user's live
experience. Distinguish Dual420 reconstructed 4:4:4 from Single420 and from
lossless video; the negotiated mode can change during adaptation.

## Investigation and acceptance

- [ ] Reproduce CPU and GPU behavior on a controlled matrix: encoder and driver,
  source/output resolution, mirror/headless, scale, network conditions, chroma,
  frame rate, bitrate, keyframes and time since connection. Record actual mode
  and encoder, since a GPU preference can fall back to CPU. The offscreen matrix
  confirmed Intel VA-API and OpenH264 at 1080p/4K, both chroma modes and two fixed
  rates. Live negotiation and wall-clock adaptation are unavailable.
- [ ] Compare identical synthetic text, colored detail and motion at the source,
  after encoding/reference decoding, after native VideoToolbox/Metal conversion,
  and after presentation at 1:1 and fractional scales. Measure quality and
  stabilization time, including initially static content and motion recovery.
  Offline stabilization and 360 byte-exact native 1:1 comparisons are recorded.
  The 75% scale stroke oracle passed. Live motion recovery remains open.
- [x] Investigate startup bitrate, rate adaptation, encoder keyframes and
  refinement, plus filtering and color handling. Fix the demonstrated causes and
  add reproducible regression checks. Fixed-rate comparisons isolated the
  low-quality GPU IDR and subsequent refinement upstream. Metal now averages
  pixel coverage when reducing up to 2:1, with a native regression test.
- [ ] Compare with the original upstream Gliff client and pinned server using
  equivalent content, resolutions, output scaling and network conditions. If
  useful, evaluate an Omarchy VM on the Mac; record VM/GPU limitations and do
  not assume it matches native hardware. Compare against a native Linux run
  when virtual GPU acceleration or encoder behavior differs.
- [x] Decide how to handle the CPU Dual420 auxiliary keyframe. Preserve the strict
  contract and keep the case in the upstream issue draft. The offline pairs
  alone do not establish compatibility across live resizes.
- [x] Record exact revisions, hardware, drivers, commands, metrics, failures and
  unavailable cases. Define acceptance thresholds from the measurements and
  run native latency and fault-recovery checks. The proposed performance
  budgets describe this Mac and workload. Live budgets remain open.

Use synthetic content on a temporary virtual output for automated captures;
never capture the user's physical desktop as test evidence.
