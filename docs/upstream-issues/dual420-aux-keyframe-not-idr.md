# Dual420 keyframe whose aux stream has no IDR after a resize

- **Repository:** [`omacom/gliff`](https://github.com/omacom/gliff)
- **Title:** `--full-chroma` (Dual420), CPU pipeline: after a client `Resize`, a frame flagged `keyframe` can carry only non-IDR slices in its aux stream
- **Status:** draft, not filed. Written against `58c742452ded3f10a2ce61f60eb4845f18205e29`
  (Gliff 0.4.1); check the current upstream code before filing.
- **Origin:** first seen in task [08](../08-render-full-chroma-metal/implementation-record.md)
  (CPU Dual420 not accepted), reproduced again by the task [12](../12-validate-performance-and-end-to-end/ssh-multi-hop.md)
  multi-hop live runs. It is not route-specific: it reproduces on a direct SSH connection.
  The macOS client keeps no workaround; its contract check refuses the frame. Likely
  cause (task 08 reading of `gliff-sw::encode_bgra`): the header's keyframe flag comes
  from the main encoder and ignores the aux encoder's keyframe result.

Everything below the line is the issue body.

---

## Problem

With `gliff-server --stdio --headless --video cpu --full-chroma` a client `Resize` shortly
after the first `StreamConfig` is answered by a new configuration and a keyframe. About one
session in ten (the macOS app, whose window layout sends `Resize` within a second) the
`VideoFrame` flagged `keyframe: true` has a main stream that starts with SPS/PPS/IDR, but an
aux stream made only of non-IDR slices (NAL types `[1, 1, 1, 1]`, so no SPS, PPS or IDR).
The aux decoder has no reference at the new size, so the pair cannot be decoded and a client
that validates keyframes (as it must) ends the session.

Observed with a minimal recording client (`gliff-fixture-gen record --chroma dual420
--resize-after 1 --resize 1800x1120`, three runs out of three on one afternoon, also with
`1600x1000`); frame ids 4 to 11 differed from run to run, so it looks like a race between the
resize and the aux encoder. A smaller series of resizes with the app's other sizes passed
in earlier runs, so it needs the resize to land while the first frames are still in flight.

## Expected

A frame with `keyframe: true` is an IDR in every stream it carries, with SPS and PPS in-band
(the protocol notes say parameter sets ride in-band on every keyframe), including the first
keyframe after an encoder rebuild.

## Reproduction

```
gliff-fixture-gen record --chroma dual420 --frames 12 --out r.gliffstream \
  --resize-after 1 --resize 1800x1120 --command ssh -T HOST \
  /path/gliff-server --stdio --headless --video cpu --full-chroma
# -> keyframe N lacks in-band SPS/PPS before its IDR in the aux stream
```

Hyprland 0.56, Arch Linux x86_64, Intel UHD 630 host (CPU encoder in use).
