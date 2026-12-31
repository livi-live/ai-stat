//! Codex logs: `sessions/YYYY/MM/DD/rollout-*.jsonl` and `archived_sessions`,
//! either of them possibly compressed (`.jsonl.zst`).
//!
//! A log can hold usage twice over: one record per response, and a running
//! total. Records are used when they cover at least as much as the total does,
//! because requests such as compaction may be missing from the total. Otherwise
//! the steps of the running total are used.

use super::cost::Detail;
use super::model::{stamp, Event, Session, Tokens};
use crate::accounts::Tool;
use crate::json::{count, text, truthy};
use crate::logs;
use crate::util::short_id;
use jiff::Timestamp;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Counts as Codex writes them: `input` includes the cached part.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Raw {
    input: u64,
    cached: u64,
    output: u64,
    /// The part of `cached` that was written rather than read.
    write: u64,
    /// The log records `write`, so the rest of `cached` was read.
    logged: bool,
}

impl Raw {
    fn read(usage: &Value) -> Raw {
        let write = count(&usage["cache_write_input_tokens"]);
        Raw {
            logged: !usage["cache_write_input_tokens"].is_null(),
            input: count(&usage["input_tokens"]),
            cached: count(&usage["cached_input_tokens"]).saturating_add(write),
            output: count(&usage["output_tokens"]),
            write,
        }
    }

    fn minus(self, other: Raw) -> Raw {
        Raw {
            logged: self.logged,
            input: self.input.saturating_sub(other.input),
            cached: self.cached.saturating_sub(other.cached),
            output: self.output.saturating_sub(other.output),
            write: self.write.saturating_sub(other.write),
        }
    }

    fn tokens(self) -> Tokens {
        Tokens::from_inclusive(self.input, self.output, self.cached)
    }

    fn detail(self, single: bool) -> Detail {
        Detail {
            write: self.write,
            split: self
                .logged
                .then(|| [self.cached.saturating_sub(self.write), self.write]),
            single,
            ..Detail::default()
        }
    }
}

/// One reading of the running total.
struct Step {
    at: Option<Timestamp>,
    model: Option<String>,
    folder: Option<String>,
    total: Raw,
    /// The request that led to this reading, if logged.
    last: Option<Raw>,
    /// A file holding this reading also has per-response records, so those
    /// may stand in for it.
    beside_records: bool,
}

impl Step {
    /// The same in a log and in a copy of it.
    fn signature(&self) -> String {
        let (t, l) = (self.total, self.last.unwrap_or_default());
        format!(
            "total:{}:{}:{}:{}:{}:{}",
            t.input, t.cached, t.output, l.input, l.cached, l.output
        )
    }
}

/// The running total as separate events. When it goes down, it was restarted or
/// corrected, so only the request that led to the reading is counted; the whole
/// total stands in when that is not logged. A fork's first reading may already
/// include its parent's total.
fn steps_to_events(steps: &[Step], forked: bool) -> Vec<Event> {
    let mut previous = match steps.first() {
        Some(Step {
            total,
            last: Some(last),
            ..
        }) if forked => total.minus(*last),
        _ => Raw::default(),
    };
    steps
        .iter()
        .map(|step| {
            let now = step.total;
            let dropped = now.input < previous.input || now.output < previous.output;
            let used = if dropped {
                step.last.unwrap_or(now)
            } else {
                now.minus(previous)
            };
            previous = now;
            Event {
                at: step.at,
                model: step.model.clone(),
                tokens: used.tokens(),
                detail: used.detail(step.last.is_some_and(|last| {
                    Raw {
                        logged: used.logged,
                        ..last
                    } == used
                })),
                signature: Some(step.signature()),
                folder: step.folder.clone(),
                ..Event::default()
            }
        })
        .collect()
}

fn mentions_subagent(v: &Value) -> bool {
    v.as_str()
        .is_some_and(|s| s.to_ascii_lowercase().contains("subagent"))
}

/// Set kind, parent, id and notes from the `session_meta` record.
fn apply_meta(session: &mut Session, meta: &Value) {
    if let Some(id) = text(&meta["id"]).or_else(|| text(&meta["session_id"])) {
        session.id = id.to_string();
    }
    session.add_cwd(&meta["cwd"]);

    // `source` is a plain string, or an object describing the spawn.
    let source = &meta["source"];
    let spawned = [&source["subagent"], &source["SubAgent"]]
        .into_iter()
        .find(|v| truthy(v));
    if let Some(spawn) = spawned {
        session.subagent = true;
        let thread = [&spawn["thread_spawn"], &spawn["ThreadSpawn"]]
            .into_iter()
            .find(|v| truthy(v));
        session.parent = match thread {
            Some(t) if t.is_object() => [&t["parent_thread_id"], &t["parentThreadId"]]
                .into_iter()
                .find_map(text),
            _ => spawn["parent_thread_id"].as_str(),
        }
        .map(str::to_string);
    }
    if mentions_subagent(source) || mentions_subagent(&meta["thread_source"]) {
        session.subagent = true;
    }
    if let Some(parent) = text(&meta["parent_thread_id"]) {
        session.subagent = true;
        session.parent.get_or_insert_with(|| parent.to_string());
    }
    if let Some(from) = text(&meta["forked_from_id"]) {
        session.forked_from = Some(from.to_string());
        session
            .notes
            .push(format!("forked from {}", short_id(from)));
    }
    if let (Some(owner), Some(id)) = (text(&meta["session_id"]), text(&meta["id"])) {
        if owner != id {
            session.parent.get_or_insert_with(|| owner.to_string());
        }
    }
}

/// The text of a `response_item` message that a person typed.
fn typed_prompt(payload: &Value) -> Option<String> {
    let txt = payload["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default();
    if txt.trim().is_empty() {
        return None;
    }
    // Newer logs label each block; older ones need the context blocks, which
    // are also sent as "user", to be recognised by their opening text.
    let kinds = &payload["internal_chat_message_metadata_passthrough"]["content_item_kinds"];
    let by_person = match kinds.as_array() {
        Some(kinds) => kinds.iter().any(|k| k == "user.text"),
        None => {
            let t = txt.trim_start();
            ![
                "<environment_context",
                "<user_instructions",
                "<ENVIRONMENT",
                "# AGENTS.md",
            ]
            .iter()
            .any(|p| t.starts_with(p))
        }
    };
    by_person.then_some(txt)
}

/// A file name without `.jsonl` or `.jsonl.zst`.
fn stem(file: &Path) -> String {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let name = name.strip_suffix(".zst").unwrap_or(&name);
    name.strip_suffix(".jsonl").unwrap_or(name).to_string()
}

/// What one rollout file holds, before it is turned into usage.
struct Rollout {
    session: Session,
    model: Option<String>,
    /// Running totals.
    steps: Vec<Step>,
    /// Per-response records from files that also have running totals, and from
    /// files that have none. Each list is already de-duplicated.
    records: Vec<Event>,
    lone_records: Vec<Event>,
}

impl Rollout {
    /// Add another file of the same session. What both hold is kept once.
    fn absorb(&mut self, other: Rollout) {
        let had: HashSet<String> = self.steps.iter().map(Step::signature).collect();
        let beside: HashSet<String> = other
            .steps
            .iter()
            .filter(|s| s.beside_records)
            .map(Step::signature)
            .collect();
        for step in &mut self.steps {
            step.beside_records |= beside.contains(&step.signature());
        }
        let fresh = other.steps.into_iter();
        self.steps
            .extend(fresh.filter(|s| !had.contains(&s.signature())));
        self.steps.sort_by_key(|s| s.at);

        let same = |a: &Event, b: &Event| match (&a.key, &b.key) {
            (None, None) => a.at == b.at && a.tokens == b.tokens,
            (a, b) => a == b,
        };
        let add = |into: &mut Vec<Event>, from: Vec<Event>| {
            let fresh: Vec<Event> = from
                .into_iter()
                .filter(|r| !into.iter().any(|had| same(had, r)))
                .collect();
            into.extend(fresh);
            into.sort_by_key(|r| r.at);
        };
        add(&mut self.records, other.records);
        add(&mut self.lone_records, other.lone_records);
        let paired = &self.records;
        self.lone_records
            .retain(|r| !paired.iter().any(|had| same(had, r)));
        self.model = other.model.or(self.model.take());

        let (into, from) = (&mut self.session, other.session);
        into.saw(from.start);
        into.saw(from.end);
        for cwd in from.cwds {
            if !into.cwds.contains(&cwd) {
                into.cwds.push(cwd);
            }
        }
        for note in from.notes {
            if !into.notes.contains(&note) {
                into.notes.push(note);
            }
        }
        into.last_cwd = from.last_cwd.or(into.last_cwd.take());
        into.history.extend(from.history);
        into.subagent |= from.subagent;
        into.parent = into.parent.take().or(from.parent);
        into.forked_from = into.forked_from.take().or(from.forked_from);
        into.damaged |= from.damaged;
        if into.prompt.is_empty() {
            into.prompt = from.prompt;
        }
    }
}

/// Read one rollout file. `None` if it holds no records.
fn scan(file: &Path, prompts: bool) -> Option<Rollout> {
    let mut session = Session::new(Tool::Codex, stem(file));
    let (mut any, mut seen_meta) = (false, false);
    let mut model: Option<String> = None;
    let mut counted: Vec<Step> = Vec::new();
    let mut threaded: Vec<Step> = Vec::new();
    let mut records: Vec<Event> = Vec::new();
    let mut responses: HashSet<String> = HashSet::new();

    let damaged = logs::for_each_object(file, |mut o| {
        any = true;
        let at = stamp(&o["timestamp"]);
        session.saw(at);
        let kind = o["type"].as_str().unwrap_or_default().to_string();
        // `take` moves the value out of the record instead of cloning it.
        let mut payload = o["payload"].take();
        match kind.as_str() {
            "session_meta" if !seen_meta => {
                seen_meta = true;
                apply_meta(&mut session, &payload);
            }
            "turn_context" => {
                if let Some(m) = text(&payload["model"]) {
                    model = Some(m.to_string());
                }
                session.add_cwd(&payload["cwd"]);
            }
            "token_usage_record" => {
                if truthy(&payload["thread_token_usage"]) {
                    threaded.push(Step {
                        at,
                        model: model.clone(),
                        folder: session.last_cwd.clone(),
                        total: Raw::read(&payload["thread_token_usage"].take()),
                        last: truthy(&payload["usage"]).then(|| Raw::read(&payload["usage"])),
                        beside_records: false,
                    });
                }
                let id = text(&payload["response_id"]);
                let response = match id {
                    Some(id) => id.to_string(),
                    None => format!("ordinal {}", o["ordinal"]),
                };
                if truthy(&payload["usage"]) && responses.insert(response) {
                    let key = id.map(|id| format!("response:{id}"));
                    session.history.extend(key.clone());
                    records.push(Event {
                        at,
                        model: text(&payload["model"])
                            .map(str::to_string)
                            .or_else(|| model.clone()),
                        tokens: Raw::read(&payload["usage"]).tokens(),
                        detail: Raw::read(&payload["usage"]).detail(true),
                        key,
                        folder: session.last_cwd.clone(),
                        ..Event::default()
                    });
                }
            }
            "event_msg" => {
                // Reading through `&payload[..]` never panics; writing through
                // `payload[..]` would if a field had an unexpected type.
                let info = &payload["info"];
                let total = &info["total_token_usage"];
                if payload["type"] == "token_count" && truthy(total) {
                    let last = &info["last_token_usage"];
                    counted.push(Step {
                        at,
                        model: model.clone(),
                        folder: session.last_cwd.clone(),
                        total: Raw::read(total),
                        last: truthy(last).then(|| Raw::read(last)),
                        beside_records: false,
                    });
                }
                if prompts && session.prompt.is_empty() && payload["type"] == "user_message" {
                    if let Some(m) = payload["message"].as_str() {
                        session.prompt = m.to_string();
                    }
                }
            }
            "response_item"
                if prompts
                    && session.prompt.is_empty()
                    && payload["type"] == "message"
                    && payload["role"] == "user" =>
            {
                if let Some(p) = typed_prompt(&payload) {
                    session.prompt = p;
                }
            }
            _ => {}
        }
    });
    if !any && !damaged {
        return None;
    }
    session.damaged = damaged;
    if session.start.is_none() {
        session.start = logs::modified(file);
        session.end = session.start;
    }
    let mut steps = if counted.is_empty() {
        threaded
    } else {
        counted
    };
    for step in &mut steps {
        step.beside_records = !records.is_empty();
    }
    let (records, lone_records) = if steps.is_empty() {
        (Vec::new(), records)
    } else {
        (records, Vec::new())
    };
    Some(Rollout {
        session,
        model,
        steps,
        records,
        lone_records,
    })
}

/// Turn what was read into the session's usage.
fn finish(rollout: Rollout) -> Session {
    let Rollout {
        mut session,
        model,
        mut steps,
        mut records,
        mut lone_records,
    } = rollout;

    // Judged before a fork's inherited total is taken off.
    let positive = |r: Raw| r.input > 0 || r.cached > 0 || r.output > 0;
    session.recorded = steps
        .iter()
        .any(|s| positive(s.total) || s.last.is_some_and(positive))
        || records
            .iter()
            .chain(&lone_records)
            .any(|r| r.tokens.total > 0);

    // What a fork of this session would repeat.
    session.history.extend(steps.iter().map(Step::signature));
    // Readings before the first turn context belong to the first model named.
    let first_model = records
        .iter()
        .chain(&lone_records)
        .find_map(|r| r.model.clone())
        .or_else(|| steps.iter().find_map(|s| s.model.clone()))
        .or(model);
    for step in &mut steps {
        step.model = step.model.take().or_else(|| first_model.clone());
    }
    for record in records.iter_mut().chain(&mut lone_records) {
        record.model = record.model.take().or_else(|| first_model.clone());
    }

    // The steps are worked out over all of them, as one file may continue the
    // total of another. Records can only stand in for steps of a file that has
    // records; usage that only one format holds is counted as it is.
    let forked = session.subagent || session.forked_from.is_some();
    let (mut covered, mut chosen) = (Vec::new(), lone_records);
    let mut requests = Vec::new();
    for (step, event) in steps.iter().zip(steps_to_events(&steps, forked)) {
        if step.beside_records {
            requests.extend(step.last.map(Raw::tokens));
            covered.push(event);
        } else {
            chosen.push(event);
        }
    }
    let sum = |events: &[Event]| {
        events
            .iter()
            .fold(0u64, |n, e| n.saturating_add(e.tokens.total))
    };
    if !records.is_empty() && sum(&records) >= sum(&covered) {
        chosen.extend(records);
    } else {
        // A record that no reading of the total reports as its request may be
        // missing from the total, and there is no safe way to add it.
        session.uncounted = records
            .iter()
            .filter(|record| record.tokens.total > 0)
            .any(
                |record| match requests.iter().position(|t| *t == record.tokens) {
                    Some(at) => {
                        requests.swap_remove(at);
                        false
                    }
                    None => true,
                },
            );
        chosen.extend(covered);
    }
    for event in chosen {
        session.push_event(event);
    }
    session.tally();
    session
}

/// The rollout files under one Codex data folder. When a rollout exists both
/// plain and compressed, or both active and archived, it is listed once: plain
/// before compressed, then active before archived.
pub fn rollouts(home: &Path, folders: &[&str]) -> Vec<PathBuf> {
    let mut found: BTreeMap<String, (u8, PathBuf)> = BTreeMap::new();
    for (place, folder) in folders.iter().enumerate() {
        for file in logs::walk(&home.join(folder)) {
            let name = file.file_name().unwrap_or_default().to_string_lossy();
            let packed = name.ends_with(".jsonl.zst");
            if !packed && !name.ends_with(".jsonl") {
                continue;
            }
            let rank = u8::from(packed) * 10 + place as u8;
            let key = stem(&file);
            if found.get(&key).is_none_or(|(best, _)| rank < *best) {
                found.insert(key, (rank, file));
            }
        }
    }
    found.into_values().map(|(_, file)| file).collect()
}

/// All sessions under one Codex data folder. Files that share a session id are
/// read as one session.
pub fn sessions(home: &Path, prompts: bool) -> Vec<Session> {
    let mut found: Vec<Rollout> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for file in rollouts(home, &["sessions", "archived_sessions"]) {
        let Some(rollout) = scan(&file, prompts) else {
            continue;
        };
        match by_id.get(&rollout.session.id) {
            Some(&i) => found[i].absorb(rollout),
            None => {
                by_id.insert(rollout.session.id.clone(), found.len());
                found.push(rollout);
            }
        }
    }
    found.into_iter().map(finish).collect()
}

#[cfg(test)]
mod tests {
    use super::super::dedupe::dedupe;
    use super::*;
    use crate::sessions::testing::TempDir;
    use serde_json::json;

    fn usage(input: u64, output: u64) -> Value {
        json!({"input_tokens": input, "cached_input_tokens": 40, "output_tokens": output})
    }

    fn count_event(total: Value) -> Value {
        json!({"type": "event_msg", "payload": {"type": "token_count",
            "info": {"total_token_usage": total}}})
    }

    fn step(total: (u64, u64), last: (u64, u64)) -> Value {
        let raw = |(i, o): (u64, u64)| json!({"input_tokens": i, "output_tokens": o});
        json!({"type": "event_msg", "payload": {"type": "token_count",
            "info": {"total_token_usage": raw(total), "last_token_usage": raw(last)}}})
    }

    fn meta(id: &str, extra: Value) -> Value {
        let mut payload = json!({"id": id, "cwd": "/p"});
        for (k, v) in extra.as_object().unwrap() {
            payload[k] = v.clone();
        }
        json!({"type": "session_meta", "timestamp": "2026-12-29T10:00:00Z", "payload": payload})
    }

    #[test]
    fn follows_the_cumulative_total() {
        let dir = TempDir::new("codex-total");
        dir.lines(
            "sessions/2026/12/29/rollout-a.jsonl",
            &[
                meta("s1", json!({})),
                json!({"type": "turn_context", "payload": {"model": "gpt-x", "cwd": "/p/sub"}}),
                json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                    "content": [{"text": "<environment_context>..</environment_context>"}]}}),
                json!({"type": "response_item", "payload": {"type": "message", "role": "user",
                    "content": [{"text": "hello"}]}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": "odd"}}),
                count_event(usage(100, 5)),
                count_event(usage(300, 9)),
                count_event(usage(300, 9)),
            ],
        );
        assert!(sessions(dir.path(), false)[0].prompt.is_empty());
        let all = sessions(dir.path(), true);
        assert_eq!(all.len(), 1);
        let s = &all[0];
        assert_eq!((s.id.as_str(), s.prompt.as_str()), ("s1", "hello"));
        assert_eq!(s.cwds, ["/p", "/p/sub"]);
        assert_eq!(s.models, [("gpt-x".to_string(), Tokens::new(260, 9, 40))]);
    }

    #[test]
    fn several_models_use_deduplicated_records() {
        let dir = TempDir::new("codex-records");
        let record = |id: &str, model: &str| {
            json!({"type": "token_usage_record", "payload": {"response_id": id,
                "model": model, "usage": usage(50, 1)}})
        };
        dir.lines(
            "archived_sessions/rollout-b.jsonl",
            &[
                meta(
                    "child",
                    json!({"source": {"subagent": {"thread_spawn": {"parent_thread_id": "boss"}}},
                        "forked_from_id": "0123456789"}),
                ),
                json!({"type": "turn_context", "payload": {"model": "a"}}),
                record("r1", "a"),
                record("r1", "a"),
                json!({"type": "turn_context", "payload": {"model": "b"}}),
                record("r2", "b"),
            ],
        );
        let s = &sessions(dir.path(), false)[0];
        assert!(s.subagent);
        assert_eq!(s.parent.as_deref(), Some("boss"));
        assert_eq!(s.notes, ["forked from 01234567"]);
        assert_eq!(s.totals(), Tokens::new(20, 2, 80));
        assert_eq!(s.model_names(), ["a", "b"]);
    }

    #[test]
    fn a_compaction_missing_from_the_total_is_still_counted() {
        let dir = TempDir::new("codex-compaction");
        let record = |id: &str| {
            json!({"type": "token_usage_record", "payload": {"response_id": id, "model": "m",
                "usage": {"input_tokens": 10, "output_tokens": 1}}})
        };
        dir.lines(
            "sessions/rollout-c.jsonl",
            &[
                meta("s", json!({})),
                record("r1"),
                step((10, 1), (10, 1)),
                record("compaction"),
            ],
        );
        assert_eq!(
            sessions(dir.path(), false)[0].totals(),
            Tokens::new(20, 2, 0)
        );
    }

    #[test]
    fn a_request_that_cannot_be_placed_is_flagged() {
        let dir = TempDir::new("codex-uncounted");
        let record = |id: &str, input: u64| {
            json!({"type": "token_usage_record", "payload": {"response_id": id, "model": "m",
                "usage": {"input_tokens": input, "output_tokens": 1}}})
        };
        // Records cover only the later part of the session, so the total is used.
        let start = [meta("s", json!({})), step((100, 10), (100, 10))];
        let mut matched = start.to_vec();
        matched.extend([record("r2", 20), step((120, 11), (20, 1))]);
        dir.lines("sessions/rollout-matched.jsonl", &matched);
        assert!(!sessions(dir.path(), false)[0].uncounted);

        // A record of nothing is not missing anything.
        matched.push(
            json!({"type": "token_usage_record", "payload": {"response_id": "empty",
            "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        );
        dir.lines("sessions/rollout-matched.jsonl", &matched);
        assert!(!sessions(dir.path(), false)[0].uncounted);

        matched.push(record("compaction", 7));
        dir.lines("sessions/rollout-matched.jsonl", &matched);
        let s = &sessions(dir.path(), false)[0];
        assert!(s.uncounted);
        assert_eq!(s.totals(), Tokens::new(120, 11, 0));
    }

    #[test]
    fn a_restarted_counter_loses_nothing() {
        let dir = TempDir::new("codex-restart");
        dir.lines(
            "sessions/rollout-d.jsonl",
            &[
                meta("s", json!({})),
                step((100, 10), (100, 10)),
                step((30, 3), (30, 3)),
                step((50, 5), (20, 2)),
            ],
        );
        assert_eq!(
            sessions(dir.path(), false)[0].totals(),
            Tokens::new(150, 15, 0)
        );
    }

    #[test]
    fn a_small_dip_in_the_total_is_not_a_recount() {
        let dir = TempDir::new("codex-dip");
        let readings = [
            meta("s", json!({})),
            step((1000, 100), (1000, 100)),
            step((990, 99), (20, 2)),
            step((1010, 101), (20, 2)),
        ];
        dir.lines("sessions/rollout-e.jsonl", &readings);
        assert_eq!(
            sessions(dir.path(), false)[0].totals(),
            Tokens::new(1040, 104, 0)
        );

        let record = |id: &str, input: u64, output: u64| {
            json!({"type": "token_usage_record", "payload": {"response_id": id, "model": "m",
                "usage": {"input_tokens": input, "output_tokens": output}}})
        };
        let mut both = readings.to_vec();
        both.extend([
            record("r1", 1000, 100),
            record("r2", 20, 2),
            record("r3", 20, 2),
        ]);
        dir.lines("sessions/rollout-e.jsonl", &both);
        let s = &sessions(dir.path(), false)[0];
        assert_eq!(s.totals(), Tokens::new(1040, 104, 0));
        assert_eq!(s.model_names(), ["m"], "the records are used");
    }

    #[test]
    fn counter_steps_are_split_at_the_start_of_a_range() {
        use crate::sessions::report;
        let dir = TempDir::new("codex-range");
        let at = |time: &str, mut line: Value| {
            line["timestamp"] = json!(format!("2026-12-29T{time}:00Z"));
            line
        };
        dir.lines(
            "sessions/rollout-f.jsonl",
            &[
                meta("s", json!({})),
                at("10:00", step((100, 10), (100, 10))),
                at("12:00", step((150, 15), (50, 5))),
                at("13:00", step((170, 17), (20, 2))),
            ],
        );
        let range = report::Range {
            folder: "/p".to_string(),
            since: "2026-12-29T11:00:00Z".parse().unwrap(),
            until: "2026-12-29T14:00:00Z".parse().unwrap(),
        };
        let built = report::build(sessions(dir.path(), false), &range, Vec::new());
        assert_eq!((built.total.input, built.total.output), (70, 7));
    }

    #[test]
    fn forks_of_forks_with_records_count_each_request_once() {
        let dir = TempDir::new("codex-grandchild");
        let record = |id: &str, input: u64| {
            json!({"type": "token_usage_record", "payload": {"response_id": id, "model": "m",
                "usage": {"input_tokens": input, "output_tokens": 1}}})
        };
        let born = |hour: u8, id: &str, from: Option<&str>| {
            let mut line = meta(id, from.map_or(json!({}), |f| json!({"forked_from_id": f})));
            line["timestamp"] = json!(format!("2026-12-29T{hour}:00:00Z"));
            line
        };
        let parent = [record("r1", 100), step((100, 1), (100, 1))];
        let child = [record("r2", 20), step((120, 2), (20, 1))];
        let grandchild = [record("r3", 7), step((127, 3), (7, 1))];
        let write = |name: &str, head: Value, parts: &[&[Value]]| {
            let mut lines = vec![head];
            lines.extend(parts.concat());
            dir.lines(&format!("sessions/rollout-{name}.jsonl"), &lines);
        };
        write("p", born(10, "p", None), &[&parent]);
        write("c", born(11, "c", Some("p")), &[&parent, &child]);
        write(
            "g",
            born(12, "g", Some("c")),
            &[&parent, &child, &grandchild],
        );
        let mut all = sessions(dir.path(), false);
        dedupe(&mut all);
        let by_id = |id: &str| all.iter().find(|s| s.id == id).unwrap().totals();
        assert_eq!(by_id("p"), Tokens::new(100, 1, 0));
        assert_eq!(by_id("c"), Tokens::new(20, 1, 0));
        assert_eq!(by_id("g"), Tokens::new(7, 1, 0));
    }

    /// Parent 100 then 50 more after the fork; each child adds 20 of its own.
    #[test]
    fn inherited_history_counts_once() {
        let dir = TempDir::new("codex-fork");
        dir.lines(
            "sessions/rollout-parent.jsonl",
            &[
                meta("parent", json!({})),
                step((100, 10), (100, 10)),
                step((150, 15), (50, 5)),
            ],
        );
        // One child replays the parent's reading; the other only inherits the
        // counter.
        dir.lines(
            "sessions/rollout-replay.jsonl",
            &[
                meta("replay", json!({"forked_from_id": "parent"})),
                step((100, 10), (100, 10)),
                step((120, 12), (20, 2)),
            ],
        );
        dir.lines(
            "sessions/rollout-carried.jsonl",
            &[
                meta("carried", json!({"parent_thread_id": "parent"})),
                step((121, 13), (21, 3)),
            ],
        );
        let mut all = sessions(dir.path(), false);
        dedupe(&mut all);
        let by_id = |id: &str| all.iter().find(|s| s.id == id).unwrap().totals();
        assert_eq!(by_id("parent"), Tokens::new(150, 15, 0));
        assert_eq!(by_id("replay"), Tokens::new(20, 2, 0));
        assert_eq!(by_id("carried"), Tokens::new(21, 3, 0));
    }

    #[test]
    fn compressed_rollouts_count_once_and_damage_is_noticed() {
        let dir = TempDir::new("codex-zst");
        let text = format!("{}\n{}\n", meta("s", json!({})), step((10, 1), (10, 1)));
        let packed = crate::logs::zstd_frame(text.as_bytes());
        dir.raw("sessions/rollout-both.jsonl", &text);
        std::fs::write(dir.path().join("sessions/rollout-both.jsonl.zst"), &packed).unwrap();
        std::fs::create_dir_all(dir.path().join("archived_sessions")).unwrap();
        std::fs::write(
            dir.path().join("archived_sessions/rollout-old.jsonl.zst"),
            &packed,
        )
        .unwrap();
        dir.raw("archived_sessions/rollout-bad.jsonl.zst", "not zstd");
        let files = rollouts(dir.path(), &["sessions", "archived_sessions"]);
        assert_eq!(files.len(), 3);
        assert!(files.iter().any(|f| f.ends_with("rollout-both.jsonl")));

        // The active and archived copies share an id, so they are one session.
        let all = sessions(dir.path(), false);
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().filter(|s| s.damaged).count(), 1);
        let both: Vec<_> = all.iter().filter(|s| s.id == "s").collect();
        assert_eq!(both.len(), 1);
        assert_eq!(both[0].totals(), Tokens::new(10, 1, 0));
    }

    #[test]
    fn one_session_id_under_two_file_names_counts_once() {
        let dir = TempDir::new("codex-same-id");
        let start = [
            meta("s", json!({})),
            step((100, 10), (100, 10)),
            step((150, 15), (50, 5)),
        ];
        dir.lines("sessions/rollout-1.jsonl", &start);
        // A copy that went on further.
        let mut longer = start.to_vec();
        longer.push(step((170, 17), (20, 2)));
        dir.lines("sessions/rollout-2.jsonl", &longer);
        // And a file holding only what came after that.
        dir.lines(
            "sessions/rollout-3.jsonl",
            &[meta("s", json!({})), step((200, 20), (30, 3))],
        );
        let all = sessions(dir.path(), false);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].totals(), Tokens::new(200, 20, 0));
    }

    #[test]
    fn files_of_one_session_in_different_formats_are_both_counted() {
        let dir = TempDir::new("codex-mixed");
        let record = |id: &str, input: u64| {
            json!({"type": "token_usage_record", "payload": {"response_id": id, "model": "m",
                "usage": {"input_tokens": input, "output_tokens": 1}}})
        };
        dir.lines(
            "sessions/rollout-steps.jsonl",
            &[meta("s", json!({})), step((100, 10), (100, 10))],
        );
        // The records outweigh the other file's total, then fall short of it.
        for input in [500, 20] {
            dir.lines(
                "sessions/rollout-records.jsonl",
                &[meta("s", json!({})), record("r", input)],
            );
            let all = sessions(dir.path(), false);
            assert_eq!(all.len(), 1);
            assert_eq!(all[0].totals(), Tokens::new(100 + input, 11, 0));
        }
    }

    /// Codex's own total is input plus output: cache reads and writes are inside
    /// the input, and reasoning inside the output.
    #[test]
    fn cache_writes_and_reasoning_add_up_to_the_explicit_total() {
        let dir = TempDir::new("codex-cache-write");
        let usage = json!({"input_tokens": 1000, "cached_input_tokens": 600,
            "cache_write_input_tokens": 200, "output_tokens": 50,
            "reasoning_output_tokens": 30, "total_tokens": 1050});
        dir.lines(
            "sessions/rollout-w.jsonl",
            &[meta("s", json!({})), count_event(usage.clone())],
        );
        let found = sessions(dir.path(), false);
        let totals = found[0].totals();
        assert_eq!(totals, Tokens::new(200, 50, 800));
        assert_eq!(Some(totals.total), usage["total_tokens"].as_u64());
        // The written part of `cached` is kept, to be priced apart from reads.
        assert_eq!(found[0].events[0].detail.write, 200);
        let money = crate::sessions::cost::Costs::of(&found).total();
        assert_eq!((money.cache_read, money.cache_write), (600, 200));
    }

    #[test]
    fn a_log_without_cache_writes_gives_no_split() {
        let dir = TempDir::new("codex-no-write");
        let usage = json!({"input_tokens": 1000, "cached_input_tokens": 600,
            "output_tokens": 50});
        dir.lines(
            "sessions/rollout-n.jsonl",
            &[meta("s", json!({})), count_event(usage)],
        );
        let found = sessions(dir.path(), false);
        assert_eq!(found[0].events[0].detail.split, None);
    }
}
