//! App-owned UniFFI facade. Native video, input and UI remain in Swift/AppKit.
//!
//! Swift sees only the records, enums and objects declared here, never the
//! upstream wire types. See `docs/04-build-rust-swift-bridge/bridge-contract.md`
//! for thread ownership, delivery order, budgets and teardown.

mod clipboard;
mod monitors;
mod session;
mod ssh;
mod types;

pub use clipboard::{
    clipboard_fetch_error_message, ClipboardDelegate, ClipboardFetchError, ClipboardFetchResult,
    ClipboardOptions, ClipboardStats, ClipboardTransfer, ClipboardTransferState,
    LocalClipboardOffer, LocalClipboardOffered, LocalClipboardRead, RemoteClipboardFiles,
    RemoteClipboardOffer,
};
pub use monitors::{
    CheckUnavailable, HostMonitors, OrphanCheck, OrphanRemoval, OrphanedOutput, OutputRemoval,
    RemovalOutcome,
};
pub use session::{GliffSession, SessionDelegate};
pub use types::*;

uniffi::setup_scaffolding!();

/// Source provenance exposed without leaking upstream wire types into Swift.
#[derive(uniffi::Record)]
pub struct BuildInfo {
    pub app_version: String,
    pub upstream_revision: String,
    pub protocol_version: u16,
    /// True only in a bridge built with the live-test `test-ssh-config` feature
    /// (scripts/live-multihop-check.sh). The app refuses to run a Release build
    /// that links such a bridge.
    pub test_hooks: bool,
}

#[uniffi::export]
pub fn build_info() -> BuildInfo {
    BuildInfo {
        app_version: env!("CARGO_PKG_VERSION").to_owned(),
        upstream_revision: gliff_client_core::upstream_revision().to_owned(),
        protocol_version: gliff_client_core::protocol_version(),
        test_hooks: cfg!(feature = "test-ssh-config"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn build_info_reports_the_live_test_hook() {
        assert_eq!(
            super::build_info().test_hooks,
            cfg!(feature = "test-ssh-config")
        );
    }
}
