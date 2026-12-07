//! File attachments.
//!
//! An attachment belongs to one task and holds one file. Rows live in `attachment`
//! (metadata) and `attachment_data` (bytes). They sync through WebDAV in a folder next
//! to the OmniFocus database:
//!
//!   Focus Attachments/attachments.json   manifest: id → {task, name, mime, size, hash,
//!                                         added, modified}, plus deletion tombstones
//!   Focus Attachments/<id>               the file itself
//!
//! With an encrypted database, both are encrypted with the document key, so the server
//! never sees file contents or names. Files never change after upload (a new file is a
//! new attachment), so only metadata merges: the newer change wins, and a delete beats
//! older edits. Every device downloads every file during sync, so attachments open
//! offline.
//!
//! Attachments aren't part of undo: the bytes are too big for the SQL undo log.

use crate::ofocus::crypt::DocKey;
use crate::ops::{e, s, R};
use crate::sync::Dav;
use crate::util::{new_id, now_ms};
use crate::Store;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const FOLDER: &str = "Focus Attachments";
const MANIFEST: &str = "attachments.json";
const TOMBSTONE_TTL: i64 = 180 * 86_400_000;
/// Largest file accepted, in bytes. Every device keeps a copy of every file.
pub const MAX_SIZE: usize = 50 * 1024 * 1024;

fn sha256_hex(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

fn clean_name(n: &str) -> String {
    let n: String = n.chars().filter(|c| !c.is_control() && !matches!(c, '/' | '\\')).collect();
    let n = n.trim();
    if n.is_empty() { "Attachment".into() } else { n.chars().take(200).collect() }
}

/// Attachments of a task, oldest first.
pub fn list(conn: &Connection, a: &Value) -> R<Value> {
    let task = s(a, "task").ok_or("missing task")?;
    let mut st = conn
        .prepare_cached(
            "SELECT a.id, a.name, a.mime, a.size, a.added, EXISTS(SELECT 1 FROM attachment_data d WHERE d.id=a.id)
             FROM attachment a WHERE a.task=?1 ORDER BY a.added, a.id",
        )
        .map_err(e)?;
    let rows: Vec<Value> = st
        .query_map([task], |r| {
            Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "mime": r.get::<_, String>(2)?,
                       "size": r.get::<_, i64>(3)?, "added": r.get::<_, i64>(4)?, "local": r.get::<_, bool>(5)? }))
        })
        .map_err(e)?
        .collect::<Result<_, _>>()
        .map_err(e)?;
    Ok(Value::Array(rows))
}

/// Store a new file on a task. `a`: {task, name, mime}.
pub fn add(conn: &Connection, a: &Value, bytes: &[u8]) -> R<Value> {
    let task = s(a, "task").ok_or("missing task")?;
    if bytes.len() > MAX_SIZE {
        return Err(format!("Files can be at most {} MB.", MAX_SIZE / 1024 / 1024));
    }
    let ok: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM task WHERE id=?1)", [task], |r| r.get(0)).map_err(e)?;
    if !ok {
        return Err("That item no longer exists.".into());
    }
    let id = new_id();
    let now = now_ms();
    let name = clean_name(s(a, "name").unwrap_or(""));
    let mime: String = s(a, "mime").unwrap_or("").chars().take(100).collect();
    conn.execute(
        "INSERT INTO attachment(id,task,name,mime,size,hash,added,modified,dirty,uploaded) VALUES(?1,?2,?3,?4,?5,?6,?7,?7,1,0)",
        params![id, task, name, mime, bytes.len() as i64, sha256_hex(bytes), now],
    )
    .map_err(e)?;
    conn.execute("INSERT INTO attachment_data(id,data) VALUES(?1,?2)", params![id, bytes]).map_err(e)?;
    Ok(json!({ "id": id, "name": name }))
}

/// The bytes of an attachment, if this device has them yet.
pub fn get(conn: &Connection, id: &str) -> R<Option<Vec<u8>>> {
    conn.query_row("SELECT data FROM attachment_data WHERE id=?1", [id], |r| r.get(0)).optional().map_err(e)
}

pub fn rename(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    let name = clean_name(s(a, "name").unwrap_or(""));
    let n = conn
        .execute("UPDATE attachment SET name=?2, modified=?3, dirty=1 WHERE id=?1", params![id, name, now_ms()])
        .map_err(e)?;
    if n == 0 {
        return Err("attachment not found".into());
    }
    Ok(json!({ "name": name }))
}

fn remove(conn: &Connection, id: &str, at: i64) -> R<()> {
    conn.execute("DELETE FROM attachment WHERE id=?1", [id]).map_err(e)?;
    conn.execute("DELETE FROM attachment_data WHERE id=?1", [id]).map_err(e)?;
    conn.execute("INSERT OR REPLACE INTO attachment_deleted(id,at) VALUES(?1,?2)", params![id, at]).map_err(e)?;
    Ok(())
}

pub fn delete(conn: &Connection, a: &Value) -> R<Value> {
    let id = s(a, "id").ok_or("missing id")?;
    remove(conn, id, now_ms())?;
    Ok(Value::Null)
}

/// Copy every attachment of `from` onto `to` (duplicates and templates). Files this
/// device hasn't downloaded yet are skipped.
pub fn copy_all(conn: &Connection, from: &str, to: &str) -> R<usize> {
    let ids: Vec<String> = {
        let mut st = conn
            .prepare_cached("SELECT a.id FROM attachment a JOIN attachment_data d ON d.id=a.id WHERE a.task=?1 ORDER BY a.added")
            .map_err(e)?;
        let v = st.query_map([from], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    let now = now_ms();
    for (i, old) in ids.iter().enumerate() {
        let nid = new_id();
        conn.execute(
            "INSERT INTO attachment(id,task,name,mime,size,hash,added,modified,dirty,uploaded)
             SELECT ?2, ?3, name, mime, size, hash, ?4, ?4, 1, 0 FROM attachment WHERE id=?1",
            params![old, nid, to, now + i as i64],
        )
        .map_err(e)?;
        conn.execute("INSERT INTO attachment_data(id,data) SELECT ?2, data FROM attachment_data WHERE id=?1", params![old, nid])
            .map_err(e)?;
    }
    Ok(ids.len())
}

// ---------------------------------------------------------------- sync

#[derive(Debug, Clone, PartialEq)]
struct Meta {
    task: String,
    name: String,
    mime: String,
    size: i64,
    hash: String,
    added: i64,
    modified: i64,
}

impl Meta {
    fn json(&self) -> Value {
        json!({ "task": self.task, "name": self.name, "mime": self.mime, "size": self.size,
                "hash": self.hash, "added": self.added, "modified": self.modified })
    }
    fn from_json(v: &Value) -> Option<Meta> {
        Some(Meta {
            task: v.get("task")?.as_str()?.to_string(),
            name: v.get("name").and_then(|x| x.as_str()).unwrap_or("Attachment").to_string(),
            mime: v.get("mime").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            size: v.get("size").and_then(|x| x.as_i64()).unwrap_or(0),
            hash: v.get("hash").and_then(|x| x.as_str()).unwrap_or("").to_string(),
            added: v.get("added").and_then(|x| x.as_i64()).unwrap_or(0),
            modified: v.get("modified").and_then(|x| x.as_i64()).unwrap_or(0),
        })
    }
}

struct Local {
    m: Meta,
    dirty: bool,
    uploaded: bool,
}

fn locals(conn: &Connection) -> R<BTreeMap<String, Local>> {
    let mut st = conn
        .prepare("SELECT id,task,name,mime,size,hash,added,modified,dirty,uploaded FROM attachment")
        .map_err(e)?;
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                Local {
                    m: Meta { task: r.get(1)?, name: r.get(2)?, mime: r.get(3)?, size: r.get(4)?, hash: r.get(5)?, added: r.get(6)?, modified: r.get(7)? },
                    dirty: r.get(8)?,
                    uploaded: r.get(9)?,
                },
            ))
        })
        .map_err(e)?;
    rows.collect::<Result<_, _>>().map_err(e)
}

/// Drop attachments whose action is gone: deleted here and pushed, or deleted on
/// another device. Runs after the OmniFocus transactions are applied.
fn collect_orphans(conn: &Connection) -> R<usize> {
    let ids: Vec<String> = {
        let mut st = conn
            .prepare(
                "SELECT a.id FROM attachment a WHERE NOT EXISTS(SELECT 1 FROM task t WHERE t.id=a.task)
                 AND (a.uploaded=0 OR EXISTS(SELECT 1 FROM known k WHERE k.kind='task' AND k.id=a.task)
                      OR EXISTS(SELECT 1 FROM tombstone k WHERE k.kind='task' AND k.id=a.task))",
            )
            .map_err(e)?;
        let v = st.query_map([], |r| r.get(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    let now = now_ms();
    for id in &ids {
        remove(conn, id, now)?;
    }
    Ok(ids.len())
}

pub async fn sync_attachments<D: Dav>(store: &Store, dav: &D, dir: &str, key: Option<&DocKey>) -> R<Value> {
    let c = &store.conn;
    let path = |n: &str| format!("{dir}/{n}");
    let seal = |name: &str, body: Vec<u8>| -> R<Vec<u8>> {
        match key {
            Some(k) => k.encrypt(name, &body, &mut |b| dav.random(b)),
            None => Ok(body),
        }
    };
    let orphans = collect_orphans(c)?;
    let listing = dav.list(dir).await?;
    let on_server: std::collections::HashSet<String> =
        listing.iter().flatten().filter(|f| !f.is_dir).map(|f| f.name.clone()).collect();
    let mut remote: BTreeMap<String, Meta> = BTreeMap::new();
    let mut deleted: BTreeMap<String, i64> = BTreeMap::new();
    if on_server.contains(MANIFEST) {
        let raw = crate::calsync::open(MANIFEST, dav.get(&path(MANIFEST)).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {MANIFEST}: {err}"))?;
        for (id, m) in v.get("attachments").and_then(|x| x.as_object()).into_iter().flatten() {
            if let Some(m) = Meta::from_json(m) {
                remote.insert(id.clone(), m);
            }
        }
        for (id, at) in v.get("deleted").and_then(|x| x.as_object()).into_iter().flatten() {
            if let Some(at) = at.as_i64() {
                deleted.insert(id.clone(), at);
            }
        }
    }
    let mut have_dir = listing.is_some();
    let now = now_ms();
    let (mut changed, mut pulled, mut removed, mut uploaded, mut downloaded) = (false, 0, 0, 0, 0);
    let mut remove_files: Vec<String> = Vec::new();

    // Deletions made here.
    let tombs: Vec<(String, i64)> = {
        let mut st = c.prepare("SELECT id, at FROM attachment_deleted").map_err(e)?;
        let v = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };
    for (id, at) in &tombs {
        if remote.remove(id).is_some() {
            remove_files.push(id.clone());
            changed = true;
        }
        if deleted.get(id).is_none_or(|t| t < at) {
            deleted.insert(id.clone(), *at);
            changed = true;
        }
    }

    let mut mark_clean: Vec<(String, i64)> = Vec::new();
    for (id, l) in locals(c)? {
        if let Some(&at) = deleted.get(&id) {
            if !(l.dirty && l.m.modified > at) {
                remove(c, &id, at)?;
                c.execute("DELETE FROM attachment_deleted WHERE id=?1", [&id]).map_err(e)?;
                removed += 1;
                continue;
            }
            deleted.remove(&id); // renamed here after the remote delete: keep it
        }
        match remote.get(&id) {
            Some(r) if !(l.dirty && l.m.modified >= r.modified) => {
                if r != &l.m {
                    c.execute(
                        "UPDATE attachment SET task=?2, name=?3, mime=?4, modified=?5, dirty=0, uploaded=1 WHERE id=?1",
                        params![id, r.task, r.name, r.mime, r.modified],
                    )
                    .map_err(e)?;
                    pulled += 1;
                } else if l.dirty || !l.uploaded {
                    mark_clean.push((id.clone(), l.m.modified));
                }
            }
            r => {
                if !l.dirty && l.uploaded && r.is_none() {
                    // On the server once, now gone from the manifest without a tombstone
                    // (it expired): treat as deleted.
                    remove(c, &id, now)?;
                    c.execute("DELETE FROM attachment_deleted WHERE id=?1", [&id]).map_err(e)?;
                    removed += 1;
                    continue;
                }
                // Upload the file first, so a manifest entry never points at nothing.
                if !on_server.contains(&id) || r.is_none_or(|r| r.hash != l.m.hash) {
                    let Some(bytes) = get(c, &id)? else { continue };
                    if !have_dir {
                        crate::sync::mkcol_all(dav, dir).await?;
                        have_dir = true;
                    }
                    dav.put(&path(&id), seal(&id, bytes)?, "application/octet-stream").await?;
                    uploaded += 1;
                }
                remote.insert(id.clone(), l.m.clone());
                changed = true;
                mark_clean.push((id.clone(), l.m.modified));
            }
        }
    }

    // New on the server, and files this device hasn't downloaded yet.
    for (id, r) in &remote {
        let have: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM attachment WHERE id=?1)", [id], |x| x.get(0)).map_err(e)?;
        if !have {
            if tombs.iter().any(|(t, _)| t == id) {
                continue;
            }
            c.execute(
                "INSERT INTO attachment(id,task,name,mime,size,hash,added,modified,dirty,uploaded) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0,1)",
                params![id, r.task, r.name, r.mime, r.size, r.hash, r.added, r.modified],
            )
            .map_err(e)?;
            pulled += 1;
        }
        let local: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM attachment_data WHERE id=?1)", [id], |x| x.get(0)).map_err(e)?;
        if !local && on_server.contains(id) {
            let bytes = crate::calsync::open(id, dav.get(&path(id)).await?, key)?;
            if !r.hash.is_empty() && sha256_hex(&bytes) != r.hash {
                return Err(format!("Attachment '{}' didn't download intact; try syncing again.", r.name));
            }
            c.execute("INSERT OR REPLACE INTO attachment_data(id,data) VALUES(?1,?2)", params![id, bytes]).map_err(e)?;
            downloaded += 1;
        }
    }

    if changed {
        if !have_dir {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        deleted.retain(|_, at| now - *at < TOMBSTONE_TTL);
        let items: serde_json::Map<String, Value> = remote.iter().map(|(id, m)| (id.clone(), m.json())).collect();
        let body = serde_json::to_vec_pretty(&json!({ "version": 1, "attachments": items, "deleted": deleted })).unwrap();
        dav.put(&path(MANIFEST), seal(MANIFEST, body)?, if key.is_some() { "application/octet-stream" } else { "application/json" })
            .await?;
        for id in &remove_files {
            if on_server.contains(id) {
                let _ = dav.delete(&path(id)).await;
            }
        }
    }
    // On the server now. Anything renamed meanwhile stays dirty.
    for (id, m) in mark_clean {
        c.execute("UPDATE attachment SET dirty=0, uploaded=1 WHERE id=?1 AND modified=?2", params![id, m]).map_err(e)?;
    }
    for (id, at) in &tombs {
        c.execute("DELETE FROM attachment_deleted WHERE id=?1 AND at=?2", params![id, at]).map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "removed": removed + orphans, "uploaded": uploaded, "downloaded": downloaded, "pushed": changed }))
}
