//! CSV export, with OmniFocus's export columns plus a few of Focus's own. Dates are written
//! as "YYYY-MM-DD HH:MM" wall-clock time in the project's time zone (else the device's).

use crate::ops::{e, R};
use crate::taskpaper::{tag_path, to_wall};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

const HEADER: &[&str] = &[
    "Task ID", "Type", "Name", "Status", "Project", "Folder", "Tags", "Start Date", "Due Date", "Planned Date",
    "Completion Date", "Duration", "Flagged", "Repeat", "Notes",
];

fn field(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

struct Ctx<'a> {
    conn: &'a Connection,
    all: bool,
    out: String,
    rows: usize,
}

fn folder_path(conn: &Connection, id: Option<String>) -> R<String> {
    let mut parts = Vec::new();
    let mut cur = id;
    while let Some(f) = cur {
        let (name, parent): (String, Option<String>) =
            conn.query_row("SELECT name, parent FROM folder WHERE id=?1", [&f], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
        parts.push(name);
        cur = parent;
        if parts.len() > 32 {
            break;
        }
    }
    parts.reverse();
    Ok(parts.join(" : "))
}

fn write(c: &mut Ctx, id: &str, num: &str) -> R<()> {
    type Row = (bool, String, String, Option<i64>, Option<i64>, Option<i64>, Option<i64>, Option<i64>, bool, Option<i64>,
                Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, bool, bool, Option<String>);
    let r: Row = c
        .conn
        .query_row(
            "SELECT t.is_project, t.name, t.note, t.defer, t.due, t.planned, t.completed, t.dropped, t.d_flagged, t.est,
                    t.rrule, t.pstatus, p.name, (SELECT z.tz FROM proj_tz z WHERE z.project=t.d_project),
                    COALESCE(t.folder, p.folder), EXISTS(SELECT 1 FROM task k WHERE k.parent=t.id), t.inbox, t.rmethod
             FROM task t LEFT JOIN task p ON p.id=t.d_project AND p.id<>t.id WHERE t.id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?,
                    r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?, r.get(14)?, r.get(15)?, r.get(16)?, r.get(17)?)),
        )
        .map_err(e)?;
    let (is_project, name, note, defer, due, planned, completed, dropped, flagged, est, rrule, pstatus, project, tz, folder, kids, inbox, rmethod) = r;
    let date = |ms: Option<i64>| ms.map(|m| to_wall(m, tz.as_deref()).format("%Y-%m-%d %H:%M").to_string()).unwrap_or_default();
    let typ = if is_project { "Project" } else if kids { "Action Group" } else if inbox { "Inbox" } else { "Action" };
    let status = if completed.is_some() {
        "Completed"
    } else if dropped.is_some() {
        "Dropped"
    } else if is_project {
        match pstatus.as_deref() {
            Some("inactive") => "On Hold",
            Some("dropped") => "Dropped",
            Some("done") => "Completed",
            _ => "Active",
        }
    } else {
        "Active"
    };
    let tags: Vec<String> = {
        let mut st = c.conn.prepare_cached("SELECT tag FROM task_tag WHERE task=?1 ORDER BY rank_task").map_err(e)?;
        let ids: Vec<String> = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        ids.iter().map(|t| tag_path(c.conn, t)).collect::<R<_>>()?
    };
    let repeat = rrule.map(|r| match rmethod.as_deref() {
        Some(m) if m != "fixed" => format!("{r} ({m})"),
        _ => r,
    });
    let cols = [
        num.to_string(), typ.into(), name, status.into(),
        if is_project { String::new() } else { project.unwrap_or_default() },
        folder_path(c.conn, folder)?, tags.join(", "), date(defer), date(due), date(planned), date(completed),
        est.map(|m| format!("{m}m")).unwrap_or_default(), if flagged { "1".into() } else { "0".into() },
        repeat.unwrap_or_default(), note,
    ];
    c.out.push_str(&cols.iter().map(|s| field(s)).collect::<Vec<_>>().join(","));
    c.out.push_str("\r\n");
    c.rows += 1;
    let children: Vec<String> = {
        let mut st = c
            .conn
            .prepare_cached("SELECT id FROM task WHERE parent=?1 AND (?2 OR (completed IS NULL AND dropped IS NULL)) ORDER BY rank, id")
            .map_err(e)?;
        let v = st.query_map(rusqlite::params![id, c.all], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for (i, k) in children.iter().enumerate() {
        write(c, k, &format!("{num}.{}", i + 1))?;
    }
    Ok(())
}

/// `export.csv {ids?, all?}` → `{text, rows}`. With `ids`, those items and everything under
/// them; without, the whole database (inbox, then projects). `all` includes completed and
/// dropped items under the exported ones.
pub fn export(conn: &Connection, a: &Value) -> R<Value> {
    let all = a.get("all").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut ids: Vec<String> = a
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    if ids.is_empty() {
        let mut st = conn
            .prepare(
                "SELECT id FROM task WHERE parent IS NULL AND (?1 OR (completed IS NULL AND dropped IS NULL))
                 ORDER BY is_project, (SELECT f.rank FROM folder f WHERE f.id=task.folder), rank, id",
            )
            .map_err(e)?;
        ids = st.query_map([all], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    }
    // Skip items already included under another exported item.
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
    let roots: Vec<&String> = ids.iter().filter(|i| !under_another(i).unwrap_or(true)).collect();
    let mut c = Ctx { conn, all, out: String::new(), rows: 0 };
    c.out.push_str(&HEADER.join(","));
    c.out.push_str("\r\n");
    for (i, id) in roots.iter().enumerate() {
        write(&mut c, id, &(i + 1).to_string())?;
    }
    Ok(json!({ "text": c.out, "rows": c.rows }))
}
