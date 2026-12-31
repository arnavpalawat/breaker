//! Who holds a task, decided purely from its comment history. OWNER: claims agent.
//! Pure functions only: no I/O, no clock (callers pass `now`).
//!
//! Bot commands are comments whose FIRST line is exactly one of (single spaces):
//!   `/claim <agent>`          `/release <agent>`     `/heartbeat <agent>`
//!   `/handoff <agent> [<to-agent>]`                  `/ready <agent>`
//! Anything after the first line is free text (notes). Any other comment is a post; a post
//! whose first line starts with `[<agent>]` counts as activity by that agent.
//!
//! Resolution (deterministic: every observer computes the same answer):
//! - Only comments from trusted associations (Owner/Member/Collaborator) count at all.
//! - Walk comments in ascending id. holder=None.
//!   - `/claim a`: if holder is None → holder=a (claimed_at=last_activity=t, claim_comment=id).
//!     If holder is Some(h) and t - last_activity(h) > expiry → takeover: holder=a,
//!     expired_holder cleared. Otherwise ignored (a later claim loses: earliest wins).
//!   - `/release a`, `/handoff a ...`: if a == holder → holder=None. (handoff with a target
//!     does NOT auto-assign; the target must /claim, so the earliest-claim rule still holds.)
//!   - `/heartbeat a`, `/ready a`, `[a] post`: if a == holder → last_activity=t.
//! - At the end, if holder is Some and now - last_activity > expiry → result is free with
//!   expired_holder = that holder.

use crate::model::{AgentId, ClaimState, Comment};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BotCommand {
    Claim(AgentId),
    Release(AgentId),
    Heartbeat(AgentId),
    Handoff { from: AgentId, to: Option<AgentId> },
    Ready(AgentId),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClaimRules {
    pub expiry_secs: i64,
}

/// Parses a comment body's first line into a command; None for posts and malformed lines.
/// The first line of a comment body, without a trailing `\r` (GitHub's web UI posts CRLF).
fn first_line(body: &str) -> &str {
    let line = body.split('\n').next().unwrap_or("");
    line.strip_suffix('\r').unwrap_or(line)
}

/// Parses a comment body's first line into a command; None for posts and malformed lines.
pub fn parse_command(body: &str) -> Option<BotCommand> {
    let line = first_line(body);
    // Exactly single spaces: splitting on ' ' turns any doubled, leading or trailing space
    // into an empty part, which no verb or agent id accepts.
    let mut parts = line.split(' ');
    let verb = parts.next()?;
    let args: Vec<&str> = parts.collect();
    let agent = |s: &str| s.parse::<AgentId>().ok();
    match (verb, args.as_slice()) {
        ("/claim", [a]) => agent(a).map(BotCommand::Claim),
        ("/release", [a]) => agent(a).map(BotCommand::Release),
        ("/heartbeat", [a]) => agent(a).map(BotCommand::Heartbeat),
        ("/ready", [a]) => agent(a).map(BotCommand::Ready),
        ("/handoff", [a]) => Some(BotCommand::Handoff {
            from: agent(a)?,
            to: None,
        }),
        ("/handoff", [a, b]) => Some(BotCommand::Handoff {
            from: agent(a)?,
            to: Some(agent(b)?),
        }),
        _ => None,
    }
}

/// The agent a post is attributed to: `[arnav/agent-3] text` → Some(agent). None otherwise.
/// The tag must open the first line and be followed by a space or the end of the line.
pub fn post_author(body: &str) -> Option<AgentId> {
    let rest = first_line(body).strip_prefix('[')?;
    let (inner, after) = rest.split_once(']')?;
    if !(after.is_empty() || after.starts_with(' ')) {
        return None;
    }
    inner.parse().ok()
}

/// Renders a command as the exact comment body to post (`/claim arnav/agent-3`).
pub fn render_command(cmd: &BotCommand) -> String {
    match cmd {
        BotCommand::Claim(a) => format!("/claim {a}"),
        BotCommand::Release(a) => format!("/release {a}"),
        BotCommand::Heartbeat(a) => format!("/heartbeat {a}"),
        BotCommand::Ready(a) => format!("/ready {a}"),
        BotCommand::Handoff { from, to: None } => format!("/handoff {from}"),
        BotCommand::Handoff { from, to: Some(to) } => format!("/handoff {from} {to}"),
    }
}

/// What a comment means to the resolver.
enum Action {
    Claim(AgentId),
    Release(AgentId),
    Activity(AgentId),
}

fn action(body: &str) -> Option<Action> {
    match parse_command(body) {
        Some(BotCommand::Claim(a)) => Some(Action::Claim(a)),
        Some(BotCommand::Release(a)) | Some(BotCommand::Handoff { from: a, .. }) => {
            Some(Action::Release(a))
        }
        Some(BotCommand::Heartbeat(a)) | Some(BotCommand::Ready(a)) => Some(Action::Activity(a)),
        None => post_author(body).map(Action::Activity),
    }
}

/// Earliest-valid-claim-wins. See the module doc. Input order does not matter: comments are
/// sorted by id here, and duplicate ids (which GitHub never produces) are collapsed to one
/// canonical comment so every observer still agrees.
pub fn resolve(comments: &[Comment], now: i64, rules: ClaimRules) -> ClaimState {
    // A negative expiry would expire every claim the instant it is made; treat it as zero.
    let expiry = rules.expiry_secs.max(0);
    let mut trusted: Vec<&Comment> = comments
        .iter()
        .filter(|c| c.association.is_trusted())
        .collect();
    trusted.sort_by(|a, b| {
        (a.id, a.created_at, &a.body, &a.author).cmp(&(b.id, b.created_at, &b.body, &b.author))
    });
    trusted.dedup_by_key(|c| c.id);

    let mut state = ClaimState::free();
    for c in trusted {
        let t = c.created_at;
        let Some(act) = action(&c.body) else { continue };
        match act {
            Action::Claim(a) => {
                let free = match state.last_activity {
                    None => true,
                    Some(last) => state.holder.is_none() || t.saturating_sub(last) > expiry,
                };
                if free {
                    state = ClaimState {
                        holder: Some(a),
                        claim_comment: Some(c.id),
                        claimed_at: Some(t),
                        last_activity: Some(t),
                        expired_holder: None,
                    };
                }
            }
            Action::Release(a) => {
                if state.holder.as_ref() == Some(&a) {
                    state = ClaimState::free();
                }
            }
            Action::Activity(a) => {
                if state.holder.as_ref() == Some(&a) {
                    // Never move activity backwards if GitHub's timestamps are out of order.
                    state.last_activity = Some(state.last_activity.map_or(t, |l| l.max(t)));
                }
            }
        }
    }

    if let (Some(h), Some(last)) = (&state.holder, state.last_activity) {
        if now.saturating_sub(last) > expiry {
            let mut free = ClaimState::free();
            free.expired_holder = Some(h.clone());
            return free;
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Association;

    const H: i64 = 3600;
    const RULES: ClaimRules = ClaimRules { expiry_secs: 4 * H };

    fn ag(s: &str) -> AgentId {
        s.parse().unwrap()
    }

    fn c(id: u64, t: i64, body: &str) -> Comment {
        ct(id, t, body, Association::Collaborator)
    }

    fn ct(id: u64, t: i64, body: &str, association: Association) -> Comment {
        Comment {
            id,
            issue: 7,
            author: "someone".into(),
            association,
            created_at: t,
            body: body.into(),
        }
    }

    fn holder(s: &ClaimState) -> Option<&str> {
        s.holder.as_ref().map(|a| a.as_str())
    }

    // MARK: parsing

    #[test]
    fn parses_every_verb() {
        let a = ag("arnav/agent-3");
        let b = ag("bo/x.y_z");
        assert_eq!(
            parse_command("/claim arnav/agent-3"),
            Some(BotCommand::Claim(a.clone()))
        );
        assert_eq!(
            parse_command("/release arnav/agent-3"),
            Some(BotCommand::Release(a.clone()))
        );
        assert_eq!(
            parse_command("/heartbeat arnav/agent-3"),
            Some(BotCommand::Heartbeat(a.clone()))
        );
        assert_eq!(
            parse_command("/ready arnav/agent-3"),
            Some(BotCommand::Ready(a.clone()))
        );
        assert_eq!(
            parse_command("/handoff arnav/agent-3"),
            Some(BotCommand::Handoff {
                from: a.clone(),
                to: None
            })
        );
        assert_eq!(
            parse_command("/handoff arnav/agent-3 bo/x.y_z"),
            Some(BotCommand::Handoff {
                from: a,
                to: Some(b)
            })
        );
    }

    #[test]
    fn notes_after_first_line_and_crlf_are_fine() {
        assert_eq!(
            parse_command("/claim a/b\nworking on it\n/release a/b"),
            Some(BotCommand::Claim(ag("a/b")))
        );
        assert_eq!(
            parse_command("/claim a/b\r\nnotes"),
            Some(BotCommand::Claim(ag("a/b")))
        );
        assert_eq!(
            parse_command("/claim a/b\r"),
            Some(BotCommand::Claim(ag("a/b")))
        );
    }

    #[test]
    fn malformed_commands_are_posts() {
        for bad in [
            "",
            "\n/claim a/b",
            "hello\n/claim a/b",
            "/claim",
            "/claim ",
            "/claim  a/b",
            " /claim a/b",
            "/claim a/b ",
            "/claim\ta/b",
            "/claim a/b c/d",
            "/CLAIM a/b",
            "/Claim a/b",
            "claim a/b",
            "/claims a/b",
            "/steal a/b",
            "/claim A/b",
            "/claim a",
            "/claim a/b/c",
            "/claim -a/b",
            "/claim a/\u{e9}",
            "/claim a/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "/handoff a/b c/d e/f",
            "/handoff a/b  c/d",
            "/handoff a/b bad",
            "/handoff bad c/d",
            "/release",
            "/heartbeat a/b extra",
            "/ready a/b extra",
            "[a/b] /claim a/b",
            "/claim a/b\u{0}",
            "/claim\u{a0}a/b",
        ] {
            assert_eq!(parse_command(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn render_parse_round_trip() {
        let a = ag("arnav/agent-3");
        let b = ag("z9/q-1");
        for cmd in [
            BotCommand::Claim(a.clone()),
            BotCommand::Release(a.clone()),
            BotCommand::Heartbeat(a.clone()),
            BotCommand::Ready(a.clone()),
            BotCommand::Handoff {
                from: a.clone(),
                to: None,
            },
            BotCommand::Handoff {
                from: a.clone(),
                to: Some(b.clone()),
            },
            BotCommand::Handoff {
                from: a.clone(),
                to: Some(a.clone()),
            },
        ] {
            let body = render_command(&cmd);
            assert!(!body.contains('\n'), "{body:?}");
            assert_eq!(parse_command(&body), Some(cmd.clone()), "{body:?}");
            assert_eq!(
                parse_command(&format!("{body}\nsome notes")),
                Some(cmd),
                "{body:?}"
            );
        }
        assert_eq!(
            render_command(&BotCommand::Claim(a)),
            "/claim arnav/agent-3"
        );
    }

    #[test]
    fn post_authors() {
        assert_eq!(
            post_author("[arnav/agent-3] text"),
            Some(ag("arnav/agent-3"))
        );
        assert_eq!(post_author("[arnav/agent-3]"), Some(ag("arnav/agent-3")));
        assert_eq!(
            post_author("[arnav/agent-3] x\r\nmore"),
            Some(ag("arnav/agent-3"))
        );
        for bad in [
            "",
            "text",
            "[] x",
            "[arnav] x",
            "[Arnav/x] y",
            "[arnav/agent-3]text",
            " [arnav/agent-3] x",
            "[arnav/agent-3",
            "x\n[arnav/agent-3] y",
            "[[arnav/agent-3]] x",
            "[arnav/agent-3 ] x",
            "/claim arnav/agent-3",
        ] {
            assert_eq!(post_author(bad), None, "{bad:?}");
        }
    }

    // MARK: resolution

    #[test]
    fn empty_and_noise_is_free() {
        assert_eq!(resolve(&[], 0, RULES), ClaimState::free());
        let cs = [c(1, 0, "hi"), c(2, 1, "/release a/b"), c(3, 2, "[a/b] hi")];
        assert_eq!(resolve(&cs, 3, RULES), ClaimState::free());
    }

    #[test]
    fn earliest_claim_wins_and_later_claims_lose() {
        let cs = [
            c(10, 100, "/claim a/one"),
            c(11, 101, "/claim b/two"),
            c(12, 102, "/claim c/three"),
        ];
        let s = resolve(&cs, 200, RULES);
        assert_eq!(holder(&s), Some("a/one"));
        assert_eq!(s.claim_comment, Some(10));
        assert_eq!(s.claimed_at, Some(100));
        assert_eq!(s.last_activity, Some(100));
        assert_eq!(s.expired_holder, None);
    }

    #[test]
    fn input_order_does_not_matter() {
        let cs = vec![
            c(12, 102, "/claim c/three"),
            c(10, 100, "/claim a/one"),
            c(11, 101, "/claim b/two"),
        ];
        let s = resolve(&cs, 200, RULES);
        assert_eq!(holder(&s), Some("a/one"));
        assert_eq!(s.claim_comment, Some(10));
        // Ids decide, not timestamps: a smaller id with a later clock still wins.
        let cs = [c(5, 900, "/claim b/two"), c(6, 100, "/claim a/one")];
        assert_eq!(holder(&resolve(&cs, 1000, RULES)), Some("b/two"));
    }

    #[test]
    fn untrusted_associations_are_ignored_entirely() {
        for assoc in [
            Association::Contributor,
            Association::FirstTimeContributor,
            Association::FirstTimer,
            Association::Mannequin,
            Association::None,
        ] {
            // An untrusted earlier claim does not win.
            let cs = [ct(1, 0, "/claim evil/x", assoc), c(2, 1, "/claim a/one")];
            let s = resolve(&cs, 2, RULES);
            assert_eq!(holder(&s), Some("a/one"));
            assert_eq!(s.claim_comment, Some(2));
            // An untrusted release or handoff naming the holder does nothing.
            let cs = [
                c(1, 0, "/claim a/one"),
                ct(2, 1, "/release a/one", assoc),
                ct(3, 2, "/handoff a/one evil/x", assoc),
            ];
            assert_eq!(holder(&resolve(&cs, 3, RULES)), Some("a/one"));
            // Untrusted activity does not keep a claim alive.
            let cs = [
                c(1, 0, "/claim a/one"),
                ct(2, 4 * H, "/heartbeat a/one", assoc),
                ct(3, 4 * H, "[a/one] still here", assoc),
            ];
            let s = resolve(&cs, 4 * H + 1, RULES);
            assert_eq!(s.holder, None);
            assert_eq!(s.expired_holder, Some(ag("a/one")));
        }
        for assoc in [
            Association::Owner,
            Association::Member,
            Association::Collaborator,
        ] {
            let cs = [ct(1, 0, "/claim a/one", assoc)];
            assert_eq!(holder(&resolve(&cs, 1, RULES)), Some("a/one"));
        }
    }

    #[test]
    fn release_only_by_holder() {
        let cs = [c(1, 0, "/claim a/one"), c(2, 1, "/release b/two")];
        assert_eq!(holder(&resolve(&cs, 2, RULES)), Some("a/one"));
        let cs = [
            c(1, 0, "/claim a/one"),
            c(2, 1, "/release a/one"),
            c(3, 2, "/claim b/two"),
        ];
        let s = resolve(&cs, 3, RULES);
        assert_eq!(holder(&s), Some("b/two"));
        assert_eq!(s.claim_comment, Some(3));
        let cs = [c(1, 0, "/claim a/one"), c(2, 1, "/release a/one")];
        assert_eq!(resolve(&cs, 2, RULES), ClaimState::free());
    }

    #[test]
    fn handoff_only_by_holder_and_never_assigns() {
        let cs = [c(1, 0, "/claim a/one"), c(2, 1, "/handoff b/two a/one")];
        assert_eq!(holder(&resolve(&cs, 2, RULES)), Some("a/one"));
        // The target does not get it automatically.
        let cs = [c(1, 0, "/claim a/one"), c(2, 1, "/handoff a/one b/two")];
        assert_eq!(resolve(&cs, 2, RULES), ClaimState::free());
        // After a handoff the earliest new claim wins, even if it isn't the target.
        let cs = [
            c(1, 0, "/claim a/one"),
            c(2, 1, "/handoff a/one b/two"),
            c(3, 2, "/claim c/three"),
            c(4, 3, "/claim b/two"),
        ];
        assert_eq!(holder(&resolve(&cs, 4, RULES)), Some("c/three"));
        let cs = [c(1, 0, "/claim a/one"), c(2, 1, "/handoff a/one")];
        assert_eq!(resolve(&cs, 2, RULES), ClaimState::free());
    }

    #[test]
    fn activity_extends_only_for_holder() {
        for act in ["/heartbeat a/one", "/ready a/one", "[a/one] progress"] {
            let cs = [c(1, 0, "/claim a/one"), c(2, 3 * H, act)];
            let s = resolve(&cs, 6 * H, RULES);
            assert_eq!(holder(&s), Some("a/one"), "{act}");
            assert_eq!(s.last_activity, Some(3 * H));
            assert_eq!(s.claimed_at, Some(0));
            // The activity also blocks a takeover at 6h.
            let cs = [
                c(1, 0, "/claim a/one"),
                c(2, 3 * H, act),
                c(3, 6 * H, "/claim b/two"),
            ];
            assert_eq!(holder(&resolve(&cs, 6 * H, RULES)), Some("a/one"), "{act}");
        }
        for other in [
            "/heartbeat b/two",
            "/ready b/two",
            "[b/two] progress",
            "plain",
        ] {
            let cs = [c(1, 0, "/claim a/one"), c(2, 3 * H, other)];
            let s = resolve(&cs, 6 * H, RULES);
            assert_eq!(s.holder, None, "{other}");
            assert_eq!(s.expired_holder, Some(ag("a/one")));
        }
    }

    #[test]
    fn a_repeated_claim_by_the_holder_is_not_activity() {
        let cs = [c(1, 0, "/claim a/one"), c(2, 3 * H, "/claim a/one")];
        let s = resolve(&cs, 3 * H, RULES);
        assert_eq!(s.claim_comment, Some(1));
        assert_eq!(s.last_activity, Some(0));
    }

    #[test]
    fn activity_never_moves_backwards() {
        let cs = [
            c(1, 100, "/claim a/one"),
            c(2, 500, "/heartbeat a/one"),
            c(3, 50, "/heartbeat a/one"),
        ];
        assert_eq!(resolve(&cs, 600, RULES).last_activity, Some(500));
    }

    #[test]
    fn expiry_takeover_is_strictly_greater() {
        // Exactly at the limit: not expired.
        let cs = [c(1, 0, "/claim a/one"), c(2, 4 * H, "/claim b/two")];
        let s = resolve(&cs, 4 * H, RULES);
        assert_eq!(holder(&s), Some("a/one"));
        // One second past: takeover.
        let cs = [c(1, 0, "/claim a/one"), c(2, 4 * H + 1, "/claim b/two")];
        let s = resolve(&cs, 4 * H + 1, RULES);
        assert_eq!(holder(&s), Some("b/two"));
        assert_eq!(s.claim_comment, Some(2));
        assert_eq!(s.claimed_at, Some(4 * H + 1));
        assert_eq!(s.expired_holder, None);
        // The old holder can no longer release or heartbeat.
        let cs = [
            c(1, 0, "/claim a/one"),
            c(2, 4 * H + 1, "/claim b/two"),
            c(3, 4 * H + 2, "/release a/one"),
            c(4, 4 * H + 3, "/heartbeat a/one"),
        ];
        let s = resolve(&cs, 4 * H + 4, RULES);
        assert_eq!(holder(&s), Some("b/two"));
        assert_eq!(s.last_activity, Some(4 * H + 1));
        // Later claimers after the takeover still lose.
        let cs = [
            c(1, 0, "/claim a/one"),
            c(2, 5 * H, "/claim b/two"),
            c(3, 5 * H, "/claim c/three"),
        ];
        assert_eq!(holder(&resolve(&cs, 5 * H, RULES)), Some("b/two"));
    }

    #[test]
    fn stale_holder_can_reclaim_and_revive_if_unchallenged() {
        let cs = [c(1, 0, "/claim a/one"), c(2, 5 * H, "/claim a/one")];
        let s = resolve(&cs, 5 * H, RULES);
        assert_eq!(holder(&s), Some("a/one"));
        assert_eq!(s.claim_comment, Some(2));
        // A heartbeat after the window but before anyone else claims keeps it.
        let cs = [c(1, 0, "/claim a/one"), c(2, 5 * H, "/heartbeat a/one")];
        assert_eq!(holder(&resolve(&cs, 5 * H, RULES)), Some("a/one"));
    }

    #[test]
    fn end_of_history_expiry_frees_with_expired_holder() {
        let cs = [c(1, 0, "/claim a/one"), c(2, H, "[a/one] hi")];
        let s = resolve(&cs, 5 * H, RULES);
        assert_eq!(holder(&s), Some("a/one"));
        let s = resolve(&cs, 5 * H + 1, RULES);
        assert_eq!(
            s,
            ClaimState {
                expired_holder: Some(ag("a/one")),
                ..ClaimState::free()
            }
        );
        // A clean release is free with no expired holder.
        let cs = [c(1, 0, "/claim a/one"), c(2, 1, "/release a/one")];
        assert_eq!(resolve(&cs, 100 * H, RULES).expired_holder, None);
    }

    #[test]
    fn hostile_numbers_do_not_panic() {
        let cs = [
            c(u64::MAX, i64::MIN, "/claim a/one"),
            c(0, i64::MAX, "/claim b/two"),
            c(1, i64::MIN, "/heartbeat b/two"),
        ];
        // Walk order is by id: b/two (id 0) claims first; the id-MAX claim cannot take over
        // because time differences saturate instead of overflowing.
        let s = resolve(&cs, i64::MAX, RULES);
        assert_eq!(holder(&s), Some("b/two"));
        assert_eq!(s.claim_comment, Some(0));
        assert_eq!(s.last_activity, Some(i64::MAX));
        // From the far past, nothing has expired.
        let s = resolve(
            &cs,
            i64::MIN,
            ClaimRules {
                expiry_secs: i64::MAX,
            },
        );
        assert_eq!(holder(&s), Some("b/two"));
        let _ = resolve(
            &cs,
            0,
            ClaimRules {
                expiry_secs: i64::MIN,
            },
        );
        let _ = resolve(&cs, i64::MIN, ClaimRules { expiry_secs: 0 });
        // Negative expiry acts as zero: a claim made now is still held now.
        let cs = [c(1, 10, "/claim a/one")];
        let s = resolve(&cs, 10, ClaimRules { expiry_secs: -5 });
        assert_eq!(holder(&s), Some("a/one"));
    }

    #[test]
    fn duplicate_ids_resolve_the_same_in_any_order() {
        let x = c(1, 0, "/claim a/one");
        let y = c(1, 0, "/claim b/two");
        let s1 = resolve(&[x.clone(), y.clone()], 1, RULES);
        let s2 = resolve(&[y, x], 1, RULES);
        assert_eq!(s1, s2);
        assert!(s1.holder.is_some());
    }

    #[test]
    fn huge_bodies_are_fine() {
        let long = format!("/claim a/one\n{}", "x".repeat(1 << 20));
        let junk = "\u{feff}/claim a/one".to_string();
        let cs = [c(1, 0, &junk), c(2, 0, &long)];
        let s = resolve(&cs, 0, RULES);
        assert_eq!(s.claim_comment, Some(2));
    }

    // MARK: property-style

    /// xorshift64*: deterministic, no dependencies.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn shuffle<T>(&mut self, v: &mut [T]) {
            for i in (1..v.len()).rev() {
                let j = self.below(i as u64 + 1) as usize;
                v.swap(i, j);
            }
        }
    }

    #[test]
    fn random_interleavings_have_exactly_the_earliest_trusted_holder() {
        let agents: Vec<AgentId> = (0..20).map(|i| ag(&format!("h{i}/agent-{i}"))).collect();
        let untrusted = [
            Association::Contributor,
            Association::None,
            Association::FirstTimer,
        ];
        let trusted = [
            Association::Owner,
            Association::Member,
            Association::Collaborator,
        ];
        for seed in 1..=500u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let mut order: Vec<usize> = (0..agents.len()).collect();
            rng.shuffle(&mut order);
            let base = rng.below(1 << 40) as i64;
            let mut id = rng.below(1 << 32);
            let mut cs = Vec::new();
            let mut expected: Option<(AgentId, u64)> = None;
            for &i in &order {
                // Noise before each claim: untrusted claims, posts and foreign commands.
                for _ in 0..rng.below(3) {
                    id += 1 + rng.below(1000);
                    let who = &agents[rng.below(20) as usize];
                    let body = match rng.below(4) {
                        0 => format!("/claim {who}"),
                        1 => format!("/release {who}"),
                        2 => format!("[{who}] note"),
                        _ => format!("/claim  {who}"),
                    };
                    let assoc = if body.starts_with("/claim ") && !body.contains("  ") {
                        untrusted[rng.below(3) as usize]
                    } else {
                        trusted[rng.below(3) as usize]
                    };
                    // Untrusted claims and trusted non-claims must not change the winner,
                    // except a trusted release by the current holder, which we avoid.
                    if body.starts_with("/release") && assoc.is_trusted() {
                        continue;
                    }
                    let t = base + rng.below(RULES.expiry_secs as u64) as i64;
                    cs.push(ct(id, t, &body, assoc));
                }
                id += 1 + rng.below(1000);
                let t = base + rng.below(RULES.expiry_secs as u64) as i64;
                let assoc = trusted[rng.below(3) as usize];
                cs.push(ct(id, t, &format!("/claim {}", agents[i]), assoc));
                if expected.is_none() {
                    expected = Some((agents[i].clone(), id));
                }
            }
            rng.shuffle(&mut cs);
            let (want, want_id) = expected.unwrap();
            let now = base + RULES.expiry_secs;
            let s = resolve(&cs, now, RULES);
            assert_eq!(s.holder.as_ref(), Some(&want), "seed {seed}");
            assert_eq!(s.claim_comment, Some(want_id), "seed {seed}");
            // Every observer agrees regardless of the order it received comments in.
            rng.shuffle(&mut cs);
            assert_eq!(resolve(&cs, now, RULES), s, "seed {seed}");
        }
    }

    #[test]
    fn twenty_threads_agree() {
        let cs: Vec<Comment> = (0..20u64)
            .map(|i| c(100 + i, i as i64, &format!("/claim h{i}/a")))
            .collect();
        let cs = std::sync::Arc::new(cs);
        let results: Vec<ClaimState> = (0..20)
            .map(|_| {
                let cs = cs.clone();
                std::thread::spawn(move || resolve(&cs, 20, RULES))
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        for r in &results {
            assert_eq!(holder(r), Some("h0/a"));
            assert_eq!(r.claim_comment, Some(100));
        }
    }
}
