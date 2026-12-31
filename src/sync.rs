//! GitHub → local snapshot and events; outbox → GitHub. OWNER: sync agent (wave 2).
//!
//! `sync` steps:
//! 1. List issues labelled `breaker` (one paginated call; ETags make repeats cheap).
//! 2. Map each to a phase or task via `model::parse_issue_title`; areas/depends_on come
//!    from the plan files (matched by task id), status from labels.
//! 3. For each OPEN task issue: list comments, `claims::resolve` with the config expiry;
//!    turn comments not yet stored into Events (kind from the bot command or Post/Ask;
//!    text through sanitize::neutralize + one_line(300); untrusted authors' comments are
//!    stored as kind Post with text "(comment from an outside account hidden)").
//! 4. Flush the outbox if the forge can write (failed items go back, in order).
//! 5. Write the snapshot (repo, can_write, phases, tasks, synced_at = now).
//! Holds the store lock "sync" for the whole run (try_lock: if held, return Ok with
//! `skipped = true`). Never panics on bad data: skip and continue.

use std::path::Path;

use crate::config::Config;
use crate::error::Result;
use crate::forge::Forge;
use crate::plan::Phase;
use crate::store::Store;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub skipped: bool,
    pub tasks: usize,
    pub new_events: usize,
    pub posted: usize,
    pub read_only: bool,
}

pub fn sync(
    forge: &dyn Forge,
    store: &Store,
    phases: &[Phase],
    cfg: &Config,
    now: i64,
) -> Result<SyncReport> {
    let _ = (forge, store, phases, cfg, now);
    todo!("sync agent")
}

/// Starts `<exe> sync --quiet` detached in `repo_root` if the "bg-sync" throttle allows
/// (min 20 s). Returns immediately; never waits on the child. Errors are swallowed by callers.
pub fn spawn_background(exe: &Path, repo_root: &Path, store: &Store, now: i64) -> Result<bool> {
    let _ = (exe, repo_root, store, now);
    todo!("sync agent")
}
