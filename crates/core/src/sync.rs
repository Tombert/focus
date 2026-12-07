//! Sync against an `OmniFocus.ofocus` directory on WebDAV.
//!
//! 1. List the directory, find transactions we haven't applied, apply them in
//!    parent→child order (local unsynced edits win only if newer).
//! 2. Write our unsynced changes as one delta transaction whose parents are
//!    the current heads (or a base snapshot if the directory is empty).
//! 3. Refresh our `.client` file with the heads we've seen.

use crate::derive::{self, Scope};
use crate::ofocus::crypt::{self, DocKey};
use crate::ofocus::{self, TxName};
use crate::ops::{e, R};
use crate::util::{new_id, now_ms};
use crate::Store;
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;

pub struct DavEntry {
    pub name: String,
    pub is_dir: bool,
}

/// Minimal WebDAV surface. Paths are relative to the configured root URL.
#[allow(async_fn_in_trait)]
pub trait Dav {
    /// Ok(None) when the collection doesn't exist.
    fn list(&self, dir: &str) -> impl Future<Output = R<Option<Vec<DavEntry>>>>;
    fn get(&self, path: &str) -> impl Future<Output = R<Vec<u8>>>;
    fn put(&self, path: &str, body: Vec<u8>, content_type: &str) -> impl Future<Output = R<()>>;
    fn delete(&self, path: &str) -> impl Future<Output = R<()>>;
    fn mkcol(&self, path: &str) -> impl Future<Output = R<()>>;

    /// PBKDF2 for encrypted databases. The worker overrides this with WebCrypto
    /// (native speed matters at OmniFocus's 1M+ rounds).
    fn kdf(&self, pass: &[u8], salt: &[u8], rounds: u32, prf: &str, len: usize) -> impl Future<Output = R<Vec<u8>>> {
        let r = crypt::pbkdf2(pass, salt, rounds, prf, len);
        async move { r }
    }

    /// Cryptographically secure random bytes (IVs, keys, salts).
    fn random(&self, buf: &mut [u8]) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            use std::io::Read;
            std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).expect("no system randomness");
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = buf;
            panic!("Dav::random must be provided on wasm");
        }
    }
}

/// MKCOL `dir` and any missing parents (WebDAV never creates intermediate collections).
pub async fn mkcol_all<D: Dav>(dav: &D, dir: &str) -> R<()> {
    let segs: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for i in 1..segs.len() {
        let parent = segs[..i].join("/");
        if dav.list(&parent).await?.is_none() {
            dav.mkcol(&parent).await?;
        }
    }
    dav.mkcol(dir).await
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Load (or create) the document key for an encrypted database.
/// The unwrapped key is cached locally, keyed by metadata + passphrase, so the
/// expensive PBKDF2 runs once per device rather than once per sync.
async fn document_key<D: Dav>(store: &Store, dav: &D, meta_path: &str, passphrase: &str) -> R<DocKey> {
    use sha2::{Digest, Sha256};
    if passphrase.is_empty() {
        return Err("This OmniFocus database is encrypted: enter its passphrase in Settings.".into());
    }
    let raw = dav.get(meta_path).await?;
    let mut h = Sha256::new();
    h.update(&raw);
    h.update([0u8]);
    h.update(passphrase.as_bytes());
    let cache_id = hex(&h.finalize());
    if let Some(c) = meta_get(store, "keycache")? {
        if let Some((id, secrets)) = c.split_once(':') {
            if id == cache_id {
                return DocKey::from_secrets(&crypt::b64_decode(secrets)?);
            }
        }
    }
    let meta = crypt::parse_metadata(&raw)?;
    let kek = dav.kdf(passphrase.as_bytes(), &meta.salt, meta.rounds, &meta.prf, meta.kek_len()).await?;
    let key = DocKey::unwrap(&kek, &meta).map_err(|e| {
        if e.contains("passphrase") { "Wrong encryption passphrase for this OmniFocus database.".to_string() } else { e }
    })?;
    meta_set(store, "keycache", &format!("{cache_id}:{}", crypt::b64_encode(&key.secrets())))?;
    Ok(key)
}

fn meta_get(store: &Store, k: &str) -> R<Option<String>> {
    use rusqlite::OptionalExtension;
    store
        .conn
        .query_row("SELECT v FROM settings WHERE k=?1", [format!("sync.{k}")], |r| r.get::<_, String>(0))
        .optional()
        .map(|o| o.and_then(|s| serde_json::from_str::<String>(&s).ok()))
        .map_err(e)
}

fn meta_set(store: &Store, k: &str, v: &str) -> R<()> {
    store
        .conn
        .execute("INSERT OR REPLACE INTO settings(k,v) VALUES(?1,?2)", params![format!("sync.{k}"), json!(v).to_string()])
        .map_err(e)?;
    Ok(())
}

/// Order transactions so parents come before children (Kahn's algorithm,
/// ties by timestamp). Transactions whose parents are unknown are roots.
pub(crate) fn topo(txs: &[TxName]) -> Vec<TxName> {
    let ids: HashSet<&str> = txs.iter().map(|t| t.id.as_str()).collect();
    let mut indeg: HashMap<&str, usize> = HashMap::new();
    let mut kids: HashMap<&str, Vec<&TxName>> = HashMap::new();
    for t in txs {
        let n = t.parents.iter().filter(|p| ids.contains(p.as_str())).count();
        indeg.insert(&t.id, n);
        for p in &t.parents {
            if ids.contains(p.as_str()) {
                kids.entry(p.as_str()).or_default().push(t);
            }
        }
    }
    let mut ready: Vec<&TxName> = txs.iter().filter(|t| indeg[t.id.as_str()] == 0).collect();
    let mut out = Vec::with_capacity(txs.len());
    while !ready.is_empty() {
        ready.sort_by(|a, b| b.ts.cmp(&a.ts).then(b.id.cmp(&a.id)));
        let t = ready.pop().unwrap();
        out.push(t.clone());
        if let Some(ks) = kids.get(t.id.as_str()) {
            for k in ks {
                let d = indeg.get_mut(k.id.as_str()).unwrap();
                *d -= 1;
                if *d == 0 {
                    ready.push(k);
                }
            }
        }
    }
    // Cycles shouldn't happen; append leftovers by timestamp so nothing is lost.
    if out.len() < txs.len() {
        let seen: HashSet<String> = out.iter().map(|t| t.id.clone()).collect();
        let mut rest: Vec<TxName> = txs.iter().filter(|t| !seen.contains(&t.id)).cloned().collect();
        rest.sort_by(|a, b| a.ts.cmp(&b.ts));
        out.extend(rest);
    }
    out
}

/// Heads = transactions that are nobody's parent.
pub(crate) fn heads(txs: &[TxName]) -> Vec<String> {
    let parents: HashSet<&str> = txs.iter().flat_map(|t| t.parents.iter().map(|p| p.as_str())).collect();
    let mut h: Vec<&TxName> = txs.iter().filter(|t| !parents.contains(t.id.as_str())).collect();
    h.sort_by(|a, b| a.ts.cmp(&b.ts));
    h.into_iter().map(|t| t.id.clone()).collect()
}

fn with_tracking_off<T>(store: &Store, f: impl FnOnce() -> R<T>) -> R<T> {
    store.set_ctl("track", 0)?;
    store.set_ctl("undo", 0)?;
    // A new operation id, so item history groups what this batch changes (history.rs).
    store.set_ctl("undo_grp", store.ctl("undo_grp")? + 1)?;
    let r = f();
    store.set_ctl("track", 1)?;
    store.set_ctl("undo", 1)?;
    r
}

/// Restore formatting to notes imported as plain text by older versions: replay every
/// transaction's notes in order and keep the last rich version of each, where the plain
/// text still matches (so later edits made here are never overwritten).
async fn backfill_rich_notes<D: Dav>(store: &Store, dav: &D, txs: &[TxName], path: &dyn Fn(&str) -> String, key: Option<&DocKey>) -> R<usize> {
    let mut last: HashMap<(&'static str, String), Option<(String, String)>> = HashMap::new();
    for t in txs {
        let name = ofocus::tx_file_name_from(t);
        let bytes = dav.get(&path(&name)).await?;
        let bytes = match key {
            Some(k) => k.decrypt(&name, &bytes)?,
            None => bytes,
        };
        let entries = ofocus::zip::read(&bytes)?;
        let Some((_, xml)) = entries.iter().find(|(n, _)| n.ends_with("contents.xml")) else { continue };
        let root = ofocus::parse_xml(std::str::from_utf8(xml).map_err(e)?)?;
        for el in &root.children {
            let table = match el.name.as_str() {
                "task" => "task",
                "folder" => "folder",
                "context" => "tag",
                _ => continue,
            };
            let Some(id) = el.attr("id") else { continue };
            if el.attr("op") == Some("delete") {
                last.remove(&(table, id.to_string()));
                continue;
            }
            if let Some(n) = el.child("note") {
                let (plain, rt) = crate::richtext::from_note(n);
                last.insert((table, id.to_string()), rt.map(|r| (plain, r)));
            }
        }
    }
    let mut n = 0;
    store.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
    let r = with_tracking_off(store, || {
        for ((table, id), v) in &last {
            if let Some((plain, rt)) = v {
                n += store
                    .conn
                    .execute(&format!("UPDATE {table} SET rt=?3 WHERE id=?1 AND note=?2 AND rt IS NULL"), params![id, plain, rt])
                    .map_err(e)?;
            }
        }
        Ok(())
    });
    match r {
        Ok(()) => store.conn.execute_batch("COMMIT").map_err(e)?,
        Err(err) => {
            let _ = store.conn.execute_batch("ROLLBACK");
            return Err(err);
        }
    }
    Ok(n)
}

pub fn apply_zip(store: &Store, bytes: &[u8]) -> R<ofocus::Applied> {
    let entries = ofocus::zip::read(bytes)?;
    let (_, xml) = entries
        .iter()
        .find(|(n, _)| n.ends_with("contents.xml"))
        .ok_or("transaction has no contents.xml")?;
    let xml = std::str::from_utf8(xml).map_err(e)?;
    let root = ofocus::parse_xml(xml)?;
    ofocus::apply_document(&store.conn, &root)
}

/// Build the XML for all unsynced local changes (or everything for a base snapshot).
pub(crate) fn build_outgoing(store: &Store, full: bool) -> R<(String, usize, Vec<(String, String)>)> {
    let c = &store.conn;
    let mut items: Vec<(String, String)> = Vec::new();
    if full {
        for (kind, sql) in [
            ("folder", "SELECT id FROM folder ORDER BY parent IS NOT NULL, rank"),
            ("tag", "SELECT id FROM tag ORDER BY parent IS NOT NULL, rank"),
            ("task", "SELECT id FROM task ORDER BY d_depth, rank"),
            ("link", "SELECT link FROM task_tag"),
        ] {
            let mut st = c.prepare(sql).map_err(e)?;
            for id in st.query_map([], |r| r.get::<_, String>(0)).map_err(e)? {
                items.push((kind.into(), id.map_err(e)?));
            }
        }
    } else {
        let mut st = c
            .prepare("SELECT kind,id FROM dirty WHERE kind IN ('folder','tag','task','link') ORDER BY CASE kind WHEN 'folder' THEN 0 WHEN 'tag' THEN 1 WHEN 'task' THEN 2 ELSE 3 END")
            .map_err(e)?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(e)? {
            items.push(r.map_err(e)?);
        }
    }
    let mut xml = String::with_capacity(4096 + items.len() * 400);
    ofocus::doc_header(&mut xml);
    let mut n = 0;
    for (kind, id) in &items {
        let known: bool = c
            .query_row("SELECT EXISTS(SELECT 1 FROM known WHERE kind=?1 AND id=?2)", params![kind, id], |r| r.get(0))
            .map_err(e)?;
        let op = if full || !known { None } else { Some("update") };
        let mut frag = String::new();
        if ofocus::write_entity(c, kind, id, op, &mut frag)? {
            xml.push_str(&frag);
            xml.push('\n');
            n += 1;
        } else if known && !full {
            // Gone locally → delete remotely.
            xml.push('<');
            xml.push_str(ofocus::element_name(kind));
            xml.push_str(" id=\"");
            ofocus::esc(id, &mut xml);
            xml.push_str("\" op=\"delete\"/>\n");
            n += 1;
        }
    }
    ofocus::doc_footer(&mut xml);
    Ok((xml, n, items))
}

pub struct SyncOpts<'a> {
    pub dir: &'a str,
    pub client_name: &'a str,
    /// Passphrase for encrypted databases (OmniFocus uses the sync password by default).
    pub passphrase: &'a str,
    /// Encrypt a database this client creates from scratch (OmniFocus does by default).
    pub encrypt_new: bool,
    /// Compact now if it's safe, instead of waiting for enough transactions (compact.rs).
    pub compact: bool,
}

/// Run one full sync cycle.
pub async fn sync<D: Dav>(store: &Store, dav: &D, opts: SyncOpts<'_>) -> R<Value> {
    let started = now_ms();
    let dir = opts.dir.trim_matches('/');
    let path = |name: &str| if dir.is_empty() { name.to_string() } else { format!("{dir}/{name}") };

    // Recover from an interrupted push.
    store.conn.execute_batch("INSERT OR IGNORE INTO dirty SELECT kind,id FROM pushing; DELETE FROM pushing;").map_err(e)?;

    let listing = match dav.list(dir).await? {
        Some(l) => l,
        None => {
            mkcol_all(dav, dir).await?;
            Vec::new()
        }
    };
    let (remote, legacy_names) = ofocus::parse_listing(listing.iter().filter(|f| !f.is_dir).map(|f| f.name.as_str()));
    let mut rnd = |b: &mut [u8]| dav.random(b);
    let key: Option<DocKey> = if listing.iter().any(|f| f.name == crypt::METADATA_FILE) {
        Some(document_key(store, dav, &path(crypt::METADATA_FILE), opts.passphrase).await?)
    } else if remote.is_empty() && opts.encrypt_new && !opts.passphrase.is_empty() {
        // New database: write the key metadata before any data file.
        let mut salt = vec![0u8; 20];
        dav.random(&mut salt);
        let kek = dav.kdf(opts.passphrase.as_bytes(), &salt, crypt::DEFAULT_ROUNDS, "sha1", 16).await?;
        let key = DocKey::generate(&mut rnd);
        let meta = crypt::Metadata { rounds: crypt::DEFAULT_ROUNDS, salt, prf: "sha1".into(), wrapped: key.wrap(&kek)? };
        dav.put(&path(crypt::METADATA_FILE), crypt::metadata_plist(&meta).into_bytes(), "application/xml").await?;
        Some(key)
    } else {
        None
    };
    let seal = |name: &str, plain: Vec<u8>, rnd: &mut dyn FnMut(&mut [u8])| -> R<Vec<u8>> {
        match &key {
            Some(k) => k.encrypt(name, &plain, rnd),
            None => Ok(plain),
        }
    };
    let remote_ids: HashSet<&str> = remote.iter().map(|t| t.id.as_str()).collect();

    let applied: HashSet<String> = {
        let mut st = store.conn.prepare("SELECT id FROM sync_tx").map_err(e)?;
        let v = st.query_map([], |r| r.get::<_, String>(0)).map_err(e)?.collect::<Result<_, _>>().map_err(e)?;
        v
    };

    // Detect compaction / a different database: none of what we applied is still there,
    // but there's remote data. Re-import everything as a merge.
    let foreign = !applied.is_empty() && !remote.is_empty() && !applied.iter().any(|a| remote_ids.contains(a.as_str()));
    if foreign {
        store.conn.execute("DELETE FROM sync_tx", []).map_err(e)?;
    }
    let pending: Vec<TxName> = topo(&remote).into_iter().filter(|t| foreign || !applied.contains(&t.id)).collect();

    let mut stats = ofocus::Applied::default();
    let mut fetched = 0;
    // Download first (network), then apply all in one transaction (fast, atomic).
    let mut blobs = Vec::with_capacity(pending.len());
    for t in &pending {
        let name = ofocus::tx_file_name_from(t);
        let bytes = dav.get(&path(&name)).await?;
        fetched += bytes.len();
        let bytes = match &key {
            Some(k) => k.decrypt(&name, &bytes)?,
            None => bytes,
        };
        blobs.push((t.clone(), name, bytes));
    }
    if !blobs.is_empty() {
        store.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
        let r = with_tracking_off(store, || {
            for (t, name, bytes) in &blobs {
                let a = apply_zip(store, bytes).map_err(|err| format!("{name}: {err}"))?;
                stats.upserts += a.upserts;
                stats.deletes += a.deletes;
                stats.skipped_conflicts += a.skipped_conflicts;
                store
                    .conn
                    .execute("INSERT OR REPLACE INTO sync_tx(id,file,parents,ts) VALUES(?1,?2,?3,?4)", params![t.id, name, t.parents.join("+"), t.ts])
                    .map_err(e)?;
            }
            derive::derive(&store.conn, Scope::All).map_err(e)?;
            // Remote changes can't be undone locally in a meaningful way.
            store.conn.execute("DELETE FROM undo_log", []).map_err(e)?;
            Ok(())
        });
        match r {
            Ok(()) => store.conn.execute_batch("COMMIT").map_err(e)?,
            Err(err) => {
                let _ = store.conn.execute_batch("ROLLBACK");
                return Err(err);
            }
        }
    }

    // Notes imported before rich text was kept lost their formatting: re-read it once.
    let backfilled = if store.conn.query_row("SELECT COALESCE((SELECT v FROM ctl WHERE k='rt_backfill'),0)", [], |r| r.get::<_, i64>(0)).map_err(e)? == 1 {
        let n = backfill_rich_notes(store, dav, &topo(&remote), &path, key.as_ref()).await?;
        store.set_ctl("rt_backfill", 0)?;
        n
    } else {
        0
    };

    // Push local changes (perspectives sync separately, below).
    let dirty: i64 = store.conn.query_row("SELECT count(*) FROM dirty WHERE kind!='perspective'", [], |r| r.get(0)).map_err(e)?;
    let mut all_tx = remote.clone();
    let mut pushed = 0;
    let has_local_data: bool = store.conn.query_row("SELECT EXISTS(SELECT 1 FROM task) OR EXISTS(SELECT 1 FROM tag) OR EXISTS(SELECT 1 FROM folder)", [], |r| r.get(0)).map_err(e)?;
    let base = remote.is_empty();
    if (base && has_local_data) || (!base && dirty > 0) {
        // Snapshot + move dirty→pushing atomically, so edits made while the PUT
        // is in flight stay dirty for the next sync.
        store.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
        let built = build_outgoing(store, base);
        let moved = built.as_ref().map_err(|x| x.clone()).and_then(|(_, _, items)| {
            for (kind, eid) in items {
                store.conn.execute("INSERT OR IGNORE INTO pushing VALUES(?1,?2)", params![kind, eid]).map_err(e)?;
                store.conn.execute("DELETE FROM dirty WHERE kind=?1 AND id=?2", params![kind, eid]).map_err(e)?;
            }
            Ok(())
        });
        if let Err(err) = moved {
            let _ = store.conn.execute_batch("ROLLBACK");
            return Err(err);
        }
        store.conn.execute_batch("COMMIT").map_err(e)?;
        let (xml, n, _items) = built?;
        if n > 0 {
            let id = new_id();
            let parents = if base { vec![] } else { heads(&remote) };
            let now = now_ms();
            // A directory still in old Focus order gets one more in that order; compaction
            // (below) then rewrites it all the OmniFocus way.
            let name = if base {
                ofocus::master_file_name(&id)
            } else if legacy_names {
                ofocus::legacy_tx_file_name(now, &id, &parents)
            } else {
                ofocus::tx_file_name(now, &id, &parents)
            };
            let zip = seal(&name, ofocus::zip::write_single("contents.xml", xml.as_bytes(), now), &mut rnd)?;
            if let Err(err) = dav.put(&path(&name), zip, "application/zip").await {
                store.conn.execute_batch("INSERT OR IGNORE INTO dirty SELECT kind,id FROM pushing; DELETE FROM pushing;").map_err(e)?;
                return Err(err);
            }
            let ts = name.split('=').next().unwrap_or_default().to_string();
            store.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
            store
                .conn
                .execute("INSERT OR REPLACE INTO sync_tx(id,file,parents,ts) VALUES(?1,?2,?3,?4)", params![id, name, parents.join("+"), ts])
                .map_err(e)?;
            store.conn.execute("INSERT OR IGNORE INTO known SELECT kind,id FROM pushing", []).map_err(e)?;
            store.conn.execute("DELETE FROM pushing", []).map_err(e)?;
            store.conn.execute("DELETE FROM tombstone WHERE NOT EXISTS(SELECT 1 FROM dirty d WHERE d.kind=tombstone.kind AND d.id=tombstone.id)", []).map_err(e)?;
            store.conn.execute_batch("COMMIT").map_err(e)?;
            all_tx.push(TxName { ts, id, parents, file: name });
            pushed = n;
        } else {
            store.conn.execute("DELETE FROM pushing", []).map_err(e)?;
        }
    }

    // Client registration file.
    let client = match meta_get(store, "client")? {
        Some(c) => c,
        None => {
            let c = new_id();
            meta_set(store, "client", &c)?;
            meta_set(store, "registered", &now_ms().to_string())?;
            c
        }
    };
    let registered: i64 = meta_get(store, "registered")?.and_then(|s| s.parse().ok()).unwrap_or_else(now_ms);
    let tails = heads(&all_tx);
    let now = now_ms();
    let cname = ofocus::client_file_name(now, &client);
    let plist = seal(&cname, ofocus::client_plist(&client, opts.client_name, registered, now, &tails).into_bytes(), &mut rnd)?;
    dav.put(&path(&cname), plist, if key.is_some() { "application/octet-stream" } else { "application/xml" }).await?;
    for f in &listing {
        if f.name.ends_with(&format!("={client}.client")) && f.name != cname {
            let _ = dav.delete(&path(&f.name)).await;
        }
    }
    // Item history for versions only the server has (once, after upgrading).
    let mut history_added = 0;
    if store.conn.query_row("SELECT COALESCE((SELECT v FROM ctl WHERE k='hist_backfill'),0)", [], |r| r.get::<_, i64>(0)).map_err(e)? == 1 {
        let mut zips = Vec::new();
        for t in topo(&all_tx) {
            let bytes = dav.get(&path(&t.file)).await?;
            zips.push(match &key {
                Some(k) => k.decrypt(&t.file, &bytes)?,
                None => bytes,
            });
        }
        history_added = crate::history::import_transactions(store, &zips)?;
        store.set_ctl("hist_backfill", 0)?;
    }
    let compaction = crate::compact::maybe_compact(
        store,
        dav,
        crate::compact::Ctx { path: &path, listing: &listing, all_tx: &all_tx, legacy: legacy_names, client: &client, key: key.as_ref(), force: opts.compact },
    )
    .await
    .unwrap_or_else(|err| json!({ "compacted": false, "error": err }));
    crate::history::prune(&store.conn)?;

    // Imported calendars live in a sibling folder, sealed with the same key.
    let calendars = crate::calsync::sync_calendars(store, dav, &crate::calsync::folder_for(opts.dir), key.as_ref()).await?;
    let project_settings = crate::calsync::sync_project_settings(
        store,
        dav,
        &crate::calsync::sibling(opts.dir, crate::calsync::SETTINGS_FOLDER),
        key.as_ref(),
    )
    .await?;
    let perspectives = crate::calsync::sync_perspectives(
        store,
        dav,
        &crate::calsync::sibling(opts.dir, crate::calsync::SETTINGS_FOLDER),
        key.as_ref(),
    )
    .await?;
    let prefs = crate::calsync::sync_prefs(store, dav, &crate::calsync::sibling(opts.dir, crate::calsync::SETTINGS_FOLDER), key.as_ref()).await?;
    let alerts = crate::alerts::sync_alerts(store, dav, &crate::calsync::sibling(opts.dir, crate::calsync::SETTINGS_FOLDER), key.as_ref()).await?;
    let planning = crate::planning::sync_planning(store, dav, &crate::calsync::sibling(opts.dir, crate::calsync::SETTINGS_FOLDER), key.as_ref()).await?;
    let itinerary = crate::itinerary::sync_itinerary(store, dav, &crate::calsync::sibling(opts.dir, crate::calsync::SETTINGS_FOLDER), key.as_ref()).await?;
    let archive = crate::archive::sync_archive(store, dav, &crate::calsync::sibling(opts.dir, crate::archive::FOLDER), key.as_ref()).await?;
    let attachments =
        crate::attach::sync_attachments(store, dav, &crate::calsync::sibling(opts.dir, crate::attach::FOLDER), key.as_ref()).await?;
    meta_set(store, "last", &now.to_string())?;

    Ok(json!({
        "calendars": calendars, "projectSettings": project_settings, "perspectives": perspectives, "richBackfill": backfilled,
        "prefs": prefs, "alerts": alerts, "attachments": attachments, "compaction": compaction, "archive": archive, "planning": planning, "itinerary": itinerary, "historyBackfill": history_added,
        "applied": pending.len(), "upserts": stats.upserts, "deletes": stats.deletes,
        "conflicts": stats.skipped_conflicts, "pushed": pushed, "bytes": fetched,
        "ms": now_ms() - started, "rebased": foreign, "encrypted": key.is_some()
    }))
}
