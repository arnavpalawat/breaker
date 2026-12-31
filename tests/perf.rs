//! Latency budgets for the hot path. Ignored by default (timing depends on the machine and
//! the build profile); run them in release:
//!
//!   cargo test --release --test perf -- --ignored --nocapture
//!
//! Budgets (PLAN.md "Testing strategy"): a hook call p95 < 10 ms with a 5,000-event store
//! and 200 tasks; hot store reads well under 1 ms. Override a budget for slow CI machines
//! with `BREAKER_PERF_SCALE=<factor>` (e.g. 3).

mod support;

use std::time::{Duration, Instant};

use breaker::hooks::{self, HookEnv, HookEvent};
use breaker::model::{
    ClaimState, Event, EventKind, PhaseId, PhaseView, TaskId, TaskStatus, TaskView,
};
use breaker::store::{Session, Snapshot, Store};
use support::*;

fn scale() -> f64 {
    std::env::var("BREAKER_PERF_SCALE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0)
}

fn budget(ms: f64) -> Duration {
    Duration::from_secs_f64(ms * scale() / 1000.0)
}

fn p95(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[(v.len() * 95 / 100).min(v.len() - 1)]
}

struct Big {
    _w: World,
    dir: std::path::PathBuf,
    store: Store,
}

/// A clone whose store holds `tasks` claimed tasks and `events` events, plus a live session.
fn big_store(tasks: u8, events: usize) -> Big {
    init();
    let w = World::new();
    let dir = w.clone("perf");
    let store = open_store(&dir);
    let mut tv = vec![];
    for p in 1..=((tasks as usize).div_ceil(50) as u8) {
        for t in 1..=50u8 {
            if tv.len() >= tasks as usize {
                break;
            }
            let id = TaskId {
                phase: PhaseId(p),
                task: t,
            };
            tv.push(TaskView {
                id,
                issue: tv.len() as u64 + 10,
                title: format!("Task {id}"),
                status: TaskStatus::Claimed,
                claim: ClaimState {
                    holder: Some(agent(&format!("other/agent-{}", t % 7))),
                    claim_comment: Some(1),
                    claimed_at: Some(T0),
                    last_activity: Some(T0),
                    expired_holder: None,
                },
                areas: vec![format!("src/p{p}/t{t}/"), format!("docs/p{p}-t{t}.md")],
                depends_on: vec![],
            });
        }
    }
    store
        .write_snapshot(&Snapshot {
            synced_at: T0,
            repo: Some(w.slug()),
            can_write: true,
            phases: (1..=4)
                .map(|p| PhaseView {
                    id: PhaseId(p),
                    title: format!("Phase {p}"),
                    branch: format!("phase/P0{p}-x"),
                    issue: Some(p as u64),
                    milestone: Some(p as u64),
                    open: true,
                })
                .collect(),
            tasks: tv,
        })
        .unwrap();
    let evs: Vec<Event> = (0..events)
        .map(|i| Event {
            id: format!("c{}", 10_000 + i),
            at: T0 + i as i64,
            agent: Some(agent(&format!("other/agent-{}", i % 7))),
            issue: Some(10 + (i % 200) as u64),
            task: None,
            kind: EventKind::Post,
            text: format!(
                "[other/agent-{}] progress note number {i} with some ordinary length text",
                i % 7
            ),
        })
        .collect();
    for chunk in evs.chunks(500) {
        store.append_events(chunk).unwrap();
    }
    store
        .put_session(&Session {
            id: "perf-session".into(),
            agent: agent("tester/perf-s"),
            worktree: dir.clone(),
            task: None,
            pid: std::process::id(),
            started_at: T0,
            kind: "claude".into(),
        })
        .unwrap();
    Big { _w: w, dir, store }
}

#[test]
#[ignore = "timing; run with --release -- --ignored"]
fn hook_post_tool_in_process_p95_under_10ms() {
    let b = big_store(200, 5000);
    let env = HookEnv {
        project_dir: Some(b.dir.clone()),
        now: T0 + 10_000,
        handle: "tester".into(),
        exe: None,
    };
    let payload = hook_fixture("post_tool_edit.json", &b.dir, "perf-session");
    // Quiet calls (nothing new) and calls with 3 new events to show are measured apart:
    // the second kind reads more (snapshot, digest) and must also stay in budget.
    let mut quiet = vec![];
    let mut busy = vec![];
    for i in 0..300 {
        let fresh = i % 10 == 0;
        if fresh {
            let evs: Vec<Event> = (0..3)
                .map(|k| Event {
                    id: format!("n{i}-{k}"),
                    at: T0,
                    agent: Some(agent("other/agent-1")),
                    issue: Some(10),
                    task: None,
                    kind: EventKind::Post,
                    text: "fresh".into(),
                })
                .collect();
            b.store.append_events(&evs).unwrap();
        }
        let t = Instant::now();
        let (out, code) = hooks::run(HookEvent::PostToolUse, &payload, &env);
        let d = t.elapsed();
        assert_eq!(code, 0);
        if fresh && i > 0 {
            assert!(out.contains("fresh"), "new events are shown: {out}");
            busy.push(d);
        } else if !fresh {
            quiet.push(d);
        }
    }
    let (pq, pb) = (p95(quiet), p95(busy));
    eprintln!("post-tool in-process p95: quiet = {pq:?}, with new events = {pb:?}");
    assert!(pq < budget(10.0), "quiet p95 {pq:?} over budget");
    assert!(pb < budget(10.0), "with-events p95 {pb:?} over budget");
}

#[test]
#[ignore = "timing; run with --release -- --ignored"]
fn hook_pre_tool_in_process_p95_under_10ms() {
    let b = big_store(200, 5000);
    let env = HookEnv {
        project_dir: Some(b.dir.clone()),
        now: T0 + 10_000,
        handle: "tester".into(),
        exe: None,
    };
    let payload = hook_fixture("pre_tool_write_free.json", &b.dir, "perf-session")
        .replace("src/free.rs", "src/p4/t50/deep/file.rs");
    let mut times = vec![];
    for _ in 0..300 {
        let t = Instant::now();
        let (out, _) = hooks::run(HookEvent::PreToolUse, &payload, &env);
        times.push(t.elapsed());
        assert!(
            out.contains("deny"),
            "the last task's area is guarded: {out}"
        );
    }
    let p = p95(times);
    eprintln!("pre-tool in-process p95 = {p:?}");
    assert!(p < budget(10.0), "p95 {p:?} over budget");
}

#[test]
#[ignore = "timing; run with --release -- --ignored"]
fn hook_binary_end_to_end_p95_under_10ms() {
    let b = big_store(200, 5000);
    let mut bin = Bin::new();
    bin.env("CLAUDE_PROJECT_DIR", b.dir.to_str().unwrap())
        .env("BREAKER_NOW", &(T0 + 10_000).to_string());
    let payload = hook_fixture("post_tool_edit.json", &b.dir, "perf-session");
    // Warm the page cache.
    for _ in 0..5 {
        bin.run_stdin(&b.dir, &["hook", "post-tool"], Some(payload.as_bytes()));
    }
    let mut times = vec![];
    for _ in 0..100 {
        let t = Instant::now();
        let o = bin.run_stdin(&b.dir, &["hook", "post-tool"], Some(payload.as_bytes()));
        times.push(t.elapsed());
        assert_eq!(o.code, 0);
    }
    let p = p95(times);
    eprintln!("post-tool via binary (incl. process spawn) p95 = {p:?}");
    assert!(p < budget(10.0), "p95 {p:?} over budget");
}

#[test]
#[ignore = "timing; run with --release -- --ignored"]
fn hot_store_reads_are_fast() {
    let b = big_store(200, 5000);
    let last = b.store.last_seq().unwrap();
    let mut snap_t = vec![];
    let mut tail_t = vec![];
    for _ in 0..300 {
        let t = Instant::now();
        let s = b.store.read_snapshot().unwrap();
        snap_t.push(t.elapsed());
        assert_eq!(s.tasks.len(), 200);
        let t = Instant::now();
        let (evs, hi) = b.store.events_after(last.saturating_sub(5)).unwrap();
        tail_t.push(t.elapsed());
        assert_eq!(hi, last);
        assert!(evs.len() <= 5);
    }
    let (ps, pt) = (p95(snap_t), p95(tail_t));
    eprintln!("read_snapshot p95 = {ps:?}, events_after(tail) p95 = {pt:?}");
    assert!(ps < budget(1.0), "snapshot read {ps:?}");
    assert!(pt < budget(5.0), "event tail read {pt:?}");
}

#[test]
fn big_store_stays_correct() {
    // Not timing: the same large store must still give correct answers (always runs).
    let b = big_store(120, 6000);
    let last = b.store.last_seq().unwrap();
    assert!(last >= 6000, "seq never resets: {last}");
    let (evs, hi) = b.store.events_after(0).unwrap();
    assert_eq!(hi, last);
    assert!(evs.len() <= 6000);
    assert!(
        evs.len() >= 2000,
        "rotation keeps at least the newest 2000: {}",
        evs.len()
    );
    assert!(evs.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(evs.last().unwrap().event.id, "c15999");
}
