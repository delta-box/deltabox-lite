//! Windows WinFsp provider for `cbcow-through`.
pub(crate) mod durability;
pub mod engine;
#[cfg(test)]
mod engine_tests;
pub mod helper;
mod mount;
/// Former location of [`crate::backend::windows_mxc`].
#[doc(hidden)]
pub use crate::backend::windows_mxc as sandbox;
