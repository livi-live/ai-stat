//! What a session is, independent of which tool wrote it.

use super::cost::{Detail, Money, Stamp};
use super::summary::{Counts, Snapshot};
use crate::accounts::Tool;
use crate::{json, prices, time};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use std::ops::AddAssign;

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// Token counts. "Input" never includes cached input.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub total: u64,
    /// The two parts of `cached`, known for Claude only. Left out when zero,
    /// and absent from jobs saved by older versions.
    #[serde(rename = "cacheRead", skip_serializing_if = "is_zero")]
    pub cache_read: u64,
    #[serde(rename = "cacheWrite", skip_serializing_if = "is_zero")]
    pub cache_write: u64,
    /// Includes a Claude session that did not finish, so it is a minimum.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
}

impl Tokens {
    pub fn new(input: u64, output: u64, cached: u64) -> Tokens {
        Tokens {
            input,
            output,
            cached,
            total: input.saturating_add(output).saturating_add(cached),
            cache_read: 0,
            cache_write: 0,
            estimated: false,
        }
    }

    /// For tools that report cache reads and writes apart.
    pub fn split_cache(input: u64, output: u64, read: u64, write: u64) -> Tokens {
        Tokens {
            cache_read: read,
            cache_write: write,
            ..Tokens::new(input, output, read.saturating_add(write))
        }
    }

    /// For tools whose input count already includes the cached part.
    pub fn from_inclusive(input: u64, output: u64, cached: u64) -> Tokens {
        Tokens::new(input.saturating_sub(cached), output, cached)
    }
}

impl AddAssign for Tokens {
    fn add_assign(&mut self, other: Tokens) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cached = self.cached.saturating_add(other.cached);
        self.total = self.total.saturating_add(other.total);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
        self.estimated = self.estimated || other.estimated;
    }
}

/// One piece of recorded usage: a request, a turn or a counter step.
#[derive(Clone, Debug, Default)]
pub struct Event {
    /// `None` when the log only has a total for the whole session.
    pub at: Option<Timestamp>,
    pub model: Option<String>,
    pub tokens: Tokens,
    /// Identifies this usage wherever it was copied to.
    pub key: Option<String>,
    /// Identifies it within a session and its forks only.
    pub signature: Option<String>,
    /// Added from Claude's session summary, not from a message.
    pub from_summary: bool,
    /// Set on usage that a fork inherited, on the original and on the fork's
    /// copy, so that a report counts it once.
    pub share: Option<u64>,
    /// What pricing needs beyond `tokens`.
    pub detail: Detail,
    /// This event's part of the vendor's own cost figure, in ticks.
    pub vendor: Option<u64>,
    /// What the vendor says it charged for it, in ticks.
    pub billed: Option<u64>,
    pub billed_partial: bool,
    /// `billed` stands for more than this model (a charge for a whole turn or
    /// session of several) and is only kept here so that it is counted.
    pub billed_shared: bool,
    /// The log shows that a charge for this model covers these tokens.
    pub charged: bool,
    /// The working directory it was recorded in. `None` where the log does not
    /// say per request (Grok): it then goes with every folder of its session.
    pub folder: Option<String>,
}

/// A line of a Claude main log, as far as finding where it was forked needs.
#[derive(Clone, Debug, Default)]
pub struct Entry {
    pub uuid: Option<String>,
    pub parent: Option<String>,
    /// A request or a reply: the conversation went on here.
    pub turn: bool,
    /// The running totals of a `cost-state` record.
    pub summary: Option<Vec<(String, Counts)>>,
}

/// Why a fork's inherited usage could not be taken off.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ForkProblem {
    MissingParent,
    MissingSummary,
    /// Several parent summaries could be the base; the latest that fits is used.
    AmbiguousSummary,
}

/// What a second account folder's copy of a session says about where and when it
/// ran. Only used to report a session without output.
#[derive(Clone, Debug)]
pub struct OtherCopy {
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
    pub cwds: Vec<String>,
    /// Neither damaged nor marked incomplete.
    pub whole: bool,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub tool: Tool,
    pub id: String,
    pub subagent: bool,
    pub parent: Option<String>,
    /// The session this one was forked from.
    pub forked_from: Option<String>,
    /// Claude subagents have their own short agent id.
    pub agent_id: Option<String>,
    /// Every working directory the session recorded.
    pub cwds: Vec<String>,
    /// The one recorded last, where the log records them as it goes.
    pub last_cwd: Option<String>,
    pub start: Option<Timestamp>,
    pub end: Option<Timestamp>,
    pub prompt: String,
    /// Per model, in first-seen order. A session has very few, so a `Vec`
    /// searched linearly is simpler than a map and keeps the order.
    pub models: Vec<(String, Tokens)>,
    /// What the usage in `models` costs at API prices, per model.
    pub costs: Vec<(String, Money)>,
    /// The price tables behind `costs`, where a job stored some of them. Empty
    /// means all were worked out now.
    pub priced: Vec<Stamp>,
    /// The usage `models` is added up from.
    pub events: Vec<Event>,
    /// Claude's session summaries, in log order.
    pub snapshots: Vec<Snapshot>,
    /// The sessions a Claude log says it was forked from.
    pub fork_links: Vec<String>,
    /// A Claude main log, one per account copy.
    pub trails: Vec<Vec<Entry>>,
    /// A Claude log with no summary after its last request.
    pub unfinished: bool,
    /// Whether a Claude helper's `.meta.json` says it finished.
    pub finished: Option<bool>,
    /// Names of a Claude log's prompts, replies and tool results, and of the
    /// last one, to compare account copies by.
    pub turn_ids: HashSet<String>,
    pub last_turn: Option<String>,
    pub fork_problem: Option<ForkProblem>,
    /// The parent a fork's inherited usage was taken off against, also set on
    /// the fork's helpers.
    pub fork_of: Option<String>,
    /// The tokens of the parent messages copied into a fork's log.
    pub copied_tokens: u64,
    /// Usage a fork carried over from its parent, not yet placed in a report.
    pub inherited: Vec<Event>,
    /// Inherited usage that a report counts under another session. Part of this
    /// session's own figure, and of no total.
    pub repeated: Vec<Event>,
    /// The part of `models` that came from those summaries.
    pub from_summary: Tokens,
    /// Every key and signature the log mentions, for its forks to compare with.
    pub history: HashSet<String>,
    /// Used only when there is no usage at all.
    pub default_model: Option<String>,
    pub notes: Vec<String>,
    /// Part of the log could not be read.
    pub damaged: bool,
    /// The tool itself says its counts are incomplete.
    pub incomplete: bool,
    /// The log records requests that the counts used here may not include.
    pub uncounted: bool,
    /// The log holds a positive token count, even if all of it is inherited and
    /// so none is counted here.
    pub recorded: bool,
    /// The account copies of this session that were not kept.
    pub other_copies: Vec<OtherCopy>,
    /// Recorded no tokens at all, neither here nor in a helper.
    pub empty: bool,
    /// A main Claude session with no session summary of its own.
    pub no_summary: bool,
}

impl Session {
    pub fn new(tool: Tool, id: String) -> Session {
        Session {
            tool,
            id,
            subagent: false,
            parent: None,
            forked_from: None,
            agent_id: None,
            cwds: Vec::new(),
            last_cwd: None,
            start: None,
            end: None,
            prompt: String::new(),
            models: Vec::new(),
            costs: Vec::new(),
            priced: Vec::new(),
            events: Vec::new(),
            snapshots: Vec::new(),
            fork_links: Vec::new(),
            trails: Vec::new(),
            unfinished: false,
            finished: None,
            turn_ids: HashSet::new(),
            last_turn: None,
            fork_problem: None,
            fork_of: None,
            copied_tokens: 0,
            inherited: Vec::new(),
            repeated: Vec::new(),
            from_summary: Tokens::default(),
            history: HashSet::new(),
            default_model: None,
            notes: Vec::new(),
            damaged: false,
            incomplete: false,
            uncounted: false,
            recorded: false,
            other_copies: Vec::new(),
            empty: false,
            no_summary: false,
        }
    }

    pub fn kind(&self) -> &'static str {
        if self.subagent {
            "subagent"
        } else {
            "main"
        }
    }

    pub fn add_model(&mut self, model: Option<&str>, tokens: Tokens) {
        let model = model.filter(|m| !m.is_empty()).unwrap_or("unknown");
        match self.models.iter_mut().find(|(name, _)| name == model) {
            Some((_, sum)) => *sum += tokens,
            None => self.models.push((model.to_string(), tokens)),
        }
    }

    pub fn add_cost(&mut self, model: &str, money: Money) {
        match self.costs.iter_mut().find(|(name, _)| name == model) {
            Some((_, sum)) => *sum += money,
            None => self.costs.push((model.to_string(), money)),
        }
    }

    /// Record usage. `tally` turns the events into `models`.
    pub fn push_event(&mut self, event: Event) {
        let charged = |v: Option<u64>| v.is_some_and(|v| v > 0);
        if event.tokens.total > 0
            || event.detail.searches > 0
            || charged(event.vendor)
            || charged(event.billed)
        {
            self.events.push(event);
        }
    }

    /// Add `models` and `costs` up again from the events. A model with no
    /// tokens gets no entry in `models`.
    pub fn tally(&mut self) {
        self.models.clear();
        self.costs.clear();
        self.from_summary = Tokens::default();
        let events = std::mem::take(&mut self.events);
        let table = prices::active();
        for e in &events {
            let model = e.model.as_deref().filter(|m| !m.is_empty());
            self.add_cost(model.unwrap_or("unknown"), super::cost::of_event(table, e));
            if e.tokens.total > 0 {
                self.add_model(e.model.as_deref(), e.tokens);
            }
            if e.from_summary {
                self.from_summary += e.tokens;
            }
        }
        self.events = events;
    }

    pub fn add_cwd(&mut self, cwd: &Value) {
        if let Some(cwd) = json::text(cwd) {
            if !self.cwds.iter().any(|c| c == cwd) {
                self.cwds.push(cwd.to_string());
            }
            self.last_cwd = Some(cwd.to_string());
        }
    }

    /// Widen the start..end range to include `at`.
    pub fn saw(&mut self, at: Option<Timestamp>) {
        if let Some(at) = at {
            self.start = Some(self.start.map_or(at, |s| s.min(at)));
            self.end = Some(self.end.map_or(at, |e| e.max(at)));
        }
    }

    pub fn totals(&self) -> Tokens {
        self.models
            .iter()
            .fold(Tokens::default(), |mut sum, (_, t)| {
                sum += *t;
                sum
            })
    }

    /// The session's own figure per model: what is counted here, and what it
    /// inherited that is counted elsewhere.
    pub fn full_models(&self) -> Vec<(&str, Tokens)> {
        let mut out: Vec<(&str, Tokens)> =
            self.models.iter().map(|(m, t)| (m.as_str(), *t)).collect();
        for e in &self.repeated {
            let model = e.model.as_deref().filter(|m| !m.is_empty());
            let model = model.unwrap_or("unknown");
            match out.iter_mut().find(|(name, _)| *name == model) {
                Some((_, sum)) => *sum += e.tokens,
                None => out.push((model, e.tokens)),
            }
        }
        out
    }

    pub fn full_totals(&self) -> Tokens {
        let mut sum = self.totals();
        for e in &self.repeated {
            sum += e.tokens;
        }
        sum
    }

    pub fn full_from_summary(&self) -> Tokens {
        let mut sum = self.from_summary;
        for e in self.repeated.iter().filter(|e| e.from_summary) {
            sum += e.tokens;
        }
        sum
    }

    /// The model that used the most tokens.
    pub fn primary_model(&self) -> &str {
        // `rev` + `max_by_key` picks the first of equal totals.
        self.full_models()
            .into_iter()
            .rev()
            .max_by_key(|(_, t)| t.total)
            .map(|(name, _)| name)
            .or(self.default_model.as_deref())
            .unwrap_or("unknown")
    }

    pub fn model_names(&self) -> Vec<&str> {
        let used: Vec<&str> = self
            .full_models()
            .into_iter()
            .filter(|(_, t)| t.total > 0)
            .map(|(m, _)| m)
            .collect();
        if used.is_empty() {
            vec![self.primary_model()]
        } else {
            used
        }
    }
}

/// A log or metadata timestamp: ISO text, or a number of Unix milliseconds.
pub fn stamp(v: &Value) -> Option<Timestamp> {
    match v {
        Value::String(s) => time::parse_iso(s),
        Value::Number(n) => n.as_f64().and_then(time::from_millis),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounting() {
        assert_eq!(
            Tokens::from_inclusive(100, 5, 80),
            Tokens {
                input: 20,
                output: 5,
                cached: 80,
                total: 105,
                ..Tokens::default()
            }
        );
        assert_eq!(Tokens::from_inclusive(10, 0, 30).input, 0);

        let mut s = Session::new(Tool::Codex, "x".into());
        assert_eq!(s.primary_model(), "unknown");
        s.add_model(Some("a"), Tokens::new(1, 1, 1));
        s.add_model(None, Tokens::new(1, 1, 1));
        assert_eq!(s.primary_model(), "a", "ties keep the first model");
        s.add_model(Some("unknown"), Tokens::new(5, 0, 0));
        assert_eq!(s.primary_model(), "unknown");
        assert_eq!(s.totals().total, 11);
        assert_eq!(s.model_names(), ["a", "unknown"]);
    }

    #[test]
    fn cache_split_keeps_the_aggregate_and_old_records_still_load() {
        let t = Tokens::split_cache(1000, 2000, 90_000, 9_000);
        assert_eq!((t.cached, t.total), (99_000, 102_000));
        let old: Tokens =
            serde_json::from_str(r#"{"input":1,"output":2,"cached":3,"total":6}"#).unwrap();
        assert_eq!(old, Tokens::new(1, 2, 3));
        assert!(!serde_json::to_string(&old).unwrap().contains("cacheRead"));
    }

    #[test]
    fn zero_token_events_make_no_model_row() {
        let mut s = Session::new(Tool::Claude, "x".into());
        for (model, tokens) in [
            ("<synthetic>", Tokens::default()),
            ("m", Tokens::new(1, 0, 0)),
        ] {
            s.push_event(Event {
                model: Some(model.into()),
                tokens,
                ..Event::default()
            });
        }
        s.tally();
        assert_eq!(s.model_names(), ["m"]);
    }
}
