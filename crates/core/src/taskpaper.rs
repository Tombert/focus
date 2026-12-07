//! TaskPaper text, the plain-text outline format OmniFocus copies and pastes:
//!
//! ```text
//! Japan Trip: @parallel(false) @due(2026-12-26 17:00)
//! 	- Book hotel @tags(Errands, Home : Phone) @estimate(30m) @flagged
//! 		Confirmation email from Booking.com
//! 	Day 1:
//! 		- Senso-ji @defer(2026-12-18 08:00)
//! ```
//!
//! A line ending in `:` is a project (at the top level of a paste outside a project) or an
//! action group, `- ` starts an action, and any other line is a note for the item above it.
//! Indentation (tabs, or consistent spaces) nests items. `@name(value)` tags carry the
//! fields; any other `@word` is a tag name, as in OmniFocus.
//!
//! Dates are written as wall-clock time in the project's time zone if it has one,
//! otherwise in the device's zone.

use crate::ops::{self, e, s, Effect, R};
use crate::util::now_ms;
use chrono::DateTime;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::HashMap;

// ---------------------------------------------------------------- dates

/// Wall-clock time of an instant in a zone (None = device zone).
pub fn to_wall(ms: i64, tz: Option<&str>) -> chrono::NaiveDateTime {
    match tz.and_then(|z| crate::ics::named_offset(z, ms)) {
        Some(off) => DateTime::from_timestamp_millis(ms + off as i64 * 1000).map(|d| d.naive_utc()).unwrap_or_default(),
        None => crate::repeat::local(ms),
    }
}

/// The instant a wall-clock time in a zone names (None = device zone).
pub fn from_wall(wall: chrono::NaiveDateTime, tz: Option<&str>) -> i64 {
    tz.filter(|z| crate::ics::named_offset(z, 0).is_some())
        .and_then(|z| crate::ics::wall_to_utc(z, wall))
        .unwrap_or_else(|| crate::repeat::to_ms(wall))
}

fn fmt_date(ms: i64, tz: Option<&str>) -> String {
    let wall = to_wall(ms, tz);
    if wall.format("%H:%M").to_string() == "00:00" {
        wall.format("%Y-%m-%d").to_string()
    } else {
        wall.format("%Y-%m-%d %H:%M").to_string()
    }
}

/// Natural-language or ISO date in a zone (None = device zone).
pub fn parse_date(text: &str, now: i64, default_time: (u32, u32), tz: Option<&str>) -> Option<i64> {
    match tz.and_then(|z| crate::ics::named_offset(z, now).map(|off| (z, off))) {
        Some((z, off)) => {
            // Parse against the zone's wall clock, then map that wall time back to UTC.
            let wall_now = DateTime::from_timestamp_millis(now + off as i64 * 1000)?.naive_utc();
            let ms = crate::dates::parse(text, crate::repeat::to_ms(wall_now), default_time)?;
            crate::ics::wall_to_utc(z, crate::repeat::local(ms))
        }
        None => crate::dates::parse(text, now, default_time),
    }
}

pub(crate) fn parse_estimate(v: &str) -> Option<i64> {
    let v = v.trim().to_lowercase().replace(' ', "");
    if let Ok(n) = v.parse::<f64>() {
        return Some(n.round() as i64);
    }
    let (mut total, mut num) = (0f64, String::new());
    let mut any = false;
    for c in v.chars() {
        match c {
            '0'..='9' | '.' => num.push(c),
            'h' | 'm' | 'd' | 'w' => {
                let n: f64 = num.parse().ok()?;
                total += n * match c { 'h' => 60.0, 'd' => 480.0, 'w' => 2400.0, _ => 1.0 };
                num.clear();
                any = true;
            }
            _ if c.is_alphabetic() => {} // "min", "hours"…: the first letter already counted
            _ => return None,
        }
    }
    (any && num.is_empty()).then_some(total.round() as i64)
}

// ---------------------------------------------------------------- export

/// Tag path as OmniFocus writes it: "Parent : Child".
pub(crate) fn tag_path(conn: &Connection, id: &str) -> R<String> {
    let mut parts = Vec::new();
    let mut cur = Some(id.to_string());
    while let Some(t) = cur {
        let (name, parent): (String, Option<String>) =
            conn.query_row("SELECT name, parent FROM tag WHERE id=?1", [&t], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
        parts.push(name);
        cur = parent;
        if parts.len() > 32 {
            break;
        }
    }
    parts.reverse();
    Ok(parts.join(" : "))
}

fn tag_value(s: &str) -> String {
    // Parentheses would end the value early.
    s.replace('(', "[").replace(')', "]")
}

fn write_item(conn: &Connection, id: &str, depth: usize, tz: Option<&str>, out: &mut String) -> R<()> {
    type Row = (bool, String, String, Option<i64>, Option<i64>, Option<i64>, Option<i64>, Option<i64>, bool, Option<i64>, bool, bool, Option<String>, Option<String>, bool);
    let t: Row = conn
        .query_row(
            "SELECT is_project, name, note, defer, due, planned, completed, dropped, flagged, est, seq, cbc, rrule, rmethod,
                    EXISTS(SELECT 1 FROM task c WHERE c.parent=task.id)
             FROM task WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?, r.get(14)?)),
        )
        .map_err(e)?;
    let (is_project, name, note, defer, due, planned, completed, dropped, flagged, est, seq, cbc, rrule, rmethod, has_kids) = t;
    let pad = "\t".repeat(depth);
    out.push_str(&pad);
    // Groups and projects end in ":", actions start with "- ".
    let name = name.replace('\n', " ");
    if is_project || has_kids {
        out.push_str(name.trim_end_matches(':'));
        out.push(':');
    } else {
        out.push_str("- ");
        out.push_str(&name);
    }
    let mut tags = Vec::new();
    if (is_project || has_kids) && seq {
        tags.push("@parallel(false)".to_string());
    }
    if cbc {
        tags.push("@autodone(true)".to_string());
    }
    let tag_ids: Vec<String> = {
        let mut st = conn.prepare_cached("SELECT tag FROM task_tag WHERE task=?1 ORDER BY rank_task").map_err(e)?;
        let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    if !tag_ids.is_empty() {
        let names: Vec<String> = tag_ids.iter().map(|t| tag_path(conn, t).map(|p| tag_value(&p))).collect::<R<_>>()?;
        tags.push(format!("@tags({})", names.join(", ")));
    }
    for (k, v) in [("defer", defer), ("due", due), ("planned", planned)] {
        if let Some(ms) = v {
            tags.push(format!("@{k}({})", fmt_date(ms, tz)));
        }
    }
    if let Some(m) = est {
        tags.push(format!("@estimate({m}m)"));
    }
    if flagged {
        tags.push("@flagged".into());
    }
    if let Some(ms) = completed {
        tags.push(format!("@done({})", fmt_date(ms, tz)));
    }
    if let Some(ms) = dropped {
        tags.push(format!("@dropped({})", fmt_date(ms, tz)));
    }
    if let Some(r) = rrule.filter(|r| !r.is_empty()) {
        tags.push(format!("@repeat-method({})", rmethod.as_deref().unwrap_or("fixed")));
        tags.push(format!("@repeat-rule({})", tag_value(&r)));
    }
    for t in tags {
        out.push(' ');
        out.push_str(&t);
    }
    out.push('\n');
    for line in note.lines() {
        out.push_str(&pad);
        out.push('\t');
        // A note line that looks like an item would come back as one.
        let l = line.trim_start();
        if l.starts_with("- ") || l.starts_with("* ") || l.starts_with("• ") || l.ends_with(':') {
            out.push_str("\u{200b}");
        }
        out.push_str(line);
        out.push('\n');
    }
    let kids: Vec<String> = {
        let mut st = conn.prepare_cached("SELECT id FROM task WHERE parent=?1 ORDER BY rank, id").map_err(e)?;
        let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for k in kids {
        write_item(conn, &k, depth + 1, tz, out)?;
    }
    Ok(())
}

/// `{ids: [...]}` → TaskPaper text for those items and everything inside them.
/// Ids nested inside another listed id are written once, under it.
pub fn export(conn: &Connection, a: &Value) -> R<Value> {
    let ids: Vec<String> = a
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        return Err("Nothing to copy.".into());
    }
    let under_another = |id: &str| -> R<bool> {
        let mut cur: Option<String> = conn.query_row("SELECT parent FROM task WHERE id=?1", [id], |r| r.get(0)).optional().map_err(e)?.flatten();
        while let Some(p) = cur {
            if ids.contains(&p) {
                return Ok(true);
            }
            cur = conn.query_row("SELECT parent FROM task WHERE id=?1", [&p], |r| r.get(0)).optional().map_err(e)?.flatten();
        }
        Ok(false)
    };
    let mut out = String::new();
    let mut n = 0;
    for id in &ids {
        if under_another(id)? {
            continue;
        }
        let tz: Option<String> = conn
            .query_row("SELECT z.tz FROM task t JOIN proj_tz z ON z.project=t.d_project WHERE t.id=?1", [id], |r| r.get(0))
            .optional()
            .map_err(e)?
            .flatten();
        write_item(conn, id, 0, tz.as_deref(), &mut out)?;
        n += 1;
    }
    Ok(json!({ "text": out, "items": n }))
}

// ---------------------------------------------------------------- import

#[derive(Debug, Default)]
struct Item {
    depth: usize,
    group: bool,
    name: String,
    tags: Vec<(String, Option<String>)>,
    note: Vec<String>,
    parent: Option<usize>,
}

/// Split trailing/inline `@tag` and `@tag(value)` tokens from an item line.
fn split_tags(line: &str) -> (String, Vec<(String, Option<String>)>) {
    let mut name = String::new();
    let mut tags = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let at_word = chars[i] == '@' && (i == 0 || chars[i - 1].is_whitespace());
        if at_word {
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_alphanumeric() || matches!(chars[j], '-' | '_' | '.')) {
                j += 1;
            }
            if j > i + 1 {
                let key: String = chars[i + 1..j].iter().collect();
                let key = key.trim_end_matches('.').to_string();
                let mut val = None;
                let mut end = j;
                if j < chars.len() && chars[j] == '(' {
                    if let Some(close) = chars[j + 1..].iter().position(|&c| c == ')') {
                        val = Some(chars[j + 1..j + 1 + close].iter().collect::<String>().trim().to_string());
                        end = j + 2 + close;
                    }
                }
                tags.push((key, val));
                i = end;
                continue;
            }
        }
        name.push(chars[i]);
        i += 1;
    }
    (name.split_whitespace().collect::<Vec<_>>().join(" "), tags)
}

fn parse(text: &str) -> Vec<Item> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    // Space indentation: the smallest indent seen is one level.
    let unit = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('\t'))
        .map(|l| l.len() - l.trim_start_matches(' ').len())
        .filter(|&n| n > 0)
        .min()
        .unwrap_or(4);
    // Plain lines with no TaskPaper markers at all (a list copied from anywhere): one action each.
    let marked = text.lines().map(str::trim).any(|l| l.starts_with("- ") || l.starts_with("* ") || l.starts_with("• ") || (l.len() > 1 && split_tags(l).0.ends_with(':')));
    let mut items: Vec<Item> = Vec::new();
    let mut stack: Vec<usize> = Vec::new(); // open items by depth
    let mut blank = 0;
    for raw in text.lines() {
        if raw.trim().is_empty() {
            blank += 1;
            continue;
        }
        let ws: String = raw.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
        let depth = ws.chars().filter(|c| *c == '\t').count() + ws.chars().filter(|c| *c == ' ').count() / unit;
        let line = raw.trim().trim_start_matches('\u{200b}');
        let is_task = !marked || line.starts_with("- ") || line == "-" || line.starts_with("* ") || line.starts_with("• ");
        let body = if is_task && marked { line[line.char_indices().nth(1).map(|x| x.0).unwrap_or(1)..].trim() } else { line };
        let (name, tags) = split_tags(body);
        let is_group = !is_task && name.ends_with(':') && name.len() > 1;
        let raw_note = raw.trim().starts_with('\u{200b}');
        if !is_task && !is_group || raw_note {
            // A note line: belongs to the closest item above.
            if let Some(last) = items.last_mut() {
                for _ in 0..blank.min(1) {
                    if !last.note.is_empty() {
                        last.note.push(String::new());
                    }
                }
                last.note.push(line.to_string());
                blank = 0;
                continue;
            }
        }
        blank = 0;
        while let Some(&top) = stack.last() {
            if items[top].depth >= depth {
                stack.pop();
            } else {
                break;
            }
        }
        let name = if is_group { name.trim_end_matches(':').trim().to_string() } else { name };
        items.push(Item { depth, group: is_group, name, tags, note: vec![], parent: stack.last().copied() });
        stack.push(items.len() - 1);
    }
    items
}

/// Find a tag by "Parent : Child" path (or by name anywhere), creating what's missing.
fn resolve_tag(conn: &Connection, path: &str, created: &mut usize) -> R<String> {
    let parts: Vec<&str> = path.split(" : ").map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Err("empty tag".into());
    }
    if parts.len() == 1 {
        let hit: Option<String> = conn
            .query_row("SELECT id FROM tag WHERE lower(name)=lower(?1) ORDER BY status!='active', parent IS NOT NULL, rank LIMIT 1", [parts[0]], |r| r.get(0))
            .optional()
            .map_err(e)?;
        if let Some(h) = hit {
            return Ok(h);
        }
    }
    let mut parent: Option<String> = None;
    for p in parts {
        let hit: Option<String> = conn
            .query_row("SELECT id FROM tag WHERE lower(name)=lower(?1) AND parent IS ?2 LIMIT 1", params![p, parent], |r| r.get(0))
            .optional()
            .map_err(e)?;
        parent = Some(match hit {
            Some(h) => h,
            None => {
                *created += 1;
                let r = ops::tag_create(conn, &json!({ "name": p, "parent": parent }))?;
                r.result["id"].as_str().ok_or("tag create failed")?.to_string()
            }
        });
    }
    Ok(parent.unwrap())
}

/// Paste TaskPaper text. `a`: {text, parent?: task/project id (actions go inside it),
/// folder?: folder id for new projects, dueHour?, deferHour?}. Without a parent,
/// top-level `Name:` lines become projects and everything else goes to the Inbox.
pub fn import(conn: &Connection, a: &Value) -> R<Effect> {
    let text = s(a, "text").unwrap_or("");
    let items = parse(text);
    if items.is_empty() {
        return Err("No items found in that text.".into());
    }
    let target = s(a, "parent").filter(|p| !p.is_empty());
    let folder = s(a, "folder").filter(|p| !p.is_empty());
    let due_h = a.get("dueHour").and_then(|v| v.as_u64()).unwrap_or(17) as u32;
    let defer_h = a.get("deferHour").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
    let now = a.get("now").and_then(|v| v.as_i64()).unwrap_or_else(now_ms);
    let target_tz: Option<String> = match target {
        Some(t) => conn
            .query_row("SELECT z.tz FROM task x JOIN proj_tz z ON z.project=x.d_project WHERE x.id=?1", [t], |r| r.get(0))
            .optional()
            .map_err(e)?
            .flatten(),
        None => None,
    };
    let mut ids: Vec<String> = Vec::with_capacity(items.len());
    let (mut projects, mut actions, mut new_tags) = (0, 0, 0);
    let mut tag_cache: HashMap<String, String> = HashMap::new();
    let mut warnings: Vec<String> = Vec::new();
    for it in &items {
        let tz = target_tz.as_deref();
        let mut f: HashMap<String, Option<String>> = HashMap::new();
        let mut tag_names: Vec<String> = Vec::new();
        for (k, v) in &it.tags {
            match k.to_lowercase().as_str() {
                "tags" | "context" | "tag" => {
                    tag_names.extend(v.iter().flat_map(|v| v.split(',').map(|x| x.trim().to_string())).filter(|x| !x.is_empty()))
                }
                key @ ("defer" | "start" | "due" | "planned" | "estimate" | "flagged" | "done" | "dropped" | "parallel" | "autodone"
                | "repeat-method" | "repeat-rule") => {
                    f.insert(if key == "start" { "defer".into() } else { key.into() }, v.clone());
                }
                _ => tag_names.push(match v {
                    Some(v) if !v.is_empty() => format!("{k} : {v}"),
                    _ => k.clone(),
                }),
            }
        }
        let date = |k: &str, h: u32, warnings: &mut Vec<String>| -> Option<i64> {
            let v = f.get(k)?.as_deref()?;
            let r = parse_date(v, now, (h, 0), tz);
            if r.is_none() {
                warnings.push(format!("{}: couldn't read @{k}({v})", it.name));
            }
            r
        };
        let defer = date("defer", defer_h, &mut warnings);
        let due = date("due", due_h, &mut warnings);
        let planned = date("planned", 9, &mut warnings);
        let done = f.contains_key("done").then(|| date("done", 12, &mut warnings).unwrap_or(now));
        let dropped = f.contains_key("dropped").then(|| date("dropped", 12, &mut warnings).unwrap_or(now));
        let est = f.get("estimate").and_then(|v| v.as_deref()).and_then(parse_estimate);
        let flagged = f.get("flagged").is_some_and(|v| v.as_deref().is_none_or(|x| x != "false" && x != "0"));
        let seq = f.get("parallel").and_then(|v| v.as_deref()).is_some_and(|x| x == "false");
        let cbc = f.get("autodone").and_then(|v| v.as_deref()).is_some_and(|x| x == "true");
        let mut tag_ids = Vec::new();
        for n in tag_names {
            let key = n.to_lowercase();
            let id = match tag_cache.get(&key) {
                Some(id) => id.clone(),
                None => {
                    let id = resolve_tag(conn, &n, &mut new_tags)?;
                    tag_cache.insert(key, id.clone());
                    id
                }
            };
            if !tag_ids.contains(&id) {
                tag_ids.push(id);
            }
        }
        let note = it.note.join("\n");
        let parent_id = it.parent.map(|p| ids[p].clone()).or(target.map(String::from));
        let id = if it.parent.is_none() && target.is_none() && it.group {
            let r = ops::project_create(
                conn,
                &json!({ "name": it.name, "note": note, "folder": folder, "seq": seq, "flagged": flagged, "defer": defer, "due": due, "tags": tag_ids }),
            )?;
            projects += 1;
            r.result["id"].as_str().ok_or("create failed")?.to_string()
        } else {
            let r = ops::task_create(
                conn,
                &json!({ "name": it.name, "note": note, "parent": parent_id, "flagged": flagged, "defer": defer, "due": due,
                         "planned": planned, "est": est, "tags": tag_ids }),
            )?;
            actions += 1;
            r.result["id"].as_str().ok_or("create failed")?.to_string()
        };
        let mut patch = serde_json::Map::new();
        if seq {
            patch.insert("seq".into(), json!(true));
        }
        if cbc {
            patch.insert("cbc".into(), json!(true));
        }
        if planned.is_some() {
            patch.insert("planned".into(), json!(planned));
        }
        if est.is_some() {
            patch.insert("est".into(), json!(est));
        }
        if let Some(rule) = f.get("repeat-rule").and_then(|v| v.clone()).filter(|r| crate::repeat::parse(r).is_some()) {
            let method = f.get("repeat-method").and_then(|v| v.clone()).unwrap_or_else(|| "fixed".into());
            patch.insert("rrule".into(), json!(rule.replace('[', "(").replace(']', ")")));
            patch.insert("rmethod".into(), json!(method));
        }
        if !patch.is_empty() {
            ops::task_update(conn, &json!({ "id": id, "patch": patch }))?;
        }
        if done.is_some() || dropped.is_some() {
            conn.execute("UPDATE task SET completed=?2, dropped=?3 WHERE id=?1", params![id, done, dropped]).map_err(e)?;
        }
        ids.push(id);
    }
    Ok(Effect::all(json!({ "projects": projects, "actions": actions, "tags": new_tags, "ids": ids, "warnings": warnings })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_items_groups_notes_and_tags() {
        let items = parse("Trip: @parallel(false)\n\t- Book @tags(Errands, Home : Phone) @flagged @estimate(1h30m)\n\t\tnote one\n\n\t\tnote two\n\tDay 1:\n\t\t- Temple @due(2026-12-18 10:00) ask @Bob\n- Loose\n");
        assert_eq!(items.len(), 5);
        assert!(items[0].group && items[0].name == "Trip");
        assert_eq!(items[1].name, "Book");
        assert_eq!(items[1].parent, Some(0));
        assert_eq!(items[1].note, ["note one", "", "note two"]);
        assert_eq!(items[2].name, "Day 1");
        assert_eq!(items[3].parent, Some(2));
        assert_eq!(items[3].name, "Temple ask");
        assert!(items[3].tags.iter().any(|(k, _)| k == "Bob"));
        assert_eq!(items[4].parent, None);
        assert_eq!(parse_estimate("1h30m"), Some(90));
        assert_eq!(parse_estimate("45"), Some(45));
        assert_eq!(parse_estimate("2 hours"), Some(120));
        // Spaces as indentation.
        let items = parse("P:\n  - a\n    - b\n  - c\n");
        assert_eq!(items[2].parent, Some(1));
        assert_eq!(items[3].parent, Some(0));
    }
}
