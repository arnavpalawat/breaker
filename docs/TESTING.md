# Testing breaker

Two layers:

- **Unit tests** live next to the code (`#[cfg(test)]` in each `src/*.rs`). Each module's owner
  writes them; they cover pure logic exhaustively (claims, sanitize, plan round-trips, config,
  clock) and use `FakeForge`, `git::testing::Sandbox` and `BREAKER_NOW`.
- **Integration tests** live in `tests/` and exercise the public library API and the built
  binary (`env!("CARGO_BIN_EXE_breaker")`) together, the way agents and people use breaker.
  This document is about them.

```sh
cargo test                         # everything except the timing tests
cargo test --test e2e_lifecycle    # one suite
cargo test --test hooks_contract garbage   # one test (substring match)
cargo test --release --test perf -- --ignored --nocapture   # latency budgets
BREAKER_BLESS=1 cargo test --test scaffold_golden           # regenerate golden trees
```

## Ground rules every test keeps

- **No network.** GitHub is either `FakeForge` (in memory) or `tests/support/mock_github.rs`,
  a small REST server on `127.0.0.1`. `BREAKER_API_URL` always points at a local mock or at a
  closed local port, never at api.github.com.
- **No user home.** `support::init()` points `HOME`, `XDG_*` and `GH_CONFIG_DIR` at a private
  temp dir, sets `GIT_CONFIG_NOSYSTEM=1` and an empty `GIT_CONFIG_GLOBAL` (so no keychain
  credential helper, commit signing or global hooks), and removes `BREAKER_TOKEN`,
  `GITHUB_TOKEN` and `GH_TOKEN`. `Bin` runs the binary with a cleared environment and a `PATH`
  that holds only `git` plus `/usr/bin:/bin`, so `gh` is never found.
- **Real git, fake remote.** `World` creates a bare `origin` and clones whose `origin` URL is
  `git@github.com:<owner>/<name>.git`. A fake `ssh` (set as `core.sshCommand` with
  `ssh.variant=simple`) serves the bare repo locally, so `RepoSlug` parsing, `git fetch` and
  `git push` all behave as they would against GitHub, offline.
- **Deterministic claims.** `BREAKER_CLAIM_SETTLE_MS=0`. The claim protocol stays correct
  without the settle delay because every claimant re-reads the ordered comment list after
  posting.

## Layout

```
tests/
  support/mod.rs          shared helpers (below)
  support/mock_github.rs  in-memory GitHub REST server
  fixtures/hooks/*.json   recorded Claude Code hook payloads
  fixtures/repos/*        repos that init/uninstall run against
  fixtures/golden/*       expected trees after init (BREAKER_BLESS=1 regenerates)
  e2e_lifecycle.rs  e2e_race.rs  hooks_contract.rs  hostile_input.rs
  offline_readonly.rs  forge_github.rs  perf.rs  scaffold_golden.rs
  launcher.rs             launcher.sh tests (owned by the release builder)
```

### `tests/support`

| Helper | What it gives you |
|---|---|
| `init()` | Process isolation (see ground rules). Call first in every test. |
| `World::new()` | Bare origin + seed commit (README, `.gitignore` for worktrees, `src/lib.rs`), unique `owner/name`. `clone(name)` makes a clone with its own git identity. `subjects(branch)`, `origin_git(..)`, `origin_has_branch(..)` inspect the remote. |
| `SharedForge`, `FlakyForge`, `ReadOnlyForge` | Share one forge across many `Ctx`s (one GitHub, many clones); fail reads on demand; see a writable forge's state without a credential. |
| `ctx`, `ctx_at`, `ctx_in` | A `workflow::Ctx` for an agent in a primary checkout or a task worktree. |
| `plan_phase`, `fill_plan`, `TaskSpec` | Drive `phase new` → `task new` ×N → fill lint-clean files → `plan publish`. |
| `do_work` | Two commits in a task worktree plus a filled `## Outcome`, ready for `breaker ready`. |
| `Bin` | Runs the binary: `.github(&mock, token)`, `.agent("a/b")` (`BREAKER_AGENT`), `.env(k, v)`, `.run(cwd, args)`, `.run_stdin(..)`. Returns `Out { code, stdout, stderr }`. |
| `global_mock()`, `mock_repo(&world)`, `github_forge(&world, token)` | The process-wide mock server (its URL is this process's `BREAKER_API_URL`), a repo + OWNER token on it, and the real `GitHub` forge pointed at it. |
| `hook_fixture(name, cwd, session)` | A recorded payload with `{{CWD}}`, `{{SESSION}}`, `{{TRANSCRIPT}}` filled in. |
| `assert_clean_text`, `forbidden_char` | No C0/C1 controls, bidi overrides/isolates, zero-width characters or BOM. |
| `sync_retry` | `sync::sync`, retried while it reports `skipped` (see "Known test-only effects"). |
| `T0`, `HOUR` | A fixed instant (2026-12-31T12:00:00Z) and one hour in seconds. |

### The mock GitHub server

`MockGitHub::start()` serves the subset of the REST API breaker uses: `GET /user`; issues
(list with `labels`, `state`, `per_page`/`page` and `Link` headers, get, create, patch);
comments (list paginated, create); issue labels (`PUT`/`POST`/`DELETE`); repo labels; and
milestones. Every `200` GET carries an `ETag`, and a matching `If-None-Match` gets a `304`.
Pull requests appear in issue lists (as on GitHub) so exclusion is tested. Reads work without
a token (a public repo); writes need a registered token, else `401`. Comment ids are strictly
increasing across the server.

Test controls: `add_repo`, `add_token(token, login, association)`, `seed_issue`,
`seed_pull_request`, `comment_as(slug, issue, login, association, at, body)`, `set_now`,
`set_page_cap(scope, cap)` (forces pagination for one repo), `fault(method, path_substring, kind, times)` with
`Status(code)`, `RateLimited` (403 + `x-ratelimit-remaining: 0`), `TooMany` (429 +
`retry-after`) or `Drop` (close without answering), `clear_faults(scope)`, and `requests()` (a log with the auth
header, user agent, accept, API version and `If-None-Match` of every request).

`BREAKER_API_URL` is process-global, so in-process tests share one server (`global_mock()`)
and isolate themselves by repo slug. Child processes get the URL through `Bin::github`.

## What each suite guarantees

| Suite | Guarantees |
|---|---|
| `e2e_lifecycle` | The whole flow, through the library (FakeForge) and through the binary (mock GitHub): init → phase new → 3× task new → plan publish (lint gate, issues in task order, numbers written back, `Plan phase PNN: <title>` commit) → two agents in two clones take the lowest free tasks (dependencies respected) → work → ready (exactly one commit `<Title> (PNN-TNN, #N)` with a `Breaker-Task` trailer; agents never push the phase branch or `main`) → `merge --dry-run` changes nothing → `merge` lands in issue order, labels `breaker:merged`, closes issues → phase merge refuses while a task is unmerged → `merge PNN` makes one merge commit on `main` whose second parent holds exactly plan + one commit per task, and closes the tracking issue and milestone. Also: a failing test gate blocks only that task (labelled and commented, the rest land); a task branch with more than one commit is blocked; `ready` refuses an empty Outcome and runs only in a task worktree; a handoff lets the next agent continue from the pushed task branch. |
| `e2e_race` | For 2 to 10 agents spread across clones, every round has exactly one winner; losers get `Error::Conflict` naming the winner; every observer resolves the same holder, which is the earliest trusted `/claim`; only the winner's clone creates the task branch. After a release, a re-race has one new winner. Outsider claims never win. An expired claim can be taken over; a live one cannot. Through the CLI, concurrent `breaker claim` processes produce exactly one exit 0 and the rest exit 3 with `breaker: ` errors. |
| `hooks_contract` | Through the binary with recorded payloads: every event exits 0 and writes nothing to stderr for garbage (empty, truncated, non-UTF-8, wrong types, 20k-deep nesting, 2 MB), outside a git repo, without a store, with a corrupt store, and for an unknown event name. Edits (Edit, Write, MultiEdit, NotebookEdit) inside another agent's areas are denied with a reason naming the task; folder areas don't match look-alike prefixes (`src/auth/` vs `src/authority.rs`); file areas match exactly; reads and own areas are allowed. Pushes to `main`/`phase/*` (several spellings) and plain force pushes are denied with a reason naming the breaker command. SessionStart registers the session and briefs in ≤ ~150 tokens with live claims. PostToolUse shows new events once, framed by `UNTRUSTED_HEADER`, skips the agent's own, caps at 8 lines with a `breaker status` pointer. Stop blocks once per ask that mentions this agent. SessionEnd removes the session and keeps claims. In-process `hooks::run` never panics on garbage. |
| `hostile_input` | Outsiders' `/claim` and `/release` never change the holder, are stored only as "(comment from an outside account hidden)" with no agent attribution, and an outsider-only claim leaves the task claimable. Malformed or buried commands (double space, trailing words, leading space, uppercase, second line, zero-width, bidi) are not commands. ANSI, bidi, zero-width, C1 controls and newlines never reach agents; text is one line ≤ 300 chars and appears only after the untrusted header. Fake `<!-- breaker:` markers, line-start `/commands` and `[agent]` attributions are defused, both in synced events and in posts (a post can't release a task). Secrets (GitHub, Anthropic, AWS, PEM, Slack) are refused by post, ask and handoff and are neither posted nor queued; ordinary prose isn't flagged. A second issue titled like an existing task can't take it over. Path tricks (`..`, `./`, `//`, relative paths) don't bypass the area guard. |
| `offline_readonly` | With no credential: sync works and reports read-only, claiming is an `Auth` error naming the fix with nothing posted and no worktree; posts queue and flush, in order, once a credential exists. Failed flushes go back in order and post exactly once later. A network failure mid-sync leaves the last good snapshot in place and loses no queued post. Concurrent syncs skip instead of colliding. A dropped connection on the mock mid-sync recovers on the next sync. Credentials: env order `BREAKER_TOKEN` > `GITHUB_TOKEN` > `GH_TOKEN`, trimmed, blanks skipped, `Debug` redacted; git's credential helper is used without prompting. Through the binary: read-only `sync`/`status` work, `claim` exits 1 naming `GITHUB_TOKEN`, `doctor` reports read-only; tokens (valid or rejected) never appear in output or request URLs/bodies; an unreachable API fails fast with a `breaker: ` error and `sync --quiet` prints nothing. |
| `forge_github` | The real `GitHub` forge against the mock: every write round-trips; required headers (`Accept`, `X-GitHub-Api-Version`, `User-Agent: breaker/…`, `Authorization: Bearer`) and `state=all`, `per_page=100`; every page is followed, results ascend, pull requests and other labels are excluded; repeats are conditional and reuse cached bodies on 304; rate limits (403 and 429) return promptly as `Error::Http` with a retry hint; 5xx and dropped connections are errors, not panics; without a credential reads work and every write is `Error::Auth`; a rejected token never appears in errors; `author_association` is mapped faithfully (unknown → untrusted). |
| `perf` (ignored by default) | Release build, 5,000-event store and 200 claimed tasks: in-process PreToolUse p95 < 10 ms; PostToolUse p95 < 10 ms for quiet calls and separately for calls with new events; the binary end to end (process spawn included) p95 < 10 ms; `read_snapshot` p95 < 1 ms and a tail `events_after` p95 < 5 ms. `BREAKER_PERF_SCALE=3` relaxes every budget on slow machines. The non-timing `big_store_stays_correct` always runs: seq numbers never reset across rotation and the newest 2,000 events are kept. |
| `scaffold_golden` | `init` on five fixture repos (empty, existing user AGENTS/CLAUDE/settings/.gitignore, CRLF, a stale older install, a hand-tuned config) produces the golden trees; launcher, STRUCTURE.md and README.md are verbatim copies of `assets/`. Init is idempotent byte for byte, a dry run writes nothing and reports exactly what a real run writes, user text outside markers is kept verbatim, CRLF files stay CRLF, settings merges keep user keys (in order) and hooks and add every breaker hook in the documented command form, stale breaker hooks are replaced not duplicated, invalid settings JSON is never clobbered, an existing config is never overwritten, the launcher is 0755, and init never commits or edits git config. Uninstall restores every pre-existing file (byte for byte; JSON semantically), keeps `.breaker/config` and `.breaker/phases`, leaves nothing of ours behind, and is idempotent. The binary's `breaker` and `breaker uninstall` match the library, and `breaker` outside git is a clean exit 1 that writes nothing. |

## Updating goldens

Goldens hold only what depends on the fixture (AGENTS.md, CLAUDE.md, settings.json,
.gitignore, config, checksums, .gitkeep). After an intended scaffold change:

```sh
BREAKER_BLESS=1 cargo test --test scaffold_golden
git diff tests/fixtures/golden   # review every change before committing it
```

`tests/fixtures/.gitattributes` marks fixtures `-text` so CRLF fixtures survive checkout.

## Known test-only effects

- **Spurious `skipped` syncs.** A child process forked by a parallel test holds copies of this
  process's lock-file descriptors until it execs, so a sync lock released a moment ago can look
  held and `sync` returns `skipped: true`. Production treats that as benign; tests that need a
  real sync use `support::sync_retry`.
- **Shared mock.** All in-process tests in one binary share one mock server; give each test its
  own `World` (unique slug), never a fixed one, and scope faults and page caps to that slug.

## Adding a test

1. `mod support;` and `use support::*;`, then call `init()` first.
2. Build state through the public API (`plan_phase`, `workflow::*`) rather than writing
   GitHub or store data by hand, unless the test is about bad data.
3. Talk to GitHub through `FakeForge` or the mock, never the network; run the binary through
   `Bin`, never `Command::new` directly (it would inherit your HOME and tokens).
4. Assert observable behaviour (labels, comments, origin history, exit codes, hook JSON), not
   private details.
