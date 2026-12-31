//! `breaker merge`: the only path to the base branch. OWNER: merge agent (wave 2).
//! Run by a person (never automatically). Never touches the user's checkouts: all work
//! happens in a temporary worktree under `<common dir>/breaker/merge-wt`, removed after.
//! Never force-pushes. Pushes are plain fast-forwards; a rejected push → Error::Conflict
//! ("origin moved; run breaker merge again").
//!
//! merge_ready: for each phase, its ready tasks in ascending issue number:
//!   fetch origin task/<id>; it must be exactly one commit on top of some commit of
//!   origin/<phase branch> (else blocked "task branch must be one commit"); cherry-pick it
//!   onto the phase tip in the temp worktree; run config.test_command (if set) in the temp
//!   worktree; failure or conflict → abort, label blocked, comment the reason (first 20
//!   lines), continue with the next. After all: push the phase branch once; label landed
//!   tasks merged and close their issues.
//! merge_phase: every task of the phase must be merged (else Error::Conflict listing them);
//!   temp worktree on origin/<base>; `git merge --no-ff origin/<phase branch> -m "Merge
//!   branch '<phase branch>'"`; test; push base; close tracking issue and milestone.
//! dry_run: compute and report the plan, change nothing (no comments, no labels, no pushes).

use crate::error::Result;
use crate::model::{PhaseId, TaskId};
use crate::workflow::Ctx;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    pub landed: Vec<TaskId>,
    pub blocked: Vec<(TaskId, String)>,
    /// Branches pushed (or that would be, in a dry run).
    pub pushed: Vec<String>,
    pub dry_run: bool,
}

pub fn merge_ready(ctx: &Ctx, dry_run: bool) -> Result<MergeReport> {
    let _ = (ctx, dry_run);
    todo!("merge agent")
}
pub fn merge_phase(ctx: &Ctx, phase: PhaseId, dry_run: bool) -> Result<MergeReport> {
    let _ = (ctx, phase, dry_run);
    todo!("merge agent")
}
