//! The real Forge: GitHub REST v3 over HTTPS (ureq + rustls). OWNER: forge agent.
//!
//! Requirements:
//! - Base URL `https://api.<host>` for github.com (`https://<host>/api/v3` for others).
//! - Headers: `Accept: application/vnd.github+json`, `X-GitHub-Api-Version: 2022-11-28`,
//!   `User-Agent: breaker/<version>`, `Authorization: Bearer <token>` when a credential exists.
//! - Pagination: follow `Link: <...>; rel="next"`, `per_page=100`.
//! - `list_issues` excludes pull requests (items with a `pull_request` key), `state=all`.
//! - Conditional requests: keep an in-memory ETag cache per URL for the process lifetime;
//!   on 304 reuse the cached body (304s don't count against rate limits).
//! - Rate limits: on 403/429 with `x-ratelimit-remaining: 0` or `retry-after`, return
//!   Error::Http with a message naming when to retry; never sleep longer than 5 s.
//! - Timeouts: connect 5 s, read 15 s. Errors never contain the token.
//! - Base URL is overridable via `BREAKER_API_URL` (tests point it at a local mock server).

use crate::error::Result;
use crate::forge::auth::Credential;
use crate::forge::{Forge, RepoSlug};
use crate::model::{Comment, Issue};

pub struct GitHub {
    pub repo: RepoSlug,
    pub host: String,
    credential: Option<Credential>,
}

impl GitHub {
    pub fn new(repo: RepoSlug, host: &str, credential: Option<Credential>) -> GitHub {
        GitHub {
            repo,
            host: host.to_string(),
            credential,
        }
    }

    pub fn credential(&self) -> Option<&Credential> {
        self.credential.as_ref()
    }
}

impl Forge for GitHub {
    fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
        let _ = label;
        todo!("forge agent")
    }
    fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
        let _ = issue;
        todo!("forge agent")
    }
    fn get_issue(&self, issue: u64) -> Result<Issue> {
        let _ = issue;
        todo!("forge agent")
    }
    fn create_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[String],
        milestone: Option<u64>,
    ) -> Result<Issue> {
        let _ = (title, body, labels, milestone);
        todo!("forge agent")
    }
    fn comment(&self, issue: u64, body: &str) -> Result<Comment> {
        let _ = (issue, body);
        todo!("forge agent")
    }
    fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()> {
        let _ = (issue, labels);
        todo!("forge agent")
    }
    fn close_issue(&self, issue: u64) -> Result<()> {
        let _ = issue;
        todo!("forge agent")
    }
    fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<()> {
        let _ = (name, color, description);
        todo!("forge agent")
    }
    fn create_milestone(&self, title: &str) -> Result<u64> {
        let _ = title;
        todo!("forge agent")
    }
    fn close_milestone(&self, number: u64) -> Result<()> {
        let _ = number;
        todo!("forge agent")
    }
    fn login(&self) -> Option<String> {
        todo!("forge agent: GET /user once, cached; None without credential")
    }
}
