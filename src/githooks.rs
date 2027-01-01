//! Git hooks: the enforcement backstop for agents without a hook API (Codex) and for people.
//! OWNER: codex agent.
//!
//! `breaker join --git-hooks` (opt-in; it changes local git config) installs, for this clone:
//! - pre-commit: refuse a commit that touches paths inside another agent's claimed task
//!   `areas` (snapshot), unless `BREAKER_ALLOW=1`.
//! - pre-push: refuse pushes to the base branch or `phase/*` unless `BREAKER_MERGING=1`
//!   (set by `breaker merge`/`phase new`/`plan publish`), and any force push except to the
//!   pusher's own `task/*` branch.
//!
//! Installation must chain any existing hooks (core.hooksPath or .git/hooks/*): our hook
//! runs first, then the previous one with the same args/stdin. Uninstall restores the
//! previous configuration exactly. Hooks call `.breaker/bin/breaker githook <name> ...`.
//! Both checks fail open on internal errors (exit 0) but fail closed on a real violation.
//!
//! Layout (all in the git common dir, so every worktree of the clone shares it):
//! - `breaker/githooks/` becomes the local `core.hooksPath`. It holds our `pre-commit` and
//!   `pre-push` (assets/githooks/*), a passthrough for every other hook that existed in the
//!   previous hooks dir, and `chain`: the previous hooks dir, which every script runs next.
//! - `breaker/githooks.json` records the previous *local* `core.hooksPath` (or its absence).
//!   It is written before the config changes, so uninstall can always put it back.
//! - The scripts treat only exit status [`VIOLATION_EXIT`] from breaker as a block; any other
//!   status (missing launcher, failed download, crash) lets the previous hook decide.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::git::Git;
use crate::model::{AgentId, TaskId, TaskStatus};
use crate::store::Snapshot;

/// Exit status of `breaker githook <name>` that means "violation: block". The hook scripts
/// block on exactly this status and fail open on every other non-zero status.
pub const VIOLATION_EXIT: i32 = 3;

const PRE_COMMIT_SCRIPT: &str = include_str!("../assets/githooks/pre-commit");
const PRE_PUSH_SCRIPT: &str = include_str!("../assets/githooks/pre-push");
/// Installed for every other hook the previous hooks dir had, so moving `core.hooksPath`
/// doesn't silently switch those off. `exec` keeps args and stdin.
const PASSTHROUGH_SCRIPT: &str = "#!/bin/sh\n\
# breaker: runs the hook this one replaced. Installed by `breaker join --git-hooks`.\n\
hook=$(basename \"$0\")\n\
prev=$(cat \"$(dirname \"$0\")/chain\" 2>/dev/null)\n\
if [ -n \"$prev\" ] && [ -f \"$prev/$hook\" ] && [ -x \"$prev/$hook\" ]; then\n\
  exec \"$prev/$hook\" \"$@\"\n\
fi\n\
exit 0\n";

/// Relative to the git common dir.
const HOOKS_DIR: &str = "breaker/githooks";
const STATE_FILE: &str = "breaker/githooks.json";
const SNAPSHOT_FILE: &str = "breaker/snapshot.json";
const CHAIN_FILE: &str = "chain";
/// A snapshot bigger than this is treated as corrupt (fail open) rather than read.
const MAX_SNAPSHOT_BYTES: u64 = 64 * 1024 * 1024;
/// At most this many offending paths are listed in a refusal.
const MAX_LISTED: usize = 10;

const OURS: [&str; 2] = ["pre-commit", "pre-push"];

/// Every hook name git knows. Only those present in the previous dir get passthroughs: the
/// mere existence of some hooks (push-to-checkout, fsmonitor-watchman) changes behaviour.
const GIT_HOOK_NAMES: &[&str] = &[
    "applypatch-msg",
    "pre-applypatch",
    "post-applypatch",
    "pre-commit",
    "pre-merge-commit",
    "prepare-commit-msg",
    "commit-msg",
    "post-commit",
    "pre-rebase",
    "post-checkout",
    "post-merge",
    "pre-push",
    "pre-receive",
    "update",
    "proc-receive",
    "post-receive",
    "post-update",
    "reference-transaction",
    "push-to-checkout",
    "pre-auto-gc",
    "post-rewrite",
    "sendemail-validate",
    "fsmonitor-watchman",
    "p4-changelist",
    "p4-prepare-changelist",
    "p4-post-changelist",
    "p4-pre-submit",
    "post-index-change",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct InstallState {
    version: u32,
    /// Our hooks dir, exactly as written to `core.hooksPath`.
    hooks_dir: String,
    /// The local-scope `core.hooksPath` before install, verbatim; None = it wasn't set.
    previous_local: Option<String>,
    /// The hooks dir our scripts chain to (as configured; relative = from the worktree root).
    chain: String,
    /// Passthrough hooks written for the previous dir.
    mirrored: Vec<String>,
}

// MARK: Install / uninstall

/// Installs (or refreshes) the hooks for this clone; returns lines describing what it did.
pub fn install(git: &Git) -> Result<Vec<String>> {
    let common = canonical_common_dir(git)?;
    let ours_path = common.join(HOOKS_DIR);
    let ours = path_str(&ours_path)?.to_string();
    let state_path = common.join(STATE_FILE);

    let current_local = local_hooks_path(git)?;
    let already = current_local.as_deref() == Some(ours.as_str());
    let existing = read_state(&state_path).filter(|s| already && s.hooks_dir == ours);

    let (previous_local, chain) = match existing {
        Some(s) => (s.previous_local, s.chain),
        None => {
            let default_dir = path_str(&common.join("hooks"))?.to_string();
            let chain = match effective_hooks_path(git)? {
                Some(p) if !same_dir(git, &p, &ours_path) => p,
                _ => default_dir,
            };
            // If config already points at us but the state is gone, the true previous
            // value is unknown; treating it as "unset" is the only safe restore.
            let prev = if already { None } else { current_local };
            (prev, chain)
        }
    };
    if chain.contains(['\n', '\r', '\0']) {
        return Err(Error::Other(format!(
            "core.hooksPath {chain:?} contains a line break; refusing to chain it"
        )));
    }

    let chain_dir = resolve_against_root(git, &chain);
    let present = |n: &str| {
        chain_dir
            .as_deref()
            .is_some_and(|d| is_executable(&d.join(n)))
    };
    let mirrored: Vec<String> = GIT_HOOK_NAMES
        .iter()
        .filter(|n| !OURS.contains(n) && present(n))
        .map(|n| n.to_string())
        .collect();
    let mut chained: Vec<&str> = OURS.iter().copied().filter(|n| present(n)).collect();
    chained.extend(mirrored.iter().map(String::as_str));

    // Record the previous state first: if anything below fails, uninstall still restores.
    let state = InstallState {
        version: 1,
        hooks_dir: ours.clone(),
        previous_local,
        chain: chain.clone(),
        mirrored: mirrored.clone(),
    };
    if let Some(parent) = state_path.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(
        &state_path,
        serde_json::to_string_pretty(&state)?.as_bytes(),
        false,
    )?;

    if ours_path.exists() {
        fs::remove_dir_all(&ours_path)?;
    }
    fs::create_dir_all(&ours_path)?;
    set_mode(&ours_path, 0o700)?;
    write_atomic(&ours_path.join(CHAIN_FILE), chain.as_bytes(), false)?;
    write_atomic(
        &ours_path.join("pre-commit"),
        PRE_COMMIT_SCRIPT.as_bytes(),
        true,
    )?;
    write_atomic(
        &ours_path.join("pre-push"),
        PRE_PUSH_SCRIPT.as_bytes(),
        true,
    )?;
    for name in &mirrored {
        write_atomic(&ours_path.join(name), PASSTHROUGH_SCRIPT.as_bytes(), true)?;
    }

    if !already {
        git.run(&["config", "--local", "core.hooksPath", &ours])?;
    }

    let mut msgs = vec![if already {
        format!("git hooks already installed; refreshed {ours}")
    } else {
        format!("installed git hooks (pre-commit, pre-push): core.hooksPath = {ours}")
    }];
    msgs.push(if chained.is_empty() {
        format!("no previous hooks to chain in {chain}")
    } else {
        format!(
            "chained previous hooks from {chain}: {}",
            chained.join(", ")
        )
    });
    Ok(msgs)
}

/// Removes the hooks and restores the previous local `core.hooksPath` exactly. A no-op
/// (with a message) when they aren't installed. If someone changed `core.hooksPath` since
/// install, it is left alone.
pub fn uninstall(git: &Git) -> Result<Vec<String>> {
    let common = canonical_common_dir(git)?;
    let ours_path = common.join(HOOKS_DIR);
    let state_path = common.join(STATE_FILE);
    let mut msgs = Vec::new();

    let Some(state) = read_state(&state_path) else {
        if ours_path.exists() {
            fs::remove_dir_all(&ours_path)?;
            msgs.push(format!("removed leftover {}", ours_path.display()));
        } else {
            msgs.push("breaker git hooks are not installed".into());
        }
        if state_path.exists() {
            fs::remove_file(&state_path)?;
        }
        return Ok(msgs);
    };

    let current_local = local_hooks_path(git)?;
    if current_local.as_deref() == Some(state.hooks_dir.as_str()) {
        match &state.previous_local {
            Some(v) => {
                git.run(&["config", "--local", "core.hooksPath", v])?;
                msgs.push(format!("restored core.hooksPath = {v}"));
            }
            None => {
                let args = ["config", "--local", "--unset-all", "core.hooksPath"];
                let o = git.run_opts(&args, None, &[])?;
                // 5 = the key wasn't there; any other non-zero is a real failure.
                if o.status != 0 && o.status != 5 {
                    return Err(Error::Git {
                        args: args[1..].join(" "),
                        status: o.status,
                        stderr: o.stderr,
                    });
                }
                msgs.push("removed core.hooksPath (it wasn't set before)".into());
            }
        }
    } else {
        msgs.push(format!(
            "core.hooksPath no longer points at breaker ({}); left it unchanged",
            current_local.as_deref().unwrap_or("unset")
        ));
    }

    // Only ever delete our own directory, whatever the state file says.
    if ours_path.exists() {
        fs::remove_dir_all(&ours_path)?;
    }
    fs::remove_file(&state_path)?;
    msgs.push("uninstalled breaker git hooks".into());
    Ok(msgs)
}

// MARK: Checks

/// pre-commit check. Returns Err(message) to block; Ok(()) to allow.
pub fn pre_commit(git: &Git) -> std::result::Result<(), String> {
    pre_commit_with(git, env_is_one("BREAKER_ALLOW"))
}

/// pre-push check; `stdin` is git's pre-push input (`<local ref> <local sha> <remote ref> <remote sha>` lines).
pub fn pre_push(git: &Git, remote: &str, stdin: &str) -> std::result::Result<(), String> {
    pre_push_with(git, remote, stdin, env_is_one("BREAKER_MERGING"))
}

/// Entry point for `breaker githook <name> [args]` given git's stdin. Prints a refusal to
/// stderr and returns [`VIOLATION_EXIT`] to block; returns 0 otherwise, including for
/// unknown hook names and panics (fail open).
pub fn run(git: &Git, name: &str, args: &[String], stdin: &str) -> i32 {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match name {
        "pre-commit" => pre_commit(git),
        "pre-push" => pre_push(git, args.first().map(String::as_str).unwrap_or(""), stdin),
        _ => Ok(()),
    }));
    match outcome {
        Ok(Err(msg)) => {
            eprintln!("breaker: {msg}");
            VIOLATION_EXIT
        }
        _ => 0,
    }
}

fn pre_commit_with(git: &Git, allow: bool) -> std::result::Result<(), String> {
    if allow {
        return Ok(());
    }
    let Ok(common) = git.common_dir() else {
        return Ok(());
    };
    let Some(snap) = load_snapshot(&common) else {
        return Ok(());
    };
    // "Me" is the holder of the task whose branch is checked out. With no task branch,
    // nobody is "me", so every claimed area blocks.
    let my_task = git
        .current_branch()
        .ok()
        .flatten()
        .and_then(|b| task_from_branch(&b));
    let me: Option<&AgentId> = my_task
        .and_then(|t| snap.tasks.iter().find(|v| v.id == t))
        .and_then(|v| v.claim.holder.as_ref());

    struct Foreign<'a> {
        task: TaskId,
        holder: &'a AgentId,
        areas: Vec<String>,
    }
    let foreign: Vec<Foreign> = snap
        .tasks
        .iter()
        .filter(|t| t.status != TaskStatus::Merged && Some(t.id) != my_task)
        .filter_map(|t| {
            let holder = t.claim.holder.as_ref()?;
            if me == Some(holder) {
                return None;
            }
            let areas: Vec<String> = t.areas.iter().filter_map(|a| normalize_area(a)).collect();
            (!areas.is_empty()).then_some(Foreign {
                task: t.id,
                holder,
                areas,
            })
        })
        .collect();
    if foreign.is_empty() {
        return Ok(());
    }

    let Ok(root) = git.toplevel() else {
        return Ok(());
    };
    // --no-renames: a rename shows as delete + add, so moving a file out of a claimed area
    // is caught too.
    let Ok(out) = git.at(&root).run_opts(
        &["diff", "--cached", "--name-only", "-z", "--no-renames"],
        None,
        &[],
    ) else {
        return Ok(());
    };
    if out.status != 0 {
        return Ok(());
    }

    let mut listed: Vec<String> = Vec::new();
    let mut total = 0usize;
    for path in out.stdout.split('\0').filter(|p| !p.is_empty()) {
        let hit = foreign
            .iter()
            .find(|f| f.areas.iter().any(|a| area_covers(a, path)));
        if let Some(f) = hit {
            total += 1;
            if listed.len() < MAX_LISTED {
                listed.push(format!(
                    "  {} (task {}, claimed by {})",
                    printable(path),
                    f.task,
                    f.holder
                ));
            }
        }
    }
    if total == 0 {
        return Ok(());
    }
    let mut msg = format!(
        "commit refused: {total} staged path(s) are inside another agent's claimed task areas:\n{}",
        listed.join("\n")
    );
    if total > listed.len() {
        msg.push_str(&format!("\n  (+{} more)", total - listed.len()));
    }
    msg.push_str(
        "\nUnstage them (git restore --staged <path>) and coordinate with `breaker post`, \
         or, if the holder agreed, override once with BREAKER_ALLOW=1.",
    );
    Err(msg)
}

fn pre_push_with(
    git: &Git,
    remote: &str,
    stdin: &str,
    merging: bool,
) -> std::result::Result<(), String> {
    let base = git
        .toplevel()
        .ok()
        .and_then(|r| Config::load(&r).ok())
        .unwrap_or_default()
        .base_branch;
    let own = git
        .current_branch()
        .ok()
        .flatten()
        .filter(|b| task_from_branch(b).is_some());
    let remote = printable(if remote.is_empty() { "remote" } else { remote });

    let mut refusals: Vec<String> = Vec::new();
    for line in stdin.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        let [_local_ref, local_sha, remote_ref, remote_sha] = f[..] else {
            continue;
        };
        if !is_sha(local_sha) || !is_sha(remote_sha) {
            continue;
        }
        let Some(branch) = remote_ref.strip_prefix("refs/heads/") else {
            continue; // tags, notes and other refs are outside breaker's rules
        };
        let shown = printable(branch);
        let is_own = own.as_deref() == Some(branch);

        if (branch == base || branch.starts_with("phase/")) && !merging {
            refusals.push(format!(
                "push to {remote}/{shown} refused: the base branch and phase/* change only \
                 through `breaker merge`, which a person runs"
            ));
            continue;
        }
        if is_zero(local_sha) {
            if !is_own && !merging {
                refusals.push(format!(
                    "deleting {remote}/{shown} refused: you may delete only your own \
                     checked-out task/* branch"
                ));
            }
            continue;
        }
        if !is_zero(remote_sha) && !is_own && !is_ancestor(git, remote_sha, local_sha) {
            refusals.push(format!(
                "force push to {remote}/{shown} refused: it would drop commits from the remote. \
                 Only your own checked-out task/* branch may be force-pushed; fetch and rebase"
            ));
        }
    }
    if refusals.is_empty() {
        Ok(())
    } else {
        Err(refusals.join("\n"))
    }
}

// MARK: Helpers

/// `task/P02-T03` → that task id.
fn task_from_branch(branch: &str) -> Option<TaskId> {
    branch.strip_prefix("task/")?.parse().ok()
}

/// Normalizes an area from a task file (untrusted) to a repo-relative path without `./`,
/// leading `/` or a trailing `/`. None for areas that are empty, contain control
/// characters, would cover the whole repo, or climb out of it with `..`.
fn normalize_area(raw: &str) -> Option<String> {
    let a = raw.trim();
    if a.chars().any(char::is_control) {
        return None;
    }
    let mut parts = Vec::new();
    for seg in a.split('/') {
        match seg {
            "" | "." => {}
            ".." => return None,
            s => parts.push(s),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// An area covers its own path and everything under it. Folder areas are written with a
/// trailing `/`; a folder listed without one is still covered (a path can't be both).
fn area_covers(area: &str, path: &str) -> bool {
    match path.strip_prefix(area) {
        Some(rest) => rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

fn load_snapshot(common: &Path) -> Option<Snapshot> {
    let path = common.join(SNAPSHOT_FILE);
    if fs::metadata(&path).ok()?.len() > MAX_SNAPSHOT_BYTES {
        return None;
    }
    serde_json::from_slice(&fs::read(&path).ok()?).ok()
}

fn env_is_one(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| v == "1")
}

/// SHA-1 or SHA-256 object name.
fn is_sha(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_zero(sha: &str) -> bool {
    sha.bytes().all(|b| b == b'0')
}

/// True when `ancestor` is reachable from `descendant` (a fast-forward). A remote commit we
/// don't have locally can't be in our history, so it counts as not an ancestor. Any other
/// git failure fails open (true).
fn is_ancestor(git: &Git, ancestor: &str, descendant: &str) -> bool {
    match git.run_opts(
        &["merge-base", "--is-ancestor", ancestor, descendant],
        None,
        &[],
    ) {
        Ok(o) if o.status == 0 => true,
        Ok(o) if o.status == 1 => false,
        Ok(_) => git.ok(&["cat-file", "-e", &format!("{ancestor}^{{commit}}")]),
        Err(_) => true,
    }
}

/// Text from files or other agents, made safe to print on a terminal.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

/// The common dir with symlinks resolved, so the main checkout and its worktrees (which
/// git may report via different spellings, e.g. /var vs /private/var) agree on one path.
fn canonical_common_dir(git: &Git) -> Result<PathBuf> {
    let c = git.common_dir()?;
    Ok(crate::paths::canonicalize(&c).unwrap_or(c))
}

fn path_str(p: &Path) -> Result<&str> {
    p.to_str()
        .ok_or_else(|| Error::Other(format!("path isn't valid UTF-8: {}", p.display())))
}

/// The local-scope `core.hooksPath`, verbatim.
fn local_hooks_path(git: &Git) -> Result<Option<String>> {
    config_get(git, &["config", "--local", "--get", "core.hooksPath"])
}

/// `core.hooksPath` from any scope as git uses it (`~` expanded); None when unset or empty.
fn effective_hooks_path(git: &Git) -> Result<Option<String>> {
    Ok(
        config_get(git, &["config", "--path", "--get", "core.hooksPath"])?
            .filter(|v| !v.is_empty()),
    )
}

fn config_get(git: &Git, args: &[&str]) -> Result<Option<String>> {
    let o = git.run_opts(args, None, &[])?;
    match o.status {
        0 => Ok(Some(
            o.stdout.strip_suffix('\n').unwrap_or(&o.stdout).to_string(),
        )),
        1 => Ok(None),
        status => Err(Error::Git {
            args: args.join(" "),
            status,
            stderr: o.stderr,
        }),
    }
}

/// Git resolves a relative `core.hooksPath` against the worktree root, where hooks run.
fn resolve_against_root(git: &Git, p: &str) -> Option<PathBuf> {
    let path = PathBuf::from(p);
    if path.is_absolute() {
        Some(path)
    } else {
        git.toplevel().ok().map(|r| r.join(path))
    }
}

fn same_dir(git: &Git, configured: &str, ours: &Path) -> bool {
    let Some(p) = resolve_against_root(git, configured) else {
        return false;
    };
    match (
        crate::paths::canonicalize(&p),
        crate::paths::canonicalize(ours),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => p == ours,
    }
}

fn is_executable(p: &Path) -> bool {
    let Ok(m) = fs::metadata(p) else {
        return false;
    };
    if !m.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn read_state(path: &Path) -> Option<InstallState> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Writes via a temp file in the same dir and a rename, so git never runs half a script.
fn write_atomic(path: &Path, bytes: &[u8], executable: bool) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| Error::Other(format!("no parent dir for {}", path.display())))?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.tmp{}", std::process::id()));
    fs::write(&tmp, bytes)?;
    set_mode(&tmp, if executable { 0o755 } else { 0o600 })?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn set_mode(p: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (p, mode);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{run as git_run, Sandbox};
    use crate::model::{ClaimState, TaskView};
    use std::process::Command;

    const ZERO: &str = "0000000000000000000000000000000000000000";

    fn repo() -> (Sandbox, Git) {
        let sb = Sandbox::new();
        let origin = sb.origin();
        let g = sb.clone(&origin, "a");
        (sb, g)
    }

    fn root(g: &Git) -> PathBuf {
        g.toplevel().unwrap()
    }

    fn task(id: &str, holder: Option<&str>, areas: &[&str], status: TaskStatus) -> TaskView {
        let mut claim = ClaimState::free();
        claim.holder = holder.map(|h| h.parse().unwrap());
        TaskView {
            id: id.parse().unwrap(),
            issue: 1,
            title: "t".into(),
            status,
            claim,
            areas: areas.iter().map(|s| s.to_string()).collect(),
            depends_on: vec![],
        }
    }

    fn write_snapshot(g: &Git, tasks: Vec<TaskView>) {
        let snap = Snapshot {
            tasks,
            ..Default::default()
        };
        let p = g.common_dir().unwrap().join(SNAPSHOT_FILE);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, serde_json::to_vec(&snap).unwrap()).unwrap();
    }

    fn stage(g: &Git, path: &str, body: &str) {
        let p = root(g).join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        git_run(&g.cwd, &["add", "--", path]);
    }

    fn commit(g: &Git, msg: &str) {
        git_run(&g.cwd, &["commit", "-q", "--allow-empty", "-m", msg]);
    }

    fn head(g: &Git) -> String {
        g.rev_parse("HEAD").unwrap()
    }

    fn config_all(g: &Git) -> String {
        g.run_opts(
            &["config", "--local", "--get-all", "core.hooksPath"],
            None,
            &[],
        )
        .unwrap()
        .stdout
    }

    fn write_exec(p: &Path, body: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
        set_mode(p, 0o755).unwrap();
    }

    /// Commit through the real hooks (git_run asserts success, so this returns status).
    fn try_commit(g: &Git, msg: &str) -> bool {
        Command::new("git")
            .args(["commit", "-q", "--allow-empty", "-m", msg])
            .current_dir(&g.cwd)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .unwrap()
            .status
            .success()
    }

    // MARK: pure helpers

    #[test]
    fn areas_normalize_and_reject_hostile_input() {
        assert_eq!(normalize_area("src/auth/"), Some("src/auth".into()));
        assert_eq!(normalize_area(" ./src//a.rs "), Some("src/a.rs".into()));
        assert_eq!(normalize_area("/src/a.rs"), Some("src/a.rs".into()));
        for bad in [
            "",
            " ",
            "/",
            "./",
            ".",
            "//",
            "../x",
            "src/../../etc",
            "a\nb",
            "a\u{1b}[2J",
        ] {
            assert_eq!(normalize_area(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn area_coverage_is_by_path_segment() {
        assert!(area_covers("src/auth", "src/auth/x.rs"));
        assert!(area_covers("src/auth", "src/auth"));
        assert!(area_covers("src/a.rs", "src/a.rs"));
        assert!(!area_covers("src/auth", "src/authz/x.rs"));
        assert!(!area_covers("src/auth", "src/auth.rs"));
        assert!(!area_covers("src/auth", "lib/src/auth/x"));
    }

    #[test]
    fn task_branches_and_shas() {
        assert_eq!(
            task_from_branch("task/P02-T03"),
            Some("P02-T03".parse().unwrap())
        );
        for b in [
            "task/P2-T03",
            "phase/P02-x",
            "task/",
            "P02-T03",
            "task/P02-T03/x",
        ] {
            assert_eq!(task_from_branch(b), None, "{b}");
        }
        assert!(is_sha(ZERO) && is_zero(ZERO));
        assert!(is_sha(&"a".repeat(64)));
        assert!(!is_sha("abc") && !is_sha(&"g".repeat(40)));
        assert_eq!(printable("a\nb\u{7}c"), "a?b?c");
    }

    // MARK: install / uninstall

    fn ours(g: &Git) -> String {
        canonical_common_dir(g)
            .unwrap()
            .join(HOOKS_DIR)
            .to_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn install_uninstall_with_nothing_before() {
        let (_sb, g) = repo();
        let common = canonical_common_dir(&g).unwrap();
        install(&g).unwrap();
        assert_eq!(config_all(&g).trim(), ours(&g));
        let dir = common.join(HOOKS_DIR);
        assert!(is_executable(&dir.join("pre-commit")));
        assert!(is_executable(&dir.join("pre-push")));
        assert_eq!(
            fs::read_to_string(dir.join(CHAIN_FILE)).unwrap(),
            common.join("hooks").to_str().unwrap()
        );
        uninstall(&g).unwrap();
        assert_eq!(config_all(&g), "");
        assert!(!dir.exists());
        assert!(!common.join(STATE_FILE).exists());
        // A second uninstall is a harmless no-op.
        let msgs = uninstall(&g).unwrap();
        assert!(msgs[0].contains("not installed"), "{msgs:?}");
    }

    #[test]
    fn existing_git_hooks_are_chained_and_left_untouched() {
        let (_sb, g) = repo();
        let hooks = canonical_common_dir(&g).unwrap().join("hooks");
        let marker = root(&g).join("ran-prev");
        let pre_commit = format!("#!/bin/sh\necho \"$@\" > '{}'\n", marker.display());
        write_exec(&hooks.join("pre-commit"), &pre_commit);
        write_exec(&hooks.join("commit-msg"), "#!/bin/sh\nexit 0\n");
        let before = fs::read(hooks.join("pre-commit")).unwrap();

        let msgs = install(&g).unwrap();
        assert!(msgs[1].contains("pre-commit") && msgs[1].contains("commit-msg"));
        let dir = canonical_common_dir(&g).unwrap().join(HOOKS_DIR);
        assert!(is_executable(&dir.join("commit-msg")), "passthrough");
        assert!(!dir.join("post-commit").exists(), "only present hooks");

        // No launcher in the repo: fail open, and the previous hook still runs.
        assert!(try_commit(&g, "one"));
        assert!(marker.exists(), "previous pre-commit ran");

        uninstall(&g).unwrap();
        assert_eq!(fs::read(hooks.join("pre-commit")).unwrap(), before);
        assert!(is_executable(&hooks.join("pre-commit")));
        assert_eq!(config_all(&g), "");
    }

    #[test]
    fn relative_hooks_path_is_chained_and_restored_verbatim() {
        let (_sb, g) = repo();
        git_run(&g.cwd, &["config", "core.hooksPath", ".githooks"]);
        let log = root(&g).join("push-log");
        write_exec(
            &root(&g).join(".githooks/pre-push"),
            &format!(
                "#!/bin/sh\necho \"$1\" > '{0}'\ncat >> '{0}'\n",
                log.display()
            ),
        );
        install(&g).unwrap();
        let dir = canonical_common_dir(&g).unwrap().join(HOOKS_DIR);
        assert_eq!(
            fs::read_to_string(dir.join(CHAIN_FILE)).unwrap(),
            ".githooks"
        );

        // Push through the real hooks: the previous pre-push gets the args and stdin.
        git_run(&g.cwd, &["checkout", "-q", "-b", "feature"]);
        commit(&g, "f");
        git_run(&g.cwd, &["push", "-q", "origin", "feature"]);
        let logged = fs::read_to_string(&log).unwrap();
        let mut lines = logged.lines();
        assert_eq!(lines.next(), Some("origin"));
        let ref_line = lines.next().unwrap();
        assert!(
            ref_line.starts_with(&format!(
                "refs/heads/feature {} refs/heads/feature ",
                head(&g)
            )),
            "{ref_line}"
        );

        uninstall(&g).unwrap();
        assert_eq!(config_all(&g), ".githooks\n");
    }

    #[test]
    fn absolute_hooks_path_with_tilde_free_value_round_trips() {
        let (sb, g) = repo();
        let shared = sb.path("shared-hooks");
        fs::create_dir_all(&shared).unwrap();
        let value = shared.to_str().unwrap().to_string();
        git_run(&g.cwd, &["config", "core.hooksPath", &value]);
        install(&g).unwrap();
        let dir = canonical_common_dir(&g).unwrap().join(HOOKS_DIR);
        assert_eq!(fs::read_to_string(dir.join(CHAIN_FILE)).unwrap(), value);
        uninstall(&g).unwrap();
        assert_eq!(config_all(&g), format!("{value}\n"));
    }

    #[test]
    fn reinstall_is_idempotent_and_still_restores_the_original() {
        let (_sb, g) = repo();
        git_run(&g.cwd, &["config", "core.hooksPath", "my-hooks"]);
        install(&g).unwrap();
        let msgs = install(&g).unwrap();
        assert!(msgs[0].contains("already installed"), "{msgs:?}");
        let dir = canonical_common_dir(&g).unwrap().join(HOOKS_DIR);
        assert_eq!(
            fs::read_to_string(dir.join(CHAIN_FILE)).unwrap(),
            "my-hooks"
        );
        uninstall(&g).unwrap();
        assert_eq!(config_all(&g), "my-hooks\n");
    }

    #[test]
    fn uninstall_leaves_a_hooks_path_someone_changed_since() {
        let (_sb, g) = repo();
        install(&g).unwrap();
        git_run(&g.cwd, &["config", "core.hooksPath", "elsewhere"]);
        let msgs = uninstall(&g).unwrap();
        assert!(msgs[0].contains("left it unchanged"), "{msgs:?}");
        assert_eq!(config_all(&g), "elsewhere\n");
        assert!(!canonical_common_dir(&g).unwrap().join(HOOKS_DIR).exists());
    }

    #[test]
    fn install_recovers_when_state_file_was_lost() {
        let (_sb, g) = repo();
        install(&g).unwrap();
        fs::remove_file(canonical_common_dir(&g).unwrap().join(STATE_FILE)).unwrap();
        install(&g).unwrap();
        let dir = canonical_common_dir(&g).unwrap().join(HOOKS_DIR);
        // Never chain to ourselves.
        assert_eq!(
            fs::read_to_string(dir.join(CHAIN_FILE)).unwrap(),
            canonical_common_dir(&g)
                .unwrap()
                .join("hooks")
                .to_str()
                .unwrap()
        );
        uninstall(&g).unwrap();
        assert_eq!(config_all(&g), "");
    }

    #[test]
    fn worktrees_share_the_installation() {
        let (sb, g) = repo();
        let wt = sb.path("wt");
        git_run(
            &g.cwd,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "task/P01-T01",
                wt.to_str().unwrap(),
            ],
        );
        let w = Git::new(&wt);
        install(&w).unwrap();
        assert_eq!(config_all(&g).trim(), ours(&g));
        assert_eq!(ours(&w), ours(&g));
        uninstall(&g).unwrap();
        assert_eq!(config_all(&w), "");
    }

    #[test]
    fn scripts_block_only_on_violation_exit_and_fail_open_otherwise() {
        let (_sb, g) = repo();
        let marker = root(&g).join("prev-ran");
        write_exec(
            &canonical_common_dir(&g).unwrap().join("hooks/pre-commit"),
            &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        );
        install(&g).unwrap();
        let launcher = root(&g).join(".breaker/bin/breaker");
        let args_log = root(&g).join("launcher-args");

        write_exec(
            &launcher,
            &format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nexit 3\n",
                args_log.display()
            ),
        );
        assert!(!try_commit(&g, "blocked"));
        assert_eq!(
            fs::read_to_string(&args_log).unwrap().trim(),
            "githook pre-commit"
        );
        assert!(!marker.exists(), "previous hook doesn't run after a block");

        write_exec(&launcher, "#!/bin/sh\nexit 1\n");
        assert!(try_commit(&g, "launcher broken: fail open"));
        assert!(marker.exists());

        write_exec(&launcher, "#!/bin/sh\nexit 0\n");
        assert!(try_commit(&g, "allowed"));

        // The previous hook still has the final say.
        write_exec(
            &canonical_common_dir(&g).unwrap().join("hooks/pre-commit"),
            "#!/bin/sh\nexit 1\n",
        );
        assert!(!try_commit(&g, "previous hook refuses"));
        uninstall(&g).unwrap();
    }

    // MARK: pre-commit

    #[test]
    fn pre_commit_allows_without_snapshot_or_with_corrupt_one() {
        let (_sb, g) = repo();
        stage(&g, "src/auth/a.rs", "x");
        assert!(pre_commit_with(&g, false).is_ok());
        let p = g.common_dir().unwrap().join(SNAPSHOT_FILE);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, "{not json").unwrap();
        assert!(pre_commit_with(&g, false).is_ok());
        fs::write(&p, "").unwrap();
        assert!(pre_commit_with(&g, false).is_ok());
    }

    #[test]
    fn pre_commit_off_task_branch_any_claim_blocks() {
        let (_sb, g) = repo();
        write_snapshot(
            &g,
            vec![
                task(
                    "P01-T01",
                    Some("bob/a1"),
                    &["src/auth/"],
                    TaskStatus::Claimed,
                ),
                task("P01-T02", None, &["docs/"], TaskStatus::Open),
                task("P01-T03", Some("bob/a2"), &["old/"], TaskStatus::Merged),
            ],
        );
        stage(&g, "docs/x.md", "x");
        stage(&g, "old/y", "y");
        assert!(pre_commit_with(&g, false).is_ok(), "unclaimed and merged");
        stage(&g, "src/auth/a.rs", "x");
        let err = pre_commit_with(&g, false).unwrap_err();
        assert!(err.contains("src/auth/a.rs"), "{err}");
        assert!(err.contains("P01-T01") && err.contains("bob/a1"), "{err}");
        assert!(pre_commit_with(&g, true).is_ok(), "BREAKER_ALLOW");
    }

    #[test]
    fn pre_commit_on_own_task_branch() {
        let (_sb, g) = repo();
        git_run(&g.cwd, &["checkout", "-q", "-b", "task/P01-T02"]);
        write_snapshot(
            &g,
            vec![
                task(
                    "P01-T01",
                    Some("bob/a1"),
                    &["src/auth/"],
                    TaskStatus::Claimed,
                ),
                task("P01-T02", Some("me/a1"), &["src/ui/"], TaskStatus::Claimed),
                task("P01-T03", Some("me/a1"), &["src/db.rs"], TaskStatus::Ready),
            ],
        );
        stage(&g, "src/ui/x.rs", "x");
        stage(&g, "src/db.rs", "x");
        assert!(pre_commit_with(&g, false).is_ok(), "own tasks");
        stage(&g, "src/auth/x.rs", "x");
        assert!(pre_commit_with(&g, false).is_err());
    }

    #[test]
    fn pre_commit_from_a_subdirectory_uses_repo_relative_paths() {
        let (_sb, g) = repo();
        write_snapshot(
            &g,
            vec![task(
                "P01-T01",
                Some("bob/a1"),
                &["./src/auth"],
                TaskStatus::Claimed,
            )],
        );
        stage(&g, "src/auth/deep/a.rs", "x");
        let sub = Git::new(root(&g).join("src/auth"));
        assert!(pre_commit_with(&sub, false).is_err());
    }

    #[test]
    fn pre_commit_catches_moves_and_deletes_out_of_an_area() {
        let (_sb, g) = repo();
        stage(&g, "src/auth/a.rs", "x");
        commit(&g, "add");
        write_snapshot(
            &g,
            vec![task(
                "P01-T01",
                Some("bob/a1"),
                &["src/auth/"],
                TaskStatus::Claimed,
            )],
        );
        git_run(&g.cwd, &["mv", "src/auth/a.rs", "lib.rs"]);
        assert!(pre_commit_with(&g, false).is_err());
    }

    #[test]
    fn pre_commit_ignores_hostile_areas_and_sanitizes_paths() {
        let (_sb, g) = repo();
        write_snapshot(
            &g,
            vec![
                task(
                    "P01-T01",
                    Some("bob/a1"),
                    &["", "/", "../..", ".", "x\ny"],
                    TaskStatus::Claimed,
                ),
                task("P01-T02", Some("bob/a2"), &["weird/"], TaskStatus::Claimed),
            ],
        );
        stage(&g, "README.md", "changed");
        assert!(pre_commit_with(&g, false).is_ok());
        // Control characters can't be in Windows file names; there the path check still runs
        // with an ordinary name.
        let name = if cfg!(windows) {
            "weird/ab"
        } else {
            "weird/a\u{1b}b"
        };
        stage(&g, name, "x");
        let err = pre_commit_with(&g, false).unwrap_err();
        assert!(!err.contains('\u{1b}'), "{err:?}");
    }

    #[test]
    fn pre_commit_lists_at_most_ten_paths() {
        let (_sb, g) = repo();
        write_snapshot(
            &g,
            vec![task(
                "P01-T01",
                Some("bob/a1"),
                &["d/"],
                TaskStatus::Claimed,
            )],
        );
        for i in 0..13 {
            stage(&g, &format!("d/{i}"), "x");
        }
        let err = pre_commit_with(&g, false).unwrap_err();
        assert!(
            err.contains("13 staged") && err.contains("(+3 more)"),
            "{err}"
        );
    }

    // MARK: pre-push

    fn push_line(branch: &str, local: &str, remote: &str) -> String {
        format!("refs/heads/x {local} refs/heads/{branch} {remote}\n")
    }

    #[test]
    fn pre_push_protects_base_and_phase_branches() {
        let (_sb, g) = repo();
        let base = head(&g);
        commit(&g, "next");
        let new = head(&g);
        for b in ["main", "phase/P01-auth"] {
            let line = push_line(b, &new, &base);
            let err = pre_push_with(&g, "origin", &line, false).unwrap_err();
            assert!(err.contains(b), "{err}");
            assert!(pre_push_with(&g, "origin", &line, true).is_ok(), "merging");
            let del = push_line(b, ZERO, &base);
            assert!(pre_push_with(&g, "origin", &del, false).is_err());
        }
        assert!(pre_push_with(&g, "origin", &push_line("feature", &new, ZERO), false).is_ok());
        assert!(pre_push_with(&g, "origin", &push_line("feature", &new, &base), false).is_ok());
    }

    #[test]
    fn pre_push_honours_configured_base_branch() {
        let (_sb, g) = repo();
        fs::create_dir_all(root(&g).join(".breaker")).unwrap();
        fs::write(root(&g).join(crate::config::PATH), "base_branch = trunk\n").unwrap();
        let h = head(&g);
        assert!(pre_push_with(&g, "o", &push_line("trunk", &h, ZERO), false).is_err());
        assert!(pre_push_with(&g, "o", &push_line("main", &h, ZERO), false).is_ok());
    }

    #[test]
    fn pre_push_force_only_to_own_task_branch() {
        let (_sb, g) = repo();
        let base = head(&g);
        git_run(&g.cwd, &["checkout", "-q", "-b", "task/P01-T01"]);
        commit(&g, "a");
        let a = head(&g);
        git_run(&g.cwd, &["reset", "-q", "--hard", &base]);
        commit(&g, "b");
        let b = head(&g); // b doesn't contain a: pushing b over a is a force push

        let own = push_line("task/P01-T01", &b, &a);
        assert!(pre_push_with(&g, "origin", &own, false).is_ok());
        let other = push_line("task/P01-T02", &b, &a);
        let err = pre_push_with(&g, "origin", &other, false).unwrap_err();
        assert!(err.contains("force push"), "{err}");
        assert!(
            pre_push_with(&g, "origin", &other, true).is_err(),
            "merging doesn't allow force"
        );
        assert!(pre_push_with(&g, "origin", &push_line("feature", &b, &a), false).is_err());

        // A remote commit we don't have can't be in our history: treat as force.
        let unknown = "1234567890123456789012345678901234567890";
        assert!(pre_push_with(&g, "o", &push_line("feature", &b, unknown), false).is_err());
        assert!(pre_push_with(&g, "o", &push_line("task/P01-T01", &b, unknown), false).is_ok());
    }

    #[test]
    fn pre_push_deletions_only_for_own_task_branch() {
        let (_sb, g) = repo();
        let h = head(&g);
        git_run(&g.cwd, &["checkout", "-q", "-b", "task/P01-T01"]);
        assert!(pre_push_with(&g, "o", &push_line("task/P01-T01", ZERO, &h), false).is_ok());
        assert!(pre_push_with(&g, "o", &push_line("task/P01-T02", ZERO, &h), false).is_err());
        assert!(pre_push_with(&g, "o", &push_line("feature", ZERO, &h), false).is_err());
        assert!(pre_push_with(&g, "o", &push_line("task/P01-T02", ZERO, &h), true).is_ok());
    }

    #[test]
    fn pre_push_ignores_garbage_and_non_branch_refs() {
        let (_sb, g) = repo();
        let h = head(&g);
        let input = format!(
            "\n   \ngarbage\nrefs/heads/x {h} refs/heads/main\nrefs/heads/x nothex refs/heads/main {ZERO}\n\
             refs/tags/v1 {h} refs/tags/v1 {ZERO}\nrefs/heads/x {h} refs/heads/main {ZERO} extra\n"
        );
        assert!(pre_push_with(&g, "o", &input, false).is_ok());
        assert!(pre_push_with(&g, "", "", false).is_ok());
    }

    #[test]
    fn pre_push_reports_every_refusal() {
        let (_sb, g) = repo();
        let h = head(&g);
        let input = format!(
            "{}{}",
            push_line("main", &h, ZERO),
            push_line("phase/P02-x", &h, ZERO)
        );
        let err = pre_push_with(&g, "origin\u{1b}", &input, false).unwrap_err();
        assert_eq!(err.lines().count(), 2, "{err}");
        assert!(!err.contains('\u{1b}'));
    }

    #[test]
    fn run_maps_outcomes_to_exit_codes() {
        let (_sb, g) = repo();
        let h = head(&g);
        assert_eq!(run(&g, "post-commit", &[], ""), 0);
        assert_eq!(run(&g, "pre-commit", &[], ""), 0);
        let args = vec!["origin".to_string(), "url".to_string()];
        let feature = push_line("feature", &h, ZERO);
        assert_eq!(run(&g, "pre-push", &args, &feature), 0);
        // BREAKER_MERGING isn't set in tests; base pushes are refused.
        if std::env::var("BREAKER_MERGING").is_err() {
            let main = push_line("main", &h, ZERO);
            assert_eq!(run(&g, "pre-push", &args, &main), VIOLATION_EXIT);
        }
    }
}
