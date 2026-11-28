#!/usr/bin/env python3
"""Record CPU and GPU sessions on named temporary Hyprland outputs."""
import argparse
import itertools
import re
import json
from pathlib import Path
import shlex
import subprocess
import tarfile
import time

ROOT = Path(__file__).resolve().parent.parent
PIN = (ROOT / "upstream-revision").read_text().strip()
RECORDER = ROOT / "tools/fixture-gen/target/release/gliff-fixture-gen"
LOCK = ROOT.parent / ".omarchy-lock"


def run(args):
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "AddressFamily=inet",
           "-o", "ConnectTimeout=10", "-o", "Compression=no", "-o", "StrictHostKeyChecking=yes",
           "-i", args.identity,
           "--", args.destination]

    def remote(command, **kwargs):
        return subprocess.run([*ssh, command], check=True, timeout=30, **kwargs)

    state = remote(
        'export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"; '
        'export HYPRLAND_INSTANCE_SIGNATURE="$(ls -t "$XDG_RUNTIME_DIR/hypr" | head -n 1)"; '
        'hyprctl locked', capture_output=True, text=True).stdout.strip()
    if state != "false":
        raise RuntimeError(f"Hyprland session must be unlocked for synthetic capture (locked={state})")

    out = ROOT / "build/live-video" / time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    out.mkdir(parents=True)
    directory = remote('mktemp -d /tmp/gliff-validation.XXXXXXXX',
                       capture_output=True, text=True).stdout.strip()
    if not re.fullmatch(r"/tmp/gliff-validation\.[A-Za-z0-9]{8}", directory):
        raise RuntimeError("Unexpected remote temporary directory")
    location = shlex.quote(directory)
    results = {}
    try:
        archive = out / "harness.tar"
        with tarfile.open(archive, "w") as bundle:
            for name in ("pattern.c", "run-pattern.sh"):
                bundle.add(ROOT / "tools/validation" / name, arcname=name)
        with archive.open("rb") as source:
            remote(f"tar -xf - -C {location}", stdin=source)
        remote(f"""set -eu
cd {location}
cache="$HOME/.cache/gliff-mac-live"
test -x "$cache/gliff-server-{PIN}.bin"
test "$(git -C "$cache/src/{PIN}" rev-parse HEAD)" = {PIN}
test -z "$(git -C "$cache/src/{PIN}" status --porcelain)"
protocol=$(find "$cache/cargo/registry/src" /usr/share -name wlr-layer-shell-unstable-v1.xml -print -quit 2>/dev/null || true)
test -n "$protocol"
wayland-scanner client-header "$protocol" layer-shell.h
wayland-scanner private-code "$protocol" layer-shell.c
wayland-scanner private-code /usr/share/wayland-protocols/stable/xdg-shell/xdg-shell.xml xdg-shell.c
cc -O2 -Wall -Wextra -Werror -o pattern pattern.c layer-shell.c xdg-shell.c $(pkg-config --cflags --libs wayland-client cairo)
""")
        with (out / "server.txt").open("wb") as handle:
            remote(f"""set -eu
cache="$HOME/.cache/gliff-mac-live"
uname -srmo
pacman -Q hyprland intel-media-driver mesa
sha256sum "$cache/gliff-server-{PIN}.bin" "$cache/src/{PIN}/Cargo.lock"
"$cache/gliff-server-{PIN}.bin" --version
""", stdout=handle)
        for size, content, pipeline, chroma in itertools.product(
                args.size, args.content, args.pipeline, args.chroma):
            case = "-".join((size, content, pipeline, chroma))
            print(case, flush=True)
            width, height = size.split("x")
            log = out / f"{case}.log"
            capture = out / f"{case}.gliffstream"
            command = (f'GLIFF_VALIDATION_SERVER="$HOME/.cache/gliff-mac-live/gliff-server-{PIN}.bin" '
                       f"timeout -k 5s {args.seconds + 5}s bash {location}/run-pattern.sh "
                       f"{shlex.join([case, width, height, content, pipeline, chroma])}")
            if args.bitrate:
                command += f" --bitrate {args.bitrate}"
            with log.open("wb") as handle:
                record = subprocess.run([RECORDER, "record", "--chroma", chroma, "--duration",
                                         str(args.seconds), "--frames", str(args.frames), "--out", capture,
                                         "--timings", out / f"{case}-timings.json",
                                         "--command", *ssh, command], stderr=handle, timeout=args.seconds + 15)
            # A protocol error may close local SSH before the remote shell prints
            # its cleanup marker. Give the shell a chance to finish and verify by name.
            output = remote(f"cat {location}/{case}/output", capture_output=True, text=True).stdout.strip()
            token = directory.rsplit(".", 1)[1]
            if not re.fullmatch(rf"GLIFF-VALIDATE-{token}-[0-9]+", output):
                raise RuntimeError(f"Unexpected remote output name for {case}")
            remote(f"""set -eu
export XDG_RUNTIME_DIR="${{XDG_RUNTIME_DIR:-/run/user/$(id -u)}}"
export HYPRLAND_INSTANCE_SIGNATURE="$(cat {location}/{case}/instance)"
for _ in $(seq 1 60); do
    monitors="$(hyprctl monitors all -j)"
    if ! printf '%s' "$monitors" | grep -Fq {shlex.quote(output)}; then exit 0; fi
    sleep 0.2
done
hyprctl output remove {shlex.quote(output)} >&2
monitors="$(hyprctl monitors all -j)"
! printf '%s' "$monitors" | grep -Fq {shlex.quote(output)}
""")
            result = results[case] = {"recorded": record.returncode == 0, "cleanup_verified": True}
            if record.returncode != 0:
                continue
            if content == "static":
                for name in ("source", "submitted"):
                    with (out / f"{case}-{name}.png").open("wb") as handle:
                        remote(f"cat {location}/{case}/{name}.png", stdout=handle)
            pngs = out / case
            pngs.mkdir()
            describe = [RECORDER, "describe", capture]
            if content == "static":
                describe += ["--png-dir", pngs]
            with (out / f"{case}.json").open("wb") as manifest, log.open("ab") as handle:
                result["reference_decoded"] = subprocess.run(
                    describe, stdout=manifest, stderr=handle, timeout=120).returncode == 0
            if result["reference_decoded"]:
                configs = json.loads((out / f"{case}.json").read_text())["configs"]
                result["configs"] = configs
                first = configs[0]
                result["matches_request"] = (first["pipeline"], first["chroma"].lower(),
                                             first["width"], first["height"]) == (
                                                 pipeline, chroma, int(width), int(height))
    finally:
        remote(f"rm -rf -- {location}")
        (out / "results.json").write_text(json.dumps(results, indent=2) + "\n")
        print(out)
    return 0 if all(r.get("matches_request") for r in results.values()) else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination")
    parser.add_argument("identity")
    parser.add_argument("--size", nargs="+", choices=["1920x1080", "3840x2160"],
                        default=["1920x1080", "3840x2160"])
    parser.add_argument("--content", nargs="+", choices=["static", "scroll"], default=["static", "scroll"])
    parser.add_argument("--pipeline", nargs="+", choices=["cpu", "gpu"], default=["cpu", "gpu"])
    parser.add_argument("--chroma", nargs="+", choices=["single420", "dual420"], default=["single420", "dual420"])
    parser.add_argument("--bitrate", type=int)
    parser.add_argument("--seconds", type=int, default=6)
    parser.add_argument("--frames", type=int, default=120)
    args = parser.parse_args()
    if not (0 < args.seconds <= 30 and 0 < args.frames <= 300 and
            (args.bitrate is None or 0 < args.bitrate <= 2**32 - 1)):
        parser.error("provide a duration of 1–30 seconds, 1–300 frames, and an optional positive bitrate")
    if not RECORDER.is_file():
        parser.error("build the release fixture recorder first (see docs/development.md)")
    for attempt in range(31):
        try:
            LOCK.mkdir()
        except FileExistsError:
            if attempt == 30:
                parser.error("Omarchy lock remained held after 30 minutes")
            time.sleep(60)
        else:
            break
    try:
        return run(args)
    finally:
        LOCK.rmdir()


if __name__ == "__main__":
    raise SystemExit(main())
