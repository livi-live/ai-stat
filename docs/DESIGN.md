# Design rules

The rules ai-stat is built on. Change the code and this file together.

## Ground rules

- On demand only: no timers, daemons or background parts.
- Plan limits are asked for live on every run.
- Read-only toward the agent CLIs: never send a prompt, never start or resume a
  session, never inject anything.
- Never prompt the user. Never open credential files or print tokens or keys.
- Nothing is saved automatically. Only `job start`, `job stop`,
  `sessions --save`, `jobs --recount`, `prices --refresh` and `migrate` write.
  All but `migrate` write only to the ledger folder.
- No cache of limit readings, no self-update.
- What usage would have been at API list prices is shown as "valued at (API
  prices)", never as a charge. "Cost" means only money a vendor reports as paid,
  and is left out where none is reported. A reported zero is shown.
- Plan limits are the "5-hour limit" and the "weekly limit". "Allowance" means
  only the optional token budget a user sets on a job.
- A missing value is not zero: it shows as `n/a`, never as `100%` left.

## The old name

The program was called `ai-usage`. Its settings and data folders are handled
apart, each the same way:

- While the old folder has files and there is no `ai-stat` one, the old one is
  read, and a notice on standard error names `ai-stat migrate`. Standard output
  is unchanged. `--demo` neither looks nor says.
- While the data folder is in that state, `job start`, `job stop`,
  `sessions --save`, `jobs --recount` (not its dry run) and `prices --refresh`
  are refused: writing would make an `ai-stat` folder that hides the old one.
- `migrate` copies the files directly in the old folder, including recount
  backups. Links and anything else that is not a regular file are named and left
  out. Old files are never changed or removed, and a different file of the same
  name is never overwritten (exit 1). A new folder is made whole or not at all.
  `--dry-run` writes nothing.

## Files and limits

- Session logs, the ledger, the job log and `prices.json` are read, appended to
  and saved only as regular files, never through a link (folders on the way may
  be links). A linked log counts as one that could not be read. `jobs --recount`
  is the exception: it rewrites a linked ledger or job log where it points.
- Files ai-stat creates for jobs and prices are readable by their owner only
  (Unix).
- A log line over 16 MiB is skipped, and reading a log stops after 2 GiB
  (decompressed); either marks it damaged. Other files are read up to 64 MiB.
- 8 MiB of each output stream of a CLI is kept, and looking for a JSON object in
  it stops after 32 MiB of scanning.

## Running the CLIs

- Each CLI is found on `PATH` (relative entries are skipped). On Windows only
  `.exe`, `.cmd` and `.bat` count.
- Every child starts in the home folder, so that a project's settings, hooks and
  MCP servers are not loaded.
- The three tools are queried concurrently. Timeouts: 60 s for usage queries,
  30 s for status commands and Grok.
- A CLI that finishes properly gets a short grace period to exit, and helpers it
  started are left running: they may be saving a refreshed login or updating. A
  timeout or failure kills the whole process tree (a process group on Unix, a job
  object on Windows).
- Replies may be surrounded by warning text, and the last line may lack a
  newline.

## Query methods

### Claude Code

- `claude auth status --json` gives the sign-in state. `claude auth status --text`
  gives the `Login method:` line; nothing else from it is shown.
- Usage comes over the control channel of
  `claude -p --input-format stream-json --output-format stream-json --verbose`:
  send a `control_request` with subtype `initialize`, then one with subtype
  `get_usage`. No prompt is sent.
- `--no-session-persistence --safe-mode` are added. Only if stderr says one of
  them is an unknown option (an older version) is it retried without them. After
  any other failure it is not: the query has failed.
- `get_usage` is sent with `skip_behaviors: true`, so Claude Code does not scan
  local transcripts. If the request is rejected, it is sent again without.
- The reply has `rate_limits_available`, `subscription_type` and `rate_limits`,
  with windows `five_hour`, `seven_day`, `seven_day_opus` and
  `seven_day_sonnet`. Each has `utilization` (or `used_percentage`) and an
  ISO 8601 `resets_at`.
- Per-model weekly limits come from `model_scoped[]` and from `limits[]` entries
  of kind `weekly_scoped`; each model is listed once.
- `extra_usage.is_enabled` raises `paid_fallback`; with `used_credits` above zero,
  billing is `paid`.
- `rate_limits_available: true` with `rate_limits: null` is a failed query, not a
  login without limits.
- With `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC` set (not empty, `0`, `false`,
  `no` or `off`), readings are flagged `possibly_cached`.

### Codex

- `codex login status` gives the sign-in state. An API-key login is shown as
  "API key" (never the key) and flagged as per-token billing.
- `codex app-server` speaks JSON-RPC on stdio: `initialize`, `initialized`, then
  `account/rateLimits/read` and `account/read` with `refreshToken: false`.
- `rateLimits.primary` and `.secondary` have `usedPercent`,
  `windowDurationMins` (300 is 5-hour, 10080 weekly) and `resetsAt` in Unix
  seconds. `rateLimitsByLimitId` adds the other buckets; the general one is not
  repeated.
- `ordinaryUsageAllowed: false`, `spendControlReached` and
  `rateLimitReachedType` raise `usage_restricted`. A missing value says nothing.
- `credits` raises `paid_fallback`. `rateLimitResetCredits.availableCount` is
  only reported; `account/rateLimitResetCredit/consume` is never called.
- If the live query fails, the newest `payload.rate_limits` record of each bucket
  with a `primary` or `secondary` window in the five most recent rollouts (up to
  50 while the general bucket has not turned up) is shown, marked stale with its
  age and the note that it may be from a different login. A newer record without
  windows adds only its restrictions and credits. A passed reset time never
  changes the percentage.
- A live reply without a general 5-hour window gets a quiet `-v` note.
- The general bucket is `rateLimits`, completed from the entry of the same id in
  `rateLimitsByLimitId`. Windows are matched by length, whichever place each
  stands in: one `rateLimits` lacks or gives no percentage for comes from the
  other, and every distinct length is kept. A restriction or credit either one
  reports counts.
- A plan is read without a leading "ChatGPT", and an account reply that names no
  plan leaves the one the limits reply gave.

### Grok

- Only `grok usage --json`, and only if the login file exists and is larger than
  2 bytes (its size is checked, its contents are not read). Otherwise Grok is
  listed as not signed in; if the size cannot be checked at all, that is shown as
  a failed query. Neither gets a login hint. `grok` is not run without the file
  because what it does then has not been checked (it might start a sign-in).
- The reply has `status`, `plan`, `period` (`weekly` or `monthly`),
  `usedPercent`, ISO 8601 `resetsAt` and optionally `payAsYouGo.mode` and
  `.usedCents`. A missing or other period is shown as `unknown`.
- Grok has no 5-hour limit; an `n/a` row says so.
- Only `usedCents` above zero raises a warning (`paid_usage`). The meaning of
  `payAsYouGo.mode` is not documented by xAI, so no mode label, `unlimited`
  included, raises anything; `-v` shows it as it is. Missing spending is unknown,
  not zero.
- Plan usage needs the unified Grok build. The stock edition says it "can't show
  your plan's usage here yet", which gets its own warning. Any other failure is
  said only as `grok usage failed`: what Grok or curl wrote to stderr is never
  repeated, as it may quote a token or key.

## Readings that are doubtful

A negative percentage and a reset time of zero are dropped and flagged
(`invalid_reading`). A live reading whose reset time has passed is flagged
(`reset_passed`). Windows are sorted by their exact reset time.

## Missing fields

A reply that lacks a limit or field it normally has raises `field_missing`,
naming the vendor and the field. Absent and `null` count as lacking. A value that
is there but cannot be read (text for a percentage, a reset time that is no time,
a Grok period other than `weekly` or `monthly`) raises `invalid_reading` instead.
A Codex general weekly window is expected even when the general bucket is empty
or absent. Expected:

- **Claude**, subscription `pro`, `max` or `team`: the `five_hour` and
  `seven_day` windows. Any listed window: its percentage, and its reset time once
  something is used. A model limit: its percentage.
- **Codex**, live replies only: each window's length, percentage and, once
  something is used, reset time. Plan `plus` or `pro`: a general weekly window.
- **Grok**: `period` and `resetsAt`. Its percentage is not included, since it is
  left out while nothing is used; `unknown_usage` still says it is unavailable.

Never expected: the Opus, Sonnet or model limits, a Codex 5-hour window, a Grok
5-hour limit, anything from a tool that is not installed or signed in, or from a
logged (stale) reading.

## Login hints

A recovery hint names the vendor's own command (`claude auth login`,
`codex login`, `grok login`). It is given only on the CLI's own word: its status
command says it is not signed in, or something it printed or replied says the
login is missing, expired or refused. No credential file is read to decide this,
and the size of Grok's login file never earns a hint.

For Claude and Codex every part of the exchange counts: each status command,
even one that also reports a login, each error reply (including one to
`initialize`), and stderr, even when the CLI exits early. If a percentage is read
live in the end, the login has evidently recovered and there is no hint; an empty
reply or a logged figure does not show that. A failure whose text says none of
this gets no hint. The HTTP status 401 counts only as a whole number presented as
a status, and a login command's name only as part of an instruction to run it.

Stderr from a conversation is looked at line by line as it arrives and not kept.

The hint names the account that was asked. Where ai-stat set or removed the
folder variable for the query, or found it set, the command carries it:
`CODEX_HOME=~/.codex-work codex login`, or
`env -u CODEX_HOME OMARCHY_AGENT_CODEX_HOME= codex login` for the built-in folder
of a listed account (the second variable keeps Omarchy's switcher out of it).
On Windows the same is put in words, with the whole path, since a variable's
value does not expand `~`. A path is printed exactly or not at all: one that is
not printable text becomes "this account's folder", and no line to paste.

## Reset grants and credits

Looked at in December 2026, in the replies themselves and the installed help:

- **Codex** reports banked resets (`rateLimitResetCredits.availableCount`); `-v`
  shows the count, zero included, and the `expiresAt` of the available credits it
  lists. The count is authoritative: the list may be missing or shorter.
- **Claude** `get_usage` has no reset grant. It has `rate_limits.promo_credits`
  and `rate_limits.spend.balance`, both empty on the account looked at, so their
  contents are unverified. `-v` mentions them when they are not empty, with a
  figure only for a balance shaped like `spend.used` (`amount_minor`,
  `currency`, `exponent`).
- **Grok** `usage --json` has `status`, `plan`, `period`, `usedPercent`,
  `resetsAt`, `payAsYouGo` and `partialFailure`: no reset grant or credit.

**Early restarts.** No provider's reply states that a window restarted before its
time, and telling it from a single reading would be a guess, so nothing is said.
Earlier readings are not kept to compare with.

## Which accounts

For each tool: `CLAUDE_CONFIG_DIR`, `CODEX_HOME` or `GROK_HOME` if set;
otherwise, on Linux, the account Omarchy has selected; otherwise the built-in
folder. Folders listed in `accounts.conf` are added as their own labeled rows.

Session reports use the same lookup, and keep reading the built-in folder when
another account is selected, because earlier sessions are there. A session id
found in more than one folder is counted once.

## Demo mode

`--demo` shows made-up data. It runs no CLI, reads no log or settings file, and
writes nothing; `job start`, `job stop`, `sessions --save`, `jobs --recount`
(even with `--dry-run`) and `prices --refresh` are refused with exit 2. The sample replies and sessions go through the same parsing,
reports and printing as real ones, so a change to an output shows in the demo.
Everything on standard output is marked: a `SAMPLE DATA` heading (a prefix on
`--oneline`), or `"sample": true` as the first key of a JSON object, or of each
element where the output is a list. That includes help and usage text, which name
example settings paths under `--demo`. Two things are left unmarked, as neither
can be taken for usage: `--version`, and messages on standard error.

## Log formats

Logs are read line by line; invalid lines are skipped. A finished line that is
not JSON, or a file that cannot be read to the end, marks the session damaged. An
unfinished last line does not: it may be being written.

- **Claude:** `projects/<encoded-cwd>/<session-id>.jsonl` is a main session;
  `<session-id>/subagents/**/agent-*.jsonl` are its subagents. A subagent without
  a working directory inherits its parent's.
- **Codex:** `sessions/YYYY/MM/DD/rollout-*.jsonl` and `archived_sessions`,
  also `.jsonl.zst`, decompressed in memory only. A rollout present twice is read
  once: plain before compressed, then active before archived. Files with
  different names but the same session id are one session: readings both hold are
  kept once, and records from one file never replace the running total of a file
  that has none. `session_meta` gives the id, folder and parent; `turn_context` the
  model.
- **Grok 2.x:** `agent-host/sessions/<id>/meta.json` (`workspacePaths`,
  `createdAtMs`, `updatedAtMs`, `subagentInfo`) and `usage.json`
  (`session.modelUsage`, and `turns[]` with `turnId`, `endedAt` and usage by
  model).
- **Grok 1.x:** `sessions/<url-encoded-cwd>/<id>/summary.json` and
  `updates.jsonl` (`turn_completed` events). A session also present in the 2.x
  layout is not counted twice.
- **Grok prompts:** `sessions/<url-encoded-cwd>/prompt_history.jsonl`.

## Token counting

"Input" never includes cached input. Total is input + output + cached. Usage is
kept as dated events: a request, a turn or a step of a running counter.

- **Claude:** input is `input_tokens`; cached is cache reads plus cache creation,
  also kept apart as `cacheRead` and `cacheWrite`. A reply is identified by
  message id and request id (else `uuid`), and counts once across all files, using
  the copy with the most output. A reply with no id is never merged.
- **Codex:** `input_tokens` includes cache, so it is subtracted. The
  `token_usage_record` entries (once per response id) are used when they add up to
  at least the running total, which may miss compaction requests. Otherwise each
  step of the cumulative `total_token_usage` (or `thread_token_usage`) is an
  event. When the counter goes down (restarted or corrected), only that step's
  `last_token_usage` counts, or the whole total if it has none. A fork or subagent does not count
  the total it inherited, nor readings it shares with an ancestor. When the steps
  are used and a record matches no step's request, the report warns that totals
  may be low, because the record cannot be added without risking a double count.
- **Grok:** input includes cache, so it is subtracted. 2.x `turns[]` are dated
  events, once per `turnId`; whatever the session total has beyond them is one
  undated event. 1.x turn events are de-duplicated by prompt id.

### Valued at (API prices)

Shown by `jobs` always and by `sessions --cost`, which shows what usage is valued
at (API prices); `--json` and `--agent` then carry a `cost` object. Its
`apiPriceUsd` is the valued-at figure and `billedUsd` the vendor's reported cost.
Internally, amounts are integers of 10^-10 USD. In the public JSON, these two
fields are decimal USD strings or `null`.

- Each event is priced on its own before anything is added up, so long-prompt
  rates, date ranges and fork de-duplication apply to dollars as to tokens.
- Claude: `costUSD` is Claude Code's estimate, not money paid. Each snapshot's
  increase is shared among the messages it newly covers, in proportion to their
  table price. A message copied from a session whose summary already gave it a
  part gets none, and that part is not shared out again. Where there is no
  summary, the table is used. Both figures are kept
  for the same usage, as a cross-check. 5-minute and 1-hour cache writes and web
  searches have their own prices.
- Codex: cache reads and writes are priced apart. Rollouts give no write
  lifetime, so the 30-minute rate is used and said.
- Grok: `costUsdTicks` is the cost Grok reports (10^10 ticks to the dollar) and
  is kept apart from the valued-at figure. A turn of 200k input or more is priced
  request by request from `agent-host/daemon-logs` when those account for its
  tokens exactly, else at the standard rate with a note.
- A model not in the table has no price. Ids match exactly, apart from a date
  suffix and dots for hyphens.
- `prices --refresh` reads `openrouter.ai/api/v1/models` with `curl`, and saves
  `prices.json` with its own date only when confirmed. It refreshes token prices;
  long-prompt and web search prices stay built in. Each saved model lists the
  rates kept from an earlier date (`kept`, `keptFrom`), and using one is warned
  about, as are 1-hour writes and long prompts with no known rate. New Claude
  models get the standard search fee.
- `job stop` and saved jobs keep the price date and source with their figures.
  Figures from different dates are shown as mixed, an unrecorded date as
  `unknown`.
- Usage taken off a job because it was counted twice comes off at its price,
  scaled to Claude's figure.
- Where a Claude summary counts less than the messages it covers (work lost in a
  crash), the valued-at figure is marked a minimum.
- A Claude helper's `.meta.json` `finished` decides whether its count is a
  minimum, and a full `model` id there names a message that has none.

### Claude's session summary

Claude Code writes `cost-state` records into a main log: running totals per model
for the session and all its subagents, including requests with no message of
their own. They are snapshots, never summed. Their `costUSD` per model, an
estimate, is handled the same way (see "Valued at (API prices)").

- For each snapshot, model and bucket (input, output, cache read, cache write),
  only what the snapshot has beyond the messages it covers, and beyond what
  earlier snapshots already added, is added. Nothing is ever taken away.
- It covers the main log's messages before it, and subagent messages up to its
  time. Later messages are counted in full.
- The addition goes to the main session, under the model the snapshot names
  (a suffix such as `[1m]` is ignored). Which subagent caused it is not recorded,
  so `--id` on a subagent never includes it, and `--id` on the main session
  includes it with or without `--include-children`.
- Its time is `startTime + totalDuration` when that lies between the timestamps
  around the record, else the latest timestamp before it, else it is undated. It
  is not spread over the stretch before, so a range or job that cuts through
  that stretch may place it differently. Job reports read the logs again, so a
  record written after `job stop` counts if its time falls inside a stretch.
- A summary naming another `sessionId` is never counted.
- Coverage only grows: a later snapshot covers everything an earlier one did,
  even if its time is earlier.
- A message naming no model may belong to any model in the snapshot, so its
  usage is taken off what they are missing, once.
- A model name with a `[...]` suffix is compared without it. An addition is
  listed under the name the messages use.
- Account copies are merged first. The copy with more messages is kept, with the
  summaries of the others, unless one covers a message the kept copy lacks.
  Copied replies count in their most complete form.
- Snapshots are handled in order of how many messages they cover, not of when
  their sessions ended. One that covers every message another session's snapshot
  covered does not add that one's addition again. This errs on the low side.
  Recorded forks are handled before it (see "Claude forks").
- A main Claude session did not finish unless a `cost-state` record of its own,
  with a readable token count (zero counts), follows its last reply, prompt and
  tool result. A copy of it in another account folder that finished counts if it
  has every message of the kept one. See "Sessions that did not finish".
- If a later snapshot is smaller (totals restarted), it adds nothing until it
  passes what is already counted. Usage may then be low, never double.
- When a helper log is removed, the summary reports its usage as the main
  session's. For jobs, what `job stop` stored for the missing log is taken off
  what the summary added, in whichever stretch that is. This errs on the low
  side. Without a stored count, the usage simply moves to the main session.

JSON has the added part as `fromSessionSummary` (per report and per session),
and `--agent` as a token count; all are left out when zero. The table says it in
a plain line, not a warning.

### Claude forks

A fork (`--fork-session`) writes a new log with a copy of its parent's messages
(not of its helper logs), and its summary carries the parent's totals on. It says
so in a `derived-from` record with `via: "fork"`; `via: "compact"` is not a fork.
The record naming the session itself is used, else one naming none. Of several
parents, the one the others do not descend from is direct.

- The **branch point** is the parent message that the fork's first new entry has
  as `parentUuid`, else the last one they share. The **base** is the totals of the
  parent's `cost-state` record that follows it, before any further reply, prompt
  or tool result in the parent, with or without a `uuid`. A resumed parent
  appends new records, so the old one is still there. Where several follow, the
  largest that the fork's totals hold is used, preferring those that leave room
  for the fork's own messages; if more than one still fits, a
  `possible_double_count` warning says so.
- Each shared reply first takes the tokens of its most complete copy.
- Before summaries are compared with messages, the copied messages are removed
  from the fork and its helpers, and the base is taken off each of its summaries,
  per model and bucket. What is left is its own work, hidden requests included.
  Parents are handled before their forks, so a fork of a fork takes off only its
  direct parent's base, which already holds everything further back.
- The parent's usage covered by the base is also kept on the fork, as
  **inherited**, with its original times. A report counts it once: under the
  parent when that is in the report, else under one of its forks. A fork's own
  figure (`--list`, `--id`, `sessionList`) always includes it; where totals count
  it elsewhere, `sessionList` says how much (`countedElsewhere`), and the table
  has a line saying so. A date range therefore never takes usage from before the
  fork as work done in it.
- In a job's breakdown a fork shows only what is counted under it, so that the
  lines add up. A stop stores which parent each fork was told apart from
  (`forkOf`); once that parent's log is gone, the stored figure stands. A stop
  stored before 0.1.9 may hold a fork's figure with its parent's helpers in it,
  so for a fork the logs are used instead, if they still hold it all: the fork's
  log has its end summary, or its own and inherited-but-not-copied usage is at
  least what was stored. Otherwise the stored figure is kept, with a warning.
- **Parent not found** in any log folder: the fork is counted in full, with a
  `possible_double_count` warning. Messages that such forks share with each other
  stay in each one's figure and count once in totals.
- **No matching summary** (the parent was interrupted before the fork, or the
  fork was taken in the middle of a run): only the copied messages are taken off,
  and a `possible_double_count` warning is given if the fork has a summary. The
  same happens if the base is more than the fork's own totals.
- A log without the record is not treated as a fork: a shared message still
  counts once, but its helpers' usage may be counted twice without a warning.

### Sessions that did not finish

A Claude session without an end summary may be missing hidden requests and a
cut-off reply, by no fixed share, so nothing is estimated. Its counts, those of
its helpers and every total holding any of them are minimums: the table marks
them `*` with `* Session did not finish (no end summary); count is a minimum.`
(shown whenever any count in the table is marked). Of two account copies, a
finished one speaks for the other only if it has every prompt, reply and tool
result of it. JSON and `--agent` set `"estimated": true` on them (left out when false).
Saved jobs keep the mark.

### Copies (on by default)

Forks, subagents and resumed sessions can repeat earlier usage. It is counted
once, for the oldest session that has it. **Totals may therefore be lower than
0.1.4 reported.**

## Sessions report

**Only usage recorded in the folder, or inside it, counts.** Each event carries
the working directory it was recorded in: a Claude line's `cwd`, a Codex turn's
`turn_context`. A session is in the report only if it has usage there and its
start-to-end span overlaps the time range.

- A fork's inherited usage has the folder of the message it was copied from, and
  a summary's share of the cost estimate that of its message.
- What a summary adds beyond the messages, and a line logged before any folder,
  takes the session's last recorded folder.
- A Claude subagent with no working directory takes its parent's at the time.
- Grok records no folder per turn: a session with several folders counts in full
  in each.

**Only events inside the range count** (0.1.4 counted the whole session). Undated
usage cannot be divided: it is
counted whole, with an `incomplete_usage` warning when the session reaches outside
the range. A session with no tokens left is in no total, count, table or saved
job; a parent and its subagents are each judged alone.

Such a session is reported as having no output only if it never recorded any
tokens: not when its usage is outside the range or counted under another session
(copies, including a Codex total inherited from a parent), not when a helper of it
used tokens, and not when its log is damaged or marked incomplete. Each distinct
empty session counts once, a helper like any other. Its account copies' folders
and times are combined, and a session with only one time has it as both start and
end. The table has a note with the number, `--list` marks them `no output`, and
`sessionList` holds them (`noOutput`) only with `--list`. JSON always has
`noOutputSessions` and `noEndSummarySessions` (entries: `noEndSummary`); the
second counts only sessions that are in the totals. Saved jobs store neither.

`--by day` groups events by local calendar date. `--worktrees` widens the folder
to all of `git worktree list`; each event counts under the longest matching one,
and a session in every worktree it has usage in (`--agent` prints only the
combined totals). `--id` selects by session id
across all folders unless FOLDER is given.

A damaged log, unreadable Grok metadata or a log folder that cannot be listed is
warned about.

`jobs --compare` reports shared sessions as `overlap` (the ranges intersect),
`different_ranges`, or `may_overlap` (a shared session has undated usage, or a job
was saved before 0.1.5); `none` if nothing is shared. JSON has it as `overlap`.
It goes by session id and time, not folder, so it can also say `overlap` for jobs
of two folders that hold different parts of one session.

A session using several models is counted once, under the one with most tokens.

First prompts are read from the logs only for `--list` and `--json`, the two
outputs that show them.

`--by day` puts undated usage on a day when the range, or else the session's part
of the range, covers only one; otherwise on an `undated` row, with a warning.

`--id ... --include-children` also breaks the sessions out as a tree: the chosen
session, with every subagent below it listed under it.

Times typed without a zone are local time. A date alone as `--until` includes
that day.

## Jobs

`job start` and `job stop` each append one JSON line to `job-log.jsonl`, beside
`jobs.jsonl`. Only `jobs --recount` rewrites either file (see "Counting rules").
A start of a running job and a stop of a stopped one are refused.

- A job is a name, a folder, an optional allowance (output tokens; the latest one
  given wins) and stretches from a start to the next stop. Its folder cannot
  change. Names match exactly, else by case when only one does.
- Only events inside a stretch count (up to now for a running one), and recorded
  in the job's folder (see "Sessions report"). An undated event counts only if its
  whole session lies inside the stretch; otherwise it is left out, with a warning.
  A helper working outside the folder, such as in a sibling worktree, is left out.
- A figure stored by 0.1.11 or earlier counted whole sessions. Where it is used,
  as below, it may include work in other folders, until it is recounted. It takes
  nothing off a stretch counted under the current rules.
- A stop stores the stretch's tokens per session. Reports read the logs again. If
  they hold at least as much for the stretch as a whole, only they are used, as
  copies can move usage between sessions after the stop. Otherwise the stored
  figure is used for each session that now has less. So growth in one session can
  hide a loss in another, and if a tool has deleted an original log but kept a
  fork that copied it, usage can still be counted twice when something else in
  the stretch is missing.
- The raw 5-hour limit and weekly limit readings are stored at start and stop,
  with their `stale` and `possiblyCached` flags, shown only by `-v` and `--json`,
  and never calculated with. A failed query is stored as unavailable and does not
  stop the job from starting.
- `--compare` takes saved reports only.

## Counting rules

`countingRules` is the version of how usage is counted, apart from the JSON
`schemaVersion`. **Raise `COUNTING_RULES` in `src/sessions/recount.rs` whenever a
change can give the same logs other figures.** It is 2; a record without it is 1.
It is stamped on every saved report and every stop record, which holds a job's
stored stretch. A running stretch has nothing stored, so it is always counted
under the current rules.

`jobs`, and `jobs NAME`, say in one line how many records are older. `--json` and
`--agent` mark each with `olderRules` instead.

`jobs --recount` is run by the user; nothing else rewrites the files. It never
converts figures from one version to another: it counts again from the logs.

- A saved report: the sessions it lists, in its range, chosen as it was saved.
  `--id` and `--worktrees` saves store how (`selection`) from version 2 on. `--id`
  alone counts the whole session; with FOLDER, what was recorded there.
- A job: each older stretch on its own, in the job's folder. A stretch whose logs
  are there is counted again, as a stop would count it now, and stamped and
  marked `recounted`; the others keep their figures. Usage that the logs of a
  kept stretch have lost is taken off what a session summary reports again in
  another, so it is not counted twice. A job with both is partly recounted:
  `jobs`, `jobs NAME` and the recount say how many stretches kept older figures,
  and `--json` and `--agent` give `partlyRecounted` and `olderStretches`.
- **A figure is never lowered for want of logs.** Before counting, every stored
  session must still be there, and hold in any folder at least the tokens stored
  (and a fork's parent must be there). Otherwise the saved report or stretch
  keeps its figures, without the stamp, marked `notRecounted` (`logs_gone`). The
  next recount tries it again. This errs towards keeping: an older version's
  overcount also fails the check.
- A figure kept for want of logs is labelled "counted with older rules and
  possibly too high" (`possiblyTooHigh`), since the older rules took whole
  sessions for a folder. A report stored as `--id` without FOLDER is meant to
  hold the whole session, and is only "counted with older rules".

### Older reports of `--id`

Saves made before `selection` do not say whether `--id` was used: the fields are
those of a folder report. A recount goes by what each way of saving would give:

- A folder report, and `--id` with FOLDER, list only sessions that worked in the
  folder, and count what was recorded there.
- `--id` alone lists one session, or with `--include-children` one session and
  its helpers, is headed with the first folder of the session named, and counts
  them whole. A record that does not fit this was not saved that way.
- Where both fit, the two are counted. The same figures: recounted, as it makes
  no difference which it was. Different figures: kept (`id_or_folder`).
- Where only `--id` alone fits the list, because a listed helper never worked in
  the folder, the record could also be of `--worktrees`. It is counted whole if
  a report of the folder would have listed a session that the record does not
  (which `--worktrees` would have listed too), else kept (`selection_unknown`).
- Where neither fits, it is kept (`selection_unknown`).

So a folder report of a single session that also worked elsewhere, and started in
the folder, is kept too: it is stored just as `--id` would have stored it.
- Costs are worked out again with the current price table.
- Both files are copied to `<name>.bak-<date>-<time>` first. Each is written to a
  new file and renamed into place, unless it changed in the meantime. Lines not
  recounted are kept byte for byte. `--dry-run` writes nothing.

## Agent output

`--agent` is for AI agents, where every character costs tokens: one line of
compact JSON on stdout. Keys are whole words. Nothing is `null`: a key without a
value is left out, and so are empty `warnings`, `notInUse` and `hints`.

- `schemaVersion` is 1. It is raised when a key or value changes meaning or goes
  away; new keys and warning codes do not raise it.
- Times are ISO 8601 in UTC to the second, `2026-12-29T23:42:00Z`.
- `--agent` with `--json` is a usage error (exit 2). `--verbose` changes nothing.

### Limits: `ai-stat --agent`

```
{"schemaVersion":1,"reserves","reservesFingerprint","accounts":[ACCOUNT],"warnings":[WARNING],"notInUse":["Grok"],"hints":[HINT]}
HINT     {"tool","account","hint"}
ACCOUNT  {"tool","plan","account","billing","bankedResets","windows":[WINDOW]}
WINDOW   {"window","scope","leftPercent","reservePercent","usablePercent","resetsAt",
          "minutesToReset","windowMinutes","pace":PACE,"stale","observedAt"}
PACE     {"usedPercent","elapsedPercent","sparePoints"}
WARNING  {"code","text","scope","stale"}
```

- One `ACCOUNT` per account with at least one reading. An account whose query
  failed appears only in `warnings`.
- `tool` is `Claude`, `Codex` or `Grok`. `plan` is left out if unknown, and
  `account` (the label from `accounts.conf`) if there is none.
- `window` is `5-hour`, `weekly`, `weekly Opus`, `weekly Sonnet`, `monthly`,
  another length such as `2-day`, or `unknown` when the period was not named.
- A missing `leftPercent` means unknown, never zero. `resetsAt` is left out when
  the tool gave none.
- `scope` names the model or quota bucket of a limit that is not the general one.
- `stale` appears only when true, with `observedAt` when the age is known.
- `bankedResets` appears only when above zero.
- `minutesToReset` is rounded up and left out once the reset time has passed.
  `windowMinutes` is left out for a window without a fixed or known length.
- `pace` is what `--pace` compares: the share of the limit used, the share of the
  window that has passed, and the second less the first in whole points
  (negative: ahead of time). It is left out where `--pace` shows `-`: unused,
  stale, past its reset, no percentage, or unknown length.
- `reserves` is always there (see "Reserves"). `reservesFingerprint`,
  `reservePercent` and `usablePercent` appear only when it is `set`;
  `usablePercent` is left out where `leftPercent` is, and on a stale window.
- Grok's "no 5-hour limit" row of the table is not included.
- `hints` says how to sign in (see "Login hints"). `--json` has the same key.
  `--oneline` shows none.
- `notInUse` names tools that are not installed or not signed in, without saying
  which. A labeled account appears as `Codex (work)`.
- The host name, login text, source, used percentage, spent amount and hours to
  reset are not included. A spent amount is in the `paid_usage` warning.

`billing`:

| Value | Meaning |
|-------|---------|
| `sub` | A subscription login with nothing reported spent. It does not show that paid overage is switched off. |
| `paid` | Pay-as-you-go money has been spent, or the login is an API key. |
| `unknown` | Claude reported no subscription, or the Codex login is neither ChatGPT nor an API key. |

Warning codes:

| Code | Meaning |
|------|---------|
| `config` | `accounts.conf`, `settings.conf` or `config.toml` could not be read, or has a bad line. |
| `reserve_unmatched` | A reserve rule matches no reported limit. |
| `query_failed` | A limit query gave no answer. |
| `no_limits` | The tool answered but has no plan limits for this login. |
| `grok_unsupported` | This Grok edition cannot report plan usage. |
| `paid_usage` | Money is being spent, or the login is billed per token. |
| `billing_unknown` | Whether usage is billed per token could not be told. |
| `stale` | Old numbers, because the live query failed. |
| `unknown_usage` | A window came without a usage percentage. |
| `field_missing` | A reply lacks a limit or field it normally has (see "Missing fields"). |
| `sessions_missing` | (`sessions` only) Totals may leave out an account's sessions. |
| `incomplete_usage` | (`sessions` only) Records are damaged or incomplete, or cannot be split by time. |
| `possible_double_count` | (`sessions` and `jobs`) Some session usage may be counted twice. |
| `usage_restricted` | The provider says included usage is blocked, whatever is left. |
| `paid_fallback` | Paid use past the plan is on or available; nothing seen spent. |
| `low_allowance` | A window is at or below `--warn-below`. The name predates the rule on "allowance" and is kept so that readers do not break. |
| `invalid_reading` | A percentage or reset time that cannot be right, or a field that cannot be read. |
| `reset_passed` | A live reading whose reset time has already passed. |
| `possibly_cached` | Claude Code was told not to fetch, so numbers may be old. |

A `usage_restricted` warning has `scope` when only that model or bucket is
restricted, and `stale: true` when it comes from a logged reading. Both are left
out otherwise.

The table shows warnings as red `!!` lines, except `paid_fallback`, which is a
plain line under `-v`; `--oneline` leaves it out. For `reserve_unmatched`,
`--oneline` adds the tool and limit of each such rule, as in
`reserve_unmatched (claude 5-hour, codex weekly)`.

The exit code is 3 when no window has a `leftPercent` that is not stale: every
query failed, or no tool is in use. The output is printed all the same.

### Options for plan limits

- A tool name, or `--tool`, runs that tool's CLI only.
- `--strict` exits 3 as above, else 4 for `query_failed`, `no_limits`,
  `grok_unsupported`, `stale`, `unknown_usage`, `field_missing`,
  `billing_unknown`,
  `usage_restricted`, `low_allowance`, `invalid_reading`, `reset_passed` or
  `possibly_cached`, a named tool that is not in use, or an
  `accounts.conf` or `config.toml` error. Paid-use warnings, unmatched reserve
  rules and `settings.conf` errors do not fail.
  Without `--strict` exit codes are unchanged.
- Resets print as hours unless `--human-resets`, `--reset-format human`, or
  `reset-format = human` in `settings.conf` beside `accounts.conf`.
- The plain table (never `-v`) ends each 5-hour and weekly row with 10 dots,
  filled for what is left, and nothing where there is no percentage. A bar is
  empty only at 0% and full only at 100%. `--no-bars` or `bars = off` hides them;
  `--bars` overrides the file. They are ASCII (`#######---`) when piped, with
  `TERM=dumb`, and on Unix unless the first set of `LC_ALL`, `LC_CTYPE` and
  `LANG` names UTF-8. They are left out where `COLUMNS`, else the terminal, is
  under 60 columns or too narrow for a row.
- A bar carries a time-left marker: `│` (`|` in ASCII) inserted, not replacing a
  cell, in the gap nearest `minutesToReset / windowMinutes` of the way along, out
  of the 11 from before the first cell to after the last. There is none for a
  stale reading, no reset or window length, a reset that has passed, or one
  further off than the window is long; such a bar is padded by a space to the
  same width. Where only the extra column is missing, the plain bars are drawn.
  `--no-time-marker` or `time-marker = off` gives the plain bar;
  `--time-marker` overrides the file.
- `--pace` (table only) is left minus `100 × time remaining / window length`, for
  used, fresh, unexpired windows of fixed length. It is a rough linear guess, not
  a prediction, and the output says so. It keeps no history.

### Reserves

`config.toml` beside `accounts.conf` holds opt-in rules: tables
`[reserves.claude|codex|grok]` with `LIMIT = PERCENT` lines. It is read by a
small parser for that subset of TOML. A percentage is a plain decimal with no
leading zeros, digits on both sides of any point, and at most one decimal place
(trailing zeros aside), so that the figures shown to one place are exact. A
double-quoted name may not hold `\`, since escapes are not read.

- A general limit is named by its window. A model or bucket limit is named by
  the model, or by `"WINDOW MODEL"`, which wins over the model alone. Case and
  runs of spaces do not matter, in the file's names or the vendor's.
- Any error means no rule is applied, and `reserves` is `error`, never `none`.
- The fingerprint is 64-bit FNV-1a, in hex, of one `tool`, limit (lower case) and
  percentage line per rule, sorted. It must not change between versions.
- Usable is left less reserve, never below zero. The figure left is always given
  too. A stale reading has no usable figure, before or after its reset, so that
  an old number does not pass for what can be used now.
- Without rules, the table, `--json` and `--oneline` are as without the feature,
  and `--agent` only says `"reserves":"none"`.
- `ai-stat reserves [--json | --agent]` prints
  `{"schemaVersion":1,"reserves","reservesFingerprint","rules":[{"tool","limit",
  "reservePercent"}],"warnings"}`. It asks no vendor and writes nothing. Exit 1
  on an error.
- `--json` adds `reserves`, `reservesFingerprint`, and `reservePercent` and
  `usablePercent` (`null` if unknown) on each limit, only when there is a file
  with rules or errors.

### Sessions: `ai-stat sessions [FOLDER] --agent`

```
{"schemaVersion":1,"since","until","totals":[TOTALS],"total":{COUNTS},"days":[DAY],"warnings":[WARNING]}
TOTALS  {"tool","model",COUNTS}
COUNTS  "sessions","input","output","cached","total","cacheRead","cacheWrite"
DAY     {"date",COUNTS}
```

- `cacheRead` and `cacheWrite` are the Claude parts of `cached`, left out when
  zero. `days` appears with `--by day`; a `date` may be `undated`.
- `fromSessionSummary` appears when part of `total` came from Claude's session
  summary (see "Claude's session summary").
- `estimated: true` marks `total`, and each row, day and breakdown line, that
  holds a session that did not finish.
- `noOutputSessions` and `noEndSummarySessions` appear when above zero, here and
  in a started job's `jobs --agent` entry.
- `breakdown` appears with `--include-children`:
  `{"tool","models",COUNTS without sessions,"helpers":[same]}`, without ids.
- `jobs --agent` prints `{"schemaVersion":1,"jobs":[…]}` with name, times and
  counts, and `totals` when a job is named: no host, folders or session ids.
- A started job there has `name`, `running`, `stretches` (a count), `since`,
  `until` (not while running) and, when not named,
  `allowanceOutputTokens`. When named it has `sessions`, the counts, `totals`,
  `breakdown`, `warnings` (as elsewhere) and `allowance`:
  `{"outputTokens","used","under" or "over"}`. No limit readings.
- `jobs --agent` also has `groups`, left out with no jobs:
  `[{"tool","billing","model","jobs":[ENTRY]}]`, ordered by the three. An entry
  has `name`, `kind` (`started` or `saved`), its times, `input`, `output`,
  `cached`, `cacheRead` and `cacheWrite`, `apiPriceUsd` with `pricesAsOf`, and
  where they apply `cacheSplit`, `priceDates`, `billedUsd`, `chargeNotByModel`,
  `billedPartial`, `unpricedTokens`, `minimum`, `running`, `olderRules`,
  `possiblyTooHigh` and `partlyRecounted`. `jobs --json` gives each job the same
  figures in `byModel`, with `tool`, `model` and `billing`.
  `jobs --json --grouped` prints only `{"schemaVersion":1,"groups":[…]}`, empty
  with no jobs; `--json` without it keeps its array, or object for one job.
- `cacheRead` and `cacheWrite` are shown only where they add up to `cached`, else
  `cacheSplit` is `unavailable`. Codex and Grok logs give a split where they
  record cache writes. Jobs saved by earlier versions have none for them.
- `priceDates` appears where `pricesAsOf` is `mixed`. The dates are the job's:
  which of them priced which model is not kept.
- `billing` is `api_key` where charges a vendor reported for that model (Grok),
  above zero, cover all of its tokens in the job, else `unknown`. No log or record
  shows that a subscription covered some usage, so there is no value for it.
  `billedUsd` is what is shown to be the model's own charge, or a reported zero.
  `chargeNotByModel` marks a tool's entries in a job where part of the charge is
  not one model's: a turn or session figure covering several models, or a job
  saved by an earlier version. The job's `cost` still has the whole amount, and
  its `cost.models` allocates it as before.
- `olderRules: true` marks a saved or started job counted under older rules.
  `possiblyTooHigh: true` marks one whose figures were kept because logs are
  gone, where those rules could have counted too much. A started job that was
  only partly recounted also has `partlyRecounted: true` and `olderStretches`.

- `since` is `1970-01-01T00:00:00Z` when no start was given.
- A session using several models is counted in `sessions` under one of them, so a
  row can have tokens and 0 sessions.
- No session rows, ids, folder paths or prompts.
- `--list` is a usage error (exit 2).
- `--save` writes the ledger as usual, with no extra line on stdout.

## Exit codes

| Code | Meaning |
|------|---------|
| 0 | Success. The table and `--json` exit 0 even if a query failed; `--agent` needs at least one usable reading. |
| 1 | No job by that name, `job start` or `job stop` not possible, no single session for `--id`, `--worktrees` failed, the job could not be saved, or the current folder cannot be read. |
| 2 | Bad command line, including an unreadable or reversed time range. |
| 3 | `--agent` or `--strict`: no usable limit reading (every limit query failed). |
| 4 | `--strict` only: see "Options for plan limits". |

## Future

Not implemented yet.

**Calibrating tokens against the plan limits.** Fixed token test runs, one set
per model, could show roughly how many tokens a percent of the 5-hour limit and
of the weekly limit stands for. It would start from an evidence-backed default,
which users could refine over time with their own measurements. Until then the
readings stored with a job are only shown, never calculated with.

## Rejected ideas

- **A Grok `agent stdio` fallback** for plan usage: it relies on an undocumented
  internal method that changes between versions, and needs the unified Grok
  build anyway.
- **A whole-session counting mode:** `sessions <folder>` with no date flags
  already counts everything in that folder across any number of days, and
  `--id ... --include-children` covers a single task and its helpers.
- **A working-days pace hint:** it adds complexity without making a linear pace
  estimate reliable.
