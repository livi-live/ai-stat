//! Grok logs.
//! 2.x: `agent-host/sessions/<id>/{meta.json, usage.json}`.
//! 1.x: `sessions/<url-encoded-cwd>/<id>/{summary.json, updates.jsonl}`.
//! `sessions/<url-encoded-cwd>/prompt_history.jsonl` has the typed prompts.

use super::cost::{Call, Detail};
use super::model::{stamp, Event, Session, Tokens};
use crate::accounts::Tool;
use crate::json::{count, number, text, truthy};
use crate::logs;
use jiff::Timestamp;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// First typed prompt of each session.
fn prompt_history(home: &Path) -> HashMap<String, String> {
    let mut prompts = HashMap::new();
    for dir in logs::subdirs(&home.join("sessions")) {
        logs::for_each_object(&dir.path().join("prompt_history.jsonl"), |o| {
            let (Some(id), Some(prompt)) = (text(&o["session_id"]), o["prompt"].as_str()) else {
                return;
            };
            if !truthy(&o["is_bash"]) && !prompt.trim().is_empty() {
                prompts
                    .entry(id.to_string())
                    .or_insert_with(|| prompt.to_string());
            }
        });
    }
    prompts
}

/// Grok's input count includes cached input.
fn unified_tokens(u: &Value) -> Tokens {
    let cached = count(&u["cachedReadTokens"]).saturating_add(count(&u["cacheCreationTokens"]));
    Tokens::from_inclusive(count(&u["inputTokens"]), count(&u["outputTokens"]), cached)
}

/// The cache reads and writes of a record that says what it wrote.
fn split(u: &Value) -> Option<[u64; 2]> {
    (!u["cacheCreationTokens"].is_null()).then(|| {
        [
            count(&u["cachedReadTokens"]),
            count(&u["cacheCreationTokens"]),
        ]
    })
}

/// Whether a record's usage is of more than one model.
fn several(record: &Value) -> bool {
    record["modelUsage"]
        .as_object()
        .is_some_and(|m| m.len() > 1)
}

/// Usage by model in a `session` or turn record, with the record's own totals
/// as the fallback.
fn by_model(record: &Value) -> Vec<(Option<String>, Tokens)> {
    match record["modelUsage"].as_object() {
        Some(models) if !models.is_empty() => models
            .iter()
            .map(|(model, u)| (Some(model.clone()), unified_tokens(u)))
            .collect(),
        _ if truthy(record) => vec![(
            text(&record["primaryModelId"]).map(str::to_string),
            unified_tokens(record),
        )],
        _ => Vec::new(),
    }
}

/// Turn records can be placed in time and recognised in a forked session. What
/// the session total has beyond them, all of it in older files, is kept as one
/// undated event.
fn unified_usage(s: &mut Session, usage: &Value) {
    let mut listed: Vec<(Option<String>, Tokens, Option<[u64; 2]>)> = Vec::new();
    let mut billed_turns: u64 = 0;
    for turn in usage["turns"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let at = stamp(&turn["endedAt"]);
        s.saw(at);
        // Grok's own record of what it charged, per model or for the turn.
        let per_model = turn["modelUsage"]
            .as_object()
            .is_some_and(|m| m.values().any(|u| u["costUsdTicks"].is_u64()));
        let models = by_model(turn);
        // One charge for a turn of several models is no single model's.
        let shared = !per_model && models.len() > 1;
        for (n, (model, tokens)) in models.into_iter().enumerate() {
            let record = model
                .as_ref()
                .map(|m| &turn["modelUsage"][m.as_str()])
                .filter(|r| r.is_object())
                .unwrap_or(turn);
            let billed = match per_model {
                true => record["costUsdTicks"].as_u64(),
                false if n == 0 => turn["costUsdTicks"].as_u64(),
                false => None,
            };
            billed_turns = billed_turns.saturating_add(billed.unwrap_or(0));
            let key = text(&turn["turnId"])
                .map(|id| format!("turn:{id}:{}", model.as_deref().unwrap_or_default()));
            s.history.extend(key.clone());
            listed.push((model.clone(), tokens, split(record)));
            s.push_event(Event {
                at,
                model,
                tokens,
                key,
                detail: Detail {
                    write: count(&record["cacheCreationTokens"]),
                    split: split(record),
                    ..Detail::default()
                },
                billed,
                billed_partial: turn["costIsPartial"] == true,
                billed_shared: shared,
                charged: !shared && billed.is_some_and(|b| b > 0),
                ..Event::default()
            });
        }
    }
    // What the session was charged beyond its turns.
    let session = &usage["session"];
    let all = session["costUsdTicks"].as_u64();
    // A reported zero for a session with no turn costs holds for every part of
    // it. No event is added for it: one with no tokens would count as usage.
    let free = all == Some(0) && s.events.iter().all(|e| e.billed.is_none());
    if free {
        for e in &mut s.events {
            e.billed = Some(0);
            e.billed_partial |= session["costIsPartial"] == true;
        }
    }
    let mut rest = all
        .map(|all| all.saturating_sub(billed_turns))
        .filter(|&rest| rest > 0);
    // What is left of the session's charge is one model's only if the whole
    // session used one, and then it covers all of its usage.
    let models: HashSet<Option<String>> = listed
        .iter()
        .map(|(model, ..)| model.clone())
        .chain(by_model(session).into_iter().map(|(model, _)| model))
        .collect();
    let single = models.len() == 1;
    let covers_all = single && rest.is_some();
    if covers_all {
        for e in &mut s.events {
            e.charged = true;
        }
    }
    for (model, total) in by_model(session) {
        let mut seen = Tokens::default();
        let mut seen_split = Some([0u64; 2]);
        for (_, tokens, of_turn) in listed.iter().filter(|(m, ..)| *m == model) {
            seen += *tokens;
            seen_split = seen_split
                .zip(*of_turn)
                .map(|([r, w], [read, write])| [r + read, w + write]);
        }
        let record = model
            .as_ref()
            .map(|m| &session["modelUsage"][m.as_str()])
            .filter(|r| r.is_object())
            .unwrap_or(session);
        let rest_split = split(record)
            .zip(seen_split)
            .map(|([r, w], [read, write])| [r.saturating_sub(read), w.saturating_sub(write)]);
        let billed = if free { Some(0) } else { rest.take() };
        s.push_event(Event {
            model,
            billed,
            billed_shared: !single && billed.is_some_and(|b| b > 0),
            charged: covers_all,
            billed_partial: session["costIsPartial"] == true,
            tokens: Tokens::new(
                total.input.saturating_sub(seen.input),
                total.output.saturating_sub(seen.output),
                total.cached.saturating_sub(seen.cached),
            ),
            // Its write is left out of `detail.write`, which sets the price.
            detail: Detail {
                split: rest_split,
                ..Detail::default()
            },
            ..Event::default()
        });
    }
    s.tally();
}

/// A turn with this much input may hold a request past xAI's long-prompt
/// threshold.
const LONG_PROMPT: u64 = 200_000;

/// The requests of each turn, by session and turn, with the model of each.
type Calls = HashMap<(String, String), Vec<(String, Call)>>;

/// Per request token counts from the daemon logs. A record names no turn, so it
/// is taken only while a single turn is open in its log.
fn daemon_calls(home: &Path) -> Calls {
    let mut out = Calls::new();
    let json_of = |line: &str, marker: &str| -> Option<Value> {
        let rest = &line[line.find(marker)? + marker.len()..];
        serde_json::from_str(rest.trim()).ok()
    };
    let mut files = logs::walk(&home.join("agent-host").join("daemon-logs"));
    files.retain(|f| f.extension().is_some_and(|e| e == "log"));
    for file in files {
        let mut open: Vec<(String, String)> = Vec::new();
        logs::for_each_text_line(&file, |line| {
            let id = |v: &Value, key: &str| text(&v[key]).map(str::to_string);
            if let Some(v) = json_of(line, "Selected Agent Host turn runtime") {
                if let Some(turn) = id(&v, "conversationId").zip(id(&v, "generationUUID")) {
                    open.retain(|t| *t != turn);
                    open.push(turn);
                }
            } else if let Some(v) = json_of(line, "Turn terminal blob reads") {
                if let Some(turn) = id(&v, "sessionId").zip(id(&v, "turnId")) {
                    open.retain(|t| *t != turn);
                }
            } else if let Some(v) = json_of(line, "Setting token details for client token ring") {
                let [only] = open.as_slice() else {
                    return;
                };
                // The prompt, cached part included.
                let prompt = v.get("inputTokens").unwrap_or(&v["usedTokens"]);
                let call = Call {
                    input: count(prompt),
                    output: count(&v["outputTokens"]),
                    read: count(&v["cacheReadTokens"]),
                    write: count(&v["cacheWriteTokens"]),
                };
                let model = v["modelName"].as_str().unwrap_or_default().to_string();
                out.entry(only.clone()).or_default().push((model, call));
            }
        });
    }
    out
}

/// For turns large enough for it to matter, price request by request, where the
/// daemon logs account for exactly the turn's tokens.
fn add_calls(home: &Path, sessions: &mut [Session]) {
    let turn_of = |e: &Event| {
        let id = e.key.as_deref()?.strip_prefix("turn:")?;
        Some(id.split_once(':')?.0.to_string())
    };
    let large = |e: &Event| e.tokens.input.saturating_add(e.tokens.cached) >= LONG_PROMPT;
    // Read once, and only if some turn is that large.
    let mut calls: Option<Calls> = None;
    for s in sessions {
        let mut changed = false;
        for e in &mut s.events {
            let Some(turn) = turn_of(e).filter(|_| large(e)) else {
                continue;
            };
            let calls = calls.get_or_insert_with(|| daemon_calls(home));
            let Some(found) = calls.get(&(s.id.clone(), turn)) else {
                continue;
            };
            let model = e.model.as_deref().unwrap_or_default();
            let mine: Vec<Call> = found.iter().filter(|c| c.0 == model).map(|c| c.1).collect();
            let sum = |f: fn(&Call) -> u64| mine.iter().map(f).sum::<u64>();
            if sum(|c| c.input) == e.tokens.input.saturating_add(e.tokens.cached)
                && sum(|c| c.output) == e.tokens.output
                && sum(|c| c.read.saturating_add(c.write)) == e.tokens.cached
                && sum(|c| c.write) == e.detail.write
            {
                e.detail.calls = mine;
                changed = true;
            }
        }
        if changed {
            s.tally();
        }
    }
}

/// A 2.x session folder. `prompts` is `None` when no prompt is wanted.
fn unified(dir: &Path, folder_name: String, prompts: Option<&HashMap<String, String>>) -> Session {
    let (meta, bad_meta) = logs::read_json(&dir.join("meta.json"));
    let id = text(&meta["sessionId"]).map_or(folder_name, str::to_string);
    let mut s = Session::new(Tool::Grok, id);
    if let Some(paths) = meta["workspacePaths"].as_array() {
        s.cwds = paths
            .iter()
            .filter_map(|p| p.as_str().map(str::to_string))
            .collect();
    }
    s.start = stamp(&meta["createdAtMs"]);
    s.end = stamp(&meta["updatedAtMs"]);
    if let Some(prompts) = prompts {
        s.prompt = prompts
            .get(&s.id)
            .cloned()
            .or_else(|| text(&meta["title"]).map(str::to_string))
            .unwrap_or_default();
    }

    let sub = &meta["subagentInfo"];
    if truthy(&meta["isSubagent"]) || sub.is_object() {
        s.subagent = true;
        s.parent = text(&sub["parentAgentId"]).map(str::to_string);
    }

    let (usage, bad_usage) = logs::read_json(&dir.join("usage.json"));
    s.damaged = bad_meta || bad_usage;
    if truthy(&usage) {
        s.end = s.end.or_else(|| stamp(&usage["updatedAt"]));
        unified_usage(&mut s, &usage);
        if truthy(&usage["session"]["usageIsIncomplete"]) {
            s.notes.push("Grok marked usage incomplete".to_string());
            s.incomplete = true;
        }
    } else {
        s.default_model = logs::read_text(&dir.join("grok-session-model"))
            .ok()
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
    }
    s.start = s.start.or_else(|| logs::modified(dir));
    s.end = s.end.or(s.start);
    s
}

/// First non-null of two spellings of a field.
fn either<'a>(u: &'a Value, first: &str, second: &str) -> &'a Value {
    if u[first].is_null() {
        &u[second]
    } else {
        &u[first]
    }
}

/// A 1.x session folder.
fn legacy(
    dir: &Path,
    id: String,
    group_cwd: Option<&str>,
    prompts: Option<&HashMap<String, String>>,
) -> Session {
    let (summary, bad_summary) = logs::read_json(&dir.join("summary.json"));
    let mut s = Session::new(Tool::Grok, id);
    if let Some(cwd) = text(&summary["cwd"]).or(group_cwd) {
        s.cwds.push(cwd.to_string());
    }
    s.start = stamp(&summary["created_at"]);
    s.end = stamp(&summary["updated_at"]);
    s.prompt = prompts
        .and_then(|p| p.get(&s.id).cloned())
        .unwrap_or_default();
    let kind = summary["session_kind"].as_str().unwrap_or_default();
    if kind.to_ascii_lowercase().starts_with("subagent") {
        s.subagent = true;
        s.parent = text(&summary["parent_session_id"]).map(str::to_string);
    }

    let mut seen = HashSet::new();
    s.damaged = logs::for_each_object(&dir.join("updates.jsonl"), |o| {
        let update = [&o["params"]["update"], &o["update"]]
            .into_iter()
            .find(|v| truthy(v))
            .unwrap_or(&o);
        let event = text(&update["sessionUpdate"]).or_else(|| text(&o["event_name"]));
        if event != Some("turn_completed") {
            return;
        }
        let u = if truthy(&update["usage"]) {
            &update["usage"]
        } else if update.get("inputTokens").is_some() {
            update
        } else {
            return;
        };
        // The same turn can be logged more than once.
        let key = [&o["eventId"], &update["eventId"]]
            .into_iter()
            .find(|v| truthy(v))
            .map(Value::to_string)
            .or_else(|| {
                truthy(&update["prompt_id"])
                    .then(|| format!("{}:{}", update["prompt_id"], update["turn_number"]))
            });
        if let Some(key) = key {
            if !seen.insert(key) {
                return;
            }
        }
        // Timestamps here may be in seconds rather than milliseconds.
        let at: Option<Timestamp> = match number(&o["timestamp"]) {
            Some(n) if o["timestamp"].is_number() && n < 1e12 => {
                crate::time::from_unix_secs(n).filter(|_| n != 0.0)
            }
            _ => stamp(&o["timestamp"]),
        };
        s.saw(at);
        let cached = count(either(u, "cachedReadInputTokens", "cachedReadTokens")).saturating_add(
            count(either(u, "cacheCreationInputTokens", "cacheCreationTokens")),
        );
        let model = [&u["model"], &update["model"], &summary["model_id"]]
            .into_iter()
            .find_map(text);
        // A prompt id is unique wherever the turn is copied to. Event ids may
        // only be unique within one session.
        let key = text(&update["prompt_id"])
            .filter(|id| id.len() >= 16)
            .map(|id| format!("prompt:{id}:{}", update["turn_number"]));
        s.history.extend(key.clone());
        s.push_event(Event {
            at,
            model: model.map(str::to_string),
            tokens: Tokens::from_inclusive(
                count(&u["inputTokens"]),
                count(&u["outputTokens"]),
                cached,
            ),
            key,
            detail: Detail {
                write: count(either(u, "cacheCreationInputTokens", "cacheCreationTokens")),
                split: (!either(u, "cacheCreationInputTokens", "cacheCreationTokens").is_null())
                    .then(|| {
                        [
                            count(either(u, "cachedReadInputTokens", "cachedReadTokens")),
                            count(either(u, "cacheCreationInputTokens", "cacheCreationTokens")),
                        ]
                    }),
                ..Detail::default()
            },
            billed: u["costUsdTicks"].as_u64(),
            billed_partial: u["costIsPartial"] == true,
            billed_shared: several(u),
            charged: !several(u) && u["costUsdTicks"].as_u64().is_some_and(|b| b > 0),
            ..Event::default()
        });
    });
    s.damaged |= bad_summary;
    s.tally();
    s.start = s.start.or_else(|| logs::modified(dir));
    s
}

/// Undo URL encoding (`%2F` -> `/`). `None` if it is not valid.
fn percent_decode(s: &str) -> Option<String> {
    let mut bytes = s.bytes();
    let mut out = Vec::with_capacity(s.len());
    while let Some(b) = bytes.next() {
        if b != b'%' {
            out.push(b);
            continue;
        }
        let hex = |c: u8| (c as char).to_digit(16);
        let high = hex(bytes.next()?)?;
        let low = hex(bytes.next()?)?;
        out.push((high * 16 + low) as u8);
    }
    String::from_utf8(out).ok()
}

/// All sessions under one Grok data folder, both layouts.
pub fn sessions(home: &Path, prompts: bool) -> Vec<Session> {
    let history = prompts.then(|| prompt_history(home));
    let prompts = history.as_ref();
    let mut out: Vec<Session> = logs::subdirs(&home.join("agent-host").join("sessions"))
        .map(|d| {
            let name = d.file_name().to_string_lossy().into_owned();
            unified(&d.path(), name, prompts)
        })
        .collect();
    add_calls(home, &mut out);
    // A session migrated to 2.x must not be counted again from the old folder.
    let migrated: HashSet<String> = out.iter().map(|s| s.id.clone()).collect();

    for group in logs::subdirs(&home.join("sessions")) {
        let name = group.file_name().to_string_lossy().into_owned();
        let mut cwd = percent_decode(&name);
        if !cwd.as_deref().is_some_and(|c| Path::new(c).is_absolute()) {
            // Long paths are hashed; the real folder is then in `.cwd`.
            if let Ok(text) = logs::read_text(&group.path().join(".cwd")) {
                cwd = Some(text.trim().to_string());
            }
        }
        let cwd = cwd.filter(|c| !c.is_empty());
        for dir in logs::subdirs(&group.path()) {
            let id = dir.file_name().to_string_lossy().into_owned();
            if !migrated.contains(&id) {
                out.push(legacy(&dir.path(), id, cwd.as_deref(), prompts));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::testing::TempDir;
    use serde_json::json;

    #[test]
    fn decodes_folder_names() {
        assert_eq!(
            percent_decode("%2Fhome%2Fa%20b").as_deref(),
            Some("/home/a b")
        );
        assert_eq!(percent_decode("bad%zz"), None);
        assert_eq!(percent_decode("cut%2"), None);
    }

    #[test]
    fn turns_are_dated_and_counted_once_across_a_fork() {
        let dir = TempDir::new("grok-turns");
        let turn = |id: &str, at: &str| {
            json!({"turnId": id, "endedAt": at, "primaryModelId": "g",
                "inputTokens": 10, "outputTokens": 1})
        };
        let write = |name: &str, created: u64, session: u64, turns: Value| {
            dir.lines(
                &format!("agent-host/sessions/{name}/meta.json"),
                &[json!({"createdAtMs": created})],
            );
            dir.lines(
                &format!("agent-host/sessions/{name}/usage.json"),
                &[
                    json!({"session": {"primaryModelId": "g", "inputTokens": session,
                    "outputTokens": session / 10}, "turns": turns}),
                ],
            );
        };
        let first = turn("t1", "2026-12-29T10:00:00Z");
        write("a", 1_000, 10, json!([first]));
        write(
            "b",
            2_000,
            30,
            json!([first, turn("t2", "2026-12-29T11:00:00Z")]),
        );
        let mut all = sessions(dir.path(), false);
        crate::sessions::dedupe::dedupe(&mut all);
        assert_eq!(all[0].totals(), Tokens::new(10, 1, 0));
        // Its own turn, plus the part of its total no turn accounts for.
        assert_eq!(all[1].totals(), Tokens::new(20, 2, 0));
        assert_eq!(all[1].events.iter().filter(|e| e.at.is_none()).count(), 1);
    }

    #[test]
    fn broken_metadata_marks_the_session_damaged() {
        let dir = TempDir::new("grok-broken");
        dir.raw("agent-host/sessions/new/meta.json", "{not json");
        dir.raw("sessions/%2Fp/old/summary.json", "{not json");
        dir.lines("sessions/%2Fp/fine/summary.json", &[json!({})]);
        let all = sessions(dir.path(), false);
        let damaged = |id: &str| all.iter().find(|s| s.id == id).unwrap().damaged;
        assert!(damaged("new") && damaged("old"));
        assert!(!damaged("fine"));
    }

    fn session_files(dir: &TempDir, usage: Value) {
        dir.lines(
            "agent-host/sessions/s/meta.json",
            &[json!({"sessionId": "s", "createdAtMs": 1_798_000_000_000u64})],
        );
        dir.lines("agent-host/sessions/s/usage.json", &[usage]);
    }

    /// 10^10 ticks are a dollar, and only what Grok records counts as billed.
    #[test]
    fn what_grok_billed_is_kept_apart_from_the_estimate() {
        let dir = TempDir::new("grok-billed");
        let usage = json!({"inputTokens": 1000, "outputTokens": 100});
        let turn = json!({"turnId": "t", "endedAt": "2026-12-29T10:00:00Z",
            "modelUsage": {"grok-4.7": usage}, "costUsdTicks": 20_000_000_000u64});
        session_files(
            &dir,
            json!({"turns": [turn], "session": {"modelUsage": {"grok-4.7": usage},
                "costUsdTicks": 25_000_000_000u64}}),
        );
        let money = sessions(dir.path(), false)[0].costs[0].1;
        // The turn's $2 and the $0.50 of the session beyond its turns.
        assert_eq!(money.billed, Some(25_000_000_000));
        assert_eq!(money.total(), 1000 * 20_000 + 100 * 60_000);

        session_files(
            &dir,
            json!({"session": {"modelUsage": {"grok-4.7": usage}}}),
        );
        assert_eq!(sessions(dir.path(), false)[0].costs[0].1.billed, None);
    }

    /// Over the turns and what the session total has beyond them.
    #[test]
    fn cache_reads_and_writes_stay_apart() {
        let dir = TempDir::new("grok-split");
        let usage = |read: u64, write: u64| {
            json!({"grok-4.7": {"inputTokens": 1000, "outputTokens": 100,
                "cachedReadTokens": read, "cacheCreationTokens": write}})
        };
        let turn = json!({"turnId": "t", "endedAt": "2026-12-29T10:00:00Z",
            "modelUsage": usage(300, 100)});
        session_files(
            &dir,
            json!({"turns": [turn], "session": {"modelUsage": usage(500, 150)}}),
        );
        let money = sessions(dir.path(), false)[0].costs[0].1;
        assert_eq!((money.cache_read, money.cache_write), (500, 150));
    }

    #[test]
    fn one_charge_for_two_models_is_evidence_for_neither() {
        let dir = TempDir::new("grok-two-models");
        let usage = json!({"inputTokens": 1000, "outputTokens": 100});
        let models = json!({"grok-4.7": usage, "grok-code-fast-1": usage});
        let turn = json!({"turnId": "t", "endedAt": "2026-12-29T10:00:00Z",
            "modelUsage": models, "costUsdTicks": 20_000_000_000u64});
        session_files(
            &dir,
            json!({"turns": [turn], "session": {"modelUsage": models,
                "costUsdTicks": 20_000_000_000u64}}),
        );
        let costs = crate::sessions::cost::Costs::of(&sessions(dir.path(), false));
        assert_eq!(costs.total().billed, Some(20_000_000_000));
        assert_eq!(costs.total().own, 0);

        // One model, charged only for the session: the charge is its own.
        let one = json!({"grok-4.7": usage});
        session_files(
            &dir,
            json!({"session": {"modelUsage": one, "costUsdTicks": 5_000_000_000u64}}),
        );
        let money = sessions(dir.path(), false)[0].costs[0].1;
        assert_eq!((money.own, money.own_tokens), (5_000_000_000, 1100));
    }

    #[test]
    fn a_session_cost_of_zero_is_reported_when_no_turn_has_one() {
        let dir = TempDir::new("grok-free");
        let usage = json!({"inputTokens": 1000, "outputTokens": 100});
        let turn = json!({"turnId": "t", "endedAt": "2026-12-29T10:00:00Z",
            "modelUsage": {"grok-4.7": usage}});
        let session = json!({"modelUsage": {"grok-4.7": usage}, "costUsdTicks": 0});
        // All of the usage in no turn, then all of it in one.
        for turns in [json!([]), json!([turn])] {
            session_files(&dir, json!({"turns": turns, "session": session}));
            let all = sessions(dir.path(), false);
            assert_eq!(all[0].events.len(), 1);
            let costs = crate::sessions::cost::Costs::of(&all);
            assert_eq!(costs.total().billed, Some(0));
            assert!(costs
                .headline()
                .ends_with("cost: $0.00 (reported by the vendor)"));
            assert_eq!(costs.to_json()["billedUsd"], "0.0");
        }
    }

    #[test]
    fn large_turns_are_priced_by_the_requests_in_the_daemon_log() {
        let dir = TempDir::new("grok-daemon");
        let usage = json!({"inputTokens": 300_000, "outputTokens": 20});
        let turn = json!({"turnId": "t", "endedAt": "2026-12-29T10:00:00Z",
            "modelUsage": {"grok-4.7": usage}});
        session_files(
            &dir,
            json!({"turns": [turn], "session": {"modelUsage": {"grok-4.7": usage}}}),
        );
        let money = || sessions(dir.path(), false)[0].costs[0].1;
        // No log: the standard rate, flagged.
        let standard = 300_000 * 20_000 + 20 * 60_000;
        assert_eq!((money().total(), money().long_prompt), (standard, true));

        let call = |input: u64| {
            format!(
                "x Setting token details for client token ring {}\n",
                json!({"modelName": "grok-4.7", "inputTokens": input, "outputTokens": 10,
                    "cacheReadTokens": 0, "cacheWriteTokens": 0})
            )
        };
        let log = |calls: &[u64]| {
            let open = json!({"conversationId": "s", "generationUUID": "t"});
            let calls: String = calls.iter().map(|&n| call(n)).collect();
            dir.raw(
                "agent-host/daemon-logs/daemon-1.log",
                &format!("x Selected Agent Host turn runtime {open}\n{calls}"),
            );
        };
        // Both requests under 200k, so the standard rate is certain.
        log(&[150_000, 150_000]);
        assert_eq!((money().total(), money().long_prompt), (standard, false));
        // One past it costs double.
        log(&[250_000, 50_000]);
        let long = 250_000 * 40_000 + 10 * 120_000 + 50_000 * 20_000 + 10 * 60_000;
        assert_eq!((money().total(), money().long_prompt), (long, false));
        // Requests that do not add up to the turn are not used.
        log(&[250_000]);
        assert_eq!((money().total(), money().long_prompt), (standard, true));
    }

    #[test]
    fn reads_both_layouts_without_double_counting() {
        let dir = TempDir::new("grok");
        let usage = json!({"inputTokens": 100, "outputTokens": 7, "cachedReadTokens": 60});
        dir.lines(
            "agent-host/sessions/new/meta.json",
            &[
                json!({"workspacePaths": ["/p"], "createdAtMs": 1_798_000_000_000u64,
                "subagentInfo": {"parentAgentId": "boss"}, "title": "t"}),
            ],
        );
        dir.lines(
            "agent-host/sessions/new/usage.json",
            &[json!({"session": {"modelUsage": {"g1": usage}}})],
        );
        dir.lines(
            "sessions/%2Fp/new/summary.json",
            &[json!({"model_id": "ignored"})],
        );
        let turn = |event: &str| {
            json!({"eventId": event, "timestamp": 1_798_000_000, "params": {"update":
                {"sessionUpdate": "turn_completed", "usage": usage}}})
        };
        dir.lines(
            "sessions/%2Fp/old/summary.json",
            &[json!({"model_id": "g0"})],
        );
        dir.lines(
            "sessions/%2Fp/old/updates.jsonl",
            &[turn("1"), turn("1"), turn("2")],
        );
        dir.lines(
            "sessions/%2Fp/prompt_history.jsonl",
            &[
                json!({"session_id": "old", "prompt": "ls", "is_bash": true}),
                json!({"session_id": "old", "prompt": "do it"}),
            ],
        );

        let unasked = sessions(dir.path(), false);
        assert!(unasked.iter().all(|s| s.prompt.is_empty()));
        let all = sessions(dir.path(), true);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].totals(), Tokens::new(40, 7, 60));
        assert_eq!(all[0].parent.as_deref(), Some("boss"));
        assert_eq!(all[0].prompt, "t");
        assert_eq!(all[0].start, all[0].end);
        let old = &all[1];
        assert_eq!(old.totals(), Tokens::new(80, 14, 120));
        assert_eq!(old.model_names(), ["g0"]);
        assert_eq!(old.prompt, "do it");
        assert_eq!(old.start, crate::time::from_unix_secs(1_798_000_000.0));
    }
}
