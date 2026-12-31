//! Degraded modes: no credential (read-only), the network failing in the middle of a sync,
//! and the outbox flushing later. Also the credential search order.

mod support;

use std::sync::atomic::Ordering;
use std::sync::Arc;

use breaker::config::Config;
use breaker::error::Error;
use breaker::forge::auth::{self, Source};
use breaker::forge::{FakeForge, Forge};
use breaker::git::Git;
use breaker::model::TaskStatus;
use breaker::store::OutboxItem;
use breaker::{sync, workflow};
use support::*;

struct Repo {
    _w: World,
    dir: std::path::PathBuf,
    fake: Arc<FakeForge>,
    cfg: Config,
    planned: Planned,
}

fn repo() -> Repo {
    init();
    let w = World::new();
    let dir = w.clone("lead");
    let fake = Arc::new(FakeForge::new("lead"));
    let cfg = Config::default();
    let lead = ctx(&dir, "lead/human", fake.clone(), &cfg);
    workflow::ensure_labels(&lead).unwrap();
    let planned = plan_phase(
        &lead,
        "Offline",
        &[
            TaskSpec::new("One", &["src/one.rs"]),
            TaskSpec::new("Two", &["src/two.rs"]),
        ],
    );
    Repo {
        _w: w,
        dir,
        fake,
        cfg,
        planned,
    }
}

fn read_only(r: &Repo) -> Arc<dyn Forge> {
    Arc::new(ReadOnlyForge(r.fake.clone()))
}

#[test]
fn read_only_sync_sees_everything_and_says_so() {
    let r = repo();
    let ro = read_only(&r);
    let store = open_store(&r.dir);
    let phases = breaker::plan::load(&r.dir).unwrap();
    let rep = sync_retry(&*ro, &store, &phases, &r.cfg, breaker::clock::now()).unwrap();
    assert!(rep.read_only, "{rep:?}");
    assert_eq!(rep.tasks, 2);
    let snap = store.read_snapshot().unwrap();
    assert!(!snap.can_write);
    assert_eq!(snap.tasks.len(), 2);
    assert_eq!(snap.phases.len(), 1);
}

#[test]
fn read_only_cannot_claim_and_posts_nothing() {
    let r = repo();
    let ro = read_only(&r);
    let cx = ctx(&r.dir, "lead/agent-1", ro.clone(), &r.cfg);
    let e = workflow::claim(&cx, r.planned.tasks[0]).unwrap_err();
    assert!(
        matches!(e, Error::Auth(_)),
        "claiming read-only is an Auth error: {e:?}"
    );
    let msg = e.to_string();
    assert!(
        msg.contains("GITHUB_TOKEN") || msg.contains("token"),
        "names the fix: {msg}"
    );
    assert!(workflow::next(&cx).is_err());
    assert!(r
        .fake
        .list_comments(r.planned.issues[0])
        .unwrap()
        .is_empty());
    assert_eq!(
        TaskStatus::from_labels(&labels_of(&*r.fake, r.planned.issues[0])),
        Some(TaskStatus::Open)
    );
    // No worktree was created for a claim that never happened.
    assert!(!r.dir.join(".claude/worktrees/P01-T01").exists());
}

#[test]
fn read_only_posts_queue_and_flush_when_a_credential_appears() {
    let r = repo();
    // Claim with a credential, then lose it (token expired, different shell...).
    let cx = ctx(&r.dir, "lead/agent-1", r.fake.clone(), &r.cfg);
    let got = workflow::next(&cx).unwrap();
    let ro = read_only(&r);
    let wx = ctx_at(&got.worktree, &r.dir, "lead/agent-1", ro.clone(), &r.cfg);
    let before = r.fake.list_comments(got.issue).unwrap().len();
    workflow::post(&wx, "first note", false).expect("queued, not failed");
    workflow::post(&wx, "second note", true).expect("queued, not failed");
    assert_eq!(r.fake.list_comments(got.issue).unwrap().len(), before);

    let store = open_store(&r.dir);
    let phases = breaker::plan::load(&r.dir).unwrap();
    // Syncing read-only doesn't flush.
    let rep = sync_retry(&*ro, &store, &phases, &r.cfg, breaker::clock::now()).unwrap();
    assert_eq!(rep.posted, 0);
    // With a credential, the outbox flushes in order.
    let rep = sync_retry(&*r.fake, &store, &phases, &r.cfg, breaker::clock::now()).unwrap();
    assert_eq!(rep.posted, 2, "{rep:?}");
    let cs = r.fake.list_comments(got.issue).unwrap();
    let tail: Vec<_> = cs[before..].iter().map(|c| c.body.clone()).collect();
    assert_eq!(tail.len(), 2, "{tail:?}");
    assert!(
        tail[0].starts_with("[lead/agent-1]") && tail[0].contains("first note"),
        "{tail:?}"
    );
    assert!(tail[1].contains("second note"), "{tail:?}");
    assert!(store.outbox_take().unwrap().is_empty());
}

#[test]
fn failed_flushes_go_back_in_order_and_flush_later() {
    let r = repo();
    let store = open_store(&r.dir);
    let issue = r.planned.issues[0];
    for i in 0..3 {
        store
            .outbox_push(OutboxItem {
                id: format!("o{i}"),
                issue,
                body: format!("[lead/agent-1] queued {i}"),
                queued_at: T0 + i,
            })
            .unwrap();
    }
    let phases = breaker::plan::load(&r.dir).unwrap();
    r.fake.fail_writes(Some(503));
    let rep = sync_retry(&*r.fake, &store, &phases, &r.cfg, breaker::clock::now())
        .expect("a failing flush does not fail the sync");
    assert_eq!(rep.posted, 0);
    let back = store.outbox_take().unwrap();
    assert_eq!(
        back.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
        ["o0", "o1", "o2"],
        "failed items go back in order"
    );
    for o in back {
        store.outbox_push(o).unwrap();
    }
    r.fake.fail_writes(None);
    let rep = sync_retry(&*r.fake, &store, &phases, &r.cfg, breaker::clock::now()).unwrap();
    assert_eq!(rep.posted, 3);
    let bodies: Vec<_> = r
        .fake
        .list_comments(issue)
        .unwrap()
        .into_iter()
        .map(|c| c.body)
        .collect();
    assert_eq!(
        bodies,
        [
            "[lead/agent-1] queued 0",
            "[lead/agent-1] queued 1",
            "[lead/agent-1] queued 2"
        ]
    );
    // A second sync doesn't post them again.
    let rep = sync_retry(&*r.fake, &store, &phases, &r.cfg, breaker::clock::now()).unwrap();
    assert_eq!(rep.posted, 0);
    assert_eq!(r.fake.list_comments(issue).unwrap().len(), 3);
}

#[test]
fn network_failure_mid_sync_keeps_the_last_good_snapshot() {
    let r = repo();
    let store = open_store(&r.dir);
    let phases = breaker::plan::load(&r.dir).unwrap();
    let flaky = Arc::new(FlakyForge::new(r.fake.clone()));
    sync_retry(&*flaky, &store, &phases, &r.cfg, T0).unwrap();
    let good = store.read_snapshot().unwrap();
    assert_eq!(good.synced_at, T0);
    store
        .outbox_push(OutboxItem {
            id: "keep".into(),
            issue: r.planned.issues[0],
            body: "[lead/agent-1] survive".into(),
            queued_at: T0,
        })
        .unwrap();
    flaky.fail_reads.store(true, Ordering::SeqCst);
    let res = sync_retry(&*flaky, &store, &phases, &r.cfg, T0 + 100);
    assert!(
        res.is_err() || res.as_ref().is_ok_and(|r| r.tasks == 0 || r.skipped),
        "{res:?}"
    );
    let after = store.read_snapshot().unwrap();
    assert_eq!(
        after, good,
        "a failed sync must not replace the snapshot with a partial one"
    );
    // The queued post was neither lost nor duplicated (sync may flush before it reads).
    flaky.fail_reads.store(false, Ordering::SeqCst);
    sync_retry(&*flaky, &store, &phases, &r.cfg, T0 + 200).unwrap();
    assert_eq!(store.read_snapshot().unwrap().synced_at, T0 + 200);
    let posted = r
        .fake
        .list_comments(r.planned.issues[0])
        .unwrap()
        .into_iter()
        .filter(|c| c.body.contains("survive"))
        .count();
    assert_eq!(posted, 1, "posted exactly once");
    assert!(store.outbox_take().unwrap().is_empty());
}

#[test]
fn concurrent_syncs_skip_instead_of_colliding() {
    let r = repo();
    let store = open_store(&r.dir);
    let phases = breaker::plan::load(&r.dir).unwrap();
    let _held = store.try_lock("sync").unwrap().expect("lock free");
    let rep = sync::sync(&*r.fake, &store, &phases, &r.cfg, T0).unwrap();
    assert!(rep.skipped, "{rep:?}");
}

#[test]
fn mock_github_drop_mid_sync_then_recover() {
    init();
    let mock = global_mock();
    let w = World::new();
    let token = mock_repo(&w);
    let dir = w.clone("lead");
    let gh = github_forge(&w, Some(&token));
    let cfg = Config::default();
    let lead = ctx(&dir, "lead/human", gh.clone(), &cfg);
    workflow::ensure_labels(&lead).unwrap();
    let p = plan_phase(
        &lead,
        "Wire",
        &[TaskSpec::new("A", &["a.rs"]), TaskSpec::new("B", &["b.rs"])],
    );
    mock.comment_as(
        &w.slug(),
        p.issues[0],
        "team",
        "OWNER",
        None,
        "/claim lead/agent-1",
    );
    let store = open_store(&dir);
    let phases = breaker::plan::load(&dir).unwrap();
    sync_retry(&*gh, &store, &phases, &cfg, T0).unwrap();
    let good = store.read_snapshot().unwrap();
    // The connection drops while listing comments.
    mock.fault(
        Some("GET"),
        &format!("/repos/{}/issues/{}/comments", w.slug(), p.issues[1]),
        FaultKind::Drop,
        10,
    );
    mock.comment_as(
        &w.slug(),
        p.issues[1],
        "team",
        "OWNER",
        None,
        "/claim lead/agent-2",
    );
    let res = sync_retry(&*gh, &store, &phases, &cfg, T0 + 50);
    let after = store.read_snapshot().unwrap();
    match res {
        Err(_) => assert_eq!(after, good, "failed sync left the snapshot alone"),
        Ok(_) => {
            // Skipping the bad issue is allowed, but the good data must still be right.
            let t1 = after.tasks.iter().find(|t| t.issue == p.issues[0]).unwrap();
            assert_eq!(t1.claim.holder.as_ref().unwrap().as_str(), "lead/agent-1");
        }
    }
    mock.clear_faults(&w.slug());
    sync_retry(&*gh, &store, &phases, &cfg, T0 + 100).unwrap();
    let snap = store.read_snapshot().unwrap();
    let t2 = snap.tasks.iter().find(|t| t.issue == p.issues[1]).unwrap();
    assert_eq!(t2.claim.holder.as_ref().unwrap().as_str(), "lead/agent-2");
}

// MARK: Credential search

#[test]
fn credential_order_env_first() {
    init();
    let w = World::new();
    let dir = w.clone("cred");
    let g = Git::new(&dir);
    let env = |pairs: &'static [(&'static str, &'static str)]| {
        move |k: &str| {
            pairs
                .iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    };
    let c = auth::find(
        &g,
        "github.com",
        &env(&[
            ("GH_TOKEN", "c"),
            ("GITHUB_TOKEN", "b"),
            ("BREAKER_TOKEN", "a"),
        ]),
    )
    .unwrap();
    assert_eq!((c.token.as_str(), c.source), ("a", Source::Env));
    let c = auth::find(
        &g,
        "github.com",
        &env(&[("GH_TOKEN", "c"), ("GITHUB_TOKEN", " b \n")]),
    )
    .unwrap();
    assert_eq!(c.token, "b", "trimmed");
    let c = auth::find(
        &g,
        "github.com",
        &env(&[("GH_TOKEN", "c"), ("BREAKER_TOKEN", "   ")]),
    )
    .unwrap();
    assert_eq!(c.token, "c", "blank values are skipped");
    // Debug never shows the token.
    assert!(!format!("{c:?}").contains("\"c\""));
}

#[test]
fn credential_from_git_helper_without_prompting() {
    init();
    let w = World::new();
    let dir = w.clone("helper");
    git(
        &dir,
        &[
            "config",
            "credential.helper",
            "!f() { test \"$1\" = get && echo username=x-access-token && echo password=from-helper-123; }; f",
        ],
    );
    let none = |_: &str| None;
    let started = std::time::Instant::now();
    let c = auth::find(&Git::new(&dir), "github.com", &none).expect("helper credential");
    assert_eq!(c.token, "from-helper-123");
    assert_eq!(c.source, Source::GitCredential);
    assert!(started.elapsed().as_secs() < 5, "never waits on a prompt");
}

// MARK: Through the binary

fn published(mock: &MockGitHub) -> (World, std::path::PathBuf, Planned, String) {
    let w = World::new();
    let token = mock_repo(&w);
    let dir = w.clone("lead");
    let gh = github_forge(&w, Some(&token));
    let cfg = Config::default();
    let lead = ctx(&dir, "lead/human", gh, &cfg);
    workflow::ensure_labels(&lead).unwrap();
    let p = plan_phase(&lead, "Bin", &[TaskSpec::new("Only", &["only.rs"])]);
    let _ = mock;
    (w, dir, p, token)
}

#[test]
fn binary_without_credential_is_read_only() {
    init();
    let mock = global_mock();
    let (_w, dir, _p, _token) = published(mock);
    let reader = _w.clone("reader");
    let mut bin = Bin::new();
    bin.github(mock, None).agent("reader/agent-1");
    let o = bin.run(&reader, &["sync"]);
    assert_eq!(o.code, 0, "sync works read-only (public reads)\n{o}");
    let o = bin.run(&reader, &["status"]);
    assert_eq!(o.code, 0, "status works read-only\n{o}");
    assert!(o.stdout.contains("P01"), "{o}");
    let o = bin.run(&reader, &["claim", "P01-T01"]);
    assert_eq!(
        o.code, 1,
        "claiming without a credential is an error, not a lost race\n{o}"
    );
    assert!(o.stderr.starts_with("breaker: "), "{o}");
    assert!(o.stderr.contains("GITHUB_TOKEN"), "names the fix\n{o}");
    let o = bin.run(&reader, &["doctor"]);
    let all = format!("{}{}", o.stdout, o.stderr);
    assert!(all.to_lowercase().contains("read-only"), "{o}");
    assert!(all.contains("GITHUB_TOKEN"), "{o}");
    let _ = dir;
}

#[test]
fn binary_never_prints_the_token() {
    init();
    let mock = global_mock();
    let (_w, dir, _p, token) = published(mock);
    let bad = "ghp_ThisIsNotARealTokenButLooksLikeOne0001";
    for t in [bad, token.as_str()] {
        let mut bin = Bin::new();
        bin.github(mock, Some(t)).agent("lead/agent-1");
        for args in [
            vec!["status"],
            vec!["doctor"],
            vec!["sync"],
            vec!["claim", "P01-T01"],
            vec!["post", "hello"],
        ] {
            let o = bin.run(&dir, &args);
            assert!(
                !o.stdout.contains(t) && !o.stderr.contains(t),
                "{args:?} leaked the token\n{o}"
            );
        }
    }
    // And no request ever carried it in a URL or body.
    for r in mock.requests() {
        assert!(!r.target.contains(bad) && !r.body.contains(bad), "{r:?}");
    }
}

#[test]
fn binary_with_api_down_fails_fast_without_hanging() {
    init();
    let w = World::new();
    let dir = w.clone("lead");
    let mut bin = Bin::new();
    // Port 9 (discard) is closed on test machines: connection refused.
    bin.env("BREAKER_API_URL", "http://127.0.0.1:9")
        .env("BREAKER_TOKEN", "ghp_x")
        .agent("lead/agent-1");
    let started = std::time::Instant::now();
    let o = bin.run(&dir, &["sync"]);
    assert!(started.elapsed().as_secs() < 20, "fails within timeouts");
    assert_ne!(o.code, 0, "{o}");
    assert!(o.stderr.starts_with("breaker: "), "{o}");
    // The quiet background form says nothing and never fails loudly.
    let o = bin.run(&dir, &["sync", "--quiet"]);
    assert!(o.stdout.is_empty(), "{o}");
}
