# Task 13 implementation record

Updated 2026-11-28. Branch `feat/package-macos`. The tested archive comes from
`1b480c0a0a3f` (rebased on main with task 11, review fixes included) with a clean worktree and the unmodified
upstream pin `58c742452ded3f10a2ce61f60eb4845f18205e29` (Gliff 0.4.1).

## Bundle

- `scripts/package-app.sh` checks the vendor pin and locked Cargo workspace,
  clears `GLIFF_BRIDGE_FEATURES`, and uses the existing locked bridge build before
  building Release in a fresh Xcode derived-data directory. Xcode reads the
  committed project and local Swift package.
- The checked-in app target supplies version `0.1.0`, build `1` and identifier
  `com.remi-b.gliff-mac`. The bundle uses the default icon because the project
  has no app icon asset.
- `Contents/Resources` includes the app and upstream MIT licenses,
  `THIRD_PARTY_NOTICES.md`, and `provenance.json` with the app SHA and dirty flag,
  upstream SHA, Cargo.lock hash, Rust and Xcode versions, and hashes of the
  generated bridge artifacts.
- The script signs the app after adding resources. Ad-hoc signing is the default.
  `GLIFF_SIGN_IDENTITY` selects a local certificate by name. Hardened runtime is on
  and the signature carries zero entitlements. The ZIP and checksum are under
  ignored `build/package/`. The optional `--install` step is for a first install.

## Local evidence

macOS 27.0.1 (arm64), Xcode 27.2 (`27B52`), Rust 1.90.0.

- `scripts/package-app.sh` passed end to end with `GLIFF_BRIDGE_FEATURES` set in
  the caller. `lipo` reported `x86_64 arm64` for both the executable and bridge
  archive. `vtool` reported minos 13.0 for both executable slices. `otool`
  confirmed a maximum bridge object minos of 13.0 in each slice and only Apple
  system linkage in the executable. Both slices retained the UniFFI
  `build_info` symbol and passed the debug auto-connect string check.
- `codesign --verify --deep --strict` passed before and after ZIP extraction.
  The extracted bundle reported `adhoc,runtime` and its provenance matched the
  clean commit, upstream pin and Cargo.lock. The checksum for
  `GliffMac-0.1.0-1-1b480c0a0a3f.zip` is
  `9cbd52ef4fb687bd4b977e473b14af600d65fda7b1d5716c946b012ced282146`.
- `open` launched the extracted app once. Launch Services reported a completed
  launch, then confirmed the app quit after a termination request. The smoke
  test exercised launch and quit only. Intel and macOS 13 were checked by build
  inspection. Certificate signing and the optional installer were outside this run.
- `scripts/check.sh` finished with 21 passed, 0 failed and 4 unavailable.
  The hosted Xcode suite passed 160 tests across 23 suites. The four unavailable
  gates were upstream Linux, live host, clipboard and cross-platform acceptance.
  Full results are in `build/gates/macos-arm64.json`.

## Review

An Opus review found nothing blocking. Fixed in `1b480c0`: packaging now fails on
caller `RUSTFLAGS`/`CARGO_*` overrides, takes the deployment target from the
committed project, fails when a slice contains the live-test `GLIFF_SSH_CONFIG`
hook or the bridge provenance reports `test_hooks`, and never replaces an
existing archive. The docs state that a Developer ID signature made here cannot
be notarized. The archive above was rebuilt at that commit; its extracted copy
passed `codesign --verify --deep --strict`, launched and quit.
