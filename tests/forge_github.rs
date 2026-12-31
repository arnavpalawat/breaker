//! The real GitHub forge (`forge::github::GitHub`) against the mock REST server: the same
//! contract FakeForge keeps (ordering, read-only errors), plus HTTP details: headers,
//! pagination, pull-request exclusion, ETag/304, rate limits, and token hygiene.

mod support;

use std::time::Instant;

use breaker::error::Error;
use breaker::model::{Association, IssueState};
use support::*;

fn setup() -> (&'static MockGitHub, World, String) {
    init();
    let m = global_mock();
    let w = World::new();
    let token = mock_repo(&w);
    (m, w, token)
}

fn reqs_for(m: &MockGitHub, w: &World) -> Vec<mock_github::LoggedRequest> {
    m.requests()
        .into_iter()
        .filter(|r| r.target.contains(&w.slug()))
        .collect()
}

#[test]
fn round_trip_through_every_write() {
    let (m, w, token) = setup();
    let f = github_forge(&w, Some(&token));
    assert_eq!(f.login().as_deref(), Some("team"));
    assert!(f.can_write());
    f.ensure_label("breaker", "000000", "managed").unwrap();
    f.ensure_label("breaker", "ffffff", "again").unwrap(); // exists: unchanged, no error
    assert_eq!(
        m.repo(&w.slug())
            .labels
            .iter()
            .filter(|l| l.0 == "breaker")
            .count(),
        1
    );
    let ms = f.create_milestone("P01 Auth").unwrap();
    let i = f
        .create_issue(
            "[P01-T01] Thing",
            "body",
            &["breaker".into(), "breaker:open".into()],
            Some(ms),
        )
        .unwrap();
    assert_eq!(i.title, "[P01-T01] Thing");
    assert_eq!(i.state, IssueState::Open);
    assert_eq!(i.milestone, Some(ms));
    assert_eq!(
        i.labels,
        vec!["breaker".to_string(), "breaker:open".to_string()]
    );
    let a = f.comment(i.number, "/claim a/b").unwrap();
    let b = f.comment(i.number, "second").unwrap();
    assert!(a.id < b.id);
    assert_eq!(a.author, "team");
    assert_eq!(a.association, Association::Owner);
    f.set_labels(i.number, &["breaker".into(), "breaker:claimed".into()])
        .unwrap();
    assert_eq!(
        m.issue(&w.slug(), i.number).unwrap().labels,
        vec!["breaker".to_string(), "breaker:claimed".to_string()],
        "set_labels replaces the whole set"
    );
    f.close_issue(i.number).unwrap();
    assert_eq!(f.get_issue(i.number).unwrap().state, IssueState::Closed);
    f.close_milestone(ms).unwrap();
    assert!(!m.repo(&w.slug()).milestones[0].open);
    let got = f.get_issue(i.number).unwrap();
    assert_eq!(
        got.labels,
        vec!["breaker".to_string(), "breaker:claimed".to_string()]
    );
}

#[test]
fn sends_the_required_headers() {
    let (m, w, token) = setup();
    let f = github_forge(&w, Some(&token));
    f.list_issues("breaker").unwrap();
    let r = reqs_for(m, &w).pop().expect("a request");
    assert_eq!(r.accept.as_deref(), Some("application/vnd.github+json"));
    assert_eq!(r.api_version.as_deref(), Some("2022-11-28"));
    assert!(
        r.user_agent
            .as_deref()
            .unwrap_or("")
            .starts_with("breaker/"),
        "{r:?}"
    );
    assert_eq!(
        r.auth_header.as_deref(),
        Some(format!("Bearer {token}").as_str())
    );
    assert!(r.target.contains("state=all"), "{}", r.target);
    assert!(r.target.contains("per_page=100"), "{}", r.target);
}

#[test]
fn lists_every_page_ascending_and_skips_pull_requests() {
    let (m, w, token) = setup();
    let slug = w.slug();
    for i in 0..7 {
        m.seed_issue(
            &slug,
            &format!("[P01-T0{}] t", i + 1),
            "",
            &["breaker", "breaker:task"],
        );
        if i == 3 {
            m.seed_pull_request(&slug, "[P01-T99] a PR", &["breaker", "breaker:task"]);
        }
    }
    m.seed_issue(&slug, "unrelated", "", &["bug"]);
    let closed = m.seed_issue(&slug, "[P01-T09] closed", "", &["breaker"]);
    let f = github_forge(&w, Some(&token));
    f.close_issue(closed).unwrap();
    m.set_page_cap(&slug, Some(2));
    let got = f.list_issues("breaker");
    m.set_page_cap(&slug, None);
    let got = got.unwrap();
    let nums: Vec<u64> = got.iter().map(|i| i.number).collect();
    let mut sorted = nums.clone();
    sorted.sort();
    assert_eq!(nums, sorted, "ascending by number");
    assert_eq!(
        got.len(),
        8,
        "7 open + 1 closed, no PR, no unrelated: {nums:?}"
    );
    assert!(!got.iter().any(|i| i.title.contains("a PR")));
    assert!(got.iter().any(|i| i.state == IssueState::Closed));
    // Comments paginate too, ascending by id.
    let n = got[0].number;
    for k in 0..5 {
        m.comment_as(&slug, n, "team", "OWNER", None, &format!("c{k}"));
    }
    m.set_page_cap(&slug, Some(2));
    let cs = f.list_comments(n);
    m.set_page_cap(&slug, None);
    let cs = cs.unwrap();
    assert_eq!(
        cs.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(),
        ["c0", "c1", "c2", "c3", "c4"]
    );
    assert!(cs.windows(2).all(|p| p[0].id < p[1].id));
}

#[test]
fn repeats_use_etags_and_304s() {
    let (m, w, token) = setup();
    let slug = w.slug();
    let n = m.seed_issue(&slug, "[P01-T01] a", "", &["breaker"]);
    m.comment_as(&slug, n, "team", "OWNER", None, "hello");
    let f = github_forge(&w, Some(&token));
    let first = (
        f.list_issues("breaker").unwrap(),
        f.list_comments(n).unwrap(),
    );
    let second = (
        f.list_issues("breaker").unwrap(),
        f.list_comments(n).unwrap(),
    );
    assert_eq!(first, second, "a 304 reuses the cached body");
    let rs = reqs_for(m, &w);
    let not_modified = rs.iter().filter(|r| r.status == 304).count();
    assert!(not_modified >= 2, "second reads were conditional: {rs:#?}");
    assert!(rs
        .iter()
        .filter(|r| r.status == 304)
        .all(|r| r.if_none_match.is_some()));
    // A change invalidates the cache.
    m.comment_as(&slug, n, "team", "OWNER", None, "new");
    assert_eq!(f.list_comments(n).unwrap().len(), 2);
}

#[test]
fn rate_limits_return_promptly_with_a_retry_hint() {
    let (m, w, token) = setup();
    let f = github_forge(&w, Some(&token));
    for kind in [FaultKind::RateLimited, FaultKind::TooMany] {
        m.fault(
            Some("GET"),
            &format!("/repos/{}/issues", w.slug()),
            kind.clone(),
            50,
        );
        let t = Instant::now();
        let e = f.list_issues("breaker").unwrap_err();
        assert!(
            t.elapsed().as_secs_f64() < 6.0,
            "never sleeps more than 5 s ({kind:?})"
        );
        match &e {
            Error::Http { status, message } => {
                assert!(*status == 403 || *status == 429, "{e:?}");
                assert!(!message.is_empty(), "names when to retry: {e:?}");
            }
            other => panic!("expected Error::Http for {kind:?}, got {other:?}"),
        }
        m.clear_faults(&w.slug());
    }
}

#[test]
fn server_errors_and_drops_are_errors_not_panics() {
    let (m, w, token) = setup();
    let f = github_forge(&w, Some(&token));
    m.fault(
        None,
        &format!("/repos/{}/issues", w.slug()),
        FaultKind::Status(502),
        50,
    );
    assert!(matches!(
        f.list_issues("breaker"),
        Err(Error::Http { status: 502, .. })
    ));
    m.clear_faults(&w.slug());
    m.fault(
        None,
        &format!("/repos/{}/issues", w.slug()),
        FaultKind::Drop,
        50,
    );
    let e = f.list_issues("breaker").unwrap_err();
    assert!(matches!(e, Error::Network(_) | Error::Http { .. }), "{e:?}");
    m.clear_faults(&w.slug());
    assert!(matches!(
        f.get_issue(999_999),
        Err(Error::NotFound(_)) | Err(Error::Http { status: 404, .. })
    ));
}

#[test]
fn read_only_without_a_credential() {
    let (m, w, _token) = setup();
    let slug = w.slug();
    let n = m.seed_issue(&slug, "[P01-T01] public", "", &["breaker"]);
    let f = github_forge(&w, None);
    assert_eq!(f.login(), None);
    assert!(!f.can_write());
    assert_eq!(
        f.list_issues("breaker").unwrap().len(),
        1,
        "public reads work"
    );
    for r in [
        f.comment(n, "x").map(|_| ()),
        f.set_labels(n, &[]),
        f.close_issue(n),
        f.ensure_label("a", "000000", ""),
        f.create_issue("t", "", &[], None).map(|_| ()),
        f.create_milestone("m").map(|_| ()),
        f.close_milestone(1),
    ] {
        assert!(matches!(r, Err(Error::Auth(_))), "{r:?}");
    }
    assert!(m.comments(&slug, n).is_empty());
    assert!(reqs_for(m, &w).iter().all(|r| r.auth_header.is_none()));
}

#[test]
fn a_rejected_token_never_appears_in_errors() {
    let (_m, w, _token) = setup();
    let bad = "ghp_NotRegisteredWithTheMock000000000001";
    let f = github_forge(&w, Some(bad));
    assert_eq!(f.login(), None, "a rejected token is not a login");
    for e in [
        f.list_issues("breaker").err(),
        f.comment(1, "x").err(),
        f.create_issue("t", "", &[], None).err(),
    ]
    .into_iter()
    .flatten()
    {
        let s = format!("{e} {e:?}");
        assert!(!s.contains(bad), "token leaked: {s}");
    }
}

#[test]
fn outsider_association_is_reported_faithfully() {
    let (m, w, token) = setup();
    let slug = w.slug();
    let n = m.seed_issue(&slug, "[P01-T01] a", "", &["breaker"]);
    for (who, assoc) in [
        ("o", "OWNER"),
        ("m", "MEMBER"),
        ("c", "COLLABORATOR"),
        ("x", "CONTRIBUTOR"),
        ("n", "NONE"),
        ("f", "FIRST_TIME_CONTRIBUTOR"),
        ("w", "SOMETHING_NEW"),
    ] {
        m.comment_as(&slug, n, who, assoc, None, "hi");
    }
    let f = github_forge(&w, Some(&token));
    let trusted: Vec<bool> = f
        .list_comments(n)
        .unwrap()
        .iter()
        .map(|c| c.association.is_trusted())
        .collect();
    assert_eq!(trusted, [true, true, true, false, false, false, false]);
}
