//! The task lifecycle commands. OWNER: workflow agent (wave 2).
//!
//! Who may run what (enforced by docs/AGENTS block, and by hooks for Claude):
//! - Agents: next, claim, ready, post, ask, handoff, release, status.
//! - People (or an agent their user explicitly asked): phase new, task new, plan publish, merge.
//!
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
//!
//! Where facts come from (each has one home):
//! - Task status: the issue's `breaker:*` label (read fresh from GitHub by these commands).
//! - Who holds a task: `claims::resolve` over the issue's comments.
//! - The spec (depends_on, title, outcome): the task file as committed on the phase branch
//!   on origin (`origin/phase/PNN-slug`), falling back to the primary checkout's plan files.
//!   Agents on other clones usually have only the base branch checked out, so the phase
//!   branch is the one copy every clone can see.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use crate::claims::{self, BotCommand, ClaimRules};
use crate::config::Config;
use crate::error::{Error, Result};
use crate::forge::Forge;
use crate::git::Git;
use crate::model::{
    self, AgentId, ClaimState, Issue, IssueKey, IssueState, PhaseId, TaskId, TaskStatus,
    LABEL_BREAKER, LABEL_PHASE, LABEL_TASK,
};
use crate::plan::{self, Phase, TaskDoc};
use crate::sanitize;
use crate::store::{OutboxItem, Session, Store};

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

/// Milliseconds to wait between posting `/claim` and re-reading the comments.
pub const SETTLE_ENV: &str = "BREAKER_CLAIM_SETTLE_MS";
const DEFAULT_SETTLE_MS: u64 = 2000;
/// Set on pushes of phase branches so breaker's git hooks let them through.
const MERGING_ENV: (&str, &str) = ("BREAKER_MERGING", "1");
const STATUS_MAX_LINES: usize = 25;

// MARK: Labels

/// (name, color, description) of every label breaker manages.
fn label_specs() -> Vec<(&'static str, &'static str, &'static str)> {
    let mut v = vec![
        (LABEL_BREAKER, "5319e7", "Managed by breaker"),
        (LABEL_PHASE, "1d76db", "breaker phase tracking issue"),
        (LABEL_TASK, "0e8a16", "breaker task"),
    ];
    for s in TaskStatus::ALL {
        let (color, desc) = match s {
            TaskStatus::Open => ("c2e0c6", "breaker: free to claim"),
            TaskStatus::Claimed => ("fbca04", "breaker: an agent is working on it"),
            TaskStatus::Ready => ("0e8a16", "breaker: one commit, waiting for breaker merge"),
            TaskStatus::Blocked => ("d93f0b", "breaker: merge failed; see the comments"),
            TaskStatus::Merged => ("6f42c1", "breaker: landed on its phase branch"),
        };
        v.push((s.label(), color, desc));
    }
    v
}

/// Creates the breaker labels (breaker, breaker:phase, breaker:task, every status label).
pub fn ensure_labels(ctx: &Ctx) -> Result<()> {
    require_write(ctx, "creating labels")?;
    for (name, color, desc) in label_specs() {
        ctx.forge.ensure_label(name, color, desc)?;
    }
    Ok(())
}

/// `labels` with every `breaker:<status>` label replaced by `status`; other labels kept in
/// their order.
fn with_status(labels: &[String], status: TaskStatus) -> Vec<String> {
    let mut out: Vec<String> = labels
        .iter()
        .filter(|l| !TaskStatus::ALL.iter().any(|s| s.label() == l.as_str()))
        .cloned()
        .collect();
    out.push(status.label().to_string());
    out
}

/// Re-reads the issue (so labels others added meanwhile survive) and sets its status label.
fn set_status(ctx: &Ctx, issue: u64, status: TaskStatus) -> Result<()> {
    let current = ctx.forge.get_issue(issue)?;
    let labels = with_status(&current.labels, status);
    if labels != current.labels {
        ctx.forge.set_labels(issue, &labels)?;
    }
    Ok(())
}

fn status_of(issue: &Issue) -> TaskStatus {
    TaskStatus::from_labels(&issue.labels).unwrap_or(TaskStatus::Open)
}

// MARK: Small helpers

fn require_write(ctx: &Ctx, what: &str) -> Result<()> {
    if ctx.forge.can_write() {
        return Ok(());
    }
    Err(Error::Auth(format!(
        "{what} needs GitHub write access, and breaker is read-only here: set GITHUB_TOKEN \
         (or BREAKER_TOKEN), or store an HTTPS login for {} with git; `breaker doctor` shows how",
        ctx.config.github_host
    )))
}

fn rules(ctx: &Ctx) -> ClaimRules {
    ClaimRules {
        expiry_secs: i64::from(ctx.config.claim_expiry_hours) * 3600,
    }
}

fn settle_delay() -> Duration {
    let ms = std::env::var(SETTLE_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_SETTLE_MS)
        .min(60_000);
    Duration::from_millis(ms)
}

fn root_git(ctx: &Ctx) -> Git {
    Git::new(&ctx.repo_root)
}

/// `git <args>` with extra env; trimmed stdout or `Error::Git`.
fn run_env(git: &Git, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let o = git.run_opts(args, None, env)?;
    if o.status != 0 {
        return Err(Error::Git {
            args: args.join(" "),
            status: o.status,
            stderr: o.stderr,
        });
    }
    Ok(o.stdout.trim_end_matches(['\n', '\r']).to_string())
}

fn remote_ref(branch: &str) -> String {
    format!("refs/remotes/origin/{branch}")
}

/// Fetches one branch from origin into its remote-tracking ref.
fn fetch(git: &Git, branch: &str) -> Result<()> {
    let spec = format!("+refs/heads/{branch}:{}", remote_ref(branch));
    git.run(&["fetch", "--quiet", "--no-tags", "origin", &spec])
        .map(|_| ())
}

/// Every branch on origin, as `(name, sha)`.
fn remote_heads(git: &Git) -> Result<Vec<(String, String)>> {
    let out = git.run(&["ls-remote", "--heads", "origin"])?;
    Ok(out
        .lines()
        .filter_map(|l| {
            let (sha, r) = l.split_once('\t')?;
            Some((r.strip_prefix("refs/heads/")?.to_string(), sha.to_string()))
        })
        .collect())
}

/// The phase's branch: from the local plan if it names one that exists on origin, else the
/// first `phase/PNN-*` branch on origin.
fn phase_branch_for(ctx: &Ctx, heads: &[(String, String)], phase: PhaseId) -> Result<String> {
    if let Ok(phases) = plan::load(&ctx.repo_root) {
        if let Some(p) = phases.iter().find(|p| p.doc.id == phase) {
            if heads.iter().any(|(b, _)| *b == p.doc.branch) {
                return Ok(p.doc.branch.clone());
            }
        }
    }
    let prefix = format!("phase/{phase}-");
    let mut found: Vec<&String> = heads
        .iter()
        .map(|(b, _)| b)
        .filter(|b| b.starts_with(&prefix))
        .collect();
    found.sort();
    found.first().map(|b| b.to_string()).ok_or_else(|| {
        Error::NotFound(format!(
            "no branch {prefix}* on origin: a person creates it with `breaker phase new` and \
             `breaker plan publish {phase}`"
        ))
    })
}

/// The task file as committed on `origin/<phase_branch>` (fetched by the caller), falling
/// back to the primary checkout's plan files.
fn load_task_doc(
    ctx: &Ctx,
    git: &Git,
    task: TaskId,
    phase_branch: &str,
) -> Result<Option<TaskDoc>> {
    let rref = remote_ref(phase_branch);
    let listing = git
        .run(&[
            "ls-tree",
            "-r",
            "--name-only",
            &rref,
            "--",
            plan::PHASES_DIR,
        ])
        .unwrap_or_default();
    let dir_prefix = format!("{}-", task.phase);
    let file_prefix = format!("T{:02}-", task.task);
    let path = listing.lines().find(|l| {
        let Some(rest) = l
            .strip_prefix(plan::PHASES_DIR)
            .and_then(|r| r.strip_prefix('/'))
        else {
            return false;
        };
        let mut parts = rest.split('/');
        match (parts.next(), parts.next(), parts.next()) {
            (Some(dir), Some(file), None) => {
                dir.starts_with(&dir_prefix)
                    && file.starts_with(&file_prefix)
                    && file.ends_with(".md")
            }
            _ => false,
        }
    });
    if let Some(path) = path {
        let text = git.run(&["show", &format!("{rref}:{path}")])?;
        return plan::parse_task(&ctx.repo_root.join(path), &text).map(Some);
    }
    Ok(plan::load(&ctx.repo_root)
        .ok()
        .and_then(|phases| plan::find_task(&phases, task).cloned()))
}

/// Every task issue keyed by task id. Duplicate titles: the lowest issue number wins.
fn task_issues(ctx: &Ctx) -> Result<BTreeMap<TaskId, Issue>> {
    let mut map: BTreeMap<TaskId, Issue> = BTreeMap::new();
    for i in ctx.forge.list_issues(LABEL_TASK)? {
        if let Some(IssueKey::Task(t)) = model::parse_issue_title(&i.title) {
            match map.get(&t) {
                Some(e) if e.number <= i.number => {}
                _ => {
                    map.insert(t, i);
                }
            }
        }
    }
    Ok(map)
}

fn find_issue(issues: &BTreeMap<TaskId, Issue>, task: TaskId) -> Result<Issue> {
    issues.get(&task).cloned().ok_or_else(|| {
        Error::NotFound(format!(
            "{task} has no issue yet: a person publishes it with `breaker plan publish {}`",
            task.phase
        ))
    })
}

/// Tasks `doc` depends on that aren't merged yet.
fn unmet_deps(doc: &TaskDoc, issues: &BTreeMap<TaskId, Issue>) -> Vec<TaskId> {
    doc.depends_on
        .iter()
        .copied()
        .filter(|d| {
            issues
                .get(d)
                .is_none_or(|i| status_of(i) != TaskStatus::Merged)
        })
        .collect()
}

fn claim_state(ctx: &Ctx, issue: u64) -> Result<ClaimState> {
    let comments = ctx.forge.list_comments(issue)?;
    Ok(claims::resolve(&comments, crate::clock::now(), rules(ctx)))
}

/// `<repo_root>/<worktree_dir>/PNN-TNN`; the configured dir must stay inside the checkout.
fn worktree_path(ctx: &Ctx, task: TaskId) -> Result<PathBuf> {
    let rel = Path::new(&ctx.config.worktree_dir);
    let safe = !rel.as_os_str().is_empty()
        && rel
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !safe {
        return Err(Error::parse(
            crate::config::PATH,
            format!(
                "worktree_dir must be a relative path inside the repo, got {:?}",
                ctx.config.worktree_dir
            ),
        ));
    }
    Ok(ctx.repo_root.join(rel).join(task.to_string()))
}

/// Posts a comment, or queues it in the outbox when the forge can't take it right now
/// (read-only, offline, rate-limited, GitHub down). Returns true if it was posted.
fn deliver(ctx: &Ctx, issue: u64, body: &str) -> Result<bool> {
    if ctx.forge.can_write() {
        match ctx.forge.comment(issue, body) {
            Ok(_) => return Ok(true),
            Err(Error::Network(_)) | Err(Error::Auth(_)) => {}
            Err(Error::Http { status, .. }) if status == 403 || status == 429 || status >= 500 => {}
            Err(e) => return Err(e),
        }
    }
    let now = crate::clock::now();
    ctx.store.outbox_push(OutboxItem {
        id: format!("{now}-{}-{}", std::process::id(), outbox_seq()),
        issue,
        body: body.to_string(),
        queued_at: now,
    })?;
    Ok(false)
}

fn outbox_seq() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn refuse_secrets(text: &str) -> Result<()> {
    if sanitize::looks_like_secret(text) {
        return Err(Error::Other(
            "refusing to post: the text looks like it contains a credential (a token, key or \
             PEM block). Remove it and try again; breaker never posts secrets."
                .into(),
        ));
    }
    Ok(())
}

/// The first paragraph of `text`: leading blank lines skipped, up to the next blank line.
fn first_paragraph(text: &str) -> String {
    text.lines()
        .map(str::trim_end)
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// The exact squash commit message `ready` writes.
fn ready_message(title: &str, task: TaskId, issue: u64, outcome: &str) -> String {
    let subject = sanitize::one_line(title, 200);
    let body = first_paragraph(outcome);
    format!("{subject} ({task}, #{issue})\n\n{body}\n\nBreaker-Task: {task}\n")
}

/// The task of the current worktree, or of the live session registered for it.
fn task_here(ctx: &Ctx) -> Result<TaskId> {
    if let Some(t) = current_task(ctx) {
        return Ok(t);
    }
    if let Ok(root) = ctx.git.toplevel() {
        if let Ok(Some(s)) = ctx.store.session_for_worktree(&root) {
            if let Some(t) = s.task {
                return Ok(t);
            }
        }
    }
    Err(Error::Usage(
        "not in a task worktree: run this inside the worktree `breaker next` or \
         `breaker claim` made (branch task/PNN-TNN)"
            .into(),
    ))
}

/// The issue number of `task`: from the task file in this checkout, else from GitHub.
fn issue_for(ctx: &Ctx, task: TaskId) -> Result<u64> {
    if let Ok(root) = ctx.git.toplevel() {
        if let Ok(phases) = plan::load(&root) {
            if let Some(n) = plan::find_task(&phases, task).and_then(|t| t.issue) {
                return Ok(n);
            }
        }
    }
    Ok(find_issue(&task_issues(ctx)?, task)?.number)
}

/// Errors with Conflict if a live holder other than me holds the task. A failed read is
/// tolerated (read-only or offline): `breaker merge` re-checks before anything lands.
fn ensure_not_held_by_other(ctx: &Ctx, task: TaskId, issue: u64) -> Result<()> {
    if let Ok(st) = claim_state(ctx, issue) {
        if let Some(h) = st.holder {
            if h != ctx.agent {
                return Err(Error::Conflict(format!(
                    "{task} (#{issue}) is held by {h}, not by you ({})",
                    ctx.agent
                )));
            }
        }
    }
    Ok(())
}

/// Pushes HEAD of `git` to `task/<id>` on origin, leasing against what this clone last saw
/// of that branch (absent → it must not exist yet). Only ever this one branch.
fn push_task_branch(git: &Git, task: TaskId) -> Result<()> {
    let branch = model::task_branch(task);
    let expected = git.rev_parse(&remote_ref(&branch)).unwrap_or_default();
    let lease = format!("--force-with-lease=refs/heads/{branch}:{expected}");
    let dst = format!("HEAD:refs/heads/{branch}");
    let o = git.run_opts(&["push", "--quiet", &lease, "origin", &dst], None, &[])?;
    if o.status != 0 {
        return Err(Error::Conflict(format!(
            "push of {branch} was rejected (someone else pushed it, or origin refused): {}",
            o.stderr.trim()
        )));
    }
    // Keep the remote-tracking ref in step so the next lease is accurate.
    let head = git.run(&["rev-parse", "HEAD"])?;
    let _ = git.run(&["update-ref", &remote_ref(&branch), &head]);
    Ok(())
}

/// Pushes a phase branch (a person's command), marked so breaker's git hooks allow it.
fn push_phase_branch(git: &Git, branch: &str) -> Result<()> {
    let spec = format!("refs/heads/{branch}:refs/heads/{branch}");
    let o = git.run_opts(&["push", "--quiet", "origin", &spec], None, &[MERGING_ENV])?;
    if o.status != 0 {
        return Err(Error::Conflict(format!(
            "push of {branch} was rejected (origin moved?): {}",
            o.stderr.trim()
        )));
    }
    let _ = fetch(git, branch);
    Ok(())
}

fn parent_pid() -> u32 {
    #[cfg(unix)]
    {
        // SAFETY: getppid has no preconditions and cannot fail.
        let p = unsafe { libc::getppid() };
        u32::try_from(p).unwrap_or_else(|_| std::process::id())
    }
    #[cfg(not(unix))]
    {
        std::process::id()
    }
}

fn session_id(task: TaskId) -> String {
    format!("task-{task}")
}

/// Records (best effort) that `worktree` belongs to this agent working on `task`. The pid
/// is the calling session's (if one is registered for the current worktree) so the record
/// lives as long as that agent does; otherwise this process's parent (the agent's shell).
fn record_session(ctx: &Ctx, task: TaskId, worktree: &Path) {
    let caller = ctx
        .git
        .toplevel()
        .ok()
        .and_then(|r| ctx.store.session_for_worktree(&r).ok().flatten());
    let kind = match &caller {
        Some(s) => s.kind.clone(),
        None if std::env::var_os("CLAUDECODE").is_some() => "claude".into(),
        None => "human".into(),
    };
    let s = Session {
        id: session_id(task),
        agent: ctx.agent.clone(),
        worktree: worktree.to_path_buf(),
        task: Some(task),
        pid: caller.map(|s| s.pid).unwrap_or_else(parent_pid),
        started_at: crate::clock::now(),
        kind,
    };
    let _ = ctx.store.put_session(&s);
}

/// Clears the task from the session record of `task` (best effort); the worktree stays.
fn clear_session(ctx: &Ctx, task: TaskId) {
    if let Ok(Some(mut s)) = ctx.store.session(&session_id(task)) {
        s.task = None;
        let _ = ctx.store.put_session(&s);
    }
}

// MARK: Planning (people)

/// Plan files + local phase branch from origin/<base> + push it + milestone + tracking issue,
/// and writes issue/milestone numbers back into PHASE.md. Returns the phase id.
pub fn phase_new(ctx: &Ctx, title: &str) -> Result<PhaseId> {
    let title = sanitize::one_line(title, 100);
    if title.is_empty() {
        return Err(Error::Usage("a phase needs a title".into()));
    }
    require_write(ctx, "creating a phase")?;
    ensure_labels(ctx)?;
    let root = root_git(ctx);
    let base = ctx.config.base_branch.clone();
    fetch(&root, &base)?;

    let mut phase = plan::new_phase(&ctx.repo_root, &title, &base)?;
    let branch = phase.doc.branch.clone();
    if root.rev_parse(&format!("refs/heads/{branch}")).is_none() {
        root.run(&["branch", "--no-track", &branch, &remote_ref(&base)])?;
    }
    push_phase_branch(&root, &branch)?;
    publish_phase_issue(ctx, &mut phase)?;
    plan::save_phase(&phase)?;
    Ok(phase.doc.id)
}

/// Creates the milestone and tracking issue if the phase lacks them (reusing an existing
/// `[PNN] …` issue rather than duplicating it).
fn publish_phase_issue(ctx: &Ctx, phase: &mut Phase) -> Result<()> {
    let d = &mut phase.doc;
    let issue_title = model::phase_issue_title(d.id, &d.title);
    if d.milestone.is_none() {
        d.milestone = Some(ctx.forge.create_milestone(&issue_title)?);
    }
    if d.issue.is_none() {
        let existing = ctx
            .forge
            .list_issues(LABEL_PHASE)?
            .into_iter()
            .find(|i| model::parse_issue_title(&i.title) == Some(IssueKey::Phase(d.id)));
        d.issue = Some(match existing {
            Some(i) => i.number,
            None => {
                let body = format!(
                    "Phase {} on branch `{}`.\n\n{}\n\nPlan: `{}`. Tasks are separate issues \
                     labelled `{}`; `breaker status` shows progress.",
                    d.id,
                    d.branch,
                    d.goal.trim(),
                    rel_path(&ctx.repo_root, &d.path),
                    LABEL_TASK
                );
                let labels = [LABEL_BREAKER.to_string(), LABEL_PHASE.to_string()];
                ctx.forge
                    .create_issue(&issue_title, &body, &labels, d.milestone)?
                    .number
            }
        });
    }
    Ok(())
}

fn rel_path(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

/// Adds a task file (no issue yet; `plan_publish` creates issues in order).
pub fn task_new(ctx: &Ctx, phase: PhaseId, title: &str) -> Result<TaskId> {
    let title = sanitize::one_line(title, 100);
    if title.is_empty() {
        return Err(Error::Usage("a task needs a title".into()));
    }
    Ok(plan::new_task(&ctx.repo_root, phase, &title)?.id)
}

/// Lints the phase (any lint issue → Error::Other listing them; warnings don't block), creates missing task issues
/// in task-number order, writes issue numbers back, commits `Plan phase PNN: <title>` on the
/// phase branch and pushes it.
///
/// Returns the numbers of the issues this call created (empty when all were published).
pub fn plan_publish(ctx: &Ctx, phase: PhaseId) -> Result<Vec<u64>> {
    require_write(ctx, "publishing a plan")?;
    let mut phases = plan::load(&ctx.repo_root)?;
    let idx = phases
        .iter()
        .position(|p| p.doc.id == phase)
        .ok_or_else(|| Error::NotFound(format!("no phase {phase} under {}", plan::PHASES_DIR)))?;

    let phase_dir = phases[idx]
        .doc
        .path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let problems: Vec<String> = plan::lint(&phases)
        .into_iter()
        .filter(|l| !l.is_warning() && l.path.starts_with(&phase_dir))
        .map(|l| {
            format!(
                "  {}: [{}] {}",
                rel_path(&ctx.repo_root, &l.path),
                l.rule,
                l.message
            )
        })
        .collect();
    if !problems.is_empty() {
        return Err(Error::Other(format!(
            "{phase} isn't ready to publish ({} problem{}):\n{}",
            problems.len(),
            if problems.len() == 1 { "" } else { "s" },
            problems.join("\n")
        )));
    }

    ensure_labels(ctx)?;
    let existing = task_issues(ctx)?;
    let p = &mut phases[idx];
    publish_phase_issue(ctx, p)?;
    plan::save_phase(p)?;

    let mut created = Vec::new();
    for t in p.tasks.iter_mut() {
        if t.issue.is_some() {
            continue;
        }
        let number = match existing.get(&t.id) {
            Some(i) => i.number,
            None => {
                let labels = [
                    LABEL_BREAKER.to_string(),
                    LABEL_TASK.to_string(),
                    TaskStatus::Open.label().to_string(),
                ];
                let body = task_issue_body(&ctx.repo_root, &p.doc.branch, t);
                let n = ctx
                    .forge
                    .create_issue(
                        &model::task_issue_title(t.id, &t.title),
                        &body,
                        &labels,
                        p.doc.milestone,
                    )?
                    .number;
                created.push(n);
                n
            }
        };
        t.issue = Some(number);
        // Save each number as soon as it exists so a failure part-way can't duplicate issues.
        plan::save_task(t)?;
    }
    plan::save_phase(p)?;

    let msg = format!("Plan phase {}: {}", p.doc.id, p.doc.title);
    commit_plan(ctx, &p.doc.branch, &phase_dir, &msg)?;
    push_phase_branch(&root_git(ctx), &p.doc.branch)?;
    Ok(created)
}

fn task_issue_body(root: &Path, branch: &str, t: &TaskDoc) -> String {
    let mut s = String::new();
    if !t.goal.trim().is_empty() {
        s.push_str(t.goal.trim());
        s.push_str("\n\n");
    }
    if !t.acceptance.is_empty() {
        s.push_str("Acceptance:\n");
        for a in &t.acceptance {
            s.push_str(&format!("- {a}\n"));
        }
        s.push('\n');
    }
    s.push_str(&format!(
        "Spec: `{}` on branch `{branch}` (the file is the source of truth).\n\
         Claim with `breaker claim {}` or `breaker next`.",
        rel_path(root, &t.path),
        t.id
    ));
    s
}

/// Commits the phase directory onto the local phase branch. When the primary checkout is on
/// that branch this is a normal commit; otherwise it's built with a temporary index so the
/// person's checkout (and its index) is never touched. No-op when nothing changed.
fn commit_plan(ctx: &Ctx, branch: &str, phase_dir: &Path, msg: &str) -> Result<()> {
    let root = root_git(ctx);
    let rel = rel_path(&ctx.repo_root, phase_dir);
    let local = format!("refs/heads/{branch}");

    if root.current_branch()?.as_deref() == Some(branch) {
        root.run(&["add", "-A", "--", &rel])?;
        if !root.ok(&["diff", "--cached", "--quiet", "--", &rel]) {
            root.run(&["commit", "--quiet", "-m", msg, "--", &rel])?;
        }
        return Ok(());
    }

    // Parent: origin's tip of the phase branch (so the push fast-forwards), else local.
    let _ = fetch(&root, branch);
    let parent = root
        .rev_parse(&remote_ref(branch))
        .or_else(|| root.rev_parse(&local))
        .ok_or_else(|| {
            Error::NotFound(format!(
                "branch {branch} exists neither locally nor on origin"
            ))
        })?;
    let index = ctx
        .store
        .dir
        .join(format!("publish-{}.index", std::process::id()));
    let index_str = index.to_string_lossy().into_owned();
    let env = [("GIT_INDEX_FILE", index_str.as_str())];
    let result = (|| -> Result<()> {
        run_env(&root, &["read-tree", &parent], &env)?;
        run_env(&root, &["add", "-A", "--", &rel], &env)?;
        let tree = run_env(&root, &["write-tree"], &env)?;
        let parent_tree = root.run(&["rev-parse", &format!("{parent}^{{tree}}")])?;
        let head = if tree == parent_tree {
            parent.clone()
        } else {
            root.run(&["commit-tree", &tree, "-p", &parent, "-m", msg])?
        };
        root.run(&["update-ref", &local, &head])?;
        Ok(())
    })();
    let _ = std::fs::remove_file(&index);
    result
}

// MARK: Claiming (agents)

/// Claims the lowest-numbered open, unclaimed task whose dependencies are merged.
pub fn next(ctx: &Ctx) -> Result<Claimed> {
    require_write(ctx, "claiming a task")?;
    let issues = task_issues(ctx)?;
    let root = root_git(ctx);
    let heads = remote_heads(&root)?;

    let mut candidates: Vec<(TaskId, Issue)> = issues
        .iter()
        .filter(|(_, i)| {
            i.state == IssueState::Open
                && matches!(status_of(i), TaskStatus::Open | TaskStatus::Claimed)
        })
        .map(|(t, i)| (*t, i.clone()))
        .collect();
    candidates.sort_by_key(|(_, i)| i.number);

    let mut branches: BTreeMap<PhaseId, Option<String>> = BTreeMap::new();
    let mut waiting = 0usize;
    for (task, issue) in candidates {
        let branch = branches
            .entry(task.phase)
            .or_insert_with(|| {
                let b = phase_branch_for(ctx, &heads, task.phase).ok()?;
                fetch(&root, &b).ok()?;
                Some(b)
            })
            .clone();
        let Some(branch) = branch else { continue };
        // A spec that can't be read or parsed is skipped, not fatal: try the next task.
        let Ok(Some(doc)) = load_task_doc(ctx, &root, task, &branch) else {
            continue;
        };
        if !unmet_deps(&doc, &issues).is_empty() {
            waiting += 1;
            continue;
        }
        match claim_prepared(ctx, task, &issue, &branch, &heads) {
            Ok(c) => return Ok(c),
            Err(Error::Conflict(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(Error::NotFound(if waiting > 0 {
        format!(
            "no task to claim: every open task is claimed or waiting on dependencies \
             ({waiting} waiting); see `breaker status`"
        )
    } else {
        "no task to claim: every open task is claimed; see `breaker status`".into()
    }))
}

pub fn claim(ctx: &Ctx, task: TaskId) -> Result<Claimed> {
    require_write(ctx, "claiming a task")?;
    let issues = task_issues(ctx)?;
    let issue = find_issue(&issues, task)?;
    let root = root_git(ctx);
    let heads = remote_heads(&root)?;
    let branch = phase_branch_for(ctx, &heads, task.phase)?;
    fetch(&root, &branch)?;
    let doc = load_task_doc(ctx, &root, task, &branch)?.ok_or_else(|| {
        Error::NotFound(format!(
            "{task} has an issue (#{}) but no task file on {branch}",
            issue.number
        ))
    })?;
    let unmet = unmet_deps(&doc, &issues);
    if !unmet.is_empty() {
        let list: Vec<String> = unmet.iter().map(|t| t.to_string()).collect();
        return Err(Error::Other(format!(
            "{task} depends on {} (not merged yet); `breaker next` picks a task that's free now",
            list.join(", ")
        )));
    }
    claim_prepared(ctx, task, &issue, &branch, &heads)
}

/// Steps 1–5 of the claim protocol once the issue and phase branch are known.
fn claim_prepared(
    ctx: &Ctx,
    task: TaskId,
    issue: &Issue,
    phase_branch: &str,
    heads: &[(String, String)],
) -> Result<Claimed> {
    let n = issue.number;
    if issue.state == IssueState::Closed {
        return Err(Error::Conflict(format!("{task} (#{n}) is closed")));
    }
    match status_of(issue) {
        TaskStatus::Merged => {
            return Err(Error::Conflict(format!("{task} (#{n}) is already merged")))
        }
        TaskStatus::Ready => {
            return Err(Error::Conflict(format!(
                "{task} (#{n}) is ready and waiting for `breaker merge`"
            )))
        }
        _ => {}
    }

    // 1. Someone else already holds it?
    let before = claim_state(ctx, n)?;
    match &before.holder {
        Some(h) if *h != ctx.agent => {
            return Err(Error::Conflict(format!(
                "{task} (#{n}) is claimed by {h}; run `breaker next` for another task"
            )))
        }
        Some(_) => {} // Already mine: claiming again only rebuilds the worktree.
        None => {
            // 2. Post, settle, re-read: the earliest valid claim wins.
            let cmd = claims::render_command(&BotCommand::Claim(ctx.agent.clone()));
            ctx.forge.comment(n, &cmd)?;
            std::thread::sleep(settle_delay());
            match claim_state(ctx, n)?.holder {
                Some(h) if h == ctx.agent => {}
                Some(h) => {
                    return Err(Error::Conflict(format!(
                        "{task} (#{n}) was claimed first by {h}; run `breaker next` for \
                         another task"
                    )))
                }
                None => {
                    return Err(Error::Other(format!(
                        "your /claim on #{n} didn't count: only the repo's owners, members and \
                         collaborators can claim tasks"
                    )))
                }
            }
        }
    }

    // 3. Status label.
    set_status(ctx, n, TaskStatus::Claimed)?;
    // 4. Worktree.
    let worktree = create_worktree(ctx, task, phase_branch, heads)?;
    // 5. Session.
    record_session(ctx, task, &worktree);
    Ok(Claimed {
        task,
        issue: n,
        branch: model::task_branch(task),
        worktree,
    })
}

/// Creates (or reuses) the task's worktree on `task/PNN-TNN`.
fn create_worktree(
    ctx: &Ctx,
    task: TaskId,
    phase_branch: &str,
    heads: &[(String, String)],
) -> Result<PathBuf> {
    let dir = worktree_path(ctx, task)?;
    let branch = model::task_branch(task);
    let root = root_git(ctx);
    let _lock = ctx.store.lock("worktree")?;

    let on_origin = heads.iter().any(|(b, _)| *b == branch);
    if dir.join(".git").exists() {
        let wt = Git::new(&dir);
        let on = wt.current_branch().ok().flatten();
        if on.as_deref() == Some(branch.as_str()) {
            if on_origin {
                // Handed back to us: continue from what the last holder pushed.
                fetch(&root, &branch)?;
                catch_up_worktree(&wt, &branch)?;
            }
            return Ok(dir);
        }
        return Err(Error::Conflict(format!(
            "{} already exists but isn't on {branch}; move it away and claim again",
            dir.display()
        )));
    }
    if dir.exists() && std::fs::read_dir(&dir)?.next().is_some() {
        return Err(Error::Conflict(format!(
            "{} already exists and isn't a worktree; move it away and claim again",
            dir.display()
        )));
    }
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Forget worktrees whose directories were deleted by hand.
    let _ = root.run(&["worktree", "prune"]);

    let local = format!("refs/heads/{branch}");
    if on_origin {
        // A handoff: continue from the branch the previous holder pushed.
        fetch(&root, &branch)?;
    }
    let dir_s = dir.to_string_lossy().into_owned();
    if root.rev_parse(&local).is_some() {
        let remote = remote_ref(&branch);
        if on_origin && !root.ok(&["merge-base", "--is-ancestor", &remote, &local]) {
            // Our old copy is behind or has diverged from what was handed off. Origin
            // wins: otherwise `ready` would force our stale copy over the handed-off
            // commits. A diverged tip is kept under refs/breaker/stale/.
            stash_stale_tip(&root, &branch, &local, &remote)?;
            root.run(&["branch", "--force", &branch, &remote])?;
        }
        root.run(&["worktree", "add", "--quiet", &dir_s, &branch])?;
    } else {
        let start = if on_origin {
            remote_ref(&branch)
        } else {
            remote_ref(phase_branch)
        };
        root.run(&[
            "worktree",
            "add",
            "--quiet",
            "--no-track",
            "-b",
            &branch,
            &dir_s,
            &start,
        ])?;
    }
    Ok(dir)
}

/// Brings an existing task worktree up to origin's copy of its branch (just fetched).
/// Nothing to do when origin's tip is already in our history (we're level or ahead).
/// Behind: fast-forward. Diverged: origin's handed-off work wins, our old tip is kept
/// under refs/breaker/stale/. Local uncommitted changes are never thrown away.
fn catch_up_worktree(wt: &Git, branch: &str) -> Result<()> {
    let remote = remote_ref(branch);
    if wt.ok(&["merge-base", "--is-ancestor", &remote, "HEAD"]) {
        return Ok(());
    }
    if !wt.is_clean()? {
        return Err(Error::Conflict(format!(
            "{branch} was handed back with new commits, but this worktree has uncommitted \
             changes; commit or discard them, then claim again"
        )));
    }
    if wt.ok(&["merge-base", "--is-ancestor", "HEAD", &remote]) {
        wt.run(&["merge", "--quiet", "--ff-only", &remote])?;
    } else {
        stash_stale_tip(wt, branch, "HEAD", &remote)?;
        wt.run(&["reset", "--quiet", "--hard", &remote])?;
    }
    Ok(())
}

/// Records `rev` under `refs/breaker/stale/<branch>` when it holds commits that `remote`
/// lacks, so replacing the branch with origin's copy loses nothing for good.
fn stash_stale_tip(git: &Git, branch: &str, rev: &str, remote: &str) -> Result<()> {
    if git.ok(&["merge-base", "--is-ancestor", rev, remote]) {
        return Ok(());
    }
    let sha = git.run(&["rev-parse", rev])?;
    git.run(&[
        "update-ref",
        &format!("refs/breaker/stale/{branch}"),
        sha.trim(),
    ])?;
    Ok(())
}

// MARK: Finishing (agents)

pub fn ready(ctx: &Ctx) -> Result<TaskId> {
    let task = current_task(ctx).ok_or_else(|| {
        Error::Usage("run `breaker ready` inside your task worktree (branch task/PNN-TNN)".into())
    })?;
    let wt = ctx.git.toplevel()?;
    let g = Git::new(&wt);
    let phases = plan::load(&wt)?;
    let phase = phases
        .iter()
        .find(|p| p.doc.id == task.phase)
        .ok_or_else(|| Error::NotFound(format!("no plan for {} in this worktree", task.phase)))?;
    let doc = phase
        .tasks
        .iter()
        .find(|t| t.id == task)
        .ok_or_else(|| Error::NotFound(format!("no task file for {task} in this worktree")))?;
    if doc.outcome.trim().is_empty() {
        return Err(Error::Other(format!(
            "fill in `## Outcome` in {} (what you built and how you checked it), then run \
             `breaker ready` again",
            rel_path(&wt, &doc.path)
        )));
    }
    let issue = match doc.issue {
        Some(n) => n,
        None => find_issue(&task_issues(ctx)?, task)?.number,
    };
    ensure_not_held_by_other(ctx, task, issue)?;

    let untracked = g.run(&["ls-files", "--others", "--exclude-standard"])?;
    if !untracked.is_empty() {
        let files: Vec<&str> = untracked.lines().take(10).collect();
        return Err(Error::Other(format!(
            "untracked files in the worktree: {}{}. `git add` the ones that belong to the \
             task (and delete or ignore the rest), then run `breaker ready` again",
            files.join(", "),
            if untracked.lines().count() > 10 {
                ", …"
            } else {
                ""
            }
        )));
    }

    let phase_branch = phase.doc.branch.clone();
    fetch(&g, &phase_branch)?;
    let old_head = g.run(&["rev-parse", "HEAD"])?;
    g.run(&["add", "-u"])?;
    let base = g.run(&["merge-base", "HEAD", &remote_ref(&phase_branch)])?;
    if g.ok(&["diff", "--cached", "--quiet", &base]) {
        return Err(Error::Other(format!(
            "nothing to submit: no changes since origin/{phase_branch}"
        )));
    }

    let msg = ready_message(&doc.title, task, issue, &doc.outcome);
    g.run(&["reset", "--quiet", "--soft", &base])?;
    let o = g.run_opts(
        &["commit", "--quiet", "--cleanup=whitespace", "-F", "-"],
        Some(&msg),
        &[],
    )?;
    if o.status != 0 {
        return Err(Error::Other(format!(
            "squash commit failed (your changes are staged; the previous HEAD was {old_head}, \
             and `git reset --soft {old_head}` restores it): {}",
            o.stderr.trim()
        )));
    }

    push_task_branch(&g, task)?;
    deliver(
        ctx,
        issue,
        &claims::render_command(&BotCommand::Ready(ctx.agent.clone())),
    )?;
    if ctx.forge.can_write() {
        set_status(ctx, issue, TaskStatus::Ready)?;
    }
    Ok(task)
}

/// Comments `[<me>] <text>` (sanitized; refuses secrets) on the current task's issue.
/// `ask` adds kind Ask (prefix `[<me>] ask:`). Queues in the outbox when offline/read-only.
pub fn post(ctx: &Ctx, text: &str, ask: bool) -> Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return Err(Error::Usage("nothing to post".into()));
    }
    refuse_secrets(text)?;
    let task = task_here(ctx)?;
    let issue = issue_for(ctx, task)?;
    let body = format!(
        "[{}] {}{}",
        ctx.agent,
        if ask { "ask: " } else { "" },
        sanitize::neutralize(text)
    );
    deliver(ctx, issue, &body)?;
    Ok(())
}

/// Pushes the work so far (so the next holder continues from it), posts
/// `/handoff <me> [<to>]` with the notes, and sets the task open again. The worktree stays.
pub fn handoff(ctx: &Ctx, to: Option<AgentId>, notes: &str) -> Result<()> {
    let notes = notes.trim();
    refuse_secrets(notes)?;
    let task = current_task(ctx).ok_or_else(|| {
        Error::Usage("run `breaker handoff` inside your task worktree (branch task/PNN-TNN)".into())
    })?;
    let issue = issue_for(ctx, task)?;
    ensure_not_held_by_other(ctx, task, issue)?;

    if !ctx.git.is_clean()? {
        return Err(Error::Other(
            "uncommitted changes: commit them (they're pushed for whoever picks the task up) \
             or discard them, then hand off"
                .into(),
        ));
    }
    let wt = ctx.git.toplevel()?;
    let g = Git::new(&wt);
    let phase_branch = plan::load(&wt)
        .ok()
        .and_then(|ps| ps.into_iter().find(|p| p.doc.id == task.phase))
        .map(|p| p.doc.branch);
    let has_work = match &phase_branch {
        Some(b) => {
            let _ = fetch(&g, b);
            g.run(&["rev-list", "--count", &format!("{}..HEAD", remote_ref(b))])
                .map(|c| c.trim() != "0")
                .unwrap_or(true)
        }
        None => true,
    };
    if has_work {
        push_task_branch(&g, task)?;
    }

    let mut body = claims::render_command(&BotCommand::Handoff {
        from: ctx.agent.clone(),
        to,
    });
    if !notes.is_empty() {
        body.push_str("\n\n");
        body.push_str(&sanitize::neutralize(notes));
    }
    deliver(ctx, issue, &body)?;
    if ctx.forge.can_write() {
        set_status(ctx, issue, TaskStatus::Open)?;
    }
    clear_session(ctx, task);
    Ok(())
}

/// Posts `/release <me>` and sets the task open again. The worktree stays.
pub fn release(ctx: &Ctx) -> Result<()> {
    let task = current_task(ctx).ok_or_else(|| {
        Error::Usage("run `breaker release` inside your task worktree (branch task/PNN-TNN)".into())
    })?;
    let issue = issue_for(ctx, task)?;
    ensure_not_held_by_other(ctx, task, issue)?;
    deliver(
        ctx,
        issue,
        &claims::render_command(&BotCommand::Release(ctx.agent.clone())),
    )?;
    if ctx.forge.can_write() {
        set_status(ctx, issue, TaskStatus::Open)?;
    }
    clear_session(ctx, task);
    Ok(())
}

// MARK: Status

fn status_word(s: TaskStatus) -> &'static str {
    match s {
        TaskStatus::Open => "open",
        TaskStatus::Claimed => "claimed",
        TaskStatus::Ready => "ready",
        TaskStatus::Blocked => "blocked",
        TaskStatus::Merged => "merged",
    }
}

fn age(now: i64, then: i64) -> String {
    let d = (now - then).max(0);
    match d {
        0..=59 => format!("{d}s ago"),
        60..=3599 => format!("{}m ago", d / 60),
        3600..=86399 => format!("{}h ago", d / 3600),
        _ => format!("{}d ago", d / 86400),
    }
}

/// Compact status text (≤ 25 lines) from the snapshot.
pub fn status(ctx: &Ctx) -> Result<String> {
    let snap = ctx.store.read_snapshot()?;
    let mine = current_task(ctx);

    let header = if snap.synced_at == 0 {
        "breaker: nothing synced yet (run `breaker sync`)".to_string()
    } else {
        format!(
            "breaker{}: synced {}{}",
            snap.repo
                .as_deref()
                .map(|r| format!(" {}", sanitize::one_line(r, 80)))
                .unwrap_or_default(),
            age(crate::clock::now(), snap.synced_at),
            if snap.can_write { "" } else { " (read-only)" }
        )
    };

    let mut tasks = snap.tasks.clone();
    tasks.sort_by_key(|t| (t.id.phase, t.issue));
    let mut phase_ids: Vec<PhaseId> = snap.phases.iter().map(|p| p.id).collect();
    phase_ids.extend(tasks.iter().map(|t| t.id.phase));
    phase_ids.sort();
    phase_ids.dedup();

    let mut body = Vec::new();
    for pid in phase_ids {
        let p = snap.phases.iter().find(|p| p.id == pid);
        let pt: Vec<_> = tasks.iter().filter(|t| t.id.phase == pid).collect();
        let merged = pt.iter().filter(|t| t.status == TaskStatus::Merged).count();
        let closed = p.is_some_and(|p| !p.open);
        body.push(format!(
            "{pid} {}{}  {merged}/{} merged{}",
            p.map(|p| sanitize::one_line(&p.title, 40))
                .unwrap_or_default(),
            p.map(|p| format!(" [{}]", sanitize::one_line(&p.branch, 50)))
                .unwrap_or_default(),
            pt.len(),
            if closed { " (phase merged)" } else { "" }
        ));
        if closed {
            continue;
        }
        for t in pt.iter().filter(|t| t.status != TaskStatus::Merged) {
            let who = match (&t.claim.holder, &t.claim.expired_holder) {
                (Some(h), _) => format!(" {h}"),
                (None, Some(h)) => format!(" (claim by {h} expired)"),
                _ => String::new(),
            };
            body.push(format!(
                "  {}{} #{} {}{}  {}",
                if Some(t.id) == mine { "*" } else { "" },
                t.id,
                t.issue,
                status_word(t.status),
                who,
                sanitize::one_line(&t.title, 50)
            ));
        }
    }

    let mut tail = Vec::new();
    let ready: Vec<String> = tasks
        .iter()
        .filter(|t| t.status == TaskStatus::Ready)
        .map(|t| t.id.to_string())
        .collect();
    if !ready.is_empty() {
        let mut list = ready.join(", ");
        if list.chars().count() > 120 {
            list = sanitize::one_line(&list, 120);
        }
        tail.push(format!(
            "Ready to merge: {list} (a person runs `breaker merge`)"
        ));
    }
    tail.push(match mine {
        Some(t) => format!("You: {} on {t}", ctx.agent),
        None => format!(
            "You: {} (no task here; `breaker next` claims one)",
            ctx.agent
        ),
    });

    let room = STATUS_MAX_LINES - 1 - tail.len();
    if body.len() > room {
        let hidden = body.len() - (room - 1);
        body.truncate(room - 1);
        body.push(format!(
            "  … {hidden} more lines (see the issues labelled {LABEL_TASK})"
        ));
    }
    let mut lines = vec![header];
    lines.extend(body);
    lines.extend(tail);
    Ok(lines.join("\n"))
}

/// The task of the current worktree, from its branch name `task/PNN-TNN`.
pub fn current_task(ctx: &Ctx) -> Option<TaskId> {
    let branch = ctx.git.current_branch().ok().flatten()?;
    branch.strip_prefix("task/")?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::FakeForge;
    use crate::git::testing::{run, Sandbox};
    use crate::model::{Association, Comment, PhaseView, TaskView};
    use crate::plan::Size;
    use crate::store::Snapshot;
    use std::sync::{Arc, Barrier, Once};

    // MARK: Fixtures

    /// One FakeForge shared by many agents; `ro` makes this handle read-only.
    struct Shared {
        f: Arc<FakeForge>,
        ro: bool,
    }

    impl Shared {
        fn guard(&self) -> Result<()> {
            if self.ro {
                Err(Error::Auth("read-only: no GitHub credential".into()))
            } else {
                Ok(())
            }
        }
    }

    impl Forge for Shared {
        fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
            self.f.list_issues(label)
        }
        fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
            self.f.list_comments(issue)
        }
        fn get_issue(&self, issue: u64) -> Result<Issue> {
            self.f.get_issue(issue)
        }
        fn create_issue(
            &self,
            title: &str,
            body: &str,
            labels: &[String],
            milestone: Option<u64>,
        ) -> Result<Issue> {
            self.guard()?;
            self.f.create_issue(title, body, labels, milestone)
        }
        fn comment(&self, issue: u64, body: &str) -> Result<Comment> {
            self.guard()?;
            self.f.comment(issue, body)
        }
        fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()> {
            self.guard()?;
            self.f.set_labels(issue, labels)
        }
        fn close_issue(&self, issue: u64) -> Result<()> {
            self.guard()?;
            self.f.close_issue(issue)
        }
        fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<()> {
            self.guard()?;
            self.f.ensure_label(name, color, description)
        }
        fn create_milestone(&self, title: &str) -> Result<u64> {
            self.guard()?;
            self.f.create_milestone(title)
        }
        fn close_milestone(&self, number: u64) -> Result<()> {
            self.guard()?;
            self.f.close_milestone(number)
        }
        fn login(&self) -> Option<String> {
            if self.ro {
                None
            } else {
                self.f.login()
            }
        }
    }

    fn init() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| std::env::set_var(SETTLE_ENV, "0"));
    }

    struct World {
        sb: Sandbox,
        origin: PathBuf,
        forge: Arc<FakeForge>,
    }

    impl World {
        fn new() -> World {
            init();
            let sb = Sandbox::new();
            let origin = sb.origin();
            World {
                sb,
                origin,
                forge: Arc::new(FakeForge::new("arnav")),
            }
        }

        /// A fresh clone, as the primary checkout of `agent`.
        fn clone_ctx(&self, name: &str, agent: &str) -> Ctx {
            let git = self.sb.clone(&self.origin, name);
            self.ctx_at(&git.cwd, &git.cwd, agent, false)
        }

        fn ctx_at(&self, root: &Path, cwd: &Path, agent: &str, ro: bool) -> Ctx {
            let git = Git::new(cwd);
            let store = Store::open(&git.common_dir().unwrap()).unwrap();
            Ctx {
                repo_root: root.to_path_buf(),
                git,
                forge: Box::new(Shared {
                    f: self.forge.clone(),
                    ro,
                }),
                store,
                config: Config::default(),
                agent: agent.parse().unwrap(),
            }
        }

        /// A context inside a claimed task's worktree.
        fn in_worktree(&self, primary: &Ctx, c: &Claimed, ro: bool) -> Ctx {
            self.ctx_at(&primary.repo_root, &c.worktree, primary.agent.as_str(), ro)
        }

        fn origin_git(&self) -> Git {
            Git::new(&self.origin)
        }

        fn issue(&self, n: u64) -> Issue {
            self.forge.get_issue(n).unwrap()
        }

        fn bodies(&self, n: u64) -> Vec<String> {
            self.forge
                .list_comments(n)
                .unwrap()
                .into_iter()
                .map(|c| c.body)
                .collect()
        }
    }

    fn tid(s: &str) -> TaskId {
        s.parse().unwrap()
    }

    fn has_label(i: &Issue, l: &str) -> bool {
        i.labels.iter().any(|x| x == l)
    }

    /// Plans and publishes a phase: `(title, deps as task numbers, area)` per task.
    fn plan_phase(planner: &Ctx, title: &str, tasks: &[(&str, &[u8], &str)]) -> PhaseId {
        let id = phase_new(planner, title).unwrap();
        for (t, _, _) in tasks {
            task_new(planner, id, t).unwrap();
        }
        let mut phases = plan::load(&planner.repo_root).unwrap();
        let p = phases.iter_mut().find(|p| p.doc.id == id).unwrap();
        p.doc.goal = format!("Deliver {title}.");
        p.doc.exit_criteria = vec!["cargo test passes".into()];
        for (doc, (_, deps, area)) in p.tasks.iter_mut().zip(tasks) {
            doc.goal = format!("Build {}.", doc.title);
            doc.acceptance = vec![format!("`cargo test {}` passes", doc.slug)];
            doc.areas = vec![area.to_string()];
            doc.size = Size::S;
            doc.depends_on = deps
                .iter()
                .map(|n| TaskId {
                    phase: id,
                    task: *n,
                })
                .collect();
            plan::save_task(doc).unwrap();
        }
        plan::save_phase(p).unwrap();
        plan_publish(planner, id).unwrap();
        id
    }

    /// Writes `file` in the worktree and commits it.
    fn work(wt: &Path, file: &str, text: &str, msg: &str) {
        let path = wt.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        run(wt, &["add", "."]);
        run(wt, &["commit", "-q", "-m", msg]);
    }

    fn set_outcome(wt: &Path, task: TaskId, outcome: &str) {
        let phases = plan::load(wt).unwrap();
        let mut t = plan::find_task(&phases, task).unwrap().clone();
        t.outcome = outcome.into();
        plan::save_task(&t).unwrap();
    }

    // MARK: Pure helpers

    #[test]
    fn status_label_replacement_keeps_other_labels() {
        let labels: Vec<String> = [
            "bug",
            "breaker",
            "breaker:open",
            "breaker:task",
            "breaker:claimed",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            with_status(&labels, TaskStatus::Ready),
            vec!["bug", "breaker", "breaker:task", "breaker:ready"]
        );
        assert_eq!(with_status(&[], TaskStatus::Open), vec!["breaker:open"]);
    }

    #[test]
    fn first_paragraph_and_message_format() {
        assert_eq!(first_paragraph("\n\n  One\ntwo  \n\nthree"), "  One\ntwo");
        assert_eq!(first_paragraph(""), "");
        assert_eq!(
            ready_message("Add login", tid("P02-T03"), 43, "Did it.\n\nMore."),
            "Add login (P02-T03, #43)\n\nDid it.\n\nBreaker-Task: P02-T03\n"
        );
    }

    #[test]
    fn worktree_dir_must_stay_inside_the_repo() {
        let w = World::new();
        let mut ctx = w.clone_ctx("a", "arnav/a");
        let t = tid("P01-T01");
        assert_eq!(
            worktree_path(&ctx, t).unwrap(),
            ctx.repo_root.join(".claude/worktrees/P01-T01")
        );
        for bad in ["../escape", "/abs/path", "a/../../b", ""] {
            ctx.config.worktree_dir = bad.into();
            assert!(worktree_path(&ctx, t).is_err(), "{bad}");
        }
    }

    #[test]
    fn current_task_comes_from_the_branch_name() {
        let w = World::new();
        let ctx = w.clone_ctx("a", "arnav/a");
        assert_eq!(current_task(&ctx), None);
        run(&ctx.repo_root, &["checkout", "-q", "-b", "task/P01-T02"]);
        assert_eq!(current_task(&ctx), Some(tid("P01-T02")));
        run(&ctx.repo_root, &["checkout", "-q", "-b", "task/nonsense"]);
        assert_eq!(current_task(&ctx), None);
        run(&ctx.repo_root, &["checkout", "-q", "-b", "phase/P01-x"]);
        assert_eq!(current_task(&ctx), None);
    }

    #[test]
    fn ensure_labels_creates_every_label_and_needs_write() {
        let w = World::new();
        let ctx = w.clone_ctx("a", "arnav/a");
        ensure_labels(&ctx).unwrap();
        let defined = w.forge.labels_defined();
        for l in [LABEL_BREAKER, LABEL_PHASE, LABEL_TASK]
            .into_iter()
            .chain(TaskStatus::ALL.iter().map(|s| s.label()))
        {
            assert!(defined.iter().any(|d| d == l), "{l}");
        }
        let ro = w.ctx_at(&ctx.repo_root, &ctx.repo_root, "arnav/a", true);
        assert!(matches!(ensure_labels(&ro), Err(Error::Auth(_))));
    }

    // MARK: Planning

    #[test]
    fn phase_new_and_publish_create_branch_issues_and_one_plan_commit() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        let id = plan_phase(
            &planner,
            "Auth",
            &[
                ("Token model", &[], "src/token.rs"),
                ("Login endpoint", &[1], "src/login.rs"),
            ],
        );
        assert_eq!(id, PhaseId(1));

        // #1 is the tracking issue, then tasks in task order.
        let phase_issue = w.issue(1);
        assert_eq!(phase_issue.title, "[P01] Auth");
        assert!(has_label(&phase_issue, LABEL_PHASE));
        assert_eq!(phase_issue.milestone, Some(1));
        let t1 = w.issue(2);
        assert_eq!(t1.title, "[P01-T01] Token model");
        for l in [LABEL_BREAKER, LABEL_TASK, "breaker:open"] {
            assert!(has_label(&t1, l), "{l}");
        }
        assert_eq!(t1.milestone, Some(1));
        assert_eq!(w.issue(3).title, "[P01-T02] Login endpoint");
        assert_eq!(w.forge.milestones().len(), 1);

        // Numbers written back.
        let phases = plan::load(&planner.repo_root).unwrap();
        assert_eq!(phases[0].doc.issue, Some(1));
        assert_eq!(phases[0].doc.milestone, Some(1));
        assert_eq!(phases[0].tasks[0].issue, Some(2));
        assert_eq!(phases[0].tasks[1].issue, Some(3));

        // Exactly one plan commit on the phase branch on origin, on top of main.
        let og = w.origin_git();
        assert_eq!(
            og.run(&["rev-list", "--count", "main..phase/P01-auth"])
                .unwrap(),
            "1"
        );
        assert_eq!(
            og.run(&["log", "-1", "--format=%s", "phase/P01-auth"])
                .unwrap(),
            "Plan phase P01: Auth"
        );
        let files = og
            .run(&["ls-tree", "-r", "--name-only", "phase/P01-auth"])
            .unwrap();
        assert!(files.contains(".breaker/phases/P01-auth/T02-login-endpoint.md"));
        // The planner's checkout stayed on main with an untouched index.
        assert_eq!(
            planner.git.current_branch().unwrap().as_deref(),
            Some("main")
        );
        assert!(planner.git.is_clean().unwrap());

        // Publishing again creates nothing new and adds no commit.
        assert_eq!(plan_publish(&planner, id).unwrap(), Vec::<u64>::new());
        assert_eq!(
            og.run(&["rev-list", "--count", "main..phase/P01-auth"])
                .unwrap(),
            "1"
        );
    }

    #[test]
    fn publish_refuses_lint_problems_and_read_only() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        let id = phase_new(&planner, "Auth").unwrap();
        task_new(&planner, id, "Empty task").unwrap();
        match plan_publish(&planner, id) {
            Err(Error::Other(m)) => assert!(m.contains("isn't ready to publish"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(w.forge.list_issues(LABEL_TASK).unwrap().is_empty());

        let ro = w.ctx_at(
            &planner.repo_root,
            &planner.repo_root,
            "arnav/planner",
            true,
        );
        assert!(matches!(phase_new(&ro, "Other"), Err(Error::Auth(_))));
        assert!(matches!(plan_publish(&ro, id), Err(Error::Auth(_))));
    }

    #[test]
    fn publish_commits_on_the_phase_branch_when_it_is_checked_out() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        let id = phase_new(&planner, "Auth").unwrap();
        run(&planner.repo_root, &["checkout", "-q", "phase/P01-auth"]);
        task_new(&planner, id, "Token model").unwrap();
        let mut phases = plan::load(&planner.repo_root).unwrap();
        let p = &mut phases[0];
        p.doc.goal = "Deliver auth.".into();
        p.doc.exit_criteria = vec!["tests pass".into()];
        let t = &mut p.tasks[0];
        t.goal = "Build the token model.".into();
        t.acceptance = vec!["`cargo test token` passes".into()];
        t.areas = vec!["src/token.rs".into()];
        t.size = Size::S;
        plan::save_task(t).unwrap();
        plan::save_phase(p).unwrap();
        assert_eq!(plan_publish(&planner, id).unwrap(), vec![2]);
        assert!(planner.git.is_clean().unwrap());
        assert_eq!(
            w.origin_git()
                .run(&["log", "-1", "--format=%s", "phase/P01-auth"])
                .unwrap(),
            "Plan phase P01: Auth"
        );
    }

    // MARK: Lifecycle

    #[test]
    fn full_lifecycle_claim_work_ready() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(
            &planner,
            "Auth",
            &[
                ("Token model", &[], "src/token.rs"),
                ("Login endpoint", &[1], "src/login.rs"),
            ],
        );
        let agent = w.clone_ctx("a1", "arnav/agent-1");
        let c = next(&agent).unwrap();
        assert_eq!(c.task, tid("P01-T01"));
        assert_eq!(c.issue, 2);
        assert_eq!(c.branch, "task/P01-T01");
        assert_eq!(
            c.worktree,
            agent.repo_root.join(".claude/worktrees/P01-T01")
        );
        assert!(has_label(&w.issue(2), "breaker:claimed"));
        assert!(!has_label(&w.issue(2), "breaker:open"));
        assert_eq!(w.bodies(2), vec!["/claim arnav/agent-1"]);

        // The session record names the task and the worktree.
        let s = agent.store.session("task-P01-T01").unwrap().unwrap();
        assert_eq!(s.task, Some(c.task));
        assert_eq!(s.worktree, c.worktree);
        assert_eq!(s.agent.as_str(), "arnav/agent-1");

        let wt = w.in_worktree(&agent, &c, false);
        assert_eq!(current_task(&wt), Some(c.task));
        // The worktree starts at the phase tip.
        let phase_tip = w
            .origin_git()
            .run(&["rev-parse", "phase/P01-auth"])
            .unwrap();
        assert_eq!(wt.git.run(&["rev-parse", "HEAD"]).unwrap(), phase_tip);

        // Claiming again is idempotent and keeps the worktree.
        assert_eq!(claim(&agent, c.task).unwrap(), c);
        assert_eq!(w.bodies(2).len(), 1);

        // ready refuses an empty Outcome.
        match ready(&wt) {
            Err(Error::Other(m)) => assert!(m.contains("Outcome"), "{m}"),
            other => panic!("{other:?}"),
        }

        work(&c.worktree, "src/token.rs", "struct Token;\n", "wip 1");
        work(&c.worktree, "src/token.rs", "pub struct Token;\n", "wip 2");
        set_outcome(
            &c.worktree,
            c.task,
            "Added the Token type in src/token.rs.\n\nChecked with cargo test.",
        );
        assert_eq!(ready(&wt).unwrap(), c.task);

        // Exactly one commit on top of the phase tip, with the documented message.
        let og = w.origin_git();
        assert_eq!(
            og.run(&["rev-list", "--count", "phase/P01-auth..task/P01-T01"])
                .unwrap(),
            "1"
        );
        assert_eq!(og.run(&["rev-parse", "task/P01-T01^"]).unwrap(), phase_tip);
        assert_eq!(
            og.run(&["log", "-1", "--format=%B", "task/P01-T01"])
                .unwrap(),
            "Token model (P01-T01, #2)\n\nAdded the Token type in src/token.rs.\n\n\
             Breaker-Task: P01-T01"
        );
        // The commit carries the work and the Outcome.
        let files = og
            .run(&["diff", "--name-only", "phase/P01-auth", "task/P01-T01"])
            .unwrap();
        assert!(files.contains("src/token.rs"), "{files}");
        assert!(files.contains("T01-token-model.md"), "{files}");
        assert!(has_label(&w.issue(2), "breaker:ready"));
        assert!(!has_label(&w.issue(2), "breaker:claimed"));
        assert_eq!(w.bodies(2).last().unwrap(), "/ready arnav/agent-1");

        // Re-running ready after more work re-squashes (force-with-lease on its own branch).
        work(
            &c.worktree,
            "src/token.rs",
            "pub struct Token(u8);\n",
            "fix",
        );
        assert_eq!(ready(&wt).unwrap(), c.task);
        assert_eq!(
            og.run(&["rev-list", "--count", "phase/P01-auth..task/P01-T01"])
                .unwrap(),
            "1"
        );

        // Nothing else was pushed: the phase branch and main are untouched by the agent.
        assert_eq!(og.run(&["rev-parse", "phase/P01-auth"]).unwrap(), phase_tip);
    }

    #[test]
    fn ready_needs_a_task_worktree_and_tracked_files() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let agent = w.clone_ctx("a1", "arnav/agent-1");
        assert!(matches!(ready(&agent), Err(Error::Usage(_))));

        let c = next(&agent).unwrap();
        let wt = w.in_worktree(&agent, &c, false);
        set_outcome(&c.worktree, c.task, "Done.");
        std::fs::write(c.worktree.join("stray.txt"), "x").unwrap();
        match ready(&wt) {
            Err(Error::Other(m)) => assert!(m.contains("stray.txt"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(w
            .origin_git()
            .rev_parse("refs/heads/task/P01-T01")
            .is_none());
    }

    #[test]
    fn ready_refuses_when_someone_else_holds_the_task() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let agent = w.clone_ctx("a1", "arnav/agent-1");
        let c = next(&agent).unwrap();
        let wt = w.in_worktree(&agent, &c, false);
        // agent-1 releases on GitHub; agent-2 claims it.
        w.forge.comment(2, "/release arnav/agent-1").unwrap();
        w.forge.comment(2, "/claim arnav/agent-2").unwrap();
        work(&c.worktree, "src/token.rs", "x\n", "wip");
        set_outcome(&c.worktree, c.task, "Done.");
        match ready(&wt) {
            Err(Error::Conflict(m)) => assert!(m.contains("arnav/agent-2"), "{m}"),
            other => panic!("{other:?}"),
        }
    }

    // MARK: Claims

    #[test]
    fn racing_agents_produce_exactly_one_holder() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let n = 8;
        let ctxs: Vec<Ctx> = (0..n)
            .map(|i| w.clone_ctx(&format!("r{i}"), &format!("arnav/agent-{i}")))
            .collect();
        let barrier = Arc::new(Barrier::new(n));
        let handles: Vec<_> = ctxs
            .into_iter()
            .map(|ctx| {
                let b = barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    let r = claim(&ctx, tid("P01-T01"));
                    (ctx.agent.clone(), r)
                })
            })
            .collect();
        let results: Vec<(AgentId, Result<Claimed>)> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();

        let winners: Vec<&AgentId> = results
            .iter()
            .filter(|(_, r)| r.is_ok())
            .map(|(a, _)| a)
            .collect();
        assert_eq!(winners.len(), 1, "{results:?}");
        let winner = winners[0].clone();
        for (a, r) in &results {
            if *a == winner {
                continue;
            }
            match r {
                Err(Error::Conflict(m)) => assert!(m.contains(winner.as_str()), "{a}: {m}"),
                other => panic!("{a}: {other:?}"),
            }
        }
        // Everyone computes the same holder from the comments.
        let st = claims::resolve(
            &w.forge.list_comments(2).unwrap(),
            crate::clock::now(),
            ClaimRules {
                expiry_secs: 4 * 3600,
            },
        );
        assert_eq!(st.holder, Some(winner));
        assert!(has_label(&w.issue(2), "breaker:claimed"));
    }

    #[test]
    fn claim_conflict_names_the_holder_and_ignores_outsiders() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(
            &planner,
            "Auth",
            &[
                ("Token model", &[], "src/token.rs"),
                ("Login", &[], "src/login.rs"),
            ],
        );
        let now = crate::clock::now();
        w.forge.comment_as(
            2,
            "friend",
            Association::Collaborator,
            now,
            "/claim friend/bot",
        );
        w.forge
            .comment_as(3, "stranger", Association::None, now, "/claim evil/bot");
        let agent = w.clone_ctx("a1", "arnav/agent-1");
        match claim(&agent, tid("P01-T01")) {
            Err(Error::Conflict(m)) => assert!(m.contains("friend/bot"), "{m}"),
            other => panic!("{other:?}"),
        }
        // The outsider's claim doesn't count.
        assert_eq!(claim(&agent, tid("P01-T02")).unwrap().task, tid("P01-T02"));
        // Unknown task → NotFound.
        assert!(matches!(
            claim(&agent, tid("P01-T09")),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn next_goes_lowest_issue_first_and_waits_on_dependencies() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(
            &planner,
            "Auth",
            &[
                ("Token model", &[], "src/token.rs"),
                ("Login endpoint", &[1], "src/login.rs"),
                ("Docs page", &[], "docs/auth.md"),
            ],
        );
        let a = w.clone_ctx("a", "arnav/a");
        let b = w.clone_ctx("b", "arnav/b");
        let c = w.clone_ctx("c", "arnav/c");
        assert_eq!(next(&a).unwrap().task, tid("P01-T01"));
        // T02 waits on T01, so B skips to T03.
        assert_eq!(next(&b).unwrap().task, tid("P01-T03"));
        match next(&c) {
            Err(Error::NotFound(m)) => assert!(m.contains("waiting"), "{m}"),
            other => panic!("{other:?}"),
        }
        match claim(&c, tid("P01-T02")) {
            Err(Error::Other(m)) => assert!(m.contains("P01-T01"), "{m}"),
            other => panic!("{other:?}"),
        }
        // T01 lands; T02 becomes claimable.
        let labels = with_status(&w.issue(2).labels, TaskStatus::Merged);
        w.forge.set_labels(2, &labels).unwrap();
        assert_eq!(next(&c).unwrap().task, tid("P01-T02"));
        // Asking again hands back the task this agent already holds; others find nothing.
        assert_eq!(next(&c).unwrap().task, tid("P01-T02"));
        let d = w.clone_ctx("d", "arnav/d");
        assert!(matches!(next(&d), Err(Error::NotFound(_))));
    }

    #[test]
    fn next_takes_over_an_expired_claim() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let long_ago = crate::clock::now() - 5 * 3600;
        w.forge.comment_as(
            2,
            "arnav",
            Association::Owner,
            long_ago,
            "/claim arnav/gone",
        );
        let labels = with_status(&w.issue(2).labels, TaskStatus::Claimed);
        w.forge.set_labels(2, &labels).unwrap();
        let a = w.clone_ctx("a", "arnav/a");
        assert_eq!(next(&a).unwrap().task, tid("P01-T01"));
    }

    // MARK: Handoff, release, posts

    #[test]
    fn handoff_pushes_work_and_the_next_claim_continues_it() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let a = w.clone_ctx("a", "arnav/a");
        let c = next(&a).unwrap();
        let wt = w.in_worktree(&a, &c, false);
        work(&c.worktree, "src/token.rs", "half done\n", "wip");

        std::fs::write(c.worktree.join("src/token.rs"), "dirty\n").unwrap();
        assert!(matches!(handoff(&wt, None, "notes"), Err(Error::Other(_))));
        run(&c.worktree, &["checkout", "--", "src/token.rs"]);

        handoff(
            &wt,
            Some("arnav/b".parse().unwrap()),
            "Token parsing is left.",
        )
        .unwrap();
        let last = w.bodies(2).last().unwrap().clone();
        assert_eq!(last, "/handoff arnav/a arnav/b\n\nToken parsing is left.");
        assert!(has_label(&w.issue(2), "breaker:open"));
        assert!(c.worktree.exists(), "the worktree is kept");
        assert!(w
            .origin_git()
            .rev_parse("refs/heads/task/P01-T01")
            .is_some());
        assert_eq!(a.store.session("task-P01-T01").unwrap().unwrap().task, None);

        let b = w.clone_ctx("b", "arnav/b");
        let cb = claim(&b, c.task).unwrap();
        assert_eq!(
            std::fs::read_to_string(cb.worktree.join("src/token.rs")).unwrap(),
            "half done\n"
        );
    }

    #[test]
    fn release_frees_the_task_and_keeps_the_worktree() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let a = w.clone_ctx("a", "arnav/a");
        let c = next(&a).unwrap();
        let wt = w.in_worktree(&a, &c, false);
        assert!(matches!(release(&a), Err(Error::Usage(_))));
        release(&wt).unwrap();
        assert_eq!(w.bodies(2).last().unwrap(), "/release arnav/a");
        assert!(has_label(&w.issue(2), "breaker:open"));
        assert!(c.worktree.exists());
        let b = w.clone_ctx("b", "arnav/b");
        assert_eq!(next(&b).unwrap().task, c.task);
        // A can no longer release B's task.
        assert!(matches!(release(&wt), Err(Error::Conflict(_))));
    }

    /// src/token.rs as origin's task branch has it (after `ready` squashed it).
    fn origin_token(w: &World) -> String {
        w.origin_git()
            .run(&["show", "refs/heads/task/P01-T01:src/token.rs"])
            .unwrap()
    }

    fn head(wt: &Path) -> String {
        Git::new(wt)
            .run(&["rev-parse", "HEAD"])
            .unwrap()
            .trim()
            .to_string()
    }

    #[test]
    fn reclaim_with_a_diverged_local_branch_continues_the_handoff() {
        // Regression: a stale local task branch must not be force-pushed over origin's.
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let a = w.clone_ctx("a", "arnav/a");
        let ca = claim(&a, tid("P01-T01")).unwrap();
        let wta = w.in_worktree(&a, &ca, false);
        work(&ca.worktree, "src/token.rs", "a local\n", "a local");
        let a_stale = head(&ca.worktree);
        release(&wta).unwrap();
        run(
            &a.repo_root,
            &[
                "worktree",
                "remove",
                "--force",
                &ca.worktree.to_string_lossy(),
            ],
        );

        let b = w.clone_ctx("b", "arnav/b");
        let cb = claim(&b, ca.task).unwrap();
        let wtb = w.in_worktree(&b, &cb, false);
        work(&cb.worktree, "src/token.rs", "b work\n", "b work");
        handoff(&wtb, None, "").unwrap();

        let ca2 = claim(&a, ca.task).unwrap();
        assert_eq!(
            std::fs::read_to_string(ca2.worktree.join("src/token.rs")).unwrap(),
            "b work\n"
        );
        let stale = a.git.rev_parse("refs/breaker/stale/task/P01-T01");
        assert_eq!(stale.as_deref(), Some(a_stale.as_str()), "old tip kept");
        let wta2 = w.in_worktree(&a, &ca2, false);
        set_outcome(&ca2.worktree, ca2.task, "Token type.");
        ready(&wta2).unwrap();
        assert_eq!(
            origin_token(&w).trim(),
            "b work",
            "B's handed-off work survives"
        );
    }

    #[test]
    fn handback_to_an_existing_worktree_picks_up_the_handoff() {
        // Regression: a kept worktree must catch up with origin's task branch on reclaim.
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let a = w.clone_ctx("a", "arnav/a");
        let ca = claim(&a, tid("P01-T01")).unwrap();
        let wta = w.in_worktree(&a, &ca, false);
        work(&ca.worktree, "src/token.rs", "a work\n", "a work");
        handoff(&wta, None, "").unwrap();

        let b = w.clone_ctx("b", "arnav/b");
        let cb = claim(&b, ca.task).unwrap();
        let wtb = w.in_worktree(&b, &cb, false);
        work(&cb.worktree, "src/token.rs", "b work\n", "b work");
        let b_sha = head(&cb.worktree);
        handoff(&wtb, None, "").unwrap();

        let ca2 = claim(&a, ca.task).unwrap();
        assert_eq!(ca2.worktree, ca.worktree, "the kept worktree is reused");
        assert_eq!(head(&ca2.worktree), b_sha, "fast-forwarded");
        set_outcome(&ca2.worktree, ca2.task, "Token type.");
        ready(&wta).unwrap();
        assert_eq!(origin_token(&w).trim(), "b work");
    }

    #[test]
    fn handback_to_a_diverged_worktree_keeps_dirty_changes_and_resets_clean_ones() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let a = w.clone_ctx("a", "arnav/a");
        let ca = claim(&a, tid("P01-T01")).unwrap();
        let wta = w.in_worktree(&a, &ca, false);
        work(&ca.worktree, "src/token.rs", "a work\n", "a work");
        handoff(&wta, None, "").unwrap();

        let b = w.clone_ctx("b", "arnav/b");
        let cb = claim(&b, ca.task).unwrap();
        let wtb = w.in_worktree(&b, &cb, false);
        work(&cb.worktree, "src/token.rs", "b work\n", "b work");
        let b_sha = head(&cb.worktree);
        handoff(&wtb, None, "").unwrap();

        // A committed more locally after handing off, and has an uncommitted edit.
        work(&ca.worktree, "src/other.rs", "a extra\n", "a extra");
        let a_extra = head(&ca.worktree);
        std::fs::write(ca.worktree.join("src/other.rs"), "dirty\n").unwrap();
        match claim(&a, ca.task) {
            Err(Error::Conflict(m)) => assert!(m.contains("uncommitted"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(ca.worktree.join("src/other.rs")).unwrap(),
            "dirty\n",
            "uncommitted work is never discarded"
        );

        run(&ca.worktree, &["checkout", "--", "src/other.rs"]);
        let ca2 = claim(&a, ca.task).unwrap();
        assert_eq!(head(&ca2.worktree), b_sha);
        assert_eq!(
            a.git
                .rev_parse("refs/breaker/stale/task/P01-T01")
                .as_deref(),
            Some(a_extra.as_str())
        );
    }

    #[test]
    fn post_and_ask_attribute_neutralize_and_refuse_secrets() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let a = w.clone_ctx("a", "arnav/a");
        let c = next(&a).unwrap();
        let wt = w.in_worktree(&a, &c, false);

        post(&wt, "Parser done", false).unwrap();
        post(&wt, "Which hash?", true).unwrap();
        post(&wt, "see below\n/release arnav/a", false).unwrap();
        let bodies = w.bodies(2);
        assert_eq!(bodies[1], "[arnav/a] Parser done");
        assert_eq!(bodies[2], "[arnav/a] ask: Which hash?");
        assert!(bodies[3].starts_with("[arnav/a] see below\n"));
        assert!(
            bodies[3].lines().all(|l| !l.starts_with('/')),
            "{:?}",
            bodies[3]
        );
        // The forged /release didn't free the task.
        let st = claims::resolve(
            &w.forge.list_comments(2).unwrap(),
            crate::clock::now(),
            ClaimRules { expiry_secs: 3600 },
        );
        assert_eq!(st.holder.as_ref().map(|h| h.as_str()), Some("arnav/a"));

        let secret = format!("here: ghp_{}", "a1B2c3D4e5".repeat(4));
        match post(&wt, &secret, false) {
            Err(Error::Other(m)) => assert!(m.contains("credential"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(post(&wt, "  ", false), Err(Error::Usage(_))));
        assert!(matches!(post(&a, "hi", false), Err(Error::Usage(_))));
        assert_eq!(w.bodies(2).len(), 4);
        assert!(a.store.outbox_take().unwrap().is_empty());

        // An outage queues instead of failing.
        w.forge.fail_writes(Some(503));
        post(&wt, "queued", false).unwrap();
        w.forge.fail_writes(None);
        let q = a.store.outbox_take().unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].issue, 2);
        assert_eq!(q[0].body, "[arnav/a] queued");
    }

    #[test]
    fn read_only_mode_reads_queues_and_still_readies() {
        let w = World::new();
        let planner = w.clone_ctx("planner", "arnav/planner");
        plan_phase(&planner, "Auth", &[("Token model", &[], "src/token.rs")]);
        let a = w.clone_ctx("a", "arnav/a");
        let ro = w.ctx_at(&a.repo_root, &a.repo_root, "arnav/a", true);
        assert!(matches!(next(&ro), Err(Error::Auth(_))));
        assert!(matches!(claim(&ro, tid("P01-T01")), Err(Error::Auth(_))));
        assert!(w.bodies(2).is_empty());

        // A person assigned the task (claimed with a writable handle); work read-only.
        let c = claim(&a, tid("P01-T01")).unwrap();
        let wt = w.in_worktree(&a, &c, true);
        post(&wt, "hello", false).unwrap();
        work(&c.worktree, "src/token.rs", "x\n", "wip");
        set_outcome(&c.worktree, c.task, "Done.");
        assert_eq!(ready(&wt).unwrap(), c.task);
        assert!(w
            .origin_git()
            .rev_parse("refs/heads/task/P01-T01")
            .is_some());
        // Comments were queued, labels couldn't change.
        assert_eq!(w.bodies(2), vec!["/claim arnav/a"]);
        assert!(has_label(&w.issue(2), "breaker:claimed"));
        let q: Vec<String> = a
            .store
            .outbox_take()
            .unwrap()
            .into_iter()
            .map(|i| i.body)
            .collect();
        assert_eq!(q, vec!["[arnav/a] hello", "/ready arnav/a"]);
        // Status works read-only.
        assert!(status(&wt).unwrap().contains("nothing synced"));
    }

    // MARK: Status

    fn task_view(id: &str, issue: u64, status: TaskStatus, holder: Option<&str>) -> TaskView {
        TaskView {
            id: tid(id),
            issue,
            title: format!("Task {id}"),
            status,
            claim: ClaimState {
                holder: holder.map(|h| h.parse().unwrap()),
                ..ClaimState::free()
            },
            areas: vec![],
            depends_on: vec![],
        }
    }

    #[test]
    fn status_summarises_the_snapshot_in_at_most_25_lines() {
        let w = World::new();
        let a = w.clone_ctx("a", "arnav/a");
        let snap = Snapshot {
            synced_at: crate::clock::now() - 120,
            repo: Some("arnav/demo".into()),
            can_write: true,
            phases: vec![
                PhaseView {
                    id: PhaseId(1),
                    title: "Scaffold".into(),
                    branch: "phase/P01-scaffold".into(),
                    issue: Some(1),
                    milestone: Some(1),
                    open: false,
                },
                PhaseView {
                    id: PhaseId(2),
                    title: "Auth".into(),
                    branch: "phase/P02-auth".into(),
                    issue: Some(5),
                    milestone: Some(2),
                    open: true,
                },
            ],
            tasks: vec![
                task_view("P01-T01", 2, TaskStatus::Merged, None),
                task_view("P02-T01", 6, TaskStatus::Merged, None),
                task_view("P02-T02", 7, TaskStatus::Claimed, Some("arnav/b")),
                task_view("P02-T03", 8, TaskStatus::Ready, None),
                task_view("P02-T04", 9, TaskStatus::Open, None),
            ],
        };
        a.store.write_snapshot(&snap).unwrap();
        let s = status(&a).unwrap();
        assert!(s.lines().count() <= STATUS_MAX_LINES, "{s}");
        assert!(s.starts_with("breaker arnav/demo: synced 2m ago"), "{s}");
        assert!(
            s.contains("P01 Scaffold [phase/P01-scaffold]  1/1 merged (phase merged)"),
            "{s}"
        );
        assert!(s.contains("P02 Auth [phase/P02-auth]  1/4 merged"), "{s}");
        assert!(
            s.contains("P02-T02 #7 claimed arnav/b  Task P02-T02"),
            "{s}"
        );
        assert!(
            !s.contains("P02-T01 #6"),
            "merged tasks are summarised: {s}"
        );
        assert!(s.contains("Ready to merge: P02-T03"), "{s}");
        assert!(s.contains("You: arnav/a (no task here"), "{s}");

        // Many tasks are cut to fit.
        let mut big = snap.clone();
        big.tasks = (1..=60)
            .map(|i| {
                task_view(
                    &format!("P02-T{i:02}"),
                    10 + i as u64,
                    TaskStatus::Open,
                    None,
                )
            })
            .collect();
        a.store.write_snapshot(&big).unwrap();
        let s = status(&a).unwrap();
        assert_eq!(s.lines().count(), STATUS_MAX_LINES, "{s}");
        assert!(s.contains("more lines"), "{s}");
    }
}
