//! Git worktree isolation for durable coding agent sessions (ADR-0051).
//!
//! Each coding run can isolate file edits, builds, and tests in its own Git worktree
//! and branch (`deepseek/run-<run_id>`) without mutating the operator's active checkout.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use tokio::process::Command;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub run_id: String,
    pub repo_root: PathBuf,
    pub worktree_path: PathBuf,
    pub branch_name: String,
    pub base_ref: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeStatus {
    pub worktree_path: PathBuf,
    pub branch_name: String,
    pub clean: bool,
    pub changed_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeError {
    pub code: &'static str,
    pub message: String,
}

impl WorktreeError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for WorktreeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for WorktreeError {}

pub fn validate_run_id(run_id: &str) -> Result<String, WorktreeError> {
    let trimmed = run_id.trim();
    let valid = (4..=64).contains(&trimmed.len())
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
    if !valid {
        return Err(WorktreeError::new(
            "WORKTREE_INVALID_RUN_ID",
            format!("invalid run_id for git worktree: '{trimmed}'"),
        ));
    }
    Ok(trimmed.to_string())
}

fn validate_git_ref(base_ref: &str) -> Result<String, WorktreeError> {
    let trimmed = base_ref.trim();
    let effective = if trimmed.is_empty() { "HEAD" } else { trimmed };
    let valid = !effective.starts_with('-')
        && !effective.contains("..")
        && !effective.contains('\0')
        && effective.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b'^' | b'~')
        });
    if !valid {
        return Err(WorktreeError::new(
            "WORKTREE_INVALID_REF",
            format!("invalid git base ref: '{effective}'"),
        ));
    }
    Ok(effective.to_string())
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<String, WorktreeError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|err| {
            WorktreeError::new("WORKTREE_GIT_EXEC_FAILED", format!("git failed: {err}"))
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(WorktreeError::new(
            "WORKTREE_GIT_COMMAND_FAILED",
            format!("git {} failed: {stderr}", args.join(" ")),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

pub struct WorktreeManager {
    state_root: PathBuf,
}

impl WorktreeManager {
    pub fn new(state_root: PathBuf) -> Self {
        Self { state_root }
    }

    pub fn worktrees_root(&self) -> PathBuf {
        self.state_root.join("worktrees")
    }

    /// Creates an isolated Git worktree and branch for `run_id`, or attaches to an
    /// already-existing worktree for the same `run_id` (crash-resume idempotent!).
    pub async fn create_or_attach(
        &self,
        repo_root: &Path,
        run_id: &str,
        base_ref: &str,
    ) -> Result<WorktreeInfo, WorktreeError> {
        let safe_id = validate_run_id(run_id)?;
        let safe_ref = validate_git_ref(base_ref)?;
        let canonical_repo = repo_root.canonicalize().map_err(|err| {
            WorktreeError::new(
                "WORKTREE_INVALID_REPO",
                format!("cannot canonicalize repo root: {err}"),
            )
        })?;
        // Verify this is actually a git repository.
        let top = run_git(&canonical_repo, &["rev-parse", "--show-toplevel"]).await?;
        let git_root = PathBuf::from(top.trim()).canonicalize().map_err(|err| {
            WorktreeError::new(
                "WORKTREE_INVALID_REPO",
                format!("cannot canonicalize git toplevel: {err}"),
            )
        })?;

        let root = self.worktrees_root();
        tokio::fs::create_dir_all(&root).await.map_err(|err| {
            WorktreeError::new(
                "WORKTREE_IO",
                format!("create worktrees root failed: {err}"),
            )
        })?;
        let canonical_wt_root = root.canonicalize().map_err(|err| {
            WorktreeError::new(
                "WORKTREE_IO",
                format!("canonicalize worktrees root failed: {err}"),
            )
        })?;

        let worktree_path = canonical_wt_root.join(&safe_id);
        let branch_name = format!("deepseek/run-{safe_id}");

        if worktree_path.exists() {
            // Confirm it is not a symlink escaping worktrees_root.
            let meta = tokio::fs::symlink_metadata(&worktree_path)
                .await
                .map_err(|err| {
                    WorktreeError::new("WORKTREE_IO", format!("stat worktree failed: {err}"))
                })?;
            if meta.file_type().is_symlink() {
                return Err(WorktreeError::new(
                    "WORKTREE_SYMLINK_FORBIDDEN",
                    "worktree path must not be a symlink",
                ));
            }
            return Ok(WorktreeInfo {
                run_id: safe_id,
                repo_root: git_root,
                worktree_path,
                branch_name,
                base_ref: safe_ref,
            });
        }

        let wt_str = worktree_path.to_string_lossy().to_string();
        let add_res = run_git(
            &git_root,
            &["worktree", "add", "-b", &branch_name, &wt_str, &safe_ref],
        )
        .await;
        if add_res.is_err() {
            // Branch may already exist from a prior interrupted attempt; attach it directly.
            run_git(&git_root, &["worktree", "add", &wt_str, &branch_name]).await?;
        }

        Ok(WorktreeInfo {
            run_id: safe_id,
            repo_root: git_root,
            worktree_path,
            branch_name,
            base_ref: safe_ref,
        })
    }

    pub async fn status(&self, worktree_path: &Path) -> Result<WorktreeStatus, WorktreeError> {
        let branch = run_git(worktree_path, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await?
            .trim()
            .to_string();
        let porcelain = run_git(worktree_path, &["status", "--porcelain=v1"]).await?;
        let changed_files: Vec<String> = porcelain
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        Ok(WorktreeStatus {
            worktree_path: worktree_path.to_path_buf(),
            branch_name: branch,
            clean: changed_files.is_empty(),
            changed_files,
        })
    }

    pub async fn diff(
        &self,
        worktree_path: &Path,
        max_bytes: usize,
    ) -> Result<String, WorktreeError> {
        let diff = run_git(worktree_path, &["diff", "--no-color"]).await?;
        if diff.len() <= max_bytes {
            Ok(diff)
        } else {
            let truncated: String = diff.chars().take(max_bytes).collect();
            Ok(format!("{truncated}\n...[diff truncated]"))
        }
    }

    /// Idempotently removes a coding run's worktree and deletes its temporary branch.
    pub async fn remove(&self, repo_root: &Path, run_id: &str) -> Result<bool, WorktreeError> {
        let safe_id = validate_run_id(run_id)?;
        let worktree_path = self.worktrees_root().join(&safe_id);
        let branch_name = format!("deepseek/run-{safe_id}");
        if !worktree_path.exists() {
            let _ = run_git(repo_root, &["worktree", "prune"]).await;
            return Ok(false);
        }
        let wt_str = worktree_path.to_string_lossy().to_string();
        let _ = run_git(repo_root, &["worktree", "remove", "--force", &wt_str]).await;
        if worktree_path.exists() {
            let _ = tokio::fs::remove_dir_all(&worktree_path).await;
        }
        let _ = run_git(repo_root, &["worktree", "prune"]).await;
        let _ = run_git(repo_root, &["branch", "-D", &branch_name]).await;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_invalid_run_ids_and_git_refs() {
        assert!(validate_run_id("../escape").is_err());
        assert!(validate_run_id("ab").is_err());
        assert!(validate_run_id("run_ok-1234").is_ok());

        assert!(validate_git_ref("--upload-pack=evil").is_err());
        assert!(validate_git_ref("main..evil").is_err());
        assert_eq!(validate_git_ref("").unwrap(), "HEAD");
        assert_eq!(validate_git_ref("HEAD~1").unwrap(), "HEAD~1");
    }

    #[tokio::test]
    async fn creates_inspects_and_removes_isolated_git_worktree() {
        let repo = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();

        run_git(repo.path(), &["init"]).await.unwrap();
        run_git(
            repo.path(),
            &["config", "user.email", "test@deepseek.local"],
        )
        .await
        .unwrap();
        run_git(repo.path(), &["config", "user.name", "DeepSeek Test"])
            .await
            .unwrap();
        std::fs::write(repo.path().join("README.md"), "initial\n").unwrap();
        run_git(repo.path(), &["add", "README.md"]).await.unwrap();
        run_git(repo.path(), &["commit", "-m", "initial"])
            .await
            .unwrap();

        let mgr = WorktreeManager::new(state.path().to_path_buf());
        let info = mgr
            .create_or_attach(repo.path(), "run_wt_001", "HEAD")
            .await
            .unwrap();
        assert!(info.worktree_path.is_dir());
        assert_eq!(info.branch_name, "deepseek/run-run_wt_001");

        // Idempotent re-attach after crash/resume returns the same path.
        let attached = mgr
            .create_or_attach(repo.path(), "run_wt_001", "HEAD")
            .await
            .unwrap();
        assert_eq!(attached.worktree_path, info.worktree_path);

        // Edit inside the isolated worktree must not dirty the main checkout.
        std::fs::write(
            info.worktree_path.join("README.md"),
            "modified in worktree\n",
        )
        .unwrap();
        let status = mgr.status(&info.worktree_path).await.unwrap();
        assert!(!status.clean);
        assert!(
            status
                .changed_files
                .iter()
                .any(|line| line.contains("README.md"))
        );

        let diff = mgr.diff(&info.worktree_path, 4096).await.unwrap();
        assert!(diff.contains("modified in worktree"));

        let main_readme = std::fs::read_to_string(repo.path().join("README.md")).unwrap();
        assert_eq!(main_readme, "initial\n");

        assert!(mgr.remove(repo.path(), "run_wt_001").await.unwrap());
        assert!(!info.worktree_path.exists());
        // Double-remove is idempotent.
        assert!(!mgr.remove(repo.path(), "run_wt_001").await.unwrap());
    }
}
