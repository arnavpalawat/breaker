//! The boundary to GitHub. Everything above this trait is GitHub-agnostic and testable with
//! [`FakeForge`]; `github::GitHub` is the real implementation (REST over HTTPS via ureq).
//!
//! Contract every implementation keeps:
//! - `list_comments` returns comments in ascending `id` order (posting order).
//! - Comment ids are strictly increasing across a repo.
//! - Writes (`create_*`, `comment`, `set_labels`, `close_*`, `ensure_label`) return
//!   `Error::Auth` when there is no credential (read-only mode), never panic.

pub mod auth;
pub mod github;

use std::sync::Mutex;

use crate::error::{Error, Result};
use crate::model::{Association, Comment, Issue, IssueState};

/// `owner/name` of a GitHub repo.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSlug {
    pub owner: String,
    pub name: String,
}

impl RepoSlug {
    /// Parses the `origin` URL forms git uses for `host`:
    /// `https://host/o/n(.git)`, `git@host:o/n(.git)`, `ssh://git@host/o/n(.git)`.
    /// None for other hosts or shapes.
    pub fn from_remote_url(url: &str, host: &str) -> Option<RepoSlug> {
        let u = url.trim();
        let path = if let Some(r) = u
            .strip_prefix("https://")
            .or_else(|| u.strip_prefix("http://"))
        {
            let r = r.split_once('@').map(|(_, rest)| rest).unwrap_or(r); // drop userinfo
            r.strip_prefix(host)?.strip_prefix('/')?
        } else if let Some(r) = u.strip_prefix("ssh://") {
            let r = r.split_once('@').map(|(_, rest)| rest).unwrap_or(r);
            let r = r.strip_prefix(host)?;
            let r = r
                .strip_prefix(':')
                .map(|p| p.split_once('/').map(|(_, x)| x).unwrap_or(p))
                .unwrap_or(r);
            r.strip_prefix('/').unwrap_or(r)
        } else if let Some((user_host, p)) = u.split_once(':') {
            let h = user_host
                .split_once('@')
                .map(|(_, h)| h)
                .unwrap_or(user_host);
            if h != host {
                return None;
            }
            p
        } else {
            return None;
        };
        let path = path.trim_end_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let (owner, name) = path.split_once('/')?;
        let ok = |s: &str| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        (ok(owner) && ok(name) && !name.contains('/')).then(|| RepoSlug {
            owner: owner.into(),
            name: name.into(),
        })
    }
}

impl std::fmt::Display for RepoSlug {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

pub trait Forge: Send + Sync {
    /// Every issue (open and closed) carrying `label`, ascending by number. Pull requests excluded.
    fn list_issues(&self, label: &str) -> Result<Vec<Issue>>;
    /// All comments on an issue, ascending by id.
    fn list_comments(&self, issue: u64) -> Result<Vec<Comment>>;
    fn get_issue(&self, issue: u64) -> Result<Issue>;
    fn create_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[String],
        milestone: Option<u64>,
    ) -> Result<Issue>;
    fn comment(&self, issue: u64, body: &str) -> Result<Comment>;
    /// Replaces the issue's full label set.
    fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()>;
    fn close_issue(&self, issue: u64) -> Result<()>;
    /// Creates the label if missing; leaves an existing one unchanged.
    fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<()>;
    /// Creates a milestone and returns its number.
    fn create_milestone(&self, title: &str) -> Result<u64>;
    fn close_milestone(&self, number: u64) -> Result<()>;
    /// The authenticated login, or None in read-only mode.
    fn login(&self) -> Option<String>;
    fn can_write(&self) -> bool {
        self.login().is_some()
    }
}

// MARK: Fake

/// In-memory forge for tests. Ids increase like GitHub's; `created_at` comes from
/// `crate::clock::now()` (set `BREAKER_NOW` to control it) unless overridden per call.
pub struct FakeForge {
    state: Mutex<FakeState>,
}

struct FakeState {
    login: Option<String>,
    association: Association,
    issues: Vec<Issue>,
    comments: Vec<Comment>,
    labels: Vec<String>,
    milestones: Vec<(u64, String, bool)>,
    next_number: u64,
    next_comment: u64,
    /// When set, every write fails with this status (simulates outages / rate limits).
    fail_writes: Option<u16>,
}

impl FakeForge {
    /// A writable forge whose account is `login` with OWNER association.
    pub fn new(login: &str) -> FakeForge {
        FakeForge {
            state: Mutex::new(FakeState {
                login: Some(login.into()),
                association: Association::Owner,
                issues: vec![],
                comments: vec![],
                labels: vec![],
                milestones: vec![],
                next_number: 1,
                next_comment: 1000,
                fail_writes: None,
            }),
        }
    }

    /// A read-only forge (no credential).
    pub fn read_only() -> FakeForge {
        let f = FakeForge::new("x");
        f.state.lock().unwrap().login = None;
        f
    }

    /// Posts as another account (e.g. an untrusted outsider) with an explicit time.
    pub fn comment_as(
        &self,
        issue: u64,
        author: &str,
        association: Association,
        at: i64,
        body: &str,
    ) -> Comment {
        let mut s = self.state.lock().unwrap();
        let c = Comment {
            id: s.next_comment,
            issue,
            author: author.into(),
            association,
            created_at: at,
            body: body.into(),
        };
        s.next_comment += 1;
        s.comments.push(c.clone());
        c
    }

    pub fn fail_writes(&self, status: Option<u16>) {
        self.state.lock().unwrap().fail_writes = status;
    }

    pub fn labels_defined(&self) -> Vec<String> {
        self.state.lock().unwrap().labels.clone()
    }

    pub fn milestones(&self) -> Vec<(u64, String, bool)> {
        self.state.lock().unwrap().milestones.clone()
    }

    fn write_guard(s: &FakeState) -> Result<()> {
        if s.login.is_none() {
            return Err(Error::Auth("read-only: no GitHub credential".into()));
        }
        if let Some(status) = s.fail_writes {
            return Err(Error::Http {
                status,
                message: "simulated failure".into(),
            });
        }
        Ok(())
    }
}

impl Forge for FakeForge {
    fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
        let s = self.state.lock().unwrap();
        Ok(s.issues
            .iter()
            .filter(|i| i.labels.iter().any(|l| l == label))
            .cloned()
            .collect())
    }

    fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
        let s = self.state.lock().unwrap();
        let mut v: Vec<Comment> = s
            .comments
            .iter()
            .filter(|c| c.issue == issue)
            .cloned()
            .collect();
        v.sort_by_key(|c| c.id);
        Ok(v)
    }

    fn get_issue(&self, issue: u64) -> Result<Issue> {
        let s = self.state.lock().unwrap();
        s.issues
            .iter()
            .find(|i| i.number == issue)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("issue #{issue}")))
    }

    fn create_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[String],
        milestone: Option<u64>,
    ) -> Result<Issue> {
        let mut s = self.state.lock().unwrap();
        Self::write_guard(&s)?;
        let now = crate::clock::now();
        let i = Issue {
            number: s.next_number,
            title: title.into(),
            state: IssueState::Open,
            labels: labels.to_vec(),
            body: body.into(),
            milestone,
            created_at: now,
            updated_at: now,
        };
        s.next_number += 1;
        s.issues.push(i.clone());
        Ok(i)
    }

    fn comment(&self, issue: u64, body: &str) -> Result<Comment> {
        let mut s = self.state.lock().unwrap();
        Self::write_guard(&s)?;
        if !s.issues.iter().any(|i| i.number == issue) {
            return Err(Error::NotFound(format!("issue #{issue}")));
        }
        let c = Comment {
            id: s.next_comment,
            issue,
            author: s.login.clone().unwrap(),
            association: s.association,
            created_at: crate::clock::now(),
            body: body.into(),
        };
        s.next_comment += 1;
        s.comments.push(c.clone());
        Ok(c)
    }

    fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::write_guard(&s)?;
        let i = s
            .issues
            .iter_mut()
            .find(|i| i.number == issue)
            .ok_or_else(|| Error::NotFound(format!("issue #{issue}")))?;
        i.labels = labels.to_vec();
        i.updated_at = crate::clock::now();
        Ok(())
    }

    fn close_issue(&self, issue: u64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::write_guard(&s)?;
        let i = s
            .issues
            .iter_mut()
            .find(|i| i.number == issue)
            .ok_or_else(|| Error::NotFound(format!("issue #{issue}")))?;
        i.state = IssueState::Closed;
        Ok(())
    }

    fn ensure_label(&self, name: &str, _color: &str, _description: &str) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::write_guard(&s)?;
        if !s.labels.iter().any(|l| l == name) {
            s.labels.push(name.into());
        }
        Ok(())
    }

    fn create_milestone(&self, title: &str) -> Result<u64> {
        let mut s = self.state.lock().unwrap();
        Self::write_guard(&s)?;
        let n = s.milestones.len() as u64 + 1;
        s.milestones.push((n, title.into(), true));
        Ok(n)
    }

    fn close_milestone(&self, number: u64) -> Result<()> {
        let mut s = self.state.lock().unwrap();
        Self::write_guard(&s)?;
        let m = s
            .milestones
            .iter_mut()
            .find(|m| m.0 == number)
            .ok_or_else(|| Error::NotFound(format!("milestone {number}")))?;
        m.2 = false;
        Ok(())
    }

    fn login(&self) -> Option<String> {
        self.state.lock().unwrap().login.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_urls() {
        let want = Some(RepoSlug {
            owner: "arnavpalawat".into(),
            name: "breaker".into(),
        });
        for u in [
            "https://github.com/arnavpalawat/breaker",
            "https://github.com/arnavpalawat/breaker.git",
            "https://x-access-token:t@github.com/arnavpalawat/breaker.git",
            "git@github.com:arnavpalawat/breaker.git",
            "ssh://git@github.com/arnavpalawat/breaker.git",
            "ssh://git@github.com:22/arnavpalawat/breaker",
        ] {
            assert_eq!(RepoSlug::from_remote_url(u, "github.com"), want, "{u}");
        }
        for u in [
            "https://gitlab.com/a/b",
            "git@gitlab.com:a/b.git",
            "/local/path",
            "https://github.com/a",
            "https://github.com/a/b/c",
            "https://github.com.evil.example/a/b",
        ] {
            assert_eq!(RepoSlug::from_remote_url(u, "github.com"), None, "{u}");
        }
    }

    #[test]
    fn fake_orders_comments_and_guards_writes() {
        let f = FakeForge::new("arnav");
        let i = f.create_issue("t", "", &["breaker".into()], None).unwrap();
        let a = f.comment(i.number, "a").unwrap();
        let b = f.comment(i.number, "b").unwrap();
        assert!(a.id < b.id);
        assert_eq!(
            f.list_comments(i.number)
                .unwrap()
                .iter()
                .map(|c| c.id)
                .collect::<Vec<_>>(),
            vec![a.id, b.id]
        );
        assert!(matches!(
            FakeForge::read_only().comment(1, "x"),
            Err(Error::Auth(_))
        ));
    }
}
