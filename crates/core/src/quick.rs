//! Natural-language quick entry: one line of text → an action's fields.
//!
//!   "Call mom tomorrow 5pm #Family @Life !! ~15m // ask about the trip"
//!
//! - `#tag`: an existing tag (longest name that matches, spaces allowed), else a new one;
//!   `#"two words"` for a new tag with spaces.
//! - `@project`: an existing active project (longest name that matches).
//! - Dates: `due …`/`by …`, `defer …`/`start …`, `plan …` set that field; a bare date
//!   phrase ("tomorrow 5pm", "fri", "next week", "in 3 days", "dec 12", "+2d", "at 3pm") is
//!   the due date. Words that are also names or common words ("tom", "sat", "may", "sun")
//!   only count after a keyword.
//! - `!` or `!!` flags it; `~30m`, `~1h30m` is the estimate; ` // ` starts the note.
//!
//! Returns the cleaned name plus spans (UTF-16 offsets, for highlighting in the browser).

use crate::ops::{e, s, R};
use rusqlite::Connection;
use serde_json::{json, Value};

#[derive(Clone)]
pub(crate) struct Tok {
    pub text: String,
    pub start: usize, // byte offsets into the input
    pub end: usize,
}

pub(crate) fn tokens(s: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in s.char_indices() {
        if c.is_whitespace() {
            if let Some(st) = start.take() {
                out.push(Tok { text: s[st..i].to_string(), start: st, end: i });
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(st) = start {
        out.push(Tok { text: s[st..].to_string(), start: st, end: s.len() });
    }
    out
}

pub(crate) fn norm(t: &str) -> String {
    t.trim_matches(|c: char| matches!(c, ',' | ';' | '.' | '(' | ')')).to_lowercase()
}

const WEEKDAYS: &[&str] = &[
    "monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday", "mon", "tue", "tues", "wed", "thu", "thur", "thurs", "fri",
];
const MONTHS: &[&str] = &[
    "january", "february", "march", "april", "june", "july", "august", "september", "october", "november", "december", "jan", "feb", "mar",
    "apr", "jun", "jul", "aug", "sep", "sept", "oct", "nov", "dec",
];

fn is_time(t: &str) -> bool {
    let t = t.trim_end_matches(['a', 'p', 'm']);
    let digits = |x: &str| !x.is_empty() && x.len() <= 2 && x.bytes().all(|b| b.is_ascii_digit());
    match t.split_once(':') {
        Some((h, m)) => digits(h) && m.len() == 2 && m.bytes().all(|b| b.is_ascii_digit()),
        None => false,
    }
}
fn is_meridiem_time(t: &str) -> bool {
    (t.ends_with("am") || t.ends_with("pm")) && {
        let n = &t[..t.len() - 2];
        is_time(&format!("{n}:00")) || is_time(n)
    }
}

/// Could a bare (un-keyworded) date phrase start at token i?
fn bare_start(toks: &[String], i: usize) -> bool {
    let t = toks[i].as_str();
    let next = toks.get(i + 1).map(|s| s.as_str()).unwrap_or("");
    let num = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    matches!(t, "today" | "tonight" | "tomorrow" | "tmrw" | "tmr" | "noon" | "midnight")
        || ((t == "next" || t == "this") && (WEEKDAYS.contains(&next) || matches!(next, "week" | "month" | "year" | "weekend" | "sat" | "sun" | "saturday" | "sunday")))
        || (t == "in" && (num(next) || next == "a" || next == "an"))
        || (t == "at" && (is_meridiem_time(next) || is_time(next) || num(next)))
        || (t == "on" && (WEEKDAYS.contains(&next) || matches!(next, "sat" | "sun") || MONTHS.contains(&next)))
        || WEEKDAYS.contains(&t)
        || (MONTHS.contains(&t) && num(next.trim_end_matches(|c: char| c.is_alphabetic())))
        || (t.starts_with('+') && t.len() > 2 && num(&t[1..t.len() - 1]) && t.ends_with(['d', 'w', 'm', 'y']))
        || is_meridiem_time(t)
        || is_time(t)
        || (t.contains('/') && t.split('/').all(num) && (2..=3).contains(&t.split('/').count()))
}

pub(crate) fn utf16(s: &str, byte: usize) -> usize {
    s[..byte].encode_utf16().count()
}

/// Longest existing name (case-insensitive) that `rest` starts with, ending at a boundary.
pub(crate) fn longest<'a>(rest: &str, names: &'a [(String, String)]) -> Option<&'a (String, String)> {
    let lower = rest.to_lowercase();
    names
        .iter()
        .filter(|(_, n)| {
            let n = n.to_lowercase();
            !n.is_empty()
                && lower.starts_with(&n)
                && lower[n.len()..].chars().next().map_or(true, |c| c.is_whitespace() || matches!(c, ',' | ';' | '.' | '!' | '#' | '@' | '~'))
        })
        .max_by_key(|(_, n)| n.len())
}

pub(crate) fn parse_date(text: &str, now: i64, hm: (u32, u32), tz: Option<&str>) -> Option<i64> {
    match tz.filter(|z| crate::ics::named_offset(z, now).is_some()) {
        Some(tz) => {
            let off = crate::ics::named_offset(tz, now)? as i64 * 1000;
            let wall_now = chrono::DateTime::from_timestamp_millis(now + off)?.naive_utc();
            let parsed = crate::dates::parse(text, crate::repeat::to_ms(wall_now), hm)?;
            crate::ics::wall_to_utc(tz, crate::repeat::local(parsed))
        }
        None => crate::dates::parse(text, now, hm),
    }
}

/// `quick.parse {text, dueHour?, deferHour?, project?}` → fields and highlight spans.
pub fn parse(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    let text = s(a, "text").unwrap_or("");
    let due_h = a.get("dueHour").and_then(|v| v.as_u64()).unwrap_or(17) as u32;
    let defer_h = a.get("deferHour").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let load = |sql: &str| -> R<Vec<(String, String)>> {
        let mut st = conn.prepare_cached(sql).map_err(e)?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        Ok(v)
    };
    let tags = load("SELECT id, name FROM tag WHERE status!='dropped'")?;
    let projects = load("SELECT id, name FROM task WHERE is_project=1 AND d_done=0 AND COALESCE(pstatus,'active') IN ('active','inactive')")?;

    // The note: everything after " // ".
    let (body, note, note_at) = match text.find(" //") {
        Some(i) => (&text[..i], text[i + 3..].trim().to_string(), Some(i)),
        None => (text, String::new(), None),
    };
    let toks = tokens(body);
    let low: Vec<String> = toks.iter().map(|t| norm(&t.text)).collect();
    let mut used = vec![false; toks.len()];
    let mut spans: Vec<Value> = Vec::new();
    let span = |spans: &mut Vec<Value>, st: usize, en: usize, kind: &str, label: String| {
        spans.push(json!({ "s": utf16(text, st), "e": utf16(text, en), "kind": kind, "label": label }));
    };
    let (mut flagged, mut est): (bool, Option<i64>) = (false, None);
    let mut range: Option<(i64, i64)> = None;
    let mut tag_out: Vec<Value> = Vec::new();
    let mut project: Option<(String, String)> = None;

    // Pass 1: tags, project, flag, estimate (they're unambiguous).
    let mut i = 0;
    while i < toks.len() {
        let t = &toks[i].text;
        if (t == "!" || t == "!!") && !used[i] {
            used[i] = true;
            flagged = true;
            span(&mut spans, toks[i].start, toks[i].end, "flag", "Flagged".into());
        } else if let Some(x) = t.strip_prefix('~') {
            // A range, "~2h-6h" or "~2-6h" (the unit of the second applies to a bare first).
            let rng = x.split_once('-').and_then(|(a, b)| {
                let hi = crate::taskpaper::parse_estimate(b)?;
                let unit: String = b.chars().filter(|c| c.is_alphabetic()).collect();
                let lo = crate::taskpaper::parse_estimate(a).filter(|_| a.chars().any(|c| c.is_alphabetic()))
                    .or_else(|| crate::taskpaper::parse_estimate(&format!("{a}{unit}")))?;
                (lo <= hi && hi > 0).then_some((lo, hi))
            });
            if let Some((lo, hi)) = rng {
                used[i] = true;
                let m = (((lo + hi) as f64 / 2.0 / 5.0).round() * 5.0) as i64;
                est = Some(m.max(1));
                range = Some((lo, hi));
                span(&mut spans, toks[i].start, toks[i].end, "est", format!("{lo}-{hi}m"));
            } else if let Some(m) = crate::taskpaper::parse_estimate(x) {
                used[i] = true;
                est = Some(m);
                span(&mut spans, toks[i].start, toks[i].end, "est", format!("{m}m"));
            }
        } else if t.len() > 1 && (t.starts_with('#') || t.starts_with('@')) {
            let is_tag = t.starts_with('#');
            let rest = &body[toks[i].start + 1..];
            let quoted = rest.strip_prefix('"').and_then(|r| r.find('"').map(|j| r[..j].to_string()));
            let hit = if quoted.is_some() { None } else { longest(rest, if is_tag { &tags } else { &projects }) };
            let (name, len, id) = match (hit, &quoted) {
                (Some((id, n)), _) => (n.clone(), n.len(), Some(id.clone())),
                (None, Some(q)) if is_tag => (q.clone(), q.len() + 2, None),
                (None, _) if is_tag => {
                    let w: String = rest.chars().take_while(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '\'')).collect();
                    (w.clone(), w.len(), None)
                }
                _ => (String::new(), 0, None),
            };
            if len > 0 {
                let st = toks[i].start;
                let end = st + 1 + len;
                while i < toks.len() && toks[i].start < end {
                    used[i] = true;
                    i += 1;
                }
                if is_tag {
                    if !tag_out.iter().any(|x| x["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(&name))) {
                        tag_out.push(json!({ "id": id, "name": name, "new": id.is_none() }));
                    }
                    span(&mut spans, st, end, "tag", name);
                } else {
                    span(&mut spans, st, end, "project", name.clone());
                    project = Some((id.unwrap_or_default(), name));
                }
                continue;
            }
        }
        i += 1;
    }
    // Dates are read in the project's time zone, when it has one.
    let tz: Option<String> = match &project {
        Some((pid, _)) => conn.query_row("SELECT tz FROM proj_tz WHERE project=?1", [pid], |r| r.get(0)).ok().flatten(),
        None => s(a, "project").and_then(|p| conn.query_row("SELECT tz FROM proj_tz WHERE project=?1", [p], |r| r.get(0)).ok().flatten()),
    };

    // Pass 2: date phrases, longest first from each start.
    let (mut due, mut defer, mut planned): (Option<i64>, Option<i64>, Option<i64>) = (None, None, None);
    let mut i = 0;
    while i < toks.len() {
        if used[i] {
            i += 1;
            continue;
        }
        let kw = match low[i].as_str() {
            "due" | "by" => Some("due"),
            "defer" | "start" | "starts" | "starting" => Some("defer"),
            "plan" | "planned" => Some("planned"),
            _ => None,
        };
        let from = if kw.is_some() { i + 1 } else { i };
        if from >= toks.len() || (kw.is_none() && !bare_start(&low, i)) {
            i += 1;
            continue;
        }
        let field = kw.unwrap_or("due");
        let hm = match field {
            "defer" => (defer_h, 0),
            "planned" => (9, 0),
            _ => (due_h, 0),
        };
        // A phrase ends before the next keyword.
        let mut lim = (from + 5).min(toks.len());
        if let Some(k) = (from..lim).find(|&k| matches!(low[k].as_str(), "due" | "by" | "defer" | "start" | "starts" | "starting" | "plan" | "planned")) {
            lim = k;
        }
        let mut found = None;
        for j in (from + 1..=lim).rev() {
            if used[from..j].iter().any(|u| *u) {
                continue;
            }
            let phrase = low[from..j].join(" ");
            let phrase = phrase.strip_prefix("on ").unwrap_or(&phrase);
            if let Some(ms) = parse_date(phrase, now, hm, tz.as_deref()) {
                found = Some((j, ms));
                break;
            }
        }
        let slot = match field {
            "defer" => &mut defer,
            "planned" => &mut planned,
            _ => &mut due,
        };
        match found {
            Some((j, ms)) if slot.is_none() => {
                *slot = Some(ms);
                for u in used.iter_mut().take(j).skip(i) {
                    *u = true;
                }
                span(&mut spans, toks[i].start, toks[j - 1].end, field, String::new());
                i = j;
            }
            _ => i += 1,
        }
    }
    if let Some(at) = note_at {
        span(&mut spans, at, text.len(), "note", String::new());
    }
    let name = toks.iter().zip(&used).filter(|(_, u)| !**u).map(|(t, _)| t.text.as_str()).collect::<Vec<_>>().join(" ");
    spans.sort_by_key(|s| s["s"].as_u64());
    Ok(json!({
        "name": name.trim(), "note": note, "due": due, "defer": defer, "planned": planned, "flagged": flagged, "est": est,
        "lo": range.map(|r| r.0), "hi": range.map(|r| r.1),
        "tags": tag_out, "project": project.map(|(id, name)| json!({ "id": id, "name": name })), "tz": tz, "spans": spans
    }))
}
