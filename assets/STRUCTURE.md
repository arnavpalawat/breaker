# Planning phases and tasks

How to write `.breaker/phases/`. Every agent that PLANS work follows this file; `breaker lint`
checks every rule marked with a `rule-id`. Workers read it to know what a task promises.

## 1. Purpose

A plan is the hand-off contract between the planner and agents who have never seen the
conversation that produced it. A task file must let a stranger build, test and commit the
change alone, in parallel with other agents, without asking anything.

- **Phase** = one major feature = one branch `phase/PNN-slug` = one milestone + tracking issue.
- **Task** = one micro feature = one commit on the phase branch = one issue.
- The **file** holds the spec, the **issue** holds live state (claims, questions), the
  **commit** holds the result. Never copy state between them.

## 2. Directory and naming

```
.breaker/phases/
  P01-cli-skeleton/          PNN-slug       phase directory
    PHASE.md                                exactly this name
    T01-parse-args.md        TNN-slug.md    one file per task
    T02-help-output.md
```

- `PNN` / `TNN`: two digits, 01–99. Task ids are `PNN-TNN` (e.g. `P02-T03`).
- Numbers set the order and are **never reused**: `breaker phase new` / `task new` take the
  highest existing number + 1. Don't renumber; don't fill gaps. Use the commands to create files.
- Slug: lowercase `a-z0-9` words joined by `-`, at most 40 chars (`slug-format`). The
  commands derive it from the title.
- The directory number, file number and front-matter id must agree, and `branch` must be
  `phase/<dir name>` (`name-matches-frontmatter`). No two phases/tasks share an id (`id-duplicate`).
- Other names in `.breaker/phases/` are ignored, and so are symlinked phase dirs and task files.
  A symlinked `.breaker`, `phases` or `PHASE.md`, or a non-regular file, is an error.

## 3. File format (exact)

Front matter between two `---` lines, then `## ` sections.

- Front matter lines: `key: value`, `key: [a, b]`, `key:` (empty) or `# comment`. No
  indentation, no nesting, no repeated or unknown keys (all are parse errors that stop every
  breaker command until fixed). Values are plain text; wrap in `"..."` when a value starts
  with `[ " ' #`, contains ` #`, or (inside a list) contains `, [ ] " ' #`. A trailing
  ` # comment` is allowed after unquoted values.
- A section starts at a line beginning `## ` (column 0). Inside a code fence (a line starting
  with three backticks or `~~~` at column 0) `## ` lines are text. Names match
  case-insensitively; each known section at most once; no text before the first section.
- Unknown sections are kept, but moved after the known ones when breaker rewrites the file.
- List sections (Acceptance, Exit criteria, Decisions): each `- ` (or `* `, `+ `, `1. `) line
  starts an item; following lines continue it. breaker rewrites them as `- …` with
  2-space continuation lines.
- breaker rewrites files in canonical form: keys and sections in the order below, trailing
  spaces removed. Write them in that form and diffs stay clean.

## 4. PHASE.md template

```markdown
---
phase: P02
title: Auth
branch: phase/P02-auth
issue:
milestone:
depends_on: [P01]
---

## Goal

The single outcome this phase delivers, in one or two sentences.

## Scope

What is in: the user-visible capabilities and the modules touched.

## Out of scope

What a reader might expect but is deliberately not here (and where it goes instead).

## Exit criteria

- Checkable conditions that mean the phase can merge into the base branch.

## Tasks

| id | title | issue | depends_on |
|---|---|---|---|

## Decisions

- 2026-01-15: Dated one-line decisions and spec corrections, oldest first.
```

| Key / section | Meaning | Who writes |
|---|---|---|
| `phase`, `title`, `branch` | Id, human title, git branch (`phase/PNN-slug`) | `breaker phase new` |
| `issue`, `milestone` | Tracking issue and milestone numbers; empty until published | breaker |
| `depends_on` | Earlier phases that must merge first (`phase-deps-backwards`) | planner |
| Goal | One outcome. Required (`required-sections`) | planner |
| Scope / Out of scope | The fence around the phase. Out of scope prevents scope creep | planner |
| Exit criteria | Required, ≥ 1 real bullet (`required-sections`, `acceptance-nonempty`) | planner |
| Tasks | **Generated** from the task files on every rewrite; edits are lost | breaker |
| Decisions | Append-only log; corrections to frozen tasks go here | anyone |

## 5. Task file template

```markdown
---
task: P02-T03
title: Rotate refresh tokens
issue:
depends_on: [P02-T01]
areas: [src/auth/refresh.rs, tests/auth/]
size: S
---

## Goal

One or two sentences naming the single change this commit makes. Say why in the second.

## Context

Files to read, contracts and invariants to keep, links to decisions. Everything a newcomer
needs; nothing that only makes sense to whoever wrote it.

## Acceptance

- Each bullet names a test, a command, or observable behaviour.

## Plan

1. Optional numbered steps.

## Outcome
```

| Key / section | Rules |
|---|---|
| `task` | `PNN-TNN`, equal to the file and directory numbers. |
| `title` | Imperative ("Add …", not "Added"/"Adds"), ≤ 54 chars, no final period; becomes the commit subject and issue title (`title-required`, `title-commit`). |
| `issue` | Empty; `breaker plan publish` fills it. Never reuse a number (`issue-duplicate`). |
| `depends_on` | Task ids that must merge first (section 8). |
| `areas` | Files and folders this task may change. Folders end with `/` and cover everything below. Relative to the repo root; no `..`, `\`, `//`, leading `/`, or globs (`areas-empty`, `areas-format`). Hooks block edits outside them. |
| `size` | `S` or `M` (section 6). |
| Goal | Required. One change (`goal-compound`). |
| Context | Self-contained. Never "as discussed", "see chat", "like before". |
| Acceptance | Required, ≥ 1 checkable bullet (section 9). |
| Plan | Optional. Steps, not a second spec. |
| Outcome | Empty when planned; the worker fills it (section 11). |

## 6. Sizing

| Size | Changed lines | Typical shape |
|---|---|---|
| **S** | ≤ ~150 | One function or endpoint plus its tests; a migration; a config switch with docs. |
| **M** | ≤ ~400 | A small module with tests; one endpoint across handler, store and tests. |
| **L** | more | **Not allowed** (`task-size`). Split it. |

Split an L by seam, not by layer-for-its-own-sake: "add token model" (S) → "add login
endpoint" (M, depends on it) → "add refresh rotation" (S). Each piece must compile, pass the
tests and be useful on its own; "write the code" + "write the tests" is not a split.

## 7. Parallelism: disjoint areas

Agents work on a phase at the same time. Two tasks in one phase may run together only if
nothing either may touch overlaps (`areas-overlap`): `src/auth/` overlaps
`src/auth/token.rs`; `src/auth/token.rs` and `src/auth/login.rs` don't.

- Give each task its own files. Put shared edits (a route table, `mod.rs`, a registry) in
  one early task that the others depend on.
- If two tasks must touch the same file, make one depend on the other (directly or through
  a chain); they then run in sequence and the overlap is allowed.
- Prefer many narrow file areas over one broad folder. `./` (whole repo) blocks all parallelism.

## 8. Dependencies

- A task may depend only on **lower-numbered tasks in its phase** or on **tasks in earlier
  phases** (`deps-backwards`); every id must exist (`deps-unknown`). Self-dependencies and
  cycles are therefore impossible.
- A phase may depend only on earlier phases (`phase-deps-backwards`).
- Number tasks in the order they should run: `breaker next` hands out the lowest-numbered
  open task whose dependencies are merged.
- Depend on what you need, not on everything before you; extra edges serialize the phase.

## 9. Acceptance criteria

Each bullet is one fact a reviewer can check without asking: it names a test, a command
with its expected result, or behaviour someone can observe. No empty or placeholder bullets
(`TODO`, `TBD`, `...`) (`acceptance-nonempty`).

| Bad | Good |
|---|---|
| Login works. | `POST /login` with a valid password returns 200 and sets `refresh` cookie; test `login_ok`. |
| Handle errors properly. | A wrong password returns 401 with body `{"error":"invalid_credentials"}`; test `login_bad_password`. |
| Code is clean. | `cargo clippy --all-targets -- -D warnings` passes. |
| Fast enough. | `bench_login` p95 < 20 ms on the CI runner. |
| Tests added. | `cargo test auth::refresh` runs ≥ 3 new tests covering expiry, reuse and rotation. |

Phase **Exit criteria** follow the same rules, at feature level ("a new user can sign up,
log in and refresh a session end to end; test `e2e_auth`").

## 10. Freezing: the spec after a claim

Once a task is claimed its file is **frozen**. The worker builds what it says; nobody edits
Goal, Context, Acceptance, `areas` or `depends_on`.

- A correction goes in an issue comment (`breaker post`) **and** a dated line under the
  phase's `## Decisions`: `- 2026-02-03: P02-T03 also clears old cookies (issue #43).`
- If the task is wrong beyond a correction, the worker releases it (`breaker handoff`) and
  the planner adds a new task. Never widen a claimed task.
- The only part of a claimed task file the worker writes is `## Outcome`.

## 11. Outcome (filled by the worker)

Written in the task's own commit, before `breaker ready`. The first paragraph becomes the
commit body, so start with it.

```markdown
## Outcome

Rotates refresh tokens on every use and rejects a reused token by revoking the family.

- Changed: src/auth/refresh.rs, tests/auth/refresh.rs
- Tests: `cargo test auth::refresh` (4 new)
- Acceptance: all met
- Follow-ups: none   (work found but not done; the planner turns it into tasks)
```

## 12. Planning a phase, step by step

1. `breaker phase new "<title>"`; write Goal, Scope, Out of scope, Exit criteria.
2. List the changes, size each, split anything bigger than M, order foundations first.
3. `breaker task new "<title>" --phase PNN` for each, in that order; fill every file.
4. `breaker lint` until no errors; then `breaker plan publish PNN` (one commit
   `Plan phase PNN: <title>`, issues created in task order).

## 13. Pre-publish checklist

- [ ] Phase Goal is one outcome; Out of scope names the tempting extras.
- [ ] Every task's Goal is one change; no "and" joining two changes.
- [ ] Every task is S or M and compiles, passes tests and is useful alone.
- [ ] Context stands alone: files to read, contracts to keep, no "as discussed".
- [ ] Every Acceptance bullet names a test, a command or observable behaviour.
- [ ] `areas` are minimal, relative, and disjoint unless linked by `depends_on`.
- [ ] Dependencies point backwards and are only the real ones.
- [ ] Task numbers match the order the work should happen.
- [ ] `breaker lint` reports no errors.

## 14. Lint rules

| Rule id | Checks | Level |
|---|---|---|
| `name-matches-frontmatter` | dir/file numbers equal the ids; task is in its phase's dir; `branch` is `phase/<dir>`; file is `PHASE.md` | error |
| `id-duplicate` | no two phases or tasks share an id | error |
| `slug-format` | slug is `[a-z0-9]` words joined by `-`, ≤ 40 chars | error |
| `title-required` | every phase and task has a title | error |
| `title-commit` | task titles pass the commit subject rules (section 15); a phase's `Plan phase PNN: <title>` fits 72 chars | error |
| `required-sections` | task: Goal and ≥ 1 Acceptance bullet; phase: Goal and ≥ 1 Exit criteria bullet | error |
| `acceptance-nonempty` | no empty or placeholder (`TODO`, `TBD`, `...`) Acceptance / Exit criteria bullet | error |
| `task-size` | `size: L` | error |
| `deps-unknown` | every `depends_on` id exists | error |
| `deps-backwards` | task deps are lower tasks in the phase or tasks in earlier phases | error |
| `phase-deps-backwards` | phase deps are earlier phases | error |
| `areas-empty` | every task lists at least one area | error |
| `areas-format` | areas are relative, without `..`, `\`, `//` or glob characters | error |
| `areas-overlap` | two tasks in a phase overlap and neither depends on the other, even indirectly | error |
| `issue-duplicate` | an issue number appears on two phases/tasks | error |
| `goal-compound` | the Goal's first sentence contains the word "and" | warning |

Parse errors (bad front matter, unknown key, missing `size`, duplicate section) are not lint
issues: they stop every command and name the file and line to fix.

## 15. Commit messages

Every task lands as exactly one commit, so its message is the changelog. `breaker ready`
writes it; nobody types it. The format:

```text
Add refresh token rotation (P02-T03, #43)

Rotates refresh tokens on every use and rejects a reused token by
revoking the family.

Breaker-Task: P02-T03
```

- **Subject:** the task title, then ` (PNN-TNN, #issue)`. At most 72 characters, capitalized,
  imperative mood ("Add", "Fix", "Remove": what applying the commit does), no final period.
  Placeholders like "WIP", "misc" or "stuff" are refused.
- **Body:** the first paragraph of `## Outcome`, re-wrapped at 72 columns. Say what changed
  and how it was verified. It is required.
- **Trailer:** exactly one `Breaker-Task: PNN-TNN`, in the last paragraph. Other trailers
  (`Co-Authored-By: …`) may follow it.
- **Other commits breaker makes:** `Plan phase PNN: <title>` (plan publish) and
  `Merge branch 'phase/PNN-slug'` (phase merge). Commits on a `task/*` branch before
  `breaker ready` can say anything; `ready` squashes them.
- **Where it's enforced:** `breaker lint` checks titles (`title-commit`) before publishing;
  `breaker ready` refuses to write a message that breaks a rule and changes nothing;
  `breaker merge` blocks a task whose commit breaks one (for example a hand-made commit).
  `breaker lint --commit <file>` checks any message (use `-` for stdin).

Rule ids in errors: `subject-empty`, `subject-length`, `subject-capital`,
`subject-imperative`, `subject-period`, `blank-line`, `body-width`, `secret`, `task-suffix`,
`task-trailer`, `body-required`.
