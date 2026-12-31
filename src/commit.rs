//! Commit messages: one format, built and checked in one place.
//!
//! Every task lands as exactly one commit, so its message is the changelog entry. The format:
//!
//! ```text
//! Add refresh token rotation (P02-T03, #43)      <- subject: imperative title + (task, #issue)
//!                                                <- blank line
//! Rotates the refresh token on every use and     <- body: the first paragraph of the task's
//! rejects reuse of an old one. Verified by          `## Outcome`, wrapped at 72 columns
//! tests/auth_refresh.rs.
//!                                                <- blank line
//! Breaker-Task: P02-T03                          <- trailer (other trailers, e.g.
//!                                                   Co-Authored-By, may follow)
//! ```
//!
//! Rules (ids appear in errors; STRUCTURE.md documents them):
//! - `subject-empty`: there is a subject line.
//! - `subject-length`: the subject is at most 72 characters.
//! - `subject-capital`: it starts with a capital letter.
//! - `subject-imperative`: its first word is an imperative verb ("Add", not "Added"/"Adds"/
//!   "Adding"), and it isn't a placeholder ("WIP", "misc", "stuff").
//! - `subject-period`: it doesn't end with a period.
//! - `blank-line`: a body, when present, is separated from the subject by one blank line.
//! - `body-width`: body lines are at most 72 characters (URLs and indented code excepted).
//! - `secret`: nothing in the message looks like a token or key.
//! - Task commits (those with a `Breaker-Task:` trailer) also need `task-suffix` (the subject
//!   ends with ` (PNN-TNN, #N)` naming the trailer's task), `task-trailer` (exactly one
//!   trailer, with a valid id) and `body-required` (a non-empty body: what changed and how it
//!   was verified).
//!
//! Generated messages (`breaker ready`, `plan publish`, `merge PNN`) always pass. Task titles
//! are checked at planning time (`breaker lint`, rule `title-commit`) so `ready` rarely fails.

use crate::model::{PhaseId, TaskId};
use crate::sanitize;

pub const SUBJECT_MAX: usize = 72;
pub const BODY_WIDTH: usize = 72;
/// A task title must leave room for the ` (PNN-TNN, #NNNNN)` suffix within SUBJECT_MAX.
pub const TITLE_MAX: usize = SUBJECT_MAX - " (P00-T00, #00000)".len();
pub const TRAILER: &str = "Breaker-Task";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub rule: &'static str,
    pub message: String,
}

fn problem(rule: &'static str, message: impl Into<String>) -> Problem {
    Problem {
        rule,
        message: message.into(),
    }
}

/// Renders problems as `rule: message` lines, for errors.
pub fn describe(problems: &[Problem]) -> String {
    problems
        .iter()
        .map(|p| format!("{}: {}", p.rule, p.message))
        .collect::<Vec<_>>()
        .join("\n")
}

// MARK: Building

/// The squash commit message `breaker ready` writes, or the problems that stop it.
pub fn task_message(
    title: &str,
    task: TaskId,
    issue: u64,
    outcome: &str,
) -> Result<String, Vec<Problem>> {
    let title = sanitize::one_line(title, 200);
    let mut problems = title_problems(&title);
    let body = wrap(&first_paragraph(outcome), BODY_WIDTH);
    if body.trim().is_empty() {
        problems.push(problem(
            "body-required",
            "the task's `## Outcome` is empty: say what changed and how you verified it",
        ));
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    let msg = format!("{title} ({task}, #{issue})\n\n{body}\n\n{TRAILER}: {task}\n");
    let after = lint(&msg);
    if after.is_empty() {
        Ok(msg)
    } else {
        Err(after)
    }
}

/// The commit `plan publish` makes on the phase branch.
pub fn plan_message(phase: PhaseId, title: &str) -> String {
    format!("Plan phase {phase}: {}\n", sanitize::one_line(title, 200))
}

/// The merge commit `breaker merge PNN` makes on the base branch.
pub fn phase_merge_message(phase_branch: &str) -> String {
    format!("Merge branch '{phase_branch}'\n")
}

// MARK: Checking

/// Problems with a task title as a commit subject (planning-time check).
pub fn title_problems(title: &str) -> Vec<Problem> {
    let title = title.trim();
    let mut out = Vec::new();
    if title.is_empty() {
        out.push(problem("subject-empty", "the title is empty"));
        return out;
    }
    let len = title.chars().count();
    if len > TITLE_MAX {
        out.push(problem(
            "subject-length",
            format!("the title is {len} characters; keep it to {TITLE_MAX} so the commit subject fits {SUBJECT_MAX}"),
        ));
    }
    out.extend(subject_style(title));
    out
}

/// Every problem with a full commit message. Merge commits (`Merge ...`) and fixups/squashes
/// that git will fold away are exempt from the style rules.
pub fn lint(msg: &str) -> Vec<Problem> {
    let msg = msg.replace("\r\n", "\n");
    // Drop git's comment lines, as `git commit` does with the default cleanup.
    let lines: Vec<&str> = msg.lines().filter(|l| !l.starts_with('#')).collect();
    let mut out = Vec::new();
    let Some(subject) = lines.first().map(|s| s.trim_end()) else {
        out.push(problem("subject-empty", "the message is empty"));
        return out;
    };
    if subject.trim().is_empty() {
        out.push(problem("subject-empty", "the first line is empty"));
        return out;
    }
    if sanitize::looks_like_secret(&msg) {
        out.push(problem(
            "secret",
            "the message contains something that looks like a token or key",
        ));
    }
    if ["Merge ", "fixup! ", "squash! ", "amend! ", "Revert \""]
        .iter()
        .any(|p| subject.starts_with(p))
    {
        return out;
    }
    let len = subject.chars().count();
    if len > SUBJECT_MAX {
        out.push(problem(
            "subject-length",
            format!("the subject is {len} characters (max {SUBJECT_MAX})"),
        ));
    }
    out.extend(subject_style(subject));
    if lines.len() > 1 && !lines[1].trim().is_empty() {
        out.push(problem(
            "blank-line",
            "put one blank line between the subject and the body",
        ));
    }
    let (body, trailers) = split_trailers(&lines[1..]);
    for l in &body {
        let n = l.chars().count();
        if n > BODY_WIDTH && !l.contains("://") && !l.starts_with("    ") && !l.starts_with('\t') {
            out.push(problem(
                "body-width",
                format!("a body line is {n} characters (wrap at {BODY_WIDTH})"),
            ));
            break;
        }
    }
    let tasks: Vec<&str> = trailers
        .iter()
        .filter_map(|l| l.strip_prefix(TRAILER).and_then(|r| r.strip_prefix(':')))
        .map(str::trim)
        .collect();
    if tasks.is_empty() {
        if lines.iter().any(|l| l.starts_with(TRAILER)) {
            out.push(problem(
                "task-trailer",
                format!("`{TRAILER}:` must be in the final trailer block"),
            ));
        }
        return out;
    }
    if tasks.len() > 1 {
        out.push(problem(
            "task-trailer",
            format!(
                "one `{TRAILER}:` trailer per commit (found {})",
                tasks.len()
            ),
        ));
    }
    match tasks[0].parse::<TaskId>() {
        Err(_) => out.push(problem(
            "task-trailer",
            format!("`{TRAILER}: {}` is not a task id like P02-T03", tasks[0]),
        )),
        Ok(id) => {
            if !has_task_suffix(subject, id) {
                out.push(problem(
                    "task-suffix",
                    format!("the subject must end with ` ({id}, #<issue>)`"),
                ));
            }
        }
    }
    if body.iter().all(|l| l.trim().is_empty()) {
        out.push(problem(
            "body-required",
            "a task commit needs a body: what changed and how it was verified",
        ));
    }
    out
}

fn subject_style(subject: &str) -> Vec<Problem> {
    let mut out = Vec::new();
    let first = subject.split_whitespace().next().unwrap_or("");
    if !first.chars().next().is_some_and(char::is_uppercase) {
        out.push(problem(
            "subject-capital",
            format!("start with a capital letter (\"{}\")", capitalize(first)),
        ));
    }
    let word = first
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase();
    if let Some(why) = not_imperative(&word) {
        out.push(problem("subject-imperative", why));
    }
    let core = subject.trim_end();
    // A task subject ends with "(P02-T03, #43)": look at the title before it.
    let core = core
        .rsplit_once(" (P")
        .filter(|(_, tail)| tail.ends_with(')') && tail.contains(", #"))
        .map_or(core, |(head, _)| head);
    if core.ends_with('.') && !core.ends_with("...") {
        out.push(problem("subject-period", "drop the period at the end"));
    }
    out
}

const PLACEHOLDERS: &[&str] = &[
    "wip", "misc", "stuff", "tweaks", "minor", "temp", "tmp", "asdf", "commit", "save",
];
const ED_OK: &[&str] = &[
    "embed", "need", "feed", "seed", "speed", "shed", "shred", "proceed", "succeed", "exceed",
    "bleed", "breed", "weed", "heed", "wed", "red",
];
const ING_OK: &[&str] = &[
    "bring", "ping", "ring", "string", "sing", "swing", "sting", "wring", "cling", "fling",
    "sling", "spring", "king",
];
/// Third-person "-s" forms of the verbs commit subjects most often start with.
const S_FORMS: &[&str] = &[
    "adds",
    "fixes",
    "updates",
    "removes",
    "changes",
    "implements",
    "creates",
    "refactors",
    "moves",
    "renames",
    "improves",
    "deletes",
    "makes",
    "uses",
    "allows",
    "handles",
    "supports",
    "ensures",
    "introduces",
    "replaces",
    "cleans",
    "bumps",
    "merges",
    "reverts",
    "documents",
    "tests",
    "enables",
    "disables",
    "prevents",
    "avoids",
    "keeps",
    "shows",
    "hides",
    "sets",
    "gets",
    "returns",
    "converts",
    "extracts",
    "splits",
    "simplifies",
    "reduces",
    "increases",
];
const PAST: &[&str] = &[
    "made", "built", "wrote", "ran", "set", "got", "did", "kept", "split",
];

/// Why `word` (lowercased first word) isn't an imperative verb, or None if it may be one.
fn not_imperative(word: &str) -> Option<String> {
    if word.is_empty() {
        return None;
    }
    if PLACEHOLDERS.contains(&word) {
        return Some(format!(
            "\"{word}\" says nothing: describe the change (\"Add ...\", \"Fix ...\")"
        ));
    }
    let generic = || {
        Some(format!(
            "use the imperative mood, as in \"Add ...\" (not \"Added\" or \"Adding\"): \"{}\" isn't",
            capitalize(word)
        ))
    };
    if word.len() > 4 && word.ends_with("ing") && !ING_OK.contains(&word) {
        return generic();
    }
    if word.len() > 4 && word.ends_with("ed") && !ED_OK.contains(&word) {
        return generic();
    }
    if S_FORMS.contains(&word) {
        let stem = word
            .strip_suffix("es")
            .filter(|s| s.ends_with("sh") || s.ends_with("ch") || s.ends_with('x'))
            .or_else(|| word.strip_suffix('s'))
            .unwrap_or(word);
        return Some(format!(
            "use the imperative mood: \"{}\" not \"{}\"",
            capitalize(stem),
            capitalize(word)
        ));
    }
    if PAST.contains(&word) && word != "set" && word != "split" {
        return generic();
    }
    None
}

fn capitalize(w: &str) -> String {
    let mut c = w.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

fn has_task_suffix(subject: &str, id: TaskId) -> bool {
    let Some(rest) = subject.strip_suffix(')') else {
        return false;
    };
    let Some((_, inner)) = rest.rsplit_once(" (") else {
        return false;
    };
    let Some((tid, issue)) = inner.split_once(", #") else {
        return false;
    };
    tid == id.to_string() && !issue.is_empty() && issue.bytes().all(|b| b.is_ascii_digit())
}

/// Splits the lines after the subject into (body, final trailer block). The trailer block is
/// the last paragraph when every line in it is `Token: value`.
fn split_trailers<'a>(rest: &[&'a str]) -> (Vec<&'a str>, Vec<&'a str>) {
    let mut end = rest.len();
    while end > 0 && rest[end - 1].trim().is_empty() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && !rest[start - 1].trim().is_empty() {
        start -= 1;
    }
    let block = &rest[start..end];
    let is_trailer = |l: &&str| {
        l.split_once(": ").is_some_and(|(k, _)| {
            !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    };
    if start > 0 && !block.is_empty() && block.iter().all(is_trailer) {
        (rest[..start].to_vec(), block.to_vec())
    } else {
        (rest[..end].to_vec(), Vec::new())
    }
}

/// The first paragraph of `text` (blank-line separated), trimmed at the ends of lines.
pub fn first_paragraph(text: &str) -> String {
    text.lines()
        .map(str::trim_end)
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Re-flows `text` to `width` columns. Lines that are list items, indented code or contain a
/// URL keep their own line; words longer than `width` are not split.
pub fn wrap(text: &str, width: usize) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let flush = |cur: &mut String, out: &mut Vec<String>| {
        if !cur.is_empty() {
            out.push(std::mem::take(cur));
        }
    };
    for line in text.lines() {
        let t = line.trim_end();
        let keep = t.starts_with("    ")
            || t.starts_with('\t')
            || t.contains("://")
            || t.trim_start().starts_with("- ")
            || t.trim_start().starts_with("* ");
        if keep {
            flush(&mut cur, &mut out);
            if t.contains("://") || t.starts_with("    ") || t.starts_with('\t') {
                out.push(t.to_string());
            } else {
                // A list item: wrap it with a hanging indent.
                let indent = t.len() - t.trim_start().len() + 2;
                let mut item = String::new();
                for w in t.split_whitespace() {
                    let lead = if item.is_empty() {
                        t.len() - t.trim_start().len()
                    } else {
                        0
                    };
                    if !item.is_empty() && item.chars().count() + 1 + w.chars().count() > width {
                        out.push(std::mem::take(&mut item));
                        item.push_str(&" ".repeat(indent));
                    } else if !item.is_empty() && !item.ends_with(' ') {
                        item.push(' ');
                    } else if item.is_empty() {
                        item.push_str(&" ".repeat(lead));
                    }
                    item.push_str(w);
                }
                out.push(item);
            }
            continue;
        }
        for w in t.split_whitespace() {
            if !cur.is_empty() && cur.chars().count() + 1 + w.chars().count() > width {
                flush(&mut cur, &mut out);
            }
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.push_str(w);
        }
    }
    flush(&mut cur, &mut out);
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tid(s: &str) -> TaskId {
        s.parse().unwrap()
    }
    fn rules(p: &[Problem]) -> Vec<&'static str> {
        p.iter().map(|p| p.rule).collect()
    }

    #[test]
    fn task_message_format() {
        let m = task_message("Add login", tid("P02-T03"), 43, "Did it.\n\nMore.").unwrap();
        assert_eq!(
            m,
            "Add login (P02-T03, #43)\n\nDid it.\n\nBreaker-Task: P02-T03\n"
        );
        assert!(lint(&m).is_empty());
    }

    #[test]
    fn task_message_wraps_long_outcomes_and_passes_lint() {
        let outcome = "Rotates the refresh token on every use and rejects reuse of an old \
                       one, revoking the whole family. Verified by tests/auth_refresh.rs and \
                       a manual run against https://example.com/a/very/long/url/that/stays/on/its/own/line ok";
        let m = task_message("Add refresh rotation", tid("P02-T03"), 43, outcome).unwrap();
        assert!(
            m.lines()
                .all(|l| l.chars().count() <= 72 || l.contains("://")),
            "{m}"
        );
        assert!(lint(&m).is_empty(), "{:?}", lint(&m));
    }

    #[test]
    fn task_message_refuses_bad_titles_and_empty_outcomes() {
        let e = task_message("added login.", tid("P01-T01"), 1, "x").unwrap_err();
        assert_eq!(
            rules(&e),
            ["subject-capital", "subject-imperative", "subject-period"]
        );
        let e = task_message("Add login", tid("P01-T01"), 1, "\n\n").unwrap_err();
        assert_eq!(rules(&e), ["body-required"]);
        let long = "Add ".to_string() + &"x".repeat(60);
        let e = task_message(&long, tid("P01-T01"), 1, "x").unwrap_err();
        assert_eq!(rules(&e), ["subject-length"]);
        let e = task_message(
            "Add key",
            tid("P01-T01"),
            1,
            "token ghp_abcdefghijklmnopqrstuvwxyz0123",
        )
        .unwrap_err();
        assert_eq!(rules(&e), ["secret"]);
    }

    #[test]
    fn title_max_leaves_room_for_the_suffix() {
        let title = "A".to_string() + &"d".repeat(TITLE_MAX - 1);
        let m = task_message(&title, tid("P99-T99"), 99_999, "x").unwrap();
        assert_eq!(m.lines().next().unwrap().chars().count(), SUBJECT_MAX);
    }

    #[test]
    fn imperative_mood() {
        for ok in [
            "Add", "Fix", "Embed", "Bring", "Speed", "Process", "Address", "Update", "Test", "Set",
            "Split", "Proceed", "Ping", "Allow",
        ] {
            assert!(
                title_problems(&format!("{ok} the thing")).is_empty(),
                "{ok}"
            );
        }
        for bad in [
            "Added",
            "Adds",
            "Adding",
            "Fixed",
            "Fixes",
            "Updated",
            "Refactored",
            "Made",
            "Implements",
            "Supporting",
            "WIP",
            "Misc",
            "Stuff",
            "Built",
        ] {
            let p = title_problems(&format!("{bad} the thing"));
            assert_eq!(rules(&p), ["subject-imperative"], "{bad}");
        }
        let p = title_problems("Fixes the thing");
        assert!(
            p[0].message.contains("\"Fix\" not \"Fixes\""),
            "{}",
            p[0].message
        );
    }

    #[test]
    fn lint_general_messages() {
        assert!(lint("Add login\n").is_empty());
        assert!(lint("Add login\n\nBody line.\n\nCo-Authored-By: A <a@b.c>\n").is_empty());
        assert_eq!(rules(&lint("")), ["subject-empty"]);
        assert_eq!(rules(&lint("\nAdd")), ["subject-empty"]);
        assert_eq!(rules(&lint("Add login\nbody right away")), ["blank-line"]);
        let wide = format!("Add login\n\n{}\n", "word ".repeat(20));
        assert_eq!(rules(&lint(&wide)), ["body-width"]);
        let url = format!("Add login\n\nSee https://{}\n", "x".repeat(90));
        assert!(lint(&url).is_empty());
        let code = format!("Add login\n\n    {}\n", "x".repeat(90));
        assert!(lint(&code).is_empty());
        assert!(lint("Add login\n# a git comment that is very long ......................................................\n").is_empty());
        // Merges, fixups and reverts are exempt from style.
        for m in [
            "Merge branch 'phase/P01-x'\n",
            "fixup! Add login\n",
            "Revert \"Add login\"\n",
        ] {
            assert!(lint(m).is_empty(), "{m}");
        }
        assert!(
            rules(&lint("Merge x\n\nghp_abcdefghijklmnopqrstuvwxyz0123\n")).contains(&"secret")
        );
        assert!(lint("Add login\r\n\r\nBody.\r\n").is_empty());
    }

    #[test]
    fn lint_task_commits() {
        let good = "Add login (P02-T03, #43)\n\nDid it.\n\nBreaker-Task: P02-T03\nCo-Authored-By: A <a@b.c>\n";
        assert!(lint(good).is_empty(), "{:?}", lint(good));
        let wrong_id = "Add login (P02-T04, #43)\n\nDid it.\n\nBreaker-Task: P02-T03\n";
        assert_eq!(rules(&lint(wrong_id)), ["task-suffix"]);
        let no_suffix = "Add login\n\nDid it.\n\nBreaker-Task: P02-T03\n";
        assert_eq!(rules(&lint(no_suffix)), ["task-suffix"]);
        let no_body = "Add login (P02-T03, #43)\n\nBreaker-Task: P02-T03\n";
        assert_eq!(rules(&lint(no_body)), ["body-required"]);
        let two =
            "Add login (P02-T03, #43)\n\nDid it.\n\nBreaker-Task: P02-T03\nBreaker-Task: P02-T04\n";
        assert_eq!(rules(&lint(two)), ["task-trailer"]);
        let bad_id = "Add login (P02-T03, #43)\n\nDid it.\n\nBreaker-Task: nope\n";
        assert_eq!(rules(&lint(bad_id)), ["task-trailer"]);
        let buried = "Add login (P02-T03, #43)\n\nBreaker-Task: P02-T03\n\nMore text.\n";
        assert_eq!(rules(&lint(buried)), ["task-trailer"]);
        let period = "Add login. (P02-T03, #43)\n\nDid it.\n\nBreaker-Task: P02-T03\n";
        assert_eq!(rules(&lint(period)), ["subject-period"]);
    }

    #[test]
    fn generated_messages_pass() {
        assert!(lint(&plan_message("P02".parse().unwrap(), "Auth")).is_empty());
        assert_eq!(
            plan_message("P02".parse().unwrap(), "Auth"),
            "Plan phase P02: Auth\n"
        );
        assert!(lint(&phase_merge_message("phase/P02-auth")).is_empty());
    }

    #[test]
    fn wrap_keeps_lists_code_and_urls() {
        let t = "- a list item that is quite long and should wrap with a hanging indent under itself ok\n    code line stays\nplain words";
        let w = wrap(t, 40);
        assert!(w.lines().all(|l| l.chars().count() <= 40), "{w}");
        assert!(w.lines().nth(1).unwrap().starts_with("  "), "{w}");
        assert!(w.contains("\n    code line stays\n"), "{w}");
        assert_eq!(wrap("", 72), "");
        let long = "x".repeat(100);
        assert_eq!(wrap(&long, 72), long);
    }

    #[test]
    fn hostile_input_never_panics() {
        for s in [
            "\u{0}",
            "é",
            "😀 emoji",
            ")",
            " (",
            "(P, #)",
            "a (P01-T01, #)",
            "\n\n\n",
            "Breaker-Task:",
        ] {
            let _ = lint(s);
            let _ = title_problems(s);
            let _ = wrap(s, 1);
            let _ = has_task_suffix(s, tid("P01-T01"));
        }
        let big = "Add x\n\n".to_string() + &"y ".repeat(500_000);
        let _ = lint(&big);
    }
}
