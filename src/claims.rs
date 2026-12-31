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
pub fn parse_command(body: &str) -> Option<BotCommand> {
    let _ = body;
    todo!("claims agent")
}

/// The agent a post is attributed to: `[arnav/agent-3] text` → Some(agent). None otherwise.
pub fn post_author(body: &str) -> Option<AgentId> {
    let _ = body;
    todo!("claims agent")
}

/// Renders a command as the exact comment body to post (`/claim arnav/agent-3`).
pub fn render_command(cmd: &BotCommand) -> String {
    let _ = cmd;
    todo!("claims agent")
}

pub fn resolve(comments: &[Comment], now: i64, rules: ClaimRules) -> ClaimState {
    let _ = (comments, now, rules);
    todo!("claims agent")
}
