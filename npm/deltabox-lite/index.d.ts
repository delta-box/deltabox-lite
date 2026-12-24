/// <reference types="node" />

import { EventEmitter } from "node:events"
import { Readable } from "node:stream"

export interface NativeEnvironmentEntry {
  key: string
  value: string
}

/**
 * Configuration snapshot for one embedded coordinator, fixed at construction.
 * `fsMode` is the storage mode every session on this coordinator starts in;
 * `isolation` picks how commands run. Neither can be changed later, because the
 * coordinator and its active filesystem state live for the whole process.
 */
export interface NativeDeltaboxOptions {
  stateDir?: string
  runtimeDir?: string
  fsMode?: 'cbcow-through' | 'cbcow-private' | 'copy-private'
  /**
   * `deltabox` keeps the session's own sandbox and deny set. `none` lets
   * commands share the Node process ambient environment, so a host has to name
   * it explicitly; the native transport is the only one that can offer it.
   */
  isolation?: 'deltabox' | 'none'
}

export interface NativeSessionInfo {
  session_id: string
  project: string
  started_at_ms: number
  status: 'running' | 'stopped'
  orphaned: boolean
  checkpoint_count: number
  pending_changes: number
  requested_fs_mode: 'cbcow-through' | 'cbcow-private' | 'copy-private'
  resolved_fs_mode: 'cbcow-through' | 'cbcow-private' | 'copy-private'
  host_visibility: 'immediate' | 'on-commit'
  durability: string
  group_commit_ms?: number
  isolation: 'deltabox' | 'none'
  /** Resolved OS mechanism behind `deltabox` isolation, absent under `none`. */
  isolation_provider: string | null
  state_provider: string | null
  fallback_reason: string | null
  rollback_guarantee: string
  tainted: boolean
  mountpoint?: string
}

export interface NativeExecResult {
  exit_code: number | null
  stdout: string
  stderr: string
  duration_ms: number
  truncated: boolean
  network_denials: Array<{ target: string; reason: string }>
  /**
   * Processes the command left running in its process group (for example
   * `cmd &`) that were stopped when its main process exited, so they could
   * not hold its output open or outlive it. The Windows sandbox stops them
   * too but cannot count them, and reports 0.
   */
  background_terminated: number
}

/** Options for {@link NativeDeltaboxInstance.spawn}: `exec`'s arguments. */
export interface NativeSpawnOptions {
  argv: string[]
  cwd?: string
  environment?: NativeEnvironmentEntry[]
  label?: string
  executionProfile?: NativeExecutionProfile
  networkAllow?: string[]
  fsReadAllow?: string[]
  fsWriteAllow?: string[]
}

/**
 * The native handle of a spawned command. Use it through {@link spawn},
 * which turns its pipes into Node streams.
 */
export interface NativeChild {
  /** The process id, or null until the command has started. */
  readonly pid: number | null
  /**
   * Take ownership of the stdout pipe's read end as a file descriptor (Unix).
   * The caller must close it exactly once. Null once taken, and on Windows.
   */
  takeStdoutFd(): number | null
  takeStderrFd(): number | null
  /** Next stdout chunk, or null at EOF (Windows, where no fd is handed out). */
  readStdout(): Promise<Buffer | null>
  readStderr(): Promise<Buffer | null>
  /**
   * Resolves once the command has finished and the session recorded it. Its
   * stdout/stderr fields are empty: the output went to the pipes.
   */
  wait(): Promise<NativeExecResult>
  /** End the command's whole process tree. */
  kill(): void
}

/**
 * Filesystem breadth for one command. `workspace-write` (the default) keeps
 * writes inside the session workspace; `read-write` additionally reaches the
 * rest of the host filesystem while the workspace stays Deltabox-managed and
 * the backing project stays denied.
 */
export type NativeExecutionProfile = 'workspace-write' | 'read-write'

export interface NativeCheckpointInfo {
  id: string
  label: string | null
  created_at_ms: number
  change_count: number
  committed: boolean
}

export interface NativeActiveReview {
  checkpoint_id: string
  kind: 'task' | 'tool' | 'risky'
  label: string | null
  started_at_ms: number
}

export interface NativeChange {
  path: string
  kind: 'added' | 'modified' | 'deleted'
  old_size: number | null
  new_size: number | null
  is_binary: boolean
  added_lines: number
  removed_lines: number
  text_diff?: string
}

export interface NativeDiffResult {
  from: string | null
  to: string | null
  pending_changes: number
  changes: NativeChange[]
}

export interface NativeMergeResult {
  folded_publications: number
  updated: string[]
  merged: string[]
  conflicts: { path: string; host_kind: NativeChange['kind']; markers_written: boolean }[]
}

export interface NativeCommitResult {
  checkpoint_id: string
  applied: number
  /**
   * How many sibling publications this commit's baseline was fast-forwarded
   * over; absent when zero. When set, the host moved since this session's
   * baseline and the orchestrator should re-verify (build, test) after
   * integration.
   */
  folded_publications?: number
}

export interface NativeAbortResult {
  checkpoint_id: string
  restored: number
}

export interface NativeDeltaboxInstance {
  networkApprovalsVersion(): number
  startSession(
    policy?: string,
    durability?: 'fast' | 'strict',
    groupCommitMs?: number,
    filesystemMode?: 'auto' | 'cbcow-through' | 'cbcow-private' | 'copy-private',
    requireFilesystemMode?: boolean,
  ): Promise<NativeSessionInfo>
  stopSession(sessionId: string): Promise<NativeSessionInfo>
  /** Permanently discard a stopped session, including its checkpoints and journal. */
  removeStopped(sessionId: string): Promise<void>
  /**
   * Take ownership of a session whose owner process died (an orphan). Its
   * pending changes are kept; commit or abort them, then stop the session.
   */
  adoptSession(sessionId: string): Promise<NativeSessionInfo>
  /** Running sessions of this project whose owner process died. */
  orphanedSessions(): Promise<string[]>
  sessionStatus(sessionId: string): Promise<NativeSessionInfo>
  exec(
    sessionId: string,
    argv: string[],
    cwd?: string,
    environment?: NativeEnvironmentEntry[],
    label?: string,
    executionProfile?: NativeExecutionProfile,
    networkAllow?: string[],
    /**
     * Lets the host end this command with {@link cancelExec}. Must be unique
     * among executions that are still running.
     */
    execId?: string,
    /**
     * Exact absolute paths this command may read and execute (rx). Rejected when
     * the session policy sets `filesystem.allow_approval = false`; never persisted.
     */
    fsReadAllow?: string[],
    /**
     * Absolute paths whose directory this command may read, write and execute
     * (rwx): it can create, rename and delete files there. A file or a new path
     * grants its directory, created if missing. Writes outside the workspace
     * cannot be rolled back.
     */
    fsWriteAllow?: string[],
  ): Promise<NativeExecResult>
  /**
   * End the command started by `exec` with this `execId`: its whole process
   * tree is killed. A sandboxed command's `exec` promise then rejects with
   * "command cancelled"; an unsandboxed one resolves with a non-zero result.
   * A cancel that arrives before the command has started is not lost.
   * Returns false when no execution with that id is running.
   *
   * There is no time limit on a command, so hosts that want one should
   * cancel on their own deadline or abort signal. Descendants that move
   * themselves into a new session or process group are not reached.
   */
  cancelExec(execId: string): boolean
  /**
   * Start a command and return its handle at once. It runs exactly as
   * {@link exec} would, but its output goes to pipes read while it runs.
   * Prefer the {@link spawn} wrapper.
   */
  spawn(sessionId: string, options: NativeSpawnOptions): NativeChild
  readFile(sessionId: string, path: string): Promise<Buffer>
  writeFile(sessionId: string, path: string, content: Buffer): Promise<void>
  recordFileChanges(sessionId: string, paths: string[]): Promise<void>
  checkpoint(sessionId: string, label?: string): Promise<NativeCheckpointInfo>
  diff(sessionId: string, from?: string, to?: string): Promise<NativeDiffResult>
  commit(sessionId: string, checkpoint?: string): Promise<NativeCommitResult>
  abort(sessionId: string, checkpoint?: string): Promise<NativeAbortResult>
  beginReview(sessionId: string, kind: 'task' | 'tool' | 'risky', label?: string): Promise<NativeActiveReview>
  reviewStatus(sessionId: string): Promise<NativeActiveReview | null>
  reviewDiff(sessionId: string): Promise<NativeDiffResult>
  merge(
    sessionId: string,
    strategy?: '3way' | 'ours' | 'theirs',
    paths?: string[],
  ): Promise<NativeMergeResult>
  reviewCommit(sessionId: string): Promise<NativeCommitResult>
  reviewAbort(sessionId: string): Promise<NativeAbortResult>
  reviewSkip(sessionId: string): Promise<NativeActiveReview>
}

export interface NativeDeltaboxConstructor {
  new(
    projectRoot: string,
    helperBinary: string,
    options?: NativeDeltaboxOptions,
  ): NativeDeltaboxInstance
}

export interface DeltaboxNativeBinding {
  NativeDeltabox: NativeDeltaboxConstructor
}

export function binaryPath(): string
export function nativePath(): string
export function loadNative(): DeltaboxNativeBinding

/** Options for {@link spawn} and {@link exec}. */
export interface CommandOptions {
  argv: string[]
  cwd?: string
  env?: Record<string, string>
  label?: string
  executionProfile?: NativeExecutionProfile
  networkAllow?: string[]
  fsReadAllow?: string[]
  fsWriteAllow?: string[]
}

/**
 * A command running in a Deltabox session, shaped like Node's `ChildProcess`.
 * Events: `exit` (code, signal) when the command has finished, `close`
 * (code, signal) once it has finished and both streams have closed, and
 * `error` if it failed to run.
 */
export declare class DeltaboxChildProcess extends EventEmitter {
  readonly stdout: Readable
  readonly stderr: Readable
  readonly pid: number | undefined
  exitCode: number | null
  signalCode: null
  killed: boolean
  /**
   * The result once the command has finished. Awaiting it drains any output
   * stream nobody is reading, so the command cannot block on a full pipe.
   */
  readonly result: Promise<NativeExecResult>
  /** End the command's whole process tree. */
  kill(): boolean
}

/**
 * Start a command and return a `ChildProcess`-style handle with real
 * `stdout`/`stderr` streams (backpressure included). Read both streams, or
 * await `result`, so the command never blocks on a full pipe.
 */
export function spawn(
  deltabox: NativeDeltaboxInstance,
  sessionId: string,
  options: CommandOptions,
): DeltaboxChildProcess

/** Run a command to completion. `signal` kills its whole process tree. */
export function exec(
  deltabox: NativeDeltaboxInstance,
  sessionId: string,
  options: CommandOptions & { signal?: AbortSignal },
): Promise<NativeExecResult>

/** Pinned official WinFsp MSI release metadata used by {@link installWinFsp}. */
export interface WinFspReleaseInfo {
  readonly version: string
  readonly releaseTag: string
  readonly msiUrl: string
  readonly msiSha256: string
  readonly downloadUrl: string
  readonly wingetId: string
  readonly wingetCommand: string
}

export const WINFSP_RELEASE: WinFspReleaseInfo

export interface WinFspStatus {
  platform: string
  required: boolean
  installed: boolean
  installDir: string | null
  dllPath: string | null
  reason: string | null
  downloadUrl: string
  wingetCommand: string
}

export interface InstallWinFspOptions {
  /** Installation method on Windows: `'auto'` (winget then verified MSI), `'winget'`, or `'msi'`. */
  method?: 'auto' | 'winget' | 'msi'
  /** Reinstall even if WinFsp is already detected. */
  force?: boolean
  /** Timeout in milliseconds for the installer subprocess (default: 300000). */
  timeoutMs?: number
  /** Optional progress callback for plugin UIs or logs. */
  onProgress?: (event: { stage: string; message: string }) => void
}

export interface InstallWinFspResult extends WinFspStatus {
  alreadyInstalled: boolean
  method: 'existing' | 'winget' | 'msi' | null
  error: string | null
}

/** Check whether WinFsp is installed (returns `required: false` on non-Windows). */
export function checkWinFsp(): WinFspStatus

/** Returns true if an error (e.g. from `startSession`) indicates WinFsp is missing. */
export function isWinFspMissingError(error: unknown): boolean

/** Format human-readable WinFsp installation guidance for logs or plugin UIs. */
export function formatWinFspGuidance(status?: WinFspStatus): string

/**
 * Programmatically install WinFsp on Windows. Runs silently if already elevated,
 * or triggers a single UAC prompt followed by a silent install with no wizard.
 */
export function installWinFsp(options?: InstallWinFspOptions): Promise<InstallWinFspResult>
