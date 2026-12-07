//! Custom alerts on items: extra reminders, either relative to the due date ("1 hour before
//! due") or at a fixed time. Shown by the in-app notifications (see `query::reminders`).
//!
//! Not part of the OmniFocus format (OmniFocus's own notification storage is undocumented):
//! kept in `task_alert`, one row per item holding its whole list, and synced through
//! `Focus Settings/alerts.json` with the newest change per item winning:
//! `{"version":1,"alerts":{"<task id>":{"list":[{"before":3600000},{"at":ms}],"modified":ms}}}`.
//! An empty list records that an item's alerts were removed. Alerts aren't part of undo.

use crate::calsync::open;
use crate::ofocus::crypt::DocKey;
use crate::ops::{e, s, R};
use crate::sync::Dav;
use crate::util::now_ms;
use crate::Store;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

const FILE: &str = "alerts.json";
const MAX_ALERTS: usize = 10;
/// Entries for items that no longer exist are dropped from the file after this long.
const ORPHAN_TTL: i64 = 90 * 86_400_000;

/// Validate and normalize an alert list: `{"before": ms ≥ 0}` or `{"at": ms}`, deduplicated.
fn normalize(list: &Value) -> R<Vec<Value>> {
    let arr = list.as_array().ok_or("alerts must be a list")?;
    if arr.len() > MAX_ALERTS {
        return Err(format!("at most {MAX_ALERTS} alerts per item"));
    }
    let mut out: Vec<Value> = Vec::new();
    for a in arr {
        let v = if let Some(b) = a.get("before").and_then(|x| x.as_i64()) {
            if !(0..=366 * 86_400_000).contains(&b) {
                return Err("alert offset out of range".into());
            }
            json!({ "before": b })
        } else if let Some(t) = a.get("at").and_then(|x| x.as_i64()) {
            json!({ "at": t })
        } else {
            return Err("an alert needs 'before' or 'at'".into());
        };
        if !out.contains(&v) {
            out.push(v);
        }
    }
    out.sort_by_key(|v| (v.get("at").is_some(), v["before"].as_i64().or(v["at"].as_i64()).map(|n| if v.get("before").is_some() { -n } else { n })));
    Ok(out)
}

pub fn get(conn: &Connection, task: &str) -> R<Value> {
    let spec: Option<String> =
        conn.query_row("SELECT spec FROM task_alert WHERE task=?1", [task], |r| r.get(0)).optional().map_err(e)?;
    Ok(spec.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_else(|| json!([])))
}

fn put(conn: &Connection, task: &str, list: &[Value]) -> R<()> {
    conn.execute(
        "INSERT INTO task_alert(task, spec, modified, dirty) VALUES(?1, ?2, ?3, 1)
         ON CONFLICT(task) DO UPDATE SET spec=excluded.spec, modified=max(excluded.modified, task_alert.modified + 1), dirty=1",
        params![task, Value::Array(list.to_vec()).to_string(), now_ms()],
    )
    .map_err(e)?;
    Ok(())
}

/// `alerts.set {id, alerts: [...]}` → the normalized list.
pub fn set(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    let ok: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM task WHERE id=?1)", [id], |r| r.get(0)).map_err(e)?;
    if !ok {
        return Err("item not found".into());
    }
    let list = normalize(a.get("alerts").unwrap_or(&json!([])))?;
    let had: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM task_alert WHERE task=?1)", [id], |r| r.get(0)).map_err(e)?;
    if list.is_empty() && !had {
        return Ok(json!([]));
    }
    put(conn, id, &list)?;
    Ok(Value::Array(list))
}

/// Copy `from`'s alerts onto `to` (duplicates, templates). `relative_only` skips fixed-time
/// alerts, which wouldn't mean anything on a copy with shifted dates.
pub fn copy(conn: &Connection, from: &str, to: &str, relative_only: bool) -> R<()> {
    let list: Vec<Value> = get(conn, from)?
        .as_array()
        .into_iter()
        .flatten()
        .filter(|v| !relative_only || v.get("before").is_some())
        .cloned()
        .collect();
    if !list.is_empty() {
        put(conn, to, &list)?;
    }
    Ok(())
}

/// Sync `Focus Settings/alerts.json` (see the module docs). Newest change per item wins.
pub async fn sync_alerts<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let path = format!("{dir}/{FILE}");
    let listing = dav.list(dir).await?;
    let mut remote: BTreeMap<String, (Value, i64)> = BTreeMap::new();
    if listing.as_ref().is_some_and(|l| l.iter().any(|f| f.name == FILE)) {
        let raw = open(FILE, dav.get(&path).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {FILE}: {err}"))?;
        for (id, p) in v.get("alerts").and_then(|x| x.as_object()).into_iter().flatten() {
            let list = normalize(p.get("list").unwrap_or(&json!([]))).map(Value::Array).unwrap_or_else(|_| json!([]));
            remote.insert(id.clone(), (list, p.get("modified").and_then(|x| x.as_i64()).unwrap_or(0)));
        }
    }
    let locals: Vec<(String, Value, i64, bool)> = {
        let mut st = store.conn.prepare("SELECT task, spec, modified, dirty FROM task_alert").map_err(e)?;
        let rows = st
            .query_map([], |r| {
                let spec: String = r.get(1)?;
                Ok((r.get(0)?, serde_json::from_str(&spec).unwrap_or_else(|_| json!([])), r.get(2)?, r.get(3)?))
            })
            .map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    let (mut changed, mut pulled) = (false, 0);
    let mut clean = Vec::new();
    for (id, list, m, dirty) in &locals {
        match remote.get(id) {
            Some((rl, rm)) if !(*dirty && m >= rm) => {
                if rl != list || rm != m {
                    store
                        .conn
                        .execute("UPDATE task_alert SET spec=?2, modified=?3, dirty=0 WHERE task=?1", params![id, rl.to_string(), rm])
                        .map_err(e)?;
                    pulled += 1;
                } else if *dirty {
                    clean.push((id.clone(), *m));
                }
            }
            r => {
                if *dirty {
                    if r != Some(&(list.clone(), *m)) {
                        remote.insert(id.clone(), (list.clone(), *m));
                        changed = true;
                    }
                    clean.push((id.clone(), *m));
                }
            }
        }
    }
    for (id, (list, m)) in &remote {
        if !locals.iter().any(|l| &l.0 == id) {
            store
                .conn
                .execute("INSERT OR IGNORE INTO task_alert(task, spec, modified, dirty) VALUES(?1, ?2, ?3, 0)", params![id, list.to_string(), m])
                .map_err(e)?;
            pulled += 1;
        }
    }
    // Forget alerts of items deleted long ago (here and in the file, next time it's written).
    let cutoff = now_ms() - ORPHAN_TTL;
    let gone: Vec<String> = {
        let mut st = store
            .conn
            .prepare("SELECT task FROM task_alert a WHERE modified<?1 AND NOT EXISTS(SELECT 1 FROM task t WHERE t.id=a.task)")
            .map_err(e)?;
        let v = st.query_map([cutoff], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for id in &gone {
        store.conn.execute("DELETE FROM task_alert WHERE task=?1", [id]).map_err(e)?;
        if remote.remove(id).is_some() {
            changed = true;
        }
    }
    if changed {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        let alerts: serde_json::Map<String, Value> =
            remote.iter().map(|(id, (l, m))| (id.clone(), json!({ "list": l, "modified": m }))).collect();
        let body = serde_json::to_vec_pretty(&json!({ "version": 1, "alerts": alerts })).unwrap();
        let body = match key {
            Some(k) => k.encrypt(FILE, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(&path, body, if key.is_some() { "application/octet-stream" } else { "application/json" }).await?;
    }
    for (id, m) in clean {
        store.conn.execute("UPDATE task_alert SET dirty=0 WHERE task=?1 AND modified=?2", params![id, m]).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "pushed": changed }))
}
