#!/usr/bin/env node
"use strict";

// Post-install check for Windows WinFsp.
// Never fails `npm install`: prints actionable setup guidance if WinFsp is
// missing on Windows, or auto-installs silently when DELTABOX_AUTO_INSTALL_WINFSP=1.

if (process.platform !== "win32" || process.env.DELTABOX_SKIP_WINFSP_CHECK === "1") {
  process.exit(0);
}

const { checkWinFsp, formatWinFspGuidance, installWinFsp } = require("../winfsp.cjs");

async function main() {
  const status = checkWinFsp();
  if (status.installed) return;

  if (process.env.DELTABOX_AUTO_INSTALL_WINFSP === "1") {
    process.stderr.write("deltabox-lite: DELTABOX_AUTO_INSTALL_WINFSP=1 is set; installing WinFsp...\n");
    const result = await installWinFsp({
      onProgress: ({ message }) => process.stderr.write(`deltabox-lite: ${message}\n`),
    });
    if (result.installed) {
      process.stderr.write(
        `deltabox-lite: WinFsp installed (${result.dllPath || result.installDir}).\n`,
      );
      return;
    }
    process.stderr.write(
      `deltabox-lite: automatic WinFsp installation did not complete (${result.error || "unknown error"}).\n`,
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
