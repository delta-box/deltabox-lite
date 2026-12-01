#![cfg(windows)]
//! What the Microsoft MXC (PSEC) filesystem sandbox lets a command do, per
//! filesystem mode. Each test runs real commands in the sandbox and checks:
//!
//! * what they CAN do: read/write inside the session view, and
//! * what they CANNOT: read the host project, session state or denied files
//!   (`.env`, `.ssh`), or write outside the view.
//!
//! Needs native MXC PSEC filesystem-deny support, and WinFsp for the `cbcow-*`
//! modes (the CI Windows job installs WinFsp). Network policy is in
//! `network_approvals.rs`; lifecycle behavior (commit, abort, checkpoints,
//! recovery) is in `copy_private_windows.rs` and `cbcow_windows.rs`.
//!
//! Ignored by default: hosted Windows CI lacks usable PSEC. On a supported host:
//! `cargo test -p deltabox --test windows_mxc -- --ignored --test-threads=1`.
use base64::Engine as _;
use serde_json::Value;
use std::{fs, path::{Path, PathBuf}, process::{Command, Output}, time::{Duration, Instant}};

struct Session {
    root: tempfile::TempDir,
    project: PathBuf,
    id: String,
}

impl Session {
    /// Start a session in `mode` over a project holding `files`.
    fn start(mode: &str, files: &[(&str, &str)]) -> Self {
        Self::start_with(mode, files, None)
    }

    /// Like `start`, with a session policy file holding `policy` (TOML).
    fn start_with(mode: &str, files: &[(&str, &str)], policy: Option<&str>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project with spaces");
        fs::create_dir(&project).unwrap();
        for (name, contents) in files {
            let path = project.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        let policy_file = policy.map(|policy| {
            let file = root.path().join("policy.toml");
            fs::write(&file, policy).unwrap();
            file
        });
        let mut session = Session { root, project, id: String::new() };
        let mut args = vec!["session", "start", session.project.to_str().unwrap(), "--fs-mode", mode, "--require-fs-mode", "--json"];
        if let Some(file) = &policy_file {
            args.extend(["--policy", file.to_str().unwrap()]);
        }
        let info = session.json(&args);
        session.id = info["session_id"].as_str().unwrap().into();
        session
    }

    fn command(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_deltabox"));
        c.env("DELTABOX_STATE_DIR", self.root.path().join("state"))
            .env("DELTABOX_RUNTIME_DIR", self.root.path().join("runtime"));
        c
    }

    fn raw(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.raw(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// `deltabox <action> <id> --project <project> <extra...>`
    fn args<'a>(&'a self, action: &'a [&'a str], extra: &[&'a str]) -> Vec<&'a str> {
        let mut args = action.to_vec();
        args.extend([self.id.as_str(), "--project", self.project.to_str().unwrap()]);
        args.extend_from_slice(extra);
        args
    }

    fn action(&self, action: &[&str], extra: &[&str]) -> Value {
        self.json(&self.args(action, extra))
    }

    fn pending(&self) -> u64 {
        self.action(&["diff"], &["--json"])["pending_changes"].as_u64().unwrap()
    }

    fn host(&self, name: &str) -> Option<String> {
        fs::read_to_string(self.project.join(name)).ok()
    }

    /// Where the private working copy lives, per mode.
    fn copy_private_live(&self) -> PathBuf {
        self.root.path().join("runtime").join("live").join(&self.id)
    }
    fn cbcow_private_live(&self) -> PathBuf {
        self.session_state().join("live")
    }
    fn session_state(&self) -> PathBuf {
        let projects = fs::read_dir(self.root.path().join("state/projects")).unwrap().next().unwrap().unwrap().path();
        projects.join(&self.id)
    }

    /// Run `body` through `cmd.exe` in the sandbox. cmd is used here rather
    /// than PowerShell because PowerShell fails to initialize (0xC0000142)
    /// under the sandbox in a non-interactive logon such as SSH.
    ///
    /// Programs started from this cmd must be written WITHOUT a path (`curl`,
    /// not `C:\Windows\System32\curl.exe`): with a path, cmd probes the parent
    /// directory first, and the sandbox forbids listing it ("Access denied").
    fn cmd(&self, body: &str) -> Output {
        let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        self.raw(&self.args(&["exec"], &["--", shell.to_str().unwrap(), "/c", body]))
    }

    /// Run a PowerShell script in the sandbox; it must exit 0.
    fn powershell(&self, body: &str) -> Value {
        let script = format!("$ErrorActionPreference='Stop'; $ProgressPreference='SilentlyContinue'; [Console]::OutputEncoding=[Text.Encoding]::UTF8; {body}");
        let bytes: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/WindowsPowerShell/v1.0/powershell.exe");
        let value = self.action(&["exec"], &["--", shell.to_str().unwrap(), "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
        assert_eq!(value["exit_code"], 0, "{body}: {value}");
        value
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            let _ = self.raw(&self.args(&["session", "stop"], &[]));
        }
    }
}

fn quoted(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', "''"))
}

/// A PowerShell snippet that fails unless reading each path is denied.
fn expect_read_denied(paths: &[String]) -> String {
    format!(
        "foreach($p in @({})) {{ try {{[void][IO.File]::ReadAllBytes($p);throw \"unexpected read: $p\"}} catch [UnauthorizedAccessException] {{}} }}",
        paths.join(",")
    )
}

/// A command owns its process tree: a `start /b` child that inherits stderr
/// neither holds the command open nor survives it. The MXC job teardown stops
/// it; MXC reports no count (`background_terminated` stays 0). Same contract as
/// `service_free.rs` on Linux and macOS.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn background_children_are_stopped_when_their_command_exits() {
    let s = Session::start("copy-private", &[]);
    let started = Instant::now();
    let out = s.cmd("start /b ping -n 30 127.0.0.1 >nul & echo started");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(started.elapsed() < Duration::from_secs(15), "exec waited for its background child: {result}");
    assert_eq!(result["exit_code"], 0, "{result}");
    assert_eq!(result["stdout"].as_str().unwrap().trim(), "started", "{result}");
}


// ---------------------------------------------------------------------------
// copy-private: commands run in a plain private directory (no WinFsp)
// ---------------------------------------------------------------------------

/// CAN: read project files, create files in new and pre-existing directories
/// (the PSEC grant must reach directories copied in before launch).
/// CANNOT: leave a denied file behind; a command that creates one is undone
/// as a whole. A non-zero exit keeps its changes.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn copy_private_commands_run_in_the_private_copy_and_policy_violations_roll_back() {
    let s = Session::start("copy-private", &[("a.txt", "v1"), ("dir/existing.txt", "e"), (".env", "secret")]);

    let out = s.cmd("echo by command> made.txt & echo nested> dir\\deeper.txt & type a.txt");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["exit_code"], 0, "{result}");
    assert!(result["stdout"].as_str().unwrap().contains("v1"));
    assert_eq!(s.host("made.txt"), None, "the host project must stay untouched");
    assert_eq!(fs::read_to_string(s.copy_private_live().join("dir/deeper.txt")).unwrap().trim(), "nested");
    assert_eq!(s.pending(), 2);

    // A command that creates a denied file is undone as a whole.
    let out = s.cmd("echo x> other.txt & echo leak> .env");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("path denied by policy"));
    assert!(!s.copy_private_live().join("other.txt").exists());
    assert!(!s.copy_private_live().join(".env").exists());
    assert_eq!(s.pending(), 2);

    // A non-zero exit keeps its changes, as on Unix.
    let out = s.cmd("echo k> kept.txt & exit /b 3");
    let result: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(result["exit_code"], 3);
    assert_eq!(s.pending(), 3);
}

/// Cancelling an in-flight exec ends the whole sandboxed command tree and
/// leaves the session usable across all three Windows modes. Every mode runs
/// the command in the caller process; `cbcow-*` only asks the WinFsp helper
/// for the boundaries around it, so the cancel never crosses a process.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn cancelling_an_exec_kills_the_sandboxed_command_tree() {
    use deltabox_core::coordinator::{CoordinatorOptions, SessionCoordinator};
    use deltabox_core::protocol::ExecParams;

    let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");

    for mode in ["copy-private", "cbcow-through", "cbcow-private"] {
        let s = Session::start(mode, &[("a.txt", "v1")]);
        let coordinator = SessionCoordinator::new_with_options(
            &s.project,
            CoordinatorOptions {
                state_dir: Some(s.root.path().join("state")),
                runtime_dir: Some(s.root.path().join("runtime")),
                ..CoordinatorOptions::default()
            },
        )
        .unwrap();

        let (_scope, handle) = deltabox_core::cancel::scope();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            handle.cancel();
        });
        let started = Instant::now();
        let result = coordinator.exec(ExecParams {
            session_id: s.id.clone(),
            argv: vec![
                ps.to_str().unwrap().into(),
                "-NoLogo".into(),
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 20; Write-Output 'UNEXPECTED_FULL_SLEEP'".into(),
            ],
            cwd: None,
            env: None,
            label: None,
            execution_profile: Default::default(),
            network_allow: Vec::new(),
            fs_read_allow: Vec::new(),
            fs_write_allow: Vec::new(),
        });
        let exec_elapsed = started.elapsed();
        canceller.join().unwrap();
        assert!(
            exec_elapsed >= Duration::from_secs(2),
            "{mode}: command exited before cancel fired (took {exec_elapsed:?}, result {result:?})"
        );
        assert!(
            exec_elapsed < Duration::from_secs(15),
            "{mode}: cancel did not end the command tree (took {exec_elapsed:?}, result {result:?})"
        );
        // A killed command never reports success.
        if let Ok(result) = &result {
            assert_ne!(result.exit_code, Some(0), "{mode}: {result:?}");
            assert!(
                !result.stdout.contains("UNEXPECTED_FULL_SLEEP"),
                "{mode}: {result:?}"
            );
        }

        // The session still runs commands after a cancel.
        let out = s.cmd("echo alive");
        assert!(out.status.success(), "{mode}: {}", String::from_utf8_lossy(&out.stderr));
        let value: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(value["exit_code"], 0, "{mode}: {value}");
        assert!(value["stdout"].as_str().unwrap().contains("alive"), "{mode}: {value}");
    }
}

/// A streamed exec (what `deltabox-node`'s `spawn()` uses) relays output live
/// into the caller's pipes and reports the command's pid while it runs, in
/// all three Windows modes. `cbcow-*` commands run in the caller process,
/// like on Linux and macOS, so the caller's `stdio::scope` reaches them.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn a_streamed_exec_relays_output_live_and_reports_its_pid() {
    use deltabox_core::coordinator::{CoordinatorOptions, SessionCoordinator};
    use deltabox_core::protocol::ExecParams;
    use std::io::{BufRead, BufReader, Read};
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");

    for mode in ["copy-private", "cbcow-through", "cbcow-private"] {
        let s = Session::start(mode, &[("a.txt", "v1")]);
        let coordinator = SessionCoordinator::new_with_options(
            &s.project,
            CoordinatorOptions {
                state_dir: Some(s.root.path().join("state")),
                runtime_dir: Some(s.root.path().join("runtime")),
                ..CoordinatorOptions::default()
            },
        )
        .unwrap();

        let (out_read, out_write) = std::io::pipe().unwrap();
        let (mut err_read, err_write) = std::io::pipe().unwrap();
        let pid = Arc::new(AtomicU32::new(0));
        // The first line must arrive while the command still runs: record
        // when it did, and the pid reported by then.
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
            coordinator
                .exec(ExecParams {
                    session_id: s.id.clone(),
                    argv: vec![
                        ps.to_str().unwrap().into(),
                        "-NoLogo".into(),
                        "-NoProfile".into(),
                        "-NonInteractive".into(),
                        "-Command".into(),
                        "[Console]::Out.WriteLine('first'); [Console]::Out.Flush(); \
                         Start-Sleep -Seconds 4; [Console]::Error.WriteLine('err'); \
                         [Console]::Out.WriteLine('last')"
                            .into(),
                    ],
                    cwd: None,
                    env: None,
                    label: None,
                    execution_profile: Default::default(),
                    network_allow: Vec::new(),
                    fs_read_allow: Vec::new(),
                    fs_write_allow: Vec::new(),
                })
                .unwrap()
        };
        let finished = Instant::now();
        let (first, first_at, pid_then, rest, err) = watcher.join().unwrap();
        assert_eq!(first.trim(), "first", "{mode}");
        assert!(
            finished.duration_since(first_at) >= Duration::from_secs(2),
            "{mode}: output was buffered until exit instead of streamed"
        );
        assert_ne!(pid_then, 0, "{mode}: pid not reported while the command ran");
        assert_eq!(rest.iter().map(|l| l.trim()).collect::<Vec<_>>(), ["last"], "{mode}");
        assert_eq!(err.trim(), "err", "{mode}");
        assert_eq!(result.exit_code, Some(0), "{mode}: {result:?}");
        // Streamed output goes to the caller, not into the result.
        assert!(result.stdout.is_empty() && result.stderr.is_empty(), "{mode}: {result:?}");
    }
}

/// Git read AND write operations (`status`, `add`, `commit`, `checkout -b`)
/// succeed inside the sandbox in all three Windows modes, aligned with Linux
/// and macOS.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn git_write_operations_work_in_all_windows_modes() {
    for mode in ["cbcow-through", "cbcow-private", "copy-private"] {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("git-proj");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("a.txt"), "v1\n").unwrap();
        for args in [
            vec!["init"],
            vec!["config", "user.name", "Test User"],
            vec!["config", "user.email", "test@example.com"],
            vec!["add", "."],
            vec!["commit", "-m", "initial"],
        ] {
            let out = Command::new("git").current_dir(&project).args(&args).output().unwrap();
            assert!(out.status.success(), "{mode}: host git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        let mut s = Session { root, project, id: String::new() };
        let info = s.json(&["session", "start", s.project.to_str().unwrap(), "--fs-mode", mode, "--require-fs-mode", "--json"]);
        s.id = info["session_id"].as_str().unwrap().into();

        let status = s.action(&["exec"], &["--", "git", "status"]);
        assert_eq!(status["exit_code"], 0, "{mode}: git status: {status}");

        s.powershell("Set-Content -LiteralPath 'b.txt' -Value 'v2'");

        let add = s.action(&["exec"], &["--", "git", "add", "b.txt"]);
        assert_eq!(add["exit_code"], 0, "{mode}: git add: {add}");

        let commit = s.action(&["exec"], &["--", "git", "commit", "-m", "sandbox-commit"]);
        assert_eq!(commit["exit_code"], 0, "{mode}: git commit: {commit}");

        let branch = s.action(&["exec"], &["--", "git", "checkout", "-b", "sandbox-branch"]);
        assert_eq!(branch["exit_code"], 0, "{mode}: git checkout -b: {branch}");
    }
}

/// `npm --version` and `npm install` work inside the sandbox across all three
/// Windows modes when invoked directly (`-- npm ...`) or via `cmd.exe`.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn npm_install_works_in_all_windows_modes() {
    if Command::new("cmd.exe").args(["/c", "npm", "--version"]).output().map(|o| !o.status.success()).unwrap_or(true) {
        return;
    }
    let pkg = r#"{"name":"deltabox-npm-test","version":"1.0.0","dependencies":{"ms":"2.1.3"}}"#;
    for mode in ["cbcow-through", "cbcow-private", "copy-private"] {
        let s = Session::start(mode, &[("package.json", pkg)]);
        let ver = s.action(&["exec"], &["--", "npm", "--version"]);
        assert_eq!(ver["exit_code"], 0, "{mode}: npm --version: {ver}");

        let install = s.action(&["exec"], &["--", "npm", "install", "--no-audit", "--no-fund"]);
        assert_eq!(install["exit_code"], 0, "{mode}: npm install: {install}");
    }
}

/// A command started by the sandboxed cmd works when written without a path
/// and fails with "Access denied" when written with an absolute path.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn copy_private_cmd_starts_children_by_name_but_not_by_absolute_path() {
    let s = Session::start("copy-private", &[]);
    let run = |body: &str| -> Value { serde_json::from_slice(&s.cmd(body).stdout).unwrap() };

    let by_name = run("curl.exe --version");
    assert_eq!(by_name["exit_code"], 0, "{by_name}");
    assert!(by_name["stdout"].as_str().unwrap().starts_with("curl "));

    let by_path = run("C:\\Windows\\System32\\curl.exe --version");
    assert_ne!(by_path["exit_code"], 0, "an absolute-path child unexpectedly started: {by_path}");
}

// ---------------------------------------------------------------------------
// cbcow-through: WinFsp view over the real project
// ---------------------------------------------------------------------------

/// CAN: write inside the view (`allowed.txt` appears in the host project at once).
/// CANNOT: read the original project path, the session state, or denied files
/// (`.env`, `.ssh/id_rsa`); write outside the view and scratch space.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn cbcow_through_sandbox_denies_host_state_denied_files_and_outside_writes() {
    let s = Session::start("cbcow-through", &[("a.txt", "abcdefgh"), (".env", "secret"), (".ssh/id_rsa", "secret")]);
    let outside = s.root.path().join("outside.txt");
    let script = format!(
        "{} try {{[IO.File]::WriteAllText({},'escaped');throw 'unexpected outside write'}} catch [UnauthorizedAccessException] {{}}; Set-Content -LiteralPath 'allowed.txt' -Value 'inside'; Write-Output 'isolation-ok'",
        expect_read_denied(&[quoted(&s.project.join("a.txt")), quoted(&s.session_state().join("session.json")), "'.env'".into(), "'.ssh/id_rsa'".into()]),
        quoted(&outside),
    );
    assert!(s.powershell(&script)["stdout"].as_str().unwrap().contains("isolation-ok"));
    assert!(s.project.join("allowed.txt").exists());
    assert!(!outside.exists());
    s.action(&["abort"], &[]);
}

// ---------------------------------------------------------------------------
// cbcow-private: WinFsp view over a private live tree
// ---------------------------------------------------------------------------

/// CAN: write inside the view (stays private, host project untouched).
/// CANNOT: read the host project file or the private backing tree directly.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn cbcow_private_sandbox_denies_host_and_backing_tree() {
    let s = Session::start("cbcow-private", &[("a.txt", "old")]);
    let script = format!(
        "{} [IO.File]::WriteAllText('sandbox.txt','private')",
        expect_read_denied(&[quoted(&s.project.join("a.txt")), quoted(&s.cbcow_private_live().join("a.txt"))]),
    );
    s.powershell(&script);
    assert!(!s.project.join("sandbox.txt").exists(), "a private write reached the host project");
    s.action(&["abort"], &[]);
}

// ---------------------------------------------------------------------------
// Per-command filesystem grants (aligned with Linux and macOS)
// ---------------------------------------------------------------------------

/// CAN: read an rx-granted host path and write an rwx-granted one, for that
/// command only. CANNOT: write an rx grant, reach an ungranted sibling, keep a
/// grant for the next command, or use grants without `allow_approval`.
#[test]
#[ignore = "requires native MXC PSEC and WinFsp for CB-CoW; run explicitly on a supported Windows host"]
fn fs_grants_open_only_the_named_paths() {
    let policy = |approval: bool| {
        format!("[filesystem]\nread = [\".\"]\nwrite = [\".\"]\ndeny = [\".env\", \".ssh\"]\nallow_approval = {approval}\n")
    };
    for mode in ["copy-private", "cbcow-through", "cbcow-private"] {
        let closed = Session::start_with(mode, &[], Some(&policy(false)));
        let outside = closed.root.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let rejected = closed.raw(&closed.args(&["exec"], &["--fs-read-allow", outside.to_str().unwrap(), "--", "cmd.exe", "/c", "echo x"]));
        assert!(!rejected.status.success(), "{mode}: grants need allow_approval");
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("disabled by session policy"), "{mode}");

        let s = Session::start_with(mode, &[], Some(&policy(true)));
        let readable = s.root.path().join("sdk");
        let writable = s.root.path().join("cache");
        let ungranted = s.root.path().join("other");
        for dir in [&readable, &writable, &ungranted] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(readable.join("sdk.txt"), "sdk").unwrap();
        fs::write(ungranted.join("other.txt"), "other").unwrap();
        let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        let exec = |flags: &[(&str, &Path)], body: &str| -> Value {
            let mut extra: Vec<String> = flags.iter().flat_map(|(flag, path)| [flag.to_string(), path.to_str().unwrap().to_string()]).collect();
            extra.extend(["--".into(), shell.to_str().unwrap().into(), "/c".into(), body.into()]);
            let extra: Vec<&str> = extra.iter().map(String::as_str).collect();
            s.action(&["exec"], &extra)
        };
        let code = |value: &Value| value["exit_code"].as_i64().unwrap_or(-1);
        // A denial must be an access error, so a malformed command cannot pass as one.
        let denied = |value: &Value, what: &str| {
            assert_ne!(code(value), 0, "{mode}: {what}: {value}");
            assert!(value["stderr"].as_str().unwrap_or("").to_lowercase().contains("denied"), "{mode}: {what}: {value}");
        };
        // Paths go to cmd unquoted: argv quoting would turn embedded quotes into `\"`,
        // which cmd rejects. The temporary directories contain no spaces.
        for dir in [&readable, &writable, &ungranted] {
            assert!(!dir.to_string_lossy().contains(' '), "{}", dir.display());
        }
        let read = format!("type {}", readable.join("sdk.txt").display());

        denied(&exec(&[], &read), "ungranted read must fail");
        let granted = exec(&[("--fs-read-allow", &readable)], &read);
        assert_eq!(code(&granted), 0, "{mode}: rx grant must read: {granted}");
        assert!(granted["stdout"].as_str().unwrap().contains("sdk"), "{mode}");
        let write_rx = format!("echo x>{}", readable.join("w.txt").display());
        denied(&exec(&[("--fs-read-allow", &readable)], &write_rx), "rx grant must not write");
        assert!(!readable.join("w.txt").exists(), "{mode}");

        let write = format!("echo ok>{}", writable.join("out.txt").display());
        let wrote = exec(&[("--fs-write-allow", &writable)], &write);
        assert_eq!(code(&wrote), 0, "{mode}: rwx grant must write: {wrote}");
        assert!(fs::read_to_string(writable.join("out.txt")).unwrap().starts_with("ok"), "{mode}");

        let other = format!("type {}", ungranted.join("other.txt").display());
        denied(&exec(&[("--fs-read-allow", &readable)], &other), "sibling must stay blocked");
        denied(&exec(&[], &read), "a grant must not persist");
    }
}
