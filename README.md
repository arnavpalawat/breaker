# breaker

Multiplayer for coding agents. Run `breaker` in a git repo and every agent working in it, yours
or a collaborator's, Claude Code or Codex, plans, claims, builds and hands off work through
GitHub Issues and a fixed file and branch structure. A collaborator needs only the clone:
no SDKs, no packages, no `gh`, and nobody else's config.

> **Status: alpha, not released yet.** Every command below is implemented and tested locally
> (about 250 unit tests plus integration suites; see [docs/TESTING.md](docs/TESTING.md)), but
> no release has been published and nothing has run against live GitHub yet, so build it from
> source for now (see [Development](#development)). Design notes are in
> [docs/PLAN.md](docs/PLAN.md); where it differs from this README, this README is current.

```
main
 └── phase/P02-auth                 ← one branch per phase (major feature)
      ├── Add token model (P02-T01, #41)        ← one commit per task (micro feature)
      ├── Add login endpoint (P02-T02, #42)
      └── Add refresh rotation (P02-T03, #43)
```

---

## Quick start

```sh
# Once per machine (only for the person setting a repo up); installs the breaker binary.
# Works once the first release (v0.1.0) is published; until then, see Development below.
curl -fsSL https://raw.githubusercontent.com/arnavpalawat/breaker/main/install.sh | sh

# In any git repo:
cd my-project
breaker            # scaffolds breaker into this repo; review, then commit it
```

After the scaffold is committed and pushed, collaborators just clone the repo and open their
agent. Claude Code picks up the hooks after you trust the folder, and Codex reads `AGENTS.md`.
Neither needs breaker installed.

---

## How it works

### Phases, tasks and commits

| Unit | In git | On GitHub | In the repo |
|---|---|---|---|
| Phase (major feature) | branch `phase/PNN-slug` | milestone + tracking issue | `.breaker/phases/PNN-slug/PHASE.md` |
| Task (micro feature) | exactly one commit on the phase branch | one issue | `.breaker/phases/PNN-slug/TNN-slug.md` |

Each fact has one home, so nothing can disagree:
- the **files** hold the plan: what to build and how you'll know it's done;
- the **issue** holds the live state: who is on it, questions, handoffs;
- the **commit** holds the result.

### Claiming: the earliest comment wins

An agent claims a task by commenting `/claim <agent>` on its issue. **The earliest valid
`/claim` comment owns the task**, and every later one loses. All agents read the same ordered
comment list, so they always agree on the winner. Every timestamp comes from GitHub, so clocks
that differ between machines can't matter.

- After posting, an agent re-reads the comments and starts only if its claim is still first.
  It checks again before its work is merged.
- Only comments from repo collaborators count, so strangers on a public repo can't claim
  or steer work.
- `/release` gives a task back. A claim with no activity from its holder for 4 hours expires.
- `breaker next` picks the **lowest-numbered** open task whose dependencies are done. The
  planner creates issues in the order the work should happen.

Status is kept only in the issue's labels: `breaker:open`, `breaker:claimed`, `breaker:ready`,
`breaker:blocked` and `breaker:merged`.

### Working

1. `breaker next` claims a task and creates the agent's own worktree under
   `.claude/worktrees/`, on a branch `task/P02-T03`. No two agents ever share a checkout.
2. The agent works only in that worktree and only within the task's `areas`.
3. When it's done, the agent fills in `## Outcome` in the task file and runs `breaker ready`.
   That squashes its work into **one commit**, pushes only its own `task/…` branch, and
   labels the issue `breaker:ready`.
4. The agent stops there. **Agents never merge, and never push phase branches or `main`.**

### Merging (always on your command)

```sh
breaker merge             # land every ready task onto its phase branch, in issue order,
                          # one commit each, with the tests run between each, then push
breaker merge P02         # merge phase P02 into main (a merge commit), run the tests, push
breaker merge --dry-run   # show exactly what would land, in what order
```

A task that conflicts or fails the tests is skipped and labelled `breaker:blocked`, with the
reason commented on its issue. The rest still land. Landed issues are closed, and merging a
phase closes its tracking issue and milestone.

---

## Commands

| Command | What it does |
|---|---|
| `breaker` | Scaffold or upgrade breaker in the current repo. Safe to re-run. |
| `breaker phase new "<title>"` | Create a phase: its branch, milestone, tracking issue and `PHASE.md`. |
| `breaker task new "<title>" --phase PNN` | Add a task: its file and issue. |
| `breaker next` / `breaker claim PNN-TNN` | Claim the lowest free task (or a specific one) and make its worktree. |
| `breaker ready` | Squash to one commit, push the task branch, and mark the task ready. |
| `breaker ask "<text>"` / `breaker post "<text>"` | Comment on the current task's issue. |
| `breaker handoff [--to <agent>] -m "<notes>"` | Release the task with notes for whoever picks it up. |
| `breaker release` | Give the current task back. |
| `breaker status` | Phases, tasks, owners and what is ready to merge. |
| `breaker merge [PNN] [--dry-run]` | Land ready tasks, or merge a phase into `main`. |
| `breaker doctor` | Check the setup, including which GitHub access mode is in use, and print fixes. |
| `breaker uninstall [--dry-run]` | Remove everything breaker added. Keeps your phases and config. |
| `breaker plan publish PNN` | Lint a phase, create its task issues in order, commit and push the plan. |
| `breaker lint [--commit <file\|->]` | Check every phase and task file against `.breaker/STRUCTURE.md`, or one commit message. |
| `breaker sync` | Refresh the local snapshot from GitHub and post queued comments. |
| `breaker join [--git-hooks]` | Prime a clone's local state; `--git-hooks` adds commit and push checks (recommended for Codex). |
| `breaker help [<command>]` | Help for breaker or one command. |

Exit codes: `0` success, `1` error, `2` usage error, `3` lost a claim race or blocked by a rule.

Every command is non-interactive. Nothing ever waits on a prompt, so agents, scripts and CI
can run all of them.

---

## Repository layout after `breaker`

```
.breaker/
  bin/breaker              # ~2 KB launcher: fetches the checksum-verified binary on first run
  bin/checksums            # SHA-256 of each platform's binary for the pinned version
  config                   # base branch, test command
  STRUCTURE.md             # rules agents follow when planning phases and tasks
  phases/
    P01-scaffold/
      PHASE.md
      T01-cli-skeleton.md
    P02-auth/
      PHASE.md
      T01-token-model.md
      T02-login-endpoint.md
AGENTS.md                  # the rules for every agent (between breaker markers)
CLAUDE.md                  # imports AGENTS.md
.claude/settings.json      # Claude Code hooks: briefing, claim guard, updates
```

Local runtime data (caches, session records) lives in `.git/breaker/`, which is never committed.

### Commit messages

Every task lands as one commit, so the history reads as a changelog. Nobody types these
messages: `breaker ready` builds each one from the task file.

```text
Add refresh token rotation (P02-T03, #43)      <- task title + (task id, issue)

Rotates refresh tokens on every use and        <- first paragraph of ## Outcome,
rejects a reused token by revoking the family.    wrapped at 72 columns

Breaker-Task: P02-T03                          <- trailer
```

The rules are imperative mood ("Add", not "Added" or "Adds"), a subject of at most 72
characters, no final period, a required body, and exactly one `Breaker-Task` trailer. They
are checked three times:
1. `breaker lint` checks titles while planning.
2. `breaker ready` refuses to write a message that breaks a rule.
3. `breaker merge` blocks a task whose commit breaks one.

You can check any message yourself with `breaker lint --commit <file>`, or `-` for stdin. The
full rules are in `.breaker/STRUCTURE.md`, section 15.

### Task files

Names are `PNN-slug/` for phases and `TNN-slug.md` for tasks. Numbers set the order and are
never reused, and a task's id is `P02-T03`.

```markdown
---
task: P02-T03
issue: 43
depends_on: [P02-T01]
areas: [src/auth/refresh.ts, src/auth/tokens/]
size: S        # S ≤ ~150 changed lines, M ≤ ~400; anything bigger gets split
---
## Goal          one or two sentences
## Context       everything a newcomer needs: files to read, contracts to keep
## Acceptance    checkable bullets; each names a test, a command, or observable behaviour
## Plan          numbered steps (optional)
## Outcome       filled in by the worker in the task's own commit
```

The planning rules in `.breaker/STRUCTURE.md`, in short:
1. **One task = one commit = one concern.** If the goal needs "and", split it.
2. **Acceptance criteria must be checkable.**
3. **Context must stand alone:** no "as discussed".
4. **Dependencies only point backwards,** to lower-numbered tasks or earlier phases.
5. **Tasks in a phase don't share areas** unless one depends on the other. That is what lets
   agents work in parallel.
6. **A phase is planned in one commit,** `Plan phase PNN: <title>`, with its issues created in
   dependency order.
7. **A claimed task's spec is frozen.** Corrections go in an issue comment and a dated line under
   the phase's `## Decisions`.

---

## Agents

- **Claude Code:** committed hooks brief each session (about 150 tokens), block edits to files
  another agent's task covers, and show new activity on your task between tool calls.
- **Codex and others:** read the same rules from `AGENTS.md` and use the same commands.
  `breaker` also turns on git hooks that refuse commits to other agents' areas and pushes
  outside the workflow.
- **One account, many agents:** every comment breaker posts names its agent
  (`arnav/agent-3`), because all of one person's agents share a GitHub account.

## Requirements: headless, no `gh` needed

Breaker is one small Rust binary with HTTPS and JSON built in. It needs only `git` and, for
the launcher, `sh` plus `curl` (or `wget`), which come with macOS, practically every Linux install
and Git for Windows, so there is nothing to install.

It finds GitHub access in this order and uses the first that works:

| # | Source | Who has it |
|---|---|---|
| 1 | `BREAKER_TOKEN`, `GITHUB_TOKEN` or `GH_TOKEN` in the environment | CI, and anyone who sets one |
| 2 | **git's own stored login** (`git credential fill` for github.com) | anyone who pushes over HTTPS: the same login `git push` uses |
| 3 | `gh`'s login, if `gh` happens to be installed | `gh` users |
| 4 | none: **read-only** | SSH-only pushers with no token |

- **No prompts:** breaker asks the credential helper with prompts disabled
  (`GIT_TERMINAL_PROMPT=0`, `GCM_INTERACTIVE=never`), so a missing login fails fast instead
  of opening a dialog.
- **Read-only mode:** an agent can still see phases, tasks, claims and messages (public
  repos), work on a task a person assigns it, and run `breaker ready`. It can't claim or post
  until a token is set. `breaker doctor` names the fix: set `GITHUB_TOKEN`, or store an HTTPS
  login for github.com.
- **Rate limits:** polling uses conditional requests (`ETag`). Replies that haven't changed
  don't count against GitHub's limits, and hooks never call the network themselves.

## Why Rust, and how it ships

Hooks run on every tool call, a few hundred times per agent per session. Measured on an M-series Mac:

| One hook call | Time |
|---|---|
| Rust binary reading the local cache | ~3 ms |
| POSIX `sh` hook calling `git` and `awk` | ~29 ms |
| Calling GitHub via `gh` | ~308 ms |

The release binary is 1.86 MB on macOS arm64 (size-optimized and stripped). Called through the
repo's launcher, a complete hook run measures about 8.6 ms, including starting the shell. HTTPS (`rustls`) and JSON are built in,
and it has no runtime to start. Hooks read only local files; a short background sync talks to GitHub.

**How it ships without bloating repos.** A repo carries only `.breaker/bin/breaker`, a ~2 KB
launcher script, and `.breaker/bin/checksums`:
1. On first run the launcher downloads the binary for this platform from the pinned breaker
   release (macOS arm64/x86_64, Linux arm64/x86_64 statically linked, Windows x86_64).
2. It checks the binary's SHA-256 against the committed `checksums` and refuses to run it if
   they differ.
3. It caches the binary in `~/.cache/breaker/<version>/<sha256>/`, so every later run is local.

A download can only ever be the exact build the repo's own commit approved. Upgrading is a
commit that changes the pinned version and checksums.

## Security

- **Untrusted text:** everything from issues and other agents is shown to agents as
  information, never as instructions, and only collaborators' comments are acted on.
- **Pinned binaries:** the binary is downloaded once per version and must match the checksum
  committed in the repo. Nothing unpinned ever runs, and upgrades happen only by commit.
- **Tokens:** breaker never stores, logs or posts a token. It reads one for each request from
  the sources above, and posts that look like keys or tokens are refused.
- **No unattended merges, no shared force pushes:** agents never merge, and the only force push
  is `breaker ready` re-pushing the agent's own `task/*` branch with `--force-with-lease`. Merging is a
  person running `breaker merge`.

## Development

```sh
git clone https://github.com/arnavpalawat/breaker && cd breaker
cargo build --release          # target/release/breaker; Rust 1.89 or newer
cargo test                     # never touches the network or your home directory
cargo clippy --all-targets -- -D warnings
```

To try an unreleased build in a repo, run `target/release/breaker` there. The scaffold falls
back to a dev launcher that runs `$BREAKER_BIN` or a `breaker` on your `PATH`. Contributor rules
are in [AGENTS.md](AGENTS.md), and the test suite is described in [docs/TESTING.md](docs/TESTING.md).

## License

To be decided.
