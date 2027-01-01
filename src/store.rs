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
//!
//! Implementation notes:
//! - Names that become file names (session ids, lock and stamp names) are encoded: bytes
//!   outside `[A-Za-z0-9_-]` become `%XX`, so `..`, `/` and NUL can never escape the store.
//!   Encoded names never start with `.`, so the store's own locks (`.events.lock`,
//!   `.outbox.lock`, `.stamps.lock`) can't collide with a caller's `lock(name)`.
//! - `events.seq` holds the highest seq ever assigned. It is written after the lines it
//!   covers, and the writer also takes the max over the seqs in `events.jsonl`, so seqs are
//!   never reused even if `events.seq` is lost or stale.
//! - Lines in `events.jsonl` are in strictly increasing seq order (appends happen under the
//!   lock), which lets `events_after` scan backwards from the end and stop early.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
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

/// Rotate `events.jsonl` once it has more than this many lines...
const ROTATE_AFTER: usize = 5000;
/// ...keeping this many of the newest.
const ROTATE_KEEP: usize = 2000;
/// Longest encoded name allowed as a file name component (leaves room for suffixes).
const MAX_KEY_LEN: usize = 200;
/// A `.git` or `commondir` file larger than this is not a pointer.
const MAX_GITFILE_LEN: u64 = 4096;

const EVENTS: &str = "events.jsonl";
const EVENTS_SEQ: &str = "events.seq";
const EVENTS_LOCK: &str = ".events";
const OUTBOX: &str = "outbox.jsonl";
const OUTBOX_LOCK: &str = ".outbox";
const STAMPS_LOCK: &str = ".stamps";
const SNAPSHOT: &str = "snapshot.json";
const CURSORS: &str = "cursors";
const SESSIONS: &str = "sessions";
const STAMPS: &str = "stamps";

impl Store {
    /// Opens (creating if needed) `<common_dir>/breaker`.
    pub fn open(common_dir: &Path) -> Result<Store> {
        if !common_dir.is_dir() {
            return Err(Error::NotFound(format!(
                "git directory {} does not exist",
                common_dir.display()
            )));
        }
        let dir = common_dir.join("breaker");
        ensure_private_dir(&dir)?;
        for sub in [CURSORS, SESSIONS, STAMPS] {
            ensure_private_dir(&dir.join(sub))?;
        }
        Ok(Store { dir })
    }

    pub fn read_snapshot(&self) -> Result<Snapshot> {
        match read_optional(&self.dir.join(SNAPSHOT))? {
            Some(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
            None => Ok(Snapshot::default()),
        }
    }
    pub fn write_snapshot(&self, s: &Snapshot) -> Result<()> {
        let bytes = serde_json::to_vec(s)?;
        atomic_write(&self.dir.join(SNAPSHOT), &bytes)
    }

    /// Appends events whose `id` isn't already stored; returns how many were new.
    pub fn append_events(&self, events: &[Event]) -> Result<usize> {
        if events.is_empty() {
            return Ok(0);
        }
        let _guard = self.lock_raw(EVENTS_LOCK)?;
        let path = self.dir.join(EVENTS);
        let existing = read_optional(&path)?.unwrap_or_default();

        let mut ids: HashSet<String> = HashSet::new();
        let mut valid_lines: Vec<&[u8]> = Vec::new();
        let mut total_lines = 0usize;
        let mut max_seq = read_seq_file(&self.dir.join(EVENTS_SEQ));
        for line in existing.split(|&b| b == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            total_lines += 1;
            // A line with a readable seq still reserves it, even if the rest is corrupt.
            if let Some(seq) = seq_prefix(line) {
                max_seq = max_seq.max(seq);
            }
            if let Ok(head) = serde_json::from_slice::<StoredHead>(line) {
                max_seq = max_seq.max(head.seq);
                ids.insert(head.event.id);
                valid_lines.push(line);
            }
        }

        let mut seq = max_seq;
        let mut fresh = Vec::new();
        let mut added = 0usize;
        for e in events {
            if !ids.insert(e.id.clone()) {
                continue;
            }
            seq = seq
                .checked_add(1)
                .ok_or_else(|| Error::Other("event sequence number overflowed".into()))?;
            let stored = StoredEvent {
                seq,
                event: e.clone(),
            };
            serde_json::to_writer(&mut fresh, &stored)?;
            fresh.push(b'\n');
            added += 1;
        }
        if added == 0 {
            return Ok(0);
        }

        if total_lines + added > ROTATE_AFTER {
            let new_lines = fresh.split(|&b| b == b'\n').filter(|l| !l.is_empty());
            let all: Vec<&[u8]> = valid_lines.into_iter().chain(new_lines).collect();
            let keep = &all[all.len().saturating_sub(ROTATE_KEEP)..];
            let mut out = Vec::with_capacity(keep.iter().map(|l| l.len() + 1).sum());
            for l in keep {
                out.extend_from_slice(l);
                out.push(b'\n');
            }
            atomic_write(&path, &out)?;
        } else {
            let mut buf = Vec::with_capacity(fresh.len() + 1);
            if existing.last().is_some_and(|&b| b != b'\n') {
                // Never glue a new line onto a torn one.
                buf.push(b'\n');
            }
            buf.extend_from_slice(&fresh);
            let mut f = open_private(&path, OpenMode::Append)?;
            f.write_all(&buf)?;
            f.sync_data()?;
        }
        atomic_write(&self.dir.join(EVENTS_SEQ), seq.to_string().as_bytes())?;
        Ok(added)
    }
    /// Events with seq > `after`, oldest first, and the highest seq seen (or `after`).
    pub fn events_after(&self, after: u64) -> Result<(Vec<StoredEvent>, u64)> {
        let Some(bytes) = read_optional(&self.dir.join(EVENTS))? else {
            return Ok((Vec::new(), after));
        };
        let mut out = Vec::new();
        for line in bytes.rsplit(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            // Only a seq whose digits are known complete may end the scan: a line torn
            // inside its digits (`{"seq":12` of 1239) would otherwise stop it early and
            // hide the complete lines just above it.
            if let Some(seq) = complete_seq_prefix(line) {
                if seq <= after {
                    // Lines are in increasing seq order: nothing earlier can be newer.
                    break;
                }
            }
            if let Ok(e) = serde_json::from_slice::<StoredEvent>(line) {
                if e.seq > after {
                    out.push(e);
                }
            }
        }
        out.sort_by_key(|e| e.seq);
        out.dedup_by_key(|e| e.seq);
        let high = out.last().map_or(after, |e| e.seq.max(after));
        Ok((out, high))
    }
    /// The highest seq currently stored (0 when empty).
    pub fn last_seq(&self) -> Result<u64> {
        let from_file = read_seq_file(&self.dir.join(EVENTS_SEQ));
        let from_lines = read_optional(&self.dir.join(EVENTS))?
            .and_then(|b| b.rsplit(|&c| c == b'\n').find_map(complete_seq_prefix))
            .unwrap_or(0);
        Ok(from_file.max(from_lines))
    }

    pub fn cursor(&self, session: &str) -> Result<Option<u64>> {
        let path = self.dir.join(CURSORS).join(file_key(session)?);
        Ok(read_optional(&path)?.and_then(|b| parse_trimmed(&b)))
    }
    pub fn set_cursor(&self, session: &str, seq: u64) -> Result<()> {
        let path = self.dir.join(CURSORS).join(file_key(session)?);
        quick_write(&path, seq.to_string().as_bytes())
    }

    pub fn put_session(&self, s: &Session) -> Result<()> {
        let path = self.session_path(&s.id)?;
        atomic_write(&path, &serde_json::to_vec(s)?)
    }
    /// Every readable session record, oldest `started_at` first. Corrupt files are skipped.
    pub fn sessions(&self) -> Result<Vec<Session>> {
        let dir = self.dir.join(SESSIONS);
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let mut out = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with('.') || !name.ends_with(".json") {
                continue;
            }
            let Ok(bytes) = fs::read(entry.path()) else {
                continue;
            };
            if let Ok(s) = serde_json::from_slice::<Session>(&bytes) {
                out.push(s);
            }
        }
        out.sort_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id)));
        Ok(out)
    }
    pub fn session(&self, id: &str) -> Result<Option<Session>> {
        let path = self.session_path(id)?;
        Ok(read_optional(&path)?
            .and_then(|b| serde_json::from_slice::<Session>(&b).ok())
            .filter(|s| s.id == id))
    }
    pub fn remove_session(&self, id: &str) -> Result<()> {
        match fs::remove_file(self.session_path(id)?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }
    /// The most recently started live session registered for `worktree` (pid still alive).
    /// Paths are compared as given and, failing that, canonicalized.
    pub fn session_for_worktree(&self, worktree: &Path) -> Result<Option<Session>> {
        let target = canonical_or_same(worktree);
        Ok(self
            .sessions()?
            .into_iter()
            .filter(|s| s.worktree == worktree || canonical_or_same(&s.worktree) == target)
            .filter(|s| pid_alive(s.pid))
            .max_by(|a, b| (a.started_at, &a.id).cmp(&(b.started_at, &b.id))))
    }

    pub fn outbox_push(&self, item: OutboxItem) -> Result<()> {
        let mut line = serde_json::to_vec(&item)?;
        line.push(b'\n');
        let _guard = self.lock_raw(OUTBOX_LOCK)?;
        let path = self.dir.join(OUTBOX);
        if read_last_byte(&path)?.is_some_and(|b| b != b'\n') {
            line.insert(0, b'\n');
        }
        let mut f = open_private(&path, OpenMode::Append)?;
        f.write_all(&line)?;
        f.sync_data()?;
        Ok(())
    }
    /// Removes and returns every queued item, oldest first. Put failures back with `outbox_push`.
    pub fn outbox_take(&self) -> Result<Vec<OutboxItem>> {
        let _guard = self.lock_raw(OUTBOX_LOCK)?;
        let path = self.dir.join(OUTBOX);
        let Some(bytes) = read_optional(&path)? else {
            return Ok(Vec::new());
        };
        let items = bytes
            .split(|&b| b == b'\n')
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_slice::<OutboxItem>(l).ok())
            .collect();
        match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(items),
        }
    }

    /// Blocking exclusive lock on `<name>.lock`.
    pub fn lock(&self, name: &str) -> Result<StoreLock> {
        self.lock_raw(&file_key(name)?)
    }
    /// Non-blocking; None if someone else holds it.
    pub fn try_lock(&self, name: &str) -> Result<Option<StoreLock>> {
        let file = open_private(&self.lock_path(&file_key(name)?), OpenMode::Lock)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(StoreLock { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    /// True (and records `now`) if at least `min_secs` passed since the last allowed call
    /// for `name`; false otherwise. Used to throttle background syncs.
    ///
    /// A missing or unreadable stamp allows the call. So does a stamp in the future (the
    /// clock went backwards), which would otherwise block the caller indefinitely.
    pub fn throttle(&self, name: &str, min_secs: i64, now: i64) -> Result<bool> {
        let path = self.dir.join(STAMPS).join(file_key(name)?);
        let _guard = self.lock_raw(STAMPS_LOCK)?;
        let last: Option<i64> = read_optional(&path)?.and_then(|b| parse_trimmed(&b));
        let allowed = match last {
            None => true,
            Some(last) if last > now => true,
            Some(last) => now.saturating_sub(last) >= min_secs,
        };
        if allowed {
            quick_write(&path, now.to_string().as_bytes())?;
        }
        Ok(allowed)
    }

    fn session_path(&self, id: &str) -> Result<PathBuf> {
        Ok(self
            .dir
            .join(SESSIONS)
            .join(format!("{}.json", file_key(id)?)))
    }

    fn lock_path(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.lock"))
    }

    /// Locks `<key>.lock`, where `key` is already a safe file name component.
    fn lock_raw(&self, key: &str) -> Result<StoreLock> {
        let file = open_private(&self.lock_path(key), OpenMode::Lock)?;
        file.lock()?;
        Ok(StoreLock { _file: file })
    }
}

/// Finds the git common dir for `path` WITHOUT running git (hooks must be fast): walk up to
/// the first `.git`; if it's a directory that's the answer; if it's a file `gitdir: X`, read
/// `X/commondir` (relative to X) when present, else X.
///
/// The result is canonical, so every worktree of a clone yields the same path. A `.git`
/// file that is malformed or points at something missing gives None (the nearest `.git`
/// decides; the walk does not continue past a broken one).
pub fn find_common_dir(path: &Path) -> Option<PathBuf> {
    let root = find_worktree_root(path)?;
    let dot_git = root.join(".git");
    let meta = fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return crate::paths::canonicalize(&dot_git).ok();
    }
    let target = read_pointer(&dot_git)?;
    let target = target.strip_prefix("gitdir:")?.trim();
    if target.is_empty() {
        return None;
    }
    let gitdir = crate::paths::canonicalize(root.join(target)).ok()?;
    if !gitdir.is_dir() {
        return None;
    }
    let commondir = gitdir.join("commondir");
    if fs::symlink_metadata(&commondir).is_err() {
        return Some(gitdir);
    }
    let rel = read_pointer(&commondir)?;
    let common = crate::paths::canonicalize(gitdir.join(rel.trim())).ok()?;
    common.is_dir().then_some(common)
}

/// The worktree root containing `path` (the directory holding the nearest `.git`), no git.
/// The result is canonical; `path` itself need not exist.
pub fn find_worktree_root(path: &Path) -> Option<PathBuf> {
    let abs = std::path::absolute(path).ok()?;
    // Canonicalize the deepest existing ancestor so a missing leaf still resolves symlinks.
    let start = abs.ancestors().find_map(|a| {
        let c = crate::paths::canonicalize(a).ok()?;
        Some(c.join(abs.strip_prefix(a).ok()?))
    })?;
    start
        .ancestors()
        .find(|dir| fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

// MARK: helpers

/// Just enough of a `StoredEvent` line to dedupe.
#[derive(Deserialize)]
struct StoredHead {
    seq: u64,
    event: IdOnly,
}

#[derive(Deserialize)]
struct IdOnly {
    id: String,
}

/// The first non-empty line of a small pointer file (`.git`, `commondir`).
fn read_pointer(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_GITFILE_LEN {
        return None;
    }
    let text = fs::read_to_string(path).ok()?;
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

/// Reads the seq from a line as written by this module (`{"seq":N,...`) without parsing
/// the rest. None for anything else. (Inside a JSON string a quote is escaped, so event
/// text can never produce this prefix at the start of a line.)
fn seq_prefix(line: &[u8]) -> Option<u64> {
    let rest = line.strip_prefix(b"{\"seq\":")?;
    // A torn line may end right after the digits; its seq is still reserved.
    let end = rest
        .iter()
        .position(|b| !b.is_ascii_digit())
        .unwrap_or(rest.len());
    if end == 0 || end > 20 || rest.get(end).is_some_and(|&b| b != b',') {
        return None;
    }
    std::str::from_utf8(&rest[..end]).ok()?.parse().ok()
}

/// Like [`seq_prefix`], but only when the digits are followed by `,`, so they cannot be
/// the truncated front of a longer number.
fn complete_seq_prefix(line: &[u8]) -> Option<u64> {
    let rest = line.strip_prefix(b"{\"seq\":")?;
    let end = rest.iter().position(|b| !b.is_ascii_digit())?;
    if rest[end] != b',' {
        return None;
    }
    seq_prefix(line)
}

fn read_seq_file(path: &Path) -> u64 {
    fs::read(path)
        .ok()
        .and_then(|b| parse_trimmed(&b))
        .unwrap_or(0)
}

fn parse_trimmed<T: std::str::FromStr>(bytes: &[u8]) -> Option<T> {
    std::str::from_utf8(bytes).ok()?.trim().parse().ok()
}

/// File name component for an arbitrary name: `[A-Za-z0-9_-]` kept, every other byte
/// `%XX`. Empty or overlong names are rejected.
fn file_key(name: &str) -> Result<String> {
    if name.is_empty() {
        return Err(Error::parse("store name", "empty name"));
    }
    let mut out = String::with_capacity(name.len());
    for b in name.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
        if out.len() > MAX_KEY_LEN {
            return Err(Error::parse(
                "store name",
                format!("name too long ({} bytes)", name.len()),
            ));
        }
    }
    Ok(out)
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(b) => Ok(Some(b)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read_last_byte(path: &Path) -> Result<Option<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if f.metadata()?.len() == 0 {
        return Ok(None);
    }
    f.seek(SeekFrom::End(-1))?;
    let mut b = [0u8; 1];
    f.read_exact(&mut b)?;
    Ok(Some(b[0]))
}

fn canonical_or_same(p: &Path) -> PathBuf {
    crate::paths::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

enum OpenMode {
    Append,
    Lock,
    CreateNew,
}

fn open_private(path: &Path, mode: OpenMode) -> io::Result<File> {
    let mut o = OpenOptions::new();
    match mode {
        OpenMode::Append => o.append(true).create(true),
        OpenMode::Lock => o.read(true).write(true).create(true).truncate(false),
        OpenMode::CreateNew => o.write(true).create_new(true),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)
}

/// Writes `bytes` to `path` atomically: temp file in the same directory, fsync, rename.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_replace(path, bytes, true)
}

/// Like `atomic_write` (readers never see a partial file) but without fsync. For hot-path
/// bookkeeping (session cursors, throttle stamps) where losing the latest value in a power
/// cut only re-shows a few events or allows one extra sync; fsync costs ~5 ms on macOS.
fn quick_write(path: &Path, bytes: &[u8]) -> Result<()> {
    write_replace(path, bytes, false)
}

fn write_replace(path: &Path, bytes: &[u8], durable: bool) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = path
        .parent()
        .ok_or_else(|| Error::Other(format!("{} has no parent", path.display())))?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::Other(format!("bad file name {}", path.display())))?;
    let tmp = dir.join(format!(
        ".{name}.tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> io::Result<()> {
        let mut f = open_private(&tmp, OpenMode::CreateNew)?;
        f.write_all(bytes)?;
        if durable {
            f.sync_all()?;
        }
        drop(f);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(Error::from)
}

/// Creates `dir` with mode 0700 if missing; tightens an existing one that is group/world
/// accessible (best effort).
fn ensure_private_dir(dir: &Path) -> Result<()> {
    match fs::metadata(dir) {
        Ok(m) if m.is_dir() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if m.permissions().mode() & 0o077 != 0 {
                    let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                }
            }
            Ok(())
        }
        Ok(_) => Err(Error::Other(format!(
            "{} exists and is not a directory",
            dir.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let mut b = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            match b.create(dir) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e.into()),
                _ => Ok(()),
            }
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    // 0 and anything that turns negative as pid_t would address process groups.
    let Ok(p) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if p <= 0 {
        return false;
    }
    // SAFETY: kill with signal 0 sends nothing; it only checks existence and permission.
    let r = unsafe { libc::kill(p, 0) };
    r == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventKind, PhaseId};
    use std::time::Instant;

    fn tmp_store() -> (tempfile::TempDir, Store) {
        let t = tempfile::tempdir().unwrap();
        let common = t.path().join(".git");
        fs::create_dir(&common).unwrap();
        let s = Store::open(&common).unwrap();
        (t, s)
    }

    fn common_of(s: &Store) -> PathBuf {
        s.dir.parent().unwrap().to_path_buf()
    }

    fn ev(id: &str) -> Event {
        Event {
            id: id.to_string(),
            at: 1_700_000_000,
            agent: Some("arnav/agent-1".parse().unwrap()),
            issue: Some(7),
            task: Some(TaskId {
                phase: PhaseId(1),
                task: 2,
            }),
            kind: EventKind::Post,
            // Hostile text: quotes, newline, and something that looks like a line prefix.
            text: format!("event {id} \"q\"\n{{\"seq\":9,"),
        }
    }

    fn session(id: &str, worktree: &Path, pid: u32, started_at: i64) -> Session {
        Session {
            id: id.to_string(),
            agent: "arnav/agent-1".parse().unwrap(),
            worktree: worktree.to_path_buf(),
            task: None,
            pid,
            started_at,
            kind: "claude".into(),
        }
    }

    fn item(id: &str) -> OutboxItem {
        OutboxItem {
            id: id.into(),
            issue: 3,
            body: format!("body {id}"),
            queued_at: 5,
        }
    }

    fn file_lines(s: &Store, name: &str) -> Vec<String> {
        String::from_utf8_lossy(&fs::read(s.dir.join(name)).unwrap())
            .lines()
            .map(String::from)
            .collect()
    }

    // MARK: open, snapshot

    #[test]
    fn open_requires_existing_common_dir() {
        let t = tempfile::tempdir().unwrap();
        assert!(Store::open(&t.path().join("missing")).is_err());
        let file = t.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(Store::open(&file).is_err());
    }

    #[test]
    fn open_is_idempotent() {
        let (t, s) = tmp_store();
        let again = Store::open(&t.path().join(".git")).unwrap();
        assert_eq!(s.dir, again.dir);
        assert!(s.dir.join(SESSIONS).is_dir());
        assert!(s.dir.join(CURSORS).is_dir());
        assert!(s.dir.join(STAMPS).is_dir());
    }

    #[test]
    fn snapshot_defaults_and_round_trips() {
        let (_t, s) = tmp_store();
        assert_eq!(s.read_snapshot().unwrap(), Snapshot::default());
        let snap = Snapshot {
            synced_at: 42,
            repo: Some("o/r".into()),
            can_write: true,
            phases: vec![PhaseView {
                id: PhaseId(1),
                title: "Auth".into(),
                branch: "phase/P01-auth".into(),
                issue: Some(1),
                milestone: None,
                open: true,
            }],
            tasks: vec![],
        };
        s.write_snapshot(&snap).unwrap();
        assert_eq!(s.read_snapshot().unwrap(), snap);
        fs::write(s.dir.join(SNAPSHOT), b"{not json").unwrap();
        assert_eq!(s.read_snapshot().unwrap(), Snapshot::default());
        let leftovers = fs::read_dir(&s.dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .count();
        assert_eq!(leftovers, 0);
    }

    // MARK: events

    #[test]
    fn append_dedupes_and_assigns_increasing_seqs() {
        let (_t, s) = tmp_store();
        assert_eq!(s.last_seq().unwrap(), 0);
        assert_eq!(s.events_after(0).unwrap(), (vec![], 0));
        assert_eq!(s.events_after(7).unwrap(), (vec![], 7));
        assert_eq!(s.append_events(&[]).unwrap(), 0);
        assert_eq!(s.append_events(&[ev("c1"), ev("c2"), ev("c1")]).unwrap(), 2);
        assert_eq!(s.append_events(&[ev("c2"), ev("c3")]).unwrap(), 1);
        assert_eq!(s.append_events(&[ev("c3")]).unwrap(), 0);
        let (all, high) = s.events_after(0).unwrap();
        assert_eq!(
            all.iter()
                .map(|e| (e.seq, e.event.id.as_str()))
                .collect::<Vec<_>>(),
            vec![(1, "c1"), (2, "c2"), (3, "c3")]
        );
        assert_eq!(all[0].event, ev("c1"));
        assert_eq!(high, 3);
        assert_eq!(s.last_seq().unwrap(), 3);
        let (tail, high) = s.events_after(2).unwrap();
        assert_eq!(tail.len(), 1);
        assert_eq!(high, 3);
        assert_eq!(s.events_after(3).unwrap(), (vec![], 3));
        assert_eq!(s.events_after(99).unwrap(), (vec![], 99));
    }

    #[test]
    fn corrupt_lines_are_skipped() {
        let (_t, s) = tmp_store();
        s.append_events(&[ev("c1")]).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(s.dir.join(EVENTS))
            .unwrap();
        f.write_all(
            b"garbage\n\n{\"seq\":2,\"event\":{\"id\":\"broken\n\xff\xfe\n{\"seq\":\"x\"}\n[]\n{\"seq\":3",
        )
        .unwrap();
        drop(f);
        // Torn last line without a newline, then a fresh append.
        assert_eq!(s.append_events(&[ev("c2")]).unwrap(), 1);
        let (all, high) = s.events_after(0).unwrap();
        let ids: Vec<_> = all.iter().map(|e| e.event.id.as_str()).collect();
        assert_eq!(ids, vec!["c1", "c2"]);
        // c2 got a seq past every seq visible in the file, corrupt lines included.
        assert_eq!(all[1].seq, 4);
        assert_eq!(high, 4);
        assert_eq!(s.last_seq().unwrap(), 4);
        // The new line was not glued onto the torn one.
        assert!(file_lines(&s, EVENTS)
            .last()
            .unwrap()
            .starts_with("{\"seq\":4,"));
        // A cursor in the middle of the corruption still works.
        let (after, _) = s.events_after(1).unwrap();
        assert_eq!(after.len(), 1);
    }

    #[test]
    fn line_torn_inside_its_seq_digits_hides_nothing() {
        // Regression: a crash mid-append left `{"seq":1` (the front of 19) after complete
        // lines 13..18 that the seq file (still 12) never recorded. The truncated `1` must
        // not end the backward scan or count as the last stored seq.
        let (_t, s) = tmp_store();
        let first: Vec<Event> = (1..=12).map(|i| ev(&format!("a{i}"))).collect();
        assert_eq!(s.append_events(&first).unwrap(), 12);
        let mut tail = Vec::new();
        for seq in 13..=18 {
            let stored = StoredEvent {
                seq,
                event: ev(&format!("b{seq}")),
            };
            serde_json::to_writer(&mut tail, &stored).unwrap();
            tail.push(b'\n');
        }
        tail.extend_from_slice(b"{\"seq\":1");
        let mut f = OpenOptions::new()
            .append(true)
            .open(s.dir.join(EVENTS))
            .unwrap();
        f.write_all(&tail).unwrap();
        drop(f);
        assert_eq!(read_seq_file(&s.dir.join(EVENTS_SEQ)), 12);

        assert_eq!(s.last_seq().unwrap(), 18);
        let (got, high) = s.events_after(12).unwrap();
        assert_eq!(
            got.iter().map(|e| e.seq).collect::<Vec<_>>(),
            (13..=18).collect::<Vec<_>>()
        );
        assert_eq!(high, 18);

        assert_eq!(s.append_events(&[ev("c1")]).unwrap(), 1);
        let (got, high) = s.events_after(12).unwrap();
        assert_eq!(
            got.iter().map(|e| e.seq).collect::<Vec<_>>(),
            (13..=19).collect::<Vec<_>>()
        );
        assert_eq!(high, 19);
        assert_eq!(s.last_seq().unwrap(), 19);
    }

    #[test]
    fn complete_seq_prefix_requires_the_comma() {
        assert_eq!(complete_seq_prefix(b"{\"seq\":12,\"event\":"), Some(12));
        assert_eq!(complete_seq_prefix(b"{\"seq\":12,"), Some(12));
        assert_eq!(complete_seq_prefix(b"{\"seq\":12"), None);
        assert_eq!(complete_seq_prefix(b"{\"seq\":12\0\0"), None);
        assert_eq!(complete_seq_prefix(b"{\"seq\":,"), None);
        assert_eq!(complete_seq_prefix(b"{\"seq\":"), None);
        assert_eq!(
            complete_seq_prefix(b"{\"seq\":123456789012345678901,"),
            None
        );
        // The loose form still reserves a torn seq.
        assert_eq!(seq_prefix(b"{\"seq\":12"), Some(12));
    }

    #[test]
    fn seq_survives_losing_seq_file_or_events_file() {
        let (_t, s) = tmp_store();
        s.append_events(&[ev("a"), ev("b")]).unwrap();
        fs::remove_file(s.dir.join(EVENTS_SEQ)).unwrap();
        assert_eq!(s.last_seq().unwrap(), 2);
        s.append_events(&[ev("c")]).unwrap();
        assert_eq!(s.last_seq().unwrap(), 3);
        fs::remove_file(s.dir.join(EVENTS)).unwrap();
        assert_eq!(s.last_seq().unwrap(), 3);
        s.append_events(&[ev("d")]).unwrap();
        let (all, _) = s.events_after(0).unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].seq, 4);
        fs::write(s.dir.join(EVENTS_SEQ), b"nope").unwrap();
        assert_eq!(s.last_seq().unwrap(), 4);
    }

    #[test]
    fn rotation_keeps_newest_and_cursors_valid() {
        let (_t, s) = tmp_store();
        let batch: Vec<Event> = (0..ROTATE_AFTER).map(|i| ev(&format!("c{i}"))).collect();
        assert_eq!(s.append_events(&batch).unwrap(), ROTATE_AFTER);
        assert_eq!(file_lines(&s, EVENTS).len(), ROTATE_AFTER);
        let cursor = 4990;
        s.set_cursor("sess", cursor).unwrap();

        assert_eq!(s.append_events(&[ev("new")]).unwrap(), 1);
        assert_eq!(file_lines(&s, EVENTS).len(), ROTATE_KEEP);
        let top = ROTATE_AFTER as u64 + 1;
        assert_eq!(s.last_seq().unwrap(), top);

        let (after, high) = s.events_after(s.cursor("sess").unwrap().unwrap()).unwrap();
        assert_eq!(after.len(), 11);
        assert_eq!(after[0].seq, cursor + 1);
        assert!(after.windows(2).all(|w| w[0].seq + 1 == w[1].seq));
        assert_eq!(after.last().unwrap().event.id, "new");
        assert_eq!(high, top);
        let (all, _) = s.events_after(0).unwrap();
        assert_eq!(all.len(), ROTATE_KEEP);
        assert_eq!(all[0].seq, top - ROTATE_KEEP as u64 + 1);

        // Seqs keep counting after rotation, and ids inside the window still dedupe.
        s.append_events(&[ev("newer")]).unwrap();
        assert_eq!(s.last_seq().unwrap(), top + 1);
        assert_eq!(s.append_events(&[ev("c4999")]).unwrap(), 0);
        // A cursor from before the window just gets everything still kept.
        let (old, _) = s.events_after(10).unwrap();
        assert_eq!(old.len(), ROTATE_KEEP + 1);
    }

    #[test]
    fn concurrent_appends_have_no_duplicates_or_corruption() {
        let (_t, s) = tmp_store();
        let common = common_of(&s);
        let handles: Vec<_> = (0..20)
            .map(|t| {
                let common = common.clone();
                std::thread::spawn(move || {
                    let s = Store::open(&common).unwrap();
                    let mut added = 0;
                    let mut seen = 0;
                    for i in 0..10 {
                        let shared = ev(&format!("shared{i}"));
                        let own = ev(&format!("t{t}-{i}"));
                        added += s.append_events(&[shared, own]).unwrap();
                        let (evs, high) = s.events_after(seen).unwrap();
                        assert!(evs.windows(2).all(|w| w[0].seq < w[1].seq));
                        assert!(high >= seen);
                        seen = high;
                    }
                    added
                })
            })
            .collect();
        let added: usize = handles.into_iter().map(|h| h.join().unwrap()).sum();
        assert_eq!(added, 10 + 20 * 10);

        let lines = file_lines(&s, EVENTS);
        assert_eq!(lines.len(), 210);
        let parsed: Vec<StoredEvent> = lines
            .iter()
            .map(|l| serde_json::from_str(l).expect("corrupt line"))
            .collect();
        assert!(parsed.windows(2).all(|w| w[0].seq < w[1].seq));
        let ids: HashSet<_> = parsed.iter().map(|e| e.event.id.clone()).collect();
        assert_eq!(ids.len(), 210);
        assert_eq!(s.last_seq().unwrap(), 210);
    }

    #[test]
    fn events_after_is_fast_on_a_full_store() {
        let (_t, s) = tmp_store();
        let batch: Vec<Event> = (0..ROTATE_AFTER).map(|i| ev(&format!("c{i}"))).collect();
        s.append_events(&batch).unwrap();
        let last = s.last_seq().unwrap();
        // The hot path: a cursor near the end.
        let start = Instant::now();
        for _ in 0..10 {
            let (tail, _) = s.events_after(last - 5).unwrap();
            assert_eq!(tail.len(), 5);
        }
        let per_call = start.elapsed() / 10;
        assert!(per_call.as_millis() < 50, "events_after took {per_call:?}");
        let start = Instant::now();
        assert_eq!(s.last_seq().unwrap(), last);
        assert!(start.elapsed().as_millis() < 50);
    }

    // MARK: cursors and names

    #[test]
    fn cursors_round_trip_and_tolerate_garbage() {
        let (_t, s) = tmp_store();
        assert_eq!(s.cursor("abc").unwrap(), None);
        s.set_cursor("abc", 17).unwrap();
        assert_eq!(s.cursor("abc").unwrap(), Some(17));
        s.set_cursor("abc", u64::MAX).unwrap();
        assert_eq!(s.cursor("abc").unwrap(), Some(u64::MAX));
        fs::write(s.dir.join(CURSORS).join("abc"), b"-1").unwrap();
        assert_eq!(s.cursor("abc").unwrap(), None);
        fs::write(s.dir.join(CURSORS).join("abc"), b" 9\n").unwrap();
        assert_eq!(s.cursor("abc").unwrap(), Some(9));
    }

    #[test]
    fn hostile_names_stay_inside_the_store() {
        let (t, s) = tmp_store();
        for name in [
            "../escape",
            "../../x",
            "/abs",
            "a/b",
            "..",
            ".",
            "nul\0byte",
            "\u{e9}t\u{e9}",
            "x.lock",
            ".events",
        ] {
            s.set_cursor(name, 1).unwrap();
            assert_eq!(s.cursor(name).unwrap(), Some(1), "{name:?}");
            assert!(s.throttle(name, 10, 100).unwrap());
            drop(s.lock(name).unwrap());
            // Other tests fork (git, spawn_background); a child holds copies of our lock fds
            // until it execs, so a just-released lock can look held for a moment.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while s.try_lock(name).unwrap().is_none() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{name:?} stayed locked"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert!(!t.path().join("escape").exists());
        assert!(!t.path().join(".git/escape").exists());
        for sub in ["", CURSORS, STAMPS] {
            for entry in fs::read_dir(s.dir.join(sub)).unwrap().flatten() {
                let n = entry.file_name().to_string_lossy().into_owned();
                assert!(
                    !n.starts_with('.') || n.starts_with(".events") || n.starts_with(".stamps"),
                    "{n}"
                );
            }
        }
        // Distinct names map to distinct files.
        s.set_cursor("a/b", 5).unwrap();
        s.set_cursor("a%2Fb", 6).unwrap();
        assert_eq!(s.cursor("a/b").unwrap(), Some(5));
        assert_eq!(s.cursor("a%2Fb").unwrap(), Some(6));
        assert!(s.cursor("").is_err());
        assert!(s.set_cursor(&"x".repeat(500), 1).is_err());
        assert!(s.lock("").is_err());
        assert!(s.throttle("", 1, 1).is_err());
    }

    // MARK: sessions

    #[test]
    fn sessions_crud() {
        let (t, s) = tmp_store();
        assert!(s.sessions().unwrap().is_empty());
        let a = session("sa", t.path(), std::process::id(), 10);
        let b = session("../sb", t.path(), std::process::id(), 5);
        s.put_session(&a).unwrap();
        s.put_session(&b).unwrap();
        fs::write(s.dir.join(SESSIONS).join("junk.json"), b"{").unwrap();
        fs::write(s.dir.join(SESSIONS).join("notes.txt"), b"x").unwrap();
        assert_eq!(s.sessions().unwrap(), vec![b.clone(), a.clone()]);
        assert_eq!(s.session("sa").unwrap(), Some(a.clone()));
        assert_eq!(s.session("../sb").unwrap(), Some(b));
        assert_eq!(s.session("nope").unwrap(), None);
        assert_eq!(s.session("junk").unwrap(), None);
        // Overwrite updates in place.
        let a2 = Session {
            started_at: 11,
            ..a
        };
        s.put_session(&a2).unwrap();
        assert_eq!(s.session("sa").unwrap(), Some(a2.clone()));
        s.remove_session("../sb").unwrap();
        s.remove_session("../sb").unwrap();
        assert_eq!(s.sessions().unwrap(), vec![a2]);
    }

    #[cfg(unix)]
    #[test]
    fn session_for_worktree_picks_newest_live() {
        let (t, s) = tmp_store();
        let wt = t.path().join("wt");
        let other = t.path().join("other");
        fs::create_dir(&wt).unwrap();
        fs::create_dir(&other).unwrap();
        let me = std::process::id();
        // A reaped child's pid is (practically) dead.
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        assert!(!pid_alive(dead));
        assert!(pid_alive(me));

        assert_eq!(s.session_for_worktree(&wt).unwrap(), None);
        s.put_session(&session("old", &wt, me, 100)).unwrap();
        s.put_session(&session("newest-dead", &wt, dead, 300))
            .unwrap();
        s.put_session(&session("zero", &wt, 0, 400)).unwrap();
        s.put_session(&session("neg", &wt, u32::MAX, 500)).unwrap();
        s.put_session(&session("elsewhere", &other, me, 900))
            .unwrap();
        s.put_session(&session("new", &wt, me, 200)).unwrap();
        let pick = |p: &Path| s.session_for_worktree(p).unwrap().map(|x| x.id);
        assert_eq!(pick(&wt), Some("new".into()));
        // A non-canonical spelling of the same directory matches too.
        assert_eq!(pick(&wt.join("..").join("wt")), Some("new".into()));
        assert_eq!(pick(&other), Some("elsewhere".into()));
        s.remove_session("new").unwrap();
        assert_eq!(pick(&wt), Some("old".into()));
        s.remove_session("old").unwrap();
        assert_eq!(pick(&wt), None);
    }

    // MARK: outbox

    #[test]
    fn outbox_take_and_push_keep_order() {
        let (_t, s) = tmp_store();
        assert!(s.outbox_take().unwrap().is_empty());
        for id in ["a", "b", "c"] {
            s.outbox_push(item(id)).unwrap();
        }
        let got = s.outbox_take().unwrap();
        assert_eq!(got, vec![item("a"), item("b"), item("c")]);
        assert!(s.outbox_take().unwrap().is_empty());
        // Failures go back first, in order, then newer items.
        for it in got.into_iter().skip(1) {
            s.outbox_push(it).unwrap();
        }
        s.outbox_push(item("d")).unwrap();
        let ids: Vec<_> = s.outbox_take().unwrap().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, vec!["b", "c", "d"]);
    }

    #[test]
    fn outbox_skips_corrupt_and_torn_lines() {
        let (_t, s) = tmp_store();
        s.outbox_push(item("a")).unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(s.dir.join(OUTBOX))
            .unwrap();
        f.write_all(b"junk\n\xff\n{\"id\":\"torn\"").unwrap();
        drop(f);
        s.outbox_push(item("b")).unwrap();
        let ids: Vec<_> = s.outbox_take().unwrap().into_iter().map(|i| i.id).collect();
        assert_eq!(ids, vec!["a", "b"]);
    }

    #[test]
    fn concurrent_outbox_pushes_are_all_kept() {
        let (_t, s) = tmp_store();
        let common = common_of(&s);
        let hs: Vec<_> = (0..10)
            .map(|t| {
                let common = common.clone();
                std::thread::spawn(move || {
                    let s = Store::open(&common).unwrap();
                    for i in 0..10 {
                        s.outbox_push(item(&format!("{t}-{i}"))).unwrap();
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        let ids: HashSet<_> = s.outbox_take().unwrap().into_iter().map(|i| i.id).collect();
        assert_eq!(ids.len(), 100);
    }

    // MARK: locks and throttle

    #[test]
    fn try_lock_sees_held_lock() {
        let (_t, s) = tmp_store();
        let held = s.lock("sync").unwrap();
        assert!(s.try_lock("sync").unwrap().is_none());
        assert!(s.try_lock("other").unwrap().is_some());
        drop(held);
        assert!(s.try_lock("sync").unwrap().is_some());
    }

    #[test]
    fn user_locks_do_not_block_internal_ones() {
        let (_t, s) = tmp_store();
        let _a = s.lock("events").unwrap();
        let _b = s.lock("outbox").unwrap();
        let _c = s.lock("stamps").unwrap();
        let _d = s.lock(".events").unwrap();
        s.append_events(&[ev("x")]).unwrap();
        s.outbox_push(item("x")).unwrap();
        assert!(s.throttle("x", 1, 1).unwrap());
    }

    #[test]
    fn throttle_semantics() {
        let (_t, s) = tmp_store();
        assert!(s.throttle("bg-sync", 30, 1000).unwrap());
        assert!(!s.throttle("bg-sync", 30, 1000).unwrap());
        assert!(!s.throttle("bg-sync", 30, 1029).unwrap());
        // A denied call doesn't move the stamp.
        assert!(s.throttle("bg-sync", 30, 1030).unwrap());
        assert!(!s.throttle("bg-sync", 30, 1059).unwrap());
        // Names are independent.
        assert!(s.throttle("other", 30, 1059).unwrap());
        // Clock went backwards: allowed, and the stamp resets.
        assert!(s.throttle("bg-sync", 30, 10).unwrap());
        assert!(!s.throttle("bg-sync", 30, 20).unwrap());
        // Zero or negative interval always allows.
        assert!(s.throttle("z", 0, 5).unwrap());
        assert!(s.throttle("z", 0, 5).unwrap());
        assert!(s.throttle("z", -5, 5).unwrap());
        // Extreme values don't overflow.
        assert!(s.throttle("e", i64::MAX, i64::MIN).unwrap());
        assert!(s.throttle("e", i64::MAX, i64::MAX).unwrap());
        assert!(!s.throttle("e", i64::MAX, i64::MAX).unwrap());
        // A garbage stamp allows.
        fs::write(s.dir.join(STAMPS).join("g"), b"zzz").unwrap();
        assert!(s.throttle("g", 30, 0).unwrap());
        assert!(!s.throttle("g", 30, 1).unwrap());
    }

    #[test]
    fn throttle_allows_exactly_one_of_many_racers() {
        let (_t, s) = tmp_store();
        let common = common_of(&s);
        let hs: Vec<_> = (0..20)
            .map(|_| {
                let common = common.clone();
                std::thread::spawn(move || {
                    Store::open(&common)
                        .unwrap()
                        .throttle("bg", 60, 500)
                        .unwrap()
                })
            })
            .collect();
        let allowed = hs.into_iter().map(|h| h.join().unwrap()).filter(|&a| a);
        assert_eq!(allowed.count(), 1);
    }

    // MARK: permissions

    #[cfg(unix)]
    #[test]
    fn permissions_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let t = tempfile::tempdir().unwrap();
        let common = t.path().join(".git");
        fs::create_dir(&common).unwrap();
        // A pre-existing loose directory gets tightened.
        fs::create_dir(common.join("breaker")).unwrap();
        fs::set_permissions(common.join("breaker"), fs::Permissions::from_mode(0o755)).unwrap();
        let s = Store::open(&common).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&s.dir), 0o700);
        for sub in [CURSORS, SESSIONS, STAMPS] {
            assert_eq!(mode(&s.dir.join(sub)), 0o700, "{sub}");
        }
        s.write_snapshot(&Snapshot::default()).unwrap();
        s.append_events(&[ev("a")]).unwrap();
        s.set_cursor("x", 1).unwrap();
        s.put_session(&session("x", t.path(), 1, 1)).unwrap();
        s.outbox_push(item("a")).unwrap();
        s.throttle("x", 1, 1).unwrap();
        drop(s.lock("x").unwrap());
        let files = [
            s.dir.join(SNAPSHOT),
            s.dir.join(EVENTS),
            s.dir.join(EVENTS_SEQ),
            s.dir.join(OUTBOX),
            s.dir.join("x.lock"),
            s.dir.join(".events.lock"),
            s.dir.join(".outbox.lock"),
            s.dir.join(".stamps.lock"),
            s.dir.join(CURSORS).join("x"),
            s.dir.join(SESSIONS).join("x.json"),
            s.dir.join(STAMPS).join("x"),
        ];
        for f in files {
            assert_eq!(mode(&f), 0o600, "{}", f.display());
        }
        // Rotation rewrites keep 0600 too.
        let batch: Vec<Event> = (0..=ROTATE_AFTER).map(|i| ev(&format!("r{i}"))).collect();
        s.append_events(&batch).unwrap();
        assert_eq!(file_lines(&s, EVENTS).len(), ROTATE_KEEP);
        assert_eq!(mode(&s.dir.join(EVENTS)), 0o600);
    }

    // MARK: find_common_dir / find_worktree_root

    fn canon(p: &Path) -> PathBuf {
        crate::paths::canonicalize(p).unwrap()
    }

    #[test]
    fn finds_plain_repo_from_nested_dirs() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(repo.join("a/b/c")).unwrap();
        for p in [
            repo.clone(),
            repo.join("a/b/c"),
            repo.join("a/b/c/missing.rs"),
            repo.join("a/../a/b"),
        ] {
            assert_eq!(
                find_worktree_root(&p),
                Some(canon(&repo)),
                "{}",
                p.display()
            );
            assert_eq!(find_common_dir(&p), Some(canon(&repo.join(".git"))));
        }
    }

    #[test]
    fn no_git_anywhere_gives_none() {
        let t = tempfile::tempdir().unwrap();
        // The temp dir may itself sit inside some repo; only assert the walk doesn't
        // stop at a directory without `.git`.
        let p = t.path().join("x/y");
        fs::create_dir_all(&p).unwrap();
        if let Some(root) = find_worktree_root(&p) {
            assert!(root.join(".git").exists());
            assert!(!root.starts_with(canon(t.path())));
        }
    }

    #[test]
    fn finds_linked_worktree_with_commondir() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        let admin = repo.join(".git/worktrees/wt");
        fs::create_dir_all(&admin).unwrap();
        fs::write(admin.join("commondir"), "../..\n").unwrap();
        let wt = t.path().join("wt");
        fs::create_dir_all(wt.join("src/deep")).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        assert_eq!(find_worktree_root(&wt.join("src/deep")), Some(canon(&wt)));
        assert_eq!(
            find_common_dir(&wt.join("src/deep")),
            Some(canon(&repo.join(".git")))
        );
    }

    #[test]
    fn finds_relative_gitdir_and_absolute_commondir() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        let admin = repo.join(".git/worktrees/wt2");
        fs::create_dir_all(&admin).unwrap();
        fs::write(
            admin.join("commondir"),
            canon(&repo.join(".git")).display().to_string(),
        )
        .unwrap();
        // A worktree nested inside the main checkout, as breaker lays them out.
        let wt = repo.join(".claude/worktrees/wt2");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), "gitdir: ../../../.git/worktrees/wt2\r\n").unwrap();
        assert_eq!(find_common_dir(&wt), Some(canon(&repo.join(".git"))));
        // The nearest .git wins over the enclosing repo's.
        assert_eq!(find_worktree_root(&wt), Some(canon(&wt)));
        assert_eq!(
            find_worktree_root(&repo.join(".claude")),
            Some(canon(&repo))
        );
    }

    #[test]
    fn gitdir_without_commondir_is_the_answer() {
        // Submodule layout: a .git file pointing at .git/modules/x, no commondir.
        let t = tempfile::tempdir().unwrap();
        let module = t.path().join("super/.git/modules/sub");
        fs::create_dir_all(&module).unwrap();
        let sub = t.path().join("super/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join(".git"), "gitdir: ../.git/modules/sub").unwrap();
        assert_eq!(find_common_dir(&sub), Some(canon(&module)));
    }

    #[test]
    fn broken_git_files_give_none() {
        let t = tempfile::tempdir().unwrap();
        let cases: [&[u8]; 7] = [
            b"gitdir: /definitely/not/here",
            b"gitdir:",
            b"gitdir:    \n",
            b"not a gitdir line",
            b"",
            b"\xff\xfe",
            b"gitdir: ../nowhere",
        ];
        for (i, body) in cases.iter().enumerate() {
            let wt = t.path().join(format!("wt{i}"));
            fs::create_dir_all(&wt).unwrap();
            fs::write(wt.join(".git"), body).unwrap();
            let shown = String::from_utf8_lossy(body);
            assert_eq!(find_common_dir(&wt), None, "{shown:?}");
            assert_eq!(find_worktree_root(&wt), Some(canon(&wt)));
        }
        // gitdir pointing at a file, not a directory.
        let wf = t.path().join("wf");
        fs::create_dir_all(&wf).unwrap();
        fs::write(wf.join("target"), b"x").unwrap();
        fs::write(wf.join(".git"), "gitdir: target").unwrap();
        assert_eq!(find_common_dir(&wf), None);
        // commondir pointing nowhere, or empty.
        let admin = t.path().join("repo/.git/worktrees/x");
        fs::create_dir_all(&admin).unwrap();
        let wt = t.path().join("wtx");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join(".git"), format!("gitdir: {}", admin.display())).unwrap();
        fs::write(admin.join("commondir"), "../../../../gone").unwrap();
        assert_eq!(find_common_dir(&wt), None);
        fs::write(admin.join("commondir"), "").unwrap();
        assert_eq!(find_common_dir(&wt), None);
        // Oversized .git file.
        let big = t.path().join("big");
        fs::create_dir_all(&big).unwrap();
        let mut body = b"gitdir: ".to_vec();
        body.extend(vec![b'g'; 10_000]);
        fs::write(big.join(".git"), body).unwrap();
        assert_eq!(find_common_dir(&big), None);
    }

    #[test]
    fn real_git_layout_matches_git() {
        let sb = crate::git::testing::Sandbox::new();
        let origin = sb.origin();
        let clone = sb.clone(&origin, "one");
        let wt = sb.path("linked");
        clone
            .run(&["worktree", "add", "-q", wt.to_str().unwrap()])
            .unwrap();
        let expected = canon(&clone.common_dir().unwrap());
        assert_eq!(find_common_dir(&clone.cwd), Some(expected.clone()));
        assert_eq!(find_common_dir(&wt), Some(expected.clone()));
        assert_eq!(find_worktree_root(&wt), Some(canon(&wt)));
        assert_eq!(
            git_common_of(&wt),
            expected,
            "agrees with `git rev-parse --git-common-dir`"
        );
    }

    fn git_common_of(dir: &Path) -> PathBuf {
        canon(&crate::git::Git::new(dir).common_dir().unwrap())
    }
}
