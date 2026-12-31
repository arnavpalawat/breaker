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
//!
//! Implementation notes:
//! - Tests use [`GitHub::with_api_url`] instead of the env var.
//! - A `rel="next"` link is only followed when it stays under the API base URL, so a hostile
//!   or broken `Link` header can never send the token to another host.
//! - A rate-limited request whose wait is at most 5 s is retried once after that wait;
//!   anything longer is returned as an error at once.
//! - Malformed items in a list are skipped; a malformed single object is an error.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::forge::auth::Credential;
use crate::forge::{Forge, RepoSlug};
use crate::model::{Association, Comment, Issue, IssueState};

const ACCEPT: &str = "application/vnd.github+json";
const API_VERSION: &str = "2022-11-28";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// The longest breaker will ever sleep for a rate limit before retrying (once).
const MAX_RETRY_WAIT: u64 = 5;
/// Guards against a `Link` loop or an absurdly long listing.
const MAX_PAGES: usize = 1000;
/// The ETag cache is cleared when it grows past this many URLs.
const MAX_CACHE_ENTRIES: usize = 4096;
/// Page size asked for on every list endpoint.
const PER_PAGE: usize = 100;
/// GitHub messages quoted in errors are cut to this many characters.
const MAX_MESSAGE: usize = 300;

pub struct GitHub {
    pub repo: RepoSlug,
    pub host: String,
    credential: Option<Credential>,
    api: String,
    agent: ureq::Agent,
    /// URL → last 200 reply with an ETag.
    cache: Mutex<HashMap<String, Cached>>,
    login: OnceLock<Option<String>>,
}

#[derive(Clone)]
struct Cached {
    etag: String,
    body: String,
    next: Option<String>,
}

impl Cached {
    /// True if revalidating this entry with `If-None-Match` is safe for pagination.
    ///
    /// A page's ETag covers only its own body. When the cached page is the last one
    /// and full (`PER_PAGE` items, no `next`), a new item lands on a page that does
    /// not exist yet, page 1 stays unchanged and GitHub answers 304, so the walk
    /// would stop early. Such pages are fetched unconditionally instead.
    fn revalidatable(&self) -> bool {
        self.next.is_some() || !is_full_page(&self.body)
    }
}

/// True if `body` is a JSON array holding at least `PER_PAGE` items.
fn is_full_page(body: &str) -> bool {
    serde_json::from_str::<Vec<serde::de::IgnoredAny>>(body).is_ok_and(|v| v.len() >= PER_PAGE)
}

/// One successful reply: its body and the `rel="next"` link, if any.
struct Page {
    body: String,
    next: Option<String>,
}

impl GitHub {
    pub fn new(repo: RepoSlug, host: &str, credential: Option<Credential>) -> GitHub {
        let api = std::env::var("BREAKER_API_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default_api_url(host));
        let api = api.trim_end_matches('/').to_string();
        GitHub {
            agent: build_agent(READ_TIMEOUT, proxy_for(&api, &env_var)),
            repo,
            host: host.to_string(),
            credential,
            api,
            cache: Mutex::new(HashMap::new()),
            login: OnceLock::new(),
        }
    }

    /// Overrides the API base URL (e.g. a local mock server or a GHES instance).
    pub fn with_api_url(mut self, url: &str) -> GitHub {
        self.api = url.trim().trim_end_matches('/').to_string();
        self.agent = build_agent(READ_TIMEOUT, proxy_for(&self.api, &env_var));
        self
    }

    pub fn api_url(&self) -> &str {
        &self.api
    }

    pub fn credential(&self) -> Option<&Credential> {
        self.credential.as_ref()
    }

    #[cfg(test)]
    fn with_read_timeout(mut self, t: Duration) -> GitHub {
        self.agent = build_agent(t, proxy_for(&self.api, &env_var));
        self
    }

    // MARK: URLs

    fn repo_url(&self, path: &str) -> String {
        format!(
            "{}/repos/{}/{}{}",
            self.api,
            encode(&self.repo.owner),
            encode(&self.repo.name),
            path
        )
    }

    /// True if `url` stays under the API base (same scheme, host, port and path prefix).
    fn is_api_url(&self, url: &str) -> bool {
        url.strip_prefix(&self.api)
            .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('?'))
    }

    // MARK: Requests

    fn require_credential(&self) -> Result<()> {
        if self.credential.is_none() {
            return Err(Error::Auth(format!(
                "read-only: no GitHub credential for {}. Set GITHUB_TOKEN, or store an HTTPS \
                 login for {} in git's credential helper (see `breaker doctor`).",
                self.host, self.host
            )));
        }
        Ok(())
    }

    /// Replaces the token wherever it appears, drops control characters and caps the length.
    fn clean(&self, s: &str) -> String {
        let mut s = s.to_string();
        if let Some(c) = &self.credential {
            if !c.token.is_empty() {
                s = s.replace(&c.token, "<redacted>");
            }
        }
        let mut out: String = s
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_MESSAGE)
            .collect();
        if s.chars().count() > MAX_MESSAGE {
            out.push('…');
        }
        out
    }

    /// The path part of `url`, for error messages.
    fn short<'a>(&self, url: &'a str) -> &'a str {
        url.strip_prefix(&self.api).unwrap_or(url)
    }

    fn request(&self, method: &str, url: &str, body: Option<&Value>) -> Result<Page> {
        let is_get = method == "GET";
        let mut retried = false;
        loop {
            let mut req = self
                .agent
                .request(method, url)
                .set("Accept", ACCEPT)
                .set("X-GitHub-Api-Version", API_VERSION);
            if let Some(c) = &self.credential {
                req = req.set("Authorization", &format!("Bearer {}", c.token));
            }
            let cached = if is_get {
                self.cache
                    .lock()
                    .ok()
                    .and_then(|c| c.get(url).cloned())
                    .filter(Cached::revalidatable)
            } else {
                None
            };
            if let Some(c) = &cached {
                req = req.set("If-None-Match", &c.etag);
            }
            let res = match body {
                Some(v) => req
                    .set("Content-Type", "application/json")
                    .send_string(&v.to_string()),
                None => req.call(),
            };
            match res {
                Ok(resp) => {
                    let next = next_link(&resp.all("link").join(","));
                    if resp.status() == 304 {
                        // The 304's own Link header is fresher than the cached one: a
                        // new page may have appeared after an unchanged first page.
                        let has_link = !resp.all("link").is_empty();
                        return match cached {
                            Some(c) => Ok(Page {
                                body: c.body,
                                next: if has_link { next } else { c.next },
                            }),
                            None => Err(Error::Http {
                                status: 304,
                                message: format!(
                                    "{method} {}: unexpected 304 with nothing cached",
                                    self.short(url)
                                ),
                            }),
                        };
                    }
                    if !(200..300).contains(&resp.status()) {
                        return Err(Error::Http {
                            status: resp.status(),
                            message: format!("{method} {}: unexpected status", self.short(url)),
                        });
                    }
                    let etag = resp.header("etag").map(str::to_string);
                    let text = resp.into_string().map_err(|e| {
                        Error::Network(self.clean(&format!(
                            "{method} {}: reading the reply failed: {e}",
                            self.short(url)
                        )))
                    })?;
                    if let (true, Some(etag)) = (is_get, etag) {
                        if let Ok(mut c) = self.cache.lock() {
                            if c.len() >= MAX_CACHE_ENTRIES {
                                c.clear();
                            }
                            c.insert(
                                url.to_string(),
                                Cached {
                                    etag,
                                    body: text.clone(),
                                    next: next.clone(),
                                },
                            );
                        }
                    }
                    return Ok(Page { body: text, next });
                }
                Err(ureq::Error::Status(code, resp)) => {
                    let (err, wait) = self.status_error(method, url, code, resp);
                    match wait {
                        Some(w) if !retried && w <= MAX_RETRY_WAIT => {
                            retried = true;
                            std::thread::sleep(Duration::from_secs(w));
                        }
                        _ => return Err(err),
                    }
                }
                Err(ureq::Error::Transport(t)) => {
                    return Err(Error::Network(
                        self.clean(&format!("{method} {}: {t}", self.short(url))),
                    ));
                }
            }
        }
    }

    /// Maps an error status to an Error, plus the wait in seconds if it's a rate limit.
    fn status_error(
        &self,
        method: &str,
        url: &str,
        code: u16,
        resp: ureq::Response,
    ) -> (Error, Option<u64>) {
        let what = format!("{method} {}", self.short(url));
        let retry_after = resp
            .header("retry-after")
            .and_then(|v| v.trim().parse::<u64>().ok());
        let remaining_zero = resp
            .header("x-ratelimit-remaining")
            .is_some_and(|v| v.trim() == "0");
        let reset = resp
            .header("x-ratelimit-reset")
            .and_then(|v| v.trim().parse::<i64>().ok());
        let text = resp.into_string().unwrap_or_default();
        let gh_message = serde_json::from_str::<Value>(&text)
            .ok()
            .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_default();

        if (code == 403 || code == 429) && (remaining_zero || retry_after.is_some()) {
            let now = crate::clock::now();
            let (wait, when) = match (retry_after, reset) {
                (Some(s), _) => (
                    s,
                    crate::clock::format_rfc3339(now.saturating_add(s as i64)),
                ),
                (None, Some(r)) => (
                    r.saturating_sub(now).max(0) as u64,
                    crate::clock::format_rfc3339(r),
                ),
                (None, None) => (60, crate::clock::format_rfc3339(now + 60)),
            };
            let message = self.clean(&format!(
                "{what}: GitHub rate limit reached; retry after {when} (in {wait} s)"
            ));
            return (
                Error::Http {
                    status: code,
                    message,
                },
                Some(wait),
            );
        }
        let err = match code {
            401 => Error::Auth(match &self.credential {
                Some(c) => format!(
                    "GitHub rejected the credential from {} (401) for {}. Refresh it, or set \
                     GITHUB_TOKEN; `breaker doctor` shows which one is in use.",
                    source_name(c),
                    self.host
                ),
                None => format!(
                    "GitHub needs a login for {what} (401). Set GITHUB_TOKEN, or store an HTTPS \
                     login for {} (see `breaker doctor`).",
                    self.host
                ),
            }),
            404 | 410 => Error::NotFound(self.clean(&format!(
                "{what}: not found on {} (or no access)",
                self.repo
            ))),
            _ => {
                let msg = if gh_message.is_empty() {
                    what
                } else {
                    format!("{what}: {gh_message}")
                };
                Error::Http {
                    status: code,
                    message: self.clean(&msg),
                }
            }
        };
        (err, None)
    }

    fn get_json(&self, url: &str) -> Result<Value> {
        Ok(serde_json::from_str(&self.request("GET", url, None)?.body)?)
    }

    fn send_json(&self, method: &str, url: &str, body: &Value) -> Result<Value> {
        self.require_credential()?;
        let page = self.request(method, url, Some(body))?;
        if page.body.trim().is_empty() {
            return Ok(Value::Null);
        }
        Ok(serde_json::from_str(&page.body)?)
    }

    /// GETs `url` and every `rel="next"` page after it; each page must be a JSON array.
    fn get_all(&self, url: &str) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut next = Some(url.to_string());
        while let Some(u) = next.take() {
            if !self.is_api_url(&u) {
                return Err(Error::Other(self.clean(&format!(
                    "refusing to follow a GitHub pagination link outside {}",
                    self.api
                ))));
            }
            if !seen.insert(u.clone()) || seen.len() > MAX_PAGES {
                return Err(Error::Other(self.clean(&format!(
                    "GitHub pagination of {} loops or exceeds {MAX_PAGES} pages",
                    self.short(url)
                ))));
            }
            let page = self.request("GET", &u, None)?;
            match serde_json::from_str::<Value>(&page.body)? {
                Value::Array(items) => out.extend(items),
                _ => {
                    return Err(Error::parse(
                        format!("GitHub reply to {}", self.short(&u)),
                        "expected a JSON array",
                    ))
                }
            }
            next = page.next;
        }
        Ok(out)
    }

    fn fetch_login(&self) -> Option<String> {
        self.credential.as_ref()?;
        let v = self.get_json(&format!("{}/user", self.api)).ok()?;
        v.get("login")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The proxy to use for `api`, from HTTPS_PROXY / ALL_PROXY (either case), unless NO_PROXY
/// covers the host or the host is loopback (a local mock server is never proxied). An
/// unparseable proxy URL is ignored rather than failing every request.
fn proxy_for(api: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<ureq::Proxy> {
    let get = |names: &[&str]| {
        names.iter().find_map(|n| {
            env(n)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
    };
    let rest = api.split_once("://").map_or(api, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(v6) = authority.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    }
    .to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host == "::1" || host.starts_with("127.") {
        return None;
    }
    if let Some(no) = get(&["NO_PROXY", "no_proxy"]) {
        for entry in no.split(',').map(|e| e.trim().to_ascii_lowercase()) {
            let entry = entry
                .split(':')
                .next()
                .unwrap_or("")
                .trim_start_matches('*');
            if entry.is_empty() {
                continue;
            }
            let bare = entry.trim_start_matches('.');
            if entry == "*" || host == bare || host.ends_with(&format!(".{bare}")) {
                return None;
            }
        }
        if no.trim() == "*" {
            return None;
        }
    }
    let url = get(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"])?;
    if !plausible_proxy_url(&url) {
        return None;
    }
    ureq::Proxy::new(&url).ok()
}

/// `[http://|https://][user[:pass]@]host[:port][/]`: ureq accepts almost anything, so check
/// the shape first. SOCKS needs a ureq feature we don't build, so it is not plausible.
fn plausible_proxy_url(url: &str) -> bool {
    let rest = match url.split_once("://") {
        Some((scheme, rest))
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
        {
            rest
        }
        Some(_) => return false,
        None => url,
    };
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let hostport = rest.rsplit_once('@').map_or(rest, |(_, h)| h);
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (hostport, None),
    };
    !host.is_empty()
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        && port.is_none_or(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
}

fn build_agent(read: Duration, proxy: Option<ureq::Proxy>) -> ureq::Agent {
    let builder = ureq::AgentBuilder::new().try_proxy_from_env(false);
    let builder = match proxy {
        Some(p) => builder.proxy(p),
        None => builder,
    };
    builder
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(read)
        .timeout_write(READ_TIMEOUT)
        .user_agent(&format!("breaker/{}", env!("CARGO_PKG_VERSION")))
        // Keep the token on same-host redirects (renamed repos); drop it everywhere else.
        .redirect_auth_headers(ureq::RedirectAuthHeaders::SameHost)
        .build()
}

fn source_name(c: &Credential) -> &'static str {
    match c.source {
        crate::forge::auth::Source::Env => "the environment",
        crate::forge::auth::Source::GitCredential => "git's credential helper",
        crate::forge::auth::Source::GhCli => "gh",
    }
}

/// `https://api.github.com` for github.com, `https://<host>/api/v3` for GitHub Enterprise.
fn default_api_url(host: &str) -> String {
    if host.eq_ignore_ascii_case("github.com") {
        "https://api.github.com".into()
    } else {
        format!("https://{host}/api/v3")
    }
}

/// Percent-encodes everything except RFC 3986 unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The `rel="next"` target of a `Link` header, if any.
fn next_link(header: &str) -> Option<String> {
    header.split(',').find_map(|part| {
        let mut pieces = part.split(';');
        let target = pieces.next()?.trim();
        let url = target.strip_prefix('<')?.strip_suffix('>')?;
        let is_next = pieces.any(|p| {
            let p = p.trim();
            p.strip_prefix("rel=").is_some_and(|r| {
                r.trim_matches('"')
                    .split_ascii_whitespace()
                    .any(|r| r == "next")
            })
        });
        (is_next && !url.is_empty()).then(|| url.to_string())
    })
}

// MARK: JSON → model

fn is_pull_request(v: &Value) -> bool {
    v.get("pull_request").is_some()
}

/// Maps a GitHub issue object; None if a field GitHub always sends is missing or invalid.
fn issue_from(v: &Value) -> Option<Issue> {
    let number = v.get("number")?.as_u64()?;
    let state = match v.get("state")?.as_str()? {
        "open" => IssueState::Open,
        "closed" => IssueState::Closed,
        _ => return None,
    };
    let created_at = crate::clock::parse_rfc3339(v.get("created_at")?.as_str()?)?;
    let updated_at = v
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(crate::clock::parse_rfc3339)
        .unwrap_or(created_at);
    let labels = v
        .get("labels")
        .and_then(Value::as_array)
        .map(|ls| {
            ls.iter()
                .filter_map(|l| match l {
                    Value::String(s) => Some(s.clone()),
                    Value::Object(o) => o.get("name").and_then(Value::as_str).map(str::to_string),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    Some(Issue {
        number,
        title: v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        state,
        labels,
        body: v
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        milestone: v
            .get("milestone")
            .and_then(|m| m.get("number"))
            .and_then(Value::as_u64),
        created_at,
        updated_at,
    })
}

/// Maps a GitHub issue comment on `issue`; None if malformed. A missing user is GitHub's
/// `ghost` (deleted account).
fn comment_from(v: &Value, issue: u64) -> Option<Comment> {
    let id = v.get("id")?.as_u64()?;
    let created_at = crate::clock::parse_rfc3339(v.get("created_at")?.as_str()?)?;
    let author = match v.get("user") {
        None | Some(Value::Null) => "ghost".to_string(),
        Some(u) => u.get("login")?.as_str()?.to_string(),
    };
    Some(Comment {
        id,
        issue,
        author,
        association: Association::from_github(
            v.get("author_association")
                .and_then(Value::as_str)
                .unwrap_or(""),
        ),
        created_at,
        body: v
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

fn bad_shape(what: String) -> Error {
    Error::parse(what, "unexpected reply shape from GitHub")
}

impl Forge for GitHub {
    fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
        let url = self.repo_url(&format!(
            "/issues?state=all&labels={}&sort=created&direction=asc&per_page={PER_PAGE}",
            encode(label)
        ));
        let mut issues: Vec<Issue> = self
            .get_all(&url)?
            .iter()
            .filter(|v| !is_pull_request(v))
            .filter_map(issue_from)
            .collect();
        issues.sort_by_key(|i| i.number);
        issues.dedup_by_key(|i| i.number);
        Ok(issues)
    }

    fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
        let url = self.repo_url(&format!("/issues/{issue}/comments?per_page={PER_PAGE}"));
        let mut comments: Vec<Comment> = self
            .get_all(&url)?
            .iter()
            .filter_map(|v| comment_from(v, issue))
            .collect();
        comments.sort_by_key(|c| c.id);
        comments.dedup_by_key(|c| c.id);
        Ok(comments)
    }

    fn get_issue(&self, issue: u64) -> Result<Issue> {
        let v = self.get_json(&self.repo_url(&format!("/issues/{issue}")))?;
        if is_pull_request(&v) {
            return Err(Error::NotFound(format!(
                "#{issue} on {} is a pull request, not an issue",
                self.repo
            )));
        }
        issue_from(&v).ok_or_else(|| bad_shape(format!("issue #{issue}")))
    }

    fn create_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[String],
        milestone: Option<u64>,
    ) -> Result<Issue> {
        let mut payload = json!({ "title": title, "body": body, "labels": labels });
        if let Some(m) = milestone {
            payload["milestone"] = json!(m);
        }
        let v = self.send_json("POST", &self.repo_url("/issues"), &payload)?;
        issue_from(&v).ok_or_else(|| bad_shape("created issue".into()))
    }

    fn comment(&self, issue: u64, body: &str) -> Result<Comment> {
        let v = self.send_json(
            "POST",
            &self.repo_url(&format!("/issues/{issue}/comments")),
            &json!({ "body": body }),
        )?;
        comment_from(&v, issue).ok_or_else(|| bad_shape(format!("comment on #{issue}")))
    }

    fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()> {
        self.send_json(
            "PUT",
            &self.repo_url(&format!("/issues/{issue}/labels")),
            &json!({ "labels": labels }),
        )?;
        Ok(())
    }

    fn close_issue(&self, issue: u64) -> Result<()> {
        self.send_json(
            "PATCH",
            &self.repo_url(&format!("/issues/{issue}")),
            &json!({ "state": "closed" }),
        )?;
        Ok(())
    }

    fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<()> {
        let payload = json!({
            "name": name,
            "color": color.trim_start_matches('#'),
            "description": description,
        });
        match self.send_json("POST", &self.repo_url("/labels"), &payload) {
            Ok(_) => Ok(()),
            // 422 is "already exists" (or invalid input): it's fine only if the label is there.
            Err(e @ Error::Http { status: 422, .. }) => {
                match self.request(
                    "GET",
                    &self.repo_url(&format!("/labels/{}", encode(name))),
                    None,
                ) {
                    Ok(_) => Ok(()),
                    Err(_) => Err(e),
                }
            }
            Err(e) => Err(e),
        }
    }

    fn create_milestone(&self, title: &str) -> Result<u64> {
        match self.send_json(
            "POST",
            &self.repo_url("/milestones"),
            &json!({ "title": title }),
        ) {
            Ok(v) => v
                .get("number")
                .and_then(Value::as_u64)
                .ok_or_else(|| bad_shape(format!("milestone {title:?}"))),
            // A milestone with this title already exists (e.g. a re-run after a partial
            // failure): reuse it.
            Err(e @ Error::Http { status: 422, .. }) => {
                let existing = self
                    .get_all(&self.repo_url(&format!("/milestones?state=all&per_page={PER_PAGE}")))
                    .ok()
                    .and_then(|ms| {
                        ms.iter()
                            .find(|m| m.get("title").and_then(Value::as_str) == Some(title))
                            .and_then(|m| m.get("number").and_then(Value::as_u64))
                    });
                existing.ok_or(e)
            }
            Err(e) => Err(e),
        }
    }

    fn close_milestone(&self, number: u64) -> Result<()> {
        self.send_json(
            "PATCH",
            &self.repo_url(&format!("/milestones/{number}")),
            &json!({ "state": "closed" }),
        )?;
        Ok(())
    }

    fn login(&self) -> Option<String> {
        self.login.get_or_init(|| self.fetch_login()).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forge::auth::Source;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    const TOKEN: &str = "ghp_SECRETTOKEN123";

    // MARK: Mock HTTP/1.1 server

    #[derive(Clone, Debug)]
    struct Req {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl Req {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }
        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap()
        }
    }

    struct Resp {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    }

    fn resp(status: u16, body: &str) -> Resp {
        Resp {
            status,
            headers: vec![],
            body: body.into(),
        }
    }

    impl Resp {
        fn h(mut self, k: &str, v: &str) -> Resp {
            self.headers.push((k.into(), v.into()));
            self
        }
    }

    struct Mock {
        base: String,
        reqs: Arc<Mutex<Vec<Req>>>,
    }

    impl Mock {
        fn requests(&self) -> Vec<Req> {
            self.reqs.lock().unwrap().clone()
        }
    }

    type Handler = dyn Fn(&Req, &str) -> Resp + Send + 'static;

    /// Serves `handler(request, base_url)` for every connection, one request each.
    fn mock(handler: impl Fn(&Req, &str) -> Resp + Send + 'static) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let reqs = Arc::new(Mutex::new(Vec::new()));
        let (b, r) = (base.clone(), reqs.clone());
        let handler: Box<Handler> = Box::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let Some(req) = read_request(&mut stream) else {
                    continue;
                };
                r.lock().unwrap().push(req.clone());
                let out = handler(&req, &b);
                let mut head = format!("HTTP/1.1 {} X\r\n", out.status);
                for (k, v) in &out.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str(&format!(
                    "Content-Length: {}\r\nConnection: close\r\n\r\n",
                    out.body.len()
                ));
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(out.body.as_bytes());
                let _ = stream.flush();
            }
        });
        Mock { base, reqs }
    }

    fn read_request(stream: &mut std::net::TcpStream) -> Option<Req> {
        let mut r = BufReader::new(stream);
        let mut line = String::new();
        r.read_line(&mut line).ok()?;
        let mut parts = line.split_whitespace();
        let method = parts.next()?.to_string();
        let path = parts.next()?.to_string();
        let mut headers = vec![];
        loop {
            let mut l = String::new();
            r.read_line(&mut l).ok()?;
            let l = l.trim_end();
            if l.is_empty() {
                break;
            }
            let (k, v) = l.split_once(':')?;
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        let len = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = vec![0; len];
        r.read_exact(&mut body).ok()?;
        Some(Req {
            method,
            path,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    fn cred() -> Option<Credential> {
        Some(Credential {
            token: TOKEN.into(),
            source: Source::Env,
        })
    }

    fn client(m: &Mock, credential: Option<Credential>) -> GitHub {
        GitHub::new(
            RepoSlug {
                owner: "o".into(),
                name: "r".into(),
            },
            "github.com",
            credential,
        )
        .with_api_url(&format!("{}/", m.base))
    }

    fn issue_json(n: u64, labels: &[&str]) -> Value {
        json!({
            "number": n,
            "title": format!("[P01-T{n:02}] Task {n}"),
            "state": "open",
            "labels": labels.iter().map(|l| json!({"name": l, "color": "ededed"})).collect::<Vec<_>>(),
            "body": null,
            "milestone": {"number": 3, "title": "P01"},
            "created_at": "2026-12-31T12:00:00Z",
            "updated_at": "2026-12-31T12:00:05Z",
        })
    }

    fn comment_json(id: u64, login: &str, assoc: &str) -> Value {
        json!({
            "id": id,
            "user": {"login": login},
            "author_association": assoc,
            "created_at": "2026-12-31T12:00:00Z",
            "body": format!("/claim {id}"),
        })
    }

    fn assert_no_token(e: &Error) {
        let s = format!("{e} {e:?}");
        assert!(!s.contains(TOKEN), "token leaked: {s}");
    }

    // MARK: Tests

    #[test]
    fn api_urls() {
        assert_eq!(default_api_url("github.com"), "https://api.github.com");
        assert_eq!(
            default_api_url("ghe.corp.example"),
            "https://ghe.corp.example/api/v3"
        );
        let m = mock(|_, _| resp(200, "[]"));
        let g = client(&m, None);
        assert_eq!(g.api_url(), m.base);
        assert!(g.is_api_url(&format!("{}/repos/o/r", m.base)));
        assert!(!g.is_api_url(&format!("{}0/repos", m.base)));
        assert!(!g.is_api_url("https://evil.example/repos"));
    }

    #[test]
    fn sends_headers_and_bearer_only_with_a_credential() {
        let m = mock(|_, _| resp(200, "[]"));
        client(&m, cred()).list_issues("breaker").unwrap();
        client(&m, None).list_issues("breaker").unwrap();
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        for r in &reqs {
            assert_eq!(r.method, "GET");
            assert_eq!(r.header("accept"), Some(ACCEPT));
            assert_eq!(r.header("x-github-api-version"), Some(API_VERSION));
            assert_eq!(
                r.header("user-agent").map(str::to_string),
                Some(format!("breaker/{}", env!("CARGO_PKG_VERSION")))
            );
            assert!(r.path.starts_with("/repos/o/r/issues?"));
            assert!(r.path.contains("state=all"));
            assert!(r.path.contains("per_page=100"));
            assert!(r.path.contains("labels=breaker"));
        }
        assert_eq!(
            reqs[0].header("authorization").map(str::to_string),
            Some(format!("Bearer {TOKEN}"))
        );
        assert_eq!(reqs[1].header("authorization"), None);
    }

    #[test]
    fn encodes_labels_and_repo_names() {
        let m = mock(|_, _| resp(200, "[]"));
        let mut g = client(&m, None);
        g.repo.name = "r/../x y".into();
        g.list_issues("breaker:task&x=1").unwrap();
        assert_eq!(
            m.requests()[0].path,
            "/repos/o/r%2F..%2Fx%20y/issues?state=all&labels=breaker%3Atask%26x%3D1&sort=created&direction=asc&per_page=100"
        );
    }

    #[test]
    fn paginates_excludes_prs_and_sorts() {
        let m = mock(|req, base| {
            if req.path.contains("page=2") {
                let mut pr = issue_json(2, &["breaker"]);
                pr["pull_request"] = json!({"url": "x"});
                resp(200, &json!([issue_json(1, &["breaker"]), pr]).to_string())
            } else {
                resp(200, &json!([issue_json(5, &["breaker", "breaker:task"])]).to_string()).h(
                    "Link",
                    &format!(
                        "<{base}/repositories/1/issues?page=2>; rel=\"next\", <{base}/repositories/1/issues?page=2>; rel=\"last\""
                    ),
                )
            }
        });
        let issues = client(&m, cred()).list_issues("breaker").unwrap();
        assert_eq!(
            issues.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![1, 5]
        );
        let i5 = &issues[1];
        assert_eq!(i5.labels, vec!["breaker", "breaker:task"]);
        assert_eq!(i5.body, "");
        assert_eq!(i5.milestone, Some(3));
        assert_eq!(i5.state, IssueState::Open);
        assert_eq!(i5.created_at, 1798718400);
        assert_eq!(i5.updated_at, 1798718405);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 2);
        // The token goes to every page (they are on the API host).
        assert!(reqs.iter().all(|r| r.header("authorization").is_some()));
    }

    #[test]
    fn refuses_pagination_links_to_other_hosts() {
        let m = mock(|_, _| {
            resp(200, &json!([issue_json(1, &[])]).to_string())
                .h("Link", "<https://evil.example/steal?page=2>; rel=\"next\"")
        });
        let e = client(&m, cred()).list_issues("breaker").unwrap_err();
        assert!(e.to_string().contains("pagination"), "{e}");
        assert_no_token(&e);
        assert_eq!(m.requests().len(), 1);
    }

    #[test]
    fn stops_pagination_loops() {
        let m = mock(|req, base| {
            resp(200, "[]").h("Link", &format!("<{base}{}>; rel=\"next\"", req.path))
        });
        let e = client(&m, None).list_comments(7).unwrap_err();
        assert!(e.to_string().contains("loops"), "{e}");
        assert_eq!(m.requests().len(), 1);
    }

    #[test]
    fn etag_304_reuses_the_cached_body_and_next_link() {
        let m = mock(|req, base| {
            let page2 = req.path.contains("page=2");
            if req.header("if-none-match") == Some(if page2 { "\"b\"" } else { "\"a\"" }) {
                return resp(304, "");
            }
            if page2 {
                resp(200, &json!([comment_json(11, "bob", "MEMBER")]).to_string())
                    .h("ETag", "\"b\"")
            } else {
                resp(200, &json!([comment_json(12, "amy", "OWNER")]).to_string())
                    .h("ETag", "\"a\"")
                    .h(
                        "Link",
                        &format!("<{base}/repos/o/r/issues/4/comments?page=2>; rel=\"next\""),
                    )
            }
        });
        let g = client(&m, cred());
        let first = g.list_comments(4).unwrap();
        let second = g.list_comments(4).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.iter().map(|c| c.id).collect::<Vec<_>>(), vec![11, 12]);
        assert_eq!(first[0].issue, 4);
        assert_eq!(first[0].association, Association::Member);
        let reqs = m.requests();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].header("if-none-match"), None);
        assert_eq!(reqs[2].header("if-none-match"), Some("\"a\""));
        assert_eq!(reqs[3].header("if-none-match"), Some("\"b\""));
    }

    /// A thread that ended on a full page (100 comments) and then grew to 101:
    /// page 1 is unchanged, so GitHub answers 304, but the new comment is on page 2.
    fn full_page_then_growth(link_on_304: bool) -> (Mock, Vec<Comment>, Vec<Comment>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let polls = AtomicUsize::new(0);
        let m = mock(move |req, base| {
            let page1: Vec<Value> = (1..=100).map(|i| comment_json(i, "amy", "OWNER")).collect();
            if req.path.contains("page=2") {
                return resp(
                    200,
                    &json!([comment_json(101, "bob", "MEMBER")]).to_string(),
                );
            }
            let n = polls.fetch_add(1, Ordering::SeqCst);
            let link = format!("<{base}/repos/o/r/issues/4/comments?page=2>; rel=\"next\"");
            if n == 0 {
                return resp(200, &Value::Array(page1).to_string()).h("ETag", "\"p1\"");
            }
            if req.header("if-none-match") == Some("\"p1\"") {
                let r = resp(304, "");
                return if link_on_304 { r.h("Link", &link) } else { r };
            }
            resp(200, &Value::Array(page1).to_string())
                .h("ETag", "\"p1\"")
                .h("Link", &link)
        });
        let g = client(&m, cred());
        let first = g.list_comments(4).unwrap();
        let second = g.list_comments(4).unwrap();
        (m, first, second)
    }

    #[test]
    fn full_last_page_is_refetched_without_if_none_match() {
        let (m, first, second) = full_page_then_growth(false);
        assert_eq!(first.len(), 100);
        assert_eq!(second.len(), 101);
        assert_eq!(second.last().unwrap().id, 101);
        let reqs = m.requests();
        assert_eq!(reqs[1].header("if-none-match"), None);
    }

    #[test]
    fn link_on_a_304_overrides_the_cached_next() {
        // Page 1 holds 99 items, so it is revalidated; the 304 carries a new next link.
        use std::sync::atomic::{AtomicUsize, Ordering};
        let polls = AtomicUsize::new(0);
        let m = mock(move |req, base| {
            if req.path.contains("page=2") {
                return resp(
                    200,
                    &json!([comment_json(200, "bob", "MEMBER")]).to_string(),
                );
            }
            if polls.fetch_add(1, Ordering::SeqCst) == 0 {
                let page: Vec<Value> = (1..=99).map(|i| comment_json(i, "amy", "OWNER")).collect();
                return resp(200, &Value::Array(page).to_string()).h("ETag", "\"p1\"");
            }
            assert_eq!(req.header("if-none-match"), Some("\"p1\""));
            resp(304, "").h(
                "Link",
                &format!("<{base}/repos/o/r/issues/4/comments?page=2>; rel=\"next\""),
            )
        });
        let g = client(&m, cred());
        assert_eq!(g.list_comments(4).unwrap().len(), 99);
        let second = g.list_comments(4).unwrap();
        assert_eq!(second.len(), 100);
        assert_eq!(second.last().unwrap().id, 200);
    }

    #[test]
    fn full_page_with_link_on_304_also_sees_the_new_page() {
        let (_, _, second) = full_page_then_growth(true);
        assert_eq!(second.len(), 101);
    }

    #[test]
    fn full_page_detection() {
        let full = Value::Array(vec![json!({}); PER_PAGE]).to_string();
        let short = Value::Array(vec![json!({}); PER_PAGE - 1]).to_string();
        assert!(is_full_page(&full));
        assert!(!is_full_page(&short));
        assert!(!is_full_page("{\"a\":1}"));
        assert!(!is_full_page("not json"));
        let c = |body: &str, next: Option<&str>| Cached {
            etag: "e".into(),
            body: body.into(),
            next: next.map(str::to_string),
        };
        assert!(!c(&full, None).revalidatable());
        assert!(c(&full, Some("u")).revalidatable());
        assert!(c(&short, None).revalidatable());
        assert!(c("{}", None).revalidatable());
    }

    #[test]
    fn unexpected_304_without_cache_is_an_error() {
        let m = mock(|_, _| resp(304, ""));
        let e = client(&m, None).get_issue(1).unwrap_err();
        assert!(matches!(e, Error::Http { status: 304, .. }), "{e:?}");
    }

    #[test]
    fn rate_limit_403_names_when_to_retry_without_sleeping() {
        let m = mock(|_, _| {
            resp(403, r#"{"message":"API rate limit exceeded"}"#)
                .h("x-ratelimit-remaining", "0")
                .h("x-ratelimit-reset", "4102444800")
        });
        let t = std::time::Instant::now();
        let e = client(&m, cred()).list_issues("breaker").unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(5));
        match &e {
            Error::Http { status, message } => {
                assert_eq!(*status, 403);
                assert!(message.contains("rate limit"), "{message}");
                assert!(message.contains("2100-01-01T00:00:00Z"), "{message}");
            }
            other => panic!("{other:?}"),
        }
        assert_no_token(&e);
        assert_eq!(m.requests().len(), 1);
    }

    #[test]
    fn short_retry_after_is_retried_once() {
        let m = mock(|_, _| resp(429, "{}").h("retry-after", "0"));
        let e = client(&m, cred()).get_issue(1).unwrap_err();
        assert!(matches!(e, Error::Http { status: 429, .. }), "{e:?}");
        assert_eq!(m.requests().len(), 2);

        let n = Arc::new(Mutex::new(0));
        let n2 = n.clone();
        let m = mock(move |_, _| {
            let mut n = n2.lock().unwrap();
            *n += 1;
            if *n == 1 {
                resp(429, "{}").h("retry-after", "0")
            } else {
                resp(200, &issue_json(1, &[]).to_string())
            }
        });
        assert_eq!(client(&m, cred()).get_issue(1).unwrap().number, 1);

        let m = mock(|_, _| resp(429, "{}").h("retry-after", "3600"));
        let t = std::time::Instant::now();
        let e = client(&m, cred()).get_issue(1).unwrap_err();
        assert!(t.elapsed() < Duration::from_secs(5));
        assert!(e.to_string().contains("3600 s"), "{e}");
        assert_eq!(m.requests().len(), 1);
    }

    #[test]
    fn plain_403_is_not_a_rate_limit() {
        let m = mock(|_, _| {
            resp(
                403,
                r#"{"message":"Resource not accessible by integration"}"#,
            )
        });
        let e = client(&m, cred()).comment(1, "x").unwrap_err();
        match &e {
            Error::Http { status, message } => {
                assert_eq!(*status, 403);
                assert!(message.contains("not accessible"), "{message}");
                assert!(!message.contains("rate limit"));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(m.requests().len(), 1);
    }

    #[test]
    fn errors_never_contain_the_token() {
        // A hostile server echoing the token back in its message.
        let m = mock(|req, _| {
            let auth = req.header("authorization").unwrap_or("").to_string();
            resp(
                500,
                &json!({ "message": format!("boom {auth}\n\x1b[31m") }).to_string(),
            )
        });
        let e = client(&m, cred()).get_issue(1).unwrap_err();
        assert_no_token(&e);
        assert!(e.to_string().contains("<redacted>"), "{e}");
        assert!(!e.to_string().contains('\x1b'));

        let m = mock(|_, _| resp(401, r#"{"message":"Bad credentials"}"#));
        let e = client(&m, cred()).list_issues("breaker").unwrap_err();
        assert!(matches!(e, Error::Auth(_)), "{e:?}");
        assert_no_token(&e);

        // Network failure: nothing is listening.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let g = GitHub::new(
            RepoSlug {
                owner: "o".into(),
                name: "r".into(),
            },
            "github.com",
            cred(),
        )
        .with_api_url(&format!("http://127.0.0.1:{port}"));
        let e = g.list_issues("breaker").unwrap_err();
        assert!(matches!(e, Error::Network(_)), "{e:?}");
        assert_no_token(&e);
        assert_eq!(g.login(), None);
    }

    #[test]
    fn long_messages_are_cut() {
        let long = "x".repeat(5000);
        let m = mock(move |_, _| resp(500, &json!({ "message": long }).to_string()));
        let e = client(&m, None).get_issue(1).unwrap_err();
        assert!(e.to_string().len() < 1000);
    }

    #[test]
    fn read_timeout_is_a_network_error() {
        let m = mock(|_, _| {
            std::thread::sleep(Duration::from_millis(1500));
            resp(200, "[]")
        });
        let e = client(&m, cred())
            .with_read_timeout(Duration::from_millis(200))
            .list_issues("breaker")
            .unwrap_err();
        assert!(matches!(e, Error::Network(_)), "{e:?}");
        assert_no_token(&e);
    }

    #[test]
    fn not_found_maps_to_not_found() {
        let m = mock(|_, _| resp(404, r#"{"message":"Not Found"}"#));
        assert!(matches!(
            client(&m, cred()).get_issue(99),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn malformed_json_is_an_error_not_a_panic() {
        for body in ["{not json", "", "{\"number\": 1}", "\"str\"", "null"] {
            let b = body.to_string();
            let m = mock(move |_, _| resp(200, &b));
            let g = client(&m, cred());
            assert!(g.list_issues("breaker").is_err(), "{body}");
            assert!(g.get_issue(1).is_err(), "{body}");
            assert!(g.list_comments(1).is_err(), "{body}");
            assert!(g.create_issue("t", "b", &[], None).is_err(), "{body}");
            assert!(g.comment(1, "b").is_err(), "{body}");
            assert_eq!(g.login(), None, "{body}");
        }
    }

    #[test]
    fn malformed_items_are_skipped() {
        let m = mock(|req, _| {
            if req.path.contains("comments") {
                resp(
                    200,
                    &json!([
                        comment_json(3, "amy", "OWNER"),
                        {"id": "x", "created_at": "2026-12-31T12:00:00Z"},
                        {"id": 4, "created_at": "yesterday"},
                        {"id": 5, "user": {"login": 7}, "created_at": "2026-12-31T12:00:00Z"},
                        {"id": 6, "user": null, "created_at": "2026-12-31T12:00:00Z", "author_association": "EVIL"},
                        1,
                        null,
                    ])
                    .to_string(),
                )
            } else {
                resp(
                    200,
                    &json!([
                        issue_json(2, &[]),
                        {"number": -1, "state": "open", "created_at": "2026-12-31T12:00:00Z"},
                        {"number": 3, "state": "weird", "created_at": "2026-12-31T12:00:00Z"},
                        {"number": 4, "state": "closed", "created_at": "2026-12-31T12:00:00Z",
                         "labels": ["plain", {"no": "name"}, 5], "milestone": null, "title": 9},
                        "junk",
                    ])
                    .to_string(),
                )
            }
        });
        let g = client(&m, None);
        let issues = g.list_issues("breaker").unwrap();
        assert_eq!(
            issues.iter().map(|i| i.number).collect::<Vec<_>>(),
            vec![2, 4]
        );
        let i4 = &issues[1];
        assert_eq!(i4.state, IssueState::Closed);
        assert_eq!(i4.labels, vec!["plain"]);
        assert_eq!(i4.milestone, None);
        assert_eq!(i4.title, "");
        assert_eq!(i4.updated_at, i4.created_at);
        let comments = g.list_comments(9).unwrap();
        assert_eq!(
            comments.iter().map(|c| c.id).collect::<Vec<_>>(),
            vec![3, 6]
        );
        assert_eq!(comments[1].author, "ghost");
        assert_eq!(comments[1].association, Association::None);
    }

    #[test]
    fn get_issue_rejects_pull_requests() {
        let m = mock(|_, _| {
            let mut v = issue_json(8, &[]);
            v["pull_request"] = json!({});
            resp(200, &v.to_string())
        });
        assert!(matches!(
            client(&m, None).get_issue(8),
            Err(Error::NotFound(_))
        ));
    }

    #[test]
    fn writes_need_a_credential_and_send_nothing_without_one() {
        let m = mock(|_, _| resp(200, "{}"));
        let g = client(&m, None);
        assert!(matches!(
            g.create_issue("t", "b", &[], None),
            Err(Error::Auth(_))
        ));
        assert!(matches!(g.comment(1, "b"), Err(Error::Auth(_))));
        assert!(matches!(g.set_labels(1, &[]), Err(Error::Auth(_))));
        assert!(matches!(g.close_issue(1), Err(Error::Auth(_))));
        assert!(matches!(
            g.ensure_label("x", "fff", ""),
            Err(Error::Auth(_))
        ));
        assert!(matches!(g.create_milestone("P01"), Err(Error::Auth(_))));
        assert!(matches!(g.close_milestone(1), Err(Error::Auth(_))));
        assert_eq!(g.login(), None);
        assert!(!g.can_write());
        assert!(m.requests().is_empty());
    }

    #[test]
    fn writes_send_the_right_requests() {
        let m = mock(|req, _| match (req.method.as_str(), req.path.as_str()) {
            ("POST", "/repos/o/r/issues") => resp(201, &issue_json(10, &["breaker"]).to_string()),
            ("POST", "/repos/o/r/issues/10/comments") => {
                resp(201, &comment_json(500, "amy", "OWNER").to_string())
            }
            ("PUT", "/repos/o/r/issues/10/labels") => resp(200, "[]"),
            ("PATCH", "/repos/o/r/issues/10") => resp(200, &issue_json(10, &[]).to_string()),
            ("POST", "/repos/o/r/labels") => resp(201, "{}"),
            ("POST", "/repos/o/r/milestones") => resp(201, r#"{"number": 4}"#),
            ("PATCH", "/repos/o/r/milestones/4") => resp(200, "{}"),
            _ => resp(418, "{}"),
        });
        let g = client(&m, cred());
        let labels = vec!["breaker".to_string(), "breaker:task".to_string()];
        let i = g
            .create_issue("[P01-T10] X", "body", &labels, Some(4))
            .unwrap();
        assert_eq!(i.number, 10);
        let c = g.comment(10, "/claim arnav/agent-1").unwrap();
        assert_eq!((c.id, c.issue, c.author.as_str()), (500, 10, "amy"));
        g.set_labels(10, &labels).unwrap();
        g.close_issue(10).unwrap();
        g.ensure_label("breaker:open", "#0e8a16", "Open task")
            .unwrap();
        assert_eq!(g.create_milestone("P01 Auth").unwrap(), 4);
        g.close_milestone(4).unwrap();

        let reqs = m.requests();
        assert_eq!(reqs.len(), 7);
        assert!(reqs
            .iter()
            .all(|r| r.header("content-type") == Some("application/json")));
        assert_eq!(
            reqs[0].json(),
            json!({"title": "[P01-T10] X", "body": "body", "labels": labels, "milestone": 4})
        );
        assert_eq!(reqs[1].json(), json!({"body": "/claim arnav/agent-1"}));
        assert_eq!(reqs[2].json(), json!({"labels": labels}));
        assert_eq!(reqs[3].json(), json!({"state": "closed"}));
        assert_eq!(
            reqs[4].json(),
            json!({"name": "breaker:open", "color": "0e8a16", "description": "Open task"})
        );
        assert_eq!(reqs[5].json(), json!({"title": "P01 Auth"}));
        assert_eq!(reqs[6].json(), json!({"state": "closed"}));
        // No milestone key when none is given.
        let m2 = mock(|_, _| resp(201, &issue_json(1, &[]).to_string()));
        client(&m2, cred())
            .create_issue("t", "b", &[], None)
            .unwrap();
        assert_eq!(m2.requests()[0].json().get("milestone"), None);
    }

    #[test]
    fn ensure_label_tolerates_an_existing_label_only() {
        let m = mock(|req, _| match req.method.as_str() {
            "POST" => resp(
                422,
                r#"{"message":"Validation Failed","errors":[{"code":"already_exists"}]}"#,
            ),
            _ if req.path == "/repos/o/r/labels/breaker%3Aopen" => {
                resp(200, r#"{"name":"breaker:open"}"#)
            }
            _ => resp(404, "{}"),
        });
        let g = client(&m, cred());
        g.ensure_label("breaker:open", "fff", "").unwrap();
        let e = g.ensure_label("bad", "nothex", "").unwrap_err();
        assert!(matches!(e, Error::Http { status: 422, .. }), "{e:?}");
    }

    #[test]
    fn create_milestone_reuses_an_existing_title() {
        let m = mock(|req, _| match req.method.as_str() {
            "POST" => resp(422, r#"{"message":"Validation Failed"}"#),
            _ => resp(
                200,
                r#"[{"number": 2, "title": "P01 Auth"}, {"number": 3, "title": "P02"}]"#,
            ),
        });
        let g = client(&m, cred());
        assert_eq!(g.create_milestone("P01 Auth").unwrap(), 2);
        assert!(matches!(
            g.create_milestone("P09"),
            Err(Error::Http { status: 422, .. })
        ));
    }

    #[test]
    fn login_is_fetched_once_and_cached() {
        let m = mock(|req, _| {
            if req.path == "/user" {
                resp(200, r#"{"login": "arnav"}"#)
            } else {
                resp(404, "{}")
            }
        });
        let g = client(&m, cred());
        assert_eq!(g.login().as_deref(), Some("arnav"));
        assert_eq!(g.login().as_deref(), Some("arnav"));
        assert!(g.can_write());
        assert_eq!(m.requests().len(), 1);
        assert_eq!(
            m.requests()[0].header("authorization").map(str::to_string),
            Some(format!("Bearer {TOKEN}"))
        );
    }

    #[test]
    fn link_header_parsing() {
        assert_eq!(
            next_link(r#"<https://a/x?page=2>; rel="next", <https://a/x?page=9>; rel="last""#),
            Some("https://a/x?page=2".into())
        );
        assert_eq!(
            next_link(r#"<https://a/x?page=9>; rel="last", <https://a/x?page=3>; rel=next"#),
            Some("https://a/x?page=3".into())
        );
        assert_eq!(next_link(r#"<https://a/x?page=1>; rel="prev first""#), None);
        assert_eq!(next_link(""), None);
        assert_eq!(next_link("garbage; rel=\"next\""), None);
        assert_eq!(next_link("<>; rel=\"next\""), None);
        assert_eq!(next_link("<https://a>; rel=\"nextish\""), None);
    }

    #[test]
    fn percent_encoding() {
        assert_eq!(encode("abc-._~09"), "abc-._~09");
        assert_eq!(encode("a:b c/d"), "a%3Ab%20c%2Fd");
        assert_eq!(encode("é"), "%C3%A9");
    }

    #[test]
    fn proxy_comes_from_env_and_respects_no_proxy_and_loopback() {
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |n: &str| {
                vars.iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, v)| v.to_string())
            }
        };
        let api = "https://api.github.com";
        assert!(proxy_for(api, &env(&[])).is_none());
        assert!(proxy_for(api, &env(&[("HTTPS_PROXY", "http://proxy.corp:3128")])).is_some());
        assert!(proxy_for(api, &env(&[("https_proxy", "http://proxy.corp:3128")])).is_some());
        assert!(proxy_for(api, &env(&[("ALL_PROXY", "http://proxy.corp:3128")])).is_some());
        // HTTP_PROXY alone is not used for https (curl's convention).
        assert!(proxy_for(api, &env(&[("HTTP_PROXY", "http://proxy.corp:3128")])).is_none());
        for no in [
            "*",
            "github.com",
            ".github.com",
            "api.github.com",
            "x.org, github.com:443",
        ] {
            let vars: &'static [(&str, &str)] = Box::leak(Box::new([
                ("HTTPS_PROXY", "http://proxy.corp:3128"),
                (
                    "NO_PROXY",
                    Box::leak(no.to_string().into_boxed_str()) as &str,
                ),
            ]));
            assert!(proxy_for(api, &env(vars)).is_none(), "NO_PROXY={no}");
        }
        let p = &[
            ("HTTPS_PROXY", "http://proxy.corp:3128"),
            ("NO_PROXY", "notgithub.com"),
        ];
        assert!(proxy_for(api, &env(p)).is_some());
        for local in [
            "http://127.0.0.1:8080",
            "http://localhost:1/api",
            "http://[::1]:9",
        ] {
            assert!(proxy_for(local, &env(&[("HTTPS_PROXY", "http://proxy.corp:3128")])).is_none());
        }
        for bad in [
            "::not a url::",
            "socks5://p:1080",
            "http://",
            "http://h:99999999",
            "h o",
        ] {
            let vars: &'static [(&str, &str)] = Box::leak(Box::new([(
                "HTTPS_PROXY",
                Box::leak(bad.to_string().into_boxed_str()) as &str,
            )]));
            assert!(proxy_for(api, &env(vars)).is_none(), "{bad}");
        }
        for good in [
            "proxy.corp:3128",
            "http://u:p@proxy.corp:3128/",
            "https://proxy",
        ] {
            assert!(plausible_proxy_url(good), "{good}");
        }
    }
}
