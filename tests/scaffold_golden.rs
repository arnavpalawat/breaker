//! `breaker` (init) and `breaker uninstall` against the fixture repos in
//! tests/fixtures/repos/, compared with golden trees in tests/fixtures/golden/.
//!
//! Regenerate goldens after an intended change to the scaffold or its assets:
//!   BREAKER_BLESS=1 cargo test --test scaffold_golden
//! then review the diff under tests/fixtures/golden/ before committing it.

mod support;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use breaker::scaffold::{self, InitOptions, BEGIN, END};
use serde_json::Value;
use support::*;

const FIXTURES: [&str; 5] = ["empty", "existing", "crlf", "stale", "configured"];

/// Copies a fixture into a fresh git repo; returns (tempdir, root).
fn checkout(name: &str) -> (tempfile::TempDir, PathBuf) {
    init();
    let t = tempfile::tempdir().unwrap();
    let root = t.path().join(name);
    copy_dir(&fixtures().join("repos").join(name), &root);
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-q", "-m", "fixture"]);
    (t, root)
}

fn opts(root: &Path, dry_run: bool) -> InitOptions {
    InitOptions {
        repo_root: root.to_path_buf(),
        checksums: None,
        dry_run,
    }
}

fn golden_dir(name: &str) -> PathBuf {
    fixtures().join("golden").join(name)
}

fn show(t: &BTreeMap<String, Vec<u8>>) -> String {
    t.keys().cloned().collect::<Vec<_>>().join("\n")
}

fn compare_with_golden(name: &str, got: &BTreeMap<String, Vec<u8>>) {
    let dir = golden_dir(name);
    if std::env::var_os("BREAKER_BLESS").is_some() {
        let _ = std::fs::remove_dir_all(&dir);
        for (rel, bytes) in got {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, bytes).unwrap();
        }
        return;
    }
    assert!(
        dir.is_dir(),
        "no golden for {name}: run `BREAKER_BLESS=1 cargo test --test scaffold_golden` and review"
    );
    let want = tree(&dir);
    assert_eq!(
        want.keys().collect::<Vec<_>>(),
        got.keys().collect::<Vec<_>>(),
        "{name}: file set differs\nwant:\n{}\ngot:\n{}",
        show(&want),
        show(got)
    );
    for (rel, w) in &want {
        let g = &got[rel];
        assert!(
            w == g,
            "{name}/{rel} differs from golden\n--- want\n{}\n--- got\n{}",
            String::from_utf8_lossy(w),
            String::from_utf8_lossy(g)
        );
    }
}

/// Files init copies verbatim from assets/ (compared with the asset, not kept in goldens).
const ASSET_COPIES: [(&str, &str); 3] = [
    (".breaker/bin/breaker", "assets/launcher.sh"),
    (".breaker/STRUCTURE.md", "assets/STRUCTURE.md"),
    (".breaker/README.md", "assets/breaker_readme.md"),
];

#[test]
fn init_matches_golden_trees() {
    let repo = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for name in FIXTURES {
        let (_t, root) = checkout(name);
        scaffold::init(&opts(&root, false)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let mut got = tree(&root);
        for (rel, asset) in ASSET_COPIES {
            let bytes = got
                .remove(rel)
                .unwrap_or_else(|| panic!("{name}: {rel} missing"));
            assert!(
                bytes == std::fs::read(repo.join(asset)).unwrap(),
                "{name}: {rel} is a verbatim copy of {asset}"
            );
        }
        compare_with_golden(name, &got);
    }
}

#[test]
fn init_is_idempotent_byte_for_byte() {
    for name in FIXTURES {
        let (_t, root) = checkout(name);
        let first = scaffold::init(&opts(&root, false)).unwrap();
        assert!(!first.written.is_empty(), "{name}: {first:?}");
        let after_first = tree(&root);
        let second = scaffold::init(&opts(&root, false)).unwrap();
        assert!(
            second.written.is_empty(),
            "{name}: second run rewrote {:?}",
            second.written
        );
        assert!(!second.unchanged.is_empty());
        assert_eq!(after_first, tree(&root), "{name}: second run changed bytes");
    }
}

#[test]
fn dry_run_changes_nothing_but_reports_the_plan() {
    for name in FIXTURES {
        let (_t, root) = checkout(name);
        let before = tree(&root);
        let r = scaffold::init(&opts(&root, true)).unwrap();
        assert_eq!(before, tree(&root), "{name}: dry run wrote files");
        let real = scaffold::init(&opts(&root, false)).unwrap();
        assert_eq!(
            r.written, real.written,
            "{name}: dry run reports what a real run writes"
        );
    }
}

#[test]
fn user_text_outside_markers_is_preserved() {
    let (_t, root) = checkout("existing");
    let agents_before = read(&root.join("AGENTS.md"));
    let claude_before = read(&root.join("CLAUDE.md"));
    scaffold::init(&opts(&root, false)).unwrap();
    let agents = read(&root.join("AGENTS.md"));
    assert!(
        agents.starts_with(&agents_before),
        "user text kept verbatim:\n{agents}"
    );
    assert_eq!(agents.matches(BEGIN).count(), 1);
    assert_eq!(agents.matches(END).count(), 1);
    let claude = read(&root.join("CLAUDE.md"));
    assert!(claude.starts_with(&claude_before));
    let block = &claude[claude.find(BEGIN).unwrap()..];
    assert!(block.contains("@AGENTS.md"), "{claude}");

    let (_t2, stale) = checkout("stale");
    scaffold::init(&opts(&stale, false)).unwrap();
    let a = read(&stale.join("AGENTS.md"));
    assert!(
        !a.contains("OLD BREAKER BLOCK"),
        "stale block replaced:\n{a}"
    );
    assert!(a.starts_with("# Team rules\n\nKeep this line.\n\n"), "{a}");
    assert!(a.ends_with("\nAnd keep this trailing section.\n"), "{a}");
    let gi = read(&stale.join(".gitignore"));
    assert!(gi.starts_with("build/\n"));
    assert!(
        gi.contains("/.claude/worktrees/") && !gi.contains("old-path"),
        "{gi}"
    );
}

#[test]
fn crlf_files_stay_crlf() {
    let (_t, root) = checkout("crlf");
    scaffold::init(&opts(&root, false)).unwrap();
    let a = read(&root.join("AGENTS.md"));
    assert!(a.starts_with("# Agents\r\n\r\nWindows line endings here.\r\n"));
    let lone_lf = a
        .as_bytes()
        .windows(2)
        .filter(|w| w[1] == b'\n' && w[0] != b'\r')
        .count()
        + usize::from(a.starts_with('\n'));
    assert_eq!(lone_lf, 0, "every newline stays CRLF:\n{a:?}");
}

fn our_hook_commands(v: &Value) -> Vec<(String, String, String)> {
    let mut out = vec![];
    let Some(hooks) = v["hooks"].as_object() else {
        return out;
    };
    for (event, groups) in hooks {
        for g in groups.as_array().into_iter().flatten() {
            let matcher = g["matcher"].as_str().unwrap_or("").to_string();
            for h in g["hooks"].as_array().into_iter().flatten() {
                let c = h["command"].as_str().unwrap_or("");
                if c.contains(".breaker/bin/breaker hook") {
                    assert_eq!(h["timeout"], 5, "{h}");
                    assert_eq!(h["type"], "command");
                    out.push((event.clone(), matcher.clone(), c.to_string()));
                }
            }
        }
    }
    out
}

#[test]
fn settings_merge_keeps_user_config_and_adds_every_hook() {
    let (_t, root) = checkout("existing");
    let before: Value = serde_json::from_str(&read(&root.join(".claude/settings.json"))).unwrap();
    scaffold::init(&opts(&root, false)).unwrap();
    let text = read(&root.join(".claude/settings.json"));
    assert!(text.ends_with("}\n"), "pretty JSON with trailing newline");
    let v: Value = serde_json::from_str(&text).unwrap();
    for k in ["permissions", "model", "env"] {
        assert_eq!(v[k], before[k], "user key {k} kept");
    }
    // Key order is the user's (preserve_order), with hooks where it was.
    let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
    assert_eq!(keys, ["permissions", "hooks", "model", "env"]);
    assert_eq!(v["hooks"]["Notification"], before["hooks"]["Notification"]);
    let user_bash = v["hooks"]["PreToolUse"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["hooks"].as_array().unwrap().clone())
        .any(|h| h["command"] == "./scripts/audit-bash.sh");
    assert!(user_bash, "the user's own PreToolUse hook survives");
    let ours = our_hook_commands(&v);
    let events: std::collections::BTreeSet<_> = ours.iter().map(|o| o.0.as_str()).collect();
    for e in [
        "SessionStart",
        "PreToolUse",
        "PostToolUse",
        "Stop",
        "SessionEnd",
    ] {
        assert!(events.contains(e), "{e} hook missing: {ours:?}");
    }
    let pre: Vec<_> = ours.iter().filter(|o| o.0 == "PreToolUse").collect();
    assert!(
        pre.iter()
            .any(|o| o.1 == "Edit|Write|MultiEdit|NotebookEdit"),
        "{pre:?}"
    );
    assert!(pre.iter().any(|o| o.1 == "Bash"), "{pre:?}");
    for (event, _, cmd) in &ours {
        // The documented form (scaffold.rs): fail open when the launcher is missing.
        let ev = cmd.rsplit("hook ").next().unwrap().trim_end_matches('\'');
        assert_eq!(
            cmd,
            &format!(
                "sh -c '[ -x \"$CLAUDE_PROJECT_DIR/.breaker/bin/breaker\" ] || exit 0; exec \"$CLAUDE_PROJECT_DIR\"/.breaker/bin/breaker hook {ev}'"
            ),
            "{event}"
        );
        assert!(
            [
                "session-start",
                "pre-tool",
                "post-tool",
                "stop",
                "session-end"
            ]
            .contains(&ev),
            "{event}: unknown hook event {ev}"
        );
    }

    // A stale breaker hook is replaced, not duplicated; the user's hook in the same group stays.
    let (_t2, stale) = checkout("stale");
    scaffold::init(&opts(&stale, false)).unwrap();
    let v: Value = serde_json::from_str(&read(&stale.join(".claude/settings.json"))).unwrap();
    let ss: Vec<_> = our_hook_commands(&v)
        .into_iter()
        .filter(|o| o.0 == "SessionStart")
        .collect();
    assert_eq!(ss.len(), 1, "{ss:?}");
    assert!(serde_json::to_string(&v)
        .unwrap()
        .contains("echo user-hook"));
}

#[test]
fn invalid_settings_json_is_never_clobbered() {
    let (_t, root) = checkout("empty");
    write(&root.join(".claude/settings.json"), "{ \"hooks\": [ oops");
    let res = scaffold::init(&opts(&root, false));
    assert_eq!(
        read(&root.join(".claude/settings.json")),
        "{ \"hooks\": [ oops"
    );
    if let Ok(r) = res {
        assert!(!r.notes.is_empty(), "the skip is reported: {r:?}");
    }
    assert!(scaffold::merge_settings(Some("{ nope")).is_err());
    assert!(
        scaffold::merge_settings(Some("[]")).is_err(),
        "top level must be an object"
    );
}

#[test]
fn existing_config_is_never_overwritten() {
    let (_t, root) = checkout("configured");
    let before = read(&root.join(".breaker/config"));
    scaffold::init(&opts(&root, false)).unwrap();
    assert_eq!(read(&root.join(".breaker/config")), before);
    let c = breaker::config::Config::load(&root).unwrap();
    assert_eq!(c.base_branch, "trunk");
}

#[cfg(unix)]
#[test]
fn launcher_is_executable_and_checksums_say_dev() {
    use std::os::unix::fs::PermissionsExt;
    let (_t, root) = checkout("empty");
    scaffold::init(&opts(&root, false)).unwrap();
    let m = std::fs::metadata(root.join(".breaker/bin/breaker")).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o755);
    assert!(read(&root.join(".breaker/bin/checksums")).contains("dev"));
    assert!(root.join(".breaker/phases/.gitkeep").exists());
    assert!(root.join(".breaker/STRUCTURE.md").exists());
    assert!(root.join(".breaker/README.md").exists());
    let c = read(&root.join(".breaker/config"));
    assert_eq!(c, breaker::config::Config::default().render());
}

#[test]
fn init_never_commits_or_touches_git_config() {
    let (_t, root) = checkout("existing");
    let head = git(&root, &["rev-parse", "HEAD"]);
    let cfg = read(&root.join(".git/config"));
    scaffold::init(&opts(&root, false)).unwrap();
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
    assert_eq!(read(&root.join(".git/config")), cfg);
}

#[test]
fn uninstall_removes_exactly_what_init_added() {
    for name in FIXTURES {
        let (_t, root) = checkout(name);
        let before = tree(&root);
        scaffold::init(&opts(&root, false)).unwrap();
        // User data created after install must survive.
        write(&root.join(".breaker/phases/P01-x/PHASE.md"), "user plan\n");
        let r = scaffold::uninstall(&root, false).unwrap();
        assert!(!r.removed.is_empty(), "{name}: {r:?}");
        let after = tree(&root);
        assert!(!root.join(".breaker/bin").exists(), "{name}");
        assert!(!root.join(".breaker/STRUCTURE.md").exists(), "{name}");
        assert!(!root.join(".breaker/README.md").exists(), "{name}");
        assert!(
            root.join(".breaker/config").exists(),
            "{name}: config is user data"
        );
        assert_eq!(
            read(&root.join(".breaker/phases/P01-x/PHASE.md")),
            "user plan\n"
        );
        for (rel, bytes) in &before {
            if rel == ".claude/settings.json" {
                let a: Value = serde_json::from_slice(bytes).unwrap();
                let b: Value = serde_json::from_slice(&after[rel]).unwrap();
                if name == "stale" {
                    // Our stale hook is gone too; the user's stays.
                    assert!(our_hook_commands(&b).is_empty(), "{b}");
                    assert!(b.to_string().contains("echo user-hook"));
                } else {
                    assert_eq!(a, b, "{name}: settings restored");
                }
                continue;
            }
            if name == "stale" && (rel == "AGENTS.md" || rel == ".gitignore") {
                let s = String::from_utf8_lossy(&after[rel]).into_owned();
                assert!(
                    !s.contains(BEGIN) && !s.contains("# breaker:begin"),
                    "{name}/{rel}: {s}"
                );
                continue;
            }
            assert_eq!(
                Some(bytes),
                after.get(rel),
                "{name}/{rel} restored byte for byte\n--- after\n{}",
                String::from_utf8_lossy(
                    after.get(rel).map(|v| v.as_slice()).unwrap_or(b"<missing>")
                )
            );
        }
        for (rel, bytes) in &after {
            if before.contains_key(rel) || rel.starts_with(".breaker/") {
                continue;
            }
            let s = String::from_utf8_lossy(bytes);
            assert!(
                s.trim().is_empty() || s.trim() == "{}",
                "{name}: leftover {rel}: {s:?}"
            );
        }
        // Uninstalling twice is harmless.
        let again = scaffold::uninstall(&root, false).unwrap();
        assert!(again.removed.is_empty(), "{name}: {again:?}");
    }
}

#[test]
fn block_helpers_round_trip() {
    let user = "# Mine\n\ntext\n";
    let block = format!("{BEGIN}\nours\n{END}\n");
    let with = scaffold::upsert_block(user, &block, BEGIN, END);
    assert!(with.starts_with(user));
    assert_eq!(
        scaffold::upsert_block(&with, &block, BEGIN, END),
        with,
        "idempotent"
    );
    assert_eq!(
        scaffold::remove_block(&with, BEGIN, END).as_deref(),
        Some(user)
    );
    assert_eq!(scaffold::remove_block(user, BEGIN, END), None);
    let crlf = "a\r\nb\r\n";
    let w = scaffold::upsert_block(crlf, &block, BEGIN, END);
    assert!(
        !w.replace("\r\n", "").contains('\n'),
        "CRLF preserved: {w:?}"
    );
    let merged = scaffold::merge_settings(None).unwrap();
    let v: Value = serde_json::from_str(&merged).unwrap();
    assert!(!our_hook_commands(&v).is_empty());
    assert_eq!(scaffold::unmerge_settings("{}\n").unwrap(), None);
    assert!(scaffold::unmerge_settings(&merged).unwrap().is_some());
}

// MARK: Through the binary

#[test]
fn binary_init_and_uninstall_match_the_library() {
    for name in ["empty", "existing"] {
        let (_t, lib_root) = checkout(name);
        scaffold::init(&opts(&lib_root, false)).unwrap();
        let (_t2, bin_root) = checkout(name);
        let bin = Bin::new();
        let o = bin.run(&bin_root, &[]);
        assert_eq!(o.code, 0, "{name}: `breaker` with no args scaffolds\n{o}");
        assert!(o.stderr.is_empty(), "{o}");
        assert_eq!(
            tree(&lib_root),
            tree(&bin_root),
            "{name}: binary and library agree"
        );
        let o = bin.run(&bin_root, &[]);
        assert_eq!(o.code, 0, "re-run is safe\n{o}");
        assert_eq!(tree(&lib_root), tree(&bin_root));
        let o = bin.run(&bin_root, &["uninstall"]);
        assert_eq!(o.code, 0, "{o}");
        assert!(!bin_root.join(".breaker/bin").exists());
    }
}

#[test]
fn binary_init_outside_git_is_a_clean_error() {
    init();
    let t = tempfile::tempdir().unwrap();
    let o = Bin::new().run(t.path(), &[]);
    assert_eq!(o.code, 1, "{o}");
    assert!(o.stderr.starts_with("breaker: "), "{o}");
    assert!(
        std::fs::read_dir(t.path()).unwrap().next().is_none(),
        "wrote nothing"
    );
}
