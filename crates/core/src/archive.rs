//! Archive: move old completed and dropped items out of the database, like OmniFocus's
//! "Move Old Data to Archive", but kept where every device can see it.
//!
//! Archiving deletes the items (so the database and OmniFocus stay lean) and keeps a
//! snapshot of each archived tree in `archive`, synced through `Focus Archive/archive.json`
//! (encrypted with the database; newest change per item wins; a restored or discarded entry
//! is a tombstone, `snap = null`, kept for 180 days). Archived items can be searched and
//! restored, with their original ids. Items with attachments aren't archived.

use crate::calsync::open;
use crate::ofocus::crypt::DocKey;
use crate::ops::{e, s, R};
use crate::sync::Dav;
use crate::util::now_ms;
use crate::Store;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const FOLDER: &str = "Focus Archive";
const FILE: &str = "archive.json";
const TOMBSTONE_TTL: i64 = 180 * 86_400_000;

/// Roots to archive: done (completed or dropped) before `before`, with nothing still open
/// under them, and not already inside another archived root.
fn roots(conn: &Connection, before: i64) -> R<Vec<String>> {
    let done = "(COALESCE(t.completed, t.dropped, CASE WHEN t.pstatus IN ('done','dropped') THEN t.modified END))";
    let mut st = conn
        .prepare(&format!(
            "SELECT t.id FROM task t WHERE {done} IS NOT NULL AND {done} < ?1
               AND NOT EXISTS(WITH RECURSIVE s(id) AS (SELECT t.id UNION ALL SELECT k.id FROM task k JOIN s ON k.parent=s.id)
                              SELECT 1 FROM task k JOIN s ON k.id=s.id WHERE k.completed IS NULL AND k.dropped IS NULL
                                AND NOT (k.is_project=1 AND k.pstatus IN ('done','dropped')))
               -- Items with attachments stay: the archive keeps text, not files.
               AND NOT EXISTS(WITH RECURSIVE s(id) AS (SELECT t.id UNION ALL SELECT k.id FROM task k JOIN s ON k.parent=s.id)
                              SELECT 1 FROM attachment x JOIN s ON x.task=s.id)
             ORDER BY t.d_depth"
        ))
        .map_err(e)?;
    let ids: Vec<String> = st.query_map([before], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    // Keep only the topmost of nested candidates.
    let set: std::collections::HashSet<&str> = ids.iter().map(|s| s.as_str()).collect();
    let mut out = Vec::new();
    for id in &ids {
        let mut cur: Option<String> = conn.query_row("SELECT parent FROM task WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
        let mut nested = false;
        while let Some(p) = cur {
            if set.contains(p.as_str()) {
                nested = true;
                break;
            }
            cur = conn.query_row("SELECT parent FROM task WHERE id=?1", [&p], |r| r.get(0)).optional().map_err(e)?.flatten();
        }
        if !nested {
            out.push(id.clone());
        }
    }
    Ok(out)
}

fn snapshot(conn: &Connection, id: &str) -> R<Value> {
    let mut v: Map<String, Value> = conn
        .query_row(
            "SELECT t.name, t.note, t.rt, t.is_project, t.completed, t.dropped, t.defer, t.due, t.planned, t.flagged, t.est, t.added,
                    t.pstatus, t.seq, t.singleton, t.parent, t.folder, p.name, f.name, t.rrule, t.rmethod, t.extra
             FROM task t LEFT JOIN task p ON p.id=t.d_project AND p.id<>t.id LEFT JOIN folder f ON f.id=COALESCE(t.folder, p.folder) WHERE t.id=?1",
            [id],
            |r| {
                let mut m = Map::new();
                for (i, k) in ["name", "note", "rt", "is_project", "completed", "dropped", "defer", "due", "planned", "flagged", "est", "added",
                               "pstatus", "seq", "singleton", "parent", "folder", "project_name", "folder_name", "rrule", "rmethod", "extra"]
                    .iter()
                    .enumerate()
                {
                    let val: rusqlite::types::Value = r.get(i)?;
                    m.insert(k.to_string(), match val {
                        rusqlite::types::Value::Integer(n) => json!(n),
                        rusqlite::types::Value::Text(s) => json!(s),
                        rusqlite::types::Value::Real(f) => json!(f),
                        _ => Value::Null,
                    });
                }
                Ok(m)
            },
        )
        .map_err(e)?;
    v.insert("id".into(), json!(id));
    let tags: Vec<Value> = {
        let mut st = conn
            .prepare_cached("SELECT g.id, g.name FROM task_tag x JOIN tag g ON g.id=x.tag WHERE x.task=?1 ORDER BY x.rank_task")
            .map_err(e)?;
        let v = st
            .query_map([id], |r| Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)? })))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        v
    };
    v.insert("tags".into(), json!(tags));
    let kids: Vec<String> = {
        let mut st = conn.prepare_cached("SELECT id FROM task WHERE parent=?1 ORDER BY rank, id").map_err(e)?;
        let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    v.insert("children".into(), Value::Array(kids.iter().map(|k| snapshot(conn, k)).collect::<R<_>>()?));
    Ok(Value::Object(v))
}

fn count(v: &Value) -> usize {
    1 + v["children"].as_array().map_or(0, |c| c.iter().map(count).sum())
}

/// `archive.preview {before}` → how many items archiving would move.
pub fn preview(conn: &Connection, a: &Value) -> R<Value> {
    let before = a.get("before").and_then(|v| v.as_i64()).ok_or("missing before")?;
    let roots = roots(conn, before)?;
    let mut items = 0;
    for r in &roots {
        items += conn
            .query_row("WITH RECURSIVE s(id) AS (SELECT ?1 UNION ALL SELECT t.id FROM task t JOIN s ON t.parent=s.id) SELECT count(*) FROM s", [r], |x| x.get::<_, i64>(0))
            .map_err(e)?;
    }
    let projects: i64 = roots
        .iter()
        .map(|r| conn.query_row("SELECT is_project FROM task WHERE id=?1", [r], |x| x.get::<_, i64>(0)).unwrap_or(0))
        .sum();
    Ok(json!({ "roots": roots.len(), "items": items, "projects": projects }))
}

/// `archive.run {before}`: archive everything done before that time. Runs inside a mutation
/// (the deletions sync to OmniFocus); item history marks them archived, not deleted.
pub fn run(conn: &Connection, a: &Value) -> R<Value> {
    let before = a.get("before").and_then(|v| v.as_i64()).ok_or("missing before")?;
    if before > now_ms() {
        return Err("Pick a date in the past".into());
    }
    let roots = roots(conn, before)?;
    let now = now_ms();
    let mut items = 0;
    conn.execute("UPDATE ctl SET v=2 WHERE k='hist'", []).map_err(e)?;
    let r = (|| {
        for (i, id) in roots.iter().enumerate() {
            let snap = snapshot(conn, id)?;
            items += count(&snap);
            conn.execute(
                "INSERT INTO archive(id, snap, archived, modified, dirty) VALUES(?1, ?2, ?3, ?3, 1)
                 ON CONFLICT(id) DO UPDATE SET snap=excluded.snap, archived=excluded.archived, modified=max(excluded.modified, archive.modified+1), dirty=1",
                params![id, snap.to_string(), now + i as i64],
            )
            .map_err(e)?;
            let ids: Vec<String> = {
                let mut st = conn
                    .prepare_cached("WITH RECURSIVE s(id) AS (SELECT ?1 UNION ALL SELECT t.id FROM task t JOIN s ON t.parent=s.id) SELECT id FROM s")
                    .map_err(e)?;
                let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
                v
            };
            for t in ids.iter().rev() {
                conn.execute("DELETE FROM task WHERE id=?1", [t]).map_err(e)?;
                conn.execute("DELETE FROM task_tag WHERE task=?1", [t]).map_err(e)?;
            }
        }
        Ok::<_, String>(())
    })();
    conn.execute("UPDATE ctl SET v=1 WHERE k='hist'", []).map_err(e)?;
    r?;
    Ok(json!({ "roots": roots.len(), "items": items }))
}

fn matches(v: &Value, q: &str) -> bool {
    v["name"].as_str().is_some_and(|n| n.to_lowercase().contains(q))
        || v["note"].as_str().is_some_and(|n| n.to_lowercase().contains(q))
        || v["children"].as_array().is_some_and(|c| c.iter().any(|k| matches(k, q)))
}

/// `archive.list {q?}` → archived trees, most recently finished first.
pub fn list(conn: &Connection, a: &Value) -> R<Value> {
    let q = s(a, "q").unwrap_or("").trim().to_lowercase();
    let mut st = conn.prepare("SELECT id, snap, archived FROM archive WHERE snap IS NOT NULL").map_err(e)?;
    let mut items: Vec<Value> = st
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))
        .map_err(e)?
        .filter_map(|r| r.ok())
        .filter_map(|(id, raw, archived)| {
            let v: Value = serde_json::from_str(&raw).ok()?;
            (q.is_empty() || matches(&v, &q)).then(|| {
                json!({ "id": id, "archived": archived, "count": count(&v), "item": v })
            })
        })
        .collect();
    let done = |v: &Value| v["item"]["completed"].as_i64().or(v["item"]["dropped"].as_i64()).unwrap_or(0);
    items.sort_by_key(|v| -done(v));
    let total = items.len();
    items.truncate(500);
    Ok(json!({ "items": items, "total": total }))
}

fn restore_tree(conn: &Connection, v: &Value, parent: Option<&str>, top: bool) -> R<usize> {
    let id = v["id"].as_str().ok_or("bad archive entry")?;
    if conn.query_row("SELECT EXISTS(SELECT 1 FROM task WHERE id=?1)", [id], |r| r.get::<_, bool>(0)).map_err(e)? {
        return Ok(0);
    }
    let is_project = v["is_project"].as_i64() == Some(1);
    let exists = |table: &str, x: Option<&str>| -> R<Option<String>> {
        match x {
            Some(i) => Ok(conn
                .query_row(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=?1)"), [i], |r| r.get::<_, bool>(0))
                .map_err(e)?
                .then(|| i.to_string())),
            None => Ok(None),
        }
    };
    let parent = if top { if is_project { None } else { exists("task", v["parent"].as_str())? } } else { parent.map(String::from) };
    let folder = if is_project { exists("folder", v["folder"].as_str())? } else { None };
    let rank: i64 = conn.query_row("SELECT COALESCE(MAX(rank),0)+1 FROM task WHERE parent IS ?1", [&parent], |r| r.get(0)).map_err(e)?;
    let gi = |k: &str| v[k].as_i64();
    let gs = |k: &str| v[k].as_str().map(String::from);
    conn.execute(
        "INSERT INTO task(id,parent,folder,is_project,inbox,name,note,rt,rank,added,modified,defer,due,planned,completed,dropped,flagged,est,
                          pstatus,seq,singleton,rrule,rmethod,extra)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24)",
        params![
            id, parent, folder, is_project as i64, (!is_project && parent.is_none()) as i64, gs("name").unwrap_or_default(),
            gs("note").unwrap_or_default(), gs("rt"), rank, gi("added").unwrap_or_else(now_ms), now_ms(), gi("defer"), gi("due"),
            gi("planned"), gi("completed"), gi("dropped"), gi("flagged").unwrap_or(0), gi("est"), gs("pstatus"), gi("seq").unwrap_or(0),
            gi("singleton").unwrap_or(0), gs("rrule"), gs("rmethod"), gs("extra")
        ],
    )
    .map_err(e)?;
    conn.execute("DELETE FROM known WHERE kind='task' AND id=?1", [id]).map_err(e)?;
    for (i, t) in v["tags"].as_array().into_iter().flatten().enumerate() {
        if let Some(tid) = exists("tag", t["id"].as_str())? {
            conn.execute(
                "INSERT OR IGNORE INTO task_tag(link,task,tag,rank_task,rank_tag) VALUES(lower(hex(randomblob(6))),?1,?2,?3,
                   (SELECT COALESCE(MAX(rank_tag),0)+1 FROM task_tag WHERE tag=?2))",
                params![id, tid, i as i64],
            )
            .map_err(e)?;
        }
    }
    let mut n = 1;
    for k in v["children"].as_array().into_iter().flatten() {
        n += restore_tree(conn, k, Some(id), false)?;
    }
    Ok(n)
}

fn tombstone(conn: &Connection, id: &str) -> R<()> {
    conn.execute("UPDATE archive SET snap=NULL, modified=max(?2, modified+1), dirty=1 WHERE id=?1", params![id, now_ms()]).map_err(e)?;
    Ok(())
}

/// `archive.restore {id}`: put an archived tree back, with its ids, tags that still exist,
/// and under its old parent if that's still there.
pub fn restore(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    let raw: String = conn
        .query_row("SELECT snap FROM archive WHERE id=?1 AND snap IS NOT NULL", [id], |r| r.get(0))
        .optional()
        .map_err(e)?
        .ok_or("Not in the archive")?;
    let v: Value = serde_json::from_str(&raw).map_err(e)?;
    let n = restore_tree(conn, &v, None, true)?;
    tombstone(conn, id)?;
    Ok(json!({ "id": id, "items": n }))
}

/// `archive.discard {id}`: remove an entry from the archive for good.
pub fn discard(conn: &Connection, a: &Value) -> R<Value> {
    tombstone(conn, s(a, "id").ok_or("missing id")?)?;
    Ok(Value::Null)
}

/// Sync `Focus Archive/archive.json`: `{"version":1,"items":{"<id>":{"snap":{…}|null,"archived":ms,"modified":ms}}}`.
pub async fn sync_archive<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let path = format!("{dir}/{FILE}");
    let listing = dav.list(dir).await?;
    type Entry = (Option<String>, i64, i64); // snap, archived, modified
    let mut remote: BTreeMap<String, Entry> = BTreeMap::new();
    if listing.as_ref().is_some_and(|l| l.iter().any(|f| f.name == FILE)) {
        let raw = open(FILE, dav.get(&path).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {FILE}: {err}"))?;
        for (id, p) in v.get("items").and_then(|x| x.as_object()).into_iter().flatten() {
            let snap = p.get("snap").filter(|x| !x.is_null()).map(|x| x.to_string());
            remote.insert(id.clone(), (snap, p["archived"].as_i64().unwrap_or(0), p["modified"].as_i64().unwrap_or(0)));
        }
    }
    let locals: Vec<(String, Option<String>, i64, i64, bool)> = {
        let mut st = store.conn.prepare("SELECT id, snap, archived, modified, dirty FROM archive").map_err(e)?;
        let v = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        v
    };
    let (mut changed, mut pulled) = (false, 0);
    let mut clean = Vec::new();
    let local_ids: std::collections::HashSet<&str> = locals.iter().map(|l| l.0.as_str()).collect();
    for (id, snap, archived, m, dirty) in &locals {
        match remote.get(id) {
            Some((rs, ra, rm)) if !(*dirty && m >= rm) => {
                if rs != snap || rm != m {
                    store
                        .conn
                        .execute("UPDATE archive SET snap=?2, archived=?3, modified=?4, dirty=0 WHERE id=?1", params![id, rs, ra, rm])
                        .map_err(e)?;
                    pulled += 1;
                } else if *dirty {
                    clean.push((id.clone(), *m));
                }
            }
            r => {
                if *dirty {
                    if r.map(|x| (&x.0, x.2)) != Some((snap, *m)) {
                        remote.insert(id.clone(), (snap.clone(), *archived, *m));
                        changed = true;
                    }
                    clean.push((id.clone(), *m));
                }
            }
        }
    }
    for (id, (snap, archived, m)) in &remote {
        if !local_ids.contains(id.as_str()) {
            store
                .conn
                .execute("INSERT OR IGNORE INTO archive(id, snap, archived, modified, dirty) VALUES(?1,?2,?3,?4,0)", params![id, snap, archived, m])
                .map_err(e)?;
            pulled += 1;
        }
    }
    // Old tombstones go, here and in the file.
    let cutoff = now_ms() - TOMBSTONE_TTL;
    let before = remote.len();
    remote.retain(|_, (snap, _, m)| snap.is_some() || *m >= cutoff);
    changed |= remote.len() != before;
    store.conn.execute("DELETE FROM archive WHERE snap IS NULL AND modified<?1 AND dirty=0", [cutoff]).map_err(e)?;
    if changed {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        let items: Map<String, Value> = remote
            .iter()
            .map(|(id, (snap, a, m))| {
                let snap = snap.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()).unwrap_or(Value::Null);
                (id.clone(), json!({ "snap": snap, "archived": a, "modified": m }))
            })
            .collect();
        let body = serde_json::to_vec(&json!({ "version": 1, "items": items })).unwrap();
        let body = match key {
            Some(k) => k.encrypt(FILE, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(&path, body, if key.is_some() { "application/octet-stream" } else { "application/json" }).await?;
    }
    for (id, m) in clean {
        store.conn.execute("UPDATE archive SET dirty=0 WHERE id=?1 AND modified=?2", params![id, m]).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "pushed": changed }))
}
