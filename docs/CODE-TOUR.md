# Code tour

For readers learning Rust from this code. The rules it follows are in
[DESIGN.md](DESIGN.md).

Start with `src/cli.rs`, `src/accounts.rs` and `src/sessions/model.rs`. Leave the
`unsafe` code in `src/process.rs` for last.

| File | Contents |
|------|----------|
| `src/main.rs`, `src/cli.rs` | Entry point and argument parsing |
| `src/limits/` | Plan limits: `query.rs` asks the CLIs, `mod.rs` builds the table, `bar.rs` draws the progress bars |
| `src/sessions/` | One log reader per tool, `dedupe.rs` (copied usage), `fork.rs` (Claude forks), `summary.rs` (Claude's session summary), `cost.rs` (what usage is valued at, API prices), `report.rs`, `ledger.rs` (saved reports and `jobs`), `groups.rs` (past jobs by tool, billing and model), `tracked.rs` (`job start` and `stop`) |
| `tests/` | The built program, and the Linux installer `install.sh` (`install.rs`), run against a throw-away home folder |
| `src/prices.rs` | The price table and `ai-stat prices` |
| `src/migrate.rs` | `ai-stat migrate`, and what happens until it has been run |
| `src/settings.rs` | Display preferences from `settings.conf` |
| `src/reserves.rs` | Reserve rules from `config.toml` and `ai-stat reserves` |
| `src/agent.rs`, `src/limits/agent.rs`, `src/sessions/agent.rs` | The compact `--agent` output |
| `src/process.rs` | Finding, running and cleaning up child processes |
| `src/accounts.rs` | Which account folders exist, including `accounts.conf` |
| `src/time.rs`, `src/util.rs`, `src/json.rs`, `src/paths.rs`, `src/logs.rs`, `src/files.rs` | Helpers |

## Crates

| Crate | Why |
|-------|-----|
| `serde`, `serde_json` | The standard way to read and write JSON |
| `jiff` | Local time zones and daylight saving, with the zone database built in |
| `gethostname` | The standard library has no portable host name call |
| `libc`, `windows-sys` | Stopping whole process trees |
| `ruzstd` | Reading compressed Codex logs, without a C toolchain |

There is no async runtime: a few threads are enough.

## Ideas worth a look

- `Outcome` in `src/limits/mod.rs`: an `enum` that carries data, and `match`.
- `Tree` in `src/process.rs`: cleanup through `Drop`.
- `Option` throughout: "not reported" stays different from zero.
