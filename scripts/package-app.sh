#!/usr/bin/env bash
# Build, verify and archive the personal-install macOS app.
set -euo pipefail
source "$(dirname "$0")/lib.sh"
cd "$GLIFF_ROOT"

fail() {
  printf '%s\n' "$*" >&2
  exit 1
}

install=false
case "${1:-}" in
  --help|-h)
    printf 'Usage: %s [--install]\nSet GLIFF_SIGN_IDENTITY to a local signing identity name (default: ad-hoc).\n' "$0"
    exit 0
    ;;
  --install) install=true ;;
  '') ;;
  *) fail "Usage: $0 [--install]" ;;
esac
[[ $# -le 1 ]] || fail "Usage: $0 [--install]"

require_macos
require_command cargo
require_command python3

install_path="$HOME/Applications/GliffMac.app"
if $install && [[ -e "$install_path" || -L "$install_path" ]]; then
  fail "An app already exists at $install_path. See task 13 for updating or rolling back."
fi

source_sha="$(git rev-parse HEAD)"
source_status="$(git status --porcelain --untracked-files=all --ignore-submodules=none)"
lock_sha="$(shasum -a 256 Cargo.lock | cut -d' ' -f1)"
python3 scripts/check-structure.py

# Production always uses the bridge's default feature set, and only committed
# inputs: caller compiler flags or a redirected target directory would change the
# binary without showing in the worktree status or the archive name.
unset GLIFF_BRIDGE_FEATURES
for variable in RUSTFLAGS CARGO_ENCODED_RUSTFLAGS CARGO_TARGET_DIR CARGO_BUILD_RUSTFLAGS CARGO_BUILD_TARGET_DIR; do
  [[ -z "${!variable:-}" ]] || fail "Unset $variable before packaging: it would change the release binary"
done
scripts/build-bridge.sh

mkdir -p build/package
stage="$(mktemp -d "$GLIFF_ROOT/build/package/.staging.XXXXXX")"
install_stage=
cleanup() {
  rm -rf "$stage"
  if [[ -n "$install_stage" ]]; then
    rm -rf "$install_stage"
  fi
}
trap cleanup EXIT

xcodebuild \
  -project macos/GliffMac.xcodeproj \
  -scheme GliffMac \
  -configuration Release \
  -destination 'generic/platform=macOS' \
  -derivedDataPath "$stage/DerivedData" \
  -disableAutomaticPackageResolution \
  'ARCHS=arm64 x86_64' \
  ONLY_ACTIVE_ARCH=NO \
  CODE_SIGNING_ALLOWED=NO \
  build

app="$stage/DerivedData/Build/Products/Release/GliffMac.app"
plist="$app/Contents/Info.plist"
plist_value() { /usr/libexec/PlistBuddy -c "Print :$1" "$plist"; }
executable="$app/Contents/MacOS/$(plist_value CFBundleExecutable)"
version="$(plist_value CFBundleShortVersionString)"
build_number="$(plist_value CFBundleVersion)"
[[ "$(plist_value LSMinimumSystemVersion)" == 13.0 ]] || fail "Unexpected app deployment target"
[[ -n "$(plist_value NSLocalNetworkUsageDescription)" ]] || fail "Missing Local Network usage description"

artifacts=macos/Packages/GliffCore/Artifacts
bridge="$artifacts/GliffCoreFFI.xcframework/macos-arm64_x86_64/libgliff_mac_core.a"
for binary in "$executable" "$bridge"; do
  architectures="$(lipo -archs "$binary")"
  [[ "$architectures" == "arm64 x86_64" || "$architectures" == "x86_64 arm64" ]] \
    || fail "Unexpected architectures in $binary: $architectures"
  printf '%s: %s\n' "${binary##*/}" "$architectures"
done

for arch in arm64 x86_64; do
  minos="$(xcrun vtool -arch "$arch" -show-build "$executable" |
    awk '/^[[:space:]]*minos / { print $2 }')"
  [[ "$minos" == 13.0 ]] || fail "Unexpected app deployment target for $arch: $minos"
  # The bridge is static. Rust's prebuilt objects may target an older macOS.
  bridge_minos="$(otool -arch "$arch" -l "$bridge" |
    awk '/cmd LC_BUILD_VERSION$/ { build=1 }
         /cmd LC_VERSION_MIN_MACOSX$/ { legacy=1 }
         build && $1 == "minos" { print $2; build=0 }
         legacy && $1 == "version" { print $2; legacy=0 }' | sort -uV | tail -n 1)"
  [[ "$bridge_minos" == 13.0 ]] || fail "Unexpected bridge deployment target for $arch: $bridge_minos"
  nm -arch "$arch" -gU "$executable" > "$stage/symbols"
  if ! grep -q ' _uniffi_gliff_mac_core_fn_func_build_info$' "$stage/symbols"; then
    fail "Missing statically linked GliffCoreFFI in $arch executable"
  fi
  otool -arch "$arch" -L "$executable" > "$stage/linkage"
  # Only the system libraries and frameworks used by the shipped executable.
  while read -r dependency _; do
    case "$dependency" in
      /System/Library/Frameworks/*|/usr/lib/libSystem.B.dylib|/usr/lib/libiconv.2.dylib|\
      /usr/lib/libobjc.A.dylib|/usr/lib/swift/libswift*.dylib) ;;
      *) fail "Unexpected $arch dylib linkage: $dependency" ;;
    esac
  done < <(tail -n +2 "$stage/linkage")
  # Scan each slice because stripped builds need not retain Swift symbols.
  lipo -thin "$arch" "$executable" -output "$stage/app-slice"
  strings -a "$stage/app-slice" > "$stage/strings"
  if grep -qE 'GliffDebugAutoConnect|DebugAutoConnect' "$stage/strings"; then
    fail "Debug auto-connect hook found in $arch Release slice"
  fi
  # The live-test bridge feature (test-ssh-config) reads this variable; the
  # name is compiled in only when the feature is on.
  if grep -q 'GLIFF_SSH_CONFIG' "$stage/strings"; then
    fail "Live-test SSH config hook found in $arch Release slice"
  fi
  printf '%s: app and bridge target macOS 13.0, static FFI linked, no debug hook\n' "$arch"
done

[[ -z "$(find "$app" -name '*.dylib' -o -name '*.framework')" ]] \
  || fail "Unexpected dynamic libraries in the app bundle"

[[ "$(git rev-parse HEAD)" == "$source_sha" &&
   "$(git status --porcelain --untracked-files=all --ignore-submodules=none)" == "$source_status" &&
   "$(shasum -a 256 Cargo.lock | cut -d' ' -f1)" == "$lock_sha" ]] \
  || fail "Source revision, worktree status or Cargo.lock changed during packaging"

resources="$app/Contents/Resources"
mkdir -p "$resources"
cp LICENSE THIRD_PARTY_NOTICES.md "$resources/"
cp vendor/gliff/LICENSE "$resources/LICENSE-Gliff-Upstream"
python3 - "$artifacts/provenance.json" "$resources/provenance.json" \
  "$source_sha" "$source_status" "$lock_sha" "$version" "$build_number" <<'PYTHON'
import json
from pathlib import Path
import sys

bridge, output, sha, status, lock, version, build = sys.argv[1:]
provenance = json.loads(Path(bridge).read_text())
if provenance.get("test_hooks"):
    sys.exit("The bridge was built with live-test hooks")
provenance.update(
    source_sha=sha,
    source_dirty=bool(status),
    cargo_lock_sha256=lock,
    app_version=version,
    app_build=build,
)
Path(output).write_text(json.dumps(provenance, indent=2) + "\n")
PYTHON

# Sign the app after adding resources. The bridge is already linked into it.
identity="${GLIFF_SIGN_IDENTITY:--}"
codesign --force --options runtime --timestamp=none --sign "$identity" "$app"
codesign --verify --deep --strict --verbose=2 "$app"
codesign -d --verbose=4 "$app" 2> "$stage/signature"
grep -q 'flags=.*(.*runtime' "$stage/signature" || fail "Hardened runtime is missing"
codesign -d --entitlements - "$app" > "$stage/entitlements"
[[ ! -s "$stage/entitlements" ]] || fail "Unexpected code signing entitlements"

archive="GliffMac-$version-$build_number-${source_sha:0:12}"
if [[ -n "$source_status" ]]; then
  archive="$archive-dirty"
fi
archive="$archive.zip"
# Never replace an archive kept for rollback, including an earlier dirty build.
[[ ! -e "build/package/$archive" ]] \
  || fail "build/package/$archive already exists: move or delete it before repackaging"
ditto -c -k --keepParent "$app" "$stage/$archive"
(
  cd "$stage"
  shasum -a 256 "$archive" > "$archive.sha256"
  shasum -a 256 -c "$archive.sha256"
)
mv "$stage/$archive" "$stage/$archive.sha256" build/package/
printf 'Archive and checksum: build/package/%s{,.sha256}\n' "$archive"

if $install; then
  mkdir -p "$HOME/Applications"
  install_stage="$(mktemp -d "$HOME/Applications/.gliff-install.XXXXXX")"
  ditto "$app" "$install_stage/GliffMac.app"
  codesign --verify --deep --strict "$install_stage/GliffMac.app"
  mv -n "$install_stage/GliffMac.app" "$HOME/Applications/"
  [[ ! -e "$install_stage/GliffMac.app" ]] || fail "An app already exists at $install_path"
  printf 'Installed %s\n' "$install_path"
fi
