# 13 — package-and-release-macos

Status: in review. Scope: personal install for internal use. Broader end-to-end
acceptance is tracked in [task 12](../12-validate-performance-and-end-to-end/README.md).

## Work

- [x] Build the locked Release app and static Rust bridge for Apple Silicon and
  Intel. Check both slices, the macOS 13.0 deployment target, native linkage and
  the absence of the debug auto-connect hook.
- [x] Use app-owned bundle metadata and include provenance, the app license and
  upstream notices. The bundle uses the standard macOS icon.
- [x] Sign locally with hardened runtime and zero entitlements. Verify the
  signature and package the app as a ZIP with a SHA-256 checksum.
- [x] Document personal install, update and rollback, including Finder permissions
  and SSH. Record the local build, checks and launch in the
  [implementation record](implementation-record.md).

## Build and install

With full Xcode and the toolchains from [development setup](../development.md),
run from the repository root:

```bash
scripts/package-app.sh
```

The ZIP and its `.sha256` file go in `build/package/`. Their names include the app
version, build number and source SHA prefix. Build from a clean checkout of the
revision you want to keep. The deployment target is macOS 13.0 on Apple Silicon
and Intel. See the implementation record for the runtime smoke test.

Signing is ad-hoc by default. For a local certificate, set `GLIFF_SIGN_IDENTITY`
to its name as it appears in Keychain, for example
`GLIFF_SIGN_IDENTITY='Apple Development: Your Name (TEAMID)' scripts/package-app.sh`.
A `Developer ID Application` identity also works through the same option, for local use only: the script signs without a secure timestamp, so that signature cannot be notarized.

For a first install on this Mac, either pass `--install` when packaging or verify
the ZIP with `shasum -a 256 -c <archive>.zip.sha256` from `build/package/`,
extract it and move `GliffMac.app` into `~/Applications`. The flag refuses to
replace an existing app. To update, keep the previous ZIP and checksum, quit Gliff,
verify and extract the new ZIP, then replace the whole bundle in Finder. To roll
back, quit Gliff and repeat with the previous ZIP.

## Finder and SSH

Open Gliff in Finder and allow Gliff under System Settings › Privacy & Security ›
Local Network if macOS prompts when connecting to a LAN host. An ad-hoc rebuild
can require a fresh grant. A direct executable launch from Terminal can use
Terminal's grant.

Gliff uses `/usr/bin/ssh` and honors normal OpenSSH aliases, `IdentityFile` and
`ProxyJump` settings. Verify the host fingerprint and batch key authentication
with `/usr/bin/ssh -o BatchMode=yes <alias> true` in Terminal before connecting
from Gliff. Finder must be able to reach the configured agent for agent-backed
keys. An agent started only in a shell may need an explicit `IdentityAgent` socket
in SSH config. You can also select a key file in Gliff. Authentication runs in
batch mode, with strict host verification and no password or passphrase prompt.

## Future work

Public distribution is deferred. That includes Developer ID notarization and
stapling, a public DMG, release CI, public install documentation and staged public
release and rollback. Public acceptance also covers clean-account installation,
Finder-launched SSH on supported OS and hardware, server compatibility, and a
complete dependency notice inventory.
