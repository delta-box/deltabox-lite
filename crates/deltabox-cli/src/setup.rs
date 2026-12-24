use deltabox_core::winfsp::{
    self, WinFspStatus, WINFSP_DOWNLOAD_URL, WINFSP_WINGET_COMMAND,
};
#[cfg(windows)]
use deltabox_core::winfsp::{WINFSP_MSI_SHA256, WINFSP_MSI_URL, WINFSP_VERSION, WINFSP_WINGET_ID};

#[derive(clap::Args)]
pub struct SetupWinFspArgs {
    /// Only check whether WinFsp is installed; exit non-zero if missing on Windows.
    #[arg(long)]
    pub check: bool,
    /// Print structured JSON output.
    #[arg(long)]
    pub json: bool,
    /// Installation method on Windows: auto (winget then MSI), winget, or msi.
    #[arg(long, default_value = "auto", value_parser = ["auto", "winget", "msi"])]
    pub method: String,
    /// Run the installer even if WinFsp is already detected.
    #[arg(long)]
    pub force: bool,
}

fn status_json(
    status: &WinFspStatus,
    already_installed: bool,
    method: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "platform": status.platform,
        "required": status.required,
        "installed": status.installed,
        "already_installed": already_installed,
        "method": method,
        "install_dir": status.install_dir.as_ref().map(|p| p.display().to_string()),
        "dll_path": status.dll_path.as_ref().map(|p| p.display().to_string()),
        "reason": status.reason,
        "download_url": status.download_url,
        "winget_command": status.winget_command,
        "cli_command": status.cli_command,
    })
}

pub fn run_winfsp(args: SetupWinFspArgs) -> anyhow::Result<i32> {
    let status = winfsp::detect();
    if !status.required {
        if args.json {
            println!("{}", serde_json::to_string_pretty(&status_json(&status, false, None))?);
        } else {
            println!(
                "WinFsp is only required on Windows (current platform: {}).",
                status.platform
            );
        }
        return Ok(0);
    }

    if args.check {
        let installed = status.installed;
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&status_json(&status, installed, None))?
            );
        } else if installed {
            let location = status
                .dll_path
                .as_ref()
                .or(status.install_dir.as_ref())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "detected".into());
            println!("WinFsp is installed ({location}).");
        } else {
            eprintln!("WinFsp is not installed.");
            if let Some(reason) = &status.reason {
                eprintln!("  Reason: {reason}");
            }
            eprintln!("  Install automatically: deltabox setup winfsp");
            eprintln!("  Or via winget:         {WINFSP_WINGET_COMMAND}");
            eprintln!("  Or download manually:  {WINFSP_DOWNLOAD_URL}");
        }
        return Ok(if installed { 0 } else { 1 });
    }

    if status.installed && !args.force {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&status_json(&status, true, Some("existing")))?
            );
        } else {
            let location = status
                .dll_path
                .as_ref()
                .or(status.install_dir.as_ref())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "detected".into());
            println!("WinFsp is already installed ({location}).");
        }
        return Ok(0);
    }

    #[cfg(windows)]
    {
        install_winfsp_windows(&args)
    }
    #[cfg(not(windows))]
    {
        unreachable!("status.required is false on non-Windows")
    }
}

#[cfg(windows)]
fn install_winfsp_windows(args: &SetupWinFspArgs) -> anyhow::Result<i32> {
    let mut used_method: Option<String> = None;
    let mut last_error: Option<String> = None;

    if args.method == "auto" || args.method == "winget" {
        if !args.json {
            eprintln!("Installing WinFsp via winget (approve the UAC prompt if shown)...");
        }
        match try_install_winget() {
            Ok(()) => {
                used_method = Some("winget".into());
            }
            Err(err) => {
                last_error = Some(err.to_string());
                if args.method == "winget" {
                    return finish_failed(args, last_error);
                }
                if !args.json {
                    eprintln!("winget installation unavailable ({err}); falling back to verified MSI installer...");
                }
            }
        }
    }

    let mut status = winfsp::detect();
    if (!status.installed || args.force) && (args.method == "auto" || args.method == "msi") {
        if used_method.is_none() || !status.installed {
            if !args.json {
                eprintln!(
                    "Downloading and installing WinFsp {WINFSP_VERSION} MSI (approve the UAC prompt if shown)..."
                );
            }
            match try_install_msi() {
                Ok(()) => {
                    used_method = Some("msi".into());
                }
                Err(err) => {
                    last_error = Some(err.to_string());
                }
            }
            status = winfsp::detect();
        }
    }

    if status.installed {
        if args.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&status_json(&status, false, used_method.as_deref()))?
            );
        } else {
            let location = status
                .dll_path
                .as_ref()
                .or(status.install_dir.as_ref())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "detected".into());
            println!("WinFsp installed successfully ({location}). Ready to use without rebooting.");
        }
        Ok(0)
    } else {
        finish_failed(args, last_error)
    }
}

#[cfg(windows)]
fn finish_failed(args: &SetupWinFspArgs, last_error: Option<String>) -> anyhow::Result<i32> {
    let mut status = winfsp::detect();
    if let Some(err) = last_error {
        status.reason = Some(err);
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&status_json(&status, false, None))?
        );
    } else {
        eprintln!("Failed to install WinFsp automatically.");
        if let Some(reason) = &status.reason {
            eprintln!("  Error: {reason}");
        }
        eprintln!("  Try running manually in an Administrator PowerShell:");
        eprintln!("    {WINFSP_WINGET_COMMAND}");
        eprintln!("  Or download and run the official installer:");
        eprintln!("    {WINFSP_DOWNLOAD_URL}");
    }
    Ok(1)
}

#[cfg(windows)]
fn try_install_winget() -> anyhow::Result<()> {
    let status = std::process::Command::new("winget")
        .args([
            "install",
            "--id",
            WINFSP_WINGET_ID,
            "--exact",
            "--silent",
            "--accept-package-agreements",
            "--accept-source-agreements",
        ])
        .status()
        .map_err(|e| anyhow::anyhow!("could not run winget: {e}"))?;
    if status.success() || winfsp::detect().installed {
        Ok(())
    } else {
        anyhow::bail!("winget exited with status {status}")
    }
}

#[cfg(windows)]
fn try_install_msi() -> anyhow::Result<()> {
    let script = format!(
        "$ErrorActionPreference = 'Stop'; \
         [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12; \
         $msi = Join-Path $env:TEMP ('winfsp-{WINFSP_VERSION}-' + $PID + '.msi'); \
         try {{ \
           Invoke-WebRequest -UseBasicParsing -Uri '{WINFSP_MSI_URL}' -OutFile $msi; \
           $hash = (Get-FileHash -Algorithm SHA256 -Path $msi).Hash.ToLowerInvariant(); \
           if ($hash -ne '{WINFSP_MSI_SHA256}') {{ throw ('SHA-256 mismatch for WinFsp MSI: ' + $hash) }}; \
           $isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator); \
           if ($isAdmin) {{ \
             $p = Start-Process -FilePath 'msiexec.exe' -Wait -PassThru -NoNewWindow -ArgumentList @('/i', $msi, '/qn', '/norestart'); \
           }} else {{ \
             $p = Start-Process -FilePath 'msiexec.exe' -Verb RunAs -Wait -PassThru -ArgumentList @('/i', $msi, '/qn', '/norestart'); \
           }}; \
           if ($p.ExitCode -ne 0 -and $p.ExitCode -ne 3010) {{ throw ('msiexec exited with code ' + $p.ExitCode) }}; \
         }} finally {{ \
           if (Test-Path $msi) {{ Remove-Item -Force $msi -ErrorAction SilentlyContinue }} \
         }}"
    );
    let status = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            &script,
        ])
        .status()
        .map_err(|e| anyhow::anyhow!("could not launch PowerShell for MSI install: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        anyhow::bail!("MSI installation failed (PowerShell exited with {status})")
    }
}
