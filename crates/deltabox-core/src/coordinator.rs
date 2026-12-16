use crate::error::{Error, Result};
use crate::protocol::{
    AbortParams, AbortResult, ActiveReview, CheckpointInfo, CheckpointParams, CommitParams,
    CommitResult, DiffParams, DiffResult, DurabilityMode, ExecParams, ExecResult, FilesystemMode,
    FsReadResult, ReviewBeginParams, SessionInfo, SessionStatus, SessionSummary,
};
#[cfg(not(windows))]
use crate::session::SessionMeta;
#[cfg(not(windows))]
use crate::state_layout::state_root;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Command execution behavior selected once when a coordinator is embedded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CommandExecutionMode {
    /// Preserve the existing per-platform sandbox helper path.
    #[default]
    Sandboxed,
    /// Spawn commands directly with the embedding process environment.
    Trusted,
}

/// Immutable coordinator configuration, safe to share across worker tasks.
#[derive(Debug, Clone, Default)]
pub struct CoordinatorOptions {
    pub helper_bin: Option<PathBuf>,
    pub command_execution: CommandExecutionMode,
    /// Explicit engine state base for embedded callers.
    pub state_dir: Option<PathBuf>,
    /// Explicit ephemeral runtime base for embedded callers.
    pub runtime_dir: Option<PathBuf>,
    /// Keep routing and backend session state resident for an in-process host.
    pub embedded_fast: bool,
    /// Attach this process as the owner of every session it starts or adopts.
    pub attach_sessions: bool,
}

pub struct SessionCoordinator {
    project: PathBuf,
    attach_sessions: bool,
    command_execution: CommandExecutionMode,
    /// Owner locks for the sessions this process is attached to.
    owners: Mutex<HashMap<String, crate::owner::OwnerGuard>>,
    #[cfg(windows)]
    windows_cbcow: crate::windows_cbcow::Manager,
    #[cfg(target_os = "linux")]
    cbcow: crate::linux_cbcow::Manager,
    #[cfg(target_os = "macos")]
    macos_cbcow: crate::macos_cbcow::Manager,
}

macro_rules! dispatch_manager {
    ($self:expr, $method:ident ( $($arg:expr),* $(,)? )) => {{
        #[cfg(target_os = "linux")]
        {
            $self.cbcow.$method($($arg),*)
        }
        #[cfg(target_os = "macos")]
        {
            $self.macos_cbcow.$method($($arg),*)
        }
        #[cfg(windows)]
        {
            $self.windows_cbcow.$method($($arg),*)
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        {
            let _ = ($($arg),*);
            Err(Error::Unsupported(
                "cbcow-through is unsupported on this platform".into(),
            ))
        }
    }};
}

impl SessionCoordinator {
    pub fn new(project: &Path, worker_bin: Option<PathBuf>) -> Result<Self> {
        Self::new_with_options(
            project,
            CoordinatorOptions {
                helper_bin: worker_bin,
                ..CoordinatorOptions::default()
            },
        )
    }

    pub fn new_with_options(project: &Path, options: CoordinatorOptions) -> Result<Self> {
        let project = project.canonicalize()?;
        let attach_sessions = options.attach_sessions;
        let command_execution = options.command_execution;
        let helper_bin = options
            .helper_bin
            .clone()
            .unwrap_or(std::env::current_exe()?);
        #[cfg(target_os = "linux")]
        let cbcow = crate::linux_cbcow::Manager::new_with_execution_mode(
            &project,
            helper_bin.clone(),
            options.command_execution,
            options.state_dir.clone(),
            options.runtime_dir.clone(),
            options.embedded_fast,
        )?;
        #[cfg(target_os = "macos")]
        let macos_cbcow = crate::macos_cbcow::Manager::new_with_execution_mode(
            &project,
            helper_bin,
            options.command_execution,
            options.state_dir,
            options.embedded_fast,
        )?;
        #[cfg(windows)]
        let windows_cbcow = crate::windows_cbcow::Manager::new_with_options(
            &project,
            CoordinatorOptions {
                helper_bin: Some(helper_bin),
                ..options
            },
        )?;
        Ok(Self {
            project,
            attach_sessions,
            command_execution,
            owners: Mutex::new(HashMap::new()),
            #[cfg(windows)]
            windows_cbcow,
            #[cfg(target_os = "linux")]
            cbcow,
            #[cfg(target_os = "macos")]
            macos_cbcow,
        })
    }

    pub fn start(
        &self,
        policy: Option<&Path>,
        requested: Option<FilesystemMode>,
        require_requested: bool,
    ) -> Result<SessionInfo> {
        self.start_with_durability(
            policy,
            requested,
            require_requested,
            DurabilityMode::Fast,
            None,
        )
    }

    pub fn start_with_durability(
        &self,
        policy: Option<&Path>,
        requested: Option<FilesystemMode>,
        _require_requested: bool,
        durability: DurabilityMode,
        group_commit_ms: Option<u64>,
    ) -> Result<SessionInfo> {
        if group_commit_ms.is_some() && durability != DurabilityMode::Strict {
            return Err(Error::InvalidDurability(
                "group_commit_ms requires strict durability".into(),
            ));
        }
        if group_commit_ms == Some(0) {
            return Err(Error::InvalidDurability(
                "group_commit_ms must be greater than zero".into(),
            ));
        }
        let requested = requested.unwrap_or(FilesystemMode::CbcowThrough);
        crate::capabilities::PlatformCapabilities::current(requested, self.command_execution)
            .check_start(durability, group_commit_ms)?;
        let info = self.start_cbcow(policy, requested, durability, group_commit_ms)?;
        if self.attach_sessions {
            let attached = self.session_store(&info.session_id).and_then(|store| {
                crate::owner::try_attach(&store)?.ok_or_else(|| {
                    Error::SessionBusy(format!("{}: owner lock already held", info.session_id))
                })
            });
            match attached {
                Ok(guard) => {
                    self.owners_map().insert(info.session_id.clone(), guard);
                }
                Err(error) => {
                    let _ = self.stop(&info.session_id);
                    return Err(error);
                }
            }
        }
        Ok(info)
    }

    pub fn adopt(&self, session_id: &str) -> Result<SessionInfo> {
        if !self.attach_sessions {
            return Err(Error::Unsupported(
                "adopting a session requires a coordinator with attach_sessions".into(),
            ));
        }
        if self.owners_map().contains_key(session_id) {
            return self.status(session_id);
        }
        let store = self.session_store(session_id)?;
        if !self.is_running(session_id)? {
            return Err(Error::SessionStopped(session_id.into()));
        }
        match crate::owner::probe(&store) {
            crate::owner::Ownership::Detached => {
                return Err(Error::SessionBusy(format!(
                    "{session_id} is a detached session; manage it with the CLI"
                )))
            }
            crate::owner::Ownership::Attached { pid } => {
                return Err(Error::SessionBusy(format!(
                    "{session_id} is owned by live process {}",
                    pid.map_or_else(|| "(unknown pid)".into(), |pid| pid.to_string())
                )))
            }
            crate::owner::Ownership::Orphaned { .. } => {}
        }
        let guard = crate::owner::try_attach(&store)?.ok_or_else(|| {
            Error::SessionBusy(format!("{session_id} was adopted by another process"))
        })?;
        self.owners_map().insert(session_id.into(), guard);
        self.status(session_id)
    }

    pub fn orphaned_sessions(&self) -> Result<Vec<String>> {
        let mut orphans: Vec<String> = self
            .list_sessions()?
            .into_iter()
            .filter(|s| s.orphaned)
            .map(|s| s.session_id)
            .collect();
        orphans.sort();
        Ok(orphans)
    }

    fn owners_map(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<String, crate::owner::OwnerGuard>> {
        self.owners.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sessions_root(&self) -> Result<PathBuf> {
        #[cfg(windows)]
        return Ok(self.windows_cbcow.sessions_root().to_path_buf());
        #[cfg(not(windows))]
        state_root(&self.project)
    }

    pub fn list_project_sessions(project: &Path) -> Result<Vec<SessionSummary>> {
        let project = project.canonicalize()?;
        if !project.is_dir() {
            return Err(Error::Backend("project must be a directory".into()));
        }
        #[cfg(not(windows))]
        let root = crate::state_layout::existing_state_root(&project)?;
        #[cfg(windows)]
        let root = crate::windows_cbcow::existing_sessions_root(&project)?;
        match root {
            Some(root) => read_sessions(&root, &project),
            None => Ok(Vec::new()),
        }
    }

    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        read_sessions(&self.sessions_root()?, &self.project)
    }

    fn session_store(&self, session_id: &str) -> Result<PathBuf> {
        uuid::Uuid::parse_str(session_id)
            .map_err(|_| Error::SessionNotFound(session_id.into()))?;
        Ok(self.sessions_root()?.join(session_id))
    }

    fn is_running(&self, session_id: &str) -> Result<bool> {
        let path = self.session_store(session_id)?.join("session.json");
        let raw = std::fs::read(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                Error::SessionNotFound(session_id.into())
            } else {
                Error::Io(error)
            }
        })?;
        let record: serde_json::Value = serde_json::from_slice(&raw)?;
        Ok(record.get("status").and_then(|s| s.as_str()) == Some("running"))
    }

    pub fn status(&self, session_id: &str) -> Result<SessionInfo> {
        let mut info = dispatch_manager!(self, status(session_id))?;
        if info.status == SessionStatus::Running {
            if let Ok(store) = self.session_store(session_id) {
                info.orphaned = matches!(
                    crate::owner::probe(&store),
                    crate::owner::Ownership::Orphaned { .. }
                );
            }
        }
        Ok(info)
    }

    pub fn stop(&self, session_id: &str) -> Result<SessionInfo> {
        let info = dispatch_manager!(self, stop(session_id))?;
        self.owners_map().remove(session_id);
        Ok(info)
    }

    pub fn remove_stopped(&self, session_id: &str) -> Result<()> {
        dispatch_manager!(self, remove_stopped(session_id))
    }

    pub fn exec(&self, params: ExecParams) -> Result<ExecResult> {
        dispatch_manager!(self, exec(params))
    }

    pub fn read_file(&self, session_id: &str, path: &Path) -> Result<FsReadResult> {
        dispatch_manager!(self, read_file(session_id, path))
    }

    pub fn read_file_bytes(&self, session_id: &str, path: &Path) -> Result<Vec<u8>> {
        dispatch_manager!(self, read_file_bytes(session_id, path))
    }

    pub fn write_file(&self, session_id: &str, path: &Path, content: Vec<u8>) -> Result<()> {
        self.write_file_bytes(session_id, path, &content)
    }

    pub fn write_file_bytes(&self, session_id: &str, path: &Path, content: &[u8]) -> Result<()> {
        dispatch_manager!(self, write_file_bytes(session_id, path, content))
    }

    pub fn record_file_changes(&self, session_id: &str, paths: &[PathBuf]) -> Result<()> {
        dispatch_manager!(self, record_file_changes(session_id, paths))
    }

    pub fn checkpoint(&self, params: CheckpointParams) -> Result<CheckpointInfo> {
        dispatch_manager!(self, checkpoint(params))
    }

    pub fn diff(&self, params: DiffParams) -> Result<DiffResult> {
        dispatch_manager!(self, diff(params))
    }

    pub fn commit(&self, params: CommitParams) -> Result<CommitResult> {
        dispatch_manager!(self, commit(params))
    }

    pub fn abort(&self, params: AbortParams) -> Result<AbortResult> {
        dispatch_manager!(self, abort(params))
    }

    pub fn begin_review(&self, params: ReviewBeginParams) -> Result<ActiveReview> {
        dispatch_manager!(self, begin_review(params))
    }

    pub fn review_status(&self, session_id: &str) -> Result<Option<ActiveReview>> {
        dispatch_manager!(self, review_status(session_id))
    }

    pub fn review_diff(&self, session_id: &str) -> Result<DiffResult> {
        dispatch_manager!(self, review_diff(session_id))
    }

    pub fn review_commit(&self, session_id: &str) -> Result<CommitResult> {
        dispatch_manager!(self, review_commit(session_id))
    }

    pub fn review_abort(&self, session_id: &str) -> Result<AbortResult> {
        dispatch_manager!(self, review_abort(session_id))
    }

    pub fn review_skip(&self, session_id: &str) -> Result<ActiveReview> {
        dispatch_manager!(self, review_skip(session_id))
    }

    #[cfg(target_os = "linux")]
    fn start_cbcow(
        &self,
        policy: Option<&Path>,
        requested: FilesystemMode,
        durability: DurabilityMode,
        group_commit_ms: Option<u64>,
    ) -> Result<SessionInfo> {
        let report = deltafs_fuse::doctor::inspect();
        if !report.mount_ready {
            return Err(Error::Unsupported(report.notes.join("; ")));
        }
        self.cbcow
            .start(policy, requested, durability, group_commit_ms)
    }

    #[cfg(target_os = "macos")]
    fn start_cbcow(
        &self,
        policy: Option<&Path>,
        requested: FilesystemMode,
        durability: DurabilityMode,
        group_commit_ms: Option<u64>,
    ) -> Result<SessionInfo> {
        self.macos_cbcow
            .start(policy, requested, durability, group_commit_ms)
    }

    #[cfg(windows)]
    fn start_cbcow(
        &self,
        policy: Option<&Path>,
        requested: FilesystemMode,
        durability: DurabilityMode,
        group_commit_ms: Option<u64>,
    ) -> Result<SessionInfo> {
        self.windows_cbcow
            .start(policy, requested, durability, group_commit_ms)
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    fn start_cbcow(
        &self,
        _policy: Option<&Path>,
        _requested: FilesystemMode,
        _durability: DurabilityMode,
        _group_commit_ms: Option<u64>,
    ) -> Result<SessionInfo> {
        Err(Error::Unsupported(
            "cbcow-through is unavailable on this platform".into(),
        ))
    }
}

fn read_sessions(root: &Path, project: &Path) -> Result<Vec<SessionSummary>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut sessions = Vec::new();
    for entry in entries.flatten() {
        let store = entry.path();
        let Some(id) = store.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if uuid::Uuid::parse_str(id).is_err() {
            continue;
        }
        let Ok(raw) = std::fs::read(store.join("session.json")) else {
            continue;
        };
        let Some(mut summary) = parse_summary(&raw) else {
            continue;
        };
        if summary.session_id != id || summary.project != project {
            continue;
        }
        if summary.status == SessionStatus::Running {
            summary.orphaned = matches!(
                crate::owner::probe(&store),
                crate::owner::Ownership::Orphaned { .. }
            );
        }
        sessions.push(summary);
    }
    sessions.sort_by(|a, b| {
        a.started_at_ms
            .cmp(&b.started_at_ms)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Ok(sessions)
}

#[cfg(not(windows))]
fn parse_summary(raw: &[u8]) -> Option<SessionSummary> {
    let meta: SessionMeta = serde_json::from_slice(raw).ok()?;
    Some(SessionSummary {
        session_id: meta.session_id,
        project: meta.project,
        started_at_ms: meta.started_at_ms,
        status: meta.status,
        orphaned: false,
        resolved_fs_mode: meta.filesystem.resolved_fs_mode,
        durability: meta.filesystem.durability,
    })
}

#[cfg(windows)]
fn parse_summary(raw: &[u8]) -> Option<SessionSummary> {
    let meta: crate::windows::engine::Manifest = serde_json::from_slice(raw).ok()?;
    let durability = match meta.durability {
        DurabilityMode::Fast => "process-crash",
        DurabilityMode::Strict => "strict",
    };
    Some(SessionSummary {
        session_id: meta.session_id,
        project: meta.source,
        started_at_ms: meta.started_at_ms,
        status: meta.status,
        orphaned: false,
        resolved_fs_mode: meta.fs_mode,
        durability: durability.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn through_session_routes_after_coordinator_reopen() {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("tracked.txt"), "accepted").unwrap();
        let first = SessionCoordinator::new(project.path(), None).unwrap();
        let started = first
            .start(None, Some(FilesystemMode::CbcowThrough), true)
            .unwrap();
        assert_eq!(
            started.filesystem.resolved_fs_mode,
            FilesystemMode::CbcowThrough
        );
        drop(first);

        let reopened = SessionCoordinator::new(project.path(), None).unwrap();
        let status = reopened.status(&started.session_id).unwrap();
        assert_eq!(status.session_id, started.session_id);
        assert_eq!(
            status.filesystem.resolved_fs_mode,
            FilesystemMode::CbcowThrough
        );
        assert_eq!(status.filesystem.fallback_reason, None);
        reopened.stop(&started.session_id).unwrap();
    }
}
