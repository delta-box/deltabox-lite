//! WinFsp prerequisite detection and actionable installation guidance for Windows.
//!
//! Windows CB-CoW modes (`cbcow-through`, `cbcow-private`) mount a local WinFsp
//! filesystem view. Detecting a missing WinFsp runtime before spawning the
//! helper lets both the CLI and embedded plugins surface a clear, actionable
//! message instead of an opaque `NTSTATUS` or helper exit code.

use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Pinned official WinFsp MSI release used by the silent installer fallback.
pub const WINFSP_VERSION: &str = "2.2.26323";
pub const WINFSP_RELEASE_TAG: &str = "v2.2";
pub const WINFSP_MSI_URL: &str =
    "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi";
pub const WINFSP_MSI_SHA256: &str =
    "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19";
pub const WINFSP_DOWNLOAD_URL: &str = "https://winfsp.dev/rel/";
pub const WINFSP_WINGET_ID: &str = "WinFsp.WinFsp";
pub const WINFSP_WINGET_COMMAND: &str =
    "winget install --id WinFsp.WinFsp --exact --silent --accept-package-agreements --accept-source-agreements";
pub const WINFSP_CLI_COMMAND: &str = "deltabox setup winfsp";

/// Snapshot of WinFsp availability on the current machine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WinFspStatus {
    pub platform: String,
    pub required: bool,
    pub installed: bool,
    pub install_dir: Option<PathBuf>,
    pub dll_path: Option<PathBuf>,
    pub reason: Option<String>,
    pub download_url: String,
    pub winget_command: String,
    pub cli_command: String,
}

impl WinFspStatus {
    fn base(required: bool) -> Self {
        Self {
            platform: std::env::consts::OS.into(),
            required,
            installed: false,
            install_dir: None,
            dll_path: None,
            reason: None,
            download_url: WINFSP_DOWNLOAD_URL.into(),
            winget_command: WINFSP_WINGET_COMMAND.into(),
            cli_command: WINFSP_CLI_COMMAND.into(),
        }
    }
}

/// Format an actionable `FilesystemUnavailable` error when WinFsp is missing.
pub fn missing_error(detail: Option<&str>) -> Error {
    let mut message = String::from(
        "WinFsp is not installed (required for Windows CB-CoW sessions).\n\
         Install WinFsp with one command:\n  ",
    );
    message.push_str(WINFSP_CLI_COMMAND);
    message.push_str("\nOr via winget:\n  ");
    message.push_str(WINFSP_WINGET_COMMAND);
    message.push_str("\nOr download the installer from ");
    message.push_str(WINFSP_DOWNLOAD_URL);
    message.push_str("\nAlternatively, use --fs-mode copy-private (does not require WinFsp).");
    if let Some(detail) = detail.map(str::trim).filter(|s| !s.is_empty()) {
        message.push_str("\nDetails: ");
        message.push_str(detail);
    }
    Error::FilesystemUnavailable(message)
}

#[cfg(windows)]
extern "C" {
    fn db_probe_winfsp(dir_buf: *mut u16, dir_cap: u32, dll_buf: *mut u16, dll_cap: u32) -> i32;
}

#[cfg(windows)]
fn wide_buf_to_path(buf: &[u16]) -> Option<PathBuf> {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    if len == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..len])))
}

/// Probe whether the WinFsp runtime DLL is installed and reachable.
pub fn detect() -> WinFspStatus {
    #[cfg(windows)]
    {
        let mut status = WinFspStatus::base(true);
        let mut dir_buf = vec![0u16; 32768];
        let mut dll_buf = vec![0u16; 32768];
        let ntstatus = unsafe {
            db_probe_winfsp(
                dir_buf.as_mut_ptr(),
                dir_buf.len() as u32,
                dll_buf.as_mut_ptr(),
                dll_buf.len() as u32,
            )
        };
        status.install_dir = wide_buf_to_path(&dir_buf);
        status.dll_path = wide_buf_to_path(&dll_buf);
        if ntstatus >= 0 {
            status.installed = true;
        } else {
            status.installed = false;
            status.reason = Some(match ntstatus as u32 {
                0xc0000034 => "HKLM\\SOFTWARE\\WinFsp\\InstallDir registry value not found".into(),
                0xc0000135 => match &status.dll_path {
                    Some(path) => format!("WinFsp runtime DLL not found at {}", path.display()),
                    None => "WinFsp runtime DLL not found".into(),
                },
                code => format!("WinFsp probe failed (NTSTATUS 0x{code:08x})"),
            });
        }
        status
    }
    #[cfg(not(windows))]
    {
        WinFspStatus::base(false)
    }
}

/// Verify WinFsp is installed before starting a Windows CB-CoW session.
#[cfg(windows)]
pub fn ensure_available() -> Result<WinFspStatus> {
    let status = detect();
    if status.installed {
        Ok(status)
    } else {
        Err(missing_error(status.reason.as_deref()))
    }
}

#[cfg(not(windows))]
pub fn ensure_available() -> Result<WinFspStatus> {
    Ok(detect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_error_includes_actionable_install_guidance() {
        let err = missing_error(Some("registry key absent"));
        let msg = err.to_string();
        assert!(msg.contains("WinFsp is not installed"));
        assert!(msg.contains(WINFSP_CLI_COMMAND));
        assert!(msg.contains(WINFSP_WINGET_COMMAND));
        assert!(msg.contains(WINFSP_DOWNLOAD_URL));
        assert!(msg.contains("--fs-mode copy-private"));
        assert!(msg.contains("registry key absent"));
    }

    #[test]
    fn detect_reports_non_required_on_non_windows() {
        let status = detect();
        if cfg!(windows) {
            assert!(status.required);
        } else {
            assert!(!status.required);
            assert!(!status.installed);
        }
        assert_eq!(status.download_url, WINFSP_DOWNLOAD_URL);
        assert_eq!(status.cli_command, WINFSP_CLI_COMMAND);
    }
}
