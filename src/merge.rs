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
//!
//! Implementation notes (merge agent):
//! - Remote state is read with one `git ls-remote --heads origin`; a phase's branch is the
//!   single `phase/PNN-*` head there. Branches are fetched into a private namespace
//!   (`refs/breaker/merge/*`, with `--refmap=` so no remote-tracking ref moves), deleted
//!   again by the same guard that removes the temp worktree. A dry run therefore leaves
//!   every ref as it found it. A dry run still cherry-picks and runs the tests in the temp
//!   worktree, so its report is exactly what a real run would do.
//! - Every GitHub write happens only after the push succeeded, so a rejected push (origin
//!   moved) leaves labels, comments and branches exactly as they were. All phase branches
//!   are pushed in one `git push --atomic`.
//! - A task whose change is already on the phase branch (`git cherry`: same patch id) counts
//!   as landed without a new commit, so re-running after a failed label update finishes the
//!   job instead of blocking the task. Likewise a task whose cherry-pick comes out empty
//!   (its change is already on the tip under another patch id). An empty task commit
//!   (same tree as its parent) is blocked.
//! - Test output in a blocked comment is the LAST 20 lines (where failures are reported),
//!   each sanitized; lines that look like credentials are replaced.
//! - Only one `breaker merge` runs per clone at a time (store lock "merge").
//! - merge_phase: a closed task issue without `breaker:merged` (dropped by a person) does
//!   not hold the phase back. `MergeReport.landed` stays empty; `pushed` names the base.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::commit;
use crate::error::{Error, Result};
use crate::git::Git;
use crate::model::{
    parse_issue_title, task_branch, Issue, IssueKey, IssueState, PhaseId, TaskId, TaskStatus,
    LABEL_PHASE, LABEL_TASK,
};
use crate::sanitize;
use crate::store::StoreLock;
use crate::workflow::Ctx;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MergeReport {
    pub landed: Vec<TaskId>,
    pub blocked: Vec<(TaskId, String)>,
    /// Branches pushed (or that would be, in a dry run).
    pub pushed: Vec<String>,
    pub dry_run: bool,
}

/// Private ref namespace for fetched branches; never pushed, always cleaned up.
const SCRATCH_REFS: &str = "refs/breaker/merge/";
/// How many trailing lines of test output go into a blocked comment.
const TAIL_LINES: usize = 20;

pub fn merge_ready(ctx: &Ctx, dry_run: bool) -> Result<MergeReport> {
    let mut report = MergeReport {
        dry_run,
        ..MergeReport::default()
    };
    if !dry_run && !ctx.forge.can_write() {
        return Err(read_only_error());
    }

    // Ready, open task issues grouped by phase, each group in ascending issue number.
    let mut by_phase: BTreeMap<PhaseId, Vec<(TaskId, Issue)>> = BTreeMap::new();
    for issue in ctx.forge.list_issues(LABEL_TASK)? {
        if issue.state != IssueState::Open
            || TaskStatus::from_labels(&issue.labels) != Some(TaskStatus::Ready)
        {
            continue;
        }
        if let Some(IssueKey::Task(id)) = parse_issue_title(&issue.title) {
            by_phase.entry(id.phase).or_default().push((id, issue));
        }
    }
    if by_phase.is_empty() {
        return Ok(report);
    }
    for tasks in by_phase.values_mut() {
        tasks.sort_by_key(|(_, i)| i.number);
    }

    let scratch = Scratch::open(ctx)?;
    let heads = ls_remote_heads(&ctx.git)?;

    // Resolve every phase branch before doing any work, then fetch everything in one call.
    let mut phase_branches = Vec::new();
    let mut fetch = Vec::new();
    for (phase, tasks) in &by_phase {
        let branch = phase_branch_on_origin(&heads, *phase)?;
        fetch.push(branch.clone());
        for (id, _) in tasks {
            let tb = task_branch(*id);
            if heads.contains_key(&tb) {
                fetch.push(tb);
            }
        }
        phase_branches.push(branch);
    }
    scratch.fetch(&fetch)?;

    let wt = scratch.worktree(&scratch.fetched(&phase_branches[0])?)?;
    let test_command = ctx.config.test_command.as_deref();

    let mut plans = Vec::new();
    for ((_, tasks), branch) in by_phase.iter().zip(phase_branches) {
        let orig = scratch.fetched(&branch)?;
        wt.run(&["reset", "-q", "--hard", &orig])?;
        wt.run(&["clean", "-fdq"])?;
        let mut plan = PhasePlan {
            tip: orig.clone(),
            orig,
            branch,
            landed: vec![],
            blocked: vec![],
        };
        for (id, issue) in tasks {
            let tb = task_branch(*id);
            let task_sha = if heads.contains_key(&tb) {
                Some(scratch.fetched(&tb)?)
            } else {
                None
            };
            match try_land(&wt, &plan, *id, task_sha.as_deref(), test_command)? {
                Outcome::Landed(tip) => {
                    plan.tip = tip;
                    plan.landed.push((*id, issue.number));
                }
                Outcome::Blocked { reason, detail } => {
                    // Back to the last good tip, whatever state the failure left behind.
                    wt.run(&["reset", "-q", "--hard", &plan.tip])?;
                    wt.run(&["clean", "-fdq"])?;
                    plan.blocked.push(Blocked {
                        id: *id,
                        issue: issue.number,
                        reason,
                        detail,
                    });
                }
            }
        }
        plans.push(plan);
    }

    let updates: Vec<(String, String)> = plans
        .iter()
        .filter(|p| p.tip != p.orig)
        .map(|p| (p.branch.clone(), p.tip.clone()))
        .collect();
    for p in &plans {
        report.landed.extend(p.landed.iter().map(|(id, _)| *id));
        report
            .blocked
            .extend(p.blocked.iter().map(|b| (b.id, b.reason.clone())));
    }
    report.pushed = updates.iter().map(|(b, _)| b.clone()).collect();
    if dry_run {
        return Ok(report);
    }

    push(&ctx.git, &updates)?;
    drop(scratch);

    // GitHub writes only after the push: a rejected push leaves issues untouched.
    let mut failures = Vec::new();
    for p in &plans {
        for (id, number) in &p.landed {
            let r = set_status(ctx, *number, TaskStatus::Merged)
                .and_then(|_| ctx.forge.close_issue(*number));
            if let Err(e) = r {
                failures.push(format!("{id} (#{number}): {e}"));
            }
        }
        for b in &p.blocked {
            let r = set_status(ctx, b.issue, TaskStatus::Blocked).and_then(|_| {
                ctx.forge
                    .comment(b.issue, &blocked_comment(ctx, b, &p.branch))
                    .map(|_| ())
            });
            if let Err(e) = r {
                failures.push(format!("{} (#{}): {e}", b.id, b.issue));
            }
        }
    }
    if !failures.is_empty() {
        let pushed = if report.pushed.is_empty() {
            "nothing".to_string()
        } else {
            report.pushed.join(", ")
        };
        return Err(Error::Other(format!(
            "pushed {pushed} but couldn't update these issues: {}. Run `breaker merge` again to finish.",
            failures.join("; ")
        )));
    }
    Ok(report)
}

pub fn merge_phase(ctx: &Ctx, phase: PhaseId, dry_run: bool) -> Result<MergeReport> {
    let mut report = MergeReport {
        dry_run,
        ..MergeReport::default()
    };
    if !dry_run && !ctx.forge.can_write() {
        return Err(read_only_error());
    }

    // Every open task of the phase must be merged. A closed, unmerged issue was dropped by
    // a person and doesn't hold the phase back.
    let mut unmerged = Vec::new();
    for issue in ctx.forge.list_issues(LABEL_TASK)? {
        let Some(IssueKey::Task(id)) = parse_issue_title(&issue.title) else {
            continue;
        };
        let status = TaskStatus::from_labels(&issue.labels);
        if id.phase == phase
            && issue.state == IssueState::Open
            && status != Some(TaskStatus::Merged)
        {
            let label = status
                .map(|s| s.label().trim_start_matches("breaker:"))
                .unwrap_or("no status");
            unmerged.push((issue.number, format!("{id} (#{}, {label})", issue.number)));
        }
    }
    if !unmerged.is_empty() {
        unmerged.sort();
        let list: Vec<String> = unmerged.into_iter().map(|(_, s)| s).collect();
        return Err(Error::Conflict(format!(
            "phase {phase} has unmerged tasks: {}. Land them with `breaker merge` first.",
            list.join(", ")
        )));
    }
    let tracking = ctx
        .forge
        .list_issues(LABEL_PHASE)?
        .into_iter()
        .find(|i| parse_issue_title(&i.title) == Some(IssueKey::Phase(phase)));

    let scratch = Scratch::open(ctx)?;
    let heads = ls_remote_heads(&ctx.git)?;
    let branch = phase_branch_on_origin(&heads, phase)?;
    let base = ctx.config.base_branch.clone();
    if !heads.contains_key(&base) {
        return Err(Error::NotFound(format!(
            "base branch {base} not found on origin"
        )));
    }
    scratch.fetch(&[branch.clone(), base.clone()])?;
    let phase_sha = scratch.fetched(&branch)?;
    let base_sha = scratch.fetched(&base)?;

    // Already merged (e.g. a re-run after closing the issues failed): nothing to push.
    let mut update = None;
    if !ctx
        .git
        .ok(&["merge-base", "--is-ancestor", &phase_sha, &base_sha])
    {
        let wt = scratch.worktree(&base_sha)?;
        let msg = commit::phase_merge_message(&branch);
        let o = wt.run_opts(
            &[
                "merge",
                "--no-ff",
                "--no-edit",
                "--no-verify",
                "-m",
                &msg,
                &phase_sha,
            ],
            None,
            &[],
        )?;
        if o.status != 0 {
            let files = conflicted_files(&wt);
            let _ = wt.run_opts(&["merge", "--abort"], None, &[]);
            if files.is_empty() {
                return Err(Error::Git {
                    args: format!("merge --no-ff {branch}"),
                    status: o.status,
                    stderr: o.stderr,
                });
            }
            return Err(Error::Conflict(format!(
                "{branch} conflicts with {base} in: {files}. Merge {base} into {branch}, resolve, push it, and run `breaker merge {phase}` again."
            )));
        }
        if let Some(cmd) = ctx.config.test_command.as_deref() {
            let (code, output) = run_tests(wt.cwd.as_path(), cmd)?;
            if code != 0 {
                return Err(Error::Other(format!(
                    "tests failed (exit {code}) after merging {branch} into {base}; nothing was pushed. Last lines:\n{}",
                    tail_lines(&output, TAIL_LINES).join("\n")
                )));
            }
        }
        update = Some(wt.run(&["rev-parse", "HEAD"])?);
        report.pushed.push(base.clone());
    }
    if dry_run {
        return Ok(report);
    }
    if let Some(tip) = update {
        push(&ctx.git, &[(base, tip)])?;
    }
    drop(scratch);

    if let Some(t) = tracking {
        if t.state == IssueState::Open {
            ctx.forge.close_issue(t.number)?;
        }
        if let Some(m) = t.milestone {
            ctx.forge.close_milestone(m)?;
        }
    }
    Ok(report)
}

// MARK: Landing one task

struct PhasePlan {
    branch: String,
    /// The phase tip on origin when fetched.
    orig: String,
    /// The phase tip in the temp worktree after the landings so far.
    tip: String,
    landed: Vec<(TaskId, u64)>,
    blocked: Vec<Blocked>,
}

struct Blocked {
    id: TaskId,
    issue: u64,
    reason: String,
    /// Test output (raw); sanitized when the comment is rendered.
    detail: Option<String>,
}

enum Outcome {
    /// The new phase tip (unchanged when the change was already there).
    Landed(String),
    Blocked {
        reason: String,
        detail: Option<String>,
    },
}

fn blocked(reason: impl Into<String>) -> Outcome {
    Outcome::Blocked {
        reason: reason.into(),
        detail: None,
    }
}

/// Lands `task_sha` on `plan.tip` in the worktree `wt` (whose HEAD is `plan.tip`). `Err`
/// only for environment failures (git itself broken), which abort the run before any push.
fn try_land(
    wt: &Git,
    plan: &PhasePlan,
    id: TaskId,
    task_sha: Option<&str>,
    test_command: Option<&str>,
) -> Result<Outcome> {
    let (phase_branch, tip) = (plan.branch.as_str(), plan.tip.as_str());
    let tb = task_branch(id);
    let Some(task_sha) = task_sha else {
        return Ok(blocked(format!("{tb} is not on origin")));
    };
    let one_commit = || {
        blocked(format!(
            "task branch must be one commit on top of {phase_branch} (squash it with `breaker ready`)"
        ))
    };
    // Exactly one parent, which is on the phase branch, and the commit itself is not.
    let parents = wt.run(&["rev-list", "--parents", "-n", "1", task_sha])?;
    let parents: Vec<&str> = parents.split_whitespace().skip(1).collect();
    let [parent] = parents.as_slice() else {
        return Ok(one_commit());
    };
    if !wt.ok(&["merge-base", "--is-ancestor", parent, &plan.orig])
        || wt.ok(&["merge-base", "--is-ancestor", task_sha, &plan.orig])
    {
        return Ok(one_commit());
    }
    // The commit's message is the changelog entry: it must follow the commit rules and name
    // this task (`breaker ready` writes such a message; a hand-made commit may not).
    let msg = wt.run(&["log", "-1", "--format=%B", task_sha])?;
    let mut problems = commit::lint(&msg);
    let trailer = format!("{}: {id}", commit::TRAILER);
    if !msg.lines().any(|l| l.trim_end() == trailer) {
        problems.push(commit::Problem {
            rule: "task-trailer",
            message: format!("the commit has no `{trailer}` trailer"),
        });
    }
    if !problems.is_empty() {
        return Ok(blocked(format!(
            "{tb}'s commit message breaks the commit rules ({}); run `breaker ready` again to rewrite it",
            problems.iter().map(|p| p.rule).collect::<Vec<_>>().join(", ")
        )));
    }
    // A commit that changes nothing has nothing to land; a person should look at it.
    let tree = |rev: &str| wt.run(&["rev-parse", &format!("{rev}^{{tree}}")]);
    if tree(task_sha)? == tree(parent)? {
        return Ok(blocked(format!(
            "{tb} is an empty commit: it changes nothing on {phase_branch}"
        )));
    }
    // Already on the phase branch (same patch id), e.g. a re-run after labels failed.
    let cherry = wt.run(&["cherry", tip, task_sha, parent])?;
    if cherry.lines().any(|l| l.starts_with('-')) {
        return Ok(Outcome::Landed(tip.to_string()));
    }

    let o = wt.run_opts(&["cherry-pick", "--no-edit", task_sha], None, &[])?;
    if o.status != 0 {
        let files = conflicted_files(wt);
        // No conflict and nothing staged: the change is already on the tip under another
        // patch id (e.g. another task made the same edit). Like the `git cherry` case above,
        // it counts as landed with no new commit.
        let empty = files.is_empty() && wt.ok(&["diff", "--quiet", "--cached", "HEAD"]);
        let _ = wt.run_opts(&["cherry-pick", "--abort"], None, &[]);
        if empty {
            // `--abort` of an empty pick is not guaranteed to reset everything; make sure.
            wt.run(&["reset", "-q", "--hard", tip])?;
            return Ok(Outcome::Landed(tip.to_string()));
        }
        if files.is_empty() {
            return Err(Error::Git {
                args: format!("cherry-pick {tb}"),
                status: o.status,
                stderr: o.stderr,
            });
        }
        return Ok(blocked(format!(
            "conflicts with {phase_branch} in: {files}. Rebase {tb} onto {phase_branch}, resolve, and run `breaker ready` again"
        )));
    }
    if let Some(cmd) = test_command {
        let (code, output) = run_tests(wt.cwd.as_path(), cmd)?;
        if code != 0 {
            return Ok(Outcome::Blocked {
                reason: format!("tests failed (exit {code}) with {tb} applied on {phase_branch}"),
                detail: Some(output),
            });
        }
    }
    Ok(Outcome::Landed(wt.run(&["rev-parse", "HEAD"])?))
}

fn conflicted_files(wt: &Git) -> String {
    let files = wt
        .run(&["diff", "--name-only", "--diff-filter=U"])
        .unwrap_or_default();
    let mut v: Vec<&str> = files.lines().filter(|l| !l.is_empty()).collect();
    let more = v.len().saturating_sub(10);
    v.truncate(10);
    let mut s = v.join(", ");
    if more > 0 {
        s.push_str(&format!(" and {more} more"));
    }
    s
}

/// Runs the test command in `dir`; returns its exit code (-1 when killed by a signal) and
/// its combined output.
///
/// The command always runs under `sh -c`, on every platform (on Windows, Git for Windows'
/// `sh`), so one `test_command` in the shared `.breaker/config` means the same thing on
/// every collaborator's machine.
fn run_tests(dir: &Path, cmd: &str) -> Result<(i32, String)> {
    let sh = find_sh(dir)?;
    let mut c = Command::new(&sh);
    // Interleave stderr with stdout so the tail reads in order.
    c.arg("-c").arg(format!("exec 2>&1\n{cmd}"));
    let out = c
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| Error::Other(format!("couldn't run test_command {cmd:?}: {e}")))?;
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    Ok((out.status.code().unwrap_or(-1), text))
}

/// The POSIX shell to run `test_command` with: `sh` from PATH, or on Windows the `sh.exe`
/// that ships with Git for Windows (found from `git --exec-path`).
fn find_sh(dir: &Path) -> Result<PathBuf> {
    let exe = if cfg!(windows) { "sh.exe" } else { "sh" };
    if let Some(paths) = std::env::var_os("PATH") {
        for d in std::env::split_paths(&paths) {
            let p = d.join(exe);
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    if cfg!(windows) {
        if let Ok(exec) = Git::new(dir).run(&["--exec-path"]) {
            // e.g. C:/Program Files/Git/mingw64/libexec/git-core → C:/Program Files/Git
            let root = Path::new(exec.trim())
                .ancestors()
                .nth(3)
                .map(Path::to_path_buf);
            for rel in ["bin/sh.exe", "usr/bin/sh.exe"] {
                if let Some(p) = root.as_ref().map(|r| r.join(rel)).filter(|p| p.is_file()) {
                    return Ok(p);
                }
            }
        }
    }
    Err(Error::Other(
        "test_command needs a POSIX `sh`; on Windows install Git for Windows (it includes one)"
            .into(),
    ))
}

/// The last `n` non-empty lines of `output`, each made safe to post: neutralized, one line,
/// capped, and replaced outright when it looks like a credential.
fn tail_lines(output: &str, n: usize) -> Vec<String> {
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| {
            if sanitize::looks_like_secret(l) {
                "(line hidden: it looked like a credential)".to_string()
            } else {
                sanitize::one_line(&sanitize::neutralize(l), 200)
            }
        })
        .collect()
}

fn blocked_comment(ctx: &Ctx, b: &Blocked, phase_branch: &str) -> String {
    let reason = if sanitize::looks_like_secret(&b.reason) {
        "(reason hidden: it looked like a credential)".to_string()
    } else {
        sanitize::one_line(&sanitize::neutralize(&b.reason), 400)
    };
    let mut s = format!(
        "[{}] blocked by `breaker merge`: {reason}\n\nFix `{}` (one commit on top of `{phase_branch}`) and run `breaker ready` again.",
        ctx.agent,
        task_branch(b.id),
    );
    if let Some(out) = &b.detail {
        let tail = tail_lines(out, TAIL_LINES);
        if !tail.is_empty() {
            s.push_str("\n\nLast lines of the test output:\n\n");
            for l in tail {
                // An indented block can't be closed early by anything inside it.
                s.push_str("    ");
                s.push_str(&l);
                s.push('\n');
            }
        }
    }
    s
}

// MARK: GitHub helpers

fn read_only_error() -> Error {
    Error::Auth(
        "breaker merge needs a GitHub credential to label and close issues; run `breaker doctor` (or use --dry-run)".into(),
    )
}

/// The label set with every breaker status label replaced by `status`.
fn with_status(labels: &[String], status: TaskStatus) -> Vec<String> {
    let mut v: Vec<String> = labels
        .iter()
        .filter(|l| !TaskStatus::ALL.iter().any(|s| s.label() == l.as_str()))
        .cloned()
        .collect();
    v.push(status.label().to_string());
    v
}

fn set_status(ctx: &Ctx, issue: u64, status: TaskStatus) -> Result<()> {
    // Re-read so labels added since the listing aren't dropped.
    let current = ctx.forge.get_issue(issue)?;
    ctx.forge
        .set_labels(issue, &with_status(&current.labels, status))
}

// MARK: Git helpers

/// `branch name → sha` for every head on origin.
fn ls_remote_heads(git: &Git) -> Result<HashMap<String, String>> {
    let out = git.run(&["ls-remote", "--heads", "origin"])?;
    Ok(parse_ls_remote(&out))
}

fn parse_ls_remote(out: &str) -> HashMap<String, String> {
    out.lines()
        .filter_map(|l| {
            let (sha, r) = l.split_once('\t')?;
            Some((r.strip_prefix("refs/heads/")?.to_string(), sha.to_string()))
        })
        .collect()
}

/// The single `phase/PNN-*` branch on origin.
fn phase_branch_on_origin(heads: &HashMap<String, String>, phase: PhaseId) -> Result<String> {
    let prefix = format!("phase/{phase}-");
    let mut found: Vec<&String> = heads.keys().filter(|b| b.starts_with(&prefix)).collect();
    found.sort();
    match found.as_slice() {
        [one] => Ok((*one).clone()),
        [] => Err(Error::NotFound(format!(
            "no {prefix}* branch on origin for phase {phase}"
        ))),
        many => Err(Error::Conflict(format!(
            "several branches on origin for phase {phase}: {}; delete the stale ones",
            many.iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Plain (never forced) atomic push of `(branch, sha)` pairs with `BREAKER_MERGING=1`.
fn push(git: &Git, updates: &[(String, String)]) -> Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let specs: Vec<String> = updates
        .iter()
        .map(|(b, sha)| format!("{sha}:refs/heads/{b}"))
        .collect();
    let mut args = vec!["push", "--atomic", "--porcelain", "origin"];
    args.extend(specs.iter().map(|s| s.as_str()));
    let o = git.run_opts(&args, None, &[("BREAKER_MERGING", "1")])?;
    if o.status == 0 {
        return Ok(());
    }
    let all = format!("{}\n{}", o.stdout, o.stderr);
    if [
        "[rejected]",
        "non-fast-forward",
        "fetch first",
        "stale info",
    ]
    .iter()
    .any(|m| all.contains(m))
    {
        return Err(Error::Conflict(
            "origin moved while merging; nothing was changed. Run `breaker merge` again.".into(),
        ));
    }
    Err(Error::Git {
        args: args.join(" "),
        status: o.status,
        stderr: o.stderr,
    })
}

/// The merge's scratch space: the per-clone lock, the private fetched refs and the temp
/// worktree. Dropping it removes the worktree and the refs, on success and on error.
struct Scratch {
    git: Git,
    wt_path: PathBuf,
    _lock: StoreLock,
}

impl Scratch {
    fn open(ctx: &Ctx) -> Result<Scratch> {
        // A lock's file descriptor can be shared for a moment with a child that another
        // thread is forking, so give a just-released lock a moment before calling it held.
        let mut tries = 0;
        let lock = loop {
            match ctx.store.try_lock("merge")? {
                Some(l) => break l,
                None if tries < 40 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                None => {
                    return Err(Error::Conflict(
                        "another `breaker merge` is running in this clone".into(),
                    ))
                }
            }
        };
        let dir = ctx.git.common_dir()?.join("breaker");
        std::fs::create_dir_all(&dir)?;
        let s = Scratch {
            git: ctx.git.clone(),
            wt_path: dir.join("merge-wt"),
            _lock: lock,
        };
        // We hold the lock, so anything left behind is from a crashed run.
        s.cleanup();
        Ok(s)
    }

    fn scratch_ref(branch: &str) -> String {
        format!("{SCRATCH_REFS}{branch}")
    }

    /// Fetches origin's `branches` into the private namespace (no other ref moves).
    fn fetch(&self, branches: &[String]) -> Result<()> {
        let specs: Vec<String> = branches
            .iter()
            .map(|b| format!("+refs/heads/{b}:{}", Self::scratch_ref(b)))
            .collect();
        let mut args = vec![
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--refmap=",
            "origin",
        ];
        args.extend(specs.iter().map(|s| s.as_str()));
        self.git.run(&args)?;
        Ok(())
    }

    fn fetched(&self, branch: &str) -> Result<String> {
        self.git
            .rev_parse(&Self::scratch_ref(branch))
            .ok_or_else(|| Error::NotFound(format!("{branch} was not fetched from origin")))
    }

    /// Adds the detached temp worktree at `sha` and returns a Git rooted in it.
    fn worktree(&self, sha: &str) -> Result<Git> {
        let path = self.wt_path.to_string_lossy().into_owned();
        self.git
            .run(&["worktree", "add", "--quiet", "--detach", &path, sha])?;
        Ok(Git::new(&self.wt_path))
    }

    fn cleanup(&self) {
        let path = self.wt_path.to_string_lossy().into_owned();
        let _ = self
            .git
            .run_opts(&["worktree", "remove", "--force", &path], None, &[]);
        if self.wt_path.exists() {
            let _ = std::fs::remove_dir_all(&self.wt_path);
        }
        let _ = self.git.run_opts(&["worktree", "prune"], None, &[]);
        if let Ok(refs) = self
            .git
            .run(&["for-each-ref", "--format=%(refname)", SCRATCH_REFS])
        {
            let input: String = refs
                .lines()
                .filter(|r| r.starts_with(SCRATCH_REFS))
                .map(|r| format!("delete {r}\n"))
                .collect();
            if !input.is_empty() {
                let _ = self
                    .git
                    .run_opts(&["update-ref", "--stdin"], Some(&input), &[]);
            }
        }
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        self.cleanup();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::forge::{FakeForge, Forge};
    use crate::git::testing::{run, Sandbox};
    use crate::model::{Comment, LABEL_BREAKER};
    use crate::store::Store;
    use std::sync::Arc;

    /// Lets a test keep a handle on the FakeForge that the Ctx owns.
    struct Shared(Arc<FakeForge>);

    impl Forge for Shared {
        fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
            self.0.list_issues(label)
        }
        fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
            self.0.list_comments(issue)
        }
        fn get_issue(&self, issue: u64) -> Result<Issue> {
            self.0.get_issue(issue)
        }
        fn create_issue(
            &self,
            title: &str,
            body: &str,
            labels: &[String],
            milestone: Option<u64>,
        ) -> Result<Issue> {
            self.0.create_issue(title, body, labels, milestone)
        }
        fn comment(&self, issue: u64, body: &str) -> Result<Comment> {
            self.0.comment(issue, body)
        }
        fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()> {
            self.0.set_labels(issue, labels)
        }
        fn close_issue(&self, issue: u64) -> Result<()> {
            self.0.close_issue(issue)
        }
        fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<()> {
            self.0.ensure_label(name, color, description)
        }
        fn create_milestone(&self, title: &str) -> Result<u64> {
            self.0.create_milestone(title)
        }
        fn close_milestone(&self, number: u64) -> Result<()> {
            self.0.close_milestone(number)
        }
        fn login(&self) -> Option<String> {
            self.0.login()
        }
    }

    const PHASE: &str = "phase/P01-auth";

    struct World {
        sb: Sandbox,
        origin: PathBuf,
        /// The clone the merge runs from.
        repo: Git,
        /// Another clone, standing in for the agents' pushes.
        agent: Git,
        forge: Arc<FakeForge>,
        phase_issue: u64,
        milestone: u64,
    }

    fn p1() -> PhaseId {
        PhaseId(1)
    }
    fn t(n: u8) -> TaskId {
        TaskId {
            phase: p1(),
            task: n,
        }
    }

    impl World {
        fn new() -> World {
            World::with_forge(FakeForge::new("arnav"))
        }

        fn with_forge(forge: FakeForge) -> World {
            let sb = Sandbox::new();
            let origin = sb.origin();
            let repo = sb.clone(&origin, "repo");
            let agent = sb.clone(&origin, "agent");
            run(&agent.cwd, &["checkout", "-q", "-b", PHASE]);
            std::fs::write(agent.cwd.join("shared.txt"), "base\n").unwrap();
            run(&agent.cwd, &["add", "."]);
            run(&agent.cwd, &["commit", "-q", "-m", "Plan phase P01: Auth"]);
            run(&agent.cwd, &["push", "-q", "origin", PHASE]);
            let forge = Arc::new(forge);
            // Read-only fakes can't create; build fixtures through a writable twin first.
            let (phase_issue, milestone) = if forge.can_write() {
                let m = forge.create_milestone("P01 Auth").unwrap();
                let i = forge
                    .create_issue(
                        "[P01] Auth",
                        "",
                        &[LABEL_BREAKER.into(), LABEL_PHASE.into()],
                        Some(m),
                    )
                    .unwrap();
                (i.number, m)
            } else {
                (0, 0)
            };
            World {
                sb,
                origin,
                repo,
                agent,
                forge,
                phase_issue,
                milestone,
            }
        }

        fn ctx(&self, test_command: Option<&str>) -> Ctx {
            let store_dir = self.repo.common_dir().unwrap().join("breaker");
            std::fs::create_dir_all(&store_dir).unwrap();
            Ctx {
                repo_root: self.repo.cwd.clone(),
                git: self.repo.clone(),
                forge: Box::new(Shared(self.forge.clone())),
                store: Store { dir: store_dir },
                config: Config {
                    test_command: test_command.map(str::to_string),
                    ..Config::default()
                },
                agent: "arnav/merger".parse().unwrap(),
            }
        }

        /// Pushes `task/<id>` with one commit per `(file, content)` on top of the phase tip.
        fn task_branch(&self, id: TaskId, commits: &[(&str, &str)]) {
            let a = &self.agent.cwd;
            let tb = task_branch(id);
            run(a, &["fetch", "-q", "origin"]);
            run(
                a,
                &["checkout", "-q", "-B", &tb, &format!("origin/{PHASE}")],
            );
            for (i, (file, content)) in commits.iter().enumerate() {
                std::fs::write(a.join(file), content).unwrap();
                run(a, &["add", "."]);
                run(
                    a,
                    &[
                        "commit",
                        "-q",
                        "-m",
                        &format!("Add part {i} ({id}, #1)\n\nDid part {i}.\n\nBreaker-Task: {id}"),
                    ],
                );
            }
            run(a, &["push", "-q", "-f", "origin", &tb]);
        }

        fn task_issue(&self, id: TaskId, status: TaskStatus) -> u64 {
            self.forge
                .create_issue(
                    &format!("[{id}] Task {id}"),
                    "",
                    &[
                        LABEL_BREAKER.into(),
                        LABEL_TASK.into(),
                        "area:x".into(),
                        status.label().into(),
                    ],
                    Some(self.milestone),
                )
                .unwrap()
                .number
        }

        fn origin_git(&self) -> Git {
            Git::new(&self.origin)
        }
        fn origin_sha(&self, branch: &str) -> String {
            self.origin_git().rev_parse(branch).unwrap()
        }
        fn subjects(&self, range: &str) -> Vec<String> {
            self.origin_git()
                .run(&["log", "--reverse", "--format=%s", range])
                .unwrap()
                .lines()
                .map(str::to_string)
                .collect()
        }
        fn issue(&self, n: u64) -> Issue {
            self.forge.get_issue(n).unwrap()
        }
        fn status(&self, n: u64) -> Option<TaskStatus> {
            TaskStatus::from_labels(&self.issue(n).labels)
        }
        fn comments(&self, n: u64) -> Vec<Comment> {
            self.forge.list_comments(n).unwrap()
        }
        fn refs(&self, g: &Git) -> String {
            g.run(&["for-each-ref", "--format=%(refname) %(objectname)"])
                .unwrap()
        }
        fn assert_scratch_gone(&self) {
            let common = self.repo.common_dir().unwrap();
            assert!(!common.join("breaker/merge-wt").exists());
            let wts = self.repo.run(&["worktree", "list", "--porcelain"]).unwrap();
            assert_eq!(wts.matches("worktree ").count(), 1, "{wts}");
            assert_eq!(self.repo.run(&["for-each-ref", SCRATCH_REFS]).unwrap(), "");
        }
    }

    #[test]
    fn ready_tasks_land_in_issue_order_as_one_commit_each() {
        let w = World::new();
        let before = w.origin_sha(PHASE);
        // T02's issue is older, so it goes first even though its task number is higher.
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        w.task_branch(t(1), &[("one.txt", "1\n")]);
        w.task_branch(t(2), &[("two.txt", "2\n")]);

        let r = merge_ready(&w.ctx(Some("test -f shared.txt")), false).unwrap();
        assert_eq!(r.landed, vec![t(2), t(1)]);
        assert!(r.blocked.is_empty());
        assert_eq!(r.pushed, vec![PHASE.to_string()]);
        assert!(!r.dry_run);

        assert_eq!(
            w.subjects(&format!("{before}..{PHASE}")),
            vec!["Add part 0 (P01-T02, #1)", "Add part 0 (P01-T01, #1)"]
        );
        // Linear: no merge commits on the phase branch.
        let merges = w
            .origin_git()
            .run(&["rev-list", "--merges", &format!("{before}..{PHASE}")])
            .unwrap();
        assert_eq!(merges, "");
        for i in [i1, i2] {
            assert_eq!(w.status(i), Some(TaskStatus::Merged));
            assert_eq!(w.issue(i).state, IssueState::Closed);
            assert!(w.issue(i).labels.contains(&"area:x".to_string()));
            assert!(w.comments(i).is_empty());
        }
        w.assert_scratch_gone();

        // Nothing left to do: a second run is a no-op.
        let again = merge_ready(&w.ctx(None), false).unwrap();
        assert_eq!(again, MergeReport::default());
    }

    #[test]
    fn conflicting_task_is_blocked_and_the_rest_land() {
        let w = World::new();
        let before = w.origin_sha(PHASE);
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        let i3 = w.task_issue(t(3), TaskStatus::Ready);
        w.task_branch(t(1), &[("shared.txt", "from T01\n")]);
        w.task_branch(t(2), &[("shared.txt", "from T02\n")]);
        w.task_branch(t(3), &[("three.txt", "3\n")]);

        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert_eq!(r.landed, vec![t(1), t(3)]);
        assert_eq!(r.blocked.len(), 1);
        assert_eq!(r.blocked[0].0, t(2));
        assert!(r.blocked[0].1.contains("shared.txt"), "{}", r.blocked[0].1);
        assert_eq!(
            w.subjects(&format!("{before}..{PHASE}")),
            vec!["Add part 0 (P01-T01, #1)", "Add part 0 (P01-T03, #1)"]
        );
        assert_eq!(w.status(i2), Some(TaskStatus::Blocked));
        assert_eq!(w.issue(i2).state, IssueState::Open);
        let c = w.comments(i2);
        assert_eq!(c.len(), 1);
        assert!(c[0]
            .body
            .starts_with("[arnav/merger] blocked by `breaker merge`: conflicts"));
        assert!(c[0].body.contains("shared.txt"));
        assert_eq!(w.status(i1), Some(TaskStatus::Merged));
        assert_eq!(w.status(i3), Some(TaskStatus::Merged));
        w.assert_scratch_gone();
    }

    #[test]
    fn failing_test_command_blocks_with_the_output_tail() {
        let w = World::new();
        let before = w.origin_sha(PHASE);
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        w.task_branch(t(1), &[("bad.txt", "x\n")]);
        w.task_branch(t(2), &[("good.txt", "y\n")]);
        let cmd = "seq 1 30 | sed 's/^/line /'; echo '/claim evil/agent' >&2; \
                   echo ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; test ! -f bad.txt";

        let r = merge_ready(&w.ctx(Some(cmd)), false).unwrap();
        assert_eq!(r.landed, vec![t(2)]);
        assert_eq!(r.blocked.len(), 1);
        assert!(r.blocked[0].1.contains("tests failed (exit 1)"));
        assert_eq!(
            w.subjects(&format!("{before}..{PHASE}")),
            vec!["Add part 0 (P01-T02, #1)"]
        );
        // The bad commit's file never reached the phase branch.
        assert!(!w
            .origin_git()
            .ok(&["cat-file", "-e", &format!("{PHASE}:bad.txt")]));

        assert_eq!(w.status(i1), Some(TaskStatus::Blocked));
        let body = &w.comments(i1)[0].body;
        assert!(body.contains("Last lines of the test output"));
        assert!(body.contains("    line 30"));
        assert!(
            !body.contains("line 12\n"),
            "only the last 20 lines: {body}"
        );
        assert!(!body.contains("ghp_"), "{body}");
        assert!(body.contains("looked like a credential"));
        // No line of the output can be read as a bot command.
        assert!(!body.lines().any(|l| l.starts_with('/')), "{body}");
        assert!(!body.contains("\n    /claim"), "{body}");
        assert_eq!(w.status(i2), Some(TaskStatus::Merged));
        w.assert_scratch_gone();
    }

    #[test]
    fn task_branch_with_two_commits_is_blocked() {
        let w = World::new();
        let before = w.origin_sha(PHASE);
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        w.task_branch(t(1), &[("a.txt", "a\n"), ("b.txt", "b\n")]);

        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert!(r.landed.is_empty());
        assert!(r.pushed.is_empty());
        assert_eq!(r.blocked.len(), 1);
        assert!(r.blocked[0].1.contains("must be one commit"));
        assert_eq!(w.origin_sha(PHASE), before);
        assert_eq!(w.status(i1), Some(TaskStatus::Blocked));
        assert_eq!(w.comments(i1).len(), 1);
    }

    /// Pushes `task/<id>` as ONE commit writing every `(file, content)` (none: an empty
    /// commit) on top of the phase tip.
    fn one_commit_task(w: &World, id: TaskId, files: &[(&str, &str)]) {
        let a = &w.agent.cwd;
        let tb = task_branch(id);
        run(a, &["fetch", "-q", "origin"]);
        run(
            a,
            &["checkout", "-q", "-B", &tb, &format!("origin/{PHASE}")],
        );
        for (file, content) in files {
            std::fs::write(a.join(file), content).unwrap();
        }
        run(a, &["add", "."]);
        run(
            a,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                &format!("Add part 0 ({id}, #1)\n\nDid part 0.\n\nBreaker-Task: {id}"),
            ],
        );
        run(a, &["push", "-q", "-f", "origin", &tb]);
    }

    #[test]
    fn task_whose_change_is_already_on_the_tip_counts_as_landed_and_the_rest_land() {
        // Regression: an empty cherry-pick (same change, different patch id) used to abort
        // the whole run with Error::Git before the push.
        let w = World::new();
        let before = w.origin_sha(PHASE);
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        let i3 = w.task_issue(t(3), TaskStatus::Ready);
        one_commit_task(&w, t(1), &[("shared.txt", "x\n"), ("a.txt", "a\n")]);
        one_commit_task(&w, t(2), &[("shared.txt", "x\n")]);
        one_commit_task(&w, t(3), &[("three.txt", "3\n")]);

        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert_eq!(r.landed, vec![t(1), t(2), t(3)]);
        assert!(r.blocked.is_empty(), "{:?}", r.blocked);
        assert_eq!(
            w.subjects(&format!("{before}..{PHASE}")),
            vec!["Add part 0 (P01-T01, #1)", "Add part 0 (P01-T03, #1)"]
        );
        for i in [i1, i2, i3] {
            assert_eq!(w.status(i), Some(TaskStatus::Merged));
            assert_eq!(w.issue(i).state, IssueState::Closed);
        }
        w.assert_scratch_gone();
    }

    #[test]
    fn task_commit_breaking_the_message_rules_is_blocked_and_the_rest_land() {
        let w = World::new();
        let before = w.origin_sha(PHASE);
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        let i3 = w.task_issue(t(3), TaskStatus::Ready);
        // Hand-made commits: one in the wrong mood with no task suffix, one naming another task.
        let a = &w.agent.cwd;
        for (id, msg) in [
            (t(1), "fixed stuff\n\nBreaker-Task: P01-T01".to_string()),
            (
                t(2),
                "Add two (P01-T03, #1)\n\nDid it.\n\nBreaker-Task: P01-T03".to_string(),
            ),
        ] {
            let tb = task_branch(id);
            run(a, &["fetch", "-q", "origin"]);
            run(
                a,
                &["checkout", "-q", "-B", &tb, &format!("origin/{PHASE}")],
            );
            std::fs::write(a.join(format!("{id}.txt")), "x\n").unwrap();
            run(a, &["add", "."]);
            run(a, &["commit", "-q", "-m", &msg]);
            run(a, &["push", "-q", "-f", "origin", &tb]);
        }
        one_commit_task(&w, t(3), &[("three.txt", "3\n")]);

        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert_eq!(r.landed, vec![t(3)]);
        let blocked: Vec<_> = r
            .blocked
            .iter()
            .map(|(id, why)| (*id, why.clone()))
            .collect();
        assert_eq!(blocked.len(), 2, "{blocked:?}");
        assert!(
            blocked[0].1.contains("subject-imperative"),
            "{}",
            blocked[0].1
        );
        assert!(blocked[0].1.contains("task-suffix"), "{}", blocked[0].1);
        assert!(blocked[1].1.contains("task-trailer"), "{}", blocked[1].1);
        assert_eq!(
            w.subjects(&format!("{before}..{PHASE}")),
            vec!["Add part 0 (P01-T03, #1)"]
        );
        assert_eq!(w.status(i1), Some(TaskStatus::Blocked));
        assert_eq!(w.status(i2), Some(TaskStatus::Blocked));
        assert_eq!(w.status(i3), Some(TaskStatus::Merged));
        w.assert_scratch_gone();
    }

    #[test]
    fn empty_task_commit_is_blocked_and_the_rest_land() {
        // Regression: an empty task commit used to abort the whole run with Error::Git.
        let w = World::new();
        let before = w.origin_sha(PHASE);
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i3 = w.task_issue(t(3), TaskStatus::Ready);
        one_commit_task(&w, t(1), &[]);
        one_commit_task(&w, t(3), &[("three.txt", "3\n")]);

        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert_eq!(r.landed, vec![t(3)]);
        assert_eq!(r.blocked.len(), 1);
        assert_eq!(r.blocked[0].0, t(1));
        assert!(
            r.blocked[0].1.contains("empty commit"),
            "{}",
            r.blocked[0].1
        );
        assert_eq!(
            w.subjects(&format!("{before}..{PHASE}")),
            vec!["Add part 0 (P01-T03, #1)"]
        );
        assert_eq!(w.status(i1), Some(TaskStatus::Blocked));
        assert_eq!(w.issue(i1).state, IssueState::Open);
        assert_eq!(w.comments(i1).len(), 1);
        assert_eq!(w.status(i3), Some(TaskStatus::Merged));
        w.assert_scratch_gone();
    }

    #[test]
    fn missing_task_branch_and_empty_task_branch_are_blocked() {
        let w = World::new();
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        // T02's branch is the phase tip itself: no commit of its own.
        w.task_branch(t(2), &[]);
        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert!(r.landed.is_empty());
        assert!(r.blocked[0].1.contains("not on origin"));
        assert!(r.blocked[1].1.contains("must be one commit"));
        assert_eq!(w.status(i1), Some(TaskStatus::Blocked));
        assert_eq!(w.status(i2), Some(TaskStatus::Blocked));
    }

    #[test]
    fn only_open_ready_tasks_are_considered() {
        let w = World::new();
        let before = w.origin_sha(PHASE);
        let claimed = w.task_issue(t(1), TaskStatus::Claimed);
        w.task_branch(t(1), &[("one.txt", "1\n")]);
        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert_eq!(r, MergeReport::default());
        assert_eq!(w.origin_sha(PHASE), before);
        assert_eq!(w.status(claimed), Some(TaskStatus::Claimed));
    }

    #[test]
    fn dry_run_changes_nothing() {
        let w = World::new();
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        let i3 = w.task_issue(t(3), TaskStatus::Ready);
        w.task_branch(t(1), &[("shared.txt", "from T01\n")]);
        w.task_branch(t(2), &[("shared.txt", "from T02\n")]);
        w.task_branch(t(3), &[("three.txt", "3\n")]);
        let snapshot = || {
            (
                w.refs(&w.origin_git()),
                w.refs(&w.repo),
                [i1, i2, i3].map(|i| (w.issue(i), w.comments(i))),
            )
        };
        let before = snapshot();

        let r = merge_ready(&w.ctx(None), true).unwrap();
        assert!(r.dry_run);
        assert_eq!(r.landed, vec![t(1), t(3)]);
        assert_eq!(r.blocked.len(), 1);
        assert_eq!(r.blocked[0].0, t(2));
        assert_eq!(r.pushed, vec![PHASE.to_string()]);
        assert_eq!(snapshot(), before);
        w.assert_scratch_gone();

        let r = merge_phase(&w.ctx(None), p1(), true);
        assert!(matches!(r, Err(Error::Conflict(_))));
        assert_eq!(snapshot(), before);
    }

    #[test]
    fn dry_run_works_read_only_and_real_runs_need_a_credential() {
        let w = World::with_forge(FakeForge::read_only());
        let ctx = w.ctx(None);
        assert!(matches!(merge_ready(&ctx, false), Err(Error::Auth(_))));
        assert!(matches!(
            merge_phase(&ctx, p1(), false),
            Err(Error::Auth(_))
        ));
        assert_eq!(merge_ready(&ctx, true).unwrap().landed, vec![]);
    }

    #[test]
    fn merge_phase_refuses_unmerged_tasks_then_merges_and_closes() {
        let w = World::new();
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Claimed);
        // A dropped task (closed without merging) doesn't hold the phase back.
        let dropped = w.task_issue(t(3), TaskStatus::Open);
        w.forge.close_issue(dropped).unwrap();
        w.task_branch(t(1), &[("one.txt", "1\n")]);

        let err = merge_phase(&w.ctx(None), p1(), false).unwrap_err();
        let msg = err.to_string();
        assert!(matches!(err, Error::Conflict(_)));
        assert!(msg.contains(&format!("P01-T01 (#{i1}, ready)")), "{msg}");
        assert!(msg.contains(&format!("P01-T02 (#{i2}, claimed)")), "{msg}");
        assert!(!msg.contains("P01-T03"), "{msg}");

        merge_ready(&w.ctx(None), false).unwrap();
        w.forge
            .set_labels(i2, &with_status(&w.issue(i2).labels, TaskStatus::Merged))
            .unwrap();
        let main_before = w.origin_sha("main");

        let r = merge_phase(&w.ctx(Some("test -f one.txt")), p1(), false).unwrap();
        assert_eq!(r.pushed, vec!["main".to_string()]);
        let o = w.origin_git();
        assert_eq!(
            o.run(&["log", "-1", "--format=%s", "main"]).unwrap(),
            format!("Merge branch '{PHASE}'")
        );
        let parents = o
            .run(&["rev-list", "--parents", "-n", "1", "main"])
            .unwrap();
        let parents: Vec<&str> = parents.split_whitespace().skip(1).collect();
        assert_eq!(
            parents,
            vec![main_before.as_str(), w.origin_sha(PHASE).as_str()]
        );
        assert_eq!(w.issue(w.phase_issue).state, IssueState::Closed);
        assert!(w
            .forge
            .milestones()
            .iter()
            .any(|m| m.0 == w.milestone && !m.2));
        w.assert_scratch_gone();

        // Re-running after it landed changes nothing on origin.
        let r = merge_phase(&w.ctx(None), p1(), false).unwrap();
        assert!(r.pushed.is_empty());
        assert_eq!(
            o.run(&["log", "-1", "--format=%s", "main"]).unwrap(),
            format!("Merge branch '{PHASE}'")
        );
    }

    #[test]
    fn merge_phase_failing_tests_push_nothing() {
        let w = World::new();
        let main_before = w.origin_sha("main");
        let err = merge_phase(&w.ctx(Some("echo nope; exit 3")), p1(), false).unwrap_err();
        assert!(err.to_string().contains("exit 3"), "{err}");
        assert!(err.to_string().contains("nope"), "{err}");
        assert_eq!(w.origin_sha("main"), main_before);
        assert_eq!(w.issue(w.phase_issue).state, IssueState::Open);
        w.assert_scratch_gone();
    }

    #[test]
    fn origin_moving_before_the_push_is_a_conflict_and_nothing_is_half_applied() {
        let w = World::new();
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        let i2 = w.task_issue(t(2), TaskStatus::Ready);
        w.task_branch(t(1), &[("one.txt", "1\n")]);
        w.task_branch(t(2), &[("two.txt", "2\n")]);
        let labels_before = [w.issue(i1).labels, w.issue(i2).labels];

        // Someone else pushes to the phase branch while the tests run (only once).
        let mover = w.sb.clone(&w.origin, "mover");
        run(&mover.cwd, &["checkout", "-q", PHASE]);
        let flag = w.sb.path("moved");
        let cmd = format!(
            "if [ ! -e '{flag}' ]; then touch '{flag}' && cd '{dir}' && echo m > moved.txt && \
             git add . && git -c user.name=m -c user.email=m@x commit -q -m Moved && \
             git push -q origin {PHASE}; fi",
            flag = flag.display(),
            dir = mover.cwd.display(),
        );
        let ctx = w.ctx(Some(&cmd));
        let moved_sha_before = w.origin_sha(PHASE);

        let err = merge_ready(&ctx, false).unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err}");
        assert!(err.to_string().contains("origin moved"));
        let tip = w.origin_sha(PHASE);
        assert_ne!(tip, moved_sha_before);
        assert_eq!(
            w.subjects(&format!("{moved_sha_before}..{PHASE}")),
            vec!["Moved"]
        );
        assert_eq!([w.issue(i1).labels, w.issue(i2).labels], labels_before);
        assert!(w.comments(i1).is_empty() && w.comments(i2).is_empty());
        w.assert_scratch_gone();

        // Running again lands on top of the moved branch.
        let r = merge_ready(&ctx, false).unwrap();
        assert_eq!(r.landed, vec![t(1), t(2)]);
        assert_eq!(
            w.subjects(&format!("{tip}..{PHASE}")),
            vec!["Add part 0 (P01-T01, #1)", "Add part 0 (P01-T02, #1)"]
        );
    }

    #[test]
    fn github_write_failures_after_the_push_are_reported_and_a_rerun_finishes() {
        let w = World::new();
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        w.task_branch(t(1), &[("one.txt", "1\n")]);
        let ctx = w.ctx(None);
        // merge_ready writes nothing to GitHub before it pushes, so failing every write
        // from the start is the same as GitHub failing right after the push.
        w.forge.fail_writes(Some(502));
        let err = merge_ready(&ctx, false).unwrap_err();
        assert!(
            err.to_string().contains("Run `breaker merge` again"),
            "{err}"
        );
        assert!(err.to_string().contains(PHASE), "{err}");
        let tip = w.origin_sha(PHASE);
        assert_eq!(
            w.subjects(&format!("{PHASE}~1..{PHASE}")),
            vec!["Add part 0 (P01-T01, #1)"]
        );
        assert_eq!(w.status(i1), Some(TaskStatus::Ready));

        // The change is already on the phase branch: it counts as landed, no new commit.
        w.forge.fail_writes(None);
        let r = merge_ready(&ctx, false).unwrap();
        assert_eq!(r.landed, vec![t(1)]);
        assert!(r.pushed.is_empty());
        assert_eq!(w.origin_sha(PHASE), tip);
        assert_eq!(w.status(i1), Some(TaskStatus::Merged));
        assert_eq!(w.issue(i1).state, IssueState::Closed);
    }

    #[test]
    fn stale_scratch_from_a_crash_is_cleaned_up() {
        let w = World::new();
        w.task_issue(t(1), TaskStatus::Ready);
        w.task_branch(t(1), &[("one.txt", "1\n")]);
        let common = w.repo.common_dir().unwrap();
        let wt = common.join("breaker/merge-wt");
        std::fs::create_dir_all(common.join("breaker")).unwrap();
        run(
            &w.repo.cwd,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                wt.to_str().unwrap(),
                "main",
            ],
        );
        run(
            &w.repo.cwd,
            &["update-ref", "refs/breaker/merge/junk", "main"],
        );
        let r = merge_ready(&w.ctx(None), false).unwrap();
        assert_eq!(r.landed, vec![t(1)]);
        w.assert_scratch_gone();
    }

    #[test]
    fn concurrent_merge_in_the_same_clone_is_refused() {
        let w = World::new();
        w.task_issue(t(1), TaskStatus::Ready);
        w.task_branch(t(1), &[("one.txt", "1\n")]);
        let ctx = w.ctx(None);
        let _held = ctx.store.try_lock("merge").unwrap().unwrap();
        let err = merge_ready(&ctx, false).unwrap_err();
        assert!(matches!(err, Error::Conflict(_)), "{err}");
    }

    #[test]
    fn missing_or_ambiguous_phase_branch_is_an_error_before_any_change() {
        let w = World::new();
        let i1 = w.task_issue(t(1), TaskStatus::Ready);
        run(
            &w.agent.cwd,
            &[
                "push",
                "-q",
                "origin",
                &format!("{PHASE}:refs/heads/phase/P01-old"),
            ],
        );
        let err = merge_ready(&w.ctx(None), false).unwrap_err();
        assert!(err.to_string().contains("phase/P01-old"), "{err}");
        assert_eq!(w.status(i1), Some(TaskStatus::Ready));

        let h = parse_ls_remote("abc\trefs/heads/main\ndef\trefs/tags/v1\n");
        assert!(matches!(
            phase_branch_on_origin(&h, p1()),
            Err(Error::NotFound(_))
        ));
        assert_eq!(h.get("main").map(String::as_str), Some("abc"));
        assert_eq!(h.len(), 1);
    }

    /// The seam with workflow: a phase planned, claimed and readied through the real
    /// commands lands and merges with no hand-made fixtures.
    #[test]
    fn real_workflow_tasks_land_and_the_phase_merges() {
        use crate::plan::{self, Size};
        use crate::workflow::{claim, phase_new, plan_publish, ready, task_new, SETTLE_ENV};
        std::env::set_var(SETTLE_ENV, "0");

        let sb = Sandbox::new();
        let origin = sb.origin();
        let forge = Arc::new(FakeForge::new("arnav"));
        let ctx_at = |root: &Path, cwd: &Path, agent: &str| {
            let git = Git::new(cwd);
            Ctx {
                repo_root: root.to_path_buf(),
                store: Store::open(&git.common_dir().unwrap()).unwrap(),
                git,
                forge: Box::new(Shared(forge.clone())),
                config: Config::default(),
                agent: agent.parse().unwrap(),
            }
        };
        let planner_git = sb.clone(&origin, "planner");
        let planner = ctx_at(&planner_git.cwd, &planner_git.cwd, "arnav/planner");
        let phase = phase_new(&planner, "Auth").unwrap();
        for title in ["Login", "Logout"] {
            task_new(&planner, phase, title).unwrap();
        }
        let mut phases = plan::load(&planner.repo_root).unwrap();
        let p = phases.iter_mut().find(|p| p.doc.id == phase).unwrap();
        p.doc.goal = "Deliver auth.".into();
        p.doc.exit_criteria = vec!["tests pass".into()];
        for (doc, area) in p.tasks.iter_mut().zip(["src/login", "src/logout"]) {
            doc.goal = format!("Build {}.", doc.title);
            doc.acceptance = vec![format!("`cargo test {}` passes", doc.slug)];
            doc.areas = vec![area.to_string()];
            doc.size = Size::S;
            plan::save_task(doc).unwrap();
        }
        plan::save_phase(p).unwrap();
        plan_publish(&planner, phase).unwrap();
        let branch = p.doc.branch.clone();

        let agent_git = sb.clone(&origin, "agent");
        let agent = ctx_at(&agent_git.cwd, &agent_git.cwd, "arnav/agent-1");
        let mut issues = vec![];
        for (n, file) in [(1u8, "src/login/a.rs"), (2, "src/logout/b.rs")] {
            let id = TaskId { phase, task: n };
            let c = claim(&agent, id).unwrap();
            issues.push(c.issue);
            let path = c.worktree.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "fn x() {}\n").unwrap();
            run(&c.worktree, &["add", "."]);
            run(&c.worktree, &["commit", "-q", "-m", "wip"]);
            run(
                &c.worktree,
                &["commit", "-q", "--allow-empty", "-m", "wip 2"],
            );
            let wt = ctx_at(&agent.repo_root, &c.worktree, "arnav/agent-1");
            let phases = plan::load(&c.worktree).unwrap();
            let mut doc = plan::find_task(&phases, id).unwrap().clone();
            doc.outcome = "Built it and ran the tests.".into();
            plan::save_task(&doc).unwrap();
            assert_eq!(ready(&wt).unwrap(), id);
        }

        let merger_git = sb.clone(&origin, "merger");
        let merger = ctx_at(&merger_git.cwd, &merger_git.cwd, "arnav/merger");
        let before = Git::new(&origin).rev_parse(&branch).unwrap();
        let r = merge_ready(&merger, false).unwrap();
        assert_eq!(
            r.landed,
            vec![TaskId { phase, task: 1 }, TaskId { phase, task: 2 }]
        );
        assert!(r.blocked.is_empty(), "{:?}", r.blocked);
        let o = Git::new(&origin);
        let log = o
            .run(&[
                "log",
                "--reverse",
                "--format=%s",
                &format!("{before}..{branch}"),
            ])
            .unwrap();
        assert_eq!(log.lines().count(), 2, "{log}");
        assert!(log.lines().next().unwrap().contains("(P01-T01, #"), "{log}");
        for i in &issues {
            let issue = forge.get_issue(*i).unwrap();
            assert_eq!(
                TaskStatus::from_labels(&issue.labels),
                Some(TaskStatus::Merged)
            );
            assert_eq!(issue.state, IssueState::Closed);
        }

        let r = merge_phase(&merger, phase, false).unwrap();
        assert_eq!(r.pushed, vec!["main".to_string()]);
        assert_eq!(
            o.run(&["log", "-1", "--format=%s", "main"]).unwrap(),
            format!("Merge branch '{branch}'")
        );
        let tracking = forge
            .list_issues(LABEL_PHASE)
            .unwrap()
            .into_iter()
            .find(|i| parse_issue_title(&i.title) == Some(IssueKey::Phase(phase)))
            .unwrap();
        assert_eq!(tracking.state, IssueState::Closed);
        let m = tracking.milestone.unwrap();
        assert!(forge.milestones().iter().any(|x| x.0 == m && !x.2));
    }

    #[test]
    fn status_labels_are_replaced_and_others_kept() {
        let labels: Vec<String> = ["breaker", "breaker:ready", "breaker:claimed", "bug"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            with_status(&labels, TaskStatus::Merged),
            vec!["breaker", "bug", "breaker:merged"]
        );
    }

    #[test]
    fn tail_keeps_the_last_lines_sanitized() {
        let out: String = (1..=25).map(|i| format!("l{i}\n\n")).collect();
        let tail = tail_lines(&out, 20);
        assert_eq!(tail.len(), 20);
        assert_eq!(tail[0], "l6");
        assert_eq!(tail[19], "l25");
        assert_eq!(tail_lines("", 20), Vec::<String>::new());
        let t = tail_lines("ok\nAKIAABCDEFGHIJKLMNOP\n\u{202e}x\n", 20);
        assert_eq!(t[0], "ok");
        assert!(t[1].contains("credential"));
        assert!(!t[2].contains('\u{202e}'));
    }
}
