//! Local runtime data in `<git common dir>/breaker/` (never committed; shared by every
//! worktree of a clone). OWNER: store agent.
//!
//! Requirements:
//! - Directory mode 0700, files 0600 (unix). Created on `open`.
//! - Every whole-file write is atomic (write temp in the same dir, fsync, rename).
//! - Concurrent hooks/syncs from many sessions must not corrupt anything: appends and
//!   read-modify-write sequences take an exclusive `std::fs::File::lock` on a lock file.
//! - Corrupt or unknown lines are skipped, never fatal (fail open).
//! - Hot-path reads (snapshot, events_after) must take well under 1 ms for typical sizes.
//!
//! Files: snapshot.json, events.jsonl (one StoredEvent per line), cursors/<session>,
//! sessions/<session>.json, outbox.jsonl, stamps/<name>, *.lock.
//! events.jsonl rotation: past 5000 lines keep the newest 2000; seq numbers never reset,
//! so cursors stay valid.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::model::{AgentId, Event, PhaseView, TaskId, TaskView};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub synced_at: i64,
    /// `owner/name`.
    pub repo: Option<String>,
    pub can_write: bool,
    pub phases: Vec<PhaseView>,
    pub tasks: Vec<TaskView>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// Claude `session_id`, or a generated id for other agents.
    pub id: String,
    pub agent: AgentId,
    pub worktree: PathBuf,
    pub task: Option<TaskId>,
    pub pid: u32,
    pub started_at: i64,
    /// "claude", "codex", or "human".
    pub kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredEvent {
    pub seq: u64,
    pub event: Event,
}

/// A comment waiting to be posted (offline, or read-only until a credential appears).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboxItem {
    pub id: String,
    pub issue: u64,
    pub body: String,
    pub queued_at: i64,
}

pub struct Store {
    pub dir: PathBuf,
}

/// Held lock; released on drop.
pub struct StoreLock {
    _file: std::fs::File,
}

impl Store {
    /// Opens (creating if needed) `<common_dir>/breaker`.
    pub fn open(common_dir: &Path) -> Result<Store> {
        let _ = common_dir;
        todo!("store agent")
    }

    pub fn read_snapshot(&self) -> Result<Snapshot> {
        todo!("store agent: default when missing or corrupt")
    }
    pub fn write_snapshot(&self, s: &Snapshot) -> Result<()> {
        let _ = s;
        todo!("store agent")
    }

    /// Appends events whose `id` isn't already stored; returns how many were new.
    pub fn append_events(&self, events: &[Event]) -> Result<usize> {
        let _ = events;
        todo!("store agent")
    }
    /// Events with seq > `after`, oldest first, and the highest seq seen (or `after`).
    pub fn events_after(&self, after: u64) -> Result<(Vec<StoredEvent>, u64)> {
        let _ = after;
        todo!("store agent")
    }
    /// The highest seq currently stored (0 when empty).
    pub fn last_seq(&self) -> Result<u64> {
        todo!("store agent")
    }

    pub fn cursor(&self, session: &str) -> Result<Option<u64>> {
        let _ = session;
        todo!("store agent")
    }
    pub fn set_cursor(&self, session: &str, seq: u64) -> Result<()> {
        let _ = (session, seq);
        todo!("store agent")
    }

    pub fn put_session(&self, s: &Session) -> Result<()> {
        let _ = s;
        todo!("store agent")
    }
    pub fn sessions(&self) -> Result<Vec<Session>> {
        todo!("store agent")
    }
    pub fn session(&self, id: &str) -> Result<Option<Session>> {
        let _ = id;
        todo!("store agent")
    }
    pub fn remove_session(&self, id: &str) -> Result<()> {
        let _ = id;
        todo!("store agent")
    }
    /// The most recently started live session registered for `worktree` (pid still alive).
    pub fn session_for_worktree(&self, worktree: &Path) -> Result<Option<Session>> {
        let _ = worktree;
        todo!("store agent")
    }

    pub fn outbox_push(&self, item: OutboxItem) -> Result<()> {
        let _ = item;
        todo!("store agent")
    }
    /// Removes and returns every queued item, oldest first. Put failures back with `outbox_push`.
    pub fn outbox_take(&self) -> Result<Vec<OutboxItem>> {
        todo!("store agent")
    }

    /// Blocking exclusive lock on `<name>.lock`.
    pub fn lock(&self, name: &str) -> Result<StoreLock> {
        let _ = name;
        todo!("store agent")
    }
    /// Non-blocking; None if someone else holds it.
    pub fn try_lock(&self, name: &str) -> Result<Option<StoreLock>> {
        let _ = name;
        todo!("store agent")
    }

    /// True (and records `now`) if at least `min_secs` passed since the last allowed call
    /// for `name`; false otherwise. Used to throttle background syncs.
    pub fn throttle(&self, name: &str, min_secs: i64, now: i64) -> Result<bool> {
        let _ = (name, min_secs, now);
        todo!("store agent")
    }
}

/// Finds the git common dir for `path` WITHOUT running git (hooks must be fast): walk up to
/// the first `.git`; if it's a directory that's the answer; if it's a file `gitdir: X`, read
/// `X/commondir` (relative to X) when present, else X.
pub fn find_common_dir(path: &Path) -> Option<PathBuf> {
    let _ = path;
    todo!("store agent")
}

/// The worktree root containing `path` (the directory holding the nearest `.git`), no git.
pub fn find_worktree_root(path: &Path) -> Option<PathBuf> {
    let _ = path;
    todo!("store agent")
}
