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
                    "host git {args:?} failed: stdout={} stderr={}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
        let mut session = Session {
            root,
            project,
            id: String::new(),
        };
        let args = vec![
            "session",
            "start",
            session.project.to_str().unwrap(),
            "--fs-mode",
            mode,
            "--require-fs-mode",
            "--json",
        ];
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

    fn cmd(&self, body: &str) -> Output {
        let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
        self.exec_argv(&[shell.to_str().unwrap(), "/c", body])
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
    println!("cli_status: {:?}", out.status.code());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
        println!("exec_exit_code: {}", v["exit_code"]);
        println!("exec_stdout: {}", v["stdout"].as_str().unwrap_or(""));
        println!("exec_stderr: {}", v["stderr"].as_str().unwrap_or(""));
        if let Some(denials) = v.get("network_denials") {
            if denials.as_array().is_some_and(|a| !a.is_empty()) {
                println!("network_denials: {denials}");
            }
        }
    } else {
        println!("raw_stdout: {stdout}");
        println!("raw_stderr: {stderr}");
    }
}

#[test]
fn repro_1_git_read_and_write() {
    for mode in ["cbcow-through", "cbcow-private", "copy-private"] {
        println!("\n########## REPRO 1: GIT ({mode}) ##########");
        let s = Session::start(mode, true, &[("a.txt", "hello\n")]);
        log_output(&format!("{mode} / git status"), &s.cmd("git status"));
        log_output(&format!("{mode} / git log -1"), &s.cmd("git log -1 --oneline"));
        log_output(
            &format!("{mode} / modify + git add + git commit"),
            &s.cmd("echo world>> a.txt && git add a.txt && git commit -m \"sandbox commit\""),
        );
        log_output(
            &format!("{mode} / git checkout -b new-branch"),
            &s.cmd("git checkout -b new-branch"),
        );
    }
}

#[test]
fn repro_2_npm_install() {
    let pkg = r#"{"name":"repro","version":"1.0.0","dependencies":{"ms":"2.1.3"}}"#;
    for mode in ["cbcow-through", "cbcow-private", "copy-private"] {
        println!("\n########## REPRO 2: NPM INSTALL ({mode}) ##########");
        let s = Session::start(mode, false, &[("package.json", pkg)]);
        log_output(
            &format!("{mode} / env check (node, npm, APPDATA, LOCALAPPDATA, TEMP)"),
            &s.cmd("where node & where npm & node -v & npm -v & echo APPDATA=%APPDATA% & echo LOCALAPPDATA=%LOCALAPPDATA% & echo TEMP=%TEMP%"),
        );
        log_output(
            &format!("{mode} / direct argv: npm install"),
            &s.exec_argv(&["npm", "install"]),
        );
        log_output(
            &format!("{mode} / cmd: npm install (default cache)"),
            &s.cmd("npm install --no-audit --no-fund"),
        );
        log_output(
            &format!("{mode} / cmd: npm install --cache %TEMP%\\npm-cache"),
            &s.cmd("npm install --no-audit --no-fund --cache \"%TEMP%\\npm-cache\""),
        );
    }
}

#[test]
fn repro_3_cancel_running_command() {
    use deltabox_core::coordinator::{CoordinatorOptions, SessionCoordinator};
    use deltabox_core::protocol::ExecParams;

    let shell = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/cmd.exe");
    for mode in ["cbcow-through", "cbcow-private", "copy-private"] {
        println!("\n########## REPRO 3: CANCEL ({mode}) ##########");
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
        // ping -n 20 takes ~19s if NOT cancelled; if cancelled at t=3s it should return around 3-5s.
        let result = coordinator.exec(ExecParams {
            session_id: s.id.clone(),
            argv: vec![
                shell.to_str().unwrap().into(),
                "/c".into(),
                "ping -n 20 127.0.0.1 >nul".into(),
            ],
            cwd: None,
            env: None,
            label: None,
            execution_profile: Default::default(),
            network_allow: Vec::new(),
            fs_read_allow: Vec::new(),
            fs_write_allow: Vec::new(),
        });
        let elapsed = started.elapsed();
        canceller.join().unwrap();
        println!(
            "[{mode}] elapsed={:?}, cancelled_effectively={}, result={result:?}",
            elapsed,
            elapsed < Duration::from_secs(12)
        );
    }
}
