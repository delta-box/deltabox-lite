import test from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";

const require = createRequire(import.meta.url);
const {
  WINFSP_RELEASE,
  checkWinFsp,
  isWinFspMissingError,
  formatWinFspGuidance,
  installWinFsp,
} = require("../index.cjs");
const { shouldAutoInstallInPostinstall } = require("../winfsp.cjs");

test("checkWinFsp reports not required on non-Windows platforms", () => {
  const status = checkWinFsp({ _platform: "darwin" });
  assert.equal(status.platform, "darwin");
  assert.equal(status.required, false);
  assert.equal(status.installed, false);
  assert.equal(status.installDir, null);
  assert.equal(status.dllPath, null);
  assert.equal(formatWinFspGuidance(status), "");
});

test("checkWinFsp detects installed WinFsp from registry on Windows", () => {
  const status = checkWinFsp({
    _platform: "win32",
    _arch: "x64",
    _queryRegistry: () => "C:\\Program Files (x86)\\WinFsp\\",
    _existsSync: (p) => p === "C:\\Program Files (x86)\\WinFsp\\bin\\winfsp-x64.dll",
    _env: {},
  });
  assert.equal(status.required, true);
  assert.equal(status.installed, true);
  assert.equal(status.dllPath, "C:\\Program Files (x86)\\WinFsp\\bin\\winfsp-x64.dll");
  assert.equal(formatWinFspGuidance(status), "");
});

test("checkWinFsp falls back to Program Files when registry query is empty", () => {
  const status = checkWinFsp({
    _platform: "win32",
    _arch: "arm64",
    _queryRegistry: () => null,
    _existsSync: (p) => p === "C:\\Program Files (x86)\\WinFsp\\bin\\winfsp-a64.dll",
    _env: { "ProgramFiles(x86)": "C:\\Program Files (x86)" },
  });
  assert.equal(status.installed, true);
  assert.equal(status.dllPath, "C:\\Program Files (x86)\\WinFsp\\bin\\winfsp-a64.dll");
});

test("checkWinFsp reports missing WinFsp and formats actionable guidance", () => {
  const status = checkWinFsp({
    _platform: "win32",
    _arch: "x64",
    _queryRegistry: () => null,
    _existsSync: () => false,
    _env: { "ProgramFiles(x86)": "C:\\Program Files (x86)" },
  });
  assert.equal(status.required, true);
  assert.equal(status.installed, false);
  assert.match(status.reason, /HKLM\\SOFTWARE\\WinFsp\\InstallDir/);

  const guidance = formatWinFspGuidance(status);
  assert.match(guidance, /winget install --id WinFsp\.WinFsp/);
  assert.match(guidance, /https:\/\/winfsp\.dev\/rel\//);
  assert.match(guidance, /--fs-mode copy-private/);
});

test("shouldAutoInstallInPostinstall enables auto-install by default except in CI or opt-out", () => {
  assert.equal(shouldAutoInstallInPostinstall({}), true);
  assert.equal(shouldAutoInstallInPostinstall({ CI: "true" }), false);
  assert.equal(shouldAutoInstallInPostinstall({ GITHUB_ACTIONS: "true" }), false);
  assert.equal(shouldAutoInstallInPostinstall({ CI: "true", DELTABOX_AUTO_INSTALL_WINFSP: "1" }), true);
  assert.equal(shouldAutoInstallInPostinstall({ DELTABOX_SKIP_WINFSP_INSTALL: "1" }), false);
  assert.equal(shouldAutoInstallInPostinstall({ DELTABOX_SKIP_WINFSP_CHECK: "1" }), false);
});

test("isWinFspMissingError recognizes Core and NTSTATUS missing WinFsp errors", () => {
  assert.equal(isWinFspMissingError(new Error("filesystem unavailable: WinFsp is not installed")), true);
  assert.equal(isWinFspMissingError("WinFsp mount failed (NTSTATUS 0xc0000034)"), true);
  assert.equal(isWinFspMissingError("WinFsp mount failed (NTSTATUS 0xc0000135)"), true);
  assert.equal(isWinFspMissingError("WinFsp runtime DLL not found"), true);
  assert.equal(isWinFspMissingError(new Error("permission denied")), false);
  assert.equal(isWinFspMissingError(null), false);
});

test("installWinFsp is a no-op on non-Windows and when already installed", async () => {
  const nonWin = await installWinFsp({ _platform: "linux" });
  assert.equal(nonWin.required, false);
  assert.equal(nonWin.installed, false);
  assert.equal(nonWin.method, null);

  const already = await installWinFsp({
    _platform: "win32",
    _arch: "x64",
    _queryRegistry: () => "C:\\Program Files (x86)\\WinFsp",
    _existsSync: () => true,
    _env: {},
  });
  assert.equal(already.installed, true);
  assert.equal(already.alreadyInstalled, true);
  assert.equal(already.method, "existing");
  assert.equal(already.error, null);
});

test("WINFSP_RELEASE exposes pinned SHA-256 and HTTPS MSI URL", () => {
  assert.match(WINFSP_RELEASE.msiUrl, /^https:\/\/github\.com\/winfsp\/winfsp\/releases\/download\//);
  assert.match(WINFSP_RELEASE.msiSha256, /^[0-9a-f]{64}$/);
});
