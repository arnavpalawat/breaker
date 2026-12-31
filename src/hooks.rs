//! Claude Code hook handlers. OWNER: hooks agent (wave 2).
//!
//! Invoked as `.breaker/bin/breaker hook <event>` with the hook JSON on stdin.
//! Absolute rules: never panic, never block on network, never run git, finish in a few ms,
//! and on ANY internal failure print nothing and exit 0 (fail open: a broken breaker must
//! never stop an agent from working). Output shapes are the ones Manager's `mgr` channel
//! already uses successfully (see manager Sources/ManagerKit/Channel/ChannelRuntime.swift):
//! - PreToolUse deny: {"hookSpecificOutput":{"hookEventName":"PreToolUse",
//!   "permissionDecision":"deny","permissionDecisionReason":"..."}}
//! - Context: {"hookSpecificOutput":{"hookEventName":"<Event>","additionalContext":"..."}}
//!
//! Behaviour:
//! - SessionStart: register the session (agent id = `<handle>/<first 6 of session_id>`
//!   unless the worktree already has a task session), inject the briefing (≤ 150 tokens:
//!   one line of rules, current task if this worktree is a task worktree, live claims), and
//!   spawn a background sync.
//! - PreToolUse Edit|Write|MultiEdit|NotebookEdit: deny when the target path is inside the
//!   `areas` of a task claimed by ANOTHER agent (snapshot). Paths are compared relative to
//!   the worktree root; folder areas end with `/` and cover everything under them.
//! - PreToolUse Bash: deny `git push` to the base branch or any `phase/*` branch, any force
//!   push except `--force-with-lease` to this session's own `task/*` branch, `git checkout`/
//!   `switch`/`reset --hard`/`rebase`/`merge` in a worktree whose session is someone else's.
//!   The reason names the breaker command to use instead.
//! - PostToolUse: show new events since this session's cursor (skip its own), framed with
//!   sanitize::UNTRUSTED_HEADER, at most 8 lines (+N more: `breaker status`), then advance
//!   the cursor. Mentions of this agent are always included. Maybe spawn background sync.
//! - Stop: if an unread `ask` addresses this agent, block once per event id with it as the
//!   reason ({"decision":"block","reason":"..."}); otherwise nothing.
//! - SessionEnd: remove the session record. Claims are NOT released (expiry handles crashes;
//!   a resumed session keeps its task).

use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    SessionStart,
    PreToolUse,
    PostToolUse,
    Stop,
    SessionEnd,
}

impl std::str::FromStr for HookEvent {
    type Err = crate::error::Error;
    /// `session-start`, `pre-tool`, `post-tool`, `stop`, `session-end`.
    fn from_str(s: &str) -> crate::error::Result<Self> {
        Ok(match s {
            "session-start" => HookEvent::SessionStart,
            "pre-tool" => HookEvent::PreToolUse,
            "post-tool" => HookEvent::PostToolUse,
            "stop" => HookEvent::Stop,
            "session-end" => HookEvent::SessionEnd,
            _ => {
                return Err(crate::error::Error::Usage(format!(
                    "unknown hook event {s:?}"
                )))
            }
        })
    }
}

pub struct HookEnv {
    /// `CLAUDE_PROJECT_DIR`, if set.
    pub project_dir: Option<PathBuf>,
    pub now: i64,
    /// Used to build agent ids: slug of `git config user.name` read from the store's cached
    /// value, else `$USER`, lowercased to [a-z0-9._-].
    pub handle: String,
    /// Path to this executable, for spawning the background sync.
    pub exe: Option<PathBuf>,
}

/// Handles one hook call. Returns (stdout, exit code); exit code is always 0.
pub fn run(event: HookEvent, input: &str, env: &HookEnv) -> (String, i32) {
    let _ = (event, input, env);
    todo!("hooks agent")
}
