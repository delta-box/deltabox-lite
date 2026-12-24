"use strict";

const { execFileSync, spawn } = require("node:child_process");
const crypto = require("node:crypto");
const fs = require("node:fs");
const https = require("node:https");
const os = require("node:os");
const path = require("node:path");

const WINFSP_RELEASE = Object.freeze({
  version: "2.2.26323",
  releaseTag: "v2.2",
  msiUrl: "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi",
  msiSha256: "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19",
  downloadUrl: "https://winfsp.dev/rel/",
  wingetId: "WinFsp.WinFsp",
  wingetCommand:
    "winget install --id WinFsp.WinFsp --exact --silent --accept-package-agreements --accept-source-agreements",
});

function dllNameForArch(arch) {
  if (arch === "arm64") return "winfsp-a64.dll";
  if (arch === "ia32") return "winfsp-x86.dll";
  return "winfsp-x64.dll";
}

function queryInstallDirFromRegistry() {
  const keys = [
    "HKLM\\SOFTWARE\\WOW6432Node\\WinFsp",
    "HKLM\\SOFTWARE\\WinFsp",
  ];
  for (const key of keys) {
    try {
      const output = execFileSync("reg.exe", ["query", key, "/v", "InstallDir"], {
        encoding: "utf8",
        stdio: ["ignore", "pipe", "ignore"],
        windowsHide: true,
        timeout: 5000,
      });
      const match = output.match(/InstallDir\s+REG_\w+\s+(.+)/i);
      if (match && match[1]) {
        const dir = match[1].trim();
        if (dir) return dir;
      }
    } catch {
      // Try next registry view.
    }
  }
  return null;
}

/**
 * Check whether WinFsp is installed on the current host.
 * Safe and fast to call on all platforms (returns `required: false` outside Windows).
 */
function checkWinFsp(options = {}) {
  const platform = options._platform ?? process.platform;
  const arch = options._arch ?? process.arch;
  const base = {
    platform,
    required: platform === "win32",
    installed: false,
    installDir: null,
    dllPath: null,
    reason: null,
    downloadUrl: WINFSP_RELEASE.downloadUrl,
    wingetCommand: WINFSP_RELEASE.wingetCommand,
  };

  if (platform !== "win32") {
    return base;
  }

  const existsSync = options._existsSync ?? fs.existsSync;
  const queryRegistry = options._queryRegistry ?? queryInstallDirFromRegistry;
  const joinPath = options._pathJoin ?? path.win32.join;
  const dllName = dllNameForArch(arch);

  const candidates = [];
  const regDir = queryRegistry();
  if (regDir) candidates.push(regDir);

  const env = options._env ?? process.env;
  for (const baseDir of [env["ProgramFiles(x86)"], env.ProgramFiles]) {
    if (baseDir) {
      const fallbackDir = joinPath(baseDir, "WinFsp");
      if (!candidates.includes(fallbackDir)) candidates.push(fallbackDir);
    }
  }

  for (const dir of candidates) {
    const dllPath = joinPath(dir, "bin", dllName);
    if (existsSync(dllPath)) {
      return {
        ...base,
        installed: true,
        installDir: dir,
        dllPath,
        reason: null,
      };
    }
  }

  return {
    ...base,
    installed: false,
    installDir: regDir,
    dllPath: regDir ? joinPath(regDir, "bin", dllName) : null,
    reason: regDir
      ? `WinFsp runtime DLL (${dllName}) not found under ${regDir}`
      : "HKLM\\SOFTWARE\\WinFsp\\InstallDir registry value not found",
  };
}

/**
 * Returns true if an error (for example from `startSession()`) indicates that
 * WinFsp is missing on Windows. Useful for plugins to trigger a guided install UI.
 */
function isWinFspMissingError(error) {
  if (!error) return false;
  const text = typeof error === "string" ? error : String(error.message || error);
  return (
    /WinFsp is not installed/i.test(text) ||
    /WinFsp runtime DLL not found/i.test(text) ||
    /WinFsp mount failed \(NTSTATUS 0xc0000034\)/i.test(text) ||
    /WinFsp mount failed \(NTSTATUS 0xc0000135\)/i.test(text) ||
    /HKLM\\SOFTWARE\\WinFsp\\InstallDir/i.test(text)
  );
}

function isTruthyEnv(value) {
  if (!value) return false;
  const normalized = String(value).trim().toLowerCase();
  return normalized !== "" && normalized !== "0" && normalized !== "false";
}

function isCiEnvironment(env = process.env) {
  return (
    isTruthyEnv(env.CI) ||
    isTruthyEnv(env.GITHUB_ACTIONS) ||
    isTruthyEnv(env.CONTINUOUS_INTEGRATION) ||
    isTruthyEnv(env.BUILDKITE) ||
    isTruthyEnv(env.TF_BUILD) ||
    isTruthyEnv(env.JENKINS_URL)
  );
}

/**
 * Decide whether `npm` postinstall should attempt automatic WinFsp installation
 * on Windows. Enabled by default for interactive installs, disabled in CI or
 * when `DELTABOX_SKIP_WINFSP_INSTALL=1` is set.
 */
function shouldAutoInstallInPostinstall(env = process.env) {
  if (isTruthyEnv(env.DELTABOX_SKIP_WINFSP_CHECK)) return false;
  if (isTruthyEnv(env.DELTABOX_SKIP_WINFSP_INSTALL)) return false;
  if (isTruthyEnv(env.DELTABOX_AUTO_INSTALL_WINFSP)) return true;
  if (isCiEnvironment(env)) return false;
  return true;
}

/**
 * Format human-readable installation guidance for CLI logs or plugin banners.
 */
function formatWinFspGuidance(status = checkWinFsp()) {
  if (!status.required || status.installed) return "";
  return [
    "deltabox-lite: WinFsp is not installed (required for Windows CB-CoW sessions).",
    `  Install via winget: ${status.wingetCommand}`,
    `  Or download MSI:    ${status.downloadUrl}`,
    "  Or use copy-private mode (--fs-mode copy-private) without WinFsp.",
  ].join("\n");
}

function runCommand(command, args, { timeoutMs = 300_000 } = {}) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, {
      stdio: ["ignore", "pipe", "pipe"],
      windowsHide: true,
    });
    let stdout = "";
    let stderr = "";
    let settled = false;
    const timer =
      timeoutMs > 0
        ? setTimeout(() => {
            if (!settled) {
              settled = true;
              try {
                child.kill();
              } catch {
                // Ignore kill errors on already-exited child.
              }
              reject(new Error(`${command} timed out after ${timeoutMs}ms`));
            }
          }, timeoutMs)
        : null;

    child.stdout.on("data", (chunk) => {
      stdout += chunk.toString("utf8");
    });
    child.stderr.on("data", (chunk) => {
      stderr += chunk.toString("utf8");
    });
    child.on("error", (err) => {
      if (timer) clearTimeout(timer);
      if (!settled) {
        settled = true;
        reject(err);
      }
    });
    child.on("close", (code) => {
      if (timer) clearTimeout(timer);
      if (!settled) {
        settled = true;
        resolve({ code: code ?? 1, stdout, stderr });
      }
    });
  });
}

function downloadFileWithSha256(url, destPath, expectedSha256, maxRedirects = 5) {
  return new Promise((resolve, reject) => {
    const request = (targetUrl, remaining) => {
      if (!targetUrl.startsWith("https://")) {
        reject(new Error(`Refusing non-HTTPS download URL: ${targetUrl}`));
        return;
      }
      https
        .get(targetUrl, { headers: { "User-Agent": "deltabox-lite" } }, (res) => {
          if (
            res.statusCode &&
            res.statusCode >= 300 &&
            res.statusCode < 400 &&
            res.headers.location
          ) {
            res.resume();
            if (remaining <= 0) {
              reject(new Error("Too many redirects downloading WinFsp MSI"));
              return;
            }
            const nextUrl = new URL(res.headers.location, targetUrl).toString();
            request(nextUrl, remaining - 1);
            return;
          }
          if (res.statusCode !== 200) {
            res.resume();
            reject(new Error(`Download failed with HTTP ${res.statusCode}`));
            return;
          }
          const hash = crypto.createHash("sha256");
          const out = fs.createWriteStream(destPath);
          res.on("data", (chunk) => hash.update(chunk));
          res.pipe(out);
          out.on("finish", () => {
            out.close(() => {
              const actual = hash.digest("hex").toLowerCase();
              if (expectedSha256 && actual !== expectedSha256.toLowerCase()) {
                try {
                  fs.unlinkSync(destPath);
                } catch {
                  // Best-effort cleanup.
                }
                reject(
                  new Error(
                    `WinFsp MSI SHA-256 mismatch: expected ${expectedSha256}, got ${actual}`,
                  ),
                );
                return;
              }
              resolve(actual);
            });
          });
          out.on("error", (err) => {
            try {
              fs.unlinkSync(destPath);
            } catch {
              // Best-effort cleanup.
            }
            reject(err);
          });
        })
        .on("error", reject);
    };
    request(url, maxRedirects);
  });
}

async function installViaWinget(timeoutMs) {
  const res = await runCommand(
    "winget",
    [
      "install",
      "--id",
      WINFSP_RELEASE.wingetId,
      "--exact",
      "--silent",
      "--accept-package-agreements",
      "--accept-source-agreements",
    ],
    { timeoutMs },
  );
  if (res.code !== 0) {
    const detail = (res.stderr || res.stdout).trim();
    throw new Error(detail ? `winget failed (${res.code}): ${detail}` : `winget exited with ${res.code}`);
  }
}

async function installViaMsi(timeoutMs, emit) {
  const msiPath = path.join(
    os.tmpdir(),
    `winfsp-${WINFSP_RELEASE.version}-${process.pid}-${Date.now()}.msi`,
  );
  try {
    emit("download", `Downloading WinFsp ${WINFSP_RELEASE.version} MSI...`);
    await downloadFileWithSha256(
      WINFSP_RELEASE.msiUrl,
      msiPath,
      WINFSP_RELEASE.msiSha256,
    );
    emit("install", "Installing WinFsp silently (approve the UAC prompt if shown)...");
    const escapedPath = msiPath.replace(/'/g, "''");
    const psScript = [
      "$ErrorActionPreference = 'Stop'",
      `$msi = '${escapedPath}'`,
      "$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)",
      "if ($isAdmin) {",
      "  $p = Start-Process -FilePath 'msiexec.exe' -Wait -PassThru -NoNewWindow -ArgumentList @('/i', $msi, '/qn', '/norestart')",
      "} else {",
      "  $p = Start-Process -FilePath 'msiexec.exe' -Verb RunAs -Wait -PassThru -ArgumentList @('/i', $msi, '/qn', '/norestart')",
      "}",
      "if ($p.ExitCode -ne 0 -and $p.ExitCode -ne 3010) { throw ('msiexec exited with code ' + $p.ExitCode) }",
    ].join("; ");
    const res = await runCommand(
      "powershell.exe",
      ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", psScript],
      { timeoutMs },
    );
    if (res.code !== 0) {
      const detail = (res.stderr || res.stdout).trim();
      throw new Error(detail ? `MSI install failed: ${detail}` : `MSI install exited with ${res.code}`);
    }
  } finally {
    try {
      if (fs.existsSync(msiPath)) fs.unlinkSync(msiPath);
    } catch {
      // Best-effort cleanup.
    }
  }
}

/**
 * Programmatically install WinFsp on Windows (for CLI or plugins).
 * Runs silently when already elevated; otherwise triggers a single Windows UAC
 * prompt and runs `msiexec /qn /norestart` or `winget --silent` with no wizard.
 */
async function installWinFsp(options = {}) {
  const method = options.method ?? "auto";
  const force = Boolean(options.force);
  const timeoutMs = options.timeoutMs ?? 300_000;
  const emit = (stage, message) => {
    if (typeof options.onProgress === "function") {
      try {
        options.onProgress({ stage, message });
      } catch {
        // Ignore observer errors.
      }
    }
  };

  const initial = checkWinFsp(options);
  if (!initial.required) {
    return {
      ...initial,
      alreadyInstalled: false,
      method: null,
      error: null,
    };
  }
  if (initial.installed && !force) {
    return {
      ...initial,
      alreadyInstalled: true,
      method: "existing",
      error: null,
    };
  }

  let usedMethod = null;
  let lastError = null;

  if (method === "auto" || method === "winget") {
    emit("winget", "Installing WinFsp via winget (approve the UAC prompt if shown)...");
    try {
      await installViaWinget(timeoutMs);
      usedMethod = "winget";
    } catch (err) {
      lastError = err instanceof Error ? err.message : String(err);
      if (method === "winget") {
        const after = checkWinFsp(options);
        return {
          ...after,
          alreadyInstalled: false,
          method: after.installed ? "winget" : null,
          error: after.installed ? null : lastError,
        };
      }
      emit("fallback", `winget unavailable (${lastError}); falling back to verified MSI...`);
    }
  }

  let after = checkWinFsp(options);
  if ((!after.installed || force) && (method === "auto" || method === "msi")) {
    if (!usedMethod || !after.installed) {
      try {
        await installViaMsi(timeoutMs, emit);
        usedMethod = "msi";
      } catch (err) {
        lastError = err instanceof Error ? err.message : String(err);
      }
      after = checkWinFsp(options);
    }
  }

  emit(
    after.installed ? "done" : "error",
    after.installed
      ? `WinFsp installed (${after.dllPath || after.installDir}).`
      : `WinFsp installation failed: ${lastError || after.reason || "unknown error"}`,
  );

  return {
    ...after,
    alreadyInstalled: false,
    method: after.installed ? usedMethod : null,
    error: after.installed ? null : lastError || after.reason,
  };
}

module.exports = {
  WINFSP_RELEASE,
  checkWinFsp,
  isWinFspMissingError,
  formatWinFspGuidance,
  installWinFsp,
  shouldAutoInstallInPostinstall,
};
