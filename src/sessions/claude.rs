//! Claude Code logs:
//! `projects/<encoded-cwd>/<session-id>.jsonl` is a main session, and
//! `projects/<encoded-cwd>/<session-id>/subagents/**/agent-*.jsonl` its subagents.

use super::cost::{self, Detail};
use super::model::{stamp, Entry, Event, Session, Tokens};
use super::summary::{base_model, Counts, Snapshot};
use crate::accounts::Tool;
use crate::json::{count, text, truthy};
use crate::{logs, time};
use jiff::Timestamp;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

/// The text of a message: either a plain string or a list of content blocks.
fn text_of(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// The text of a line if a person typed it, as opposed to tool results,
/// commands and notifications, which are also logged as "user" messages.
fn real_prompt(o: &Value) -> Option<String> {
    if o["type"] != "user" || !truthy(&o["message"]) || truthy(&o["isMeta"]) {
        return None;
    }
    let origin = &o["origin"]["kind"];
    if truthy(origin) && origin != "human" {
        return None;
    }
    let raw = text_of(&o["message"]["content"]);
    let t = raw.trim();
    let generated = [
        "<command-",
        "<local-command",
        "<task-notification",
        "<bash-",
        "<system-",
        "[Request interrupted",
    ];
    if t.is_empty() || generated.iter().any(|p| t.starts_with(p)) {
        return None;
    }
    Some(raw)
}

/// What makes a reply the same reply, here or in another session's log. `None`
/// if the line carries no id at all: such replies are never merged.
fn reply_key(o: &Value) -> Option<String> {
    let message = text(&o["message"]["id"]);
    let request = text(&o["requestId"]);
    if message.is_some() || request.is_some() {
        return Some(format!(
            "{}|{}",
            message.unwrap_or_default(),
            request.unwrap_or_default()
        ));
    }
    text(&o["uuid"]).map(str::to_string)
}

/// The running totals per model of a `cost-state` record. Also says whether any
/// token count could be read.
fn summary_models(usage: &Value) -> (Vec<(String, Counts)>, bool) {
    let mut models: Vec<(String, Counts)> = Vec::new();
    let mut usable = false;
    for (name, m) in usage.as_object().into_iter().flatten() {
        let name = base_model(name);
        if name.is_empty() || !m.is_object() {
            continue;
        }
        let fields = [
            "inputTokens",
            "outputTokens",
            "cacheReadInputTokens",
            "cacheCreationInputTokens",
        ];
        usable |= fields
            .iter()
            .any(|&f| m[f].as_f64().is_some_and(|n| n >= 0.0));
        let [input, output, read, write] = fields.map(|f| count(&m[f]));
        let tokens = [
            input,
            output,
            read,
            write,
            count(&m["cacheCreationEphemeral1hInputTokens"]),
            count(&m["webSearchRequests"]),
        ];
        match models.iter_mut().find(|(n, _)| n == name) {
            Some((_, sum)) => {
                for (a, b) in sum.iter_mut().zip(tokens) {
                    *a = a.saturating_add(b);
                }
            }
            None => models.push((name.to_string(), tokens)),
        }
    }
    (models, usable)
}

/// Claude Code's own cost estimate per model, in ticks. Where it says it did
/// not know a model's price, a zero is no figure.
fn summary_usd(record: &Value) -> Vec<(String, u64)> {
    let unknown = record["hasUnknownModelCost"] == true;
    let mut out: Vec<(String, u64)> = Vec::new();
    let models = record["modelUsage"].as_object().into_iter().flatten();
    for (name, m) in models {
        let name = base_model(name);
        let Some(usd) = m["costUSD"].as_f64().and_then(cost::ticks) else {
            continue;
        };
        if name.is_empty() || (unknown && usd == 0) {
            continue;
        }
        match out.iter_mut().find(|(n, _)| n == name) {
            Some((_, sum)) => *sum = sum.saturating_add(usd),
            None => out.push((name.to_string(), usd)),
        }
    }
    out
}

/// A `cost-state` record met while reading, before its time is settled.
struct Pending {
    after: usize,
    /// `startTime + totalDuration`.
    computed: Option<Timestamp>,
    /// The latest time logged before it, and the first one after it.
    before: Option<Timestamp>,
    next: Option<Timestamp>,
    models: Vec<(String, Counts)>,
    usd: Vec<(String, u64)>,
    usable: bool,
}

impl Pending {
    /// The computed time when it fits between its neighbors in the log (a
    /// resumed session's duration may leave out the time it was closed), else
    /// the latest time before it.
    fn settle(self) -> Snapshot {
        let fits = |at: &Timestamp| {
            self.before.is_none_or(|b| *at >= b) && self.next.is_none_or(|n| *at <= n)
        };
        Snapshot {
            after: self.after,
            at: self.computed.filter(fits).or(self.before),
            raw: self.models.clone(),
            models: self.models,
            raw_usd: self.usd.clone(),
            usd: self.usd,
            usable: self.usable,
        }
    }
}

/// `startTime` is in Unix milliseconds, `totalDuration` in milliseconds.
fn summary_time(o: &Value) -> Option<Timestamp> {
    let start = o["startTime"].as_f64().filter(|n| *n > 0.0)?;
    let duration = o["totalDuration"].as_f64().filter(|n| *n >= 0.0)?;
    time::from_millis(start + duration)
}

/// The sessions a `derived-from` record says this one was forked from.
/// Compaction writes such a record too, with another `via`.
fn forked_from<'a>(record: &'a Value, id: &'a str) -> impl Iterator<Item = &'a str> {
    let sessions = record["sessions"].as_array().into_iter().flatten();
    sessions
        .filter(|s| s["type"] == "claude_code_session" && s["via"] == "fork")
        .filter_map(|s| text(&s["id"]))
        .filter(move |&parent| parent != id)
}

/// Whether a line is a result handed back to the model.
fn tool_result(o: &Value) -> bool {
    let blocks = o["message"]["content"].as_array().into_iter().flatten();
    o["type"] == "user" && blocks.into_iter().any(|b| b["type"] == "tool_result")
}

/// Whether a line is a reply that used tokens.
fn replied(o: &Value) -> bool {
    let usage = &o["message"]["usage"];
    o["type"] == "assistant"
        && [
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        ]
        .iter()
        .any(|&f| count(&usage[f]) > 0)
}

/// Read one log file into a session (usage included).
fn scan(file: &Path, id: String, prompts: bool) -> (Session, bool) {
    let mut session = Session::new(Tool::Claude, id);
    let mut sidechain = false;
    // A streamed reply is logged once per content block, repeating the message
    // id and usage. Keep one copy per id: the one with the most output.
    let mut replies: Vec<Event> = Vec::new();
    let mut by_key: HashMap<String, usize> = HashMap::new();
    let mut summaries: Vec<Pending> = Vec::new();
    let mut trail: Vec<Entry> = Vec::new();
    // Fork links of records naming this session, and of records naming none.
    let (mut own_links, mut bare_links) = (Vec::new(), Vec::new());
    session.unfinished = true;

    let damaged = logs::for_each_object(file, |o| {
        session.add_cwd(&o["cwd"]);
        let at = stamp(&o["timestamp"]);
        if at.is_some() {
            for s in summaries.iter_mut().rev() {
                if s.next.is_some() {
                    break;
                }
                s.next = at;
            }
        }
        if o["type"] == "derived-from" {
            let links: Option<&mut Vec<String>> = if o["sessionId"] == session.id.as_str() {
                Some(&mut own_links)
            } else {
                o["sessionId"].is_null().then_some(&mut bare_links)
            };
            if let Some(links) = links {
                for parent in forked_from(&o, &session.id) {
                    if !links.iter().any(|p| p == parent) {
                        links.push(parent.to_string());
                    }
                }
            }
        }
        if o["type"] == "cost-state" {
            // A summary copied from another session says nothing about this
            // one's usage.
            let own = o["sessionId"].is_null() || o["sessionId"] == session.id.as_str();
            let (models, usable) = summary_models(&o["modelUsage"]);
            if own && !models.is_empty() {
                if usable {
                    session.unfinished = false;
                    trail.push(Entry {
                        summary: Some(models.clone()),
                        ..Entry::default()
                    });
                }
                summaries.push(Pending {
                    after: replies.len(),
                    computed: summary_time(&o),
                    before: session.end,
                    next: None,
                    models,
                    usd: summary_usd(&o),
                    usable,
                });
            }
        }
        let turn = replied(&o) || real_prompt(&o).is_some() || tool_result(&o);
        session.unfinished |= turn;
        if turn {
            // The same line has the same name in every account copy.
            let id = text(&o["uuid"]).map(str::to_string);
            let id = id.or_else(|| reply_key(&o)).unwrap_or_else(|| {
                format!(
                    "{}|{}",
                    o["type"].as_str().unwrap_or_default(),
                    o["timestamp"]
                )
            });
            session.turn_ids.insert(id.clone());
            session.last_turn = Some(id);
        }
        let uuid = text(&o["uuid"]);
        // A turn without a uuid still ends the search for a fork's summary.
        if uuid.is_some() || turn {
            trail.push(Entry {
                uuid: uuid.map(str::to_string),
                parent: text(&o["parentUuid"]).map(str::to_string),
                turn,
                summary: None,
            });
        }
        session.saw(at);
        sidechain |= truthy(&o["isSidechain"]);
        if session.agent_id.is_none() {
            session.agent_id = text(&o["agentId"]).map(str::to_string);
        }
        if prompts && session.prompt.is_empty() {
            if let Some(prompt) = real_prompt(&o) {
                session.prompt = prompt;
            }
        }
        let message = &o["message"];
        let usage = &message["usage"];
        if o["type"] != "assistant" || !truthy(usage) {
            return;
        }
        let key = reply_key(&o);
        let write = count(&usage["cache_creation_input_tokens"]);
        let lifetime = |key: &str| count(&usage["cache_creation"][key]);
        let long = lifetime("ephemeral_1h_input_tokens").min(write);
        let known = long.saturating_add(lifetime("ephemeral_5m_input_tokens"));
        let reply = Event {
            at,
            detail: Detail {
                write_long: long,
                write_unknown: write.saturating_sub(known),
                searches: count(&usage["server_tool_use"]["web_search_requests"]),
                single: true,
                ..Detail::default()
            },
            model: text(&message["model"]).map(str::to_string),
            tokens: Tokens::split_cache(
                count(&usage["input_tokens"]),
                count(&usage["output_tokens"]),
                count(&usage["cache_read_input_tokens"]),
                write,
            ),
            key: key.clone(),
            folder: session.last_cwd.clone(),
            ..Event::default()
        };
        match key.as_ref().and_then(|k| by_key.get(k)) {
            Some(&i) => {
                if reply.tokens.output >= replies[i].tokens.output {
                    replies[i] = reply;
                }
            }
            None => {
                if let Some(key) = key {
                    by_key.insert(key, replies.len());
                }
                replies.push(reply);
            }
        }
    });

    // `push_event` leaves out empty replies, so count what is really kept.
    let mut kept = vec![0];
    for mut reply in replies {
        // Logged before any line named a folder.
        reply.folder = reply.folder.or_else(|| session.last_cwd.clone());
        session.push_event(reply);
        kept.push(session.events.len());
    }
    for mut s in summaries {
        s.after = kept[s.after];
        session.snapshots.push(s.settle());
    }
    session.fork_links = if own_links.is_empty() {
        bare_links
    } else {
        own_links
    };
    session.trails = vec![trail];
    session.tally();
    session.damaged = damaged;
    if session.start.is_none() {
        session.start = logs::created(file);
        session.end = logs::modified(file);
    }
    (session, sidechain)
}

/// What Claude Code noted beside a helper's log: whether it finished, and the
/// model it ran on. `model` is often only a short name such as "haiku", which
/// names no price, so only a full model id is used.
fn apply_meta(session: &mut Session, file: &Path) {
    let (meta, _) = logs::read_json(file);
    session.finished = meta["finished"].as_bool();
    let Some(model) = text(&meta["model"]).filter(|m| m.starts_with("claude-")) else {
        return;
    };
    session.default_model = Some(model.to_string());
    for e in &mut session.events {
        e.model.get_or_insert_with(|| model.to_string());
    }
    session.tally();
}

/// All sessions under one Claude data folder.
pub fn sessions(home: &Path, prompts: bool) -> Vec<Session> {
    let mut out = Vec::new();
    for project in logs::subdirs(&home.join("projects")) {
        for entry in logs::list(&project.path()) {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_suffix(".jsonl") else {
                continue;
            };
            if !entry.file_type().is_ok_and(|t| t.is_file()) {
                continue;
            }
            let (mut main, sidechain) = scan(&entry.path(), id.to_string(), prompts);
            // Only subagents have an agent id in the listing.
            main.agent_id = None;
            if sidechain {
                main.subagent = true;
                main.notes
                    .push("sidechain entries in main file".to_string());
            }
            let main_cwds = main.cwds.clone();
            let main_last = main.last_cwd.clone();
            // Where the main session was, request by request.
            let main_folders: Vec<(Option<Timestamp>, Option<String>)> = main
                .events
                .iter()
                .map(|e| (e.at, e.folder.clone()))
                .collect();
            out.push(main);

            for file in logs::walk(&project.path().join(id).join("subagents")) {
                let file_name = file.file_name().unwrap_or_default().to_string_lossy();
                let Some(base) = file_name.strip_suffix(".jsonl") else {
                    continue;
                };
                let (mut sub, _) = scan(&file, format!("{id}/{base}"), prompts);
                apply_meta(&mut sub, &file.with_file_name(format!("{base}.meta.json")));
                sub.subagent = true;
                // Only the main log's summary counts.
                sub.snapshots.clear();
                sub.trails.clear();
                sub.fork_links.clear();
                sub.parent = Some(id.to_string());
                if sub.agent_id.is_none() {
                    sub.agent_id = Some(base.strip_prefix("agent-").unwrap_or(base).to_string());
                }
                if sub.cwds.is_empty() {
                    sub.cwds = main_cwds.clone();
                    sub.last_cwd = main_last.clone();
                    // Its usage goes where the parent was at the time.
                    for e in &mut sub.events {
                        let before = main_folders.iter().rev().find(|(at, _)| *at <= e.at);
                        e.folder = before.and_then(|f| f.1.clone()).or(main_last.clone());
                    }
                }
                out.push(sub);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::dedupe::dedupe;
    use super::*;
    use crate::sessions::testing::TempDir;
    use serde_json::json;

    fn reply(id: &str, output: u64) -> Value {
        json!({"type": "assistant", "timestamp": "2026-12-29T10:05:00Z",
            "message": {"id": id, "model": "m1", "usage": {"input_tokens": 10,
            "output_tokens": output, "cache_read_input_tokens": 100,
            "cache_creation_input_tokens": 1}}})
    }

    #[test]
    fn counts_each_message_once_and_finds_subagents() {
        let dir = TempDir::new("claude");
        dir.lines(
            "projects/-p/sid.jsonl",
            &[
                json!({"type": "user", "cwd": "/p", "timestamp": "2026-12-29T10:00:00Z",
                    "message": {"content": "<command-name>x</command-name>"}}),
                json!({"type": "user", "isMeta": true, "message": {"content": "meta"}}),
                json!({"type": "user", "message": {"content": [{"type": "text", "text": "fix it"}]}}),
                reply("a", 5),
                reply("a", 50),
                reply("a", 7),
                reply("b", 1),
            ],
        );
        dir.raw(
            "projects/-p/sid/subagents/workflows/wf_1/agent-abc.jsonl",
            "junk\n[1]\n",
        );
        dir.raw(
            "projects/-p/sid/subagents/workflows/wf_1/agent-abc.meta.json",
            "{}",
        );

        let unasked = sessions(dir.path(), false);
        assert!(unasked.iter().all(|s| s.prompt.is_empty()));
        let all = sessions(dir.path(), true);
        assert_eq!(all.len(), 2);
        let main = &all[0];
        assert_eq!(main.prompt, "fix it");
        assert_eq!(main.totals(), Tokens::split_cache(20, 51, 200, 2));
        assert_eq!(main.cwds, ["/p"]);
        assert!(main.start < main.end);
        assert!(!main.damaged);
        let sub = &all[1];
        assert_eq!(sub.id, "sid/agent-abc");
        assert_eq!(sub.parent.as_deref(), Some("sid"));
        assert_eq!(sub.agent_id.as_deref(), Some("abc"));
        assert_eq!(sub.cwds, ["/p"], "inherits the parent's folder");
        assert!(sub.start.is_some(), "falls back to the file time");
        assert!(sub.damaged);
    }

    #[test]
    fn a_reply_copied_into_a_fork_or_subagent_counts_once() {
        let dir = TempDir::new("claude-fork");
        dir.lines("projects/-p/one.jsonl", &[reply("a", 5)]);
        dir.lines("projects/-p/two.jsonl", &[reply("a", 5), reply("b", 3)]);
        dir.lines("projects/-p/one/subagents/agent-x.jsonl", &[reply("a", 5)]);
        let mut all = sessions(dir.path(), false);
        dedupe(&mut all);
        let total: u64 = all.iter().map(|s| s.totals().output).sum();
        assert_eq!(total, 8);
    }

    #[test]
    fn replies_without_any_id_are_not_merged() {
        let dir = TempDir::new("claude-noid");
        let mut anonymous = reply("", 5);
        anonymous["message"]["id"] = Value::Null;
        dir.lines("projects/-p/one.jsonl", &[anonymous.clone(), anonymous]);
        let mut all = sessions(dir.path(), false);
        dedupe(&mut all);
        assert_eq!(all[0].totals().output, 10);
    }
}
