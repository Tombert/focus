//! The OmniFocus sync database format (`OmniFocus.ofocus` directory):
//!
//!   YYYYMMDDHHMMSS=<txid>.zip                 base snapshot (no parent)
//!   YYYYMMDDHHMMSS=<txid>+<parent>[+..].zip   delta transaction
//!   YYYYMMDDHHMMSS=<clientid>.client          per-client plist (tail ids)
//!
//! Each zip holds `contents.xml` in the OmniFocus v2 namespace with `<task>`,
//! `<folder>`, `<context>` (tags), `<task-to-tag>` … elements; deltas mark
//! entities with `op="update"` / `op="delete"`.
//!
//! Elements we don't model are preserved verbatim in the row's `extra` column
//! and re-emitted, so editing here doesn't strip fields other clients wrote.

pub mod crypt;
pub mod zip;

use crate::ops::{e, R};
use crate::util::{iso_to_ms, ms_to_iso};
use quick_xml::events::Event;
use rusqlite::{params, Connection, OptionalExtension};

pub const NS: &str = "http://www.omnigroup.com/namespace/OmniFocus/v2";

// ---------------------------------------------------------------- tiny DOM

#[derive(Debug, Clone, Default, PartialEq)]
pub struct El {
    pub name: String,
    pub attrs: Vec<(String, String)>,
    pub children: Vec<El>,
    pub text: String,
}

impl El {
    pub fn attr(&self, k: &str) -> Option<&str> {
        self.attrs.iter().find(|(a, _)| a == k).map(|(_, v)| v.as_str())
    }
    pub fn child(&self, n: &str) -> Option<&El> {
        self.children.iter().find(|c| c.name == n)
    }
    pub fn write(&self, out: &mut String) {
        out.push('<');
        out.push_str(&self.name);
        for (k, v) in &self.attrs {
            out.push(' ');
            out.push_str(k);
            out.push_str("=\"");
            esc(v, out);
            out.push('"');
        }
        if self.children.is_empty() && self.text.is_empty() {
            out.push_str("/>");
            return;
        }
        out.push('>');
        esc(&self.text, out);
        for c in &self.children {
            c.write(out);
        }
        out.push_str("</");
        out.push_str(&self.name);
        out.push('>');
    }
}

pub fn esc(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            c if (c as u32) < 0x20 && !matches!(c, '\n' | '\t' | '\r') => {}
            c => out.push(c),
        }
    }
}

fn resolve_ref(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let n = name.strip_prefix('#')?;
            let v = if let Some(h) = n.strip_prefix('x').or_else(|| n.strip_prefix('X')) {
                u32::from_str_radix(h, 16).ok()?
            } else {
                n.parse().ok()?
            };
            char::from_u32(v)
        }
    }
}

fn local(qname: &str) -> String {
    match qname.rsplit_once(':') {
        Some((_, l)) => l.to_string(),
        None => qname.to_string(),
    }
}

#[allow(deprecated)]
fn element(s: &quick_xml::events::BytesStart) -> R<El> {
    let mut el = El { name: local(s.name().as_ref()), ..Default::default() };
    for a in s.attributes().flatten() {
        let k: &str = a.key.as_ref();
        if k == "xmlns" || k.starts_with("xmlns:") {
            continue;
        }
        el.attrs.push((local(k), a.unescape_value().map_err(e)?.into_owned()));
    }
    Ok(el)
}

/// Parse a document into its root element.
pub fn parse_xml(xml: &str) -> R<El> {
    let mut rd = quick_xml::Reader::from_str(xml);
    let mut stack: Vec<El> = vec![El::default()];
    loop {
        match rd.read_event().map_err(e)? {
            Event::Start(s) => stack.push(element(&s)?),
            Event::Empty(s) => {
                let el = element(&s)?;
                stack.last_mut().unwrap().children.push(el);
            }
            Event::Text(t) => stack.last_mut().unwrap().text.push_str(&t.xml10_content()),
            Event::CData(t) => stack.last_mut().unwrap().text.push_str(&t.into_inner()),
            Event::GeneralRef(r) => {
                if let Some(c) = resolve_ref(&r.into_inner()) {
                    stack.last_mut().unwrap().text.push(c);
                }
            }
            Event::End(_) => {
                let el = stack.pop().ok_or("unbalanced xml")?;
                stack.last_mut().ok_or("unbalanced xml")?.children.push(el);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let mut root = stack.pop().ok_or("empty xml")?;
    // Text between elements is whitespace noise for container elements.
    fn trim(el: &mut El) {
        if !el.children.is_empty() {
            el.text = el.text.trim().to_string();
            for c in &mut el.children {
                trim(c);
            }
        }
    }
    trim(&mut root);
    root.children.into_iter().find(|c| !c.name.is_empty()).ok_or_else(|| "no root element".into())
}

// ---------------------------------------------------------------- rich text notes

/// OmniFocus notes are rich text: <text><p><run><lit>…</lit></run></p>…</text>.
pub fn note_to_plain(note: &El) -> String {
    let Some(text) = note.child("text") else { return note.text.clone() };
    let mut out = Vec::new();
    for p in text.children.iter().filter(|c| c.name == "p") {
        let mut line = String::new();
        fn collect(el: &El, line: &mut String) {
            if el.name == "lit" {
                line.push_str(&el.text);
            }
            for c in &el.children {
                collect(c, line);
            }
        }
        collect(p, &mut line);
        out.push(line);
    }
    out.join("\n")
}

pub fn plain_to_note(s: &str, out: &mut String) {
    if s.is_empty() {
        out.push_str("<note/>");
        return;
    }
    out.push_str("<note><text>");
    for line in s.split('\n') {
        out.push_str("<p><run><lit>");
        esc(line, out);
        out.push_str("</lit></run></p>");
    }
    out.push_str("</text></note>");
}

// ---------------------------------------------------------------- file names

/// A transaction file. OmniFocus names them `<timestamp>=<parent>+<own id>.zip`: the
/// transaction's own id comes last, after its parent(s); a database's master snapshot is
/// `00000000000000=<random>+<own id>.zip`, and a file with a single id is a root.
#[derive(Debug, Clone, PartialEq)]
pub struct TxName {
    pub ts: String,
    pub id: String,
    pub parents: Vec<String>,
    /// The file's name on the server, exactly as listed.
    pub file: String,
}

fn split_tx_name(name: &str) -> Option<(String, Vec<String>)> {
    let stem = name.strip_suffix(".zip")?;
    let (ts, rest) = stem.split_once('=')?;
    if ts.len() != 14 || !ts.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ids: Vec<String> = rest.split('+').filter(|p| !p.is_empty()).map(String::from).collect();
    (!ids.is_empty()).then(|| (ts.to_string(), ids))
}

/// Parse one name the OmniFocus way (own id last).
pub fn parse_tx_name(name: &str) -> Option<TxName> {
    let (ts, mut ids) = split_tx_name(name)?;
    let id = ids.pop()?;
    Some(TxName { ts, id, parents: ids, file: name.to_string() })
}

/// Parse a directory listing. Focus before December 2026 wrote names the other way round
/// (`<own id>+<parent>`); such a directory is recognized because, read the OmniFocus way, its
/// ids collide and its parents don't connect. Returns the transactions and whether the
/// directory uses that old order (compaction then rewrites it the OmniFocus way).
pub fn parse_listing<'a>(names: impl Iterator<Item = &'a str>) -> (Vec<TxName>, bool) {
    let raw: Vec<(String, String, Vec<String>)> =
        names.filter_map(|n| split_tx_name(n).map(|(ts, ids)| (n.to_string(), ts, ids))).collect();
    let orient = |legacy: bool| -> Vec<TxName> {
        raw.iter()
            .map(|(file, ts, ids)| {
                let mut ids = ids.clone();
                let id = if legacy { ids.remove(0) } else { ids.pop().unwrap() };
                TxName { ts: ts.clone(), id, parents: ids, file: file.clone() }
            })
            .collect()
    };
    let score = |txs: &[TxName]| -> i64 {
        let mut owns = std::collections::HashSet::new();
        let dups = txs.iter().filter(|t| !owns.insert(t.id.as_str())).count() as i64;
        let linked = txs.iter().flat_map(|t| t.parents.iter()).filter(|p| owns.contains(p.as_str())).count() as i64;
        linked - 10 * dups
    };
    let (of, old) = (orient(false), orient(true));
    if score(&old) > score(&of) {
        (old, true)
    } else {
        (of, false)
    }
}

/// `<timestamp>=<parent>+…+<id>.zip`; with no parents, just `<timestamp>=<id>.zip`.
pub fn tx_file_name(ts_ms: i64, id: &str, parents: &[String]) -> String {
    let ts = chrono::DateTime::from_timestamp_millis(ts_ms).unwrap_or_default().format("%Y%m%d%H%M%S");
    let mut s = format!("{ts}=");
    for p in parents {
        s.push_str(p);
        s.push('+');
    }
    s.push_str(id);
    s.push_str(".zip");
    s
}

/// The order Focus used before December 2026 (`<own id>+<parent>`), only for adding to a
/// directory that's still in it until compaction rewrites it.
pub fn legacy_tx_file_name(ts_ms: i64, id: &str, parents: &[String]) -> String {
    let ts = chrono::DateTime::from_timestamp_millis(ts_ms).unwrap_or_default().format("%Y%m%d%H%M%S");
    let mut s = format!("{ts}={id}");
    for p in parents {
        s.push('+');
        s.push_str(p);
    }
    s.push_str(".zip");
    s
}

/// A master snapshot, as OmniFocus names it: `00000000000000=<random>+<id>.zip`.
pub fn master_file_name(id: &str) -> String {
    format!("00000000000000={}+{id}.zip", crate::util::new_id())
}

pub fn client_file_name(ts_ms: i64, client: &str) -> String {
    let ts = chrono::DateTime::from_timestamp_millis(ts_ms).unwrap_or_default().format("%Y%m%d%H%M%S");
    format!("{ts}={client}.client")
}

// ---------------------------------------------------------------- import

fn txt(el: &El, n: &str) -> Option<String> {
    el.child(n).map(|c| c.text.clone())
}
fn idref(el: &El, n: &str) -> Option<String> {
    el.child(n).and_then(|c| c.attr("idref")).filter(|s| !s.is_empty()).map(String::from)
}
fn date(el: &El, n: &str) -> Option<i64> {
    el.child(n).and_then(|c| iso_to_ms(&c.text))
}
fn boolean(el: &El, n: &str) -> Option<bool> {
    el.child(n).map(|c| c.text.trim() == "true")
}

fn extra_of(el: &El, known: &[&str]) -> Option<String> {
    let mut s = String::new();
    for c in &el.children {
        if !known.contains(&c.name.as_str()) {
            c.write(&mut s);
        }
    }
    (!s.is_empty()).then_some(s)
}

const TASK_KNOWN: &[&str] = &[
    "project", "inbox", "task", "added", "modified", "name", "note", "rank", "context", "start",
    "due", "planned", "completed", "estimated-minutes", "order", "flagged", "completed-by-children",
    "repetition-rule", "repetition-method", "hidden",
];
const FOLDER_KNOWN: &[&str] = &["folder", "added", "modified", "name", "note", "rank", "hidden"];
const TAG_KNOWN: &[&str] = &["context", "added", "modified", "name", "note", "rank", "hidden", "prohibits-next-action"];

/// Outcome counters for an applied transaction.
#[derive(Default, Debug)]
pub struct Applied {
    pub upserts: usize,
    pub deletes: usize,
    pub skipped_conflicts: usize,
}

fn is_dirty(conn: &Connection, kind: &str, id: &str) -> R<bool> {
    conn.prepare_cached("SELECT 1 FROM dirty WHERE kind=?1 AND id=?2")
        .and_then(|mut st| st.query_row(params![kind, id], |_| Ok(())).optional())
        .map(|o| o.is_some())
        .map_err(e)
}

/// Apply one `contents.xml` document. Caller disables undo/dirty tracking.
/// Conflicts: if we have an unsynced local edit, the newer `modified` wins.
pub fn apply_document(conn: &Connection, root: &El) -> R<Applied> {
    let mut st = Applied::default();
    for el in &root.children {
        let Some(id) = el.attr("id").map(String::from) else { continue };
        let op = el.attr("op").unwrap_or("");
        let kind = match el.name.as_str() {
            "task" => "task",
            "folder" => "folder",
            "context" => "tag",
            "task-to-tag" => "link",
            _ => continue, // settings, perspectives, alarms… not modelled yet
        };
        let table = match kind {
            "link" => "task_tag",
            k => k,
        };
        let key = if kind == "link" { "link" } else { "id" };
        if op == "delete" {
            if is_dirty(conn, kind, &id)? {
                // Local edits to something deleted remotely: deletion wins (OmniFocus does the same).
                conn.execute("DELETE FROM dirty WHERE kind=?1 AND id=?2", params![kind, id]).map_err(e)?;
            }
            if kind == "tag" {
                conn.execute("DELETE FROM task_tag WHERE tag=?1", [&id]).map_err(e)?;
            }
            st.deletes += conn.execute(&format!("DELETE FROM {table} WHERE {key}=?1"), [&id]).map_err(e)?;
            if kind == "task" {
                // After the row, so its history snapshot keeps its tags.
                conn.execute("DELETE FROM task_tag WHERE task=?1", [&id]).map_err(e)?;
            }
            conn.execute("INSERT OR IGNORE INTO known VALUES(?1,?2)", params![kind, id]).map_err(e)?;
            continue;
        }
        if is_dirty(conn, kind, &id)? {
            let remote_mod = date(el, "modified").unwrap_or(0);
            let local_mod: Option<i64> = if kind == "link" {
                None
            } else {
                conn.query_row(&format!("SELECT modified FROM {table} WHERE id=?1"), [&id], |r| r.get(0)).optional().map_err(e)?
            };
            if local_mod.is_some_and(|l| l > remote_mod) {
                st.skipped_conflicts += 1;
                continue;
            }
            conn.execute("DELETE FROM dirty WHERE kind=?1 AND id=?2", params![kind, id]).map_err(e)?;
        }
        let exists: bool = conn
            .prepare_cached(&format!("SELECT 1 FROM {table} WHERE {key}=?1"))
            .and_then(|mut st| st.query_row([&id], |_| Ok(())).optional())
            .map_err(e)?
            .is_some();
        // Field-level merge: elements present overwrite, absent ones keep their value.
        match kind {
            "task" => import_task(conn, el, &id, exists)?,
            "folder" => import_tree(conn, el, &id, exists, "folder")?,
            "tag" => import_tree(conn, el, &id, exists, "tag")?,
            "link" => {
                let (Some(task), Some(tag)) = (idref(el, "task"), idref(el, "context")) else { continue };
                let rt: i64 = txt(el, "rank-in-task").and_then(|s| s.parse().ok()).unwrap_or(0);
                let rg: i64 = txt(el, "rank-in-tag").and_then(|s| s.parse().ok()).unwrap_or(0);
                conn.execute("DELETE FROM task_tag WHERE (task=?2 AND tag=?3) AND link!=?1", params![id, task, tag]).map_err(e)?;
                conn.execute(
                    "INSERT INTO task_tag(link,task,tag,rank_task,rank_tag) VALUES(?1,?2,?3,?4,?5)
                     ON CONFLICT(link) DO UPDATE SET task=excluded.task, tag=excluded.tag, rank_task=excluded.rank_task, rank_tag=excluded.rank_tag",
                    params![id, task, tag, rt, rg],
                )
                .map_err(e)?;
            }
            _ => {}
        }
        conn.prepare_cached("INSERT OR IGNORE INTO known VALUES(?1,?2)")
            .and_then(|mut s| s.execute(params![kind, id]))
            .map_err(e)?;
        st.upserts += 1;
    }
    Ok(st)
}

/// Collects an entity's changed columns so the import issues a single cached
/// UPDATE per entity instead of one statement per field.
#[derive(Default)]
struct Upd {
    cols: Vec<&'static str>,
    vals: Vec<rusqlite::types::Value>,
}

impl Upd {
    fn push(&mut self, col: &'static str, v: rusqlite::types::Value) -> R<()> {
        self.cols.push(col);
        self.vals.push(v);
        Ok(())
    }
    fn flush(self, conn: &Connection, table: &str, id: &str) -> R<()> {
        if self.cols.is_empty() {
            return Ok(());
        }
        let mut sql = format!("UPDATE {table} SET ");
        for (i, c) in self.cols.iter().enumerate() {
            if i > 0 {
                sql.push(',');
            }
            sql.push_str(c);
            sql.push_str("=?");
            sql.push_str(&(i + 2).to_string());
        }
        sql.push_str(" WHERE id=?1");
        let mut st = conn.prepare_cached(&sql).map_err(e)?;
        let mut p: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(self.vals.len() + 1);
        p.push(&id);
        for v in &self.vals {
            p.push(v);
        }
        st.execute(p.as_slice()).map_err(e)?;
        Ok(())
    }
}

fn import_task(conn: &Connection, el: &El, id: &str, exists: bool) -> R<()> {
    use rusqlite::types::Value as V;
    let now = crate::util::now_ms();
    if !exists {
        conn.prepare_cached("INSERT INTO task(id,added,modified) VALUES(?1,?2,?2)")
            .and_then(|mut st| st.execute(params![id, date(el, "added").unwrap_or(now)]))
            .map_err(e)?;
    }
    let mut u = Upd::default();
    let iv = |x: Option<i64>| x.map(V::Integer).unwrap_or(V::Null);
    let tv = |x: Option<String>| x.filter(|s| !s.is_empty()).map(V::Text).unwrap_or(V::Null);
    if let Some(p) = el.child("project") {
        // An empty <project/> marks a plain action; a populated one marks a project.
        u.push("is_project", V::Integer(!p.children.is_empty() as i64))?;
        if !p.children.is_empty() {
            if p.child("folder").is_some() {
                u.push("folder", tv(idref(p, "folder")))?;
            }
            if let Some(b) = boolean(p, "singleton") {
                u.push("singleton", V::Integer(b as i64))?;
            }
            if p.child("last-review").is_some() {
                u.push("last_review", iv(date(p, "last-review")))?;
            }
            if p.child("next-review").is_some() {
                u.push("next_review", iv(date(p, "next-review")))?;
            }
            if p.child("review-interval").is_some() {
                u.push("review_every", tv(txt(p, "review-interval")))?;
            }
            if let Some(s) = txt(p, "status") {
                u.push("pstatus", V::Text(if s.is_empty() { "active".into() } else { s }))?;
            }
        }
    }
    if let Some(b) = boolean(el, "inbox") {
        u.push("inbox", V::Integer(b as i64))?;
    }
    if el.child("task").is_some() {
        u.push("parent", tv(idref(el, "task")))?;
    }
    for (x, col) in [("added", "added"), ("modified", "modified")] {
        if let Some(d) = date(el, x) {
            u.push(col, V::Integer(d))?;
        }
    }
    if let Some(n) = txt(el, "name") {
        u.push("name", V::Text(n))?;
    }
    if let Some(n) = el.child("note") {
        let (plain, rt) = crate::richtext::from_note(n);
        u.push("note", V::Text(plain))?;
        u.push("rt", rt.map(V::Text).unwrap_or(V::Null))?;
    }
    if let Some(r) = txt(el, "rank") {
        u.push("rank", V::Integer(r.trim().parse().unwrap_or(0)))?;
    }
    for (x, col) in [("start", "defer"), ("due", "due"), ("planned", "planned"), ("completed", "completed"), ("hidden", "dropped")] {
        if el.child(x).is_some() {
            u.push(col, iv(date(el, x)))?;
        }
    }
    if el.child("estimated-minutes").is_some() {
        u.push("est", iv(txt(el, "estimated-minutes").and_then(|s| s.trim().parse().ok())))?;
    }
    if let Some(o) = txt(el, "order") {
        u.push("seq", V::Integer((o == "sequential") as i64))?;
    }
    if let Some(b) = boolean(el, "flagged") {
        u.push("flagged", V::Integer(b as i64))?;
    }
    if let Some(b) = boolean(el, "completed-by-children") {
        u.push("cbc", V::Integer(b as i64))?;
    }
    if el.child("repetition-rule").is_some() {
        u.push("rrule", tv(txt(el, "repetition-rule")))?;
    }
    if el.child("repetition-method").is_some() {
        u.push("rmethod", tv(txt(el, "repetition-method")))?;
    }
    if let Some(x) = extra_of(el, TASK_KNOWN) {
        u.push("extra", V::Text(x))?;
    }
    u.flush(conn, "task", id)?;
    // OmniFocus 1/2 single context → ensure a tag link exists (OF3+ also writes task-to-tag).
    if let Some(ctx) = idref(el, "context") {
        conn.prepare_cached("INSERT OR IGNORE INTO task_tag(link,task,tag,rank_task,rank_tag) VALUES(?1,?2,?3,-1,0)")
            .and_then(|mut st| st.execute(params![format!("ctx-{id}"), id, ctx]))
            .map_err(e)?;
    }
    Ok(())
}

fn import_tree(conn: &Connection, el: &El, id: &str, exists: bool, table: &str) -> R<()> {
    use rusqlite::types::Value as V;
    let now = crate::util::now_ms();
    if !exists {
        conn.execute(&format!("INSERT INTO {table}(id,added,modified) VALUES(?1,?2,?2)"), params![id, date(el, "added").unwrap_or(now)])
            .map_err(e)?;
    }
    let mut u = Upd::default();
    let parent_el = if table == "folder" { "folder" } else { "context" };
    if el.child(parent_el).is_some() {
        u.push("parent", idref(el, parent_el).map(V::Text).unwrap_or(V::Null))?;
    }
    for (x, col) in [("added", "added"), ("modified", "modified")] {
        if let Some(d) = date(el, x) {
            u.push(col, V::Integer(d))?;
        }
    }
    if let Some(n) = txt(el, "name") {
        u.push("name", V::Text(n))?;
    }
    if let Some(n) = el.child("note") {
        let (plain, rt) = crate::richtext::from_note(n);
        u.push("note", V::Text(plain))?;
        u.push("rt", rt.map(V::Text).unwrap_or(V::Null))?;
    }
    if let Some(r) = txt(el, "rank") {
        u.push("rank", V::Integer(r.trim().parse().unwrap_or(0)))?;
    }
    if table == "folder" {
        if el.child("hidden").is_some() {
            u.push("dropped", date(el, "hidden").map(V::Integer).unwrap_or(V::Null))?;
        }
        if let Some(x) = extra_of(el, FOLDER_KNOWN) {
            u.push("extra", V::Text(x))?;
        }
    } else {
        let hidden = el.child("hidden").map(|h| !h.text.trim().is_empty() && h.text.trim() != "false");
        let hold = boolean(el, "prohibits-next-action");
        if hidden.is_some() || hold.is_some() {
            let cur: String = conn.query_row("SELECT status FROM tag WHERE id=?1", [id], |r| r.get(0)).map_err(e)?;
            let status = if hidden.unwrap_or(cur == "dropped") {
                "dropped"
            } else if hold.unwrap_or(cur == "onhold") {
                "onhold"
            } else {
                "active"
            };
            u.push("status", V::Text(status.into()))?;
        }
        if let Some(x) = extra_of(el, TAG_KNOWN) {
            u.push("extra", V::Text(x))?;
        }
    }
    u.flush(conn, table, id)
}

// ---------------------------------------------------------------- export

fn w_text(out: &mut String, name: &str, v: Option<&str>) {
    match v {
        Some(s) if !s.is_empty() => {
            out.push('<');
            out.push_str(name);
            out.push('>');
            esc(s, out);
            out.push_str("</");
            out.push_str(name);
            out.push('>');
        }
        _ => {
            out.push('<');
            out.push_str(name);
            out.push_str("/>");
        }
    }
}
fn w_date(out: &mut String, name: &str, v: Option<i64>) {
    w_text(out, name, v.map(ms_to_iso).as_deref());
}
fn w_ref(out: &mut String, name: &str, v: Option<&str>) {
    match v {
        Some(id) => {
            out.push('<');
            out.push_str(name);
            out.push_str(" idref=\"");
            esc(id, out);
            out.push_str("\"/>");
        }
        None => {
            out.push('<');
            out.push_str(name);
            out.push_str("/>");
        }
    }
}
fn w_bool(out: &mut String, name: &str, b: bool) {
    w_text(out, name, Some(if b { "true" } else { "false" }));
}
fn rank_i32(r: i64) -> String {
    r.clamp(i32::MIN as i64, i32::MAX as i64).to_string()
}
fn open(out: &mut String, el: &str, id: &str, op: Option<&str>) {
    out.push('<');
    out.push_str(el);
    out.push_str(" id=\"");
    esc(id, out);
    out.push('"');
    if let Some(op) = op {
        out.push_str(" op=\"");
        out.push_str(op);
        out.push('"');
    }
    out.push('>');
}

/// Serialize one entity as full state. `op` is None for inserts, Some("update") for edits.
pub fn write_entity(conn: &Connection, kind: &str, id: &str, op: Option<&str>, out: &mut String) -> R<bool> {
    match kind {
        "task" => {
            type Row = (Option<String>, Option<String>, bool, bool, String, String, i64, i64, i64, Option<i64>, Option<i64>, Option<i64>, Option<i64>, Option<i64>, bool, Option<i64>, bool, bool, bool, Option<String>, Option<String>, Option<String>, Option<String>, Option<i64>, Option<i64>, Option<String>, Option<String>);
            let row: Option<Row> = conn
                .query_row(
                    "SELECT parent,folder,is_project,inbox,name,note,rank,added,modified,defer,due,planned,completed,dropped,flagged,est,seq,singleton,cbc,rrule,rmethod,pstatus,review_every,last_review,next_review,extra,rt FROM task WHERE id=?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?, r.get(10)?, r.get(11)?, r.get(12)?, r.get(13)?, r.get(14)?, r.get(15)?, r.get(16)?, r.get(17)?, r.get(18)?, r.get(19)?, r.get(20)?, r.get(21)?, r.get(22)?, r.get(23)?, r.get(24)?, r.get(25)?, r.get::<_, Option<String>>(26)?)),
                )
                .optional()
                .map_err(e)?;
            let Some(t) = row else { return Ok(false) };
            open(out, "task", id, op);
            if t.2 {
                out.push_str("<project>");
                w_ref(out, "folder", t.1.as_deref());
                w_bool(out, "singleton", t.17);
                w_date(out, "last-review", t.23);
                w_date(out, "next-review", t.24);
                let ri = t.22.clone().unwrap_or_else(|| "1w".into());
                let ri = if ri.starts_with(['@', '~']) { ri } else { format!("@{ri}") };
                w_text(out, "review-interval", Some(&ri));
                w_text(out, "status", Some(t.21.as_deref().unwrap_or("active")));
                out.push_str("</project>");
            } else {
                out.push_str("<project/>");
            }
            w_bool(out, "inbox", t.3);
            w_ref(out, "task", t.0.as_deref());
            w_date(out, "added", Some(t.7));
            w_date(out, "modified", Some(t.8));
            w_text(out, "name", Some(&t.4));
            crate::richtext::write_note(&t.5, t.26.as_deref(), out);
            w_text(out, "rank", Some(&rank_i32(t.6)));
            // Primary tag (pre-OF3 clients read only this).
            let primary: Option<String> = conn
                .query_row("SELECT tag FROM task_tag WHERE task=?1 ORDER BY rank_task LIMIT 1", [id], |r| r.get(0))
                .optional()
                .map_err(e)?;
            w_ref(out, "context", primary.as_deref());
            w_date(out, "start", t.9);
            w_date(out, "due", t.10);
            if t.11.is_some() {
                w_date(out, "planned", t.11);
            }
            w_date(out, "completed", t.12);
            w_text(out, "estimated-minutes", t.15.map(|v| v.to_string()).as_deref());
            w_text(out, "order", Some(if t.16 { "sequential" } else { "parallel" }));
            w_bool(out, "flagged", t.14);
            w_bool(out, "completed-by-children", t.18);
            w_text(out, "repetition-rule", t.19.as_deref());
            w_text(out, "repetition-method", t.20.as_deref());
            if t.13.is_some() {
                w_date(out, "hidden", t.13);
            }
            if let Some(x) = &t.25 {
                out.push_str(x);
            }
            out.push_str("</task>");
        }
        "folder" | "tag" => {
            let table = kind;
            let (el, pel) = if kind == "folder" { ("folder", "folder") } else { ("context", "context") };
            let sql = if kind == "folder" {
                "SELECT parent,name,note,rank,added,modified,extra,dropped,'active',rt FROM folder WHERE id=?1"
            } else {
                "SELECT parent,name,note,rank,added,modified,extra,NULL,status,rt FROM tag WHERE id=?1"
            };
            let _ = table;
            type Row = (Option<String>, String, String, i64, i64, i64, Option<String>, Option<i64>, String, Option<String>);
            let row: Option<Row> = conn
                .query_row(sql, [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?, r.get(8)?, r.get(9)?)))
                .optional()
                .map_err(e)?;
            let Some(f) = row else { return Ok(false) };
            open(out, el, id, op);
            w_ref(out, pel, f.0.as_deref());
            w_date(out, "added", Some(f.4));
            w_date(out, "modified", Some(f.5));
            w_text(out, "name", Some(&f.1));
            crate::richtext::write_note(&f.2, f.9.as_deref(), out);
            w_text(out, "rank", Some(&rank_i32(f.3)));
            if kind == "folder" {
                if f.7.is_some() {
                    w_date(out, "hidden", f.7);
                } else {
                    w_bool(out, "hidden", false);
                }
            } else {
                w_bool(out, "hidden", f.8 == "dropped");
                w_bool(out, "prohibits-next-action", f.8 == "onhold");
            }
            if let Some(x) = &f.6 {
                out.push_str(x);
            }
            out.push_str("</");
            out.push_str(el);
            out.push('>');
        }
        "link" => {
            let row: Option<(String, String, i64, i64)> = conn
                .query_row("SELECT task,tag,rank_task,rank_tag FROM task_tag WHERE link=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .optional()
                .map_err(e)?;
            let Some(l) = row else { return Ok(false) };
            open(out, "task-to-tag", id, op);
            w_ref(out, "task", Some(&l.0));
            w_ref(out, "context", Some(&l.1));
            w_text(out, "rank-in-task", Some(&rank_i32(l.2)));
            w_text(out, "rank-in-tag", Some(&rank_i32(l.3)));
            out.push_str("</task-to-tag>");
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub fn doc_header(out: &mut String) {
    out.push_str("<?xml version=\"1.0\" encoding=\"utf-8\" standalone=\"no\"?>\n");
    out.push_str("<omnifocus xmlns=\"");
    out.push_str(NS);
    out.push_str("\" app-id=\"app.focus-pwa\" app-version=\"0.1\" os-name=\"web\" os-version=\"1\" machine-model=\"pwa\">\n");
}

pub fn doc_footer(out: &mut String) {
    out.push_str("</omnifocus>\n");
}

pub fn element_name(kind: &str) -> &'static str {
    match kind {
        "task" => "task",
        "folder" => "folder",
        "tag" => "context",
        "link" => "task-to-tag",
        _ => "unknown",
    }
}

// ---------------------------------------------------------------- client plist

pub fn client_plist(client: &str, name: &str, registered_ms: i64, now_ms: i64, tails: &[String]) -> String {
    let mut s = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n",
    );
    let kv = |s: &mut String, k: &str, tag: &str, v: &str| {
        s.push_str("\t<key>");
        s.push_str(k);
        s.push_str("</key>\n\t<");
        s.push_str(tag);
        s.push('>');
        esc(v, s);
        s.push_str("</");
        s.push_str(tag);
        s.push_str(">\n");
    };
    let iso = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).unwrap_or_default().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    kv(&mut s, "CFBundleIdentifier", "string", "app.focus-pwa");
    kv(&mut s, "HostID", "string", client);
    kv(&mut s, "lastSyncDate", "date", &iso(now_ms));
    kv(&mut s, "name", "string", name);
    kv(&mut s, "registrationDate", "date", &iso(registered_ms));
    s.push_str("\t<key>tailIdentifiers</key>\n\t<array>\n");
    for t in tails {
        s.push_str("\t\t<string>");
        esc(t, &mut s);
        s.push_str("</string>\n");
    }
    s.push_str("\t</array>\n</dict>\n</plist>\n");
    s
}

/// The server file name of a parsed transaction.
pub fn tx_file_name_from(t: &TxName) -> String {
    t.file.clone()
}
