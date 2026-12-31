//! The task lifecycle commands. OWNER: workflow agent (wave 2).
//!
//! Who may run what (enforced by docs/AGENTS block, and by hooks for Claude):
//! - Agents: next, claim, ready, post, ask, handoff, release, status.
//! - People (or an agent their user explicitly asked): phase new, task new, plan publish, merge.
//! Agents push ONLY their own `task/PNN-TNN` branch (and may `--force-with-lease` it after
//! re-squashing); human commands may push phase branches; only `breaker merge` pushes base.
//!
//! Claim protocol (`claim`):
//! 1. Refresh the task's comments; if a live holder other than me exists → Error::Conflict
//!    naming the holder.
//! 2. Post `/claim <me>`; wait `BREAKER_CLAIM_SETTLE_MS` (default 2000) ms; re-read
//!    comments; `claims::resolve`. If I'm not the holder → Error::Conflict naming the winner.
//! 3. Set the issue's status label to claimed (replace other breaker:<status> labels, keep
//!    the rest).
//! 4. `git fetch origin <phase branch>`; create branch `task/PNN-TNN` from
//!    `origin/<phase branch>` (or reuse it if it exists on origin: a handoff) in a new
//!    worktree `<worktree_dir>/PNN-TNN` under the primary checkout.
//! 5. Record the session's task. Return the worktree path.
//!
//! `ready`: must run inside the task worktree; task file's Outcome must be non-empty; squash
//! all commits since `origin/<phase branch>` into one commit with message
//! `<Title> (PNN-TNN, #<issue>)` + blank line + body (from Outcome's first paragraph) +
//! trailer `Breaker-Task: PNN-TNN`; push `task/PNN-TNN` (force-with-lease only on that
//! branch); post `/ready <me>`; label ready.

use std::path::PathBuf;

use crate::config::Config;
use crate::error::Result;
use crate::forge::Forge;
use crate::git::Git;
use crate::model::{AgentId, PhaseId, TaskId};
use crate::store::Store;

pub struct Ctx {
    /// The primary checkout's root (worktrees are created under it).
    pub repo_root: PathBuf,
    /// Git rooted at the current directory (may be a task worktree).
    pub git: Git,
    pub forge: Box<dyn Forge>,
    pub store: Store,
    pub config: Config,
    pub agent: AgentId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claimed {
    pub task: TaskId,
    pub issue: u64,
    pub branch: String,
    pub worktree: PathBuf,
}

/// Creates the breaker labels (breaker, breaker:phase, breaker:task, every status label).
pub fn ensure_labels(ctx: &Ctx) -> Result<()> {
    let _ = ctx;
    todo!("workflow agent")
}

/// Plan files + local phase branch from origin/<base> + push it + milestone + tracking issue,
/// and writes issue/milestone numbers back into PHASE.md. Returns the phase id.
pub fn phase_new(ctx: &Ctx, title: &str) -> Result<PhaseId> {
    let _ = (ctx, title);
    todo!("workflow agent")
}

/// Adds a task file (no issue yet; `plan_publish` creates issues in order).
pub fn task_new(ctx: &Ctx, phase: PhaseId, title: &str) -> Result<TaskId> {
    let _ = (ctx, phase, title);
    todo!("workflow agent")
}

/// Lints the phase (any lint issue → Error::Other listing them), creates missing task issues
/// in task-number order, writes issue numbers back, commits `Plan phase PNN: <title>` on the
/// phase branch and pushes it.
pub fn plan_publish(ctx: &Ctx, phase: PhaseId) -> Result<Vec<u64>> {
    let _ = (ctx, phase);
    todo!("workflow agent")
}

/// Claims the lowest-numbered open, unclaimed task whose dependencies are merged.
pub fn next(ctx: &Ctx) -> Result<Claimed> {
    let _ = ctx;
    todo!("workflow agent")
}
pub fn claim(ctx: &Ctx, task: TaskId) -> Result<Claimed> {
    let _ = (ctx, task);
    todo!("workflow agent")
}
pub fn ready(ctx: &Ctx) -> Result<TaskId> {
    let _ = ctx;
    todo!("workflow agent")
}
/// Comments `[<me>] <text>` (sanitized; refuses secrets) on the current task's issue.
/// `ask` adds kind Ask (prefix `[<me>] ask:`). Queues in the outbox when offline/read-only.
pub fn post(ctx: &Ctx, text: &str, ask: bool) -> Result<()> {
    let _ = (ctx, text, ask);
    todo!("workflow agent")
}
pub fn handoff(ctx: &Ctx, to: Option<AgentId>, notes: &str) -> Result<()> {
    let _ = (ctx, to, notes);
    todo!("workflow agent")
}
pub fn release(ctx: &Ctx) -> Result<()> {
    let _ = ctx;
    todo!("workflow agent")
}
/// Compact status text (≤ 25 lines) from the snapshot.
pub fn status(ctx: &Ctx) -> Result<String> {
    let _ = ctx;
    todo!("workflow agent")
}
/// The task of the current worktree, from its branch name `task/PNN-TNN`.
pub fn current_task(ctx: &Ctx) -> Option<TaskId> {
    let _ = ctx;
    todo!("workflow agent")
}
