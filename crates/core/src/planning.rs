//! Planning data per item, beyond what OmniFocus stores: an estimate range, "waits on" links to
//! other items (anywhere, across projects), and time spent from the timer.
//!
//! OmniFocus keeps the single estimate (the most likely duration); the range and links live in
//! `task_plan`, one JSON spec per item, synced through `Focus Settings/planning.json` with the
//! newest change per item winning, like alerts:
//! `{"version":1,"items":{"<id>":{"spec":{"lo":60,"hi":240,"after":["<id>"],"spent":5400000},"modified":ms}}}`
//! (`lo`/`hi` in minutes, `spent` in milliseconds). An item that waits on another that isn't
//! finished is blocked, like an on-hold tag blocks it (derive.rs).

use crate::calsync::open;
use crate::ofocus::crypt::DocKey;
use crate::ops::{e, s, R};
use crate::sync::Dav;
use crate::util::now_ms;
use crate::Store;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};

const FILE: &str = "planning.json";
const MAX_LINKS: usize = 50;
const MAX_MINUTES: i64 = 1_000_000;
const ORPHAN_TTL: i64 = 90 * 86_400_000;

pub fn get(conn: &Connection, task: &str) -> R<Map<String, Value>> {
    let spec: Option<String> = conn.query_row("SELECT spec FROM task_plan WHERE task=?1", [task], |r| r.get(0)).optional().map_err(e)?;
    Ok(spec.and_then(|s| serde_json::from_str::<Value>(&s).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default())
}

fn put(conn: &Connection, task: &str, spec: &Map<String, Value>) -> R<()> {
    conn.execute(
        "INSERT INTO task_plan(task, spec, modified, dirty) VALUES(?1, ?2, ?3, 1)
         ON CONFLICT(task) DO UPDATE SET spec=excluded.spec, modified=max(excluded.modified, task_plan.modified + 1), dirty=1",
        params![task, Value::Object(spec.clone()).to_string(), now_ms()],
    )
    .map_err(e)?;
    Ok(())
}

fn exists(conn: &Connection, id: &str) -> R<bool> {
    conn.query_row("SELECT EXISTS(SELECT 1 FROM task WHERE id=?1)", [id], |r| r.get(0)).map_err(e)
}

fn after_of(conn: &Connection, id: &str) -> R<Vec<String>> {
    Ok(get(conn, id)?.get("after").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default())
}

/// Ancestors of `id` (not including it).
fn ancestors(conn: &Connection, id: &str) -> R<HashSet<String>> {
    let mut st = conn
        .prepare_cached("WITH RECURSIVE a(id) AS (SELECT parent FROM task WHERE id=?1 UNION SELECT t.parent FROM task t JOIN a ON t.id=a.id WHERE t.parent IS NOT NULL) SELECT id FROM a WHERE id IS NOT NULL")
        .map_err(e)?;
    let v = st.query_map([id], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
    Ok(v)
}

/// Would `id` waiting on `target` close a loop of links (or link an item to its own group)?
fn creates_cycle(conn: &Connection, id: &str, target: &str) -> R<bool> {
    if id == target || ancestors(conn, id)?.contains(target) || ancestors(conn, target)?.contains(id) {
        return Ok(true);
    }
    // Does target (or anything inside or above it) already wait, transitively, on id or its relatives?
    let mut mine = ancestors(conn, id)?;
    mine.insert(id.to_string());
    let mut seen = HashSet::new();
    let mut stack = vec![target.to_string()];
    while let Some(x) = stack.pop() {
        if !seen.insert(x.clone()) {
            continue;
        }
        if mine.contains(&x) {
            return Ok(true);
        }
        let mut next = after_of(conn, &x)?;
        next.extend(ancestors(conn, &x)?);
        stack.extend(next);
    }
    Ok(false)
}

/// `planning.set {id, lo?, hi?, after?}`: `lo`/`hi` minutes (null clears), `after` replaces the links.
pub fn set(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    if !exists(conn, id)? {
        return Err("item not found".into());
    }
    let mut spec = get(conn, id)?;
    let num = |k: &str| -> R<Option<Option<i64>>> {
        match a.get(k) {
            None => Ok(None),
            Some(Value::Null) => Ok(Some(None)),
            Some(v) => {
                let n = v.as_i64().ok_or(format!("{k} must be minutes"))?;
                if !(0..=MAX_MINUTES).contains(&n) {
                    return Err(format!("{k} out of range"));
                }
                Ok(Some(Some(n)))
            }
        }
    };
    for k in ["lo", "hi"] {
        match num(k)? {
            Some(Some(n)) => {
                spec.insert(k.into(), json!(n));
            }
            Some(None) => {
                spec.remove(k);
            }
            None => {}
        }
    }
    if let (Some(lo), Some(hi)) = (spec.get("lo").and_then(|v| v.as_i64()), spec.get("hi").and_then(|v| v.as_i64())) {
        if lo > hi {
            return Err("The shortest estimate is longer than the longest".into());
        }
    }
    if let Some(list) = a.get("after") {
        let list = list.as_array().ok_or("after must be a list")?;
        if list.len() > MAX_LINKS {
            return Err(format!("at most {MAX_LINKS} links per item"));
        }
        let mut out: Vec<String> = Vec::new();
        for t in list.iter().filter_map(|x| x.as_str()) {
            if out.iter().any(|x| x == t) {
                continue;
            }
            if !exists(conn, t)? {
                return Err("linked item not found".into());
            }
            if creates_cycle(conn, id, t)? {
                let n: String = conn.query_row("SELECT name FROM task WHERE id=?1", [t], |r| r.get(0)).map_err(e)?;
                return Err(format!("Can't wait on “{n}”: it would wait on this item in turn"));
            }
            out.push(t.to_string());
        }
        if out.is_empty() {
            spec.remove("after");
        } else {
            spec.insert("after".into(), json!(out));
        }
    }
    put(conn, id, &spec)?;
    describe(conn, id)
}

/// `planning.addTime {id, ms}`: add timed work (the timer's stop).
pub fn add_time(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    let ms = a.get("ms").and_then(|v| v.as_i64()).filter(|m| *m > 0 && *m < 7 * 86_400_000).ok_or("bad duration")?;
    if !exists(conn, id)? {
        return Err("item not found".into());
    }
    let mut spec = get(conn, id)?;
    let total = spec.get("spent").and_then(|v| v.as_i64()).unwrap_or(0) + ms;
    spec.insert("spent".into(), json!(total));
    put(conn, id, &spec)?;
    describe(conn, id)
}

/// `planning {id}` → the spec, with names for the linked items and items waiting on this one.
pub fn describe(conn: &Connection, id: &str) -> R<Value> {
    let spec = get(conn, id)?;
    let name = |t: &str| -> R<Option<(String, bool)>> {
        conn.query_row("SELECT name, d_done FROM task WHERE id=?1", [t], |r| Ok((r.get(0)?, r.get(1)?))).optional().map_err(e)
    };
    let mut after = Vec::new();
    for t in after_of(conn, id)? {
        if let Some((n, done)) = name(&t)? {
            after.push(json!({ "id": t, "name": n, "done": done }));
        }
    }
    let mut waiting = Vec::new();
    for t in dependents(conn, &[id.to_string()])? {
        if let Some((n, done)) = name(&t)? {
            waiting.push(json!({ "id": t, "name": n, "done": done }));
        }
    }
    Ok(json!({ "lo": spec.get("lo"), "hi": spec.get("hi"), "spent": spec.get("spent"), "after": after, "waiting": waiting }))
}

/// Items that wait on any of `ids`.
pub fn dependents(conn: &Connection, ids: &[String]) -> R<Vec<String>> {
    if ids.is_empty() {
        return Ok(vec![]);
    }
    let set: HashSet<&str> = ids.iter().map(|s| s.as_str()).collect();
    let mut st = conn.prepare_cached("SELECT p.task, j.value FROM task_plan p, json_each(p.spec, '$.after') j").map_err(e)?;
    let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(e)?;
    let mut out = Vec::new();
    for r in rows {
        let (t, dep) = r.map_err(e)?;
        if set.contains(dep.as_str()) && !out.contains(&t) {
            out.push(t);
        }
    }
    Ok(out)
}

/// Items blocked by a link to something unfinished (that still exists).
pub fn blocked(conn: &Connection) -> rusqlite::Result<HashSet<String>> {
    let mut st = conn.prepare_cached(
        "SELECT DISTINCT p.task FROM task_plan p, json_each(p.spec, '$.after') j JOIN task t ON t.id=j.value
         WHERE t.completed IS NULL AND t.dropped IS NULL AND t.d_done=0",
    )?;
    let v = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
    Ok(v)
}

/// How long work actually takes compared to its estimate, from timed, completed actions:
/// (median ratio, all ratios). Needs a few to mean anything.
pub fn calibration(conn: &Connection) -> R<(f64, Vec<f64>)> {
    let mut st = conn
        .prepare(
            "SELECT CAST(json_extract(p.spec,'$.spent') AS REAL) / (t.est * 60000.0) FROM task_plan p JOIN task t ON t.id=p.task
             WHERE t.completed IS NOT NULL AND t.est > 0 AND json_extract(p.spec,'$.spent') >= 60000
             ORDER BY t.completed DESC LIMIT 200",
        )
        .map_err(e)?;
    let mut v: Vec<f64> = st.query_map([], |r| r.get(0)).map_err(e)?.filter_map(|r| r.ok()).filter(|x: &f64| x.is_finite()).map(|x| x.clamp(0.1, 10.0)).collect();
    if v.len() < 5 {
        return Ok((1.0, v));
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let m = v[v.len() / 2];
    Ok((m.clamp(0.33, 3.0), v))
}

/// Sync `Focus Settings/planning.json`. Returns whether links changed (blocked states need deriving).
pub async fn sync_planning<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let path = format!("{dir}/{FILE}");
    let listing = dav.list(dir).await?;
    let mut remote: BTreeMap<String, (Value, i64)> = BTreeMap::new();
    if listing.as_ref().is_some_and(|l| l.iter().any(|f| f.name == FILE)) {
        let raw = open(FILE, dav.get(&path).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {FILE}: {err}"))?;
        for (id, p) in v.get("items").and_then(|x| x.as_object()).into_iter().flatten() {
            let spec = p.get("spec").filter(|x| x.is_object()).cloned().unwrap_or_else(|| json!({}));
            remote.insert(id.clone(), (spec, p.get("modified").and_then(|x| x.as_i64()).unwrap_or(0)));
        }
    }
    let locals: Vec<(String, Value, i64, bool)> = {
        let mut st = store.conn.prepare("SELECT task, spec, modified, dirty FROM task_plan").map_err(e)?;
        let rows = st
            .query_map([], |r| {
                let spec: String = r.get(1)?;
                Ok((r.get(0)?, serde_json::from_str(&spec).unwrap_or_else(|_| json!({})), r.get(2)?, r.get(3)?))
            })
            .map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    let (mut changed, mut pulled, mut links) = (false, 0, false);
    let mut clean = Vec::new();
    let ids: HashSet<String> = locals.iter().map(|l| l.0.clone()).collect();
    for (id, spec, m, dirty) in &locals {
        match remote.get(id) {
            Some((rs, rm)) if !(*dirty && m >= rm) => {
                if rs != spec || rm != m {
                    links |= rs.get("after") != spec.get("after");
                    store
                        .conn
                        .execute("UPDATE task_plan SET spec=?2, modified=?3, dirty=0 WHERE task=?1", params![id, rs.to_string(), rm])
                        .map_err(e)?;
                    pulled += 1;
                } else if *dirty {
                    clean.push((id.clone(), *m));
                }
            }
            r => {
                if *dirty {
                    if r != Some(&(spec.clone(), *m)) {
                        remote.insert(id.clone(), (spec.clone(), *m));
                        changed = true;
                    }
                    clean.push((id.clone(), *m));
                }
            }
        }
    }
    for (id, (spec, m)) in &remote {
        if !ids.contains(id) {
            links |= spec.get("after").is_some();
            store
                .conn
                .execute("INSERT OR IGNORE INTO task_plan(task, spec, modified, dirty) VALUES(?1, ?2, ?3, 0)", params![id, spec.to_string(), m])
                .map_err(e)?;
            pulled += 1;
        }
    }
    let cutoff = now_ms() - ORPHAN_TTL;
    let gone: Vec<String> = {
        let mut st = store
            .conn
            .prepare("SELECT task FROM task_plan p WHERE modified<?1 AND NOT EXISTS(SELECT 1 FROM task t WHERE t.id=p.task)")
            .map_err(e)?;
        let v = st.query_map([cutoff], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for id in &gone {
        store.conn.execute("DELETE FROM task_plan WHERE task=?1", [id]).map_err(e)?;
        changed |= remote.remove(id).is_some();
    }
    if changed {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        let items: Map<String, Value> = remote.iter().map(|(id, (s, m))| (id.clone(), json!({ "spec": s, "modified": m }))).collect();
        let body = serde_json::to_vec(&json!({ "version": 1, "items": items })).unwrap();
        let body = match key {
            Some(k) => k.encrypt(FILE, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(&path, body, if key.is_some() { "application/octet-stream" } else { "application/json" }).await?;
    }
    for (id, m) in clean {
        store.conn.execute("UPDATE task_plan SET dirty=0 WHERE task=?1 AND modified=?2", params![id, m]).map_err(e)?;
    }
    if links {
        crate::derive::derive(&store.conn, crate::derive::Scope::All).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "pushed": changed }))
}
