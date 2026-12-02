//! MXC PSEC grants for the filesystem and the network. Network policy maps onto
//! PSEC's directional egress/ingress rules, which take IP literals only;
//! hostname allowlists and per-exec approvals go through the loopback proxy in
//! `crate::network`, the one destination the rules then allow.
use crate::windows::engine::Manifest;
use crate::capabilities::{Feature, PlatformCapabilities};
use crate::coordinator::CommandExecutionMode;
use crate::network::NetworkProxy;
use crate::prepared_exec::{ExecGrants, PreparedExec};
use crate::pathmap::PathMapper;
use crate::policy::{NetworkMode, Policy};
use crate::protocol::{ExecParams, ExecRequest, ExecResult, ExecutionProfile};
use crate::{Error, Result};
use appcontainer_common::base_container_runner::BaseContainerRunner;
use learning_mode_windows::SecurityEnvironmentApi;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use wxc_common::cmdline::{cmdline_from_argv_for_context, CommandLineContext};
use wxc_common::logger::{Logger, Mode};
use wxc_common::models::{
    BaseProcessUiConfig, ContainerPolicy, ExecutionRequest, FallbackPolicy, NetworkAction,
    NetworkCidr, NetworkEgressPolicy, NetworkIngressPolicy, NetworkPeer, NetworkPolicy,
    NetworkPort, NetworkProtocol, NetworkRule, ProxyAddress, ProxyConfig, UiPolicy,
};
use wxc_common::sandbox_process::{SandboxBackend, StdioMode};

#[link(name = "advapi32")]
extern "system" {}

/// The Windows sandbox backend: Microsoft MXC (PSEC) AppContainer isolation,
/// alongside `linux_sandlock::SandlockBackend` and
/// `macos_seatbelt::SeatbeltBackend`. It translates a
/// [`crate::prepared_exec::PreparedExec`] into PSEC rules and runs the
/// command in the caller's process.
pub struct MxcBackend;

impl MxcBackend {
    /// Whether this host has usable MXC PSEC.
    pub fn available() -> Result<()> {
        available()
    }

    /// Run one sandboxed command in the session view.
    pub fn execute(manifest: &Manifest, params: ExecParams, state: &Path) -> Result<ExecResult> {
        execute(manifest, params, state)
    }

    /// Run one command with no sandbox (trusted execution), in the view.
    pub fn execute_trusted(manifest: &Manifest, params: ExecParams) -> Result<ExecResult> {
        execute_trusted(manifest, params)
    }

    /// Reject at session start what every exec would reject.
    pub fn check_network_policy(policy: &Policy) -> Result<()> {
        check_network_policy(policy)
    }
}

pub fn available() -> Result<()> {
    if !BaseContainerRunner::is_process_security_environment_usable() {
        return Err(Error::FilesystemUnavailable(
            "Microsoft MXC PSEC is unavailable on this Windows host".into(),
        ));
    }
    let api =
        SecurityEnvironmentApi::load().map_err(|e| Error::FilesystemUnavailable(e.to_string()))?;
    if !api
        .supports_deny_paths()
        .map_err(|e| Error::FilesystemUnavailable(e.to_string()))?
    {
        return Err(Error::FilesystemUnavailable(
            "MXC requires the native PSE_SUPPORT_FS_DENY capability".into(),
        ));
    }
    Ok(())
}

fn rewrite_dos_device_target(target: &str, path: &str) -> Option<String> {
    let rest = path.get(2..)?;
    if let Some(unc) = target.strip_prefix("\\??\\UNC\\") {
        let prefix = format!("\\\\{}", unc.trim_end_matches('\\'));
        return Some(format!("{prefix}{rest}"));
    }
    let local = target.strip_prefix("\\??\\")?;
    let lbytes = local.as_bytes();
    if lbytes.len() >= 2 && lbytes[0].is_ascii_alphabetic() && lbytes[1] == b':' {
        let prefix = local.trim_end_matches('\\');
        return Some(format!("{prefix}{rest}"));
    }
    None
}

/// Resolve per-session DOS `subst` / `DefineDosDevice` drive mappings (whose
/// NT target starts with `\??\C:\...`) to their underlying path so the SYSTEM
/// PSEC broker does not fail with `ERROR_INVALID_DRIVE (0x8007000F)`.
fn resolve_subst_drive(mut path: String) -> String {
    use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;
    for _ in 0..4 {
        let bytes = path.as_bytes();
        if !(bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2 || bytes[2] == b'\\' || bytes[2] == b'/'))
        {
            break;
        }
        let device = [bytes[0] as u16, b':' as u16, 0];
        let mut buf = vec![0u16; 32768];
        let len = unsafe { QueryDosDeviceW(device.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) }
            as usize;
        if len == 0 {
            break;
        }
        let slice = &buf[..len.min(buf.len())];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        let target = String::from_utf16_lossy(&slice[..end]);
        match rewrite_dos_device_target(&target, &path) {
            Some(resolved) => path = resolved,
            None => break,
        }
    }
    path
}

fn unicode(path: &Path) -> Result<String> {
    let value = path
        .to_str()
        .ok_or_else(|| Error::Unsupported("MXC requires Unicode paths".into()))?;
    let stripped = if let Some(unc) = value.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{unc}")
    } else {
        value.strip_prefix("\\\\?\\").unwrap_or(value).to_owned()
    };
    Ok(resolve_subst_drive(stripped))
}

fn pathext() -> Vec<String> {
    let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
    let exts: Vec<String> = raw
        .split(';')
        .filter_map(|ext| {
            let trimmed = ext.trim().trim_start_matches('.');
            (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
        })
        .collect();
    if exts.is_empty() {
        vec!["com".into(), "exe".into(), "bat".into(), "cmd".into()]
    } else {
        exts
    }
}

fn is_batch_script(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"))
}

/// Resolve a Node.js `.cmd` shim (e.g. `npm.cmd`, `npx.cmd`, `corepack.cmd`, or
/// a `node_modules\.bin\*.cmd` cmd-shim) directly to `(node.exe, script.js)`.
/// Launching `node.exe` directly avoids `cmd.exe`, which rejects UNC working
/// directories (`\\deltabox\<id>`) and falls back to `C:\Windows`.
fn resolve_node_cmd_shim(script: &Path, cwd: &Path) -> Option<(PathBuf, PathBuf)> {
    let dir = script.parent()?;
    let stem = script.file_stem()?.to_str()?;
    let known = match stem.to_ascii_lowercase().as_str() {
        "npm" => Some(dir.join("node_modules\\npm\\bin\\npm-cli.js")),
        "npx" => Some(dir.join("node_modules\\npm\\bin\\npx-cli.js")),
        "corepack" => Some(dir.join("node_modules\\corepack\\dist\\corepack.js")),
        _ => None,
    };
    let entry = if let Some(path) = known.filter(|p| p.is_file()) {
        path
    } else {
        let meta = std::fs::metadata(script).ok()?;
        if meta.len() > 8192 {
            return None;
        }
        let content = std::fs::read_to_string(script).ok()?;
        // Standard npm/pnpm cmd-shim line: `"%dp0%\...\cli.js" %*` or `"%~dp0\...\cli.js" %*`
        let mut found = None;
        for token in content.split('"') {
            let rel = token
                .strip_prefix("%dp0%\\")
                .or_else(|| token.strip_prefix("%~dp0\\"))
                .or_else(|| token.strip_prefix("%dp0%/"))
                .or_else(|| token.strip_prefix("%~dp0/"));
            if let Some(rel) = rel {
                let lower = rel.to_ascii_lowercase();
                if lower.ends_with(".js") || lower.ends_with(".cjs") || lower.ends_with(".mjs") {
                    let candidate = dir.join(rel);
                    if candidate.is_file() {
                        found = Some(candidate);
                        break;
                    }
                }
            }
        }
        found?
    };
    let node = {
        let sibling = dir.join("node.exe");
        if sibling.is_file() {
            sibling
        } else {
            resolve_program("node.exe", cwd).ok()?
        }
    };
    Some((node, entry))
}

fn resolve_program(program: &str, cwd: &Path) -> Result<PathBuf> {
    let input = Path::new(program);
    let mut candidates = Vec::new();
    if input.is_absolute() {
        candidates.push(input.to_path_buf());
    } else if input.components().count() > 1 {
        candidates.push(cwd.join(input));
    } else {
        // Do not implicitly search the host project's current directory.
        candidates.push(cwd.join(input));
        for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            candidates.push(directory.join(input));
        }
    }
    let extensions = pathext();
    for path in candidates {
        if path.extension().is_some() {
            if path.is_file() {
                return Ok(path);
            }
            continue;
        }
        // Prefer PATHEXT executables (e.g. `npm.cmd` over the extensionless
        // POSIX shell shim `npm`, which fails CreateProcess with error 193).
        for ext in &extensions {
            let candidate = path.with_extension(ext);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
        if path.is_file() {
            return Ok(path);
        }
    }
    Err(Error::Backend(format!(
        "Windows executable not found: {program}"
    )))
}

pub fn execute(manifest: &Manifest, params: ExecParams, state: &Path) -> Result<ExecResult> {
    available()?;
    if params.argv.is_empty() {
        return Err(Error::InvalidPolicy("empty argv".into()));
    }
    let caps = PlatformCapabilities::current(manifest.fs_mode, CommandExecutionMode::Sandboxed);
    if params.execution_profile != ExecutionProfile::WorkspaceWrite {
        caps.require(Feature::ReadWriteProfile)?;
    }
    // This command's network approvals and exact rx/rwx grants, planned the
    // same way as on Linux and macOS. What is left here is the translation:
    // the proxy where one is needed, then PSEC rules for what they express.
    let prepared = PreparedExec::build(&manifest.policy, ExecGrants::of(&params))?;
    let PreparedExec {
        mut policy,
        granted_read,
        granted_write,
        ..
    } = prepared;
    // PSEC rules express a non-loopback IP literal exactly; hostnames need
    // the proxy, and so do loopback entries, since the loopback exemption is
    // not per port. The proxy keeps them port-exact.
    let direct = |entry: &str| {
        crate::network::target_ip(entry)
            .ok()
            .flatten()
            .is_some_and(|(ip, _)| !ip.is_loopback())
    };
    let proxy = match NetworkProxy::prepare(&mut policy)? {
        Some(proxy) => Some(proxy),
        None => NetworkProxy::prepare_static(&mut policy, &direct)?,
    };
    let proxy_env: Vec<(String, String)> = proxy
        .as_ref()
        .map(|proxy| {
            let mut request = ExecRequest {
                argv: Vec::new(),
                cwd: None,
                env: None,
            };
            proxy.environment(&mut request);
            request.env.unwrap_or_default()
        })
        .unwrap_or_default();
    let proxy_url = proxy_env
        .iter()
        .find(|(key, _)| key == "HTTP_PROXY")
        .map(|(_, value)| value.clone());
    let network = network_rules(&policy, proxy_url.as_deref())?;
    let mapper = PathMapper::new(&manifest.source, &manifest.view);
    let requested_cwd = params.cwd.as_deref().unwrap_or(&manifest.source);
    let cwd = if requested_cwd.is_absolute() {
        mapper.map_path(requested_cwd)
    } else {
        manifest.view.join(requested_cwd)
    };
    // Directory-mounted WinFsp volumes do not always have a DOS volume name
    // for GetFinalPathNameByHandle. Keep the mount path for PSEC grants.
    if cwd
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(Error::Backend(
            "command cwd contains parent traversal".into(),
        ));
    }
    let view = manifest.view.clone();
    if !cwd.starts_with(&view) {
        return Err(Error::Backend(
            "command cwd must be inside the WinFsp view".into(),
        ));
    }
    let mut argv: Vec<_> = params
        .argv
        .iter()
        .map(|a| mapper.map_arg(a))
        .map(|a| {
            if Path::new(&a).is_absolute() {
                unicode(Path::new(&a))
            } else {
                Ok(a)
            }
        })
        .collect::<Result<_>>()?;
    let bare_name = !Path::new(&argv[0]).is_absolute() && Path::new(&argv[0]).components().count() == 1;
    let program = resolve_program(&argv[0], &cwd)?;
    let mut extra_read_parents = Vec::new();
    if is_batch_script(&program) {
        if let Some((node, entry)) = resolve_node_cmd_shim(&program, &cwd) {
            if let Some(parent) = node.parent().filter(|p| !p.starts_with(&view)) {
                extra_read_parents.push(parent.to_path_buf());
            }
            let rest = argv.split_off(1);
            argv = vec![unicode(&node)?, unicode(&entry)?];
            argv.extend(rest);
        } else {
            let cmd = std::env::var_os("COMSPEC")
                .map(PathBuf::from)
                .filter(|p| p.is_file())
                .or_else(|| {
                    std::env::var_os("SystemRoot")
                        .map(|root| PathBuf::from(root).join("System32\\cmd.exe"))
                })
                .ok_or_else(|| Error::Backend("cmd.exe not found for Windows batch script".into()))?;
            let script = if bare_name {
                program
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(str::to_owned)
                    .unwrap_or(unicode(&program)?)
            } else {
                unicode(&program)?
            };
            let rest = argv.split_off(1);
            argv = vec![unicode(&cmd)?, "/d".into(), "/c".into(), script];
            argv.extend(rest);
        }
    } else {
        argv[0] = unicode(&program)?;
    }
    let mut env = BTreeMap::new();
    for key in [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "WINDIR",
        "COMSPEC",
        "SystemDrive",
        "LOCALAPPDATA",
        "APPDATA",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
        "LANG",
        "TERM",
    ] {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.to_uppercase(), value);
        }
    }
    for (key, value) in params.env.unwrap_or_default() {
        if key.contains(['=', '\0']) || value.contains('\0') {
            return Err(Error::InvalidPolicy(
                "invalid Windows environment entry".into(),
            ));
        }
        env.insert(key.to_uppercase(), mapper.map_env(&key, &value)?);
    }
    for key in ["SystemDrive", "LOCALAPPDATA", "SystemRoot"] {
        let value = std::env::var(key)
            .ok()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Backend(format!("MXC requires host {key}")))?;
        env.insert(key.to_uppercase(), value);
    }
    let home = manifest.scratch.join("home");
    let tmp = manifest.scratch.join("tmp");
    let appdata = manifest.scratch.join("appdata");
    let npm_cache = manifest.scratch.join("npm-cache");
    std::fs::create_dir_all(&home)?;
    std::fs::create_dir_all(&tmp)?;
    std::fs::create_dir_all(&appdata)?;
    std::fs::create_dir_all(&npm_cache)?;
    for key in ["HOME", "USERPROFILE"] {
        env.insert(key.into(), unicode(&home)?);
    }
    for key in ["TMP", "TEMP"] {
        env.insert(key.into(), unicode(&tmp)?);
    }
    env.insert("APPDATA".into(), unicode(&appdata)?);
    env.entry("NPM_CONFIG_CACHE".into())
        .or_insert(unicode(&npm_cache)?);
    // PowerShell caches module analysis under the LocalApplicationData known
    // folder, which an AppContainer resolves to an empty path: the cache then
    // lands in the command's working directory, the project. Keep it in
    // scratch like the other per-session caches.
    let powershell = manifest.scratch.join("powershell");
    std::fs::create_dir_all(&powershell)?;
    env.entry("PSMODULEANALYSISCACHEPATH".into())
        .or_insert(unicode(&powershell.join("ModuleAnalysisCache"))?);
    // Node.js module resolution calls `fs.realpathSync` (`lstat 'C:\'`) unless
    // symlinks are preserved; PSEC denies `lstat` on the drive root `C:\`.
    env.entry("NODE_PRESERVE_SYMLINKS".into())
        .or_insert_with(|| "1".into());
    env.entry("NODE_PRESERVE_SYMLINKS_MAIN".into())
        .or_insert_with(|| "1".into());
    // Proxy-aware clients find the proxy through the standard variables; the
    // keys are upper-cased like every other entry, which Windows treats as
    // case-insensitive anyway.
    for (key, value) in proxy_env {
        env.insert(key.to_uppercase(), value);
    }
    let mut read = Vec::new();
    for key in [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ] {
        if let Some(path) = std::env::var_os(key)
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            read.push(unicode(&path)?);
        }
    }
    if let Some(parent) = program.parent().filter(|p| !p.starts_with(&view)) {
        read.push(unicode(parent)?);
    }
    for parent in extra_read_parents {
        let path = unicode(&parent)?;
        if !read.contains(&path) {
            read.push(path);
        }
    }
    for path in &manifest.policy.filesystem.read {
        if path == Path::new(".") || path.to_string_lossy().starts_with('/') {
            continue;
        }
        let path = if path.is_absolute() {
            path.clone()
        } else {
            manifest.view.join(path)
        };
        read.push(unicode(&mapper.map_path(&path))?);
    }
    // Read grants are host paths already resolved by `apply_fs_grants`; they
    // are not mapped into the view. PSEC read access includes execute.
    // An rwx grant is also listed as read by `apply_fs_grants`; keep it out of
    // `readonly_paths` so a read-only rule cannot shadow its write access.
    for path in granted_read.iter().filter(|path| !granted_write.contains(path)) {
        read.push(unicode(path)?);
    }
    // Extra *standing* write roots would escape the undo engine, so they stay
    // reserved. A per-command rwx grant is the explicit, documented exception:
    // like on Linux and macOS, writes under it are not rollback-able.
    if manifest
        .policy
        .filesystem
        .write
        .iter()
        .any(|p| p != Path::new("."))
    {
        caps.require(Feature::StandingWriteGrants)?;
    }
    let mut writable_roots = vec![unicode(&view)?, unicode(&manifest.scratch)?];
    for path in &granted_write {
        writable_roots.push(unicode(path)?);
    }
    // PSEC's root grant on a WinFsp network volume does not propagate to
    // directories that already exist. New directories inherit it, so grant
    // each existing view directory before launch, without exposing backing paths.
    let directories = walkdir::WalkDir::new(manifest.live())
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            if entry.depth() == 0 {
                return true;
            }
            if !entry.file_type().is_dir() {
                return false;
            }
            let Ok(relative) = entry.path().strip_prefix(manifest.live()) else {
                return false;
            };
            manifest.policy.view_path_denial(relative).is_none()
        });
    for entry in directories {
        let entry = entry.map_err(|e| Error::Backend(e.to_string()))?;
        if entry.file_type().is_dir() {
            let relative = entry
                .path()
                .strip_prefix(manifest.live())
                .map_err(|e| Error::Backend(e.to_string()))?;
            writable_roots.push(unicode(&view.join(relative))?);
        }
    }
    let request = ExecutionRequest {
        schema_version: "0.8.0-alpha".into(),
        script_code: cmdline_from_argv_for_context(&argv, CommandLineContext::WindowsCreateProcess)
            .map_err(|e| Error::Backend(e.to_string()))?,
        working_directory: unicode(&cwd)?,
        env: env.into_iter().map(|(k, v)| format!("{k}={v}")).collect(),
        // 0 means no limit. The command lives as long as the request that
        // started it; a cancel ends it (see below).
        script_timeout: 0,
        policy: ContainerPolicy {
            capabilities: vec!["registryRead".into()],
            readwrite_paths: writable_roots,
            readonly_paths: read,
            denied_paths: vec![
                unicode(&manifest.source)?,
                unicode(state.parent().unwrap())?,
            ],
            fallback: FallbackPolicy {
                allow_dacl_mutation: false,
            },
            default_network_policy: network.legacy,
            allow_local_network: true,
            network_egress: network.egress,
            network_ingress: network.ingress,
            network_proxy: network.proxy,
            runtime_network_proxy_specified: network.runtime_proxy,
            ui: UiPolicy {
                disable: false,
                ..Default::default()
            },
            base_process_ui: BaseProcessUiConfig {
                isolation: "desktop".into(),
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let mut logger = Logger::new(Mode::Buffer);
    let mut process = BaseContainerRunner::new()
        .spawn(&request, &mut logger, StdioMode::Pipes)
        .map_err(|e| {
            let hint = if e.error_message.to_ascii_lowercase().contains("0x8007000f") {
                " (ERROR_INVALID_DRIVE: MXC PSEC rejected a drive or subst/secondary volume path in policy)"
            } else {
                ""
            };
            Error::Backend(format!("MXC launch failed: {}{hint}", e.error_message))
        })?;
    // Report the pid as soon as the command exists, like Linux and macOS.
    crate::stdio::started(process.id());
    drop(process.take_stdin());
    let stdout = process
        .take_stdout()
        .ok_or_else(|| Error::Backend("missing MXC stdout".into()))?;
    let stderr = process
        .take_stderr()
        .ok_or_else(|| Error::Backend("missing MXC stderr".into()))?;
    let readers = crate::stdio::read(stdout, stderr);
    // Bind the command to this call. MXC's `kill` terminates the whole job
    // object, so a cancel reaches every descendant. `kill` needs `&mut`, so
    // poll for exit instead of blocking in `wait` while a cancel can arrive.
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let registration = {
        let cancelled = std::sync::Arc::clone(&cancelled);
        crate::cancel::register(move || cancelled.store(true, std::sync::atomic::Ordering::SeqCst))
    };
    if registration.is_active() {
        loop {
            match process.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) => {}
            }
            if cancelled.load(std::sync::atomic::Ordering::SeqCst) {
                let _ = process.kill();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }
    // `wait` owns descendant termination and teardown, so it always runs.
    let exit = process.wait();
    drop(registration);
    // `wait` tore down the job object, so nothing the command left running
    // can hold its pipes open.
    let (stdout, stderr, truncated) = readers.join()?;
    // The proxy outlives the command (it is dropped on return), so its denials are complete here.
    let network_denials = proxy
        .as_ref()
        .map(|proxy| proxy.denials())
        .unwrap_or_default();
    Ok(ExecResult {
        exit_code: Some(exit?),
        stdout,
        stderr,
        duration_ms: started.elapsed().as_millis() as u64,
        truncated,
        network_denials,
        // MXC stops them in `wait` but cannot count them.
        background_terminated: 0,
    })
}

/// What the sandbox may reach, as PSEC sees it.
struct Network {
    legacy: NetworkPolicy,
    egress: Option<NetworkEgressPolicy>,
    ingress: Option<NetworkIngressPolicy>,
    proxy: ProxyConfig,
    runtime_proxy: bool,
}

/// Map a policy onto PSEC rules. With a proxy, PSEC's runtime-proxy shape
/// (deny-all egress, the proxy as the one loopback endpoint) carries the
/// proxy URL, credentials included, into the command's proxy variables.
/// Otherwise the allowlist holds IP literals only and becomes egress rules.
fn network_rules(policy: &Policy, proxy_url: Option<&str>) -> Result<Network> {
    let direct = Network {
        legacy: NetworkPolicy::Block,
        egress: None,
        ingress: None,
        proxy: ProxyConfig::default(),
        runtime_proxy: false,
    };
    if let Some(url) = proxy_url {
        let port = url
            .rsplit(':')
            .next()
            .and_then(|port| port.parse::<u16>().ok())
            .ok_or_else(|| Error::Backend("network proxy address has no port".into()))?;
        return Ok(Network {
            egress: Some(NetworkEgressPolicy::default()),
            ingress: Some(NetworkIngressPolicy {
                default: NetworkAction::Allow,
                host_loopback: NetworkAction::Allow,
            }),
            proxy: ProxyConfig {
                address: Some(ProxyAddress::from_url(url, "127.0.0.1".into(), port)),
                builtin_test_server: false,
            },
            runtime_proxy: true,
            ..direct
        });
    }
    let network = &policy.network;
    match network.mode {
        // Unrestricted, loopback included (the legacy flag alone left loopback closed).
        NetworkMode::AllowAudit => Ok(Network {
            legacy: NetworkPolicy::Allow,
            egress: Some(NetworkEgressPolicy {
                default: NetworkAction::Allow,
                allow: Vec::new(),
                deny: Vec::new(),
            }),
            ingress: Some(NetworkIngressPolicy {
                default: NetworkAction::Allow,
                host_loopback: NetworkAction::Allow,
            }),
            ..direct
        }),
        // No egress, no ingress, no loopback: localhost is not implicitly privileged.
        NetworkMode::DenyAll => Ok(Network {
            egress: Some(NetworkEgressPolicy::default()),
            ingress: Some(NetworkIngressPolicy {
                default: NetworkAction::Deny,
                host_loopback: NetworkAction::Deny,
            }),
            ..direct
        }),
        NetworkMode::Allowlist => {
            let mut allow = Vec::new();
            for entry in &network.allow {
                let Some((ip, port)) =
                    crate::network::target_ip(entry)?.filter(|(ip, _)| !ip.is_loopback())
                else {
                    return Err(Error::Backend(format!(
                        "network entry needs the proxy, which was not started: {entry}"
                    )));
                };
                // One exact address and port; TCP and UDP, like a Sandlock rule.
                let port = |protocol| NetworkPort {
                    protocol,
                    port: Some(port),
                    end_port: None,
                };
                allow.push(NetworkRule {
                    to: vec![NetworkPeer {
                        cidr: NetworkCidr {
                            address: ip,
                            prefix_length: if ip.is_ipv4() { 32 } else { 128 },
                        },
                        except: Vec::new(),
                    }],
                    ports: vec![port(NetworkProtocol::Tcp), port(NetworkProtocol::Udp)],
                });
            }
            Ok(Network {
                egress: Some(NetworkEgressPolicy {
                    default: NetworkAction::Deny,
                    allow,
                    deny: Vec::new(),
                }),
                ingress: Some(NetworkIngressPolicy {
                    default: NetworkAction::Deny,
                    host_loopback: NetworkAction::Deny,
                }),
                ..direct
            })
        }
    }
}

/// Reject at session start what every exec would reject: allowlist entries
/// that are not exact `host:port` targets.
pub fn check_network_policy(policy: &Policy) -> Result<()> {
    if policy.network.mode == NetworkMode::Allowlist {
        for entry in &policy.network.allow {
            crate::network::target_ip(entry)?;
        }
    }
    Ok(())
}

pub fn execute_trusted(manifest: &Manifest, params: ExecParams) -> Result<ExecResult> {
    if params.execution_profile != ExecutionProfile::WorkspaceWrite
        || !params.network_allow.is_empty()
        || !params.fs_read_allow.is_empty()
        || !params.fs_write_allow.is_empty()
    {
        return Err(Error::Unsupported(
            "trusted Windows execution does not support command grants".into(),
        ));
    }
    let mapper = PathMapper::new(&manifest.source, &manifest.view);
    let cwd = params.cwd.unwrap_or_else(|| manifest.source.clone());
    crate::trusted::exec(mapper.map_request(params.argv, Some(&cwd), params.env)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_subst_and_verbatim_paths() {
        assert_eq!(
            unicode(Path::new(r"\\?\UNC\server\share\dir")).unwrap(),
            r"\\server\share\dir"
        );
        assert_eq!(
            rewrite_dos_device_target(r"\??\C:\Users\runner\work", r"D:\repo\file.txt").as_deref(),
            Some(r"C:\Users\runner\work\repo\file.txt")
        );
        assert_eq!(
            rewrite_dos_device_target(r"\??\UNC\server\share", r"Z:\dir").as_deref(),
            Some(r"\\server\share\dir")
        );
        assert_eq!(
            rewrite_dos_device_target(r"\Device\HarddiskVolume2", r"D:\a"),
            None
        );
    }

    #[test]
    fn log_drive_diagnostics_for_c_and_d() {
        use windows_sys::Win32::Storage::FileSystem::{
            GetDriveTypeW, GetVolumeInformationW, QueryDosDeviceW,
        };
        for letter in ['C', 'D'] {
            let dev = [letter as u16, b':' as u16, 0];
            let mut dos_buf = vec![0u16; 1024];
            let dos_len =
                unsafe { QueryDosDeviceW(dev.as_ptr(), dos_buf.as_mut_ptr(), dos_buf.len() as u32) }
                    as usize;
            let dos = if dos_len > 0 {
                let s = &dos_buf[..dos_len.min(dos_buf.len())];
                let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
                String::from_utf16_lossy(&s[..end])
            } else {
                format!("err={}", std::io::Error::last_os_error())
            };
            let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
            let dtype = unsafe { GetDriveTypeW(root.as_ptr()) };
            let mut fs_buf = [0u16; 64];
            let ok = unsafe {
                GetVolumeInformationW(
                    root.as_ptr(),
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    fs_buf.as_mut_ptr(),
                    fs_buf.len() as u32,
                )
            };
            let fs_name = if ok != 0 {
                let end = fs_buf.iter().position(|&c| c == 0).unwrap_or(fs_buf.len());
                String::from_utf16_lossy(&fs_buf[..end])
            } else {
                format!("err={}", std::io::Error::last_os_error())
            };
            eprintln!("drive {letter}: dos={dos:?} type={dtype} fs={fs_name:?}");
        }
    }
}
