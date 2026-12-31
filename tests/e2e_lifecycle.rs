//! End to end: init → phase new → task new ×3 → plan publish → agents in two clones claim
//! and work → ready → merge → merge phase. Asserts the git history shape (phase branch: the
//! plan commit then one commit per task; main: a merge commit), labels and closed issues.
//!
//! `lifecycle_library` drives the public API against one FakeForge shared by both clones.
//! `lifecycle_cli` drives the real binary against the mock GitHub server.

mod support;

use std::sync::Arc;

use breaker::config::Config;
use breaker::forge::{FakeForge, Forge};
use breaker::merge;
use breaker::model::{IssueState, TaskStatus, LABEL_BREAKER, LABEL_PHASE, LABEL_TASK};
use breaker::workflow;
use support::*;

fn cfg() -> Config {
    Config {
        // A real gate: every landing runs it in the merge worktree.
        test_command: Some("test -f README.md".into()),
        ..Config::default()
    }
}

fn status_of(f: &FakeForge, issue: u64) -> Option<TaskStatus> {
    TaskStatus::from_labels(&labels_of(f, issue))
}

/// Commits the scaffold on main and pushes it (init itself never commits).
fn scaffold_and_push(root: &std::path::Path) {
    let r = breaker::scaffold::init(&breaker::scaffold::InitOptions {
        repo_root: root.to_path_buf(),
        checksums: None,
        dry_run: false,
    })
    .expect("scaffold init");
    assert!(!r.written.is_empty(), "init wrote nothing: {r:?}");
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "Add breaker"]);
    git(root, &["push", "-q", "origin", "main"]);
}

#[test]
fn lifecycle_library() {
    init();
    let w = World::new();
    let lead_dir = w.clone("alice");
    let bob_dir = w.clone("bob");
    scaffold_and_push(&lead_dir);
    git(&bob_dir, &["pull", "-q", "origin", "main"]);

    let fake = Arc::new(FakeForge::new("alice"));
    let forge: Arc<dyn Forge> = fake.clone();
    let c = cfg();

    // Planning (a person, in the primary checkout).
    let lead = ctx(&lead_dir, "alice/lead", forge.clone(), &c);
    workflow::ensure_labels(&lead).expect("ensure labels");
    for l in [LABEL_BREAKER, LABEL_PHASE, LABEL_TASK]
        .into_iter()
        .chain(TaskStatus::ALL.iter().map(|s| s.label()))
    {
        assert!(
            fake.labels_defined().iter().any(|d| d == l),
            "label {l} missing: {:?}",
            fake.labels_defined()
        );
    }
    let planned = plan_phase(
        &lead,
        "Auth",
        &[
            TaskSpec::new("Token model", &["src/auth/token.rs"]),
            TaskSpec::new("Login endpoint", &["src/auth/login.rs"]),
            TaskSpec::new("Refresh rotation", &["src/auth/refresh/"]).after(&["P01-T01"]),
        ],
    );
    assert_eq!(planned.phase, phase(1));
    assert_eq!(
        planned.tasks,
        vec![task("P01-T01"), task("P01-T02"), task("P01-T03")]
    );
    assert_eq!(planned.issues.len(), 3);
    assert!(
        planned.issues.windows(2).all(|p| p[0] < p[1]),
        "issues must be created in task order: {:?}",
        planned.issues
    );
    let branch = "phase/P01-auth";
    assert!(w.origin_has_branch(branch), "branches: {:?}", w.branches());
    assert_eq!(w.subjects(branch)[0], "Plan phase P01: Auth");

    // Milestone and tracking issue exist; task issues carry the breaker + task labels, open.
    assert_eq!(fake.milestones().len(), 1);
    assert!(fake.milestones()[0].2, "milestone open");
    let phase_issues = fake.list_issues(LABEL_PHASE).unwrap();
    assert_eq!(phase_issues.len(), 1);
    assert_eq!(phase_issues[0].title, "[P01] Auth");
    for (i, n) in planned.issues.iter().enumerate() {
        let iss = fake.get_issue(*n).unwrap();
        assert!(iss.labels.iter().any(|l| l == LABEL_BREAKER));
        assert!(iss.labels.iter().any(|l| l == LABEL_TASK));
        assert_eq!(status_of(&fake, *n), Some(TaskStatus::Open), "{iss:?}");
        assert!(iss.title.starts_with(&format!("[{}]", planned.tasks[i])));
        assert_eq!(iss.milestone, Some(fake.milestones()[0].0));
    }
    // The published plan has the issue numbers written back.
    let phases = breaker::plan::load(&lead_dir).unwrap();
    for (i, t) in planned.tasks.iter().enumerate() {
        assert_eq!(
            breaker::plan::find_task(&phases, *t).unwrap().issue,
            Some(planned.issues[i])
        );
    }

    // Two agents in two clones take the two available tasks, lowest number first.
    let a1 = ctx(&lead_dir, "alice/agent-1", forge.clone(), &c);
    let b1 = ctx(&bob_dir, "bob/agent-1", forge.clone(), &c);
    let got_a = workflow::next(&a1).expect("alice next");
    assert_eq!(got_a.task, task("P01-T01"));
    assert_eq!(got_a.branch, "task/P01-T01");
    assert!(got_a.worktree.starts_with(&lead_dir), "{got_a:?}");
    assert!(got_a.worktree.is_dir());
    let got_b = workflow::next(&b1).expect("bob next");
    assert_eq!(
        got_b.task,
        task("P01-T02"),
        "T03 depends on T01, so bob gets T02"
    );
    assert!(got_b.worktree.starts_with(&bob_dir));
    assert_eq!(status_of(&fake, got_a.issue), Some(TaskStatus::Claimed));
    assert_eq!(status_of(&fake, got_b.issue), Some(TaskStatus::Claimed));

    // A third agent finds nothing claimable (T03 waits on T01).
    let a2 = ctx(&lead_dir, "alice/agent-2", forge.clone(), &c);
    assert!(workflow::next(&a2).is_err(), "nothing should be claimable");

    // Work, then ready.
    do_work(
        &got_a,
        &[
            ("src/auth/token.rs", "pub struct Token;\n"),
            ("src/auth/token.rs", "pub struct Token(u64);\n"),
        ],
        "Added the token model.\n\nNotes for later.",
    );
    do_work(
        &got_b,
        &[("src/auth/login.rs", "pub fn login() {}\n")],
        "Added login.",
    );
    let wa = ctx_in(&got_a, &lead_dir, "alice/agent-1", forge.clone(), &c);
    let wb = ctx_in(&got_b, &bob_dir, "bob/agent-1", forge.clone(), &c);
    assert_eq!(workflow::current_task(&wa), Some(got_a.task));
    assert_eq!(workflow::ready(&wa).expect("ready a"), got_a.task);
    assert_eq!(workflow::ready(&wb).expect("ready b"), got_b.task);
    for (cl, title) in [(&got_a, "Token model"), (&got_b, "Login endpoint")] {
        assert_eq!(status_of(&fake, cl.issue), Some(TaskStatus::Ready));
        // Exactly one commit on top of the phase branch, with the contract's message shape.
        let tb = format!("task/{}", cl.task);
        assert!(w.origin_has_branch(&tb));
        let count = w.origin_git(&["rev-list", "--count", &format!("{branch}..{tb}")]);
        assert_eq!(count, "1", "{tb} must be squashed to one commit");
        let msg = w.origin_git(&["log", "-1", "--format=%B", &tb]);
        assert!(
            msg.starts_with(&format!("{title} ({}, #{})", cl.task, cl.issue)),
            "{msg}"
        );
        assert!(msg.contains(&format!("Breaker-Task: {}", cl.task)), "{msg}");
    }
    // Agents never push the phase branch or main.
    assert_eq!(w.subjects(branch)[0], "Plan phase P01: Auth");
    assert_eq!(w.subjects("main")[0], "Add breaker");

    // Dry run changes nothing.
    let before_labels: Vec<_> = planned
        .issues
        .iter()
        .map(|n| labels_of(&*fake, *n))
        .collect();
    let dry = merge::merge_ready(&lead, true).expect("dry run");
    assert!(dry.dry_run);
    assert_eq!(dry.landed, vec![got_a.task, got_b.task]);
    assert_eq!(w.subjects(branch)[0], "Plan phase P01: Auth");
    let after_labels: Vec<_> = planned
        .issues
        .iter()
        .map(|n| labels_of(&*fake, *n))
        .collect();
    assert_eq!(before_labels, after_labels);

    // Merge the ready tasks, in issue order.
    let rep = merge::merge_ready(&lead, false).expect("merge ready");
    assert_eq!(rep.landed, vec![got_a.task, got_b.task], "{rep:?}");
    assert!(rep.blocked.is_empty(), "{rep:?}");
    assert!(rep.pushed.iter().any(|b| b == branch), "{rep:?}");
    let subj = w.subjects(branch);
    assert_eq!(
        &subj[..3],
        &[
            format!("Login endpoint (P01-T02, #{})", got_b.issue),
            format!("Token model (P01-T01, #{})", got_a.issue),
            "Plan phase P01: Auth".to_string(),
        ]
    );
    for cl in [&got_a, &got_b] {
        assert_eq!(status_of(&fake, cl.issue), Some(TaskStatus::Merged));
        assert_eq!(fake.get_issue(cl.issue).unwrap().state, IssueState::Closed);
    }
    // The phase branch is linear: no merge commits.
    assert_eq!(
        w.origin_git(&[
            "rev-list",
            "--merges",
            "--count",
            &format!("main..{branch}")
        ]),
        "0"
    );

    // Phase merge refuses while T03 isn't merged.
    assert!(merge::merge_phase(&lead, planned.phase, false).is_err());

    // T03 is now unblocked.
    let a3 = ctx(&bob_dir, "bob/agent-2", forge.clone(), &c);
    git(&bob_dir, &["fetch", "-q", "origin"]);
    let got_c = workflow::next(&a3).expect("T03 claimable after T01 merged");
    assert_eq!(got_c.task, task("P01-T03"));
    do_work(
        &got_c,
        &[("src/auth/refresh/mod.rs", "pub fn rotate() {}\n")],
        "Rotation.",
    );
    let wc = ctx_in(&got_c, &bob_dir, "bob/agent-2", forge.clone(), &c);
    workflow::ready(&wc).expect("ready c");
    let rep = merge::merge_ready(&lead, false).expect("merge c");
    assert_eq!(rep.landed, vec![got_c.task]);

    // Merge the phase into main.
    let dry = merge::merge_phase(&lead, planned.phase, true).expect("phase dry run");
    assert!(dry.dry_run);
    assert_eq!(w.subjects("main")[0], "Add breaker");
    let rep = merge::merge_phase(&lead, planned.phase, false).expect("merge phase");
    assert!(rep.pushed.iter().any(|b| b == "main"), "{rep:?}");
    let head = w.origin_git(&["log", "-1", "--format=%s%n%P", "main"]);
    let mut lines = head.lines();
    assert_eq!(lines.next().unwrap(), format!("Merge branch '{branch}'"));
    assert_eq!(
        lines.next().unwrap().split_whitespace().count(),
        2,
        "phase lands as a merge commit"
    );
    // main's first-parent history: merge, scaffold, seed. Second parent: the 4 phase commits.
    assert_eq!(w.subjects("main").len(), 3);
    assert_eq!(
        w.origin_git(&["rev-list", "--count", "main^1..main^2"]),
        "4",
        "plan + one commit per task"
    );
    // Tracking issue and milestone closed.
    assert_eq!(phase_issues[0].state, IssueState::Open);
    assert_eq!(
        fake.get_issue(phase_issues[0].number).unwrap().state,
        IssueState::Closed
    );
    assert!(!fake.milestones()[0].2, "milestone closed");
    // The user's checkouts were never moved by merge.
    assert!(git(
        &lead_dir,
        &["status", "--porcelain", "--untracked-files=no"]
    )
    .is_empty());
}

#[test]
fn merge_blocks_a_failing_task_and_lands_the_rest() {
    init();
    let w = World::new();
    let lead_dir = w.clone("lead");
    let fake = Arc::new(FakeForge::new("lead"));
    let forge: Arc<dyn Forge> = fake.clone();
    // The gate fails if a file named BROKEN exists.
    let c = Config {
        test_command: Some("test ! -e BROKEN".into()),
        ..Config::default()
    };
    let lead = ctx(&lead_dir, "lead/human", forge.clone(), &c);
    workflow::ensure_labels(&lead).unwrap();
    let p = plan_phase(
        &lead,
        "Gate",
        &[
            TaskSpec::new("Good one", &["src/good.rs"]),
            TaskSpec::new("Bad one", &["BROKEN"]),
            TaskSpec::new("Good two", &["src/two.rs"]),
        ],
    );
    let mut claimed = vec![];
    for (i, n) in ["a/x", "b/x", "c/x"].iter().enumerate() {
        let cx = ctx(&lead_dir, n, forge.clone(), &c);
        let cl = workflow::next(&cx).unwrap();
        assert_eq!(cl.task, p.tasks[i]);
        claimed.push((n.to_string(), cl));
    }
    do_work(&claimed[0].1, &[("src/good.rs", "1\n")], "ok");
    do_work(&claimed[1].1, &[("BROKEN", "x\n")], "breaks the gate");
    do_work(&claimed[2].1, &[("src/two.rs", "2\n")], "ok");
    for (n, cl) in &claimed {
        workflow::ready(&ctx_in(cl, &lead_dir, n, forge.clone(), &c)).unwrap();
    }
    let rep = merge::merge_ready(&lead, false).unwrap();
    assert_eq!(rep.landed, vec![p.tasks[0], p.tasks[2]], "{rep:?}");
    assert_eq!(rep.blocked.len(), 1);
    assert_eq!(rep.blocked[0].0, p.tasks[1]);
    assert_eq!(
        TaskStatus::from_labels(&labels_of(&*fake, p.issues[1])),
        Some(TaskStatus::Blocked)
    );
    assert_eq!(fake.get_issue(p.issues[1]).unwrap().state, IssueState::Open);
    let reason = fake.list_comments(p.issues[1]).unwrap();
    assert!(
        reason.iter().any(|c| !c.body.starts_with('/')),
        "a blocked task gets a comment with the reason: {reason:?}"
    );
    let subj = w.subjects("phase/P01-gate");
    assert!(subj[0].starts_with("Good two"), "{subj:?}");
    assert!(subj[1].starts_with("Good one"), "{subj:?}");
    assert!(!subj.iter().any(|s| s.starts_with("Bad one")));
}

#[test]
fn merge_blocks_a_task_branch_with_more_than_one_commit() {
    init();
    let w = World::new();
    let lead_dir = w.clone("lead");
    let fake = Arc::new(FakeForge::new("lead"));
    let forge: Arc<dyn Forge> = fake.clone();
    let c = Config::default();
    let lead = ctx(&lead_dir, "lead/human", forge.clone(), &c);
    workflow::ensure_labels(&lead).unwrap();
    let p = plan_phase(&lead, "Shape", &[TaskSpec::new("Only", &["src/only.rs"])]);
    let cx = ctx(&lead_dir, "a/x", forge.clone(), &c);
    let cl = workflow::next(&cx).unwrap();
    do_work(&cl, &[("src/only.rs", "1\n")], "done");
    workflow::ready(&ctx_in(&cl, &lead_dir, "a/x", forge.clone(), &c)).unwrap();
    // Someone pushes an extra commit onto the task branch after ready.
    write(&cl.worktree.join("src/only.rs"), "2\n");
    git(&cl.worktree, &["commit", "-q", "-am", "sneaky"]);
    git(&cl.worktree, &["push", "-q", "origin", "HEAD:task/P01-T01"]);
    let rep = merge::merge_ready(&lead, false).unwrap();
    assert!(rep.landed.is_empty(), "{rep:?}");
    assert_eq!(rep.blocked.len(), 1);
    assert!(
        rep.blocked[0].1.contains("one commit"),
        "reason should say the branch must be one commit: {rep:?}"
    );
    assert_eq!(
        TaskStatus::from_labels(&labels_of(&*fake, p.issues[0])),
        Some(TaskStatus::Blocked)
    );
}

#[test]
fn ready_requires_an_outcome() {
    init();
    let w = World::new();
    let lead_dir = w.clone("lead");
    let fake = Arc::new(FakeForge::new("lead"));
    let forge: Arc<dyn Forge> = fake.clone();
    let c = Config::default();
    let lead = ctx(&lead_dir, "lead/human", forge.clone(), &c);
    workflow::ensure_labels(&lead).unwrap();
    let p = plan_phase(
        &lead,
        "Outcome",
        &[TaskSpec::new("Add thing", &["src/thing.rs"])],
    );
    let cl = workflow::next(&ctx(&lead_dir, "a/x", forge.clone(), &c)).unwrap();
    write(&cl.worktree.join("src/thing.rs"), "x\n");
    git(&cl.worktree, &["add", "-A"]);
    git(&cl.worktree, &["commit", "-q", "-m", "wip"]);
    let wx = ctx_in(&cl, &lead_dir, "a/x", forge.clone(), &c);
    assert!(workflow::ready(&wx).is_err(), "empty Outcome must refuse");
    assert_eq!(
        TaskStatus::from_labels(&labels_of(&*fake, p.issues[0])),
        Some(TaskStatus::Claimed)
    );
    assert!(!w.origin_has_branch("task/P01-T01"));
    // ready outside a task worktree is refused too.
    assert!(workflow::ready(&ctx(&lead_dir, "a/x", forge.clone(), &c)).is_err());
}

#[test]
fn handoff_lets_another_agent_continue_on_the_same_branch() {
    init();
    let w = World::new();
    let a_dir = w.clone("a");
    let b_dir = w.clone("b");
    let fake = Arc::new(FakeForge::new("lead"));
    let forge: Arc<dyn Forge> = fake.clone();
    let c = Config::default();
    let lead = ctx(&a_dir, "lead/human", forge.clone(), &c);
    workflow::ensure_labels(&lead).unwrap();
    let p = plan_phase(&lead, "Relay", &[TaskSpec::new("Baton", &["src/baton.rs"])]);
    let cl = workflow::next(&ctx(&a_dir, "a/one", forge.clone(), &c)).unwrap();
    write(&cl.worktree.join("src/baton.rs"), "half\n");
    git(&cl.worktree, &["add", "-A"]);
    git(&cl.worktree, &["commit", "-q", "-m", "half"]);
    git(&cl.worktree, &["push", "-q", "origin", "HEAD:task/P01-T01"]);
    let wa = ctx_in(&cl, &a_dir, "a/one", forge.clone(), &c);
    workflow::handoff(&wa, Some(agent("b/two")), "Half done; finish rotate().").unwrap();
    let st = breaker::claims::resolve(
        &fake.list_comments(p.issues[0]).unwrap(),
        breaker::clock::now(),
        breaker::claims::ClaimRules {
            expiry_secs: 4 * HOUR,
        },
    );
    assert_eq!(
        st.holder, None,
        "a handoff frees the task until the target claims"
    );
    let cb = workflow::claim(&ctx(&b_dir, "b/two", forge.clone(), &c), p.tasks[0]).unwrap();
    assert_eq!(
        read(&cb.worktree.join("src/baton.rs")),
        "half\n",
        "the new holder continues from the pushed task branch"
    );
}

// MARK: The same lifecycle through the real binary and the mock GitHub REST server

fn worktree_of(root: &std::path::Path, t: &str) -> std::path::PathBuf {
    root.join(".claude/worktrees").join(t)
}

#[test]
fn lifecycle_cli() {
    init();
    let mock = global_mock();
    let w = World::new();
    let token = mock_repo(&w);
    let slug = w.slug();
    let lead_dir = w.clone("alice");
    let bob_dir = w.clone("bob");
    let as_agent = |a: &str| {
        let mut b = Bin::new();
        b.github(mock, Some(&token)).agent(a);
        b
    };
    let human = as_agent("alice/human");

    // `breaker` scaffolds; a person commits it.
    human.run(&lead_dir, &[]).ok();
    git(&lead_dir, &["add", "-A"]);
    git(&lead_dir, &["commit", "-q", "-m", "Add breaker"]);
    git(&lead_dir, &["push", "-q", "origin", "main"]);
    git(&bob_dir, &["pull", "-q", "origin", "main"]);

    human.run(&lead_dir, &["phase", "new", "Auth"]).ok();
    for t in ["Token model", "Login endpoint", "Refresh rotation"] {
        human
            .run(&lead_dir, &["task", "new", t, "--phase", "P01"])
            .ok();
    }
    // An unfilled plan doesn't publish (lint), and says why.
    let o = human.run(&lead_dir, &["plan", "publish", "P01"]);
    assert_eq!(o.code, 1, "{o}");
    assert!(o.stderr.contains("Goal"), "{o}");
    fill_plan(
        &lead_dir,
        phase(1),
        "Auth",
        &[
            TaskSpec::new("Token model", &["src/auth/token.rs"]),
            TaskSpec::new("Login endpoint", &["src/auth/login.rs"]),
            TaskSpec::new("Refresh rotation", &["src/auth/refresh/"]).after(&["P01-T01"]),
        ],
    );
    human.run(&lead_dir, &["lint"]).ok();
    human.run(&lead_dir, &["plan", "publish", "P01"]).ok();
    let branch = "phase/P01-auth";
    assert_eq!(w.subjects(branch)[0], "Plan phase P01: Auth");
    let repo = mock.repo(&slug);
    let task_issues: Vec<_> = repo
        .issues
        .iter()
        .filter(|i| i.labels.iter().any(|l| l == "breaker:task"))
        .cloned()
        .collect();
    assert_eq!(task_issues.len(), 3);
    assert!(task_issues
        .iter()
        .all(|i| i.labels.iter().any(|l| l == "breaker:open")));
    assert_eq!(repo.milestones.len(), 1);

    // Two agents, two clones.
    let alice = as_agent("alice/agent-1");
    let bob = as_agent("bob/agent-1");
    alice.run(&lead_dir, &["next"]).ok();
    bob.run(&bob_dir, &["next"]).ok();
    let wa = worktree_of(&lead_dir, "P01-T01");
    let wb = worktree_of(&bob_dir, "P01-T02");
    assert!(wa.is_dir() && wb.is_dir());
    // Nothing else is claimable yet: T03 waits on T01.
    let o = as_agent("carol/agent-1").run(&bob_dir, &["next"]);
    assert_ne!(o.code, 0, "{o}");
    // status (from the local snapshot, after a sync) shows the owners.
    human.run(&lead_dir, &["sync"]).ok();
    let o = human.run(&lead_dir, &["status"]);
    o.ok();
    assert!(
        o.stdout.contains("alice/agent-1") && o.stdout.contains("bob/agent-1"),
        "{o}"
    );

    let claimed = |wt: &std::path::Path, t: &str, issue: u64| breaker::workflow::Claimed {
        task: task(t),
        issue,
        branch: format!("task/{t}"),
        worktree: wt.to_path_buf(),
    };
    do_work(
        &claimed(&wa, "P01-T01", task_issues[0].number),
        &[("src/auth/token.rs", "pub struct Token;\n")],
        "Token model.",
    );
    do_work(
        &claimed(&wb, "P01-T02", task_issues[1].number),
        &[("src/auth/login.rs", "pub fn login() {}\n")],
        "Login.",
    );
    alice.run(&wa, &["ready"]).ok();
    bob.run(&wb, &["ready"]).ok();
    for i in &task_issues[..2] {
        let now = mock.issue(&slug, i.number).unwrap();
        assert!(now.labels.iter().any(|l| l == "breaker:ready"), "{now:?}");
    }

    // Agents may not merge; a person does.
    let o = human.run(&lead_dir, &["merge", "--dry-run"]);
    o.ok();
    assert!(
        o.stdout.contains("P01-T01") && o.stdout.contains("P01-T02"),
        "{o}"
    );
    assert_eq!(
        w.subjects(branch)[0],
        "Plan phase P01: Auth",
        "dry run pushed nothing"
    );
    human.run(&lead_dir, &["merge"]).ok();
    let subj = w.subjects(branch);
    assert!(
        subj[0].starts_with("Login endpoint (P01-T02, #"),
        "{subj:?}"
    );
    assert!(subj[1].starts_with("Token model (P01-T01, #"), "{subj:?}");
    for i in &task_issues[..2] {
        let now = mock.issue(&slug, i.number).unwrap();
        assert!(!now.open, "landed issues close");
        assert!(now.labels.iter().any(|l| l == "breaker:merged"), "{now:?}");
    }

    // T03, then the phase.
    let carol = as_agent("carol/agent-1");
    carol.run(&bob_dir, &["next"]).ok();
    let wc = worktree_of(&bob_dir, "P01-T03");
    do_work(
        &claimed(&wc, "P01-T03", task_issues[2].number),
        &[("src/auth/refresh/mod.rs", "pub fn rotate() {}\n")],
        "Rotation.",
    );
    carol.run(&wc, &["ready"]).ok();
    human.run(&lead_dir, &["merge"]).ok();
    human.run(&lead_dir, &["merge", "P01"]).ok();
    let head = w.origin_git(&["log", "-1", "--format=%s%n%P", "main"]);
    assert!(
        head.starts_with(&format!("Merge branch '{branch}'")),
        "{head}"
    );
    assert_eq!(head.lines().nth(1).unwrap().split_whitespace().count(), 2);
    assert_eq!(
        w.origin_git(&["rev-list", "--count", "main^1..main^2"]),
        "4"
    );
    let repo = mock.repo(&slug);
    assert!(
        repo.issues.iter().filter(|i| !i.is_pr).all(|i| !i.open),
        "every issue closed"
    );
    assert!(repo.milestones.iter().all(|m| !m.open), "milestone closed");
}
