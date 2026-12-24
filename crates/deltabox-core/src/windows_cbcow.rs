//! Windows session backend: WinFsp lifecycle and native copy-private storage.
use crate::protocol::*;
use crate::windows::engine::{now_ms,write_json,Engine,Manifest,Savepoint};
use crate::windows::copy_private;
use crate::windows::helper;
use crate::backend::windows_mxc::MxcBackend;
use crate::{Error, Result};
use base64::Engine as _;
use serde::de::DeserializeOwned;
use sha2::{Digest,Sha256};
use std::fs;
use std::path::{Path,PathBuf};
use std::time::{Duration,Instant};

use crate::coordinator::{CommandExecutionMode, CoordinatorOptions};
pub struct Manager { project: PathBuf,state: PathBuf,runtime: PathBuf,helper_bin: PathBuf,command_execution: CommandExecutionMode,created_state_dirs: Vec<PathBuf> }

pub(crate) fn existing_sessions_root(project: &Path) -> Result<Option<PathBuf>> {
    let base = match std::env::var_os("DELTABOX_STATE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or_else(|| Error::Backend("LOCALAPPDATA unavailable".into()))?).join("deltabox-lite").join("state"),
    };
    if !base.exists() { return Ok(None); }
    let base = base.canonicalize()?;
    let (a, b) = (base.to_string_lossy().to_lowercase(), project.to_string_lossy().to_lowercase());
    if a == b || a.starts_with(&(b + "\\")) { return Err(Error::Backend("Windows state and runtime must be outside the project".into())); }
    let key = format!("{:x}", Sha256::digest(project.to_string_lossy().to_lowercase().as_bytes()));
    Ok(Some(base.join("projects").join(&key[..32])))
}

impl Manager {
    pub fn new_with_options(project: &Path,options: CoordinatorOptions) -> Result<Self> {
        let project=project.canonicalize()?;
        if !project.is_dir() { return Err(Error::Backend("project must be a directory".into())); }
        let local=std::env::var_os("LOCALAPPDATA").map(PathBuf::from).ok_or_else(||Error::Backend("LOCALAPPDATA unavailable".into()))?.join("deltabox-lite");
        let base=options.state_dir.or_else(||std::env::var_os("DELTABOX_STATE_DIR").map(PathBuf::from)).unwrap_or_else(||local.join("state"));
        let runtime=options.runtime_dir.or_else(||std::env::var_os("DELTABOX_RUNTIME_DIR").map(PathBuf::from)).unwrap_or_else(||local.join("runtime"));
        let mut created_state_dirs=crate::windows::durability::missing_directories(&base);
        fs::create_dir_all(&base)?;fs::create_dir_all(&runtime)?;
        let (base,runtime)=(base.canonicalize()?,runtime.canonicalize()?);
        let inside=|a:&Path,b:&Path| { let (a,b)=(a.to_string_lossy().to_lowercase(),b.to_string_lossy().to_lowercase());a==b||a.starts_with(&(b+"\\")) };
        if inside(&base,&project)||inside(&runtime,&project)||inside(&runtime,&base) {
            return Err(Error::Backend("Windows state and runtime must be outside the project; runtime must also be outside state".into()));
        }
        let key=format!("{:x}",Sha256::digest(project.to_string_lossy().to_lowercase().as_bytes()));
        let state=base.join("projects").join(&key[..32]);created_state_dirs.extend(crate::windows::durability::missing_directories(&state));fs::create_dir_all(&state)?;
        Ok(Self { project,state,runtime,helper_bin:options.helper_bin.unwrap_or(std::env::current_exe()?),command_execution:options.command_execution,created_state_dirs })
    }
    /// Directory holding every session store of this project.
    pub(crate) fn sessions_root(&self)->&Path {&self.state}
    pub(crate) fn store(&self,id:&str)->Result<PathBuf> {
        uuid::Uuid::parse_str(id).map_err(|_|Error::SessionNotFound(id.into()))?;
        Ok(self.state.join(id))
    }
    fn manifest(&self,id:&str)->Result<Manifest> {
        let m:Manifest=serde_json::from_slice(&fs::read(self.store(id)?.join("session.json")).map_err(|e|if e.kind()==std::io::ErrorKind::NotFound {Error::SessionNotFound(id.into())} else {e.into()})?)?;
        if m.source!=self.project || m.session_id!=id {return Err(Error::Backend("Windows session identity mismatch".into()));}
        Ok(m)
    }
    /// Read the persisted mode without starting a helper or recovering the engine.
    pub(crate) fn session_mode(&self, id: &str) -> Result<FilesystemMode> {
        Ok(self.manifest(id)?.fs_mode)
    }

    pub fn start(&self, policy: Option<&Path>, mode: FilesystemMode, durability: DurabilityMode, group: Option<u64>) -> Result<SessionInfo> {
        if mode == FilesystemMode::CopyPrivate {
            return Err(Error::Unsupported("use start_copy_private for copy-private sessions".into()));
        }
        crate::capabilities::PlatformCapabilities::current(mode,self.command_execution).check_start(durability,group)?;
        crate::winfsp::ensure_available()?;
        if durability==DurabilityMode::Strict {
            crate::windows::durability::qualify(&self.project)?;
            crate::windows::durability::qualify(&self.state)?;
            crate::windows::durability::persist_directories(&self.created_state_dirs)?;
        }
        if self.command_execution == CommandExecutionMode::Sandboxed {
            MxcBackend::available()?;
        }
        let _admission=helper::lock(&self.state.join("project.lock"),Duration::from_secs(30))?;
        self.check_through_owner()?;
        let active=self.state.join("active.json");
        // Private sessions share admission; a through writer remains exclusive.
        if mode == FilesystemMode::CbcowThrough {
            for entry in fs::read_dir(&self.state)? {
                let entry = entry?;
                if !entry.path().join("session.json").is_file() { continue; }
                let mut m: Manifest = serde_json::from_slice(&fs::read(entry.path().join("session.json"))?)?;
                // A copy-private start that died before its copy finished has
                // no accepted.json and nobody holding its operation lock. The
                // lock is taken first: a start finishing in between would
                // otherwise be marked dead.
                if m.status != SessionStatus::Stopped && m.fs_mode == FilesystemMode::CopyPrivate {
                    if let Ok(_operation) = helper::lock(&entry.path().join("operation.lock"), Duration::ZERO) {
                        if !entry.path().join("accepted.json").exists() {
                            m.status = SessionStatus::Stopped;
                            // The failed start may be removing its store right now.
                            let _ = write_json(&entry.path().join("session.json"), &m);
                            continue;
                        }
                    }
                }
                if m.status != SessionStatus::Stopped {
                    if matches!(crate::owner::probe(&entry.path()), crate::owner::Ownership::Orphaned { .. }) {
                        return Err(Error::SessionOrphaned(m.session_id));
                    }
                    return Err(Error::SessionBusy(format!("session {} owns this project; stop it first", m.session_id)));
                }
            }
        }
        let id=uuid::Uuid::new_v4().to_string();let checkpoint=uuid::Uuid::new_v4().to_string();
        let store=self.store(&id)?;
        let views=self.runtime.join("views");let scratch=self.runtime.join("scratch").join(&id);
        fs::create_dir_all(&views)?;fs::create_dir_all(&scratch)?;
        let manifest=Manifest {
            version:1,session_id:id.clone(),source:self.project.clone(),fs_mode:mode,trusted:self.command_execution==CommandExecutionMode::Trusted,durability,live:None,view:views.join(&id),scratch,
            token:format!("{}{}",uuid::Uuid::new_v4(),uuid::Uuid::new_v4()),started_at_ms:now_ms(),status:SessionStatus::Running,
            policy:match policy {Some(path)=>crate::policy::Policy::load(path)?,None=>crate::policy::Policy::default_agent()},
            next_id:1,accepted:checkpoint.clone(),checkpoints:vec![Savepoint {info:CheckpointInfo {id:checkpoint,label:Some("initial".into()),created_at_ms:now_ms(),change_count:0,committed:true},cursor:0}],review:None,rollback:None,
        };
        Engine::create(&store,manifest)?;
        if mode == FilesystemMode::CbcowThrough { write_json(&active,&id)?; }
        let result=self.status(&id);
        if result.is_err() {
            // No command has been dispatched, so a failed mount owns no host mutations.
            if mode == FilesystemMode::CbcowThrough { let _=fs::remove_file(&active); }
            let mut failed = self.manifest(&id)?;
            failed.status = SessionStatus::Stopped;
            crate::windows::engine::write_json_durable(&store.join("session.json"), &failed, failed.durable())?;
        }
        result
    }

    /// A running through session owns the project. Call under `project.lock`.
    fn check_through_owner(&self)->Result<()> {
        let active=self.state.join("active.json");
        if active.exists() {
            let id:String=serde_json::from_slice(&fs::read(&active)?)?;
            if self.manifest(&id)?.status==SessionStatus::Stopped {fs::remove_file(&active)?;}
            // The owner died without stopping: the session keeps its changes
            // and its claim until a new owner adopts it and commits or aborts.
            else if matches!(crate::owner::probe(&self.store(&id)?), crate::owner::Ownership::Orphaned { .. }) {return Err(Error::SessionOrphaned(id));}
            else {return Err(Error::SessionBusy(format!("through session {id} owns this project; stop or recover it first")));}
        }
        Ok(())
    }

    /// Copy-private copies the project into a private working tree and needs
    /// no WinFsp mount or helper process. Like cbcow-private it shares
    /// admission, so it waits for a through session but does not block siblings.
    pub(crate) fn start_copy_private(&self,policy:Option<&Path>)->Result<SessionInfo> {
        crate::capabilities::PlatformCapabilities::current(FilesystemMode::CopyPrivate,self.command_execution).check_start(DurabilityMode::Fast,None)?;
        let policy=match policy {Some(path)=>crate::policy::Policy::load(path)?,None=>crate::policy::Policy::default_agent()};
        MxcBackend::check_network_policy(&policy)?;
        let id=uuid::Uuid::new_v4().to_string();
        let store=self.store(&id)?;
        // The working copy lives under runtime, outside the state tree the sandbox denies.
        let live=self.runtime.join("live").join(&id);
        let scratch=self.runtime.join("scratch").join(&id);
        let mut manifest=Manifest {
            version:1,session_id:id.clone(),source:self.project.clone(),fs_mode:FilesystemMode::CopyPrivate,trusted:false,durability:DurabilityMode::Fast,
            live:Some(live.clone()),view:live.clone(),scratch:scratch.clone(),token:String::new(),started_at_ms:now_ms(),status:SessionStatus::Running,
            policy,next_id:1,accepted:"accepted".into(),checkpoints:Vec::new(),review:None,rollback:None,
        };
        let starting={
            // Admission only: the session record is written under project.lock,
            // so a through start sees it, and the copy below runs without
            // holding the lock other starts and stops wait on.
            let _admission=helper::lock(&self.state.join("project.lock"),Duration::from_secs(30))?;
            self.check_through_owner()?;
            fs::create_dir_all(&store)?;fs::create_dir_all(&scratch)?;
            write_json(&store.join("session.json"),&manifest)?;
            // Held until the copy is done, so nobody opens a half-built
            // session, and a through start can tell a live start from a dead one.
            helper::lock(&store.join("operation.lock"),Duration::ZERO)?
        };
        let copied=copy_private::initialize(&store,&manifest);
        drop(starting);
        let started=copied.and_then(|()| copy_private::Session::open(&store)?.info());
        if started.is_err() {
            // Nothing was published; drop the copies and the record. If a copy
            // cannot be removed yet, the record stays (stopped) so a later
            // removal finds the copy instead of orphaning it.
            let copies=crate::windows::engine::remove(&live).is_ok() && crate::windows::engine::remove(&scratch).is_ok();
            if !copies || crate::windows::engine::remove(&store).is_err() {
                manifest.status=SessionStatus::Stopped;
                let _=write_json(&store.join("session.json"),&manifest);
            }
        }
        started
    }

    /// Copy-private sessions are served in this process; `None` for cbcow.
    fn copy_session(&self,id:&str)->Result<Option<copy_private::Session>> {
        if self.manifest(id)?.fs_mode!=FilesystemMode::CopyPrivate {return Ok(None);}
        copy_private::Session::open(&self.store(id)?).map(Some)
    }

    fn ensure_helper(&self,id:&str)->Result<()> {
        let store=self.store(id)?;
        let manifest=self.manifest(id)?;
        if manifest.status==SessionStatus::Stopped {return Err(Error::SessionStopped(id.into()));}
        let _startup=helper::lock(&store.join("startup.lock"),Duration::from_secs(30))?;
        match helper::lock(&store.join("helper.lock"),Duration::ZERO) {
            Err(Error::Io(e)) if matches!(e.raw_os_error(),Some(32|33)) => return Ok(()),
            Err(e)=>return Err(e),Ok(lease)=>drop(lease),
        }
        let _=fs::remove_file(store.join("ready.json"));
        let child=spawn_helper(&self.helper_bin,&store)?;
        let deadline=Instant::now()+Duration::from_secs(30);
        while Instant::now()<deadline {
            if store.join("ready.json").exists() {return Ok(());}
            let mut exit=0;
            if unsafe { windows_sys::Win32::System::Threading::GetExitCodeProcess(child.0,&mut exit) } == 0 {return Err(std::io::Error::last_os_error().into());}
            if exit!=259 {
                let log_path=store.join("helper.log");
                let log_detail=fs::read_to_string(&log_path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                return Err(Error::FilesystemUnavailable(match log_detail {
                    Some(detail) => format!("Windows filesystem helper exited with {exit}: {detail}"),
                    None => format!("Windows filesystem helper exited with {exit}; see {}",log_path.display()),
                }));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        // The helper owns no workload at startup; do not leave a late mount after a failed start.
        unsafe { windows_sys::Win32::System::Threading::TerminateProcess(child.0,1); }
        Err(Error::FilesystemUnavailable("Windows filesystem helper startup timed out".into()))
    }
    fn call<T:DeserializeOwned>(&self,id:&str,method:Method)->Result<T> {
        self.manifest(id)?;
        let store=self.store(id)?;
        let _operation=helper::lock(&store.join("operation.lock"),Duration::from_secs(660))?;
        self.ensure_helper(id)?;
        serde_json::from_value(helper::request(&store,method)?).map_err(Into::into)
    }
    pub fn status(&self,id:&str)->Result<SessionInfo> {
        if let Some(session)=self.copy_session(id)? {return session.info();}
        let m=self.manifest(id)?;
        if m.status==SessionStatus::Stopped {return helper::session_info(&Engine::open(&self.store(id)?)?,None);}
        self.call(id,Method::SessionStatus(SessionStatusParams {session_id:id.into()}))
    }
    pub fn stop(&self,id:&str)->Result<SessionInfo> {
        if self.manifest(id)?.fs_mode==FilesystemMode::CopyPrivate {return copy_private::stop(&self.store(id)?);}
        let info=if self.manifest(id)?.status==SessionStatus::Stopped {self.status(id)?} else {self.call(id,Method::SessionStop(SessionStopParams {session_id:id.into()}))?};
        let _admission=helper::lock(&self.state.join("project.lock"),Duration::from_secs(30))?;
        let active=self.state.join("active.json");
        if active.exists() {
            let owner:String=serde_json::from_slice(&fs::read(&active)?)?;
            if owner==id {fs::remove_file(active)?;}
        }
        Ok(info)
    }
    pub fn remove_stopped(&self,id:&str)->Result<()> {
        let m=self.manifest(id)?;
        if m.status!=SessionStatus::Stopped {return Err(Error::SessionBusy(id.into()));}
        if m.fs_mode==FilesystemMode::CopyPrivate {
            let store=self.store(id)?;
            // Under the session's operation lock, so no concurrent open can
            // recover a stale marker and rebuild the working copy meanwhile.
            // The working copy and scratch live under runtime, outside the
            // store. Remove them first, so a failure leaves a record to retry;
            // then the markers, so nothing is left for a later open to redo.
            let operation=helper::lock(&store.join("operation.lock"),Duration::from_secs(30))
                .map_err(|_| Error::SessionBusy(format!("{id}: another operation on this session is running")))?;
            copy_private::check_removable(&store,&m,&self.runtime)?;
            if let Some(live)=&m.live {crate::windows::engine::remove(live)?;}
            crate::windows::engine::remove(&m.scratch)?;
            for name in ["pending.json","exec-backup"] {crate::windows::engine::remove(&store.join(name))?;}
            drop(operation);
        }
        let store=self.store(id)?;
        for _ in 0..19 {
            match crate::windows::engine::remove(&store) {
                Err(Error::Io(error)) if matches!(error.raw_os_error(),Some(32|145)) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => return result,
            }
        }
        crate::windows::engine::remove(&store)
    }
    pub fn exec(&self,p:ExecParams)->Result<ExecResult> {
        let id=p.session_id.clone();
        if let Some(mut session)=self.copy_session(&id)? {return session.exec(p);}
        // The command runs here, in the caller, as on Linux and macOS: its
        // output streams to `spawn()`, its pid is reported, and a cancel ends
        // it in this process. The helper only serves the WinFsp view and the
        // transaction boundaries around the command. The operation lock is
        // held throughout, so commit, abort and checkpoint wait for the
        // command and its closing boundary.
        let store=self.store(&id)?;
        let _operation=helper::lock(&store.join("operation.lock"),Duration::from_secs(660))?;
        self.ensure_helper(&id)?;
        helper::boundary(&store)?;
        let manifest=self.manifest(&id)?;
        let result=if manifest.trusted {
            MxcBackend::execute_trusted(&manifest,p)
        } else {
            MxcBackend::execute(&manifest,p,&store)
        };
        // The closing boundary runs whatever the command did, a cancel
        // included; a failed boundary outranks the command's result.
        helper::boundary(&store)?;
        result
    }
    pub fn read_file(&self,id:&str,path:&Path)->Result<FsReadResult> {
        if let Some(mut session)=self.copy_session(id)? {return session.read_file(path);}
        self.call(id,Method::FsRead(FsReadParams {session_id:id.into(),path:path.into()}))
    }
    pub fn read_file_bytes(&self,id:&str,path:&Path)->Result<Vec<u8>> {
        base64::engine::general_purpose::STANDARD.decode(self.read_file(id,path)?.content_base64).map_err(|e|Error::Backend(e.to_string()))
    }
    pub fn write_file(&self,id:&str,path:&Path,content:Vec<u8>)->Result<()> {self.write_file_bytes(id,path,&content)}
    pub fn write_file_bytes(&self,id:&str,path:&Path,content:&[u8])->Result<()> {
        if let Some(mut session)=self.copy_session(id)? {return session.write_file(path,content);}
        let _:serde_json::Value=self.call(id,Method::FsWrite(FsWriteParams {session_id:id.into(),path:path.into(),content_base64:base64::engine::general_purpose::STANDARD.encode(content)}))?;Ok(())
    }
    pub fn record_file_changes(&self,id:&str,paths:&[PathBuf])->Result<()> {
        let m=self.manifest(id)?;
        if m.fs_mode==FilesystemMode::CopyPrivate {
            return Err(Error::Unsupported("direct mount tracking requires a CB-CoW filesystem mode".into()));
        }
        for path in paths {if path.is_absolute() && !path.starts_with(&m.view) {return Err(Error::Backend("direct writes must use the WinFsp view".into()));}}
        self.status(id)?;Ok(())
    }
    pub fn checkpoint(&self,p:CheckpointParams)->Result<CheckpointInfo> {
        let id=p.session_id.clone();
        if let Some(mut session)=self.copy_session(&id)? {return session.checkpoint(p.label);}
        self.call(&id,Method::CheckpointCreate(p))
    }
    pub fn diff(&self,p:DiffParams)->Result<DiffResult> {
        let id=p.session_id.clone();
        if let Some(mut session)=self.copy_session(&id)? {return session.diff(p.from.as_deref(),p.to.as_deref());}
        self.call(&id,Method::DiffList(p))
    }
    pub fn commit(&self,p:CommitParams)->Result<CommitResult> {
        let id=p.session_id.clone();
        // `ours` endorses sibling cbcow-private publications; copy-private
        // ignores it, as on Unix.
        if let Some(mut session)=self.copy_session(&id)? {return session.commit(p.checkpoint);}
        self.call(&id,Method::ChangesCommit(p))
    }
    pub fn abort(&self,p:AbortParams)->Result<AbortResult> {
        let id=p.session_id.clone();
        if let Some(mut session)=self.copy_session(&id)? {return session.abort(p.checkpoint);}
        self.call(&id,Method::ChangesAbort(p))
    }
    pub fn sync(&self,id:&str)->Result<SyncResult> {
        if self.manifest(id)?.fs_mode==FilesystemMode::CopyPrivate {
            return Err(Error::Unsupported("session.sync requires a cbcow-private session".into()));
        }
        self.call(id,Method::SessionSync(SyncParams {session_id:id.into()}))
    }
    pub fn begin_review(&self,p:ReviewBeginParams)->Result<ActiveReview> {
        let id=p.session_id.clone();
        if let Some(mut session)=self.copy_session(&id)? {return session.begin_review(p.kind,p.label);}
        self.call(&id,Method::ReviewBegin(p))
    }
    pub fn review_status(&self,id:&str)->Result<Option<ActiveReview>> {
        if let Some(session)=self.copy_session(id)? {return session.review_status();}
        self.call(id,Method::ReviewStatus(ReviewStatusParams {session_id:id.into()}))
    }
    pub fn review_diff(&self,id:&str)->Result<DiffResult> {
        if let Some(mut session)=self.copy_session(id)? {return session.review_diff();}
        self.call(id,Method::ReviewDiff(ReviewStatusParams {session_id:id.into()}))
    }
    pub fn review_commit(&self,id:&str)->Result<CommitResult> {
        if let Some(mut session)=self.copy_session(id)? {return session.review_commit();}
        self.call(id,Method::ReviewCommit(ReviewStatusParams {session_id:id.into()}))
    }
    pub fn review_abort(&self,id:&str)->Result<AbortResult> {
        if let Some(mut session)=self.copy_session(id)? {return session.review_abort();}
        self.call(id,Method::ReviewAbort(ReviewStatusParams {session_id:id.into()}))
    }
    pub fn review_skip(&self,id:&str)->Result<ActiveReview> {
        if let Some(mut session)=self.copy_session(id)? {return session.review_skip();}
        self.call(id,Method::ReviewSkip(ReviewStatusParams {session_id:id.into()}))
    }
}

struct ChildHandle(windows_sys::Win32::Foundation::HANDLE);
impl Drop for ChildHandle { fn drop(&mut self) { unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0); } } }
fn spawn_helper(binary:&Path,state:&Path)->Result<ChildHandle> {
    use windows_sys::Win32::System::Threading::*;
    use wxc_common::cmdline::{cmdline_from_argv_for_context,CommandLineContext};
    let argv=vec![binary.to_string_lossy().into_owned(),"__windows-fs-helper".into(),"--state-dir".into(),state.to_string_lossy().into_owned()];
    let line=cmdline_from_argv_for_context(&argv,CommandLineContext::WindowsCreateProcess).map_err(|e|Error::Backend(e.to_string()))?;
    let mut command=crate::windows::engine::wide(Path::new(&line));
    let mut startup:STARTUPINFOW=unsafe {std::mem::zeroed()};startup.cb=std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut process:PROCESS_INFORMATION=unsafe {std::mem::zeroed()};
    // No inherited handles: a persistent helper must not keep a caller's
    // PowerShell/Node stdout pipe open after the CLI has exited.
    if unsafe {CreateProcessW(crate::windows::engine::wide(binary).as_ptr(),command.as_mut_ptr(),std::ptr::null(),std::ptr::null(),0,CREATE_NO_WINDOW,std::ptr::null(),std::ptr::null(),&startup,&mut process)}==0 {
        return Err(std::io::Error::last_os_error().into());
    }
    unsafe {windows_sys::Win32::Foundation::CloseHandle(process.hThread);}
    Ok(ChildHandle(process.hProcess))
}
