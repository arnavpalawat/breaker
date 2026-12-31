# breaker: implementation plan (v2)

> v2, 2026-12-31. Supersedes v1 (in git history), which used git refs for shared state and
> POSIX sh. **README.md is the product spec; this file is how it is built.** Where they
> disagree, README wins and this file gets fixed.

## Decisions (dated, append-only)

- 2026-12-31: Coordination on **GitHub Issues**: one issue per task, a milestone + tracking
  issue per phase. Status lives only in `breaker:*` labels.
- 2026-12-31: **The earliest valid `/claim` comment wins** (comment ids are GitHub's ordered
  index). Only Owner/Member/Collaborator comments count. Claims expire after 4 h without
  activity from their holder (`claim_expiry_hours`).
- 2026-12-31: **The lowest issue number goes first** in `breaker next`.
- 2026-12-31: One branch per phase (`phase/PNN-slug`) and one commit per task. Agents work on
  `task/PNN-TNN` in their own worktree under `.claude/worktrees/`.
- 2026-12-31: **Nothing merges automatically.** Agents stop at `breaker ready` and push only
  their own `task/*` branch. A person runs `breaker merge` (tasks → phase) and
  `breaker merge PNN` (phase → base).
- 2026-12-31: **Headless, no `gh` required.** The token comes from env, then git's credential
  helper, then `gh` if present. Without one, breaker is read-only.
- 2026-12-31: **Rust.** One binary of about 2–3 MB (ureq + rustls + serde_json + lexopt). A repo
  carries a ~2 KB launcher plus committed checksums. The binary is fetched per version and
  verified against those checksums.
- 2026-12-31: Codex is supported through `AGENTS.md`, with opt-in git hooks as enforcement.
- 2026-12-31: Added `libc` (unix only, already a transitive dependency) for `kill(pid, 0)` liveness
  checks, and serde_json `preserve_order` so merging `.claude/settings.json` keeps the user's key order.

## Architecture

```
          people / agents (Claude Code, Codex)
                 │  CLI            │ Claude hooks (stdin JSON)
                 ▼                 ▼
   cli ──► workflow / merge     hooks ─────────┐  (local only, ~ms, fail open)
             │   │   │            │            │
             │   │   └─► git      │            │
             │   └─────► plan     ▼            ▼
             │         (files)  store ◄──── sync ◄──── forge (GitHub REST)
             └───────────────────▲                       ▲
                                 └── claims (pure) ──────┘
```

- **Hot path (hooks):** read the store only. They never touch the network or git.
- **Cold path (commands and the background sync):** talk to GitHub and git.
- **The `Forge` trait** is the only thing that knows about GitHub. Everything else is tested
  against `FakeForge`.

## Module map and ownership

Every module's public signatures and contract are already written in its file (as `todo!()`
stubs plus doc comments). **Keep the signatures.** If one is genuinely wrong, change it as
little as possible and say so in your report.

| Module / files | Owner | Wave | Depends on |
|---|---|---|---|
| `model`, `error`, `clock`, `git`, `config`, `forge/mod.rs` (trait + FakeForge) | foundation (done) | 0 | — |
| `claims.rs` | claims | 1 | model |
| `sanitize.rs` | sanitize | 1 | — |
| `plan.rs`, `assets/STRUCTURE.md` | plan | 1 | model |
| `store.rs` | store | 1 | model |
| `forge/github.rs`, `forge/auth.rs` | forge | 1 | model, git |
| `scaffold.rs`, `assets/agents_block.md`, `assets/breaker_readme.md` | scaffold | 1 | config |
| `githooks.rs`, `assets/githooks/*`, Codex research | codex | 1 | git |
| `release.rs`, `assets/launcher.sh`, `install.sh`, `.github/workflows/*` | release | 1 | — |
| `sync.rs` | sync | 2 | forge, store, claims, plan, sanitize |
| `hooks.rs` | hooks | 2 | store, sanitize, sync |
| `workflow.rs` | workflow | 2 | all wave 1 |
| `merge.rs` | merge | 2 | workflow, forge, git |
| `cli.rs`, `tests/e2e.rs` | cli | 3 | everything |

## Rules for every builder

1. **Stay in your own files.** Edit only the files your row names. `lib.rs`, `Cargo.toml` and the
   foundation files are frozen. If you need a change there, put it in your report instead.
2. **No new dependencies.** The fixed set is `ureq`, `serde`, `serde_json` (preserve_order), `lexopt` and
   `libc` (unix), plus `tempfile` for tests. The binary budget is about 3 MB.
3. **Tests come with the code.** Write unit tests in the same file (`#[cfg(test)]`). Use
   `FakeForge`, `git::testing::Sandbox` and `BREAKER_NOW` for time. Tests never use the network,
   the real GitHub or the user's home directory.
4. **Before you commit:** `cargo build`, `cargo test`, and
   `cargo clippy --all-targets -- -D warnings` (for your files) must all pass. Run `cargo fmt`.
5. **Never panic on input.** Anything from GitHub, files or other agents is untrusted. Return
   errors, or skip the bad item.
6. **Commits:** imperative mood, describe what and why, one logical change per commit, ending
   with the Co-Authored-By trailer.

## Testing strategy

- **Unit tests:** pure logic (claims, sanitize, plan round-trips, config, clock) gets
  exhaustive cases.
- **Git-backed tests:** `Sandbox::origin()` and `clone()` create a bare origin plus clones in a
  temp dir, so merge and claim flows run against real git.
- **End-to-end (wave 3):** two clones and several agents against one `FakeForge` (shared
  through `Arc`). It covers plan → claim race → work → ready → merge → phase merge.
- **Concurrency:** 20 threads claiming one task must produce exactly one holder (claims and
  workflow). 20 processes appending events must produce no duplicates or corruption (store).
- **Hook latency:** p95 under 10 ms for post-tool with a 5,000-event store.

## Dependencies

`ureq` 2 (rustls, json) · `serde` · `serde_json` (preserve_order) · `lexopt` · `libc` (unix). Dev: `tempfile`. Any addition needs
a dated decision above.
