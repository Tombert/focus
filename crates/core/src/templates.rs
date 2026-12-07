//! Project templates.
//!
//! A template is an ordinary project kept in a folder named "Templates" (on hold, so it
//! stays out of the way). Because it's plain OmniFocus data, templates sync to every
//! device and show up in OmniFocus too. Using one copies the project and everything in it:
//!
//! - `«placeholder»` text in names and notes is filled in with values asked for up front;
//! - dates move together, so the template's anchor date (the project's due date, else its
//!   defer date, else its earliest date) lands on the date chosen;
//! - completion is cleared, tags, notes, estimates, repeats and attachments come along.

use crate::ops::{e, s, Effect, R};
use crate::util::{new_id, now_ms, RANK_STEP};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

pub const FOLDER_NAME: &str = "Templates";

/// The Templates folder and its subfolders.
fn folder_ids(conn: &Connection) -> R<Vec<String>> {
    let mut st = conn
        .prepare_cached(
            "WITH RECURSIVE h(id) AS (SELECT id FROM folder WHERE lower(name)=lower(?1) AND dropped IS NULL
               UNION SELECT f.id FROM folder f JOIN h ON f.parent=h.id) SELECT id FROM h",
        )
        .map_err(e)?;
    let v = st.query_map([FOLDER_NAME], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    Ok(v)
}

fn templates_folder(conn: &Connection) -> R<String> {
    let hit: Option<String> = conn
        .query_row(
            "SELECT id FROM folder WHERE lower(name)=lower(?1) AND dropped IS NULL ORDER BY parent IS NOT NULL, rank LIMIT 1",
            [FOLDER_NAME],
            |r| r.get(0),
        )
        .optional()
        .map_err(e)?;
    match hit {
        Some(h) => Ok(h),
        None => {
            let r = crate::ops::folder_create(conn, &json!({ "name": FOLDER_NAME }))?;
            Ok(r.result["id"].as_str().ok_or("folder create failed")?.to_string())
        }
    }
}

pub fn list(conn: &Connection) -> R<Value> {
    let folders = folder_ids(conn)?;
    let mut out = Vec::new();
    let mut st = conn
        .prepare_cached("SELECT id, name FROM task WHERE is_project=1 AND folder=?1 AND completed IS NULL AND dropped IS NULL ORDER BY rank")
        .map_err(e)?;
    for f in &folders {
        for r in st.query_map([f], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)? }))).map_err(e)? {
            out.push(r.map_err(e)?);
        }
    }
    Ok(json!({ "templates": out, "folder": folders.first() }))
}

fn subtree(conn: &Connection, id: &str) -> R<Vec<String>> {
    let mut st = conn
        .prepare_cached("WITH RECURSIVE s(id) AS (SELECT ?1 UNION ALL SELECT t.id FROM task t JOIN s ON t.parent=s.id) SELECT id FROM s")
        .map_err(e)?;
    let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    Ok(v)
}

/// `«name»` placeholders in order of first appearance.
fn placeholders_in(text: &str, out: &mut Vec<String>, seen: &mut BTreeSet<String>) {
    let mut rest = text;
    while let Some(i) = rest.find('«') {
        let after = &rest[i + '«'.len_utf8()..];
        let Some(j) = after.find('»') else { break };
        let name = after[..j].trim();
        if !name.is_empty() && !name.contains('\n') && seen.insert(name.to_string()) {
            out.push(name.to_string());
        }
        rest = &after[j + '»'.len_utf8()..];
    }
}

fn fill(text: &str, values: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('«') {
        let after = &rest[i + '«'.len_utf8()..];
        match after.find('»') {
            Some(j) if values.contains_key(after[..j].trim()) => {
                out.push_str(&rest[..i]);
                out.push_str(&values[after[..j].trim()]);
                rest = &after[j + '»'.len_utf8()..];
            }
            _ => {
                out.push_str(&rest[..i + '«'.len_utf8()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The date a template's dates move with: (ms, "due" | "defer" | "first").
fn anchor(conn: &Connection, id: &str) -> R<Option<(i64, &'static str)>> {
    let (due, defer): (Option<i64>, Option<i64>) =
        conn.query_row("SELECT due, defer FROM task WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
    if let Some(d) = due {
        return Ok(Some((d, "due")));
    }
    if let Some(d) = defer {
        return Ok(Some((d, "defer")));
    }
    let mut first: Option<i64> = None;
    for t in subtree(conn, id)? {
        let (a, b, c): (Option<i64>, Option<i64>, Option<i64>) =
            conn.query_row("SELECT defer, due, planned FROM task WHERE id=?1", [&t], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(e)?;
        for v in [a, b, c].into_iter().flatten() {
            first = Some(first.map_or(v, |f: i64| f.min(v)));
        }
    }
    Ok(first.map(|f| (f, "first")))
}

/// What using a template asks for: its placeholders and anchor date.
pub fn info(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    let name: String = conn.query_row("SELECT name FROM task WHERE id=?1 AND is_project=1", [id], |r| r.get(0)).map_err(|_| "template not found")?;
    let (mut ph, mut seen) = (Vec::new(), BTreeSet::new());
    for t in subtree(conn, id)? {
        let (n, note): (String, String) = conn.query_row("SELECT name, note FROM task WHERE id=?1", [&t], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
        placeholders_in(&n, &mut ph, &mut seen);
        placeholders_in(&note, &mut ph, &mut seen);
    }
    let anchor = anchor(conn, id)?;
    Ok(json!({ "name": name, "placeholders": ph, "anchor": anchor.map(|a| a.0), "anchorKind": anchor.map(|a| a.1) }))
}

struct Copy<'a> {
    values: &'a HashMap<String, String>,
    /// How far dates move, in wall-clock time (so 5 pm stays 5 pm across DST changes).
    shift: chrono::Duration,
    /// The zone that wall clock is in (the template project's, else the device's).
    tz: Option<String>,
    now: i64,
}

impl Copy<'_> {
    fn move_date(&self, ms: Option<i64>) -> Option<i64> {
        let ms = ms?;
        if self.shift.is_zero() {
            return Some(ms);
        }
        let tz = self.tz.as_deref();
        Some(crate::taskpaper::from_wall(crate::taskpaper::to_wall(ms, tz) + self.shift, tz))
    }
}

fn copy_task(conn: &Connection, src: &str, parent: Option<&str>, c: &Copy, count: &mut usize) -> R<String> {
    let nid = new_id();
    conn.execute(
        "INSERT INTO task(id,parent,folder,is_project,inbox,name,note,rank,added,modified,defer,due,planned,completed,dropped,
                          flagged,est,seq,singleton,cbc,rrule,rmethod,pstatus,review_every,last_review,next_review,extra,rt)
         SELECT ?2,?3,folder,is_project,0,name,note,rank,?4,?4,defer,due,planned,NULL,NULL,
                flagged,est,seq,singleton,cbc,rrule,rmethod,pstatus,review_every,last_review,next_review,extra,rt FROM task WHERE id=?1",
        params![src, nid, parent, c.now],
    )
    .map_err(e)?;
    if !c.shift.is_zero() {
        let (d, u, p): (Option<i64>, Option<i64>, Option<i64>) =
            conn.query_row("SELECT defer, due, planned FROM task WHERE id=?1", [&nid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(e)?;
        conn.execute(
            "UPDATE task SET defer=?2, due=?3, planned=?4 WHERE id=?1",
            params![nid, c.move_date(d), c.move_date(u), c.move_date(p)],
        )
        .map_err(e)?;
    }
    let (name, note): (String, String) = conn.query_row("SELECT name, note FROM task WHERE id=?1", [&nid], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
    let (n2, note2) = (fill(&name, c.values), fill(&note, c.values));
    if n2 != name || note2 != note {
        // Formatting is kept only while the text matches it (see richtext.rs).
        conn.execute("UPDATE task SET name=?2, note=?3, rt=CASE WHEN ?3=note THEN rt ELSE NULL END WHERE id=?1", params![nid, n2, note2])
            .map_err(e)?;
    }
    conn.execute(
        "INSERT INTO task_tag(link,task,tag,rank_task,rank_tag) SELECT lower(hex(randomblob(6))),?2,tag,rank_task,
           (SELECT COALESCE(MAX(rank_tag),0)+1 FROM task_tag y WHERE y.tag=x.tag) FROM task_tag x WHERE task=?1",
        params![src, nid],
    )
    .map_err(e)?;
    crate::attach::copy_all(conn, src, &nid)?;
    crate::alerts::copy(conn, src, &nid, true)?;
    *count += 1;
    let kids: Vec<String> = {
        let mut st = conn.prepare_cached("SELECT id FROM task WHERE parent=?1 ORDER BY rank, id").map_err(e)?;
        let v = st.query_map([src], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for k in kids {
        copy_task(conn, &k, Some(&nid), c, count)?;
    }
    Ok(nid)
}

/// Copy project `id` as a new project in `folder` with status `pstatus`.
fn copy_project(conn: &Connection, id: &str, folder: Option<&str>, pstatus: &str, c: &Copy) -> R<(String, usize)> {
    let is_project: bool = conn.query_row("SELECT is_project FROM task WHERE id=?1", [id], |r| r.get(0)).map_err(|_| "project not found")?;
    if !is_project {
        return Err("Templates are made from projects.".into());
    }
    let mut count = 0;
    let nid = copy_task(conn, id, None, c, &mut count)?;
    let rank: i64 = conn
        .query_row("SELECT COALESCE(MAX(rank),-?2)+?2 FROM task WHERE is_project=1 AND folder IS ?1 AND id!=?3", params![folder, RANK_STEP, nid], |r| r.get(0))
        .map_err(e)?;
    let review: String = conn.query_row("SELECT COALESCE(review_every,'1w') FROM task WHERE id=?1", [&nid], |r| r.get(0)).map_err(e)?;
    conn.execute(
        "UPDATE task SET folder=?2, rank=?3, pstatus=?4, last_review=?5, next_review=?6 WHERE id=?1",
        params![nid, folder, rank, pstatus, c.now, c.now + crate::ops::review_interval_ms(&review)],
    )
    .map_err(e)?;
    // Copy the project's display time zone too.
    conn.execute(
        "INSERT OR REPLACE INTO proj_tz(project, tz, modified, dirty) SELECT ?2, tz, ?3, 1 FROM proj_tz WHERE project=?1 AND tz IS NOT NULL",
        params![id, nid, c.now],
    )
    .map_err(e)?;
    Ok((nid, count))
}

/// Save a copy of a project as a template (on hold, in the Templates folder).
pub fn save(conn: &Connection, a: &Value) -> R<Effect> {
    let id = s(a, "id").ok_or("missing id")?;
    let folder = templates_folder(conn)?;
    let values = HashMap::new();
    let (nid, n) = copy_project(conn, id, Some(&folder), "inactive", &Copy { values: &values, shift: chrono::Duration::zero(), tz: None, now: now_ms() })?;
    if let Some(name) = s(a, "name").map(str::trim).filter(|n| !n.is_empty()) {
        conn.execute("UPDATE task SET name=?2 WHERE id=?1", params![nid, name]).map_err(e)?;
    }
    Ok(Effect::all(json!({ "id": nid, "items": n })))
}

/// Make a new project from a template. `a`: {id, values: {placeholder: text}, anchor?: ms
/// (where the template's anchor date lands), name?, folder?}.
pub fn instantiate(conn: &Connection, a: &Value) -> R<Effect> {
    let id = s(a, "id").ok_or("missing id")?;
    let values: HashMap<String, String> = a
        .get("values")
        .and_then(|v| v.as_object())
        .map(|m| m.iter().filter_map(|(k, v)| Some((k.trim().to_string(), v.as_str()?.to_string()))).collect())
        .unwrap_or_default();
    let tz: Option<String> =
        conn.query_row("SELECT tz FROM proj_tz WHERE project=?1", [id], |r| r.get(0)).optional().map_err(e)?.flatten();
    let shift = match (a.get("anchor").and_then(|v| v.as_i64()), anchor(conn, id)?) {
        (Some(to), Some((from, _))) => crate::taskpaper::to_wall(to, tz.as_deref()) - crate::taskpaper::to_wall(from, tz.as_deref()),
        _ => chrono::Duration::zero(),
    };
    let folder = s(a, "folder").filter(|f| !f.is_empty());
    if folder.is_some_and(|f| folder_ids(conn).map(|v| v.iter().any(|x| x == f)).unwrap_or(false)) {
        return Err("Pick a folder outside Templates for the new project.".into());
    }
    let (nid, n) = copy_project(conn, id, folder, "active", &Copy { values: &values, shift, tz, now: now_ms() })?;
    if let Some(name) = s(a, "name").map(str::trim).filter(|n| !n.is_empty()) {
        conn.execute("UPDATE task SET name=?2 WHERE id=?1", params![nid, fill(name, &values)]).map_err(e)?;
    }
    Ok(Effect::all(json!({ "id": nid, "items": n })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholders_fill_and_list_in_order() {
        let (mut ph, mut seen) = (Vec::new(), BTreeSet::new());
        placeholders_in("Trip to «City» on «Date»", &mut ph, &mut seen);
        placeholders_in("Pack for «City» «»", &mut ph, &mut seen);
        assert_eq!(ph, ["City", "Date"]);
        let v: HashMap<String, String> = [("City".to_string(), "Kyoto".to_string())].into();
        assert_eq!(fill("Trip to «City» on «Date» «", &v), "Trip to Kyoto on «Date» «");
    }
}
