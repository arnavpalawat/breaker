//! Phase and task files under `.breaker/phases/`. OWNER: plan agent.
//! The authoring rules live in assets/STRUCTURE.md (also the plan agent's) and `lint`
//! enforces every rule that can be checked mechanically.
//!
//! Layout: `.breaker/phases/PNN-slug/PHASE.md` and `.breaker/phases/PNN-slug/TNN-slug.md`.
//! Front matter is a strict YAML subset between `---` lines: `key: value`, `key: [a, b]`,
//! `key:` (empty), `# comment`. Values are plain scalars (no quotes needed; quotes allowed).
//! Sections are `## Heading` blocks in a fixed order; unknown sections are preserved.
//!
//! Task front matter keys (in this order): task, title, issue, depends_on, areas, size.
//! Phase front matter keys: phase, title, branch, issue, milestone, depends_on.
//! Task sections: Goal, Context, Acceptance, Plan, Outcome.
//! Phase sections: Goal, Scope, Out of scope, Exit criteria, Tasks, Decisions.
//! The phase `## Tasks` section is a generated table (| id | title | issue | depends_on |)
//! rebuilt by `render_phase` from the task files; hand edits to it are overwritten.
//! render(parse(x)) must equal x for any file render produced (round-trip stable).

use std::path::{Path, PathBuf};

use crate::error::Result;
use crate::model::{PhaseId, TaskId};

pub const PHASES_DIR: &str = ".breaker/phases";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    S,
    M,
    L,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskDoc {
    pub id: TaskId,
    pub slug: String,
    pub title: String,
    pub issue: Option<u64>,
    pub depends_on: Vec<TaskId>,
    pub areas: Vec<String>,
    pub size: Size,
    pub goal: String,
    pub context: String,
    /// One entry per `- ` bullet.
    pub acceptance: Vec<String>,
    pub plan: String,
    pub outcome: String,
    /// Sections not listed above, in file order: (heading, body).
    pub extra: Vec<(String, String)>,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhaseDoc {
    pub id: PhaseId,
    pub slug: String,
    pub title: String,
    pub branch: String,
    pub issue: Option<u64>,
    pub milestone: Option<u64>,
    pub depends_on: Vec<PhaseId>,
    pub goal: String,
    pub scope: String,
    pub out_of_scope: String,
    pub exit_criteria: Vec<String>,
    /// Dated one-liners, oldest first.
    pub decisions: Vec<String>,
    pub extra: Vec<(String, String)>,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phase {
    pub doc: PhaseDoc,
    /// Ascending by task number.
    pub tasks: Vec<TaskDoc>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LintIssue {
    pub path: PathBuf,
    /// Stable rule id, e.g. "task-size", "deps-backwards", "areas-overlap".
    pub rule: &'static str,
    pub message: String,
}

/// Lowercase ASCII, `[a-z0-9-]`, words joined by `-`, at most 40 chars, never empty ("task").
pub fn slugify(title: &str) -> String {
    let _ = title;
    todo!("plan agent")
}

/// Every phase under `<repo_root>/.breaker/phases`, ascending by phase number.
pub fn load(repo_root: &Path) -> Result<Vec<Phase>> {
    let _ = repo_root;
    todo!("plan agent")
}

pub fn parse_task(path: &Path, text: &str) -> Result<TaskDoc> {
    let _ = (path, text);
    todo!("plan agent")
}
pub fn render_task(t: &TaskDoc) -> String {
    let _ = t;
    todo!("plan agent")
}
pub fn parse_phase(path: &Path, text: &str) -> Result<PhaseDoc> {
    let _ = (path, text);
    todo!("plan agent")
}
/// Renders PHASE.md including the generated `## Tasks` table from `phase.tasks`.
pub fn render_phase(phase: &Phase) -> String {
    let _ = phase;
    todo!("plan agent")
}

/// Creates `PNN-slug/PHASE.md` with the next free phase number. Doesn't touch git.
pub fn new_phase(repo_root: &Path, title: &str, base_branch: &str) -> Result<Phase> {
    let _ = (repo_root, title, base_branch);
    todo!("plan agent")
}

/// Creates `TNN-slug.md` in the phase with the next free task number and rewrites PHASE.md.
pub fn new_task(repo_root: &Path, phase: PhaseId, title: &str) -> Result<TaskDoc> {
    let _ = (repo_root, phase, title);
    todo!("plan agent")
}

/// Writes a task file (atomic: temp file + rename).
pub fn save_task(t: &TaskDoc) -> Result<()> {
    let _ = t;
    todo!("plan agent")
}
/// Writes PHASE.md (atomic).
pub fn save_phase(p: &Phase) -> Result<()> {
    let _ = p;
    todo!("plan agent")
}

/// Every mechanically checkable rule from STRUCTURE.md, across all phases.
pub fn lint(phases: &[Phase]) -> Vec<LintIssue> {
    let _ = phases;
    todo!("plan agent")
}

pub fn find_task(phases: &[Phase], id: TaskId) -> Option<&TaskDoc> {
    phases
        .iter()
        .find(|p| p.doc.id == id.phase)?
        .tasks
        .iter()
        .find(|t| t.id == id)
}
