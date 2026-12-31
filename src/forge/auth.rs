//! Finding a GitHub credential, headless. OWNER: forge agent.
//!
//! Order (first that yields a token wins), per README "Requirements":
//! 1. env `BREAKER_TOKEN`, `GITHUB_TOKEN`, `GH_TOKEN` (non-empty, trimmed)
//! 2. git's credential helper: `git credential fill` with `protocol=https\nhost=<host>\n\n`
//!    on stdin, prompts disabled (crate::git::Git already sets GIT_TERMINAL_PROMPT=0,
//!    GCM_INTERACTIVE=never). Use the `password` field. If git returns a credential that
//!    GitHub then rejects (401), the caller must NOT loop; it's reported once by doctor.
//! 3. `gh auth token --hostname <host>` if a `gh` binary is on PATH (ignore all failures)
//! 4. None → read-only.
//!
//! Never log, print, cache to disk or include a token in an error message.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::git::Git;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Env,
    GitCredential,
    GhCli,
}

#[derive(Clone)]
pub struct Credential {
    pub token: String,
    pub source: Source,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Credential {{ source: {:?}, token: <redacted> }}",
            self.source
        )
    }
}

/// Environment variables checked, in order.
pub const ENV_VARS: [&str; 3] = ["BREAKER_TOKEN", "GITHUB_TOKEN", "GH_TOKEN"];

/// How long `gh auth token` may take before it is killed and ignored.
const GH_TIMEOUT: Duration = Duration::from_secs(5);

/// Finds a credential for `host` (e.g. "github.com"), or None for read-only mode.
/// `env` is injected for tests: called with a variable name, returns its value.
pub fn find(git: &Git, host: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<Credential> {
    if let Some(token) = from_env(env) {
        return Some(Credential {
            token,
            source: Source::Env,
        });
    }
    // The host goes into git's line protocol and onto a command line: refuse anything that
    // could inject extra keys or read as a flag.
    if !valid_host(host) {
        return None;
    }
    if let Some(token) = from_git(git, host, credential_timeout(env)) {
        return Some(Credential {
            token,
            source: Source::GitCredential,
        });
    }
    if let Some(token) = from_gh(host, env) {
        return Some(Credential {
            token,
            source: Source::GhCli,
        });
    }
    None
}

fn from_env(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    ENV_VARS
        .iter()
        .filter_map(|k| env(k))
        .map(|v| v.trim().to_string())
        .find(|v| usable_token(v))
}

/// A token is one non-empty run of visible ASCII: it goes into an HTTP header, and anything
/// else would be rejected there or, worse, split the header.
fn usable_token(t: &str) -> bool {
    !t.is_empty() && t.len() <= 4096 && t.bytes().all(|b| b.is_ascii_graphic())
}

/// `[A-Za-z0-9.-]` with an optional `:port`; no leading `-` or `.`.
fn valid_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((n, p)) => (n, Some(p)),
        None => (host, None),
    };
    let name_ok = !name.is_empty()
        && name.len() <= 253
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let port_ok =
        port.is_none_or(|p| (1..=5).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()));
    name_ok && port_ok
}

/// How long a credential helper may take before breaker gives up and runs read-only.
/// Overridable for tests with BREAKER_CREDENTIAL_TIMEOUT_MS.
const CREDENTIAL_TIMEOUT_DEFAULT_MS: u64 = 5000;

fn credential_timeout(env: &dyn Fn(&str) -> Option<String>) -> std::time::Duration {
    let ms = env("BREAKER_CREDENTIAL_TIMEOUT_MS")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(CREDENTIAL_TIMEOUT_DEFAULT_MS);
    std::time::Duration::from_millis(ms)
}

fn from_git(git: &Git, host: &str, timeout: std::time::Duration) -> Option<String> {
    let input = format!("protocol=https\nhost={host}\n\n");
    let out = git
        .run_timeout(&["credential", "fill"], Some(&input), &[], timeout)
        .ok()?;
    if out.status != 0 {
        return None;
    }
    parse_credential_output(&out.stdout)
}

/// The `password` from `git credential fill` output (`key=value` lines; last one wins, as in git).
fn parse_credential_output(out: &str) -> Option<String> {
    out.lines()
        .filter_map(|l| l.strip_suffix('\r').unwrap_or(l).split_once('='))
        .filter(|(k, _)| *k == "password")
        .map(|(_, v)| v.trim().to_string())
        .next_back()
        .filter(|v| usable_token(v))
}

fn from_gh(host: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let gh = find_on_path("gh", env)?;
    let mut child = Command::new(gh)
        .args(["auth", "token", "--hostname", host])
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + GH_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = child.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let token = s.lines().next()?.trim().to_string();
    usable_token(&token).then_some(token)
}

/// The first executable named `name` in the injected `PATH` (absolute entries only, so a
/// relative entry can't pick up a `gh` planted in the current directory).
fn find_on_path(name: &str, env: &dyn Fn(&str) -> Option<String>) -> Option<PathBuf> {
    let path = env("PATH")?;
    let exe = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(&exe))
        .find(|p| is_executable(p))
}

#[cfg(unix)]
fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(p: &Path) -> bool {
    p.is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::testing::{run, Sandbox};
    use std::collections::HashMap;

    /// An isolated repo whose only credential helper is `helper`. The empty entry resets
    /// every helper configured globally, so the user's keychain is never consulted.
    fn repo_with_helper(sb: &Sandbox, helper: Option<&str>) -> Git {
        let dir = sb.path("repo");
        std::fs::create_dir_all(&dir).unwrap();
        run(&dir, &["init", "-q", "-b", "main"]);
        run(&dir, &["config", "--add", "credential.helper", ""]);
        if let Some(h) = helper {
            run(&dir, &["config", "--add", "credential.helper", h]);
        }
        Git::new(dir)
    }

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k: &str| m.get(k).cloned()
    }

    const HOST: &str = "ghe.example.invalid";
    const HELPER: &str = "!f() { echo username=x; echo password=tok; }; f";

    #[test]
    fn env_order_and_trimming() {
        let git = Git::new(std::env::temp_dir());
        let c = find(
            &git,
            HOST,
            &env_of(&[
                ("GH_TOKEN", "c"),
                ("GITHUB_TOKEN", "b"),
                ("BREAKER_TOKEN", " a\n"),
            ]),
        )
        .unwrap();
        assert_eq!((c.token.as_str(), c.source), ("a", Source::Env));
        let c = find(
            &git,
            HOST,
            &env_of(&[("GH_TOKEN", "c"), ("GITHUB_TOKEN", "b")]),
        )
        .unwrap();
        assert_eq!(c.token, "b");
        // Blank or whitespace-only values are skipped, not used.
        let c = find(
            &git,
            HOST,
            &env_of(&[
                ("BREAKER_TOKEN", "   "),
                ("GITHUB_TOKEN", ""),
                ("GH_TOKEN", "c"),
            ]),
        )
        .unwrap();
        assert_eq!(c.token, "c");
    }

    #[test]
    fn env_rejects_tokens_that_would_break_a_header() {
        let git = Git::new(std::env::temp_dir());
        let c = find(
            &git,
            HOST,
            &env_of(&[("BREAKER_TOKEN", "a\r\nX-Evil: 1"), ("GH_TOKEN", "ok")]),
        )
        .unwrap();
        assert_eq!(c.token, "ok");
    }

    #[test]
    fn env_beats_git_credential() {
        let sb = Sandbox::new();
        let git = repo_with_helper(&sb, Some(HELPER));
        let c = find(&git, HOST, &env_of(&[("GITHUB_TOKEN", "envtok")])).unwrap();
        assert_eq!((c.token.as_str(), c.source), ("envtok", Source::Env));
    }

    #[test]
    fn git_credential_helper_is_used() {
        let sb = Sandbox::new();
        let git = repo_with_helper(&sb, Some(HELPER));
        let c = find(&git, HOST, &env_of(&[])).unwrap();
        assert_eq!((c.token.as_str(), c.source), ("tok", Source::GitCredential));
    }

    #[test]
    fn hanging_helper_times_out_to_read_only() {
        let sb = Sandbox::new();
        let git = repo_with_helper(&sb, Some("!f() { sleep 30; echo password=late; }; f"));
        let t = Instant::now();
        let env = env_of(&[("BREAKER_CREDENTIAL_TIMEOUT_MS", "300")]);
        assert!(find(&git, HOST, &env).is_none());
        assert!(
            t.elapsed() < Duration::from_secs(5),
            "took {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn no_helper_fails_fast_without_prompting() {
        let sb = Sandbox::new();
        let git = repo_with_helper(&sb, None);
        let t = Instant::now();
        assert!(find(&git, HOST, &env_of(&[("PATH", "")])).is_none());
        assert!(t.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn hostile_hosts_are_refused_before_running_anything() {
        let sb = Sandbox::new();
        let git = repo_with_helper(&sb, Some(HELPER));
        for h in [
            "",
            "github.com\nprotocol=http",
            "github.com\0",
            "-oProxy",
            ".github.com",
            "a b",
            "host=x",
            "github.com:",
            "github.com:123456",
            "github.com:x",
            "github.com:1:2",
        ] {
            assert!(find(&git, h, &env_of(&[])).is_none(), "{h:?}");
        }
        assert!(valid_host("github.com"));
        assert!(valid_host("ghe.corp.example:8443"));
    }

    #[test]
    fn parses_credential_output() {
        assert_eq!(
            parse_credential_output("protocol=https\nhost=h\nusername=u\npassword=p=q\n"),
            Some("p=q".into())
        );
        assert_eq!(parse_credential_output("password=p\r\n"), Some("p".into()));
        assert_eq!(parse_credential_output("username=u\n"), None);
        assert_eq!(parse_credential_output("password=\n"), None);
        assert_eq!(parse_credential_output("password=a b\n"), None);
        assert_eq!(parse_credential_output("garbage\n\n=\n"), None);
        assert_eq!(parse_credential_output(""), None);
    }

    #[cfg(unix)]
    fn fake_gh(dir: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join("gh");
        // Write to a temp name and rename, so a previous version is never half-overwritten
        // while executable ("text file busy").
        let tmp = dir.join("gh.tmp");
        std::fs::write(&tmp, script).unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&tmp, &p).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn gh_is_used_last_and_only_from_path() {
        let sb = Sandbox::new();
        let git = repo_with_helper(&sb, None);
        let bin = sb.path("bin");
        std::fs::create_dir_all(&bin).unwrap();
        fake_gh(
            &bin,
            "#!/bin/sh\n[ \"$1 $2 $3 $4\" = \"auth token --hostname ghe.example.invalid\" ] || exit 3\necho ghtok\n",
        );
        let path = bin.to_str().unwrap().to_string();
        let c = find(&git, HOST, &env_of(&[("PATH", &path)])).unwrap();
        assert_eq!((c.token.as_str(), c.source), ("ghtok", Source::GhCli));
        // Not on PATH (or PATH unset, or only relative entries): never run.
        assert!(find(&git, HOST, &env_of(&[])).is_none());
        assert!(find(&git, HOST, &env_of(&[("PATH", "relative/dir")])).is_none());
        // git's helper wins over gh.
        let sb2 = Sandbox::new();
        let git2 = repo_with_helper(&sb2, Some(HELPER));
        let c = find(&git2, HOST, &env_of(&[("PATH", &path)])).unwrap();
        assert_eq!(c.source, Source::GitCredential);
    }

    #[cfg(unix)]
    #[test]
    fn gh_failures_are_ignored() {
        let sb = Sandbox::new();
        let git = repo_with_helper(&sb, None);
        let bin = sb.path("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let path = bin.to_str().unwrap().to_string();
        for script in [
            "#!/bin/sh\necho 'not logged in' >&2\nexit 1\n",
            "#!/bin/sh\nexit 0\n",
            "#!/bin/sh\necho 'two words'\n",
        ] {
            fake_gh(&bin, script);
            assert!(
                find(&git, HOST, &env_of(&[("PATH", &path)])).is_none(),
                "{script}"
            );
        }
    }

    #[test]
    fn debug_never_shows_the_token() {
        let c = Credential {
            token: "supersecret".into(),
            source: Source::Env,
        };
        assert!(!format!("{c:?}").contains("supersecret"));
    }
}
