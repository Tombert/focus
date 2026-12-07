//! Item history: every version of every action and project, kept on this device.
//!
//! Triggers on `task` write a snapshot of the row into `task_history` whenever its content
//! changes, whether the change was made here (`src` "local") or arrived by sync ("sync"),
//! keyed by the row's `modified` time so the same version is never stored twice (tag
//! changes, which live in another table, join their operation's version or are stamped now). Deleting a
//! row records a final snapshot with `deleted = 1` (the Recently Deleted list). Before
//! compaction deletes the server's transaction files, they're replayed into a scratch
//! database to backfill versions this device never saw (`import_transactions`).
//!
//! `ctl.hist` switches recording: 0 off, 1 on, 2 on but marking deletions as archived.

use crate::ops::{e, s, R};
use crate::util::now_ms;
use crate::Store;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};

/// Versions kept per item; older ones are pruned at sync.
const KEEP_PER_ITEM: i64 = 100;
/// Deleted items stay in Recently Deleted this long.
const KEEP_DELETED: i64 = 180 * 86_400_000;

const NOW_MS: &str = "CAST((julianday('now') - 2440587.5) * 86400000 AS INTEGER)";

fn snapshot_sql(t: &str) -> String {
    format!(
        "json_object('name',{t}.name,'note',{t}.note,'rt',{t}.rt,'parent',{t}.parent,'project',{t}.d_project,'is_project',{t}.is_project,\
         'inbox',{t}.inbox,'folder',{t}.folder,'defer',{t}.defer,'due',{t}.due,'planned',{t}.planned,'completed',{t}.completed,\
         'dropped',{t}.dropped,'flagged',{t}.flagged,'est',{t}.est,'rrule',{t}.rrule,'rmethod',{t}.rmethod,'pstatus',{t}.pstatus,\
         'seq',{t}.seq,'added',{t}.added,'tags',json((SELECT json_group_array(x.tag) FROM task_tag x WHERE x.task={t}.id)))"
    )
}

pub fn triggers() -> String {
    let on = "(SELECT v FROM ctl WHERE k='hist')";
    let src = "CASE WHEN (SELECT v FROM ctl WHERE k='hist')=2 THEN 'archive' WHEN (SELECT v FROM ctl WHERE k='track')=1 THEN 'local' ELSE 'sync' END";
    let new = snapshot_sql("NEW");
    let old = snapshot_sql("OLD");
    let from_task = snapshot_sql("t");
    // One operation (undo group; sync bumps it too) makes one version: a tag change joins
    // the version its operation already wrote, else it's a new one stamped now.
    let grp = "(SELECT v FROM ctl WHERE k='undo_grp')";
    let tagkey = format!(
        "COALESCE((SELECT max(h.modified) FROM task_history h WHERE h.task=t.id AND h.deleted=0 AND h.modified>=t.modified AND h.grp={grp}), max(t.modified, {NOW_MS}))"
    );
    format!(
        r#"
CREATE TRIGGER IF NOT EXISTS task_hist_i AFTER INSERT ON task WHEN {on} BEGIN
  INSERT OR REPLACE INTO task_history(task, modified, deleted, at, src, grp, snap) VALUES (NEW.id, NEW.modified, 0, NEW.modified, {src}, {grp}, {new});
END;
CREATE TRIGGER IF NOT EXISTS task_hist_u AFTER UPDATE OF name, note, rt, parent, is_project, folder, defer, due, planned, completed,
  dropped, flagged, est, rrule, rmethod, pstatus, seq, modified ON task WHEN {on} BEGIN
  INSERT OR REPLACE INTO task_history(task, modified, deleted, at, src, grp, snap) VALUES (NEW.id, NEW.modified, 0, NEW.modified, {src}, {grp}, {new});
END;
CREATE TRIGGER IF NOT EXISTS task_hist_d AFTER DELETE ON task WHEN {on} BEGIN
  INSERT OR REPLACE INTO task_history(task, modified, deleted, at, src, grp, snap) VALUES (OLD.id, OLD.modified, 1, {NOW_MS}, {src}, {grp}, {old});
END;
CREATE TRIGGER IF NOT EXISTS task_tag_hist_i AFTER INSERT ON task_tag WHEN {on} BEGIN
  INSERT OR REPLACE INTO task_history(task, modified, deleted, at, src, grp, snap)
    SELECT t.id, {tagkey}, 0, {tagkey}, {src}, {grp}, {from_task} FROM task t WHERE t.id=NEW.task;
END;
CREATE TRIGGER IF NOT EXISTS task_tag_hist_d AFTER DELETE ON task_tag WHEN {on} BEGIN
  INSERT OR REPLACE INTO task_history(task, modified, deleted, at, src, grp, snap)
    SELECT t.id, {tagkey}, 0, {tagkey}, {src}, {grp}, {from_task} FROM task t WHERE t.id=OLD.task;
END;
"#
    )
}

/// Fields compared between versions, in display order.
const FIELDS: &[&str] = &[
    "name", "completed", "dropped", "pstatus", "flagged", "parent", "folder", "defer", "due", "planned", "est", "rrule", "tags", "note", "seq",
];

fn label_of(conn: &Connection, field: &str, v: &Value) -> R<Value> {
    Ok(match (field, v) {
        ("parent", Value::String(id)) => {
            let n: Option<String> = conn.query_row("SELECT name FROM task WHERE id=?1", [id], |r| r.get(0)).optional().map_err(e)?;
            json!(n.unwrap_or_else(|| "(deleted)".into()))
        }
        ("folder", Value::String(id)) => {
            let n: Option<String> = conn.query_row("SELECT name FROM folder WHERE id=?1", [id], |r| r.get(0)).optional().map_err(e)?;
            json!(n.unwrap_or_else(|| "(deleted)".into()))
        }
        ("tags", Value::Array(ids)) => {
            let mut names = Vec::new();
            for id in ids.iter().filter_map(|x| x.as_str()) {
                let n: Option<String> = conn.query_row("SELECT name FROM tag WHERE id=?1", [id], |r| r.get(0)).optional().map_err(e)?;
                names.push(n.unwrap_or_else(|| "(deleted tag)".into()));
            }
            json!(names)
        }
        _ => v.clone(),
    })
}

fn snap_of(raw: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(raw).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// `history {id}` → `{versions: [{at, modified, src, deleted, changes: [{field, from, to}], snap}]}`,
/// newest first. Each version's changes are relative to the version before it.
pub fn list(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    let rows: Vec<(i64, i64, String, bool, String)> = {
        let mut st = conn
            .prepare("SELECT modified, at, src, deleted, snap FROM task_history WHERE task=?1 ORDER BY at, deleted")
            .map_err(e)?;
        let v = st
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        v
    };
    let mut out = Vec::with_capacity(rows.len());
    let mut prev: Option<Map<String, Value>> = None;
    for (modified, at, src, deleted, raw) in rows {
        let snap = snap_of(&raw);
        let mut changes = Vec::new();
        if let Some(p) = &prev {
            for f in FIELDS {
                let (a, b) = (p.get(*f).unwrap_or(&Value::Null), snap.get(*f).unwrap_or(&Value::Null));
                // Rich-text-only edits show as note changes.
                let differs = a != b || (*f == "note" && p.get("rt") != snap.get("rt"));
                if differs {
                    changes.push(json!({ "field": f, "from": label_of(conn, f, a)?, "to": label_of(conn, f, b)? }));
                }
            }
        }
        let first = prev.is_none();
        prev = Some(snap.clone());
        if !first && changes.is_empty() && !deleted {
            continue; // e.g. only the rank moved
        }
        let mut shown = snap.clone();
        for f in ["parent", "folder", "tags"] {
            if let Some(v) = snap.get(f) {
                shown.insert(format!("{f}_label"), label_of(conn, f, v)?);
            }
        }
        out.push(json!({ "modified": modified, "at": at, "src": src, "deleted": deleted, "created": first, "changes": changes, "snap": shown }));
    }
    out.reverse();
    Ok(json!({ "versions": out }))
}

/// `history.restore {id, modified}`: put a version's content back (name, note, dates, flag,
/// estimate, repeat). Where the item sits and whether it's done are left alone.
pub fn restore(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    let m = a.get("modified").and_then(|v| v.as_i64()).ok_or("missing modified")?;
    let raw: String = conn
        .query_row("SELECT snap FROM task_history WHERE task=?1 AND modified=?2 AND deleted=0", params![id, m], |r| r.get(0))
        .optional()
        .map_err(e)?
        .ok_or("version not found")?;
    let v = snap_of(&raw);
    let n = conn
        .execute(
            "UPDATE task SET name=?2, note=?3, rt=?4, defer=?5, due=?6, planned=?7, flagged=?8, est=?9, rrule=?10, rmethod=?11, modified=?12 WHERE id=?1",
            params![
                id,
                v.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                v.get("note").and_then(|x| x.as_str()).unwrap_or(""),
                v.get("rt").and_then(|x| x.as_str()),
                v.get("defer").and_then(|x| x.as_i64()),
                v.get("due").and_then(|x| x.as_i64()),
                v.get("planned").and_then(|x| x.as_i64()),
                v.get("flagged").and_then(|x| x.as_i64()).unwrap_or(0),
                v.get("est").and_then(|x| x.as_i64()),
                v.get("rrule").and_then(|x| x.as_str()),
                v.get("rmethod").and_then(|x| x.as_str()),
                now_ms()
            ],
        )
        .map_err(e)?;
    if n == 0 {
        return Err("item not found".into());
    }
    Ok(json!({ "id": id, "touched": [id] }))
}

/// `history.deleted {}` → items deleted here or elsewhere that aren't back (archived ones excluded).
pub fn deleted(conn: &Connection) -> R<Value> {
    let mut st = conn
        .prepare(
            "SELECT h.task, h.at, h.snap FROM task_history h WHERE h.deleted=1 AND h.src<>'archive'
               AND NOT EXISTS(SELECT 1 FROM task t WHERE t.id=h.task)
               AND h.at=(SELECT max(at) FROM task_history y WHERE y.task=h.task)
             ORDER BY h.at DESC LIMIT 300",
        )
        .map_err(e)?;
    let items: Vec<Value> = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)))
        .map_err(e)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(e)?
        .into_iter()
        .map(|(id, at, raw)| {
            let v = snap_of(&raw);
            json!({ "id": id, "at": at, "name": v.get("name"), "is_project": v.get("is_project"), "completed": v.get("completed") })
        })
        .collect();
    Ok(json!({ "items": items }))
}

/// `history.undelete {id}`: bring a deleted item back from its last snapshot, under its old
/// parent if that still exists (else the Inbox, or top level for projects), with the tags
/// that still exist.
pub fn undelete(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    if conn.query_row("SELECT EXISTS(SELECT 1 FROM task WHERE id=?1)", [id], |r| r.get::<_, bool>(0)).map_err(e)? {
        return Err("That item already exists".into());
    }
    let raw: String = conn
        .query_row("SELECT snap FROM task_history WHERE task=?1 AND deleted=1 ORDER BY at DESC LIMIT 1", [id], |r| r.get(0))
        .optional()
        .map_err(e)?
        .ok_or("Nothing to restore")?;
    let v = snap_of(&raw);
    let exists = |table: &str, x: Option<&str>| -> R<Option<String>> {
        match x {
            Some(i) => {
                let ok: bool = conn.query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?1)"), [i], |r| r.get(0)).map_err(e)?;
                Ok(ok.then(|| i.to_string()))
            }
            None => Ok(None),
        }
    };
    let is_project = v.get("is_project").and_then(|x| x.as_i64()).unwrap_or(0) == 1;
    let parent = if is_project { None } else { exists("task", v.get("parent").and_then(|x| x.as_str()))? };
    let folder = if is_project { exists("folder", v.get("folder").and_then(|x| x.as_str()))? } else { None };
    let rank: i64 = conn
        .query_row("SELECT COALESCE(MAX(rank),0)+1 FROM task WHERE parent IS ?1", [&parent], |r| r.get(0))
        .map_err(e)?;
    let now = now_ms();
    let gi = |k: &str| v.get(k).and_then(|x| x.as_i64());
    let gs = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    conn.execute(
        "INSERT INTO task(id,parent,folder,is_project,inbox,name,note,rt,rank,added,modified,defer,due,planned,completed,dropped,flagged,est,
                          rrule,rmethod,pstatus,seq)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22)",
        params![
            id, parent, folder, is_project as i64, (!is_project && parent.is_none()) as i64,
            gs("name").unwrap_or_default(), gs("note").unwrap_or_default(), gs("rt"), rank, gi("added").unwrap_or(now), now,
            gi("defer"), gi("due"), gi("planned"), gi("completed"), gi("dropped"), gi("flagged").unwrap_or(0), gi("est"),
            gs("rrule"), gs("rmethod"), gs("pstatus").or_else(|| is_project.then(|| "active".into())), gi("seq").unwrap_or(0)
        ],
    )
    .map_err(e)?;
    for (i, t) in v.get("tags").and_then(|x| x.as_array()).into_iter().flatten().filter_map(|x| x.as_str()).enumerate() {
        if exists("tag", Some(t))?.is_some() {
            conn.execute(
                "INSERT OR IGNORE INTO task_tag(link,task,tag,rank_task,rank_tag) VALUES(lower(hex(randomblob(6))),?1,?2,?3,
                   (SELECT COALESCE(MAX(rank_tag),0)+1 FROM task_tag WHERE tag=?2))",
                params![id, t, i as i64],
            )
            .map_err(e)?;
        }
    }
    // The server has it as deleted: send it as a new item.
    conn.execute("DELETE FROM known WHERE kind='task' AND id=?1", [id]).map_err(e)?;
    Ok(json!({ "id": id, "touched": [id] }))
}

/// Trim old versions (see KEEP_PER_ITEM, KEEP_DELETED).
pub fn prune(conn: &Connection) -> R<()> {
    conn.execute(
        &format!(
            "DELETE FROM task_history WHERE (task, modified, deleted) IN (
               SELECT task, modified, deleted FROM (SELECT task, modified, deleted, row_number() OVER (PARTITION BY task ORDER BY at DESC) rn FROM task_history)
               WHERE rn > {KEEP_PER_ITEM})"
        ),
        [],
    )
    .map_err(e)?;
    conn.execute(
        "DELETE FROM task_history WHERE task IN (SELECT task FROM task_history WHERE deleted=1 AND at<?1)
           AND NOT EXISTS(SELECT 1 FROM task t WHERE t.id=task_history.task)",
        [now_ms() - KEEP_DELETED],
    )
    .map_err(e)?;
    Ok(())
}

/// Replay transaction files (zips, decrypted, in order) into a scratch database and keep
/// the versions they hold that this device doesn't have yet. Returns how many were added.
pub fn import_transactions(store: &Store, zips: &[Vec<u8>]) -> R<usize> {
    if zips.is_empty() {
        return Ok(0);
    }
    let scratch = Store::open(Connection::open_in_memory().map_err(e)?)?;
    scratch.set_ctl("track", 0)?;
    scratch.set_ctl("undo", 0)?;
    for z in zips {
        // A file that won't parse just doesn't contribute history.
        let _ = crate::sync::apply_zip(&scratch, z);
    }
    let rows: Vec<(String, i64, i64, i64, String)> = {
        let mut st = scratch.conn.prepare("SELECT task, modified, deleted, at, snap FROM task_history WHERE deleted=0").map_err(e)?;
        let v = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        v
    };
    let mut added = 0;
    let mut ins = store
        .conn
        .prepare("INSERT OR IGNORE INTO task_history(task, modified, deleted, at, src, grp, snap) VALUES(?1,?2,?3,?4,'sync',-1,?5)")
        .map_err(e)?;
    for (task, modified, deleted, at, snap) in rows {
        added += ins.execute(params![task, modified, deleted, at, snap]).map_err(e)?;
    }
    Ok(added)
}
