use crate::backend::linux_sandlock::resolve_deny_paths;
use crate::changeset::{describe_change, ChangeKind, DEFAULT_TEXT_SIZE_LIMIT};
use crate::command_executor::{self, Endpoint as CommandEndpoint};
use crate::coordinator::CommandExecutionMode;
use crate::error::{Error, Result};
use crate::journal::{Journal, JournalEntry, JournalKind};
use crate::locks::Lock;
use crate::pathmap::PathMapper;
use crate::prepared_exec::{ExecGrants, PreparedExec};
use crate::policy::Policy;
use crate::private_publish::{
    materialize_with_durability, retire_orphans, AcceptedIndex, Publication, PublicationPhase, PublishChange,
    ACCEPTED_INDEX, LIVE_DIR, PUBLISH_DIR, RETIRED_DIR,
};
use crate::protocol::{
    AbortParams, AbortResult, ActiveReview, CheckpointInfo, CheckpointParams, CommitParams,
    CommitResult, DiffParams, DiffResult, DurabilityMode, ExecParams, ExecResult,
    FilesystemInfo, FsReadResult, ReviewBeginParams, SessionInfo, SessionSpec, SessionStatus,
};
use crate::session::{now_ms, SessionMeta, SessionRegistry};
use crate::state_layout::{publish_lock_path, runtime_base, state_base, state_root, SessionLayout};
use base64::Engine;
use deltafs_fuse::control::{self, Command as ControlCommand, ResultValue};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

const MOUNT_RECORD: &str = "mount.json";
const SESSION_META: &str = "session.json";
const ACTIVE_REVIEW: &str = "active_review.json";
const SESSION_LOCK: &str = "session.lock";
const DENY_PATHS: &str = "deny-paths.json";
const MAX_READ_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MountRecord {
    #[serde(default)]
    source: PathBuf,
    #[serde(default = "default_record_mode")]
    mode: crate::protocol::FilesystemMode,
    mountpoint: PathBuf,
    state_dir: PathBuf,
    runtime_dir: PathBuf,
    socket: PathBuf,
    token_file: PathBuf,
    ready_file: PathBuf,
    helper_pid: u32,
    helper_start_ticks: u64,
    restarts: u64,
    quota_bytes: u64,
    #[serde(default)]
    durability: DurabilityMode,
    #[serde(default)]
    group_commit_ms: Option<u64>,
    #[serde(default)]
    reclaim_dir: PathBuf,
}

pub struct Manager {
    project: PathBuf,
    root: PathBuf,
    helper_bin: PathBuf,
    execution_mode: CommandExecutionMode,
    state_base: PathBuf,
    runtime_base: PathBuf,
    embedded_fast: bool,
    trusted_shells: Mutex<HashMap<String, Arc<Mutex<Option<crate::trusted::PersistentBash>>>>>,
}

impl Manager {
    pub fn new(project: &Path, helper_bin: PathBuf) -> Result<Self> {
        Self::new_with_execution_mode(
            project,
            helper_bin,
            CommandExecutionMode::Sandboxed,
            None,
            None,
            false,
        )
    }

    pub fn new_with_execution_mode(
        project: &Path,
        helper_bin: PathBuf,
        execution_mode: CommandExecutionMode,
        state_base_override: Option<PathBuf>,
        runtime_base_override: Option<PathBuf>,
        embedded_fast: bool,
    ) -> Result<Self> {
        let project = project.canonicalize()?;
        let root = state_root(&project)?;
        fs::create_dir_all(&root)?;
        let state_base = state_base_override.map_or_else(state_base, Ok)?;
        let runtime_base = runtime_base_override.unwrap_or_else(runtime_base);
        Ok(Self {
            project,
            root,
            helper_bin,
            execution_mode,
            state_base,
            runtime_base,
            embedded_fast,
            trusted_shells: Mutex::new(HashMap::new()),
        })
    }

    pub fn start(
        &self,
        policy_path: Option<&Path>,
        mode: crate::protocol::FilesystemMode,
        durability: DurabilityMode,
        group_commit_ms: Option<u64>,
    ) -> Result<SessionInfo> {
        let policy_path = resolve_policy(&self.project, policy_path)?;
        let policy = match &policy_path {
            Some(path) => Policy::load(path)?,
            None => Policy::default_agent(),
        };
        if policy.network.allow_approval && self.execution_mode == CommandExecutionMode::Trusted {
            return Err(Error::Unsupported("network approvals require deltabox isolation".into()));
        }
        let deny_paths = resolve_deny_paths(&policy, &self.project)?;
        let quota_bytes = policy.limits.max_storage_bytes.unwrap_or(u64::MAX);

        let session_id = Uuid::new_v4().to_string();
        let _start_pin;
        {
            // Mode-aware admission under the project flock: through stays
            // exclusive because it mutates the host tree; private sessions
            // coexist. f2a59c6 removed the old exclusive lease entirely,
            // which left through-mode host writes unprotected.
            let _admission = Lock::acquire(&self.root.join("cbcow.lock"))?;
            crate::project_lease::acquire(
                &crate::state_layout::leases_dir(&self.project)?,
                &self.root.join("active-cbcow"),
                mode,
                &session_id,
                |sid| {
                    let path = self.root.join(sid).join(SESSION_META);
                    let running = fs::read(path)
                        .ok()
                        .and_then(|raw| serde_json::from_slice::<SessionMeta>(&raw).ok())
                        .is_some_and(|meta| meta.status == SessionStatus::Running);
                    crate::project_lease::judge(running, &self.root.join(sid))
                },
            )?;
            // The liveness witness must exist before the admission lock
            // drops: materialization takes seconds, and a sibling's acquire
            // would otherwise reclaim this lease as dead mid-start.
            let store = self.store(&session_id);
            fs::create_dir_all(&store)?;
            // Held for the whole start, acquired before the witness exists:
            // while this process is alive, `stop` reads the pin as "start in
            // flight" instead of rolling back a live admission; the kernel
            // drops it on death, which lets `stop` finalize a killed start.
            _start_pin = Lock::acquire(&store.join("start.lock"))?;
            save_json_with(
                &store.join(SESSION_META),
                &SessionMeta {
                    session_id: session_id.clone(),
                    project: self.project.clone(),
                    policy_path: policy_path.clone(),
                    started_at_ms: now_ms(),
                    status: SessionStatus::Running,
                    filesystem: {
                        // The witness must carry the real mode: the
                        // coordinator routes session addressing by
                        // resolved_fs_mode, so a defaulted mode would send
                        // stop/status for a mid-start session to the
                        // copy-private manager instead of this one.
                        let mut filesystem = crate::protocol::FilesystemInfo::default();
                        filesystem.requested_fs_mode = mode;
                        filesystem.resolved_fs_mode = mode;
                        filesystem
                    },
                },
                false,
            )?;
        }
        let store = self.store(&session_id);
        fs::create_dir_all(&store)?;
        let source = match mode {
            crate::protocol::FilesystemMode::CbcowThrough => self.project.clone(),
            crate::protocol::FilesystemMode::CbcowPrivate => {
                let live = store.join(LIVE_DIR);
                let strict = durability == DurabilityMode::Strict;
                // The baseline fingerprints must describe the same host state
                // the clone was taken from. The publish lock is taken SHARED:
                // sibling starts materialize concurrently, while publication
                // and publication recovery — exclusive holders — stay fully
                // excluded, so no sibling publication lands between clone and
                // capture, exactly as under the old exclusive hold.
                let publish = Lock::acquire_shared(&publish_lock_path(&self.project)?)?;
                crate::test_hooks::maybe_pause("start_scan_shared");
                let accepted = materialize_with_durability(&self.project, &live, strict)?;
                AcceptedIndex::create_with_durability(
                    &store.join(ACCEPTED_INDEX),
                    accepted,
                    strict,
                )?;
                fs::write(
                    store.join("publog.seq"),
                    format!("{}\n", crate::publog::head_seq(&self.project)?),
                )?;
                drop(publish);
                live
            }
            crate::protocol::FilesystemMode::CopyPrivate => {
                return Err(Error::Backend("invalid CB-CoW mode".into()))
            }
        };
        save_json(&store.join(DENY_PATHS), &deny_paths)?;
        let layout = SessionLayout::from_roots(
            self.state_base.join(&session_id),
            self.runtime_base.join(&session_id),
        );
        layout.assert_disjoint()?;
        fs::create_dir_all(&layout.engine_dir)?;
        fs::create_dir_all(&layout.runtime_dir)?;
        fs::set_permissions(&layout.state_dir, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&layout.runtime_dir, fs::Permissions::from_mode(0o700))?;
        fs::create_dir_all(&layout.view)?;
        write_private(
            &layout.token,
            format!("{}{}\n", Uuid::new_v4(), Uuid::new_v4()).as_bytes(),
            durability == DurabilityMode::Strict,
        )?;
        write_private(
            &layout.command_token,
            format!("{}{}\n", Uuid::new_v4(), Uuid::new_v4()).as_bytes(),
            durability == DurabilityMode::Strict,
        )?;

        let mut record = MountRecord {
            source,
            mode,
            mountpoint: layout.view.clone(),
            state_dir: layout.engine_dir.clone(),
            socket: layout.control_socket.clone(),
            token_file: layout.token.clone(),
            ready_file: layout.control_ready.clone(),
            runtime_dir: layout.runtime_dir.clone(),
            helper_pid: 0,
            helper_start_ticks: 0,
            restarts: 0,
            quota_bytes,
            durability,
            group_commit_ms,
            reclaim_dir: store.join(PUBLISH_DIR).join(RETIRED_DIR),
        };
        save_json_with(
            &store.join(MOUNT_RECORD),
            &record,
            durability == DurabilityMode::Strict,
        )?;
        if let Err(error) = self.spawn_helper(&mut record) {
            return match self.cleanup_start(&session_id, &record) {
                Ok(()) => Err(Error::FilesystemUnavailable(error.to_string())),
                Err(cleanup) => Err(Error::Backend(format!(
                    "{error}; filesystem startup cleanup failed: {cleanup}"
                ))),
            };
        }

        let filesystem = filesystem_info(&record);
        let meta = SessionMeta {
            session_id: session_id.clone(),
            project: self.project.clone(),
            policy_path,
            started_at_ms: now_ms(),
            status: SessionStatus::Running,
            filesystem: filesystem.clone(),
        };
        let result = (|| {
            save_json_with(
                &store.join(MOUNT_RECORD),
                &record,
                durability == DurabilityMode::Strict,
            )?;
            self.save_meta(&meta)?;
            self.append(&session_id, JournalKind::SessionStart, None)?;
            Ok(SessionInfo {
                session_id: session_id.clone(),
                project: self.project.clone(),
                started_at_ms: meta.started_at_ms,
                status: SessionStatus::Running,
                orphaned: false,
                checkpoint_count: 0,
                pending_changes: 0,
                filesystem,
            })
        })();
        match result {
            Ok(info) => {
                if self.embedded_fast && self.execution_mode == CommandExecutionMode::Trusted {
                    self.trusted_shells
                        .lock()
                        .expect("trusted shell map poisoned")
                        .insert(session_id, Arc::new(Mutex::new(None)));
                }
                Ok(info)
            }
            Err(error) => match self.cleanup_start(&session_id, &record) {
                Ok(()) => Err(error),
                Err(cleanup) => Err(Error::Backend(format!(
                    "{error}; filesystem startup cleanup failed: {cleanup}"
                ))),
            },
        }
    }

    pub fn status(&self, session_id: &str) -> Result<SessionInfo> {
        if !self.store(session_id).join(MOUNT_RECORD).exists() {
            // Start in flight (or torn): report the durable witness instead
            // of failing on the missing engine record.
            let meta = self.load_meta(session_id)?;
            return Ok(SessionInfo {
                session_id: meta.session_id,
                project: meta.project,
                started_at_ms: meta.started_at_ms,
                status: meta.status,
                orphaned: false,
                checkpoint_count: 0,
                pending_changes: 0,
                filesystem: meta.filesystem,
            });
        }
        let _lock = self.lock(session_id)?;
        let meta = self.load_meta(session_id)?;
        if meta.status == SessionStatus::Stopped {
            return Ok(SessionInfo {
                session_id: meta.session_id,
                project: meta.project,
                started_at_ms: meta.started_at_ms,
                status: meta.status,
                orphaned: false,
                checkpoint_count: 0,
                pending_changes: 0,
                filesystem: meta.filesystem,
            });
        }
        let record = self.ensure_helper(session_id)?;
        let status = match self.request(&record, ControlCommand::Status)? {
            ResultValue::Status(status) => status,
            _ => {
                return Err(Error::Backend(
                    "unexpected filesystem status response".into(),
                ))
            }
        };
        save_json_with(
            &self.store(session_id).join(MOUNT_RECORD),
            &record,
            record.durability == DurabilityMode::Strict,
        )?;
        Ok(SessionInfo {
            session_id: meta.session_id,
            project: meta.project,
            started_at_ms: meta.started_at_ms,
            status: meta.status,
            orphaned: false,
            checkpoint_count: status.checkpoints.len().saturating_sub(1),
            pending_changes: status.touched_paths,
            filesystem: filesystem_info(&record),
        })
    }

    pub fn stop(&self, session_id: &str) -> Result<SessionInfo> {
        self.trusted_shells
            .lock()
            .expect("trusted shell map poisoned")
            .remove(session_id);
        if !self.store(session_id).join(MOUNT_RECORD).exists() {
            let mut meta = self.running_meta(session_id)?;
            // No engine record: the start is either still materializing or
            // died before writing it. The admission pin decides which — a
            // live start holds it; a dead one's was released by the kernel.
            let Some(_pin) =
                Lock::try_acquire(&self.store(session_id).join("start.lock"))?
            else {
                return Err(Error::SessionBusy(session_id.into()));
            };
            if !self.store(session_id).join(MOUNT_RECORD).exists() {
                // Torn start: finalize the rollback the dead start never ran,
                // so its lease stops pinning project admission.
                meta.status = SessionStatus::Stopped;
                self.save_meta(&meta)?;
                crate::project_lease::release(
                    &crate::state_layout::leases_dir(&self.project)?,
                    &self.root.join("active-cbcow"),
                    session_id,
                );
                let _ = fs::remove_dir_all(self.store(session_id).join(LIVE_DIR));
                if let Ok(base) = state_base() {
                    let _ = fs::remove_dir_all(base.join(session_id));
                }
                let _ = fs::remove_dir_all(runtime_base().join(session_id));
                return Ok(SessionInfo {
                    session_id: meta.session_id,
                    project: meta.project,
                    started_at_ms: meta.started_at_ms,
                    status: meta.status,
                    orphaned: false,
                    checkpoint_count: 0,
                    pending_changes: 0,
                    filesystem: meta.filesystem,
                });
            }
            // The start completed while we probed; run the normal stop.
        }
        let _lock = self.lock(session_id)?;
        let mut meta = self.running_meta(session_id)?;
        let record = self.ensure_helper(session_id)?;
        if self.pending(&record)? != 0 {
            match self.request(&record, ControlCommand::Abort { target: None })? {
                ResultValue::Aborted => {}
                _ => return Err(Error::Backend("unexpected abort response".into())),
            }
            self.append(session_id, JournalKind::Abort, None)?;
        }
        self.save_review(session_id, None)?;
        command_executor::shutdown(&command_endpoint(&record)?)?;
        if self.request(&record, ControlCommand::Shutdown).is_err() {
            self.stop_helper(&record);
        }
        if wait_unmounted(&record.mountpoint).is_err() {
            detach_mount(&record.mountpoint)?;
            wait_unmounted(&record.mountpoint)?;
        }
        meta.status = SessionStatus::Stopped;
        meta.filesystem = filesystem_info(&record);
        meta.filesystem.helper_pid = None;
        self.save_meta(&meta)?;
        crate::project_lease::release(
            &crate::state_layout::leases_dir(&self.project)?,
            &self.root.join("active-cbcow"),
            session_id,
        );
        self.append(session_id, JournalKind::SessionStop, None)?;
        command_executor::cleanup_stopped(&command_endpoint(&record)?);
        Ok(SessionInfo {
            session_id: meta.session_id,
            project: meta.project,
            started_at_ms: meta.started_at_ms,
            status: meta.status,
            orphaned: false,
            checkpoint_count: 0,
            pending_changes: 0,
            filesystem: meta.filesystem,
        })
    }

    pub fn remove_stopped(&self, session_id: &str) -> Result<()> {
        let lock = self.exec_lock(session_id)?;
        let meta = self.load_meta(session_id)?;
        if meta.status != SessionStatus::Stopped {
            return Err(Error::SessionBusy(session_id.into()));
        }
        let record = self.load_record(session_id)?;
        SessionRegistry::update(&self.root, |registry| registry.remove(session_id))?;
        drop(lock);

        let state_root = record
            .state_dir
            .parent()
            .expect("engine state has a session root");
        fs::remove_dir_all(&record.runtime_dir)?;
        fs::remove_dir_all(state_root)?;
        fs::remove_dir_all(self.store(session_id))?;
        Ok(())
    }

    pub fn exec(&self, params: ExecParams) -> Result<ExecResult> {
        let grants = ExecGrants::of(&params);
        grants.check_execution(self.execution_mode)?;
        let prepare = |policy: &crate::policy::Policy| PreparedExec::build(policy, grants);
        let ExecParams {
            session_id,
            argv,
            cwd,
            env,
            label,
            ..
        } = params.clone();
        let _lock = self.exec_lock(&session_id)?;
        let meta = self.running_meta(&session_id)?;
        let result = match self.execution_mode {
            CommandExecutionMode::Trusted => {
                let record = self.ensure_helper(&session_id)?;
                let mapper = PathMapper::new(&self.project, &record.mountpoint);
                let mut request = mapper.map_request(argv, cwd.as_deref(), env)?;
                request.cwd.get_or_insert_with(|| record.mountpoint.clone());
                if let Some(shell) = self
                    .trusted_shells
                    .lock()
                    .expect("trusted shell map poisoned")
                    .get(&session_id)
                    .cloned()
                {
                    crate::trusted::exec_reusing_bash(
                        &mut shell.lock().expect("trusted shell poisoned"),
                        request,
                    )?
                } else {
                    crate::trusted::exec(request)?
                }
            }
            CommandExecutionMode::Sandboxed => {
                // Held for the whole command: commit, abort and checkpoint
                // wait until it has finished, in this process or any other.
                let _operation = operation_lock(&self.load_record(&session_id)?)?;
                let record = self.ensure_helper(&session_id)?;
                let layout = session_layout(&record)?;
                let mapper = PathMapper::new(&self.project, &record.mountpoint);
                let prepared = prepare(&self.policy(&meta)?)?;
                prepared.ensure_backing_project_is_deniable(&record.mountpoint, &self.project)?;
                let mut policy = prepared.policy;
                let deny_paths: Vec<PathBuf> =
                    serde_json::from_slice(&fs::read(self.store(&session_id).join(DENY_PATHS))?)?;
                let mut deny_paths: Vec<PathBuf> = deny_paths
                    .into_iter()
                    .map(|path| mapper.map_path(&path))
                    .collect();
                // The control plane is closed in every profile, and it is named here
                // rather than discovered by listing `runtime_dir`. Listing it both
                // missed whatever the helper had not created yet — the readiness
                // marker only exists after the first command starts the mount — and
                // denied the scratch directory that the command's HOME and TMPDIR
                // live in, which left a widened command unable to write anywhere.
                for path in layout.protected_paths() {
                    deny_paths.push(path.clone());
                    policy
                        .filesystem
                        .deny
                        .push(path.to_string_lossy().into_owned());
                }
                let request = mapper.map_request(
                    argv,
                    cwd.as_deref(),
                    command_executor::capture_environment(env),
                )?;
                let spec = SessionSpec {
                    project: record.mountpoint.clone(),
                    host_project: Some(self.project.clone()),
                    store_dir: layout.scratch_dir.clone(),
                    policy,
                    resolved_deny_paths: Some(deny_paths),
                };
                crate::backend::run_once(
                    crate::backend::linux_sandlock::SandlockBackend::new(),
                    &session_id,
                    &spec,
                    request,
                    layout.state_dir.join(FENCE_RECORD),
                )?
            }
        };
        self.append(
            &session_id,
            JournalKind::Exec,
            Some(serde_json::json!({"label": label, "result": result})),
        )?;
        Ok(result)
    }

    pub fn read_file(&self, session_id: &str, path: &Path) -> Result<FsReadResult> {
        let bytes = self.read_file_bytes(session_id, path)?;
        Ok(FsReadResult {
            content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
            size: bytes.len(),
        })
    }

    pub fn read_file_bytes(&self, session_id: &str, path: &Path) -> Result<Vec<u8>> {
        let _lock = self.lock(session_id)?;
        let meta = self.running_meta(session_id)?;
        let record = self.ensure_helper(session_id)?;
        let relative = relative_path(&self.project, path)?;
        if self.policy(&meta)?.path_is_denied(&relative) {
            return Err(Error::Backend("path denied by policy".into()));
        }
        let target = checked_mount_path(&record.mountpoint, &relative)?;
        let metadata = fs::metadata(&target)?;
        if !metadata.is_file() || metadata.len() > MAX_READ_BYTES {
            return Err(Error::Backend(
                "fs.read target is unavailable or too large".into(),
            ));
        }
        Ok(fs::read(target)?)
    }

    pub fn write_file(&self, session_id: &str, path: &Path, content: Vec<u8>) -> Result<()> {
        self.write_file_bytes(session_id, path, &content)
    }

    pub fn write_file_bytes(&self, session_id: &str, path: &Path, content: &[u8]) -> Result<()> {
        let _lock = self.lock(session_id)?;
        let meta = self.running_meta(session_id)?;
        let record = self.ensure_helper(session_id)?;
        let policy = self.policy(&meta)?;
        let relative = relative_path(&self.project, path)?;
        if policy.path_is_denied(&relative) {
            return Err(Error::Backend("path denied by policy".into()));
        }
        if policy
            .limits
            .max_write_bytes
            .is_some_and(|limit| content.len() as u64 > limit)
        {
            return Err(Error::Backend("fs.write exceeds max_write_bytes".into()));
        }
        let target = checked_mount_path(&record.mountpoint, &relative)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, content)?;
        self.append(
            session_id,
            JournalKind::Write,
            Some(serde_json::json!({"path": relative})),
        )
    }

    /// Linux mount writes are synchronously captured by the FUSE engine, so
    /// the trusted direct-I/O notification is intentionally a no-op.
    pub fn record_file_changes(&self, _session_id: &str, _paths: &[PathBuf]) -> Result<()> {
        if !self.embedded_fast || self.execution_mode != CommandExecutionMode::Trusted {
            return Err(Error::Backend(
                "direct mount tracking requires embedded trusted mode".into(),
            ));
        }
        Ok(())
    }

    pub fn checkpoint(&self, params: CheckpointParams) -> Result<CheckpointInfo> {
        let _lock = self.lock(&params.session_id)?;
        self.checkpoint_locked(params)
    }

    fn checkpoint_locked(&self, params: CheckpointParams) -> Result<CheckpointInfo> {
        self.running_meta(&params.session_id)?;
        let record = self.ensure_helper(&params.session_id)?;
        let pending = self.pending(&record)?;
        let checkpoint = match self.request(
            &record,
            ControlCommand::Checkpoint {
                label: params.label.clone(),
            },
        )? {
            ResultValue::Checkpoint(checkpoint) => checkpoint,
            _ => return Err(Error::Backend("unexpected checkpoint response".into())),
        };
        self.append(&params.session_id, JournalKind::Checkpoint, None)?;
        Ok(CheckpointInfo {
            id: checkpoint.id.to_string(),
            label: checkpoint.label,
            created_at_ms: now_ms(),
            change_count: pending,
            committed: false,
        })
    }

    pub fn diff(&self, params: DiffParams) -> Result<DiffResult> {
        let _lock = self.lock(&params.session_id)?;
        self.diff_locked(params)
    }

    fn diff_locked(&self, params: DiffParams) -> Result<DiffResult> {
        if params.to.is_some() {
            return Err(Error::Unsupported(
                "diff --to is unavailable for this filesystem".into(),
            ));
        }
        self.running_meta(&params.session_id)?;
        let record = self.ensure_helper(&params.session_id)?;
        let from = parse_checkpoint(params.from.as_deref())?;
        let changes = match self.request(&record, ControlCommand::Diff { from })? {
            ResultValue::Diff(changes) => changes
                .into_iter()
                .map(|change| {
                    let kind = match change.kind {
                        deltafs_fuse::engine::ChangeKind::Added => ChangeKind::Added,
                        deltafs_fuse::engine::ChangeKind::Deleted => ChangeKind::Deleted,
                        deltafs_fuse::engine::ChangeKind::Modified
                        | deltafs_fuse::engine::ChangeKind::Metadata => ChangeKind::Modified,
                    };
                    describe_change(
                        &change.path,
                        kind,
                        change.old_size,
                        change.new_size,
                        change.old_bytes.as_deref(),
                        change.new_bytes.as_deref(),
                        DEFAULT_TEXT_SIZE_LIMIT,
                    )
                })
                .collect::<Vec<_>>(),
            _ => return Err(Error::Backend("unexpected diff response".into())),
        };
        self.append(&params.session_id, JournalKind::Diff, None)?;
        Ok(DiffResult {
            from: params.from,
            to: None,
            pending_changes: changes.len(),
            changes,
        })
    }

    pub fn commit(&self, params: CommitParams) -> Result<CommitResult> {
        let _lock = self.lock(&params.session_id)?;
        self.commit_locked(params)
    }

    fn commit_locked(&self, params: CommitParams) -> Result<CommitResult> {
        self.running_meta(&params.session_id)?;
        let record = self.ensure_helper(&params.session_id)?;
        if record.mode == crate::protocol::FilesystemMode::CbcowPrivate {
            return self.commit_private(params, &record);
        }
        let applied = self.pending(&record)?;
        let target = parse_checkpoint(params.checkpoint.as_deref())?;
        let checkpoint = match self.request(
            &record,
            ControlCommand::Commit {
                target,
                freeze: None,
            },
        )? {
            ResultValue::Committed(checkpoint) => checkpoint,
            _ => return Err(Error::Backend("unexpected commit response".into())),
        };
        self.save_review(&params.session_id, None)?;
        self.append(&params.session_id, JournalKind::Commit, None)?;
        Ok(CommitResult {
            checkpoint_id: checkpoint.id.to_string(),
            applied,
            folded_publications: None,
            merged_paths: None,
        })
    }

    fn commit_private(&self, params: CommitParams, record: &MountRecord) -> Result<CommitResult> {
        let store = self.store(&params.session_id);
        let target = parse_checkpoint(params.checkpoint.as_deref())?;
        if target.is_some() {
            match self.request(record, ControlCommand::Abort { target })? {
                ResultValue::Aborted => {}
                _ => return Err(Error::Backend("unexpected abort response".into())),
            }
        }
        // Processes left running in the session keep writing. Hold their
        // writes from the change list through the engine commit, so what is
        // published is exactly what the engine accepts.
        let mut freeze = self.freeze_writes(record)?;
        let mut freeze_id = freeze.as_ref().map(control::Freeze::id);
        crate::test_hooks::maybe_pause("private_commit_frozen");
        let mut changes = self.engine_changes(record, None)?;
        if changes.is_empty() {
            let checkpoint = match self.request(
                record,
                ControlCommand::Commit {
                    target: None,
                    freeze: freeze_id,
                },
            )? {
                ResultValue::Committed(checkpoint) => checkpoint,
                _ => return Err(Error::Backend("unexpected commit response".into())),
            };
            drop(freeze);
            self.save_review(&params.session_id, None)?;
            self.append(&params.session_id, JournalKind::Commit, None)?;
            return Ok(CommitResult {
                checkpoint_id: checkpoint.id.to_string(),
                applied: 0,
                folded_publications: None,
                merged_paths: None,
            });
        }
        // Name the frozen state, so recovery can tell whether the session still
        // matches what reached the host. Without a freeze there is no single
        // state to name; recovery then rolls back instead.
        let mut frozen_checkpoint = match freeze_id {
            Some(_) => match self.request(
                record,
                ControlCommand::Checkpoint {
                    label: Some("publish".into()),
                },
            )? {
                ResultValue::Checkpoint(checkpoint) => Some(checkpoint.id),
                _ => return Err(Error::Backend("unexpected checkpoint response".into())),
            },
            None => None,
        };
        let strict = record.durability == DurabilityMode::Strict;
        // Publication window: validation, host application, and retirement
        // must be atomic against sibling publications and recoveries.
        let _publish = Lock::acquire(&publish_lock_path(&self.project)?)?;
        crate::test_hooks::maybe_pause("publish_lock_held");
        let mut accepted =
            AcceptedIndex::open_with_durability(&store.join(ACCEPTED_INDEX), strict)?;
        // Fast-forward the baseline over sibling publications for every path
        // this commit does not touch: their host changes are accepted state,
        // not drift. Contested paths stay stale so validation still rejects.
        let sibling_entries =
            crate::publog::entries_since(&self.project, self.publog_seen(&params.session_id))?;
        let folded = sibling_entries.len() as u64;
        if folded > 0 {
            let mine: std::collections::BTreeSet<&str> =
                changes.iter().map(|change| change.path.as_str()).collect();
            let mut seen_paths = std::collections::BTreeSet::new();
            let mut forward = Vec::new();
            for entry in sibling_entries.iter().rev() {
                for change in &entry.changes {
                    if !mine.contains(change.path.as_str())
                        && seen_paths.insert(change.path.clone())
                    {
                        forward.push(crate::private_publish::PublishChange {
                            path: change.path.clone(),
                            kind: engine_kind(change.kind),
                            existed: change.existed,
                            namespace_changed: change.namespace_changed,
                        });
                    }
                }
            }
            if !forward.is_empty() {
                accepted.refresh(&self.project, &forward)?;
            }
        }
        let status = self.engine_status(record)?;
        // `.deltabox-theirs` drafts stay in the private engine view — the agent
        // merges against them — but must never cross into the host project.
        // Filtering the publish set here keeps them out of the staged tree, the
        // host application, and the publog in one move; the engine commit below
        // still retains them for the session, so abort/undo are unaffected.
        let mut publish_changes: Vec<_> = changes
            .iter()
            .filter(|change| crate::publog::is_publishable(&change.path))
            .cloned()
            .collect();
        // Pre-declared `ours` policy: contested paths whose current host
        // content is digest-endorsed by the publog are sibling publications
        // and may be overridden without a prior sync, inside this same lock
        // window. The endorsement set is built from the log, never from the
        // host tree, so stranger changes keep failing validation closed.
        let mut merged_paths: Vec<String> = Vec::new();
        let endorsed = if params.ours {
            let mut endorsed = std::collections::BTreeMap::new();
            for entry in crate::publog::entries_since(&self.project, 0)? {
                for (path, digest) in entry.digests {
                    endorsed.insert(path, digest);
                }
            }
            Some(endorsed)
        } else if params.merge {
            let mut all_sibling = std::collections::BTreeMap::new();
            for entry in crate::publog::entries_since(&self.project, 0)? {
                for (path, digest) in entry.digests {
                    all_sibling.insert(path, digest);
                }
            }
            match accepted.validate_with_endorsement(
                &self.project,
                publish_changes.iter().map(|c| c.path.clone()),
                None,
            ) {
                Ok(()) => None,
                Err(Error::ProjectConflict(report)) => {
                    let change_by_path: std::collections::HashMap<
                        &str,
                        &deltafs_fuse::engine::Change,
                    > = publish_changes
                        .iter()
                        .map(|c| (c.path.as_str(), c))
                        .collect();
                    let mut clean_merges: Vec<(String, Vec<u8>)> = Vec::new();
                    let mut marked_conflicts: Vec<(String, Vec<u8>)> = Vec::new();
                    let mut merge_endorsed = std::collections::BTreeMap::new();
                    let mut remaining = Vec::new();
                    for conflict in report.conflicts {
                        let host_path = self.project.join(&conflict.path);
                        let host_is_file = host_path
                            .symlink_metadata()
                            .ok()
                            .is_some_and(|m| m.file_type().is_file());
                        let host_digest = if host_is_file {
                            Some(crate::publog::file_digest(&host_path)?)
                        } else {
                            None
                        };
                        let sibling_match = host_digest
                            .as_ref()
                            .is_some_and(|d| all_sibling.get(&conflict.path) == Some(d));
                        let mut handled = false;
                        if sibling_match {
                            if let Some(change) = change_by_path.get(conflict.path.as_str()) {
                                let live_path = record.source.join(&conflict.path);
                                let live_is_file = change.kind
                                    != deltafs_fuse::engine::ChangeKind::Deleted
                                    && live_path
                                        .symlink_metadata()
                                        .ok()
                                        .is_some_and(|m| m.file_type().is_file());
                                let base_bytes =
                                    if change.kind == deltafs_fuse::engine::ChangeKind::Added {
                                        Some(&[][..])
                                    } else {
                                        change.old_bytes.as_deref()
                                    };
                                if live_is_file {
                                    if let Some(base_bytes) = base_bytes {
                                        let ours_bytes = fs::read(&live_path)?;
                                        let theirs_bytes = fs::read(&host_path)?;
                                        match crate::merge::merge_bytes(
                                            base_bytes,
                                            &ours_bytes,
                                            &theirs_bytes,
                                            crate::merge::DEFAULT_OURS_LABEL,
                                            crate::merge::DEFAULT_THEIRS_LABEL,
                                        ) {
                                            Ok(crate::merge::MergeOutcome::Clean(merged)) => {
                                                clean_merges
                                                    .push((conflict.path.clone(), merged));
                                                merge_endorsed.insert(
                                                    conflict.path.clone(),
                                                    host_digest.unwrap(),
                                                );
                                                handled = true;
                                            }
                                            Ok(crate::merge::MergeOutcome::Conflict(marked)) => {
                                                marked_conflicts
                                                    .push((conflict.path.clone(), marked));
                                                remaining.push(crate::error::PathConflict {
                                                    path: conflict.path.clone(),
                                                    host_change: conflict.host_change,
                                                    markers_written: true,
                                                });
                                                handled = true;
                                            }
                                            Err(_) => {}
                                        }
                                    }
                                }
                            }
                        }
                        if !handled {
                            remaining.push(conflict);
                        }
                    }
                    if !remaining.is_empty() {
                        drop(freeze);
                        if !marked_conflicts.is_empty() {
                            let mut forward = Vec::new();
                            for (path, bytes) in clean_merges.iter().chain(marked_conflicts.iter())
                            {
                                fs::write(record.mountpoint.join(path), bytes)?;
                                forward.push(crate::private_publish::PublishChange {
                                    path: path.clone(),
                                    kind: deltafs_fuse::engine::ChangeKind::Modified,
                                    existed: true,
                                    namespace_changed: false,
                                });
                            }
                            accepted.refresh(&self.project, &forward)?;
                        }
                        return Err(Error::ProjectConflict(
                            crate::error::ConflictReport::new(report.message, remaining),
                        ));
                    }
                    if !clean_merges.is_empty() {
                        drop(freeze);
                        for (path, merged) in &clean_merges {
                            fs::write(record.mountpoint.join(path), merged)?;
                            merged_paths.push(path.clone());
                        }
                        freeze = self.freeze_writes(record)?;
                        freeze_id = freeze.as_ref().map(control::Freeze::id);
                        changes = self.engine_changes(record, None)?;
                        publish_changes = changes
                            .iter()
                            .filter(|change| crate::publog::is_publishable(&change.path))
                            .cloned()
                            .collect();
                        frozen_checkpoint = match freeze_id {
                            Some(_) => match self.request(
                                record,
                                ControlCommand::Checkpoint {
                                    label: Some("publish".into()),
                                },
                            )? {
                                ResultValue::Checkpoint(checkpoint) => Some(checkpoint.id),
                                _ => {
                                    return Err(Error::Backend(
                                        "unexpected checkpoint response".into(),
                                    ))
                                }
                            },
                            None => None,
                        };
                    }
                    Some(merge_endorsed)
                }
                Err(error) => return Err(error),
            }
        } else {
            None
        };
        let mut publication = Publication::prepare(
            &store,
            &self.project,
            &record.source,
            &accepted,
            &publish_changes,
            endorsed.as_ref(),
            status.accepted_checkpoint,
            frozen_checkpoint,
            strict,
        )?;
        maybe_crash("private_publish_prepared");
        publication.apply(&store, &self.project)?;
        publication.phase = PublicationPhase::HostApplied;
        publication.save(&store)?;
        maybe_crash("private_publish_host_applied");

        let checkpoint = match self.request(
            record,
            ControlCommand::Commit {
                target: None,
                freeze: freeze_id,
            },
        )? {
            ResultValue::Committed(checkpoint) => checkpoint,
            _ => return Err(Error::Backend("unexpected commit response".into())),
        };
        drop(freeze);
        publication.phase = PublicationPhase::EngineCommitted;
        publication.save(&store)?;
        maybe_crash("private_publish_engine_committed");
        accepted.refresh(&self.project, &publication.changes)?;
        maybe_crash("private_publish_state_updated");
        let applied = publication.changes.len();
        self.finish_publication(&store, record, &publication)?;
        let mut digests = std::collections::BTreeMap::new();
        let mut published = Vec::new();
        for change in &publication.changes {
            published.push(crate::publog::PublogChange {
                path: change.path.clone(),
                kind: publog_kind(&change.kind),
                existed: change.existed,
                namespace_changed: change.namespace_changed,
            });
            let host_path = self.project.join(&change.path);
            if change.kind != deltafs_fuse::engine::ChangeKind::Deleted && host_path.is_file() {
                if let Some(digest) = crate::publog::file_digest_capped(&host_path)? {
                    digests.insert(change.path.clone(), digest);
                }
            }
        }
        let seq = crate::publog::append(&self.project, &params.session_id, &published, digests)?;
        fs::write(store.join("publog.seq"), format!("{seq}\n"))?;
        self.save_review(&params.session_id, None)?;
        self.append(&params.session_id, JournalKind::Commit, None)?;
        Ok(CommitResult {
            checkpoint_id: checkpoint.id.to_string(),
            applied,
            folded_publications: (folded > 0).then_some(folded),
            merged_paths: (!merged_paths.is_empty()).then_some(merged_paths),
        })
    }

    pub fn sync(&self, session_id: &str) -> Result<crate::protocol::SyncResult> {
        let _lock = self.lock(session_id)?;
        let record = self.ensure_helper(session_id)?;
        let empty = crate::protocol::SyncResult {
            folded_publications: 0,
            stale_paths: Vec::new(),
            conflicts: Vec::new(),
        };
        if record.mode != crate::protocol::FilesystemMode::CbcowPrivate {
            // Through mode has no private baseline: its view is the host.
            // docs/protocol.md declares sync cbcow-private only, so reject
            // loudly instead of masking misdirected client calls.
            return Err(Error::Unsupported(
                "session.sync requires a cbcow-private session".into(),
            ));
        }
        let store = self.store(session_id);
        let _publish = Lock::acquire(&publish_lock_path(&self.project)?)?;
        let entries =
            crate::publog::entries_since(&self.project, self.publog_seen(session_id))?;
        if entries.is_empty() {
            return Ok(empty);
        }
        let mine: std::collections::BTreeSet<String> = self
            .engine_changes(&record, None)?
            .iter()
            .map(|change| change.path.clone())
            .collect();
        let mut latest: std::collections::BTreeMap<String, crate::publog::PublogChange> =
            std::collections::BTreeMap::new();
        for entry in &entries {
            for change in &entry.changes {
                latest.insert(change.path.clone(), change.clone());
            }
        }
        let strict = record.durability == DurabilityMode::Strict;
        let mut accepted =
            AcceptedIndex::open_with_durability(&store.join(ACCEPTED_INDEX), strict)?;
        let mut stale_paths = Vec::new();
        let mut conflicts = Vec::new();
        let mut forward = Vec::new();
        for (path, change) in &latest {
            if !mine.contains(path) {
                stale_paths.push(path.clone());
                continue;
            }
            let host_path = self.project.join(path);
            // Materialize "theirs" through the mounted view so the copy is a
            // routed, undo-tracked write like any other session edit.
            let theirs = if host_path.is_file() {
                let theirs_rel = format!("{path}{}", crate::publog::THEIRS_DRAFT_SUFFIX);
                let target = record.mountpoint.join(&theirs_rel);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(target, fs::read(&host_path)?)?;
                Some(theirs_rel)
            } else {
                None
            };
            conflicts.push(crate::protocol::SyncConflict {
                path: path.clone(),
                host_kind: change.kind,
                theirs,
            });
            forward.push(PublishChange {
                path: path.clone(),
                kind: engine_kind(change.kind),
                existed: change.existed,
                namespace_changed: change.namespace_changed,
            });
        }
        // Contested paths adopt the current host as their baseline: the agent
        // merges against exactly this state, so the next commit validates
        // against it instead of the pre-conflict past.
        if !forward.is_empty() {
            accepted.refresh(&self.project, &forward)?;
        }
        let head = crate::publog::head_seq(&self.project)?;
        fs::write(store.join("publog.seq"), format!("{head}\n"))?;
        Ok(crate::protocol::SyncResult {
            folded_publications: entries.len() as u64,
            stale_paths,
            conflicts,
        })
    }

    pub fn abort(&self, params: AbortParams) -> Result<AbortResult> {
        let _lock = self.lock(&params.session_id)?;
        self.abort_locked(params)
    }

    fn abort_locked(&self, params: AbortParams) -> Result<AbortResult> {
        self.running_meta(&params.session_id)?;
        let record = self.ensure_helper(&params.session_id)?;
        let restored = self.pending(&record)?;
        let target = parse_checkpoint(params.checkpoint.as_deref())?;
        match self.request(&record, ControlCommand::Abort { target })? {
            ResultValue::Aborted => {}
            _ => return Err(Error::Backend("unexpected abort response".into())),
        }
        self.append(&params.session_id, JournalKind::Abort, None)?;
        Ok(AbortResult {
            checkpoint_id: target.unwrap_or(0).to_string(),
            restored,
        })
    }

    pub fn begin_review(&self, params: ReviewBeginParams) -> Result<ActiveReview> {
        let _lock = self.lock(&params.session_id)?;
        self.running_meta(&params.session_id)?;
        if let Some(active) = self.review(&params.session_id)? {
            return Ok(active);
        }
        let checkpoint = self.checkpoint_locked(CheckpointParams {
            session_id: params.session_id.clone(),
            label: params.label.clone(),
        })?;
        let active = ActiveReview {
            checkpoint_id: checkpoint.id,
            kind: params.kind,
            label: params.label,
            started_at_ms: now_ms(),
        };
        self.save_review(&params.session_id, Some(&active))?;
        self.append(&params.session_id, JournalKind::ReviewBegin, None)?;
        Ok(active)
    }

    pub fn review_status(&self, session_id: &str) -> Result<Option<ActiveReview>> {
        let _lock = self.lock(session_id)?;
        self.running_meta(session_id)?;
        self.review(session_id)
    }

    pub fn review_diff(&self, session_id: &str) -> Result<DiffResult> {
        let _lock = self.lock(session_id)?;
        self.running_meta(session_id)?;
        let active = self.require_review(session_id)?;
        self.diff_locked(DiffParams {
            session_id: session_id.into(),
            from: Some(active.checkpoint_id),
            to: None,
        })
    }

    pub fn review_commit(&self, session_id: &str) -> Result<CommitResult> {
        let _lock = self.lock(session_id)?;
        self.running_meta(session_id)?;
        self.require_review(session_id)?;
        self.commit_locked(CommitParams {
            session_id: session_id.into(),
            checkpoint: None,
            ours: false,
            merge: false,
        })
    }

    pub fn review_abort(&self, session_id: &str) -> Result<AbortResult> {
        let _lock = self.lock(session_id)?;
        self.running_meta(session_id)?;
        let active = self.require_review(session_id)?;
        let result = self.abort_locked(AbortParams {
            session_id: session_id.into(),
            checkpoint: Some(active.checkpoint_id),
        })?;
        self.save_review(session_id, None)?;
        Ok(result)
    }

    pub fn review_skip(&self, session_id: &str) -> Result<ActiveReview> {
        let _lock = self.lock(session_id)?;
        self.running_meta(session_id)?;
        let active = self.require_review(session_id)?;
        self.append(session_id, JournalKind::ReviewSkip, None)?;
        Ok(active)
    }

    fn ensure_helper(&self, session_id: &str) -> Result<MountRecord> {
        let mut record = self.load_record(session_id)?;
        if self.request(&record, ControlCommand::Ping).is_ok() {
            self.recover_publication(session_id, &record)?;
            return Ok(record);
        }
        self.stop_helper(&record);
        wait_helper_stopped(&record)?;
        detach_mount(&record.mountpoint)?;
        wait_unmounted(&record.mountpoint)?;
        fs::create_dir_all(&record.runtime_dir)?;
        fs::create_dir_all(&record.mountpoint)?;
        record.restarts += 1;
        self.spawn_helper(&mut record)?;
        save_json(&self.store(session_id).join(MOUNT_RECORD), &record)?;
        self.append(session_id, JournalKind::Recovery, None)?;
        self.recover_publication(session_id, &record)?;
        Ok(record)
    }

    fn spawn_helper(&self, record: &mut MountRecord) -> Result<()> {
        let _ = fs::remove_file(&record.ready_file);
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(record.state_dir.parent().unwrap().join("helper.log"))?;
        let mut command = Command::new(&self.helper_bin);
        command
            .arg("fs-helper")
            .arg("--source")
            .arg(if record.source.as_os_str().is_empty() {
                &self.project
            } else {
                &record.source
            })
            .arg("--mountpoint")
            .arg(&record.mountpoint)
            .arg("--state-dir")
            .arg(&record.state_dir)
            .arg("--socket")
            .arg(&record.socket)
            .arg("--token-file")
            .arg(&record.token_file)
            .arg("--ready-file")
            .arg(&record.ready_file)
            .arg("--quota-bytes")
            .arg(record.quota_bytes.to_string());
        if record.durability == DurabilityMode::Strict {
            command.arg("--durable");
        }
        if let Some(milliseconds) = record.group_commit_ms {
            command
                .arg("--group-commit-ms")
                .arg(milliseconds.to_string());
        }
        if !record.reclaim_dir.as_os_str().is_empty() {
            command.arg("--reclaim-dir").arg(&record.reclaim_dir);
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|error| Error::Backend(format!("start filesystem helper: {error}")))?;
        record.helper_pid = child.id();
        record.helper_start_ticks = process_start_ticks(child.id()).ok_or_else(|| {
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            Error::Backend("filesystem helper exited during startup".into())
        })?;
        let token = fs::read_to_string(&record.token_file)?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if record.ready_file.exists()
                && control::request(&record.socket, token.trim(), ControlCommand::Ping).is_ok()
            {
                return Ok(());
            }
            if process_start_ticks(record.helper_pid) != Some(record.helper_start_ticks) {
                return Err(Error::Backend(
                    "filesystem helper exited during startup".into(),
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.stop_helper(record);
        Err(Error::Backend(
            "filesystem helper did not become ready".into(),
        ))
    }

    fn stop_helper(&self, record: &MountRecord) {
        if process_start_ticks(record.helper_pid) == Some(record.helper_start_ticks) {
            unsafe {
                libc::kill(record.helper_pid as i32, libc::SIGTERM);
            }
        }
    }

    fn request(&self, record: &MountRecord, command: ControlCommand) -> Result<ResultValue> {
        let token = fs::read_to_string(&record.token_file)?;
        control::request(&record.socket, token.trim(), command)
            .map_err(|error| Error::Backend(format!("filesystem control: {error}")))
    }

    fn pending(&self, record: &MountRecord) -> Result<usize> {
        match self.request(record, ControlCommand::Status)? {
            ResultValue::Status(status) => Ok(status.touched_paths),
            _ => Err(Error::Backend(
                "unexpected filesystem status response".into(),
            )),
        }
    }

    fn engine_status(&self, record: &MountRecord) -> Result<deltafs_fuse::engine::EngineStatus> {
        match self.request(record, ControlCommand::Status)? {
            ResultValue::Status(status) => Ok(status),
            _ => Err(Error::Backend(
                "unexpected filesystem status response".into(),
            )),
        }
    }

    /// Hold every write to the session's view until the returned freeze is
    /// dropped. `None` when the running helper predates freezing (it was
    /// started by an older CLI); the commit then runs unfrozen, as before.
    fn freeze_writes(&self, record: &MountRecord) -> Result<Option<control::Freeze>> {
        let token = fs::read_to_string(&record.token_file)?;
        match control::freeze(&record.socket, token.trim()) {
            Ok(freeze) => Ok(Some(freeze)),
            Err(error) if error.to_string().contains("unknown variant `freeze`") => Ok(None),
            Err(error) => Err(Error::Backend(format!("filesystem freeze: {error}"))),
        }
    }

    fn engine_changes(
        &self,
        record: &MountRecord,
        from: Option<u64>,
    ) -> Result<Vec<deltafs_fuse::engine::Change>> {
        match self.request(record, ControlCommand::Diff { from })? {
            ResultValue::Diff(changes) => Ok(changes),
            _ => Err(Error::Backend("unexpected diff response".into())),
        }
    }

    fn recover_publication(&self, session_id: &str, record: &MountRecord) -> Result<()> {
        if record.mode != crate::protocol::FilesystemMode::CbcowPrivate {
            return Ok(());
        }
        let store = self.store(session_id);
        // Lock-free fast path: almost every operation has nothing to recover.
        // The state is re-read under the lock, so a racing publisher is safe.
        // retired/ persists after normal commits; only unretired entries or
        // an unreclaimed retired backlog mean there is work for recovery.
        let publish_dir_busy = std::fs::read_dir(store.join(PUBLISH_DIR))
            .map(|entries| {
                entries.flatten().any(|entry| {
                    entry.file_name() != RETIRED_DIR
                        || std::fs::read_dir(entry.path())
                            .map(|mut children| children.next().is_some())
                            .unwrap_or(false)
                })
            })
            .unwrap_or(false);
        if Publication::load(&store)?.is_none() && !publish_dir_busy {
            return Ok(());
        }
        let _publish = Lock::acquire(&publish_lock_path(&self.project)?)?;
        let strict = record.durability == DurabilityMode::Strict;
        let Some(mut publication) = Publication::load(&store)? else {
            if retire_orphans(&store)? {
                match self.request(record, ControlCommand::Reclaim)? {
                    ResultValue::Reclaiming => {}
                    _ => return Err(Error::Backend("unexpected reclaim response".into())),
                }
            }
            return Ok(());
        };
        match publication.phase {
            PublicationPhase::Prepared => {
                publication.restore(&store, &self.project)?;
                let mut accepted =
                    AcceptedIndex::open_with_durability(&store.join(ACCEPTED_INDEX), strict)?;
                accepted.refresh(&self.project, &publication.changes)?;
            }
            PublicationPhase::HostApplied => {
                let status = self.engine_status(record)?;
                let mut roll_back = false;
                if status.accepted_checkpoint == publication.engine_accepted_checkpoint {
                    // The engine has not accepted yet. Accepting now is only
                    // safe if the session is still exactly what reached the
                    // host: a process may have written since the crash, and
                    // accepting that would drop it from host and diff alike.
                    let freeze = self.freeze_writes(record)?;
                    let freeze_id = freeze.as_ref().map(control::Freeze::id);
                    let unchanged = match (publication.frozen_checkpoint, freeze_id) {
                        (Some(checkpoint), Some(_)) => self
                            .engine_changes(record, Some(checkpoint))
                            .is_ok_and(|changes| changes.is_empty()),
                        _ => false,
                    };
                    if unchanged {
                        match self.request(
                            record,
                            ControlCommand::Commit {
                                target: None,
                                freeze: freeze_id,
                            },
                        )? {
                            ResultValue::Committed(_) => {}
                            _ => return Err(Error::Backend("unexpected commit response".into())),
                        }
                    } else {
                        roll_back = true;
                    }
                }
                let mut accepted =
                    AcceptedIndex::open_with_durability(&store.join(ACCEPTED_INDEX), strict)?;
                if roll_back {
                    // Undo the host half instead: every change stays pending
                    // in the session, as if the crashed commit never ran.
                    publication.restore(&store, &self.project)?;
                } else {
                    publication.phase = PublicationPhase::EngineCommitted;
                    publication.save(&store)?;
                }
                accepted.refresh(&self.project, &publication.changes)?;
            }
            PublicationPhase::EngineCommitted => {
                let mut accepted =
                    AcceptedIndex::open_with_durability(&store.join(ACCEPTED_INDEX), strict)?;
                accepted.refresh(&self.project, &publication.changes)?;
            }
        }
        self.finish_publication(&store, record, &publication)?;
        self.append(
            session_id,
            JournalKind::Recovery,
            Some(serde_json::json!({"publication_id": publication.id})),
        )
    }

    fn finish_publication(
        &self,
        store: &Path,
        record: &MountRecord,
        publication: &Publication,
    ) -> Result<()> {
        publication.retire(store)?;
        match self.request(record, ControlCommand::Reclaim)? {
            ResultValue::Reclaiming => Ok(()),
            _ => Err(Error::Backend("unexpected reclaim response".into())),
        }
    }

    fn cleanup_start(&self, session_id: &str, record: &MountRecord) -> Result<()> {
        crate::project_lease::release(
            &crate::state_layout::leases_dir(&self.project)?,
            &self.root.join("active-cbcow"),
            session_id,
        );
        let _ = command_endpoint(record).map(|endpoint| command_executor::shutdown(&endpoint));
        self.stop_helper(record);
        detach_mount(&record.mountpoint)?;
        wait_unmounted(&record.mountpoint)?;
        wait_helper_stopped(record)?;

        SessionRegistry::update(&self.root, |registry| {
            registry
                .sessions
                .retain(|session| session.session_id != session_id);
        })?;

        let store = self.store(session_id);
        let state_root = record
            .state_dir
            .parent()
            .expect("engine state has a session root");
        for directory in [record.runtime_dir.as_path(), state_root, store.as_path()] {
            match fs::remove_dir_all(directory) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    fn policy(&self, meta: &SessionMeta) -> Result<Policy> {
        match &meta.policy_path {
            Some(path) => Policy::load(path),
            None => Ok(Policy::default_agent()),
        }
    }

    fn running_meta(&self, session_id: &str) -> Result<SessionMeta> {
        let meta = self.load_meta(session_id)?;
        if meta.status == SessionStatus::Running {
            Ok(meta)
        } else {
            Err(Error::SessionStopped(session_id.into()))
        }
    }

    fn load_meta(&self, session_id: &str) -> Result<SessionMeta> {
        let path = self.store(session_id).join(SESSION_META);
        if !path.exists() {
            return Err(Error::SessionNotFound(session_id.into()));
        }
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    fn save_meta(&self, meta: &SessionMeta) -> Result<()> {
        let store = self.store(&meta.session_id);
        save_json_with(
            &store.join(SESSION_META),
            meta,
            meta.filesystem.durability == "strict",
        )?;
        SessionRegistry::update(&self.root, |registry| registry.upsert(meta.clone()))
    }

    fn load_record(&self, session_id: &str) -> Result<MountRecord> {
        Ok(serde_json::from_slice(&fs::read(
            self.store(session_id).join(MOUNT_RECORD),
        )?)?)
    }

    fn review(&self, session_id: &str) -> Result<Option<ActiveReview>> {
        let path = self.store(session_id).join(ACTIVE_REVIEW);
        if path.exists() {
            Ok(Some(serde_json::from_slice(&fs::read(path)?)?))
        } else {
            Ok(None)
        }
    }

    fn require_review(&self, session_id: &str) -> Result<ActiveReview> {
        self.review(session_id)?
            .ok_or_else(|| Error::ReviewNotActive(session_id.into()))
    }

    fn save_review(&self, session_id: &str, review: Option<&ActiveReview>) -> Result<()> {
        let path = self.store(session_id).join(ACTIVE_REVIEW);
        match review {
            Some(review) => save_json(&path, review),
            None if path.exists() => fs::remove_file(path).map_err(Error::from),
            None => Ok(()),
        }
    }

    fn append(
        &self,
        session_id: &str,
        kind: JournalKind,
        data: Option<serde_json::Value>,
    ) -> Result<()> {
        let mut journal = Journal::open(&self.store(session_id).join("journal.jsonl"))?;
        journal.append(JournalEntry {
            ts_ms: now_ms(),
            session_id: session_id.into(),
            kind,
            data,
        })
    }

    fn publog_seen(&self, session_id: &str) -> u64 {
        fs::read_to_string(self.store(session_id).join("publog.seq"))
            .ok()
            .and_then(|raw| raw.trim().parse().ok())
            .unwrap_or(0)
    }

    fn store(&self, session_id: &str) -> PathBuf {
        self.root.join(session_id)
    }

    fn lock(&self, session_id: &str) -> Result<SessionOperationLock> {
        let session = self.exec_lock(session_id)?;
        if !self.store(session_id).join(SESSION_META).exists() {
            return Err(Error::SessionNotFound(session_id.into()));
        }
        let operation = operation_lock(&self.load_record(session_id)?)?;
        Ok(SessionOperationLock {
            _operation: operation,
            _session: session,
        })
    }

    fn exec_lock(&self, session_id: &str) -> Result<Lock> {
        Lock::acquire(&self.store(session_id).join(SESSION_LOCK))
    }
}

struct SessionOperationLock {
    _operation: command_executor::OperationLock,
    _session: Lock,
}

/// The engine and the changeset layer each define a ChangeKind; the publog
/// speaks the changeset one. Metadata-only engine changes publish as
/// modifications.
fn publog_kind(kind: &deltafs_fuse::engine::ChangeKind) -> crate::changeset::ChangeKind {
    use deltafs_fuse::engine::ChangeKind as EngineKind;
    match kind {
        EngineKind::Added => crate::changeset::ChangeKind::Added,
        EngineKind::Deleted => crate::changeset::ChangeKind::Deleted,
        EngineKind::Modified | EngineKind::Metadata => crate::changeset::ChangeKind::Modified,
    }
}

fn engine_kind(kind: crate::changeset::ChangeKind) -> deltafs_fuse::engine::ChangeKind {
    use deltafs_fuse::engine::ChangeKind as EngineKind;
    match kind {
        crate::changeset::ChangeKind::Added => EngineKind::Added,
        crate::changeset::ChangeKind::Deleted => EngineKind::Deleted,
        crate::changeset::ChangeKind::Modified => EngineKind::Modified,
    }
}

fn resolve_policy(project: &Path, policy: Option<&Path>) -> Result<Option<PathBuf>> {
    policy
        .map(|path| {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                project.join(path)
            }
            .canonicalize()
            .map_err(Error::from)
        })
        .transpose()
}

fn save_json(path: &Path, value: &impl Serialize) -> Result<()> {
    save_json_with(path, value, false)
}

fn save_json_with(path: &Path, value: &impl Serialize, durable: bool) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension("tmp");
    let mut file = File::create(&temporary)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    if durable {
        file.sync_all()?;
    }
    fs::rename(temporary, path)?;
    if durable {
        File::open(path.parent().expect("saved path has a parent"))?.sync_all()?;
    }
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8], durable: bool) -> Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    if durable {
        file.sync_all()?;
        File::open(path.parent().expect("private path has a parent"))?.sync_all()?;
    }
    Ok(())
}

fn parse_checkpoint(value: Option<&str>) -> Result<Option<u64>> {
    value
        .map(|value| {
            value
                .parse()
                .map_err(|_| Error::CheckpointNotFound(value.into()))
        })
        .transpose()
}

fn default_record_mode() -> crate::protocol::FilesystemMode {
    crate::protocol::FilesystemMode::CbcowThrough
}

fn filesystem_info(record: &MountRecord) -> FilesystemInfo {
    let mut info = filesystem_info_inner(record);
    info.degraded_protections = crate::backend::linux_sandlock::degraded_protections();
    return info;
}

fn filesystem_info_inner(record: &MountRecord) -> FilesystemInfo {
    let info = match record.mode {
        crate::protocol::FilesystemMode::CbcowThrough => FilesystemInfo::cbcow_through(
            record.mountpoint.clone(),
            record.helper_pid,
            record.restarts,
        ),
        crate::protocol::FilesystemMode::CbcowPrivate => FilesystemInfo::cbcow_private(
            record.mountpoint.clone(),
            record.helper_pid,
            record.restarts,
        ),
        crate::protocol::FilesystemMode::CopyPrivate => unreachable!("CB-CoW mount record mode"),
    };
    info.with_durability(record.durability, record.group_commit_ms)
}

/// Where a running command's process group is recorded for the fence, inside
/// the session state no command can reach.
const FENCE_RECORD: &str = "command-group.json";

/// Take the session's operation lock, then stop anything a caller that died
/// while holding it left running (see `crate::fence`).
///
/// The lock file is the one the command helper used, so a helper still
/// running from an older version and this process exclude each other.
fn operation_lock(record: &MountRecord) -> Result<command_executor::OperationLock> {
    let operation = command_executor::lock_operations(&command_endpoint(record)?)?;
    crate::fence::reap(&session_layout(record)?.state_dir.join(FENCE_RECORD))?;
    Ok(operation)
}

fn command_endpoint(record: &MountRecord) -> Result<CommandEndpoint> {
    let layout = session_layout(record)?;
    Ok(CommandEndpoint::new(
        layout.command_socket,
        layout.command_token,
        layout.command_ready,
    ))
}

/// Rebuilds the layout of a recorded session and checks the record against it.
/// A record written by a build that laid its paths out differently would
/// otherwise run with half its control plane protected, so this fails loudly
/// instead.
fn session_layout(record: &MountRecord) -> Result<SessionLayout> {
    let state_dir = record
        .state_dir
        .parent()
        .ok_or_else(|| Error::Backend("engine state has no session root".into()))?;
    let layout = SessionLayout::from_roots(state_dir.to_path_buf(), record.runtime_dir.clone());
    if record.mountpoint != layout.view
        || record.socket != layout.control_socket
        || record.ready_file != layout.control_ready
        || record.state_dir != layout.engine_dir
    {
        return Err(Error::Backend(
            "session paths no longer match the current layout; restart the session".into(),
        ));
    }
    layout.assert_disjoint()?;
    Ok(layout)
}

fn relative_path(project: &Path, path: &Path) -> Result<PathBuf> {
    let relative = if path.is_absolute() {
        path.strip_prefix(project)
            .map_err(|_| Error::Backend("path is outside project".into()))?
    } else {
        path
    };
    crate::policy::check_view_location(relative)?;
    Ok(relative.to_path_buf())
}

fn checked_mount_path(mountpoint: &Path, relative: &Path) -> Result<PathBuf> {
    let mut current = mountpoint.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            continue;
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(Error::Backend("path crosses a symlink".into()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => return Err(Error::Io(error)),
        }
    }
    Ok(mountpoint.join(relative))
}

fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_name = stat.rsplit_once(')')?.1;
    let mut fields = after_name.split_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") {
        unsafe {
            libc::waitpid(pid as i32, std::ptr::null_mut(), libc::WNOHANG);
        }
        return None;
    }
    fields.nth(18)?.parse().ok()
}

fn wait_helper_stopped(record: &MountRecord) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline
        && process_start_ticks(record.helper_pid) == Some(record.helper_start_ticks)
    {
        thread::sleep(Duration::from_millis(10));
    }
    if process_start_ticks(record.helper_pid) == Some(record.helper_start_ticks) {
        Err(Error::Backend(
            "filesystem helper did not stop during cleanup".into(),
        ))
    } else {
        Ok(())
    }
}

fn detach_mount(mountpoint: &Path) -> Result<()> {
    let path = CString::new(mountpoint.as_os_str().as_bytes())
        .map_err(|_| Error::Backend("mountpoint contains a null byte".into()))?;
    if unsafe { libc::umount2(path.as_ptr(), libc::MNT_DETACH) } == 0 || !is_mounted(mountpoint) {
        return Ok(());
    }
    let program = deltafs_fuse::doctor::inspect()
        .fusermount
        .ok_or_else(|| Error::Backend("fusermount is unavailable".into()))?;
    let status = Command::new(program).arg("-uz").arg(mountpoint).status()?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::Backend("failed to detach stale FUSE mount".into()))
    }
}

fn wait_unmounted(mountpoint: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && is_mounted(mountpoint) {
        thread::sleep(Duration::from_millis(10));
    }
    if is_mounted(mountpoint) {
        Err(Error::Backend("FUSE mount did not detach".into()))
    } else {
        Ok(())
    }
}

fn is_mounted(mountpoint: &Path) -> bool {
    let target = mountpoint.to_string_lossy();
    fs::read_to_string("/proc/self/mountinfo").is_ok_and(|mounts| {
        mounts.lines().any(|line| {
            line.split_whitespace()
                .nth(4)
                .is_some_and(|path| path == target)
        })
    })
}

fn maybe_crash(point: &str) {
    if cfg!(debug_assertions) && std::env::var("DELTABOX_TEST_CRASH_AT").as_deref() == Ok(point) {
        std::process::abort();
    }
}
