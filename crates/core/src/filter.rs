//! Filtered search: one line of text → a perspective filter (query.rs rules), so search
//! results and saved perspectives work the same way.
//!
//!   "due this week #Phone not flagged call"
//!
//! - `#tag`, `@project` or `@folder` (longest existing name; `-#tag` / `not @x` to exclude)
//! - `flagged` or `!`, `not flagged` / `unflagged`
//! - `available`, `remaining`, `completed`, `dropped`, `deferred`, `blocked`, `everything`
//! - dates: `due` / `defer` / `planned` / `completed` / `added` / `modified` followed by `today`,
//!   `tomorrow`, `this week`, `next week`, `last week`, `this month`, `within 3 days`,
//!   `last 7 days`, `before fri`, `after dec 1`, `by fri`, a date ("due fri"), or `none`;
//!   also `overdue`, `soon`, `no due`, `no defer`, `no estimate`, `no tags`
//! - estimates: `<30m`, `>1h`, `under 30m`, `over 2h`
//! - `inbox`, `projects`, `groups`, `repeating`, `has note`
//! - anything else is searched as text (names and notes).

use crate::ops::{e, s, R};
use crate::quick::{longest, norm, parse_date, tokens, utf16};
use rusqlite::Connection;
use serde_json::{json, Value};

const FIELDS: &[(&str, &str)] = &[
    ("due", "due"),
    ("defer", "defer"),
    ("deferred", "defer"),
    ("planned", "planned"),
    ("plan", "planned"),
    ("completed", "completed"),
    ("done", "completed"),
    ("dropped", "dropped"),
    ("added", "added"),
    ("created", "added"),
    ("modified", "modified"),
    ("changed", "modified"),
    ("edited", "modified"),
];

fn field_label(f: &str) -> &'static str {
    match f {
        "due" => "Due",
        "defer" => "Defer",
        "planned" => "Planned",
        "completed" => "Completed",
        "dropped" => "Dropped",
        "added" => "Added",
        _ => "Modified",
    }
}

fn num(s: &str) -> Option<i64> {
    s.parse().ok().filter(|n: &i64| (1..=3650).contains(n))
}

/// A date expression at `toks[j..]`: (rule fields, label, tokens used).
fn date_expr(low: &[String], j: usize, field: &str, now: i64, soon: i64) -> Option<(Value, String, usize)> {
    let w = |k: usize| low.get(j + k).map(|s| s.as_str()).unwrap_or("");
    let rule = |op: &str| json!({ "date": field, "op": op });
    let two = format!("{} {}", w(0), w(1));
    match two.as_str() {
        "this week" => return Some((rule("thisweek"), "this week".into(), 2)),
        "next week" => return Some((rule("nextweek"), "next week".into(), 2)),
        "last week" => return Some((rule("lastweek"), "last week".into(), 2)),
        "this month" => return Some((rule("thismonth"), "this month".into(), 2)),
        _ => {}
    }
    match w(0) {
        "today" => return Some((rule("today"), "today".into(), 1)),
        "tomorrow" | "tmrw" => return Some((rule("tomorrow"), "tomorrow".into(), 1)),
        "overdue" | "past" if field == "due" || w(0) == "past" && num(w(1)).is_none() => return Some((rule("overdue"), "overdue".into(), 1)),
        "soon" => return Some((json!({ "date": field, "op": "next", "days": soon }), "soon".into(), 1)),
        "none" | "never" => return Some((rule("none"), "none".into(), 1)),
        "within" | "in" | "next" => {
            if let Some(n) = num(w(1)) {
                let used = if matches!(w(2), "day" | "days" | "d") { 3 } else { 2 };
                return Some((json!({ "date": field, "op": "next", "days": n }), format!("within {n} days"), used));
            }
        }
        "last" | "past" => {
            if let Some(n) = num(w(1)) {
                let used = if matches!(w(2), "day" | "days" | "d") { 3 } else { 2 };
                return Some((json!({ "date": field, "op": "last", "days": n }), format!("last {n} days"), used));
            }
        }
        _ => {}
    }
    // before / after / by / since / on + a date, or a date by itself (that day).
    let (op, skip) = match w(0) {
        "before" => ("before", 1),
        "by" => ("by", 1),
        "after" | "since" => ("after", 1),
        "on" => ("day", 1),
        _ => ("day", 0),
    };
    for k in (1..=3).rev() {
        if j + skip + k > low.len() {
            continue;
        }
        let phrase = low[j + skip..j + skip + k].join(" ");
        // Don't read ordinary words as dates ("due call" isn't a date).
        let Some(at) = parse_date(&phrase, now, (0, 0), None) else { continue };
        let day = crate::query::day_start(at);
        let label = crate::util::fmt_day_short(at);
        return Some(match op {
            "before" => (json!({ "date": field, "op": "before", "at": day }), format!("before {label}"), skip + k),
            "by" => (json!({ "date": field, "op": "before", "at": day + 86_400_000 }), format!("by {label}"), skip + k),
            "after" => (json!({ "date": field, "op": "after", "at": day + 86_400_000 }), format!("after {label}"), skip + k),
            _ => (json!({ "date": field, "op": "day", "at": day }), label, skip + k),
        });
    }
    None
}

fn est_expr(t: &str, next: Option<&str>) -> Option<(Value, String, usize)> {
    let (op, rest, used) = match t {
        "under" | "below" | "less" => ("max", next?, 2),
        "over" | "above" | "more" => ("min", next?, 2),
        _ => {
            let t = t.strip_prefix('~').unwrap_or(t);
            if let Some(r) = t.strip_prefix("<=").or_else(|| t.strip_prefix('<')) {
                ("max", r, 1)
            } else if let Some(r) = t.strip_prefix(">=").or_else(|| t.strip_prefix('>')) {
                ("min", r, 1)
            } else {
                return None;
            }
        }
    };
    if !rest.chars().any(|c| c.is_alphabetic()) && used == 2 {
        return None; // "under 3" is ambiguous; "under 30m" isn't
    }
    let m = crate::taskpaper::parse_estimate(rest)?;
    let label = crate::util::fmt_minutes_short(m);
    Some(if op == "max" {
        (json!({ "est_max": m }), format!("≤ {label}"), used)
    } else {
        (json!({ "est_min": m }), format!("≥ {label}"), used)
    })
}

/// `search.parse {text}` → {spec, chips, text, spans, filters}.
pub fn parse(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    let text = s(a, "text").unwrap_or("");
    let soon = a.get("soonDays").and_then(|v| v.as_i64()).unwrap_or(2).clamp(1, 60);
    let load = |sql: &str| -> R<Vec<(String, String)>> {
        let mut st = conn.prepare_cached(sql).map_err(e)?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        Ok(v)
    };
    let tags = load("SELECT id, name FROM tag")?;
    let places = load("SELECT id, name FROM task WHERE is_project=1 UNION ALL SELECT id, name FROM folder")?;
    let toks = tokens(text);
    let low: Vec<String> = toks.iter().map(|t| norm(&t.text)).collect();
    let mut used = vec![false; toks.len()];
    let mut rules: Vec<Value> = Vec::new();
    let mut chips: Vec<Value> = Vec::new();
    let mut spans: Vec<Value> = Vec::new();
    let mut has_avail = false;
    let mut date_sort: Option<&str> = None;
    let mut i = 0;
    while i < toks.len() {
        let mut neg = false;
        let mut j = i;
        if matches!(low[j].as_str(), "not" | "without" | "except") && j + 1 < toks.len() {
            neg = true;
            j += 1;
        }
        let raw = toks[j].text.as_str();
        let (raw, dash) = match raw.strip_prefix('-') {
            Some(r) if r.starts_with('#') || r.starts_with('@') => (r, true),
            _ => (raw, false),
        };
        neg |= dash;
        let w = low[j].as_str();
        let next = low.get(j + 1).map(|s| s.as_str());
        let mut out: Option<(Value, String, &str, usize)> = None; // rule, label, kind, tokens used from j
        if (raw.starts_with('#') || raw.starts_with('@')) && raw.len() > 1 {
            let is_tag = raw.starts_with('#');
            let start = toks[j].start + if dash { 2 } else { 1 };
            let rest = &text[start..];
            match longest(rest, if is_tag { &tags } else { &places }) {
                Some((id, name)) => {
                    let end = start + name.len();
                    let n = toks[j..].iter().take_while(|t| t.start < end).count();
                    let rule = if is_tag { json!({ "tags": [id] }) } else { json!({ "in": [id] }) };
                    out = Some((rule, name.clone(), if is_tag { "tag" } else { "project" }, n));
                }
                None => {
                    chips.push(json!({ "label": format!("No {} “{}”", if is_tag { "tag" } else { "project or folder" }, &raw[1..]), "kind": "bad" }));
                    for u in used.iter_mut().take(j + 1).skip(i) {
                        *u = true;
                    }
                    i = j + 1;
                    continue;
                }
            }
        } else if w == "!" || w == "flagged" {
            out = Some((json!({ "flagged": true }), "Flagged".into(), "flag", 1));
        } else if w == "unflagged" {
            out = Some((json!({ "flagged": false }), "Not flagged".into(), "flag", 1));
        } else if let Some(av) = match w {
            "available" => Some("available"),
            "remaining" | "open" => Some("remaining"),
            "completed" | "done" if next.map_or(true, |n| date_expr(&low, j + 1, "completed", now, soon).is_none() || n == "and") => Some("completed"),
            "dropped" if date_expr(&low, j + 1, "dropped", now, soon).is_none() => Some("dropped"),
            "deferred" if date_expr(&low, j + 1, "defer", now, soon).is_none() => Some("deferred"),
            "blocked" => Some("blocked"),
            "everything" | "all" => Some("all"),
            _ => None,
        } {
            has_avail = true;
            let label = format!("{}{}", av[..1].to_uppercase(), &av[1..]).replace("All", "Everything");
            out = Some((json!({ "avail": av }), label, "avail", 1));
        } else if w == "overdue" {
            out = Some((json!({ "date": "due", "op": "overdue" }), "Overdue".into(), "due", 1));
            date_sort.get_or_insert("due");
        } else if w == "soon" {
            out = Some((json!({ "date": "due", "op": "next", "days": soon }), "Due soon".into(), "due", 1));
            date_sort.get_or_insert("due");
        } else if w == "inbox" {
            out = Some((json!({ "inbox": true }), "Inbox".into(), "project", 1));
        } else if matches!(w, "projects" | "project") {
            out = Some((json!({ "kind": "project" }), "Projects".into(), "avail", 1));
        } else if matches!(w, "groups") {
            out = Some((json!({ "kind": "group" }), "Action groups".into(), "avail", 1));
        } else if matches!(w, "repeating" | "repeats" | "recurring") {
            out = Some((json!({ "repeat": true }), "Repeating".into(), "avail", 1));
        } else if matches!(w, "untagged") {
            out = Some((json!({ "untagged": true }), "No tags".into(), "tag", 1));
        } else if (w == "has" || w == "with") && matches!(next, Some("note" | "notes")) {
            out = Some((json!({ "note": true }), "Has note".into(), "note", 2));
        } else if w == "no" && next.is_some() {
            let n = next.unwrap();
            if let Some((_, f)) = FIELDS.iter().find(|(k, _)| *k == n) {
                out = Some((json!({ "date": f, "op": "none" }), format!("No {}", field_label(f).to_lowercase()), if *f == "due" { "due" } else { "defer" }, 2));
            } else if matches!(n, "estimate" | "estimates" | "duration") {
                out = Some((json!({ "no_est": true }), "No estimate".into(), "est", 2));
            } else if matches!(n, "tags" | "tag") {
                out = Some((json!({ "untagged": true }), "No tags".into(), "tag", 2));
            } else if matches!(n, "note" | "notes") {
                out = Some((json!({ "none": [{ "note": true }] }), "No note".into(), "note", 2));
            }
        } else if let Some((_, f)) = FIELDS.iter().find(|(k, _)| *k == w) {
            if let Some((rule, label, n)) = date_expr(&low, j + 1, f, now, soon) {
                if matches!(*f, "completed" | "dropped") && !has_avail {
                    has_avail = true;
                    rules.push(json!({ "avail": if *f == "completed" { "completed" } else { "dropped" } }));
                }
                date_sort.get_or_insert(f);
                out = Some((rule, format!("{} {label}", field_label(f)), if *f == "due" { "due" } else { "defer" }, n + 1));
            }
        } else if let Some((rule, label, n)) = est_expr(w, next) {
            out = Some((rule, label, "est", n));
        }
        match out {
            Some((rule, label, kind, n)) => {
                let end = (j + n).min(toks.len());
                for u in used.iter_mut().take(end).skip(i) {
                    *u = true;
                }
                let label = if neg && !matches!(kind, "tag" | "project") { format!("Not {}", label[..1].to_lowercase() + &label[1..]) } else if neg { format!("Not {label}") } else { label };
                let rule = if neg { json!({ "none": [rule] }) } else { rule };
                rules.push(rule);
                chips.push(json!({ "label": label, "kind": kind }));
                spans.push(json!({ "s": utf16(text, toks[i].start), "e": utf16(text, toks[end - 1].end), "kind": kind }));
                i = end;
            }
            None => i += 1,
        }
    }
    let words: Vec<&str> = toks.iter().zip(&used).filter(|(_, u)| !**u).map(|(t, _)| t.text.as_str()).collect();
    let rest = words.join(" ");
    let filters = rules.len();
    if !rest.trim().is_empty() {
        rules.push(json!({ "text": rest }));
        if filters > 0 {
            chips.push(json!({ "label": format!("“{}”", rest.trim()), "kind": "text" }));
        }
    }
    let spec = json!({
        "filter": { "all": rules },
        "group": if date_sort.is_some() { "none" } else { "project" },
        "sort": date_sort.unwrap_or("manual"),
    });
    Ok(json!({ "spec": spec, "chips": chips, "text": rest, "filters": filters, "spans": spans }))
}
