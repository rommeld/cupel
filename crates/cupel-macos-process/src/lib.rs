//! Identity-aware process signaling on macOS, where a PID alone can be reused.

#![cfg(target_os = "macos")]

#[allow(unsafe_code)]
mod process_identity;

pub use process_identity::ProcessIdentity;
