//! `breaker` (init) and `breaker uninstall`: the committed files. OWNER: scaffold agent.
//!
//! init writes, idempotently (a second run reports everything unchanged, byte for byte):
//! - `.breaker/bin/breaker` (assets/launcher.sh, mode 0755) and `.breaker/bin/checksums`
//!   (InitOptions.checksums; when None, the file says `dev` and the launcher uses
//!   `$BREAKER_BIN` or a `breaker` on PATH).
//! - `.breaker/config` (Config::default().render()) only if missing; never overwritten.
//! - `.breaker/STRUCTURE.md` (assets/STRUCTURE.md), `.breaker/README.md` (assets/breaker_readme.md).
//! - `.breaker/phases/` (with `.gitkeep`).
//! - `AGENTS.md`: the block from assets/agents_block.md between
//!   `<!-- breaker:begin -->` and `<!-- breaker:end -->`, replacing an existing block, else
//!   appended (file created if missing). Text outside the markers is never touched.
//! - `CLAUDE.md`: a block containing `@AGENTS.md` between the same markers (skipped when
//!   CLAUDE.md is a symlink to AGENTS.md).
//! - `.claude/settings.json`: merge our hooks (SessionStart, PreToolUse for
//!   `Edit|Write|MultiEdit|NotebookEdit` and `Bash`, PostToolUse, Stop, SessionEnd). Ours
//!   are recognised by the command containing `.breaker/bin/breaker hook`; re-running
//!   replaces only those. Other keys and hooks are preserved; output is pretty JSON with a
//!   trailing newline. Command form (works from any worktree, fails open when the launcher
//!   is missing):
//!   `sh -c '[ -x "$CLAUDE_PROJECT_DIR/.breaker/bin/breaker" ] || exit 0; exec "$CLAUDE_PROJECT_DIR"/.breaker/bin/breaker hook <event>'`
//!   with `"timeout": 5`.
//! - `.gitignore`: `/.claude/worktrees/` (the config's `worktree_dir`) between
//!   `# breaker:begin` / `# breaker:end`.
//!
//! It never commits, pushes or changes git config (git hooks: see githooks.rs, opt-in at join).
//! uninstall removes exactly what init added (blocks, our hook entries, .breaker/bin,
//! STRUCTURE.md, README.md) and leaves `.breaker/phases` and `.breaker/config` (user data).
//!
//! Safety: everything is computed before anything is written, so an error (invalid
//! settings.json, non-UTF-8 AGENTS.md, a symlink pointing outside the repo) leaves the repo
//! untouched. Writes are atomic (temp file in the same directory, fsync, rename) and go
//! through symlinks that stay inside the repo. Paths in the Report are repo-relative.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::config::{self, Config};
use crate::error::{Error, Result};

pub const BEGIN: &str = "<!-- breaker:begin -->";
pub const END: &str = "<!-- breaker:end -->";
pub const GITIGNORE_BEGIN: &str = "# breaker:begin";
pub const GITIGNORE_END: &str = "# breaker:end";

/// Substring that marks a settings.json hook entry as breaker's.
pub const HOOK_MARKER: &str = ".breaker/bin/breaker hook";

pub const LAUNCHER: &str = include_str!("../assets/launcher.sh");
pub const AGENTS_BLOCK: &str = include_str!("../assets/agents_block.md");
pub const BREAKER_README: &str = include_str!("../assets/breaker_readme.md");
pub const STRUCTURE: &str = include_str!("../assets/STRUCTURE.md");

const LAUNCHER_PATH: &str = ".breaker/bin/breaker";
const CHECKSUMS_PATH: &str = ".breaker/bin/checksums";
const BIN_DIR: &str = ".breaker/bin";
const BREAKER_DIR: &str = ".breaker";
const STRUCTURE_PATH: &str = ".breaker/STRUCTURE.md";
const README_PATH: &str = ".breaker/README.md";
const GITKEEP_PATH: &str = ".breaker/phases/.gitkeep";
const AGENTS_PATH: &str = "AGENTS.md";
const CLAUDE_PATH: &str = "CLAUDE.md";
const CLAUDE_DIR: &str = ".claude";
pub const SETTINGS_PATH: &str = ".claude/settings.json";
const GITIGNORE_PATH: &str = ".gitignore";
const DEV_CHECKSUMS: &str = "dev\n";

/// Claude Code hook registrations: (event, matcher, `breaker hook` argument).
/// Events without a meaningful matcher get none (Claude Code then runs them always).
const HOOKS: &[(&str, Option<&str>, &str)] = &[
    ("SessionStart", None, "session-start"),
    (
        "PreToolUse",
        Some("Edit|Write|MultiEdit|NotebookEdit"),
        "pre-tool",
    ),
    ("PreToolUse", Some("Bash"), "pre-tool"),
    ("PostToolUse", Some("*"), "post-tool"),
    ("Stop", None, "stop"),
    ("SessionEnd", None, "session-end"),
];

pub struct InitOptions {
    pub repo_root: PathBuf,
    /// Contents for `.breaker/bin/checksums` (from the release); None for a dev build.
    pub checksums: Option<String>,
    pub dry_run: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub written: Vec<PathBuf>,
    pub unchanged: Vec<PathBuf>,
    pub removed: Vec<PathBuf>,
    pub notes: Vec<String>,
}

pub fn init(opts: &InitOptions) -> Result<Report> {
    let root = canonical_root(&opts.repo_root)?;
    let mut plan = Plan::default();

    plan.put(&root, LAUNCHER_PATH, LAUNCHER.as_bytes(), Some(0o755))?;
    let checksums = opts.checksums.as_deref().unwrap_or(DEV_CHECKSUMS);
    plan.put(&root, CHECKSUMS_PATH, checksums.as_bytes(), None)?;

    let config_target = resolve(&root, config::PATH)?;
    let cfg = match read_text(&config_target, config::PATH)? {
        Some(text) => {
            plan.report.unchanged.push(config::PATH.into());
            Config::parse(&text)?
        }
        None => {
            let c = Config::default();
            plan.write(
                config::PATH,
                config_target,
                None,
                c.render().into_bytes(),
                None,
            );
            c
        }
    };

    plan.put(&root, STRUCTURE_PATH, STRUCTURE.as_bytes(), None)?;
    plan.put(&root, README_PATH, BREAKER_README.as_bytes(), None)?;

    let gitkeep = resolve(&root, GITKEEP_PATH)?;
    if fs::symlink_metadata(&gitkeep).is_ok() {
        plan.report.unchanged.push(GITKEEP_PATH.into());
    } else {
        plan.write(GITKEEP_PATH, gitkeep, None, Vec::new(), None);
    }

    let agents_target = resolve(&root, AGENTS_PATH)?;
    let agents = read_text(&agents_target, AGENTS_PATH)?.unwrap_or_default();
    let new_agents = upsert_block(&agents, &agents_block(), BEGIN, END);
    plan.write_text(AGENTS_PATH, agents_target.clone(), &agents, new_agents);

    let claude_target = resolve(&root, CLAUDE_PATH)?;
    if claude_target == agents_target {
        plan.report
            .notes
            .push("CLAUDE.md is a link to AGENTS.md, so it needs no import".into());
    } else {
        let claude = read_text(&claude_target, CLAUDE_PATH)?.unwrap_or_default();
        let new_claude = upsert_block(&claude, &claude_block(), BEGIN, END);
        plan.write_text(CLAUDE_PATH, claude_target, &claude, new_claude);
    }

    let settings_target = resolve(&root, SETTINGS_PATH)?;
    let settings = read_text(&settings_target, SETTINGS_PATH)?;
    let new_settings = merge_settings(settings.as_deref())?;
    match settings {
        Some(old) => plan.write_text(SETTINGS_PATH, settings_target, &old, new_settings),
        None => plan.write(
            SETTINGS_PATH,
            settings_target,
            None,
            new_settings.into_bytes(),
            None,
        ),
    }

    let ignore_target = resolve(&root, GITIGNORE_PATH)?;
    let ignore = read_text(&ignore_target, GITIGNORE_PATH)?.unwrap_or_default();
    let block = gitignore_block(&cfg.worktree_dir);
    let new_ignore = upsert_block(&ignore, &block, GITIGNORE_BEGIN, GITIGNORE_END);
    plan.write_text(GITIGNORE_PATH, ignore_target, &ignore, new_ignore);

    plan.finish(opts.dry_run)
}

pub fn uninstall(repo_root: &Path, dry_run: bool) -> Result<Report> {
    let root = canonical_root(repo_root)?;
    let mut plan = Plan::default();

    let agents_target = resolve(&root, AGENTS_PATH)?;
    plan.unblock(AGENTS_PATH, agents_target.clone(), BEGIN, END)?;
    let claude_target = resolve(&root, CLAUDE_PATH)?;
    if claude_target != agents_target {
        plan.unblock(CLAUDE_PATH, claude_target, BEGIN, END)?;
    }
    let ignore_target = resolve(&root, GITIGNORE_PATH)?;
    plan.unblock(
        GITIGNORE_PATH,
        ignore_target,
        GITIGNORE_BEGIN,
        GITIGNORE_END,
    )?;

    let settings_target = resolve(&root, SETTINGS_PATH)?;
    if let Some(text) = read_text(&settings_target, SETTINGS_PATH)? {
        if let Some(value) = unmerge_value(&text)? {
            if value.as_object().is_some_and(Map::is_empty) {
                plan.remove(SETTINGS_PATH, settings_target);
                plan.ops
                    .push(Op::RemoveDirIfEmpty(resolve(&root, CLAUDE_DIR)?));
            } else {
                let mode = file_mode(&settings_target);
                plan.write(
                    SETTINGS_PATH,
                    settings_target,
                    Some(text.as_bytes()),
                    render_json(&value).into_bytes(),
                    mode,
                );
            }
        }
    }

    for rel in [LAUNCHER_PATH, CHECKSUMS_PATH, STRUCTURE_PATH, README_PATH] {
        let target = resolve(&root, rel)?;
        if fs::symlink_metadata(&target).is_ok() {
            plan.remove(rel, target);
        }
    }
    plan.ops
        .push(Op::RemoveDirIfEmpty(resolve(&root, BIN_DIR)?));
    plan.ops
        .push(Op::RemoveDirIfEmpty(resolve(&root, BREAKER_DIR)?));

    if !plan.report.written.is_empty() || !plan.report.removed.is_empty() {
        plan.report.notes.push(
            "kept .breaker/phases and .breaker/config (your plan and settings); git hooks, if \
             joined, are removed by their own uninstall"
                .into(),
        );
    }
    plan.finish(dry_run)
}

/// Replaces the text between `begin` and `end` (inclusive) with `block`, or appends `block`
/// (separated by one blank line) when absent. Preserves CRLF if the file uses it.
///
/// Markers only count on a line of their own. Further complete blocks after the first
/// (e.g. from a bad merge) are removed. An unterminated `begin` line is replaced by the
/// block and nothing after it is touched.
pub fn upsert_block(existing: &str, block: &str, begin: &str, end: &str) -> String {
    let nl = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let block = normalize_newlines(block, nl);
    if let Some((s, e)) = find_block(existing, begin, end) {
        let mut tail = existing[e..].to_string();
        while let Some(t) = remove_block(&tail, begin, end) {
            tail = t;
        }
        return format!("{}{}{}", &existing[..s], block, tail);
    }
    if let Some((s, e)) = find_line(existing, begin, 0) {
        return format!("{}{}{}", &existing[..s], block, &existing[e..]);
    }
    if existing.is_empty() {
        return format!("{block}{nl}");
    }
    let sep = if existing.ends_with('\n') { "" } else { nl };
    format!("{existing}{sep}{nl}{block}{nl}")
}

/// Removes the marked block and the blank line before it; None when there was none.
pub fn remove_block(existing: &str, begin: &str, end: &str) -> Option<String> {
    let (s, mut e) = find_block(existing, begin, end)?;
    let rest = &existing[e..];
    if rest.starts_with("\r\n") {
        e += 2;
    } else if rest.starts_with('\n') {
        e += 1;
    }
    let mut prefix = &existing[..s];
    if prefix.ends_with("\r\n\r\n") {
        prefix = &prefix[..prefix.len() - 2];
    } else if prefix.ends_with("\n\n") {
        prefix = &prefix[..prefix.len() - 1];
    }
    Some(format!("{prefix}{}", &existing[e..]))
}

/// Merges breaker's hook entries into a settings.json text (None = file absent).
///
/// Earlier breaker entries (any command containing [`HOOK_MARKER`]) are removed first, then
/// the current ones are appended to each event's list. When the result is the same JSON as
/// the input, the input text is returned unchanged (no reformatting).
pub fn merge_settings(existing: Option<&str>) -> Result<String> {
    let (original, mut root) = parse_settings(existing.unwrap_or(""))?;
    if !root.contains_key("hooks") {
        root.insert("hooks".into(), Value::Object(Map::new()));
    }
    let hooks = root
        .get_mut("hooks")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| not_ours_to_touch("\"hooks\" is not an object"))?;
    for (event, _, _) in HOOKS {
        if hooks.get(*event).is_some_and(|v| !v.is_array()) {
            return Err(not_ours_to_touch(&format!(
                "\"hooks.{event}\" is not a list"
            )));
        }
    }
    strip_ours(hooks);
    for (event, matcher, arg) in HOOKS {
        let list = hooks
            .entry(*event)
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(list) = list.as_array_mut() {
            list.push(hook_group(*matcher, arg));
        }
    }
    let merged = Value::Object(root);
    match (existing, original) {
        (Some(text), Some(orig)) if orig == merged => Ok(text.to_string()),
        _ => Ok(render_json(&merged)),
    }
}

/// Removes breaker's hook entries; None when nothing of ours was there.
///
/// Event lists that only held our entries are removed, and so is `hooks` when it ends up
/// empty that way. A file that held nothing but our hooks becomes `{}`.
pub fn unmerge_settings(existing: &str) -> Result<Option<String>> {
    Ok(unmerge_value(existing)?.map(|v| render_json(&v)))
}

/// The exact `command` breaker registers for `breaker hook <arg>`. It finds the launcher
/// from `$CLAUDE_PROJECT_DIR` (so it works in any worktree) and exits 0 when it is missing.
pub fn hook_command(arg: &str) -> String {
    format!(
        "sh -c '[ -x \"$CLAUDE_PROJECT_DIR/.breaker/bin/breaker\" ] || exit 0; \
         exec \"$CLAUDE_PROJECT_DIR\"/.breaker/bin/breaker hook {arg}'"
    )
}

/// The full AGENTS.md block, markers included.
pub fn agents_block() -> String {
    format!("{BEGIN}\n{}\n{END}", AGENTS_BLOCK.trim_end())
}

/// The full CLAUDE.md block, markers included.
pub fn claude_block() -> String {
    format!("{BEGIN}\n@AGENTS.md\n{END}")
}

/// The full .gitignore block for a configured worktree directory. A value that is not a
/// plain relative path inside the repo falls back to the default.
pub fn gitignore_block(worktree_dir: &str) -> String {
    let dir = worktree_dir.trim_matches('/');
    let plain = !dir.is_empty()
        && !worktree_dir.starts_with('/')
        && !dir
            .chars()
            .any(|c| c.is_control() || "*?[]!#\\".contains(c))
        && dir.trim() == dir
        && dir
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != "..");
    let dir = if plain {
        dir.to_string()
    } else {
        Config::default().worktree_dir
    };
    format!("{GITIGNORE_BEGIN}\n/{dir}/\n{GITIGNORE_END}")
}

// ---- settings.json internals ----

fn not_ours_to_touch(what: &str) -> Error {
    Error::parse(
        SETTINGS_PATH,
        format!("{what}; fix it by hand, breaker will not overwrite it"),
    )
}

/// Parses settings text. Empty text is an empty object with no original.
fn parse_settings(text: &str) -> Result<(Option<Value>, Map<String, Value>)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if text.trim().is_empty() {
        return Ok((None, Map::new()));
    }
    let value: Value = serde_json::from_str(text)
        .map_err(|e| not_ours_to_touch(&format!("invalid JSON ({e})")))?;
    match &value {
        Value::Object(map) => {
            let map = map.clone();
            Ok((Some(value), map))
        }
        _ => Err(not_ours_to_touch("not a JSON object")),
    }
}

fn is_ours(handler: &Value) -> bool {
    handler
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| c.contains(HOOK_MARKER))
}

/// Removes our handlers from every event list (keeping each list's key in place). Groups
/// left without handlers because of us are dropped. Returns whether anything was removed
/// and which events' lists we emptied.
fn strip_ours(hooks: &mut Map<String, Value>) -> (bool, Vec<String>) {
    let mut removed = false;
    let mut emptied = Vec::new();
    for (event, list) in hooks.iter_mut() {
        let Some(groups) = list.as_array_mut() else {
            continue;
        };
        let mut touched = false;
        groups.retain_mut(|group| {
            let Some(handlers) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let before = handlers.len();
            handlers.retain(|h| !is_ours(h));
            if handlers.len() == before {
                return true;
            }
            touched = true;
            !handlers.is_empty()
        });
        if touched {
            removed = true;
            if groups.is_empty() {
                emptied.push(event.clone());
            }
        }
    }
    (removed, emptied)
}

fn unmerge_value(text: &str) -> Result<Option<Value>> {
    let (_, mut root) = parse_settings(text)?;
    let Some(hooks) = root.get_mut("hooks").and_then(Value::as_object_mut) else {
        return Ok(None);
    };
    let (removed, emptied) = strip_ours(hooks);
    if !removed {
        return Ok(None);
    }
    hooks.retain(|k, _| !emptied.contains(k));
    if hooks.is_empty() {
        root.retain(|k, _| k != "hooks");
    }
    Ok(Some(Value::Object(root)))
}

fn hook_group(matcher: Option<&str>, arg: &str) -> Value {
    let handler = json!({"type": "command", "command": hook_command(arg), "timeout": 5});
    match matcher {
        Some(m) => json!({"matcher": m, "hooks": [handler]}),
        None => json!({"hooks": [handler]}),
    }
}

fn render_json(v: &Value) -> String {
    // Serializing a Value cannot fail (all keys are strings).
    let mut s = serde_json::to_string_pretty(v).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s
}

// ---- marker-block internals ----

fn normalize_newlines(block: &str, nl: &str) -> String {
    let lf = block.replace("\r\n", "\n");
    let lf = lf.trim_end_matches('\n');
    if nl == "\n" {
        lf.to_string()
    } else {
        lf.replace('\n', nl)
    }
}

/// Finds the first line at or after byte `from` whose trimmed text equals `marker`.
/// Returns (line start, end of the line's text without its terminator).
fn find_line(text: &str, marker: &str, from: usize) -> Option<(usize, usize)> {
    let mut start = from;
    for line in text.get(from..)?.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let content = content.strip_suffix('\r').unwrap_or(content);
        if content.trim() == marker {
            return Some((start, start + content.len()));
        }
        start += line.len();
    }
    None
}

fn find_block(text: &str, begin: &str, end: &str) -> Option<(usize, usize)> {
    let (s, b) = find_line(text, begin, 0)?;
    let (_, e) = find_line(text, end, b)?;
    Some((s, e))
}

// ---- filesystem internals ----

enum Op {
    Write {
        target: PathBuf,
        bytes: Vec<u8>,
        mode: Option<u32>,
    },
    Remove(PathBuf),
    RemoveDirIfEmpty(PathBuf),
}

#[derive(Default)]
struct Plan {
    report: Report,
    ops: Vec<Op>,
}

impl Plan {
    /// Records `rel` as written (queued) or unchanged.
    fn write(
        &mut self,
        rel: &str,
        target: PathBuf,
        current: Option<&[u8]>,
        bytes: Vec<u8>,
        mode: Option<u32>,
    ) {
        let same_bytes = current == Some(bytes.as_slice());
        let same_mode = match mode {
            Some(m) if cfg!(unix) => file_mode(&target).map(|cur| cur & 0o777) == Some(m),
            _ => true,
        };
        if same_bytes && same_mode {
            self.report.unchanged.push(rel.into());
        } else {
            self.report.written.push(rel.into());
            self.ops.push(Op::Write {
                target,
                bytes,
                mode,
            });
        }
    }

    /// Whole-file content breaker owns: compare with what is on disk.
    fn put(&mut self, root: &Path, rel: &str, bytes: &[u8], mode: Option<u32>) -> Result<()> {
        let target = resolve(root, rel)?;
        let current = read_bytes(&target)?;
        self.write(rel, target, current.as_deref(), bytes.to_vec(), mode);
        Ok(())
    }

    fn write_text(&mut self, rel: &str, target: PathBuf, old: &str, new: String) {
        // An absent file was read as ""; it must still count as written.
        let mode = file_mode(&target);
        let exists = fs::symlink_metadata(&target).is_ok();
        let current = exists.then_some(old.as_bytes());
        self.write(rel, target, current, new.into_bytes(), mode);
    }

    fn remove(&mut self, rel: &str, target: PathBuf) {
        self.report.removed.push(rel.into());
        self.ops.push(Op::Remove(target));
    }

    /// Takes our marked block out of a text file; deletes the file if nothing else is left.
    fn unblock(&mut self, rel: &str, target: PathBuf, begin: &str, end: &str) -> Result<()> {
        let Some(text) = read_text(&target, rel)? else {
            return Ok(());
        };
        let mut new = None;
        while let Some(t) = remove_block(new.as_deref().unwrap_or(&text), begin, end) {
            new = Some(t);
        }
        match new {
            None => {}
            Some(t) if t.is_empty() => self.remove(rel, target),
            Some(t) => {
                let mode = file_mode(&target);
                self.write(rel, target, Some(text.as_bytes()), t.into_bytes(), mode);
            }
        }
        Ok(())
    }

    fn finish(mut self, dry_run: bool) -> Result<Report> {
        if dry_run {
            self.report
                .notes
                .push("dry run: nothing was written".into());
            return Ok(self.report);
        }
        for op in &self.ops {
            match op {
                Op::Write {
                    target,
                    bytes,
                    mode,
                } => write_atomic(target, bytes, *mode)?,
                Op::Remove(target) => match fs::remove_file(target) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                    _ => {}
                },
                // Fails harmlessly when the directory is missing or not empty.
                Op::RemoveDirIfEmpty(dir) => {
                    let _ = fs::remove_dir(dir);
                }
            }
        }
        Ok(self.report)
    }
}

fn canonical_root(root: &Path) -> Result<PathBuf> {
    let canon = crate::paths::canonicalize(root)
        .map_err(|e| Error::NotFound(format!("repository root {}: {e}", root.display())))?;
    if !canon.is_dir() {
        return Err(Error::NotFound(format!(
            "repository root {} is not a directory",
            root.display()
        )));
    }
    Ok(canon)
}

/// Resolves `rel` under the canonical `root`, following symlinks only while they stay
/// inside the repo. A symlink that leaves the repo (or dangles) is an error, never written
/// through.
fn resolve(root: &Path, rel: &str) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in Path::new(rel).components() {
        let Component::Normal(name) = comp else {
            return Err(Error::Other(format!("{rel}: not a plain relative path")));
        };
        let next = cur.join(name);
        match fs::symlink_metadata(&next) {
            Ok(m) if m.file_type().is_symlink() => {
                let real = crate::paths::canonicalize(&next).map_err(|_| {
                    Error::Other(format!(
                        "{} is a broken symlink; not touching it",
                        next.display()
                    ))
                })?;
                if !real.starts_with(root) {
                    return Err(Error::Other(format!(
                        "{} links outside the repository ({}); not touching it",
                        next.display(),
                        real.display()
                    )));
                }
                cur = real;
            }
            _ => cur = next,
        }
    }
    Ok(cur)
}

fn read_bytes(target: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(target) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read_text(target: &Path, rel: &str) -> Result<Option<String>> {
    match read_bytes(target)? {
        None => Ok(None),
        Some(b) => String::from_utf8(b)
            .map(Some)
            .map_err(|_| Error::parse(rel, "not UTF-8 text; breaker will not edit it")),
    }
}

#[cfg(unix)]
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn file_mode(_path: &Path) -> Option<u32> {
    None
}

/// Writes via a temp file in the same directory, fsync, then rename over `target`. The
/// mode is `mode`, else the existing file's mode, else the default.
fn write_atomic(target: &Path, bytes: &[u8], mode: Option<u32>) -> Result<()> {
    let dir = target
        .parent()
        .ok_or_else(|| Error::Other(format!("{}: no parent directory", target.display())))?;
    fs::create_dir_all(dir)?;
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.breaker-tmp-{}", std::process::id()));
    let mode = mode.or_else(|| file_mode(target));
    let _ = fs::remove_file(&tmp);
    let result = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(bytes)?;
        set_mode(&f, mode)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, target)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn set_mode(f: &fs::File, mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(m) = mode {
        f.set_permissions(fs::Permissions::from_mode(m))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_mode(_f: &fs::File, _mode: Option<u32>) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn opts(root: &Path) -> InitOptions {
        InitOptions {
            repo_root: root.to_path_buf(),
            checksums: None,
            dry_run: false,
        }
    }

    /// Every file under `root` (relative path → bytes); symlinks as `-> target`.
    fn snapshot(root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(dir).unwrap() {
                let p = entry.unwrap().path();
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let m = fs::symlink_metadata(&p).unwrap();
                if m.file_type().is_symlink() {
                    let t = fs::read_link(&p).unwrap();
                    out.insert(rel, format!("-> {}", t.display()).into_bytes());
                } else if m.is_dir() {
                    out.insert(format!("{rel}/"), Vec::new());
                    walk(root, &p, out);
                } else {
                    out.insert(rel, fs::read(&p).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(root, root, &mut out);
        out
    }

    fn read(root: &Path, rel: &str) -> String {
        fs::read_to_string(root.join(rel)).unwrap()
    }

    fn block(body: &str) -> String {
        format!("{BEGIN}\n{body}\n{END}")
    }

    fn settings(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn our_commands(v: &Value, event: &str) -> Vec<String> {
        v["hooks"][event]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().clone())
            .filter(is_ours)
            .map(|h| h["command"].as_str().unwrap().to_string())
            .collect()
    }

    // ---- upsert_block / remove_block ----

    #[test]
    fn upsert_into_absent_or_empty_file() {
        let b = block("rules");
        assert_eq!(upsert_block("", &b, BEGIN, END), format!("{b}\n"));
    }

    #[test]
    fn upsert_appends_after_one_blank_line() {
        let b = block("rules");
        assert_eq!(
            upsert_block("# Mine\n", &b, BEGIN, END),
            format!("# Mine\n\n{b}\n")
        );
        // No trailing newline: one is added before the blank line.
        assert_eq!(
            upsert_block("# Mine", &b, BEGIN, END),
            format!("# Mine\n\n{b}\n")
        );
        // A file already ending in a blank line keeps it (exact inverse for remove_block).
        assert_eq!(
            upsert_block("# Mine\n\n", &b, BEGIN, END),
            format!("# Mine\n\n\n{b}\n")
        );
    }

    #[test]
    fn upsert_replaces_old_block_and_keeps_surrounding_text() {
        let old = format!("top\n\n{}\nbottom\n", block("old\nrules\nhere"));
        let new = upsert_block(&old, &block("new"), BEGIN, END);
        assert_eq!(new, format!("top\n\n{}\nbottom\n", block("new")));
    }

    #[test]
    fn upsert_is_idempotent() {
        for start in ["", "x", "x\n", "x\n\n", "a\r\nb\r\n", "a\r\nb"] {
            let once = upsert_block(start, &block("r"), BEGIN, END);
            let twice = upsert_block(&once, &block("r"), BEGIN, END);
            assert_eq!(once, twice, "start {start:?}");
        }
    }

    #[test]
    fn upsert_preserves_crlf() {
        let out = upsert_block("a\r\nb\r\n", &block("one\ntwo"), BEGIN, END);
        assert_eq!(
            out,
            format!("a\r\nb\r\n\r\n{BEGIN}\r\none\r\ntwo\r\n{END}\r\n")
        );
        assert!(
            !out.replace("\r\n", "").contains('\n'),
            "bare LF in {out:?}"
        );
        // A CRLF block given to an LF file is normalised to LF.
        let lf = upsert_block("a\n", &format!("{BEGIN}\r\nx\r\n{END}\r\n"), BEGIN, END);
        assert_eq!(lf, format!("a\n\n{BEGIN}\nx\n{END}\n"));
        // Replacing inside a CRLF file.
        let replaced = upsert_block(&out, &block("three"), BEGIN, END);
        assert_eq!(
            replaced,
            format!("a\r\nb\r\n\r\n{BEGIN}\r\nthree\r\n{END}\r\n")
        );
    }

    #[test]
    fn markers_count_only_on_their_own_line() {
        let text = format!("Mention `{BEGIN}` inline and {END} too.\n");
        let out = upsert_block(&text, &block("r"), BEGIN, END);
        assert_eq!(out, format!("{text}\n{}\n", block("r")));
        assert_eq!(remove_block(&text, BEGIN, END), None);
        // Indented markers on their own line still count.
        let indented = format!("  {BEGIN}  \nold\n\t{END}\n");
        assert_eq!(
            upsert_block(&indented, &block("r"), BEGIN, END),
            format!("{}\n", block("r"))
        );
    }

    #[test]
    fn upsert_collapses_duplicate_blocks() {
        let text = format!("a\n\n{}\nb\n\n{}\n", block("one"), block("two"));
        assert_eq!(
            upsert_block(&text, &block("new"), BEGIN, END),
            format!("a\n\n{}\nb\n", block("new"))
        );
    }

    #[test]
    fn upsert_with_unterminated_begin_keeps_the_rest() {
        let text = format!("a\n{BEGIN}\nstale\nuser text\n");
        assert_eq!(
            upsert_block(&text, &block("r"), BEGIN, END),
            format!("a\n{}\nstale\nuser text\n", block("r"))
        );
        // An end marker before the begin marker doesn't form a block.
        let reversed = format!("{END}\nx\n{BEGIN}\n");
        assert_eq!(remove_block(&reversed, BEGIN, END), None);
    }

    #[test]
    fn remove_block_inverts_upsert() {
        for start in ["", "x\n", "x\n\n", "a\r\nb\r\n", "# T\n\nbody\n"] {
            let with = upsert_block(start, &block("r\ns"), BEGIN, END);
            assert_eq!(
                remove_block(&with, BEGIN, END).as_deref(),
                Some(start),
                "start {start:?}"
            );
        }
        // No trailing newline originally: we can only restore it with one.
        let with = upsert_block("x", &block("r"), BEGIN, END);
        assert_eq!(remove_block(&with, BEGIN, END).as_deref(), Some("x\n"));
    }

    #[test]
    fn remove_block_absent_or_middle() {
        assert_eq!(remove_block("", BEGIN, END), None);
        assert_eq!(remove_block("hello\n", BEGIN, END), None);
        assert_eq!(remove_block(&format!("{BEGIN}\nx\n"), BEGIN, END), None);
        let mid = format!("a\n\n{}\nb\n", block("r"));
        assert_eq!(remove_block(&mid, BEGIN, END).as_deref(), Some("a\nb\n"));
        let no_nl = format!("a\n\n{}", block("r"));
        assert_eq!(remove_block(&no_nl, BEGIN, END).as_deref(), Some("a\n"));
    }

    #[test]
    fn hostile_block_text_never_panics() {
        let inputs = [
            "\r",
            "\r\r\n",
            "\n\n\n",
            "é\u{0}🙂\r\n",
            "<!-- breaker:begin -->",
            "<!-- breaker:end -->\r",
            "<!-- breaker:begin --><!-- breaker:end -->",
        ];
        for i in inputs {
            let out = upsert_block(i, &block("r"), BEGIN, END);
            let _ = remove_block(&out, BEGIN, END);
            let _ = remove_block(i, BEGIN, END);
        }
    }

    // ---- merge_settings / unmerge_settings ----

    #[test]
    fn merge_into_absent_file_creates_claude_hook_shape() {
        for input in [None, Some(""), Some("  \n"), Some("\u{feff}{}")] {
            let out = merge_settings(input).unwrap();
            assert!(out.ends_with("}\n"));
            let v = settings(&out);
            let hooks = v["hooks"].as_object().unwrap();
            let events: Vec<&str> = hooks.keys().map(String::as_str).collect();
            assert_eq!(
                events,
                [
                    "SessionStart",
                    "PreToolUse",
                    "PostToolUse",
                    "Stop",
                    "SessionEnd"
                ]
            );
            let pre = hooks["PreToolUse"].as_array().unwrap();
            assert_eq!(pre.len(), 2);
            assert_eq!(pre[0]["matcher"], "Edit|Write|MultiEdit|NotebookEdit");
            assert_eq!(pre[1]["matcher"], "Bash");
            assert_eq!(hooks["PostToolUse"][0]["matcher"], "*");
            assert!(hooks["SessionStart"][0].get("matcher").is_none());
            for (event, _, arg) in HOOKS {
                for g in hooks[*event].as_array().unwrap() {
                    let h = &g["hooks"][0];
                    assert_eq!(h["type"], "command");
                    assert_eq!(h["timeout"], 5);
                    if h["command"] == hook_command(arg) {
                        assert!(h["command"].as_str().unwrap().contains(HOOK_MARKER));
                    }
                }
            }
            assert_eq!(
                hooks["Stop"][0]["hooks"][0]["command"].as_str().unwrap(),
                hook_command("stop")
            );
        }
    }

    #[test]
    fn hook_command_fails_open_and_runs_from_project_dir() {
        let c = hook_command("pre-tool");
        assert!(c.contains(HOOK_MARKER));
        assert!(c.contains("$CLAUDE_PROJECT_DIR"));
        assert!(c.contains("|| exit 0"));
        assert!(c.ends_with("hook pre-tool'"));
    }

    #[test]
    fn merge_preserves_user_settings_order_and_other_hooks() {
        let user = r#"{
  "zeta": 1,
  "permissions": {"allow": ["Bash(ls)"]},
  "alpha": [1, 2],
  "hooks": {
    "PreToolUse": [
      {"matcher": "Bash", "hooks": [{"type": "command", "command": "./mine.sh"}]}
    ],
    "Notification": [{"hooks": [{"type": "command", "command": "say hi"}]}],
    "Stop": []
  }
}"#;
        let out = merge_settings(Some(user)).unwrap();
        let v = settings(&out);
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["zeta", "permissions", "alpha", "hooks"]);
        assert_eq!(v["permissions"]["allow"][0], "Bash(ls)");
        let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre.len(), 3);
        assert_eq!(pre[0]["hooks"][0]["command"], "./mine.sh");
        assert_eq!(
            v["hooks"]["Notification"][0]["hooks"][0]["command"],
            "say hi"
        );
        let events: Vec<&str> = v["hooks"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            events,
            [
                "PreToolUse",
                "Notification",
                "Stop",
                "SessionStart",
                "PostToolUse",
                "SessionEnd"
            ]
        );
        assert_eq!(our_commands(&v, "Stop"), [hook_command("stop")]);

        // Unmerge gives back the user's settings as they were (as JSON), except that an
        // empty list on one of our events can't be told apart from one we emptied.
        let back = unmerge_settings(&out).unwrap().unwrap();
        let mut expected = settings(user);
        expected["hooks"].as_object_mut().unwrap().remove("Stop");
        assert_eq!(settings(&back), expected);
    }

    #[test]
    fn merge_is_idempotent_byte_for_byte() {
        let inputs = [
            None,
            Some(r#"{"a": 1}"#),
            Some(
                r#"{"hooks": {"PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "x"}]}]}}"#,
            ),
        ];
        for input in inputs {
            let once = merge_settings(input).unwrap();
            let twice = merge_settings(Some(&once)).unwrap();
            assert_eq!(once, twice);
        }
    }

    #[test]
    fn already_merged_text_is_returned_untouched() {
        // Same JSON in a different style (4-space indent, no trailing newline): no rewrite.
        let merged = settings(&merge_settings(None).unwrap());
        let styled = serde_json::to_string(&merged).unwrap();
        assert_eq!(merge_settings(Some(&styled)).unwrap(), styled);
    }

    #[test]
    fn merge_replaces_old_breaker_entries_without_duplicates() {
        let old = r#"{"hooks": {
  "PreToolUse": [
    {"matcher": "Edit", "hooks": [{"type": "command", "command": "/old/.breaker/bin/breaker hook pre-edit"}]},
    {"matcher": "Bash", "hooks": [
      {"type": "command", "command": "./keep.sh"},
      {"type": "command", "command": "\"$CLAUDE_PROJECT_DIR\"/.breaker/bin/breaker hook pre-tool"}
    ]}
  ],
  "UserPromptSubmit": [{"hooks": [{"type": "command", "command": ".breaker/bin/breaker hook prompt"}]}]
}}"#;
        let v = settings(&merge_settings(Some(old)).unwrap());
        let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
        // The user's Bash group survives with only its own handler, ours appended after.
        assert_eq!(pre.len(), 3);
        assert_eq!(pre[0]["matcher"], "Bash");
        assert_eq!(pre[0]["hooks"].as_array().unwrap().len(), 1);
        assert_eq!(pre[0]["hooks"][0]["command"], "./keep.sh");
        assert_eq!(our_commands(&v, "PreToolUse").len(), 2);
        // Stale entries on events we no longer use are cleared (the key stays).
        assert_eq!(v["hooks"]["UserPromptSubmit"], json!([]));
    }

    #[test]
    fn merge_keeps_odd_but_valid_user_shapes() {
        let odd = r#"{"hooks": {"PreToolUse": [42, "str", {"matcher": "X"}, {"hooks": "nope"}], "Custom": "value"}}"#;
        let v = settings(&merge_settings(Some(odd)).unwrap());
        let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
        assert_eq!(pre[0], 42);
        assert_eq!(pre[1], "str");
        assert_eq!(pre[2], json!({"matcher": "X"}));
        assert_eq!(pre[3], json!({"hooks": "nope"}));
        assert_eq!(pre.len(), 6);
        assert_eq!(v["hooks"]["Custom"], "value");
    }

    #[test]
    fn invalid_settings_are_a_parse_error_naming_the_file() {
        let bad = [
            "{",
            "not json",
            "[]",
            "\"str\"",
            "42",
            "null",
            r#"{"hooks": []}"#,
            r#"{"hooks": "x"}"#,
            r#"{"hooks": {"Stop": {}}}"#,
            r#"{"hooks": {"PreToolUse": null}}"#,
            "{\"a\": 1} trailing",
        ];
        for b in bad {
            match merge_settings(Some(b)) {
                Err(Error::Parse { what, message }) => {
                    assert_eq!(what, SETTINGS_PATH, "{b}");
                    assert!(message.contains("will not overwrite"), "{message}");
                }
                other => panic!("{b:?}: expected Parse, got {other:?}"),
            }
        }
        assert!(matches!(
            unmerge_settings("{oops"),
            Err(Error::Parse { .. })
        ));
    }

    #[test]
    fn deeply_nested_json_is_an_error_not_a_crash() {
        let deep = format!("{{\"a\":{}{}}}", "[".repeat(100_000), "]".repeat(100_000));
        assert!(merge_settings(Some(&deep)).is_err());
        assert!(unmerge_settings(&deep).is_err());
    }

    #[test]
    fn unmerge_cases() {
        // Nothing of ours.
        assert_eq!(unmerge_settings("").unwrap(), None);
        assert_eq!(unmerge_settings("{}").unwrap(), None);
        assert_eq!(unmerge_settings(r#"{"hooks": "weird"}"#).unwrap(), None);
        assert_eq!(
            unmerge_settings(r#"{"hooks": {"Stop": [{"hooks": [{"command": "x"}]}]}}"#).unwrap(),
            None
        );
        // Only ours: back to an empty object.
        let ours = merge_settings(None).unwrap();
        assert_eq!(unmerge_settings(&ours).unwrap().as_deref(), Some("{}\n"));
        // A user's empty list on another event is kept; on one of ours it goes (we can't
        // tell it from a list we emptied, and an empty list means the same to Claude Code).
        let user = r#"{"hooks": {"Stop": [], "Notification": []}}"#;
        let back = unmerge_settings(&merge_settings(Some(user)).unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(settings(&back), json!({"hooks": {"Notification": []}}));
    }

    // ---- init / uninstall ----

    #[test]
    fn init_on_an_empty_repo_writes_everything() {
        let d = tmp();
        let r = init(&opts(d.path())).unwrap();
        let all = [
            LAUNCHER_PATH,
            CHECKSUMS_PATH,
            config::PATH,
            STRUCTURE_PATH,
            README_PATH,
            GITKEEP_PATH,
            AGENTS_PATH,
            CLAUDE_PATH,
            SETTINGS_PATH,
            GITIGNORE_PATH,
        ];
        let written: Vec<&str> = r.written.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(written, all);
        assert!(r.unchanged.is_empty() && r.removed.is_empty());
        let root = d.path();
        assert_eq!(read(root, LAUNCHER_PATH), LAUNCHER);
        assert_eq!(read(root, CHECKSUMS_PATH), "dev\n");
        assert_eq!(read(root, config::PATH), Config::default().render());
        assert_eq!(read(root, STRUCTURE_PATH), STRUCTURE);
        assert_eq!(read(root, README_PATH), BREAKER_README);
        assert_eq!(read(root, GITKEEP_PATH), "");
        assert_eq!(read(root, AGENTS_PATH), format!("{}\n", agents_block()));
        assert_eq!(
            read(root, CLAUDE_PATH),
            format!("{BEGIN}\n@AGENTS.md\n{END}\n")
        );
        assert_eq!(read(root, SETTINGS_PATH), merge_settings(None).unwrap());
        assert_eq!(
            read(root, GITIGNORE_PATH),
            "# breaker:begin\n/.claude/worktrees/\n# breaker:end\n"
        );
        #[cfg(unix)]
        assert_eq!(file_mode(&root.join(LAUNCHER_PATH)).unwrap() & 0o777, 0o755);
        // No temp files left behind.
        assert!(!snapshot(root).keys().any(|k| k.contains("breaker-tmp")));
    }

    #[test]
    fn init_twice_changes_nothing() {
        let d = tmp();
        fs::write(d.path().join(AGENTS_PATH), "# Team rules\r\nBe kind.\r\n").unwrap();
        fs::write(d.path().join(GITIGNORE_PATH), "target").unwrap();
        init(&opts(d.path())).unwrap();
        let before = snapshot(d.path());
        let r = init(&opts(d.path())).unwrap();
        assert!(r.written.is_empty(), "rewrote {:?}", r.written);
        assert_eq!(r.unchanged.len(), 10);
        assert_eq!(snapshot(d.path()), before);
    }

    #[test]
    fn init_keeps_user_content_and_replaces_old_block() {
        let d = tmp();
        let root = d.path();
        let agents = format!("# Mine\n\n{}\n\nmore of mine\n", block("old rules"));
        fs::write(root.join(AGENTS_PATH), &agents).unwrap();
        fs::write(root.join(CLAUDE_PATH), "Use tabs.").unwrap();
        init(&opts(root)).unwrap();
        assert_eq!(
            read(root, AGENTS_PATH),
            format!("# Mine\n\n{}\n\nmore of mine\n", agents_block())
        );
        assert_eq!(
            read(root, CLAUDE_PATH),
            format!("Use tabs.\n\n{BEGIN}\n@AGENTS.md\n{END}\n")
        );
        // CRLF AGENTS.md stays CRLF.
        fs::write(root.join(AGENTS_PATH), "a\r\n").unwrap();
        init(&opts(root)).unwrap();
        let text = read(root, AGENTS_PATH);
        assert!(text.starts_with("a\r\n\r\n<!-- breaker:begin -->\r\n"));
        assert!(!text.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn init_never_overwrites_config_and_uses_its_worktree_dir() {
        let d = tmp();
        let root = d.path();
        fs::create_dir_all(root.join(".breaker")).unwrap();
        let mine = "base_branch = trunk\nworktree_dir = work/trees\n";
        fs::write(root.join(config::PATH), mine).unwrap();
        let r = init(&opts(root)).unwrap();
        assert!(r.unchanged.contains(&PathBuf::from(config::PATH)));
        assert_eq!(read(root, config::PATH), mine);
        assert!(read(root, GITIGNORE_PATH).contains("\n/work/trees/\n"));
    }

    #[test]
    fn invalid_config_is_an_error_and_writes_nothing() {
        let d = tmp();
        fs::create_dir_all(d.path().join(".breaker")).unwrap();
        fs::write(d.path().join(config::PATH), "claim_expiry_hours = 0\n").unwrap();
        let before = snapshot(d.path());
        assert!(matches!(init(&opts(d.path())), Err(Error::Parse { .. })));
        assert_eq!(snapshot(d.path()), before);
    }

    #[test]
    fn gitignore_block_rejects_odd_worktree_dirs() {
        let default = "# breaker:begin\n/.claude/worktrees/\n# breaker:end";
        for bad in [
            "",
            "/",
            "/abs/path",
            "../out",
            "a/../b",
            "a\nb",
            "*",
            "!x",
            " x",
            "a//b",
        ] {
            assert_eq!(gitignore_block(bad), default, "{bad:?}");
        }
        assert_eq!(
            gitignore_block("trees/"),
            "# breaker:begin\n/trees/\n# breaker:end"
        );
    }

    #[test]
    fn invalid_settings_abort_init_before_any_write() {
        let d = tmp();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        fs::write(d.path().join(SETTINGS_PATH), "{ not json").unwrap();
        let before = snapshot(d.path());
        match init(&opts(d.path())) {
            Err(Error::Parse { what, .. }) => assert_eq!(what, SETTINGS_PATH),
            other => panic!("expected Parse, got {other:?}"),
        }
        assert_eq!(snapshot(d.path()), before);
    }

    #[test]
    fn non_utf8_agents_md_is_refused() {
        let d = tmp();
        fs::write(d.path().join(AGENTS_PATH), [0xff, 0xfe, 0x00]).unwrap();
        let before = snapshot(d.path());
        match init(&opts(d.path())) {
            Err(Error::Parse { what, .. }) => assert_eq!(what, AGENTS_PATH),
            other => panic!("expected Parse, got {other:?}"),
        }
        assert_eq!(snapshot(d.path()), before);
        assert!(uninstall(d.path(), false).is_err());
    }

    #[test]
    fn dry_run_writes_nothing_but_reports() {
        let d = tmp();
        let r = init(&InitOptions {
            dry_run: true,
            ..opts(d.path())
        })
        .unwrap();
        assert_eq!(r.written.len(), 10);
        assert!(r.notes.iter().any(|n| n.contains("dry run")));
        assert!(snapshot(d.path()).is_empty());

        init(&opts(d.path())).unwrap();
        let before = snapshot(d.path());
        let r = uninstall(d.path(), true).unwrap();
        assert!(!r.removed.is_empty());
        assert_eq!(snapshot(d.path()), before);
    }

    #[test]
    fn checksums_and_launcher_mode_are_kept_current() {
        let d = tmp();
        let root = d.path();
        init(&opts(root)).unwrap();
        let sums = "abc  breaker-linux-x86_64\n".to_string();
        let r = init(&InitOptions {
            checksums: Some(sums.clone()),
            ..opts(root)
        })
        .unwrap();
        assert_eq!(r.written, [PathBuf::from(CHECKSUMS_PATH)]);
        assert_eq!(read(root, CHECKSUMS_PATH), sums);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let launcher = root.join(LAUNCHER_PATH);
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o644)).unwrap();
            let r = init(&opts(root)).unwrap();
            assert!(r.written.contains(&PathBuf::from(LAUNCHER_PATH)));
            assert_eq!(file_mode(&launcher).unwrap() & 0o777, 0o755);
        }
    }

    #[cfg(unix)]
    #[test]
    fn existing_file_mode_is_preserved() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp();
        let agents = d.path().join(AGENTS_PATH);
        fs::write(&agents, "x\n").unwrap();
        fs::set_permissions(&agents, fs::Permissions::from_mode(0o600)).unwrap();
        init(&opts(d.path())).unwrap();
        assert_eq!(file_mode(&agents).unwrap() & 0o777, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn claude_md_linked_to_agents_md_is_left_as_a_link() {
        let d = tmp();
        let root = d.path();
        fs::write(root.join(AGENTS_PATH), "rules\n").unwrap();
        std::os::unix::fs::symlink(AGENTS_PATH, root.join(CLAUDE_PATH)).unwrap();
        let r = init(&opts(root)).unwrap();
        assert!(r.notes.iter().any(|n| n.contains("link")));
        assert!(fs::symlink_metadata(root.join(CLAUDE_PATH))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            read(root, AGENTS_PATH),
            format!("rules\n\n{}\n", agents_block())
        );
        uninstall(root, false).unwrap();
        assert_eq!(read(root, AGENTS_PATH), "rules\n");
        assert!(fs::symlink_metadata(root.join(CLAUDE_PATH))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_leaving_the_repo_are_refused() {
        let outside = tmp();
        let target = outside.path().join("victim");
        fs::write(&target, "precious\n").unwrap();
        let d = tmp();
        std::os::unix::fs::symlink(&target, d.path().join(AGENTS_PATH)).unwrap();
        assert!(matches!(init(&opts(d.path())), Err(Error::Other(_))));
        assert!(matches!(uninstall(d.path(), false), Err(Error::Other(_))));
        assert_eq!(fs::read_to_string(&target).unwrap(), "precious\n");

        // A linked parent directory is refused the same way.
        let d2 = tmp();
        std::os::unix::fs::symlink(outside.path(), d2.path().join(".claude")).unwrap();
        assert!(init(&opts(d2.path())).is_err());
        assert!(!outside.path().join("settings.json").exists());

        // A dangling link is refused.
        let d3 = tmp();
        std::os::unix::fs::symlink("/nonexistent/x", d3.path().join(".gitignore")).unwrap();
        assert!(init(&opts(d3.path())).is_err());
    }

    #[test]
    fn missing_repo_root_is_not_found() {
        let d = tmp();
        let gone = d.path().join("nope");
        assert!(matches!(init(&opts(&gone)), Err(Error::NotFound(_))));
        assert!(matches!(uninstall(&gone, false), Err(Error::NotFound(_))));
        let file = d.path().join("file");
        fs::write(&file, "").unwrap();
        assert!(matches!(init(&opts(&file)), Err(Error::NotFound(_))));
    }

    #[test]
    fn uninstall_after_init_on_empty_repo_leaves_only_user_data() {
        let d = tmp();
        let root = d.path();
        init(&opts(root)).unwrap();
        let r = uninstall(root, false).unwrap();
        let removed: Vec<&str> = r.removed.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(
            removed,
            [
                AGENTS_PATH,
                CLAUDE_PATH,
                GITIGNORE_PATH,
                SETTINGS_PATH,
                LAUNCHER_PATH,
                CHECKSUMS_PATH,
                STRUCTURE_PATH,
                README_PATH
            ]
        );
        let left: Vec<String> = snapshot(root).into_keys().collect();
        assert_eq!(
            left,
            [
                ".breaker/",
                ".breaker/config",
                ".breaker/phases/",
                ".breaker/phases/.gitkeep"
            ]
        );
        // A second uninstall has nothing to do.
        let again = uninstall(root, false).unwrap();
        assert_eq!(again, Report::default());
    }

    #[test]
    fn uninstall_restores_user_files_byte_for_byte() {
        let d = tmp();
        let root = d.path();
        fs::write(root.join(AGENTS_PATH), "# Rules\n\nBe kind.\n").unwrap();
        fs::write(root.join(CLAUDE_PATH), "a\r\nb\r\n").unwrap();
        fs::write(root.join(GITIGNORE_PATH), "target/\n\n").unwrap();
        fs::create_dir_all(root.join(".claude")).unwrap();
        let user_settings = merge_settings(Some(r#"{"model": "x", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "beep"}]}]}}"#)).unwrap();
        let user_settings = unmerge_settings(&user_settings).unwrap().unwrap();
        fs::write(root.join(SETTINGS_PATH), &user_settings).unwrap();
        fs::create_dir_all(root.join(".breaker/phases/P01-x")).unwrap();
        fs::write(root.join(".breaker/phases/P01-x/PHASE.md"), "plan\n").unwrap();
        let before = snapshot(root);

        init(&opts(root)).unwrap();
        let r = uninstall(root, false).unwrap();
        assert!(r.notes.iter().any(|n| n.contains("kept .breaker/phases")));

        let mut after = snapshot(root);
        // init added these and uninstall keeps them as user data.
        assert!(after.remove(".breaker/config").is_some());
        assert!(after.remove(".breaker/phases/.gitkeep").is_some());
        assert_eq!(after, before);
    }

    #[test]
    fn uninstall_on_a_repo_without_breaker_is_a_no_op() {
        let d = tmp();
        fs::write(d.path().join(AGENTS_PATH), "mine\n").unwrap();
        fs::create_dir_all(d.path().join(".claude")).unwrap();
        fs::write(d.path().join(SETTINGS_PATH), "{\"a\":1}").unwrap();
        let before = snapshot(d.path());
        assert_eq!(uninstall(d.path(), false).unwrap(), Report::default());
        assert_eq!(snapshot(d.path()), before);
    }

    #[test]
    fn uninstall_keeps_settings_file_with_user_hooks() {
        let d = tmp();
        let root = d.path();
        fs::create_dir_all(root.join(".claude")).unwrap();
        fs::write(
            root.join(SETTINGS_PATH),
            r#"{"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "beep"}]}]}}"#,
        )
        .unwrap();
        init(&opts(root)).unwrap();
        let r = uninstall(root, false).unwrap();
        assert!(r.written.contains(&PathBuf::from(SETTINGS_PATH)));
        let v = settings(&read(root, SETTINGS_PATH));
        assert_eq!(
            v,
            json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "beep"}]}]}})
        );
    }
}
