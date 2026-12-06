# Changelog

All notable changes to this project are documented in this file. The format
follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the
project uses [Semantic Versioning](https://semver.org/).

Each release is cut with `node scripts/release.mjs <version>`, which moves the
Unreleased section below into the new version's section.

## [Unreleased]

### Added

- `deltabox_core::capabilities::PlatformCapabilities`: one table of what each
  `(os, fs_mode, execution_mode)` genuinely cannot do, used by preflight
  checks, `degraded_protections` and the conformance tests.
- A cross-platform conformance suite (`tests/conformance.rs`) that runs the
  same scenarios in every filesystem mode on Linux, macOS and Windows: file
  transactions, real-sleep cancellation, live streaming and `pid`, background
  cleanup, per-exec read grants, and git/Node workflows.

### Fixed

- Windows: aborting a `cbcow-through` session failed with "os error 2" once
  one file had been replaced by a rename twice, which is how editors save and
  how git writes its index; the session could then be neither used nor
  stopped (#87).
- Windows: aborting, committing or stopping a `cbcow-through` session no
  longer fails for good after the host deleted or moved away a file the
  session had changed. That file is left out; everything else is restored.
- Windows: abort restored a deleted or renamed file under the upper-case
  name WinFsp reports, `diff` showed such names, and `diff` listed the
  directory of a deleted file as changed (#88).
- Windows: an empty directory of the session view could not be listed (`dir`
  answered "File Not Found", Node `ENOENT`, git "could not open directory").
  Directories of the view now list `.` and `..`, like those of a disk volume
  (#89).
- Windows: committing, diffing or aborting a `cbcow-through` session after
  git ran in it failed with "Access is denied". Git creates its objects
  read-only and writes them through the creating handle; undoing those writes
  cleared the read-only attribute only in strict durability mode.
- Windows: PowerShell commands no longer write a
  `Microsoft\Windows\PowerShell\ModuleAnalysisCache` into the project; the
  cache lives in the session's scratch directory.
- Windows: a filesystem grant given as a canonical `\\?\C:\...` path is no
  longer rejected as a wildcard.

- Windows `cbcow-through` and `cbcow-private` commands now run in the caller
  process, like on Linux and macOS: `spawn()` streams their stdout/stderr live,
  reports a real `pid`, and a cancel ends the command in-process. The WinFsp
  helper only serves the view and the transaction boundaries around a command.
- Windows `spawn()` reports the sandboxed command's `pid` in every mode,
  `copy-private` included.
- `fs.read` of a missing file in a `copy-private` session (Linux, macOS and
  Windows) now fails with "not found", like the CB-CoW modes, instead of
  returning empty content.
- Every filesystem engine (Linux FUSE, macOS APFS, Windows WinFsp and
  copy-private) checks view paths with one `Policy::check_view_path`: paths
  escaping the view and the project's `.deltabox` are refused the same way,
  deny rules match case-insensitively on macOS as on Windows, and a path
  under a denied directory is denied on every platform (a `dir/name` pattern
  used to miss its children on Linux and macOS). Windows no longer reserves a
  nested `.deltabox` directory, matching Linux and macOS.
- Platform limitations are checked from `PlatformCapabilities` before any
  backend starts a session, with one message shape, for example "Windows
  cbcow-through sessions do not support strict durability". A macOS
  `group_commit_ms` request now fails as `unsupported` like on Windows,
  instead of `invalid durability`. Windows `degraded_protections` comes from
  the same table.
- `deltabox_core::prepared_exec::PreparedExec` plans every command the same
  way on every platform (trusted-mode grant refusal, execution profile,
  network approvals, filesystem grants, backing-project deniability);
  `PathMapper::map_request` maps argv, cwd and environment into the view.
  The Linux, macOS, copy-private and Windows managers use them instead of
  their own copies.
- Platform modules follow one naming scheme: the Windows sandbox is
  `backend::windows_mxc::MxcBackend` (next to `backend::linux_sandlock` and
  `backend::macos_seatbelt`), and the Linux CB-CoW manager is `linux_cbcow`
  (next to `macos_cbcow` and `windows_cbcow`). The old paths
  `deltabox_core::cbcow` and `deltabox_core::windows::sandbox` remain as
  hidden aliases. Wire values (`isolation_provider`, `state_provider`) are
  unchanged.

## [0.5.0] - 2026-11-21

### Added

- Streaming `spawn(deltabox, sessionId, options)` with a Node `ChildProcess`-style
  handle (`stdout`/`stderr` Readable streams with backpressure on Node and Bun,
  `exit`/`close` events, `pid`, `kill()`, and `result`), plus an options-object
  `exec(deltabox, sessionId, options)` wrapper supporting `AbortSignal`.
- `ExecResult.background_terminated` reporting how many lingering background
  processes in the command's process group were stopped when the main command
  exited.

### Changed

- Sandboxed commands on macOS and Linux now run directly in the caller process,
  removing the persistent in-sandbox worker and command-helper IPC layers.
- Lingering descendants in a command's process group (or Windows job object) are
  now terminated on command exit (`SIGTERM`, 500 ms grace, then `SIGKILL`) so
  background children like `cmd &` cannot hang output streams or outlive the
  command's review scope.

## [0.4.4] - 2026-11-20

### Added

- Node clients can call `sync(sessionId)` to reconcile sibling publications in private sessions.

- `deltabox session list` (`SessionCoordinator::list_sessions`) with
  `--status running|orphaned|stopped` and `--json` output, plus `orphaned` on
  `SessionInfo` (`session status`) so dead attached owners are visible without
  recovering state or starting helpers.

## [0.4.3] - 2026-11-18

### Added

- Node clients can call `removeStopped(sessionId)` to reclaim the state and history of a stopped session.

## [0.4.2] - 2026-11-12

### Fixed

- Write grants (`fs_write_allow`) can create files. A write grant is now a
  directory tree: an existing directory is granted as is, and an existing file
  or a new path grants its directory, which is created (with missing parents)
  after every grant in the request is accepted. Before, a grant on a new file
  did nothing on Linux, and grants on single files broke atomic writes and
  renames on every platform.
- Write grants on the root, a top-level directory or the home directory itself
  are rejected as too broad.
- Documented a Windows limit: PSEC grants write access without DELETE, so
  under a write grant files can be created and overwritten but not deleted,
  renamed or moved.
- macOS: `/etc`, `/var` and `/tmp` (aliases into `/private`) are refused as
  top-level directories for write grants.

## [0.4.1] - 2026-11-11

### Changed

- `filesystem.allow_approval` now defaults to `true`, so execution-scoped
  filesystem grants work without a policy file. Set it to `false` to reject
  every grant. The caller still decides which paths to request; grants keep
  their exact-path, deny-pattern and no-persistence rules.

## [0.4.0] - 2026-11-11

### Added

- Execution-scoped filesystem grants: `fs_read_allow` (read and execute) and
  `fs_write_allow` (read, write, execute) on `session.exec`, `--fs-read-allow` /
  `--fs-write-allow` on `deltabox exec`, and `fsReadAllow` / `fsWriteAllow` in
  the Node binding. Exact absolute paths only, opt-in with
  `filesystem.allow_approval = true`, never persisted. Same semantics on Linux
  (Sandlock), macOS (Seatbelt) and Windows (MXC PSEC: rx grants become
  `readonly_paths`, rwx grants `readwrite_paths`), covered by end-to-end tests
  on each platform. Grants are symlink-resolved and rejected when they match a
  deny pattern, including Windows spellings such as `C:\Users\me\.SSH`. Writes
  under an rwx grant are outside the workspace and cannot be rolled back.

## [0.3.0] - 2026-11-10

### Added

- Session ownership for embedded hosts. Sessions started through the Node
  addon (`CoordinatorOptions::attach_sessions`) are now *attached*: the host
  process holds an OS lock (`owner.lock`) for the session's life, and the
  kernel releases it however the process dies, including on SIGKILL. CLI
  sessions stay *detached* and behave as before.
- Node API: `adoptSession(sessionId)` takes over a session whose owner died
  and keeps its pending changes, so the user can commit or abort them later.
  `orphanedSessions()` lists those sessions. The Rust equivalents are
  `SessionCoordinator::adopt` and `orphaned_sessions`.

### Fixed

- A through session whose host was killed (SIGKILL, crash, OOM) no longer
  holds the project lease indistinguishably from a live one. Admission now
  reports `session orphaned: <id> lost its owner process; adopt it ...`
  instead of `session busy ... stop or recover it first`. The orphan keeps
  its lease and its changes until it is adopted and stopped; it is never
  reclaimed or rolled back implicitly. This covers Linux, macOS and Windows.

## [0.2.0] - 2026-11-06

### Added

- Node API: `NativeDeltabox.exec(..., execId)` takes an optional trailing id,
  and the new `cancelExec(execId)` ends that command's whole process tree
  (it returns whether such an execution was running). A cancel that arrives
  before the command has started is not lost. Sandboxed commands reject with
  `command cancelled`; unsandboxed ones resolve with a non-zero result. Hosts
  that want a deadline or an abort button should use this; see the typings.
- `deltabox_core::cancel`: embedders can open a `cancel::scope()` on the thread
  that runs a command and call `CancelHandle::cancel()` from another thread.

### Changed

- A command's lifetime is now bound to the request that started it, and
  Deltabox no longer limits how long a command may run. The hard-coded
  10-minute (`600s`) limit is gone from the Linux, macOS, Windows (MXC) and
  trusted backends, and the command-helper client no longer gives up after
  615 s. A command runs until it exits or its request goes away. Callers that
  relied on the limit as a safety net must enforce their own deadline by
  cancelling.
- Ctrl-C, a closed terminal, `kill`, or a crashed host on `deltabox exec` or
  `run` now ends the command and its children instead of orphaning them. In
  helper-routed modes (for example Linux `cbcow-through`) the command-helper
  watches the client connection, kills the command's process group on hangup,
  waits for it to die, releases the operation lock, and retires the warm
  runtime. In in-process modes the CLI turns SIGINT, SIGTERM and SIGHUP into
  a cancel (a second signal exits immediately). On Linux the worker's
  parent-death signal is now SIGTERM, so a SIGKILLed CLI also takes its
  command down. On macOS, which has no parent-death signal, a SIGKILLed CLI in
  an in-process mode can still orphan its command. Descendants that move
  themselves into a new session or process group (`setsid`, daemonizing) are
  not reached.
- Windows: the MXC sandbox runs without a script timeout and a cancel ends
  its job object; unsandboxed commands run in a kill-on-close job object.
- The aarch64 macOS CI and prebuild jobs now run on `macos-15`; GitHub no
  longer accepts the `macos-14` configuration for this repository.

### Removed

- The `session command timed out` error for running commands, and the
  `wait-timeout` dependency.

## [0.1.5] - 2026-10-30

### Fixed

- Start macOS native sessions on large projects in a fraction of the time. On
  a 76,741-entry, 4.7 GB project, `session start` went from 43 s to under 4 s
  in through mode and from 85 s to under 8 s in private mode (Apple M4, macOS
  26.5.1). The accepted base and private `LIVE` tree are cloned with one APFS
  `clonefile` call per top-level entry, then checked against a scan of the
  project and repaired where the clone differs, instead of being cloned and
  re-stamped one entry at a time (#34).

## [0.1.4] - 2026-10-21

### Changed

- Publish the Windows x64 runtime as `deltabox-lite-windows-x64`, retaining
  npm's `win32` platform selector. Runtime 0.1.3 publication was incomplete
  because npm rejected the previous new Windows package name.

## [0.1.3] - 2026-10-21

### Added

- Windows x64 CLI and Node addon prebuilds, npm installation, and release CI.
- Windows MXC `copy-private` sessions without WinFsp, with private changes,
  commit/abort, and interrupted-operation recovery.
- Windows MXC network deny/allowlist enforcement and execution-scoped proxy
  approvals, including hostname and loopback destination handling.
- WinFsp CB-CoW support for trusted embedded commands used by Pi's default
  native transport.

### Fixed

- Retry Windows stopped-session cleanup while WinFsp releases its view.

## [0.1.2] - 2026-10-20

### Added

- Execution-scoped network approvals that restrict destination hosts and ports
  and expire when the command finishes.
- Environment checks and updated installation guidance for the CLI and plugins.

### Fixed

- Detect same-size file changes with unchanged timestamps during Linux
  incremental snapshot copies.
- Reject rooted and drive-prefixed paths in worker file writes.

## [0.1.1] - 2026-10-14

### Fixed

- Allow sandboxed `read-write` execution in macOS `cbcow-through` sessions
  while protecting rollback baselines, metadata, tokens, and helper endpoints.
- Describe working-directory conflicts accurately when an isolated workspace
  overlaps its denied backing project. Linux FUSE isolation is unchanged.

## [0.1.0] - 2026-10-14

### Added

- Prebuilt release tarballs (`deltabox-<version>-<target>.tar.gz`) with
  `.sha256` sidecars for manual installs.
- A Homebrew formula (`brew install ddnirvana/tap/deltabox`) kept current by
  `scripts/update-homebrew-formula.mjs`.
- `scripts/install.sh`, a one-line installer for macOS and Linux.
- `scripts/release.mjs`, which cuts a release by bumping every version site in
  lockstep, rolling this changelog, and tagging.
- `bin/deltabox.js`, a launcher in the `deltabox-lite` npm wrapper that puts
  the `deltabox` command on the PATH after a global install.
- `RELEASING.md`, documenting the release pipeline for maintainers.

### Changed

- The prebuilds workflow now runs on tag pushes, publishes from a single
  restartable job, and publishes the GitHub release only after every platform
  succeeds.

### Fixed

- The macOS embedded fast path failed to compile after the publish-lock merge
  (`deltabox-core`).
- `npm install --global deltabox-lite` did not expose the `deltabox` command.
