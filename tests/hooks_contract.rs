//! The Claude Code hook contract, through the real binary: `breaker hook <event>` with
//! recorded payloads (tests/fixtures/hooks/). Hooks must always exit 0, never write to
//! stderr, print nothing on bad input, and print only the documented JSON shapes.

mod support;

use std::path::Path;

use breaker::model::{
    AgentId, ClaimState, Event, EventKind, PhaseId, PhaseView, TaskStatus, TaskView,
};
use breaker::sanitize::UNTRUSTED_HEADER;
use breaker::store::{Snapshot, Store};
use serde_json::Value;
use support::*;

const EVENTS: [&str; 5] = [
    "session-start",
    "pre-tool",
    "post-tool",
    "stop",
    "session-end",
];

fn hook(bin: &Bin, cwd: &Path, event: &str, input: &[u8]) -> Out {
    bin.run_stdin(cwd, &["hook", event], Some(input))
}

/// Exit 0, nothing on stderr; returns the parsed stdout (None when empty).
fn quiet_ok(o: &Out) -> Option<Value> {
    assert_eq!(o.code, 0, "hooks always exit 0\n{o}");
    assert!(o.stderr.is_empty(), "hooks never write to stderr\n{o}");
    let s = o.stdout.trim();
    if s.is_empty() {
        return None;
    }
    Some(serde_json::from_str(s).unwrap_or_else(|e| panic!("stdout is not JSON ({e})\n{o}")))
}

fn claimed(id: &str, issue: u64, holder: &str, areas: &[&str]) -> TaskView {
    TaskView {
        id: task(id),
        issue,
        title: format!("Task {id}"),
        status: TaskStatus::Claimed,
        claim: ClaimState {
            holder: Some(agent(holder)),
            claim_comment: Some(issue * 10),
            claimed_at: Some(T0),
            last_activity: Some(T0),
            expired_holder: None,
        },
        areas: areas.iter().map(|a| a.to_string()).collect(),
        depends_on: vec![],
    }
}

fn event(id: &str, who: &str, kind: EventKind, text: &str) -> Event {
    Event {
        id: id.into(),
        at: T0,
        agent: Some(agent(who)),
        issue: Some(11),
        task: Some(task("P01-T01")),
        kind,
        text: text.into(),
    }
}

/// A clone whose store says: P01-T01 (areas src/auth/) is held by other/agent.
struct Fixture {
    _w: World,
    dir: std::path::PathBuf,
    store: Store,
    bin: Bin,
}

fn fixture() -> Fixture {
    init();
    let w = World::new();
    let dir = w.clone("alice");
    let store = open_store(&dir);
    store
        .write_snapshot(&Snapshot {
            synced_at: T0,
            repo: Some(w.slug()),
            can_write: true,
            phases: vec![PhaseView {
                id: PhaseId(1),
                title: "Auth".into(),
                branch: "phase/P01-auth".into(),
                issue: Some(10),
                milestone: Some(1),
                open: true,
            }],
            tasks: vec![
                claimed("P01-T01", 11, "other/agent", &["src/auth/", "docs/auth.md"]),
                TaskView {
                    status: TaskStatus::Open,
                    claim: ClaimState::free(),
                    ..claimed("P01-T03", 13, "x/y", &["src/free.rs"])
                },
            ],
        })
        .unwrap();
    let mut bin = Bin::new();
    bin.env("BREAKER_NOW", &(T0 + 60).to_string())
        .env("CLAUDE_PROJECT_DIR", dir.to_str().unwrap());
    Fixture {
        _w: w,
        dir,
        store,
        bin,
    }
}

fn start_session(f: &Fixture, session: &str) -> AgentId {
    let o = hook(
        &f.bin,
        &f.dir,
        "session-start",
        hook_fixture("session_start.json", &f.dir, session).as_bytes(),
    );
    let v = quiet_ok(&o).expect("SessionStart injects a briefing");
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"], "SessionStart",
        "{v}"
    );
    let s = f
        .store
        .session(session)
        .unwrap()
        .expect("SessionStart registers the session");
    s.agent
}

fn deny_reason(v: &Option<Value>) -> Option<String> {
    let v = v.as_ref()?;
    let h = &v["hookSpecificOutput"];
    if h["permissionDecision"] == "deny" {
        assert_eq!(h["hookEventName"], "PreToolUse", "{v}");
        Some(
            h["permissionDecisionReason"]
                .as_str()
                .expect("deny has a reason")
                .to_string(),
        )
    } else {
        None
    }
}

// MARK: Garbage never hurts

fn garbage_inputs() -> Vec<Vec<u8>> {
    let mut deep = "[".repeat(20_000);
    deep.push_str(&"]".repeat(20_000));
    vec![
        b"".to_vec(),
        b"{".to_vec(),
        b"null".to_vec(),
        b"[]".to_vec(),
        b"42".to_vec(),
        b"\"just a string\"".to_vec(),
        b"{}".to_vec(),
        vec![0xff, 0xfe, 0x00, 0x80, 0xc3],
        b"{\"tool_input\": 5, \"tool_name\": [1], \"cwd\": {\"a\": null}}".to_vec(),
        b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Edit\",\"tool_input\":{\"file_path\":null}}".to_vec(),
        b"{\"hook_event_name\":\"PreToolUse\",\"tool_name\":\"Bash\",\"tool_input\":{\"command\":12}}".to_vec(),
        b"{\"session_id\":\"\\u0000\\u202e../../etc\",\"cwd\":\"/nonexistent/\\u0000\"}".to_vec(),
        deep.into_bytes(),
        vec![b'a'; 2 * 1024 * 1024],
    ]
}

#[test]
fn garbage_input_never_fails_or_prints() {
    let f = fixture();
    for ev in EVENTS {
        for (i, g) in garbage_inputs().iter().enumerate() {
            let o = hook(&f.bin, &f.dir, ev, g);
            let v = quiet_ok(&o);
            // Bad input yields no decision. (A briefing for SessionStart is allowed only if
            // the payload parsed, which none of these do.)
            assert!(v.is_none(), "{ev} garbage #{i} printed {v:?}");
        }
    }
}

#[test]
fn outside_a_git_repo_hooks_are_silent() {
    init();
    let dir = tempfile::tempdir().unwrap();
    let mut bin = Bin::new();
    bin.env("CLAUDE_PROJECT_DIR", dir.path().to_str().unwrap());
    for (ev, fx) in [
        ("session-start", "session_start.json"),
        ("pre-tool", "pre_tool_edit_claimed.json"),
        ("pre-tool", "pre_tool_bash_push_main.json"),
        ("post-tool", "post_tool_edit.json"),
        ("stop", "stop.json"),
        ("session-end", "session_end.json"),
    ] {
        let o = hook(
            &bin,
            dir.path(),
            ev,
            hook_fixture(fx, dir.path(), "s-out").as_bytes(),
        );
        // Not a breaker repo: no store, nothing to say. Never an error.
        let v = quiet_ok(&o);
        assert!(deny_reason(&v).is_none(), "{ev}/{fx}: {v:?}");
    }
}

#[test]
fn a_repo_without_a_store_is_fail_open() {
    init();
    let w = World::new();
    let dir = w.clone("solo");
    let bin = Bin::new();
    let o = hook(
        &bin,
        &dir,
        "pre-tool",
        hook_fixture("pre_tool_edit_claimed.json", &dir, "s1").as_bytes(),
    );
    assert!(deny_reason(&quiet_ok(&o)).is_none());
}

#[test]
fn a_corrupt_store_is_fail_open() {
    let f = fixture();
    std::fs::write(f.store.dir.join("snapshot.json"), "{not json").unwrap();
    std::fs::write(
        f.store.dir.join("events.jsonl"),
        "garbage\n\u{0}\u{0}\n{\"seq\":\"x\"}\n",
    )
    .unwrap();
    for (ev, fx) in [
        ("session-start", "session_start.json"),
        ("pre-tool", "pre_tool_edit_claimed.json"),
        ("post-tool", "post_tool_edit.json"),
        ("stop", "stop.json"),
    ] {
        let o = hook(
            &f.bin,
            &f.dir,
            ev,
            hook_fixture(fx, &f.dir, "s-corrupt").as_bytes(),
        );
        let v = quiet_ok(&o);
        assert!(deny_reason(&v).is_none(), "{ev}: {v:?}");
    }
}

#[test]
fn unknown_hook_event_is_fail_open() {
    let f = fixture();
    // A newer settings.json may name an event this binary doesn't know.
    let o = hook(&f.bin, &f.dir, "pre-compact", b"{}");
    assert_eq!(o.code, 0, "unknown hook events must fail open\n{o}");
    assert!(o.stdout.trim().is_empty(), "{o}");
}

// MARK: PreToolUse: area guard

#[test]
fn edits_inside_another_agents_areas_are_denied() {
    let f = fixture();
    let _me = start_session(&f, "sess-guard-1");
    for fx in [
        "pre_tool_edit_claimed.json",
        "pre_tool_multiedit_claimed.json",
        "pre_tool_notebook_claimed.json",
    ] {
        let o = hook(
            &f.bin,
            &f.dir,
            "pre-tool",
            hook_fixture(fx, &f.dir, "sess-guard-1").as_bytes(),
        );
        let r = deny_reason(&quiet_ok(&o)).unwrap_or_else(|| panic!("{fx} must be denied\n{o}"));
        assert!(
            r.contains("P01-T01") || r.contains("other/agent"),
            "the reason names the task or holder: {r}"
        );
        assert_clean_text(&r);
    }
}

#[test]
fn edits_outside_claimed_areas_are_allowed() {
    let f = fixture();
    start_session(&f, "sess-guard-2");
    for fx in [
        "pre_tool_write_free.json",
        // `src/auth/` covers src/auth/** but not src/authority.rs.
        "pre_tool_write_prefix_trap.json",
        // Reading is never guarded.
        "pre_tool_read_claimed.json",
    ] {
        let o = hook(
            &f.bin,
            &f.dir,
            "pre-tool",
            hook_fixture(fx, &f.dir, "sess-guard-2").as_bytes(),
        );
        assert!(
            deny_reason(&quiet_ok(&o)).is_none(),
            "{fx} must be allowed\n{o}"
        );
    }
}

#[test]
fn a_file_area_matches_exactly() {
    let f = fixture();
    start_session(&f, "sess-guard-3");
    let mk = |p: &str| {
        hook_fixture("pre_tool_write_free.json", &f.dir, "sess-guard-3").replace("src/free.rs", p)
    };
    let o = hook(&f.bin, &f.dir, "pre-tool", mk("docs/auth.md").as_bytes());
    assert!(
        deny_reason(&quiet_ok(&o)).is_some(),
        "file area docs/auth.md\n{o}"
    );
    let o = hook(
        &f.bin,
        &f.dir,
        "pre-tool",
        mk("docs/auth.md.bak").as_bytes(),
    );
    assert!(
        deny_reason(&quiet_ok(&o)).is_none(),
        "docs/auth.md.bak is not docs/auth.md\n{o}"
    );
}

#[test]
fn own_task_areas_are_not_denied() {
    let f = fixture();
    let me = start_session(&f, "sess-own");
    // Re-write the snapshot so that this session's agent holds P01-T01.
    let mut s = f.store.read_snapshot().unwrap();
    s.tasks[0].claim.holder = Some(me);
    f.store.write_snapshot(&s).unwrap();
    let o = hook(
        &f.bin,
        &f.dir,
        "pre-tool",
        hook_fixture("pre_tool_edit_claimed.json", &f.dir, "sess-own").as_bytes(),
    );
    assert!(deny_reason(&quiet_ok(&o)).is_none(), "{o}");
}

// MARK: PreToolUse: git guard

#[test]
fn pushes_to_main_or_phase_and_force_pushes_are_denied() {
    let f = fixture();
    start_session(&f, "sess-git");
    for fx in [
        "pre_tool_bash_push_main.json",
        "pre_tool_bash_push_phase.json",
        "pre_tool_bash_force_push.json",
    ] {
        let o = hook(
            &f.bin,
            &f.dir,
            "pre-tool",
            hook_fixture(fx, &f.dir, "sess-git").as_bytes(),
        );
        let r = deny_reason(&quiet_ok(&o)).unwrap_or_else(|| panic!("{fx} must be denied\n{o}"));
        assert!(
            r.contains("breaker"),
            "the reason names the breaker command: {r}"
        );
    }
    let o = hook(
        &f.bin,
        &f.dir,
        "pre-tool",
        hook_fixture("pre_tool_bash_status.json", &f.dir, "sess-git").as_bytes(),
    );
    assert!(deny_reason(&quiet_ok(&o)).is_none(), "{o}");
}

#[test]
fn push_variants_to_protected_branches_are_denied() {
    let f = fixture();
    start_session(&f, "sess-git2");
    for cmd in [
        "git push origin HEAD:main",
        "git push origin +task/P01-T02",
        "git push -f origin task/P01-T02",
        "cd sub && git push origin main",
        "git -C . push origin main",
        "git push origin refs/heads/main",
    ] {
        let payload = hook_fixture("pre_tool_bash_push_main.json", &f.dir, "sess-git2")
            .replace("git push origin main", cmd);
        let o = hook(&f.bin, &f.dir, "pre-tool", payload.as_bytes());
        let v = quiet_ok(&o);
        assert!(deny_reason(&v).is_some(), "{cmd:?} must be denied\n{o}");
    }
}

// MARK: SessionStart

#[test]
fn session_start_briefs_briefly_and_registers() {
    let f = fixture();
    let o = hook(
        &f.bin,
        &f.dir,
        "session-start",
        hook_fixture("session_start.json", &f.dir, "sess-brief").as_bytes(),
    );
    let v = quiet_ok(&o).expect("briefing");
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("additionalContext string");
    assert!(!ctx.is_empty());
    // ≤ 150 tokens; a token is ~4 chars of English, allow generous slack.
    assert!(
        ctx.len() <= 900,
        "briefing too long ({} chars): {ctx}",
        ctx.len()
    );
    assert!(ctx.contains("P01-T01"), "live claims are listed: {ctx}");
    assert_clean_text(ctx);
    let s = f.store.session("sess-brief").unwrap().expect("registered");
    assert_eq!(s.kind, "claude");
    // agent = <handle>/<first 6 of session id> (the id's characters, as valid agent chars).
    let name = s.agent.as_str().split('/').nth(1).unwrap();
    let alnum: String = "sess-brief"
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(6)
        .collect();
    assert!(
        name == "sess-b" || name == alnum,
        "agent id derives from the session id: {}",
        s.agent
    );
}

// MARK: PostToolUse

#[test]
fn post_tool_shows_new_events_once_framed_as_untrusted() {
    let f = fixture();
    let me = start_session(&f, "sess-post");
    // Skip whatever was there at start.
    let o = hook(
        &f.bin,
        &f.dir,
        "post-tool",
        hook_fixture("post_tool_edit.json", &f.dir, "sess-post").as_bytes(),
    );
    quiet_ok(&o);
    f.store
        .append_events(&[
            event(
                "c1",
                "other/agent",
                EventKind::Post,
                "[other/agent] token format settled: u64",
            ),
            event(
                "c2",
                me.as_str(),
                EventKind::Post,
                "my own post must not echo",
            ),
        ])
        .unwrap();
    let o = hook(
        &f.bin,
        &f.dir,
        "post-tool",
        hook_fixture("post_tool_edit.json", &f.dir, "sess-post").as_bytes(),
    );
    let v = quiet_ok(&o).expect("new events are shown");
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    let text = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let hdr = text
        .find(UNTRUSTED_HEADER)
        .expect("framed with UNTRUSTED_HEADER");
    let body = text.find("token format settled").expect("event shown");
    assert!(hdr < body, "header comes before foreign text: {text}");
    assert!(
        !text.contains("must not echo"),
        "own events are skipped: {text}"
    );
    assert_clean_text(text);
    // Cursor advanced: the same events aren't shown again.
    let o = hook(
        &f.bin,
        &f.dir,
        "post-tool",
        hook_fixture("post_tool_edit.json", &f.dir, "sess-post").as_bytes(),
    );
    let v = quiet_ok(&o);
    let again = v
        .as_ref()
        .and_then(|v| v["hookSpecificOutput"]["additionalContext"].as_str())
        .unwrap_or("");
    assert!(!again.contains("token format settled"), "{again}");
}

#[test]
fn post_tool_caps_output_at_eight_lines() {
    let f = fixture();
    start_session(&f, "sess-cap");
    let o = hook(
        &f.bin,
        &f.dir,
        "post-tool",
        hook_fixture("post_tool_edit.json", &f.dir, "sess-cap").as_bytes(),
    );
    quiet_ok(&o);
    let evs: Vec<Event> = (0..20)
        .map(|i| {
            event(
                &format!("c{}", 100 + i),
                "other/agent",
                EventKind::Post,
                &format!("update number {i}"),
            )
        })
        .collect();
    f.store.append_events(&evs).unwrap();
    let o = hook(
        &f.bin,
        &f.dir,
        "post-tool",
        hook_fixture("post_tool_edit.json", &f.dir, "sess-cap").as_bytes(),
    );
    let v = quiet_ok(&o).expect("events shown");
    let text = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    let shown = text.lines().filter(|l| l.contains("update number")).count();
    assert!(shown <= 8, "at most 8 event lines, got {shown}: {text}");
    assert!(shown >= 1);
    assert!(
        text.contains("more") && text.contains("breaker status"),
        "{text}"
    );
}

// MARK: Stop

#[test]
fn stop_blocks_once_for_an_ask_addressed_to_this_agent() {
    let f = fixture();
    let me = start_session(&f, "sess-stop");
    let o = hook(
        &f.bin,
        &f.dir,
        "stop",
        hook_fixture("stop.json", &f.dir, "sess-stop").as_bytes(),
    );
    assert!(quiet_ok(&o).is_none(), "nothing to ask yet\n{o}");
    f.store
        .append_events(&[event(
            "c900",
            "other/agent",
            EventKind::Ask,
            &format!("[other/agent] ask: @{me} which token length do you use?"),
        )])
        .unwrap();
    let o = hook(
        &f.bin,
        &f.dir,
        "stop",
        hook_fixture("stop.json", &f.dir, "sess-stop").as_bytes(),
    );
    let v = quiet_ok(&o).expect("Stop blocks with the question");
    assert_eq!(v["decision"], "block", "{v}");
    let reason = v["reason"].as_str().unwrap();
    assert!(reason.contains("which token length"), "{reason}");
    assert_clean_text(reason);
    let o = hook(
        &f.bin,
        &f.dir,
        "stop",
        hook_fixture("stop.json", &f.dir, "sess-stop").as_bytes(),
    );
    assert!(quiet_ok(&o).is_none(), "blocks only once per ask\n{o}");
}

// MARK: SessionEnd

#[test]
fn session_end_removes_the_session_but_keeps_claims() {
    let f = fixture();
    start_session(&f, "sess-end");
    let before = f.store.read_snapshot().unwrap();
    let o = hook(
        &f.bin,
        &f.dir,
        "session-end",
        hook_fixture("session_end.json", &f.dir, "sess-end").as_bytes(),
    );
    assert!(quiet_ok(&o).is_none());
    assert!(f.store.session("sess-end").unwrap().is_none());
    assert_eq!(f.store.read_snapshot().unwrap().tasks, before.tasks);
}

// MARK: In-process: the library entry point keeps the same contract

#[test]
fn library_run_never_panics_and_always_returns_zero() {
    use breaker::hooks::{run, HookEnv, HookEvent};
    let f = fixture();
    let env = HookEnv {
        project_dir: Some(f.dir.clone()),
        now: T0,
        handle: "tester".into(),
        exe: None,
    };
    for ev in [
        HookEvent::SessionStart,
        HookEvent::PreToolUse,
        HookEvent::PostToolUse,
        HookEvent::Stop,
        HookEvent::SessionEnd,
    ] {
        for g in garbage_inputs() {
            let s = String::from_utf8_lossy(&g);
            let (out, code) = run(ev, &s, &env);
            assert_eq!(code, 0);
            assert!(out.trim().is_empty(), "{ev:?}: {out}");
        }
    }
}
