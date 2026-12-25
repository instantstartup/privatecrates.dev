//! The storage repository's history, from a local clone (`actions/checkout` with `fetch-depth: 0`).

use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Debug, thiserror::Error)]
#[error("git {args}: {message}")]
pub struct GitError {
    args: String,
    message: String,
}

/// A path one commit changed.
pub struct Changed {
    pub path: String,
    /// Whether the commit deleted it, so it has no content there.
    pub deleted: bool,
}

pub struct Git {
    dir: PathBuf,
}

impl Git {
    pub fn new(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_owned(),
        }
    }

    fn run(&self, args: &[&str]) -> Result<String, GitError> {
        String::from_utf8(self.run_bytes(args)?).map_err(|e| GitError {
            args: args.join(" "),
            message: e.to_string(),
        })
    }

    fn run_bytes(&self, args: &[&str]) -> Result<Vec<u8>, GitError> {
        let error = |message: String| GitError {
            args: args.join(" "),
            message,
        };
        let output = Command::new("git")
            .arg("-C")
            .arg(&self.dir)
            .args(args)
            .output()
            .map_err(|e| error(e.to_string()))?;
        if !output.status.success() {
            return Err(error(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        Ok(output.stdout)
    }

    /// Commits on the current branch's first-parent line, oldest first.
    pub fn first_parent_commits(&self) -> Result<Vec<String>, GitError> {
        Ok(self
            .run(&["log", "--first-parent", "--reverse", "--format=%H", "HEAD"])?
            .lines()
            .map(str::to_owned)
            .collect())
    }

    /// Paths a commit changed relative to its first parent.
    pub fn changed_paths(&self, commit: &str) -> Result<Vec<Changed>, GitError> {
        Ok(self
            .run(&[
                "diff-tree",
                "-r",
                "--root",
                "--no-commit-id",
                "--name-status",
                "-m",
                "--first-parent",
                commit,
            ])?
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(status, path)| Changed {
                path: path.to_owned(),
                deleted: status.starts_with('D'),
            })
            .collect())
    }

    /// A file's bytes at a commit. An error if the file does not exist there, or git can't read it.
    pub fn file(&self, commit: &str, path: &str) -> Result<Vec<u8>, GitError> {
        self.run_bytes(&["cat-file", "blob", &format!("{commit}:{path}")])
    }
}
