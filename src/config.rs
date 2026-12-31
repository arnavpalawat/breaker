//! `.breaker/config`: committed repo settings, `key = value` lines, `#` comments.
//! Unknown keys are kept out of the struct but don't fail (a newer breaker may add keys).

use std::path::Path;

use crate::error::{Error, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Phases branch from and merge into this.
    pub base_branch: String,
    /// Run in the repo root by `breaker merge` between landings; None = no gate.
    pub test_command: Option<String>,
    /// A claim with no activity from its holder for this long frees the task.
    pub claim_expiry_hours: u32,
    /// Where task worktrees go, relative to the primary checkout.
    pub worktree_dir: String,
    pub github_host: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            base_branch: "main".into(),
            test_command: None,
            claim_expiry_hours: 4,
            worktree_dir: ".claude/worktrees".into(),
            github_host: "github.com".into(),
        }
    }
}

pub const PATH: &str = ".breaker/config";

impl Config {
    pub fn parse(text: &str) -> Result<Config> {
        let mut c = Config::default();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (k, v) = line.split_once('=').ok_or_else(|| {
                Error::parse(PATH, format!("line {}: expected key = value", n + 1))
            })?;
            let (k, v) = (k.trim(), v.trim());
            let v = v
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(v);
            match k {
                "base_branch" => c.base_branch = nonempty(k, v)?,
                "test_command" => c.test_command = (!v.is_empty()).then(|| v.to_string()),
                "claim_expiry_hours" => {
                    c.claim_expiry_hours = v
                        .parse()
                        .ok()
                        .filter(|h| (1..=720).contains(h))
                        .ok_or_else(|| {
                            Error::parse(
                                PATH,
                                format!("claim_expiry_hours must be 1-720, got {v:?}"),
                            )
                        })?
                }
                "worktree_dir" => c.worktree_dir = nonempty(k, v)?,
                "github_host" => c.github_host = nonempty(k, v)?,
                _ => {}
            }
        }
        Ok(c)
    }

    pub fn render(&self) -> String {
        format!(
            "# breaker settings (committed; shared by everyone who clones)\n\
             base_branch = {}\n\
             # Run between landings by `breaker merge`; leave empty for no gate.\n\
             test_command = {}\n\
             claim_expiry_hours = {}\n\
             worktree_dir = {}\n\
             github_host = {}\n",
            self.base_branch,
            self.test_command
                .as_deref()
                .map(|t| format!("\"{t}\""))
                .unwrap_or_default(),
            self.claim_expiry_hours,
            self.worktree_dir,
            self.github_host,
        )
    }

    /// Reads `<repo_root>/.breaker/config`; defaults when the file is missing.
    pub fn load(repo_root: &Path) -> Result<Config> {
        match std::fs::read_to_string(repo_root.join(PATH)) {
            Ok(t) => Config::parse(&t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.into()),
        }
    }
}

fn nonempty(k: &str, v: &str) -> Result<String> {
    if v.is_empty() {
        Err(Error::parse(PATH, format!("{k} can't be empty")))
    } else {
        Ok(v.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let c = Config {
            test_command: Some("cargo test".into()),
            claim_expiry_hours: 6,
            ..Config::default()
        };
        assert_eq!(Config::parse(&c.render()).unwrap(), c);
        assert_eq!(
            Config::parse(&Config::default().render()).unwrap(),
            Config::default()
        );
    }

    #[test]
    fn rejects_bad_values_and_ignores_unknown_keys() {
        assert!(Config::parse("claim_expiry_hours = 0").is_err());
        assert!(Config::parse("base_branch =").is_err());
        assert!(Config::parse("nonsense").is_err());
        assert_eq!(
            Config::parse("future_key = 1\n").unwrap(),
            Config::default()
        );
    }
}
