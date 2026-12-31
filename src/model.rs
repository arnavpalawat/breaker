//! Shared vocabulary. Every module speaks these types; none of them does I/O.
//!
//! Identity rules:
//! - A phase is `PNN` (01–99), a task `PNN-TNN`. Numbers are never reused.
//! - An agent is `<handle>/<name>`, e.g. `arnav/agent-3`. One GitHub account can run many
//!   agents, so the agent id (not the GitHub login) is what claims and comments name.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

use crate::error::{Error, Result};

// MARK: Ids

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PhaseId(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaskId {
    pub phase: PhaseId,
    pub task: u8,
}

impl fmt::Display for PhaseId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "P{:02}", self.0)
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}-T{:02}", self.phase, self.task)
    }
}

fn two_digits(s: &str, what: &str) -> Result<u8> {
    if s.len() == 2 && s.bytes().all(|b| b.is_ascii_digit()) {
        let n: u8 = s.parse().unwrap();
        if n >= 1 {
            return Ok(n);
        }
    }
    Err(Error::parse(
        what,
        format!("expected two digits 01-99, got {s:?}"),
    ))
}

impl FromStr for PhaseId {
    type Err = Error;
    /// `P02` (case-insensitive `p`).
    fn from_str(s: &str) -> Result<Self> {
        let rest = s
            .strip_prefix('P')
            .or_else(|| s.strip_prefix('p'))
            .ok_or_else(|| Error::parse("phase id", format!("expected PNN, got {s:?}")))?;
        Ok(PhaseId(two_digits(rest, "phase id")?))
    }
}

impl FromStr for TaskId {
    type Err = Error;
    /// `P02-T03` (case-insensitive letters).
    fn from_str(s: &str) -> Result<Self> {
        let (p, t) = s
            .split_once('-')
            .ok_or_else(|| Error::parse("task id", format!("expected PNN-TNN, got {s:?}")))?;
        let t = t
            .strip_prefix('T')
            .or_else(|| t.strip_prefix('t'))
            .ok_or_else(|| Error::parse("task id", format!("expected PNN-TNN, got {s:?}")))?;
        Ok(TaskId {
            phase: p.parse()?,
            task: two_digits(t, "task id")?,
        })
    }
}

/// `<handle>/<name>`: each part 1–32 chars of `[a-z0-9._-]`, starting alphanumeric.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AgentId(String);

impl AgentId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn handle(&self) -> &str {
        self.0.split('/').next().unwrap_or("")
    }

    fn valid_part(p: &str) -> bool {
        (1..=32).contains(&p.len())
            && p.bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && p.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    }
}

impl FromStr for AgentId {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s.split_once('/') {
            Some((h, n)) if Self::valid_part(h) && Self::valid_part(n) => {
                Ok(AgentId(s.to_string()))
            }
            _ => Err(Error::parse(
                "agent id",
                format!("expected handle/name in [a-z0-9._-], got {s:?}"),
            )),
        }
    }
}

impl TryFrom<String> for AgentId {
    type Error = Error;
    fn try_from(s: String) -> Result<Self> {
        s.parse()
    }
}

impl From<AgentId> for String {
    fn from(a: AgentId) -> String {
        a.0
    }
}

impl fmt::Display for AgentId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// MARK: Status (issue labels are the only place status lives)

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Open,
    Claimed,
    Ready,
    Blocked,
    Merged,
}

impl TaskStatus {
    pub const ALL: [TaskStatus; 5] = [
        TaskStatus::Open,
        TaskStatus::Claimed,
        TaskStatus::Ready,
        TaskStatus::Blocked,
        TaskStatus::Merged,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TaskStatus::Open => "breaker:open",
            TaskStatus::Claimed => "breaker:claimed",
            TaskStatus::Ready => "breaker:ready",
            TaskStatus::Blocked => "breaker:blocked",
            TaskStatus::Merged => "breaker:merged",
        }
    }

    /// The status a label set says, or None if no status label is present. If several are
    /// present (a race between writers), the furthest along wins: Merged > Ready > Blocked >
    /// Claimed > Open.
    pub fn from_labels<S: AsRef<str>>(labels: &[S]) -> Option<TaskStatus> {
        let has = |s: TaskStatus| labels.iter().any(|l| l.as_ref() == s.label());
        [
            TaskStatus::Merged,
            TaskStatus::Ready,
            TaskStatus::Blocked,
            TaskStatus::Claimed,
            TaskStatus::Open,
        ]
        .into_iter()
        .find(|s| has(*s))
    }
}

/// Marks every issue breaker manages; the per-kind labels sit next to it.
pub const LABEL_BREAKER: &str = "breaker";
pub const LABEL_PHASE: &str = "breaker:phase";
pub const LABEL_TASK: &str = "breaker:task";

// MARK: GitHub data (as the Forge returns it)

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IssueState {
    Open,
    Closed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub state: IssueState,
    pub labels: Vec<String>,
    pub body: String,
    pub milestone: Option<u64>,
    /// Unix seconds.
    pub created_at: i64,
    pub updated_at: i64,
}

/// GitHub's `author_association`. Only trusted ones may claim or steer work.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Association {
    Owner,
    Member,
    Collaborator,
    Contributor,
    FirstTimeContributor,
    FirstTimer,
    Mannequin,
    None,
}

impl Association {
    /// GitHub's string (`OWNER`, `MEMBER`, …). Unknown values map to `None` (untrusted).
    pub fn from_github(s: &str) -> Association {
        match s {
            "OWNER" => Association::Owner,
            "MEMBER" => Association::Member,
            "COLLABORATOR" => Association::Collaborator,
            "CONTRIBUTOR" => Association::Contributor,
            "FIRST_TIME_CONTRIBUTOR" => Association::FirstTimeContributor,
            "FIRST_TIMER" => Association::FirstTimer,
            "MANNEQUIN" => Association::Mannequin,
            _ => Association::None,
        }
    }

    pub fn is_trusted(self) -> bool {
        matches!(
            self,
            Association::Owner | Association::Member | Association::Collaborator
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Comment {
    /// GitHub's comment id: strictly increasing in posting order. This is "the index" whose
    /// first valid claim wins.
    pub id: u64,
    pub issue: u64,
    /// GitHub login of the account that posted it.
    pub author: String,
    pub association: Association,
    /// Unix seconds, GitHub's clock.
    pub created_at: i64,
    pub body: String,
}

// MARK: Claims (computed, never stored on GitHub as such)

/// Who holds a task according to its comment history. See `claims::resolve`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimState {
    pub holder: Option<AgentId>,
    /// Comment id of the winning claim.
    pub claim_comment: Option<u64>,
    pub claimed_at: Option<i64>,
    /// Last activity by the holder (claim, heartbeat, post).
    pub last_activity: Option<i64>,
    /// The holder whose claim lapsed, if the task is free because of expiry.
    pub expired_holder: Option<AgentId>,
}

impl ClaimState {
    pub fn free() -> Self {
        ClaimState {
            holder: None,
            claim_comment: None,
            claimed_at: None,
            last_activity: None,
            expired_holder: None,
        }
    }
}

// MARK: Local view (what sync materialises into the store)

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskView {
    pub id: TaskId,
    pub issue: u64,
    pub title: String,
    pub status: TaskStatus,
    pub claim: ClaimState,
    pub areas: Vec<String>,
    pub depends_on: Vec<TaskId>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhaseView {
    pub id: PhaseId,
    pub title: String,
    pub branch: String,
    pub issue: Option<u64>,
    pub milestone: Option<u64>,
    pub open: bool,
}

/// One line of activity shown to agents. `text` is already sanitized.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// `c<comment id>` for GitHub comments, `l<seq>` for local-only events.
    pub id: String,
    pub at: i64,
    pub agent: Option<AgentId>,
    pub issue: Option<u64>,
    pub task: Option<TaskId>,
    pub kind: EventKind,
    pub text: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    Claim,
    Release,
    Heartbeat,
    Post,
    Ask,
    Handoff,
    Ready,
    Blocked,
    Merged,
}

// MARK: Issue titles: `[P02] Auth` for a phase, `[P02-T03] Login endpoint` for a task

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueKey {
    Phase(PhaseId),
    Task(TaskId),
}

pub fn phase_issue_title(id: PhaseId, title: &str) -> String {
    format!("[{id}] {title}")
}
pub fn task_issue_title(id: TaskId, title: &str) -> String {
    format!("[{id}] {title}")
}

/// Reads the `[PNN]` / `[PNN-TNN]` prefix of an issue title.
pub fn parse_issue_title(title: &str) -> Option<IssueKey> {
    let inner = title.strip_prefix('[')?.split_once(']')?.0;
    if inner.contains('-') {
        inner.parse().ok().map(IssueKey::Task)
    } else {
        inner.parse().ok().map(IssueKey::Phase)
    }
}

// MARK: Branch names

pub fn phase_branch(phase: PhaseId, slug: &str) -> String {
    format!("phase/{phase}-{slug}")
}
pub fn task_branch(task: TaskId) -> String {
    format!("task/{task}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip() {
        let t: TaskId = "P02-T03".parse().unwrap();
        assert_eq!(t.to_string(), "P02-T03");
        assert_eq!("p02-t03".parse::<TaskId>().unwrap(), t);
        for bad in [
            "", "P2-T03", "P02-T3", "P00-T01", "P02T03", "P02-X03", "Q02-T03", "P02-T100",
        ] {
            assert!(bad.parse::<TaskId>().is_err(), "{bad}");
        }
    }

    #[test]
    fn agent_ids() {
        assert!("arnav/agent-3".parse::<AgentId>().is_ok());
        for bad in [
            "arnav", "/x", "a/", "Arnav/x", "a/b/c", "a b/c", "-a/b", "a/\u{e9}",
        ] {
            assert!(bad.parse::<AgentId>().is_err(), "{bad}");
        }
    }

    #[test]
    fn status_from_labels_prefers_furthest() {
        assert_eq!(
            TaskStatus::from_labels(&["breaker:open", "breaker:ready"]),
            Some(TaskStatus::Ready)
        );
        assert_eq!(TaskStatus::from_labels(&["bug"]), None);
    }

    #[test]
    fn issue_titles() {
        let t: TaskId = "P02-T03".parse().unwrap();
        assert_eq!(
            parse_issue_title(&task_issue_title(t, "Login")),
            Some(IssueKey::Task(t))
        );
        assert_eq!(
            parse_issue_title("[P02] Auth"),
            Some(IssueKey::Phase(PhaseId(2)))
        );
        assert_eq!(parse_issue_title("Login [P02-T03]"), None);
        assert_eq!(parse_issue_title("[P2] x"), None);
    }

    #[test]
    fn trusted_associations() {
        assert!(Association::from_github("OWNER").is_trusted());
        assert!(!Association::from_github("CONTRIBUTOR").is_trusted());
        assert!(!Association::from_github("whatever").is_trusted());
    }
}
