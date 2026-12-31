---
name: ai-stat
description: "Checks Claude Code, Codex and Grok Build subscription usage: plan limits left, reset times, pace and reserves, plus token use and API-price values of past sessions and jobs. Use when choosing which subscription or model to launch a task, ticket, job or project on, or when asked how much usage is left."
---

ai-stat reports facts. It never chooses a model or routes work, and neither does this skill. There are no model-orchestration rules here.

## Rules
- Do not run writing commands unless the person asked for that specific action: `job start`, `job stop`, `sessions --save`, `jobs --recount` (its `--dry-run` only reads), `prices --refresh` and `migrate` (its `--dry-run` only reads). Nothing else writes.
- `--list` and `--json` session output includes parts of the person's prompts. Treat it as private.
- Output marked `"sample":true` or `SAMPLE DATA` (from `--demo`) is sample data. Never use it for decisions.

## Choosing where to launch work
1. Run `ai-stat --agent` once, when choosing. Do not re-check during the work.
2. Reserves (`reserves` field):
   - `none`: ignore reserves. Still help if the person asks about the feature.
   - `set`: if you have not read the rules in this conversation, run `ai-stat reserves --agent` once. Read them again only when `reservesFingerprint` changes. Follow them unless the person says otherwise; ai-stat enforces nothing.
   - `error`: the rules are not applied. Tell the person, with the `config` warning.
3. For each subscription or model that could do the job, lay out: `usablePercent` (or `leftPercent` with no reserves), `minutesToReset` and `pace` for every window that applies.
4. If past jobs help, run `ai-stat jobs --agent` and use `groups`: what similar jobs were valued at, by tool, billing and model.
5. Give these as facts. The person or agent decides.

With only one tool, the choice is which model, and whether to start now or wait for a reset.

## Reading limits
- `stale`, or no `leftPercent`, means unknown, not zero. A passed reset does not refresh a stale reading.
- A window with `scope` covers one model or bucket only.
- `usage_restricted` means included usage is blocked for that account whatever the percentage, unless the warning has `scope` (that model or bucket only) or `stale` (it may have lifted).
- `invalid_reading`, `reset_passed` and `possibly_cached` mean the numbers are doubtful. `field_missing` means the vendor's reply lacks something expected.
- `hints[].hint` says how to fix a failed sign-in. Pass it on; do not try to sign in yourself.
- `notInUse` marks tools not installed or not signed in. It is informational.
- `pace` is a rough straight-line figure, not a prediction. Negative `sparePoints` means use is ahead of time.
- Percentages of different plans are not equal amounts of work, and a job's value is not a share of a limit.
- Exit 3: no usable reading. `--warn-below 10 --strict` exits 4 on low or doubtful readings.

## Other commands
- `ai-stat`: table. `-v` adds logins. `--oneline`: one line.
- `ai-stat sessions . --today --agent`: tokens used today in this folder and below. `--by day`, `--worktrees`, `--id ID [--include-children]`. Ranges: `ai-stat sessions --help`.
- `ai-stat jobs ["NAME"] --agent`: started and saved jobs. `jobs --compare A B --agent` compares saved ones.

For tokens, billing and cost fields, read REFERENCE.md.
