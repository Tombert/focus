//! Database compaction: replace the server's chain of transaction files with one master
//! snapshot, the way OmniFocus does.
//!
//! The master is named `00000000000000=<random>+<head>.zip`: it keeps the id of the latest
//! transaction, so every client that has already seen that transaction recognizes it and
//! has nothing to re-read. Clients that are behind see none of their transactions any more
//! and re-import it as a merge (Focus does; OmniFocus handles compacted databases too).
//!
//! It only runs when it can't lose anything:
//! - this device has no unsynced changes and the history is a single line (one head);
//! - every OmniFocus client that synced in the last 90 days has already seen that head
//!   (its `.client` file's tail identifiers), so none of them has work based on older files.
//! Focus clients don't hold it back: they merge after a compaction.
//!
//! Elements Focus doesn't model (OmniFocus settings, perspectives, …) are collected from the
//! transactions themselves and carried into the master unchanged. Before the old files go,
//! their versions are added to item history (history.rs).

use crate::ofocus::{self, crypt::DocKey, TxName};
use crate::ops::{e, R};
use crate::sync::{self, Dav, DavEntry};
use crate::util::now_ms;
use crate::Store;
use rusqlite::params;
use serde_json::{json, Value};

/// Compact automatically once there are this many transaction files.
pub const AUTO_AT: usize = 100;
/// OmniFocus clients silent for longer than this don't block compaction.
const CLIENT_STALE: i64 = 90 * 86_400_000;
/// Focus clients that synced only once (e.g. a browser tried once) are tidied away after this.
const ONE_OFF_CLIENT: i64 = 86_400_000;
const FOCUS_BUNDLE: &str = "app.focus-pwa";

#[derive(Debug, Default)]
struct ClientInfo {
    bundle: String,
    name: String,
    last: Option<i64>,
    registered: Option<i64>,
    tails: Vec<String>,
}

/// Just enough of a `.client` plist: string/date values by key, and the tail id array.
fn parse_client(xml: &str) -> ClientInfo {
    let mut c = ClientInfo::default();
    let value_after = |key: &str| -> Option<String> {
        let i = xml.find(&format!("<key>{key}</key>"))? + key.len() + 11;
        let rest = &xml[i..];
        let open = rest.find('>')? + 1;
        let close = rest.find("</")?;
        (open <= close).then(|| rest[open..close].trim().to_string())
    };
    let date = |s: Option<String>| {
        s.and_then(|d| chrono::DateTime::parse_from_rfc3339(&d).ok()).map(|d| d.timestamp_millis())
    };
    c.bundle = value_after("CFBundleIdentifier").unwrap_or_default();
    c.name = value_after("name").or_else(|| value_after("HostName")).unwrap_or_default();
    c.last = date(value_after("lastSyncDate"));
    c.registered = date(value_after("registrationDate"));
    if let Some(i) = xml.find("<key>tailIdentifiers</key>") {
        let rest = &xml[i..];
        let end = rest.find("</array>").unwrap_or(rest.len());
        let mut s = &rest[..end];
        while let Some(a) = s.find("<string>") {
            let Some(b) = s[a..].find("</string>") else { break };
            c.tails.push(s[a + 8..a + b].trim().to_string());
            s = &s[a + b..];
        }
    }
    c
}

fn skip(reason: &str) -> R<Value> {
    Ok(json!({ "compacted": false, "reason": reason }))
}

pub struct Ctx<'a> {
    pub path: &'a dyn Fn(&str) -> String,
    pub listing: &'a [DavEntry],
    pub all_tx: &'a [TxName],
    pub legacy: bool,
    pub client: &'a str,
    pub key: Option<&'a DocKey>,
    pub force: bool,
}

pub async fn maybe_compact<D: Dav>(store: &Store, dav: &D, cx: Ctx<'_>) -> R<Value> {
    let tx_count = cx.all_tx.len();
    if !(cx.force || cx.legacy || tx_count >= AUTO_AT) {
        return skip("not needed");
    }
    if tx_count <= 1 && !cx.legacy {
        return skip("already compact");
    }
    // Automatic runs at most daily.
    let last: Option<String> = store
        .conn
        .query_row("SELECT v FROM settings WHERE k='sync.compacted'", [], |r| r.get(0))
        .ok()
        .and_then(|s: String| serde_json::from_str::<String>(&s).ok());
    if !cx.force && !cx.legacy && last.and_then(|s| s.parse::<i64>().ok()).is_some_and(|t| now_ms() - t < 86_400_000) {
        return skip("compacted recently");
    }
    let pending: i64 = store
        .conn
        .query_row("SELECT (SELECT count(*) FROM dirty WHERE kind!='perspective') + (SELECT count(*) FROM pushing)", [], |r| r.get(0))
        .map_err(e)?;
    if pending > 0 {
        return skip("This device has changes that haven't synced yet");
    }
    let heads = sync::heads(cx.all_tx);
    let [head] = heads.as_slice() else {
        return skip("The history has branches; it will compact after the next sync");
    };
    let now = now_ms();

    // Other clients: OmniFocus ones must have seen the head.
    let mut one_offs = Vec::new();
    for f in cx.listing.iter().filter(|f| f.name.ends_with(".client") && !f.name.ends_with(&format!("={}.client", cx.client))) {
        let raw = dav.get(&(cx.path)(&f.name)).await?;
        let raw = crate::calsync::open(&f.name, raw, cx.key)?;
        let c = parse_client(&String::from_utf8_lossy(&raw));
        if c.bundle == FOCUS_BUNDLE {
            let once = matches!((c.last, c.registered), (Some(l), Some(r)) if (l - r).abs() < 120_000);
            if once && c.last.is_some_and(|l| now - l > ONE_OFF_CLIENT) {
                one_offs.push(f.name.clone());
            }
            continue;
        }
        let recent = c.last.map_or(true, |l| now - l < CLIENT_STALE);
        if recent && !(c.tails.len() == 1 && &c.tails[0] == head) {
            let who = if c.name.is_empty() { "another OmniFocus device".to_string() } else { c.name };
            return skip(&format!("Waiting for {who} to sync"));
        }
    }

    // Read every transaction, oldest first: for elements Focus doesn't model, and history.
    let mut foreign: Vec<((String, String), ofocus::El)> = Vec::new();
    let mut zips = Vec::with_capacity(tx_count);
    for t in sync::topo(cx.all_tx) {
        let bytes = dav.get(&(cx.path)(&t.file)).await?;
        let bytes = match cx.key {
            Some(k) => k.decrypt(&t.file, &bytes)?,
            None => bytes,
        };
        let entries = ofocus::zip::read(&bytes)?;
        if let Some((_, xml)) = entries.iter().find(|(n, _)| n.ends_with("contents.xml")) {
            let root = ofocus::parse_xml(std::str::from_utf8(xml).map_err(e)?)?;
            for el in root.children {
                if matches!(el.name.as_str(), "task" | "folder" | "context" | "task-to-tag") {
                    continue;
                }
                let Some(id) = el.attr("id").map(String::from) else { continue };
                let k = (el.name.clone(), id);
                foreign.retain(|(x, _)| x != &k);
                if el.attr("op") != Some("delete") {
                    let mut el = el;
                    el.attrs.retain(|(a, _)| a != "op");
                    foreign.push((k, el));
                }
            }
        }
        zips.push(bytes);
    }
    let history = crate::history::import_transactions(store, &zips)?;

    // The master: everything Focus models, plus the rest as it stands.
    let (mut xml, _, _) = sync::build_outgoing(store, true)?;
    let mut extra = String::new();
    for (_, el) in &foreign {
        el.write(&mut extra);
        extra.push('\n');
    }
    if let Some(i) = xml.rfind("</omnifocus>") {
        xml.insert_str(i, &extra);
    }
    let name = ofocus::master_file_name(head);
    let zip = ofocus::zip::write_single("contents.xml", xml.as_bytes(), now);
    let zip = match cx.key {
        Some(k) => k.encrypt(&name, &zip, &mut |b| dav.random(b))?,
        None => zip,
    };
    dav.put(&(cx.path)(&name), zip, "application/zip").await?;

    // Only now remove what it replaces (never files that appeared since we listed).
    let mut removed = 0;
    for t in cx.all_tx {
        if t.file != name {
            dav.delete(&(cx.path)(&t.file)).await?;
            removed += 1;
        }
    }
    for f in &one_offs {
        let _ = dav.delete(&(cx.path)(f)).await;
    }
    store.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
    let r = (|| {
        store.conn.execute("DELETE FROM sync_tx", []).map_err(e)?;
        store
            .conn
            .execute("INSERT INTO sync_tx(id,file,parents,ts) VALUES(?1,?2,'','00000000000000')", params![head, name])
            .map_err(e)?;
        store
            .conn
            .execute("INSERT OR REPLACE INTO settings(k,v) VALUES('sync.compacted', ?1)", [json!(now.to_string()).to_string()])
            .map_err(e)?;
        Ok::<_, String>(())
    })();
    match r {
        Ok(()) => store.conn.execute_batch("COMMIT").map_err(e)?,
        Err(err) => {
            let _ = store.conn.execute_batch("ROLLBACK");
            return Err(err);
        }
    }
    Ok(json!({ "compacted": true, "removed": removed, "history": history, "clientsRemoved": one_offs.len(), "file": name }))
}
