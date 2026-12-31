//! Claude forks. A fork's log holds a copy of its parent's messages, and its
//! summary carries the parent's running totals on, helpers and all. Before the
//! summaries are compared with the messages, each fork has its copied messages
//! and the parent's totals at the fork point taken off, leaving its own work.
//! What it inherited is put back beside it, marked as the same usage as the
//! parent's, so that its own figure is whole and totals count it once.
//! `docs/DESIGN.md` has the rules.

use super::cost::{self, Detail};
use super::model::{Event, ForkProblem, Session, Tokens};
use super::summary::{base_model, counts, Counts, Snapshot};
use crate::accounts::Tool;
use crate::prices;
use jiff::Timestamp;
use std::collections::{HashMap, HashSet};

type Totals = Vec<(String, Counts)>;
type Dollars = Vec<(String, u64)>;

/// One fork whose parent was found.
pub struct Fork {
    fork: usize,
    parent: usize,
    /// Where the parent was forked: how many of its main log's messages came
    /// before, and the time of its summary there. `None` without a summary.
    point: Option<(usize, Option<Timestamp>)>,
    /// The messages copied into the fork's log.
    copied: HashSet<String>,
    /// The `share` numbers of everything it inherited.
    shares: Vec<u64>,
}

/// Each main session's helpers.
fn helpers(sessions: &[Session]) -> HashMap<String, Vec<usize>> {
    let mut out: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, s) in sessions.iter().enumerate() {
        if let Some(parent) = s.parent.as_ref().filter(|_| s.tool == Tool::Claude) {
            out.entry(parent.clone()).or_default().push(i);
        }
    }
    out
}

/// Whether `from` descends from `wanted`, going by the links.
fn descends(
    sessions: &[Session],
    mains: &HashMap<String, usize>,
    from: usize,
    wanted: usize,
) -> bool {
    let mut queue = vec![from];
    let mut seen = HashSet::from([from]);
    while let Some(i) = queue.pop() {
        for up in sessions[i].fork_links.iter().filter_map(|id| mains.get(id)) {
            if *up == wanted {
                return true;
            }
            if seen.insert(*up) {
                queue.push(*up);
            }
        }
    }
    false
}

/// The direct parent: of the linked sessions that are there, the one that no
/// other of them descends from.
fn direct_parent(
    sessions: &[Session],
    mains: &HashMap<String, usize>,
    fork: usize,
) -> Option<usize> {
    let found: Vec<usize> = sessions[fork]
        .fork_links
        .iter()
        .filter_map(|id| mains.get(id).copied())
        .filter(|&p| p != fork)
        .collect();
    let newest = found.iter().copied().find(|&p| {
        !found
            .iter()
            .any(|&other| other != p && descends(sessions, mains, other, p))
    });
    newest.or(found.first().copied())
}

/// The parent's last message that the fork copied: the one the fork's first new
/// entry continues from, else the last it shares.
fn branch_point<'a>(fork: &'a Session, parent: &Session) -> Option<&'a str> {
    let theirs: HashSet<&str> = parent
        .trails
        .iter()
        .flatten()
        .filter_map(|e| e.uuid.as_deref())
        .collect();
    let trail = fork.trails.iter().max_by_key(|t| t.len())?;
    let new = trail.iter().find_map(|e| {
        let own = !theirs.contains(e.uuid.as_deref()?);
        e.parent.as_deref().filter(|p| own && theirs.contains(p))
    });
    new.or_else(|| {
        let mut shared = trail.iter().rev().filter_map(|e| e.uuid.as_deref());
        shared.find(|u| theirs.contains(u))
    })
}

/// The summaries written after `branch` and before the parent went on.
fn summaries_at<'a>(parent: &'a Session, branch: &'a str) -> impl Iterator<Item = &'a Totals> {
    parent.trails.iter().flat_map(move |trail| {
        let at = trail.iter().position(|e| e.uuid.as_deref() == Some(branch));
        let after = at.map_or(&trail[..0], |at| &trail[at + 1..]);
        after
            .iter()
            .take_while(|e| !e.turn)
            .filter_map(|e| e.summary.as_ref())
    })
}

/// The parent's snapshot that `fork` carries on from, and whether another one
/// could be it just as well.
fn base_of<'a>(
    fork: &Session,
    parent: &'a Session,
    is_copy: impl Fn(&Event) -> bool,
) -> Option<(&'a Snapshot, bool)> {
    let branch = branch_point(fork, parent)?;
    // The same totals may be on a summary that was not adopted.
    let mut fits: Vec<&Snapshot> = Vec::new();
    for wanted in summaries_at(parent, branch) {
        let Some(snapshot) = parent.snapshots.iter().find(|s| s.raw == *wanted) else {
            continue;
        };
        let carried = fork.snapshots.iter().all(|s| covers(&s.raw, &snapshot.raw));
        if carried && fits.iter().all(|f| f.raw != snapshot.raw) {
            fits.push(snapshot);
        }
    }
    // Better still if it leaves room for what the fork itself logged.
    let room = |base: &Snapshot| {
        fork.snapshots.iter().all(|s| {
            let mut left = s.raw.clone();
            less(&mut left, &base.raw);
            let before = &fork.events[..s.after.min(fork.events.len())];
            covers(&left, &summed(before.iter().filter(|e| !is_copy(e))))
        })
    };
    if fits.iter().any(|f| room(f)) {
        fits.retain(|f| room(f));
    }
    let size = |s: &&Snapshot| {
        let all = s.raw.iter().flat_map(|(_, b)| b.iter());
        all.fold(0u64, |n, &b| n.saturating_add(b))
    };
    let several = fits.len() > 1;
    fits.into_iter().max_by_key(size).map(|s| (s, several))
}

/// Whether `totals` has at least all of `base`.
fn covers(totals: &Totals, base: &Totals) -> bool {
    base.iter().all(|(model, b)| {
        let have = totals.iter().find(|(m, _)| m == model);
        let have = have.map_or(Counts::default(), |(_, t)| *t);
        b.iter().zip(have).all(|(&b, have)| b <= have)
    })
}

fn less(totals: &mut Totals, base: &Totals) {
    for (model, sum) in totals.iter_mut() {
        if let Some((_, b)) = base.iter().find(|(m, _)| m == model) {
            for (a, b) in sum.iter_mut().zip(b) {
                *a = a.saturating_sub(*b);
            }
        }
    }
    totals.retain(|(_, t)| *t != Counts::default());
}

/// Take the base's cost off too. For a model the base gives no cost for, the
/// fork's own figure cannot be told apart, so it is dropped.
fn less_usd(usd: &mut Dollars, base: &Dollars, off: &Totals) {
    usd.retain_mut(|(model, sum)| match base.iter().find(|(m, _)| m == model) {
        Some((_, b)) => {
            *sum = sum.saturating_sub(*b);
            true
        }
        None => !off.iter().any(|(m, _)| m == model),
    });
}

/// The table's price of `events`, per model: the base when no summary is there.
fn listed<'a>(events: impl Iterator<Item = &'a Event>) -> Dollars {
    let mut out: Dollars = Vec::new();
    for e in events {
        let model = base_model(e.model.as_deref().unwrap_or_default());
        let Some(price) = cost::event_price(prices::active(), e) else {
            continue;
        };
        match out.iter_mut().find(|(m, _)| m == model) {
            Some((_, sum)) => *sum = sum.saturating_add(price),
            None => out.push((model.to_string(), price)),
        }
    }
    out
}

/// The messages of `events`, per model.
fn summed<'a>(events: impl Iterator<Item = &'a Event>) -> Totals {
    let mut out: Totals = Vec::new();
    for e in events {
        let model = base_model(e.model.as_deref().unwrap_or_default());
        let at = out.iter().position(|(m, _)| m == model);
        let at = at.unwrap_or_else(|| {
            out.push((model.to_string(), Counts::default()));
            out.len() - 1
        });
        for (a, b) in out[at].1.iter_mut().zip(counts(e)) {
            *a = a.saturating_add(b);
        }
    }
    out
}

/// A main session and its helpers.
fn family(sessions: &[Session], helpers: &HashMap<String, Vec<usize>>, main: usize) -> Vec<usize> {
    let others = helpers.get(&sessions[main].id).into_iter().flatten();
    std::iter::once(main).chain(others.copied()).collect()
}

/// Take what `fork` inherited off its messages and summaries, and the copied
/// messages off its helpers' too.
fn strip(
    sessions: &mut [Session],
    helpers: &HashMap<String, Vec<usize>>,
    fork: usize,
    parent: usize,
    keys: HashSet<String>,
) -> Fork {
    let is_copy = |e: &Event| e.key.as_ref().is_some_and(|k| keys.contains(k));
    let own = family(sessions, helpers, fork);
    let mut copied = HashSet::new();
    let copies: Vec<Event> = own
        .iter()
        .flat_map(|&i| &sessions[i].events)
        .filter(|e| is_copy(e) && e.key.as_ref().is_some_and(|k| copied.insert(k.clone())))
        .cloned()
        .collect();
    let base = base_of(&sessions[fork], &sessions[parent], is_copy)
        .map(|(s, several)| (s.after, s.at, s.raw.clone(), s.raw_usd.clone(), several));

    let parent_id = sessions[parent].id.clone();
    for &i in &own {
        sessions[i].fork_of = Some(parent_id.clone());
    }
    for &i in &own[1..] {
        if sessions[i].events.iter().any(is_copy) {
            sessions[i].events.retain(|e| !is_copy(e));
            sessions[i].tally();
        }
    }
    let child = &mut sessions[fork];
    child.copied_tokens = copies
        .iter()
        .fold(0, |n, e| n.saturating_add(e.tokens.total));
    let (point, off, off_usd) = match base {
        Some((after, at, raw, usd, several)) => {
            if several {
                child.fork_problem = Some(ForkProblem::AmbiguousSummary);
            }
            (Some((after, at)), raw, usd)
        }
        None => {
            // Only the copied messages can be told apart.
            if !child.snapshots.is_empty() {
                child.fork_problem = Some(ForkProblem::MissingSummary);
            }
            (None, summed(copies.iter()), listed(copies.iter()))
        }
    };
    let mut kept = vec![0];
    for e in &child.events {
        kept.push(kept[kept.len() - 1] + usize::from(!is_copy(e)));
    }
    for snapshot in &mut child.snapshots {
        snapshot.after = kept[snapshot.after];
        less(&mut snapshot.models, &off);
        less_usd(&mut snapshot.usd, &off_usd, &off);
    }
    child.events.retain(|e| !is_copy(e));
    child.tally();
    // Inherited usage counts as recorded: such a fork is not an empty session.
    child.recorded |= !off.is_empty();
    Fork {
        fork,
        parent,
        point,
        copied,
        shares: Vec::new(),
    }
}

/// Take every fork's inherited usage off it, parents before their forks. Call
/// with account copies merged and before `summary::reconcile`.
pub fn prepare(sessions: &mut [Session]) -> Vec<Fork> {
    if sessions.iter().any(|s| !s.fork_links.is_empty()) {
        complete_copies(sessions);
    }
    let mains: HashMap<String, usize> = sessions
        .iter()
        .enumerate()
        .filter(|(_, s)| s.tool == Tool::Claude && !s.subagent)
        .map(|(i, s)| (s.id.clone(), i))
        .collect();
    let helpers = helpers(sessions);
    let mut order: Vec<usize> = mains.values().copied().collect();
    order.sort_by(|&a, &b| sessions[a].id.cmp(&sessions[b].id));

    let mut done: Vec<Fork> = Vec::new();
    let mut seen = HashSet::new();
    for start in order {
        // The chain from `start` up to the first ancestor already handled.
        let mut chain = Vec::new();
        let mut at = start;
        while seen.insert(at) && !sessions[at].fork_links.is_empty() {
            match direct_parent(sessions, &mains, at) {
                Some(parent) => {
                    chain.push((at, parent));
                    at = parent;
                }
                None => {
                    sessions[at].fork_problem = Some(ForkProblem::MissingParent);
                    break;
                }
            }
        }
        for (fork, parent) in chain.into_iter().rev() {
            let mut keys: HashSet<String> = family(sessions, &helpers, parent)
                .into_iter()
                .flat_map(|i| &sessions[i].events)
                .filter_map(|e| e.key.clone())
                .collect();
            // And what the parent had itself inherited.
            if let Some(above) = done.iter().find(|f| f.fork == parent) {
                keys.extend(above.copied.iter().cloned());
            }
            done.push(strip(sessions, &helpers, fork, parent, keys));
        }
    }
    done
}

/// Give every copy of a reply the most complete one's tokens: one log may have
/// been cut off mid-reply, and the whole copy may be one that is taken off.
fn complete_copies(sessions: &mut [Session]) {
    let mut best: HashMap<String, (Tokens, Detail)> = HashMap::new();
    let claude = |s: &&mut Session| s.tool == Tool::Claude;
    for s in sessions.iter_mut().filter(claude) {
        for e in &s.events {
            if let Some(key) = &e.key {
                let kept = best
                    .entry(key.clone())
                    .or_insert_with(|| (e.tokens, e.detail.clone()));
                if e.tokens.output > kept.0.output {
                    *kept = (e.tokens, e.detail.clone());
                }
            }
        }
    }
    for s in sessions.iter_mut().filter(claude) {
        let mut changed = false;
        for e in &mut s.events {
            let found = e.key.as_ref().and_then(|k| best.get(k));
            if let Some((tokens, detail)) = found.filter(|t| t.0.output > e.tokens.output) {
                e.tokens = *tokens;
                e.detail = detail.clone();
                changed = true;
            }
        }
        if changed {
            s.tally();
        }
    }
}

/// Forks whose parent is gone still hold the same copied messages. Each keeps
/// them in its own figure, and totals count them once. `remap` follows a share
/// number that the copy kept here does not carry.
fn share_orphans(sessions: &mut [Session], forks: &mut Vec<Fork>, next: &mut u64) {
    let helpers = helpers(sessions);
    let mut orphans: Vec<usize> = (0..sessions.len())
        .filter(|&i| sessions[i].fork_problem == Some(ForkProblem::MissingParent))
        .collect();
    orphans.sort_by_key(|&i| (sessions[i].start, sessions[i].end, sessions[i].id.clone()));

    // Where each message stays, and under which fork.
    let mut owner: HashMap<String, (usize, usize, usize)> = HashMap::new();
    let mut remap: HashMap<u64, u64> = HashMap::new();
    for fork in orphans {
        let mut shares = Vec::new();
        for i in family(sessions, &helpers, fork) {
            let mut gone = HashSet::new();
            for j in 0..sessions[i].events.len() {
                let Some(key) = sessions[i].events[j].key.clone() else {
                    continue;
                };
                let &mut (kept_by, oi, oj) = owner.entry(key).or_insert((fork, i, j));
                if kept_by == fork {
                    continue;
                }
                let theirs = sessions[i].events[j].share;
                let id = *sessions[oi].events[oj].share.get_or_insert_with(|| {
                    theirs.unwrap_or_else(|| {
                        *next += 1;
                        *next
                    })
                });
                if let Some(old) = theirs.filter(|&old| old != id) {
                    remap.insert(old, id);
                }
                shares.push(id);
                gone.insert(j);
            }
            if gone.is_empty() {
                continue;
            }
            let mut j = 0;
            sessions[i].events.retain(|_| {
                j += 1;
                !gone.contains(&(j - 1))
            });
            sessions[i].tally();
        }
        if !shares.is_empty() {
            forks.push(Fork {
                fork,
                parent: fork,
                point: None,
                copied: HashSet::new(),
                shares,
            });
        }
    }
    for share in forks.iter_mut().flat_map(|f| &mut f.shares) {
        *share = remap.get(share).copied().unwrap_or(*share);
    }
}

/// Number the usage each fork inherited. Call after `summary::reconcile` and
/// before `dedupe`.
pub fn tag(sessions: &mut [Session], forks: &mut Vec<Fork>) {
    let helpers = helpers(sessions);
    let mut next = 0;
    for n in 0..forks.len() {
        let (done, rest) = forks.split_at_mut(n);
        let fork = &mut rest[0];
        let above = done.iter().find(|f| f.fork == fork.parent);
        let mut shares = Vec::new();
        let mut share = |e: &mut Event, shares: &mut Vec<u64>| {
            shares.push(*e.share.get_or_insert_with(|| {
                next += 1;
                next
            }));
        };
        let family = family(sessions, &helpers, fork.parent);
        match fork.point {
            // What the parent's summary there covers.
            Some((after, until)) => {
                shares.extend(above.iter().flat_map(|f| &f.shares));
                let within = |e: &Event| until.is_none_or(|u| e.at.is_none_or(|at| at <= u));
                for &i in &family {
                    let main = i == fork.parent;
                    for (j, e) in sessions[i].events.iter_mut().enumerate() {
                        let covered = if main && !e.from_summary {
                            j < after
                        } else {
                            within(e)
                        };
                        if covered {
                            share(e, &mut shares);
                        }
                    }
                }
            }
            // Just the copied messages.
            None => {
                let mut wanted: HashSet<&str> = fork.copied.iter().map(String::as_str).collect();
                for &i in &family {
                    for e in &mut sessions[i].events {
                        if e.key.as_deref().is_some_and(|k| wanted.remove(k)) {
                            share(e, &mut shares);
                        }
                    }
                }
                // The rest the parent had inherited itself.
                if let Some(above) = above {
                    let theirs: HashSet<u64> = above.shares.iter().copied().collect();
                    for e in sessions.iter().flat_map(|s| &s.events) {
                        if let (Some(id), Some(key)) = (e.share, e.key.as_deref()) {
                            if theirs.contains(&id) && wanted.remove(key) {
                                shares.push(id);
                            }
                        }
                    }
                }
            }
        }
        fork.shares = shares;
    }
    share_orphans(sessions, forks, &mut next);
}

/// Give each fork its copy of what it inherited. Call after `dedupe`.
pub fn inherit(sessions: &mut [Session], forks: &[Fork]) {
    let shared: HashMap<u64, Event> = sessions
        .iter()
        .flat_map(|s| &s.events)
        .filter_map(|e| Some((e.share?, e.clone())))
        .collect();
    for fork in forks {
        let session = &mut sessions[fork.fork];
        // The fork's own state decides whether its figure is a minimum.
        let estimated = session.no_summary;
        session.inherited = fork
            .shares
            .iter()
            .filter_map(|id| shared.get(id))
            .map(|e| {
                let mut e = e.clone();
                e.tokens.estimated = estimated;
                e
            })
            .collect();
        for at in session
            .inherited
            .iter()
            .filter_map(|e| e.at)
            .collect::<Vec<_>>()
        {
            session.saw(Some(at));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::report::{self, Range, Report};
    use super::super::testing::TempDir;
    use super::super::{claude, finish};
    use super::*;
    use serde_json::{json, Value};

    fn at(minute: u32) -> String {
        format!("2026-12-29T10:{minute:02}:00.000Z")
    }

    /// A user's prompt continuing from `parent`.
    fn ask(uuid: &str, parent: &str, minute: u32) -> Value {
        json!({"type": "user", "uuid": uuid, "parentUuid": parent, "cwd": "/p",
            "timestamp": at(minute), "message": {"content": "go on"}})
    }

    /// A reply with `output` tokens. Its message id is its uuid.
    fn answer(uuid: &str, parent: &str, minute: u32, output: u64) -> Value {
        json!({"type": "assistant", "uuid": uuid, "parentUuid": parent, "cwd": "/p",
            "timestamp": at(minute), "requestId": uuid,
            "message": {"id": uuid, "model": "m", "usage": {"output_tokens": output}}})
    }

    fn summary(sid: &str, output: u64) -> Value {
        json!({"type": "cost-state", "sessionId": sid,
            "modelUsage": {"m": {"outputTokens": output}}})
    }

    fn forked(sid: &str, parent: &str, via: &str) -> Value {
        json!({"type": "derived-from", "v": 1, "sessionId": sid,
            "sessions": [{"type": "claude_code_session", "id": parent, "via": via}]})
    }

    fn write(dir: &TempDir, id: &str, lines: &[Value]) {
        dir.lines(&format!("projects/-p/{id}.jsonl"), lines);
    }

    /// The turn the forks copy: 10, plus a helper's 20 and 5 that only the
    /// summary has, 35 in all.
    fn first_turn() -> Vec<Value> {
        vec![ask("u1", "", 1), answer("a1", "u1", 3, 10)]
    }

    /// The parent `a`, with its helper, gone on after its forks were taken.
    fn original(dir: &TempDir) {
        let mut lines = first_turn();
        lines.push(summary("a", 35));
        lines.extend([ask("u2", "a1", 20), answer("a2", "u2", 21, 7)]);
        lines.push(summary("a", 42));
        write(dir, "a", &lines);
        dir.lines(
            "projects/-p/a/subagents/agent-h.jsonl",
            &[answer("h1", "", 2, 20)],
        );
    }

    /// A fork of `a` at its first summary with one turn of its own; `extra` is
    /// what only its summary has of that turn.
    fn fork(dir: &TempDir, id: &str, extra: i64) {
        let mut lines = vec![forked(id, "a", "fork")];
        lines.extend(first_turn());
        lines.extend([ask("u3", "a1", 30), answer(id, "u3", 31, 2)]);
        lines.push(summary(id, (35 + 2 + extra) as u64));
        write(dir, id, &lines);
    }

    fn range(since: u32) -> Range {
        Range {
            folder: "/p".to_string(),
            since: at(since).parse().unwrap(),
            until: at(59).parse().unwrap(),
        }
    }

    fn sessions(dir: &TempDir) -> Vec<Session> {
        let mut all = claude::sessions(dir.path(), false);
        finish(&mut all);
        all
    }

    /// The report of the sessions in the families `ids`, or of all.
    fn report_of(dir: &TempDir, since: u32, ids: &[&str]) -> Report {
        report::build_where(sessions(dir), &range(since), Vec::new(), None, |s| {
            ids.is_empty() || ids.iter().any(|id| s.id.split('/').next() == Some(id))
        })
    }

    fn total(dir: &TempDir, ids: &[&str]) -> u64 {
        report_of(dir, 0, ids).total.output
    }

    /// A session's own figure in the report of everything.
    fn row(dir: &TempDir, id: &str) -> u64 {
        let report = report_of(dir, 0, &[]);
        let found = report.matched.iter().find(|s| s.id == id).unwrap();
        found.full_totals().output
    }

    fn warnings(dir: &TempDir) -> Vec<String> {
        let report = report_of(dir, 0, &[]);
        report.warnings.into_iter().map(|w| w.text).collect()
    }

    #[test]
    fn a_fork_is_exact_alone_and_counted_once_with_its_parent() {
        let dir = TempDir::new("fork-basic");
        original(&dir);
        fork(&dir, "b", 0);
        assert_eq!(total(&dir, &["a"]), 42);
        assert_eq!(total(&dir, &["b"]), 37);
        assert_eq!(total(&dir, &[]), 44);
        assert_eq!(row(&dir, "b"), 37);
        assert!(warnings(&dir).is_empty(), "{:?}", warnings(&dir));

        // After the branch, the fork did only its own turn.
        assert_eq!(report_of(&dir, 25, &[]).total.output, 2);
        assert_eq!(report_of(&dir, 25, &["b"]).total.output, 2);
        let days = report::by_day(&report_of(&dir, 0, &[]).matched, &range(0));
        assert_eq!(days[0].tokens.output, 44);

        let report = report_of(&dir, 0, &[]);
        let text = report::render(&report, &range(0), true);
        assert!(text.contains("Forks: 35 inherited tokens"), "{text}");
        assert!(!text.contains('*'), "{text}");
        let full = serde_json::to_value(report::to_json(&report, &range(0))).unwrap();
        let list = full["sessionList"].as_array().unwrap();
        let entry = list.iter().find(|s| s["id"] == "b").unwrap();
        assert_eq!(entry["output"], 37);
        assert_eq!(entry["countedElsewhere"]["output"], 35);
    }

    /// Claude Code's running cost, with figures seen in a real parent and fork:
    /// what the fork inherited is in the dollars once, like the tokens.
    #[test]
    fn a_forks_inherited_cost_counts_once() {
        let dir = TempDir::new("fork-dollars");
        let priced = |sid: &str, output: u64, usd: f64| {
            json!({"type": "cost-state", "sessionId": sid,
                "modelUsage": {"claude-opus-5-6": {"outputTokens": output, "costUSD": usd}}})
        };
        let reply = |uuid: &str, parent: &str, minute: u32, output: u64| {
            let mut line = answer(uuid, parent, minute, output);
            line["message"]["model"] = json!("claude-opus-5-6");
            line
        };
        let first = || vec![ask("u1", "", 1), reply("a1", "u1", 3, 10)];
        let mut parent = first();
        parent.push(priced("a", 10, 1.864149535));
        parent.extend([ask("u2", "a1", 20), reply("a2", "u2", 21, 7)]);
        parent.push(priced("a", 17, 1.872551835));
        write(&dir, "a", &parent);
        let mut lines = vec![forked("b", "a", "fork")];
        lines.extend(first());
        lines.extend([ask("u3", "a1", 30), reply("b1", "u3", 31, 2)]);
        lines.push(priced("b", 12, 2.027487885));
        write(&dir, "b", &lines);

        let cost = |ids: &[&str]| {
            let report = report_of(&dir, 0, ids);
            crate::sessions::cost::Costs::of(&report.matched).total()
        };
        assert_eq!(cost(&["a"]).total(), 18_725_518_350);
        assert_eq!(cost(&["b"]).total(), 20_274_878_850);
        assert_eq!(cost(&[]).total(), 20_358_901_850);
        // The cross-check covers the same usage: 19 output tokens at $20 a million.
        assert_eq!(cost(&[]).checked_vendor, 20_358_901_850);
        assert_eq!(cost(&[]).checked_table, 19 * 200_000);
    }

    #[test]
    fn a_resumed_parent_gives_the_summary_at_the_fork_point() {
        let dir = TempDir::new("fork-resumed");
        original(&dir);
        fork(&dir, "b", 0);
        // The parent's later summary, 42, is more than the fork's 37.
        assert_eq!(total(&dir, &[]), 42 + 37 - 35);
        assert!(warnings(&dir).is_empty());
    }

    #[test]
    fn hidden_calls_in_the_forks_own_turn_are_counted() {
        let dir = TempDir::new("fork-hidden");
        original(&dir);
        fork(&dir, "b", 100);
        assert_eq!(total(&dir, &["b"]), 137);
        assert_eq!(total(&dir, &[]), 144);
        assert_eq!(report_of(&dir, 25, &[]).total.output, 102);
    }

    #[test]
    fn a_fork_of_a_fork_and_its_siblings_each_lose_their_base_once() {
        let dir = TempDir::new("fork-chain");
        original(&dir);
        fork(&dir, "b", 0);
        // `c` is forked from `b`: 37 inherited, 3 of its own.
        let mut lines = vec![forked("c", "b", "fork")];
        lines.extend(first_turn());
        lines.extend([ask("u3", "a1", 30), answer("b", "u3", 31, 2)]);
        lines.extend([ask("u4", "b", 40), answer("c", "u4", 41, 3)]);
        lines.push(summary("c", 40));
        write(&dir, "c", &lines);
        assert_eq!(total(&dir, &["a"]), 42);
        assert_eq!(total(&dir, &["b"]), 37);
        assert_eq!(total(&dir, &["c"]), 40);
        assert_eq!(total(&dir, &[]), 42 + 2 + 3);
        assert_eq!(total(&dir, &["a", "c"]), 42 + 5);
        assert_eq!(total(&dir, &["b", "c"]), 40);
        // A sibling of `b`.
        fork(&dir, "d", 0);
        assert_eq!(total(&dir, &[]), 42 + 2 + 3 + 2);
        assert_eq!(total(&dir, &["b", "d"]), 39);
        assert!(warnings(&dir).is_empty(), "{:?}", warnings(&dir));
    }

    #[test]
    fn a_fork_without_its_parent_keeps_its_full_count_and_says_so() {
        let dir = TempDir::new("fork-orphan");
        fork(&dir, "b", 0);
        assert_eq!(total(&dir, &[]), 37);
        let found = warnings(&dir);
        assert_eq!(found.len(), 1);
        assert!(found[0].contains("was not found"), "{found:?}");
    }

    #[test]
    fn compaction_is_not_a_fork() {
        let dir = TempDir::new("fork-compact");
        original(&dir);
        let lines = [
            forked("b", "a", "compact"),
            ask("u9", "", 30),
            answer("b", "u9", 31, 2),
            summary("b", 2),
        ];
        write(&dir, "b", &lines);
        assert!(sessions(&dir).iter().all(|s| s.fork_links.is_empty()));
        assert_eq!(total(&dir, &[]), 44);
        assert!(warnings(&dir).is_empty());
    }

    #[test]
    fn without_a_summary_at_the_fork_point_only_copies_are_taken_off() {
        // The parent's only summary is from after a second turn.
        let dir = TempDir::new("fork-no-point");
        let mut lines = first_turn();
        lines.extend([ask("u2", "a1", 20), answer("a2", "u2", 21, 7)]);
        lines.push(summary("a", 42));
        write(&dir, "a", &lines);
        fork(&dir, "b", 0);
        let found = warnings(&dir);
        assert!(found[0].contains("no parent summary matches"), "{found:?}");
        // The copied message counts once; the fork's summary adds the rest.
        assert_eq!(total(&dir, &[]), 42 + 2 + 25);
        assert_eq!(row(&dir, "b"), 37);
    }

    #[test]
    fn a_turn_without_a_uuid_ends_the_search_for_the_base() {
        let dir = TempDir::new("fork-no-uuid");
        let mut later = answer("a2", "a1", 21, 7);
        later.as_object_mut().unwrap().remove("uuid");
        let mut lines = first_turn();
        lines.extend([later, summary("a", 17)]);
        write(&dir, "a", &lines);
        fork(&dir, "b", 20 - 37);
        let found = warnings(&dir);
        assert!(found[0].contains("no parent summary matches"), "{found:?}");
        // Taking the later 17 off would give 20 without a word.
        assert_eq!(row(&dir, "b"), 20);
        assert_eq!(total(&dir, &[]), 17 + 10);
    }

    #[test]
    fn copies_in_a_forks_helper_do_not_hide_its_usage() {
        let dir = TempDir::new("fork-helper-copy");
        let mut lines = first_turn();
        lines.push(summary("a", 10));
        write(&dir, "a", &lines);
        // 2 of its own, 1 by its helper and 3 that only the summary has.
        fork(&dir, "b", 16 - 37);
        dir.lines(
            "projects/-p/b/subagents/agent-x.jsonl",
            &[answer("a1", "u1", 3, 10), answer("x1", "a1", 30, 1)],
        );
        assert_eq!(total(&dir, &[]), 16);
        assert_eq!(total(&dir, &["b"]), 16);
        assert_eq!(total(&dir, &["a"]), 10);
    }

    #[test]
    fn sibling_forks_without_their_parent_each_keep_what_they_share() {
        let dir = TempDir::new("fork-orphans");
        // 10 copied and 2 of its own, all of it in the summary.
        for id in ["b", "d"] {
            fork(&dir, id, 12 - 37);
        }
        assert_eq!(total(&dir, &["b"]), 12);
        assert_eq!(total(&dir, &["d"]), 12);
        assert_eq!((row(&dir, "b"), row(&dir, "d")), (12, 12));
        assert_eq!(total(&dir, &[]), 14);
    }

    #[test]
    fn several_summaries_at_the_branch_point_give_the_latest_that_fits() {
        let parent = |dir: &TempDir| {
            // Written at different times, as their run lengths tell.
            let timed = |output, minute: u32| {
                let start: Timestamp = at(0).parse().unwrap();
                let mut line = summary("a", output);
                line["startTime"] = json!(start.as_millisecond());
                line["totalDuration"] = json!(minute * 60_000);
                line
            };
            let mut lines = first_turn();
            lines.extend([timed(10, 4), timed(35, 9)]);
            write(dir, "a", &lines);
        };
        let dir = TempDir::new("fork-two-summaries");
        parent(&dir);
        fork(&dir, "b", 0);
        assert_eq!(total(&dir, &[]), 37);
        let found = warnings(&dir);
        assert!(found[0].contains("several parent summaries"), "{found:?}");

        // Only the first leaves room in the fork's 12 for what it logged.
        let dir = TempDir::new("fork-one-summary-fits");
        parent(&dir);
        fork(&dir, "b", 12 - 37);
        assert_eq!(total(&dir, &[]), 37);
        assert_eq!(row(&dir, "b"), 12);
        assert!(warnings(&dir).is_empty(), "{:?}", warnings(&dir));
    }

    #[test]
    fn the_most_complete_copy_of_a_reply_is_kept() {
        let dir = TempDir::new("fork-cut-reply");
        write(&dir, "a", &[ask("u1", "", 1), answer("a1", "u1", 3, 5)]);
        fork(&dir, "b", 12 - 37);
        assert_eq!(total(&dir, &[]), 12);
        assert_eq!(total(&dir, &["b"]), 12);
    }

    /// The fork's work is after the cutoff, so all it shows is inherited.
    #[test]
    fn a_marked_row_has_its_footnote_beside_an_exact_total() {
        let dir = TempDir::new("fork-marked-row");
        original(&dir);
        let mut lines = vec![forked("b", "a", "fork")];
        lines.extend(first_turn());
        lines.extend([ask("u3", "a1", 30), answer("b", "u3", 31, 2)]);
        write(&dir, "b", &lines);
        let range = Range {
            until: at(25).parse().unwrap(),
            ..range(0)
        };
        let report = report::build_where(sessions(&dir), &range, Vec::new(), None, |_| true);
        assert!(!report.total.estimated);
        let text = report::render(&report, &range, true);
        assert!(text.contains(report::UNFINISHED_NOTE), "{text}");
        let plain = report::render(&report, &range, false);
        assert!(!plain.contains('*'), "{plain}");
    }

    #[test]
    fn an_interrupted_fork_still_shows_what_it_inherited() {
        let dir = TempDir::new("fork-cut-off");
        original(&dir);
        let mut lines = vec![forked("b", "a", "fork")];
        lines.extend(first_turn());
        lines.extend([ask("u3", "a1", 30), answer("b", "u3", 31, 2)]);
        write(&dir, "b", &lines);
        let report = report_of(&dir, 0, &["b"]);
        assert_eq!(report.total.output, 37);
        assert!(report.total.estimated && report.warnings.is_empty());
        // The parent's figure stays exact.
        assert!(!report_of(&dir, 0, &["a"]).total.estimated);
        assert!(report_of(&dir, 0, &[]).total.estimated);
    }
}
