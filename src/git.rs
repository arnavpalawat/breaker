//! Runs the system `git`. Commands only; hooks never call git (they read the store).
//! Prompts are always disabled: breaker is headless and must never wait on input.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::error::{Error, Result};

#[derive(Clone, Debug)]
pub struct Git {
    pub cwd: PathBuf,
}

#[derive(Debug)]
pub struct Output {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Git {
    pub fn new(cwd: impl Into<PathBuf>) -> Git {
        Git { cwd: cwd.into() }
    }

    /// Runs `git <args>` with optional stdin and extra env. Never errors on a non-zero exit;
    /// only on failing to start git.
    pub fn run_opts(
        &self,
        args: &[&str],
        stdin: Option<&str>,
        env: &[(&str, &str)],
    ) -> Result<Output> {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&self.cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "never")
            .env("GIT_ASKPASS", "")
            .env("SSH_ASKPASS", "")
            .env("LC_ALL", "C")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Other(format!("couldn't run git: {e}")))?;
        if let Some(input) = stdin {
            if let Some(mut s) = child.stdin.take() {
                s.write_all(input.as_bytes())?;
            }
        }
        let out = child.wait_with_output()?;
        Ok(Output {
            status: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// Runs `git <args>`; returns trimmed stdout, or `Error::Git` on a non-zero exit.
    pub fn run(&self, args: &[&str]) -> Result<String> {
        let o = self.run_opts(args, None, &[])?;
        if o.status != 0 {
            return Err(Error::Git {
                args: args.join(" "),
                status: o.status,
                stderr: o.stderr,
            });
        }
        Ok(o.stdout.trim_end_matches(['\n', '\r']).to_string())
    }

    /// True if `git <args>` exits 0.
    pub fn ok(&self, args: &[&str]) -> bool {
        self.run_opts(args, None, &[])
            .map(|o| o.status == 0)
            .unwrap_or(false)
    }

    pub fn toplevel(&self) -> Result<PathBuf> {
        Ok(PathBuf::from(self.run(&["rev-parse", "--show-toplevel"])?))
    }

    /// The `.git` dir shared by every worktree of this clone (absolute).
    pub fn common_dir(&self) -> Result<PathBuf> {
        let p = PathBuf::from(self.run(&["rev-parse", "--git-common-dir"])?);
        Ok(if p.is_absolute() { p } else { self.cwd.join(p) })
    }

    /// Current branch name, or None when detached.
    pub fn current_branch(&self) -> Result<Option<String>> {
        let o = self.run_opts(&["symbolic-ref", "--quiet", "--short", "HEAD"], None, &[])?;
        Ok(if o.status == 0 {
            Some(o.stdout.trim().to_string())
        } else {
            None
        })
    }

    pub fn rev_parse(&self, rev: &str) -> Option<String> {
        self.run(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ])
        .ok()
    }

    pub fn remote_url(&self, remote: &str) -> Option<String> {
        self.run(&["remote", "get-url", remote])
            .ok()
            .filter(|s| !s.is_empty())
    }

    /// No staged or unstaged changes to tracked files (untracked files are ignored).
    pub fn is_clean(&self) -> Result<bool> {
        Ok(self
            .run(&["status", "--porcelain", "--untracked-files=no"])?
            .is_empty())
    }

    pub fn at(&self, dir: &Path) -> Git {
        Git::new(dir)
    }
}

#[cfg(test)]
pub mod testing {
    //! Throwaway repos for tests: `origin` is a bare repo, clones push to it over file://.
    use super::*;

    pub struct Sandbox {
        pub dir: tempfile::TempDir,
    }

    impl Default for Sandbox {
        fn default() -> Self {
            Sandbox::new()
        }
    }

    impl Sandbox {
        pub fn new() -> Sandbox {
            Sandbox {
                dir: tempfile::tempdir().unwrap(),
            }
        }
        pub fn path(&self, p: &str) -> PathBuf {
            self.dir.path().join(p)
        }

        /// A bare `origin` with one commit on `main`, and returns its path.
        pub fn origin(&self) -> PathBuf {
            let origin = self.path("origin.git");
            let seed = self.path("seed");
            run(
                self.dir.path(),
                &["init", "--bare", "-b", "main", origin.to_str().unwrap()],
            );
            run(
                self.dir.path(),
                &["init", "-b", "main", seed.to_str().unwrap()],
            );
            std::fs::write(seed.join("README.md"), "seed\n").unwrap();
            run(&seed, &["add", "."]);
            run(&seed, &["commit", "-m", "Seed"]);
            run(&seed, &["push", origin.to_str().unwrap(), "main"]);
            origin
        }

        /// Clones `origin` into `<name>` with a fixed identity.
        pub fn clone(&self, origin: &Path, name: &str) -> Git {
            let dst = self.path(name);
            run(
                self.dir.path(),
                &[
                    "clone",
                    "-q",
                    origin.to_str().unwrap(),
                    dst.to_str().unwrap(),
                ],
            );
            run(&dst, &["config", "user.name", name]);
            run(
                &dst,
                &["config", "user.email", &format!("{name}@example.invalid")],
            );
            Git::new(dst)
        }
    }

    pub fn run(cwd: &Path, args: &[&str]) {
        let o = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap();
        assert!(
            o.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
    }
}
