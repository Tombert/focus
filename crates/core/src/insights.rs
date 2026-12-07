//! Review insights: what the data says about the system, shown at the top of Review.
//!
//! - **Stalled projects**: active, with remaining actions, but nothing completed or changed
//!   in them for three weeks.
//! - **Nothing to do next**: active projects whose remaining actions are all deferred or
//!   blocked, and active projects with nothing left (complete or drop them?).
//! - **Keeps getting pushed**: open actions whose defer or due date was moved later three or
//!   more times (from item history, so this fills in as history builds up).
//! - **Untouched**: open actions not changed in two months.
//! - **Inbox**: how many items, and how old the oldest is.
//! - **Completed per week** for the last eight weeks, and how timed work compares with
//!   estimates (planning.rs).

use crate::ops::{e, R};
use chrono::{Datelike, Duration, Local, TimeZone};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::HashMap;

const DAY: i64 = 86_400_000;
const STALLED_DAYS: i64 = 21;
const STALE_DAYS: i64 = 60;
const PUSHES: i64 = 3;
const LIST: usize = 8;

pub fn insights(conn: &Connection, now: i64) -> R<Value> {
    let rows = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> R<Vec<Value>> {
        let mut st = conn.prepare(sql).map_err(e)?;
        let n = st.column_count();
        let names: Vec<String> = (0..n).map(|i| st.column_name(i).unwrap_or("").to_string()).collect();
        let v = st
            .query_map(p, |r| {
                let mut m = serde_json::Map::new();
                for (i, k) in names.iter().enumerate() {
                    let v: rusqlite::types::Value = r.get(i)?;
                    m.insert(k.clone(), match v {
                        rusqlite::types::Value::Integer(x) => json!(x),
                        rusqlite::types::Value::Real(x) => json!(x),
                        rusqlite::types::Value::Text(x) => json!(x),
                        _ => Value::Null,
                    });
                }
                Ok(Value::Object(m))
            })
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        Ok(v)
    };
    let active = "p.is_project=1 AND COALESCE(p.pstatus,'active')='active' AND p.d_done=0";
    // Last activity anywhere in a project: the latest change or completion of it or its items.
    let stalled = rows(
        &format!(
            "SELECT p.id, p.name, max(max(p.modified, COALESCE(p.completed,0)), COALESCE(max(max(t.modified, COALESCE(t.completed,0))),0)) AS last,
                    sum(t.d_done=0) AS remaining
             FROM task p JOIN task t ON t.d_project=p.id AND t.id<>p.id
             WHERE {active} GROUP BY p.id HAVING remaining>0 AND last < ?1 ORDER BY last LIMIT {LIST}"
        ),
        &[&(now - STALLED_DAYS * DAY)],
    )?;
    let stuck = rows(
        &format!(
            "SELECT p.id, p.name, sum(t.d_done=0 AND t.is_project=0 AND t.d_open_children=0) AS remaining,
                    min(CASE WHEN t.d_done=0 AND t.d_defer>?1 THEN t.d_defer END) AS next_defer
             FROM task p LEFT JOIN task t ON t.d_project=p.id AND t.id<>p.id
             WHERE {active} AND p.singleton=0
             GROUP BY p.id
             HAVING sum(t.d_done=0 AND t.is_project=0 AND t.d_open_children=0 AND t.d_blocked=0 AND (t.d_defer IS NULL OR t.d_defer<=?1))=0
                OR remaining IS NULL OR remaining=0
             ORDER BY remaining=0 DESC, p.name LIMIT {LIST}"
        ),
        &[&now],
    )?;
    let stale = rows(
        &format!(
            "SELECT t.id, t.name, t.modified, pr.name AS project FROM task t LEFT JOIN task pr ON pr.id=t.d_project
             WHERE t.d_done=0 AND t.is_project=0 AND t.d_open_children=0 AND t.modified<?1
               AND (pr.id IS NULL OR COALESCE(pr.pstatus,'active')='active')
             ORDER BY t.modified LIMIT {LIST}"
        ),
        &[&(now - STALE_DAYS * DAY)],
    )?;
    let stale_count: i64 = conn
        .query_row(
            "SELECT count(*) FROM task t LEFT JOIN task pr ON pr.id=t.d_project
             WHERE t.d_done=0 AND t.is_project=0 AND t.d_open_children=0 AND t.modified<?1
               AND (pr.id IS NULL OR COALESCE(pr.pstatus,'active')='active')",
            [now - STALE_DAYS * DAY],
            |r| r.get(0),
        )
        .map_err(e)?;

    // Pushed dates, from history: count each later defer/due than the version before.
    let mut pushes: HashMap<String, i64> = HashMap::new();
    {
        let mut st = conn
            .prepare(
                "SELECT h.task, json_extract(h.snap,'$.defer'), json_extract(h.snap,'$.due') FROM task_history h
                 JOIN task t ON t.id=h.task WHERE h.deleted=0 AND t.d_done=0 AND t.is_project=0
                 ORDER BY h.task, h.modified",
            )
            .map_err(e)?;
        let mut q = st.query([]).map_err(e)?;
        let mut prev: Option<(String, Option<i64>, Option<i64>)> = None;
        while let Some(r) = q.next().map_err(e)? {
            let (id, df, du): (String, Option<i64>, Option<i64>) = (r.get(0).map_err(e)?, r.get(1).map_err(e)?, r.get(2).map_err(e)?);
            if let Some((pid, pdf, pdu)) = &prev {
                if *pid == id {
                    let later = |a: &Option<i64>, b: &Option<i64>| matches!((a, b), (Some(a), Some(b)) if b > a);
                    if later(pdf, &df) || later(pdu, &du) {
                        *pushes.entry(id.clone()).or_default() += 1;
                    }
                }
            }
            prev = Some((id, df, du));
        }
    }
    let mut pushed: Vec<(String, i64)> = pushes.into_iter().filter(|(_, n)| *n >= PUSHES).collect();
    pushed.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let pushed: Vec<Value> = pushed
        .iter()
        .take(LIST)
        .filter_map(|(id, n)| {
            conn.query_row("SELECT t.name, pr.name FROM task t LEFT JOIN task pr ON pr.id=t.d_project WHERE t.id=?1", [id], |r| {
                Ok(json!({ "id": id, "name": r.get::<_, String>(0)?, "project": r.get::<_, Option<String>>(1)?, "times": n }))
            })
            .ok()
        })
        .collect();

    let (inbox, oldest): (i64, Option<i64>) = conn
        .query_row("SELECT count(*), min(added) FROM task WHERE inbox=1 AND d_done=0 AND is_project=0", [], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(e)?;

    // Completed actions per week (weeks start on Monday), oldest first; the last is this week.
    let today = Local.timestamp_millis_opt(now).single().ok_or("bad time")?.date_naive();
    let monday = today - Duration::days(today.weekday().num_days_from_monday() as i64);
    let mut weeks = Vec::new();
    for k in (0..8).rev() {
        let a = crate::query::local_midnight(monday - Duration::days(7 * k));
        let b = crate::query::local_midnight(monday - Duration::days(7 * k - 7));
        let n: i64 = conn
            .query_row("SELECT count(*) FROM task WHERE is_project=0 AND completed>=?1 AND completed<?2", [a, b], |r| r.get(0))
            .map_err(e)?;
        weeks.push(json!({ "start": a, "count": n }));
    }
    let (factor, ratios) = crate::planning::calibration(conn)?;
    let history_since: Option<i64> = conn.query_row("SELECT min(at) FROM task_history", [], |r| r.get(0)).map_err(e)?;
    Ok(json!({
        "stalled": stalled, "stalledDays": STALLED_DAYS,
        "stuck": stuck,
        "pushed": pushed, "historySince": history_since,
        "stale": stale, "staleCount": stale_count, "staleDays": STALE_DAYS,
        "inbox": { "count": inbox, "oldest": oldest },
        "weeks": weeks,
        "estimates": { "factor": factor, "timed": ratios.len() },
    }))
}
