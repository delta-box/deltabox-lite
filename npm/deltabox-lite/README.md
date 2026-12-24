# deltabox-lite

This package installs the native `deltabox` runtime for supported Linux, macOS,
and Windows systems. Windows requires WinFsp. The matching optional platform
package carries the binary and
the Node-API addon; `bin/deltabox.js` is a thin launcher that executes that
binary in place, so `npm install --global deltabox-lite` puts a `deltabox`
command on the PATH. No prestarted service is installed.

```js
const { binaryPath, loadNative } = require('deltabox-lite')
const { NativeDeltabox } = loadNative()
const runtime = new NativeDeltabox(process.cwd(), binaryPath(), {
  fsMode: 'cbcow-through',
  isolation: 'deltabox',
})
```

Native methods return promises backed by the addon's Tokio blocking runtime.
The coordinator and active filesystem state stay resident in the Node process;
storage mode and command isolation are fixed at construction. The default
`cbcow-through` + `deltabox` pair runs commands under the session's own sandbox
and deny set, which is why `isolation: 'none'` has to be asked for by name:
those commands share the Node process ambient environment instead. File reads
and writes use `Buffer`, while session, checkpoint, diff, commit, abort, and
review calls return protocol-shaped typed objects. Every session record names
its `isolation` profile and the resolved `isolation_provider` (`sandlock`,
`seatbelt`, or Windows MXC).

## Running commands

`spawn` returns a handle shaped like Node's `ChildProcess`, with real
`stdout`/`stderr` streams you can read while the command runs:

```js
const { spawn, exec } = require('deltabox-lite')

const child = spawn(runtime, sessionId, { argv: ['hvigorw', 'assembleHap'] })
child.stdout.on('data', (chunk) => process.stdout.write(chunk))
child.stderr.on('data', (chunk) => process.stderr.write(chunk))
const result = await child.result // exit_code, background_terminated, ...
```

- The command runs exactly as `exec` would: same session lock, sandbox,
  journaling and review tracking. Only its output goes to the streams instead
  of the result.
- The streams have backpressure: a reader that falls behind slows the command
  down instead of buffering its output in memory. Read both streams, or await
  `result`, which drains any stream nobody is reading.
- `child.kill()` ends the command's whole process tree. Destroying a stream
  makes the command's next write to it fail, as with any closed pipe.
- Events: `exit` (code) when the command has finished, then `close` (code)
  once both streams have closed too.
- When the command's main process exits, anything it left running in the
  background (`cmd &`) is stopped, so it cannot hold the streams open or
  outlive the command. `result.background_terminated` reports how many.
- Works under Node and Bun.

`exec` runs a command to completion and returns its buffered output. It takes
an options object, and an `AbortSignal` ends the command's process tree:

```js
const result = await exec(runtime, sessionId, {
  argv: ['npm', 'test'],
  env: { CI: '1' },
  signal: AbortSignal.timeout(600_000),
})
```

A command has no time limit: it runs until it exits or the host cancels it.
The native `exec(sessionId, argv, ...)` with an `execId` and
`cancelExec(execId)` remains available.

Linux CB-CoW modes require `/dev/fuse` and `fusermount3` or `fusermount` on the
host. Deltabox otherwise reports the reason and falls back to `copy-private`
unless the requested mode is required.

## Windows WinFsp helper (for plugins and CLI)

Windows CB-CoW modes require [WinFsp](https://winfsp.dev/rel/). Because WinFsp
installs a kernel-mode filesystem driver, installation requires Administrator
privileges (one UAC prompt if the host is not already elevated, followed by a
silent install with no wizard and no reboot).

Plugins and Node hosts can detect and install WinFsp programmatically:

```js
const { checkWinFsp, installWinFsp, isWinFspMissingError } = require('deltabox-lite')

const status = checkWinFsp()
if (status.required && !status.installed) {
  const result = await installWinFsp({
    onProgress: ({ message }) => console.log(message),
  })
  if (!result.installed) {
    throw new Error(`Please install WinFsp from ${status.downloadUrl}`)
  }
}
```

When `startSession()` fails on Windows because WinFsp is absent,
`isWinFspMissingError(err)` returns `true` so plugins can prompt the user to
install WinFsp or switch to `copy-private`. During `npm install`, the package's
non-failing `postinstall` script automatically attempts to install WinFsp on
Windows when missing (skipped in CI or when `DELTABOX_SKIP_WINFSP_INSTALL=1` is
set; set `DELTABOX_SKIP_WINFSP_CHECK=1` to silence the check completely). If a
package manager such as `pnpm` skips lifecycle scripts, plugins can fall back
to `checkWinFsp()` / `installWinFsp()` at runtime.

See the [deltabox-lite repository](https://github.com/delta-box/deltabox-lite)
for usage and policy documentation.
