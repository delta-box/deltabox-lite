#![cfg(windows)]
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Session {
    root: tempfile::TempDir,
    project: PathBuf,
    id: String,
}

impl Session {
    fn start(mode: &str, init_git: bool, files: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("proj");
        fs::create_dir(&project).unwrap();
        for (name, contents) in files {
            let path = project.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        if init_git {
            for args in [
                vec!["init"],
                vec!["config", "user.name", "Test User"],
                vec!["config", "user.email", "test@example.com"],
                vec!["add", "."],
                vec!["commit", "-m", "initial"],
            ] {
                let out = Command::new("git")
                    .current_dir(&project)
                    .args(&args)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "host git {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
        let mut session = Session {
            root,
            project,
            id: String::new(),
        };
        let info = session.json(&[
            "session",
            "start",
            session.project.to_str().unwrap(),
            "--fs-mode",
            mode,
            "--require-fs-mode",
            "--json",
        ]);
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
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn args<'a>(&'a self, action: &'a [&'a str], extra: &[&'a str]) -> Vec<&'a str> {
        let mut args = action.to_vec();
        args.extend([self.id.as_str(), "--project", self.project.to_str().unwrap()]);
        args.extend_from_slice(extra);
        args
    }

    fn exec_argv(&self, argv: &[&str]) -> Output {
        let mut extra = vec!["--"];
        extra.extend_from_slice(argv);
        self.raw(&self.args(&["exec"], &extra))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.id.is_empty() {
            let _ = self.raw(&self.args(&["session", "stop"], &[]));
        }
    }
}

fn log_output(label: &str, out: &Output) {
    println!("=== {label} ===");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
        println!("exec_exit_code: {}", v["exit_code"]);
        println!("exec_stdout: {}", v["stdout"].as_str().unwrap_or("").trim_end());
        println!("exec_stderr: {}", v["stderr"].as_str().unwrap_or("").trim_end());
    } else {
        println!("cli_status: {:?}", out.status.code());
        println!("raw_stdout: {}", stdout.trim_end());
        println!("raw_stderr: {}", stderr.trim_end());
    }
}

#[test]
fn repro_1_direct_git_read_and_write() {
    for mode in ["cbcow-through", "cbcow-private", "copy-private"] {
        println!("\n########## REPRO 1 (DIRECT git.exe): {mode} ##########");
        let s = Session::start(mode, true, &[("a.txt", "hello\n")]);
        log_output(&format!("{mode} / git status"), &s.exec_argv(&["git", "status"]));
        log_output(
            &format!("{mode} / git log -1"),
            &s.exec_argv(&["git", "log", "-1", "--oneline"]),
        );
        // Create b.txt via powershell inside sandbox
        let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32/WindowsPowerShell/v1.0/powershell.exe");
        log_output(
            &format!("{mode} / create b.txt"),
            &s.exec_argv(&[
                ps.to_str().unwrap(),
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Set-Content -LiteralPath b.txt -Value 'new'",
            ]),
        );
        log_output(
            &format!("{mode} / git add b.txt"),
            &s.exec_argv(&["git", "add", "b.txt"]),
        );
        log_output(
            &format!("{mode} / git commit"),
            &s.exec_argv(&["git", "commit", "-m", "sandbox-commit"]),
        );
        log_output(
            &format!("{mode} / git checkout -b test-branch"),
            &s.exec_argv(&["git", "checkout", "-b", "test-branch"]),
        );
    }
}

#[test]
fn repro_3_real_sleep_cancel() {
    use deltabox_core::coordinator::{CoordinatorOptions, SessionCoordinator};
    use deltabox_core::protocol::ExecParams;

    let ps = PathBuf::from(std::env::var_os("SystemRoot").unwrap())
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");

    for mode in ["cbcow-through", "cbcow-private", "copy-private"] {
        println!("\n########## REPRO 3 (REAL 15s SLEEP CANCEL): {mode} ##########");
        let s = Session::start(mode, false, &[("a.txt", "v1")]);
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
            println!("[{mode}] triggering CancelHandle::cancel() at t=3s");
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
                "Write-Output 'SLEEPING'; Start-Sleep -Seconds 15; Write-Output 'SLEPT_FULL_15S'"
                    .into(),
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
        println!("[{mode}] exec_elapsed={exec_elapsed:?}, result={result:?}");
    }
}
