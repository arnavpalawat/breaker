# breaker and OpenAI Codex

Researched 2026-12-31 by web search of OpenAI's Codex docs (sources below). Codex changes
fast: re-check anything marked *uncertain*.

## What Codex reads automatically

- **`AGENTS.md`**: at session start Codex walks from the project root (usually the git root)
  down to the working directory. In each directory it reads `AGENTS.override.md`, else
  `AGENTS.md`, else a name listed in `project_doc_fallback_filenames`, so at most one file per
  directory, capped together at `project_doc_max_bytes` (32 KiB). Instructions only.
- **`.codex/config.toml`**: project-scoped config, loaded from the root down to the working
  directory, but **only when the project is trusted**. An untrusted project's `.codex/` layer is
  ignored entirely (config, hooks and rules).
- **Hooks**: on by default since about 0.124 (*uncertain*: from a third-party guide). Loaded
  from a trusted project's `.codex/hooks.json` or `[hooks]` in config, `$CODEX_HOME/hooks.json`
  and system layers. Events include `SessionStart`, `PreToolUse`, `PostToolUse`, `Stop`,
  `SessionEnd`. Each hook must also be trusted by hash in `/hooks`; a changed hook is skipped.

## What breaker relies on today

1. **`AGENTS.md`** carries the same rules block Claude gets (scaffold writes it). Codex runs
   the same `breaker` commands (`next`, `claim`, `ready`, `post`).
2. **Git hooks** (`breaker join --git-hooks`, opt-in) are the enforcement, for any agent:
   - `pre-commit` refuses staged paths inside another agent's claimed task `areas`
     (override: `BREAKER_ALLOW=1`).
   - `pre-push` refuses pushes to the base branch or `phase/*` unless `BREAKER_MERGING=1`, and
     any non-fast-forward push or deletion except on your own checked-out `task/*` branch.
   - Install sets the local `core.hooksPath` to `<git common dir>/breaker/githooks/`. It chains
     the hooks you had before (from your old `core.hooksPath`, or `.git/hooks`). Uninstall puts
     the old setting back exactly. Every worktree of a clone shares the setting.
   - Limits: `--no-verify` skips them, and they see commits and pushes, not single edits.

## A Codex hook adapter (possible, not built)

Codex's `PreToolUse` input matches Claude's closely: `session_id`, `cwd`, `hook_event_name`,
`tool_name` and `tool_input`. Codex also accepts Claude's deny output
(`hookSpecificOutput.permissionDecision = "deny"` plus a reason) or exit code 2. Shell
commands match as `Bash`; edits (`apply_patch`) match as `apply_patch`/`Edit`/`Write`. Wiring:

```json
// .codex/hooks.json  (shape mirrors Claude's settings.json "hooks")
{ "hooks": { "PreToolUse": [ { "matcher": "Bash|apply_patch|Edit|Write",
  "hooks": [ { "type": "command", "command": ".breaker/bin/breaker hook pre-tool" } ] } ] } }
```

What it needs before shipping:
- `hooks.rs` must read the edit targets out of the patch text in `apply_patch`'s `tool_input`
  (*uncertain*: the field name and patch format need checking on a live Codex), and must
  accept Codex's `session_id`.
- Users must trust the project and then trust each hook in `/hooks`. Until they do, nothing
  runs, so git hooks remain the real backstop.
- OpenAI calls tool hooks "a useful guardrail, not a complete enforcement boundary": some
  tool paths skip them, and an error or timeout can let the tool run.

## Sources (fetched 2026-12-31)

- Hooks: https://learn.chatgpt.com/docs/hooks.md (redirected from developers.openai.com/codex/hooks)
- AGENTS.md: https://developers.openai.com/codex/guides/agents-md
- Config and trust: https://developers.openai.com/codex/config-advanced
