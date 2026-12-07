//! Mutations. Every function runs inside the transaction opened by `Store::call`
//! and reports which tasks it touched so derived state is recomputed narrowly.

use crate::derive::Scope;
use crate::repeat;
use crate::util::{new_id, now_ms, RANK_STEP};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

pub type R<T> = Result<T, String>;

pub fn e<E: std::fmt::Display>(x: E) -> String {
    x.to_string()
}

pub struct Effect {
    pub scope: Scope,
    pub result: Value,
}

impl Effect {
    pub fn tasks(ids: Vec<String>, result: Value) -> Self {
        Effect { scope: Scope::Tasks(ids), result }
    }
    pub fn all(result: Value) -> Self {
        Effect { scope: Scope::All, result }
    }
}

pub fn s<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(|v| v.as_str())
}
fn req<'a>(a: &'a Value, k: &str) -> R<&'a str> {
    s(a, k).ok_or_else(|| format!("missing '{k}'"))
}
fn opt_i64(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}

fn next_rank(conn: &Connection, table: &str, parent_col: &str, parent: Option<&str>, top: bool) -> R<i64> {
    let agg = if top { "MIN" } else { "MAX" };
    let sql = format!("SELECT {agg}(rank) FROM {table} WHERE {parent_col} IS ?1");
    let r: Option<i64> = conn.query_row(&sql, [parent], |r| r.get(0)).map_err(e)?;
    Ok(match r {
        Some(r) if top => r - RANK_STEP,
        Some(r) => r + RANK_STEP,
        None => 0,
    })
}

/// Rank for inserting between `before` and its predecessor (or after `after`).
/// Renumbers siblings when the gap is exhausted.
fn rank_between(conn: &Connection, table: &str, pcol: &str, parent: Option<&str>, anchor: &str, after: bool) -> R<i64> {
    let anchor_rank: i64 = conn
        .query_row(&format!("SELECT rank FROM {table} WHERE id=?1"), [anchor], |r| r.get(0))
        .map_err(e)?;
    let (cmp, ord) = if after { (">", "ASC") } else { ("<", "DESC") };
    let neighbor: Option<i64> = conn
        .query_row(
            &format!("SELECT rank FROM {table} WHERE {pcol} IS ?1 AND rank {cmp} ?2 ORDER BY rank {ord} LIMIT 1"),
            params![parent, anchor_rank],
            |r| r.get(0),
        )
        .optional()
        .map_err(e)?;
    match neighbor {
        None => Ok(if after { anchor_rank + RANK_STEP } else { anchor_rank - RANK_STEP }),
        Some(n) if (n - anchor_rank).abs() > 1 => Ok((n + anchor_rank) / 2),
        Some(_) => {
            // Renumber siblings, then retry once.
            let ids: Vec<String> = {
                let mut st = conn
                    .prepare(&format!("SELECT id FROM {table} WHERE {pcol} IS ?1 ORDER BY rank, id"))
                    .map_err(e)?;
                let v = st.query_map([parent], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
                v
            };
            for (i, id) in ids.iter().enumerate() {
                conn.execute(&format!("UPDATE {table} SET rank=?2 WHERE id=?1"), params![id, i as i64 * RANK_STEP])
                    .map_err(e)?;
            }
            rank_between(conn, table, pcol, parent, anchor, after)
        }
    }
}

fn exists(conn: &Connection, table: &str, id: &str) -> R<bool> {
    conn.query_row(&format!("SELECT 1 FROM {table} WHERE id=?1"), [id], |_| Ok(()))
        .optional()
        .map(|o| o.is_some())
        .map_err(e)
}

// ---------------------------------------------------------------- tasks

const TASK_PATCHABLE: &[(&str, &str)] = &[
    // (json key, column) — value types validated by SQLite affinity
    ("name", "name"),
    ("note", "note"),
    ("flagged", "flagged"),
    ("defer", "defer"),
    ("due", "due"),
    ("planned", "planned"),
    ("est", "est"),
    ("seq", "seq"),
    ("singleton", "singleton"),
    ("cbc", "cbc"),
    ("rrule", "rrule"),
    ("rmethod", "rmethod"),
    ("pstatus", "pstatus"),
    ("review_every", "review_every"),
    ("next_review", "next_review"),
    ("folder", "folder"),
];

fn json_to_sql(v: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match v {
        Value::Null => V::Null,
        Value::Bool(b) => V::Integer(*b as i64),
        Value::Number(n) => n.as_i64().map(V::Integer).unwrap_or_else(|| V::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) if s.is_empty() => V::Null,
        Value::String(s) => V::Text(s.clone()),
        other => V::Text(other.to_string()),
    }
}

pub fn task_create(conn: &Connection, a: &Value) -> R<Effect> {
    let id = new_id();
    let now = now_ms();
    let parent = s(a, "parent").filter(|p| !p.is_empty());
    if let Some(p) = parent {
        if !exists(conn, "task", p)? {
            return Err("parent not found".into());
        }
    }
    let inbox = parent.is_none() || {
        // Children of inbox items stay in the inbox.
        conn.query_row("SELECT inbox FROM task WHERE id=?1", [parent], |r| r.get::<_, bool>(0)).map_err(e)?
    };
    // A note arrives as plain text ("note") or as editor JSON ("rich", see richtext.rs).
    let rich_note = match a.get("rich").filter(|v| v.is_array()) {
        Some(r) => crate::richtext::from_json(r),
        None => (s(a, "note").unwrap_or("").to_string(), None),
    };
    let rank = match (s(a, "after"), s(a, "before")) {
        (Some(x), _) => rank_between(conn, "task", "parent", parent, x, true)?,
        (_, Some(x)) => rank_between(conn, "task", "parent", parent, x, false)?,
        _ => next_rank(conn, "task", "parent", parent, s(a, "position") == Some("top"))?,
    };
    conn.execute(
        "INSERT INTO task(id,parent,inbox,name,note,rank,added,modified,flagged,defer,due,planned,est,rt)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?7,?8,?9,?10,?11,?12,?13)",
        params![
            id,
            parent,
            inbox,
            s(a, "name").unwrap_or(""),
            rich_note.0,
            rank,
            now,
            a.get("flagged").and_then(|v| v.as_bool()).unwrap_or(false),
            a.get("defer").and_then(opt_i64),
            a.get("due").and_then(opt_i64),
            a.get("planned").and_then(opt_i64),
            a.get("est").and_then(opt_i64),
            rich_note.1,
        ],
    )
    .map_err(e)?;
    if let Some(tags) = a.get("tags").and_then(|t| t.as_array()) {
        let tags: Vec<&str> = tags.iter().filter_map(|t| t.as_str()).collect();
        set_tags(conn, &id, &tags)?;
    }
    // Duplicates bring the original's attachments along.
    if let Some(src) = s(a, "copyAttachmentsFrom") {
        crate::attach::copy_all(conn, src, &id)?;
        crate::alerts::copy(conn, src, &id, false)?;
    }
    let mut touched = vec![id.clone()];
    if let Some(p) = parent {
        touched.push(p.to_string());
    }
    Ok(Effect::tasks(touched, json!({ "id": id })))
}

pub fn task_update(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let patch = a.get("patch").and_then(|p| p.as_object()).ok_or("missing patch")?;
    let mut sets = Vec::new();
    let mut vals: Vec<rusqlite::types::Value> = Vec::new();
    for (k, v) in patch {
        if k == "rich" {
            // Formatted note from the editor: store plain text and (if any formatting) the XML.
            let (plain, rt) = crate::richtext::from_json(v);
            sets.push(format!("note=?{}", vals.len() + 2));
            vals.push(rusqlite::types::Value::Text(plain));
            sets.push(format!("rt=?{}", vals.len() + 2));
            vals.push(rt.map(rusqlite::types::Value::Text).unwrap_or(rusqlite::types::Value::Null));
            continue;
        }
        if k == "note" && patch.contains_key("rich") {
            continue;
        }
        if k == "note" {
            sets.push("rt=NULL".into()); // a plain-text note replaces any formatting
        }
        let Some((_, col)) = TASK_PATCHABLE.iter().find(|(jk, _)| jk == k) else {
            return Err(format!("field '{k}' is not editable"));
        };
        let mut val = json_to_sql(v);
        if matches!(*col, "name" | "note") && matches!(val, rusqlite::types::Value::Null) {
            val = rusqlite::types::Value::Text(String::new());
        }
        if matches!(*col, "flagged" | "seq" | "singleton" | "cbc") && matches!(val, rusqlite::types::Value::Null) {
            val = rusqlite::types::Value::Integer(0);
        }
        sets.push(format!("{col}=?{}", vals.len() + 2));
        vals.push(val);
    }
    if sets.is_empty() {
        return Ok(Effect::tasks(vec![], Value::Null));
    }
    sets.push(format!("modified=?{}", vals.len() + 2));
    vals.push(rusqlite::types::Value::Integer(now_ms()));
    let sql = format!("UPDATE task SET {} WHERE id=?1", sets.join(","));
    let mut p: Vec<&dyn rusqlite::ToSql> = vec![&id];
    for v in &vals {
        p.push(v);
    }
    let n = conn.execute(&sql, p.as_slice()).map_err(e)?;
    if n == 0 {
        return Err("task not found".into());
    }
    // Changing a project's folder or status may require recompute of the whole subtree.
    Ok(Effect::tasks(vec![id.to_string()], Value::Null))
}

pub fn set_tags(conn: &Connection, task: &str, tags: &[&str]) -> R<()> {
    let existing: Vec<String> = {
        let mut st = conn.prepare_cached("SELECT tag FROM task_tag WHERE task=?1").map_err(e)?;
        let v = st.query_map([task], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for t in &existing {
        if !tags.contains(&t.as_str()) {
            conn.execute("DELETE FROM task_tag WHERE task=?1 AND tag=?2", params![task, t]).map_err(e)?;
        }
    }
    for (i, t) in tags.iter().enumerate() {
        if existing.iter().any(|x| x == t) {
            conn.execute("UPDATE task_tag SET rank_task=?3 WHERE task=?1 AND tag=?2 AND rank_task!=?3", params![task, t, i as i64])
                .map_err(e)?;
        } else {
            let rt: i64 = conn
                .query_row("SELECT COALESCE(MAX(rank_tag),0)+?2 FROM task_tag WHERE tag=?1", params![t, RANK_STEP], |r| r.get(0))
                .map_err(e)?;
            conn.execute(
                "INSERT INTO task_tag(link,task,tag,rank_task,rank_tag) VALUES(?1,?2,?3,?4,?5)",
                params![new_id(), task, t, i as i64, rt],
            )
            .map_err(e)?;
        }
    }
    conn.execute("UPDATE task SET modified=?2 WHERE id=?1", params![task, now_ms()]).map_err(e)?;
    Ok(())
}

pub fn task_set_tags(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let tags: Vec<&str> = a.get("tags").and_then(|t| t.as_array()).map(|v| v.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
    set_tags(conn, id, &tags)?;
    Ok(Effect::tasks(vec![id.to_string()], Value::Null))
}

fn subtree(conn: &Connection, id: &str) -> R<Vec<String>> {
    let mut st = conn
        .prepare_cached("WITH RECURSIVE s(id) AS (SELECT ?1 UNION ALL SELECT t.id FROM task t JOIN s ON t.parent=s.id) SELECT id FROM s")
        .map_err(e)?;
    let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    Ok(v)
}

/// Copy a task (and its subtree) as a completed record — how a repeating
/// task leaves a history entry while the original id moves to the next occurrence.
fn clone_completed(conn: &Connection, id: &str, new_parent: Option<&str>, completed: i64, root: bool) -> R<String> {
    let nid = new_id();
    conn.execute(
        "INSERT INTO task(id,parent,folder,is_project,inbox,name,note,rank,added,modified,defer,due,planned,completed,dropped,flagged,est,seq,singleton,cbc,extra,rt)
         SELECT ?2, CASE WHEN ?4 THEN parent ELSE ?3 END, folder,0,inbox,name,note,rank-1,added,?5,defer,due,planned,
                COALESCE(completed, ?5), dropped,flagged,est,seq,singleton,cbc,extra,rt FROM task WHERE id=?1",
        params![id, nid, new_parent, root, completed],
    )
    .map_err(e)?;
    conn.execute(
        "INSERT INTO task_tag(link,task,tag,rank_task,rank_tag) SELECT hex(randomblob(6)),?2,tag,rank_task,rank_tag FROM task_tag WHERE task=?1",
        params![id, nid],
    )
    .map_err(e)?;
    let kids: Vec<String> = {
        let mut st = conn.prepare_cached("SELECT id FROM task WHERE parent=?1").map_err(e)?;
        let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for k in kids {
        clone_completed(conn, &k, Some(&nid), completed, false)?;
    }
    Ok(nid)
}

pub fn task_complete(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let done = a.get("done").and_then(|v| v.as_bool()).unwrap_or(true);
    let now = a.get("at").and_then(opt_i64).unwrap_or_else(now_ms);
    let (is_project, rrule, rmethod, defer, due, planned, parent): (bool, Option<String>, Option<String>, Option<i64>, Option<i64>, Option<i64>, Option<String>) = conn
        .query_row(
            "SELECT is_project,rrule,rmethod,defer,due,planned,parent FROM task WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
        )
        .map_err(e)?;
    let mut touched = vec![id.to_string()];
    let mut result = json!({});
    if !done {
        conn.execute(
            "UPDATE task SET completed=NULL, modified=?2, pstatus=CASE WHEN is_project=1 AND pstatus='done' THEN 'active' ELSE pstatus END WHERE id=?1",
            params![id, now],
        )
        .map_err(e)?;
    } else if let Some(rule) = rrule.as_deref().and_then(repeat::parse) {
        let next = repeat::advance(&rule, rmethod.as_deref().unwrap_or("fixed"), &repeat::Dates { defer, due, planned }, now);
        let hist = if is_project { None } else { Some(clone_completed(conn, id, None, now, true)?) };
        match next {
            Some(n) => {
                conn.execute(
                    "UPDATE task SET defer=?2,due=?3,planned=?4,modified=?5,completed=NULL WHERE id=?1",
                    params![id, n.defer, n.due, n.planned, now],
                )
                .map_err(e)?;
                // Reset the subtree for the next occurrence.
                for k in subtree(conn, id)?.into_iter().skip(1) {
                    conn.execute("UPDATE task SET completed=NULL, modified=?2 WHERE id=?1 AND completed IS NOT NULL", params![k, now])
                        .map_err(e)?;
                }
                if is_project {
                    conn.execute("UPDATE task SET last_review=last_review WHERE id=?1", [id]).map_err(e)?;
                }
            }
            None => {
                conn.execute("UPDATE task SET completed=?2,modified=?2,rrule=NULL WHERE id=?1", params![id, now]).map_err(e)?;
            }
        }
        if let Some(h) = hist {
            touched.push(h.clone());
            result = json!({ "history": h });
        }
    } else {
        conn.execute(
            "UPDATE task SET completed=?2, modified=?2, pstatus=CASE WHEN is_project=1 THEN 'done' ELSE pstatus END WHERE id=?1",
            params![id, now],
        )
        .map_err(e)?;
    }
    // "Complete with last action": walk up while parents have cbc and no open children remain.
    if done {
        let mut cur = parent;
        while let Some(p) = cur {
            let (cbc, open, pp): (bool, i64, Option<String>) = conn
                .query_row(
                    "SELECT cbc,(SELECT count(*) FROM task c WHERE c.parent=t.id AND c.completed IS NULL AND c.dropped IS NULL),parent FROM task t WHERE id=?1",
                    [&p],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .map_err(e)?;
            if cbc && open == 0 {
                task_complete(conn, &json!({ "id": p, "at": now }))?;
                touched.push(p);
                cur = pp;
            } else {
                touched.push(p);
                break;
            }
        }
    }
    Ok(Effect::tasks(touched, result))
}

pub fn task_drop(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let dropped = a.get("dropped").and_then(|v| v.as_bool()).unwrap_or(true);
    let now = now_ms();
    conn.execute(
        "UPDATE task SET dropped=?2, modified=?3,
           pstatus=CASE WHEN is_project=1 THEN (CASE WHEN ?2 IS NULL THEN 'active' ELSE 'dropped' END) ELSE pstatus END
         WHERE id=?1",
        params![id, dropped.then_some(now), now],
    )
    .map_err(e)?;
    Ok(Effect::tasks(vec![id.to_string()], Value::Null))
}

pub fn task_delete(conn: &Connection, a: &Value) -> R<Effect> {
    let ids: Vec<String> = a
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .or_else(|| s(a, "id").map(|x| vec![x.to_string()]))
        .ok_or("missing ids")?;
    let mut parents = Vec::new();
    for id in &ids {
        if let Some(p) = conn.query_row("SELECT parent FROM task WHERE id=?1", [id], |r| r.get::<_, Option<String>>(0)).optional().map_err(e)?.flatten() {
            parents.push(p);
        }
        for t in subtree(conn, id)? {
            // The row first, so its history snapshot (history.rs) still has its tags.
            conn.execute("DELETE FROM task WHERE id=?1", [&t]).map_err(e)?;
            conn.execute("DELETE FROM task_tag WHERE task=?1", [&t]).map_err(e)?;
        }
    }
    Ok(Effect::tasks(parents, Value::Null))
}

/// Move tasks under a new parent (task/project id, or null for the inbox),
/// optionally positioned before/after a sibling.
pub fn task_move(conn: &Connection, a: &Value) -> R<Effect> {
    let ids: Vec<String> = a
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .or_else(|| s(a, "id").map(|x| vec![x.to_string()]))
        .ok_or("missing ids")?;
    let parent = s(a, "parent").filter(|p| !p.is_empty());
    let mut touched = Vec::new();
    if let Some(p) = parent {
        // Refuse cycles.
        let anc: Vec<String> = {
            let mut st = conn
                .prepare("WITH RECURSIVE a(id,parent) AS (SELECT id,parent FROM task WHERE id=?1 UNION ALL SELECT t.id,t.parent FROM task t JOIN a ON t.id=a.parent) SELECT id FROM a")
                .map_err(e)?;
            let v = st.query_map([p], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
            v
        };
        if anc.is_empty() {
            return Err("destination not found".into());
        }
        if ids.iter().any(|i| anc.contains(i)) {
            return Err("cannot move a task inside itself".into());
        }
        touched.push(p.to_string());
    }
    let inbox = match parent {
        None => true,
        Some(p) => conn.query_row("SELECT inbox AND is_project=0 FROM task WHERE id=?1", [p], |r| r.get::<_, bool>(0)).map_err(e)?,
    };
    let now = now_ms();
    let mut anchor_after = s(a, "after").map(String::from);
    let before = s(a, "before").map(String::from);
    for id in &ids {
        if let Some(old) = conn.query_row("SELECT parent FROM task WHERE id=?1", [id], |r| r.get::<_, Option<String>>(0)).map_err(e)? {
            touched.push(old);
        }
        // Detach first so rank computations don't see the moving task.
        conn.execute("UPDATE task SET parent=?2, rank=-9223372036854775807 WHERE id=?1", params![id, "\u{0}moving"]).map_err(e)?;
        let rank = match (&anchor_after, &before) {
            (Some(x), _) => rank_between(conn, "task", "parent", parent, x, true)?,
            (None, Some(x)) => rank_between(conn, "task", "parent", parent, x, false)?,
            _ => next_rank(conn, "task", "parent", parent, s(a, "position") == Some("top"))?,
        };
        conn.execute(
            "UPDATE task SET parent=?2, rank=?3, inbox=?4, modified=?5 WHERE id=?1",
            params![id, parent, rank, inbox, now],
        )
        .map_err(e)?;
        // Keep subtree inbox flags consistent.
        for k in subtree(conn, id)?.into_iter().skip(1) {
            conn.execute("UPDATE task SET inbox=?2 WHERE id=?1 AND inbox!=?2", params![k, inbox]).map_err(e)?;
        }
        anchor_after = Some(id.clone());
        touched.push(id.clone());
    }
    Ok(Effect::tasks(touched, Value::Null))
}

fn sel_ids(a: &Value) -> R<Vec<String>> {
    a.get("ids")
        .and_then(|v| v.as_array())
        .map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .or_else(|| s(a, "id").map(|x| vec![x.to_string()]))
        .ok_or_else(|| "missing ids".to_string())
}

/// Order ids by their position in the outline.
fn outline_order(conn: &Connection, ids: &[String]) -> R<Vec<String>> {
    let mut v: Vec<(String, String)> = Vec::new();
    for id in ids {
        let k: String = conn.query_row("SELECT d_sort FROM task WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
        v.push((k, id.clone()));
    }
    v.sort();
    Ok(v.into_iter().map(|x| x.1).collect())
}

/// Indent: each action becomes the last subtask of the sibling just above it.
/// Selected siblings move together under the same new parent.
pub fn task_indent(conn: &Connection, a: &Value) -> R<Effect> {
    let ids = outline_order(conn, &sel_ids(a)?)?;
    let mut touched = Vec::new();
    for id in &ids {
        let (parent, rank, inbox, ip): (Option<String>, i64, bool, bool) = conn
            .query_row("SELECT parent, rank, inbox, is_project FROM task WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(e)?;
        if ip {
            continue;
        }
        let prev: Option<String> = conn
            .query_row(
                "SELECT id FROM task WHERE parent IS ?1 AND rank < ?2 AND is_project=0 AND inbox=?3 AND id != ?4 ORDER BY rank DESC LIMIT 1",
                params![parent, rank, inbox, id],
                |r| r.get(0),
            )
            .optional()
            .map_err(e)?;
        let Some(prev) = prev else { continue };
        // Selected siblings above already moved under `prev`; join them, don't nest deeper.
        let eff = task_move(conn, &json!({ "ids": [id], "parent": prev }))?;
        if let Scope::Tasks(t) = eff.scope { touched.extend(t); }
    }
    if touched.is_empty() {
        return Err("Nothing to indent under: the first item in a list can't be indented".into());
    }
    Ok(Effect::tasks(touched, Value::Null))
}

/// Outdent: each action moves out of its parent action, to just after it.
pub fn task_outdent(conn: &Connection, a: &Value) -> R<Effect> {
    let mut ids = outline_order(conn, &sel_ids(a)?)?;
    ids.reverse(); // each lands right after the parent, so go bottom-up to keep order
    let mut touched = Vec::new();
    for id in &ids {
        let parent: Option<String> = conn.query_row("SELECT parent FROM task WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
        let Some(parent) = parent else { continue };
        // Only out of an action, never out of the project itself. Skip if the parent is
        // also selected: it moves as a block with its children.
        let (pp, p_is_project): (Option<String>, bool) =
            conn.query_row("SELECT parent, is_project FROM task WHERE id=?1", [&parent], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
        if p_is_project || ids.contains(&parent) {
            continue;
        }
        let eff = task_move(conn, &json!({ "ids": [id], "parent": pp, "after": parent }))?;
        if let Scope::Tasks(t) = eff.scope { touched.extend(t); }
    }
    if touched.is_empty() {
        return Err("Already at the top level".into());
    }
    Ok(Effect::tasks(touched, Value::Null))
}

/// Turn an action (typically an inbox item) into a project, keeping its id.
pub fn task_to_project(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let folder = s(a, "folder").filter(|f| !f.is_empty());
    let rank = next_rank(conn, "task", "parent", None, false)?;
    let kids = subtree(conn, id)?;
    conn.execute(
        "UPDATE task SET is_project=1, parent=NULL, folder=?2, inbox=0, pstatus='active', rank=?3, modified=?4 WHERE id=?1",
        params![id, folder, rank, now_ms()],
    )
    .map_err(e)?;
    for k in &kids {
        conn.execute("UPDATE task SET inbox=0 WHERE id=?1 AND inbox=1", [k]).map_err(e)?;
    }
    Ok(Effect::tasks(kids, Value::Null))
}

pub fn project_create(conn: &Connection, a: &Value) -> R<Effect> {
    let id = new_id();
    let now = now_ms();
    let folder = s(a, "folder").filter(|f| !f.is_empty());
    // Projects are siblings at task-root level; rank orders them within their folder.
    let rank: i64 = conn
        .query_row("SELECT COALESCE(MAX(rank),-?2)+?2 FROM task WHERE is_project=1 AND folder IS ?1", params![folder, RANK_STEP], |r| r.get(0))
        .map_err(e)?;
    let review = s(a, "review_every").unwrap_or("1w");
    conn.execute(
        "INSERT INTO task(id,folder,is_project,name,note,rank,added,modified,seq,singleton,pstatus,review_every,last_review,next_review,flagged,defer,due)
         VALUES(?1,?2,1,?3,?4,?5,?6,?6,?7,?8,'active',?9,?6,?10,?11,?12,?13)",
        params![
            id,
            folder,
            s(a, "name").unwrap_or(""),
            s(a, "note").unwrap_or(""),
            rank,
            now,
            a.get("seq").and_then(|v| v.as_bool()).unwrap_or(false),
            a.get("singleton").and_then(|v| v.as_bool()).unwrap_or(false),
            review,
            now + review_interval_ms(review),
            a.get("flagged").and_then(|v| v.as_bool()).unwrap_or(false),
            a.get("defer").and_then(opt_i64),
            a.get("due").and_then(opt_i64),
        ],
    )
    .map_err(e)?;
    if let Some(tags) = a.get("tags").and_then(|t| t.as_array()) {
        let tags: Vec<&str> = tags.iter().filter_map(|t| t.as_str()).collect();
        set_tags(conn, &id, &tags)?;
    }
    Ok(Effect::tasks(vec![id.clone()], json!({ "id": id })))
}

/// "1w", "@2w", "~1m", "3d", "1y" → milliseconds (approximate months/years).
pub fn review_interval_ms(s: &str) -> i64 {
    let s = s.trim().trim_start_matches(['@', '~']);
    let split = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n: i64 = s[..split].parse().unwrap_or(1).max(1);
    let day = 86_400_000;
    n * match &s[split..] {
        "d" => day,
        "w" => 7 * day,
        "m" => 30 * day,
        "y" => 365 * day,
        "h" => 3_600_000,
        _ => 7 * day,
    }
}

pub fn project_reviewed(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let now = now_ms();
    let every: String = conn
        .query_row("SELECT COALESCE(review_every,'1w') FROM task WHERE id=?1", [id], |r| r.get(0))
        .map_err(e)?;
    conn.execute(
        "UPDATE task SET last_review=?2, next_review=?3, modified=?2 WHERE id=?1",
        params![id, now, now + review_interval_ms(&every)],
    )
    .map_err(e)?;
    Ok(Effect::tasks(vec![], Value::Null))
}

/// Move a project to a folder (or top level), optionally positioned.
pub fn project_move(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let folder = s(a, "folder").filter(|f| !f.is_empty());
    let rank: i64 = match (s(a, "before"), s(a, "after")) {
        (Some(b), _) => conn.query_row("SELECT rank FROM task WHERE id=?1", [b], |r| r.get::<_, i64>(0)).map_err(e)? - 1,
        (_, Some(x)) => conn.query_row("SELECT rank FROM task WHERE id=?1", [x], |r| r.get::<_, i64>(0)).map_err(e)? + 1,
        _ => conn
            .query_row("SELECT COALESCE(MAX(rank),0)+?2 FROM task WHERE is_project=1 AND folder IS ?1", params![folder, RANK_STEP], |r| r.get(0))
            .map_err(e)?,
    };
    conn.execute("UPDATE task SET folder=?2, rank=?3, modified=?4 WHERE id=?1", params![id, folder, rank, now_ms()]).map_err(e)?;
    Ok(Effect::tasks(vec![id.to_string()], Value::Null))
}

// ---------------------------------------------------------------- folders & tags

fn tree_create(conn: &Connection, table: &str, a: &Value) -> R<Value> {
    let id = new_id();
    let now = now_ms();
    let parent = s(a, "parent").filter(|p| !p.is_empty());
    let rank = next_rank(conn, table, "parent", parent, false)?;
    conn.execute(
        &format!("INSERT INTO {table}(id,parent,name,note,rank,added,modified) VALUES(?1,?2,?3,?4,?5,?6,?6)"),
        params![id, parent, s(a, "name").unwrap_or(""), s(a, "note").unwrap_or(""), rank, now],
    )
    .map_err(e)?;
    Ok(json!({ "id": id }))
}

fn tree_update(conn: &Connection, table: &str, a: &Value, allowed: &[&str]) -> R<()> {
    let id = req(a, "id")?;
    let patch = a.get("patch").and_then(|p| p.as_object()).ok_or("missing patch")?;
    for (k, v) in patch {
        if !allowed.contains(&k.as_str()) {
            return Err(format!("field '{k}' is not editable"));
        }
        if k == "parent" {
            if let Some(p) = v.as_str() {
                let cyc: bool = conn
                    .query_row(
                        &format!("WITH RECURSIVE a(id,parent) AS (SELECT id,parent FROM {table} WHERE id=?1 UNION ALL SELECT t.id,t.parent FROM {table} t JOIN a ON t.id=a.parent) SELECT count(*)>0 FROM a WHERE id=?2"),
                        params![p, id],
                        |r| r.get(0),
                    )
                    .map_err(e)?;
                if cyc {
                    return Err("cannot move inside itself".into());
                }
            }
        }
        let mut val = json_to_sql(v);
        if matches!(k.as_str(), "name" | "note") && matches!(val, rusqlite::types::Value::Null) {
            val = rusqlite::types::Value::Text(String::new());
        }
        let clear_rt = if k == "note" { ", rt=NULL" } else { "" };
        conn.execute(&format!("UPDATE {table} SET {k}=?2, modified=?3{clear_rt} WHERE id=?1"), params![id, val, now_ms()]).map_err(e)?;
    }
    Ok(())
}

pub fn folder_create(conn: &Connection, a: &Value) -> R<Effect> {
    Ok(Effect::tasks(vec![], tree_create(conn, "folder", a)?))
}
pub fn folder_update(conn: &Connection, a: &Value) -> R<Effect> {
    tree_update(conn, "folder", a, &["name", "note", "parent", "dropped", "rank"])?;
    Ok(Effect::all(Value::Null))
}
pub fn folder_delete(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    // Contents move up to the deleted folder's parent (never silently destroyed).
    let parent: Option<String> = conn.query_row("SELECT parent FROM folder WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
    conn.execute("UPDATE folder SET parent=?2 WHERE parent=?1", params![id, parent]).map_err(e)?;
    conn.execute("UPDATE task SET folder=?2 WHERE folder=?1", params![id, parent]).map_err(e)?;
    conn.execute("DELETE FROM folder WHERE id=?1", [id]).map_err(e)?;
    Ok(Effect::all(Value::Null))
}
pub fn tag_create(conn: &Connection, a: &Value) -> R<Effect> {
    Ok(Effect::tasks(vec![], tree_create(conn, "tag", a)?))
}
pub fn tag_update(conn: &Connection, a: &Value) -> R<Effect> {
    tree_update(conn, "tag", a, &["name", "note", "parent", "status", "rank"])?;
    Ok(Effect::all(Value::Null))
}
pub fn tag_delete(conn: &Connection, a: &Value) -> R<Effect> {
    let id = req(a, "id")?;
    let parent: Option<String> = conn.query_row("SELECT parent FROM tag WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
    conn.execute("UPDATE tag SET parent=?2 WHERE parent=?1", params![id, parent]).map_err(e)?;
    conn.execute("DELETE FROM task_tag WHERE tag=?1", [id]).map_err(e)?;
    conn.execute("DELETE FROM tag WHERE id=?1", [id]).map_err(e)?;
    Ok(Effect::all(Value::Null))
}

// ---------------------------------------------------------------- perspectives

pub fn perspective_save(conn: &Connection, a: &Value) -> R<Effect> {
    let id = s(a, "id").map(String::from).unwrap_or_else(new_id);
    let spec = a.get("spec").ok_or("missing spec")?;
    crate::query::compile_filter(spec.get("filter").unwrap_or(&Value::Null), 0)?; // validate
    let rank: i64 = conn.query_row("SELECT COALESCE(MAX(rank),0)+1 FROM perspective", [], |r| r.get(0)).map_err(e)?;
    conn.execute(
        "INSERT INTO perspective(id,name,icon,rank,spec,modified) VALUES(?1,?2,?3,?4,?5,?6)
         ON CONFLICT(id) DO UPDATE SET name=excluded.name, icon=excluded.icon, spec=excluded.spec, modified=excluded.modified",
        params![id, s(a, "name").unwrap_or("Perspective"), s(a, "icon").unwrap_or(""), rank, spec.to_string(), now_ms()],
    )
    .map_err(e)?;
    Ok(Effect::tasks(vec![], json!({ "id": id })))
}

pub fn perspective_delete(conn: &Connection, a: &Value) -> R<Effect> {
    conn.execute("DELETE FROM perspective WHERE id=?1", [req(a, "id")?]).map_err(e)?;
    Ok(Effect::tasks(vec![], Value::Null))
}

/// OmniFocus "Clean Up": inbox items that have been assigned elsewhere leave the inbox.
pub fn cleanup(conn: &Connection, _a: &Value) -> R<Effect> {
    let n = conn
        .execute("UPDATE task SET inbox=0 WHERE inbox=1 AND parent IS NOT NULL AND (SELECT inbox FROM task p WHERE p.id=task.parent)=0", [])
        .map_err(e)?;
    Ok(Effect::tasks(vec![], json!({ "moved": n })))
}

pub fn setting_set(conn: &Connection, a: &Value) -> R<Effect> {
    let k = req(a, "k")?;
    let v = a.get("v").ok_or("missing v")?;
    conn.execute("INSERT OR REPLACE INTO settings(k,v) VALUES(?1,?2)", params![k, v.to_string()]).map_err(e)?;
    Ok(Effect::tasks(vec![], Value::Null))
}
