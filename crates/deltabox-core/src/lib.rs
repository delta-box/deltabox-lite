//! deltabox-lite core library.
//!
//! Agent-agnostic sandbox sessions with checkpoint / diff / commit / abort.
//! The library only knows about sessions and change sets; adapters (Pi
//! extension, wrappers) decide review granularity.

pub mod backend;
pub mod cancel;
pub mod capabilities;
/// Linux CB-CoW session manager (FUSE). Named like `macos_cbcow` and
/// `windows_cbcow`.
#[cfg(target_os = "linux")]
pub mod linux_cbcow;
/// Former name of [`linux_cbcow`].
#[cfg(target_os = "linux")]
#[doc(hidden)]
pub use linux_cbcow as cbcow;
pub mod changeset;
#[cfg(not(windows))]
pub mod checkpoint;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod command_executor;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod fence;
pub mod coordinator;
#[cfg(windows)]
pub mod windows_cbcow;
#[cfg(not(windows))]
pub mod durable;
pub mod error;
pub mod journal;
#[cfg(target_os = "macos")]
pub mod macos_cbcow;
#[cfg(target_os = "macos")]
mod macos_tree;
pub mod merge;
pub mod network;
pub(crate) mod owner;
pub mod pathmap;
pub mod policy;
pub mod prepared_exec;
#[cfg(target_os = "linux")]
mod private_publish;
#[cfg(not(windows))]
pub(crate) mod locks;
#[cfg(not(windows))]
pub(crate) mod project_lease;
#[cfg(not(windows))]
pub(crate) mod publog;
pub mod protocol;
#[cfg(not(windows))]
pub(crate) mod test_hooks;
pub mod server;
#[cfg(not(windows))]
pub mod session;
#[cfg(not(windows))]
mod state_layout;
#[cfg(windows)]
#[path = "windows/layout.rs"]
mod state_layout;
#[cfg(not(windows))]
pub mod snapshot;
pub mod stdio;
pub mod trusted;
pub mod winfsp;
pub mod worker;
#[cfg(windows)]
pub mod windows;

pub use error::{Error, Result};
