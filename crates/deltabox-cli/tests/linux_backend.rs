#![cfg(any(target_os = "linux", target_os = "macos"))]

#[cfg(target_os = "linux")]
use deltabox_core::backend::linux_sandlock::SandlockBackend;
#[cfg(target_os = "macos")]
use deltabox_core::backend::macos_seatbelt::SeatbeltBackend;
use deltabox_core::backend::SandboxBackend;
#[cfg(target_os = "macos")]
use deltabox_core::protocol::{
    AbortParams, CheckpointParams, CommitParams, DiffParams, ExecParams,
};
use deltabox_core::protocol::{ExecRequest, ExecResult, SessionSpec};
#[cfg(target_os = "macos")]
use deltabox_core::session::SessionManager;
use std::path::{Path, PathBuf};

fn native_backend() -> Box<dyn SandboxBackend> {
    #[cfg(target_os = "linux")]
    return Box::new(SandlockBackend::new());
    #[cfg(target_os = "macos")]
    return Box::new(SeatbeltBackend::new());
}

/// Run one command through the backend directly, with the default agent
/// policy over `project`. This is how session managers drive it: one session
/// per command, no copy-on-write layer.
fn exec_direct(
    project: &Path,
    script: &str,
    cwd: Option<PathBuf>,
    env: Option<Vec<(String, String)>>,
) -> ExecResult {
    // Backends compare real paths, and macOS temp dirs sit behind
    // /var -> /private/var. That includes the store: Seatbelt's shadow copy of
    // the project, where the command runs, lives inside it.
    let project = std::fs::canonicalize(project).unwrap();
    let cwd = cwd.map(|cwd| std::fs::canonicalize(cwd).unwrap());
    // Outside the project: Seatbelt's shadow mode copies the project into the
    // store, which must not copy itself.
    let store = tempfile::tempdir().unwrap();
    let spec = SessionSpec {
        project: project.clone(),
        host_project: None,
        store_dir: std::fs::canonicalize(store.path()).unwrap(),
        policy: deltabox_core::policy::Policy::default_agent(),
        resolved_deny_paths: None,
    };
    let mut backend = native_backend();
    backend.start_session("direct", &spec).unwrap();
    let result = backend
        .exec(
            "direct",
            ExecRequest {
                argv: vec!["sh".into(), "-c".into(), script.into()],
                cwd,
                env,
            },
        )
        .unwrap();
    backend.stop_session("direct").unwrap();
    result
}

#[test]
fn exec_captures_output_and_exit_status() {
    let dir = tempfile::tempdir().unwrap();
    let result = exec_direct(dir.path(), "echo out; echo err 1>&2; exit 3", None, None);
    assert_eq!(result.exit_code, Some(3));
    assert_eq!(result.stdout, "out\n");
    assert_eq!(result.stderr, "err\n");
    assert!(!result.truncated);
}

#[test]
fn secrets_are_denied_to_a_direct_command() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
    let result = exec_direct(
        dir.path(),
        "cat .env; printf x > .env",
        Some(dir.path().into()),
        None,
    );
    assert_ne!(result.exit_code, Some(0), "reading .env must be denied");
    assert!(!result.stdout.contains("SECRET"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".env")).unwrap(),
        "SECRET=1\n"
    );
}

#[test]
fn direct_exec_applies_cwd_env_and_a_clean_environment() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::env::set_var("DELTABOX_TEST_CALLER_SECRET", "leaked");
    let result = exec_direct(
        dir.path(),
        "pwd; printf '%s|%s' \"$DBX_VAR\" \"${DELTABOX_TEST_CALLER_SECRET:-}\"",
        Some(dir.path().join("sub")),
        Some(vec![("DBX_VAR".into(), "hello-env".into())]),
    );
    assert_eq!(result.exit_code, Some(0), "{result:?}");
    assert!(result.stdout.contains("sub"), "cwd passthrough: {result:?}");
    assert!(result.stdout.ends_with("hello-env|"), "env: {result:?}");
}

#[cfg(target_os = "macos")]
fn start_project() -> (tempfile::TempDir, SessionManager, String) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hello\n").unwrap();
    std::fs::write(dir.path().join("del.txt"), "delete me\n").unwrap();
    let mut manager = SessionManager::new(dir.path(), native_backend()).unwrap();
    let info = manager.start(None).unwrap();
    (dir, manager, info.session_id)
}

#[cfg(target_os = "macos")]
fn exec_sh(manager: &mut SessionManager, session_id: &str, script: &str) -> (i32, String, String) {
    let result = manager
        .exec(ExecParams {
            session_id: session_id.to_string(),
            argv: vec!["sh".into(), "-c".into(), script.into()],
            cwd: None,
            env: None,
            label: None,
            execution_profile: Default::default(),
                network_allow: Vec::new(),
                fs_read_allow: Vec::new(),
                fs_write_allow: Vec::new(),
        })
        .unwrap();
    (result.exit_code.unwrap_or(-1), result.stdout, result.stderr)
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn exec_captures_output_and_keeps_host_clean() {
    let (dir, mut manager, sid) = start_project();
    let (code, stdout, stderr) = exec_sh(
        &mut manager,
        &sid,
        "echo out; echo err 1>&2; printf x > created.txt",
    );
    assert_eq!(code, 0);
    assert!(stdout.contains("out"));
    assert!(stderr.contains("err"));
    assert!(!dir.path().join("created.txt").exists());

    let diff = manager
        .diff(DiffParams {
            session_id: sid.clone(),
            from: None,
            to: None,
        })
        .unwrap();
    assert_eq!(diff.changes.len(), 1);
    assert_eq!(diff.changes[0].path, "created.txt");
    assert!(matches!(
        diff.changes[0].kind,
        deltabox_core::changeset::ChangeKind::Added
    ));

    manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: Some("c1".into()),
        })
        .unwrap();
    manager
        .abort(AbortParams {
            session_id: sid,
            checkpoint: None,
        })
        .unwrap();
    assert!(!dir.path().join("created.txt").exists());
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn checkpoint_abort_roundtrip() {
    let (_dir, mut manager, sid) = start_project();
    exec_sh(&mut manager, &sid, "printf 'v1' > a.txt");
    let ckpt = manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: Some("before-v2".into()),
        })
        .unwrap();
    exec_sh(&mut manager, &sid, "printf 'v2' > a.txt; printf x > b.txt");

    let diff = manager
        .diff(DiffParams {
            session_id: sid.clone(),
            from: None,
            to: None,
        })
        .unwrap();
    assert_eq!(diff.changes.len(), 2);
    let a = diff.changes.iter().find(|c| c.path == "a.txt").unwrap();
    assert!(a.text_diff.is_some());

    manager
        .abort(AbortParams {
            session_id: sid.clone(),
            checkpoint: Some(ckpt.id),
        })
        .unwrap();
    let (code, out, _) = exec_sh(&mut manager, &sid, "cat a.txt");
    assert_eq!(code, 0);
    assert_eq!(out, "v1");
    let (code, _, _) = exec_sh(&mut manager, &sid, "test -e b.txt");
    assert_ne!(code, 0, "b.txt must be gone after abort");
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn commit_applies_to_host() {
    let (dir, mut manager, sid) = start_project();
    exec_sh(&mut manager, &sid, "printf 'committed' > committed.txt");
    manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: None,
        })
        .unwrap();
    let result = manager
        .commit(CommitParams {
            session_id: sid.clone(),
            checkpoint: None,
            ours: false,
            merge: false,
        })
        .unwrap();
    assert!(result.applied >= 1);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("committed.txt")).unwrap(),
        "committed"
    );
    assert_eq!(manager.status(&sid).unwrap().pending_changes, 0);
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn deletion_state_survives_checkpoint_and_abort() {
    let (dir, mut manager, sid) = start_project();
    exec_sh(&mut manager, &sid, "rm del.txt");
    manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: Some("after-rm".into()),
        })
        .unwrap();
    exec_sh(&mut manager, &sid, "printf x > new.txt");
    manager
        .abort(AbortParams {
            session_id: sid.clone(),
            checkpoint: None,
        })
        .unwrap();
    let (deleted_code, _, _) = exec_sh(&mut manager, &sid, "test -e del.txt");
    let (new_code, _, _) = exec_sh(&mut manager, &sid, "test -e new.txt");
    assert_ne!(
        deleted_code, 0,
        "checkpoint deletion remains visible after abort"
    );
    assert_ne!(new_code, 0, "post-checkpoint file is removed by abort");
    #[cfg(target_os = "linux")]
    assert!(!dir.path().join("del.txt").exists());
    #[cfg(target_os = "macos")]
    assert!(
        dir.path().join("del.txt").exists(),
        "macOS keeps the real project untouched until commit"
    );
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn secrets_are_hard_denied() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hello\n").unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
    let mut manager = SessionManager::new(dir.path(), native_backend()).unwrap();
    let info = manager.start(None).unwrap();
    let sid = info.session_id;
    let (code, _, _) = exec_sh(&mut manager, &sid, "cat .env");
    assert_ne!(code, 0, "reading .env must be denied");
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".env")).unwrap(),
        "SECRET=1\n"
    );
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn stop_discards_pending() {
    let (dir, mut manager, sid) = start_project();
    exec_sh(&mut manager, &sid, "printf x > pending.txt");
    manager.stop(&sid).unwrap();
    assert!(!dir.path().join("pending.txt").exists());
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn checkpoint_before_deletion_abort_restores() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub/deep")).unwrap();
    std::fs::write(dir.path().join("sub/deep/a.txt"), "a").unwrap();
    std::fs::write(dir.path().join("sub/b.txt"), "b").unwrap();
    let mut manager = SessionManager::new(dir.path(), native_backend()).unwrap();
    let info = manager.start(None).unwrap();
    let sid = info.session_id;

    manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: Some("before-rm".into()),
        })
        .unwrap();
    let (code, stdout, stderr) = exec_sh(&mut manager, &sid, "rm -rf sub");
    assert_eq!(
        code, 0,
        "rm -rf failed: stdout={stdout:?} stderr={stderr:?}"
    );
    for script in ["cat sub/b.txt", "ls sub/b.txt", "test -e sub/b.txt"] {
        let (code, stdout, stderr) = exec_sh(&mut manager, &sid, script);
        assert_ne!(
            code, 0,
            "{script:?} saw a file deleted inside the sandbox: stdout={stdout:?} stderr={stderr:?}"
        );
    }

    manager
        .abort(AbortParams {
            session_id: sid.clone(),
            checkpoint: None,
        })
        .unwrap();
    let (code, _, _) = exec_sh(&mut manager, &sid, "test -f sub/deep/a.txt");
    assert_eq!(code, 0, "abort restores files deleted after the checkpoint");
    assert!(dir.path().join("sub/deep/a.txt").exists());
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn delete_then_checkpoint_then_commit_applies_deletion() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/b.txt"), "b").unwrap();
    let mut manager = SessionManager::new(dir.path(), native_backend()).unwrap();
    let info = manager.start(None).unwrap();
    let sid = info.session_id;

    exec_sh(&mut manager, &sid, "rm -rf sub");
    manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: Some("after-rm".into()),
        })
        .unwrap();
    manager
        .commit(CommitParams {
            session_id: sid.clone(),
            checkpoint: None,
            ours: false,
            merge: false,
        })
        .unwrap();
    assert!(
        !dir.path().join("sub/b.txt").exists(),
        "commit applies the deletion to the host project"
    );
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn binary_edit_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("hello.txt"), "hello\n").unwrap();
    std::fs::write(dir.path().join("bin.dat"), [1u8, 2, 3]).unwrap();
    let mut manager = SessionManager::new(dir.path(), native_backend()).unwrap();
    let info = manager.start(None).unwrap();
    let sid = info.session_id;

    manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: Some("before-bin-edit".into()),
        })
        .unwrap();
    exec_sh(&mut manager, &sid, "printf '\\000\\002\\003' > bin.dat");
    let diff = manager
        .diff(DiffParams {
            session_id: sid.clone(),
            from: None,
            to: None,
        })
        .unwrap();
    let bin = diff.changes.iter().find(|c| c.path == "bin.dat").unwrap();
    assert!(bin.is_binary, "binary file is marked, not text-diffed");
    assert!(bin.text_diff.is_none());

    manager
        .abort(AbortParams {
            session_id: sid.clone(),
            checkpoint: None,
        })
        .unwrap();
    let (code, out, _) = exec_sh(&mut manager, &sid, "od -An -tx1 bin.dat | tr -d ' \\n'");
    assert_eq!(code, 0);
    assert_eq!(out.trim(), "010203", "abort restores binary content");
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn exec_cwd_and_env() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sub")).unwrap();
    std::fs::write(dir.path().join("sub/inner.txt"), "x").unwrap();
    let mut manager = SessionManager::new(dir.path(), native_backend()).unwrap();
    let info = manager.start(None).unwrap();
    let sid = info.session_id;

    let result = manager
        .exec(ExecParams {
            session_id: sid.clone(),
            argv: vec![
                "sh".into(),
                "-c".into(),
                "pwd; printf '%s' \"$DBX_VAR\"".into(),
            ],
            cwd: Some(dir.path().join("sub")),
            env: Some(vec![("DBX_VAR".into(), "hello-env".into())]),
            label: Some("cwd-env".into()),
            execution_profile: Default::default(),
                network_allow: Vec::new(),
                fs_read_allow: Vec::new(),
                fs_write_allow: Vec::new(),
        })
        .unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert!(result.stdout.contains("sub"), "cwd passthrough");
    assert!(result.stdout.contains("hello-env"), "env override");
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn fs_read_write_roundtrip() {
    let (dir, mut manager, sid) = start_project();
    let path = dir.path().join("new.txt");
    manager
        .write_file(&sid, &path, b"tracked content".to_vec())
        .unwrap();
    let result = manager.read_file(&sid, &path).unwrap();
    assert_eq!(result.size, 15);
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&result.content_base64)
        .unwrap();
    assert_eq!(bytes, b"tracked content");
    assert!(!path.exists(), "write stays in the COW layer until commit");

    let diff = manager
        .diff(DiffParams {
            session_id: sid.clone(),
            from: None,
            to: None,
        })
        .unwrap();
    assert!(diff.changes.iter().any(|c| c.path == "new.txt"));

    manager
        .checkpoint(CheckpointParams {
            session_id: sid.clone(),
            label: None,
        })
        .unwrap();
    manager
        .commit(CommitParams {
            session_id: sid.clone(),
            checkpoint: None,
            ours: false,
            merge: false,
        })
        .unwrap();
    assert!(path.exists());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "tracked content");
}

// Exercises the copy-on-write session mode, which only Seatbelt keeps.
#[cfg(target_os = "macos")]
#[test]
fn fs_ops_deny_secrets_and_outside_paths() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "SECRET=1\n").unwrap();
    let mut manager = SessionManager::new(dir.path(), native_backend()).unwrap();
    let info = manager.start(None).unwrap();
    let sid = info.session_id;

    let read = manager.read_file(&sid, &dir.path().join(".env"));
    assert!(read.is_err(), "fs.read must deny secret paths");
    let write = manager.write_file(&sid, &dir.path().join(".env"), b"x".to_vec());
    assert!(write.is_err(), "fs.write must deny secret paths");
    let outside = manager.read_file(&sid, &PathBuf::from("/etc/hostname"));
    assert!(outside.is_err(), "fs.read outside project must fail");
}

/// A rooted write grant must not be able to reach a resolved deny: this is the
/// property the `read-write` execution profile leans on to widen host access
/// while the backing project stays unreachable.
#[cfg(target_os = "linux")]
#[test]
fn rooted_write_grant_cannot_escape_resolved_denies() {
    use deltabox_core::policy::Policy;
    use deltabox_core::protocol::{ExecutionProfile, ExecRequest, SessionSpec};

    let view = tempfile::tempdir().unwrap();
    let backing = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(backing.path().join("secret.txt"), "secret\n").unwrap();

    let mut policy = Policy::default_agent();
    policy.apply_execution_profile(ExecutionProfile::ReadWrite);
    let spec = SessionSpec {
        project: view.path().to_path_buf(),
        host_project: Some(backing.path().to_path_buf()),
        store_dir: view.path().join("store"),
        policy,
        resolved_deny_paths: Some(vec![backing.path().to_path_buf()]),
    };

    let mut backend = native_backend();
    backend.start_session("rooted", &spec).unwrap();
    let mut run = |script: String| {
        backend
            .exec(
                "rooted",
                ExecRequest {
                    argv: vec!["sh".into(), "-c".into(), script],
                    cwd: None,
                    env: None,
                },
            )
            .unwrap()
    };

    let widened = run(format!("printf widened > '{}'", outside.path().join("ok.txt").display()));
    assert_eq!(widened.exit_code, Some(0), "read-write must reach host paths");
    assert!(outside.path().join("ok.txt").exists());

    let leak = backing.path().join("leak.txt");
    let denied = run(format!("printf hacked > '{}'", leak.display()));
    assert_ne!(denied.exit_code, Some(0), "the resolved deny must win");
    assert!(!leak.exists(), "a rooted grant escaped the resolved deny");

    let secret = run(format!("cat '{}'", backing.path().join("secret.txt").display()));
    assert_ne!(secret.exit_code, Some(0), "denied reads must win too");
    assert!(secret.stdout.is_empty());

    backend.stop_session("rooted").unwrap();
}

/// Per-command filesystem grants open exactly the named paths: rx for a read
/// grant, rwx for a write grant, nothing for an ungranted sibling.
#[cfg(target_os = "linux")]
#[test]
fn exec_fs_grants_open_only_the_named_paths() {
    use deltabox_core::policy::Policy;
    use deltabox_core::protocol::{ExecRequest, SessionSpec};

    // The Linux backend always lets commands read `/tmp`, so the granted and
    // ungranted directories live under the build directory instead.
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/fs-grant-tests");
    std::fs::create_dir_all(&base).unwrap();
    let base = std::fs::canonicalize(base).unwrap();
    let view = tempfile::tempdir().unwrap();
    let readable = tempfile::tempdir_in(&base).unwrap();
    let writable = tempfile::tempdir_in(&base).unwrap();
    let ungranted = tempfile::tempdir_in(&base).unwrap();
    std::fs::write(readable.path().join("sdk.txt"), "sdk\n").unwrap();
    std::fs::write(ungranted.path().join("other.txt"), "other\n").unwrap();

    let mut policy = Policy::default_agent();
    policy.filesystem.allow_approval = true;
    policy
        .apply_fs_grants(&[readable.path().to_path_buf()], &[writable.path().to_path_buf()])
        .unwrap();
    let spec = SessionSpec {
        project: view.path().to_path_buf(),
        host_project: None,
        store_dir: view.path().join("store"),
        policy,
        resolved_deny_paths: None,
    };

    let mut backend = native_backend();
    backend.start_session("grants", &spec).unwrap();
    let mut run = |script: String| {
        backend
            .exec(
                "grants",
                ExecRequest {
                    argv: vec!["sh".into(), "-c".into(), script],
                    cwd: None,
                    env: None,
                },
            )
            .unwrap()
    };

    let read = run(format!("cat '{}'", readable.path().join("sdk.txt").display()));
    assert_eq!(read.exit_code, Some(0), "an rx grant must be readable");
    assert_eq!(read.stdout, "sdk\n");
    let read_write = run(format!("printf x > '{}'", readable.path().join("w.txt").display()));
    assert_ne!(read_write.exit_code, Some(0), "an rx grant must not be writable");

    let write = run(format!("printf ok > '{}'", writable.path().join("out.txt").display()));
    assert_eq!(write.exit_code, Some(0), "an rwx grant must be writable");
    assert_eq!(std::fs::read_to_string(writable.path().join("out.txt")).unwrap(), "ok");

    let other = run(format!("cat '{}'", ungranted.path().join("other.txt").display()));
    assert_ne!(other.exit_code, Some(0), "an ungranted sibling must stay blocked");
    let other_write = run(format!("printf x > '{}'", ungranted.path().join("n.txt").display()));
    assert_ne!(other_write.exit_code, Some(0));
    assert!(!ungranted.path().join("n.txt").exists());

    backend.stop_session("grants").unwrap();
}
