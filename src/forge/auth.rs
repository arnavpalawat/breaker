//! Finding a GitHub credential, headless. OWNER: forge agent.
//!
//! Order (first that yields a token wins), per README "Requirements":
//! 1. env `BREAKER_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN` (non-empty, trimmed)
//! 2. git's credential helper: `git credential fill` with `protocol=https\nhost=<host>\n\n`
//!    on stdin, prompts disabled (crate::git::Git already sets GIT_TERMINAL_PROMPT=0,
//!    GCM_INTERACTIVE=never). Use the `password` field. If git returns a credential that
//!    GitHub then rejects (401), the caller must NOT loop; it's reported once by doctor.
//! 3. `gh auth token --hostname <host>` if a `gh` binary is on PATH (ignore all failures)
//! 4. None → read-only.
//!
//! Never log, print, cache to disk or include a token in an error message.

use crate::git::Git;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Env,
    GitCredential,
    GhCli,
}

#[derive(Clone)]
pub struct Credential {
    pub token: String,
    pub source: Source,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Credential {{ source: {:?}, token: <redacted> }}",
            self.source
        )
    }
}

/// Finds a credential for `host` (e.g. "github.com"), or None for read-only mode.
/// `env` is injected for tests: called with a variable name, returns its value.
pub fn find(git: &Git, host: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<Credential> {
    let _ = (git, host, env);
    todo!("forge agent")
}
