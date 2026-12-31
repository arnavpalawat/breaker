//! Git hooks: the enforcement backstop for agents without a hook API (Codex) and for people.
//! OWNER: codex agent.
//!
//! `breaker join --git-hooks` (opt-in; it changes local git config) installs, for this clone:
//! - pre-commit: refuse a commit that touches paths inside another agent's claimed task
//!   `areas` (snapshot), unless `BREAKER_ALLOW=1`.
//! - pre-push: refuse pushes to the base branch or `phase/*` unless `BREAKER_MERGING=1`
//!   (set by `breaker merge`/`phase new`/`plan publish`), and any force push except to the
//!   pusher's own `task/*` branch.
//! Installation must chain any existing hooks (core.hooksPath or .git/hooks/*): our hook
//! runs first, then the previous one with the same args/stdin. Uninstall restores the
//! previous configuration exactly. Hooks call `.breaker/bin/breaker githook <name> ...`.
//! Both checks fail open on internal errors (exit 0) but fail closed on a real violation.

use crate::error::Result;
use crate::git::Git;

pub fn install(git: &Git) -> Result<Vec<String>> {
    let _ = git;
    todo!("codex agent")
}
pub fn uninstall(git: &Git) -> Result<Vec<String>> {
    let _ = git;
    todo!("codex agent")
}

/// pre-commit check. Returns Err(message) to block; Ok(()) to allow.
pub fn pre_commit(git: &Git) -> std::result::Result<(), String> {
    let _ = git;
    todo!("codex agent")
}

/// pre-push check; `stdin` is git's pre-push input (`<local ref> <local sha> <remote ref> <remote sha>` lines).
pub fn pre_push(git: &Git, remote: &str, stdin: &str) -> std::result::Result<(), String> {
    let _ = (git, remote, stdin);
    todo!("codex agent")
}
