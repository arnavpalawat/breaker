//! A mock of the subset of GitHub's REST API that breaker uses, served on 127.0.0.1 with
//! in-memory state, so the real `forge::github::GitHub` (and the real binary) can run end to
//! end without the network.
//!
//! Supported (paths are relative to the API base; a leading `/api/v3` is accepted too):
//! - `GET /user`
//! - `GET|POST /repos/{o}/{n}/issues` (labels filter, state, per_page/page, `Link`, ETag/304)
//! - `GET|PATCH /repos/{o}/{n}/issues/{num}`
//! - `GET|POST /repos/{o}/{n}/issues/{num}/comments` (paginated, ETag/304)
//! - `GET|PUT|POST /repos/{o}/{n}/issues/{num}/labels`, `DELETE .../labels/{name}`
//! - `GET|POST /repos/{o}/{n}/labels`, `GET|PATCH /repos/{o}/{n}/labels/{name}`
//! - `GET|POST /repos/{o}/{n}/milestones`, `GET|PATCH /repos/{o}/{n}/milestones/{num}`
//!
//! Reads work without a token (a public repo); writes need `Authorization: Bearer <token>`
//! (or `token <token>`) for a registered token, else 401. Comment ids are strictly increasing
//! across the whole server. Faults (status codes, rate limits, dropped connections) can be
//! queued for requests matching a method and path substring.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct MIssue {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub open: bool,
    pub labels: Vec<String>,
    pub milestone: Option<u64>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Pull requests show up in GitHub's issues list; breaker must skip them.
    pub is_pr: bool,
    pub author: String,
}

#[derive(Clone, Debug)]
pub struct MComment {
    pub id: u64,
    pub issue: u64,
    pub author: String,
    pub association: String,
    pub created_at: i64,
    pub body: String,
}

#[derive(Clone, Debug)]
pub struct MMilestone {
    pub number: u64,
    pub title: String,
    pub open: bool,
}

#[derive(Clone, Debug, Default)]
pub struct RepoState {
    pub issues: Vec<MIssue>,
    pub comments: Vec<MComment>,
    pub labels: Vec<(String, String, String)>,
    pub milestones: Vec<MMilestone>,
    next_number: u64,
}

#[derive(Clone, Debug)]
pub struct LoggedRequest {
    pub method: String,
    /// Path including the query string, as sent.
    pub target: String,
    pub authorized: bool,
    /// Raw Authorization header value (tests assert it is never echoed anywhere).
    pub auth_header: Option<String>,
    pub user_agent: Option<String>,
    pub accept: Option<String>,
    pub api_version: Option<String>,
    pub if_none_match: Option<String>,
    pub status: u16,
    pub body: String,
}

#[derive(Clone, Debug)]
pub enum FaultKind {
    /// Reply with this status and JSON message.
    Status(u16),
    /// 403 with `x-ratelimit-remaining: 0` and a reset time.
    RateLimited,
    /// 429 with `retry-after: 1`.
    TooMany,
    /// Close the connection without answering.
    Drop,
}

#[derive(Clone, Debug)]
struct Fault {
    method: Option<String>,
    path_contains: String,
    kind: FaultKind,
    remaining: usize,
}

#[derive(Default)]
struct State {
    repos: HashMap<String, RepoState>,
    /// token → (login, author_association)
    tokens: HashMap<String, (String, String)>,
    requests: Vec<LoggedRequest>,
    faults: VecDeque<Fault>,
    next_comment: u64,
    now: Option<i64>,
    /// (path scope, cap): caps per_page for requests whose path contains the scope.
    page_caps: Vec<(String, usize)>,
}

impl State {
    fn now(&self) -> i64 {
        self.now.unwrap_or_else(breaker::clock::now)
    }
}

pub struct MockGitHub {
    pub addr: std::net::SocketAddr,
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
}

impl Drop for MockGitHub {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
    }
}

impl MockGitHub {
    pub fn start() -> MockGitHub {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock github");
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State {
            next_comment: 5_000,
            ..State::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, sp) = (state.clone(), stop.clone());
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if sp.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let st = st.clone();
                std::thread::spawn(move || {
                    let _ = handle(conn, &st);
                });
            }
        });
        MockGitHub { addr, state, stop }
    }

    /// The value for `BREAKER_API_URL`.
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn add_repo(&self, slug: &str) {
        let mut s = self.state.lock().unwrap();
        s.repos
            .entry(slug.to_string())
            .or_insert_with(|| RepoState {
                next_number: 1,
                ..RepoState::default()
            });
    }

    /// Registers `token` as `login` with the given `author_association` (e.g. "OWNER").
    pub fn add_token(&self, token: &str, login: &str, association: &str) {
        self.state
            .lock()
            .unwrap()
            .tokens
            .insert(token.into(), (login.into(), association.into()));
    }

    /// Fixes the server clock (unix seconds); None = real time.
    pub fn set_now(&self, t: Option<i64>) {
        self.state.lock().unwrap().now = t;
    }

    /// Caps per_page for requests whose path contains `scope` (e.g. a repo slug), so
    /// pagination is exercised with few items. None removes the cap.
    pub fn set_page_cap(&self, scope: &str, cap: Option<usize>) {
        let mut s = self.state.lock().unwrap();
        s.page_caps.retain(|(k, _)| k != scope);
        if let Some(c) = cap {
            s.page_caps.push((scope.to_string(), c));
        }
    }

    /// Fails the next `times` requests whose path contains `path_contains` (and method, if given).
    pub fn fault(&self, method: Option<&str>, path_contains: &str, kind: FaultKind, times: usize) {
        self.state.lock().unwrap().faults.push_back(Fault {
            method: method.map(str::to_string),
            path_contains: path_contains.into(),
            kind,
            remaining: times,
        });
    }

    /// Removes the queued faults whose path filter contains `scope` (e.g. a repo slug).
    /// Scope it: the process-wide mock is shared by tests running in parallel.
    pub fn clear_faults(&self, scope: &str) {
        self.state
            .lock()
            .unwrap()
            .faults
            .retain(|f| !f.path_contains.contains(scope));
    }

    pub fn requests(&self) -> Vec<LoggedRequest> {
        self.state.lock().unwrap().requests.clone()
    }

    pub fn clear_requests(&self) {
        self.state.lock().unwrap().requests.clear();
    }

    pub fn repo(&self, slug: &str) -> RepoState {
        self.state.lock().unwrap().repos[slug].clone()
    }

    pub fn issue(&self, slug: &str, number: u64) -> Option<MIssue> {
        self.repo(slug)
            .issues
            .into_iter()
            .find(|i| i.number == number)
    }

    pub fn comments(&self, slug: &str, issue: u64) -> Vec<MComment> {
        self.repo(slug)
            .comments
            .into_iter()
            .filter(|c| c.issue == issue)
            .collect()
    }

    /// Creates an issue directly (as `author`), bypassing auth.
    pub fn seed_issue(&self, slug: &str, title: &str, body: &str, labels: &[&str]) -> u64 {
        let mut s = self.state.lock().unwrap();
        let now = s.now();
        let r = s.repos.get_mut(slug).expect("add_repo first");
        let n = r.next_number;
        r.next_number += 1;
        r.issues.push(MIssue {
            number: n,
            title: title.into(),
            body: body.into(),
            open: true,
            labels: labels.iter().map(|l| l.to_string()).collect(),
            milestone: None,
            created_at: now,
            updated_at: now,
            is_pr: false,
            author: "seed".into(),
        });
        n
    }

    /// Adds a pull request (which GitHub lists among issues).
    pub fn seed_pull_request(&self, slug: &str, title: &str, labels: &[&str]) -> u64 {
        let n = self.seed_issue(slug, title, "", labels);
        let mut s = self.state.lock().unwrap();
        let r = s.repos.get_mut(slug).unwrap();
        r.issues.iter_mut().find(|i| i.number == n).unwrap().is_pr = true;
        n
    }

    /// Posts a comment as any account (e.g. an outsider with association "NONE").
    pub fn comment_as(
        &self,
        slug: &str,
        issue: u64,
        login: &str,
        association: &str,
        at: Option<i64>,
        body: &str,
    ) -> u64 {
        let mut s = self.state.lock().unwrap();
        let t = at.unwrap_or_else(|| s.now());
        let id = s.next_comment;
        s.next_comment += 1;
        let r = s.repos.get_mut(slug).expect("add_repo first");
        r.comments.push(MComment {
            id,
            issue,
            author: login.into(),
            association: association.into(),
            created_at: t,
            body: body.into(),
        });
        id
    }
}

// MARK: HTTP plumbing

struct Request {
    method: String,
    target: String,
    path: String,
    query: HashMap<String, String>,
    headers: HashMap<String, String>,
    body: String,
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Response {
    fn json(status: u16, v: Value) -> Response {
        Response {
            status,
            headers: vec![],
            body: v.to_string(),
        }
    }
    fn message(status: u16, m: &str) -> Response {
        Response::json(status, json!({ "message": m }))
    }
}

fn read_request(stream: &mut TcpStream) -> Option<Request> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut r = BufReader::new(stream.try_clone().ok()?);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut parts = line.split_whitespace();
    let method = parts.next()?.to_string();
    let target = parts.next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).ok()? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).ok()?;
    let (path, q) = target.split_once('?').unwrap_or((&target, ""));
    let path = path.strip_prefix("/api/v3").unwrap_or(path).to_string();
    let query = q
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (pct_decode(k), pct_decode(v))
        })
        .collect();
    Some(Request {
        method,
        target: target.clone(),
        path,
        query,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        304 => "Not Modified",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        422 => "Unprocessable Entity",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

fn handle(mut stream: TcpStream, st: &Mutex<State>) -> std::io::Result<()> {
    let Some(req) = read_request(&mut stream) else {
        return Ok(());
    };
    let auth_header = req.headers.get("authorization").cloned();
    let token = auth_header.as_deref().and_then(|h| {
        h.strip_prefix("Bearer ")
            .or_else(|| h.strip_prefix("bearer "))
            .or_else(|| h.strip_prefix("token "))
            .map(|t| t.trim().to_string())
    });

    let mut s = st.lock().unwrap();
    let user = token.as_ref().and_then(|t| s.tokens.get(t).cloned());

    // Faults first.
    let mut fault = None;
    if let Some(f) = s.faults.iter_mut().find(|f| {
        f.remaining > 0
            && req.path.contains(&f.path_contains)
            && f.method.as_deref().is_none_or(|m| m == req.method)
    }) {
        f.remaining -= 1;
        fault = Some(f.kind.clone());
    }
    s.faults.retain(|f| f.remaining > 0);

    let mut resp = match fault {
        Some(FaultKind::Drop) => {
            log(&mut s, &req, auth_header.clone(), user.is_some(), 0);
            drop(s);
            let _ = stream.shutdown(std::net::Shutdown::Both);
            return Ok(());
        }
        Some(FaultKind::Status(code)) => Response::message(code, "simulated failure"),
        Some(FaultKind::RateLimited) => {
            let reset = s.now() + 60;
            let mut r = Response::message(403, "API rate limit exceeded");
            r.headers.push(("x-ratelimit-remaining".into(), "0".into()));
            r.headers
                .push(("x-ratelimit-reset".into(), reset.to_string()));
            r
        }
        Some(FaultKind::TooMany) => {
            let mut r = Response::message(429, "secondary rate limit");
            r.headers.push(("retry-after".into(), "1".into()));
            r
        }
        None => {
            if token.is_some() && user.is_none() {
                Response::message(401, "Bad credentials")
            } else {
                route(&mut s, &req, user.as_ref())
            }
        }
    };

    // ETag / conditional GET.
    if req.method == "GET" && resp.status == 200 {
        let tag = format!("W/\"{:016x}\"", fnv(&resp.body));
        if req.headers.get("if-none-match") == Some(&tag) {
            resp = Response {
                status: 304,
                headers: vec![],
                body: String::new(),
            };
        }
        resp.headers.push(("ETag".into(), tag));
    }
    log(&mut s, &req, auth_header, user.is_some(), resp.status);
    drop(s);

    let mut out = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nx-ratelimit-limit: 5000\r\n",
        resp.status,
        reason(resp.status),
        resp.body.len()
    );
    for (k, v) in &resp.headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(&resp.body);
    stream.write_all(out.as_bytes())?;
    stream.flush()
}

fn log(s: &mut State, req: &Request, auth: Option<String>, authorized: bool, status: u16) {
    s.requests.push(LoggedRequest {
        method: req.method.clone(),
        target: req.target.clone(),
        authorized,
        auth_header: auth,
        user_agent: req.headers.get("user-agent").cloned(),
        accept: req.headers.get("accept").cloned(),
        api_version: req.headers.get("x-github-api-version").cloned(),
        if_none_match: req.headers.get("if-none-match").cloned(),
        status,
        body: req.body.clone(),
    });
}

fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

// MARK: Routing

fn issue_json(base: &str, i: &MIssue, r: &RepoState) -> Value {
    let ms = i
        .milestone
        .and_then(|m| r.milestones.iter().find(|x| x.number == m));
    let mut v = json!({
        "id": 900_000 + i.number,
        "number": i.number,
        "title": i.title,
        "body": i.body,
        "state": if i.open { "open" } else { "closed" },
        "labels": i.labels.iter().map(|l| json!({"name": l, "color": "ededed"})).collect::<Vec<_>>(),
        "milestone": ms.map(|m| json!({"number": m.number, "title": m.title, "state": if m.open {"open"} else {"closed"}})),
        "created_at": breaker::clock::format_rfc3339(i.created_at),
        "updated_at": breaker::clock::format_rfc3339(i.updated_at),
        "html_url": format!("{base}/issues/{}", i.number),
        "user": {"login": i.author},
        "comments": r.comments.iter().filter(|c| c.issue == i.number).count(),
    });
    if i.is_pr {
        v["pull_request"] = json!({"url": format!("{base}/pulls/{}", i.number)});
    }
    v
}

fn comment_json(c: &MComment) -> Value {
    json!({
        "id": c.id,
        "body": c.body,
        "user": {"login": c.author, "type": "User"},
        "author_association": c.association,
        "created_at": breaker::clock::format_rfc3339(c.created_at),
        "updated_at": breaker::clock::format_rfc3339(c.created_at),
        "html_url": format!("https://github.invalid/c/{}", c.id),
    })
}

fn paginate(cap: Option<usize>, req: &Request, items: Vec<Value>) -> Response {
    let mut per: usize = req
        .query
        .get("per_page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(30)
        .clamp(1, 100);
    if let Some(cap) = cap {
        per = per.min(cap);
    }
    let page: usize = req
        .query
        .get("page")
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
        .max(1);
    let total_pages = items.len().div_ceil(per).max(1);
    let slice: Vec<Value> = items.into_iter().skip((page - 1) * per).take(per).collect();
    let mut r = Response::json(200, Value::Array(slice));
    let host = req.headers.get("host").cloned().unwrap_or_default();
    let mk = |p: usize| {
        let mut q: Vec<String> = req
            .query
            .iter()
            .filter(|(k, _)| k.as_str() != "page")
            .map(|(k, v)| format!("{k}={}", v.replace(':', "%3A").replace(',', "%2C")))
            .collect();
        q.sort();
        q.push(format!("page={p}"));
        format!("<http://{host}{}?{}>", req.path, q.join("&"))
    };
    let mut links = vec![];
    if page < total_pages {
        links.push(format!("{}; rel=\"next\"", mk(page + 1)));
        links.push(format!("{}; rel=\"last\"", mk(total_pages)));
    }
    if page > 1 {
        links.push(format!("{}; rel=\"prev\"", mk(page - 1)));
        links.push(format!("{}; rel=\"first\"", mk(1)));
    }
    if !links.is_empty() {
        r.headers.push(("Link".into(), links.join(", ")));
    }
    r
}

fn body_json(req: &Request) -> Option<Value> {
    serde_json::from_str(&req.body).ok()
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    x.as_str()
                        .map(str::to_string)
                        .or_else(|| x.get("name").and_then(|n| n.as_str()).map(str::to_string))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn route(s: &mut State, req: &Request, user: Option<&(String, String)>) -> Response {
    let segs: Vec<String> = req
        .path
        .trim_matches('/')
        .split('/')
        .map(pct_decode)
        .collect();
    let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let m = req.method.as_str();
    let write = m != "GET";
    if write && user.is_none() {
        return Response::message(401, "Requires authentication");
    }
    if segs == ["user"] {
        return match user {
            Some((login, _)) => {
                Response::json(200, json!({"login": login, "id": 1, "type": "User"}))
            }
            None => Response::message(401, "Requires authentication"),
        };
    }
    if segs.len() < 3 || segs[0] != "repos" {
        return Response::message(404, "Not Found");
    }
    let slug = format!("{}/{}", segs[1], segs[2]);
    let now = s.now();
    let next_comment = s.next_comment;
    let cap = s
        .page_caps
        .iter()
        .find(|(k, _)| req.path.contains(k.as_str()))
        .map(|(_, c)| *c);
    let Some(r) = s.repos.get_mut(&slug) else {
        return Response::message(404, "Not Found");
    };
    let base = format!("https://github.com/{slug}");
    let rest = &segs[3..];
    let mut used_comment = false;
    let resp = match (m, rest) {
        ("GET", ["issues"]) => {
            let state = req.query.get("state").map(String::as_str).unwrap_or("open");
            let want: Vec<&str> = req
                .query
                .get("labels")
                .map(|l| l.split(',').filter(|x| !x.is_empty()).collect())
                .unwrap_or_default();
            let mut items: Vec<&MIssue> = r
                .issues
                .iter()
                .filter(|i| match state {
                    "all" => true,
                    "closed" => !i.open,
                    _ => i.open,
                })
                .filter(|i| want.iter().all(|w| i.labels.iter().any(|l| l == w)))
                .collect();
            // GitHub's default sort is newest first; breaker must not rely on order.
            let asc = req.query.get("direction").map(String::as_str) == Some("asc");
            items.sort_by_key(|i| i.number);
            if !asc {
                items.reverse();
            }
            let v = items.iter().map(|i| issue_json(&base, i, r)).collect();
            paginate(cap, req, v)
        }
        ("POST", ["issues"]) => {
            let Some(b) = body_json(req) else {
                return Response::message(400, "Problems parsing JSON");
            };
            let Some(title) = b.get("title").and_then(|t| t.as_str()) else {
                return Response::message(422, "title is required");
            };
            let milestone = b.get("milestone").and_then(|m| m.as_u64());
            if let Some(ms) = milestone {
                if !r.milestones.iter().any(|x| x.number == ms) {
                    return Response::message(422, "milestone not found");
                }
            }
            let labels = str_list(b.get("labels").unwrap_or(&Value::Null));
            for l in &labels {
                if !r.labels.iter().any(|x| &x.0 == l) {
                    r.labels.push((l.clone(), "ededed".into(), String::new()));
                }
            }
            let n = r.next_number;
            r.next_number += 1;
            let i = MIssue {
                number: n,
                title: title.into(),
                body: b.get("body").and_then(|x| x.as_str()).unwrap_or("").into(),
                open: true,
                labels,
                milestone,
                created_at: now,
                updated_at: now,
                is_pr: false,
                author: user.unwrap().0.clone(),
            };
            r.issues.push(i.clone());
            Response::json(201, issue_json(&base, &i, r))
        }
        (_, ["issues", num, tail @ ..]) => {
            let Ok(num) = num.parse::<u64>() else {
                return Response::message(404, "Not Found");
            };
            let Some(idx) = r.issues.iter().position(|i| i.number == num) else {
                return Response::message(404, "Not Found");
            };
            match (m, tail) {
                ("GET", []) => Response::json(200, issue_json(&base, &r.issues[idx], r)),
                ("PATCH", []) => {
                    let Some(b) = body_json(req) else {
                        return Response::message(400, "Problems parsing JSON");
                    };
                    let i = &mut r.issues[idx];
                    if let Some(st) = b.get("state").and_then(|x| x.as_str()) {
                        i.open = st != "closed";
                    }
                    if let Some(t) = b.get("title").and_then(|x| x.as_str()) {
                        i.title = t.into();
                    }
                    if let Some(t) = b.get("body").and_then(|x| x.as_str()) {
                        i.body = t.into();
                    }
                    if let Some(l) = b.get("labels") {
                        i.labels = str_list(l);
                    }
                    if let Some(ms) = b.get("milestone") {
                        i.milestone = ms.as_u64();
                    }
                    i.updated_at = now;
                    let i = r.issues[idx].clone();
                    Response::json(200, issue_json(&base, &i, r))
                }
                ("GET", ["comments"]) => {
                    let mut cs: Vec<&MComment> =
                        r.comments.iter().filter(|c| c.issue == num).collect();
                    cs.sort_by_key(|c| c.id);
                    let v = cs.into_iter().map(comment_json).collect();
                    paginate(cap, req, v)
                }
                ("POST", ["comments"]) => {
                    let Some(body) = body_json(req)
                        .and_then(|b| b.get("body").and_then(|x| x.as_str()).map(str::to_string))
                    else {
                        return Response::message(422, "body is required");
                    };
                    let (login, assoc) = user.unwrap().clone();
                    let c = MComment {
                        id: next_comment,
                        issue: num,
                        author: login,
                        association: assoc,
                        created_at: now,
                        body,
                    };
                    used_comment = true;
                    r.comments.push(c.clone());
                    r.issues[idx].updated_at = now;
                    Response::json(201, comment_json(&c))
                }
                ("GET", ["labels"]) => Response::json(
                    200,
                    json!(r.issues[idx]
                        .labels
                        .iter()
                        .map(|l| json!({"name": l}))
                        .collect::<Vec<_>>()),
                ),
                ("PUT", ["labels"]) | ("POST", ["labels"]) => {
                    let Some(b) = body_json(req) else {
                        return Response::message(400, "Problems parsing JSON");
                    };
                    let list = if b.is_array() {
                        str_list(&b)
                    } else {
                        str_list(b.get("labels").unwrap_or(&Value::Null))
                    };
                    for l in &list {
                        if !r.labels.iter().any(|x| &x.0 == l) {
                            r.labels.push((l.clone(), "ededed".into(), String::new()));
                        }
                    }
                    let i = &mut r.issues[idx];
                    if m == "PUT" {
                        i.labels = list;
                    } else {
                        for l in list {
                            if !i.labels.contains(&l) {
                                i.labels.push(l);
                            }
                        }
                    }
                    i.updated_at = now;
                    Response::json(
                        200,
                        json!(i.labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>()),
                    )
                }
                ("DELETE", ["labels", name]) => {
                    let i = &mut r.issues[idx];
                    let before = i.labels.len();
                    i.labels.retain(|l| l != name);
                    if i.labels.len() == before {
                        Response::message(404, "Label does not exist")
                    } else {
                        Response::json(200, json!([]))
                    }
                }
                _ => Response::message(404, "Not Found"),
            }
        }
        ("GET", ["labels"]) => Response::json(
            200,
            json!(r
                .labels
                .iter()
                .map(|l| json!({"name": l.0, "color": l.1, "description": l.2}))
                .collect::<Vec<_>>()),
        ),
        ("GET", ["labels", name]) => match r.labels.iter().find(|l| &l.0 == name) {
            Some(l) => Response::json(200, json!({"name": l.0, "color": l.1, "description": l.2})),
            None => Response::message(404, "Not Found"),
        },
        ("POST", ["labels"]) => {
            let Some(b) = body_json(req) else {
                return Response::message(400, "Problems parsing JSON");
            };
            let name = b.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                return Response::message(422, "name is required");
            }
            if r.labels.iter().any(|l| l.0 == name) {
                return Response::json(
                    422,
                    json!({"message": "Validation Failed", "errors": [{"resource": "Label", "code": "already_exists", "field": "name"}]}),
                );
            }
            let color = b.get("color").and_then(|x| x.as_str()).unwrap_or("ededed");
            let desc = b.get("description").and_then(|x| x.as_str()).unwrap_or("");
            r.labels.push((name.clone(), color.into(), desc.into()));
            Response::json(201, json!({"name": name, "color": color, "description": desc}))
        }
        ("PATCH", ["labels", name]) => match r.labels.iter().position(|l| &l.0 == name) {
            Some(_) => Response::json(200, json!({"name": name})),
            None => Response::message(404, "Not Found"),
        },
        ("GET", ["milestones"]) => Response::json(
            200,
            json!(r
                .milestones
                .iter()
                .map(|x| json!({"number": x.number, "title": x.title, "state": if x.open {"open"} else {"closed"}}))
                .collect::<Vec<_>>()),
        ),
        ("POST", ["milestones"]) => {
            let Some(title) = body_json(req)
                .and_then(|b| b.get("title").and_then(|x| x.as_str()).map(str::to_string))
            else {
                return Response::message(422, "title is required");
            };
            if r.milestones.iter().any(|x| x.title == title) {
                return Response::message(422, "Validation Failed: already_exists");
            }
            let n = r.milestones.len() as u64 + 1;
            r.milestones.push(MMilestone {
                number: n,
                title: title.clone(),
                open: true,
            });
            Response::json(201, json!({"number": n, "title": title, "state": "open"}))
        }
        (_, ["milestones", num]) => {
            let Some(x) = num
                .parse::<u64>()
                .ok()
                .and_then(|n| r.milestones.iter_mut().find(|x| x.number == n))
            else {
                return Response::message(404, "Not Found");
            };
            if m == "PATCH" {
                if let Some(st) = body_json(req)
                    .and_then(|b| b.get("state").and_then(|v| v.as_str()).map(str::to_string))
                {
                    x.open = st != "closed";
                }
            }
            Response::json(
                200,
                json!({"number": x.number, "title": x.title, "state": if x.open {"open"} else {"closed"}}),
            )
        }
        _ => Response::message(404, "Not Found"),
    };
    if used_comment {
        s.next_comment += 1;
    }
    resp
}
