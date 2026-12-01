//! Windows WinFsp providers with host-visible or private backing trees,
//! plus copy-private, which needs no mount.
pub(crate) mod copy_private;
pub(crate) mod durability;
pub mod engine;
#[cfg(test)]
mod engine_tests;
pub mod helper;
mod mount;
mod private;
/// Former location of [`crate::backend::windows_mxc`].
#[doc(hidden)]
pub use crate::backend::windows_mxc as sandbox;
