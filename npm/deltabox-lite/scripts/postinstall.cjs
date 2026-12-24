#!/usr/bin/env node
"use strict";

// Post-install hook for Windows WinFsp.
// On Windows, if WinFsp is missing, automatically attempts silent installation
// via winget or the SHA-256-verified official MSI (one UAC prompt if not
// elevated, zero wizard screens, no reboot). Skips auto-install in CI or when
// DELTABOX_SKIP_WINFSP_INSTALL=1 is set, and never fails `npm install`.

if (process.platform !== "win32" || process.env.DELTABOX_SKIP_WINFSP_CHECK === "1") {
  process.exit(0);
}

const {
  checkWinFsp,
  formatWinFspGuidance,
  installWinFsp,
  shouldAutoInstallInPostinstall,
} = require("../winfsp.cjs");

async function main() {
  const status = checkWinFsp();
  if (status.installed) return;

  if (shouldAutoInstallInPostinstall(process.env)) {
    process.stderr.write(
      "deltabox-lite: WinFsp not found; installing WinFsp automatically (approve the UAC prompt if shown)...\n",
    );
    const result = await installWinFsp({
      onProgress: ({ stage, message }) => {
        if (stage !== "done" && stage !== "error") {
          process.stderr.write(`deltabox-lite: ${message}\n`);
        }
      },
    });
    if (result.installed) {
      process.stderr.write(
        `deltabox-lite: WinFsp installed (${result.dllPath || result.installDir}); ready to use without rebooting.\n`,
      );
      return;
    }
    process.stderr.write(
      `deltabox-lite: automatic WinFsp installation did not complete (${result.error || "cancelled or unavailable"}).\n`,
    );
  }

  const guidance = formatWinFspGuidance(status);
  if (guidance) {
    process.stderr.write(`\n${guidance}\n\n`);
  }
}

main().catch((err) => {
  process.stderr.write(
    `deltabox-lite: WinFsp postinstall check skipped (${err && err.message ? err.message : err}).\n`,
  );
  process.exit(0);
});
