//! What each platform genuinely cannot do, in one table.
//!
//! Linux, macOS and Windows implement the same session contract. Where an OS
//! or its backend has a real limitation (Windows MXC cannot cap resources, the
//! macOS native provider has no group commit), it is a named [`Feature`] in
//! this table, keyed by `(os, fs_mode, execution_mode)`. Preflight checks call
//! [`PlatformCapabilities::require`], `SessionInfo.filesystem.degraded_protections`
//! is derived from it, and the cross-platform conformance suite gates its
//! scenarios on it. A backend must not add an `Error::Unsupported` for a
//! limitation that is not listed here.

use crate::coordinator::CommandExecutionMode;
use crate::protocol::{DurabilityMode, FilesystemMode};
use crate::{Error, Result};

/// The operating system a session runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

impl Os {
    /// The OS this build targets.
    pub const fn current() -> Self {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::Macos
        } else {
            Os::Linux
        }
    }

    fn name(self) -> &'static str {
        match self {
            Os::Linux => "Linux",
            Os::Macos => "macOS",
            Os::Windows => "Windows",
        }
    }
}

/// A behavior that some `(os, fs_mode, execution_mode)` combinations lack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feature {
    /// `ExecutionProfile::ReadWrite` (host-wide writes outside the session).
    ReadWriteProfile,
    /// Standing `filesystem.write` roots other than the project (`.`).
    StandingWriteGrants,
    /// `durability = strict`.
    StrictDurability,
    /// `group_commit_ms` with strict durability.
    GroupCommit,
    /// Symlinks (reparse points on Windows) inside the session tree.
    Symlinks,
    /// CPU, memory, process and open-file limits from `[limits]`.
    ResourceLimits,
    /// `ExecResult.background_terminated` reliably counts the stopped
    /// descendants. Without it they are still stopped: Linux counts the ones
    /// still alive at exit (a child that was still starting may die on its
    /// own first), and Windows MXC cannot count them at all.
    BackgroundCount,
    /// `CommandExecutionMode::Trusted` for this filesystem mode.
    TrustedExecution,
}

impl Feature {
    /// The name reported in `degraded_protections` for a protection feature.
    fn protection(self) -> Option<&'static str> {
        match self {
            Feature::ResourceLimits => Some("resource-limits"),
            _ => None,
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Feature::ReadWriteProfile => "read-write execution profiles",
            Feature::StandingWriteGrants => "standing filesystem write grants outside the project",
            Feature::StrictDurability => "strict durability",
            Feature::GroupCommit => "group commit",
            Feature::Symlinks => "symlinks",
            Feature::ResourceLimits => "resource limits",
            Feature::BackgroundCount => "counting stopped background processes",
            Feature::TrustedExecution => "trusted execution",
        }
    }
}

/// The capabilities of one `(os, fs_mode, execution_mode)` combination.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlatformCapabilities {
    pub os: Os,
    pub fs_mode: FilesystemMode,
    pub execution: CommandExecutionMode,
    /// Writes reach the host project as they happen, not on commit. This is
    /// the contract of `cbcow-through`, not a limitation.
    pub writes_through_before_commit: bool,
    /// Commits publish `.git` like any other directory. copy-private keeps a
    /// shadow `.git` so git works in the private tree, but never publishes
    /// it: the shadow follows the host's `.git` after a commit. This is the
    /// copy-private contract on every OS, not a limitation.
    pub publishes_git_metadata: bool,
    missing: Vec<Feature>,
}

impl PlatformCapabilities {
    /// The table: every genuine limitation, and nothing else.
    pub fn for_platform(os: Os, fs_mode: FilesystemMode, execution: CommandExecutionMode) -> Self {
        use Feature::*;
        let mut missing = Vec::new();
        match os {
            Os::Linux => missing.push(BackgroundCount),
            Os::Macos => {
                missing.push(GroupCommit);
            }
            Os::Windows => {
                missing.extend([
                    ReadWriteProfile,
                    StandingWriteGrants,
                    Symlinks,
                    ResourceLimits,
                    BackgroundCount,
                    GroupCommit,
                    StrictDurability,
                ]);
            }
        }
        missing.sort_by_key(|f| *f as u8);
        missing.dedup();
        Self {
            os,
            fs_mode,
            execution,
            writes_through_before_commit: true,
            publishes_git_metadata: true,
            missing,
        }
    }

    /// The capabilities of `fs_mode` on the OS this build targets.
    pub fn current(fs_mode: FilesystemMode, execution: CommandExecutionMode) -> Self {
        Self::for_platform(Os::current(), fs_mode, execution)
    }

    pub fn supports(&self, feature: Feature) -> bool {
        !self.missing.contains(&feature)
    }

    /// `Error::Unsupported` naming the feature and where it is missing.
    pub fn require(&self, feature: Feature) -> Result<()> {
        if self.supports(feature) {
            return Ok(());
        }
        Err(Error::Unsupported(format!(
            "{} {} sessions do not support {}",
            self.os.name(),
            mode_name(self.fs_mode),
            feature.describe()
        )))
    }

    /// Preflight for a session start: the durability it asks for.
    pub fn check_start(&self, durability: DurabilityMode, group_commit_ms: Option<u64>) -> Result<()> {
        if durability == DurabilityMode::Strict {
            self.require(Feature::StrictDurability)?;
        }
        if group_commit_ms.is_some() {
            self.require(Feature::GroupCommit)?;
        }
        if self.execution == CommandExecutionMode::Trusted {
            self.require(Feature::TrustedExecution)?;
        }
        Ok(())
    }

    /// Protections the sandbox cannot enforce here, for
    /// `SessionInfo.filesystem.degraded_protections`. Trusted sessions have
    /// no sandbox, so they report none.
    pub fn degraded_protections(&self) -> Vec<String> {
        if self.execution == CommandExecutionMode::Trusted {
            return Vec::new();
        }
        self.missing
            .iter()
            .filter_map(|f| f.protection())
            .map(Into::into)
            .collect()
    }

    /// Every feature this combination lacks.
    pub fn missing(&self) -> &[Feature] {
        &self.missing
    }
}

fn mode_name(_mode: FilesystemMode) -> &'static str {
    "cbcow-through"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(os: Os) -> PlatformCapabilities {
        PlatformCapabilities::for_platform(
            os,
            FilesystemMode::CbcowThrough,
            CommandExecutionMode::Sandboxed,
        )
    }

    #[test]
    fn linux_lacks_only_an_exact_background_count() {
        assert_eq!(caps(Os::Linux).missing(), [Feature::BackgroundCount]);
        assert!(caps(Os::Linux).degraded_protections().is_empty());
    }

    #[test]
    fn cbcow_through_writes_before_commit_and_publishes_git_metadata() {
        for os in [Os::Linux, Os::Macos, Os::Windows] {
            assert!(caps(os).writes_through_before_commit);
            assert!(caps(os).publishes_git_metadata);
        }
    }

    #[test]
    fn windows_limits_are_explicit() {
        let c = caps(Os::Windows);
        for f in [
            Feature::ReadWriteProfile,
            Feature::StandingWriteGrants,
            Feature::Symlinks,
            Feature::ResourceLimits,
            Feature::BackgroundCount,
            Feature::GroupCommit,
            Feature::StrictDurability,
        ] {
            assert!(!c.supports(f), "{f:?}");
        }
        assert_eq!(c.degraded_protections(), ["resource-limits"]);
        assert!(c.supports(Feature::TrustedExecution));
    }

    #[test]
    fn macos_cbcow_has_strict_durability_but_no_group_commit() {
        let c = caps(Os::Macos);
        assert!(c.supports(Feature::StrictDurability));
        assert!(!c.supports(Feature::GroupCommit));
    }

    #[test]
    fn require_names_the_feature_mode_and_os() {
        let error = caps(Os::Windows)
            .check_start(DurabilityMode::Strict, None)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unsupported on this platform: Windows cbcow-through sessions do not support strict durability"
        );
    }

    #[test]
    fn trusted_sessions_report_no_degraded_protections() {
        let c = PlatformCapabilities::for_platform(
            Os::Windows,
            FilesystemMode::CbcowThrough,
            CommandExecutionMode::Trusted,
        );
        assert!(c.degraded_protections().is_empty());
    }
}
