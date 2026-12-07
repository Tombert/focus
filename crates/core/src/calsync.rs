//! Calendar sync through WebDAV, next to the OmniFocus database:
//!
//!   Focus Calendars/calendars.json   manifest: per calendar name, color, visibility,
//!                                    content hash, modified time; deletion tombstones
//!   Focus Calendars/<uid>.ics        the imported file
//!
//! Each calendar merges on its own: the newer change wins and a newer delete beats an
//! older edit. Files are only downloaded when their hash changes. When the OmniFocus
//! database is encrypted, these files are encrypted with the same document key.
//! The folder sits outside `.ofocus` so OmniFocus itself never sees it.

use crate::calendar::{self, content_hash};
use crate::ofocus::crypt::{self, DocKey};
use crate::ops::{e, R};
use crate::sync::Dav;
use crate::util::now_ms;
use crate::Store;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const FOLDER: &str = "Focus Calendars";
const MANIFEST: &str = "calendars.json";
/// Tombstones older than this are dropped from the manifest.
const TOMBSTONE_TTL: i64 = 180 * 86_400_000;

#[derive(Debug, Clone, PartialEq)]
struct Entry {
    name: String,
    color: String,
    visible: bool,
    hash: String,
    modified: i64,
}

struct Local {
    id: i64,
    uid: String,
    e: Entry,
    dirty: bool,
}

/// The calendar folder for a database dir: its sibling.
pub fn folder_for(db_dir: &str) -> String {
    sibling(db_dir, FOLDER)
}

pub fn sibling(db_dir: &str, name: &str) -> String {
    match db_dir.trim_end_matches('/').rsplit_once('/') {
        Some((parent, _)) if !parent.is_empty() => format!("{parent}/{name}"),
        _ => name.to_string(),
    }
}

pub const SETTINGS_FOLDER: &str = "Focus Settings";
const PROJECTS_FILE: &str = "projects.json";

/// Sync per-project settings (display time zone) through `Focus Settings/projects.json`:
/// `{"version":1,"projects":{"<project id>":{"tz":"Asia/Tokyo"|null,"modified":ms}}}`.
/// Newest change per project wins.
pub async fn sync_project_settings<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let path = format!("{dir}/{PROJECTS_FILE}");
    let listing = dav.list(dir).await?;
    let mut remote: BTreeMap<String, (Option<String>, i64)> = BTreeMap::new();
    if listing.as_ref().is_some_and(|l| l.iter().any(|f| f.name == PROJECTS_FILE)) {
        let raw = open(PROJECTS_FILE, dav.get(&path).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {PROJECTS_FILE}: {err}"))?;
        for (id, p) in v.get("projects").and_then(|x| x.as_object()).into_iter().flatten() {
            let tz = p.get("tz").and_then(|x| x.as_str()).map(String::from);
            remote.insert(id.clone(), (tz, p.get("modified").and_then(|x| x.as_i64()).unwrap_or(0)));
        }
    }
    let locals: Vec<(String, Option<String>, i64, bool)> = {
        let mut st = store.conn.prepare("SELECT project, tz, modified, dirty FROM proj_tz").map_err(e)?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    let (mut changed, mut pulled) = (false, 0);
    let mut clean = Vec::new();
    for (id, tz, modified, dirty) in &locals {
        match remote.get(id) {
            Some((rtz, rmod)) if !(*dirty && modified >= rmod) => {
                if rtz != tz || rmod != modified {
                    store
                        .conn
                        .execute("UPDATE proj_tz SET tz=?2, modified=?3, dirty=0 WHERE project=?1", params![id, rtz, rmod])
                        .map_err(e)?;
                    pulled += 1;
                } else if *dirty {
                    clean.push((id.clone(), *modified));
                }
            }
            r => {
                if *dirty {
                    if r != Some(&(tz.clone(), *modified)) {
                        remote.insert(id.clone(), (tz.clone(), *modified));
                        changed = true;
                    }
                    clean.push((id.clone(), *modified));
                }
            }
        }
    }
    for (id, (tz, m)) in &remote {
        if !locals.iter().any(|l| &l.0 == id) {
            store
                .conn
                .execute("INSERT OR IGNORE INTO proj_tz(project, tz, modified, dirty) VALUES(?1, ?2, ?3, 0)", params![id, tz, m])
                .map_err(e)?;
            pulled += 1;
        }
    }
    if changed {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        let projects: serde_json::Map<String, Value> =
            remote.iter().map(|(id, (tz, m))| (id.clone(), json!({ "tz": tz, "modified": m }))).collect();
        let body = serde_json::to_vec_pretty(&json!({ "version": 1, "projects": projects })).unwrap();
        let body = match key {
            Some(k) => k.encrypt(PROJECTS_FILE, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(&path, body, if key.is_some() { "application/octet-stream" } else { "application/json" }).await?;
    }
    for (id, m) in clean {
        store.conn.execute("UPDATE proj_tz SET dirty=0 WHERE project=?1 AND modified=?2", params![id, m]).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "pushed": changed }))
}

const PERSPECTIVES_FILE: &str = "perspectives.json";

#[derive(Debug, Clone, PartialEq)]
struct Persp {
    name: String,
    icon: String,
    rank: i64,
    spec: Value,
    modified: i64,
}

impl Persp {
    fn same(&self, o: &Persp) -> bool {
        self.name == o.name && self.icon == o.icon && self.rank == o.rank && self.spec == o.spec
    }
}

/// Sync custom perspectives through `Focus Settings/perspectives.json`:
/// `{"version":1,"perspectives":{"<id>":{name,icon,rank,spec,modified}},"deleted":{"<id>":ms}}`.
/// The newest change per perspective wins; a delete beats edits older than it. Perspectives
/// that existed before syncing was added upload on the first sync.
pub async fn sync_perspectives<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let path = format!("{dir}/{PERSPECTIVES_FILE}");
    let listing = dav.list(dir).await?;
    let mut remote: BTreeMap<String, Persp> = BTreeMap::new();
    let mut deleted: BTreeMap<String, i64> = BTreeMap::new();
    if listing.as_ref().is_some_and(|l| l.iter().any(|f| f.name == PERSPECTIVES_FILE)) {
        let raw = open(PERSPECTIVES_FILE, dav.get(&path).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {PERSPECTIVES_FILE}: {err}"))?;
        for (id, p) in v.get("perspectives").and_then(|x| x.as_object()).into_iter().flatten() {
            let Some(spec) = p.get("spec").filter(|s| s.is_object()) else { continue };
            remote.insert(
                id.clone(),
                Persp {
                    name: p.get("name").and_then(|x| x.as_str()).unwrap_or("Perspective").to_string(),
                    icon: p.get("icon").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    rank: p.get("rank").and_then(|x| x.as_i64()).unwrap_or(0),
                    spec: spec.clone(),
                    modified: p.get("modified").and_then(|x| x.as_i64()).unwrap_or(0),
                },
            );
        }
        for (id, at) in v.get("deleted").and_then(|x| x.as_object()).into_iter().flatten() {
            if let Some(at) = at.as_i64() {
                deleted.insert(id.clone(), at);
            }
        }
    }
    let c = &store.conn;
    let locals: BTreeMap<String, Persp> = {
        let mut st = c.prepare("SELECT id,name,icon,rank,spec,modified FROM perspective").map_err(e)?;
        let rows = st
            .query_map([], |r| {
                let spec: String = r.get(4)?;
                Ok((
                    r.get::<_, String>(0)?,
                    Persp { name: r.get(1)?, icon: r.get(2)?, rank: r.get(3)?, spec: serde_json::from_str(&spec).unwrap_or(Value::Null), modified: r.get(5)? },
                ))
            })
            .map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    let ids = |sql: &str| -> R<std::collections::HashSet<String>> {
        let mut st = c.prepare(sql).map_err(e)?;
        let rows = st.query_map([], |r| r.get::<_, String>(0)).map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)
    };
    let dirty = ids("SELECT id FROM dirty WHERE kind='perspective'")?;
    let tombs = ids("SELECT id FROM tombstone WHERE kind='perspective'")?;
    let now = now_ms();
    let (mut changed, mut pulled, mut removed) = (false, 0, 0);
    // Remote changes are applied with undo and change-tracking off.
    store.set_ctl("track", 0)?;
    store.set_ctl("undo", 0)?;
    let res = (|| -> R<()> {
        for id in &tombs {
            if locals.contains_key(id) {
                continue; // deleted, then restored with undo
            }
            remote.remove(id);
            deleted.insert(id.clone(), now);
            changed = true;
        }
        for (id, l) in &locals {
            let is_dirty = dirty.contains(id);
            if let Some(&at) = deleted.get(id) {
                if is_dirty && l.modified > at {
                    deleted.remove(id); // edited here after the remote delete: keep it
                } else {
                    c.execute("DELETE FROM perspective WHERE id=?1", [id]).map_err(e)?;
                    removed += 1;
                    continue;
                }
            }
            match remote.get(id) {
                None => {
                    remote.insert(id.clone(), l.clone());
                    changed = true;
                }
                Some(r) if is_dirty && l.modified >= r.modified => {
                    if !l.same(r) || l.modified != r.modified {
                        remote.insert(id.clone(), l.clone());
                        changed = true;
                    }
                }
                Some(r) if !l.same(r) => {
                    c.execute(
                        "UPDATE perspective SET name=?2, icon=?3, rank=?4, spec=?5, modified=?6 WHERE id=?1",
                        params![id, r.name, r.icon, r.rank, r.spec.to_string(), r.modified],
                    )
                    .map_err(e)?;
                    pulled += 1;
                }
                Some(_) => {}
            }
        }
        for (id, r) in &remote {
            if !locals.contains_key(id) && !tombs.contains(id) {
                c.execute(
                    "INSERT OR REPLACE INTO perspective(id,name,icon,rank,spec,modified) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![id, r.name, r.icon, r.rank, r.spec.to_string(), r.modified],
                )
                .map_err(e)?;
                pulled += 1;
            }
        }
        Ok(())
    })();
    store.set_ctl("track", 1)?;
    store.set_ctl("undo", 1)?;
    res?;
    if changed {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        deleted.retain(|_, at| now - *at < TOMBSTONE_TTL);
        let items: serde_json::Map<String, Value> = remote
            .iter()
            .map(|(id, p)| (id.clone(), json!({ "name": p.name, "icon": p.icon, "rank": p.rank, "spec": p.spec, "modified": p.modified })))
            .collect();
        let body = serde_json::to_vec_pretty(&json!({ "version": 1, "perspectives": items, "deleted": deleted })).unwrap();
        let body = match key {
            Some(k) => k.encrypt(PERSPECTIVES_FILE, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(&path, body, if key.is_some() { "application/octet-stream" } else { "application/json" }).await?;
    }
    // On the server now. Anything edited while we were uploading stays dirty.
    for id in &dirty {
        let m = locals.get(id).map(|l| l.modified);
        c.execute(
            "DELETE FROM dirty WHERE kind='perspective' AND id=?1 AND (SELECT modified FROM perspective WHERE id=?1) IS ?2",
            params![id, m],
        )
        .map_err(e)?;
    }
    for id in &tombs {
        c.execute("DELETE FROM tombstone WHERE kind='perspective' AND id=?1 AND NOT EXISTS(SELECT 1 FROM perspective WHERE id=?1)", [id]).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "removed": removed, "pushed": changed }))
}

fn is_encrypted(b: &[u8]) -> bool {
    b.starts_with(crypt::MAGIC_V1) || b.starts_with(crypt::MAGIC_V06)
}

pub(crate) fn open(name: &str, data: Vec<u8>, key: Option<&DocKey>) -> R<Vec<u8>> {
    match key {
        Some(k) if is_encrypted(&data) => k.decrypt(name, &data),
        None if is_encrypted(&data) => Err(format!("{name} is encrypted but the database isn't")),
        _ => Ok(data),
    }
}

fn parse_manifest(b: &[u8]) -> R<(BTreeMap<String, Entry>, BTreeMap<String, i64>)> {
    let v: Value = serde_json::from_slice(b).map_err(|err| format!("bad {MANIFEST}: {err}"))?;
    let mut cals = BTreeMap::new();
    for c in v.get("calendars").and_then(|x| x.as_array()).into_iter().flatten() {
        let Some(uid) = c.get("id").and_then(|x| x.as_str()) else { continue };
        cals.insert(
            uid.to_string(),
            Entry {
                name: c.get("name").and_then(|x| x.as_str()).unwrap_or("Calendar").to_string(),
                color: c.get("color").and_then(|x| x.as_str()).unwrap_or("blue").to_string(),
                visible: c.get("visible").and_then(|x| x.as_bool()).unwrap_or(true),
                hash: c.get("hash").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                modified: c.get("modified").and_then(|x| x.as_i64()).unwrap_or(0),
            },
        );
    }
    let deleted = v
        .get("deleted")
        .and_then(|x| x.as_object())
        .map(|m| m.iter().filter_map(|(k, t)| Some((k.clone(), t.as_i64()?))).collect())
        .unwrap_or_default();
    Ok((cals, deleted))
}

fn manifest_json(cals: &BTreeMap<String, Entry>, deleted: &BTreeMap<String, i64>) -> Vec<u8> {
    let list: Vec<Value> = cals
        .iter()
        .map(|(uid, c)| {
            json!({ "id": uid, "file": format!("{uid}.ics"), "name": c.name, "color": c.color,
                    "visible": c.visible, "hash": c.hash, "modified": c.modified })
        })
        .collect();
    serde_json::to_vec_pretty(&json!({ "version": 1, "calendars": list, "deleted": deleted })).unwrap()
}

fn locals(store: &Store) -> R<Vec<Local>> {
    let mut st = store
        .conn
        .prepare("SELECT id, uid, name, color, visible, hash, modified, dirty, src FROM calendar WHERE uid IS NOT NULL")
        .map_err(e)?;
    let rows = st
        .query_map([], |r| {
            let hash: String = r.get(5)?;
            let src: String = r.get(8)?;
            Ok(Local {
                id: r.get(0)?,
                uid: r.get(1)?,
                e: Entry {
                    name: r.get(2)?,
                    color: r.get(3)?,
                    visible: r.get(4)?,
                    hash: if hash.is_empty() { content_hash(&src) } else { hash },
                    modified: r.get(6)?,
                },
                dirty: r.get(7)?,
            })
        })
        .map_err(e)?;
    rows.collect::<Result<_, _>>().map_err(e)
}

/// Write remote state into the local calendar `id` (None = new), downloading the file if needed.
async fn pull<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>, uid: &str, r: &Entry, local: Option<&Local>) -> R<()> {
    let need_file = local.is_none_or(|l| l.e.hash != r.hash);
    let src = if need_file {
        let name = format!("{uid}.ics");
        let raw = open(&name, dav.get(&format!("{dir}/{name}")).await?, key)?;
        Some(String::from_utf8(raw).map_err(|_| format!("{name} is not UTF-8"))?)
    } else {
        None
    };
    let c = &store.conn;
    let now = now_ms();
    c.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
    let res = (|| {
        let id = match local {
            Some(l) => {
                c.execute(
                    "UPDATE calendar SET name=?2, color=?3, visible=?4, hash=?5, modified=?6, dirty=0, synced=1 WHERE id=?1",
                    params![l.id, r.name, r.color, r.visible, r.hash, r.modified],
                )
                .map_err(e)?;
                l.id
            }
            None => {
                c.execute(
                    "INSERT INTO calendar(name,color,visible,src,imported,uid,modified,hash,dirty,synced) VALUES(?1,?2,?3,'',?4,?5,?6,?7,0,1)",
                    params![r.name, r.color, r.visible, now, uid, r.modified, r.hash],
                )
                .map_err(e)?;
                c.last_insert_rowid()
            }
        };
        if let Some(src) = &src {
            c.execute("UPDATE calendar SET src=?2, imported=?3 WHERE id=?1", params![id, src, now]).map_err(e)?;
            calendar::expand_into(c, id, src, now)?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => c.execute_batch("COMMIT").map_err(e),
        Err(err) => {
            let _ = c.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

pub async fn sync_calendars<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let path = |n: &str| format!("{dir}/{n}");
    let listing = dav.list(dir).await?;
    let (mut remote, mut deleted) = match &listing {
        Some(l) if l.iter().any(|f| f.name == MANIFEST) => parse_manifest(&open(MANIFEST, dav.get(&path(MANIFEST)).await?, key)?)?,
        _ => (BTreeMap::new(), BTreeMap::new()),
    };
    let now = now_ms();
    let mut changed = false;
    let mut uploads: Vec<String> = Vec::new(); // uids whose file goes up
    let mut remove_files: Vec<String> = Vec::new();
    let mut mark_clean: Vec<(i64, i64)> = Vec::new(); // (id, modified it was pushed at)
    let (mut pulled, mut pushed, mut removed) = (0, 0, 0);

    // Deletions made here.
    let tombs: Vec<(String, i64)> = {
        let mut st = store.conn.prepare("SELECT uid, at FROM cal_deleted").map_err(e)?;
        let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    for (uid, at) in &tombs {
        if remote.get(uid).is_some_and(|r| r.modified > *at) {
            continue; // edited elsewhere after we deleted it: the edit wins, pulled below
        }
        if remote.remove(uid).is_some() {
            remove_files.push(uid.clone());
        }
        let t = deleted.entry(uid.clone()).or_insert(*at);
        *t = (*t).max(*at);
        changed = true;
    }

    for l in locals(store)? {
        if let Some(&at) = deleted.get(&l.uid) {
            if l.dirty && l.e.modified > at {
                deleted.remove(&l.uid); // re-imported/edited here after the remote delete
            } else {
                store.conn.execute("DELETE FROM cal_event WHERE cal=?1", [l.id]).map_err(e)?;
                store.conn.execute("DELETE FROM calendar WHERE id=?1", [l.id]).map_err(e)?;
                removed += 1;
                continue;
            }
        }
        let push = match remote.get(&l.uid) {
            None => true,
            Some(r) if l.dirty && l.e.modified >= r.modified => r != &l.e,
            Some(r) if r != &l.e => {
                pull(store, dav, dir, key, &l.uid, &r.clone(), Some(&l)).await?;
                pulled += 1;
                false
            }
            Some(_) => false,
        };
        if push {
            if remote.get(&l.uid).is_none_or(|r| r.hash != l.e.hash) {
                uploads.push(l.uid.clone());
            }
            remote.insert(l.uid.clone(), l.e.clone());
            changed = true;
            pushed += 1;
        }
        if l.dirty {
            mark_clean.push((l.id, l.e.modified));
        }
    }

    // Calendars that only exist remotely.
    let known: std::collections::HashSet<String> = locals(store)?.into_iter().map(|l| l.uid).collect();
    for (uid, r) in remote.clone() {
        if !known.contains(&uid) && !(tombs.iter().any(|(t, at)| *t == uid && r.modified <= *at)) {
            pull(store, dav, dir, key, &uid, &r, None).await?;
            pulled += 1;
        }
    }

    if changed || !uploads.is_empty() {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        for uid in &uploads {
            let src: String = store.conn.query_row("SELECT src FROM calendar WHERE uid=?1", [uid], |r| r.get(0)).map_err(e)?;
            let name = format!("{uid}.ics");
            let body = match key {
                Some(k) => k.encrypt(&name, src.as_bytes(), &mut |b| dav.random(b))?,
                None => src.into_bytes(),
            };
            dav.put(&path(&name), body, if key.is_some() { "application/octet-stream" } else { "text/calendar" }).await?;
        }
        deleted.retain(|_, at| now - *at < TOMBSTONE_TTL);
        let body = manifest_json(&remote, &deleted);
        let body = match key {
            Some(k) => k.encrypt(MANIFEST, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(&path(MANIFEST), body, if key.is_some() { "application/octet-stream" } else { "application/json" }).await?;
        for uid in &remove_files {
            let _ = dav.delete(&path(&format!("{uid}.ics"))).await;
        }
    }
    // Only now is local state known to be on the server. A calendar edited meanwhile stays dirty.
    for (id, modified) in mark_clean {
        store
            .conn
            .execute("UPDATE calendar SET dirty=0, synced=1 WHERE id=?1 AND modified=?2", params![id, modified])
            .map_err(e)?;
    }
    for (uid, at) in &tombs {
        store.conn.execute("DELETE FROM cal_deleted WHERE uid=?1 AND at=?2", params![uid, at]).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "pushed": pushed, "removed": removed }))
}

const PREFS_FILE: &str = "prefs.json";
/// Preferences that follow the database between devices (the rest stay per device).
pub const SYNCED_PREFS: &[&str] = &["forecastTag"];

/// Sync shared preferences through `Focus Settings/prefs.json`:
/// `{"version":1,"prefs":{"forecastTag":{"v":"<tag id>"|null,"modified":ms}}}`. Newest per key wins.
pub async fn sync_prefs<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let path = format!("{dir}/{PREFS_FILE}");
    let listing = dav.list(dir).await?;
    let mut remote: BTreeMap<String, (Value, i64)> = BTreeMap::new();
    if listing.as_ref().is_some_and(|l| l.iter().any(|f| f.name == PREFS_FILE)) {
        let raw = open(PREFS_FILE, dav.get(&path).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {PREFS_FILE}: {err}"))?;
        for (k, p) in v.get("prefs").and_then(|x| x.as_object()).into_iter().flatten() {
            remote.insert(k.clone(), (p.get("v").cloned().unwrap_or(Value::Null), p.get("modified").and_then(|x| x.as_i64()).unwrap_or(0)));
        }
    }
    let locals: Vec<(String, Value, i64, bool)> = {
        let mut st = store.conn.prepare("SELECT k, v, modified, dirty FROM pref").map_err(e)?;
        let rows = st
            .query_map([], |r| {
                let v: Option<String> = r.get(1)?;
                Ok((r.get(0)?, v.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null), r.get(2)?, r.get(3)?))
            })
            .map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    let (mut changed, mut pulled) = (false, 0);
    let mut clean = Vec::new();
    for (k, v, m, dirty) in &locals {
        match remote.get(k) {
            Some((rv, rm)) if !(*dirty && m >= rm) => {
                if rv != v || rm != m {
                    store
                        .conn
                        .execute("UPDATE pref SET v=?2, modified=?3, dirty=0 WHERE k=?1", params![k, rv.to_string(), rm])
                        .map_err(e)?;
                    pulled += 1;
                } else if *dirty {
                    clean.push((k.clone(), *m));
                }
            }
            r => {
                if *dirty {
                    if r != Some(&(v.clone(), *m)) {
                        remote.insert(k.clone(), (v.clone(), *m));
                        changed = true;
                    }
                    clean.push((k.clone(), *m));
                }
            }
        }
    }
    for (k, (v, m)) in &remote {
        if !locals.iter().any(|l| &l.0 == k) {
            store
                .conn
                .execute("INSERT OR IGNORE INTO pref(k, v, modified, dirty) VALUES(?1, ?2, ?3, 0)", params![k, v.to_string(), m])
                .map_err(e)?;
            pulled += 1;
        }
    }
    if changed {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        let prefs: serde_json::Map<String, Value> = remote.iter().map(|(k, (v, m))| (k.clone(), json!({ "v": v, "modified": m }))).collect();
        let body = serde_json::to_vec_pretty(&json!({ "version": 1, "prefs": prefs })).unwrap();
        let body = match key {
            Some(k) => k.encrypt(PREFS_FILE, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(&path, body, if key.is_some() { "application/octet-stream" } else { "application/json" }).await?;
    }
    for (k, m) in clean {
        store.conn.execute("UPDATE pref SET dirty=0 WHERE k=?1 AND modified=?2", params![k, m]).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "pushed": changed }))
}

/// Shared preferences as `{key: value}`.
pub fn prefs_get(conn: &rusqlite::Connection) -> R<Value> {
    let mut st = conn.prepare_cached("SELECT k, v FROM pref").map_err(e)?;
    let mut m = serde_json::Map::new();
    for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))).map_err(e)? {
        let (k, v) = row.map_err(e)?;
        m.insert(k, v.and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null));
    }
    Ok(Value::Object(m))
}

pub fn pref_set(conn: &rusqlite::Connection, a: &Value) -> R<Value> {
    let k = a.get("k").and_then(|x| x.as_str()).ok_or("missing k")?;
    if !SYNCED_PREFS.contains(&k) {
        return Err(format!("unknown preference '{k}'"));
    }
    let v = a.get("v").cloned().unwrap_or(Value::Null);
    if k == "forecastTag" {
        if let Some(id) = v.as_str() {
            let ok: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM tag WHERE id=?1)", [id], |r| r.get(0)).map_err(e)?;
            if !ok {
                return Err("tag not found".into());
            }
        } else if !v.is_null() {
            return Err("forecastTag must be a tag id or null".into());
        }
    }
    conn.execute(
        "INSERT INTO pref(k, v, modified, dirty) VALUES(?1, ?2, ?3, 1)
         ON CONFLICT(k) DO UPDATE SET v=excluded.v, modified=max(excluded.modified, pref.modified + 1), dirty=1",
        params![k, v.to_string(), now_ms()],
    )
    .map_err(e)?;
    prefs_get(conn)
}
