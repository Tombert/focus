//! Read side: built-in perspectives, custom perspective rule compilation to SQL,
//! grouping/sorting, search. All list queries return compact rows so the UI
//! thread does almost no work.

use crate::ops::{e, s, R};
use chrono::{Datelike, Duration, Local, NaiveDate, TimeZone};
use rusqlite::OptionalExtension;
use rusqlite::types::Value as SqlV;
use rusqlite::Connection;
use serde_json::{json, Map, Value};

pub fn day_start(ms: i64) -> i64 {
    let d = Local.timestamp_millis_opt(ms).single().map(|d| d.date_naive()).unwrap_or_default();
    local_midnight(d)
}
pub(crate) fn local_midnight(d: NaiveDate) -> i64 {
    Local.from_local_datetime(&d.and_hms_opt(0, 0, 0).unwrap()).earliest().map(|x| x.timestamp_millis()).unwrap_or(0)
}

/// Columns for list rows. Keep in sync with `row_json`.
const ROW_COLS: &str = "t.id, t.name, t.flagged, t.d_flagged, t.d_due, t.d_defer, t.planned, t.completed, t.dropped, \
  t.est, t.rrule IS NOT NULL, t.note != '', t.d_open_children, t.d_depth, t.is_project, t.d_blocked, t.d_done, \
  p.name, t.d_project, t.parent, t.inbox, t.seq, t.pstatus, \
  (SELECT group_concat(g.name, ', ') FROM (SELECT tg.name FROM task_tag x JOIN tag tg ON tg.id=x.tag WHERE x.task=t.id ORDER BY x.rank_task) g), \
  t.added, t.modified, t.d_sort, (SELECT z.tz FROM proj_tz z WHERE z.project=t.d_project), \
  EXISTS(SELECT 1 FROM attachment a WHERE a.task=t.id)";

const ROW_FROM: &str = "FROM task t LEFT JOIN task p ON p.id = t.d_project";

/// Focus mode (per device, not synced): rows of temp.focus are focused project/folder ids,
/// and temp.focus_p expands them to project ids (folders include nested folders' projects).
pub const FOCUS_SETUP: &str = "CREATE TEMP TABLE IF NOT EXISTS focus(id TEXT PRIMARY KEY) WITHOUT ROWID;
  CREATE TEMP VIEW IF NOT EXISTS focus_p AS SELECT id FROM main.task WHERE is_project=1 AND (id IN (SELECT id FROM temp.focus)
    OR folder IN (WITH RECURSIVE h(id) AS (SELECT id FROM temp.focus UNION SELECT f.id FROM main.folder f JOIN h ON f.parent=h.id) SELECT id FROM h));";

/// SQL condition: true when focus is off, or the item (alias `a`) is in a focused project.
/// Inbox items always pass: they aren't in any project yet.
pub fn focus_sql(a: &str) -> String {
    format!("(NOT EXISTS(SELECT 1 FROM temp.focus) OR {a}.inbox=1 OR {a}.d_project IN (SELECT id FROM temp.focus_p))")
}

pub fn focus_get(conn: &Connection) -> R<Value> {
    let mut st = conn
        .prepare_cached(
            "SELECT f.id, COALESCE(t.name, d.name), t.id IS NULL FROM temp.focus f
             LEFT JOIN main.task t ON t.id=f.id AND t.is_project=1 LEFT JOIN main.folder d ON d.id=f.id
             WHERE t.id IS NOT NULL OR d.id IS NOT NULL",
        )
        .map_err(e)?;
    let items: Vec<Value> = st
        .query_map([], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "folder": r.get::<_, bool>(2)? })))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    Ok(json!({ "items": items }))
}

pub fn focus_set(conn: &Connection, a: &Value) -> R<Value> {
    conn.execute("DELETE FROM temp.focus", []).map_err(e)?;
    for id in a.get("ids").and_then(|v| v.as_array()).into_iter().flatten().filter_map(|v| v.as_str()) {
        conn.execute("INSERT OR IGNORE INTO temp.focus(id) VALUES (?1)", [id]).map_err(e)?;
    }
    // Drop ids that no longer name a project or folder (deleted elsewhere), so focus can't hide everything.
    conn.execute(
        "DELETE FROM temp.focus WHERE id NOT IN (SELECT id FROM main.task WHERE is_project=1) AND id NOT IN (SELECT id FROM main.folder)",
        [],
    )
    .map_err(e)?;
    focus_get(conn)
}

#[derive(Clone)]
struct Row {
    v: Value,
    // sort/group helpers
    due: Option<i64>,
    defer: Option<i64>,
    planned: Option<i64>,
    completed: Option<i64>,
    added: i64,
    modified: i64,
    project: Option<String>,
    project_id: Option<String>,
    name: String,
    flagged: bool,
    est: Option<i64>,
    sort: String,
}

fn read_rows(conn: &Connection, sql: &str, params: &[SqlV], now: i64) -> R<Vec<Row>> {
    let mut st = conn.prepare_cached(sql).map_err(e)?;
    let p: Vec<&dyn rusqlite::ToSql> = params.iter().map(|v| v as &dyn rusqlite::ToSql).collect();
    let rows = st
        .query_map(p.as_slice(), |r| {
            let id: String = r.get(0)?;
            let name: String = r.get(1)?;
            let flagged: bool = r.get(2)?;
            let eflag: bool = r.get(3)?;
            let due: Option<i64> = r.get(4)?;
            let defer: Option<i64> = r.get(5)?;
            let planned: Option<i64> = r.get(6)?;
            let completed: Option<i64> = r.get(7)?;
            let dropped: Option<i64> = r.get(8)?;
            let est: Option<i64> = r.get(9)?;
            let rep: bool = r.get(10)?;
            let note: bool = r.get(11)?;
            let kids: i64 = r.get(12)?;
            let depth: i64 = r.get(13)?;
            let is_project: bool = r.get(14)?;
            let blocked: bool = r.get(15)?;
            let done: bool = r.get(16)?;
            let pname: Option<String> = r.get(17)?;
            let pid: Option<String> = r.get(18)?;
            let parent: Option<String> = r.get(19)?;
            let inbox: bool = r.get(20)?;
            let seq: bool = r.get(21)?;
            let pstatus: Option<String> = r.get(22)?;
            let tags: Option<String> = r.get(23)?;
            let added: i64 = r.get(24)?;
            let modified: i64 = r.get(25)?;
            let sort: String = r.get(26)?;
            let tz: Option<String> = r.get(27)?;
            let attached: bool = r.get(28)?;
            // Status letter: x=completed, z=dropped, b=blocked, d=deferred, a=available
            let st = if completed.is_some() {
                "x"
            } else if dropped.is_some() || (done && pstatus.as_deref() == Some("dropped")) {
                "z"
            } else if done {
                "x"
            } else if blocked {
                "b"
            } else if defer.is_some_and(|d| d > now) {
                "d"
            } else {
                "a"
            };
            let mut m = Map::new();
            m.insert("id".into(), json!(id));
            m.insert("n".into(), json!(name));
            m.insert("s".into(), json!(st));
            if flagged {
                m.insert("f".into(), json!(1));
            }
            if eflag && !flagged {
                m.insert("ef".into(), json!(1));
            }
            if let Some(v) = due { m.insert("du".into(), json!(v)); }
            if let Some(v) = defer { m.insert("df".into(), json!(v)); }
            if let Some(v) = planned { m.insert("pl".into(), json!(v)); }
            if let Some(v) = completed { m.insert("c".into(), json!(v)); }
            if let Some(v) = est { m.insert("es".into(), json!(v)); }
            if rep { m.insert("rp".into(), json!(1)); }
            if note { m.insert("no".into(), json!(1)); }
            if attached { m.insert("at".into(), json!(1)); }
            if kids > 0 { m.insert("ch".into(), json!(kids)); }
            if depth > 0 { m.insert("dp".into(), json!(depth)); }
            if is_project {
                m.insert("ip".into(), json!(1));
                m.insert("ps".into(), json!(pstatus.clone().unwrap_or_else(|| "active".into())));
            }
            if seq { m.insert("sq".into(), json!(1)); }
            if inbox { m.insert("ib".into(), json!(1)); }
            if let Some(p) = &pname { if !is_project { m.insert("p".into(), json!(p)); } }
            if let Some(p) = &parent { m.insert("pa".into(), json!(p)); }
            if let Some(t) = tags { m.insert("tg".into(), json!(t)); }
            if let Some(z) = tz { m.insert("tz".into(), json!(z)); }
            Ok(Row {
                v: Value::Object(m),
                due, defer, planned, completed, added, modified,
                project: if is_project { Some(name.clone()) } else { pname },
                project_id: if is_project { Some(id) } else { pid },
                name, flagged: eflag, est, sort,
            })
        })
        .map_err(e)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(e)
}

// ---------------------------------------------------------------- rule compiler


/// Validates and compiles a perspective filter rule into a SQL boolean expression.
pub fn compile_filter(rule: &Value, depth: usize) -> R<()> {
    let mut p = Vec::new();
    compile(rule, depth, 0, &mut p).map(|_| ())
}

fn days_ms(n: i64) -> i64 {
    n * 86_400_000
}

fn compile(rule: &Value, depth: usize, now: i64, p: &mut Vec<SqlV>) -> R<String> {
    if depth > 16 {
        return Err("perspective rules nested too deeply".into());
    }
    if rule.is_null() {
        return Ok("1".into());
    }
    let obj = rule.as_object().ok_or("rule must be an object")?;
    let push = |v: SqlV, p: &mut Vec<SqlV>| -> String {
        p.push(v);
        format!("?{}", p.len())
    };
    for comb in ["all", "any", "none"] {
        if let Some(list) = obj.get(comb) {
            let parts: Vec<String> = list
                .as_array()
                .ok_or("combinator expects a list")?
                .iter()
                .map(|r| compile(r, depth + 1, now, p))
                .collect::<R<_>>()?;
            if parts.is_empty() {
                return Ok("1".into());
            }
            return Ok(match comb {
                "all" => format!("({})", parts.join(" AND ")),
                "any" => format!("({})", parts.join(" OR ")),
                _ => format!("NOT ({})", parts.join(" OR ")),
            });
        }
    }
    if let Some(a) = obj.get("avail").and_then(|v| v.as_str()) {
        let mut n = || push(SqlV::Integer(now), p);
        return Ok(match a {
            "available" => format!("(t.d_done=0 AND t.d_blocked=0 AND (t.d_defer IS NULL OR t.d_defer<={}) AND t.d_open_children=0)", n()),
            "first" => format!("(t.d_done=0 AND t.d_blocked=0 AND (t.d_defer IS NULL OR t.d_defer<={}))", n()),
            "remaining" => "(t.d_done=0)".into(),
            "completed" => "(t.completed IS NOT NULL)".into(),
            "dropped" => "(t.dropped IS NOT NULL OR (t.is_project=1 AND t.pstatus='dropped'))".into(),
            "deferred" => format!("(t.d_done=0 AND t.d_defer>{})", n()),
            "blocked" => "(t.d_done=0 AND t.d_blocked=1)".into(),
            "all" => "1".into(),
            o => return Err(format!("unknown availability '{o}'")),
        });
    }
    if let Some(f) = obj.get("flagged") {
        return Ok(if f.as_bool().unwrap_or(true) { "t.d_flagged=1" } else { "t.d_flagged=0" }.into());
    }
    if let Some(tags) = obj.get("tags").and_then(|v| v.as_array()) {
        let ids: Vec<String> = tags.iter().filter_map(|t| t.as_str()).map(|t| push(SqlV::Text(t.into()), p)).collect();
        if ids.is_empty() {
            return Ok("1".into());
        }
        let all = obj.get("mode").and_then(|m| m.as_str()) == Some("all");
        // Each tag matches itself or any descendant.
        let one = |id: &str| {
            format!(
                "EXISTS(SELECT 1 FROM task_tag x WHERE x.task=t.id AND x.tag IN \
                 (WITH RECURSIVE h(id) AS (SELECT {id} UNION SELECT g.id FROM tag g JOIN h ON g.parent=h.id) SELECT id FROM h))"
            )
        };
        let parts: Vec<String> = ids.iter().map(|i| one(i)).collect();
        return Ok(format!("({})", parts.join(if all { " AND " } else { " OR " })));
    }
    if obj.get("untagged").is_some() {
        return Ok("NOT EXISTS(SELECT 1 FROM task_tag x WHERE x.task=t.id)".into());
    }
    if let Some(ins) = obj.get("in").and_then(|v| v.as_array()) {
        let ids: Vec<String> = ins.iter().filter_map(|t| t.as_str()).map(|t| push(SqlV::Text(t.into()), p)).collect();
        if ids.is_empty() {
            return Ok("1".into());
        }
        let list = ids.join(",");
        return Ok(format!(
            "(t.d_project IN ({list}) OR t.d_project IN (SELECT id FROM task WHERE is_project=1 AND folder IN \
             (WITH RECURSIVE h(id) AS (SELECT id FROM folder WHERE id IN ({list})
              UNION SELECT f.id FROM folder f JOIN h ON f.parent=h.id) SELECT id FROM h)))"
        ));
    }
    if let Some(b) = obj.get("inbox") {
        return Ok(if b.as_bool().unwrap_or(true) { "t.inbox=1" } else { "t.inbox=0" }.into());
    }
    if let Some(field) = obj.get("date").and_then(|v| v.as_str()) {
        let col = match field {
            "due" => "t.d_due",
            "defer" => "t.d_defer",
            "planned" => "t.planned",
            "completed" => "t.completed",
            "dropped" => "t.dropped",
            "added" => "t.added",
            "modified" => "t.modified",
            o => return Err(format!("unknown date field '{o}'")),
        };
        let op = obj.get("op").and_then(|v| v.as_str()).unwrap_or("any");
        let days = obj.get("days").and_then(|v| v.as_i64()).unwrap_or(7);
        let today = day_start(now);
        return Ok(match op {
            "none" => format!("{col} IS NULL"),
            "any" => format!("{col} IS NOT NULL"),
            "overdue" | "past" => format!("{col}<{}", push(SqlV::Integer(now), p)),
            "today" => format!("({col}>={} AND {col}<{})", push(SqlV::Integer(today), p), push(SqlV::Integer(today + days_ms(1)), p)),
            // Relative ranges that stay relative in saved perspectives (weeks start on Monday).
            "tomorrow" | "thisweek" | "nextweek" | "lastweek" | "thismonth" | "day" => {
                let d = Local.timestamp_millis_opt(today).single().map(|x| x.date_naive()).unwrap_or_default();
                let monday = d - Duration::days(d.weekday().num_days_from_monday() as i64);
                let first = d.with_day(1).unwrap_or(d);
                let next_month = if first.month() == 12 { NaiveDate::from_ymd_opt(first.year() + 1, 1, 1) } else { NaiveDate::from_ymd_opt(first.year(), first.month() + 1, 1) }.unwrap_or(first);
                let (a, b) = match op {
                    "tomorrow" => (d + Duration::days(1), d + Duration::days(2)),
                    "thisweek" => (monday, monday + Duration::days(7)),
                    "nextweek" => (monday + Duration::days(7), monday + Duration::days(14)),
                    "lastweek" => (monday - Duration::days(7), monday),
                    "thismonth" => (first, next_month),
                    _ => {
                        let at = obj.get("at").and_then(|v| v.as_i64()).ok_or("date rule needs 'at'")?;
                        let x = Local.timestamp_millis_opt(at).single().map(|x| x.date_naive()).unwrap_or(d);
                        (x, x + Duration::days(1))
                    }
                };
                format!("({col}>={} AND {col}<{})", push(SqlV::Integer(local_midnight(a)), p), push(SqlV::Integer(local_midnight(b)), p))
            }
            // within the next N days (incl. overdue for due) / the last N days
            "next" => format!("({col} IS NOT NULL AND {col}<{})", push(SqlV::Integer(today + days_ms(days + 1)), p)),
            "last" => format!("({col}>={} AND {col}<={})", push(SqlV::Integer(today - days_ms(days)), p), push(SqlV::Integer(now), p)),
            "before" | "after" => {
                let at = obj.get("at").and_then(|v| v.as_i64()).ok_or("date rule needs 'at'")?;
                let cmp = if op == "before" { "<" } else { ">=" };
                format!("{col}{cmp}{}", push(SqlV::Integer(at), p))
            }
            o => return Err(format!("unknown date op '{o}'")),
        });
    }
    if let Some(n) = obj.get("est_max").and_then(|v| v.as_i64()) {
        return Ok(format!("(t.est IS NOT NULL AND t.est<={})", push(SqlV::Integer(n), p)));
    }
    if let Some(n) = obj.get("est_min").and_then(|v| v.as_i64()) {
        return Ok(format!("(t.est>={})", push(SqlV::Integer(n), p)));
    }
    if obj.get("no_est").is_some() {
        return Ok("t.est IS NULL".into());
    }
    if let Some(txt) = obj.get("text").and_then(|v| v.as_str()) {
        let q = fts_query(txt);
        if q.is_empty() {
            return Ok("1".into());
        }
        return Ok(format!("t.rid IN (SELECT rowid FROM task_fts WHERE task_fts MATCH {})", push(SqlV::Text(q), p)));
    }
    if obj.get("note").is_some() {
        return Ok("t.note!=''".into());
    }
    if obj.get("repeat").is_some() {
        return Ok("t.rrule IS NOT NULL".into());
    }
    if let Some(k) = obj.get("kind").and_then(|v| v.as_str()) {
        return Ok(match k {
            "project" => "t.is_project=1",
            "action" => "t.is_project=0",
            "group" => "(t.is_project=0 AND t.d_children>0)",
            "leaf" => "(t.is_project=0 AND t.d_children=0)",
            o => return Err(format!("unknown kind '{o}'")),
        }
        .into());
    }
    if let Some(st) = obj.get("pstatus").and_then(|v| v.as_str()) {
        return Ok(format!("(SELECT pstatus FROM task pp WHERE pp.id=t.d_project)={}", push(SqlV::Text(st.into()), p)));
    }
    Err(format!("unknown rule {rule}"))
}

/// Turn user text into a safe FTS5 prefix query.
pub fn fts_query(q: &str) -> String {
    q.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| format!("\"{w}\"*"))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------- grouping

/// Calendar day of `ms` in zone `tz` (a project's time zone), or None for device-local
/// (no zone, an unknown one, or one that matches the device at that moment).
fn zone_day(ms: i64, tz: Option<&str>) -> Option<(NaiveDate, i64)> {
    let off = crate::ics::named_offset(tz?, ms)? as i64;
    let local_off = Local.timestamp_millis_opt(ms).single()?.offset().local_minus_utc() as i64;
    if off == local_off {
        return None;
    }
    let d = chrono::DateTime::from_timestamp_millis(ms + off * 1000)?.date_naive();
    Some((d, crate::ics::wall_to_utc(tz?, d.and_hms_opt(0, 0, 0)?)?))
}

fn fmt_day(ms: i64, today: i64) -> String {
    let d = Local.timestamp_millis_opt(ms).single().unwrap().date_naive();
    fmt_date(d, today)
}

fn fmt_date(d: NaiveDate, today: i64) -> String {
    let t = Local.timestamp_millis_opt(today).single().unwrap().date_naive();
    let diff = (d - t).num_days();
    match diff {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        -1 => "Yesterday".into(),
        2..=6 => d.format("%A").to_string(),
        _ if d.year() == t.year() => d.format("%a, %b %-d").to_string(),
        _ => d.format("%b %-d, %Y").to_string(),
    }
}

fn group_rows(rows: Vec<Row>, by: &str, now: i64) -> Vec<Value> {
    let today = day_start(now);
    let mut groups: Vec<(String, String, Vec<Value>)> = Vec::new();
    let key_of = |r: &Row| -> (String, String) {
        match by {
            "project" => match (&r.project_id, &r.project) {
                (Some(id), Some(n)) => (id.clone(), n.clone()),
                _ => ("inbox".into(), "Inbox".into()),
            },
            "tag" => {
                let t = r.v.get("tg").and_then(|v| v.as_str()).map(|s| s.split(", ").next().unwrap_or("").to_string());
                match t {
                    Some(t) if !t.is_empty() => (t.clone(), t),
                    _ => ("~".into(), "No Tags".into()),
                }
            }
            "flagged" => if r.flagged { ("0".into(), "Flagged".into()) } else { ("1".into(), "Not Flagged".into()) },
            "due" | "defer" | "planned" | "completed" | "added" | "modified" => {
                let d = match by {
                    "due" => r.due,
                    "defer" => r.defer,
                    "planned" => r.planned,
                    "completed" => r.completed,
                    "added" => Some(r.added),
                    _ => Some(r.modified),
                };
                match d {
                    None => ("~".into(), format!("No {} Date", cap(by))),
                    Some(d) if by == "due" && d < now => ("!".into(), "Overdue".into()),
                    Some(d) => match zone_day(d, r.v.get("tz").and_then(|z| z.as_str())) {
                        // A project in another zone groups by its own calendar days. No
                        // "Today"/"Tomorrow" there: those would count from the device's day.
                        Some((zd, start)) => (
                            format!("{start:020}"),
                            if zd.year() == Local.timestamp_millis_opt(now).single().map(|x| x.year()).unwrap_or(0) {
                                zd.format("%a, %b %-d").to_string()
                            } else {
                                zd.format("%b %-d, %Y").to_string()
                            },
                        ),
                        None => {
                            let ds = day_start(d);
                            (format!("{ds:020}"), fmt_day(ds, today))
                        }
                    },
                }
            }
            _ => (String::new(), String::new()),
        }
    };
    for r in rows {
        let (k, title) = key_of(&r);
        match groups.iter_mut().find(|g| g.0 == k) {
            Some(g) => g.2.push(r.v),
            None => groups.push((k, title, vec![r.v])),
        }
    }
    if matches!(by, "due" | "defer" | "planned" | "flagged" | "tag") {
        groups.sort_by(|a, b| a.0.cmp(&b.0));
    } else if matches!(by, "completed" | "added" | "modified") {
        groups.sort_by(|a, b| b.0.cmp(&a.0));
    }
    groups.into_iter().map(|(k, t, rows)| json!({ "key": k, "title": t, "rows": rows })).collect()
}

fn cap(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

fn sort_rows(rows: &mut [Row], by: &str) {
    let far = i64::MAX;
    match by {
        "due" => rows.sort_by_key(|r| (r.due.unwrap_or(far), r.sort.clone())),
        "defer" => rows.sort_by_key(|r| (r.defer.unwrap_or(far), r.sort.clone())),
        "planned" => rows.sort_by_key(|r| (r.planned.unwrap_or(far), r.sort.clone())),
        "name" => rows.sort_by_cached_key(|r| r.name.to_lowercase()),
        "added" => rows.sort_by_key(|r| std::cmp::Reverse(r.added)),
        "modified" => rows.sort_by_key(|r| std::cmp::Reverse(r.modified)),
        "completed" => rows.sort_by_key(|r| std::cmp::Reverse(r.completed.unwrap_or(0))),
        "flagged" => rows.sort_by_key(|r| (!r.flagged, r.sort.clone())),
        "est" => rows.sort_by_key(|r| (r.est.unwrap_or(far), r.sort.clone())),
        _ => {} // manual: SQL already ordered by tree position
    }
}

// ---------------------------------------------------------------- views

pub fn show_clause(show: &str, now: i64, p: &mut Vec<SqlV>) -> String {
    match show {
        "available" => {
            p.push(SqlV::Integer(now));
            format!("(t.d_done=0 AND t.d_blocked=0 AND (t.d_defer IS NULL OR t.d_defer<=?{}))", p.len())
        }
        "first" => {
            p.push(SqlV::Integer(now));
            format!("(t.d_done=0 AND t.d_blocked=0 AND (t.d_defer IS NULL OR t.d_defer<=?{}))", p.len())
        }
        "all" => "1".into(),
        "completed" => "t.completed IS NOT NULL".into(),
        _ => "t.d_done=0".into(),
    }
}

pub fn list(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    let view = s(a, "view").unwrap_or("inbox");
    let id = s(a, "id");
    let show = s(a, "show").unwrap_or("remaining");
    let mut p: Vec<SqlV> = Vec::new();
    let order_tree = "ORDER BY t.d_sort";
    let (title, sql, group, sort) = match view {
        "inbox" => {
            let sh = show_clause(show, now, &mut p);
            ("Inbox".to_string(), format!("SELECT {ROW_COLS} {ROW_FROM} WHERE t.inbox=1 AND t.is_project=0 AND {sh} {order_tree}"), "none", "manual")
        }
        "flagged" => {
            let sh = show_clause(if show == "remaining" { "available" } else { show }, now, &mut p);
            let fo = focus_sql("t");
            ("Flagged".into(), format!("SELECT {ROW_COLS} {ROW_FROM} WHERE t.d_flagged=1 AND t.is_project=0 AND {sh} AND {fo} ORDER BY t.d_due IS NULL, t.d_due, t.d_sort"), "project", "manual")
        }
        "project" => {
            let pid = id.ok_or("missing id")?;
            let name: String = conn.query_row("SELECT name FROM task WHERE id=?1", [pid], |r| r.get(0)).map_err(e)?;
            p.push(SqlV::Text(pid.into()));
            let sh = show_clause(if show == "available" { "first" } else { show }, now, &mut p);
            (name, format!("SELECT {ROW_COLS} {ROW_FROM} WHERE t.d_project=?1 AND t.id!=?1 AND {sh} {order_tree}"), "none", "manual")
        }
        "task" => {
            // Children of an action group (drill-in).
            let tid = id.ok_or("missing id")?;
            let name: String = conn.query_row("SELECT name FROM task WHERE id=?1", [tid], |r| r.get(0)).map_err(e)?;
            p.push(SqlV::Text(tid.into()));
            let sh = show_clause(show, now, &mut p);
            (name, format!(
                "WITH RECURSIVE s(id) AS (SELECT id FROM task WHERE parent=?1 UNION ALL SELECT t.id FROM task t JOIN s ON t.parent=s.id) \
                 SELECT {ROW_COLS} {ROW_FROM} WHERE t.id IN (SELECT id FROM s) AND {sh} {order_tree}"), "none", "manual")
        }
        "tag" => {
            let tid = id.ok_or("missing id")?;
            let (name, untagged) = if tid == "untagged" {
                ("Untagged".to_string(), true)
            } else {
                (conn.query_row("SELECT name FROM tag WHERE id=?1", [tid], |r| r.get(0)).map_err(e)?, false)
            };
            let sh = show_clause(if show == "remaining" { "available" } else { show }, now, &mut p);
            let cond = if untagged {
                "NOT EXISTS(SELECT 1 FROM task_tag x WHERE x.task=t.id)".to_string()
            } else {
                p.push(SqlV::Text(tid.into()));
                format!(
                    "EXISTS(SELECT 1 FROM task_tag x WHERE x.task=t.id AND x.tag IN (WITH RECURSIVE h(id) AS (SELECT ?{n} UNION SELECT g.id FROM tag g JOIN h ON g.parent=h.id) SELECT id FROM h))",
                    n = p.len()
                )
            };
            let fo = focus_sql("t");
            (name, format!("SELECT {ROW_COLS} {ROW_FROM} WHERE {cond} AND {sh} AND {fo} ORDER BY t.d_due IS NULL, t.d_due, t.d_sort"), "project", "manual")
        }
        "forecast" => return forecast(conn, a, now),
        "review" => {
            let eod = day_start(now) + days_ms(1);
            p.push(SqlV::Integer(eod));
            ("Review".into(), format!(
                "SELECT {ROW_COLS} {ROW_FROM} WHERE t.is_project=1 AND t.pstatus IN ('active','inactive') AND t.d_done=0 \
                 AND COALESCE(t.next_review,0) < ?1 AND {fo} ORDER BY t.next_review", fo = focus_sql("t")), "none", "manual")
        }
        "completed" => {
            let since = now - days_ms(a.get("days").and_then(|v| v.as_i64()).unwrap_or(30));
            p.push(SqlV::Integer(since));
            ("Completed".into(), format!("SELECT {ROW_COLS} {ROW_FROM} WHERE t.completed>=?1 AND {fo} ORDER BY t.completed DESC LIMIT 2000", fo = focus_sql("t")), "completed", "completed")
        }
        "search" => {
            let q = fts_query(s(a, "q").unwrap_or(""));
            if q.is_empty() {
                return Ok(json!({ "title": "Search", "groups": [] }));
            }
            p.push(SqlV::Text(q));
            ("Search".into(), format!(
                "SELECT {ROW_COLS} {ROW_FROM} WHERE t.rid IN (SELECT rowid FROM task_fts WHERE task_fts MATCH ?1 ORDER BY rank LIMIT 300) \
                 AND {fo} ORDER BY t.d_done, t.d_sort", fo = focus_sql("t")), "none", "manual")
        }
        "perspective" => {
            let pid = id.ok_or("missing id")?;
            let (name, spec): (String, String) = conn
                .query_row("SELECT name, spec FROM perspective WHERE id=?1", [pid], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(e)?;
            let spec: Value = serde_json::from_str(&spec).map_err(e)?;
            return run_spec(conn, &name, &spec, now);
        }
        "preview" => {
            let spec = a.get("spec").ok_or("missing spec")?;
            return run_spec(conn, "Preview", spec, now);
        }
        v => return Err(format!("unknown view '{v}'")),
    };
    let mut rows = read_rows(conn, &sql, &p, now)?;
    // Caller-chosen grouping/sorting (view options), validated against known keys.
    let group = s(a, "group").filter(|g| GROUP_KEYS.contains(g) && !(*g == "project" && matches!(view, "project" | "task"))).unwrap_or(group);
    let chosen_sort = s(a, "sort").filter(|x| SORT_KEYS.contains(x)).unwrap_or(sort);
    let mut sort = chosen_sort;
    // A project's tree flattens to its actions once grouped or sorted (action-group rows are containers).
    let flat = matches!(view, "project" | "task") && (group != "none" || sort != "manual");
    if flat {
        rows.retain(|r| r.v.get("ch").and_then(|v| v.as_i64()).unwrap_or(0) == 0);
        if sort == "manual" && matches!(group, "due" | "defer" | "planned" | "completed" | "added" | "modified") {
            sort = group; // within a date group, order by that date
        }
    }
    sort_rows(&mut rows, sort);
    let groups = if group == "none" {
        vec![json!({ "key": "", "title": "", "rows": rows.into_iter().map(|r| r.v).collect::<Vec<_>>() })]
    } else {
        group_rows(rows, group, now)
    };
    // The project's display time zone, for new items and date entry in this view.
    let tz: Option<String> = match (view, id) {
        ("project" | "task", Some(i)) => conn
            .query_row("SELECT z.tz FROM task t JOIN proj_tz z ON z.project=t.d_project WHERE t.id=?1", [i], |r| r.get(0))
            .optional()
            .map_err(e)?
            .flatten(),
        _ => None,
    };
    Ok(json!({ "title": title, "groups": groups, "flat": flat, "group": group, "sort": chosen_sort, "tz": tz }))
}

pub const GROUP_KEYS: &[&str] = &["none", "project", "tag", "due", "defer", "planned", "flagged", "completed", "added", "modified"];
pub const SORT_KEYS: &[&str] = &["manual", "due", "defer", "planned", "name", "flagged", "est", "added", "modified", "completed"];

fn run_spec(conn: &Connection, name: &str, spec: &Value, now: i64) -> R<Value> {
    let mut p = Vec::new();
    let filter = spec.get("filter").cloned().unwrap_or(Value::Null);
    let mut clause = compile(&filter, 0, now, &mut p)?;
    // Default to remaining items unless the rules mention availability.
    if !filter.to_string().contains("\"avail\"") {
        clause = format!("(t.d_done=0) AND {clause}");
    }
    if !filter.to_string().contains("\"kind\"") {
        clause = format!("t.is_project=0 AND {clause}");
    }
    let limit = spec.get("limit").and_then(|v| v.as_i64()).unwrap_or(2000).clamp(1, 5000);
    let sql = format!("SELECT {ROW_COLS} {ROW_FROM} WHERE {clause} AND {fo} ORDER BY t.d_sort LIMIT {limit}", fo = focus_sql("t"));
    let mut rows = read_rows(conn, &sql, &p, now)?;
    let sort = spec.get("sort").and_then(|v| v.as_str()).unwrap_or("manual");
    sort_rows(&mut rows, sort);
    let group = spec.get("group").and_then(|v| v.as_str()).unwrap_or("project");
    let groups = if group == "none" {
        vec![json!({ "key": "", "title": "", "rows": rows.into_iter().map(|r| r.v).collect::<Vec<_>>() })]
    } else {
        group_rows(rows, group, now)
    };
    Ok(json!({ "title": name, "groups": groups }))
}

/// Reminders for in-app notifications: items whose due date, planned date or defer date
/// (when it becomes available) falls in (from, to], plus custom alerts (`alerts`).
/// Ignores Focus. `kinds` picks which (default: due).
pub fn reminders(conn: &Connection, a: &Value) -> R<Value> {
    let from = a.get("from").and_then(|v| v.as_i64()).ok_or("missing from")?;
    let to = a.get("to").and_then(|v| v.as_i64()).ok_or("missing to")?;
    let want = |k: &str| a.get("kinds").and_then(|v| v.as_array()).map_or(k == "due", |ks| ks.iter().any(|x| x.as_str() == Some(k)));
    let mut parts = Vec::new();
    if want("due") {
        parts.push("SELECT 'due' k, t.d_due at, t.id FROM task t WHERE t.d_done=0 AND t.d_due>?1 AND t.d_due<=?2");
    }
    if want("planned") {
        parts.push("SELECT 'planned' k, t.planned at, t.id FROM task t WHERE t.d_done=0 AND t.is_project=0 AND t.planned>?1 AND t.planned<=?2");
    }
    if want("defer") {
        // Only actions that are really available then: not blocked, no open children.
        parts.push("SELECT 'defer' k, t.d_defer at, t.id FROM task t WHERE t.d_done=0 AND t.d_blocked=0 AND t.is_project=0 \
                    AND t.d_open_children=0 AND t.defer IS NOT NULL AND t.d_defer>?1 AND t.d_defer<=?2");
    }
    if want("alerts") {
        // Custom alerts (alerts.rs): relative to the due date, or at a fixed time.
        parts.push("SELECT 'alert' k, CASE WHEN json_extract(j.value,'$.before') IS NOT NULL THEN t.d_due - json_extract(j.value,'$.before') ELSE json_extract(j.value,'$.at') END at, t.id \
                    FROM task_alert a JOIN task t ON t.id=a.task, json_each(a.spec) j \
                    WHERE t.d_done=0 AND at>?1 AND at<=?2");
    }
    if parts.is_empty() {
        return Ok(json!({ "items": [] }));
    }
    let sql = format!(
        "SELECT r.k, r.at, t.id, t.name, t.is_project, p.name, (SELECT z.tz FROM proj_tz z WHERE z.project=t.d_project), t.d_due \
         FROM ({}) r JOIN task t ON t.id=r.id LEFT JOIN task p ON p.id=t.d_project AND p.id<>t.id ORDER BY r.at LIMIT 200",
        parts.join(" UNION ALL ")
    );
    let mut st = conn.prepare(&sql).map_err(e)?;
    let items: Vec<Value> = st
        .query_map(rusqlite::params![from, to], |r| {
            Ok(json!({ "kind": r.get::<_, String>(0)?, "at": r.get::<_, i64>(1)?, "id": r.get::<_, String>(2)?,
                       "name": r.get::<_, String>(3)?, "project": r.get::<_, bool>(4)?,
                       "in": r.get::<_, Option<String>>(5)?, "tz": r.get::<_, Option<String>>(6)?,
                       "due": r.get::<_, Option<i64>>(7)? }))
        })
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    Ok(json!({ "items": items }))
}

/// The forecast tag, if set and still there: (id, name).
pub fn forecast_tag(conn: &Connection) -> R<Option<(String, String)>> {
    conn.query_row(
        "SELECT g.id, g.name FROM pref p JOIN tag g ON g.id = json_extract(p.v, '$') WHERE p.k='forecastTag'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(e)
}

/// SQL condition: task `t` carries tag ?n or one of its subtags.
fn has_tag_tree(n: usize) -> String {
    format!(
        "EXISTS(SELECT 1 FROM task_tag x WHERE x.task=t.id AND x.tag IN (WITH RECURSIVE h(id) AS (SELECT ?{n} UNION SELECT g.id FROM tag g JOIN h ON g.parent=h.id) SELECT id FROM h))"
    )
}

/// Forecast for one day (default today): overdue (today only), due, the forecast tag
/// (today only, like OmniFocus), planned, and items becoming available.
pub(crate) fn forecast(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    let today = day_start(now);
    let day = a.get("day").and_then(|v| v.as_i64()).map(day_start).unwrap_or(today);
    let end = local_midnight(Local.timestamp_millis_opt(day).single().unwrap().date_naive() + Duration::days(1));
    let mut groups = Vec::new();
    let base = format!("t.d_done=0 AND t.is_project=0 AND {}", focus_sql("t"));
    let base = base.as_str();
    let ftag = if day == today { forecast_tag(conn)? } else { None };
    // Items with the forecast tag show in their own section, so the date sections skip them.
    let not_tagged = if ftag.is_some() { format!("NOT {}", has_tag_tree(3)) } else { "1".into() };
    let tag_param = SqlV::Text(ftag.as_ref().map(|t| t.0.clone()).unwrap_or_default());
    if day == today {
        let rows = read_rows(conn, &format!("SELECT {ROW_COLS} {ROW_FROM} WHERE {base} AND t.d_due<?1 ORDER BY t.d_due"), &[SqlV::Integer(today)], now)?;
        if !rows.is_empty() {
            groups.push(json!({ "key": "overdue", "title": "Past Due", "rows": rows.into_iter().map(|r| r.v).collect::<Vec<_>>() }));
        }
    }
    let due = read_rows(
        conn,
        &format!("SELECT {ROW_COLS} {ROW_FROM} WHERE {base} AND t.d_due>=?1 AND t.d_due<?2 ORDER BY t.d_due"),
        &[SqlV::Integer(day), SqlV::Integer(end)],
        now,
    )?;
    if !due.is_empty() {
        groups.push(json!({ "key": "due", "title": "Due", "rows": due.into_iter().map(|r| r.v).collect::<Vec<_>>() }));
    }
    if let Some((_, name)) = &ftag {
        // Not overdue or due today (those sections already show it), and not deferred past today.
        let rows = read_rows(
            conn,
            &format!(
                "SELECT {ROW_COLS} {ROW_FROM} WHERE {base} AND {} AND (t.d_due IS NULL OR t.d_due>=?2) \
                 AND (t.d_defer IS NULL OR t.d_defer<?2) AND ?1=?1 ORDER BY t.d_due IS NULL, t.d_due, t.d_sort",
                has_tag_tree(3)
            ),
            &[SqlV::Integer(day), SqlV::Integer(end), tag_param.clone()],
            now,
        )?;
        if !rows.is_empty() {
            groups.push(json!({ "key": "tagged", "title": name, "rows": rows.into_iter().map(|r| r.v).collect::<Vec<_>>() }));
        }
    }
    for (key, title, cond) in [
        ("planned", "Planned", "t.planned>=?1 AND t.planned<?2 AND (t.d_due IS NULL OR t.d_due<?1 OR t.d_due>=?2)"),
        ("defer", "Becoming Available", "t.defer>=?1 AND t.defer<?2 AND (t.d_due IS NULL OR t.d_due<?1 OR t.d_due>=?2)"),
    ] {
        let rows = read_rows(
            conn,
            &format!("SELECT {ROW_COLS} {ROW_FROM} WHERE {base} AND {cond} AND {not_tagged} AND ?3=?3 ORDER BY COALESCE(t.d_due,t.planned,t.defer)"),
            &[SqlV::Integer(day), SqlV::Integer(end), tag_param.clone()],
            now,
        )?;
        if !rows.is_empty() {
            groups.push(json!({ "key": key, "title": title, "rows": rows.into_iter().map(|r| r.v).collect::<Vec<_>>() }));
        }
    }
    let events = crate::calendar::day_events(conn, day, end)?;
    Ok(json!({ "title": fmt_day(day, today), "day": day, "groups": groups, "events": events, "strip": forecast_strip(conn, now)?,
               "forecastTag": ftag.map(|(id, name)| json!({ "id": id, "name": name })) }))
}

/// Per-day due/planned counts for the forecast date strip (past-due + next 14 days).
pub fn forecast_strip(conn: &Connection, now: i64) -> R<Value> {
    let today = day_start(now);
    let t = Local.timestamp_millis_opt(today).single().unwrap().date_naive();
    let bounds: Vec<i64> = (0..=15).map(|i| local_midnight(t + Duration::days(i))).collect();
    let overdue: i64 = conn
        .query_row(&format!("SELECT count(*) FROM task t WHERE t.d_done=0 AND t.is_project=0 AND t.d_due<?1 AND {}", focus_sql("t")), [today], |r| r.get(0))
        .map_err(e)?;
    let mut counts = vec![(0i64, 0i64); 15];
    let mut st = conn
        .prepare_cached(&format!(
            "SELECT COALESCE(t.d_due, t.planned), t.d_due IS NOT NULL FROM task t WHERE t.d_done=0 AND t.is_project=0 \
             AND ((t.d_due>=?1 AND t.d_due<?2) OR (t.planned>=?1 AND t.planned<?2)) AND {}",
            focus_sql("t")
        ))
        .map_err(e)?;
    let it = st.query_map([today, bounds[15]], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?))).map_err(e)?;
    for x in it {
        let (ms, is_due) = x.map_err(e)?;
        if let Some(i) = bounds.windows(2).position(|w| ms >= w[0] && ms < w[1]) {
            if is_due { counts[i].0 += 1 } else { counts[i].1 += 1 }
        }
    }
    let ev = crate::calendar::day_counts(conn, &bounds)?;
    // Today also counts items with the forecast tag that aren't already counted as due.
    let tagged: i64 = match forecast_tag(conn)? {
        Some((tag, _)) => conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM task t WHERE t.d_done=0 AND t.is_project=0 AND {} AND (t.d_due IS NULL OR t.d_due>=?2) \
                     AND (t.d_defer IS NULL OR t.d_defer<?2) AND (t.planned IS NULL OR t.planned<?1 OR t.planned>=?2) AND ?1=?1 AND {}",
                    has_tag_tree(3),
                    focus_sql("t")
                ),
                rusqlite::params![today, bounds[1], tag],
                |r| r.get(0),
            )
            .map_err(e)?,
        None => 0,
    };
    let days: Vec<Value> = (0..15)
        .map(|i| {
            let d = t + Duration::days(i as i64);
            json!({ "day": bounds[i], "dow": d.format("%a").to_string(), "dom": d.day(), "due": counts[i].0,
                    "planned": counts[i].1 + if i == 0 { tagged } else { 0 }, "ev": ev[i] })
        })
        .collect();
    Ok(json!({ "overdue": overdue, "days": days }))
}

/// Home screen counts + perspective list.
pub fn home(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    // The app badge counts everything, whatever this device is focused on.
    let unfocused = a.get("unfocused").and_then(|v| v.as_bool()).unwrap_or(false);
    let fo = if unfocused { "1".to_string() } else { focus_sql("t") };
    let today = day_start(now);
    let soon = now + 2 * 86_400_000;
    let eod = today + 86_400_000;
    let (inbox, flagged, overdue, due_today, review): (i64, i64, i64, i64, i64) = conn
        .query_row(
            &format!("SELECT
              (SELECT count(*) FROM task t WHERE inbox=1 AND is_project=0 AND d_done=0),
              (SELECT count(*) FROM task t WHERE d_flagged=1 AND is_project=0 AND d_done=0 AND d_blocked=0 AND (d_defer IS NULL OR d_defer<=?1) AND {fo}),
              (SELECT count(*) FROM task t WHERE d_done=0 AND is_project=0 AND d_due<?1 AND {fo}),
              (SELECT count(*) FROM task t WHERE d_done=0 AND is_project=0 AND d_due>=?1 AND d_due<?2 AND {fo}),
              (SELECT count(*) FROM task t WHERE is_project=1 AND pstatus IN ('active','inactive') AND d_done=0 AND COALESCE(next_review,0)<?3 AND {fo})"),
            rusqlite::params![now, soon, eod],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(e)?;
    let mut st = conn.prepare_cached("SELECT id,name,icon FROM perspective ORDER BY rank").map_err(e)?;
    let persp: Vec<Value> = st
        .query_map([], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "icon": r.get::<_, String>(2)? })))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    let focus = focus_get(conn)?["items"].clone();
    Ok(json!({
        "inbox": inbox, "flagged": flagged, "overdue": overdue, "dueSoon": due_today,
        "review": review, "perspectives": persp, "focus": focus
    }))
}

/// Folder/project tree with per-project counts, computed in one aggregate pass.
pub fn projects(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    let show_done = a.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
    // `unfocused: true` ignores Focus (the focus picker and folder management need everything).
    let unfocused = a.get("unfocused").and_then(|v| v.as_bool()).unwrap_or(false);
    let focusing = !unfocused && conn.query_row("SELECT EXISTS(SELECT 1 FROM temp.focus)", [], |r| r.get::<_, bool>(0)).map_err(e)?;
    let mut fs = conn.prepare_cached("SELECT id,parent,name,dropped IS NOT NULL FROM folder ORDER BY rank").map_err(e)?;
    let mut folders: Vec<Value> = fs
        .query_map([], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "parent": r.get::<_, Option<String>>(1)?, "name": r.get::<_, String>(2)?, "dropped": r.get::<_, bool>(3)? })))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    let mut ps = conn
        .prepare_cached(&format!(
            "SELECT p.id, p.folder, p.name, p.pstatus, p.seq, p.singleton, p.d_flagged, p.d_due, p.d_defer, p.next_review,
               COALESCE(c.avail,0), COALESCE(c.remaining,0), COALESCE(c.overdue,0), COALESCE(c.flagged,0), p.d_done, p.completed
             FROM task p LEFT JOIN (
               SELECT d_project,
                 sum(d_done=0 AND d_blocked=0 AND (d_defer IS NULL OR d_defer<=?1) AND d_open_children=0) avail,
                 sum(d_done=0) remaining,
                 sum(d_done=0 AND d_due<?1) overdue,
                 sum(d_done=0 AND d_flagged=1) flagged
               FROM task WHERE is_project=0 AND d_project IS NOT NULL GROUP BY d_project) c ON c.d_project=p.id
             WHERE p.is_project=1 AND (?2 OR p.d_done=0) AND (?3 OR {fo}) ORDER BY p.rank",
            fo = focus_sql("p")
        ))
        .map_err(e)?;
    let projects: Vec<Value> = ps
        .query_map(rusqlite::params![now, show_done, unfocused], |r| {
            Ok(json!({
                "id": r.get::<_, String>(0)?, "folder": r.get::<_, Option<String>>(1)?, "name": r.get::<_, String>(2)?,
                "ps": r.get::<_, Option<String>>(3)?.unwrap_or_else(|| "active".into()),
                "sq": r.get::<_, bool>(4)?, "sl": r.get::<_, bool>(5)?, "f": r.get::<_, bool>(6)?,
                "du": r.get::<_, Option<i64>>(7)?, "df": r.get::<_, Option<i64>>(8)?, "nr": r.get::<_, Option<i64>>(9)?,
                "av": r.get::<_, i64>(10)?, "rm": r.get::<_, i64>(11)?, "od": r.get::<_, i64>(12)?, "fl": r.get::<_, i64>(13)?,
                "done": r.get::<_, bool>(14)?
            }))
        })
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    if focusing {
        // Keep only folders on the path to a focused project.
        let parent: std::collections::HashMap<String, Option<String>> = folders
            .iter()
            .map(|f| (f["id"].as_str().unwrap_or("").to_string(), f["parent"].as_str().map(String::from)))
            .collect();
        let mut keep = std::collections::HashSet::new();
        for p in &projects {
            let mut cur = p["folder"].as_str().map(String::from);
            while let Some(f) = cur {
                if !keep.insert(f.clone()) {
                    break;
                }
                cur = parent.get(&f).cloned().flatten();
            }
        }
        folders.retain(|f| keep.contains(f["id"].as_str().unwrap_or("")));
    }
    Ok(json!({ "folders": folders, "projects": projects, "focus": focusing }))
}

pub fn tags(conn: &Connection, now: i64) -> R<Value> {
    let mut st = conn
        .prepare_cached(&format!(
            "SELECT g.id, g.parent, g.name, g.status,
               (SELECT count(*) FROM task_tag x JOIN task t ON t.id=x.task WHERE x.tag=g.id AND t.d_done=0 AND t.d_blocked=0 AND (t.d_defer IS NULL OR t.d_defer<=?1) AND {fo}),
               (SELECT count(*) FROM task_tag x JOIN task t ON t.id=x.task WHERE x.tag=g.id AND t.d_done=0 AND {fo})
             FROM tag g ORDER BY g.rank",
            fo = focus_sql("t")
        ))
        .map_err(e)?;
    let tags: Vec<Value> = st
        .query_map([now], |r| {
            Ok(json!({ "id": r.get::<_, String>(0)?, "parent": r.get::<_, Option<String>>(1)?, "name": r.get::<_, String>(2)?,
                       "status": r.get::<_, String>(3)?, "av": r.get::<_, i64>(4)?, "rm": r.get::<_, i64>(5)? }))
        })
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    let untagged: i64 = conn
        .query_row(&format!("SELECT count(*) FROM task t WHERE t.d_done=0 AND t.is_project=0 AND t.inbox=0 AND NOT EXISTS(SELECT 1 FROM task_tag x WHERE x.task=t.id) AND {}", focus_sql("t")), [], |r| r.get(0))
        .map_err(e)?;
    Ok(json!({ "tags": tags, "untagged": untagged }))
}

/// Full detail for the inspector.
pub fn task_detail(conn: &Connection, id: &str) -> R<Value> {
    let mut v = conn
        .query_row(
            "SELECT t.id,t.parent,t.folder,t.is_project,t.inbox,t.name,t.note,t.added,t.modified,t.defer,t.due,t.planned,
                    t.completed,t.dropped,t.flagged,t.est,t.seq,t.singleton,t.cbc,t.rrule,t.rmethod,t.pstatus,t.review_every,
                    t.last_review,t.next_review,t.d_project,t.d_defer,t.d_due,t.d_flagged,t.d_blocked,t.d_done,
                    p.name, par.name, f.name, t.d_children
             FROM task t LEFT JOIN task p ON p.id=t.d_project LEFT JOIN task par ON par.id=t.parent LEFT JOIN folder f ON f.id=t.folder
             WHERE t.id=?1",
            [id],
            |r| {
                Ok(json!({
                    "id": r.get::<_, String>(0)?, "parent": r.get::<_, Option<String>>(1)?, "folder": r.get::<_, Option<String>>(2)?,
                    "is_project": r.get::<_, bool>(3)?, "inbox": r.get::<_, bool>(4)?, "name": r.get::<_, String>(5)?,
                    "note": r.get::<_, String>(6)?, "added": r.get::<_, i64>(7)?, "modified": r.get::<_, i64>(8)?,
                    "defer": r.get::<_, Option<i64>>(9)?, "due": r.get::<_, Option<i64>>(10)?, "planned": r.get::<_, Option<i64>>(11)?,
                    "completed": r.get::<_, Option<i64>>(12)?, "dropped": r.get::<_, Option<i64>>(13)?, "flagged": r.get::<_, bool>(14)?,
                    "est": r.get::<_, Option<i64>>(15)?, "seq": r.get::<_, bool>(16)?, "singleton": r.get::<_, bool>(17)?,
                    "cbc": r.get::<_, bool>(18)?, "rrule": r.get::<_, Option<String>>(19)?, "rmethod": r.get::<_, Option<String>>(20)?,
                    "pstatus": r.get::<_, Option<String>>(21)?, "review_every": r.get::<_, Option<String>>(22)?,
                    "last_review": r.get::<_, Option<i64>>(23)?, "next_review": r.get::<_, Option<i64>>(24)?,
                    "project": r.get::<_, Option<String>>(25)?, "eff_defer": r.get::<_, Option<i64>>(26)?,
                    "eff_due": r.get::<_, Option<i64>>(27)?, "eff_flagged": r.get::<_, bool>(28)?, "blocked": r.get::<_, bool>(29)?,
                    "done": r.get::<_, bool>(30)?, "project_name": r.get::<_, Option<String>>(31)?,
                    "parent_name": r.get::<_, Option<String>>(32)?, "folder_name": r.get::<_, Option<String>>(33)?,
                    "children": r.get::<_, i64>(34)?
                }))
            },
        )
        .map_err(e)?;
    let tz: Option<String> = conn
        .query_row("SELECT z.tz FROM task t JOIN proj_tz z ON z.project=t.d_project WHERE t.id=?1", [id], |r| r.get(0))
        .optional()
        .map_err(e)?
        .flatten();
    v["tz"] = json!(tz);
    let rt: Option<String> = conn.query_row("SELECT rt FROM task WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
    v["rich"] = crate::richtext::to_json(v["note"].as_str().unwrap_or(""), rt.as_deref()).unwrap_or(Value::Null);
    let mut st = conn
        .prepare_cached("SELECT g.id, g.name FROM task_tag x JOIN tag g ON g.id=x.tag WHERE x.task=?1 ORDER BY x.rank_task")
        .map_err(e)?;
    let tags: Vec<Value> = st
        .query_map([id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)? })))
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    v["tags"] = Value::Array(tags);
    v["attachments"] = crate::attach::list(conn, &json!({ "task": id }))?;
    v["alerts"] = crate::alerts::get(conn, id)?;
    if let Some(rr) = v["rrule"].as_str() {
        v["repeat_text"] = json!(crate::repeat::describe(rr, v["rmethod"].as_str().unwrap_or("fixed")));
    }
    Ok(v)
}

/// Destinations for "move to" pickers: projects (with folder path) and action groups.
pub fn destinations(conn: &Connection, a: &Value) -> R<Value> {
    let q = s(a, "q").unwrap_or("").to_lowercase();
    let mut st = conn
        .prepare_cached(
            "SELECT t.id, t.name, t.is_project, COALESCE(p.name,''), t.d_depth FROM task t LEFT JOIN task p ON p.id=t.d_project \
             WHERE t.d_done=0 AND (t.is_project=1 OR (t.d_children>0 AND t.inbox=0) OR (?1 != '' AND t.inbox=0)) \
             ORDER BY t.is_project DESC, t.d_sort LIMIT 2000",
        )
        .map_err(e)?;
    let rows: Vec<Value> = st
        .query_map([&q], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?, r.get::<_, String>(3)?))
        })
        .map_err(e)?
        .filter_map(|x| x.ok())
        .filter(|(_, n, _, p)| q.is_empty() || n.to_lowercase().contains(&q) || p.to_lowercase().contains(&q))
        .map(|(id, n, ip, p)| json!({ "id": id, "name": n, "ip": ip, "p": p }))
        .collect();
    Ok(Value::Array(rows))
}
