//! Count usage that was copied into several logs (forks, resumed sessions,
//! subagents) once.

use super::model::{Event, Session, Tokens};
use crate::accounts::Tool;
use std::collections::{HashMap, HashSet};

/// The sessions `start` descends from, nearest first.
fn ancestors(sessions: &[Session], ids: &HashMap<(Tool, &str), usize>, start: usize) -> Vec<usize> {
    let mut found = Vec::new();
    let mut queue = vec![start];
    let mut seen = HashSet::from([start]);
    while let Some(i) = queue.pop() {
        let s = &sessions[i];
        for id in [&s.parent, &s.forked_from].into_iter().flatten() {
            if let Some(&up) = ids.get(&(s.tool, id.as_str())) {
                if seen.insert(up) {
                    found.push(up);
                    queue.push(up);
                }
            }
        }
    }
    found
}

fn inherited(event: &Event, ancestor: &Session) -> bool {
    [&event.key, &event.signature]
        .into_iter()
        .flatten()
        .any(|id| ancestor.history.contains(id))
}

/// Remove every second copy of an event, then add the models up again. The
/// oldest session keeps it; a main session wins over a subagent.
pub fn dedupe(sessions: &mut [Session]) {
    let mut order: Vec<usize> = (0..sessions.len()).collect();
    order.sort_by(|&a, &b| {
        let (x, y) = (&sessions[a], &sessions[b]);
        (x.start, x.subagent, x.end, &x.id).cmp(&(y.start, y.subagent, y.end, &y.id))
    });

    // Decide first, while the sessions are only borrowed for reading.
    let mut dropped: Vec<HashSet<usize>> = vec![HashSet::new(); sessions.len()];
    let mut better = Vec::new();
    // A fork's inherited usage follows the copy that stays.
    let mut shares = Vec::new();
    // So do the cost figures, when the copy that stays has none.
    let mut costs = Vec::new();
    {
        let ids: HashMap<(Tool, &str), usize> = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| ((s.tool, s.id.as_str()), i))
            .collect();
        let mut owner: HashMap<(Tool, &str), (usize, usize)> = HashMap::new();
        for &i in &order {
            let session = &sessions[i];
            let up = ancestors(sessions, &ids, i);
            for (j, event) in session.events.iter().enumerate() {
                if up.iter().any(|&a| inherited(event, &sessions[a])) {
                    dropped[i].insert(j);
                    continue;
                }
                let Some(key) = event.key.as_deref() else {
                    continue;
                };
                match owner.get(&(session.tool, key)) {
                    Some(&(oi, oj)) => {
                        // One copy may have been cut off mid-reply.
                        if event.tokens.output > sessions[oi].events[oj].tokens.output {
                            better.push((oi, oj, event.tokens, event.detail.clone()));
                        }
                        let charge = (event.billed, event.billed_shared, event.charged);
                        costs.push((oi, oj, event.vendor, charge));
                        if let Some(share) = event.share {
                            shares.push((oi, oj, share));
                        }
                        dropped[i].insert(j);
                    }
                    None => {
                        owner.insert((session.tool, key), (i, j));
                    }
                }
            }
        }
    }
    for (i, j, share) in shares {
        sessions[i].events[j].share.get_or_insert(share);
    }
    for (i, j, vendor, (billed, shared, charged)) in costs {
        let kept = &mut sessions[i].events[j];
        kept.vendor = kept.vendor.or(vendor);
        if kept.billed.is_none() {
            kept.billed = billed;
            kept.billed_shared = shared;
        }
        kept.charged |= charged;
    }
    for (i, j, tokens, detail) in better {
        let kept = &mut sessions[i].events[j];
        if tokens.output > kept.tokens.output {
            kept.detail = detail;
            kept.tokens = Tokens {
                estimated: kept.tokens.estimated,
                ..tokens
            };
        }
    }
    for (session, drop) in sessions.iter_mut().zip(dropped) {
        if session.events.is_empty() {
            continue;
        }
        let mut index = 0;
        session.events.retain(|_| {
            index += 1;
            !drop.contains(&(index - 1))
        });
        session.tally();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(id: &str, hour: u8, events: &[(Option<&str>, u64)]) -> Session {
        let mut s = Session::new(Tool::Claude, id.to_string());
        s.saw(format!("2026-12-29T{hour:02}:00:00Z").parse().ok());
        for &(key, output) in events {
            s.push_event(Event {
                key: key.map(str::to_string),
                tokens: Tokens::new(10, output, 0),
                ..Event::default()
            });
        }
        s.tally();
        s
    }

    #[test]
    fn a_copy_counts_once_and_identical_requests_without_ids_both_count() {
        let mut all = [
            session("fork", 11, &[(Some("a"), 9), (Some("c"), 1)]),
            session("original", 10, &[(Some("a"), 5), (None, 1), (None, 1)]),
        ];
        dedupe(&mut all);
        assert_eq!(all[0].totals(), Tokens::new(10, 1, 0), "only its own work");
        // The original keeps the copied reply, at its most complete.
        assert_eq!(all[1].totals(), Tokens::new(30, 11, 0));
    }

    #[test]
    fn the_detail_follows_the_token_counts_that_are_kept() {
        let copy = |id: &str, hour, output, searches| {
            let mut s = session(id, hour, &[(Some("a"), output)]);
            s.events[0].detail.searches = searches;
            s
        };
        let mut all = [
            copy("a", 10, 5, 1),
            copy("b", 11, 9, 2),
            copy("c", 12, 7, 3),
        ];
        dedupe(&mut all);
        assert_eq!(all[0].events[0].tokens.output, 9);
        assert_eq!(all[0].events[0].detail.searches, 2);
    }

    #[test]
    fn signatures_only_match_within_a_lineage() {
        let make = |id: &str, hour, parent: Option<&str>| {
            let mut s = session(id, hour, &[]);
            s.parent = parent.map(str::to_string);
            s.history.insert("t:1".into());
            s.push_event(Event {
                signature: Some("t:1".into()),
                tokens: Tokens::new(1, 1, 0),
                ..Event::default()
            });
            s.tally();
            s
        };
        let mut all = [
            make("parent", 1, None),
            make("child", 2, Some("parent")),
            make("stranger", 3, None),
        ];
        dedupe(&mut all);
        let totals: Vec<u64> = all.iter().map(|s| s.totals().total).collect();
        assert_eq!(totals, [2, 0, 2]);
    }
}
