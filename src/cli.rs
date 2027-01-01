//! Argument parsing and dispatch (lexopt). OWNER: cli agent (wave 3).
//! Commands are listed in README "Commands" plus internal ones: `hook <event>`,
//! `githook <name> [args]`, `sync [--quiet]`, `plan publish <PNN>`, `lint`, `version`, `join
//! [--git-hooks]`. Every command is non-interactive. Exit codes: 0 ok, 1 error, 2 usage,
//! 3 conflict (claim lost / push rejected). Errors print `breaker: <message>` to stderr.
//!
//! Layout of this file:
//! - [`parse`] turns argv into a [`Cmd`] (pure; every usage error is `Error::Usage`).
//! - [`run`] routes `hook` to the fast path first (no git, no forge, no config), then parses
//!   and executes everything else.
//! - [`build_ctx_at`] assembles the `workflow::Ctx` the lifecycle commands share.
//! - `doctor_*` checks the setup and prints fixes; it never prints a token.
//!
//! The agent's handle (`<handle>/…`) needs `git config user.name`, which hooks may not run
//! git to read. Cold-path commands therefore cache the slugged handle in
//! `<git common dir>/breaker/handle` ([`HANDLE_FILE`]); the hook path reads that file and
//! falls back to `$USER`.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

use lexopt::prelude::*;

use crate::clock;
use crate::config::Config;
use crate::error::{Error, Result};
use crate::forge::auth::{self, Source};
use crate::forge::github::GitHub;
use crate::forge::{Forge, RepoSlug};
use crate::git::Git;
use crate::githooks;
use crate::hooks::{self, HookEnv, HookEvent};
use crate::merge::{self, MergeReport};
use crate::model::{AgentId, Comment, Issue, PhaseId, TaskId, LABEL_BREAKER};
use crate::plan;
use crate::release::{self, VERSION};
use crate::scaffold;
use crate::store::{self, Store};
use crate::sync;
use crate::workflow::{self, Ctx};

/// The top-level usage line printed with every usage error.
pub const USAGE: &str = "usage: breaker [<command>] [<args>]  (`breaker help` lists commands)";

/// File in the store dir holding the cached agent handle (see module docs).
pub const HANDLE_FILE: &str = "handle";

// MARK: Commands

#[derive(Clone, Debug, PartialEq, Eq)]
enum Cmd {
    Init {
        dry_run: bool,
    },
    PhaseNew {
        title: String,
    },
    TaskNew {
        title: String,
        phase: PhaseId,
    },
    PlanPublish {
        phase: PhaseId,
    },
    Lint {
        /// `--commit <file|->`: check a commit message instead of the plan.
        commit: Option<String>,
    },
    Next,
    Claim {
        task: TaskId,
    },
    Ready,
    Post {
        text: String,
        ask: bool,
    },
    Handoff {
        to: Option<AgentId>,
        notes: String,
    },
    Release,
    Status,
    Merge {
        phase: Option<PhaseId>,
        dry_run: bool,
    },
    Doctor,
    Uninstall {
        dry_run: bool,
    },
    Sync {
        quiet: bool,
    },
    Hook {
        event: String,
    },
    Githook {
        name: String,
        args: Vec<String>,
    },
    Version,
    Join {
        git_hooks: bool,
    },
    Help {
        topic: Option<String>,
    },
}

struct CmdHelp {
    /// Help topic key (`phase new`, `merge`, ...).
    key: &'static str,
    usage: &'static str,
    about: &'static str,
    /// Options and notes, one per line.
    details: &'static str,
    internal: bool,
}

const COMMANDS: &[CmdHelp] = &[
    CmdHelp {
        key: "init",
        usage: "breaker [init] [--dry-run]",
        about: "Scaffold or upgrade breaker in the current repo. Safe to re-run.",
        details: "--dry-run   show what would change, write nothing\n\
                  Writes .breaker/, AGENTS.md, CLAUDE.md, .claude/settings.json and .gitignore;\n\
                  never commits. Creates the breaker:* labels when a GitHub token is available.",
        internal: false,
    },
    CmdHelp {
        key: "phase new",
        usage: "breaker phase new <title>",
        about: "Create a phase: its branch, milestone, tracking issue and PHASE.md.",
        details: "",
        internal: false,
    },
    CmdHelp {
        key: "task new",
        usage: "breaker task new <title> --phase PNN",
        about: "Add a task file to a phase (its issue is created by `plan publish`).",
        details: "-p, --phase PNN   the phase to add the task to (required)",
        internal: false,
    },
    CmdHelp {
        key: "plan publish",
        usage: "breaker plan publish PNN",
        about: "Lint a phase, create its task issues in order, commit and push the plan.",
        details: "",
        internal: true,
    },
    CmdHelp {
        key: "lint",
        usage: "breaker lint [--commit <file|->]",
        about: "Check every phase and task file against .breaker/STRUCTURE.md.",
        details: "With --commit, check one commit message (a file, or - for stdin) against the \
                  commit rules instead. Exits 1 when any rule is broken.",
        internal: true,
    },
    CmdHelp {
        key: "next",
        usage: "breaker next",
        about: "Claim the lowest-numbered free task and create its worktree.",
        details: "",
        internal: false,
    },
    CmdHelp {
        key: "claim",
        usage: "breaker claim PNN-TNN",
        about: "Claim a specific task and create its worktree.",
        details: "Exits 3 when another agent's claim came first.",
        internal: false,
    },
    CmdHelp {
        key: "ready",
        usage: "breaker ready",
        about: "Squash to one commit, push the task branch, and mark the task ready.",
        details: "Run inside the task worktree after filling in ## Outcome. Agents stop here.",
        internal: false,
    },
    CmdHelp {
        key: "ask",
        usage: "breaker ask <text>",
        about: "Ask a question on the current task's issue.",
        details: "",
        internal: false,
    },
    CmdHelp {
        key: "post",
        usage: "breaker post <text>",
        about: "Comment on the current task's issue.",
        details: "Text that looks like a key or token is refused.",
        internal: false,
    },
    CmdHelp {
        key: "handoff",
        usage: "breaker handoff [--to <agent>] -m <notes>",
        about: "Release the task with notes for whoever picks it up.",
        details: "--to <agent>            suggest who should pick it up (they still /claim it)\n\
                  -m, --message <notes>   handoff notes (required)",
        internal: false,
    },
    CmdHelp {
        key: "release",
        usage: "breaker release",
        about: "Give the current task back.",
        details: "",
        internal: false,
    },
    CmdHelp {
        key: "status",
        usage: "breaker status",
        about: "Phases, tasks, owners and what is ready to merge.",
        details: "",
        internal: false,
    },
    CmdHelp {
        key: "merge",
        usage: "breaker merge [PNN] [--dry-run]",
        about: "Land ready tasks onto their phase branches, or merge phase PNN into the base.",
        details: "--dry-run   show exactly what would land, in what order; change nothing\n\
                  Run by a person, never automatically. Exits 3 if origin moved meanwhile.",
        internal: false,
    },
    CmdHelp {
        key: "doctor",
        usage: "breaker doctor",
        about: "Check the setup, including which GitHub access mode is in use, and print fixes.",
        details: "Exits 1 when a check fails. Never prints a token.",
        internal: false,
    },
    CmdHelp {
        key: "uninstall",
        usage: "breaker uninstall [--dry-run]",
        about: "Remove everything breaker added.",
        details: "--dry-run   show what would be removed\n\
                  Keeps .breaker/phases and .breaker/config (your plan and settings).",
        internal: false,
    },
    CmdHelp {
        key: "sync",
        usage: "breaker sync [--quiet]",
        about: "Refresh the local snapshot from GitHub and post queued comments.",
        details: "-q, --quiet   print nothing on success",
        internal: true,
    },
    CmdHelp {
        key: "join",
        usage: "breaker join [--git-hooks]",
        about: "Prime this clone's local state; optionally install the git hooks.",
        details: "--git-hooks   install pre-commit/pre-push checks (changes local git config;\n\
                  recommended for Codex and people)",
        internal: true,
    },
    CmdHelp {
        key: "hook",
        usage: "breaker hook <event>",
        about: "Claude Code hook handler (session-start, pre-tool, post-tool, stop, session-end).",
        details: "Reads the hook JSON on stdin. Always exits 0.",
        internal: true,
    },
    CmdHelp {
        key: "githook",
        usage: "breaker githook <pre-commit|pre-push> [args]",
        about: "Git hook handler installed by `breaker join --git-hooks`.",
        details: "Exits 3 to refuse a commit or push that breaks the workflow; 0 otherwise.",
        internal: true,
    },
    CmdHelp {
        key: "version",
        usage: "breaker version",
        about: "Print the version and platform.",
        details: "",
        internal: true,
    },
    CmdHelp {
        key: "help",
        usage: "breaker help [<command>]",
        about: "Show help for breaker or one command.",
        details: "",
        internal: true,
    },
];

fn find_help(topic: &str) -> Option<&'static CmdHelp> {
    let t = topic.trim();
    let t = match t {
        "" | "breaker" => "init",
        "phase" => "phase new",
        "task" => "task new",
        "plan" => "plan publish",
        other => other,
    };
    COMMANDS.iter().find(|c| c.key == t)
}

fn command_help(c: &CmdHelp) -> String {
    let mut s = format!("usage: {}\n\n{}\n", c.usage, c.about);
    if !c.details.is_empty() {
        s.push('\n');
        for line in c.details.lines() {
            s.push_str("  ");
            s.push_str(line);
            s.push('\n');
        }
    }
    s
}

fn general_help() -> String {
    let mut s =
        format!("breaker {VERSION}: multiplayer for coding agents\n\n{USAGE}\n\nCommands:\n");
    let row = |s: &mut String, c: &CmdHelp| {
        s.push_str(&format!("  {:<44} {}\n", c.usage, c.about));
    };
    for c in COMMANDS.iter().filter(|c| !c.internal) {
        row(&mut s, c);
    }
    s.push_str("\nInternal and helper commands:\n");
    for c in COMMANDS.iter().filter(|c| c.internal) {
        row(&mut s, c);
    }
    s.push_str(
        "\nRun `breaker <command> --help` for details. Every command is non-interactive.\n\
         Exit codes: 0 ok, 1 error, 2 usage, 3 conflict (claim lost / push rejected).\n",
    );
    s
}

fn help_text(topic: Option<&str>) -> Result<String> {
    match topic {
        None => Ok(general_help()),
        Some(t) => find_help(t)
            .map(command_help)
            .ok_or_else(|| Error::Usage(format!("no help for unknown command {t:?}\n{USAGE}"))),
    }
}

/// `breaker 0.1.0 (darwin-arm64)`.
pub fn version_line() -> String {
    format!("breaker {VERSION} ({})", release::current_target())
}

// MARK: Parsing

fn usage_err(key: &str, msg: impl std::fmt::Display) -> Error {
    match find_help(key) {
        Some(c) => Error::Usage(format!("{msg}\nusage: {}", c.usage)),
        None => Error::Usage(format!("{msg}\n{USAGE}")),
    }
}

struct Spec {
    long: &'static str,
    short: Option<char>,
    takes_value: bool,
}

const fn flag(long: &'static str, short: Option<char>) -> Spec {
    Spec {
        long,
        short,
        takes_value: false,
    }
}
const fn opt(long: &'static str, short: Option<char>) -> Spec {
    Spec {
        long,
        short,
        takes_value: true,
    }
}

#[derive(Default)]
struct Rest {
    pos: Vec<String>,
    flags: Vec<(&'static str, Option<String>)>,
}

impl Rest {
    fn has(&self, f: &str) -> bool {
        self.flags.iter().any(|(k, _)| *k == f)
    }
    /// The last value given for `f`.
    fn get(&self, f: &str) -> Option<&str> {
        self.flags
            .iter()
            .rev()
            .find(|(k, _)| *k == f)
            .and_then(|(_, v)| v.as_deref())
    }
    fn none(&self, key: &str) -> Result<()> {
        match self.pos.first() {
            Some(p) => Err(usage_err(key, format!("unexpected argument {p:?}"))),
            None => Ok(()),
        }
    }
    fn at_most_one(&self, key: &str) -> Result<Option<&str>> {
        match self.pos.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one)),
            [_, extra, ..] => Err(usage_err(key, format!("unexpected argument {extra:?}"))),
        }
    }
    fn exactly_one(&self, key: &str, what: &str) -> Result<&str> {
        self.at_most_one(key)?
            .ok_or_else(|| usage_err(key, format!("missing {what}")))
    }
    /// Every positional joined by spaces (so unquoted words work); never empty.
    fn text(&self, key: &str, what: &str) -> Result<String> {
        let t = self.pos.join(" ");
        if t.trim().is_empty() {
            Err(usage_err(key, format!("missing {what}")))
        } else {
            Ok(t)
        }
    }
}

/// Parses what follows a command. Ok(None) means `--help` was asked for.
fn rest(p: &mut lexopt::Parser, key: &str, specs: &[Spec]) -> Result<Option<Rest>> {
    let mut r = Rest::default();
    loop {
        let arg = p.next().map_err(|e| usage_err(key, e))?;
        let Some(arg) = arg else { break };
        let spec = match arg {
            Long("help") | Short('h') => return Ok(None),
            Value(v) => {
                r.pos.push(v.string().map_err(|e| usage_err(key, e))?);
                continue;
            }
            Long(l) => {
                let l = l.to_string();
                specs
                    .iter()
                    .find(|s| s.long == l)
                    .ok_or_else(|| usage_err(key, format!("unknown option --{l}")))?
            }
            Short(c) => specs
                .iter()
                .find(|s| s.short == Some(c))
                .ok_or_else(|| usage_err(key, format!("unknown option -{c}")))?,
        };
        let value = if spec.takes_value {
            Some(
                p.value()
                    .map_err(|e| usage_err(key, e))?
                    .string()
                    .map_err(|e| usage_err(key, e))?,
            )
        } else {
            None
        };
        r.flags.push((spec.long, value));
    }
    Ok(Some(r))
}

/// Reads the word after `phase`/`task`/`plan`. Ok(None) means help was asked for.
fn subcommand(p: &mut lexopt::Parser, key: &str, want: &str) -> Result<Option<()>> {
    match p.next().map_err(|e| usage_err(key, e))? {
        Some(Long("help") | Short('h')) => Ok(None),
        Some(Value(v)) if v == want => Ok(Some(())),
        Some(Value(v)) => Err(usage_err(
            key,
            format!("unknown subcommand {:?}", v.to_string_lossy()),
        )),
        Some(other) => Err(usage_err(key, other.unexpected())),
        None => Err(usage_err(key, format!("missing subcommand `{want}`"))),
    }
}

fn parse_id<T: std::str::FromStr<Err = Error>>(key: &str, s: &str) -> Result<T> {
    s.parse().map_err(|e: Error| usage_err(key, e))
}

fn help_for(key: &str) -> Cmd {
    Cmd::Help {
        topic: Some(key.to_string()),
    }
}

fn parse(args: Vec<OsString>) -> Result<Cmd> {
    let mut p = lexopt::Parser::from_args(args);
    let first = match p
        .next()
        .map_err(|e| Error::Usage(format!("{e}\n{USAGE}")))?
    {
        None => return Ok(Cmd::Init { dry_run: false }),
        Some(Long("help") | Short('h')) => return Ok(Cmd::Help { topic: None }),
        Some(Long("version") | Short('V')) => return Ok(Cmd::Version),
        Some(Value(v)) => v.to_string_lossy().into_owned(),
        Some(other) => {
            return Err(Error::Usage(format!("{}\n{USAGE}", other.unexpected())));
        }
    };
    macro_rules! rest_or_help {
        ($key:expr, $specs:expr) => {
            match rest(&mut p, $key, $specs)? {
                Some(r) => r,
                None => return Ok(help_for($key)),
            }
        };
    }
    let cmd = match first.as_str() {
        "init" => {
            let r = rest_or_help!("init", &[flag("dry-run", None)]);
            r.none("init")?;
            Cmd::Init {
                dry_run: r.has("dry-run"),
            }
        }
        "phase" => {
            if subcommand(&mut p, "phase new", "new")?.is_none() {
                return Ok(help_for("phase new"));
            }
            let r = rest_or_help!("phase new", &[]);
            Cmd::PhaseNew {
                title: r.text("phase new", "<title>")?,
            }
        }
        "task" => {
            if subcommand(&mut p, "task new", "new")?.is_none() {
                return Ok(help_for("task new"));
            }
            let r = rest_or_help!("task new", &[opt("phase", Some('p'))]);
            let title = r.text("task new", "<title>")?;
            let phase = r
                .get("phase")
                .ok_or_else(|| usage_err("task new", "missing --phase PNN"))?;
            Cmd::TaskNew {
                title,
                phase: parse_id("task new", phase)?,
            }
        }
        "plan" => {
            if subcommand(&mut p, "plan publish", "publish")?.is_none() {
                return Ok(help_for("plan publish"));
            }
            let r = rest_or_help!("plan publish", &[]);
            Cmd::PlanPublish {
                phase: parse_id("plan publish", r.exactly_one("plan publish", "PNN")?)?,
            }
        }
        "lint" => {
            let r = rest_or_help!("lint", &[opt("commit", None)]);
            r.none("lint")?;
            Cmd::Lint {
                commit: r.get("commit").map(str::to_string),
            }
        }
        k @ ("next" | "ready" | "release" | "status" | "doctor" | "version") => {
            let r = rest_or_help!(k, &[]);
            r.none(k)?;
            match k {
                "next" => Cmd::Next,
                "ready" => Cmd::Ready,
                "release" => Cmd::Release,
                "status" => Cmd::Status,
                "doctor" => Cmd::Doctor,
                _ => Cmd::Version,
            }
        }
        "claim" => {
            let r = rest_or_help!("claim", &[]);
            Cmd::Claim {
                task: parse_id("claim", r.exactly_one("claim", "task id PNN-TNN")?)?,
            }
        }
        k @ ("ask" | "post") => {
            let r = rest_or_help!(k, &[]);
            Cmd::Post {
                text: r.text(k, "<text>")?,
                ask: k == "ask",
            }
        }
        "handoff" => {
            let r = rest_or_help!("handoff", &[opt("to", None), opt("message", Some('m'))]);
            r.none("handoff")?;
            let to = r
                .get("to")
                .map(|a| parse_id::<AgentId>("handoff", a))
                .transpose()?;
            let notes = r
                .get("message")
                .filter(|n| !n.trim().is_empty())
                .ok_or_else(|| usage_err("handoff", "missing -m <notes>"))?;
            Cmd::Handoff {
                to,
                notes: notes.to_string(),
            }
        }
        "merge" => {
            let r = rest_or_help!("merge", &[flag("dry-run", None)]);
            Cmd::Merge {
                phase: r
                    .at_most_one("merge")?
                    .map(|s| parse_id("merge", s))
                    .transpose()?,
                dry_run: r.has("dry-run"),
            }
        }
        "uninstall" => {
            let r = rest_or_help!("uninstall", &[flag("dry-run", None)]);
            r.none("uninstall")?;
            Cmd::Uninstall {
                dry_run: r.has("dry-run"),
            }
        }
        "sync" => {
            let r = rest_or_help!("sync", &[flag("quiet", Some('q'))]);
            r.none("sync")?;
            Cmd::Sync {
                quiet: r.has("quiet"),
            }
        }
        "join" => {
            let r = rest_or_help!("join", &[flag("git-hooks", None)]);
            r.none("join")?;
            Cmd::Join {
                git_hooks: r.has("git-hooks"),
            }
        }
        "hook" => {
            let r = rest_or_help!("hook", &[]);
            Cmd::Hook {
                event: r.exactly_one("hook", "<event>")?.to_string(),
            }
        }
        "githook" => {
            let name = match p.next().map_err(|e| usage_err("githook", e))? {
                Some(Long("help") | Short('h')) => return Ok(help_for("githook")),
                Some(Value(v)) => v.to_string_lossy().into_owned(),
                Some(other) => return Err(usage_err("githook", other.unexpected())),
                None => return Err(usage_err("githook", "missing hook name")),
            };
            // Everything after the name is git's, verbatim (it may look like options).
            let args = p
                .raw_args()
                .map_err(|e| usage_err("githook", e))?
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            Cmd::Githook { name, args }
        }
        "help" => {
            let r = rest_or_help!("help", &[]);
            let topic = r.pos.join(" ");
            if !topic.is_empty() && find_help(&topic).is_none() {
                return Err(Error::Usage(format!(
                    "no help for unknown command {topic:?}\n{USAGE}"
                )));
            }
            Cmd::Help {
                topic: (!topic.is_empty()).then_some(topic),
            }
        }
        other => return Err(Error::Usage(format!("unknown command {other:?}\n{USAGE}"))),
    };
    Ok(cmd)
}

// MARK: Entry point

/// The exit code for an error: 2 usage, 3 conflict, 1 everything else.
fn exit_code(e: &Error) -> i32 {
    match e {
        Error::Usage(_) => 2,
        Error::Conflict(_) => 3,
        _ => 1,
    }
}

fn report_error(e: &Error) {
    let _ = writeln!(std::io::stderr(), "breaker: {e}");
}

/// Runs the CLI with `args` (without argv[0]); returns the process exit code.
pub fn run(args: Vec<OsString>) -> i32 {
    // Fast path: Claude hooks run on every tool call. Nothing here parses config, runs git
    // or touches the network, and every failure exits 0.
    if args.first().is_some_and(|a| a == "hook")
        && !args
            .get(1)
            .is_some_and(|a| a == "--help" || a == "-h" || a == "help")
    {
        return hook_cli(args.get(1));
    }
    let mut out = std::io::stdout().lock();
    let result = parse(args).and_then(|cmd| execute(cmd, &mut out));
    let _ = out.flush();
    match result {
        Ok(code) => code,
        Err(e) => {
            report_error(&e);
            exit_code(&e)
        }
    }
}

macro_rules! w {
    ($out:expr, $($t:tt)*) => {{
        let _ = writeln!($out, $($t)*);
    }};
}

fn env_var(k: &str) -> Option<String> {
    std::env::var(k).ok()
}

fn cwd() -> Result<PathBuf> {
    std::env::current_dir()
        .map_err(|e| Error::Other(format!("can't read the current directory: {e}")))
}

fn execute(cmd: Cmd, out: &mut dyn Write) -> Result<i32> {
    match cmd {
        Cmd::Help { topic } => {
            let _ = write!(out, "{}", help_text(topic.as_deref())?);
            Ok(0)
        }
        Cmd::Version => {
            w!(out, "{}", version_line());
            Ok(0)
        }
        Cmd::Hook { event } => Ok(hook_cli(Some(&OsString::from(event)))),
        Cmd::Githook { name, args } => Ok(githook_cli(&name, &args)),
        Cmd::Lint { commit: None } => lint_at(&cwd()?, out),
        Cmd::Lint { commit: Some(src) } => {
            let msg = read_commit_message(&src, &mut std::io::stdin().lock())?;
            Ok(lint_commit_message(&msg, out))
        }
        Cmd::Init { dry_run } => init_cmd(&cwd()?, dry_run, out),
        Cmd::Uninstall { dry_run } => uninstall_cmd(&cwd()?, dry_run, out),
        Cmd::Doctor => Ok(doctor_at(&cwd()?, &env_var, out)),
        other => {
            let ctx = build_ctx_at(&cwd()?, &env_var)?;
            run_with_ctx(&ctx, other, out)
        }
    }
}

fn run_with_ctx(ctx: &Ctx, cmd: Cmd, out: &mut dyn Write) -> Result<i32> {
    match cmd {
        Cmd::PhaseNew { title } => {
            let id = workflow::phase_new(ctx, &title)?;
            w!(out, "created phase {id}: {title}");
            w!(
                out,
                "next: breaker task new \"<title>\" --phase {id} (one per task), then breaker plan publish {id}"
            );
        }
        Cmd::TaskNew { title, phase } => {
            let id = workflow::task_new(ctx, phase, &title)?;
            let path = plan::load(&ctx.repo_root)
                .ok()
                .and_then(|ps| plan::find_task(&ps, id).map(|t| t.path.clone()));
            match path {
                Some(p) => w!(
                    out,
                    "created task {id}: {title} ({})",
                    rel(&p, &ctx.repo_root)
                ),
                None => w!(out, "created task {id}: {title}"),
            }
            w!(
                out,
                "fill in its Goal, Context, Acceptance and areas, then: breaker plan publish {phase}"
            );
        }
        Cmd::PlanPublish { phase } => {
            let issues = workflow::plan_publish(ctx, phase)?;
            if issues.is_empty() {
                w!(out, "phase {phase}: every task already has an issue");
            } else {
                let list: Vec<String> = issues.iter().map(|n| format!("#{n}")).collect();
                w!(
                    out,
                    "phase {phase}: published {} task issue(s): {}",
                    issues.len(),
                    list.join(", ")
                );
            }
        }
        Cmd::Next => print_claimed(out, &workflow::next(ctx)?),
        Cmd::Claim { task } => print_claimed(out, &workflow::claim(ctx, task)?),
        Cmd::Ready => {
            let id = workflow::ready(ctx)?;
            w!(
                out,
                "{id} is ready: pushed {} as one commit.",
                crate::model::task_branch(id)
            );
            w!(out, "Stop here: a person lands it with `breaker merge`.");
        }
        Cmd::Post { text, ask } => {
            workflow::post(ctx, &text, ask)?;
            w!(out, "{}", if ask { "asked" } else { "posted" });
        }
        Cmd::Handoff { to, notes } => {
            workflow::handoff(ctx, to.clone(), &notes)?;
            match to {
                Some(a) => w!(
                    out,
                    "handed off (suggested: {a}; they still need to claim it)"
                ),
                None => w!(out, "handed off; the task is free to claim"),
            }
        }
        Cmd::Release => {
            workflow::release(ctx)?;
            w!(out, "released; the task is free to claim");
        }
        Cmd::Status => {
            let s = workflow::status(ctx)?;
            let _ = write!(out, "{s}");
            if !s.ends_with('\n') {
                w!(out, "");
            }
        }
        Cmd::Merge { phase, dry_run } => {
            let report = match phase {
                Some(p) => merge::merge_phase(ctx, p, dry_run)?,
                None => merge::merge_ready(ctx, dry_run)?,
            };
            print_merge(out, &report);
        }
        Cmd::Sync { quiet } => {
            let phases = plan::load(&ctx.repo_root)?;
            let r = sync::sync(&*ctx.forge, &ctx.store, &phases, &ctx.config, clock::now())?;
            if !quiet {
                if r.skipped {
                    w!(out, "sync: another sync is running; skipped");
                } else {
                    w!(
                        out,
                        "synced {} task(s), {} new event(s), posted {} queued comment(s){}",
                        r.tasks,
                        r.new_events,
                        r.posted,
                        if r.read_only {
                            " (read-only: no GitHub token; see `breaker doctor`)"
                        } else {
                            ""
                        }
                    );
                }
            }
        }
        Cmd::Join { git_hooks } => join_cmd(ctx, git_hooks, out)?,
        // Routed in `execute`; handled rather than panicking.
        other => return execute(other, out),
    }
    Ok(0)
}

fn print_claimed(out: &mut dyn Write, c: &workflow::Claimed) {
    w!(out, "claimed {} (#{})", c.task, c.issue);
    w!(out, "branch:   {}", c.branch);
    w!(out, "worktree: {}", c.worktree.display());
    w!(
        out,
        "Work only in that worktree and within the task's areas; finish with `breaker ready`."
    );
}

fn print_merge(out: &mut dyn Write, r: &MergeReport) {
    let verb = if r.dry_run { "would land" } else { "landed" };
    let ids = |v: &[TaskId]| {
        v.iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    if r.dry_run {
        w!(out, "dry run: nothing was changed");
    }
    if r.landed.is_empty() {
        w!(out, "{verb}: nothing");
    } else {
        w!(out, "{verb}: {}", ids(&r.landed));
    }
    for (t, why) in &r.blocked {
        w!(out, "blocked {t}: {}", first_line(why));
    }
    if !r.pushed.is_empty() {
        let verb = if r.dry_run { "would push" } else { "pushed" };
        w!(out, "{verb}: {}", r.pushed.join(", "));
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or("").trim()
}

fn rel(p: &Path, root: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

// MARK: Hook fast path

/// `breaker hook <event>`: reads stdin fully, prints the handler's output, exits 0.
fn hook_cli(event: Option<&OsString>) -> i32 {
    // A panic must never print a backtrace into Claude's transcript.
    std::panic::set_hook(Box::new(|_| {}));
    let mut input = Vec::new();
    let _ = std::io::stdin().lock().read_to_end(&mut input);
    let event = event
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (out, code) = hook_main(&event, &input, hook_env);
    if !out.is_empty() {
        let mut so = std::io::stdout().lock();
        let _ = so.write_all(out.as_bytes());
        let _ = so.flush();
    }
    code
}

/// The testable core of the hook path. `make_env` is called only for a known event.
/// Never panics; always returns exit code 0.
fn hook_main(event: &str, input: &[u8], make_env: impl FnOnce() -> HookEnv) -> (String, i32) {
    let out = catch_unwind(AssertUnwindSafe(|| {
        let ev: HookEvent = event.parse().ok()?;
        let input = String::from_utf8_lossy(input);
        let env = make_env();
        Some(hooks::run(ev, &input, &env).0)
    }));
    (out.ok().flatten().unwrap_or_default(), 0)
}

fn hook_env() -> HookEnv {
    let project_dir = std::env::var_os("CLAUDE_PROJECT_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let base = project_dir.clone().or_else(|| std::env::current_dir().ok());
    let handle = base
        .as_deref()
        .and_then(store::find_common_dir)
        .and_then(|c| read_cached_handle(&c.join("breaker")))
        .or_else(|| env_handle(&env_var))
        .unwrap_or_else(|| "user".into());
    HookEnv {
        project_dir,
        now: clock::now(),
        handle,
        exe: std::env::current_exe().ok(),
    }
}

// MARK: Identity

/// Slugs a name into an agent handle part: lowercase `[a-z0-9._-]`, other characters become
/// `-`, runs of `-` collapse, starts alphanumeric, at most 32 chars. None if nothing is left.
fn slug_handle(name: &str) -> Option<String> {
    let mut s = String::new();
    for c in name.trim().chars() {
        let c = c.to_ascii_lowercase();
        let c = if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '_' {
            c
        } else {
            '-'
        };
        if c == '-' && (s.is_empty() || s.ends_with('-')) {
            continue;
        }
        s.push(c);
    }
    let s = s.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
    let s: String = s.chars().take(32).collect();
    let s = s.trim_end_matches('-').to_string();
    (!s.is_empty()).then_some(s)
}

fn env_handle(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    env("USER")
        .and_then(|u| slug_handle(&u))
        .or_else(|| env("USERNAME").and_then(|u| slug_handle(&u)))
}

/// The handle from `git config user.name`, else `$USER`/`$USERNAME`, else `user`.
fn cold_handle(git: &Git, env: &dyn Fn(&str) -> Option<String>) -> String {
    git.run(&["config", "user.name"])
        .ok()
        .and_then(|n| slug_handle(&n))
        .or_else(|| env_handle(env))
        .unwrap_or_else(|| "user".into())
}

fn read_cached_handle(store_dir: &Path) -> Option<String> {
    let t = std::fs::read_to_string(store_dir.join(HANDLE_FILE)).ok()?;
    let t = t.trim();
    slug_handle(t).filter(|s| s == t)
}

/// Best-effort atomic write of the handle cache; skipped when unchanged.
fn cache_handle(store_dir: &Path, handle: &str) {
    if read_cached_handle(store_dir).as_deref() == Some(handle) {
        return;
    }
    let tmp = store_dir.join(format!(".{HANDLE_FILE}.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, format!("{handle}\n")).is_ok()
        && std::fs::rename(&tmp, store_dir.join(HANDLE_FILE)).is_err()
    {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// `BREAKER_AGENT`, else this worktree's registered session, else `<handle>/human`.
fn resolve_agent(
    env_agent: Option<String>,
    session: Option<AgentId>,
    handle: &str,
) -> Result<AgentId> {
    if let Some(a) = env_agent.filter(|a| !a.trim().is_empty()) {
        return a
            .trim()
            .parse()
            .map_err(|e| Error::Usage(format!("BREAKER_AGENT: {e}")));
    }
    if let Some(s) = session {
        return Ok(s);
    }
    format!("{handle}/human").parse()
}

// MARK: Context

/// The primary checkout from `git worktree list --porcelain`: the first entry, unless it's
/// a bare repo.
fn parse_primary_worktree(porcelain: &str) -> Option<PathBuf> {
    let mut lines = porcelain.lines();
    let first = lines.next()?.strip_prefix("worktree ")?;
    for l in lines {
        if l.is_empty() {
            break;
        }
        if l == "bare" {
            return None;
        }
    }
    (!first.is_empty()).then(|| PathBuf::from(first))
}

/// The primary checkout's root: first entry of the worktree list; else the parent of a
/// `.git` common dir; else `toplevel`.
fn primary_checkout(git: &Git, common: &Path, toplevel: &Path) -> PathBuf {
    if let Some(p) = git
        .run(&["worktree", "list", "--porcelain"])
        .ok()
        .and_then(|o| parse_primary_worktree(&o))
    {
        return p;
    }
    if common.file_name().is_some_and(|n| n == ".git") {
        if let Some(parent) = common.parent() {
            return parent.to_path_buf();
        }
    }
    toplevel.to_path_buf()
}

struct Located {
    git: Git,
    toplevel: PathBuf,
    common: PathBuf,
    repo_root: PathBuf,
}

fn locate(cwd: &Path) -> Result<Located> {
    let git = Git::new(cwd);
    let toplevel = git.toplevel().map_err(|_| {
        Error::Other(format!(
            "{} is not inside a git repository; cd into one (or `git init`)",
            cwd.display()
        ))
    })?;
    let common = git.common_dir()?;
    let common = crate::paths::canonicalize(&common).unwrap_or(common);
    let repo_root = primary_checkout(&git, &common, &toplevel);
    Ok(Located {
        git,
        toplevel,
        common,
        repo_root,
    })
}

/// A forge for an `origin` that isn't on the configured GitHub host: every call explains.
struct NoForge(String);

impl NoForge {
    fn err<T>(&self) -> Result<T> {
        Err(Error::Other(self.0.clone()))
    }
}

impl Forge for NoForge {
    fn list_issues(&self, _: &str) -> Result<Vec<Issue>> {
        self.err()
    }
    fn list_comments(&self, _: u64) -> Result<Vec<Comment>> {
        self.err()
    }
    fn get_issue(&self, _: u64) -> Result<Issue> {
        self.err()
    }
    fn create_issue(&self, _: &str, _: &str, _: &[String], _: Option<u64>) -> Result<Issue> {
        self.err()
    }
    fn comment(&self, _: u64, _: &str) -> Result<Comment> {
        self.err()
    }
    fn set_labels(&self, _: u64, _: &[String]) -> Result<()> {
        self.err()
    }
    fn close_issue(&self, _: u64) -> Result<()> {
        self.err()
    }
    fn ensure_label(&self, _: &str, _: &str, _: &str) -> Result<()> {
        self.err()
    }
    fn create_milestone(&self, _: &str) -> Result<u64> {
        self.err()
    }
    fn close_milestone(&self, _: u64) -> Result<()> {
        self.err()
    }
    fn login(&self) -> Option<String> {
        None
    }
}

fn origin_slug(git: &Git, cfg: &Config) -> Option<RepoSlug> {
    git.remote_url("origin")
        .and_then(|u| RepoSlug::from_remote_url(&u, &cfg.github_host))
}

fn no_github_message(cfg: &Config) -> String {
    format!(
        "origin is not a {host} repository; breaker coordinates through GitHub Issues \
         (set origin to https://{host}/OWNER/NAME.git, or github_host in .breaker/config)",
        host = cfg.github_host
    )
}

fn make_forge(git: &Git, cfg: &Config, env: &dyn Fn(&str) -> Option<String>) -> Box<dyn Forge> {
    match origin_slug(git, cfg) {
        Some(slug) => {
            let cred = auth::find(git, &cfg.github_host, env);
            Box::new(GitHub::new(slug, &cfg.github_host, cred))
        }
        None => Box::new(NoForge(no_github_message(cfg))),
    }
}

/// Builds the shared command context for a process whose current directory is `cwd`.
fn build_ctx_at(cwd: &Path, env: &dyn Fn(&str) -> Option<String>) -> Result<Ctx> {
    let loc = locate(cwd)?;
    let config = Config::load(&loc.repo_root)?;
    let store = Store::open(&loc.common)?;
    let handle = cold_handle(&loc.git, env);
    cache_handle(&store.dir, &handle);
    let session = store
        .session_for_worktree(&loc.toplevel)
        .ok()
        .flatten()
        .map(|s| s.agent);
    let agent = resolve_agent(env("BREAKER_AGENT"), session, &handle)?;
    let forge = make_forge(&loc.git, &config, env);
    Ok(Ctx {
        repo_root: loc.repo_root,
        git: loc.git,
        forge,
        store,
        config,
        agent,
    })
}

// MARK: Local-only commands

/// Reads a commit message from `src` (a path, or `-` for `stdin`), at most 1 MiB.
fn read_commit_message(src: &str, stdin: &mut dyn std::io::Read) -> Result<String> {
    use std::io::Read;
    const MAX: u64 = 1 << 20;
    let mut buf = Vec::new();
    if src == "-" {
        stdin.take(MAX + 1).read_to_end(&mut buf)?;
    } else {
        let f = std::fs::File::open(src)
            .map_err(|e| Error::Usage(format!("can't read commit message {src}: {e}")))?;
        f.take(MAX + 1).read_to_end(&mut buf)?;
    }
    if buf.len() as u64 > MAX {
        return Err(Error::Usage("commit message is larger than 1 MiB".into()));
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn lint_commit_message(msg: &str, out: &mut dyn Write) -> i32 {
    let problems = crate::commit::lint(msg);
    for p in &problems {
        w!(out, "{}: {}", p.rule, p.message);
    }
    if problems.is_empty() {
        w!(out, "commit message: ok");
        0
    } else {
        w!(
            out,
            "commit message: {} problem(s); see .breaker/STRUCTURE.md, \"Commit messages\"",
            problems.len()
        );
        1
    }
}

fn lint_at(cwd: &Path, out: &mut dyn Write) -> Result<i32> {
    let root = locate(cwd)?.toplevel;
    let phases = plan::load(&root)?;
    let issues = plan::lint(&phases);
    for i in &issues {
        w!(out, "{}: {}: {}", rel(&i.path, &root), i.rule, i.message);
    }
    if issues.is_empty() {
        let tasks: usize = phases.iter().map(|p| p.tasks.len()).sum();
        w!(out, "lint: ok ({} phase(s), {tasks} task(s))", phases.len());
        Ok(0)
    } else {
        w!(
            out,
            "lint: {} problem(s); see .breaker/STRUCTURE.md",
            issues.len()
        );
        Ok(1)
    }
}

fn print_scaffold_report(out: &mut dyn Write, r: &scaffold::Report, root: &Path, dry_run: bool) {
    let (wrote, removed) = if dry_run {
        ("would write", "would remove")
    } else {
        ("wrote", "removed")
    };
    for p in &r.written {
        w!(out, "{wrote:<12} {}", rel(p, root));
    }
    for p in &r.removed {
        w!(out, "{removed:<12} {}", rel(p, root));
    }
    if !r.unchanged.is_empty() {
        w!(out, "{:<12} {} file(s)", "unchanged", r.unchanged.len());
    }
    for n in &r.notes {
        w!(out, "note: {n}");
    }
}

fn init_cmd(cwd: &Path, dry_run: bool, out: &mut dyn Write) -> Result<i32> {
    let git = Git::new(cwd);
    let root = git.toplevel().map_err(|_| {
        Error::Other(format!(
            "{} is not inside a git repository; run `git init` first",
            cwd.display()
        ))
    })?;
    let (checksums, dev_note) = match release::fetch_checksums(VERSION) {
        Ok(c) => (Some(c), None),
        Err(e) => (
            None,
            Some(format!(
                "no release checksums for v{VERSION} ({e}); scaffolded as a dev build: the \
                 launcher uses $BREAKER_BIN or a `breaker` on PATH"
            )),
        ),
    };
    let report = scaffold::init(&scaffold::InitOptions {
        repo_root: root.clone(),
        checksums,
        dry_run,
    })?;
    print_scaffold_report(out, &report, &root, dry_run);
    if let Some(n) = dev_note {
        w!(out, "note: {n}");
    }
    if dry_run {
        w!(out, "dry run: nothing was written");
        return Ok(0);
    }
    match build_ctx_at(cwd, &env_var) {
        Ok(ctx) if ctx.forge.can_write() => match workflow::ensure_labels(&ctx) {
            Ok(()) => w!(out, "labels: breaker labels are in place on GitHub"),
            Err(e) => w!(out, "labels: not created ({e}); re-run `breaker` to retry"),
        },
        Ok(_) => w!(
            out,
            "labels: skipped (read-only or no GitHub origin); `breaker doctor` names the fix, then re-run `breaker`"
        ),
        Err(e) => w!(out, "labels: skipped ({e})"),
    }
    if !report.written.is_empty() {
        w!(out, "Review the changes, then commit them:");
        w!(
            out,
            "  git add .breaker AGENTS.md CLAUDE.md .claude/settings.json .gitignore"
        );
        w!(out, "  git commit -m \"Add breaker\"");
    } else {
        w!(out, "breaker is up to date in this repo");
    }
    Ok(0)
}

fn uninstall_cmd(cwd: &Path, dry_run: bool, out: &mut dyn Write) -> Result<i32> {
    let git = Git::new(cwd);
    let root = git
        .toplevel()
        .map_err(|_| Error::Other(format!("{} is not inside a git repository", cwd.display())))?;
    let report = scaffold::uninstall(&root, dry_run)?;
    print_scaffold_report(out, &report, &root, dry_run);
    if dry_run {
        w!(
            out,
            "dry run: nothing was removed (installed git hooks would be removed too)"
        );
        return Ok(0);
    }
    match githooks::uninstall(&git) {
        Ok(lines) => {
            for l in lines {
                w!(out, "git hooks: {l}");
            }
        }
        Err(e) => w!(out, "git hooks: couldn't remove ({e})"),
    }
    w!(
        out,
        "Kept .breaker/phases and .breaker/config. Review and commit the removal."
    );
    Ok(0)
}

/// `breaker githook <name> [args]`: delegates to `githooks::run`, which returns
/// `githooks::VIOLATION_EXIT` (3) to block and 0 otherwise (fail open). The installed hook
/// scripts block on exactly that status. Only pre-push gets git's stdin.
fn githook_cli(name: &str, args: &[String]) -> i32 {
    let Ok(dir) = std::env::current_dir() else {
        return 0;
    };
    let mut stdin = String::new();
    if name == "pre-push" {
        let _ = std::io::stdin().lock().read_to_string(&mut stdin);
    }
    githooks::run(&Git::new(dir), name, args, &stdin)
}

fn join_cmd(ctx: &Ctx, git_hooks: bool, out: &mut dyn Write) -> Result<()> {
    if !ctx.repo_root.join(".breaker").is_dir() {
        return Err(Error::Other(
            "breaker isn't set up in this repo yet; run `breaker` and commit the result".into(),
        ));
    }
    w!(out, "agent: {}", ctx.agent);
    let synced = plan::load(&ctx.repo_root)
        .and_then(|ph| sync::sync(&*ctx.forge, &ctx.store, &ph, &ctx.config, clock::now()));
    match synced {
        Ok(r) if r.read_only => w!(
            out,
            "sync: {} task(s) (read-only: `breaker doctor` names the fix)",
            r.tasks
        ),
        Ok(r) => w!(
            out,
            "sync: {} task(s), {} new event(s)",
            r.tasks,
            r.new_events
        ),
        Err(e) => w!(out, "sync: failed ({e}); retry with `breaker sync`"),
    }
    if git_hooks {
        for l in githooks::install(&ctx.git)? {
            w!(out, "git hooks: {l}");
        }
    } else {
        w!(
            out,
            "tip: `breaker join --git-hooks` adds commit/push checks (recommended for Codex)"
        );
    }
    Ok(())
}

// MARK: Doctor

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Level {
    Ok,
    Info,
    Warn,
    Fail,
}

#[derive(Debug)]
struct Check {
    level: Level,
    name: &'static str,
    detail: String,
    fix: Option<String>,
}

fn check(level: Level, name: &'static str, detail: impl Into<String>) -> Check {
    Check {
        level,
        name,
        detail: detail.into(),
        fix: None,
    }
}

impl Check {
    fn fix(mut self, f: impl Into<String>) -> Check {
        self.fix = Some(f.into());
        self
    }
}

fn ago(secs: i64) -> String {
    let s = secs.max(0);
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

fn doctor_at(cwd: &Path, env: &dyn Fn(&str) -> Option<String>, out: &mut dyn Write) -> i32 {
    let checks = doctor_checks(cwd, env);
    for c in &checks {
        let tag = match c.level {
            Level::Ok => "ok",
            Level::Info => "--",
            Level::Warn => "warn",
            Level::Fail => "FAIL",
        };
        w!(out, "{tag:<4}  {:<11} {}", c.name, c.detail);
        if let Some(f) = &c.fix {
            w!(out, "{:<17} fix: {f}", "");
        }
    }
    let fails = checks.iter().filter(|c| c.level == Level::Fail).count();
    let warns = checks.iter().filter(|c| c.level == Level::Warn).count();
    if fails == 0 {
        w!(out, "doctor: {warns} warning(s), no failures");
        0
    } else {
        w!(out, "doctor: {fails} failure(s), {warns} warning(s)");
        1
    }
}

fn is_executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

fn file_contains(p: &Path, needle: &str) -> bool {
    std::fs::read_to_string(p).is_ok_and(|t| t.contains(needle))
}

/// Scaffold files missing or incomplete under `root` (relative names).
fn scaffold_missing(root: &Path) -> Vec<&'static str> {
    let mut m = vec![];
    if !is_executable(&root.join(".breaker/bin/breaker")) {
        m.push(".breaker/bin/breaker");
    }
    if !root.join(".breaker/bin/checksums").is_file() {
        m.push(".breaker/bin/checksums");
    }
    if !root.join(".breaker/STRUCTURE.md").is_file() {
        m.push(".breaker/STRUCTURE.md");
    }
    if !root.join(plan::PHASES_DIR).is_dir() {
        m.push(".breaker/phases/");
    }
    let agents = root.join("AGENTS.md");
    if !(file_contains(&agents, scaffold::BEGIN) && file_contains(&agents, scaffold::END)) {
        m.push("AGENTS.md (breaker block)");
    }
    if !file_contains(&root.join("CLAUDE.md"), scaffold::BEGIN) {
        m.push("CLAUDE.md (breaker block)");
    }
    if !file_contains(
        &root.join(".claude/settings.json"),
        ".breaker/bin/breaker hook",
    ) {
        m.push(".claude/settings.json (breaker hooks)");
    }
    m
}

fn checksums_check(root: &Path) -> Check {
    let path = root.join(".breaker/bin/checksums");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return check(Level::Fail, "launcher", "no .breaker/bin/checksums").fix("run `breaker`");
    };
    if text.trim() == "dev" {
        return check(
            Level::Warn,
            "launcher",
            "dev build pinned: the launcher runs $BREAKER_BIN or a `breaker` on PATH",
        )
        .fix("re-run `breaker` with a released binary to pin checksums");
    }
    if let Err(e) = release::validate_checksums(&text) {
        return check(
            Level::Fail,
            "launcher",
            format!("checksums are invalid: {e}"),
        )
        .fix("re-run `breaker` to rewrite them");
    }
    let pinned = release::checksums_version(&text).unwrap_or("?");
    let target = release::current_target();
    if !release::is_supported(target) {
        return check(
            Level::Warn,
            "launcher",
            format!("pins v{pinned}, but no release binary exists for this platform ({target})"),
        )
        .fix("set BREAKER_BIN to a breaker you built");
    }
    if pinned != VERSION {
        return check(
            Level::Info,
            "launcher",
            format!("repo pins v{pinned}; this binary is v{VERSION}"),
        );
    }
    check(
        Level::Ok,
        "launcher",
        format!("pins v{pinned}, checksum for {target} present"),
    )
}

fn credential_label(src: Source, env: &dyn Fn(&str) -> Option<String>) -> String {
    match src {
        Source::Env => {
            let var = ["BREAKER_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"]
                .into_iter()
                .find(|k| env(k).is_some_and(|v| !v.trim().is_empty()))
                .unwrap_or("environment");
            format!("token from ${var}")
        }
        Source::GitCredential => "git's stored login (git credential fill)".into(),
        Source::GhCli => "gh's login (gh auth token)".into(),
    }
}

fn hooks_dir(git: &Git, toplevel: &Path, common: &Path) -> PathBuf {
    match git.run(&["config", "--get", "core.hooksPath"]) {
        Ok(p) if !p.trim().is_empty() => {
            let p = PathBuf::from(p.trim());
            if p.is_absolute() {
                p
            } else {
                toplevel.join(p)
            }
        }
        _ => common.join("hooks"),
    }
}

fn github_checks(
    v: &mut Vec<Check>,
    git: &Git,
    config: &Config,
    slug: RepoSlug,
    env: &dyn Fn(&str) -> Option<String>,
) {
    v.push(check(Level::Ok, "origin", slug.to_string()));
    let cred = auth::find(git, &config.github_host, env);
    let src = cred.as_ref().map(|c| c.source);
    match src {
        Some(s) => v.push(check(Level::Ok, "credential", credential_label(s, env))),
        None => v.push(
            check(
                Level::Warn,
                "credential",
                "none found: read-only (can't claim or post)",
            )
            .fix(format!(
                "export GITHUB_TOKEN=<token>, or store an HTTPS login for {} (push once over HTTPS)",
                config.github_host
            )),
        ),
    }
    let gh = GitHub::new(slug, &config.github_host, cred);
    let reachable = gh.list_issues(LABEL_BREAKER);
    let ok = reachable.is_ok();
    match reachable {
        Ok(issues) => v.push(check(
            Level::Ok,
            "github",
            format!("API reachable; {} breaker issue(s)", issues.len()),
        )),
        Err(e) => {
            let fix = match &e {
                Error::Http { status: 401, .. } => "the credential was rejected: replace the token",
                Error::Http { status: 404, .. } => {
                    "check the origin URL, and that the token can see this repo"
                }
                Error::Network(_) => "check your network or proxy",
                _ => "retry; if it persists, check https://www.githubstatus.com",
            };
            v.push(check(Level::Fail, "github", e.to_string()).fix(fix));
        }
    }
    // A login failure only means a rejected token when the API itself answered.
    if let (Some(s), true) = (src, ok) {
        match gh.login() {
            Some(l) => v.push(check(Level::Ok, "account", format!("signed in as {l}"))),
            None => v.push(
                check(
                    Level::Fail,
                    "account",
                    format!("GitHub didn't accept the {}", credential_label(s, env)),
                )
                .fix("replace the token (it may be expired or lack access to this repo)"),
            ),
        }
    }
    v.push(check(
        Level::Info,
        "labels",
        "not checked here; `breaker` (re)creates any missing breaker:* labels",
    ));
}

fn doctor_checks(cwd: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<Check> {
    let mut v = vec![check(Level::Info, "breaker", version_line())];
    let loc = match locate(cwd) {
        Ok(l) => l,
        Err(e) => {
            v.push(
                check(Level::Fail, "repo", e.to_string()).fix("cd into your repo (or `git init`)"),
            );
            return v;
        }
    };
    v.push(check(Level::Ok, "repo", loc.toplevel.display().to_string()));

    let config = match Config::load(&loc.repo_root) {
        Ok(c) => {
            v.push(check(
                Level::Ok,
                "config",
                format!(
                    "base {}, tests: {}",
                    c.base_branch,
                    c.test_command.as_deref().unwrap_or("none")
                ),
            ));
            c
        }
        Err(e) => {
            v.push(
                check(Level::Fail, "config", e.to_string())
                    .fix("fix .breaker/config (or delete it to use the defaults)"),
            );
            Config::default()
        }
    };

    let missing = scaffold_missing(&loc.toplevel);
    if missing.is_empty() {
        v.push(check(Level::Ok, "scaffold", "all breaker files present"));
    } else {
        v.push(
            check(
                Level::Fail,
                "scaffold",
                format!("missing: {}", missing.join(", ")),
            )
            .fix("run `breaker`, review, and commit"),
        );
    }
    v.push(checksums_check(&loc.toplevel));

    match origin_slug(&loc.git, &config) {
        None => v.push(
            check(Level::Fail, "origin", no_github_message(&config)).fix(format!(
                "git remote set-url origin https://{}/OWNER/NAME.git",
                config.github_host
            )),
        ),
        Some(slug) => github_checks(&mut v, &loc.git, &config, slug, env),
    }

    match Store::open(&loc.common) {
        Ok(store) => {
            let snap = store.read_snapshot().unwrap_or_default();
            let live = store.sessions().map(|s| s.len()).unwrap_or(0);
            if snap.synced_at == 0 {
                v.push(
                    check(
                        Level::Warn,
                        "store",
                        format!("never synced; {live} session(s)"),
                    )
                    .fix("breaker sync"),
                );
            } else {
                v.push(check(
                    Level::Ok,
                    "store",
                    format!(
                        "synced {} ago; {} task(s); {live} session(s)",
                        ago(clock::now() - snap.synced_at),
                        snap.tasks.len()
                    ),
                ));
            }
        }
        Err(e) => v.push(check(Level::Fail, "store", e.to_string()).fix(format!(
            "check permissions on {}",
            loc.common.join("breaker").display()
        ))),
    }

    let dir = hooks_dir(&loc.git, &loc.toplevel, &loc.common);
    let ours = |n: &str| file_contains(&dir.join(n), "githook");
    match (ours("pre-commit"), ours("pre-push")) {
        (true, true) => v.push(check(Level::Ok, "git hooks", "installed")),
        (false, false) => v.push(
            check(Level::Info, "git hooks", "not installed (optional)")
                .fix("breaker join --git-hooks  (commit/push checks; recommended for Codex)"),
        ),
        _ => v.push(
            check(Level::Warn, "git hooks", "only partly installed")
                .fix("breaker join --git-hooks"),
        ),
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Vec<OsString> {
        a.iter().map(OsString::from).collect()
    }

    fn p(a: &[&str]) -> Result<Cmd> {
        parse(args(a))
    }

    fn tid(s: &str) -> TaskId {
        s.parse().unwrap()
    }

    #[test]
    fn parses_every_command() {
        let agent: AgentId = "arnav/agent-2".parse().unwrap();
        let table: Vec<(&[&str], Cmd)> = vec![
            (&[], Cmd::Init { dry_run: false }),
            (&["init"], Cmd::Init { dry_run: false }),
            (&["init", "--dry-run"], Cmd::Init { dry_run: true }),
            (
                &["phase", "new", "Auth"],
                Cmd::PhaseNew {
                    title: "Auth".into(),
                },
            ),
            (
                &["phase", "new", "User", "auth"],
                Cmd::PhaseNew {
                    title: "User auth".into(),
                },
            ),
            (
                &["task", "new", "Login endpoint", "--phase", "P02"],
                Cmd::TaskNew {
                    title: "Login endpoint".into(),
                    phase: PhaseId(2),
                },
            ),
            (
                &["task", "new", "--phase=p03", "Refresh"],
                Cmd::TaskNew {
                    title: "Refresh".into(),
                    phase: PhaseId(3),
                },
            ),
            (
                &["task", "new", "-p", "P01", "x"],
                Cmd::TaskNew {
                    title: "x".into(),
                    phase: PhaseId(1),
                },
            ),
            (
                &["plan", "publish", "P02"],
                Cmd::PlanPublish { phase: PhaseId(2) },
            ),
            (&["lint"], Cmd::Lint { commit: None }),
            (
                &["lint", "--commit", "-"],
                Cmd::Lint {
                    commit: Some("-".into()),
                },
            ),
            (&["next"], Cmd::Next),
            (
                &["claim", "P02-T03"],
                Cmd::Claim {
                    task: tid("P02-T03"),
                },
            ),
            (&["ready"], Cmd::Ready),
            (
                &["post", "hello", "world"],
                Cmd::Post {
                    text: "hello world".into(),
                    ask: false,
                },
            ),
            (
                &["ask", "which db?"],
                Cmd::Post {
                    text: "which db?".into(),
                    ask: true,
                },
            ),
            (
                &["post", "--", "-x is a flag"],
                Cmd::Post {
                    text: "-x is a flag".into(),
                    ask: false,
                },
            ),
            (
                &["handoff", "-m", "half done"],
                Cmd::Handoff {
                    to: None,
                    notes: "half done".into(),
                },
            ),
            (
                &["handoff", "--to", "arnav/agent-2", "--message=see notes"],
                Cmd::Handoff {
                    to: Some(agent),
                    notes: "see notes".into(),
                },
            ),
            (&["release"], Cmd::Release),
            (&["status"], Cmd::Status),
            (
                &["merge"],
                Cmd::Merge {
                    phase: None,
                    dry_run: false,
                },
            ),
            (
                &["merge", "--dry-run"],
                Cmd::Merge {
                    phase: None,
                    dry_run: true,
                },
            ),
            (
                &["merge", "P02", "--dry-run"],
                Cmd::Merge {
                    phase: Some(PhaseId(2)),
                    dry_run: true,
                },
            ),
            (&["doctor"], Cmd::Doctor),
            (&["uninstall"], Cmd::Uninstall { dry_run: false }),
            (
                &["uninstall", "--dry-run"],
                Cmd::Uninstall { dry_run: true },
            ),
            (&["sync"], Cmd::Sync { quiet: false }),
            (&["sync", "-q"], Cmd::Sync { quiet: true }),
            (&["sync", "--quiet"], Cmd::Sync { quiet: true }),
            (
                &["hook", "pre-tool"],
                Cmd::Hook {
                    event: "pre-tool".into(),
                },
            ),
            (
                &["githook", "pre-push", "origin", "--weird", "https://x"],
                Cmd::Githook {
                    name: "pre-push".into(),
                    args: vec!["origin".into(), "--weird".into(), "https://x".into()],
                },
            ),
            (
                &["githook", "pre-commit"],
                Cmd::Githook {
                    name: "pre-commit".into(),
                    args: vec![],
                },
            ),
            (&["version"], Cmd::Version),
            (&["--version"], Cmd::Version),
            (&["-V"], Cmd::Version),
            (&["join"], Cmd::Join { git_hooks: false }),
            (&["join", "--git-hooks"], Cmd::Join { git_hooks: true }),
            (&["help"], Cmd::Help { topic: None }),
            (&["--help"], Cmd::Help { topic: None }),
            (&["-h"], Cmd::Help { topic: None }),
            (
                &["help", "merge"],
                Cmd::Help {
                    topic: Some("merge".into()),
                },
            ),
            (
                &["help", "phase", "new"],
                Cmd::Help {
                    topic: Some("phase new".into()),
                },
            ),
        ];
        for (a, want) in table {
            assert_eq!(p(a).unwrap(), want, "{a:?}");
        }
    }

    #[test]
    fn help_flag_on_every_command() {
        for (a, key) in [
            (&["init", "--help"][..], "init"),
            (&["phase", "--help"], "phase new"),
            (&["phase", "new", "-h"], "phase new"),
            (&["task", "new", "--help"], "task new"),
            (&["plan", "-h"], "plan publish"),
            (&["lint", "--help"], "lint"),
            (&["next", "--help"], "next"),
            (&["claim", "-h"], "claim"),
            (&["ready", "--help"], "ready"),
            (&["ask", "--help"], "ask"),
            (&["post", "--help"], "post"),
            (&["handoff", "--help"], "handoff"),
            (&["release", "--help"], "release"),
            (&["status", "--help"], "status"),
            (&["merge", "P02", "--help"], "merge"),
            (&["doctor", "--help"], "doctor"),
            (&["uninstall", "--help"], "uninstall"),
            (&["sync", "--help"], "sync"),
            (&["join", "--help"], "join"),
            (&["hook", "--help"], "hook"),
            (&["githook", "--help"], "githook"),
            (&["version", "--help"], "version"),
            (&["help", "--help"], "help"),
        ] {
            assert_eq!(p(a).unwrap(), help_for(key), "{a:?}");
            assert!(
                help_text(Some(key)).unwrap().starts_with("usage: breaker"),
                "{key}"
            );
        }
    }

    #[test]
    fn usage_errors() {
        for a in [
            &["frobnicate"][..],
            &["--frobnicate"],
            &["-z"],
            &["next", "--bogus"],
            &["next", "extra"],
            &["status", "-x"],
            &["phase"],
            &["phase", "old", "x"],
            &["phase", "new"],
            &["task", "new", "x"],
            &["task", "new", "x", "--phase", "2"],
            &["task", "new", "--phase", "P02"],
            &["task", "new", "x", "--phase"],
            &["plan", "publish"],
            &["plan", "publish", "P2"],
            &["plan", "publish", "P02", "P03"],
            &["claim"],
            &["claim", "P02"],
            &["claim", "P02-T03", "P02-T04"],
            &["post"],
            &["ask", "  "],
            &["handoff"],
            &["handoff", "-m", ""],
            &["handoff", "--to", "Not An Agent", "-m", "x"],
            &["handoff", "stray", "-m", "x"],
            &["merge", "P02", "P03"],
            &["merge", "nope"],
            &["merge", "--dry-run=yes"],
            &["init", "x"],
            &["sync", "now"],
            &["githook"],
            &["help", "frobnicate"],
        ] {
            match p(a) {
                Err(e @ Error::Usage(_)) => {
                    assert_eq!(exit_code(&e), 2);
                    assert!(e.to_string().contains("usage: breaker"), "{a:?}: {e}");
                }
                other => panic!("{a:?}: expected a usage error, got {other:?}"),
            }
        }
    }

    #[test]
    fn run_exit_codes_for_usage_help_and_version() {
        assert_eq!(run(args(&["frobnicate"])), 2);
        assert_eq!(run(args(&["next", "--bogus"])), 2);
        assert_eq!(run(args(&["claim"])), 2);
        assert_eq!(run(args(&["--help"])), 0);
        assert_eq!(run(args(&["merge", "--help"])), 0);
        assert_eq!(run(args(&["hook", "--help"])), 0);
        assert_eq!(run(args(&["version"])), 0);
        assert_eq!(run(args(&["-V"])), 0);
    }

    #[test]
    fn exit_codes_by_error_kind() {
        assert_eq!(exit_code(&Error::Usage("x".into())), 2);
        assert_eq!(exit_code(&Error::Conflict("x".into())), 3);
        assert_eq!(exit_code(&Error::Other("x".into())), 1);
        assert_eq!(exit_code(&Error::Auth("x".into())), 1);
        assert_eq!(exit_code(&Error::NotFound("x".into())), 1);
    }

    #[test]
    fn version_output() {
        let v = version_line();
        assert!(v.starts_with(&format!("breaker {VERSION} (")), "{v}");
        assert!(v.ends_with(')'));
        let mut out = Vec::new();
        assert_eq!(execute(Cmd::Version, &mut out).unwrap(), 0);
        assert_eq!(String::from_utf8(out).unwrap(), format!("{v}\n"));
    }

    #[test]
    fn general_help_lists_every_command() {
        let h = general_help();
        for c in [
            "breaker [init]",
            "breaker phase new",
            "breaker task new",
            "breaker next",
            "breaker claim",
            "breaker ready",
            "breaker ask",
            "breaker post",
            "breaker handoff",
            "breaker release",
            "breaker status",
            "breaker merge",
            "breaker doctor",
            "breaker uninstall",
            "breaker hook",
            "breaker githook",
            "breaker sync",
            "breaker plan publish",
            "breaker lint",
            "breaker version",
            "breaker join",
        ] {
            assert!(h.contains(c), "help is missing {c}");
        }
        assert!(h.contains("3 conflict"));
    }

    fn test_env(dir: &Path) -> impl FnOnce() -> HookEnv {
        let dir = dir.to_path_buf();
        move || HookEnv {
            project_dir: Some(dir),
            now: 1_798_718_400,
            handle: "tester".into(),
            exe: None,
        }
    }

    #[test]
    fn hook_path_never_panics_on_garbage() {
        let tmp = tempfile::tempdir().unwrap();
        let long = "x".repeat(200_000);
        let inputs: Vec<&[u8]> = vec![
            b"",
            b"not json",
            b"{",
            b"null",
            b"[]",
            b"42",
            b"{\"session_id\": 7}",
            b"{\"tool_name\":\"Edit\",\"tool_input\":{\"file_path\":null}}",
            b"{\"tool_name\":\"Bash\",\"tool_input\":{\"command\":[1,2]}}",
            b"\xff\xfe\x00\x01garbage",
            b"{\"session_id\":\"\\u0000\\ud800\"}",
            long.as_bytes(),
        ];
        for event in [
            "session-start",
            "pre-tool",
            "post-tool",
            "stop",
            "session-end",
            "bogus",
            "",
        ] {
            for input in &inputs {
                let (_, code) = hook_main(event, input, test_env(tmp.path()));
                assert_eq!(code, 0, "{event}");
            }
        }
    }

    #[test]
    fn hook_unknown_event_prints_nothing_and_skips_env() {
        let (out, code) = hook_main("nope", b"{}", || panic!("env must not be built"));
        assert_eq!((out.as_str(), code), ("", 0));
    }

    #[test]
    fn handle_slugs() {
        for (input, want) in [
            ("Arnav Palawat", Some("arnav-palawat")),
            ("arnav", Some("arnav")),
            ("  --Weird__Name!! ", Some("weird__name")),
            ("Émile Zola", Some("mile-zola")),
            ("a.b_c-d", Some("a.b_c-d")),
            ("", None),
            ("!!!", None),
            ("日本", None),
        ] {
            assert_eq!(slug_handle(input).as_deref(), want, "{input:?}");
        }
        let long = slug_handle(&"ab ".repeat(40)).unwrap();
        assert!(long.len() <= 32 && !long.ends_with('-'), "{long}");
        // Every slug forms a valid agent id.
        for n in ["Arnav Palawat", "x", &"Z".repeat(100), "9lives", "._x"] {
            let h = slug_handle(n).unwrap();
            assert!(format!("{h}/human").parse::<AgentId>().is_ok(), "{h}");
        }
    }

    #[test]
    fn agent_resolution_order() {
        let s: AgentId = "arnav/a1b2c3".parse().unwrap();
        assert_eq!(
            resolve_agent(Some("bot/agent-9".into()), Some(s.clone()), "arnav")
                .unwrap()
                .as_str(),
            "bot/agent-9"
        );
        assert_eq!(resolve_agent(None, Some(s.clone()), "arnav").unwrap(), s);
        assert_eq!(
            resolve_agent(Some("  ".into()), None, "arnav")
                .unwrap()
                .as_str(),
            "arnav/human"
        );
        assert!(matches!(
            resolve_agent(Some("Bad Agent".into()), None, "arnav"),
            Err(Error::Usage(_))
        ));
    }

    #[test]
    fn handle_cache_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(read_cached_handle(tmp.path()), None);
        cache_handle(tmp.path(), "arnav");
        assert_eq!(read_cached_handle(tmp.path()).as_deref(), Some("arnav"));
        cache_handle(tmp.path(), "other");
        assert_eq!(read_cached_handle(tmp.path()).as_deref(), Some("other"));
        std::fs::write(tmp.path().join(HANDLE_FILE), "Not/Valid\n").unwrap();
        assert_eq!(read_cached_handle(tmp.path()), None);
    }

    #[test]
    fn primary_worktree_parsing() {
        let porcelain = "worktree /repo\nHEAD abc\nbranch refs/heads/main\n\n\
                         worktree /repo/.claude/worktrees/P02-T03\nHEAD def\nbranch refs/heads/task/P02-T03\n";
        assert_eq!(
            parse_primary_worktree(porcelain),
            Some(PathBuf::from("/repo"))
        );
        assert_eq!(
            parse_primary_worktree("worktree /r.git\nbare\n\nworktree /w\n"),
            None
        );
        assert_eq!(parse_primary_worktree(""), None);
        assert_eq!(parse_primary_worktree("garbage"), None);
    }

    #[test]
    fn locates_primary_checkout_from_a_worktree() {
        let sb = crate::git::testing::Sandbox::new();
        let origin = sb.origin();
        let clone = sb.clone(&origin, "alice");
        let wt = clone.cwd.join(".claude/worktrees/P01-T01");
        crate::git::testing::run(
            &clone.cwd,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "task/P01-T01",
                wt.to_str().unwrap(),
            ],
        );
        let canon = |p: &Path| crate::paths::canonicalize(p).unwrap();
        let from_main = locate(&clone.cwd).unwrap();
        let from_wt = locate(&wt).unwrap();
        assert_eq!(canon(&from_main.repo_root), canon(&clone.cwd));
        assert_eq!(canon(&from_wt.repo_root), canon(&clone.cwd));
        assert_eq!(canon(&from_wt.toplevel), canon(&wt));
        assert_eq!(canon(&from_wt.common), canon(&clone.cwd.join(".git")));
        assert!(locate(sb.dir.path()).is_err());
    }

    #[test]
    fn doctor_outside_a_repo_fails_cleanly() {
        let tmp = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        assert_eq!(doctor_at(tmp.path(), &|_| None, &mut out), 1);
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("FAIL  repo"), "{text}");
        assert!(text.contains("fix:"), "{text}");
    }

    #[test]
    fn doctor_reports_missing_scaffold_and_non_github_origin() {
        let sb = crate::git::testing::Sandbox::new();
        let origin = sb.origin();
        let clone = sb.clone(&origin, "bob");
        let secret = "ghp_THISMUSTNEVERBEPRINTED0123456789abcd";
        let env = |k: &str| (k == "GITHUB_TOKEN").then(|| secret.to_string());
        let checks = doctor_checks(&clone.cwd, &env);
        let get = |n: &str| checks.iter().find(|c| c.name == n).unwrap();
        assert_eq!(get("repo").level, Level::Ok);
        assert_eq!(get("scaffold").level, Level::Fail);
        assert_eq!(get("origin").level, Level::Fail);
        assert_eq!(get("launcher").level, Level::Fail);
        let mut out = Vec::new();
        assert_eq!(doctor_at(&clone.cwd, &env, &mut out), 1);
        assert!(!String::from_utf8(out).unwrap().contains(secret));
    }

    #[test]
    fn scaffold_detection() {
        let tmp = tempfile::tempdir().unwrap();
        let r = tmp.path();
        assert_eq!(scaffold_missing(r).len(), 7);
        std::fs::create_dir_all(r.join(".breaker/bin")).unwrap();
        std::fs::create_dir_all(r.join(".breaker/phases")).unwrap();
        std::fs::create_dir_all(r.join(".claude")).unwrap();
        std::fs::write(r.join(".breaker/bin/breaker"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                r.join(".breaker/bin/breaker"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        std::fs::write(r.join(".breaker/bin/checksums"), "dev\n").unwrap();
        std::fs::write(r.join(".breaker/STRUCTURE.md"), "rules\n").unwrap();
        let block = format!("{}\nrules\n{}\n", scaffold::BEGIN, scaffold::END);
        std::fs::write(r.join("AGENTS.md"), &block).unwrap();
        std::fs::write(r.join("CLAUDE.md"), &block).unwrap();
        std::fs::write(
            r.join(".claude/settings.json"),
            r#"{"hooks":{"x":"sh -c '.breaker/bin/breaker hook stop'"}}"#,
        )
        .unwrap();
        assert!(scaffold_missing(r).is_empty(), "{:?}", scaffold_missing(r));
        assert_eq!(checksums_check(r).level, Level::Warn);
        std::fs::write(r.join(".breaker/bin/checksums"), "version 0.1.0\nbad\n").unwrap();
        assert_eq!(checksums_check(r).level, Level::Fail);
    }

    #[test]
    fn checksums_check_accepts_a_valid_pin() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join(".breaker/bin")).unwrap();
        let mut text = format!("version {VERSION}\n");
        for t in release::TARGETS {
            text.push_str(&format!("{}  {}\n", "a".repeat(64), release::asset_name(t)));
        }
        std::fs::write(tmp.path().join(".breaker/bin/checksums"), text).unwrap();
        let c = checksums_check(tmp.path());
        if release::is_supported(release::current_target()) {
            assert_eq!(c.level, Level::Ok, "{c:?}");
        }
    }

    #[test]
    fn credential_labels_never_include_the_token() {
        let env = |k: &str| (k == "GH_TOKEN").then(|| "ghp_secret".to_string());
        let l = credential_label(Source::Env, &env);
        assert_eq!(l, "token from $GH_TOKEN");
        assert!(!l.contains("ghp_secret"));
    }

    #[test]
    fn merge_report_printing() {
        let mut out = Vec::new();
        print_merge(
            &mut out,
            &MergeReport {
                landed: vec![tid("P02-T01")],
                blocked: vec![(tid("P02-T02"), "conflict in a.rs\nmore".into())],
                pushed: vec!["phase/P02-auth".into()],
                dry_run: true,
            },
        );
        let t = String::from_utf8(out).unwrap();
        assert!(t.contains("would land: P02-T01"), "{t}");
        assert!(t.contains("blocked P02-T02: conflict in a.rs\n"), "{t}");
        assert!(t.contains("would push: phase/P02-auth"), "{t}");
    }

    #[test]
    fn ago_units() {
        assert_eq!(ago(-5), "0s");
        assert_eq!(ago(59), "59s");
        assert_eq!(ago(61), "1m");
        assert_eq!(ago(7200), "2h");
        assert_eq!(ago(200_000), "2d");
    }

    #[test]
    fn no_forge_explains_and_is_read_only() {
        let f = NoForge("origin is not GitHub".into());
        assert!(!f.can_write());
        assert!(f
            .list_issues("breaker")
            .unwrap_err()
            .to_string()
            .contains("not GitHub"));
        assert!(f.comment(1, "x").is_err());
    }

    #[test]
    fn lint_commit_reads_stdin_or_a_file_and_reports_rules() {
        let mut out = Vec::new();
        assert_eq!(lint_commit_message("Add login\n", &mut out), 0);
        assert!(String::from_utf8_lossy(&out).contains("commit message: ok"));
        let mut out = Vec::new();
        assert_eq!(lint_commit_message("added login.\n", &mut out), 1);
        let text = String::from_utf8_lossy(&out).into_owned();
        assert!(
            text.contains("subject-capital") && text.contains("subject-period"),
            "{text}"
        );

        let mut stdin: &[u8] = b"Add x\n";
        assert_eq!(read_commit_message("-", &mut stdin).unwrap(), "Add x\n");
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("MSG");
        std::fs::write(&f, "Fix y\n").unwrap();
        let mut none: &[u8] = b"";
        assert_eq!(
            read_commit_message(f.to_str().unwrap(), &mut none).unwrap(),
            "Fix y\n"
        );
        assert!(read_commit_message("/nonexistent/msg", &mut none).is_err());
        let big = vec![b'a'; (1 << 20) + 2];
        assert!(read_commit_message("-", &mut big.as_slice()).is_err());
    }
}
