//! The platform-independent plan for one command.
//!
//! Every session manager (Linux FUSE, macOS APFS, copy-private, Windows
//! WinFsp and copy-private) turns an `ExecParams` into the policy that command
//! runs under in the same way: refuse grants nothing would enforce, apply the
//! execution profile, then this command's network approvals and filesystem
//! grants on top of the session's standing policy. [`PreparedExec::build`] is
//! that step, written once. Each OS backend (`linux_sandlock`,
//! `macos_seatbelt`, Windows MXC) then only translates the prepared policy into
//! its own sandbox primitives, including the network proxy and environment it
//! starts the command with.

use crate::coordinator::CommandExecutionMode;
use crate::pathmap::PathMapper;
use crate::policy::Policy;
use crate::protocol::{ExecParams, ExecRequest, ExecutionProfile};
use crate::{Error, Result};
use std::path::{Path, PathBuf};

/// The per-command requests that widen a session's standing policy.
#[derive(Debug, Clone, Copy)]
pub struct ExecGrants<'a> {
    pub execution_profile: ExecutionProfile,
    pub network_allow: &'a [String],
    pub fs_read_allow: &'a [PathBuf],
    pub fs_write_allow: &'a [PathBuf],
}

impl<'a> ExecGrants<'a> {
    pub fn of(params: &'a ExecParams) -> Self {
        Self {
            execution_profile: params.execution_profile,
            network_allow: &params.network_allow,
            fs_read_allow: &params.fs_read_allow,
            fs_write_allow: &params.fs_write_allow,
        }
    }

    /// Grants exist to widen a sandbox; a trusted command has none, so a
    /// grant would silently mean nothing. Refused the same way everywhere.
    pub fn check_execution(&self, execution: CommandExecutionMode) -> Result<()> {
        if execution != CommandExecutionMode::Trusted {
            return Ok(());
        }
        if !(self.fs_read_allow.is_empty() && self.fs_write_allow.is_empty()) {
            return Err(Error::Unsupported(
                "filesystem grants require deltabox isolation".into(),
            ));
        }
        if !self.network_allow.is_empty() {
            return Err(Error::Unsupported(
                "network grants require deltabox isolation".into(),
            ));
        }
        Ok(())
    }
}

/// The effective policy for one sandboxed command.
#[derive(Debug, Clone)]
pub struct PreparedExec {
    /// The session's policy with this command's profile and grants applied.
    pub policy: Policy,
    pub execution_profile: ExecutionProfile,
    /// Host paths this command alone may read (rx), resolved and checked
    /// against the deny rules. Write grants are listed here too.
    pub granted_read: Vec<PathBuf>,
    /// Host directories this command alone may write (rwx).
    pub granted_write: Vec<PathBuf>,
}

impl PreparedExec {
    /// Plan one sandboxed command from the session's standing `policy`.
    pub fn build(policy: &Policy, grants: ExecGrants<'_>) -> Result<Self> {
        let mut policy = policy.clone();
        policy.apply_execution_profile(grants.execution_profile);
        policy.apply_network_allow(grants.network_allow)?;
        // `apply_fs_grants` appends what it adds, so this command's grants
        // are the entries past the profile's own.
        let (read_base, write_base) = (
            policy.filesystem.read.len(),
            policy.filesystem.write.len(),
        );
        policy.apply_fs_grants(grants.fs_read_allow, grants.fs_write_allow)?;
        let granted_read = policy.filesystem.read[read_base..].to_vec();
        let granted_write = policy.filesystem.write[write_base..].to_vec();
        Ok(Self {
            policy,
            execution_profile: grants.execution_profile,
            granted_read,
            granted_write,
        })
    }

    /// For a session whose commands must not reach the backing project
    /// (`view` is a private copy of `host`): refuse a profile that would let
    /// them. Through sessions write the host on purpose and skip this.
    pub fn ensure_backing_project_is_deniable(&self, view: &Path, host: &Path) -> Result<()> {
        self.execution_profile
            .ensure_backing_project_is_deniable(view, host)
    }
}

impl PathMapper {
    /// Map a command's argv, cwd and environment from host-project paths to
    /// the session view. A missing cwd stays missing; callers pick the default.
    pub fn map_request(
        &self,
        argv: Vec<String>,
        cwd: Option<&Path>,
        env: Option<Vec<(String, String)>>,
    ) -> Result<ExecRequest> {
        Ok(ExecRequest {
            argv: argv.into_iter().map(|value| self.map_arg(&value)).collect(),
            cwd: cwd.map(|path| self.map_path(path)),
            env: env
                .map(|values| {
                    values
                        .into_iter()
                        .map(|(key, value)| self.map_env(&key, &value).map(|value| (key, value)))
                        .collect::<Result<Vec<_>>>()
                })
                .transpose()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grants<'a>(network: &'a [String], read: &'a [PathBuf], write: &'a [PathBuf]) -> ExecGrants<'a> {
        ExecGrants {
            execution_profile: ExecutionProfile::WorkspaceWrite,
            network_allow: network,
            fs_read_allow: read,
            fs_write_allow: write,
        }
    }

    #[test]
    fn trusted_commands_refuse_grants_nothing_would_enforce() {
        let dir = [PathBuf::from("/usr")];
        let host = ["example.com:443".to_string()];
        for (g, message) in [
            (grants(&[], &dir, &[]), "filesystem grants"),
            (grants(&host, &[], &[]), "network grants"),
        ] {
            let error = g.check_execution(CommandExecutionMode::Trusted).unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
            assert!(g.check_execution(CommandExecutionMode::Sandboxed).is_ok());
        }
        assert!(grants(&[], &[], &[])
            .check_execution(CommandExecutionMode::Trusted)
            .is_ok());
    }

    #[test]
    fn build_separates_this_commands_grants_from_the_standing_policy() {
        let dir = tempfile::tempdir().unwrap();
        let (sdk, out) = (dir.path().join("sdk"), dir.path().join("out"));
        std::fs::create_dir(&sdk).unwrap();
        std::fs::create_dir(&out).unwrap();
        let base = Policy::default_agent();
        let prepared = PreparedExec::build(
            &base,
            grants(&[], std::slice::from_ref(&sdk), std::slice::from_ref(&out)),
        )
        .unwrap();
        let sdk = sdk.canonicalize().unwrap();
        let out = out.canonicalize().unwrap();
        assert!(prepared.granted_read.contains(&sdk));
        assert_eq!(prepared.granted_write, [out]);
        assert_eq!(
            &prepared.policy.filesystem.read[..base.filesystem.read.len()],
            &base.filesystem.read[..]
        );
        // The standing policy itself is never widened.
        assert!(!base.filesystem.read.contains(&sdk));
    }

    #[cfg(unix)]
    #[test]
    fn map_request_maps_host_paths_into_the_view() {
        let mapper = PathMapper::new("/host/project", "/view");
        let request = mapper
            .map_request(
                vec!["cat".into(), "/host/project/a.txt".into()],
                Some(Path::new("/host/project/src")),
                Some(vec![("OUT".into(), "/host/project/out".into())]),
            )
            .unwrap();
        assert_eq!(request.argv, ["cat", "/view/a.txt"]);
        assert_eq!(request.cwd.as_deref(), Some(Path::new("/view/src")));
        assert_eq!(request.env.unwrap(), [("OUT".to_string(), "/view/out".to_string())]);
        assert_eq!(mapper.map_request(vec![], None, None).unwrap().cwd, None);
    }
}
