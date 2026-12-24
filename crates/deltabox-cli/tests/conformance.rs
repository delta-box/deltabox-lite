#![cfg(any(target_os = "linux", target_os = "macos", windows))]
//! The cross-platform contract: the same scenarios, run the same way, in every
//! filesystem mode (`copy-private`, `cbcow-through`, `cbcow-private`) on
//! Linux, macOS and Windows.
//!
//! Each scenario is written once against [`TestHarness`]. A platform only
//! supplies how to say a few things in its shell (write a file, sleep, print
//! to stderr); it never gets its own copy of a scenario. Where a platform
//! genuinely cannot do something, the difference is a named capability in
//! [`deltabox_core::capabilities::PlatformCapabilities`] that the scenario
//! checks, never a scenario left out of one platform's test file.
//!
//! Scenarios run in-process through `SessionCoordinator`, so they also cover
//! what the Node addon relies on: `stdio::scope` (live `spawn()` output and
//! `pid`) and `cancel::scope` (`CancelHandle`).
//!
//! Policy-specific coverage that is already shared lives next door:
//! `fs_grants.rs` (rwx grants in every mode) and `network_approvals.rs`.
//!
//! On Windows these tests need native MXC PSEC, so they are ignored by default
//! (hosted windows-2025 lacks it); CI runs them on windows-11-arm with
//! `--include-ignored`. On a supported host:
//! `cargo test -p deltabox --test conformance -- --ignored --test-threads=1`.
use deltabox_core::capabilities::{Feature, PlatformCapabilities};
use deltabox_core::changeset::ChangeKind;
use deltabox_core::coordinator::{CoordinatorOptions, SessionCoordinator};
use deltabox_core::protocol::{
    AbortParams, CheckpointParams, CommitParams, DiffParams, ExecParams, ExecResult,
    FilesystemMode,
};
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MODES: [FilesystemMode; 3] = [
    FilesystemMode::CopyPrivate,
    FilesystemMode::CbcowThrough,
    FilesystemMode::CbcowPrivate,
];

// ---------------------------------------------------------------------------
// The harness: what differs between platforms, and nothing else.
// ---------------------------------------------------------------------------

/// How a platform says the few things the scenarios need. Every method returns
/// a script for [`TestHarness::shell`] or an argv; none of them asserts.
trait TestHarness {
    /// Why `mode` cannot run on this host, or `None` when it can. A mode is
    /// skipped only for a missing host prerequisite (no FUSE device), never
    /// for a platform limitation: those are capabilities.
    fn unavailable(&self, mode: FilesystemMode) -> Option<String>;
    /// argv that runs `script` in this platform's shell.
    fn shell(&self, script: &str) -> Vec<String>;
    /// Write `content` (no trailing newline) to the relative path `name`.
    fn write(&self, name: &str, content: &str) -> String;
    /// Print the contents of `path` to stdout.
    fn cat(&self, path: &Path) -> String;
    /// Print `first`, sleep `seconds`, print `err` to stderr, print `last`.
    fn stream(&self, seconds: u32) -> String;
    /// Sleep `seconds`, then print `UNEXPECTED_FULL_SLEEP`.
    fn sleep(&self, seconds: u32) -> String;
    /// Start a background process that would outlive the command by
    /// `seconds`, print its pid, and exit at once.
    /// argv that starts a background process that would outlive the command
    /// by `seconds`, and exits at once.
    fn background(&self, seconds: u32) -> Vec<String>;
    /// Whether the background process that `background(seconds)` started,
    /// and whose command printed `stdout`, is still running on the host.
    fn background_running(&self, seconds: u32, stdout: &str) -> bool;
    /// Host `git`/`node` to run inside the sandbox, if installed.
    fn tool(&self, name: &str) -> Option<PathBuf>;
    /// Directories a sandboxed `tool` additionally needs to read, granted per
    /// exec (a toolchain installed outside the default read roots).
    fn tool_grants(&self, tool: &Path) -> Vec<PathBuf>;
}

#[cfg(unix)]
struct Harness;

#[cfg(unix)]
impl TestHarness for Harness {
    fn unavailable(&self, mode: FilesystemMode) -> Option<String> {
        #[cfg(target_os = "linux")]
        if mode != FilesystemMode::CopyPrivate && !deltafs_fuse::doctor::inspect().mount_ready {
            return Some("FUSE mounts are unavailable on this host".into());
        }
        let _ = mode;
        None
    }
    fn shell(&self, script: &str) -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    }
    fn write(&self, name: &str, content: &str) -> String {
        format!("printf '%s' '{content}' > '{name}'")
    }
    fn cat(&self, path: &Path) -> String {
        format!("cat '{}'", path.display())
    }
    fn stream(&self, seconds: u32) -> String {
        format!("echo first; sleep {seconds}; echo err >&2; echo last")
    }
    fn sleep(&self, seconds: u32) -> String {
        format!("sleep {seconds}; echo UNEXPECTED_FULL_SLEEP")
    }
    fn background(&self, seconds: u32) -> Vec<String> {
        self.shell(&format!("sleep {seconds} & echo $!"))
    }
    fn background_running(&self, _seconds: u32, stdout: &str) -> bool {
        let pid: u32 = stdout.trim().parse().unwrap_or_else(|_| panic!("no pid in {stdout:?}"));
        // Neither Linux nor macOS sandboxes use a PID namespace.
        Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }
    fn tool(&self, name: &str) -> Option<PathBuf> {
        let out = Command::new("/bin/sh")
            .args(["-c", &format!("command -v {name}")])
            .output()
            .ok()?;
        let path = String::from_utf8(out.stdout).ok()?.trim().to_string();
        (out.status.success() && !path.is_empty()).then(|| PathBuf::from(path))
    }
    fn tool_grants(&self, tool: &Path) -> Vec<PathBuf> {
        // A toolchain outside /usr (a Node install under /opt, say) is read
        // through a per-exec grant on its install prefix.
        let real = tool.canonicalize().unwrap_or_else(|_| tool.to_path_buf());
        let defaults = ["/usr", "/bin", "/lib", "/lib64", "/etc", "/run"];
        if defaults.iter().any(|root| real.starts_with(root)) {
            return Vec::new();
        }
        let prefix = real.parent().and_then(Path::parent).unwrap_or(&real);
        vec![prefix.to_path_buf()]
    }
}

#[cfg(windows)]
struct Harness;

#[cfg(windows)]
impl Harness {
    fn powershell() -> String {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32\\WindowsPowerShell\\v1.0\\powershell.exe")
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(windows)]
impl TestHarness for Harness {
    fn unavailable(&self, _mode: FilesystemMode) -> Option<String> {
        // Every mode needs MXC PSEC, and `cbcow-*` WinFsp; the tests are
        // ignored where those are missing rather than skipped here.
        None
    }
    fn shell(&self, script: &str) -> Vec<String> {
        vec![
            Self::powershell(),
            "-NoLogo".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script.into(),
        ]
    }
    fn write(&self, name: &str, content: &str) -> String {
        format!("Set-Content -NoNewline -Path '{name}' -Value '{content}'")
    }
    fn cat(&self, path: &Path) -> String {
        format!("Get-Content -Raw -Path '{}'", path.display())
    }
    fn stream(&self, seconds: u32) -> String {
        format!(
            "[Console]::Out.WriteLine('first'); [Console]::Out.Flush(); \
             Start-Sleep -Seconds {seconds}; [Console]::Error.WriteLine('err'); \
             [Console]::Out.WriteLine('last')"
        )
    }
    fn sleep(&self, seconds: u32) -> String {
        format!("Start-Sleep -Seconds {seconds}; Write-Output 'UNEXPECTED_FULL_SLEEP'")
    }
    fn background(&self, seconds: u32) -> Vec<String> {
        // `start /b` leaves the child in the background with the command's
        // stderr inherited: the case that could hold a command open.
        let cmd = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into());
        vec![
            cmd,
            "/d".into(),
            "/c".into(),
            format!("start /b ping -n {seconds} 127.0.0.1 >nul & echo started"),
        ]
    }
    fn background_running(&self, seconds: u32, _stdout: &str) -> bool {
        // MXC gives the command no pid of its children; find the ping by its
        // command line instead.
        let query = format!(
            "@(Get-CimInstance Win32_Process -Filter \"Name='PING.EXE'\" | \
             Where-Object {{ $_.CommandLine -like '*-n {seconds} 127.0.0.1*' }}).Count"
        );
        let out = Command::new(Self::powershell())
            .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", &query])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim() != "0"
    }
    fn tool(&self, name: &str) -> Option<PathBuf> {
        let out = Command::new("where.exe").arg(name).output().ok()?;
        let text = String::from_utf8(out.stdout).ok()?;
        // Prefer a real executable over a `.cmd` shim.
        let paths: Vec<_> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        paths
            .iter()
            .find(|p| p.to_lowercase().ends_with(".exe"))
            .or(paths.first())
            .map(PathBuf::from)
    }
    fn tool_grants(&self, _tool: &Path) -> Vec<PathBuf> {
        // The Windows sandbox reads the program's own directory already.
        Vec::new()
    }
}

// ---------------------------------------------------------------------------
// A session driven in-process, the way the Node addon drives one.
// ---------------------------------------------------------------------------

struct Session {
    root: tempfile::TempDir,
    project: PathBuf,
    mode: FilesystemMode,
    coordinator: SessionCoordinator,
    id: String,
}

impl Session {
    fn start(mode: FilesystemMode, files: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project with spaces");
        fs::create_dir(&project).unwrap();
        for (name, contents) in files {
            let path = project.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        Self::start_in(root, project, mode)
    }

    fn start_in(root: tempfile::TempDir, project: PathBuf, mode: FilesystemMode) -> Self {
        let project = project.canonicalize().unwrap();
        let coordinator = SessionCoordinator::new_with_options(
            &project,
            CoordinatorOptions {
                helper_bin: Some(PathBuf::from(env!("CARGO_BIN_EXE_deltabox"))),
                state_dir: Some(root.path().join("state")),
                runtime_dir: Some(root.path().join("runtime")),
                ..CoordinatorOptions::default()
            },
        )
        .unwrap();
        let info = coordinator
            .start(None, Some(mode), true)
            .unwrap_or_else(|e| panic!("{mode:?}: start failed: {e}"));
        Self { root, project, mode, coordinator, id: info.session_id }
    }

    fn params(&self, argv: Vec<String>) -> ExecParams {
        ExecParams {
            session_id: self.id.clone(),
            argv,
            cwd: None,
            env: None,
            label: None,
            execution_profile: Default::default(),
            network_allow: Vec::new(),
            fs_read_allow: Vec::new(),
            fs_write_allow: Vec::new(),
        }
    }

    fn exec(&self, argv: Vec<String>) -> ExecResult {
        self.try_exec(self.params(argv)).unwrap_or_else(|e| panic!("{:?}: exec failed: {e}", self.mode))
    }

    fn try_exec(&self, params: ExecParams) -> deltabox_core::Result<ExecResult> {
        self.coordinator.exec(params)
    }

    /// Run `script` and require it to succeed.
    fn ok(&self, h: &Harness, script: &str) -> ExecResult {
        let result = self.exec(h.shell(script));
        assert_eq!(result.exit_code, Some(0), "{:?}: `{script}`: {result:?}", self.mode);
        result
    }

    fn pending(&self) -> Vec<(String, ChangeKind)> {
        let diff = self
            .coordinator
            .diff(DiffParams { session_id: self.id.clone(), from: None, to: None })
            .unwrap();
        let mut changes: Vec<_> = diff
            .changes
            .into_iter()
            .map(|c| (c.path.replace('\\', "/"), c.kind))
            .filter(|(path, _)| !path.starts_with(".git/") && path != ".git")
            .collect();
        changes.sort_by(|a, b| a.0.cmp(&b.0));
        changes
    }

    fn pending_paths(&self) -> Vec<String> {
        self.pending().into_iter().map(|(path, _)| path).collect()
    }

    fn view_file(&self, name: &str) -> Option<String> {
        let bytes = self.coordinator.read_file_bytes(&self.id, &self.project.join(name)).ok()?;
        Some(String::from_utf8(bytes).unwrap())
    }

    fn host_file(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.project.join(name)).ok()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.coordinator.stop(&self.id);
        let _ = self.coordinator.remove_stopped(&self.id);
        let _ = &self.root;
    }
}

/// Scenarios run one at a time. They drive sessions in this process, and the
/// Linux sandbox forks this process to start each command: a fork while
/// another test thread holds a lock (the environment lock, say) can leave
/// the child waiting on it forever.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Run `scenario` once per mode this host can run, and say which it skipped.
fn each_mode(scenario: impl Fn(&Harness, FilesystemMode, &PlatformCapabilities)) {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let h = Harness;
    let mut ran = 0;
    for mode in MODES {
        if let Some(reason) = h.unavailable(mode) {
            eprintln!("skipping {mode:?}: {reason}");
            continue;
        }
        let caps = PlatformCapabilities::current(mode, Default::default());
        scenario(&h, mode, &caps);
        ran += 1;
    }
    assert!(ran > 0, "no filesystem mode is available on this host");
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

/// diff / checkpoint / abort-to-checkpoint / commit, checked on the host disk.
#[test]
#[cfg_attr(windows, ignore = "requires native MXC PSEC and WinFsp; run explicitly on a supported Windows host")]
fn file_transactions() {
    each_mode(|h, mode, caps| {
        let s = Session::start(mode, &[("a.txt", "v1")]);
        s.ok(h, &format!("{}; {}", h.write("a.txt", "v2"), h.write("new.txt", "new")));
        assert_eq!(
            s.pending(),
            [("a.txt".into(), ChangeKind::Modified), ("new.txt".into(), ChangeKind::Added)],
            "{mode:?}"
        );
        // Only a through session writes the host project before commit.
        let through = caps.writes_through_before_commit;
        assert_eq!(s.host_file("a.txt").as_deref(), Some(if through { "v2" } else { "v1" }), "{mode:?}");

        let checkpoint = s
            .coordinator
            .checkpoint(CheckpointParams { session_id: s.id.clone(), label: Some("two".into()) })
            .unwrap();
        s.ok(h, &h.write("b.txt", "b"));
        assert_eq!(s.pending_paths(), ["a.txt", "b.txt", "new.txt"], "{mode:?}");

        // Abort to the checkpoint drops only what came after it.
        s.coordinator
            .abort(AbortParams { session_id: s.id.clone(), checkpoint: Some(checkpoint.id) })
            .unwrap();
        assert_eq!(s.pending_paths(), ["a.txt", "new.txt"], "{mode:?}");
        assert_eq!(s.view_file("b.txt"), None, "{mode:?}");
        assert_eq!(s.host_file("b.txt"), None, "{mode:?}");

        s.coordinator
            .commit(CommitParams { session_id: s.id.clone(), checkpoint: None, ours: false, merge: false })
            .unwrap();
        assert!(s.pending().is_empty(), "{mode:?}");
        assert_eq!(s.host_file("a.txt").as_deref(), Some("v2"), "{mode:?}");
        assert_eq!(s.host_file("new.txt").as_deref(), Some("new"), "{mode:?}");

        // A full abort after commit restores the committed state, not the original.
        s.ok(h, &h.write("a.txt", "v3"));
        s.coordinator.abort(AbortParams { session_id: s.id.clone(), checkpoint: None }).unwrap();
        assert!(s.pending().is_empty(), "{mode:?}");
        assert_eq!(s.host_file("a.txt").as_deref(), Some("v2"), "{mode:?}");
        assert_eq!(s.view_file("a.txt").as_deref(), Some("v2"), "{mode:?}");
    });
}

/// Cancelling a command that really sleeps ends its whole tree promptly, never
/// reports success, and leaves the session usable.
#[test]
#[cfg_attr(windows, ignore = "requires native MXC PSEC and WinFsp; run explicitly on a supported Windows host")]
fn cancellation_ends_a_real_sleep() {
    each_mode(|h, mode, _| {
        let s = Session::start(mode, &[("a.txt", "v1")]);
        let (scope, handle) = deltabox_core::cancel::scope();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            handle.cancel();
        });
        let started = Instant::now();
        let result = s.try_exec(s.params(h.shell(&h.sleep(30))));
        let elapsed = started.elapsed();
        canceller.join().unwrap();
        drop(scope);
        assert!(elapsed >= Duration::from_millis(1500), "{mode:?}: ended before the cancel ({elapsed:?}): {result:?}");
        assert!(elapsed < Duration::from_secs(15), "{mode:?}: cancel did not end the command ({elapsed:?})");
        if let Ok(result) = &result {
            assert_ne!(result.exit_code, Some(0), "{mode:?}: {result:?}");
            assert!(!result.stdout.contains("UNEXPECTED_FULL_SLEEP"), "{mode:?}: {result:?}");
        }
        let alive = s.ok(h, "echo alive");
        assert!(alive.stdout.contains("alive"), "{mode:?}: {alive:?}");
    });
}

/// A streamed exec (what `spawn()` uses) relays stdout/stderr into the
/// caller's pipes while the command runs and reports its pid.
#[test]
#[cfg_attr(windows, ignore = "requires native MXC PSEC and WinFsp; run explicitly on a supported Windows host")]
fn streaming_output_and_pid() {
    each_mode(|h, mode, _| {
        let s = Session::start(mode, &[]);
        let (out_read, out_write) = std::io::pipe().unwrap();
        let (mut err_read, err_write) = std::io::pipe().unwrap();
        let pid = Arc::new(AtomicU32::new(0));
        let watcher = {
            let pid = Arc::clone(&pid);
            std::thread::spawn(move || {
                let mut lines = BufReader::new(out_read).lines();
                let first = lines.next().unwrap().unwrap();
                let (at, pid_then) = (Instant::now(), pid.load(Ordering::Acquire));
                let rest: Vec<String> = lines.map(Result::unwrap).collect();
                let mut err = String::new();
                err_read.read_to_string(&mut err).unwrap();
                (first, at, pid_then, rest, err)
            })
        };
        let result = {
            let _scope = deltabox_core::stdio::scope(out_write, err_write, Arc::clone(&pid));
            s.exec(h.shell(&h.stream(4)))
        };
        let finished = Instant::now();
        let (first, first_at, pid_then, rest, err) = watcher.join().unwrap();
        assert_eq!(first.trim(), "first", "{mode:?}");
        assert!(
            finished.duration_since(first_at) >= Duration::from_secs(2),
            "{mode:?}: output was buffered until exit instead of streamed"
        );
        assert_ne!(pid_then, 0, "{mode:?}: pid was not reported while the command ran");
        assert_eq!(rest.iter().map(|l| l.trim()).collect::<Vec<_>>(), ["last"], "{mode:?}");
        // The command's own stderr line arrives last. A shell may warn before
        // it (PowerShell under MXC cannot initialize its default drives).
        assert_eq!(err.lines().last().map(str::trim), Some("err"), "{mode:?}: {err:?}");
        assert_eq!(result.exit_code, Some(0), "{mode:?}: {result:?}");
        assert!(result.stdout.is_empty() && result.stderr.is_empty(), "{mode:?}: {result:?}");
    });
}

/// A background process the command leaves behind neither holds its output
/// open nor outlives it.
#[test]
#[cfg_attr(windows, ignore = "requires native MXC PSEC and WinFsp; run explicitly on a supported Windows host")]
fn background_descendants_are_cleaned_up() {
    each_mode(|h, mode, caps| {
        let s = Session::start(mode, &[]);
        let started = Instant::now();
        let result = s.exec(h.background(60));
        assert_eq!(result.exit_code, Some(0), "{mode:?}: {result:?}");
        assert!(started.elapsed() < Duration::from_secs(20), "{mode:?}: a background process held the command open");
        let deadline = Instant::now() + Duration::from_secs(5);
        while h.background_running(60, &result.stdout) {
            assert!(Instant::now() < deadline, "{mode:?}: the background process outlived its command: {result:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        if caps.supports(Feature::BackgroundCount) {
            assert_eq!(result.background_terminated, 1, "{mode:?}: {result:?}");
        } else {
            // Stopped all the same; Linux may count it, MXC never does.
            assert!(result.background_terminated <= 1, "{mode:?}: {result:?}");
        }
    });
}

/// Per-exec read grants reach a host directory outside the project for that
/// one command only.
#[test]
#[cfg_attr(windows, ignore = "requires native MXC PSEC and WinFsp; run explicitly on a supported Windows host")]
fn per_exec_read_grants_last_one_command() {
    each_mode(|h, mode, _| {
        let s = Session::start(mode, &[]);
        // Outside every default read root: sandboxed Linux commands can
        // read the system temp directory, so the grant target lives under
        // the build's target directory instead. On Windows `%TEMP%` is denied
        // unless granted and lives on the OS volume rather than `D:`.
        let outside_root = if cfg!(windows) && !std::env::temp_dir().to_string_lossy().contains(' ') {
            tempfile::tempdir().unwrap()
        } else {
            tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap()
        };
        let outside = outside_root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        let secret = outside.join("granted.txt");
        fs::write(&secret, "granted-content").unwrap();
        let outside = outside.canonicalize().unwrap();
        let secret = outside.join("granted.txt");

        let denied = s.exec(h.shell(&h.cat(&secret)));
        assert!(!denied.stdout.contains("granted-content"), "{mode:?}: read without a grant: {denied:?}");

        let mut params = s.params(h.shell(&h.cat(&secret)));
        params.fs_read_allow = vec![outside.clone()];
        let granted = s.try_exec(params).unwrap();
        assert_eq!(granted.exit_code, Some(0), "{mode:?}: {granted:?}");
        assert!(granted.stdout.contains("granted-content"), "{mode:?}: {granted:?}");

        let again = s.exec(h.shell(&h.cat(&secret)));
        assert!(!again.stdout.contains("granted-content"), "{mode:?}: the grant outlived its exec: {again:?}");
    });
}

/// Real toolchains: git reads and writes its repository inside the session,
/// and Node runs a script that writes into the project.
#[test]
#[cfg_attr(windows, ignore = "requires native MXC PSEC and WinFsp; run explicitly on a supported Windows host")]
fn real_toolchains_git_and_node() {
    each_mode(|h, mode, caps| {
        // Looked up under the serial lock, like every process this suite starts.
        let git = h.tool("git").expect("git is required for the conformance suite");
        let node = h.tool("node");
        if node.is_none() {
            eprintln!("node is not installed; skipping its part of the scenario");
        }
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("repo");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("a.txt"), "v1\n").unwrap();
        for args in [
            &["init", "-q"][..],
            &["add", "."],
            &["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "initial"],
        ] {
            let out = Command::new(&git).current_dir(&project).args(args).output().unwrap();
            assert!(out.status.success(), "host git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        let s = Session::start_in(root, project, mode);
        let run = |argv: Vec<String>, grants: Vec<PathBuf>| {
            let mut params = s.params(argv.clone());
            params.fs_read_allow = grants;
            let result = s.try_exec(params).unwrap();
            assert_eq!(result.exit_code, Some(0), "{mode:?}: {argv:?}: {result:?}");
            result
        };
        let git_argv = |args: &[&str]| {
            let mut argv = vec![git.to_string_lossy().into_owned()];
            argv.extend(args.iter().map(|a| a.to_string()));
            argv
        };
        let status = run(git_argv(&["status", "--short"]), h.tool_grants(&git));
        assert!(status.stdout.trim().is_empty(), "{mode:?}: {status:?}");
        s.ok(h, &h.write("a.txt", "v2"));
        run(git_argv(&["add", "a.txt"]), h.tool_grants(&git));
        run(
            git_argv(&["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "sandbox"]),
            h.tool_grants(&git),
        );
        run(git_argv(&["checkout", "-q", "-b", "feature"]), h.tool_grants(&git));
        let log = run(git_argv(&["log", "--format=%s"]), h.tool_grants(&git));
        assert_eq!(log.stdout.lines().map(str::trim).collect::<Vec<_>>(), ["sandbox", "initial"], "{mode:?}");

        if let Some(node) = &node {
            run(
                vec![
                    node.to_string_lossy().into_owned(),
                    "-e".into(),
                    "require('fs').writeFileSync('node.txt', process.version)".into(),
                ],
                h.tool_grants(node),
            );
            assert!(s.view_file("node.txt").unwrap().starts_with('v'), "{mode:?}");
        }
        if let Err(error) = s
            .coordinator
            .commit(CommitParams { session_id: s.id.clone(), checkpoint: None, ours: false, merge: false })
        {
            panic!(
                "{mode:?}: commit after git failed: {error}\nread-only files under the project and the session runtime:\n{}",
                read_only_files(&[s.project.as_path(), &s.root.path().join("runtime"), &s.root.path().join("state")])
            );
        }
        assert_eq!(s.host_file("a.txt").as_deref(), Some("v2"), "{mode:?}");
        let host_git = |args: &[&str]| {
            let out = Command::new(&git).current_dir(&s.project).args(args).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        if caps.publishes_git_metadata {
            assert_eq!(host_git(&["log", "-1", "--format=%s", "feature"]), "sandbox", "{mode:?}");
        } else {
            // The shadow `.git` is private; the host repository is untouched.
            assert_eq!(host_git(&["branch", "--list", "feature"]), "", "{mode:?}");
            assert_eq!(host_git(&["log", "-1", "--format=%s"]), "initial", "{mode:?}");
        }
    });
}

/// The Linux FUSE layer hides the same project-internal directory that every
/// engine reserves through `Policy::check_view_path`.
#[cfg(target_os = "linux")]
#[test]
fn fuse_hides_the_reserved_internal_directory() {
    assert_eq!(deltabox_core::policy::INTERNAL_DIR, deltafs_fuse::passthrough::INTERNAL_DIR);
}

/// Every read-only file under `roots`, one per line, for failure messages:
/// git marks its objects read-only, which Windows refuses to overwrite or
/// delete without clearing the attribute first.
fn read_only_files(roots: &[&Path]) -> String {
    let mut found = Vec::new();
    let mut stack: Vec<PathBuf> = roots.iter().map(|root| root.to_path_buf()).collect();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else { continue };
            if meta.is_dir() {
                stack.push(path);
            } else if meta.permissions().readonly() {
                found.push(path.display().to_string());
            }
        }
    }
    found.sort();
    found.join("\n")
}
