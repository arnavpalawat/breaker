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
//!
//! Parser details (all mirrored in assets/STRUCTURE.md):
//! - Front matter: keys may appear in any order when read; unknown or repeated keys, indented
//!   lines and missing `---` fences are errors. `task`/`phase` and (for tasks) `size` are
//!   required. Unquoted scalars may carry a trailing ` # comment`.
//! - Sections: a heading is a line starting `## ` (column 0) with text after it, outside a
//!   code fence (a line starting with three backticks or `~~~` at column 0). Headings match
//!   case-insensitively. A known section twice, or text before the first heading, is an error.
//!   Unknown sections are kept and rendered after the known ones.
//! - List sections (Acceptance, Exit criteria, Decisions): `- `, `* `, `+ ` or `1. ` starts an
//!   item; following lines continue it. Rendered as `- first line` plus `  continuation`.
//! - Rendering normalizes text: trailing spaces and edge blank lines go, a body line that
//!   would read as a heading is escaped as `\## …`, and an unclosed fence is closed.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::model::{phase_branch, PhaseId, TaskId};

pub const PHASES_DIR: &str = ".breaker/phases";

/// Files larger than this are refused (a plan file is a few KB).
const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    S,
    M,
    L,
}

impl Size {
    fn as_str(self) -> &'static str {
        match self {
            Size::S => "S",
            Size::M => "M",
            Size::L => "L",
        }
    }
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

impl LintIssue {
    /// Warnings are advice; every other rule blocks `plan publish`.
    pub fn is_warning(&self) -> bool {
        WARNING_RULES.contains(&self.rule)
    }
}

/// Every lint rule id with a one-line summary, in the order STRUCTURE.md lists them.
pub const RULES: &[(&str, &str)] = &[
    (
        "name-matches-frontmatter",
        "dir/file numbers, ids, phase and branch agree",
    ),
    ("id-duplicate", "no two phases or tasks share an id"),
    (
        "slug-format",
        "slugs are [a-z0-9] words joined by -, at most 40",
    ),
    ("title-required", "every phase and task has a title"),
    (
        "title-commit",
        "titles fit the commit rules: imperative task titles, short enough for the subject",
    ),
    (
        "required-sections",
        "task: Goal, Acceptance; phase: Goal, Exit criteria",
    ),
    (
        "acceptance-nonempty",
        "no empty or placeholder Acceptance / Exit criteria bullet",
    ),
    ("task-size", "size L is not allowed: split the task"),
    ("deps-unknown", "every depends_on id exists"),
    (
        "deps-backwards",
        "task deps point to lower tasks in the phase or to earlier phases",
    ),
    ("phase-deps-backwards", "phase deps point to earlier phases"),
    ("areas-empty", "every task lists at least one area"),
    (
        "areas-format",
        "areas are relative paths without .., \\, // or globs",
    ),
    (
        "areas-overlap",
        "tasks in a phase have disjoint areas unless one depends on the other",
    ),
    ("issue-duplicate", "no issue number is used twice"),
    (
        "goal-compound",
        "warning: the goal's first sentence joins two things with \"and\"",
    ),
];

/// Rules reported as warnings (they never block publishing).
pub const WARNING_RULES: &[&str] = &["goal-compound"];

// MARK: Slugs and names

/// Lowercase ASCII, `[a-z0-9-]`, words joined by `-`, at most 40 chars, never empty ("task").
pub fn slugify(title: &str) -> String {
    let mut out = String::new();
    let mut pending_dash = false;
    for c in title.chars() {
        if c == '\'' || c == '\u{2019}' {
            continue; // "don't" → "dont"
        }
        if c.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(c.to_ascii_lowercase());
            if out.len() >= 40 {
                break;
            }
        } else {
            pending_dash = true;
        }
    }
    out.truncate(40);
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "task".to_string()
    } else {
        out
    }
}

fn slug_is_valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 40
        && s.split('-').all(|w| {
            !w.is_empty()
                && w.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

/// `<letter>NN-rest` with NN in 01–99 and a non-empty rest. Returns (number, rest).
fn split_numbered(name: &str, letter: char) -> Option<(u8, &str)> {
    let rest = name.strip_prefix(letter)?;
    let digits = rest.get(..2)?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u8 = digits.parse().ok()?;
    let slug = rest[2..].strip_prefix('-')?;
    (n >= 1 && !slug.is_empty()).then_some((n, slug))
}

/// `PNN-slug` → (number, slug).
fn parse_phase_dir_name(name: &str) -> Option<(u8, &str)> {
    split_numbered(name, 'P')
}

/// `TNN-slug.md` → (number, slug).
fn parse_task_file_name(name: &str) -> Option<(u8, &str)> {
    split_numbered(name.strip_suffix(".md")?, 'T')
}

fn file_name(p: &Path) -> Option<&str> {
    p.file_name()?.to_str()
}

// MARK: Front matter

#[derive(Debug, PartialEq)]
enum Value {
    Empty,
    Scalar(String),
    List(Vec<String>),
}

struct Fm {
    entries: Vec<(String, Value)>,
}

impl Fm {
    fn take(&mut self, key: &str) -> Option<Value> {
        let i = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(i).1)
    }
}

struct Section {
    heading: String,
    lines: Vec<String>,
}

fn is_fence(line: &str) -> Option<&'static str> {
    if line.starts_with("```") {
        Some("```")
    } else if line.starts_with("~~~") {
        Some("~~~")
    } else {
        None
    }
}

/// `## Heading` at column 0 with non-empty text → the heading text.
fn heading_of(line: &str) -> Option<&str> {
    let h = line.strip_prefix("## ")?.trim();
    (!h.is_empty()).then_some(h)
}

/// Splits a file into front matter and sections. `what` names the file in errors.
fn split_doc(what: &str, text: &str) -> Result<(Fm, Vec<Section>)> {
    let err = |line: usize, m: &str| Error::parse(what, format!("line {line}: {m}"));
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut lines = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .enumerate()
        .map(|(i, l)| (i + 1, l));

    match lines.next() {
        Some((_, l)) if l.trim_end() == "---" => {}
        _ => {
            return Err(err(
                1,
                "expected front matter: the file must start with a `---` line",
            ))
        }
    }

    let mut fm = Fm {
        entries: Vec::new(),
    };
    let mut closed = false;
    for (n, raw) in lines.by_ref() {
        let line = raw.trim_end();
        if line == "---" {
            closed = true;
            break;
        }
        let t = line.trim_start();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if t.len() != line.len() {
            return Err(err(n, "front matter lines can't be indented"));
        }
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| err(n, "expected `key: value`"))?;
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
            return Err(err(n, &format!("invalid key {k:?}")));
        }
        if fm.entries.iter().any(|(e, _)| e == k) {
            return Err(err(n, &format!("key `{k}` appears twice")));
        }
        let v = parse_value(v).map_err(|m| err(n, &format!("`{k}`: {m}")))?;
        fm.entries.push((k.to_string(), v));
    }
    if !closed {
        return Err(Error::parse(
            what,
            "front matter is not closed with a `---` line",
        ));
    }

    let mut sections: Vec<Section> = Vec::new();
    let mut fence: Option<&str> = None;
    for (n, raw) in lines {
        let line = raw.trim_end();
        if let Some(open) = fence {
            if line.starts_with(open) {
                fence = None;
            }
        } else if let Some(h) = heading_of(line) {
            sections.push(Section {
                heading: h.to_string(),
                lines: Vec::new(),
            });
            continue;
        } else if let Some(f) = is_fence(line) {
            fence = Some(f);
        }
        match sections.last_mut() {
            Some(s) => s.lines.push(line.to_string()),
            None if line.is_empty() => {}
            None => {
                return Err(err(
                    n,
                    "text before the first `## ` section; move it under a section",
                ))
            }
        }
    }
    Ok((fm, sections))
}

/// Parses a front-matter value. Errors are short messages (the caller adds file and line).
fn parse_value(s: &str) -> std::result::Result<Value, String> {
    let s = s.trim();
    if s.is_empty() || s.starts_with('#') {
        return Ok(Value::Empty);
    }
    if let Some(rest) = s.strip_prefix('[') {
        return parse_list(rest).map(Value::List);
    }
    if s.starts_with('"') || s.starts_with('\'') {
        let (v, rest) = parse_quoted(s)?;
        expect_end(rest)?;
        return Ok(Value::Scalar(v));
    }
    Ok(Value::Scalar(strip_comment(s).to_string()))
}

/// Cuts a ` # comment` (whitespace then `#`) off an unquoted value.
fn strip_comment(s: &str) -> &str {
    let b = s.as_bytes();
    for i in 1..b.len() {
        if b[i] == b'#' && (b[i - 1] == b' ' || b[i - 1] == b'\t') {
            return s[..i].trim_end();
        }
    }
    s.trim_end()
}

fn expect_end(rest: &str) -> std::result::Result<(), String> {
    let r = rest.trim_start();
    if r.is_empty() || r.starts_with('#') {
        Ok(())
    } else {
        Err(format!("unexpected text after value: {r:?}"))
    }
}

/// `"..."` (with `\"` and `\\` escapes) or `'...'` (with `''`). Returns (value, rest).
fn parse_quoted(s: &str) -> std::result::Result<(String, &str), String> {
    let q = s.chars().next().ok_or("empty value")?;
    let mut out = String::new();
    let mut it = s.char_indices().skip(1).peekable();
    while let Some((i, c)) = it.next() {
        if c == q {
            if q == '\'' && matches!(it.peek(), Some((_, '\''))) {
                it.next();
                out.push('\'');
                continue;
            }
            return Ok((out, &s[i + 1..]));
        }
        if q == '"' && c == '\\' {
            match it.peek() {
                Some(&(_, e @ ('"' | '\\'))) => {
                    out.push(e);
                    it.next();
                }
                _ => out.push('\\'),
            }
            continue;
        }
        out.push(c);
    }
    Err("unterminated quoted value".into())
}

/// The part after `[`: `a, "b, c", d]`.
fn parse_list(s: &str) -> std::result::Result<Vec<String>, String> {
    let mut items = Vec::new();
    let mut rest = s.trim_start();
    if let Some(r) = rest.strip_prefix(']') {
        expect_end(r)?;
        return Ok(items);
    }
    loop {
        rest = rest.trim_start();
        if rest.starts_with('"') || rest.starts_with('\'') {
            let (v, r) = parse_quoted(rest)?;
            items.push(v);
            rest = r.trim_start();
        } else {
            let end = rest.find([',', ']']).ok_or("list is not closed with `]`")?;
            let raw = rest[..end].trim();
            if raw.is_empty() {
                return Err("empty list item".into());
            }
            if raw.contains(['[', '"', '\'']) {
                return Err(format!("list item {raw:?} needs quotes"));
            }
            items.push(raw.to_string());
            rest = &rest[end..];
        }
        if let Some(r) = rest.strip_prefix(',') {
            rest = r;
        } else if let Some(r) = rest.strip_prefix(']') {
            expect_end(r)?;
            return Ok(items);
        } else {
            return Err("expected `,` or `]` in list".into());
        }
    }
}

/// Control characters (newlines included) would break the one-line format.
fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn needs_quotes(s: &str, in_list: bool) -> bool {
    s.is_empty()
        || s.trim() != s
        || s.starts_with(['[', '"', '\'', '#'])
        || s.contains(" #")
        || (in_list && s.contains([',', '[', ']', '"', '\'', '#']))
}

fn render_scalar(s: &str, in_list: bool) -> String {
    let s = one_line(s);
    if needs_quotes(&s, in_list) {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    }
}

fn render_list<T: ToString>(items: &[T]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|i| render_scalar(&i.to_string(), true))
        .collect();
    format!("[{}]", parts.join(", "))
}

fn render_opt_num(n: Option<u64>) -> String {
    n.map(|n| format!(" {n}")).unwrap_or_default()
}

// MARK: Typed front-matter readers

fn fm_scalar(what: &str, key: &str, v: Option<Value>) -> Result<Option<String>> {
    match v {
        None | Some(Value::Empty) => Ok(None),
        Some(Value::Scalar(s)) => Ok(Some(s)),
        Some(Value::List(_)) => Err(Error::parse(what, format!("`{key}` must not be a list"))),
    }
}

fn fm_list(what: &str, key: &str, v: Option<Value>) -> Result<Vec<String>> {
    match v {
        None | Some(Value::Empty) => Ok(Vec::new()),
        Some(Value::List(l)) => Ok(l),
        Some(Value::Scalar(_)) => Err(Error::parse(
            what,
            format!("`{key}` must be a list like [a, b]"),
        )),
    }
}

fn fm_num(what: &str, key: &str, v: Option<Value>) -> Result<Option<u64>> {
    match fm_scalar(what, key, v)? {
        None => Ok(None),
        Some(s) => s
            .parse::<u64>()
            .ok()
            .filter(|n| *n >= 1 && s.bytes().all(|b| b.is_ascii_digit()))
            .map(Some)
            .ok_or_else(|| {
                Error::parse(
                    what,
                    format!("`{key}` must be a positive number, got {s:?}"),
                )
            }),
    }
}

fn fm_required(what: &str, key: &str, v: Option<Value>) -> Result<String> {
    fm_scalar(what, key, v)?.ok_or_else(|| Error::parse(what, format!("`{key}` is required")))
}

fn reject_unknown(what: &str, fm: &Fm) -> Result<()> {
    match fm.entries.first() {
        Some((k, _)) => Err(Error::parse(
            what,
            format!("unknown front matter key `{k}`"),
        )),
        None => Ok(()),
    }
}

/// Re-labels an error (e.g. an id parse error) with the file it came from.
fn with_what<T>(what: &str, key: &str, r: Result<T>) -> Result<T> {
    r.map_err(|e| match e {
        Error::Parse { message, .. } => Error::parse(what, format!("`{key}`: {message}")),
        other => Error::parse(what, format!("`{key}`: {other}")),
    })
}

// MARK: Sections

/// Body text: no edge blank lines (lines already right-trimmed by split_doc).
fn body_text(lines: &[String]) -> String {
    let start = lines.iter().position(|l| !l.is_empty());
    let end = lines.iter().rposition(|l| !l.is_empty());
    match (start, end) {
        (Some(s), Some(e)) => lines[s..=e].join("\n"),
        _ => String::new(),
    }
}

/// `- x`, `* x`, `+ x`, `1. x`, `1) x`, or a bare `-`/`*`/`+` → the item text.
fn bullet_of(line: &str) -> Option<&str> {
    if matches!(line, "-" | "*" | "+") {
        return Some("");
    }
    for p in ["- ", "* ", "+ "] {
        if let Some(r) = line.strip_prefix(p) {
            return Some(r.trim());
        }
    }
    let digits = line.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=3).contains(&digits) {
        let r = &line[digits..];
        if let Some(r) = r.strip_prefix(". ").or_else(|| r.strip_prefix(") ")) {
            return Some(r.trim());
        }
    }
    None
}

fn list_items(lines: &[String]) -> Vec<String> {
    let mut items: Vec<Vec<String>> = Vec::new();
    let mut after_blank = true;
    for line in lines {
        if line.trim().is_empty() {
            after_blank = true;
            continue;
        }
        let indented = line.starts_with([' ', '\t']);
        let bullet = if indented { None } else { bullet_of(line) };
        if let Some(b) = bullet {
            items.push(vec![b.to_string()]);
        } else if items.is_empty() || (after_blank && !indented) {
            items.push(vec![line.trim().to_string()]);
        } else if let Some(last) = items.last_mut() {
            last.push(line.trim().to_string());
        }
        after_blank = false;
    }
    items
        .into_iter()
        .map(|parts| {
            parts
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect()
}

/// The text a section body renders as: right-trimmed lines, no edge blank lines,
/// heading-like lines outside fences escaped, unclosed fences closed. Idempotent.
fn normalize_text(s: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut fence: Option<&str> = None;
    for raw in s.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim_end();
        if let Some(open) = fence {
            if line.starts_with(open) {
                fence = None;
            }
        } else if heading_of(line).is_some() {
            out.push(format!("\\{line}"));
            continue;
        } else if let Some(f) = is_fence(line) {
            fence = Some(f);
        }
        out.push(line.to_string());
    }
    if let Some(f) = fence {
        out.push(f.to_string());
    }
    body_text(&out)
}

fn normalize_item(s: &str) -> String {
    s.split('\n')
        .map(|l| one_line(l).trim().to_string())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn render_items(items: &[String]) -> String {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let item = normalize_item(item);
        let mut lines = item.split('\n');
        match lines.next() {
            Some(first) if !first.is_empty() => out.push(format!("- {first}")),
            _ => out.push("-".to_string()),
        }
        out.extend(lines.map(|l| format!("  {l}")));
    }
    out.join("\n")
}

fn push_section(out: &mut String, heading: &str, body: &str) {
    out.push_str("\n## ");
    out.push_str(heading);
    out.push('\n');
    if !body.is_empty() {
        out.push('\n');
        out.push_str(body);
        out.push('\n');
    }
}

/// An extra section's heading, kept from colliding with known ones on re-parse.
fn extra_heading(h: &str, known: &[&str]) -> String {
    let h = one_line(h).trim().to_string();
    let h = if h.is_empty() { "Notes".to_string() } else { h };
    if known.iter().any(|k| k.eq_ignore_ascii_case(&h)) {
        format!("{h} (extra)")
    } else {
        h
    }
}

fn push_extras(out: &mut String, extra: &[(String, String)], known: &[&str]) {
    for (h, b) in extra {
        push_section(out, &extra_heading(h, known), &normalize_text(b));
    }
}

type Sorted = (Vec<Option<Vec<String>>>, Vec<(String, String)>);

/// Assigns each section to a known slot (by case-insensitive name) or to extras.
fn sort_sections(what: &str, sections: Vec<Section>, known: &[&str]) -> Result<Sorted> {
    let mut slots: Vec<Option<Vec<String>>> = vec![None; known.len()];
    let mut extra = Vec::new();
    for s in sections {
        match known
            .iter()
            .position(|k| k.eq_ignore_ascii_case(&s.heading))
        {
            Some(i) if slots[i].is_some() => {
                return Err(Error::parse(
                    what,
                    format!("section `## {}` appears twice", known[i]),
                ))
            }
            Some(i) => slots[i] = Some(s.lines),
            None => extra.push((s.heading, body_text(&s.lines))),
        }
    }
    Ok((slots, extra))
}

const TASK_SECTIONS: [&str; 5] = ["Goal", "Context", "Acceptance", "Plan", "Outcome"];
const PHASE_SECTIONS: [&str; 6] = [
    "Goal",
    "Scope",
    "Out of scope",
    "Exit criteria",
    "Tasks",
    "Decisions",
];

fn slot_text(slots: &mut [Option<Vec<String>>], i: usize) -> String {
    slots[i].take().map(|l| body_text(&l)).unwrap_or_default()
}

fn slot_items(slots: &mut [Option<Vec<String>>], i: usize) -> Vec<String> {
    slots[i].take().map(|l| list_items(&l)).unwrap_or_default()
}

// MARK: Task files

pub fn parse_task(path: &Path, text: &str) -> Result<TaskDoc> {
    let what = path.display().to_string();
    let (mut fm, sections) = split_doc(&what, text)?;

    let id: TaskId = with_what(
        &what,
        "task",
        fm_required(&what, "task", fm.take("task"))?.parse(),
    )?;
    let title = fm_scalar(&what, "title", fm.take("title"))?.unwrap_or_default();
    let issue = fm_num(&what, "issue", fm.take("issue"))?;
    let depends_on = fm_list(&what, "depends_on", fm.take("depends_on"))?
        .iter()
        .map(|d| with_what(&what, "depends_on", d.parse::<TaskId>()))
        .collect::<Result<Vec<_>>>()?;
    let areas = fm_list(&what, "areas", fm.take("areas"))?;
    let size = match fm_required(&what, "size", fm.take("size"))?.as_str() {
        "S" | "s" => Size::S,
        "M" | "m" => Size::M,
        "L" | "l" => Size::L,
        other => {
            return Err(Error::parse(
                &what,
                format!("`size` must be S, M or L, got {other:?}"),
            ))
        }
    };
    reject_unknown(&what, &fm)?;

    let (mut slots, extra) = sort_sections(&what, sections, &TASK_SECTIONS)?;
    let slug = file_name(path)
        .and_then(parse_task_file_name)
        .map(|(_, s)| s.to_string())
        .unwrap_or_else(|| slugify(&title));

    Ok(TaskDoc {
        id,
        slug,
        title,
        issue,
        depends_on,
        areas,
        size,
        goal: slot_text(&mut slots, 0),
        context: slot_text(&mut slots, 1),
        acceptance: slot_items(&mut slots, 2),
        plan: slot_text(&mut slots, 3),
        outcome: slot_text(&mut slots, 4),
        extra,
        path: path.to_path_buf(),
    })
}

pub fn render_task(t: &TaskDoc) -> String {
    let mut out = String::from("---\n");
    out.push_str(&format!("task: {}\n", t.id));
    out.push_str(&format!("title: {}\n", render_scalar(&t.title, false)));
    out.push_str(&format!("issue:{}\n", render_opt_num(t.issue)));
    out.push_str(&format!("depends_on: {}\n", render_list(&t.depends_on)));
    out.push_str(&format!("areas: {}\n", render_list(&t.areas)));
    out.push_str(&format!("size: {}\n", t.size.as_str()));
    out.push_str("---\n");
    push_section(&mut out, "Goal", &normalize_text(&t.goal));
    push_section(&mut out, "Context", &normalize_text(&t.context));
    push_section(&mut out, "Acceptance", &render_items(&t.acceptance));
    push_section(&mut out, "Plan", &normalize_text(&t.plan));
    push_section(&mut out, "Outcome", &normalize_text(&t.outcome));
    push_extras(&mut out, &t.extra, &TASK_SECTIONS);
    out
}

// MARK: Phase files

pub fn parse_phase(path: &Path, text: &str) -> Result<PhaseDoc> {
    let what = path.display().to_string();
    let (mut fm, sections) = split_doc(&what, text)?;

    let id: PhaseId = with_what(
        &what,
        "phase",
        fm_required(&what, "phase", fm.take("phase"))?.parse(),
    )?;
    let title = fm_scalar(&what, "title", fm.take("title"))?.unwrap_or_default();
    let branch = fm_scalar(&what, "branch", fm.take("branch"))?.unwrap_or_default();
    let issue = fm_num(&what, "issue", fm.take("issue"))?;
    let milestone = fm_num(&what, "milestone", fm.take("milestone"))?;
    let depends_on = fm_list(&what, "depends_on", fm.take("depends_on"))?
        .iter()
        .map(|d| with_what(&what, "depends_on", d.parse::<PhaseId>()))
        .collect::<Result<Vec<_>>>()?;
    reject_unknown(&what, &fm)?;

    // Slot 4 (Tasks) is generated from the task files: read and dropped.
    let (mut slots, extra) = sort_sections(&what, sections, &PHASE_SECTIONS)?;
    let slug = path
        .parent()
        .and_then(file_name)
        .and_then(parse_phase_dir_name)
        .map(|(_, s)| s.to_string())
        .unwrap_or_else(|| slugify(&title));

    Ok(PhaseDoc {
        id,
        slug,
        title,
        branch,
        issue,
        milestone,
        depends_on,
        goal: slot_text(&mut slots, 0),
        scope: slot_text(&mut slots, 1),
        out_of_scope: slot_text(&mut slots, 2),
        exit_criteria: slot_items(&mut slots, 3),
        decisions: slot_items(&mut slots, 5),
        extra,
        path: path.to_path_buf(),
    })
}

fn table_cell(s: &str) -> String {
    let s = one_line(s).replace('|', "\\|");
    let s = s.trim();
    if s.is_empty() {
        "-".to_string()
    } else {
        s.to_string()
    }
}

fn render_tasks_table(tasks: &[TaskDoc]) -> String {
    let mut out = String::from("| id | title | issue | depends_on |\n|---|---|---|---|");
    for t in tasks {
        let deps: Vec<String> = t.depends_on.iter().map(|d| d.to_string()).collect();
        out.push_str(&format!(
            "\n| {} | {} | {} | {} |",
            t.id,
            table_cell(&t.title),
            t.issue
                .map(|n| format!("#{n}"))
                .unwrap_or_else(|| "-".into()),
            table_cell(&deps.join(", ")),
        ));
    }
    out
}

/// Renders PHASE.md including the generated `## Tasks` table from `phase.tasks`.
pub fn render_phase(phase: &Phase) -> String {
    let p = &phase.doc;
    let mut out = String::from("---\n");
    out.push_str(&format!("phase: {}\n", p.id));
    out.push_str(&format!("title: {}\n", render_scalar(&p.title, false)));
    out.push_str(&format!("branch: {}\n", render_scalar(&p.branch, false)));
    out.push_str(&format!("issue:{}\n", render_opt_num(p.issue)));
    out.push_str(&format!("milestone:{}\n", render_opt_num(p.milestone)));
    out.push_str(&format!("depends_on: {}\n", render_list(&p.depends_on)));
    out.push_str("---\n");
    push_section(&mut out, "Goal", &normalize_text(&p.goal));
    push_section(&mut out, "Scope", &normalize_text(&p.scope));
    push_section(&mut out, "Out of scope", &normalize_text(&p.out_of_scope));
    push_section(&mut out, "Exit criteria", &render_items(&p.exit_criteria));
    push_section(&mut out, "Tasks", &render_tasks_table(&phase.tasks));
    push_section(&mut out, "Decisions", &render_items(&p.decisions));
    push_extras(&mut out, &p.extra, &PHASE_SECTIONS);
    out
}

// MARK: Disk

fn with_path(path: &Path, e: io::Error) -> Error {
    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn not_regular(path: &Path) -> Error {
    Error::parse(
        path.display().to_string(),
        "not a regular file (symlinks, devices and pipes are refused)",
    )
}

/// Opens `path` for reading without following a final symlink and without blocking on a
/// FIFO, so a swap between the `symlink_metadata` check and the open can't redirect it.
fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    opts.open(path)
}

/// Reads a plan file. Only regular files are read (never through a symlink), and the read
/// itself stops past `MAX_FILE_BYTES`, so a device or a growing file can't exhaust memory.
fn read_file(path: &Path) -> Result<String> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path).map_err(|e| with_path(path, e))?;
    if !meta.file_type().is_file() {
        return Err(not_regular(path));
    }
    let f = open_no_follow(path).map_err(|e| with_path(path, e))?;
    if !f.metadata().map_err(|e| with_path(path, e))?.is_file() {
        return Err(not_regular(path));
    }
    let mut buf = Vec::new();
    f.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| with_path(path, e))?;
    if buf.len() as u64 > MAX_FILE_BYTES {
        return Err(Error::parse(
            path.display().to_string(),
            format!("file is larger than {MAX_FILE_BYTES} bytes"),
        ));
    }
    String::from_utf8(buf).map_err(|_| {
        with_path(
            path,
            io::Error::new(io::ErrorKind::InvalidData, "file is not valid UTF-8"),
        )
    })
}

/// `<repo_root>/.breaker/phases` if it is a real directory, `None` if it (or `.breaker`)
/// doesn't exist or isn't a directory. A symlink at either level is an error: following it
/// would make breaker read or write outside the repo.
fn phases_root(repo_root: &Path) -> Result<Option<PathBuf>> {
    let root = repo_root.join(PHASES_DIR);
    let breaker_dir = root.parent().unwrap_or(repo_root);
    for p in [breaker_dir, root.as_path()] {
        match fs::symlink_metadata(p) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(Error::parse(
                    p.display().to_string(),
                    "is a symlink; breaker only reads a real directory here",
                ))
            }
            Ok(m) if m.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(with_path(p, e)),
        }
    }
    Ok(Some(root))
}

/// Entries of `dir` that are real directories (`want_dir`) or regular files. Symlinks are
/// skipped so a committed link can't make breaker read files outside the repo.
fn entries(dir: &Path, want_dir: bool) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir).map_err(|e| with_path(dir, e))? {
        let e = e.map_err(|e| with_path(dir, e))?;
        let ft = e.file_type().map_err(|err| with_path(&e.path(), err))?;
        let ok = if want_dir { ft.is_dir() } else { ft.is_file() };
        if let (true, Some(name)) = (ok, e.file_name().to_str()) {
            out.push((name.to_string(), e.path()));
        }
    }
    Ok(out)
}

fn load_phase_dir(dir: &Path) -> Result<Phase> {
    let phase_path = dir.join("PHASE.md");
    let doc = parse_phase(&phase_path, &read_file(&phase_path)?)?;
    let mut tasks = Vec::new();
    for (name, path) in entries(dir, false)? {
        if let Some((n, _)) = parse_task_file_name(&name) {
            tasks.push((n, parse_task(&path, &read_file(&path)?)?));
        }
    }
    tasks.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.path.cmp(&b.1.path)));
    Ok(Phase {
        doc,
        tasks: tasks.into_iter().map(|(_, t)| t).collect(),
    })
}

/// Every phase under `<repo_root>/.breaker/phases`, ascending by phase number.
/// Entries not named `PNN-slug` / `TNN-slug.md` are ignored; a matching phase directory
/// without PHASE.md, or any malformed file, is an error naming the file.
pub fn load(repo_root: &Path) -> Result<Vec<Phase>> {
    let Some(root) = phases_root(repo_root)? else {
        return Ok(Vec::new());
    };
    let mut phases = Vec::new();
    for (name, path) in entries(&root, true)? {
        if let Some((n, _)) = parse_phase_dir_name(&name) {
            phases.push((n, load_phase_dir(&path)?));
        }
    }
    phases.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.doc.path.cmp(&b.1.doc.path)));
    Ok(phases.into_iter().map(|(_, p)| p).collect())
}

/// Highest `<letter>NN-` number among the entries (files or directories, any suffix) of
/// `dir`; 0 when there are none.
fn max_number(dir: &Path, letter: char) -> Result<u8> {
    let mut max = 0u8;
    for e in fs::read_dir(dir).map_err(|e| with_path(dir, e))? {
        let e = e.map_err(|e| with_path(dir, e))?;
        let name = e.file_name();
        if let Some((n, _)) = name.to_str().and_then(|s| split_numbered(s, letter)) {
            max = max.max(n);
        }
    }
    Ok(max)
}

/// A claim on one number in a directory: the marker file `.<letter>NN.reserve`, created
/// exclusively and removed on drop.
struct Reservation(PathBuf);

impl Drop for Reservation {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Reserves the next number in `dir`: one past the highest existing entry, never reused,
/// even when several breaker processes run at once. The marker is taken with `create_new`,
/// then `dir` is scanned again; if another entry now has this number or a higher one, the
/// marker is dropped and the next number is tried. The caller must create its entry before
/// dropping the reservation, so a later reserver's rescan sees it. A marker left by a crash
/// only makes that number get skipped.
fn reserve_number(dir: &Path, letter: char, what: &str) -> Result<(u8, Reservation)> {
    let mut floor = 1u8;
    loop {
        let n = (max_number(dir, letter)? + 1).max(floor);
        if n > 99 {
            return Err(Error::Other(format!(
                "no {what} numbers left in {} (99 is the maximum)",
                dir.display()
            )));
        }
        let marker = dir.join(format!(".{letter}{n:02}.reserve"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker)
        {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                floor = n + 1;
                continue;
            }
            Err(e) => return Err(with_path(&marker, e)),
        }
        let held = Reservation(marker);
        if max_number(dir, letter)? >= n {
            floor = n + 1;
            continue;
        }
        return Ok((n, held));
    }
}

fn phase_dir(repo_root: &Path, id: PhaseId) -> Result<PathBuf> {
    let found: Vec<PathBuf> = if let Some(root) = phases_root(repo_root)? {
        entries(&root, true)?
            .into_iter()
            .filter(|(n, _)| parse_phase_dir_name(n).is_some_and(|(x, _)| x == id.0))
            .map(|(_, p)| p)
            .collect()
    } else {
        Vec::new()
    };
    match found.as_slice() {
        [one] => Ok(one.clone()),
        [] => Err(Error::NotFound(format!(
            "phase {id} not found under {PHASES_DIR}; create it with `breaker phase new \"<title>\"`"
        ))),
        _ => Err(Error::Other(format!(
            "more than one directory under {PHASES_DIR} is phase {id}; rename one"
        ))),
    }
}

fn clean_title(title: &str) -> Result<String> {
    let t = one_line(title).trim().to_string();
    if t.is_empty() {
        Err(Error::Usage("a title is required".into()))
    } else {
        Ok(t)
    }
}

/// Creates `PNN-slug/PHASE.md` with the next free phase number. Doesn't touch git.
/// `base_branch` must be non-empty; the phase file doesn't record it (the base lives in
/// `.breaker/config`).
pub fn new_phase(repo_root: &Path, title: &str, base_branch: &str) -> Result<Phase> {
    let title = clean_title(title)?;
    if base_branch.trim().is_empty() {
        return Err(Error::Usage("the base branch can't be empty".into()));
    }
    let wanted = repo_root.join(PHASES_DIR);
    fs::create_dir_all(&wanted).map_err(|e| with_path(&wanted, e))?;
    let root = phases_root(repo_root)?
        .ok_or_else(|| Error::Other(format!("{} is not a directory", wanted.display())))?;
    // Held until the directory exists, so a concurrent `phase new` can't take this number.
    let (n, _reserved) = reserve_number(&root, 'P', "phase")?;
    let id = PhaseId(n);
    let slug = slugify(&title);
    let dir = root.join(format!("{id}-{slug}"));
    fs::create_dir(&dir).map_err(|e| with_path(&dir, e))?;
    let phase = Phase {
        doc: PhaseDoc {
            id,
            branch: phase_branch(id, &slug),
            slug,
            title,
            issue: None,
            milestone: None,
            depends_on: Vec::new(),
            goal: String::new(),
            scope: String::new(),
            out_of_scope: String::new(),
            exit_criteria: Vec::new(),
            decisions: Vec::new(),
            extra: Vec::new(),
            path: dir.join("PHASE.md"),
        },
        tasks: Vec::new(),
    };
    save_phase(&phase)?;
    Ok(phase)
}

/// Creates `TNN-slug.md` in the phase with the next free task number and rewrites PHASE.md.
/// New tasks start at size M with empty sections, so lint flags them until they're written.
pub fn new_task(repo_root: &Path, phase: PhaseId, title: &str) -> Result<TaskDoc> {
    let title = clean_title(title)?;
    let dir = phase_dir(repo_root, phase)?;
    // Refuse to add to a phase whose files don't parse.
    load_phase_dir(&dir)?;
    // Held until the task file exists, so a concurrent `task new` can't take this number.
    let (n, _reserved) = reserve_number(&dir, 'T', "task")?;
    let id = TaskId { phase, task: n };
    let slug = slugify(&title);
    let path = dir.join(format!("T{n:02}-{slug}.md"));
    let task = TaskDoc {
        id,
        slug,
        title,
        issue: None,
        depends_on: Vec::new(),
        areas: Vec::new(),
        size: Size::M,
        goal: String::new(),
        context: String::new(),
        acceptance: Vec::new(),
        plan: String::new(),
        outcome: String::new(),
        extra: Vec::new(),
        path,
    };
    write_atomic_new(&task.path, &render_task(&task))?;
    // Reload so the Tasks table includes every task file present now, ours included.
    save_phase(&load_phase_dir(&dir)?)?;
    Ok(task)
}

/// Writes `contents` to a fresh temp file next to `path`, then `publish(tmp, path)`. The temp
/// file is always removed afterwards (a rename has already moved it).
fn write_via_temp(
    path: &Path,
    contents: &str,
    publish: fn(&Path, &Path) -> io::Result<()>,
) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let name = file_name(path)
        .ok_or_else(|| Error::Other(format!("{}: not a file path", path.display())))?;
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".{name}.tmp-{}-{n}", std::process::id()));
    let result = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        f.write_all(contents.as_bytes())?;
        f.sync_all()?;
        publish(&tmp, path)
    })();
    let _ = fs::remove_file(&tmp);
    result.map_err(|e| with_path(path, e))
}

/// Writes `contents` to `path` through a temp file in the same directory and a rename, so
/// readers see the old file or the new one, never a partial write.
fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    write_via_temp(path, contents, |tmp, path| fs::rename(tmp, path))
}

/// Like `write_atomic`, but for a file that must not exist yet: the temp file is published
/// with a hard link, which fails (AlreadyExists) instead of replacing an existing file.
fn write_atomic_new(path: &Path, contents: &str) -> Result<()> {
    write_via_temp(path, contents, |tmp, path| fs::hard_link(tmp, path))
}

/// Writes a task file (atomic: temp file + rename).
pub fn save_task(t: &TaskDoc) -> Result<()> {
    write_atomic(&t.path, &render_task(t))
}
/// Writes PHASE.md (atomic).
pub fn save_phase(p: &Phase) -> Result<()> {
    write_atomic(&p.doc.path, &render_phase(p))
}

// MARK: Lint

struct Linter<'a> {
    out: Vec<LintIssue>,
    all_tasks: HashSet<TaskId>,
    all_phases: HashSet<PhaseId>,
    seen_phase: HashMap<PhaseId, &'a Path>,
    seen_task: HashMap<TaskId, &'a Path>,
    /// issue number → the id that used it first.
    seen_issue: HashMap<u64, String>,
}

impl<'a> Linter<'a> {
    fn push(&mut self, path: &Path, rule: &'static str, message: String) {
        self.out.push(LintIssue {
            path: path.to_path_buf(),
            rule,
            message,
        });
    }

    fn issue(&mut self, path: &Path, issue: Option<u64>, owner: String) {
        let Some(n) = issue else { return };
        match self.seen_issue.get(&n) {
            Some(first) => {
                let m = format!("issue #{n} is also used by {first}");
                self.push(path, "issue-duplicate", m);
            }
            None => {
                self.seen_issue.insert(n, owner);
            }
        }
    }

    fn slug(&mut self, path: &Path, slug: &str) {
        if !slug_is_valid(slug) {
            self.push(
                path,
                "slug-format",
                format!("slug {slug:?} must be [a-z0-9] words joined by `-`, at most 40 chars"),
            );
        }
    }

    fn criteria(&mut self, path: &Path, items: &[String], what: &str) {
        for (i, c) in items.iter().enumerate() {
            if is_placeholder(c) {
                self.push(
                    path,
                    "acceptance-nonempty",
                    format!("{what} {} is empty or a placeholder", i + 1),
                );
            }
        }
    }

    fn phase(&mut self, phase: &'a Phase) {
        let p = &phase.doc;
        let pp = p.path.as_path();
        match pp
            .parent()
            .and_then(file_name)
            .and_then(parse_phase_dir_name)
        {
            Some((n, _)) if n != p.id.0 => self.push(
                pp,
                "name-matches-frontmatter",
                format!(
                    "directory says P{n:02} but front matter says phase: {}",
                    p.id
                ),
            ),
            Some(_) => {}
            None => self.push(
                pp,
                "name-matches-frontmatter",
                format!("the phase directory must be named {}-<slug>", p.id),
            ),
        }
        if file_name(pp) != Some("PHASE.md") {
            let m = "the phase file must be named PHASE.md".to_string();
            self.push(pp, "name-matches-frontmatter", m);
        }
        let want = phase_branch(p.id, &p.slug);
        if p.branch != want {
            let m = format!("branch is {:?}; expected {want}", p.branch);
            self.push(pp, "name-matches-frontmatter", m);
        }
        if let Some(first) = self.seen_phase.insert(p.id, pp) {
            let m = format!("phase {} is also {}", p.id, first.display());
            self.push(pp, "id-duplicate", m);
        }
        self.slug(pp, &p.slug);
        if p.title.trim().is_empty() {
            self.push(pp, "title-required", "the phase has no title".into());
        } else {
            let subject = crate::commit::plan_message(p.id, &p.title);
            let n = subject.trim_end().chars().count();
            if n > crate::commit::SUBJECT_MAX {
                let m = format!(
                    "the plan commit subject would be {n} characters (max {}): shorten the title",
                    crate::commit::SUBJECT_MAX
                );
                self.push(pp, "title-commit", m);
            }
        }
        if p.goal.trim().is_empty() {
            self.push(pp, "required-sections", "`## Goal` is empty".into());
        }
        if p.exit_criteria.is_empty() {
            let m = "`## Exit criteria` has no bullets".to_string();
            self.push(pp, "required-sections", m);
        }
        self.criteria(pp, &p.exit_criteria, "exit criterion");
        for d in &p.depends_on {
            if *d >= p.id {
                let m = format!("depends on {d}; a phase may depend only on earlier phases");
                self.push(pp, "phase-deps-backwards", m);
            }
            if !self.all_phases.contains(d) {
                self.push(pp, "deps-unknown", format!("depends on unknown phase {d}"));
            }
        }
        self.issue(pp, p.issue, p.id.to_string());
        if is_compound(&p.goal) {
            let m = "the goal joins two things with \"and\"; consider two phases".to_string();
            self.push(pp, "goal-compound", m);
        }
    }

    fn task(&mut self, phase: &Phase, t: &'a TaskDoc) {
        let tp = t.path.as_path();
        if t.id.phase != phase.doc.id {
            let m = format!("task {} is filed under phase {}", t.id, phase.doc.id);
            self.push(tp, "name-matches-frontmatter", m);
        }
        match file_name(tp).and_then(parse_task_file_name) {
            Some((n, _)) if n != t.id.task => self.push(
                tp,
                "name-matches-frontmatter",
                format!(
                    "file name says T{n:02} but front matter says task: {}",
                    t.id
                ),
            ),
            Some(_) => {}
            None => self.push(
                tp,
                "name-matches-frontmatter",
                format!("the task file must be named T{:02}-<slug>.md", t.id.task),
            ),
        }
        if let Some((n, _)) = tp
            .parent()
            .and_then(file_name)
            .and_then(parse_phase_dir_name)
        {
            if n != t.id.phase.0 {
                let m = format!(
                    "directory says P{n:02} but front matter says task: {}",
                    t.id
                );
                self.push(tp, "name-matches-frontmatter", m);
            }
        }
        if let Some(first) = self.seen_task.insert(t.id, tp) {
            let m = format!("task {} is also {}", t.id, first.display());
            self.push(tp, "id-duplicate", m);
        }
        self.slug(tp, &t.slug);
        if t.title.trim().is_empty() {
            self.push(tp, "title-required", "the task has no title".into());
        } else {
            for p in crate::commit::title_problems(&t.title) {
                self.push(tp, "title-commit", format!("{} ({})", p.message, p.rule));
            }
        }
        if t.goal.trim().is_empty() {
            self.push(tp, "required-sections", "`## Goal` is empty".into());
        }
        if t.acceptance.is_empty() {
            let m = "`## Acceptance` has no bullets".to_string();
            self.push(tp, "required-sections", m);
        }
        self.criteria(tp, &t.acceptance, "acceptance bullet");
        if t.size == Size::L {
            let m = "size L is too big for one commit: split it into S/M tasks".to_string();
            self.push(tp, "task-size", m);
        }
        for d in &t.depends_on {
            if !self.all_tasks.contains(d) {
                self.push(tp, "deps-unknown", format!("depends on unknown task {d}"));
            }
            let backwards = d.phase < t.id.phase || (d.phase == t.id.phase && d.task < t.id.task);
            if !backwards {
                let m = format!(
                    "depends on {d}; only lower-numbered tasks in this phase or tasks in earlier phases are allowed"
                );
                self.push(tp, "deps-backwards", m);
            }
        }
        if t.areas.is_empty() {
            let m = "list the files and folders this task may change under `areas`".to_string();
            self.push(tp, "areas-empty", m);
        }
        for a in &t.areas {
            if let Some(why) = area_format_problem(a) {
                self.push(tp, "areas-format", format!("area {a:?} {why}"));
            }
        }
        self.issue(tp, t.issue, t.id.to_string());
        if is_compound(&t.goal) {
            let m =
                "the goal joins two things with \"and\"; if they are two changes, split the task"
                    .to_string();
            self.push(tp, "goal-compound", m);
        }
    }

    fn overlaps(&mut self, phase: &Phase, graph: &HashMap<TaskId, &[TaskId]>) {
        for (i, a) in phase.tasks.iter().enumerate() {
            for b in &phase.tasks[i + 1..] {
                let hit = a
                    .areas
                    .iter()
                    .find_map(|x| b.areas.iter().find(|y| areas_overlap(x, y)).map(|y| (x, y)));
                let Some((x, y)) = hit else { continue };
                if depends_transitively(graph, a.id, b.id)
                    || depends_transitively(graph, b.id, a.id)
                {
                    continue;
                }
                let m = format!(
                    "area {y:?} overlaps {x:?} of {}; make them disjoint or make one depend on the other",
                    a.id
                );
                self.push(&b.path, "areas-overlap", m);
            }
        }
    }
}

fn is_placeholder(s: &str) -> bool {
    let t = s.trim();
    let t = t.strip_prefix("[ ]").unwrap_or(t).trim();
    let t = t.trim_end_matches(['.', ':', '!']).to_ascii_lowercase();
    matches!(
        t.as_str(),
        "" | "todo" | "tbd" | "tk" | "fixme" | "xxx" | "?" | "n/a" | "na" | "-" | "…"
    ) || t.starts_with("todo:")
        || t.starts_with("tbd:")
        || s.trim().trim_matches('.').is_empty()
}

/// Normalized area and whether it names a folder (trailing `/`; `.`/`./` is the whole repo).
fn norm_area(a: &str) -> (String, bool) {
    let mut s = a.trim();
    while let Some(r) = s.strip_prefix("./") {
        s = r;
    }
    if s == "." {
        s = "";
    }
    let folder = s.is_empty() || s.ends_with('/');
    (s.trim_end_matches('/').to_string(), folder)
}

fn area_format_problem(a: &str) -> Option<&'static str> {
    let t = a.trim();
    if t.is_empty() {
        Some("is empty")
    } else if t.starts_with('/') || t.starts_with('~') || t.get(1..2) == Some(":") {
        Some("must be relative to the repo root")
    } else if t.contains('\\') {
        Some("must use `/`, not `\\`")
    } else if t.split('/').any(|c| c == "..") {
        Some("must not contain `..`")
    } else if t.contains("//") {
        Some("must not contain `//`")
    } else if t.contains(['*', '?', '[', ']', '{', '}']) {
        Some("must be a path, not a glob (end folders with `/`)")
    } else {
        None
    }
}

/// Does area `a` cover any path area `b` covers? Folders cover everything below them.
fn areas_overlap(a: &str, b: &str) -> bool {
    let ((pa, fa), (pb, fb)) = (norm_area(a), norm_area(b));
    let under = |p: &str, folder: &str| folder.is_empty() || p.starts_with(&format!("{folder}/"));
    pa == pb || (fa && under(&pb, &pa)) || (fb && under(&pa, &pb))
}

/// Whether the goal's first sentence (code spans removed) contains the word "and".
fn is_compound(goal: &str) -> bool {
    let flat = goal.replace(['\n', '\t'], " ");
    let mut text = String::new();
    let mut in_code = false;
    for c in flat.chars() {
        if c == '`' {
            in_code = !in_code;
        } else if !in_code {
            text.push(c);
        }
    }
    let end = [". ", "; ", "? ", "! "]
        .iter()
        .filter_map(|p| text.find(p))
        .min()
        .unwrap_or(text.len());
    text[..end]
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w.eq_ignore_ascii_case("and"))
}

/// Does `from` depend on `to`, directly or through other tasks? Safe against cycles.
fn depends_transitively(graph: &HashMap<TaskId, &[TaskId]>, from: TaskId, to: TaskId) -> bool {
    let mut seen = HashSet::new();
    let mut stack = vec![from];
    while let Some(t) = stack.pop() {
        for d in graph.get(&t).copied().unwrap_or(&[]) {
            if *d == to {
                return true;
            }
            if seen.insert(*d) {
                stack.push(*d);
            }
        }
    }
    false
}

/// Every mechanically checkable rule from STRUCTURE.md, across all phases. Issues come out
/// phase by phase (phase checks, then each task, then area overlaps). See `RULES` for the
/// ids and `LintIssue::is_warning` for which ones only advise.
pub fn lint(phases: &[Phase]) -> Vec<LintIssue> {
    let graph: HashMap<TaskId, &[TaskId]> = phases
        .iter()
        .flat_map(|p| p.tasks.iter().map(|t| (t.id, t.depends_on.as_slice())))
        .collect();
    let mut l = Linter {
        out: Vec::new(),
        all_tasks: graph.keys().copied().collect(),
        all_phases: phases.iter().map(|p| p.doc.id).collect(),
        seen_phase: HashMap::new(),
        seen_task: HashMap::new(),
        seen_issue: HashMap::new(),
    };
    for phase in phases {
        l.phase(phase);
        for t in &phase.tasks {
            l.task(phase, t);
        }
        l.overlaps(phase, &graph);
    }
    l.out
}

pub fn find_task(phases: &[Phase], id: TaskId) -> Option<&TaskDoc> {
    phases
        .iter()
        .find(|p| p.doc.id == id.phase)?
        .tasks
        .iter()
        .find(|t| t.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const STRUCTURE: &str = include_str!("../assets/STRUCTURE.md");

    fn tid(s: &str) -> TaskId {
        s.parse().unwrap()
    }

    fn task(id: &str, path: &str) -> TaskDoc {
        TaskDoc {
            id: tid(id),
            slug: parse_task_file_name(file_name(Path::new(path)).unwrap())
                .map(|(_, s)| s.to_string())
                .unwrap_or_else(|| "x".into()),
            title: "Add a thing".into(),
            issue: None,
            depends_on: vec![],
            areas: vec![format!("src/{}.rs", id.to_lowercase())],
            size: Size::S,
            goal: "Add the thing.".into(),
            context: String::new(),
            acceptance: vec!["Test `thing_works` passes.".into()],
            plan: String::new(),
            outcome: String::new(),
            extra: vec![],
            path: PathBuf::from(path),
        }
    }

    fn phase(n: u8, slug: &str, tasks: Vec<TaskDoc>) -> Phase {
        let id = PhaseId(n);
        Phase {
            doc: PhaseDoc {
                id,
                slug: slug.into(),
                title: "A phase".into(),
                branch: phase_branch(id, slug),
                issue: None,
                milestone: None,
                depends_on: vec![],
                goal: "Ship the feature.".into(),
                scope: String::new(),
                out_of_scope: String::new(),
                exit_criteria: vec!["Test `e2e` passes.".into()],
                decisions: vec![],
                extra: vec![],
                path: PathBuf::from(format!("{PHASES_DIR}/{id}-{slug}/PHASE.md")),
            },
            tasks,
        }
    }

    /// A clean two-phase plan: P01 (T01, T02 → T01), P02 (T01 → P01-T02).
    fn clean_plan() -> Vec<Phase> {
        let d = format!("{PHASES_DIR}/P01-core");
        let mut t2 = task("P01-T02", &format!("{d}/T02-two.md"));
        t2.depends_on = vec![tid("P01-T01")];
        t2.areas = vec!["src/two/".into()];
        let p1 = phase(
            1,
            "core",
            vec![task("P01-T01", &format!("{d}/T01-one.md")), t2],
        );
        let mut t3 = task("P02-T01", &format!("{PHASES_DIR}/P02-ui/T01-three.md"));
        t3.depends_on = vec![tid("P01-T02")];
        let mut p2 = phase(2, "ui", vec![t3]);
        p2.doc.depends_on = vec![PhaseId(1)];
        vec![p1, p2]
    }

    fn rules(issues: &[LintIssue]) -> Vec<&'static str> {
        issues.iter().map(|i| i.rule).collect()
    }

    fn assert_round_trip_task(t: &TaskDoc) {
        let once = render_task(t);
        let parsed = parse_task(&t.path, &once).unwrap_or_else(|e| panic!("{e}\n{once}"));
        assert_eq!(render_task(&parsed), once, "task round trip");
    }

    fn assert_round_trip_phase(p: &Phase) {
        let once = render_phase(p);
        let doc = parse_phase(&p.doc.path, &once).unwrap_or_else(|e| panic!("{e}\n{once}"));
        let again = Phase {
            doc,
            tasks: p.tasks.clone(),
        };
        assert_eq!(render_phase(&again), once, "phase round trip");
    }

    // MARK: slugify

    #[test]
    fn slugify_cases() {
        assert_eq!(slugify("Add login endpoint"), "add-login-endpoint");
        assert_eq!(slugify("  OAuth2 / PKCE -- flow!! "), "oauth2-pkce-flow");
        assert_eq!(slugify("Don't panic"), "dont-panic");
        assert_eq!(slugify("café crème"), "caf-cr-me");
        assert_eq!(slugify(""), "task");
        assert_eq!(slugify("!!!"), "task");
        assert_eq!(slugify("日本語"), "task");
        let long = slugify(&"word ".repeat(30));
        assert!(long.len() <= 40 && slug_is_valid(&long), "{long}");
        let exact = slugify(&format!("{} b", "a".repeat(39)));
        assert!(slug_is_valid(&exact), "{exact}");
        for t in ["a-b", "x_y z", "--a--", "A1 b2", &"z".repeat(100)] {
            assert!(slug_is_valid(&slugify(t)), "{t}");
        }
    }

    #[test]
    fn name_patterns() {
        assert_eq!(parse_phase_dir_name("P02-auth"), Some((2, "auth")));
        assert_eq!(parse_task_file_name("T10-a-b.md"), Some((10, "a-b")));
        for bad in [
            "P00-x", "P2-x", "P02", "P02-", "p02-x", "Q02-x", "P0a-x", "PÄ-x",
        ] {
            assert_eq!(parse_phase_dir_name(bad), None, "{bad}");
        }
        for bad in [
            "T01-x.txt",
            "T01.md",
            "T01-.md",
            "t01-x.md",
            "T00-x.md",
            "PHASE.md",
        ] {
            assert_eq!(parse_task_file_name(bad), None, "{bad}");
        }
    }

    // MARK: parse and render

    #[test]
    fn task_golden_render() {
        let mut t = task("P02-T03", ".breaker/phases/P02-auth/T03-refresh.md");
        t.title = "Rotate refresh tokens".into();
        t.issue = Some(43);
        t.depends_on = vec![tid("P02-T01")];
        t.areas = vec!["src/auth/refresh.rs".into(), "tests/auth/".into()];
        t.goal = "Rotate tokens.".into();
        t.acceptance = vec!["one".into(), "two\nmore".into()];
        t.extra = vec![("Notes".into(), "n".into())];
        let want = "---\ntask: P02-T03\ntitle: Rotate refresh tokens\nissue: 43\n\
depends_on: [P02-T01]\nareas: [src/auth/refresh.rs, tests/auth/]\nsize: S\n---\n\n\
## Goal\n\nRotate tokens.\n\n## Context\n\n## Acceptance\n\n- one\n- two\n  more\n\n\
## Plan\n\n## Outcome\n\n## Notes\n\nn\n";
        assert_eq!(render_task(&t), want);
        assert_eq!(parse_task(&t.path, want).unwrap(), t);
    }

    #[test]
    fn readme_style_task_parses() {
        let text = "\u{feff}---\r\n# leading comment\r\nsize: s        # S ≤ ~150 lines\r\n\
task: P02-T03\r\nissue: 43\r\ndepends_on: [ P02-T01 ,P01-T02 ]\r\n\
areas: [\"src/a,b.rs\", 'it''s/', src/auth/] # trailing\r\ntitle: 'Quoted: title'\r\n---\r\n\
\r\n## goal   \r\none or two sentences  \r\n## CONTEXT\r\nRead `x`.\r\n\r\n## Acceptance\r\n\
1. first\r\n   cont\r\n* second\r\n\r\nprose item\r\n## Plan\r\n## Outcome\r\n";
        let t = parse_task(Path::new("P02-auth/T03-refresh.md"), text).unwrap();
        assert_eq!(t.size, Size::S);
        assert_eq!(t.issue, Some(43));
        assert_eq!(t.depends_on, vec![tid("P02-T01"), tid("P01-T02")]);
        assert_eq!(t.areas, vec!["src/a,b.rs", "it's/", "src/auth/"]);
        assert_eq!(t.title, "Quoted: title");
        assert_eq!(t.goal, "one or two sentences");
        assert_eq!(t.context, "Read `x`.");
        assert_eq!(t.acceptance, vec!["first\ncont", "second", "prose item"]);
        assert_eq!(t.slug, "refresh");
        assert_round_trip_task(&t);
    }

    #[test]
    fn slug_falls_back_to_title_for_odd_paths() {
        let text = render_task(&task("P01-T01", "x.md"));
        let t = parse_task(Path::new("somewhere/odd.md"), &text).unwrap();
        assert_eq!(t.slug, "add-a-thing");
    }

    #[test]
    fn round_trip_survives_hostile_values() {
        let titles = [
            "",
            " padded ",
            "#hash",
            "a #b",
            "[bracket",
            "\"quoted\"",
            "'single'",
            "back\\slash \\\"",
            "multi\nline\ttitle",
            "colon: here",
            "ünïcödé ✓",
            "trailing \\",
        ];
        let bodies = [
            "",
            "plain",
            "## looks like a heading\nmore",
            "```\n## inside fence\n```\n## outside",
            "```rust\nunclosed fence\n## still inside",
            "~~~\n```\n## inside tilde\n~~~",
            "\n\n  indented  \r\n\n\ntrailing   \n\n",
            "\\## already escaped",
            "---\n---",
            "- a list\n- in text",
            "##no space\n## \n##",
        ];
        let areas = [
            vec![],
            vec!["a,b".to_string(), "[x]".into(), " sp ".into(), "".into()],
            vec!["q\"uote".into(), "it's".into(), "#h".into(), "a]b".into()],
        ];
        let items = [
            vec![],
            vec!["".into()],
            vec!["a\n\n  b  \n".into(), "## h".into(), "- nested".into()],
            vec!["```\n## x".into(), "1. num".into(), "\n".into()],
        ];
        for (i, title) in titles.iter().enumerate() {
            for (j, body) in bodies.iter().enumerate() {
                let mut t = task("P01-T01", "P01-a/T01-a.md");
                t.title = title.to_string();
                t.goal = body.to_string();
                t.context = bodies[(j + 1) % bodies.len()].to_string();
                t.plan = bodies[(j + 3) % bodies.len()].to_string();
                t.outcome = bodies[(j + 5) % bodies.len()].to_string();
                t.areas = areas[(i + j) % areas.len()].clone();
                t.acceptance = items[(i + j) % items.len()].clone();
                t.extra = vec![
                    ("Goal".into(), body.to_string()),
                    ("".into(), "x".into()),
                    ("multi\nline".into(), body.to_string()),
                    ("Notes".into(), String::new()),
                ];
                assert_round_trip_task(&t);

                let mut p = phase(1, "a", vec![t.clone()]);
                p.doc.title = title.to_string();
                p.doc.branch = title.to_string();
                p.doc.goal = body.to_string();
                p.doc.scope = bodies[(j + 2) % bodies.len()].to_string();
                p.doc.out_of_scope = bodies[(j + 4) % bodies.len()].to_string();
                p.doc.exit_criteria = items[(i + j + 1) % items.len()].clone();
                p.doc.decisions = items[(i + j + 2) % items.len()].clone();
                p.doc.extra = vec![("tasks".into(), body.to_string())];
                assert_round_trip_phase(&p);
            }
        }
    }

    #[test]
    fn body_heading_lines_are_escaped_not_split() {
        let mut t = task("P01-T01", "P01-a/T01-a.md");
        t.context = "intro\n## Outcome\nsneaky".into();
        let text = render_task(&t);
        let back = parse_task(&t.path, &text).unwrap();
        assert_eq!(back.outcome, "");
        assert_eq!(back.context, "intro\n\\## Outcome\nsneaky");
        assert!(back.extra.is_empty());
    }

    #[test]
    fn fenced_headings_stay_in_their_section() {
        let text = "---\ntask: P01-T01\nsize: S\n---\n## Context\n```sh\n## not a heading\n```\n## Plan\nstep\n";
        let t = parse_task(Path::new("T01-a.md"), text).unwrap();
        assert_eq!(t.context, "```sh\n## not a heading\n```");
        assert_eq!(t.plan, "step");
    }

    #[test]
    fn unknown_sections_preserved_in_order() {
        let text = "---\ntask: P01-T01\nsize: M\n---\n## Risks\nr\n## Goal\ng\n## Links\nl\n";
        let t = parse_task(Path::new("T01-a.md"), text).unwrap();
        assert_eq!(
            t.extra,
            vec![("Risks".into(), "r".into()), ("Links".into(), "l".into())]
        );
        assert_eq!(t.goal, "g");
        assert_round_trip_task(&t);
    }

    #[test]
    fn parse_errors_name_the_file() {
        let p = Path::new(".breaker/phases/P01-a/T01-a.md");
        let cases = [
            ("", "front matter"),
            ("task: P01-T01\n", "front matter"),
            ("---\ntask: P01-T01\nsize: S\n", "not closed"),
            (
                "---\ntask: P01-T01\nsize: S\nowner: me\n---\n",
                "unknown front matter key",
            ),
            ("---\ntask: P01-T01\ntask: P01-T02\nsize: S\n---\n", "twice"),
            ("---\n  task: P01-T01\nsize: S\n---\n", "indented"),
            ("---\ntask P01-T01\nsize: S\n---\n", "key: value"),
            ("---\nTask: P01-T01\nsize: S\n---\n", "invalid key"),
            (
                "---\ntask: P1-T1\nsize: S\n---\n",
                "`task`: expected two digits",
            ),
            ("---\nsize: S\n---\n", "`task` is required"),
            ("---\ntask: P01-T01\n---\n", "`size` is required"),
            ("---\ntask: P01-T01\nsize: XL\n---\n", "S, M or L"),
            ("---\ntask: P01-T01\nsize: [S]\n---\n", "must not be a list"),
            ("---\ntask: P01-T01\nsize: S\nissue: 0\n---\n", "positive"),
            ("---\ntask: P01-T01\nsize: S\nissue: -3\n---\n", "positive"),
            ("---\ntask: P01-T01\nsize: S\nissue: +3\n---\n", "positive"),
            (
                "---\ntask: P01-T01\nsize: S\nissue: 99999999999999999999999\n---\n",
                "positive",
            ),
            (
                "---\ntask: P01-T01\nsize: S\nareas: src/\n---\n",
                "must be a list",
            ),
            (
                "---\ntask: P01-T01\nsize: S\nareas: [a, b\n---\n",
                "not closed",
            ),
            (
                "---\ntask: P01-T01\nsize: S\nareas: [a,,b]\n---\n",
                "empty list item",
            ),
            (
                "---\ntask: P01-T01\nsize: S\nareas: [a,]\n---\n",
                "empty list item",
            ),
            (
                "---\ntask: P01-T01\nsize: S\nareas: [a] x\n---\n",
                "unexpected text",
            ),
            (
                "---\ntask: P01-T01\nsize: S\nareas: [\"a\" b]\n---\n",
                "expected `,`",
            ),
            (
                "---\ntask: P01-T01\nsize: S\nareas: [a\"b]\n---\n",
                "needs quotes",
            ),
            (
                "---\ntask: P01-T01\nsize: S\ntitle: \"open\n---\n",
                "unterminated",
            ),
            (
                "---\ntask: P01-T01\nsize: S\ntitle: \"a\" b\n---\n",
                "unexpected text",
            ),
            (
                "---\ntask: P01-T01\nsize: S\ndepends_on: [P01]\n---\n",
                "`depends_on`: expected PNN-TNN",
            ),
            (
                "---\ntask: P01-T01\nsize: S\n---\nstray text\n## Goal\n",
                "before the first",
            ),
            (
                "---\ntask: P01-T01\nsize: S\n---\n## Goal\na\n## goal\nb\n",
                "appears twice",
            ),
        ];
        for (text, needle) in cases {
            let e = parse_task(p, text).expect_err(text).to_string();
            assert!(e.contains(".breaker/phases/P01-a/T01-a.md"), "{e}");
            assert!(e.contains(needle), "{text:?} → {e}");
        }
    }

    #[test]
    fn phase_parse_errors() {
        let p = Path::new("P01-a/PHASE.md");
        for text in [
            "---\ntitle: x\n---\n",
            "---\nphase: P1\n---\n",
            "---\nphase: P01\nmilestone: x\n---\n",
            "---\nphase: P01\ndepends_on: [P01-T01]\n---\n",
            "---\nphase: P01\nsize: S\n---\n",
            "---\nphase: P01\n---\n## Scope\na\n## SCOPE\nb\n",
        ] {
            let e = parse_phase(p, text).expect_err(text).to_string();
            assert!(e.contains("P01-a/PHASE.md"), "{e}");
        }
    }

    #[test]
    fn values_and_comments() {
        assert_eq!(parse_value("").unwrap(), Value::Empty);
        assert_eq!(parse_value("  # c").unwrap(), Value::Empty);
        assert_eq!(parse_value("a#b").unwrap(), Value::Scalar("a#b".into()));
        assert_eq!(parse_value("a #b").unwrap(), Value::Scalar("a".into()));
        assert_eq!(parse_value("a\t# b").unwrap(), Value::Scalar("a".into()));
        assert_eq!(parse_value("[]").unwrap(), Value::List(vec![]));
        assert_eq!(parse_value("[ ] # c").unwrap(), Value::List(vec![]));
        assert_eq!(
            parse_value(r#""a \"q\" \\ \n""#).unwrap(),
            Value::Scalar(r#"a "q" \ \n"#.into())
        );
        assert_eq!(
            parse_value("'it''s'").unwrap(),
            Value::Scalar("it's".into())
        );
        assert_eq!(
            parse_value(r#"["", 'x']"#).unwrap(),
            Value::List(vec!["".into(), "x".into()])
        );
    }

    #[test]
    fn phase_golden_and_tasks_table() {
        let mut p = phase(2, "auth", vec![]);
        let dir = format!("{PHASES_DIR}/P02-auth");
        let mut t1 = task("P02-T01", &format!("{dir}/T01-model.md"));
        t1.title = "Token | model".into();
        t1.issue = Some(41);
        let mut t2 = task("P02-T02", &format!("{dir}/T02-login.md"));
        t2.depends_on = vec![tid("P02-T01"), tid("P01-T01")];
        p.tasks = vec![t1, t2];
        p.doc.issue = Some(40);
        p.doc.milestone = Some(3);
        p.doc.depends_on = vec![PhaseId(1)];
        p.doc.decisions = vec!["2026-01-01: chose JWT".into()];
        let want = "---\nphase: P02\ntitle: A phase\nbranch: phase/P02-auth\nissue: 40\n\
milestone: 3\ndepends_on: [P01]\n---\n\n## Goal\n\nShip the feature.\n\n## Scope\n\n\
## Out of scope\n\n## Exit criteria\n\n- Test `e2e` passes.\n\n## Tasks\n\n\
| id | title | issue | depends_on |\n|---|---|---|---|\n\
| P02-T01 | Token \\| model | #41 | - |\n| P02-T02 | Add a thing | - | P02-T01, P01-T01 |\n\n\
## Decisions\n\n- 2026-01-01: chose JWT\n";
        assert_eq!(render_phase(&p), want);
        // The Tasks table is generated: whatever is in the file is dropped on parse.
        let edited = want.replace("| P02-T01 |", "| hand edit |");
        assert_eq!(parse_phase(&p.doc.path, &edited).unwrap(), p.doc);
        assert_round_trip_phase(&p);
    }

    #[test]
    fn structure_templates_match_the_parser_exactly() {
        let mut blocks = Vec::new();
        let mut cur: Option<Vec<&str>> = None;
        for line in STRUCTURE.lines() {
            match (&mut cur, line) {
                (None, "```markdown") => cur = Some(Vec::new()),
                (Some(b), "```") => {
                    blocks.push(b.join("\n") + "\n");
                    cur = None;
                }
                (Some(b), l) => b.push(l),
                _ => {}
            }
        }
        let phase_tpl = blocks
            .iter()
            .find(|b| b.starts_with("---\nphase:"))
            .unwrap();
        let task_tpl = blocks.iter().find(|b| b.starts_with("---\ntask:")).unwrap();

        let pp = Path::new(".breaker/phases/P02-auth/PHASE.md");
        let doc = parse_phase(pp, phase_tpl).unwrap();
        let ph = Phase { doc, tasks: vec![] };
        assert_eq!(
            &render_phase(&ph),
            phase_tpl,
            "PHASE.md template is canonical"
        );

        let tp = Path::new(".breaker/phases/P02-auth/T03-rotate-refresh-tokens.md");
        let t = parse_task(tp, task_tpl).unwrap();
        assert_eq!(&render_task(&t), task_tpl, "task template is canonical");

        // Linted together (with the task it names as a dependency) they are clean.
        let mut dep = t.clone();
        dep.id = tid("P02-T01");
        dep.depends_on.clear();
        dep.areas = vec!["src/auth/token.rs".into()];
        dep.path = PathBuf::from(".breaker/phases/P02-auth/T01-rotate-refresh-tokens.md");
        let mut p1 = phase(1, "base", vec![]);
        p1.doc.goal = "Base.".into();
        let plan = vec![
            p1,
            Phase {
                doc: ph.doc,
                tasks: vec![dep, t],
            },
        ];
        assert_eq!(lint(&plan), vec![], "templates lint clean");
    }

    #[test]
    fn structure_documents_every_rule() {
        for (id, _) in RULES {
            assert!(STRUCTURE.contains(&format!("`{id}`")), "{id} missing");
        }
        for w in WARNING_RULES {
            assert!(RULES.iter().any(|(id, _)| id == w));
        }
        for key in [
            "task",
            "title",
            "issue",
            "depends_on",
            "areas",
            "size",
            "phase",
            "branch",
            "milestone",
        ] {
            assert!(STRUCTURE.contains(&format!("{key}:")), "{key}");
        }
        for s in TASK_SECTIONS.iter().chain(PHASE_SECTIONS.iter()) {
            assert!(STRUCTURE.contains(&format!("## {s}")), "{s}");
        }
    }

    #[test]
    fn parse_never_panics_on_garbage() {
        let atoms = [
            "---",
            "\n",
            "\r\n",
            "task: P01-T01",
            "phase: P01",
            "size: S",
            "## Goal",
            "## ",
            "```",
            "~~~",
            "- ",
            "[",
            "]",
            "\"",
            "'",
            ",",
            "#",
            " ",
            ":",
            "\\",
            "é",
            "\u{feff}",
            "areas: [",
            "issue: 1",
            "1. ",
            "\t",
            "## Tasks",
            "|",
            "\0",
        ];
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..3000 {
            let mut s = String::new();
            let n = (seed % 40) as usize;
            for _ in 0..n {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                s.push_str(atoms[(seed % atoms.len() as u64) as usize]);
            }
            if let Ok(t) = parse_task(Path::new("T01-a.md"), &s) {
                assert_round_trip_task(&t);
            }
            if let Ok(p) = parse_phase(Path::new("P01-a/PHASE.md"), &s) {
                assert_round_trip_phase(&Phase {
                    doc: p,
                    tasks: vec![],
                });
            }
        }
    }

    // MARK: disk

    #[test]
    fn load_missing_dir_is_empty() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(load(d.path()).unwrap(), vec![]);
    }

    #[test]
    fn new_phase_task_load_and_numbering() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let p1 = new_phase(root, "Core Engine", "main").unwrap();
        assert_eq!(p1.doc.id, PhaseId(1));
        assert_eq!(p1.doc.branch, "phase/P01-core-engine");
        assert!(root
            .join(".breaker/phases/P01-core-engine/PHASE.md")
            .is_file());
        let p2 = new_phase(root, "UI", "main").unwrap();
        assert_eq!(p2.doc.id, PhaseId(2));

        let t1 = new_task(root, PhaseId(1), "Parse args").unwrap();
        let t2 = new_task(root, PhaseId(1), "Help output").unwrap();
        assert_eq!((t1.id, t2.id), (tid("P01-T01"), tid("P01-T02")));
        assert_eq!(t2.size, Size::M);

        // Gaps are never filled: the next number is one past the highest.
        let dir = root.join(".breaker/phases/P01-core-engine");
        fs::rename(dir.join("T01-parse-args.md"), dir.join("T07-parse-args.md")).unwrap();
        let t8 = new_task(root, PhaseId(1), "Later").unwrap();
        assert_eq!(t8.id.task, 8);
        fs::rename(dir.join("T07-parse-args.md"), dir.join("T01-parse-args.md")).unwrap();
        let mut t = parse_task(
            &dir.join("T01-parse-args.md"),
            &fs::read_to_string(dir.join("T01-parse-args.md")).unwrap(),
        )
        .unwrap();
        t.goal = "Parse args.".into();
        save_task(&t).unwrap();

        // Ignored names and stray files.
        fs::write(dir.join("notes.md"), "anything").unwrap();
        fs::write(dir.join("T03.md"), "anything").unwrap();
        fs::create_dir(root.join(".breaker/phases/scratch")).unwrap();
        fs::create_dir(root.join(".breaker/phases/P00-zero")).unwrap();

        let phases = load(root).unwrap();
        assert_eq!(phases.len(), 2);
        assert_eq!(phases[0].doc.id, PhaseId(1));
        let ids: Vec<_> = phases[0].tasks.iter().map(|t| t.id.task).collect();
        assert_eq!(ids, vec![1, 2, 8]);
        assert_eq!(
            find_task(&phases, tid("P01-T01")).unwrap().goal,
            "Parse args."
        );
        assert!(find_task(&phases, tid("P01-T05")).is_none());
        assert!(find_task(&phases, tid("P09-T01")).is_none());

        // PHASE.md lists the tasks new_task created.
        let phase_md = fs::read_to_string(dir.join("PHASE.md")).unwrap();
        assert!(phase_md.contains("| P01-T08 | Later |"), "{phase_md}");

        // No temp files left behind by atomic saves.
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());

        // A phase number past a gap / stray dir is also never reused.
        fs::create_dir(root.join(".breaker/phases/P05-old")).unwrap();
        fs::write(
            root.join(".breaker/phases/P05-old/PHASE.md"),
            "---\nphase: P05\n---\n",
        )
        .unwrap();
        assert_eq!(new_phase(root, "Next", "main").unwrap().doc.id, PhaseId(6));
    }

    #[test]
    fn new_phase_and_task_errors() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        assert!(matches!(
            new_phase(root, "  \n", "main"),
            Err(Error::Usage(_))
        ));
        assert!(matches!(new_phase(root, "x", " "), Err(Error::Usage(_))));
        assert!(matches!(
            new_task(root, PhaseId(1), "x"),
            Err(Error::NotFound(_))
        ));
        new_phase(root, "A", "main").unwrap();
        assert!(matches!(
            new_task(root, PhaseId(1), ""),
            Err(Error::Usage(_))
        ));
        fs::create_dir(root.join(".breaker/phases/P01-dup")).unwrap();
        assert!(matches!(
            new_task(root, PhaseId(1), "x"),
            Err(Error::Other(_))
        ));

        let d = tempfile::tempdir().unwrap();
        fs::create_dir_all(d.path().join(".breaker/phases/P99-last")).unwrap();
        assert!(new_phase(d.path(), "x", "main").is_err());
    }

    #[test]
    fn load_errors_name_the_file() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(".breaker/phases/P01-a");
        fs::create_dir_all(&dir).unwrap();
        let e = load(d.path()).unwrap_err().to_string();
        assert!(e.contains("PHASE.md"), "{e}");
        fs::write(dir.join("PHASE.md"), "---\nphase: P01\n---\n").unwrap();
        fs::write(dir.join("T01-a.md"), "---\ntask: P01-T01\n---\n").unwrap();
        let e = load(d.path()).unwrap_err().to_string();
        assert!(e.contains("T01-a.md") && e.contains("size"), "{e}");
        fs::write(dir.join("T01-a.md"), [0xff, 0xfe, 0x00]).unwrap();
        let e = load(d.path()).unwrap_err().to_string();
        assert!(e.contains("T01-a.md"), "{e}");
    }

    #[cfg(unix)]
    #[test]
    fn load_skips_symlinks() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(".breaker/phases/P01-a");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("PHASE.md"), "---\nphase: P01\n---\n").unwrap();
        let outside = d.path().join("secret");
        fs::write(&outside, "not a task").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("T01-link.md")).unwrap();
        std::os::unix::fs::symlink(&dir, d.path().join(".breaker/phases/P02-link")).unwrap();
        let phases = load(d.path()).unwrap();
        assert_eq!(phases.len(), 1);
        assert!(phases[0].tasks.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_phase_md_is_refused_without_reading_it() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(".breaker/phases/P01-a");
        fs::create_dir_all(&dir).unwrap();
        let outside = d.path().join("outside");
        fs::write(&outside, "---\nSECRET_TOKEN_abc: 1\n---\n").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("PHASE.md")).unwrap();
        let e = load(d.path()).unwrap_err().to_string();
        assert!(e.contains("PHASE.md") && e.contains("regular file"), "{e}");
        assert!(!e.contains("SECRET"), "{e}");
        assert!(new_task(d.path(), PhaseId(1), "x").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn fifo_and_device_targets_fail_fast() {
        use std::os::unix::ffi::OsStrExt;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join(".breaker/phases/P01-a");
        fs::create_dir_all(&dir).unwrap();
        let fifo = d.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        // A FIFO named PHASE.md directly, and a link to one: both refused, neither blocks.
        std::os::unix::fs::symlink(&fifo, dir.join("PHASE.md")).unwrap();
        assert!(load(d.path()).is_err());
        fs::remove_file(dir.join("PHASE.md")).unwrap();
        fs::rename(&fifo, dir.join("PHASE.md")).unwrap();
        let e = load(d.path()).unwrap_err().to_string();
        assert!(e.contains("regular file"), "{e}");
        // Devices report size 0; they are refused by type, not by the size cap.
        let e = read_file(Path::new("/dev/zero")).unwrap_err().to_string();
        assert!(e.contains("regular file"), "{e}");
        fs::remove_file(dir.join("PHASE.md")).unwrap();
        std::os::unix::fs::symlink("/dev/zero", dir.join("PHASE.md")).unwrap();
        assert!(load(d.path()).is_err());
    }

    #[test]
    fn read_caps_the_bytes_actually_read() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("big.md");
        fs::write(&p, vec![b'a'; MAX_FILE_BYTES as usize + 1]).unwrap();
        let e = read_file(&p).unwrap_err().to_string();
        assert!(e.contains("larger than"), "{e}");
        fs::write(&p, vec![b'a'; MAX_FILE_BYTES as usize]).unwrap();
        assert_eq!(read_file(&p).unwrap().len(), MAX_FILE_BYTES as usize);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_phases_root_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let real = outside.path().join("phases");
        fs::create_dir_all(real.join("P01-a")).unwrap();
        fs::write(real.join("P01-a/PHASE.md"), "---\nphase: P01\n---\n").unwrap();

        // `.breaker/phases` is a link.
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(".breaker")).unwrap();
        std::os::unix::fs::symlink(&real, d.path().join(PHASES_DIR)).unwrap();
        let e = load(d.path()).unwrap_err().to_string();
        assert!(e.contains("symlink"), "{e}");
        assert!(new_phase(d.path(), "x", "main").is_err());
        assert!(new_task(d.path(), PhaseId(1), "x").is_err());

        // `.breaker` itself is a link.
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join(".breaker")).unwrap();
        assert!(load(d.path()).is_err());
        assert!(new_phase(d.path(), "x", "main").is_err());
        // Nothing was created through the links.
        assert_eq!(fs::read_dir(&real).unwrap().count(), 1);

        // A plain file where the directory should be: no phases, as before.
        let d = tempfile::tempdir().unwrap();
        fs::create_dir(d.path().join(".breaker")).unwrap();
        fs::write(d.path().join(PHASES_DIR), "x").unwrap();
        assert_eq!(load(d.path()).unwrap(), vec![]);
    }

    fn no_markers_left(dir: &Path) {
        let left: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('.'))
            .collect();
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn concurrent_new_phase_never_shares_a_number() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_path_buf();
        let handles: Vec<_> = (0..20)
            .map(|i| {
                let root = root.clone();
                std::thread::spawn(move || new_phase(&root, &format!("Phase {i}"), "main"))
            })
            .collect();
        let mut ids: Vec<u8> = handles
            .into_iter()
            .map(|h| h.join().unwrap().unwrap().doc.id.0)
            .collect();
        // Unique; a lost race may skip a number (gaps are allowed, reuse is not).
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 20, "{ids:?}");
        assert_eq!(load(&root).unwrap().len(), 20);
        no_markers_left(&root.join(PHASES_DIR));
    }

    #[test]
    fn concurrent_new_task_never_shares_a_number_or_overwrites() {
        for same_title in [false, true] {
            let d = tempfile::tempdir().unwrap();
            let root = d.path().to_path_buf();
            new_phase(&root, "A", "main").unwrap();
            let handles: Vec<_> = (0..20)
                .map(|i| {
                    let root = root.clone();
                    let title = if same_title {
                        "Same".to_string()
                    } else {
                        format!("Task {i}")
                    };
                    std::thread::spawn(move || new_task(&root, PhaseId(1), &title))
                })
                .collect();
            let mut ids: Vec<u8> = handles
                .into_iter()
                .map(|h| h.join().unwrap().unwrap().id.task)
                .collect();
            ids.sort();
            ids.dedup();
            assert_eq!(ids.len(), 20, "{ids:?}");
            let phases = load(&root).unwrap();
            assert_eq!(phases[0].tasks.len(), 20, "same_title={same_title}");
            assert!(!lint(&phases).iter().any(|i| i.rule == "id-duplicate"));
            no_markers_left(&root.join(".breaker/phases/P01-a"));
        }
    }

    #[test]
    fn stale_reservation_marker_is_skipped_not_reused() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        new_phase(root, "A", "main").unwrap();
        let dir = root.join(".breaker/phases/P01-a");
        assert_eq!(new_task(root, PhaseId(1), "one").unwrap().id.task, 1);
        fs::write(dir.join(".T02.reserve"), "").unwrap();
        assert_eq!(new_task(root, PhaseId(1), "two").unwrap().id.task, 3);
        assert_eq!(new_task(root, PhaseId(1), "three").unwrap().id.task, 4);
        assert!(dir.join(".T02.reserve").exists());
    }

    #[test]
    fn write_atomic_new_never_clobbers() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("T01-a.md");
        write_atomic_new(&p, "first").unwrap();
        assert!(write_atomic_new(&p, "second").is_err());
        assert_eq!(fs::read_to_string(&p).unwrap(), "first");
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    #[test]
    fn save_overwrites_atomically() {
        let d = tempfile::tempdir().unwrap();
        let mut t = task("P01-T01", d.path().join("T01-a.md").to_str().unwrap());
        save_task(&t).unwrap();
        t.goal = "Changed.".into();
        save_task(&t).unwrap();
        let back = parse_task(&t.path, &fs::read_to_string(&t.path).unwrap()).unwrap();
        assert_eq!(back, t);
        t.path = d.path().join("missing-dir/T01-a.md");
        assert!(save_task(&t).is_err());
        assert_eq!(fs::read_dir(d.path()).unwrap().count(), 1);
    }

    // MARK: lint

    #[test]
    fn clean_plan_has_no_issues() {
        assert_eq!(lint(&clean_plan()), vec![]);
        assert_eq!(lint(&[]), vec![]);
    }

    #[test]
    fn lint_names_and_ids() {
        let mut plan = clean_plan();
        plan[0].tasks[0].path = PathBuf::from(format!("{PHASES_DIR}/P01-core/T05-one.md"));
        plan[0].tasks[1].path = PathBuf::from(format!("{PHASES_DIR}/P03-core/T02-two.md"));
        plan[1].doc.branch = "phase/P02-other".into();
        plan[1].doc.path = PathBuf::from(format!("{PHASES_DIR}/P09-ui/PHASE.md"));
        let r = rules(&lint(&plan));
        assert_eq!(
            r.iter()
                .filter(|r| **r == "name-matches-frontmatter")
                .count(),
            4,
            "{r:?}"
        );

        let mut plan = clean_plan();
        plan[1].tasks[0].id = tid("P01-T01");
        plan[1].tasks[0].depends_on.clear();
        let r = rules(&lint(&plan));
        assert!(
            r.contains(&"name-matches-frontmatter") && r.contains(&"id-duplicate"),
            "{r:?}"
        );

        let mut plan = clean_plan();
        plan[0].doc.path = PathBuf::from("elsewhere/README.md");
        plan[0].doc.slug = "Bad_Slug".into();
        plan[0].tasks[0].slug = "-x".into();
        plan[0].doc.title = " ".into();
        plan[0].tasks[0].title = String::new();
        let r = rules(&lint(&plan));
        assert_eq!(
            r.iter().filter(|r| **r == "slug-format").count(),
            2,
            "{r:?}"
        );
        assert_eq!(
            r.iter().filter(|r| **r == "title-required").count(),
            2,
            "{r:?}"
        );
        assert!(r.contains(&"name-matches-frontmatter"));
    }

    #[test]
    fn lint_titles_against_the_commit_rules() {
        let mut plan = clean_plan();
        plan[0].tasks[0].title = "Added login.".into();
        plan[0].tasks[1].title = "Add ".to_string() + &"x".repeat(60);
        plan[1].doc.title = "A".repeat(60);
        let issues = lint(&plan);
        let titles: Vec<_> = issues.iter().filter(|i| i.rule == "title-commit").collect();
        assert_eq!(titles.len(), 4, "{issues:?}");
        let text = format!("{issues:?}");
        assert!(
            text.contains("subject-imperative") && text.contains("subject-period"),
            "{text}"
        );
        assert!(
            text.contains("subject-length") && text.contains("plan commit subject"),
            "{text}"
        );
        assert!(lint(&clean_plan()).iter().all(|i| i.rule != "title-commit"));
    }

    #[test]
    fn lint_sections_and_size() {
        let mut plan = clean_plan();
        plan[0].doc.goal = "  ".into();
        plan[0].doc.exit_criteria.clear();
        plan[0].tasks[0].goal.clear();
        plan[0].tasks[0].acceptance.clear();
        plan[0].tasks[1].acceptance = vec![
            "ok".into(),
            "TODO".into(),
            "".into(),
            "...".into(),
            "[ ] TBD".into(),
        ];
        plan[1].doc.exit_criteria = vec!["tbd: later".into()];
        plan[1].tasks[0].size = Size::L;
        let issues = lint(&plan);
        let r = rules(&issues);
        assert_eq!(
            r.iter().filter(|r| **r == "required-sections").count(),
            4,
            "{r:?}"
        );
        assert_eq!(
            r.iter().filter(|r| **r == "acceptance-nonempty").count(),
            5,
            "{r:?}"
        );
        assert_eq!(r.iter().filter(|r| **r == "task-size").count(), 1);
        assert!(issues.iter().all(|i| !i.is_warning()));
    }

    #[test]
    fn lint_dependencies() {
        let mut plan = clean_plan();
        plan[0].tasks[0].depends_on = vec![tid("P01-T01")]; // self
        plan[0].tasks[1].depends_on = vec![tid("P01-T01"), tid("P02-T01")]; // later phase
        plan[1].tasks[0].depends_on = vec![tid("P01-T09"), tid("P02-T05")]; // unknown; unknown+forward
        plan[1].doc.depends_on = vec![PhaseId(2), PhaseId(7)];
        let issues = lint(&plan);
        let count = |rule| issues.iter().filter(|i| i.rule == rule).count();
        assert_eq!(count("deps-backwards"), 3, "{issues:#?}");
        assert_eq!(count("deps-unknown"), 3, "{issues:#?}");
        assert_eq!(count("phase-deps-backwards"), 2, "{issues:#?}");
        assert!(issues
            .iter()
            .any(|i| i.rule == "deps-unknown" && i.message.contains("P07")));
    }

    #[test]
    fn lint_areas() {
        let mut plan = clean_plan();
        plan[0].tasks[0].areas.clear();
        plan[0].tasks[1].areas = vec![
            "/etc/passwd".into(),
            "../up".into(),
            "a\\b".into(),
            "a//b".into(),
            "src/*.rs".into(),
            "".into(),
            "C:/x".into(),
            "ok/".into(),
        ];
        let r = rules(&lint(&plan));
        assert_eq!(r.iter().filter(|r| **r == "areas-empty").count(), 1);
        assert_eq!(
            r.iter().filter(|r| **r == "areas-format").count(),
            7,
            "{r:?}"
        );
    }

    #[test]
    fn area_overlap_semantics() {
        assert!(areas_overlap("src/auth/", "src/auth/token.rs"));
        assert!(areas_overlap("src/auth/token.rs", "src/auth/"));
        assert!(areas_overlap("src/", "src/auth/"));
        assert!(areas_overlap("src/a.rs", "./src/a.rs"));
        assert!(areas_overlap("src/auth", "src/auth/"));
        assert!(areas_overlap("./", "anything/at/all.rs"));
        assert!(areas_overlap(".", "x"));
        assert!(!areas_overlap("src/auth/", "src/authz/"));
        assert!(!areas_overlap("src/auth.rs", "src/auth.rs.bak"));
        assert!(!areas_overlap("src/a.rs", "src/b.rs"));
        assert!(!areas_overlap("src/auth", "src/auth/x.rs")); // a file doesn't cover below it
    }

    #[test]
    fn lint_area_overlap_respects_transitive_deps() {
        let d = format!("{PHASES_DIR}/P01-core");
        let mk = |n: u8, area: &str, deps: &[&str]| {
            let mut t = task(&format!("P01-T{n:02}"), &format!("{d}/T{n:02}-t.md"));
            t.areas = vec![area.into()];
            t.depends_on = deps.iter().map(|s| tid(s)).collect();
            t
        };
        // T03 → T02 → T01 all share src/: allowed through the chain.
        let chain = vec![phase(
            1,
            "core",
            vec![
                mk(1, "src/", &[]),
                mk(2, "src/a.rs", &["P01-T01"]),
                mk(3, "src/b/", &["P01-T02"]),
            ],
        )];
        assert_eq!(lint(&chain), vec![]);
        // T03 independent of T01: overlap reported once, on the later task.
        let indep = vec![phase(
            1,
            "core",
            vec![
                mk(1, "src/", &[]),
                mk(2, "docs/", &[]),
                mk(3, "src/b/", &["P01-T02"]),
            ],
        )];
        let issues = lint(&indep);
        assert_eq!(rules(&issues), vec!["areas-overlap"]);
        assert!(issues[0].path.ends_with("T03-t.md"));
        assert!(issues[0].message.contains("P01-T01"));
        // Tasks in different phases never conflict.
        let mut two = clean_plan();
        two[1].tasks[0].areas = vec!["src/two/x.rs".into()];
        two[1].tasks[0].depends_on.clear();
        assert_eq!(lint(&two), vec![]);
        // A dependency cycle (already a deps-backwards error) doesn't hang.
        let cyc = vec![phase(
            1,
            "core",
            vec![
                mk(1, "src/", &["P01-T02"]),
                mk(2, "lib/", &["P01-T01"]),
                mk(3, "src/", &[]),
            ],
        )];
        let r = rules(&lint(&cyc));
        assert!(
            r.contains(&"areas-overlap") && r.contains(&"deps-backwards"),
            "{r:?}"
        );
    }

    #[test]
    fn lint_issue_duplicates() {
        let mut plan = clean_plan();
        plan[0].doc.issue = Some(10);
        plan[0].tasks[0].issue = Some(11);
        plan[0].tasks[1].issue = Some(11);
        plan[1].tasks[0].issue = Some(10);
        let issues = lint(&plan);
        let dups: Vec<_> = issues
            .iter()
            .filter(|i| i.rule == "issue-duplicate")
            .collect();
        assert_eq!(dups.len(), 2, "{issues:#?}");
        assert!(dups[0].message.contains("P01-T01"));
        assert!(dups[1].message.contains("P01"));
    }

    #[test]
    fn lint_goal_compound_is_a_warning() {
        assert!(is_compound("Add the token model and the login endpoint."));
        assert!(is_compound("Parse args AND print help"));
        assert!(!is_compound("Add login. Tests and docs follow in P02-T04."));
        assert!(!is_compound("Rename `read_and_write` to `sync`."));
        assert!(!is_compound("Handle the android build"));
        assert!(!is_compound(""));
        let mut plan = clean_plan();
        plan[0].tasks[0].goal = "Add x and y.".into();
        plan[1].doc.goal = "Build a UI and ship it".into();
        let issues = lint(&plan);
        assert_eq!(rules(&issues), vec!["goal-compound", "goal-compound"]);
        assert!(issues.iter().all(LintIssue::is_warning));
    }
}
