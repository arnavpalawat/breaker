//! Shared helpers for breaker's integration tests. See docs/TESTING.md.
//!
//! - [`init`]: isolates the test process (HOME, XDG dirs, git config, claim settle time).
//! - [`World`]: a bare `origin` reachable as `git@github.com:<owner>/<name>.git` through a
//!   fake `ssh` (so `RepoSlug` parsing and real `git fetch/push` both work offline), plus clones.
//! - [`SharedForge`]: one `FakeForge` (or any forge) shared by many `Ctx`s through `Arc`.
//! - [`Bin`]: runs the built `breaker` binary with a sandboxed environment.
//! - [`mock_github::MockGitHub`]: an in-memory GitHub REST server on 127.0.0.1.
//! - Plan helpers that drive the workflow API: [`plan_phase`], [`finish_task`].
#![allow(dead_code)]

pub mod mock_github;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Once, OnceLock};

use breaker::config::Config;
use breaker::error::Result;
use breaker::forge::{FakeForge, Forge};
use breaker::git::Git;
use breaker::model::{AgentId, Comment, Issue, PhaseId, TaskId};
use breaker::store::Store;
use breaker::workflow::{Claimed, Ctx};

#[allow(unused_imports)]
pub use mock_github::{FaultKind, MockGitHub};

// MARK: Process isolation

static INIT: Once = Once::new();
static HOME: OnceLock<PathBuf> = OnceLock::new();

/// Call first in every test. Points HOME/XDG at a private temp dir, makes git ignore the
/// user's global and system config (no keychain helpers, no signing, no global hooks),
/// removes any GitHub token from the environment, and sets the claim settle time to 0.
pub fn init() {
    INIT.call_once(|| {
        let home = std::env::temp_dir().join(format!("breaker-test-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join(".gitconfig"), "").unwrap();
        for (k, v) in [
            ("HOME", home.clone()),
            ("XDG_CONFIG_HOME", home.join(".config")),
            ("XDG_CACHE_HOME", home.join(".cache")),
            ("XDG_DATA_HOME", home.join(".local/share")),
            ("GH_CONFIG_DIR", home.join(".config/gh")),
            ("GIT_CONFIG_GLOBAL", home.join(".gitconfig")),
        ] {
            std::env::set_var(k, v);
        }
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("BREAKER_CLAIM_SETTLE_MS", "0");
        std::env::set_var("USER", "tester");
        for k in [
            "BREAKER_TOKEN",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "BREAKER_NOW",
            "CLAUDE_PROJECT_DIR",
            "BREAKER_AGENT",
        ] {
            std::env::remove_var(k);
        }
        // Nothing in-process may reach the real GitHub: the API points at this process's
        // mock server (set here, once, so no test mutates the environment later).
        let mock = MockGitHub::start();
        std::env::set_var("BREAKER_API_URL", mock.url());
        let _ = MOCK.set(mock);
        HOME.set(home).unwrap();
    });
}

static MOCK: OnceLock<MockGitHub> = OnceLock::new();

pub fn test_home() -> PathBuf {
    init();
    HOME.get().unwrap().clone()
}

/// One process-wide mock GitHub. `BREAKER_API_URL` is process-global, so in-process tests
/// that use the real `GitHub` forge share this server and isolate themselves by repo slug.
pub fn global_mock() -> &'static MockGitHub {
    init();
    MOCK.get().unwrap()
}

/// A fresh, unique `owner/name` for this process.
pub fn unique_slug() -> (String, String) {
    static N: AtomicU32 = AtomicU32::new(0);
    (
        "acme".into(),
        format!(
            "proj-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ),
    )
}

// MARK: git

/// Runs git with a fixed identity; panics with stderr on failure. Returns trimmed stdout.
pub fn git(cwd: &Path, args: &[&str]) -> String {
    let o = git_raw(cwd, args);
    assert!(
        o.0 == 0,
        "git {args:?} in {}: {}{}",
        cwd.display(),
        o.1,
        o.2
    );
    o.1.trim_end().to_string()
}

/// (status, stdout, stderr) without asserting.
pub fn git_raw(cwd: &Path, args: &[&str]) -> (i32, String, String) {
    init();
    let o = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .output()
        .expect("run git");
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

pub fn write(path: &Path, text: &str) {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(path, text).unwrap();
}

pub fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// Every file under `root` (relative paths, sorted), skipping `.git`.
pub fn tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.file_name().is_some_and(|n| n == ".git") {
                continue;
            }
            if p.is_dir() {
                walk(root, &p, out);
            } else {
                let rel = p
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                out.insert(rel, std::fs::read(&p).unwrap_or_default());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

pub fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap().flatten() {
        let p = e.path();
        let to = dst.join(e.file_name());
        if p.is_dir() {
            copy_dir(&p, &to);
        } else {
            std::fs::copy(&p, &to).unwrap();
        }
    }
}

// MARK: World: origin + clones

pub struct World {
    pub tmp: tempfile::TempDir,
    pub owner: String,
    pub name: String,
    /// The bare repository behind `git@github.com:<owner>/<name>.git`.
    pub origin: PathBuf,
    /// Fake `ssh` that serves `origin` locally.
    pub ssh: PathBuf,
}

impl World {
    /// A bare origin with one commit on `main` (README.md and a `.gitignore` for worktrees).
    pub fn new() -> World {
        let (o, n) = unique_slug();
        World::with_slug(&o, &n)
    }

    pub fn with_slug(owner: &str, name: &str) -> World {
        init();
        let tmp = tempfile::tempdir().unwrap();
        let remote = tmp.path().join("remote");
        let origin = remote.join(owner).join(format!("{name}.git"));
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "main"]);
        let ssh = tmp.path().join("fake-ssh");
        write(
            &ssh,
            &format!(
                "#!/bin/sh\n# git calls: <ssh> [user@]host '<git-upload-pack|git-receive-pack> '\\''path'\\'''\nfor a; do cmd=$a; done\ncd '{}' || exit 128\nexec sh -c \"$cmd\"\n",
                shell_path(&remote)
            ),
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let w = World {
            tmp,
            owner: owner.into(),
            name: name.into(),
            origin,
            ssh,
        };
        let seed = w.tmp.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "main"]);
        write(&seed.join("README.md"), "# demo\n");
        write(&seed.join(".gitignore"), "/.claude/worktrees/\n");
        write(&seed.join("src/lib.rs"), "pub fn demo() {}\n");
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "Seed"]);
        git(&seed, &["remote", "add", "origin", &w.remote_url()]);
        w.configure(&seed);
        git(&seed, &["push", "-q", "origin", "main"]);
        w
    }

    pub fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    pub fn remote_url(&self) -> String {
        format!("git@github.com:{}/{}.git", self.owner, self.name)
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    /// `core.sshCommand` for the fake ssh. Git runs it through a shell (Git for Windows' `sh`
    /// there), so the path is quoted, uses forward slashes, and the script is run with `sh`.
    fn ssh_command(&self) -> String {
        format!("sh '{}'", shell_path(&self.ssh))
    }

    fn configure(&self, dir: &Path) {
        git(dir, &["config", "core.sshCommand", &self.ssh_command()]);
        git(dir, &["config", "ssh.variant", "simple"]);
    }

    /// Clones origin into `<tmp>/<name>` with identity `<name>`; returns its path.
    pub fn clone(&self, name: &str) -> PathBuf {
        let dst = self.path(name);
        git(
            self.tmp.path(),
            &[
                "clone",
                "-q",
                "-c",
                &format!("core.sshCommand={}", self.ssh_command()),
                "-c",
                "ssh.variant=simple",
                &self.remote_url(),
                dst.to_str().unwrap(),
            ],
        );
        git(&dst, &["config", "user.name", name]);
        git(
            &dst,
            &["config", "user.email", &format!("{name}@example.invalid")],
        );
        git(&dst, &["config", "commit.gpgsign", "false"]);
        dst
    }

    /// Runs git inside the bare origin.
    pub fn origin_git(&self, args: &[&str]) -> String {
        git(&self.origin, args)
    }

    pub fn origin_has_branch(&self, branch: &str) -> bool {
        git_raw(
            &self.origin,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .0 == 0
    }

    /// Subjects on `branch` in origin, newest first (first-parent).
    pub fn subjects(&self, branch: &str) -> Vec<String> {
        self.origin_git(&["log", "--first-parent", "--format=%s", branch])
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub fn branches(&self) -> Vec<String> {
        self.origin_git(&["for-each-ref", "--format=%(refname:short)", "refs/heads"])
            .lines()
            .map(str::to_string)
            .collect()
    }
}

impl Default for World {
    fn default() -> Self {
        World::new()
    }
}

// MARK: Forge sharing

/// A forge shared by many contexts (two clones, many agents, one GitHub).
#[derive(Clone)]
pub struct SharedForge(pub Arc<dyn Forge>);

impl SharedForge {
    pub fn fake(login: &str) -> (SharedForge, Arc<FakeForge>) {
        let f = Arc::new(FakeForge::new(login));
        (SharedForge(f.clone()), f)
    }
}

impl Forge for SharedForge {
    fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
        self.0.list_issues(label)
    }
    fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
        self.0.list_comments(issue)
    }
    fn get_issue(&self, issue: u64) -> Result<Issue> {
        self.0.get_issue(issue)
    }
    fn create_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[String],
        milestone: Option<u64>,
    ) -> Result<Issue> {
        self.0.create_issue(title, body, labels, milestone)
    }
    fn comment(&self, issue: u64, body: &str) -> Result<Comment> {
        self.0.comment(issue, body)
    }
    fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()> {
        self.0.set_labels(issue, labels)
    }
    fn close_issue(&self, issue: u64) -> Result<()> {
        self.0.close_issue(issue)
    }
    fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<()> {
        self.0.ensure_label(name, color, description)
    }
    fn create_milestone(&self, title: &str) -> Result<u64> {
        self.0.create_milestone(title)
    }
    fn close_milestone(&self, number: u64) -> Result<()> {
        self.0.close_milestone(number)
    }
    fn login(&self) -> Option<String> {
        self.0.login()
    }
    fn can_write(&self) -> bool {
        self.0.can_write()
    }
}

/// A Forge that counts calls and can fail reads (FakeForge only fails writes).
pub struct FlakyForge {
    pub inner: Arc<dyn Forge>,
    pub fail_reads: std::sync::atomic::AtomicBool,
    pub calls: AtomicU32,
}

impl FlakyForge {
    pub fn new(inner: Arc<dyn Forge>) -> FlakyForge {
        FlakyForge {
            inner,
            fail_reads: false.into(),
            calls: AtomicU32::new(0),
        }
    }
    fn read_guard(&self) -> Result<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_reads.load(Ordering::SeqCst) {
            return Err(breaker::error::Error::Network(
                "simulated: connection reset".into(),
            ));
        }
        Ok(())
    }
}

impl Forge for FlakyForge {
    fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
        self.read_guard()?;
        self.inner.list_issues(label)
    }
    fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
        self.read_guard()?;
        self.inner.list_comments(issue)
    }
    fn get_issue(&self, issue: u64) -> Result<Issue> {
        self.read_guard()?;
        self.inner.get_issue(issue)
    }
    fn create_issue(
        &self,
        title: &str,
        body: &str,
        labels: &[String],
        milestone: Option<u64>,
    ) -> Result<Issue> {
        self.inner.create_issue(title, body, labels, milestone)
    }
    fn comment(&self, issue: u64, body: &str) -> Result<Comment> {
        self.inner.comment(issue, body)
    }
    fn set_labels(&self, issue: u64, labels: &[String]) -> Result<()> {
        self.inner.set_labels(issue, labels)
    }
    fn close_issue(&self, issue: u64) -> Result<()> {
        self.inner.close_issue(issue)
    }
    fn ensure_label(&self, name: &str, color: &str, description: &str) -> Result<()> {
        self.inner.ensure_label(name, color, description)
    }
    fn create_milestone(&self, title: &str) -> Result<u64> {
        self.inner.create_milestone(title)
    }
    fn close_milestone(&self, number: u64) -> Result<()> {
        self.inner.close_milestone(number)
    }
    fn login(&self) -> Option<String> {
        self.inner.login()
    }
}

// MARK: Contexts

pub fn agent(s: &str) -> AgentId {
    s.parse().unwrap()
}

pub fn task(s: &str) -> TaskId {
    s.parse().unwrap()
}

pub fn phase(n: u8) -> PhaseId {
    PhaseId(n)
}

pub fn open_store(dir: &Path) -> Store {
    let common = Git::new(dir).common_dir().expect("git common dir");
    Store::open(&common).expect("open store")
}

/// A context for `agent` working in `cwd` (the primary checkout or one of its task worktrees).
pub fn ctx_at(
    cwd: &Path,
    repo_root: &Path,
    agent_id: &str,
    forge: Arc<dyn Forge>,
    cfg: &Config,
) -> Ctx {
    Ctx {
        repo_root: repo_root.to_path_buf(),
        git: Git::new(cwd),
        forge: Box::new(SharedForge(forge)),
        store: open_store(repo_root),
        config: cfg.clone(),
        agent: agent(agent_id),
    }
}

pub fn ctx(repo_root: &Path, agent_id: &str, forge: Arc<dyn Forge>, cfg: &Config) -> Ctx {
    ctx_at(repo_root, repo_root, agent_id, forge, cfg)
}

/// A context rooted in a claimed task's worktree.
pub fn ctx_in(
    claimed: &Claimed,
    repo_root: &Path,
    agent_id: &str,
    forge: Arc<dyn Forge>,
    cfg: &Config,
) -> Ctx {
    ctx_at(&claimed.worktree, repo_root, agent_id, forge, cfg)
}

// MARK: Plans

#[derive(Clone, Debug)]
pub struct TaskSpec {
    pub title: String,
    pub areas: Vec<String>,
    pub depends_on: Vec<TaskId>,
}

impl TaskSpec {
    pub fn new(title: &str, areas: &[&str]) -> TaskSpec {
        TaskSpec {
            title: title.into(),
            areas: areas.iter().map(|a| a.to_string()).collect(),
            depends_on: vec![],
        }
    }
    pub fn after(mut self, deps: &[&str]) -> TaskSpec {
        self.depends_on = deps.iter().map(|d| task(d)).collect();
        self
    }
}

pub struct Planned {
    pub phase: PhaseId,
    pub tasks: Vec<TaskId>,
    pub issues: Vec<u64>,
}

/// Creates a phase and its tasks with complete, lint-clean task files, then publishes it.
pub fn plan_phase(lead: &Ctx, title: &str, specs: &[TaskSpec]) -> Planned {
    let ph = breaker::workflow::phase_new(lead, title).expect("phase new");
    let mut ids = vec![];
    for s in specs {
        ids.push(breaker::workflow::task_new(lead, ph, &s.title).expect("task new"));
    }
    fill_plan(&lead.repo_root, ph, title, specs);
    let issues = breaker::workflow::plan_publish(lead, ph).expect("plan publish");
    Planned {
        phase: ph,
        tasks: ids,
        issues,
    }
}

/// Fills the freshly created phase and task files (in task-number order, matching `specs`)
/// with complete, lint-clean content, as a planner would before `plan publish`.
pub fn fill_plan(repo_root: &Path, ph: PhaseId, title: &str, specs: &[TaskSpec]) {
    let phases = breaker::plan::load(repo_root).expect("plan load");
    let mut p = phases
        .into_iter()
        .find(|p| p.doc.id == ph)
        .expect("phase files");
    assert_eq!(p.tasks.len(), specs.len(), "one task file per spec");
    for (t, s) in p.tasks.iter_mut().zip(specs) {
        t.goal = format!("Implement {}.", s.title.to_lowercase());
        t.context = "Read src/lib.rs. Keep the public API stable.".into();
        t.acceptance = vec![format!(
            "`cargo test` passes and {} works",
            s.title.to_lowercase()
        )];
        t.areas = s.areas.clone();
        t.depends_on = s.depends_on.clone();
        t.size = breaker::plan::Size::S;
        breaker::plan::save_task(t).expect("save task");
    }
    p.doc.goal = format!("Deliver {}.", title.to_lowercase());
    p.doc.scope = "Everything the tasks below name.".into();
    p.doc.exit_criteria = vec!["`cargo test` passes".into()];
    breaker::plan::save_phase(&p).expect("save phase");
}

/// Simulates an agent's work in its worktree: writes `files`, commits them in two commits
/// (so `ready` has something to squash), and fills in the task file's Outcome.
pub fn do_work(claimed: &Claimed, files: &[(&str, &str)], outcome: &str) {
    let wt = &claimed.worktree;
    for (i, (p, text)) in files.iter().enumerate() {
        write(&wt.join(p), text);
        git(wt, &["add", "-A"]);
        git(wt, &["commit", "-q", "-m", &format!("wip {i}")]);
    }
    let phases = breaker::plan::load(wt).expect("plan load in worktree");
    let mut t = breaker::plan::find_task(&phases, claimed.task)
        .expect("task file in worktree")
        .clone();
    t.outcome = outcome.into();
    breaker::plan::save_task(&t).expect("save outcome");
    git(wt, &["add", "-A"]);
    git(wt, &["commit", "-q", "-m", "wip outcome"]);
}

/// Labels of a FakeForge issue.
pub fn labels_of(forge: &dyn Forge, issue: u64) -> Vec<String> {
    forge.get_issue(issue).expect("issue").labels
}

// MARK: Binary runner

#[derive(Debug, Clone)]
pub struct Out {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Out {
    pub fn ok(&self) -> &Self {
        assert_eq!(self.code, 0, "expected success\n{self}");
        self
    }
}

impl std::fmt::Display for Out {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exit {}\n--- stdout\n{}\n--- stderr\n{}",
            self.code, self.stdout, self.stderr
        )
    }
}

/// Runs the real `breaker` binary with a scrubbed environment: a private HOME and XDG dirs,
/// no system/global git config, PATH limited to git and the base system (no `gh`), no token
/// unless set, and the API pointed at a closed local port unless set.
pub struct Bin {
    pub home: tempfile::TempDir,
    pub vars: BTreeMap<String, String>,
}

impl Default for Bin {
    fn default() -> Self {
        Bin::new()
    }
}

pub fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_breaker"))
}

/// `p` as a POSIX shell (including Git for Windows' `sh`) can use it: forward slashes.
pub fn shell_path(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

/// A directory holding only a `git` symlink (so PATH never exposes `gh` or other tools).
/// Windows has no unprivileged symlinks: there it is git's own `cmd` directory, which holds
/// git and Git's own helpers but not `gh`.
fn git_only_path() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let real = which("git").expect("git on PATH");
        if cfg!(windows) {
            return real.parent().unwrap().to_path_buf();
        }
        let d = test_home().join("bin");
        std::fs::create_dir_all(&d).unwrap();
        let link = d.join("git");
        if !link.exists() {
            #[cfg(unix)]
            std::os::unix::fs::symlink(&real, &link).unwrap();
        }
        d
    })
    .clone()
}

/// The sandboxed binary's PATH: git, plus the system's basic tools.
fn sandbox_path() -> String {
    let mut dirs = vec![git_only_path()];
    if cfg!(windows) {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        dirs.push(PathBuf::from(root).join("System32"));
    } else {
        dirs.push("/usr/bin".into());
        dirs.push("/bin".into());
    }
    std::env::join_paths(dirs)
        .unwrap()
        .to_string_lossy()
        .into_owned()
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names: Vec<String> = if cfg!(windows) {
        vec![format!("{name}.exe"), name.to_string()]
    } else {
        vec![name.to_string()]
    };
    std::env::split_paths(&path)
        .flat_map(|p| names.iter().map(move |n| p.join(n)).collect::<Vec<_>>())
        .find(|p| p.is_file())
}

impl Bin {
    pub fn new() -> Bin {
        init();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".gitconfig"), "").unwrap();
        let h = home.path();
        let mut vars = BTreeMap::new();
        let path = sandbox_path();
        for (k, v) in [
            ("PATH", path),
            ("HOME", h.display().to_string()),
            ("XDG_CONFIG_HOME", h.join(".config").display().to_string()),
            ("XDG_CACHE_HOME", h.join(".cache").display().to_string()),
            (
                "XDG_DATA_HOME",
                h.join(".local/share").display().to_string(),
            ),
            ("GH_CONFIG_DIR", h.join(".config/gh").display().to_string()),
            (
                "GIT_CONFIG_GLOBAL",
                h.join(".gitconfig").display().to_string(),
            ),
            ("GIT_CONFIG_NOSYSTEM", "1".into()),
            ("USER", "tester".into()),
            ("LANG", "C".into()),
            ("BREAKER_API_URL", "http://127.0.0.1:9".into()),
            // Release downloads too: never reach the real GitHub from a test.
            ("BREAKER_DOWNLOAD_BASE", "http://127.0.0.1:9".into()),
            ("BREAKER_CLAIM_SETTLE_MS", "0".into()),
            ("GIT_AUTHOR_NAME", "Test".into()),
            ("GIT_AUTHOR_EMAIL", "test@example.invalid".into()),
            ("GIT_COMMITTER_NAME", "Test".into()),
            ("GIT_COMMITTER_EMAIL", "test@example.invalid".into()),
        ] {
            vars.insert(k.to_string(), v);
        }
        if let Ok(t) = std::env::var("TMPDIR") {
            vars.insert("TMPDIR".into(), t);
        }
        // Windows can't start networking (Winsock) or find its temp dir without these.
        if cfg!(windows) {
            for k in [
                "SystemRoot",
                "windir",
                "SystemDrive",
                "TEMP",
                "TMP",
                "ComSpec",
            ] {
                if let Some(v) = std::env::var_os(k) {
                    vars.insert(k.into(), v.to_string_lossy().into_owned());
                }
            }
        }
        Bin { home, vars }
    }

    pub fn env(&mut self, k: &str, v: &str) -> &mut Self {
        self.vars.insert(k.into(), v.into());
        self
    }

    pub fn unset(&mut self, k: &str) -> &mut Self {
        self.vars.remove(k);
        self
    }

    /// Points the binary at a mock GitHub with a token for it.
    pub fn github(&mut self, mock: &MockGitHub, token: Option<&str>) -> &mut Self {
        self.env("BREAKER_API_URL", &mock.url());
        match token {
            Some(t) => self.env("BREAKER_TOKEN", t),
            None => self.unset("BREAKER_TOKEN"),
        }
    }

    /// The agent the CLI acts as (`BREAKER_AGENT`).
    pub fn agent(&mut self, a: &str) -> &mut Self {
        self.env("BREAKER_AGENT", a)
    }

    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(bin_path());
        c.args(args).current_dir(cwd).env_clear();
        for (k, v) in &self.vars {
            c.env(k, v);
        }
        c
    }

    pub fn run(&self, cwd: &Path, args: &[&str]) -> Out {
        self.run_stdin(cwd, args, None)
    }

    pub fn run_stdin(&self, cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Out {
        use std::io::Write;
        let mut c = self.command(cwd, args);
        c.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = c.spawn().expect("spawn breaker");
        if let Some(input) = stdin {
            let mut s = child.stdin.take().unwrap();
            // A hook may exit before reading everything; a broken pipe is fine.
            let _ = s.write_all(input);
        }
        let o = child.wait_with_output().expect("wait breaker");
        Out {
            code: o.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&o.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
        }
    }
}

// MARK: Fixtures

pub fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// A recorded Claude Code hook payload from tests/fixtures/hooks/, with `{{CWD}}`,
/// `{{SESSION}}` and `{{TRANSCRIPT}}` substituted (JSON-escaped).
/// `s` escaped for use inside a JSON string literal (Windows paths have backslashes).
pub fn json_escape(s: &str) -> String {
    let j = serde_json::to_string(s).unwrap();
    j[1..j.len() - 1].to_string()
}

pub fn hook_fixture(name: &str, cwd: &Path, session: &str) -> String {
    let raw = read(&fixtures().join("hooks").join(name));
    let esc = |s: &str| json_escape(s);
    raw.replace("{{CWD}}", &esc(&cwd.display().to_string()))
        .replace("{{SESSION}}", &esc(session))
        .replace(
            "{{TRANSCRIPT}}",
            &esc(&cwd.join(".transcript.jsonl").display().to_string()),
        )
}

/// Characters that must never reach an agent: C0/C1 controls (except \n and \t), bidi
/// overrides/isolates, zero-width characters, BOM.
pub fn forbidden_char(c: char) -> bool {
    let u = c as u32;
    (u < 0x20 && c != '\n' && c != '\t')
        || (0x7f..=0x9f).contains(&u)
        || (0x200b..=0x200f).contains(&u)
        || (0x202a..=0x202e).contains(&u)
        || (0x2060..=0x2069).contains(&u)
        || u == 0xfeff
}

pub fn assert_clean_text(s: &str) {
    if let Some(c) = s.chars().find(|c| forbidden_char(*c)) {
        panic!("forbidden char U+{:04X} in {s:?}", c as u32);
    }
}

/// Time helpers: a fixed reference instant (2026-12-31T12:00:00Z).
pub const T0: i64 = 1_798_718_400;
pub const HOUR: i64 = 3600;

/// A read-only view of another forge's state (what an agent with no credential sees of a
/// public repo): reads delegate, writes fail with `Error::Auth`, `login` is None.
pub struct ReadOnlyForge(pub Arc<dyn Forge>);

fn no_cred<T>() -> Result<T> {
    Err(breaker::error::Error::Auth(
        "read-only: no GitHub credential".into(),
    ))
}

impl Forge for ReadOnlyForge {
    fn list_issues(&self, label: &str) -> Result<Vec<Issue>> {
        self.0.list_issues(label)
    }
    fn list_comments(&self, issue: u64) -> Result<Vec<Comment>> {
        self.0.list_comments(issue)
    }
    fn get_issue(&self, issue: u64) -> Result<Issue> {
        self.0.get_issue(issue)
    }
    fn create_issue(&self, _: &str, _: &str, _: &[String], _: Option<u64>) -> Result<Issue> {
        no_cred()
    }
    fn comment(&self, _: u64, _: &str) -> Result<Comment> {
        no_cred()
    }
    fn set_labels(&self, _: u64, _: &[String]) -> Result<()> {
        no_cred()
    }
    fn close_issue(&self, _: u64) -> Result<()> {
        no_cred()
    }
    fn ensure_label(&self, _: &str, _: &str, _: &str) -> Result<()> {
        no_cred()
    }
    fn create_milestone(&self, _: &str) -> Result<u64> {
        no_cred()
    }
    fn close_milestone(&self, _: u64) -> Result<()> {
        no_cred()
    }
    fn login(&self) -> Option<String> {
        None
    }
}

/// The real GitHub forge for `w`'s slug, talking to this process's mock server.
pub fn github_forge(w: &World, token: Option<&str>) -> Arc<dyn Forge> {
    use breaker::forge::auth::{Credential, Source};
    Arc::new(breaker::forge::github::GitHub::new(
        breaker::forge::RepoSlug {
            owner: w.owner.clone(),
            name: w.name.clone(),
        },
        "github.com",
        token.map(|t| Credential {
            token: t.into(),
            source: Source::Env,
        }),
    ))
}

/// Registers `w`'s repo and an OWNER token on the process mock; returns the token.
pub fn mock_repo(w: &World) -> String {
    let m = global_mock();
    m.add_repo(&w.slug());
    let token = format!("ghp_test{}", w.name.replace('-', ""));
    m.add_token(&token, "team", "OWNER");
    token
}

/// `sync::sync` retried while it reports `skipped`. A process forked by a parallel test
/// briefly holds copies of this process's lock-file descriptors (until it execs), so a sync
/// lock released a moment ago can look held. Production treats `skipped` as benign.
pub fn sync_retry(
    forge: &dyn Forge,
    store: &Store,
    phases: &[breaker::plan::Phase],
    cfg: &Config,
    now: i64,
) -> Result<breaker::sync::SyncReport> {
    for _ in 0..400 {
        let r = breaker::sync::sync(forge, store, phases, cfg, now)?;
        if !r.skipped {
            return Ok(r);
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    panic!("sync stayed locked for 2 s");
}
