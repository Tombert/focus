//! Imported calendars: stored locally (like OmniFocus, they are not part of the
//! sync database), expanded into `cal_event` occurrences for the Forecast.

use crate::ics;
use crate::ops::{self, e, Effect, R};
use crate::util::{new_id, now_ms};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

const DAY: i64 = 86_400_000;
const WIN_BACK: i64 = 30 * DAY;
const WIN_AHEAD: i64 = 400 * DAY;
/// Re-expand from the stored source once the window has slid this far.
const REFRESH_AFTER: i64 = 30 * DAY;
pub const COLORS: &[&str] = &["blue", "green", "purple", "tan", "lime", "red", "soon", "flag"];

fn setting_hour(conn: &Connection, k: &str, d: u32) -> u32 {
    conn.query_row("SELECT v FROM settings WHERE k=?1", [k], |r| r.get::<_, String>(0))
        .ok()
        .and_then(|v| v.trim_matches('"').parse().ok())
        .filter(|h: &u32| *h < 24)
        .unwrap_or(d)
}

pub(crate) fn expand_into(conn: &Connection, id: i64, src: &str, now: i64) -> R<ics::Calendar> {
    let (dh, fh) = (setting_hour(conn, "due.hour", 17), setting_hour(conn, "defer.hour", 0));
    let cal = ics::expand(src, now - WIN_BACK, now + WIN_AHEAD, dh, fh)?;
    conn.execute("DELETE FROM cal_event WHERE cal=?1", [id]).map_err(e)?;
    let mut st = conn
        .prepare_cached("INSERT INTO cal_event(cal,uid,start,end,all_day,title,location,note) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)")
        .map_err(e)?;
    for o in &cal.occs {
        st.execute(params![id, o.uid, o.start, o.end, o.all_day, o.title, o.location, o.note]).map_err(e)?;
    }
    conn.execute(
        "UPDATE calendar SET masters=?2, todos=?3, win_from=?4, win_to=?5 WHERE id=?1",
        params![id, cal.masters as i64, cal.todos.iter().filter(|t| !t.done).count() as i64, now - WIN_BACK, now + WIN_AHEAD],
    )
    .map_err(e)?;
    Ok(cal)
}

fn pending_todos(conn: &Connection, cal: &ics::Calendar) -> R<usize> {
    let mut st = conn
        .prepare_cached("SELECT 1 FROM ics_todo m JOIN task t ON t.id=m.task WHERE m.uid=?1")
        .map_err(e)?;
    let mut n = 0;
    for t in cal.todos.iter().filter(|t| !t.done) {
        if t.uid.is_empty() || !st.exists([&t.uid]).map_err(e)? {
            n += 1;
        }
    }
    Ok(n)
}

pub fn content_hash(src: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(src.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Import (or re-import, matched by name) a calendar file.
pub fn import(conn: &Connection, a: &Value) -> R<Value> {
    let text = a.get("text").and_then(|v| v.as_str()).ok_or("missing text")?;
    let now = now_ms();
    // Parse first so a bad file changes nothing.
    let probe = ics::expand(text, now, now, 17, 0)?;
    let name = probe
        .name
        .clone()
        .or_else(|| a.get("name").and_then(|v| v.as_str()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "Calendar".into());
    let existing: Option<i64> = conn.query_row("SELECT id FROM calendar WHERE name=?1", [&name], |r| r.get(0)).optional().map_err(e)?;
    let id = match existing {
        Some(id) => {
            conn.execute(
                "UPDATE calendar SET src=?2, imported=?3, hash=?4, modified=?3, dirty=1 WHERE id=?1",
                params![id, text, now, content_hash(text)],
            )
            .map_err(e)?;
            id
        }
        None => {
            let n: i64 = conn.query_row("SELECT count(*) FROM calendar", [], |r| r.get(0)).map_err(e)?;
            conn.execute(
                "INSERT INTO calendar(name,color,visible,src,imported,uid,modified,hash,dirty) VALUES(?1,?2,1,?3,?4,?5,?4,?6,1)",
                params![name, COLORS[n as usize % COLORS.len()], text, now, new_id(), content_hash(text)],
            )
            .map_err(e)?;
            conn.last_insert_rowid()
        }
    };
    let cal = expand_into(conn, id, text, now)?;
    Ok(json!({
        "id": id, "name": name, "replaced": existing.is_some(),
        "events": cal.masters, "occurrences": cal.occs.len(), "todos": pending_todos(conn, &cal)?,
    }))
}

/// Slide stale expansion windows forward (on open).
pub fn refresh_stale(conn: &Connection, now: i64) -> R<()> {
    let stale: Vec<(i64, String)> = {
        let mut st = conn.prepare("SELECT id, src FROM calendar WHERE win_from < ?1").map_err(e)?;
        let rows = st.query_map([now - WIN_BACK - REFRESH_AFTER], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    for (id, src) in stale {
        expand_into(conn, id, &src, now)?;
    }
    Ok(())
}

pub fn list(conn: &Connection) -> R<Value> {
    let mut st = conn
        .prepare_cached(
            "SELECT c.id, c.name, c.color, c.visible, c.masters, c.todos, c.imported,
                    (SELECT count(*) FROM cal_event e WHERE e.cal=c.id) FROM calendar c ORDER BY c.name COLLATE NOCASE",
        )
        .map_err(e)?;
    let rows = st
        .query_map([], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "name": r.get::<_, String>(1)?, "color": r.get::<_, String>(2)?,
                       "visible": r.get::<_, bool>(3)?, "events": r.get::<_, i64>(4)?, "todos": r.get::<_, i64>(5)?,
                       "imported": r.get::<_, i64>(6)?, "occurrences": r.get::<_, i64>(7)? }))
        })
        .map_err(e)?;
    Ok(Value::Array(rows.collect::<Result<_, _>>().map_err(e)?))
}

pub fn update(conn: &Connection, a: &Value) -> R<Value> {
    let id = a.get("id").and_then(|v| v.as_i64()).ok_or("missing id")?;
    conn.execute("UPDATE calendar SET modified=?2, dirty=1 WHERE id=?1", params![id, now_ms()]).map_err(e)?;
    if let Some(n) = a.get("name").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()) {
        conn.execute("UPDATE calendar SET name=?2 WHERE id=?1", params![id, n]).map_err(e)?;
    }
    if let Some(v) = a.get("visible").and_then(|v| v.as_bool()) {
        conn.execute("UPDATE calendar SET visible=?2 WHERE id=?1", params![id, v]).map_err(e)?;
    }
    if let Some(c) = a.get("color").and_then(|v| v.as_str()).filter(|c| COLORS.contains(c)) {
        conn.execute("UPDATE calendar SET color=?2 WHERE id=?1", params![id, c]).map_err(e)?;
    }
    Ok(Value::Null)
}

pub fn delete(conn: &Connection, a: &Value) -> R<Value> {
    let id = a.get("id").and_then(|v| v.as_i64()).ok_or("missing id")?;
    conn.execute(
        "INSERT OR REPLACE INTO cal_deleted(uid, at) SELECT uid, ?2 FROM calendar WHERE id=?1 AND uid IS NOT NULL",
        params![id, now_ms()],
    )
    .map_err(e)?;
    conn.execute("DELETE FROM cal_event WHERE cal=?1", [id]).map_err(e)?;
    conn.execute("DELETE FROM calendar WHERE id=?1", [id]).map_err(e)?;
    Ok(Value::Null)
}

/// Create Inbox actions from the calendar's open to-dos (skipping ones already imported).
pub fn import_todos(conn: &Connection, a: &Value) -> R<Effect> {
    let id = a.get("id").and_then(|v| v.as_i64()).ok_or("missing id")?;
    let src: String = conn.query_row("SELECT src FROM calendar WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
    let (dh, fh) = (setting_hour(conn, "due.hour", 17), setting_hour(conn, "defer.hour", 0));
    let now = now_ms();
    let cal = ics::expand(&src, now, now, dh, fh)?;
    let mut created = Vec::new();
    for t in cal.todos.iter().filter(|t| !t.done) {
        let seen: bool = !t.uid.is_empty()
            && conn
                .query_row("SELECT EXISTS(SELECT 1 FROM ics_todo m JOIN task k ON k.id=m.task WHERE m.uid=?1)", [&t.uid], |r| r.get(0))
                .map_err(e)?;
        if seen {
            continue;
        }
        let mut tag_ids = Vec::new();
        for name in &t.tags {
            let found: Option<String> = conn
                .query_row("SELECT id FROM tag WHERE name=?1 COLLATE NOCASE ORDER BY parent IS NOT NULL LIMIT 1", [name], |r| r.get(0))
                .optional()
                .map_err(e)?;
            let tid = match found {
                Some(x) => x,
                None => ops::tag_create(conn, &json!({ "name": name }))?.result["id"].as_str().unwrap_or_default().to_string(),
            };
            tag_ids.push(tid);
        }
        let r = ops::task_create(
            conn,
            &json!({ "name": t.title, "note": t.note, "due": t.due, "defer": t.defer, "flagged": t.flagged, "tags": tag_ids }),
        )?;
        let tid = r.result["id"].as_str().unwrap_or_default().to_string();
        if let Some(rr) = &t.rrule {
            if crate::repeat::parse(rr).is_some() {
                conn.execute("UPDATE task SET rrule=?2, rmethod='fixed' WHERE id=?1", params![tid, rr]).map_err(e)?;
            }
        }
        if !t.uid.is_empty() {
            conn.execute("INSERT OR REPLACE INTO ics_todo(uid, task) VALUES(?1, ?2)", params![t.uid, tid]).map_err(e)?;
        }
        created.push(tid);
    }
    conn.execute("UPDATE calendar SET todos=0 WHERE id=?1", [id]).map_err(e)?;
    let n = created.len();
    Ok(Effect::tasks(created, json!({ "created": n })))
}

/// Visible events overlapping [from, to), all-day first.
pub fn day_events(conn: &Connection, from: i64, to: i64) -> R<Vec<Value>> {
    let mut st = conn
        .prepare_cached(
            "SELECT e.rowid, e.title, e.start, e.end, e.all_day, e.location, e.note, c.color, c.name
             FROM cal_event e JOIN calendar c ON c.id=e.cal
             WHERE c.visible=1 AND e.start<?2 AND (e.end>?1 OR e.start>=?1)
             ORDER BY e.all_day DESC, e.start, e.end",
        )
        .map_err(e)?;
    let rows = st
        .query_map([from, to], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "t": r.get::<_, String>(1)?, "s": r.get::<_, i64>(2)?, "e": r.get::<_, i64>(3)?,
                       "ad": r.get::<_, bool>(4)?, "loc": r.get::<_, String>(5)?, "no": r.get::<_, String>(6)?,
                       "c": r.get::<_, String>(7)?, "cal": r.get::<_, String>(8)? }))
        })
        .map_err(e)?;
    rows.collect::<Result<_, _>>().map_err(e)
}

/// Event counts per day for consecutive day bounds (bounds.len() - 1 days).
pub fn day_counts(conn: &Connection, bounds: &[i64]) -> R<Vec<i64>> {
    let mut counts = vec![0i64; bounds.len().saturating_sub(1)];
    let (Some(&lo), Some(&hi)) = (bounds.first(), bounds.last()) else { return Ok(counts) };
    let mut st = conn
        .prepare_cached(
            "SELECT e.start, e.end FROM cal_event e JOIN calendar c ON c.id=e.cal
             WHERE c.visible=1 AND e.start<?2 AND (e.end>?1 OR e.start>=?1)",
        )
        .map_err(e)?;
    let it = st.query_map([lo, hi], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))).map_err(e)?;
    for x in it {
        let (s, en) = x.map_err(e)?;
        for (i, w) in bounds.windows(2).enumerate() {
            if s < w[1] && (en > w[0] || s >= w[0]) {
                counts[i] += 1;
            }
        }
    }
    Ok(counts)
}
