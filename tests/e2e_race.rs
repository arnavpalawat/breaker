//! Claim races: 2–10 agents across clones racing for the same task, round after round.
//! Exactly one winner per round, every observer agrees on it, the winner's claim is the
//! earliest trusted `/claim` comment, and through the CLI the losers exit with code 3.

mod support;

use std::sync::{Arc, Barrier};

use breaker::claims::{self, BotCommand, ClaimRules};
use breaker::config::Config;
use breaker::error::Error;
use breaker::forge::{FakeForge, Forge};
use breaker::model::{Association, TaskId, TaskStatus};
use breaker::workflow;
use support::*;

const RULES: ClaimRules = ClaimRules {
    expiry_secs: 4 * HOUR,
};

struct Arena {
    _w: World,
    clones: Vec<std::path::PathBuf>,
    forge: Arc<dyn Forge>,
    cfg: Config,
    planned: Planned,
}

fn arena(n_tasks: usize, n_clones: usize, forge: Arc<dyn Forge>) -> Arena {
    let w = World::new();
    let clones: Vec<_> = (0..n_clones).map(|i| w.clone(&format!("c{i}"))).collect();
    let cfg = Config::default();
    let lead = ctx(&clones[0], "lead/human", forge.clone(), &cfg);
    workflow::ensure_labels(&lead).unwrap();
    let specs: Vec<TaskSpec> = (0..n_tasks)
        .map(|i| TaskSpec::new(&format!("Piece {i}"), &[&format!("src/piece{i}.rs")]))
        .collect();
    let planned = plan_phase(&lead, "Race", &specs);
    for c in &clones[1..] {
        git(c, &["fetch", "-q", "origin"]);
    }
    Arena {
        _w: w,
        clones,
        forge,
        cfg,
        planned,
    }
}

/// Runs one round: `agents` (name, clone index) claim `t` at the same instant.
/// Returns (winners, losers' errors).
fn race(a: &Arena, t: TaskId, agents: &[(String, usize)]) -> (Vec<String>, Vec<(String, Error)>) {
    let barrier = Arc::new(Barrier::new(agents.len()));
    let results: Vec<(String, Result<_, Error>)> = std::thread::scope(|s| {
        let hs: Vec<_> = agents
            .iter()
            .map(|(name, ci)| {
                let b = barrier.clone();
                let dir = a.clones[*ci].clone();
                let forge = a.forge.clone();
                let cfg = a.cfg.clone();
                s.spawn(move || {
                    let cx = ctx(&dir, name, forge, &cfg);
                    b.wait();
                    (name.clone(), workflow::claim(&cx, t))
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().expect("claim panicked"))
            .collect()
    });
    let mut wins = vec![];
    let mut losses = vec![];
    for (n, r) in results {
        match r {
            Ok(c) => {
                assert_eq!(c.task, t);
                assert!(c.worktree.is_dir());
                wins.push(n)
            }
            Err(e) => losses.push((n, e)),
        }
    }
    (wins, losses)
}

fn earliest_trusted_claim(comments: &[breaker::model::Comment]) -> Option<String> {
    comments
        .iter()
        .filter(|c| c.association.is_trusted())
        .find_map(|c| match claims::parse_command(&c.body) {
            Some(BotCommand::Claim(a)) => Some(a.to_string()),
            _ => None,
        })
}

#[test]
fn exactly_one_winner_per_round_from_2_to_10_agents() {
    init();
    let counts = [2usize, 3, 4, 5, 6, 7, 8, 9, 10];
    let fake = Arc::new(FakeForge::new("team"));
    let a = arena(counts.len(), 4, fake.clone());
    for (round, &n) in counts.iter().enumerate() {
        let t = a.planned.tasks[round];
        let issue = a.planned.issues[round];
        let agents: Vec<(String, usize)> = (0..n)
            .map(|i| (format!("r{round}/agent-{i}"), i % a.clones.len()))
            .collect();
        let (wins, losses) = race(&a, t, &agents);
        assert_eq!(
            wins.len(),
            1,
            "round {round} ({n} agents): winners {wins:?}, losers {losses:?}"
        );
        assert_eq!(losses.len(), n - 1);
        for (who, e) in &losses {
            assert!(
                matches!(e, Error::Conflict(_)),
                "{who} lost with {e:?}, expected Conflict"
            );
            assert!(
                e.to_string().contains(&wins[0]),
                "loss names the winner: {e}"
            );
        }
        // Every observer agrees: the comment history resolves to the winner, whose claim is
        // the earliest trusted /claim.
        let comments = fake.list_comments(issue).unwrap();
        let st = claims::resolve(&comments, breaker::clock::now(), RULES);
        assert_eq!(
            st.holder.as_ref().map(|h| h.to_string()),
            Some(wins[0].clone())
        );
        assert_eq!(earliest_trusted_claim(&comments), Some(wins[0].clone()));
        assert_eq!(
            TaskStatus::from_labels(&labels_of(&*fake, issue)),
            Some(TaskStatus::Claimed)
        );
        // Only the winner has a local task branch.
        let have: Vec<_> = a
            .clones
            .iter()
            .filter(|c| {
                git_raw(
                    c,
                    &[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/task/{t}"),
                    ],
                )
                .0 == 0
            })
            .collect();
        assert_eq!(have.len(), 1, "exactly one clone made task/{t}");
    }
}

#[test]
fn rerace_after_release_has_one_new_winner() {
    init();
    let fake = Arc::new(FakeForge::new("team"));
    let a = arena(1, 4, fake.clone());
    let t = a.planned.tasks[0];
    let (wins, _) = race(&a, t, &[("x/first".into(), 0), ("y/first".into(), 1)]);
    assert_eq!(wins.len(), 1);
    let winner_clone = if wins[0] == "x/first" { 0 } else { 1 };
    // The winner gives it back from its worktree.
    let wt = a.clones[winner_clone]
        .join(".claude/worktrees")
        .join(t.to_string());
    let wctx = ctx_at(
        &wt,
        &a.clones[winner_clone],
        &wins[0],
        a.forge.clone(),
        &a.cfg,
    );
    workflow::release(&wctx).expect("release");
    let st = claims::resolve(
        &fake.list_comments(a.planned.issues[0]).unwrap(),
        breaker::clock::now(),
        RULES,
    );
    assert_eq!(st.holder, None);
    // Agents in the other clones race for it again; repeat a few times.
    let others: Vec<usize> = (0..4).filter(|c| *c != winner_clone).collect();
    let agents: Vec<(String, usize)> = others
        .iter()
        .enumerate()
        .map(|(i, c)| (format!("z/second-{i}"), *c))
        .collect();
    let (wins2, losses2) = race(&a, t, &agents);
    assert_eq!(wins2.len(), 1, "{wins2:?} {losses2:?}");
    assert_ne!(wins2[0], wins[0]);
    let st = claims::resolve(
        &fake.list_comments(a.planned.issues[0]).unwrap(),
        breaker::clock::now(),
        RULES,
    );
    assert_eq!(st.holder.unwrap().to_string(), wins2[0]);
}

#[test]
fn outsider_claims_never_win_a_race() {
    init();
    let fake = Arc::new(FakeForge::new("team"));
    let a = arena(1, 2, fake.clone());
    let issue = a.planned.issues[0];
    let now = breaker::clock::now();
    fake.comment_as(
        issue,
        "stranger",
        Association::None,
        now - 10,
        "/claim evil/agent",
    );
    fake.comment_as(
        issue,
        "drive-by",
        Association::Contributor,
        now - 5,
        "/claim evil/two",
    );
    let (wins, losses) = race(
        &a,
        a.planned.tasks[0],
        &[("good/one".into(), 0), ("good/two".into(), 1)],
    );
    assert_eq!(wins.len(), 1, "{losses:?}");
    assert!(wins[0].starts_with("good/"));
}

#[test]
fn an_expired_claim_can_be_taken_over() {
    init();
    let fake = Arc::new(FakeForge::new("team"));
    let a = arena(1, 2, fake.clone());
    let issue = a.planned.issues[0];
    let now = breaker::clock::now();
    fake.comment_as(
        issue,
        "team",
        Association::Owner,
        now - 5 * HOUR,
        "/claim old/agent",
    );
    let (wins, losses) = race(&a, a.planned.tasks[0], &[("new/agent".into(), 1)]);
    assert_eq!(wins, vec!["new/agent".to_string()], "{losses:?}");
    // A live claim cannot be taken over.
    let (wins, losses) = race(&a, a.planned.tasks[0], &[("late/agent".into(), 0)]);
    assert!(wins.is_empty());
    assert!(matches!(losses[0].1, Error::Conflict(_)));
}

// MARK: Through the CLI, against the mock GitHub

#[test]
fn cli_losers_exit_with_code_3() {
    init();
    let mock = global_mock();
    let w = World::new();
    let token = mock_repo(&w);
    let clones: Vec<_> = (0..3).map(|i| w.clone(&format!("cli{i}"))).collect();
    let forge = github_forge(&w, Some(&token));
    let cfg = Config::default();
    let lead = ctx(&clones[0], "lead/human", forge.clone(), &cfg);
    workflow::ensure_labels(&lead).unwrap();
    let rounds = [2usize, 4, 6];
    let specs: Vec<TaskSpec> = (0..rounds.len())
        .map(|i| TaskSpec::new(&format!("Cli piece {i}"), &[&format!("src/cli{i}.rs")]))
        .collect();
    let planned = plan_phase(&lead, "Cli race", &specs);
    for c in &clones {
        git(c, &["fetch", "-q", "origin"]);
    }
    for (round, &n) in rounds.iter().enumerate() {
        let t = planned.tasks[round].to_string();
        let children: Vec<_> = (0..n)
            .map(|i| {
                let mut bin = Bin::new();
                bin.github(mock, Some(&token))
                    .agent(&format!("r{round}/cli-{i}"));
                let dir = clones[i % clones.len()].clone();
                let child = bin
                    .command(&dir, &["claim", &t])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                    .expect("spawn");
                (bin, child)
            })
            .collect();
        let outs: Vec<Out> = children
            .into_iter()
            .map(|(_bin, c)| {
                let o = c.wait_with_output().unwrap();
                Out {
                    code: o.status.code().unwrap_or(-1),
                    stdout: String::from_utf8_lossy(&o.stdout).into(),
                    stderr: String::from_utf8_lossy(&o.stderr).into(),
                }
            })
            .collect();
        let winners = outs.iter().filter(|o| o.code == 0).count();
        let all: String = outs
            .iter()
            .map(|o| o.to_string())
            .collect::<Vec<_>>()
            .join("\n====\n");
        assert_eq!(winners, 1, "round {round}: exactly one winner\n{all}");
        for o in outs.iter().filter(|o| o.code != 0) {
            assert_eq!(o.code, 3, "a lost claim exits 3\n{o}");
            assert!(o.stderr.starts_with("breaker: "), "{o}");
        }
        let comments = forge.list_comments(planned.issues[round]).unwrap();
        let st = claims::resolve(&comments, breaker::clock::now(), RULES);
        assert!(st.holder.is_some());
        assert_eq!(
            earliest_trusted_claim(&comments),
            st.holder.map(|h| h.to_string())
        );
    }
}
