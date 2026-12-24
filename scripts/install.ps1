# Install DeltaBox Lite and WinFsp on Windows.
#
#   irm https://raw.githubusercontent.com/delta-box/deltabox-lite/main/scripts/install.ps1 | iex
#
# Or download and pass flags:
#   .\install.ps1 [-SkipWinFsp] [-SkipCli] [-WinFspMethod auto|winget|msi] [-Version <semver>]

[CmdletBinding()]
param(
    [switch]$SkipWinFsp,
    [switch]$SkipCli,
    [ValidateSet("auto", "winget", "msi")]
    [string]$WinFspMethod = "auto",
    [string]$Version = ""
)

$ErrorActionPreference = "Stop"

$WinFspVersion = "2.2.26323"
$WinFspMsiUrl = "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi"
$WinFspMsiSha256 = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19"
$WinFspDownloadUrl = "https://winfsp.dev/rel/"

function Write-Log([string]$Message) {
    Write-Host "deltabox-install: $Message"
}

function Get-WinFspDllName {
    $arch = $env:PROCESSOR_ARCHITECTURE
    if ($arch -eq "ARM64") { return "winfsp-a64.dll" }
    if ($arch -eq "x86" -and -not $env:PROCESSOR_ARCHITEW6432) { return "winfsp-x86.dll" }
    return "winfsp-x64.dll"
}

function Get-WinFspDllPath {
    $dllName = Get-WinFspDllName
    $candidates = @()
    foreach ($regPath in @("HKLM:\SOFTWARE\WOW6432Node\WinFsp", "HKLM:\SOFTWARE\WinFsp")) {
        try {
            $dir = (Get-ItemProperty -Path $regPath -Name InstallDir -ErrorAction Stop).InstallDir
            if ($dir) { $candidates += $dir }
        } catch {}
    }
    if (${env:ProgramFiles(x86)}) { $candidates += (Join-Path ${env:ProgramFiles(x86)} "WinFsp") }
    if ($env:ProgramFiles) { $candidates += (Join-Path $env:ProgramFiles "WinFsp") }

    foreach ($dir in ($candidates | Select-Object -Unique)) {
        $dll = Join-Path (Join-Path $dir "bin") $dllName
        if (Test-Path -LiteralPath $dll -PathType Leaf) {
            return $dll
        }
    }
    return $null
}

function Test-IsAdmin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]$identity
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Install-WinFspViaWinget {
    if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
        throw "winget is not available on PATH"
    }
    Write-Log "installing WinFsp via winget (approve the UAC prompt if shown)..."
    & winget install --id WinFsp.WinFsp --exact --silent --accept-package-agreements --accept-source-agreements
    if ($LASTEXITCODE -ne 0 -and -not (Get-WinFspDllPath)) {
        throw "winget exited with code $LASTEXITCODE"
    }
}

function Install-WinFspViaMsi {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    $msi = Join-Path $env:TEMP ("winfsp-$WinFspVersion-$PID.msi")
    try {
        Write-Log "downloading WinFsp $WinFspVersion MSI..."
        Invoke-WebRequest -UseBasicParsing -Uri $WinFspMsiUrl -OutFile $msi
        $hash = (Get-FileHash -Algorithm SHA256 -Path $msi).Hash.ToLowerInvariant()
        if ($hash -ne $WinFspMsiSha256) {
            throw "SHA-256 mismatch for WinFsp MSI: expected $WinFspMsiSha256, got $hash"
        }
        Write-Log "installing WinFsp silently (approve the UAC prompt if shown)..."
        if (Test-IsAdmin) {
            $proc = Start-Process -FilePath "msiexec.exe" -Wait -PassThru -NoNewWindow -ArgumentList @("/i", $msi, "/qn", "/norestart")
        } else {
            $proc = Start-Process -FilePath "msiexec.exe" -Verb RunAs -Wait -PassThru -ArgumentList @("/i", $msi, "/qn", "/norestart")
        }
        if ($proc.ExitCode -ne 0 -and $proc.ExitCode -ne 3010) {
            throw "msiexec exited with code $($proc.ExitCode)"
        }
    } finally {
        if (Test-Path -LiteralPath $msi) {
            Remove-Item -LiteralPath $msi -Force -ErrorAction SilentlyContinue
        }
    }
}

function Ensure-WinFsp {
    $dll = Get-WinFspDllPath
    if ($dll) {
        Write-Log "WinFsp is already installed ($dll)"
        return
    }
    if ($SkipWinFsp) {
        Write-Log "warning: WinFsp is not installed; CB-CoW modes require WinFsp (install via 'winget install --id WinFsp.WinFsp -e' or use --fs-mode copy-private)"
        return
    }

    $installed = $false
    if ($WinFspMethod -eq "auto" -or $WinFspMethod -eq "winget") {
        try {
            Install-WinFspViaWinget
            $installed = [bool](Get-WinFspDllPath)
        } catch {
            Write-Log "winget install did not complete ($($_.Exception.Message))"
            if ($WinFspMethod -eq "winget") { throw }
        }
    }

    if (-not $installed -and ($WinFspMethod -eq "auto" -or $WinFspMethod -eq "msi")) {
        Install-WinFspViaMsi
        $installed = [bool](Get-WinFspDllPath)
    }

    $dll = Get-WinFspDllPath
    if (-not $dll) {
        throw "WinFsp installation did not complete. Download and install it manually from $WinFspDownloadUrl"
    }
    Write-Log "WinFsp installed successfully ($dll); ready to use without rebooting"
}

function Install-DeltaboxCli {
    if (-not (Get-Command npm -ErrorAction SilentlyContinue)) {
        throw "npm is required to install deltabox-lite on Windows. Install Node.js 18+ from https://nodejs.org/ or download the Windows binary from https://github.com/delta-box/deltabox-lite/releases"
    }
    $pkg = if ($Version) { "deltabox-lite@$Version" } else { "deltabox-lite" }
    Write-Log "installing $pkg via npm..."
    $env:DELTABOX_SKIP_WINFSP_CHECK = "1"
    & npm install --global $pkg
    if ($LASTEXITCODE -ne 0) {
        throw "npm install --global $pkg failed with exit code $LASTEXITCODE"
    }
    & deltabox --version
}

Ensure-WinFsp
if (-not $SkipCli) {
    Install-DeltaboxCli
}
Write-Log "done"
