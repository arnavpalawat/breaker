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
//! - `CLAUDE.md`: a block containing `@AGENTS.md` between the same markers.
//! - `.claude/settings.json`: merge our hooks (SessionStart, PreToolUse for
//!   `Edit|Write|MultiEdit|NotebookEdit` and `Bash`, PostToolUse, Stop, SessionEnd). Ours
//!   are recognised by the command containing `.breaker/bin/breaker hook`; re-running
//!   replaces only those. Other keys and hooks are preserved; output is pretty JSON with a
//!   trailing newline. Command form (works from any worktree, fails open):
//!   `sh -c 'b="$CLAUDE_PROJECT_DIR/.breaker/bin/breaker"; [ -x "$b" ] && exec "$b" hook <event>; exit 0'`
//!   with `"timeout": 5`.
//! - `.gitignore`: `/.claude/worktrees/` between `# breaker:begin` / `# breaker:end`.
//! It never commits, pushes or changes git config (git hooks: see githooks.rs, opt-in at join).
//! uninstall removes exactly what init added (blocks, our hook entries, .breaker/bin,
//! STRUCTURE.md, README.md) and leaves `.breaker/phases` and `.breaker/config` (user data).

use std::path::{Path, PathBuf};

use crate::error::Result;

pub const BEGIN: &str = "<!-- breaker:begin -->";
pub const END: &str = "<!-- breaker:end -->";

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
    let _ = opts;
    todo!("scaffold agent")
}
pub fn uninstall(repo_root: &Path, dry_run: bool) -> Result<Report> {
    let _ = (repo_root, dry_run);
    todo!("scaffold agent")
}

/// Replaces the text between `begin` and `end` (inclusive) with `block`, or appends `block`
/// (separated by one blank line) when absent. Preserves CRLF if the file uses it.
pub fn upsert_block(existing: &str, block: &str, begin: &str, end: &str) -> String {
    let _ = (existing, block, begin, end);
    todo!("scaffold agent")
}
/// Removes the marked block and the blank line before it; None when there was none.
pub fn remove_block(existing: &str, begin: &str, end: &str) -> Option<String> {
    let _ = (existing, begin, end);
    todo!("scaffold agent")
}
/// Merges breaker's hook entries into a settings.json text (None = file absent).
pub fn merge_settings(existing: Option<&str>) -> Result<String> {
    let _ = existing;
    todo!("scaffold agent")
}
/// Removes breaker's hook entries; None when nothing of ours was there.
pub fn unmerge_settings(existing: &str) -> Result<Option<String>> {
    let _ = existing;
    todo!("scaffold agent")
}
