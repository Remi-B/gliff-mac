#!/usr/bin/env python3
"""Repeat a headless SSH recording and validate both sides of each resize."""

import argparse
from collections import Counter
from datetime import datetime, timezone
import json
from pathlib import Path
import re
import shlex
import subprocess


ROOT = Path(__file__).resolve().parents[1]


def resize_case(value):
    match = re.fullmatch(r"([1-9][0-9]*)x([1-9][0-9]*)@([1-9][0-9]*)", value)
    if match is None:
        raise argparse.ArgumentTypeError("expected WIDTHxHEIGHT@FRAME")
    return tuple(map(int, match.groups()))


def run_case(args, directory, case, server):
    width, height, resize_after = case
    capture = directory / "session.gliffstream"
    manifest = directory / "session.json"
    result = {"resize": [width, height], "resize_after": resize_after}
    with (directory / "run.log").open("w+") as log:
        record = subprocess.run(
            [
                args.recorder, "record", "--chroma", args.chroma, "--frames", "64",
                "--frames-after-resize", str(args.tail_frames),
                "--duration", str(args.duration), "--out", capture,
                "--resize-after", str(resize_after), "--resize", f"{width}x{height}",
                "--command", "ssh", "-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10",
                *args.ssh_arg, "--", args.host, server,
            ],
            stdout=log, stderr=log, check=False, timeout=args.duration + 15,
        )
        if record.returncode:
            log.seek(0)
            lines = log.read().splitlines()
            error = next(
                (line for line in lines if line.startswith("gliff-fixture-gen: ")),
                "recording terminated",
            )
            result["error"] = error
            result["configs_seen"] = [line for line in lines if line.startswith("config ")]
            result["status"] = (
                "invalid_aux_keyframe"
                if re.search(r"keyframe \d+ lacks in-band SPS/PPS before its IDR in the aux stream", error)
                else "record_failed"
            )
            return result
        with manifest.open("w") as output:
            replay = subprocess.run(
                [args.recorder, "describe", capture], stdout=output, stderr=log,
                check=False, timeout=30,
            )
        if replay.returncode:
            return {**result, "status": "replay_failed"}

    session = json.loads(manifest.read_text())
    configs = session["configs"]
    decoded = session["frames"]
    resized = next(
        (
            cfg for cfg in configs[1:]
            if cfg["generation"] > configs[0]["generation"]
            and (cfg["width"], cfg["height"]) == (width, height)
        ),
        None,
    )
    mode = {"single420": "Single420", "dual420": "Dual420"}[args.chroma]
    matching_mode = all(cfg["pipeline"] == args.video and cfg["chroma"] == mode for cfg in configs)
    post_resize = [frame for frame in decoded if resized and frame["generation"] == resized["generation"]]
    result.update(
        status="passed" if (
            matching_mode and len(post_resize) >= args.tail_frames
            and post_resize[0]["keyframe"]
        ) else "incomplete_or_wrong_config",
        stream_sha256=session["sha256"],
        configs=configs,
        frames=len(decoded),
        post_resize_frames=len(post_resize),
        keyframes=[
            {key: frame[key] for key in ("frame_id", "generation", "main_nal_types", "aux_nal_types")}
            for frame in decoded if frame["keyframe"]
        ],
    )
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", help="SSH destination with an active Hyprland session")
    parser.add_argument("server", help="absolute path of the gliff-server binary on the host")
    parser.add_argument("--out", type=Path, required=True, help="new directory for logs, streams and evidence")
    parser.add_argument("--case", action="append", type=resize_case, required=True, metavar="WIDTHxHEIGHT@FRAME")
    parser.add_argument("--runs", type=int, default=1, help="number of sessions per case")
    parser.add_argument("--tail-frames", type=int, default=2, help="minimum frames in the resized generation")
    parser.add_argument("--duration", type=int, default=6, help="session deadline in seconds")
    parser.add_argument("--video", choices=["cpu", "gpu"], default="cpu")
    parser.add_argument("--chroma", choices=["single420", "dual420"], default="dual420")
    parser.add_argument("--ssh-arg", action="append", default=[])
    parser.add_argument("--recorder", type=Path, default=ROOT / "tools/fixture-gen/target/release/gliff-fixture-gen")
    args = parser.parse_args()
    if min(args.runs, args.duration, args.tail_frames) < 1:
        parser.error("--runs, --duration and --tail-frames must be positive")
    if not args.server.startswith("/"):
        parser.error("server must be an absolute remote path")
    if not args.recorder.is_file():
        parser.error("build tools/fixture-gen in release mode first")

    server = [args.server, "--stdio", "--headless", "--video", args.video]
    if args.chroma == "dual420":
        server.append("--full-chroma")

    args.out.mkdir(parents=True)
    evidence = {
        "started_at": datetime.now(timezone.utc).isoformat(),
        "video": args.video,
        "chroma": args.chroma,
        "duration_seconds": args.duration,
        "minimum_post_resize_frames": args.tail_frames,
        "sessions": [],
    }
    for index, case in enumerate(args.case * args.runs, 1):
        directory = args.out / f"{index:03d}"
        directory.mkdir()
        try:
            result = run_case(args, directory, case, shlex.join(server))
        except subprocess.TimeoutExpired:
            result = {"resize": list(case[:2]), "resize_after": case[2], "status": "timeout"}
        evidence["sessions"].append({"run": index, **result})
        evidence["counts"] = dict(Counter(run["status"] for run in evidence["sessions"]))
        (args.out / "evidence.json").write_text(json.dumps(evidence, indent=2) + "\n")
        print(f"{index:03d} {case[0]}x{case[1]}@{case[2]} {result['status']}", flush=True)
    return int(evidence["counts"] != {"passed": len(evidence["sessions"])})


if __name__ == "__main__":
    raise SystemExit(main())
