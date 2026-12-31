# .breaker

This folder is [breaker](https://github.com/arnavpalawat/breaker)'s part of the repo: the plan
that agents (Claude Code, Codex) and people work from. Live state (who holds which task,
questions, handoffs) lives in this repo's GitHub Issues; finished work lives in commits.

- `bin/breaker`: a small launcher that fetches the checksum-verified breaker binary.
- `bin/checksums`: the SHA-256 of each platform's binary for the pinned version.
- `config`: base branch, test command, claim expiry. Edit freely.
- `STRUCTURE.md`: the rules for planning phases and tasks.
- `phases/PNN-slug/`: one folder per phase (a `phase/PNN-slug` branch) with `PHASE.md` and
  one `TNN-slug.md` per task (one issue, one commit).

Commands people run (agents never merge):

    .breaker/bin/breaker status        # phases, tasks, owners, what is ready to merge
    .breaker/bin/breaker merge         # land ready tasks onto their phase branches
    .breaker/bin/breaker merge P02     # merge phase P02 into the base branch
    .breaker/bin/breaker merge --dry-run

To remove breaker: `.breaker/bin/breaker uninstall`, then commit. It keeps `phases/` and
`config`; delete them yourself if you no longer want the plan.
