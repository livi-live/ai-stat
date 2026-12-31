//! Claude Code's session summary: the `cost-state` record it writes into a main
//! log. It holds running totals per model for the session and its subagents,
//! and includes requests that leave no message of their own (web search and
//! fetch processing, titles, compaction). What a summary has beyond the
//! messages is added to the main session. `docs/DESIGN.md` has the rules.

use super::cost::{self, Detail};
use super::model::{Event, Session, Tokens};
use crate::accounts::Tool;
use crate::prices;
use jiff::Timestamp;
use std::collections::{HashMap, HashSet};

/// Input, output, cache read and cache write tokens.
pub type Buckets = [u64; 4];

/// The four `Buckets`, then what only pricing tells apart: cache writes kept
/// for an hour (part of the writes) and web searches.
pub type Counts = [u64; 6];

/// One `cost-state` record.
#[derive(Clone, Debug)]
pub struct Snapshot {
    /// How many of the main session's events were logged before it.
    pub after: usize,
    pub at: Option<Timestamp>,
    /// Running totals per model name, without a `[...]` variant suffix. A
    /// fork's are less what it inherited.
    pub models: Vec<(String, Counts)>,
    /// The totals as recorded.
    pub raw: Vec<(String, Counts)>,
    /// Claude Code's cost estimate per model, in ticks, less for a fork what
    /// it inherited; and as recorded.
    pub usd: Vec<(String, u64)>,
    pub raw_usd: Vec<(String, u64)>,
    /// Whether it holds at least one readable token count, zero included.
    pub usable: bool,
}

/// `claude-x[1m]` in a summary is `claude-x` in the messages.
pub fn base_model(model: &str) -> &str {
    model.split('[').next().unwrap_or(model)
}

pub fn buckets(t: Tokens) -> Buckets {
    [t.input, t.output, t.cache_read, t.cache_write]
}

pub fn counts(e: &Event) -> Counts {
    let [input, output, read, write] = buckets(e.tokens);
    let d = &e.detail;
    [input, output, read, write, d.write_long, d.searches]
}

fn add(sum: &mut Counts, more: Counts) {
    for (a, b) in sum.iter_mut().zip(more) {
        *a = a.saturating_add(b);
    }
}

/// Account folders can hold different copies of one session. Put the other
/// copy's summaries on the one that is kept, after the same messages. A summary
/// covering a message the kept copy lacks is left out.
pub fn adopt(kept: &mut Session, other: &Session) {
    let position: HashMap<&str, usize> = kept
        .events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| Some((e.key.as_deref()?, i)))
        .collect();
    for snapshot in &other.snapshots {
        let mut after = 0;
        let covered = &other.events[..snapshot.after];
        let compatible = covered.iter().enumerate().all(|(j, e)| {
            let found = match e.key.as_deref() {
                Some(key) => position.get(key).copied(),
                // Without an id, only the same usage in the same place will do.
                None => kept
                    .events
                    .get(j)
                    .filter(|k| k.key.is_none() && k.tokens == e.tokens)
                    .map(|_| j),
            };
            after = found.map_or(after, |i| after.max(i + 1));
            found.is_some()
        });
        if !compatible {
            continue;
        }
        let same = kept
            .snapshots
            .iter_mut()
            .find(|s| s.after == after && s.models == snapshot.models);
        match same {
            // The later time covers more helper messages.
            Some(same) => {
                same.at = same.at.max(snapshot.at);
                same.usable |= snapshot.usable;
            }
            None => kept.snapshots.push(Snapshot {
                after,
                ..snapshot.clone()
            }),
        }
    }
    kept.snapshots.sort_by_key(|s| (s.after, s.at));
}

/// Where an event is: the session's index and the event's.
type At = (usize, usize);

/// The messages of a main session and its subagents that its snapshots cover.
/// Coverage only grows, so a snapshot's is the first so many of `keys`.
#[derive(Default)]
struct Family<'a> {
    session: usize,
    keys: Vec<&'a str>,
    position: HashMap<&'a str, usize>,
    /// Covered usage per model.
    detail: HashMap<&'a str, Counts>,
    /// Covered usage of messages that name no model.
    unnamed: Counts,
    /// The name the messages use for each model, which may have a suffix.
    names: HashMap<&'a str, &'a str>,
    /// Every covered message, in the order covered, with its model.
    covered: Vec<(At, Option<&'a str>, &'a Event)>,
}

impl<'a> Family<'a> {
    fn cover(&mut self, at: At, e: &'a Event, best: &HashMap<&str, &'a Event>) {
        let mut counted = e;
        if let Some(key) = e.key.as_deref() {
            if self.position.contains_key(key) {
                return;
            }
            self.position.insert(key, self.keys.len());
            self.keys.push(key);
            counted = best.get(key).copied().unwrap_or(e);
        }
        let model = e.model.as_deref().map(base_model);
        let sum = match model {
            Some(model) => self.detail.entry(model).or_default(),
            None => &mut self.unnamed,
        };
        add(sum, counts(counted));
        self.covered.push((at, model, counted));
    }

    /// Whether this family's covered messages include the first `n` of `other`'s.
    fn includes(&self, covered: usize, other: &Family, n: usize) -> bool {
        n > 0
            && n <= covered
            && other.keys[..n]
                .iter()
                .all(|k| self.position.get(k).is_some_and(|&i| i < covered))
    }
}

/// One snapshot, with what it covers.
struct Point<'a> {
    family: usize,
    /// How many of the family's `keys`.
    covered: usize,
    /// How many of the family's `covered` messages.
    messages: usize,
    /// The latest snapshot time of the family so far.
    until: Option<Timestamp>,
    snapshot: &'a Snapshot,
    detail: HashMap<&'a str, Counts>,
    unnamed: Counts,
}

/// Every snapshot of one family, in log order. `helpers` are its subagents'
/// messages, oldest first.
fn points<'a>(
    index: usize,
    family: &mut Family<'a>,
    main: &'a Session,
    helpers: &[(At, &'a Event)],
    best: &HashMap<&str, &'a Event>,
) -> Vec<Point<'a>> {
    let messages = main.events.iter().chain(helpers.iter().map(|h| h.1));
    for e in messages {
        if let Some(name) = e.model.as_deref() {
            let base = base_model(name);
            if name == base || !family.names.contains_key(base) {
                family.names.insert(base, name);
            }
        }
    }
    let (mut logged, mut helped) = (0, 0);
    // A later snapshot with an earlier time still covers what those before did.
    let (mut until, mut undated) = (None, false);
    let mut out = Vec::new();
    for snapshot in &main.snapshots {
        // The messages this snapshot can include: those logged before it in the
        // main file, and helpers' up to its time.
        while logged < snapshot.after {
            family.cover((family.session, logged), &main.events[logged], best);
            logged += 1;
        }
        until = until.max(snapshot.at);
        // With no time, it may include any helper message.
        undated |= snapshot.at.is_none();
        while let Some(&(at, e)) = helpers.get(helped) {
            if !undated && e.at.is_some_and(|at| Some(at) > until) {
                break;
            }
            family.cover(at, e, best);
            helped += 1;
        }
        out.push(Point {
            family: index,
            covered: family.keys.len(),
            messages: family.covered.len(),
            until,
            snapshot,
            detail: family.detail.clone(),
            unnamed: family.unnamed,
        });
    }
    out
}

/// What one snapshot added, so that later ones, and forks which inherited the
/// session up to there, do not add it again.
struct Added {
    family: usize,
    covered: usize,
    model: String,
    tokens: Counts,
    usd: u64,
}

/// The part of a summary's cost estimate a message was given, and the family and
/// coverage of that summary.
struct Given {
    family: usize,
    covered: usize,
    usd: u64,
}

/// Split `usd` by `weights`, to the last tick.
fn split(usd: u64, weights: &[u64]) -> Vec<u64> {
    let whole: u128 = weights.iter().map(|&w| u128::from(w)).sum();
    let mut out: Vec<u64> = weights
        .iter()
        .map(|&w| {
            (u128::from(usd) * u128::from(w))
                .checked_div(whole)
                .map_or(0, |part| part as u64)
        })
        .collect();
    let given: u64 = out.iter().sum();
    if let Some(last) = out.last_mut() {
        *last += usd - given;
    }
    out
}

/// Add what each main session's summaries have beyond its messages, and give
/// each covered message its part of the summary's cost estimate. Call this with
/// every copy of a log already merged by session id, and before `dedupe` removes
/// copied messages: a summary is compared with everything its own session's
/// files hold.
pub fn reconcile(sessions: &mut [Session]) {
    let table = prices::active();
    // The most complete copy of every reply, as `dedupe` keeps it.
    let mut best: HashMap<&str, &Event> = HashMap::new();
    let mut helpers: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, s) in sessions.iter().enumerate() {
        if s.tool != Tool::Claude {
            continue;
        }
        if let Some(parent) = &s.parent {
            helpers.entry(parent).or_default().push(i);
        }
        for e in &s.events {
            if let Some(key) = e.key.as_deref() {
                let kept = best.entry(key).or_insert(e);
                if e.tokens.output > kept.tokens.output {
                    *kept = e;
                }
            }
        }
    }

    // Only a tie-break below, so that the result is repeatable.
    let mut mains: Vec<usize> = (0..sessions.len())
        .filter(|&i| !sessions[i].snapshots.is_empty() && !sessions[i].subagent)
        .collect();
    mains.sort_by_key(|&i| (sessions[i].start, &sessions[i].id));

    let mut families: Vec<Family> = Vec::new();
    let mut all_points: Vec<Point> = Vec::new();
    for i in mains {
        let main = &sessions[i];
        let mut others: Vec<(At, &Event)> = helpers
            .get(main.id.as_str())
            .into_iter()
            .flatten()
            .flat_map(|&h| {
                let events = sessions[h].events.iter().enumerate();
                events.map(move |(j, e)| ((h, j), e))
            })
            .collect();
        others.sort_by_key(|(_, e)| e.at);
        let mut family = Family {
            session: i,
            ..Family::default()
        };
        all_points.extend(points(families.len(), &mut family, main, &others, &best));
        families.push(family);
    }
    // A fork covers at least what it inherited, so the snapshot covering less
    // comes first, whichever session ended first. A session's own snapshots stay
    // in order, as neither part of the key ever goes down.
    all_points.sort_by_key(|p| (p.covered, p.until));

    let mut added: Vec<Added> = Vec::new();
    let mut new_events: Vec<(usize, Event)> = Vec::new();
    let mut shares: Vec<(At, u64)> = Vec::new();
    // Messages that a summary's cost estimate does not wholly cover.
    let mut uncovered: Vec<At> = Vec::new();
    // The messages with a part of a cost, by key: other logs may copy them.
    let mut paid: HashMap<&str, Given> = HashMap::new();
    // How many of each family's messages have their part of a cost.
    let mut given: Vec<usize> = vec![0; families.len()];
    for point in all_points {
        let family = &families[point.family];
        let fresh = &family.covered[given[point.family]..point.messages];
        given[point.family] = point.messages;
        // Its own additions, and those made at a point it inherited.
        let inherits = |of: usize, covered: usize| {
            of == point.family || family.includes(point.covered, &families[of], covered)
        };
        let counted: Vec<&Added> = added
            .iter()
            .filter(|a| inherits(a.family, a.covered))
            .collect();
        let mut new: Vec<Added> = Vec::new();
        // A message naming no model may be any of the snapshot's, so its usage
        // comes off what they are missing, once.
        let mut unnamed = point.unnamed;
        for (model, total) in &point.snapshot.models {
            let mut known = point
                .detail
                .get(model.as_str())
                .copied()
                .unwrap_or_default();
            for a in counted.iter().filter(|a| a.model == *model) {
                add(&mut known, a.tokens);
            }
            // More was logged than the summary counts: a session resumed
            // after a crash carries on from totals without the lost work.
            let short = (0..4).any(|k| known[k] > total[k]);
            let mut missing = Counts::default();
            for k in 0..missing.len() {
                missing[k] = total[k].saturating_sub(known[k]);
                let taken = missing[k].min(unnamed[k]);
                missing[k] -= taken;
                unnamed[k] -= taken;
            }
            let name = family.names.get(model.as_str()).copied();
            let [input, output, read, write, write_long, searches] = missing;
            let mut event = Event {
                at: point.snapshot.at,
                model: Some(name.unwrap_or(model).to_string()),
                tokens: Tokens::split_cache(input, output, read, write),
                detail: Detail {
                    write_long,
                    searches,
                    ..Detail::default()
                },
                from_summary: true,
                ..Event::default()
            };
            let extra = event.tokens.total > 0 || searches > 0;

            // What the estimate says beyond what has been given out already.
            let mut usd = 0;
            let estimate = point.snapshot.usd.iter().find(|(m, _)| m == model);
            if let Some(&(_, all)) = estimate {
                let before = counted.iter().filter(|a| a.model == *model);
                usd = all.saturating_sub(before.fold(0, |n, a| n.saturating_add(a.usd)));
                // A message copied from a summed session has had its part: the
                // copy is dropped later, so it must not get another. Where that
                // summary is not among those taken off above, its part is now.
                let mut targets: Vec<(At, &Event)> = Vec::new();
                for &(at, of, e) in fresh {
                    if of != Some(model.as_str()) {
                        continue;
                    }
                    match e.key.as_deref().and_then(|key| paid.get(key)) {
                        Some(g) if inherits(g.family, g.covered) => {}
                        Some(g) => usd = usd.saturating_sub(g.usd),
                        None => targets.push((at, e)),
                    }
                }
                let weigh = |e: &Event| cost::event_price(table, e).unwrap_or(e.tokens.total);
                let mut weights: Vec<u64> = targets.iter().map(|t| weigh(t.1)).collect();
                if extra {
                    weights.push(weigh(&event));
                }
                let mut parts = split(usd, &weights);
                if extra {
                    event.vendor = parts.pop();
                } else if targets.is_empty() && usd > 0 {
                    // Nothing new to carry it: an event of its own.
                    event.vendor = Some(usd);
                }
                if short {
                    uncovered.extend(targets.iter().map(|t| t.0));
                }
                for (&(at, e), part) in targets.iter().zip(parts) {
                    if let Some(key) = e.key.as_deref() {
                        let given = Given {
                            family: point.family,
                            covered: point.covered,
                            usd: part,
                        };
                        paid.insert(key, given);
                    }
                    shares.push((at, part));
                }
            }
            if extra || event.vendor.is_some() {
                new_events.push((family.session, event));
            }
            if missing != Counts::default() || usd > 0 {
                new.push(Added {
                    family: point.family,
                    covered: point.covered,
                    model: model.clone(),
                    tokens: missing,
                    usd,
                });
            }
        }
        // The estimate covers messages naming no model too.
        if !point.snapshot.usd.is_empty() {
            let nameless = fresh.iter().filter(|f| f.1.is_none());
            shares.extend(nameless.map(|f| (f.0, 0)));
        }
        added.extend(new);
    }
    drop(families);

    let mut changed = HashSet::new();
    for ((i, j), usd) in shares {
        sessions[i].events[j].vendor = Some(usd);
        changed.insert(i);
    }
    for (i, j) in uncovered {
        sessions[i].events[j].detail.uncovered = true;
    }
    for (i, mut event) in new_events {
        // No message of its own: where the session was last.
        event.folder = sessions[i].last_cwd.clone();
        sessions[i].saw(event.at);
        sessions[i].push_event(event);
        changed.insert(i);
    }
    for i in changed {
        sessions[i].tally();
    }
}

#[cfg(test)]
mod tests {
    use super::super::claude;
    use super::super::report::{self, Range, Report};
    use super::super::{finish, merge};
    use super::*;
    use crate::sessions::testing::TempDir;
    use serde_json::{json, Value};

    fn at(minute: u32) -> String {
        format!("2026-12-29T10:{minute:02}:00.000Z")
    }

    fn millis(minute: u32) -> i64 {
        at(minute).parse::<Timestamp>().unwrap().as_millisecond()
    }

    /// input, output, cache read, cache write
    fn reply(id: &str, minute: u32, model: &str, t: Buckets) -> Value {
        json!({"type": "assistant", "cwd": "/p", "timestamp": at(minute), "requestId": id,
            "message": {"id": id, "model": model, "usage": {"input_tokens": t[0],
            "output_tokens": t[1], "cache_read_input_tokens": t[2],
            "cache_creation_input_tokens": t[3]}}})
    }

    fn summary(sid: &str, minute: u32, models: &[(&str, Buckets)]) -> Value {
        let usage: serde_json::Map<String, Value> = models
            .iter()
            .map(|(model, t)| {
                (
                    model.to_string(),
                    json!({"inputTokens": t[0], "outputTokens": t[1],
                        "cacheReadInputTokens": t[2], "cacheCreationInputTokens": t[3],
                        "costUSD": 1.5}),
                )
            })
            .collect();
        json!({"type": "cost-state", "sessionId": sid, "totalCostUSD": 1.5,
            "startTime": millis(0), "totalDuration": millis(minute) - millis(0),
            "modelUsage": usage})
    }

    fn range(since: u32, until: u32) -> Range {
        Range {
            folder: "/p".to_string(),
            since: at(since).parse().unwrap(),
            until: at(until).parse().unwrap(),
        }
    }

    fn collected(dir: &TempDir) -> Vec<Session> {
        let mut all = claude::sessions(dir.path(), false);
        finish(&mut all);
        all
    }

    fn build(dir: &TempDir, range: &Range) -> Report {
        report::build(collected(dir), range, Vec::new())
    }

    fn counted(t: Tokens) -> Buckets {
        buckets(t)
    }

    fn main_log(dir: &TempDir, lines: &[Value]) {
        dir.lines("projects/-p/s.jsonl", lines);
    }

    #[test]
    fn a_session_with_helpers_gets_what_only_the_summary_has() {
        let dir = TempDir::new("summary-helpers");
        main_log(
            &dir,
            &[
                reply("m1", 1, "claude-big", [18, 100, 500, 40]),
                reply("m2", 9, "claude-big", [2, 50, 300, 10]),
                summary(
                    "s",
                    10,
                    &[
                        ("claude-big", [20, 150, 800, 50]),
                        ("claude-small", [9000, 700, 60, 90]),
                    ],
                ),
            ],
        );
        for (name, first, last) in [("a", "h1", "h2"), ("b", "h3", "h4")] {
            dir.lines(
                &format!("projects/-p/s/subagents/agent-{name}.jsonl"),
                &[
                    reply(first, 2, "claude-small", [5, 1, 10, 20]),
                    reply(first, 2, "claude-small", [5, 100, 10, 20]),
                    reply(last, 3, "claude-small", [5, 150, 20, 25]),
                    reply(last, 3, "claude-small", [5, 150, 20, 25]),
                ],
            );
        }
        let report = build(&dir, &range(0, 59));
        // Helpers: 20 in, 500 out, 60 read, 90 write. Summary adds the rest.
        assert_eq!(counted(report.total), [9020, 850, 860, 140]);
        assert_eq!(report.total.total, 10_870);
        assert_eq!(counted(report.from_summary), [8980, 200, 0, 0]);
        let small = report
            .summary
            .iter()
            .find(|r| r.model == "claude-small")
            .unwrap();
        assert_eq!(counted(small.tokens()), [9000, 700, 60, 90]);

        let main = report.matched.iter().find(|s| s.id == "s").unwrap();
        assert_eq!(counted(main.from_summary), [8980, 200, 0, 0]);
        assert!(report
            .matched
            .iter()
            .filter(|s| s.subagent)
            .all(|s| s.from_summary == Tokens::default()));

        let text = report::render(&report, &range(0, 59), false);
        assert!(
            text.contains("9.2k tokens from Claude's session summary"),
            "{text}"
        );
        let full = serde_json::to_value(report::to_json(&report, &range(0, 59))).unwrap();
        assert_eq!(full["fromSessionSummary"]["total"], 9180);
    }

    #[test]
    fn nothing_changes_without_a_summary_or_when_it_matches() {
        let lines = [reply("a", 1, "m", [1, 2, 3, 4])];
        for extra in [None, Some(summary("s", 2, &[("m", [1, 2, 3, 4])]))] {
            let dir = TempDir::new("summary-same");
            let mut all = lines.to_vec();
            all.extend(extra);
            main_log(&dir, &all);
            let report = build(&dir, &range(0, 59));
            assert_eq!(counted(report.total), [1, 2, 3, 4]);
            assert_eq!(report.from_summary, Tokens::default());
            let text = report::render(&report, &range(0, 59), false);
            assert!(!text.contains("session summary"), "{text}");
            let full = serde_json::to_value(report::to_json(&report, &range(0, 59))).unwrap();
            assert!(full.get("fromSessionSummary").is_none());
        }
    }

    #[test]
    fn snapshots_are_cumulative_and_placed_where_they_first_appear() {
        let dir = TempDir::new("summary-many");
        let last = summary("s", 30, &[("m", [30, 300, 0, 0])]);
        main_log(
            &dir,
            &[
                reply("a", 1, "m", [10, 100, 0, 0]),
                summary("s", 2, &[("m", [15, 110, 0, 0])]),
                reply("b", 29, "m", [10, 100, 0, 0]),
                last.clone(),
                last,
                // Resumed, or still running: counted in full.
                reply("c", 40, "m", [1, 7, 0, 0]),
            ],
        );
        assert_eq!(
            counted(build(&dir, &range(0, 59)).total),
            [31, 307, 0, 0],
            "the last summary plus what came after it"
        );
        assert_eq!(counted(build(&dir, &range(0, 5)).total), [15, 110, 0, 0]);
        assert_eq!(counted(build(&dir, &range(20, 35)).total), [15, 190, 0, 0]);
        assert_eq!(counted(build(&dir, &range(35, 59)).total), [1, 7, 0, 0]);
    }

    #[test]
    fn lower_reset_foreign_and_malformed_summaries_take_nothing_away() {
        let dir = TempDir::new("summary-bad");
        main_log(
            &dir,
            &[
                reply("a", 1, "m", [10, 100, 5, 5]),
                summary("s", 2, &[("m", [12, 100, 5, 5])]),
                summary("s", 3, &[("m", [1, 1, 1, 1])]),
                summary("other", 4, &[("m", [999, 999, 999, 999])]),
                json!({"type": "cost-state", "sessionId": "s", "modelUsage": "junk"}),
                json!({"type": "cost-state", "startTime": "x", "totalDuration": -5,
                    "modelUsage": {"m": {"inputTokens": "9", "outputTokens": -1}, "n": null,
                    "": {"inputTokens": 5}}}),
                summary("s", 5, &[("m", [13, 90, 0, 0])]),
            ],
        );
        assert_eq!(counted(build(&dir, &range(0, 59)).total), [13, 100, 5, 5]);
    }

    #[test]
    fn work_a_summary_lost_in_a_crash_makes_the_cost_a_minimum() {
        let dir = TempDir::new("summary-crash");
        let model = "claude-opus-5-6";
        let first = reply("a", 1, model, [0, 100, 0, 0]);
        let snapshot = summary("s", 5, &[(model, [0, 100, 0, 0])]);
        // Its tokens never reached the totals the session resumed from.
        let lost = reply("lost", 2, model, [0, 900, 0, 0]);
        main_log(&dir, &[first.clone(), lost, snapshot.clone()]);
        let report = build(&dir, &range(0, 59));
        let costs = cost::Costs::of(&report.matched);
        assert!(costs.total().minimum && costs.total().uncovered);
        assert!(costs.amount().ends_with('*'), "{}", costs.amount());
        assert!(costs.render(false).contains(cost::UNCOVERED_NOTE));
        // The token counts are whole.
        assert!(!report.total.estimated);

        main_log(&dir, &[first, snapshot]);
        let report = build(&dir, &range(0, 59));
        assert!(!cost::Costs::of(&report.matched).total().minimum);
    }

    #[test]
    fn a_huge_count_saturates() {
        let dir = TempDir::new("summary-huge");
        let huge = [u64::MAX; 4];
        main_log(
            &dir,
            &[
                reply("a", 1, "m", [1, 1, 1, 1]),
                summary("s", 2, &[("m", huge), ("n", huge)]),
            ],
        );
        assert_eq!(build(&dir, &range(0, 59)).total.total, u64::MAX);
    }

    #[test]
    fn an_unusable_summary_time_falls_back_to_the_last_message() {
        let dir = TempDir::new("summary-time");
        let mut early = summary("s", 0, &[("m", [1, 9, 0, 0])]);
        early["totalDuration"] = json!(1);
        main_log(&dir, &[reply("a", 20, "m", [1, 2, 0, 0]), early]);
        let all = collected(&dir);
        let added = all[0].events.iter().find(|e| e.from_summary).unwrap();
        assert_eq!(added.at, at(20).parse().ok());

        let mut none = summary("s", 0, &[("m", [1, 9, 0, 0])]);
        none.as_object_mut().unwrap().remove("startTime");
        main_log(&dir, &[none]);
        let all = collected(&dir);
        assert_eq!(all[0].events[0].at, None);
        assert_eq!(all[0].totals().total, 10);

        // Later than the message that follows it: not the time it was written.
        let late = summary("s", 50, &[("m", [1, 9, 0, 0])]);
        main_log(
            &dir,
            &[
                reply("a", 1, "m", [1, 2, 0, 0]),
                late,
                reply("b", 3, "m", [1, 1, 0, 0]),
            ],
        );
        let all = collected(&dir);
        let added = all[0].events.iter().find(|e| e.from_summary).unwrap();
        assert_eq!(added.at, at(1).parse().ok());
    }

    #[test]
    fn a_context_variant_name_is_the_same_model() {
        let dir = TempDir::new("summary-variant");
        main_log(
            &dir,
            &[
                reply("a", 1, "m", [1, 2, 0, 0]),
                summary("s", 2, &[("m[1m]", [1, 2, 0, 0])]),
            ],
        );
        assert_eq!(build(&dir, &range(0, 59)).total.total, 3);
    }

    #[test]
    fn forks_do_not_add_inherited_usage_again() {
        let dir = TempDir::new("summary-fork");
        let shared = reply("a", 1, "m", [10, 100, 0, 0]);
        main_log(
            &dir,
            &[shared.clone(), summary("s", 2, &[("m", [50, 100, 0, 0])])],
        );
        // The fork copies the history and its totals carry on from there.
        dir.lines(
            "projects/-p/t.jsonl",
            &[
                shared,
                summary("s", 2, &[("m", [50, 100, 0, 0])]),
                reply("b", 10, "m", [10, 100, 0, 0]),
                summary("t", 11, &[("m", [65, 200, 0, 0])]),
            ],
        );
        assert_eq!(counted(build(&dir, &range(0, 59)).total), [65, 200, 0, 0]);
    }

    /// `summary` of the one model "m", with a cost estimate of `usd`.
    fn priced(sid: &str, minute: u32, tokens: Buckets, usd: f64) -> Value {
        let mut record = summary(sid, minute, &[("m", tokens)]);
        record["modelUsage"]["m"]["costUSD"] = json!(usd);
        record
    }

    /// The report's value in dollars, and that of the message with `key`.
    fn dollars(dir: &TempDir, key: &str) -> (f64, f64) {
        let usd = |ticks: u64| ticks as f64 / crate::prices::TICKS_PER_USD as f64;
        let report = build(dir, &range(0, 59));
        let own = report
            .matched
            .iter()
            .flat_map(|s| &s.events)
            .find(|e| e.key.as_deref() == Some(key))
            .and_then(|e| e.vendor)
            .unwrap();
        let total = cost::Costs::of(&report.matched).total().total();
        (usd(total), usd(own))
    }

    #[test]
    fn a_forks_value_is_not_shared_with_the_messages_it_copied() {
        let dir = TempDir::new("summary-fork-value");
        let shared = reply("a", 1, "m", [10, 100, 0, 0]);
        let early = priced("s", 2, [10, 100, 0, 0], 10.0);
        main_log(&dir, &[shared.clone(), early.clone()]);
        dir.lines(
            "projects/-p/t.jsonl",
            &[
                shared.clone(),
                early,
                reply("b", 10, "m", [10, 100, 0, 0]),
                priced("t", 11, [20, 200, 0, 0], 15.0),
            ],
        );
        assert_eq!(counted(build(&dir, &range(0, 59)).total), [20, 200, 0, 0]);
        assert_eq!(dollars(&dir, "b|b"), (15.0, 5.0));

        // The original goes on, and only its later summary is left: the fork
        // still does not pay again for what it copied.
        main_log(
            &dir,
            &[
                shared.clone(),
                reply("c", 30, "m", [10, 100, 0, 0]),
                priced("s", 31, [20, 200, 0, 0], 20.0),
            ],
        );
        dir.lines(
            "projects/-p/t.jsonl",
            &[
                shared,
                reply("b", 40, "m", [10, 100, 0, 0]),
                priced("t", 41, [20, 200, 0, 0], 15.0),
            ],
        );
        assert_eq!(dollars(&dir, "b|b"), (25.0, 5.0));
    }

    #[test]
    fn a_fork_that_finishes_first_adds_nothing_twice() {
        let dir = TempDir::new("summary-fork-first");
        let shared = reply("a", 1, "m", [10, 0, 0, 0]);
        let early = summary("s", 2, &[("m", [50, 0, 0, 0])]);
        // The original goes on after its fork has finished.
        main_log(
            &dir,
            &[
                shared.clone(),
                early.clone(),
                reply("c", 30, "m", [10, 0, 0, 0]),
            ],
        );
        dir.lines(
            "projects/-p/t.jsonl",
            &[
                shared,
                early,
                reply("b", 10, "m", [10, 0, 0, 0]),
                summary("t", 11, &[("m", [65, 0, 0, 0])]),
            ],
        );
        assert_eq!(build(&dir, &range(0, 59)).total.total, 75);
    }

    #[test]
    fn a_repeated_snapshot_with_an_earlier_time_adds_nothing() {
        let dir = TempDir::new("summary-regress");
        let first = summary("s", 3, &[("m", [30, 0, 0, 0])]);
        let mut untimed = first.clone();
        untimed.as_object_mut().unwrap().remove("startTime");
        main_log(&dir, &[reply("a", 1, "m", [10, 0, 0, 0]), first, untimed]);
        dir.lines(
            "projects/-p/s/subagents/agent-x.jsonl",
            &[reply("h", 2, "m", [20, 0, 0, 0])],
        );
        assert_eq!(build(&dir, &range(0, 59)).total.total, 30);
    }

    #[test]
    fn messages_naming_no_model_are_not_added_again() {
        let mut unnamed = reply("a", 1, "m", [100, 0, 0, 0]);
        unnamed["message"].as_object_mut().unwrap().remove("model");
        // One model: the message is taken to be it. Several: its usage comes off
        // what they are missing, once, so the total is still the summary's.
        for (models, total) in [
            (&[("m", [100, 0, 0, 0])][..], 100),
            (&[("m", [130, 0, 0, 0])][..], 130),
            (&[("m", [70, 0, 0, 0]), ("n", [60, 0, 0, 0])][..], 130),
        ] {
            let dir = TempDir::new("summary-unnamed");
            let twice = summary("s", 2, models);
            main_log(&dir, &[unnamed.clone(), twice.clone(), twice]);
            assert_eq!(build(&dir, &range(0, 59)).total.total, total);
        }
    }

    #[test]
    fn an_addition_is_grouped_under_the_name_the_messages_use() {
        let dir = TempDir::new("summary-suffix");
        main_log(
            &dir,
            &[
                reply("a", 1, "m[1m]", [1, 2, 0, 0]),
                summary("s", 2, &[("m[1m]", [5, 2, 0, 0])]),
            ],
        );
        let report = build(&dir, &range(0, 59));
        let rows: Vec<(&str, u64)> = report
            .summary
            .iter()
            .map(|r| (r.model.as_str(), r.tokens().total))
            .collect();
        assert_eq!(rows, [("m[1m]", 7)]);
    }

    fn merged(order: [&TempDir; 2]) -> u64 {
        let mut all = Vec::new();
        let mut earlier = HashMap::new();
        for dir in order {
            let found = claude::sessions(dir.path(), false);
            merge(&mut all, &mut earlier, found);
        }
        finish(&mut all);
        all.iter().map(|s| s.totals().total).sum()
    }

    #[test]
    fn a_longer_account_copy_keeps_the_other_copys_summary() {
        let summed = TempDir::new("summary-adopt-summed");
        let longer = TempDir::new("summary-adopt-longer");
        let first = reply("a", 1, "m", [100, 0, 0, 0]);
        let later = reply("b", 20, "m", [10, 0, 0, 0]);
        let snapshot = summary("s", 2, &[("m", [150, 0, 0, 0])]);
        main_log(&summed, &[first.clone(), snapshot]);
        main_log(&longer, &[first, later.clone()]);
        assert_eq!(merged([&summed, &longer]), 160);
        assert_eq!(merged([&longer, &summed]), 160);

        // A copy that went another way: its summary covers what the kept one
        // does not have, so it is left out.
        main_log(&longer, &[reply("x", 1, "m", [200, 0, 0, 0]), later]);
        assert_eq!(merged([&summed, &longer]), 210);
        assert_eq!(merged([&longer, &summed]), 210);
    }

    #[test]
    fn account_copies_merge_before_the_summary_is_compared() {
        let full = TempDir::new("summary-copy-full");
        let partial = TempDir::new("summary-copy-partial");
        let lines = [
            reply("a", 1, "m", [1, 10, 0, 0]),
            summary("s", 9, &[("m", [2, 40, 0, 0])]),
        ];
        main_log(&full, &lines);
        full.lines(
            "projects/-p/s/subagents/agent-x.jsonl",
            &[reply("h", 2, "m", [1, 20, 0, 0])],
        );
        // The other folder has the main log alone, once without the summary.
        for copy in [&lines[..], &lines[..1]] {
            main_log(&partial, copy);
            for order in [[&full, &partial], [&partial, &full]] {
                let mut all = Vec::new();
                let mut earlier = HashMap::new();
                for dir in order {
                    let found = claude::sessions(dir.path(), false);
                    merge(&mut all, &mut earlier, found);
                }
                finish(&mut all);
                let total: u64 = all.iter().map(|s| s.totals().total).sum();
                assert_eq!(total, 42);
            }
        }
    }
}
