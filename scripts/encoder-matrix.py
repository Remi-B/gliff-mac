#!/usr/bin/env python3
"""Compare the pinned CPU and GPU encoders on identical synthetic inputs without a compositor."""
import argparse
import hashlib
import itertools
import re
from pathlib import Path
import shlex
import subprocess
import time

ROOT = Path(__file__).resolve().parent.parent
PIN = (ROOT / "upstream-revision").read_text().strip()


def run(args):
    ssh = ["ssh", "-T", "-o", "BatchMode=yes", "-o", "AddressFamily=inet",
           "-o", "ConnectTimeout=10", "-o", "Compression=no", "-o", "StrictHostKeyChecking=yes",
           "-i", args.identity,
           "--", args.destination]

    def remote(command, **kwargs):
        return subprocess.run([*ssh, command], timeout=kwargs.pop("timeout", 30), check=True, **kwargs)

    directory = remote("mktemp -d /tmp/gliff-encode.XXXXXXXX", capture_output=True, text=True).stdout.strip()
    if not re.fullmatch(r"/tmp/gliff-encode\.[A-Za-z0-9]{8}", directory):
        raise RuntimeError("Unexpected remote temporary directory")
    location = shlex.quote(directory)
    out = ROOT / "build/encoder-matrix" / time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    out.mkdir(parents=True)
    try:
        with (ROOT / "tools/validation/encoder-probe.rs").open("rb") as source:
            remote(f"mkdir {location}/src && cat > {location}/src/main.rs", stdin=source)
        with (out / "build.log").open("wb") as log:
            remote(f"""set -eu
cd {location}
cache="$HOME/.cache/gliff-mac-live"
upstream="$cache/src/{PIN}"
test "$(git -C "$upstream" rev-parse HEAD)" = {PIN}
test -z "$(git -C "$upstream" status --porcelain)"
export RUSTUP_HOME="$cache/rustup" CARGO_HOME="$cache/cargo" PATH="$cache/cargo/bin:$PATH"
export CARGO_TARGET_DIR="$PWD/target"
cp "$upstream/Cargo.lock" Cargo.lock
cat > Cargo.toml <<EOF_TOML
[package]
name = "gliff-encoder-probe"
version = "0.1.0"
edition = "2021"

[dependencies]
gliff-proto = {{ path = "$upstream/crates/gliff-proto" }}
gliff-transport = {{ path = "$upstream/crates/gliff-transport" }}
gliff-sw = {{ path = "$upstream/crates/gliff-sw" }}
gliff-vk = {{ path = "$upstream/crates/gliff-vk" }}
tokio = {{ version = "1", features = ["macros", "rt", "fs"] }}
EOF_TOML
rustc --version
cargo build --release --offline
cargo build --release --locked --offline
mv "$CARGO_TARGET_DIR/release/gliff-encoder-probe" .
sha256sum gliff-encoder-probe "$upstream/Cargo.lock" Cargo.lock
pacman -Q hyprland intel-media-driver mesa
uname -srmo
""", stdout=log, stderr=subprocess.STDOUT, timeout=300)

        failed = False
        for size, workload, pipeline, chroma, total in itertools.product(
                args.size, args.workload, args.pipeline, args.chroma, args.bitrate):
            case = f"{size}-{workload}-{pipeline}-{chroma}-{total}"
            print(case, flush=True)
            options = shlex.join([args.render_node, pipeline, chroma, size, workload,
                                  str(total // (2 if chroma == "dual420" else 1)), "stream"])
            with (out / f"{case}.csv").open("wb") as log:
                try:
                    remote(f"cd {location} && ./gliff-encoder-probe {options}",
                           stdout=log, stderr=subprocess.STDOUT, timeout=120)
                except subprocess.CalledProcessError:
                    failed = True
                    continue
            capture = out / f"{case}.gliffstream"
            with capture.open("wb") as handle:
                remote(f"cat {location}/stream", stdout=handle)
            (out / f"{case}.sha256").write_text(hashlib.sha256(capture.read_bytes()).hexdigest() + "\n")
        return int(failed)
    finally:
        remote(f"rm -rf -- {location}")
        print(out, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("destination")
    parser.add_argument("identity")
    parser.add_argument("--render-node", default="/dev/dri/renderD128")
    parser.add_argument("--size", nargs="+", choices=["1920x1080", "3840x2160"],
                        default=["1920x1080", "3840x2160"])
    parser.add_argument("--workload", nargs="+", choices=["static", "scroll"], default=["static", "scroll"])
    parser.add_argument("--pipeline", nargs="+", choices=["cpu", "gpu"], default=["cpu", "gpu"])
    parser.add_argument("--chroma", nargs="+", choices=["single420", "dual420"], default=["single420", "dual420"])
    parser.add_argument("--bitrate", nargs="+", type=int, default=[3_000_000, 12_000_000])
    args = parser.parse_args()
    if any(not 2 <= bitrate <= 80_000_000 for bitrate in args.bitrate):
        parser.error("total bitrate must be between 2 and 80000000 bits per second")
    lock = ROOT.parent / ".omarchy-lock"
    for attempt in range(31):
        try:
            lock.mkdir()
        except FileExistsError:
            if attempt == 30:
                parser.error("Omarchy lock remained held after 30 minutes")
            time.sleep(60)
        else:
            break
    try:
        return run(args)
    finally:
        lock.rmdir()


if __name__ == "__main__":
    raise SystemExit(main())
