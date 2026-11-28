#!/usr/bin/env bash
# This command's stdin and stdout belong to gliff-server.
set -euo pipefail
cd "$(dirname "$0")"
case_id=$1 width=$2 height=$3 mode=$4 video=$5 chroma=$6
shift 6
[[ "$case_id" =~ ^[a-z0-9-]+$ && "$width" =~ ^[0-9]+$ && "$height" =~ ^[0-9]+$ ]]
[[ "$mode" == static || "$mode" == scroll ]]
[[ "$video" == cpu || "$video" == gpu ]]
[[ "$chroma" == single420 || "$chroma" == dual420 ]]
# Use a stable, verified compositor instance for every operation in this run.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
export HYPRLAND_INSTANCE_SIGNATURE="$(ls -t "$XDG_RUNTIME_DIR/hypr" | sed -n '1p')"
export WAYLAND_DISPLAY="$(hyprctl instances -j | python3 -c '
import json, os, sys
print(next(x["wl_socket"] for x in json.load(sys.stdin)
           if x["instance"] == os.environ["HYPRLAND_INSTANCE_SIGNATURE"]))')"

output="GLIFF-VALIDATE-$(basename "$PWD" | sed 's/^gliff-validation\.//')-$$"
mkdir "$case_id"
printf '%s\n' "$output" > "$case_id/output"
printf '%s\n' "$HYPRLAND_INSTANCE_SIGNATURE" > "$case_id/instance"
[[ "$(hyprctl locked)" == false ]] || { echo "Hyprland is locked" >&2; exit 1; }
pattern_pid=
created=
cleanup() {
    if [[ -n "$pattern_pid" ]]; then
        kill "$pattern_pid" 2>/dev/null || true
        wait "$pattern_pid" 2>/dev/null || true
    fi
    if [[ -n "$created" ]]; then
        hyprctl output remove "$output" >&2 || true
        hyprctl monitors all -j | python3 -c '
import json, sys
if any(x["name"] == sys.argv[1] for x in json.load(sys.stdin)):
    sys.exit("Temporary output still exists: " + sys.argv[1])
print("Removed temporary output", sys.argv[1], file=sys.stderr)
' "$output"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP
[[ "$(hyprctl output create headless "$output")" == ok ]]
created=yes
[[ "$(hyprctl eval "hl.monitor({ output = \"$output\", mode = \"${width}x${height}@60\", position = \"auto\", scale = 1 })")" == ok ]]
verify_mode() {
    hyprctl monitors all -j | python3 -c '
import json, sys
name, width, height = sys.argv[1:]
mon = next(x for x in json.load(sys.stdin) if x["name"] == name)
sys.exit((mon["width"], mon["height"], mon["scale"], mon["transform"]) != (int(width), int(height), 1, 0))
' "$output" "$width" "$height"
}
for _ in {1..30}; do
    if verify_mode; then break; fi
    sleep 0.1
done
verify_mode
png="$case_id/submitted.png"
[[ "$mode" == scroll ]] && png=-
./pattern "$output" "$width" "$height" "$png" >"$case_id/pattern.log" &
pattern_pid=$!
for _ in {1..50}; do
    if grep -qx ready "$case_id/pattern.log"; then break; fi
    kill -0 "$pattern_pid"
    sleep 0.1
done
grep -qx ready "$case_id/pattern.log"
if [[ "$mode" == static ]]; then
    # Sample the actual compositor source before the server starts encoding.
    sleep 0.15
    grim -o "$output" "$case_id/source.png"
    # Reject overlays or lock screens before letting the server record.
    # ImageMagick compare prints normalized RMSE inside parentheses.
    compare="$(magick compare -metric RMSE "$png" "$case_id/source.png" null: 2>&1 || true)"
    python3 -c 'import sys; assert float(sys.argv[1].split("(")[1].rstrip(")")) < 0.01' "$compare"
fi
[[ "$(hyprctl locked)" == false ]]

options=(--low-bandwidth)
[[ "$chroma" == dual420 ]] && options=(--full-chroma)
RUST_LOG=gliff_server=debug "${GLIFF_VALIDATION_SERVER:?}" --instance "$HYPRLAND_INSTANCE_SIGNATURE" \
    --stdio --output "$output" --video "$video" "${options[@]}" "$@"
[[ "$(hyprctl locked)" == false ]]
