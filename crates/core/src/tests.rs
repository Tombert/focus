use super::*;
use serde_json::json;
use std::cell::RefCell;
use std::collections::BTreeMap;

fn store() -> Store {
    Store::open(rusqlite::Connection::open_in_memory().unwrap()).unwrap()
}

fn call(s: &Store, op: &str, a: Value) -> Value {
    s.call(op, &a).unwrap_or_else(|err| panic!("{op}: {err}"))
}

fn id(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn rows(v: &Value) -> Vec<Value> {
    v["groups"].as_array().unwrap().iter().flat_map(|g| g["rows"].as_array().unwrap().clone()).collect()
}

fn names(v: &Value) -> Vec<String> {
    rows(v).iter().map(|r| r["n"].as_str().unwrap().to_string()).collect()
}

#[test]
fn inbox_create_complete_undo_redo() {
    let s = store();
    let a = id(&call(&s, "task.create", json!({ "name": "Buy milk" })));
    call(&s, "task.create", json!({ "name": "Call mom", "flagged": true }));
    assert_eq!(names(&call(&s, "list", json!({ "view": "inbox" }))), ["Buy milk", "Call mom"]);
    assert_eq!(call(&s, "home", json!({}))["inbox"], 2);
    call(&s, "task.complete", json!({ "id": a }));
    assert_eq!(names(&call(&s, "list", json!({ "view": "inbox" }))), ["Call mom"]);
    call(&s, "undo", json!({}));
    assert_eq!(names(&call(&s, "list", json!({ "view": "inbox" }))).len(), 2);
    call(&s, "redo", json!({}));
    assert_eq!(names(&call(&s, "list", json!({ "view": "inbox" }))), ["Call mom"]);
    // Undo twice: completion, then creation of "Call mom".
    call(&s, "undo", json!({}));
    call(&s, "undo", json!({}));
    assert_eq!(names(&call(&s, "list", json!({ "view": "inbox" }))), ["Buy milk"]);
}

#[test]
fn sequential_projects_block_and_defer_inherits() {
    let s = store();
    let p = id(&call(&s, "project.create", json!({ "name": "Ship", "seq": true })));
    let a = id(&call(&s, "task.create", json!({ "name": "A", "parent": p })));
    call(&s, "task.create", json!({ "name": "B", "parent": p }));
    let avail = |s: &Store| names(&call(s, "list", json!({ "view": "project", "id": p, "show": "available" })));
    assert_eq!(avail(&s), ["A"]);
    call(&s, "task.complete", json!({ "id": a }));
    assert_eq!(avail(&s), ["B"]);
    // Deferring the project defers its children.
    let future = util::now_ms() + 86_400_000;
    call(&s, "task.update", json!({ "id": p, "patch": { "defer": future } }));
    assert!(avail(&s).is_empty());
    let projects = call(&s, "projects", json!({}));
    assert_eq!(projects["projects"][0]["av"], 0);
    assert_eq!(projects["projects"][0]["rm"], 1);
}

#[test]
fn tags_on_hold_and_perspective_rules() {
    let s = store();
    let home = id(&call(&s, "tag.create", json!({ "name": "Home" })));
    let errands = id(&call(&s, "tag.create", json!({ "name": "Errands" })));
    let p = id(&call(&s, "project.create", json!({ "name": "Life" })));
    let t1 = id(&call(&s, "task.create", json!({ "name": "Vacuum", "parent": p, "tags": [home], "est": 15 })));
    call(&s, "task.create", json!({ "name": "Groceries", "parent": p, "tags": [errands], "est": 60 }));
    let spec = json!({ "filter": { "all": [ { "avail": "available" }, { "est_max": 30 } ] }, "group": "none" });
    assert_eq!(names(&call(&s, "list", json!({ "view": "preview", "spec": spec }))), ["Vacuum"]);
    call(&s, "tag.update", json!({ "id": home, "patch": { "status": "onhold" } }));
    assert!(names(&call(&s, "list", json!({ "view": "preview", "spec": spec }))).is_empty());
    let tag_view = call(&s, "list", json!({ "view": "tag", "id": errands }));
    assert_eq!(names(&tag_view), ["Groceries"]);
    let d = call(&s, "task", json!({ "id": t1 }));
    assert_eq!(d["tags"][0]["name"], "Home");
    assert!(d["blocked"].as_bool().unwrap());
    // Saved perspective + search.
    let pid = id(&call(&s, "perspective.save", json!({ "name": "Quick", "spec": { "filter": { "est_max": 20 }, "group": "none" } })));
    assert_eq!(names(&call(&s, "list", json!({ "view": "perspective", "id": pid }))), ["Vacuum"]);
    assert_eq!(names(&call(&s, "list", json!({ "view": "search", "q": "groc" }))), ["Groceries"]);
}

#[test]
fn every_rule_compiles_and_runs() {
    let s = store();
    let tag = id(&call(&s, "tag.create", json!({ "name": "T" })));
    let p = id(&call(&s, "project.create", json!({ "name": "P" })));
    call(&s, "task.create", json!({ "name": "x", "parent": p, "tags": [tag], "due": util::now_ms() }));
    let mut rules = vec![];
    for a in ["available", "first", "remaining", "completed", "dropped", "deferred", "blocked", "all"] {
        rules.push(json!({ "avail": a }));
    }
    for op in ["none", "any", "overdue", "today", "next", "last"] {
        for d in ["due", "defer", "planned", "completed", "dropped", "added", "modified"] {
            rules.push(json!({ "date": d, "op": op, "days": 3 }));
        }
    }
    rules.extend([
        json!({ "flagged": true }), json!({ "tags": [tag], "mode": "all" }), json!({ "untagged": true }),
        json!({ "in": [p] }), json!({ "inbox": false }), json!({ "est_max": 5 }), json!({ "est_min": 5 }),
        json!({ "no_est": true }), json!({ "text": "x" }), json!({ "note": true }), json!({ "repeat": true }),
        json!({ "kind": "group" }), json!({ "pstatus": "active" }),
        json!({ "none": [{ "flagged": true }, { "any": [{ "avail": "remaining" }, { "date": "due", "op": "before", "at": 0 }] }] }),
    ]);
    for r in rules {
        for group in ["project", "tag", "due", "flagged", "completed", "none"] {
            let spec = json!({ "filter": r, "group": group, "sort": "due" });
            s.call("list", &json!({ "view": "preview", "spec": spec })).unwrap_or_else(|err| panic!("{r}: {err}"));
        }
    }
    for (view, idv) in [("inbox", ""), ("flagged", ""), ("project", p.as_str()), ("tag", tag.as_str()), ("tag", "untagged"), ("forecast", ""), ("review", ""), ("completed", ""), ("search", "")] {
        for show in ["available", "remaining", "all", "first", "completed"] {
            s.call("list", &json!({ "view": view, "id": idv, "show": show, "q": "x" })).unwrap_or_else(|err| panic!("{view}/{show}: {err}"));
        }
    }
}

#[test]
fn repeating_task_leaves_history() {
    let s = store();
    let due = util::now_ms() - 3600_000;
    let t = id(&call(&s, "task.create", json!({ "name": "Water plants", "due": due })));
    call(&s, "task.update", json!({ "id": t, "patch": { "rrule": "FREQ=DAILY", "rmethod": "fixed" } }));
    call(&s, "task.complete", json!({ "id": t }));
    let d = call(&s, "task", json!({ "id": t }));
    assert_eq!(d["due"].as_i64().unwrap(), due + 86_400_000);
    assert!(d["completed"].is_null());
    let done = call(&s, "list", json!({ "view": "completed" }));
    assert_eq!(names(&done), ["Water plants"]);
}

#[test]
fn move_and_complete_with_last_action() {
    let s = store();
    let p = id(&call(&s, "project.create", json!({ "name": "P" })));
    let g = id(&call(&s, "task.create", json!({ "name": "Group", "parent": p })));
    call(&s, "task.update", json!({ "id": g, "patch": { "cbc": true } }));
    let x = id(&call(&s, "task.create", json!({ "name": "x" })));
    call(&s, "task.move", json!({ "ids": [x], "parent": g }));
    assert_eq!(call(&s, "home", json!({}))["inbox"], 0);
    assert!(s.call("task.move", &json!({ "ids": [g], "parent": x })).is_err());
    call(&s, "task.complete", json!({ "id": x }));
    assert!(call(&s, "task", json!({ "id": g }))["completed"].is_i64());
}

// ------------------------------------------------------------ sync round trip

#[derive(Default)]
struct MemDav {
    files: RefCell<BTreeMap<String, Vec<u8>>>,
}

impl sync::Dav for MemDav {
    async fn list(&self, dir: &str) -> ops::R<Option<Vec<sync::DavEntry>>> {
        let f = self.files.borrow();
        let prefix = format!("{dir}/");
        if !f.contains_key(dir) && !f.keys().any(|k| k.starts_with(&prefix)) {
            return Ok(None);
        }
        Ok(Some(
            f.keys()
                .filter_map(|k| k.strip_prefix(&prefix))
                .filter(|k| !k.is_empty() && !k.contains('/'))
                .map(|k| sync::DavEntry { name: k.to_string(), is_dir: false })
                .collect(),
        ))
    }
    async fn get(&self, p: &str) -> ops::R<Vec<u8>> {
        self.files.borrow().get(p).cloned().ok_or_else(|| format!("404 {p}"))
    }
    async fn put(&self, p: &str, b: Vec<u8>, _: &str) -> ops::R<()> {
        self.files.borrow_mut().insert(p.into(), b);
        Ok(())
    }
    async fn delete(&self, p: &str) -> ops::R<()> {
        self.files.borrow_mut().remove(p);
        Ok(())
    }
    async fn mkcol(&self, p: &str) -> ops::R<()> {
        if let Some((parent, _)) = p.rsplit_once('/') {
            if !self.files.borrow().contains_key(parent) {
                return Err(format!("MKCOL {p}: HTTP 409"));
            }
        }
        self.files.borrow_mut().insert(p.into(), vec![]);
        Ok(())
    }
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut f = std::pin::pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

fn sync_now(s: &Store, dav: &MemDav) -> Value {
    block_on(sync::sync(s, dav, sync::SyncOpts { dir: "OmniFocus.ofocus", client_name: "test", passphrase: "", encrypt_new: false, compact: false })).unwrap()
}

#[test]
fn two_clients_sync_through_ofocus_files() {
    let dav = MemDav::default();
    let a = store();
    let tag = id(&call(&a, "tag.create", json!({ "name": "Work & Play <3>" })));
    let f = id(&call(&a, "folder.create", json!({ "name": "Area" })));
    let p = id(&call(&a, "project.create", json!({ "name": "Proj", "folder": f, "seq": true })));
    let t = id(&call(&a, "task.create", json!({ "name": "First", "parent": p, "tags": [tag], "note": "line1\nline2" })));
    let r = sync_now(&a, &dav);
    assert!(r["pushed"].as_u64().unwrap() >= 5, "{r}");
    let names_on_server: Vec<String> = dav.files.borrow().keys().cloned().collect();
    assert!(names_on_server.iter().any(|n| n.starts_with("OmniFocus.ofocus/00000000000000=") && n.ends_with(".zip")), "master snapshot written: {names_on_server:?}");

    // Second client pulls everything.
    let b = store();
    let r = sync_now(&b, &dav);
    assert_eq!(r["applied"], 1);
    let d = call(&b, "task", json!({ "id": t }));
    assert_eq!(d["name"], "First");
    assert_eq!(d["note"], "line1\nline2");
    assert_eq!(d["tags"][0]["name"], "Work & Play <3>");
    assert_eq!(d["project_name"], "Proj");
    assert_eq!(call(&b, "projects", json!({}))["projects"][0]["folder"], f);

    // B edits + deletes, A edits something else; both sync; both converge.
    call(&b, "task.update", json!({ "id": t, "patch": { "name": "First (edited on B)" } }));
    let t2 = id(&call(&b, "task.create", json!({ "name": "Second", "parent": p })));
    sync_now(&b, &dav);
    call(&a, "task.update", json!({ "id": p, "patch": { "flagged": true } }));
    let r = sync_now(&a, &dav);
    assert_eq!(r["applied"], 1, "{r}");
    assert_eq!(call(&a, "task", json!({ "id": t }))["name"], "First (edited on B)");
    assert_eq!(call(&a, "task", json!({ "id": t2 }))["name"], "Second");
    sync_now(&b, &dav);
    assert!(call(&b, "task", json!({ "id": p }))["flagged"].as_bool().unwrap());

    call(&a, "task.delete", json!({ "ids": [t2] }));
    sync_now(&a, &dav);
    sync_now(&b, &dav);
    assert!(b.call("task", &json!({ "id": t2 })).is_err());
    // A file chain was formed: base + deltas with parents.
    let deltas = dav.files.borrow().keys().filter(|k| k.contains('+')).count();
    assert!(deltas >= 3);
}

#[test]
fn parses_omnifocus_style_document() {
    let xml = r#"<?xml version="1.0" encoding="utf-8" standalone="no"?>
<omnifocus xmlns="http://www.omnigroup.com/namespace/OmniFocus/v2" app-id="com.omnigroup.OmniFocus3">
  <context id="ctx1"><context/><added>2020-01-01T00:00:00.000Z</added><name>Office</name><rank>0</rank><hidden>false</hidden><prohibits-next-action>true</prohibits-next-action></context>
  <folder id="fold1"><folder/><added>2020-01-01T00:00:00.000Z</added><name>Work</name><rank>1</rank></folder>
  <task id="proj1">
    <project><folder idref="fold1"/><singleton>false</singleton><review-interval>@2w</review-interval><status>active</status></project>
    <inbox>false</inbox><task/><added>2020-01-01T00:00:00.000Z</added><name>Report &amp; review</name>
    <note><text><p><run><lit>Hello</lit></run></p><p><run><lit>World</lit></run></p></text></note>
    <rank>5</rank><context/><start/><due>2021-02-03T17:00:00.000Z</due><completed/><order>sequential</order><flagged>true</flagged>
    <some-future-field attr="1">keep me</some-future-field>
  </task>
  <task id="t1"><project/><inbox>false</inbox><task idref="proj1"/><added>2020-01-01T00:00:00.000Z</added><name>Draft</name><rank>0</rank><context idref="ctx1"/><estimated-minutes>45</estimated-minutes><repetition-rule>FREQ=WEEKLY</repetition-rule><repetition-method>fixed</repetition-method></task>
  <task-to-tag id="l1"><task idref="t1"/><context idref="ctx1"/><rank-in-task>0</rank-in-task><rank-in-tag>3</rank-in-tag></task-to-tag>
</omnifocus>"#;
    let s = store();
    let zip = ofocus::zip::write_single("contents.xml", xml.as_bytes(), 0);
    s.set_ctl("track", 0).unwrap();
    sync::apply_zip(&s, &zip).unwrap();
    s.set_ctl("track", 1).unwrap();
    derive::derive(&s.conn, derive::Scope::All).unwrap();
    let p = call(&s, "task", json!({ "id": "proj1" }));
    assert_eq!(p["name"], "Report & review");
    assert_eq!(p["note"], "Hello\nWorld");
    assert!(p["is_project"].as_bool().unwrap());
    assert_eq!(p["review_every"], "@2w");
    assert_eq!(p["folder_name"], "Work");
    let t = call(&s, "task", json!({ "id": "t1" }));
    assert_eq!(t["est"], 45);
    assert!(t["blocked"].as_bool().unwrap(), "on-hold tag blocks");
    assert!(t["eff_flagged"].as_bool().unwrap());
    // Round-trip keeps unknown elements.
    let mut out = String::new();
    ofocus::write_entity(&s.conn, "task", "proj1", Some("update"), &mut out).unwrap();
    assert!(out.contains("<some-future-field attr=\"1\">keep me</some-future-field>"), "{out}");
    assert!(out.contains("<review-interval>@2w</review-interval>"));
    let reparsed = ofocus::parse_xml(&format!("<omnifocus>{out}</omnifocus>")).unwrap();
    assert_eq!(reparsed.children[0].attr("op"), Some("update"));
}

/// `ZIP_OUT=/path cargo test dump_zip -- --ignored` writes a sample transaction for external validation.
#[test]
#[ignore]
fn dump_zip() {
    let xml = "<?xml version=\"1.0\"?><omnifocus><task id=\"a\"><name>hi &amp; bye</name></task></omnifocus>".repeat(50);
    let z = ofocus::zip::write_single("contents.xml", xml.as_bytes(), util::now_ms());
    std::fs::write(std::env::var("ZIP_OUT").unwrap(), z).unwrap();
}

/// `cargo test --release bench_mutations -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_mutations() {
    let s = store();
    let tag = id(&call(&s, "tag.create", json!({ "name": "T" })));
    let mut ops = vec![];
    let mut first = String::new();
    for p in 0..40 {
        let pid = id(&call(&s, "project.create", json!({ "name": format!("P{p}") })));
        if p == 0 { first = pid.clone(); }
        for i in 0..50 {
            ops.push(json!({ "op": "task.create", "args": { "name": format!("t{i}"), "parent": pid, "tags": [tag] } }));
        }
    }
    call(&s, "batch", json!({ "ops": ops }));
    let tid = rows(&call(&s, "list", json!({ "view": "project", "id": first })))[3]["id"].as_str().unwrap().to_string();
    let t = |label: &str, f: &mut dyn FnMut()| {
        let st = std::time::Instant::now();
        for _ in 0..50 { f(); }
        println!("{label:28} {:>8.3} ms", st.elapsed().as_secs_f64() * 1000.0 / 50.0);
    };
    t("task.update (full)", &mut || { call(&s, "task.update", json!({ "id": tid, "patch": { "flagged": true } })); });
    t("derive scoped", &mut || { derive::derive(&s.conn, derive::Scope::Tasks(vec![tid.clone()])).unwrap(); });
    t("derive all", &mut || { derive::derive(&s.conn, derive::Scope::All).unwrap(); });
    t("tag_blocked query", &mut || {
        let mut st = s.conn.prepare_cached("WITH RECURSIVE h(id) AS (SELECT id FROM tag WHERE status!='active' UNION SELECT t.id FROM tag t JOIN h ON t.parent=h.id) SELECT DISTINCT task FROM task_tag WHERE tag IN (SELECT id FROM h)").unwrap();
        let _: Vec<String> = st.query_map([], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect();
    });
    t("undo trim delete", &mut || { s.conn.execute("DELETE FROM undo_log WHERE grp <= 0", []).unwrap(); });
    t("raw UPDATE w/ triggers", &mut || { s.conn.execute("UPDATE task SET flagged=1-flagged WHERE id=?1", [&tid]).unwrap(); });
}

/// `cargo test --release bench_import -- --ignored --nocapture`
#[test]
#[ignore]
fn bench_import() {
    let a = store();
    let tag = id(&call(&a, "tag.create", json!({ "name": "T" })));
    let mut ops = vec![];
    for p in 0..40 {
        let pid = id(&call(&a, "project.create", json!({ "name": format!("P{p}") })));
        for i in 0..50 {
            ops.push(json!({ "op": "task.create", "args": { "name": format!("t{i}"), "parent": pid, "tags": [tag], "note": "n" } }));
        }
    }
    call(&a, "batch", json!({ "ops": ops }));
    let dav = MemDav::default();
    sync_now(&a, &dav);
    let b = store();
    let st = std::time::Instant::now();
    let r = sync_now(&b, &dav);
    println!("import {} entities: {:.1} ms", r["upserts"], st.elapsed().as_secs_f64() * 1000.0);
}

fn sync_enc(s: &Store, dav: &MemDav, pass: &str) -> ops::R<Value> {
    block_on(sync::sync(s, dav, sync::SyncOpts { dir: "OmniFocus.ofocus", client_name: "test", passphrase: pass, encrypt_new: true, compact: false }))
}

#[test]
fn encrypted_database_round_trip() {
    let dav = MemDav::default();
    let a = store();
    let t = id(&call(&a, "task.create", json!({ "name": "secret plans" })));
    let r = sync_enc(&a, &dav, "correct horse").unwrap();
    assert_eq!(r["encrypted"], true);
    // Every data file is ciphertext; the metadata is a cleartext plist.
    for (name, bytes) in dav.files.borrow().iter() {
        if name.ends_with(".zip") || name.ends_with(".client") {
            assert!(bytes.starts_with(ofocus::crypt::MAGIC_V1), "{name} not encrypted");
            assert!(!String::from_utf8_lossy(bytes).contains("secret plans"));
        }
    }
    assert!(dav.files.borrow().keys().any(|k| k.ends_with("/encrypted")));
    let b = store();
    assert!(sync_enc(&b, &dav, "").unwrap_err().contains("passphrase"));
    assert!(sync_enc(&b, &dav, "wrong").unwrap_err().contains("Wrong"));
    sync_enc(&b, &dav, "correct horse").unwrap();
    assert_eq!(call(&b, "task", json!({ "id": t }))["name"], "secret plans");
    call(&b, "task.update", json!({ "id": t, "patch": { "name": "edited" } }));
    sync_enc(&b, &dav, "correct horse").unwrap(); // uses the cached key
    sync_enc(&a, &dav, "correct horse").unwrap();
    assert_eq!(call(&a, "task", json!({ "id": t }))["name"], "edited");
}

/// Interop with Omni's reference implementation (driven externally):
/// `INTEROP_OUT=dir cargo test --release interop_write -- --ignored` writes an encrypted .ofocus dir.
#[test]
#[ignore]
fn interop_write() {
    let out = std::path::PathBuf::from(std::env::var("INTEROP_OUT").unwrap());
    let dav = MemDav::default();
    let a = store();
    let p = id(&call(&a, "project.create", json!({ "name": "Interop project" })));
    for i in 0..400 {
        // enough data for a multi-segment (>64 KiB) transaction file
        call(&a, "task.create", json!({ "name": format!("secret task {i} with a longer name to bulk the xml up"), "parent": p, "note": "n".repeat(200) }));
    }
    sync_enc(&a, &dav, &std::env::var("INTEROP_PASS").unwrap_or_else(|_| "pässwörd ünïcode".into())).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    for (name, bytes) in dav.files.borrow().iter() {
        if let Some(f) = name.strip_prefix("OmniFocus.ofocus/") {
            if !f.is_empty() {
                std::fs::write(out.join(f), bytes).unwrap();
            }
        }
    }
}

/// `INTEROP_IN=dir INTEROP_PASS=… cargo test --release interop_read -- --ignored` reads a dir encrypted elsewhere.
#[test]
#[ignore]
fn interop_read() {
    let dir = std::path::PathBuf::from(std::env::var("INTEROP_IN").unwrap());
    let dav = MemDav::default();
    for e in std::fs::read_dir(&dir).unwrap() {
        let e = e.unwrap();
        dav.files.borrow_mut().insert(format!("OmniFocus.ofocus/{}", e.file_name().to_string_lossy()), std::fs::read(e.path()).unwrap());
    }
    let b = store();
    let r = sync_enc(&b, &dav, &std::env::var("INTEROP_PASS").unwrap()).unwrap();
    let n = call(&b, "stats", json!({}))["tasks"].as_i64().unwrap();
    println!("interop_read: {r} — {n} tasks");
    assert!(n > 0);
}

// ------------------------------------------------------------------ calendars (.ics)

const NY_TZ: &str = "BEGIN:VTIMEZONE\r\nTZID:America/New_York\r\nBEGIN:DAYLIGHT\r\nTZOFFSETFROM:-0500\r\nTZOFFSETTO:-0400\r\nDTSTART:20070311T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=3;BYDAY=2SU\r\nTZNAME:EDT\r\nEND:DAYLIGHT\r\nBEGIN:STANDARD\r\nTZOFFSETFROM:-0400\r\nTZOFFSETTO:-0500\r\nDTSTART:20071104T020000\r\nRRULE:FREQ=YEARLY;BYMONTH=11;BYDAY=1SU\r\nTZNAME:EST\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n";

fn utc(s: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap().and_utc().timestamp_millis()
}

fn cal(body: &str) -> String {
    format!("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//test//EN\r\nX-WR-CALNAME:Work\r\n{NY_TZ}{body}END:VCALENDAR\r\n")
}

#[test]
fn ics_timezones_dst_and_recurrence_exceptions() {
    // Weekly 9:00 New York meeting across the Nov 1 2026 DST change, one instance
    // cancelled (EXDATE) and one moved (RECURRENCE-ID); description folded over lines.
    let src = cal("BEGIN:VEVENT\r\nUID:standup\r\nSUMMARY:Stand\\, up\r\nDESCRIPTION:line one\\nline\r\n  two\r\nLOCATION:Room 1\r\n\
DTSTART;TZID=America/New_York:20261021T090000\r\nDTEND;TZID=America/New_York:20261021T093000\r\nRRULE:FREQ=WEEKLY;COUNT=5\r\n\
EXDATE;TZID=America/New_York:20261028T090000\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:standup\r\nRECURRENCE-ID;TZID=America/New_York:20261104T090000\r\nSUMMARY:Stand up (moved)\r\n\
DTSTART;TZID=America/New_York:20261105T140000\r\nDTEND;TZID=America/New_York:20261105T143000\r\nEND:VEVENT\r\n");
    let c = ics::expand(&src, utc("2026-01-01 00:00"), utc("2027-12-31 00:00"), 17, 0).unwrap();
    assert_eq!(c.name.as_deref(), Some("Work"));
    assert_eq!(c.masters, 1);
    let starts: Vec<i64> = c.occs.iter().map(|o| o.start).collect();
    assert_eq!(
        starts,
        vec![
            utc("2026-10-21 13:00"), // EDT (UTC-4)
            // 10-28 excluded
            utc("2026-11-05 19:00"), // moved instance, EST
            utc("2026-11-11 14:00"), // EST (UTC-5): same wall time, an hour later in UTC
            utc("2026-11-18 14:00"),
        ]
    );
    assert_eq!(c.occs[0].end - c.occs[0].start, 30 * 60_000);
    assert_eq!(c.occs[0].title, "Stand, up");
    assert_eq!(c.occs[0].note, "line one\nline two");
    assert_eq!(c.occs[1].title, "Stand up (moved)");
}

#[test]
fn ics_rules_allday_floating_and_window() {
    let src = cal("BEGIN:VEVENT\r\nUID:a\r\nSUMMARY:Trip\r\nDTSTART;VALUE=DATE:20261224\r\nDTEND;VALUE=DATE:20261227\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:b\r\nSUMMARY:Last weekday\r\nDTSTART:20260130T170000Z\r\nDURATION:PT1H\r\nRRULE:FREQ=MONTHLY;BYDAY=MO,TU,WE,TH,FR;BYSETPOS=-1;UNTIL=20260501T000000Z\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:c\r\nSUMMARY:Daily since 2001\r\nDTSTART:20010101T120000Z\r\nRRULE:FREQ=DAILY\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:d\r\nSUMMARY:Cancelled\r\nSTATUS:CANCELLED\r\nDTSTART:20261201T120000Z\r\nEND:VEVENT\r\n");
    let c = ics::expand(&src, utc("2026-01-01 00:00"), utc("2027-01-01 00:00"), 17, 0).unwrap();
    let of = |uid: &str| c.occs.iter().filter(|o| o.uid == uid).collect::<Vec<_>>();
    let trip = of("a");
    assert_eq!(trip.len(), 1);
    assert!(trip[0].all_day);
    let d = |y, m, dd| repeat_local_midnight(y, m, dd);
    assert_eq!((trip[0].start, trip[0].end), (d(2026, 12, 24), d(2026, 12, 27)));
    let lw: Vec<i64> = of("b").iter().map(|o| o.start).collect();
    assert_eq!(lw, vec![utc("2026-01-30 17:00"), utc("2026-02-27 17:00"), utc("2026-03-31 17:00"), utc("2026-04-30 17:00")]);
    // 25 years of daily history is skipped, not walked: just the window's 365 days.
    let daily = of("c");
    assert_eq!(daily.len(), 365);
    assert_eq!(daily[0].start, utc("2026-01-01 12:00"));
    assert!(of("d").is_empty());
}

fn repeat_local_midnight(y: i32, m: u32, d: u32) -> i64 {
    use chrono::TimeZone;
    chrono::Local.from_local_datetime(&chrono::NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(0, 0, 0).unwrap()).earliest().unwrap().timestamp_millis()
}

#[test]
fn ics_named_zone_resolver() {
    // No VTIMEZONE in the file: the host resolver supplies offsets (here a fake fixed +09:00).
    ics::set_tz_resolver(|name, _| (name == "Asia/Tokyo").then_some(9 * 3600));
    let src = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x\r\nSUMMARY:Tokyo\r\nDTSTART;TZID=/mozilla.org/20050126_1/Asia/Tokyo:20261210T100000\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
    let c = ics::expand(src, 0, i64::MAX / 2, 17, 0).unwrap();
    assert_eq!(c.occs[0].start, utc("2026-12-10 01:00"));
    assert!(ics::expand("hello", 0, 1, 17, 0).is_err());
}

#[test]
fn calendar_import_forecast_and_todos() {
    let s = store();
    let now = util::now_ms();
    let today = query::day_start(now);
    let ymd = |ms: i64| chrono::DateTime::from_timestamp_millis(ms).unwrap().format("%Y%m%dT%H%M%SZ").to_string();
    let src = format!(
        "BEGIN:VCALENDAR\r\nX-WR-CALNAME:Home\r\nBEGIN:VEVENT\r\nUID:e1\r\nSUMMARY:Dentist\r\nDTSTART:{}\r\nDURATION:PT1H\r\nEND:VEVENT\r\n\
BEGIN:VTODO\r\nUID:t1\r\nSUMMARY:Buy milk\r\nPRIORITY:1\r\nCATEGORIES:Errands,Home\r\nDUE;VALUE=DATE:20991231\r\nEND:VTODO\r\n\
BEGIN:VTODO\r\nUID:t2\r\nSUMMARY:Done already\r\nSTATUS:COMPLETED\r\nEND:VTODO\r\nEND:VCALENDAR\r\n",
        ymd(today + 10 * 3600_000)
    );
    let r = call(&s, "calendar.import", json!({ "name": "file", "text": src }));
    assert_eq!((r["name"].as_str(), r["events"].as_i64(), r["todos"].as_i64()), (Some("Home"), Some(1), Some(1)));
    let f = call(&s, "list", json!({ "view": "forecast" }));
    assert_eq!(f["events"][0]["t"], "Dentist");
    assert_eq!(f["strip"]["days"][0]["ev"], 1);
    // Hidden calendars drop out of the Forecast.
    let id = r["id"].as_i64().unwrap();
    call(&s, "calendar.update", json!({ "id": id, "visible": false }));
    assert_eq!(call(&s, "list", json!({ "view": "forecast" }))["events"].as_array().unwrap().len(), 0);
    // Re-import by name replaces rather than duplicates.
    let r2 = call(&s, "calendar.import", json!({ "text": src }));
    assert_eq!((r2["id"].as_i64(), r2["replaced"].as_bool()), (Some(id), Some(true)));
    assert_eq!(call(&s, "calendars", json!({})).as_array().unwrap().len(), 1);
    // To-dos become Inbox actions once (completed ones skipped), tags created by name.
    assert_eq!(call(&s, "calendar.importTodos", json!({ "id": id }))["created"], 1);
    assert_eq!(call(&s, "calendar.importTodos", json!({ "id": id }))["created"], 0);
    let inbox = rows(&call(&s, "list", json!({ "view": "inbox" })));
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0]["n"], "Buy milk");
    assert_eq!(inbox[0]["f"], 1);
    assert_eq!(call(&s, "tags", json!({})).to_string().matches("Errands").count(), 1);
    // Undo removes the actions; the to-do can then be imported again.
    call(&s, "undo", json!({}));
    assert_eq!(rows(&call(&s, "list", json!({ "view": "inbox" }))).len(), 0);
    assert_eq!(call(&s, "calendar.importTodos", json!({ "id": id }))["created"], 1);
    call(&s, "calendar.delete", json!({ "id": id }));
    assert_eq!(call(&s, "calendars", json!({})).as_array().unwrap().len(), 0);
}

#[test]
fn calendars_sync_between_devices() {
    for pass in ["", "calendar secret"] {
        let dav = MemDav::default();
        let (a, b) = (store(), store());
        let src = "BEGIN:VCALENDAR\r\nX-WR-CALNAME:Family\r\nBEGIN:VEVENT\r\nUID:e\r\nSUMMARY:Grandma visit\r\nDTSTART:20200101T120000Z\r\nRRULE:FREQ=DAILY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        call(&a, "calendar.import", json!({ "text": src }));
        let r = sync_enc(&a, &dav, pass).unwrap();
        assert_eq!(r["calendars"]["pushed"], 1);
        let files = dav.files.borrow().clone();
        let ics: Vec<_> = files.iter().filter(|(k, _)| k.starts_with("Focus Calendars/") && k.ends_with(".ics")).collect();
        assert_eq!(ics.len(), 1);
        assert_eq!(ics[0].1.starts_with(ofocus::crypt::MAGIC_V1), !pass.is_empty(), "encrypted iff the database is");
        assert!(files.contains_key("Focus Calendars/calendars.json"));
        assert!(!files.keys().any(|k| k.starts_with("OmniFocus.ofocus/") && k.ends_with(".ics")), "kept out of .ofocus");

        // Device B gets it, with its events expanded locally.
        assert_eq!(sync_enc(&b, &dav, pass).unwrap()["calendars"]["pulled"], 1);
        let bc = call(&b, "calendars", json!({}));
        assert_eq!(bc[0]["name"], "Family");
        assert!(bc[0]["occurrences"].as_i64().unwrap() > 400);
        // A second sync with no changes moves nothing.
        assert_eq!(sync_enc(&b, &dav, pass).unwrap()["calendars"], json!({ "pulled": 0, "pushed": 0, "removed": 0 }));

        // Rename + hide on B reaches A.
        let bid = bc[0]["id"].as_i64().unwrap();
        call(&b, "calendar.update", json!({ "id": bid, "name": "Fam", "visible": false, "color": "red" }));
        sync_enc(&b, &dav, pass).unwrap();
        assert_eq!(sync_enc(&a, &dav, pass).unwrap()["calendars"]["pulled"], 1);
        let ac = call(&a, "calendars", json!({}));
        assert_eq!((ac[0]["name"].as_str(), ac[0]["visible"].as_bool(), ac[0]["color"].as_str()), (Some("Fam"), Some(false), Some("red")));

        // Re-import with new content on A: B downloads the new file.
        let src2 = src.replace("Grandma visit", "Grandpa visit");
        let aid = ac[0]["id"].as_i64().unwrap();
        call(&a, "calendar.delete", json!({ "id": aid })); // delete + re-import = new calendar…
        call(&a, "calendar.import", json!({ "text": src2 }));
        sync_enc(&a, &dav, pass).unwrap();
        sync_enc(&b, &dav, pass).unwrap();
        let bc = call(&b, "calendars", json!({}));
        assert_eq!(bc.as_array().unwrap().len(), 1, "old one deleted, new one added");
        let f = call(&b, "list", json!({ "view": "forecast" }));
        assert!(f["events"].to_string().contains("Grandpa"), "{f}");

        // Delete on B removes it everywhere, including its file.
        call(&b, "calendar.delete", json!({ "id": bc[0]["id"] }));
        sync_enc(&b, &dav, pass).unwrap();
        assert_eq!(sync_enc(&a, &dav, pass).unwrap()["calendars"]["removed"], 1);
        assert_eq!(call(&a, "calendars", json!({})).as_array().unwrap().len(), 0);
        assert!(!dav.files.borrow().keys().any(|k| k.ends_with(".ics")));
    }
}

#[test]
fn calendar_schema_v2_upgrade_and_concurrent_edits() {
    // A v2 database (calendars without sync columns) upgrades in place and syncs its calendars.
    let s = store();
    call(&s, "calendar.import", json!({ "text": "BEGIN:VCALENDAR\r\nX-WR-CALNAME:Old\r\nEND:VCALENDAR\r\n" }));
    s.conn
        .execute_batch(
            "DROP INDEX calendar_uid; ALTER TABLE calendar DROP COLUMN uid; ALTER TABLE calendar DROP COLUMN modified;
             ALTER TABLE calendar DROP COLUMN hash; ALTER TABLE calendar DROP COLUMN dirty; ALTER TABLE calendar DROP COLUMN synced;
             DROP TABLE cal_deleted; PRAGMA user_version = 2;",
        )
        .unwrap();
    let a = Store::open(s.conn).unwrap();
    let dav = MemDav::default();
    assert_eq!(sync_enc(&a, &dav, "").unwrap()["calendars"]["pushed"], 1);

    // Both devices edit the same calendar; the later edit wins on both.
    let b = store();
    sync_enc(&b, &dav, "").unwrap();
    let aid = call(&a, "calendars", json!({}))[0]["id"].clone();
    let bid = call(&b, "calendars", json!({}))[0]["id"].clone();
    call(&a, "calendar.update", json!({ "id": aid, "name": "From A" }));
    std::thread::sleep(std::time::Duration::from_millis(5));
    call(&b, "calendar.update", json!({ "id": bid, "name": "From B" }));
    sync_enc(&a, &dav, "").unwrap();
    sync_enc(&b, &dav, "").unwrap();
    sync_enc(&a, &dav, "").unwrap();
    assert_eq!(call(&a, "calendars", json!({}))[0]["name"], "From B");
    assert_eq!(call(&b, "calendars", json!({}))[0]["name"], "From B");
}

#[test]
fn nested_database_folder_creates_parents() {
    let dav = MemDav::default();
    let a = store();
    call(&a, "task.create", json!({ "name": "deep" }));
    call(&a, "calendar.import", json!({ "text": "BEGIN:VCALENDAR\r\nX-WR-CALNAME:C\r\nEND:VCALENDAR\r\n" }));
    let opts = sync::SyncOpts { dir: "a/b/OmniFocus.ofocus", client_name: "t", passphrase: "", encrypt_new: false, compact: false };
    block_on(sync::sync(&a, &dav, opts)).unwrap();
    let f = dav.files.borrow();
    assert!(f.keys().any(|k| k.starts_with("a/b/OmniFocus.ofocus/") && k.ends_with(".zip")));
    assert!(f.contains_key("a/b/Focus Calendars/calendars.json"));
}

#[test]
fn project_view_group_and_sort_options() {
    let s = store();
    let p = id(&call(&s, "project.create", json!({ "name": "Trip" })));
    let day = 86_400_000;
    // 9 AM, so "an hour after the next day's" stays on that day whatever time the test runs.
    let t0 = at_local(chrono::Local::now().date_naive() + chrono::Duration::days(3), 9, 0);
    let g = id(&call(&s, "task.create", json!({ "name": "Group", "parent": p })));
    call(&s, "task.create", json!({ "name": "b late", "parent": g, "due": t0 + day + 3_600_000 }));
    call(&s, "task.create", json!({ "name": "c early", "parent": p, "due": t0 + day }));
    call(&s, "task.create", json!({ "name": "a first day", "parent": p, "due": t0 }));
    call(&s, "task.create", json!({ "name": "d undated", "parent": p }));
    let names = |v: &Value| v["groups"].as_array().unwrap().iter().map(|g| {
        (g["title"].as_str().unwrap().to_string(), g["rows"].as_array().unwrap().iter().map(|r| r["n"].as_str().unwrap().to_string()).collect::<Vec<_>>())
    }).collect::<Vec<_>>();
    // Default: the tree, including the action group.
    let tree = call(&s, "list", json!({ "view": "project", "id": p }));
    assert_eq!(tree["flat"], false);
    assert_eq!(names(&tree)[0].1, vec!["Group", "b late", "c early", "a first day", "d undated"]);
    // Grouped by due: day groups in date order, by time within a day, undated last, no container rows.
    let byd = names(&call(&s, "list", json!({ "view": "project", "id": p, "group": "due" })));
    assert_eq!(byd.len(), 3);
    assert_eq!(byd[0].1, vec!["a first day"]);
    assert_eq!(byd[1].1, vec!["c early", "b late"]);
    assert_eq!(byd[2], ("No Due Date".to_string(), vec!["d undated".to_string()]));
    // Sorted by name, ungrouped.
    let byn = call(&s, "list", json!({ "view": "project", "id": p, "sort": "name" }));
    assert_eq!(byn["flat"], true);
    assert_eq!(names(&byn)[0].1, vec!["a first day", "b late", "c early", "d undated"]);
    // Unknown keys fall back to defaults.
    assert_eq!(call(&s, "list", json!({ "view": "project", "id": p, "group": "bogus", "sort": "x; DROP" }))["flat"], false);
}

#[test]
fn project_time_zone_rows_parsing_and_sync() {
    ics::set_tz_resolver(|name, _| match name {
        "Asia/Tokyo" => Some(9 * 3600),
        "UTC" => Some(0),
        _ => None,
    });
    let a = store();
    let p = id(&call(&a, "project.create", json!({ "name": "Japan Trip" })));
    let t = id(&call(&a, "task.create", json!({ "name": "Senso-ji", "parent": p })));
    assert!(a.call("project.setTimeZone", &json!({ "id": p, "tz": "Mars/Olympus" })).unwrap_err().contains("Unknown"));
    assert!(a.call("project.setTimeZone", &json!({ "id": t, "tz": "Asia/Tokyo" })).unwrap_err().contains("not a project"));
    call(&a, "project.setTimeZone", json!({ "id": p, "tz": "Asia/Tokyo" }));
    // The zone reaches rows (actions and the project itself), the detail, and the list.
    let l = call(&a, "list", json!({ "view": "project", "id": p }));
    assert_eq!(l["tz"], "Asia/Tokyo");
    assert_eq!(rows(&l)[0]["tz"], "Asia/Tokyo");
    assert_eq!(call(&a, "task", json!({ "id": t }))["tz"], "Asia/Tokyo");
    assert_eq!(call(&a, "task", json!({ "id": p }))["tz"], "Asia/Tokyo");
    // "Dec 24 2pm" typed in a Tokyo project means 14:00 JST = 05:00 UTC, whatever the device zone.
    let ms = call(&a, "parseDate", json!({ "text": "dec 24 2030 2pm", "tz": "Asia/Tokyo" }));
    assert_eq!(ms.as_i64(), Some(utc("2030-12-24 05:00")));
    // "tomorrow" is tomorrow in Tokyo: midnight Dec 31 JST is still Dec 30 in UTC.
    let now = utc("2030-12-30 16:00"); // = Dec 31 01:00 JST
    let tm = call(&a, "parseDate", json!({ "text": "tomorrow 9am", "tz": "Asia/Tokyo", "now": now }));
    assert_eq!(tm.as_i64(), Some(utc("2031-01-01 00:00"))); // Jan 1 09:00 JST
    // Unknown/absent zone: device-local parsing as before.
    assert_eq!(call(&a, "parseDate", json!({ "text": "dec 24 2030 2pm" })), call(&a, "parseDate", json!({ "text": "dec 24 2030 2pm", "tz": "Nowhere/X" })));

    // Sync: the zone travels through Focus Settings/projects.json, never inside .ofocus.
    let dav = MemDav::default();
    let r = sync_enc(&a, &dav, "pw").unwrap();
    assert_eq!(r["projectSettings"]["pushed"], true);
    {
        let f = dav.files.borrow();
        assert!(f["Focus Settings/projects.json"].starts_with(ofocus::crypt::MAGIC_V1), "encrypted like the database");
        assert!(!f.iter().any(|(k, v)| k.starts_with("OmniFocus.ofocus/") && String::from_utf8_lossy(v).contains("Asia/Tokyo")));
    }
    let b = store();
    sync_enc(&b, &dav, "pw").unwrap();
    assert_eq!(call(&b, "task", json!({ "id": t }))["tz"], "Asia/Tokyo");
    // Clearing on B propagates to A; unchanged syncs push nothing.
    call(&b, "project.setTimeZone", json!({ "id": p, "tz": null }));
    sync_enc(&b, &dav, "pw").unwrap();
    assert_eq!(sync_enc(&a, &dav, "pw").unwrap()["projectSettings"]["pulled"], 1);
    assert_eq!(call(&a, "task", json!({ "id": t }))["tz"], Value::Null);
    assert_eq!(sync_enc(&a, &dav, "pw").unwrap()["projectSettings"], json!({ "pulled": 0, "pushed": false }));
}

#[test]
fn parses_displayed_date_formats() {
    // The app displays dates like these; editing one in place must parse back.
    let now = utc("2030-06-01 12:00");
    let mut bad = vec![];
    for s in ["Dec 18, 2030 9:00 AM", "Dec 18 2030 9:00 AM", "dec 18 2030 9am", "Dec 18, 2030", "Tomorrow 9:00 AM", "Wed 3:30 PM", "Dec 18 9:00 AM"] {
        if dates::parse(s, now, (17, 0)).is_none() { bad.push(s); }
    }
    assert!(bad.is_empty(), "failed to parse {bad:?}");
    let at = |s: &str| chrono::DateTime::from_timestamp_millis(dates::parse(s, now, (17, 0)).unwrap()).unwrap().with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string();
    assert_eq!(at("Dec 18, 2030 9:00 AM"), "2030-12-18 09:00");
    assert_eq!(at("Dec 18 2030 9:30 p.m."), "2030-12-18 21:30");
    assert_eq!(at("Dec 18, 2030"), "2030-12-18 17:00");
}

#[test]
fn project_time_zone_groups_by_its_own_days() {
    ics::set_tz_resolver(|name, _| match name { "Asia/Tokyo" => Some(9 * 3600), _ => None });
    let a = store();
    let p = id(&call(&a, "project.create", json!({ "name": "Japan Trip" })));
    // Dec 17 2030 01:00 JST: Dec 16 in UTC and in every American zone.
    call(&a, "task.create", json!({ "name": "Arrive", "parent": p, "due": utc("2030-12-16 16:00") }));
    call(&a, "project.setTimeZone", json!({ "id": p, "tz": "Asia/Tokyo" }));
    let l = call(&a, "list", json!({ "view": "project", "id": p, "group": "due" }));
    let titles: Vec<&str> = l["groups"].as_array().unwrap().iter().map(|g| g["title"].as_str().unwrap()).collect();
    if chrono::Local::now().offset().local_minus_utc() != 9 * 3600 {
        assert_eq!(titles, ["Dec 17, 2030"]);
    }
}

#[test]
fn indent_outdent_and_subtask_destinations() {
    let a = store();
    let p = id(&call(&a, "project.create", json!({ "name": "Trip" })));
    let mk = |n: &str, parent: &str| id(&call(&a, "task.create", json!({ "name": n, "parent": parent })));
    let pack = mk("Pack", &p);
    let socks = mk("Socks", &p);
    let shirts = mk("Shirts", &p);
    let fly = mk("Fly", &p);
    let outline = || -> Vec<(String, i64)> {
        rows(&call(&a, "list", json!({ "view": "project", "id": p, "show": "all" })))
            .iter()
            .map(|r| (r["n"].as_str().unwrap().to_string(), r["dp"].as_i64().unwrap_or(0)))
            .collect()
    };
    // Indent two siblings at once: both become subtasks of "Pack", in order.
    call(&a, "task.indent", json!({ "ids": [shirts, socks] }));
    assert_eq!(outline(), [("Pack".into(), 1), ("Socks".into(), 2), ("Shirts".into(), 2), ("Fly".into(), 1)]);
    assert_eq!(call(&a, "task", json!({ "id": socks }))["parent"], json!(pack));
    // The first item can't be indented; a project child can't be outdented out of the project.
    assert!(a.call("task.indent", &json!({ "ids": [pack] })).unwrap_err().contains("first"));
    assert!(a.call("task.outdent", &json!({ "ids": [fly] })).unwrap_err().contains("top level"));
    // Outdent keeps order, landing right after the old parent.
    call(&a, "task.outdent", json!({ "ids": [socks, shirts] }));
    assert_eq!(outline(), [("Pack".into(), 1), ("Socks".into(), 1), ("Shirts".into(), 1), ("Fly".into(), 1)]);
    // Undo restores the indented outline in one step.
    call(&a, "undo", json!({}));
    assert_eq!(outline()[1], ("Socks".into(), 2));
    // Inbox nesting works too and stays in the inbox.
    let i1 = id(&call(&a, "task.create", json!({ "name": "Groceries" })));
    let i2 = id(&call(&a, "task.create", json!({ "name": "Milk" })));
    call(&a, "task.indent", json!({ "ids": [i2] }));
    let milk = call(&a, "task", json!({ "id": i2 }));
    assert_eq!(milk["parent"], json!(i1));
    call(&a, "task.outdent", json!({ "ids": [i2] }));
    assert_eq!(call(&a, "task", json!({ "id": i2 }))["parent"], Value::Null);
    assert!(rows(&call(&a, "list", json!({ "view": "inbox" }))).iter().any(|r| r["n"] == "Milk"));
    // Any open action is a "Move to" target when searching; unfiltered stays projects + groups.
    let d = call(&a, "destinations", json!({ "q": "fly" }));
    assert!(d.as_array().unwrap().iter().any(|x| x["id"] == json!(fly)));
    let d = call(&a, "destinations", json!({}));
    assert!(!d.as_array().unwrap().iter().any(|x| x["id"] == json!(fly)));
    assert!(d.as_array().unwrap().iter().any(|x| x["id"] == json!(pack)));
}

#[test]
fn focus_mode_filters_views_but_not_inbox() {
    let s = store();
    let area = id(&call(&s, "folder.create", json!({ "name": "Work" })));
    let sub = id(&call(&s, "folder.create", json!({ "name": "Clients", "parent": area })));
    let w = id(&call(&s, "project.create", json!({ "name": "Deck", "folder": sub })));
    let h = id(&call(&s, "project.create", json!({ "name": "Garden" })));
    call(&s, "task.create", json!({ "name": "slides", "parent": w, "flagged": true }));
    call(&s, "task.create", json!({ "name": "weed", "parent": h, "flagged": true }));
    call(&s, "task.create", json!({ "name": "loose", "flagged": true }));
    let flagged = || names(&call(&s, "list", json!({ "view": "flagged" })));
    assert_eq!(flagged().len(), 3);

    // Focusing a folder includes projects in nested folders; inbox items stay visible.
    let f = call(&s, "focus.set", json!({ "ids": [area, "gone"] }));
    assert_eq!(f["items"].as_array().unwrap().len(), 1, "unknown ids are dropped");
    let mut fl = flagged();
    fl.sort();
    assert_eq!(fl, ["loose", "slides"]);
    assert_eq!(call(&s, "home", json!({}))["flagged"], 2);
    assert_eq!(call(&s, "home", json!({}))["focus"][0]["name"], "Work");
    let pj = call(&s, "projects", json!({}));
    assert_eq!(pj["projects"].as_array().unwrap().len(), 1);
    assert_eq!(pj["folders"].as_array().unwrap().len(), 2, "folders on the path stay");
    assert_eq!(call(&s, "projects", json!({ "unfocused": true }))["projects"].as_array().unwrap().len(), 2);
    assert_eq!(names(&call(&s, "list", json!({ "view": "search", "q": "weed" }))).len(), 0);
    // Explicitly opening an unfocused project still works.
    assert_eq!(names(&call(&s, "list", json!({ "view": "project", "id": h }))), ["weed"]);

    call(&s, "focus.set", json!({ "ids": [h] }));
    let mut fl = flagged();
    fl.sort();
    assert_eq!(fl, ["loose", "weed"]);
    call(&s, "focus.set", json!({ "ids": [] }));
    assert_eq!(flagged().len(), 3);
}

// ------------------------------------------------------------ rich-text notes

const RICH_NOTE: &str = r#"<note><text><p><run><style><value key="font-weight">9</value><value key="font-family">Menlo</value></style><lit>Bold mono</lit></run><run><lit> then </lit></run><run><style><value key="link">https://example.com/?a=1&amp;b=2</value></style><lit>a link</lit></run></p><p><style><value key="paragraph-alignment">center</value></style><run><style><value key="font-italic">yes</value></style><lit>second</lit></run></p></text></note>"#;

fn put_base(dav: &MemDav, body: &str) {
    let xml = format!(r#"<?xml version="1.0" encoding="utf-8" standalone="no"?><omnifocus xmlns="http://www.omnigroup.com/namespace/OmniFocus/v2">{body}</omnifocus>"#);
    let name = ofocus::tx_file_name(1_700_000_000_000, "baseTx01", &[]);
    dav.files.borrow_mut().insert("OmniFocus.ofocus".into(), vec![]);
    dav.files
        .borrow_mut()
        .insert(format!("OmniFocus.ofocus/{name}"), ofocus::zip::write_single("contents.xml", xml.as_bytes(), 1_700_000_000_000));
}

fn server_xml(dav: &MemDav) -> String {
    dav.files
        .borrow()
        .iter()
        .filter(|(k, _)| k.ends_with(".zip"))
        .map(|(_, v)| String::from_utf8(ofocus::zip::read(v).unwrap()[0].1.clone()).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn rich_notes_survive_import_edit_and_export() {
    let dav = MemDav::default();
    put_base(&dav, &format!(r#"<task id="t1"><project/><inbox>true</inbox><added>2024-01-01T00:00:00.000Z</added><modified>2024-01-01T00:00:00.000Z</modified><name>Styled</name>{RICH_NOTE}<rank>0</rank></task>"#));
    let a = store();
    sync_now(&a, &dav);
    let d = call(&a, "task", json!({ "id": "t1" }));
    assert_eq!(d["note"], "Bold mono then a link\nsecond");
    let rich = d["rich"].clone();
    assert_eq!(rich[0]["r"][0]["b"], 1);
    assert!(rich[0]["r"][0]["x"].as_str().unwrap().contains("Menlo"), "unknown styles ride along: {rich}");
    assert_eq!(rich[0]["r"][2]["a"], "https://example.com/?a=1&b=2");
    assert_eq!(rich[1]["r"][0]["i"], 1);
    assert!(rich[1]["ps"].as_str().unwrap().contains("center"));

    // Untouched, the note goes back as it came: completing the task re-sends the whole element.
    call(&a, "task.complete", json!({ "id": "t1" }));
    sync_now(&a, &dav);
    let xml = server_xml(&dav);
    assert_eq!(xml.matches(r#"<value key="font-family">Menlo</value>"#).count(), 2, "{xml}");

    // Edit through the editor JSON: change text, add underline; fonts and paragraph style stay.
    let mut r = rich.clone();
    r[0]["r"][1]["t"] = json!(" and now ");
    r[0]["r"][1]["u"] = json!(1);
    call(&a, "task.update", json!({ "id": "t1", "patch": { "rich": r } }));
    let d = call(&a, "task", json!({ "id": "t1" }));
    assert_eq!(d["note"], "Bold mono and now a link\nsecond");
    sync_now(&a, &dav);
    let b = store();
    sync_now(&b, &dav);
    let d = call(&b, "task", json!({ "id": "t1" }));
    assert_eq!(d["note"], "Bold mono and now a link\nsecond");
    assert_eq!(d["rich"][0]["r"][1]["u"], 1);
    assert!(d["rich"][0]["r"][0]["x"].as_str().unwrap().contains("Menlo"));
    assert!(d["rich"][1]["ps"].as_str().unwrap().contains("center"));

    // Undo restores the formatting too.
    call(&a, "undo", json!({}));
    assert_eq!(call(&a, "task", json!({ "id": "t1" }))["rich"][0]["r"][1]["t"], " then ");

    // A plain-text edit replaces the formatting; plain notes have no rich form.
    call(&b, "task.update", json!({ "id": "t1", "patch": { "note": "just text" } }));
    assert!(call(&b, "task", json!({ "id": "t1" }))["rich"].is_null());
    let (plain, rt) = richtext::from_json(&json!([{ "r": [{ "t": "no styles" }] }, { "r": [] }]));
    assert_eq!((plain.as_str(), rt), ("no styles", None));
    // Creating with rich text (e.g. Duplicate) keeps it.
    let c = id(&call(&b, "task.create", json!({ "name": "Copy", "rich": rich })));
    assert_eq!(call(&b, "task", json!({ "id": c }))["rich"][0]["r"][0]["b"], 1);
}

#[test]
fn rich_note_backfill_restores_formatting_lost_by_old_versions() {
    let dav = MemDav::default();
    put_base(&dav, &format!(r#"<task id="t1"><project/><inbox>true</inbox><added>2024-01-01T00:00:00.000Z</added><modified>2024-01-01T00:00:00.000Z</modified><name>Styled</name>{RICH_NOTE}<rank>0</rank></task><task id="t2"><project/><inbox>true</inbox><added>2024-01-01T00:00:00.000Z</added><modified>2024-01-01T00:00:00.000Z</modified><name>Edited since</name>{RICH_NOTE}<rank>1</rank></task>"#));
    let a = store();
    sync_now(&a, &dav);
    // Simulate a database imported by an older version: plain notes only, backfill pending.
    a.conn.execute_batch("UPDATE task SET rt=NULL; UPDATE task SET note='changed here' WHERE id='t2'; INSERT OR REPLACE INTO ctl VALUES('rt_backfill',1);").unwrap();
    let r = sync_now(&a, &dav);
    assert_eq!(r["richBackfill"], 1, "{r}");
    assert_eq!(call(&a, "task", json!({ "id": "t1" }))["rich"][0]["r"][0]["b"], 1);
    assert!(call(&a, "task", json!({ "id": "t2" }))["rich"].is_null(), "notes edited since stay as they are");
    assert_eq!(sync_now(&a, &dav)["richBackfill"], 0, "runs once");
}

#[test]
fn perspectives_sync_between_devices() {
    let dav = MemDav::default();
    let a = store();
    let b = store();
    let spec = json!({ "filter": { "flagged": true }, "group": "project" });
    let p = id(&call(&a, "perspective.save", json!({ "name": "Hot", "icon": "🔥", "spec": spec })));
    sync_now(&a, &dav);
    assert!(dav.files.borrow().contains_key("Focus Settings/perspectives.json"));
    sync_now(&b, &dav);
    let h = call(&b, "home", json!({}));
    assert_eq!(h["perspectives"][0]["name"], "Hot");
    assert_eq!(call(&b, "perspective", json!({ "id": p }))["spec"]["group"], "project");
    assert_eq!(call(&b, "list", json!({ "view": "perspective", "id": p }))["title"], "Hot");

    // Edit on B wins over the stale copy on A.
    std::thread::sleep(std::time::Duration::from_millis(3));
    call(&b, "perspective.save", json!({ "id": p, "name": "Hotter", "icon": "🔥", "spec": spec }));
    sync_now(&b, &dav);
    sync_now(&a, &dav);
    assert_eq!(call(&a, "home", json!({}))["perspectives"][0]["name"], "Hotter");
    assert_eq!(sync_now(&a, &dav)["perspectives"]["pushed"], false, "nothing left to push");

    // Delete on A reaches B.
    call(&a, "perspective.delete", json!({ "id": p }));
    sync_now(&a, &dav);
    let r = sync_now(&b, &dav);
    assert_eq!(r["perspectives"]["removed"], 1, "{r}");
    assert_eq!(call(&b, "home", json!({}))["perspectives"].as_array().unwrap().len(), 0);
    // And doesn't come back from B.
    sync_now(&b, &dav);
    sync_now(&a, &dav);
    assert_eq!(call(&a, "home", json!({}))["perspectives"].as_array().unwrap().len(), 0);
}

#[test]
fn upgrade_from_v4_adds_rich_notes_with_undo_and_backfill_flag() {
    let s = store();
    let t = id(&call(&s, "task.create", json!({ "name": "old", "note": "n" })));
    // Turn this into a v4 database: no rt columns, triggers without them.
    for t in ["task_hist_i", "task_hist_u", "task_hist_d", "task_tag_hist_i", "task_tag_hist_d"] {
        s.conn.execute_batch(&format!("DROP TRIGGER {t}")).unwrap();
    }
    for tb in ["task", "folder", "tag"] {
        for sfx in ["undo_i", "undo_d", "undo_u", "dirty_i", "dirty_u", "dirty_d"] {
            s.conn.execute_batch(&format!("DROP TRIGGER {tb}_{sfx}")).unwrap();
        }
        s.conn.execute_batch(&format!("ALTER TABLE {tb} DROP COLUMN rt")).unwrap();
    }
    s.conn.execute_batch("PRAGMA user_version=4").unwrap();
    let s = Store::open(s.conn).unwrap();
    let v: i64 = s.conn.query_row("SELECT v FROM ctl WHERE k='rt_backfill'", [], |r| r.get(0)).unwrap();
    assert_eq!(v, 1);
    call(&s, "task.update", json!({ "id": t, "patch": { "rich": [{ "r": [{ "t": "bold", "b": 1 }] }] } }));
    assert_eq!(call(&s, "task", json!({ "id": t }))["rich"][0]["r"][0]["b"], 1);
    call(&s, "undo", json!({}));
    let d = call(&s, "task", json!({ "id": t }));
    assert_eq!((d["note"].as_str(), d["rich"].is_null()), (Some("n"), true));
}

#[test]
fn forecast_tag_shows_today_and_syncs() {
    let dav = MemDav::default();
    let a = store();
    let b = store();
    let today_tag = id(&call(&a, "tag.create", json!({ "name": "Today" })));
    let sub = id(&call(&a, "tag.create", json!({ "name": "Morning", "parent": today_tag })));
    let now = util::now_ms();
    let t1 = id(&call(&a, "task.create", json!({ "name": "Tagged", "tags": [today_tag] })));
    call(&a, "task.create", json!({ "name": "Subtagged", "tags": [sub] }));
    call(&a, "task.create", json!({ "name": "Deferred", "tags": [today_tag], "defer": now + 5 * 86_400_000 }));
    call(&a, "task.create", json!({ "name": "Plain" }));
    let tagged = |s: &Store, day: Option<i64>| -> Vec<String> {
        let f = call(s, "list", json!({ "view": "forecast", "day": day }));
        f["groups"].as_array().unwrap().iter().filter(|g| g["key"] == "tagged").flat_map(|g| g["rows"].as_array().unwrap().iter().map(|r| r["n"].as_str().unwrap().to_string())).collect()
    };
    assert!(tagged(&a, None).is_empty(), "no forecast tag yet");
    call(&a, "pref.set", json!({ "k": "forecastTag", "v": today_tag }));
    assert_eq!(tagged(&a, None), ["Tagged", "Subtagged"]);
    assert!(tagged(&a, Some(now + 86_400_000)).is_empty(), "only today");
    let strip = call(&a, "forecastStrip", json!({}));
    assert_eq!(strip["days"][0]["planned"], 2);
    // Due today: shown under Due, not twice.
    call(&a, "task.update", json!({ "id": t1, "patch": { "due": query::day_start(now) + 20 * 3_600_000 } }));
    assert_eq!(tagged(&a, None), ["Subtagged"]);
    assert!(a.call("pref.set", &json!({ "k": "nope", "v": 1 })).is_err());
    assert!(a.call("pref.set", &json!({ "k": "forecastTag", "v": "missing" })).is_err());

    sync_now(&a, &dav);
    sync_now(&b, &dav);
    assert_eq!(call(&b, "prefs", json!({}))["forecastTag"], today_tag);
    assert_eq!(tagged(&b, None), ["Subtagged"]);
    // Cleared on B reaches A.
    std::thread::sleep(std::time::Duration::from_millis(3));
    call(&b, "pref.set", json!({ "k": "forecastTag", "v": null }));
    sync_now(&b, &dav);
    sync_now(&a, &dav);
    assert!(call(&a, "prefs", json!({}))["forecastTag"].is_null());
    assert_eq!(sync_now(&a, &dav)["prefs"]["pushed"], false);
}

#[test]
fn taskpaper_round_trip() {
    let s = store();
    let home = id(&call(&s, "tag.create", json!({ "name": "Home" })));
    let phone = id(&call(&s, "tag.create", json!({ "name": "Phone", "parent": home })));
    let p = id(&call(&s, "project.create", json!({ "name": "Trip", "seq": true })));
    let due = repeat_local_midnight(2026, 12, 18) + 10 * 3_600_000;
    let g = id(&call(&s, "task.create", json!({ "name": "Day 1", "parent": p })));
    call(&s, "task.create", json!({ "name": "Temple", "parent": g, "due": due, "est": 90, "flagged": true, "tags": [phone], "note": "Opens at 6\n- not an item\nAddress:" }));
    let done = id(&call(&s, "task.create", json!({ "name": "Book hotel", "parent": p })));
    call(&s, "task.complete", json!({ "id": done }));
    let text = call(&s, "taskpaper.export", json!({ "ids": [p, g] }))["text"].as_str().unwrap().to_string();
    assert!(text.starts_with("Trip: @parallel(false)\n\tDay 1:\n\t\t- Temple @tags(Home : Phone) @due(2026-12-18 10:00) @estimate(90m) @flagged\n\t\t\tOpens at 6\n"), "{text}");
    assert!(text.contains("\t- Book hotel @done("), "{text}");

    // Paste it back at the top level: a new project with the same contents.
    let r = call(&s, "taskpaper.import", json!({ "text": text }));
    assert_eq!((r["projects"].as_i64(), r["actions"].as_i64(), r["tags"].as_i64()), (Some(1), Some(3), Some(0)), "{r}");
    let np = r["ids"][0].as_str().unwrap().to_string();
    let rows = rows(&call(&s, "list", json!({ "view": "project", "id": np, "show": "all" })));
    let temple = rows.iter().find(|r| r["n"] == "Temple").unwrap();
    assert_eq!(temple["du"], due);
    assert_eq!(temple["es"], 90);
    assert_eq!(temple["f"], 1);
    assert_eq!(temple["tg"], "Phone");
    let day1 = rows.iter().find(|r| r["n"] == "Day 1").unwrap();
    assert_eq!(temple["pa"], day1["id"]);
    assert_eq!(day1["pa"], np.as_str());
    let t = call(&s, "task", json!({ "id": temple["id"] }));
    assert_eq!(t["note"], "Opens at 6\n- not an item\nAddress:");
    assert!(rows.iter().any(|r| r["n"] == "Book hotel" && r["s"] == "x"));
    assert_eq!(call(&s, "task", json!({ "id": np }))["seq"], true);
    // One undo removes the whole paste.
    call(&s, "undo", json!({}));
    assert!(s.call("task", &json!({ "id": np })).is_err());

    // Into a project: lines become actions there, new tags are created, @start is defer.
    let r = call(&s, "taskpaper.import", json!({ "parent": p, "text": "- Call @Errands @start(2026-12-01)\nNotes:\n  - Sub one\n" }));
    assert_eq!((r["projects"].as_i64(), r["actions"].as_i64(), r["tags"].as_i64()), (Some(0), Some(3), Some(1)));
    let names = names(&call(&s, "list", json!({ "view": "project", "id": p, "show": "all" })));
    assert_eq!(&names[names.len() - 3..], ["Call", "Notes", "Sub one"]);
    // Into the Inbox when there's no target and no project line.
    let r = call(&s, "taskpaper.import", json!({ "text": "Buy milk\nCall mom" }));
    assert_eq!(r["actions"], 2);
    assert_eq!(call(&s, "home", json!({}))["inbox"], 2);
}

#[test]
fn templates_save_fill_and_shift_dates() {
    let s = store();
    let tag = id(&call(&s, "tag.create", json!({ "name": "Travel" })));
    let d0 = repeat_local_midnight(2026, 1, 10) + 17 * 3_600_000;
    let p = id(&call(&s, "project.create", json!({ "name": "Trip to «City»", "due": d0 })));
    call(&s, "task.create", json!({ "name": "Book «City» hotel", "parent": p, "due": d0 - 7 * 86_400_000, "tags": [tag], "note": "Near «Station»" }));
    let tpl = id(&call(&s, "template.save", json!({ "id": p })));
    let list = call(&s, "templates", json!({}));
    assert_eq!(list["templates"][0]["id"], tpl.as_str());
    let tp = call(&s, "task", json!({ "id": tpl }));
    assert_eq!(tp["pstatus"], "inactive");
    assert_eq!(tp["folder_name"], "Templates");
    let info = call(&s, "template.info", json!({ "id": tpl }));
    assert_eq!(info["placeholders"], json!(["City", "Station"]));
    assert_eq!(info["anchor"], d0);
    assert_eq!(info["anchorKind"], "due");

    let d1 = repeat_local_midnight(2026, 3, 20) + 17 * 3_600_000;
    let r = call(&s, "template.use", json!({ "id": tpl, "values": { "City": "Kyoto", "Station": "Kyoto Station" }, "anchor": d1 }));
    let np = id(&r);
    let t = call(&s, "task", json!({ "id": np }));
    assert_eq!(t["name"], "Trip to Kyoto");
    assert_eq!(t["pstatus"], "active");
    assert_eq!(t["due"], d1);
    assert!(t["folder"].is_null());
    let kids = rows(&call(&s, "list", json!({ "view": "project", "id": np, "show": "all" })));
    assert_eq!(kids[0]["n"], "Book Kyoto hotel");
    assert_eq!(kids[0]["du"], d1 - 7 * 86_400_000);
    assert_eq!(kids[0]["tg"], "Travel");
    assert_eq!(call(&s, "task", json!({ "id": kids[0]["id"] }))["note"], "Near Kyoto Station");
    // The template itself is untouched.
    assert_eq!(call(&s, "task", json!({ "id": tpl }))["name"], "Trip to «City»");
    assert!(s.call("template.use", &json!({ "id": tpl, "folder": tp["folder"] })).is_err());

    // Dates move by wall-clock time in the project's zone: 5 pm stays 5 pm across a DST change.
    // (The app resolves zones with Intl; here, Los Angeles with its real 2026-27 switches, so
    // the result doesn't depend on the machine's own zone.)
    let (pdt_from, pdt_to) = (utc("2027-03-14 10:00"), utc("2027-11-07 09:00"));
    ics::set_tz_resolver(move |name, ms| {
        (name == "America/Los_Angeles").then(|| if (pdt_from..pdt_to).contains(&ms) || ms < utc("2026-11-01 09:00") && ms >= utc("2026-03-08 10:00") { -7 * 3600 } else { -8 * 3600 })
    });
    let la = id(&call(&s, "project.create", json!({ "name": "LA", "due": utc("2027-01-06 01:00") }))); // Jan 5 17:00 PST
    call(&s, "project.setTimeZone", json!({ "id": la, "tz": "America/Los_Angeles" }));
    call(&s, "task.create", json!({ "name": "Prep", "parent": la, "due": utc("2026-12-30 01:00") })); // Dec 29 17:00 PST
    let r = call(&s, "template.use", json!({ "id": la, "anchor": utc("2027-03-21 00:00") })); // Mar 20 17:00 PDT
    let np = id(&r);
    assert_eq!(call(&s, "task", json!({ "id": np }))["due"], utc("2027-03-21 00:00"));
    assert_eq!(call(&s, "task", json!({ "id": np }))["tz"], "America/Los_Angeles");
    let prep = rows(&call(&s, "list", json!({ "view": "project", "id": np })))[0].clone();
    assert_eq!(prep["du"], utc("2027-03-14 01:00"), "Mar 13 17:00 PST (DST starts Mar 14), not 16:00");
}

fn put(s: &Store, task: &str, name: &str, bytes: &[u8]) -> String {
    id(&s.attach_put(&json!({ "task": task, "name": name, "mime": "text/plain" }), bytes).unwrap())
}

#[test]
fn attachments_sync_rename_delete_and_follow_their_task() {
    for pass in ["", "secret"] {
        let dav = MemDav::default();
        let a = store();
        let b = store();
        let run = |s: &Store| if pass.is_empty() { sync_now(s, &dav) } else { sync_enc(s, &dav, pass).unwrap() };
        let t = id(&call(&a, "task.create", json!({ "name": "Flight" })));
        let x = put(&a, &t, "ticket.pdf", b"%PDF-1.4 ticket");
        assert_eq!(rows(&call(&a, "list", json!({ "view": "inbox" })))[0]["at"], 1);
        assert_eq!(call(&a, "task", json!({ "id": t }))["attachments"][0]["name"], "ticket.pdf");
        let r = run(&a);
        assert_eq!(r["attachments"]["uploaded"], 1, "{r}");
        let stored = dav.files.borrow().get(&format!("Focus Attachments/{x}")).cloned().unwrap();
        assert_eq!(stored == b"%PDF-1.4 ticket", pass.is_empty(), "encrypted when the database is");
        let r = run(&b);
        assert_eq!(r["attachments"]["downloaded"], 1, "{r}");
        assert_eq!(b.attach_get(&x).unwrap().unwrap(), b"%PDF-1.4 ticket");
        assert_eq!(run(&b)["attachments"]["pushed"], false, "nothing to push back");

        // Rename on B reaches A.
        std::thread::sleep(std::time::Duration::from_millis(3));
        call(&b, "attachment.rename", json!({ "id": x, "name": "boarding pass.pdf" }));
        run(&b);
        run(&a);
        assert_eq!(call(&a, "attachments", json!({ "task": t }))[0]["name"], "boarding pass.pdf");

        // Duplicating copies attachments; deleting the copy's task drops them at the next sync.
        let d = id(&call(&a, "task.create", json!({ "name": "Flight copy", "copyAttachmentsFrom": t })));
        let y = call(&a, "attachments", json!({ "task": d }))[0]["id"].as_str().unwrap().to_string();
        run(&a);
        run(&b);
        assert_eq!(b.attach_get(&y).unwrap().unwrap(), b"%PDF-1.4 ticket");
        call(&b, "task.delete", json!({ "ids": [d] }));
        run(&b);
        assert!(!dav.files.borrow().contains_key(&format!("Focus Attachments/{y}")), "file removed from the server");
        run(&a);
        assert!(a.attach_get(&y).unwrap().is_none());

        // Deleting the attachment on A removes it from B.
        call(&a, "attachment.delete", json!({ "id": x }));
        run(&a);
        let r = run(&b);
        assert_eq!(r["attachments"]["removed"], 1, "{r}");
        assert_eq!(call(&b, "attachments", json!({ "task": t })).as_array().unwrap().len(), 0);
        assert!(rows(&call(&b, "list", json!({ "view": "inbox" }))).iter().all(|r| r.get("at").is_none()));
        assert!(a.attach_put(&json!({ "task": "nope", "name": "x" }), b"x").is_err());
    }
}

#[test]
fn reminders_list_what_comes_due_in_a_window() {
    let s = store();
    let now = util::now_ms();
    let h = 3_600_000;
    let p = id(&call(&s, "project.create", json!({ "name": "Trip" })));
    let due = id(&call(&s, "task.create", json!({ "name": "Pack", "parent": p, "due": now + h })));
    call(&s, "task.create", json!({ "name": "Later", "due": now + 10 * h }));
    let plan = id(&call(&s, "task.create", json!({ "name": "Call", "planned": now + 2 * h })));
    let def = id(&call(&s, "task.create", json!({ "name": "Start", "defer": now + 3 * h })));
    let done = id(&call(&s, "task.create", json!({ "name": "Done", "due": now + h })));
    call(&s, "task.complete", json!({ "id": done }));
    let ids = |kinds: Value| -> Vec<String> {
        call(&s, "reminders", json!({ "from": now, "to": now + 5 * h, "kinds": kinds }))["items"].as_array().unwrap()
            .iter().map(|r| r["id"].as_str().unwrap().to_string()).collect()
    };
    assert_eq!(ids(json!(["due"])), [due.clone()]);
    assert_eq!(ids(json!(["due", "planned", "defer"])), [due.clone(), plan, def]);
    let r = call(&s, "reminders", json!({ "from": now, "to": now + 5 * h }));
    assert_eq!(r["items"][0]["in"], "Trip");
    assert_eq!(r["items"][0]["kind"], "due");
    // The window is (from, to]: an item exactly at `from` was already notified.
    assert!(call(&s, "reminders", json!({ "from": now + h, "to": now + 2 * h }))["items"].as_array().unwrap().is_empty());
}

#[test]
fn custom_alerts_fire_sync_and_follow_copies() {
    let dav = MemDav::default();
    let a = store();
    let b = store();
    let now = util::now_ms();
    let h = 3_600_000;
    let t = id(&call(&a, "task.create", json!({ "name": "Flight", "due": now + 5 * h })));
    let set = call(&a, "alerts.set", json!({ "id": t, "alerts": [{ "at": now + 2 * h }, { "before": h }, { "before": 3 * h }, { "before": h }] }));
    assert_eq!(set, json!([{ "before": 3 * h }, { "before": h }, { "at": now + 2 * h }]), "deduplicated and ordered");
    assert!(a.call("alerts.set", &json!({ "id": t, "alerts": [{ "soon": 1 }] })).is_err());
    assert_eq!(call(&a, "task", json!({ "id": t }))["alerts"].as_array().unwrap().len(), 3);
    let fired = |s: &Store, from: i64, to: i64| -> Vec<(String, i64)> {
        call(s, "reminders", json!({ "from": from, "to": to, "kinds": ["alerts"] }))["items"].as_array().unwrap()
            .iter().map(|r| (r["name"].as_str().unwrap().to_string(), r["at"].as_i64().unwrap())).collect()
    };
    assert_eq!(fired(&a, now, now + 6 * h), [("Flight".into(), now + 2 * h), ("Flight".into(), now + 2 * h), ("Flight".into(), now + 4 * h)]);
    assert!(fired(&a, now, now + 6 * h).len() == 3);
    // Duplicates keep every alert; templates (relative_only) only the relative ones.
    let d = id(&call(&a, "task.create", json!({ "name": "Flight copy", "copyAttachmentsFrom": t })));
    assert_eq!(call(&a, "task", json!({ "id": d }))["alerts"].as_array().unwrap().len(), 3);
    alerts::copy(&a.conn, &t, &d, true).unwrap();
    assert_eq!(call(&a, "task", json!({ "id": d }))["alerts"], json!([{ "before": 3 * h }, { "before": h }]));

    sync_now(&a, &dav);
    sync_now(&b, &dav);
    assert_eq!(call(&b, "task", json!({ "id": t }))["alerts"], set);
    // Removing them on B reaches A; nothing fires after completion either.
    call(&b, "alerts.set", json!({ "id": t, "alerts": [] }));
    sync_now(&b, &dav);
    sync_now(&a, &dav);
    assert_eq!(call(&a, "task", json!({ "id": t }))["alerts"], json!([]));
    call(&a, "task.complete", json!({ "id": d }));
    assert!(fired(&a, now, now + 6 * h).is_empty());
}

#[test]
fn csv_export_writes_outline_rows() {
    let s = store();
    let f = id(&call(&s, "folder.create", json!({ "name": "Personal" })));
    let tag = id(&call(&s, "tag.create", json!({ "name": "Errands" })));
    let p = id(&call(&s, "project.create", json!({ "name": "Move, \"big\" one", "folder": f })));
    let g = id(&call(&s, "task.create", json!({ "name": "Pack", "parent": p })));
    call(&s, "task.create", json!({ "name": "Books", "parent": g, "tags": [tag], "flagged": true, "est": 30 }));
    let done = id(&call(&s, "task.create", json!({ "name": "Old", "parent": p })));
    call(&s, "task.complete", json!({ "id": done }));
    call(&s, "task.create", json!({ "name": "Inbox thing", "note": "line 1\nline 2" }));
    let csv = call(&s, "export.csv", json!({}));
    let text = csv["text"].as_str().unwrap();
    let lines: Vec<&str> = text.split("\r\n").filter(|l| !l.is_empty()).collect();
    assert!(lines[0].starts_with("Task ID,Type,Name,Status"));
    assert!(lines[1].starts_with("1,Inbox,Inbox thing,Active,"), "{}", lines[1]);
    assert!(lines[1].ends_with(",0,,\"line 1\nline 2\"") || text.contains("\"line 1\nline 2\""));
    assert!(text.contains("2,Project,\"Move, \"\"big\"\" one\",Active,,Personal,"));
    assert!(text.contains("2.1,Action Group,Pack,Active,\"Move, \"\"big\"\" one\""));
    assert!(text.contains("2.1.1,Action,Books,Active,\"Move, \"\"big\"\" one\",Personal,Errands,,,,,30m,1,,"));
    assert!(!text.contains("Old"), "completed items only with all");
    assert!(call(&s, "export.csv", json!({ "all": true }))["text"].as_str().unwrap().contains(",Old,Completed,"));
    // Only the given items (and what's under them).
    let one = call(&s, "export.csv", json!({ "ids": [g] }));
    assert_eq!(one["rows"], 2);
}

#[test]
fn transaction_names_follow_omnifocus_order_and_old_focus_order_is_detected() {
    // OmniFocus: <parent>+<own id>, master 00000000000000=<random>+<own id>.
    let (txs, legacy) = ofocus::parse_listing(["00000000000000=rnd+A.zip", "20260101000000=A+B.zip", "20260102000000=B+C.zip"].into_iter());
    assert!(!legacy);
    assert_eq!(txs.iter().map(|t| (t.id.as_str(), t.parents.join(","))).collect::<Vec<_>>(), [("A", "rnd".into()), ("B", "A".into()), ("C", "B".into())]);
    // What older Focus versions wrote: base <own>, deltas <own>+<parent>.
    let (txs, legacy) = ofocus::parse_listing(["20261205213521=HzC.zip", "20261205224054=2AQ+HzC.zip", "20261205224058=7kR+2AQ.zip"].into_iter());
    assert!(legacy);
    assert_eq!(txs.iter().map(|t| (t.id.as_str(), t.parents.join(","))).collect::<Vec<_>>(), [("HzC", String::new()), ("2AQ", "HzC".into()), ("7kR", "2AQ".into())]);
    assert_eq!(txs[1].file, "20261205224054=2AQ+HzC.zip");
    assert_eq!(ofocus::tx_file_name(1_700_000_000_000, "C", &["B".into()]), "20231114221320=B+C.zip");
}

#[test]
fn history_records_versions_restores_and_undeletes() {
    let dav = MemDav::default();
    let a = store();
    let b = store();
    let tag = id(&call(&a, "tag.create", json!({ "name": "Home" })));
    let t = id(&call(&a, "task.create", json!({ "name": "Paint fence", "note": "white" })));
    let old = call(&a, "history", json!({ "id": t }))["versions"][0]["modified"].as_i64().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(3));
    call(&a, "task.update", json!({ "id": t, "patch": { "name": "Paint the fence", "note": "green", "flagged": true } }));
    std::thread::sleep(std::time::Duration::from_millis(3));
    call(&a, "task.setTags", json!({ "id": t, "tags": [tag] }));
    let h = call(&a, "history", json!({ "id": t }));
    let v = h["versions"].as_array().unwrap();
    assert_eq!(v.len(), 3, "{h}");
    assert_eq!(v[2]["created"], true);
    let fields: Vec<&str> = v[1]["changes"].as_array().unwrap().iter().map(|c| c["field"].as_str().unwrap()).collect();
    assert_eq!(fields, ["name", "flagged", "note"]);
    assert_eq!(v[1]["changes"][0]["from"], "Paint fence");
    assert_eq!(v[0]["changes"][0]["field"], "tags");
    assert_eq!(v[0]["changes"][0]["to"], json!(["Home"]));
    assert_eq!(v[0]["src"], "local");

    // Versions synced in are recorded on the other device too.
    sync_now(&a, &dav);
    sync_now(&b, &dav);
    assert_eq!(call(&b, "history", json!({ "id": t }))["versions"][0]["src"], "sync");

    // Restore the first version's content (undoable), keeping the tag.
    call(&a, "history.restore", json!({ "id": t, "modified": old }));
    let d = call(&a, "task", json!({ "id": t }));
    assert_eq!((d["name"].as_str(), d["note"].as_str(), d["flagged"].as_bool()), (Some("Paint fence"), Some("white"), Some(false)));
    assert_eq!(d["tags"][0]["name"], "Home");
    call(&a, "undo", json!({}));
    assert_eq!(call(&a, "task", json!({ "id": t }))["name"], "Paint the fence");

    // Delete → Recently Deleted → restore, with the tag.
    call(&a, "task.delete", json!({ "ids": [t] }));
    let del = call(&a, "history.deleted", json!({}));
    assert_eq!(del["items"][0]["id"], t);
    call(&a, "history.undelete", json!({ "id": t }));
    let d = call(&a, "task", json!({ "id": t }));
    assert_eq!(d["name"], "Paint the fence");
    assert_eq!(d["inbox"], true);
    assert_eq!(d["tags"][0]["name"], "Home");
    assert!(call(&a, "history.deleted", json!({}))["items"].as_array().unwrap().is_empty());
    // …and the restored item reaches the other device.
    sync_now(&a, &dav);
    sync_now(&b, &dav);
    assert_eq!(call(&b, "task", json!({ "id": t }))["name"], "Paint the fence");
}

fn sync_compact(s: &Store, dav: &MemDav) -> Value {
    block_on(sync::sync(s, dav, sync::SyncOpts { dir: "OmniFocus.ofocus", client_name: "test", passphrase: "", encrypt_new: false, compact: true })).unwrap()
}

fn zips(dav: &MemDav) -> Vec<String> {
    dav.files.borrow().keys().filter_map(|k| k.strip_prefix("OmniFocus.ofocus/")).filter(|k| k.ends_with(".zip")).map(String::from).collect()
}

#[test]
fn compaction_converts_old_focus_names_and_keeps_everyone_in_step() {
    let dav = MemDav::default();
    let a = store();
    let t = id(&call(&a, "task.create", json!({ "name": "v1" })));
    sync_now(&a, &dav);
    for n in ["v2", "v3"] {
        std::thread::sleep(std::time::Duration::from_millis(3));
        call(&a, "task.update", json!({ "id": t, "patch": { "name": n } }));
        sync_now(&a, &dav);
    }
    // Rewrite the directory the way older Focus versions named files: <own>+<parent>.
    {
        let mut f = dav.files.borrow_mut();
        let names: Vec<String> = f.keys().filter(|k| k.ends_with(".zip")).cloned().collect();
        for n in names {
            let (dir, file) = n.rsplit_once('/').unwrap();
            let (ts, rest) = file.strip_suffix(".zip").unwrap().split_once('=').unwrap();
            let ids: Vec<&str> = rest.split('+').collect();
            let new = if ts == "00000000000000" { format!("20261201000000={}.zip", ids[1]) } else { format!("{ts}={}+{}.zip", ids[1], ids[0]) };
            let v = f.remove(&n).unwrap();
            f.insert(format!("{dir}/{new}"), v);
        }
    }
    let (_, legacy) = ofocus::parse_listing(zips(&dav).iter().map(|s| s.as_str()));
    assert!(legacy);

    // A new device reads the old order, then rewrites it as one OmniFocus-style master.
    let b = store();
    let r = sync_now(&b, &dav);
    assert_eq!(r["compaction"]["compacted"], true, "{r}");
    let names = zips(&dav);
    assert_eq!(names.len(), 1, "{names:?}");
    assert!(names[0].starts_with("00000000000000="));
    assert_eq!(call(&b, "task", json!({ "id": t }))["name"], "v3");
    let hb = call(&b, "history", json!({ "id": t }));
    assert!(hb["versions"].as_array().unwrap().len() >= 3, "history kept the old versions: {hb}");

    // A had already seen the head the master keeps: nothing to re-read.
    let r = sync_now(&a, &dav);
    assert_eq!(r["applied"], 0, "{r}");
    call(&a, "task.update", json!({ "id": t, "patch": { "name": "v4" } }));
    sync_now(&a, &dav);
    let (txs, legacy) = ofocus::parse_listing(zips(&dav).iter().map(|s| s.as_str()));
    assert!(!legacy);
    assert_eq!(txs.len(), 2);
    let delta = txs.iter().find(|x| !x.file.starts_with("0000")).unwrap();
    let master = txs.iter().find(|x| x.file.starts_with("0000")).unwrap();
    assert_eq!(delta.parents, [master.id.clone()], "new transactions hang off the master the OmniFocus way");
    sync_now(&b, &dav);
    assert_eq!(call(&b, "task", json!({ "id": t }))["name"], "v4");
}

#[test]
fn compaction_waits_for_omnifocus_and_keeps_what_focus_doesnt_model() {
    let dav = MemDav::default();
    let a = store();
    let t = id(&call(&a, "task.create", json!({ "name": "keep me" })));
    sync_now(&a, &dav);
    // OmniFocus wrote a setting Focus doesn't model.
    let (txs, _) = ofocus::parse_listing(zips(&dav).iter().map(|s| s.as_str()));
    let head = txs[0].id.clone();
    let xml = format!("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<omnifocus xmlns=\"{}\"><setting id=\"FavoriteColor\"><plist><string>teal</string></plist></setting></omnifocus>", ofocus::NS);
    let name = ofocus::tx_file_name(util::now_ms(), "ofSetting1", &[head.clone()]);
    dav.files.borrow_mut().insert(format!("OmniFocus.ofocus/{name}"), ofocus::zip::write_single("contents.xml", xml.as_bytes(), util::now_ms()));
    sync_now(&a, &dav);
    // An OmniFocus Mac that hasn't seen the latest transaction holds compaction back.
    let plist = |tail: &str| ofocus::client_plist("macClient", "Tom's Mac", util::now_ms(), util::now_ms(), &[tail.to_string()])
        .replace("app.focus-pwa", "com.omnigroup.OmniFocus3.MacAppStore");
    dav.files.borrow_mut().insert("OmniFocus.ofocus/20261201000000=macClient.client".into(), plist(&head).into_bytes());
    let r = sync_compact(&a, &dav);
    assert_eq!(r["compaction"]["compacted"], false);
    assert!(r["compaction"]["reason"].as_str().unwrap().contains("Tom's Mac"), "{r}");
    // Once it has, compaction goes ahead and the setting survives in the master.
    dav.files.borrow_mut().insert("OmniFocus.ofocus/20261201000000=macClient.client".into(), plist("ofSetting1").into_bytes());
    let r = sync_compact(&a, &dav);
    assert_eq!(r["compaction"]["compacted"], true, "{r}");
    let names = zips(&dav);
    assert_eq!(names.len(), 1);
    assert!(names[0].ends_with("+ofSetting1.zip"), "the master keeps the head's id: {names:?}");
    let master = dav.files.borrow()[&format!("OmniFocus.ofocus/{}", names[0])].clone();
    let xml = String::from_utf8(ofocus::zip::read(&master).unwrap()[0].1.clone()).unwrap();
    assert!(xml.contains("<setting id=\"FavoriteColor\"><plist><string>teal</string></plist></setting>"), "{xml}");
    assert!(xml.contains("keep me"));
    // A fresh device starts from the master alone.
    let c = store();
    sync_now(&c, &dav);
    assert_eq!(call(&c, "task", json!({ "id": t }))["name"], "keep me");
}

#[test]
fn compaction_of_an_encrypted_database() {
    let dav = MemDav::default();
    let a = store();
    let t = id(&call(&a, "task.create", json!({ "name": "secret" })));
    sync_enc(&a, &dav, "pw").unwrap();
    call(&a, "task.update", json!({ "id": t, "patch": { "name": "secret 2" } }));
    sync_enc(&a, &dav, "pw").unwrap();
    let r = block_on(sync::sync(&a, &dav, sync::SyncOpts { dir: "OmniFocus.ofocus", client_name: "test", passphrase: "pw", encrypt_new: true, compact: true })).unwrap();
    assert_eq!(r["compaction"]["compacted"], true, "{r}");
    let names = zips(&dav);
    assert_eq!(names.len(), 1);
    let master = dav.files.borrow()[&format!("OmniFocus.ofocus/{}", names[0])].clone();
    assert!(!master.windows(6).any(|w| w == b"secret"), "the master is encrypted");
    let b = store();
    sync_enc(&b, &dav, "pw").unwrap();
    assert_eq!(call(&b, "task", json!({ "id": t }))["name"], "secret 2");
}

#[test]
fn archive_moves_old_done_items_out_syncs_and_restores() {
    let dav = MemDav::default();
    let a = store();
    let b = store();
    let tag = id(&call(&a, "tag.create", json!({ "name": "Errands" })));
    let day = 86_400_000;
    let old = util::now_ms() - 400 * day;
    // A finished project, an old completed action in a live project, and recent/open work.
    let p = id(&call(&a, "project.create", json!({ "name": "Kitchen reno" })));
    let p1 = id(&call(&a, "task.create", json!({ "name": "Pick tiles", "parent": p, "tags": [tag], "note": "grey" })));
    let live = id(&call(&a, "project.create", json!({ "name": "Life" })));
    let done_old = id(&call(&a, "task.create", json!({ "name": "Renew license", "parent": live })));
    let done_new = id(&call(&a, "task.create", json!({ "name": "Buy milk", "parent": live })));
    let open = id(&call(&a, "task.create", json!({ "name": "Call plumber", "parent": live })));
    for t in [&p1, &done_old, &done_new] {
        call(&a, "task.complete", json!({ "id": t }));
    }
    call(&a, "task.complete", json!({ "id": p }));
    a.conn.execute("UPDATE task SET completed=?1 WHERE id IN (?2, ?3, ?4)", rusqlite::params![old, p, p1, done_old]).unwrap();
    let cutoff = util::now_ms() - 365 * day;
    let pv = call(&a, "archive.preview", json!({ "before": cutoff }));
    assert_eq!((pv["roots"].as_i64(), pv["items"].as_i64(), pv["projects"].as_i64()), (Some(2), Some(3), Some(1)), "{pv}");
    let r = call(&a, "archive.run", json!({ "before": cutoff }));
    assert_eq!(r["items"], 3);
    assert!(a.call("task", &json!({ "id": p1 })).is_err());
    for t in [&done_new, &open, &live] {
        assert!(a.call("task", &json!({ "id": t })).is_ok());
    }
    // Archived, not "recently deleted".
    assert!(call(&a, "history.deleted", json!({}))["items"].as_array().unwrap().is_empty());
    let l = call(&a, "archive.list", json!({ "q": "tiles" }));
    assert_eq!(l["items"][0]["id"], p);
    assert_eq!(l["items"][0]["item"]["children"][0]["tags"][0]["name"], "Errands");

    // The archive and the deletions reach the other device.
    sync_now(&a, &dav);
    sync_now(&b, &dav);
    assert!(b.call("task", &json!({ "id": p1 })).is_err());
    assert_eq!(call(&b, "archive.list", json!({}))["total"], 2);

    // Restoring on B brings the tree back with its ids and tags, everywhere.
    call(&b, "archive.restore", json!({ "id": p }));
    let d = call(&b, "task", json!({ "id": p1 }));
    assert_eq!((d["name"].as_str(), d["note"].as_str(), d["parent"].as_str()), (Some("Pick tiles"), Some("grey"), Some(p.as_str())));
    assert_eq!(d["tags"][0]["name"], "Errands");
    assert_eq!(call(&b, "archive.list", json!({}))["total"], 1);
    sync_now(&b, &dav);
    sync_now(&a, &dav);
    assert_eq!(call(&a, "task", json!({ "id": p1 }))["name"], "Pick tiles");
    assert_eq!(call(&a, "archive.list", json!({}))["total"], 1);
}

#[test]
fn quick_entry_parses_one_line() {
    let s = store();
    let fam = id(&call(&s, "tag.create", json!({ "name": "Family" })));
    call(&s, "tag.create", json!({ "name": "Waiting For" }));
    let life = id(&call(&s, "project.create", json!({ "name": "Life Admin" })));
    let now = util::now_ms();
    let q = |t: &str| call(&s, "quick.parse", json!({ "text": t, "now": now, "dueHour": 17 }));

    let r = q("Call mom tomorrow 5pm #Family @Life Admin !! ~15m // ask about the trip");
    assert_eq!(r["name"], "Call mom");
    assert_eq!(r["note"], "ask about the trip");
    assert_eq!(r["flagged"], true);
    assert_eq!(r["est"], 15);
    assert_eq!(r["tags"], json!([{ "id": fam, "name": "Family", "new": false }]));
    assert_eq!(r["project"]["id"], life);
    let tomorrow5 = dates::parse("tomorrow 5pm", now, (17, 0)).unwrap();
    assert_eq!(r["due"], tomorrow5);
    let kinds: Vec<&str> = r["spans"].as_array().unwrap().iter().map(|x| x["kind"].as_str().unwrap()).collect();
    assert_eq!(kinds, ["due", "tag", "project", "flag", "est", "note"]);
    // Spans are UTF-16 offsets into the text.
    assert_eq!(r["spans"][0]["s"], 9);
    assert_eq!(r["spans"][0]["e"], 21);

    // Multi-word tags, new tags, keywords for the other dates.
    let r = q("Chase invoice #Waiting For #urgent defer mon plan wed by fri");
    assert_eq!(r["name"], "Chase invoice");
    assert_eq!(r["tags"][0]["name"], "Waiting For");
    assert_eq!(r["tags"][1], json!({ "id": null, "name": "urgent", "new": true }));
    assert_eq!(r["defer"], dates::parse("mon", now, (0, 0)).unwrap());
    assert_eq!(r["planned"], dates::parse("wed", now, (9, 0)).unwrap());
    assert_eq!(r["due"], dates::parse("fri", now, (17, 0)).unwrap());

    // Names and common words aren't dates unless asked.
    let r = q("Call Tom about May sun cream");
    assert_eq!(r["name"], "Call Tom about May sun cream");
    assert!(r["due"].is_null());
    let r = q("Lunch with Sam on sat at noon");
    assert_eq!(r["name"], "Lunch with Sam");
    assert!(r["due"].is_number());
    let r = q("Print 3d model in 2 days");
    assert_eq!(r["name"], "Print 3d model");
    assert_eq!(r["due"], dates::parse("in 2 days", now, (17, 0)).unwrap());
    // Estimate ranges: the likely estimate is the middle.
    let r = q("Write spec ~2-6h");
    assert_eq!((r["name"].as_str(), r["est"].as_i64(), r["lo"].as_i64(), r["hi"].as_i64()), (Some("Write spec"), Some(240), Some(120), Some(360)));
    let r = q("Tidy ~30m-2h");
    assert_eq!((r["est"].as_i64(), r["lo"].as_i64(), r["hi"].as_i64()), (Some(75), Some(30), Some(120)));
    assert!(q("Tidy ~15m")["lo"].is_null());
    // An unknown @project stays in the name.
    assert_eq!(q("Email @nobody")["name"], "Email @nobody");
}

#[test]
fn day_planner_fits_work_around_meetings() {
    let s = store();
    let now = util::now_ms();
    let day = query::day_start(now) + 36 * 3_600_000; // some time tomorrow
    let day = query::day_start(day);
    let h = |hh: i64, mm: i64| dates::parse(&format!("{:02}:{:02}", hh, mm), day, (0, 0)).unwrap();
    s.conn.execute("INSERT INTO calendar(id,name,color,src,imported) VALUES(1,'Work','#f00','file',0)", []).unwrap();
    for (st, en, t) in [(h(9, 0), h(10, 0), "Standup"), (h(10, 30), h(12, 0), "Design review")] {
        s.conn.execute("INSERT INTO cal_event VALUES(1,?1,?2,?3,0,?4,'','')", rusqlite::params![t, st, en, t]).unwrap();
    }
    s.conn.execute("INSERT INTO cal_event VALUES(1,'hol',?1,?2,1,'Holiday','','')", rusqlite::params![day, day + 86_400_000]).unwrap();
    let due = |name: &str, est: Option<i64>, due: i64| {
        let id = id(&call(&s, "task.create", json!({ "name": name, "due": due })));
        if let Some(e) = est {
            call(&s, "task.update", json!({ "id": id, "patch": { "est": e } }));
        }
        id
    };
    let short = due("Short", Some(20), h(17, 0));
    let long = due("Long", Some(90), h(17, 0));
    let default = due("No estimate", None, h(17, 0));
    let pinned = id(&call(&s, "task.create", json!({ "name": "Pinned", "planned": h(15, 0), "due": h(17, 0) })));
    let huge = due("Huge", Some(600), h(17, 0));
    let p = call(&s, "plan.day", json!({ "day": day, "start": 540, "end": 1080, "now": now }));
    let at = |id: &str| p["blocks"].as_array().unwrap().iter().find(|b| b["item"]["id"] == id).map(|b| (b["s"].as_i64().unwrap(), b["e"].as_i64().unwrap()));
    // The 20-minute item fits the half hour between meetings; others go after lunch-time meetings.
    assert_eq!(at(&short), Some((h(10, 0), h(10, 20))), "{p}");
    assert_eq!(at(&long), Some((h(12, 0), h(13, 30))));
    assert_eq!(at(&default), Some((h(13, 30), h(14, 0))));
    assert_eq!(at(&pinned), Some((h(15, 0), h(15, 30))));
    assert!(p["blocks"].as_array().unwrap().iter().find(|b| b["item"]["id"] == pinned).unwrap()["fixed"] == true);
    assert_eq!(p["unscheduled"][0]["id"], huge);
    let t = &p["totals"];
    assert_eq!(t["meetings"], 150);
    assert_eq!(t["free"], 540 - 150);
    assert_eq!(t["work"], 20 + 90 + 30 + 30 + 600);
    assert_eq!(t["over"], true);
    assert_eq!(p["events"].as_array().unwrap().len(), 3);
}

#[test]
fn history_create_with_tags_is_one_version_and_flags_show() {
    let s = store();
    let g = id(&call(&s, "tag.create", json!({ "name": "Phone" })));
    let t = id(&call(&s, "task.create", json!({ "name": "Call", "tags": [g] })));
    std::thread::sleep(std::time::Duration::from_millis(3));
    call(&s, "task.update", json!({ "id": t, "patch": { "name": "Call Sam" } }));
    std::thread::sleep(std::time::Duration::from_millis(3));
    call(&s, "task.update", json!({ "id": t, "patch": { "flagged": true } }));
    let h = call(&s, "history", json!({ "id": t }));
    let v = h["versions"].as_array().unwrap();
    assert_eq!(v.len(), 3, "{h}");
    assert_eq!(v[0]["changes"][0]["field"], "flagged", "{h}");
    assert_eq!(v[2]["snap"]["tags_label"], json!(["Phone"]));
}

/// Dry run of compaction against a copy of a real server folder:
/// FOCUS_DRYRUN_DIR=<dir containing OmniFocus.ofocus> FOCUS_DRYRUN_PASS=<passphrase> cargo test dryrun -- --ignored --nocapture
#[test]
#[ignore]
fn dryrun_compaction_on_a_copy() {
    let root = std::env::var("FOCUS_DRYRUN_DIR").unwrap();
    let pass = std::env::var("FOCUS_DRYRUN_PASS").unwrap_or_default();
    let dav = MemDav::default();
    for entry in std::fs::read_dir(format!("{root}/OmniFocus.ofocus")).unwrap() {
        let p = entry.unwrap().path();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        dav.files.borrow_mut().insert(format!("OmniFocus.ofocus/{name}"), std::fs::read(&p).unwrap());
    }
    let opts = |compact| sync::SyncOpts { dir: "OmniFocus.ofocus", client_name: "dryrun", passphrase: &pass, encrypt_new: true, compact };
    let a = store();
    let r = block_on(sync::sync(&a, &dav, opts(false))).unwrap();
    println!("first sync: applied {} compaction {}", r["applied"], r["compaction"]);
    let count = |s: &Store| s.conn.query_row("SELECT count(*), group_concat(name || '|' || COALESCE(due,'') || '|' || COALESCE(completed,''), char(10)) FROM (SELECT * FROM task ORDER BY id)", [], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1).unwrap_or_default()))).unwrap();
    let before = count(&a);
    let files: Vec<String> = dav.files.borrow().keys().filter(|k| k.ends_with(".zip") || k.ends_with(".client")).cloned().collect();
    println!("after: {} files, {} tasks", files.len(), before.0);
    // A brand-new device reading only the result must see exactly the same items.
    let b = store();
    block_on(sync::sync(&b, &dav, opts(false))).unwrap();
    let after = count(&b);
    assert_eq!(before, after);
    println!("fresh device: {} tasks, identical", after.0);
}

fn at_local(day: chrono::NaiveDate, h: u32, m: u32) -> i64 {
    use chrono::TimeZone;
    chrono::Local.from_local_datetime(&day.and_hms_opt(h, m, 0).unwrap()).earliest().unwrap().timestamp_millis()
}

#[test]
fn timeline_schedules_one_person_around_meetings_and_forecasts() {
    let s = store();
    for (k, v) in [("plan.start", json!(9)), ("plan.end", json!(17)), ("plan.days", json!("1234567"))] {
        call(&s, "settings.set", json!({ "k": k, "v": v }));
    }
    let d1 = chrono::Local::now().date_naive() + chrono::Duration::days(1);
    let d2 = d1 + chrono::Duration::days(1);
    let now = at_local(d1, 0, 0);
    s.conn.execute("INSERT INTO calendar(id,name,color,src,imported) VALUES(1,'Work','blue','file',0)", []).unwrap();
    s.conn.execute("INSERT INTO cal_event VALUES(1,'lunch',?1,?2,0,'Lunch','','')", rusqlite::params![at_local(d1, 12, 0), at_local(d1, 13, 0)]).unwrap();

    let p = id(&call(&s, "project.create", json!({ "name": "Launch", "seq": true })));
    let mk = |name: &str, parent: &str, est: i64| {
        let t = id(&call(&s, "task.create", json!({ "name": name, "parent": parent })));
        call(&s, "task.update", json!({ "id": t, "patch": { "est": est } }));
        t
    };
    let a = mk("Draft", &p, 240);
    let b = mk("Review", &p, 300);
    let c = mk("Ship", &p, 60);
    let q = id(&call(&s, "project.create", json!({ "name": "Errands" })));
    let d = mk("Pay rent", &q, 60);
    call(&s, "task.update", json!({ "id": d, "patch": { "due": at_local(d1, 12, 0) } }));
    let e2 = mk("Order parts", &q, 30);

    let t = call(&s, "timeline", json!({ "project": p, "now": now, "samples": 400 }));
    let span = |id: &str| {
        let r = t["rows"].as_array().unwrap().iter().find(|r| r["id"] == id).unwrap().clone();
        (r["start"].as_i64().unwrap(), r["finish"].as_i64().unwrap())
    };
    // The due item goes first; then the sequential chain, around lunch and across the night.
    assert_eq!(span(&a), (at_local(d1, 10, 0), at_local(d1, 15, 0)), "{t}");
    assert_eq!(span(&b), (at_local(d1, 15, 0), at_local(d2, 12, 0)));
    assert_eq!(span(&c), (at_local(d2, 12, 0), at_local(d2, 13, 0)));
    assert_eq!(t["edges"].as_array().unwrap().iter().filter(|x| x["kind"] == "seq").count(), 2);
    let pr = &t["project"];
    assert!(pr["p50"].as_i64().unwrap() <= pr["p85"].as_i64().unwrap() && pr["p85"].as_i64() <= pr["p95"].as_i64());
    assert!(pr["onTime"].is_null(), "no due dates, no odds");
    let o = call(&s, "timeline", json!({ "now": now, "samples": 400 }));
    let errands = o["projects"].as_array().unwrap().iter().find(|x| x["id"] == q).unwrap();
    assert_eq!(errands["onTime"], 1.0, "even at twice the estimate, rent is paid by noon");

    // A wide range makes that action the biggest risk.
    call(&s, "planning.set", json!({ "id": b, "lo": 120, "hi": 2400 }));
    let t = call(&s, "timeline", json!({ "project": p, "now": now, "samples": 400 }));
    assert_eq!(t["drivers"][0]["id"], b, "{}", t["drivers"]);
    // A tight deadline gives odds between 0 and 1.
    call(&s, "task.update", json!({ "id": c, "patch": { "due": at_local(d2, 15, 0) } }));
    let odds = call(&s, "timeline.odds", json!({ "now": now }));
    let ot = odds[&p]["onTime"].as_f64().unwrap();
    assert!(ot > 0.05 && ot < 0.95, "{odds}");

    // "Waits on" across projects: blocked until the other item is done, and scheduled after it.
    call(&s, "planning.set", json!({ "id": e2, "after": [a] }));
    let row = call(&s, "task", json!({ "id": e2 }));
    let blocked: bool = s.conn.query_row("SELECT d_blocked FROM task WHERE id=?1", [&e2], |r| r.get(0)).unwrap();
    assert!(blocked, "{row}");
    let tq = call(&s, "timeline", json!({ "project": q, "now": now, "samples": 50 }));
    let e2row = tq["rows"].as_array().unwrap().iter().find(|r| r["id"] == e2).unwrap().clone();
    assert!(e2row["start"].as_i64().unwrap() >= at_local(d1, 15, 0), "{e2row}");
    assert_eq!(e2row["waitsOn"][0]["name"], "Draft");
    assert!(s.call("planning.set", &json!({ "id": a, "after": [e2] })).unwrap_err().contains("would wait on this item"));
    assert!(s.call("planning.set", &json!({ "id": a, "after": [p] })).is_err(), "not on its own project");
    call(&s, "task.complete", json!({ "id": a }));
    let blocked: bool = s.conn.query_row("SELECT d_blocked FROM task WHERE id=?1", [&e2], |r| r.get(0)).unwrap();
    assert!(!blocked, "finishing what it waits on unblocks it");
    let pl = call(&s, "planning", json!({ "id": a }));
    assert_eq!(pl["waiting"][0]["name"], "Order parts");
}

#[test]
fn timed_work_calibrates_estimates_and_planning_syncs() {
    let dav = MemDav::default();
    let a = store();
    for i in 0..6 {
        let t = id(&call(&a, "task.create", json!({ "name": format!("t{i}") })));
        call(&a, "task.update", json!({ "id": t, "patch": { "est": 10 } }));
        call(&a, "planning.addTime", json!({ "id": t, "ms": 20 * 60_000 }));
        call(&a, "task.complete", json!({ "id": t }));
    }
    let o = call(&a, "timeline", json!({}));
    assert_eq!(o["meta"]["factor"], 2.0);
    assert_eq!(o["meta"]["timed"], 6);
    // Ranges, links and time travel to other devices.
    let x = id(&call(&a, "task.create", json!({ "name": "x" })));
    let y = id(&call(&a, "task.create", json!({ "name": "y" })));
    call(&a, "planning.set", json!({ "id": y, "lo": 30, "hi": 90, "after": [x] }));
    sync_now(&a, &dav);
    let b = store();
    sync_now(&b, &dav);
    let pl = call(&b, "planning", json!({ "id": y }));
    assert_eq!((pl["lo"].as_i64(), pl["hi"].as_i64()), (Some(30), Some(90)));
    assert_eq!(pl["after"][0]["id"], x);
    let blocked: bool = b.conn.query_row("SELECT d_blocked FROM task WHERE id=?1", [&y], |r| r.get(0)).unwrap();
    assert!(blocked, "links block on the other device too");
    assert!(a.call("planning.set", &json!({ "id": y, "lo": 100, "hi": 50 })).is_err());
}

#[test]
fn forecast_in_slices_matches_forecast_at_once() {
    let s = store();
    let now = util::now_ms();
    let day = 86_400_000;
    for p in 0..4 {
        let pid = id(&call(&s, "project.create", json!({ "name": format!("P{p}"), "seq": p % 2 == 0 })));
        for t in 0..25 {
            let tid = id(&call(&s, "task.create", json!({ "name": format!("T{p}.{t}"), "parent": pid })));
            let mut patch = json!({ "est": 15 + (t * 37 + p * 11) % 180 });
            if t % 5 == 0 {
                patch["due"] = json!(now + (1 + (t + p) % 9) * day);
            }
            call(&s, "task.update", json!({ "id": tid, "patch": patch }));
        }
    }
    // Slicing doesn't change the numbers: the RNG and the tallies carry over.
    let whole = sim::compute(&s.conn, now, 300).unwrap();
    let mut job = sim::Job::start(&s.conn, now, 300).unwrap();
    while !job.is_done() {
        job.step(7);
    }
    let sliced = job.finish();
    assert_eq!(sim::odds(&sliced), sim::odds(&whole));
    assert_eq!(sim::overview(&sliced), sim::overview(&whole));

    // Through the op: {pending: true} until done, then the same figures as asking all at once.
    let mut slices = 0;
    let odds = loop {
        let r = call(&s, "timeline.odds", json!({ "now": now, "budget": 1 }));
        slices += 1;
        if r.get("pending").is_none() {
            break r;
        }
        assert!(slices < 10_000);
    };
    assert_eq!(odds, call(&s, "timeline.odds", json!({ "now": now })), "after {slices} slices");
    // Data changed midway: the half-done forecast is dropped, not mixed with the new data.
    call(&s, "timeline.odds", json!({ "now": now + 300_000, "budget": 1 }));
    call(&s, "task.create", json!({ "name": "new", "due": now + day }));
    let fresh = loop {
        let r = call(&s, "timeline.odds", json!({ "now": now + 300_000, "budget": 1 }));
        if r.get("pending").is_none() {
            break r;
        }
    };
    let at_once = sim::odds(&sim::compute(&s.conn, now + 300_000, 1000).unwrap());
    assert_eq!(fresh, at_once);
}

#[test]
#[ignore]
fn perf_timeline_1500_actions() {
    let s = store();
    for p in 0..60 {
        let pid = id(&call(&s, "project.create", json!({ "name": format!("P{p}"), "seq": p % 2 == 0 })));
        for i in 0..25 {
            let t = id(&call(&s, "task.create", json!({ "name": format!("t{i}"), "parent": pid })));
            call(&s, "task.update", json!({ "id": t, "patch": { "est": 15 + (i * 7) % 120, "due": if i == 24 { json!(util::now_ms() + (p as i64 + 3) * 86_400_000 * 3) } else { Value::Null } } }));
        }
    }
    for samples in [300, 1000] {
        let t0 = std::time::Instant::now();
        let r = call(&s, "timeline", json!({ "samples": samples }));
        println!("{samples} samples, {} actions: {:?}", r["meta"]["actions"], t0.elapsed());
    }
}

#[test]
fn filtered_search_parses_and_runs_like_a_perspective() {
    let s = store();
    let phone = id(&call(&s, "tag.create", json!({ "name": "Phone" })));
    let work = id(&call(&s, "project.create", json!({ "name": "Work Stuff" })));
    let now = util::now_ms();
    let d = |n: i64| query::day_start(now) + n * 86_400_000 + 12 * 3_600_000;
    let mk = |name: &str, extra: Value| {
        let mut a = json!({ "name": name });
        a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        id(&call(&s, "task.create", a))
    };
    let a = mk("Call plumber", json!({ "tags": [phone], "due": d(0) }));
    let b = mk("Call bank", json!({ "tags": [phone], "due": d(0), "flagged": true }));
    let c = mk("Write report", json!({ "parent": work, "due": d(40), "est": 90 }));
    let e2 = mk("Quick email", json!({ "parent": work, "est": 10 }));
    let ids = |q: &str| -> Vec<String> {
        let p = call(&s, "search.parse", json!({ "text": q }));
        let r = call(&s, "list", json!({ "view": "preview", "spec": p["spec"] }));
        let mut v: Vec<String> = r["groups"].as_array().unwrap().iter().flat_map(|g| g["rows"].as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap().to_string())).collect();
        v.sort();
        v
    };
    let sorted = |mut v: Vec<&String>| { v.sort(); v.into_iter().cloned().collect::<Vec<_>>() };

    let p = call(&s, "search.parse", json!({ "text": "due today #Phone not flagged call" }));
    let labels: Vec<&str> = p["chips"].as_array().unwrap().iter().map(|c| c["label"].as_str().unwrap()).collect();
    assert_eq!(labels, ["Due today", "Phone", "Not flagged", "“call”"], "{p}");
    assert_eq!(ids("due today #Phone not flagged call"), [a.clone()]);
    assert_eq!(ids("#phone !"), [b.clone()]);
    assert_eq!(ids("@Work Stuff <30m"), [e2.clone()]);
    assert_eq!(ids("over 1h"), [c.clone()]);
    assert_eq!(ids("no due"), [e2.clone()]);
    assert_eq!(ids("-#Phone"), sorted(vec![&c, &e2]));
    assert_eq!(ids("due this month"), sorted(vec![&a, &b]));
    assert_eq!(ids("due within 7 days"), sorted(vec![&a, &b]));
    // Completed-date searches look at completed items.
    call(&s, "task.complete", json!({ "id": a }));
    assert_eq!(ids("completed today"), [a.clone()]);
    assert!(!ids("call").contains(&a), "plain searches show remaining items");
    // Unknown names are reported, not silently searched.
    let p = call(&s, "search.parse", json!({ "text": "#Nope" }));
    assert_eq!(p["chips"][0]["kind"], "bad");
    // Plain text has no filters.
    assert_eq!(call(&s, "search.parse", json!({ "text": "call bank" }))["filters"], 0);
    // A saved perspective keeps relative dates relative.
    let spec = call(&s, "search.parse", json!({ "text": "due this week" }))["spec"].clone();
    assert!(spec.to_string().contains("thisweek"));
    call(&s, "perspective.save", json!({ "name": "This week", "spec": spec }));
}

#[test]
fn review_insights_find_stalled_stuck_pushed_and_trends() {
    let s = store();
    let now = util::now_ms();
    let day = 86_400_000i64;
    let old = id(&call(&s, "project.create", json!({ "name": "Old project" })));
    let t_old = id(&call(&s, "task.create", json!({ "name": "Dusty", "parent": old })));
    s.conn.execute("UPDATE task SET modified=?1 WHERE id IN (?2, ?3)", rusqlite::params![now - 90 * day, old, t_old]).unwrap();
    let fresh = id(&call(&s, "project.create", json!({ "name": "Fresh" })));
    call(&s, "task.create", json!({ "name": "Today's thing", "parent": fresh }));
    let waiting = id(&call(&s, "project.create", json!({ "name": "Later" })));
    call(&s, "task.create", json!({ "name": "Not yet", "parent": waiting, "defer": now + 10 * day }));
    let empty = id(&call(&s, "project.create", json!({ "name": "All done" })));
    // Pushed three times.
    let p = id(&call(&s, "task.create", json!({ "name": "Renew passport", "due": now + day })));
    for k in 2..5 {
        std::thread::sleep(std::time::Duration::from_millis(3));
        call(&s, "task.update", json!({ "id": p, "patch": { "due": now + k * day } }));
    }
    let done = id(&call(&s, "task.create", json!({ "name": "Finished" })));
    call(&s, "task.complete", json!({ "id": done }));

    let r = call(&s, "review.insights", json!({}));
    assert_eq!(r["stalled"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect::<Vec<_>>(), [old.as_str()], "{r}");
    let stuck: Vec<&str> = r["stuck"].as_array().unwrap().iter().map(|x| x["id"].as_str().unwrap()).collect();
    assert!(stuck.contains(&waiting.as_str()) && stuck.contains(&empty.as_str()) && !stuck.contains(&fresh.as_str()), "{r}");
    assert_eq!(r["pushed"][0]["id"], p);
    assert_eq!(r["pushed"][0]["times"], 3);
    assert_eq!(r["stale"][0]["id"], t_old);
    assert_eq!(r["inbox"]["count"], 1);
    assert_eq!(r["weeks"].as_array().unwrap().len(), 8);
    assert_eq!(r["weeks"][7]["count"], 1);
}

fn itin_ics(events: &[(&str, &str, &str, &str, &str)]) -> String {
    // (uid, summary, start JST yyyymmddThhmmss, end, description)
    let mut s = String::from("BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//t//EN\r\nX-WR-CALNAME:Trip\r\nBEGIN:VTIMEZONE\r\nTZID:Asia/Tokyo\r\nBEGIN:STANDARD\r\nDTSTART:19700101T000000\r\nTZOFFSETFROM:+0900\r\nTZOFFSETTO:+0900\r\nTZNAME:JST\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n");
    for (uid, name, a, b, d) in events {
        s += &format!("BEGIN:VEVENT\r\nUID:{uid}\r\nSUMMARY:{name}\r\nDTSTART;TZID=Asia/Tokyo:{a}\r\nDTEND;TZID=Asia/Tokyo:{b}\r\nLOCATION:Tokyo\r\nDESCRIPTION:{d}\r\nEND:VEVENT\r\n");
    }
    s + "END:VCALENDAR\r\n"
}

fn itin_names(s: &Store, pid: &str) -> Vec<String> {
    names(&call(
        s,
        "list",
        json!({ "view": "project", "id": pid, "show": "all" }),
    ))
}

#[test]
fn itinerary_imports_and_updates_without_losing_edits() {
    let s = store();
    let v1 = itin_ics(&[
        (
            "a",
            "Flight",
            "20270310T090000",
            "20270310T120000",
            "Seat 1A",
        ),
        (
            "b",
            "Hotel check-in",
            "20270310T150000",
            "20270310T153000",
            "",
        ),
        ("c", "Museum", "20270311T100000", "20270311T120000", ""),
        ("d", "Temple", "20270311T140000", "20270311T150000", ""),
        (
            "e",
            "Market",
            "20270312T090000",
            "20270312T100000",
            "cash only",
        ),
        ("g", "Train", "20270312T130000", "20270312T150000", ""),
    ]);
    let p = call(&s, "itinerary.preview", json!({ "text": v1 }));
    assert_eq!(
        (
            p["calendar"].as_str(),
            p["tz"].as_str(),
            p["add"].as_array().unwrap().len()
        ),
        (Some("Trip"), Some("Asia/Tokyo"), 6),
        "{p}"
    );
    assert!(p["project"].is_null());
    let r = call(
        &s,
        "itinerary.apply",
        json!({ "text": v1, "tz": p["tz"], "calendar": true }),
    );
    let pid = r["project"].as_str().unwrap().to_string();
    assert_eq!(r["added"], 6);
    assert_eq!(r["calendar"], "Trip");
    assert_eq!(
        itin_names(&s, &pid),
        [
            "Flight",
            "Hotel check-in",
            "Museum",
            "Temple",
            "Market",
            "Train"
        ]
    );
    let ids: std::collections::HashMap<String, String> = rows(&call(
        &s,
        "list",
        json!({ "view": "project", "id": pid, "show": "all" }),
    ))
    .iter()
    .map(|r| {
        (
            r["n"].as_str().unwrap().to_string(),
            r["id"].as_str().unwrap().to_string(),
        )
    })
    .collect();
    let flight = call(&s, "task", json!({ "id": ids["Flight"] }));
    assert_eq!(flight["due"], 1_804_636_800_000i64, "09:00 JST = 00:00 UTC"); // 2027-03-10T00:00Z
    assert_eq!(
        (flight["est"].as_i64(), flight["note"].as_str()),
        (Some(180), Some("Tokyo\n\nSeat 1A"))
    );
    assert_eq!(flight["tz"], "Asia/Tokyo");
    // Nothing to do when the same file comes again.
    let p = call(&s, "itinerary.preview", json!({ "text": v1 }));
    assert_eq!(
        (
            p["unchanged"].as_i64(),
            p["add"].as_array().unwrap().len(),
            p["project"]["id"].as_str()
        ),
        (Some(6), 0, Some(pid.as_str()))
    );

    // Your changes: a note on the flight, the hotel done, the museum deleted, the market edited,
    // and an action of your own between the flight and the hotel.
    call(
        &s,
        "task.update",
        json!({ "id": ids["Flight"], "patch": { "note": "my note" } }),
    );
    call(&s, "task.complete", json!({ "id": ids["Hotel check-in"] }));
    call(&s, "task.delete", json!({ "ids": [ids["Museum"]] }));
    call(
        &s,
        "task.update",
        json!({ "id": ids["Market"], "patch": { "name": "Market (bring cash)" } }),
    );
    call(
        &s,
        "task.create",
        json!({ "name": "Snacks", "parent": pid, "after": ids["Flight"] }),
    );

    // The new file: flight later, hotel later, museum changed, temple gone, market gone,
    // train renamed and moved before the market's slot, a new dinner.
    let v2 = itin_ics(&[
        (
            "a",
            "Flight",
            "20270310T100000",
            "20270310T130000",
            "Seat 1A",
        ),
        (
            "b",
            "Hotel check-in",
            "20270310T160000",
            "20270310T163000",
            "",
        ),
        ("c", "Museum", "20270311T110000", "20270311T130000", ""),
        ("x", "Dinner", "20270311T190000", "20270311T210000", ""),
        (
            "g",
            "Shinkansen",
            "20270312T080000",
            "20270312T100000",
            "car 7",
        ),
    ]);
    let p = call(&s, "itinerary.preview", json!({ "text": v2 }));
    let n = |k: &str| {
        p[k].as_array()
            .unwrap()
            .iter()
            .map(|x| x["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(n("add"), ["Dinner"], "{p}");
    assert_eq!(n("update"), ["Flight", "Shinkansen"]);
    assert_eq!(
        p["update"][0]["fields"],
        json!(["due"]),
        "flight: due changes, your note stays"
    );
    assert_eq!(n("remove"), ["Temple"]);
    let skipped = n("skipped");
    assert!(
        skipped.contains(&"Hotel check-in".to_string())
            && skipped.contains(&"Market (bring cash)".to_string()),
        "{p}"
    );
    assert!(
        !skipped.contains(&"Museum".to_string()),
        "you deleted it: not re-added, not nagged"
    );
    let r = call(&s, "itinerary.apply", json!({ "text": v2 }));
    assert_eq!(
        (
            r["added"].as_i64(),
            r["updated"].as_i64(),
            r["removed"].as_i64()
        ),
        (Some(1), Some(2), Some(1)),
        "{r}"
    );
    assert_eq!(
        itin_names(&s, &pid),
        ["Flight", "Snacks", "Hotel check-in", "Market (bring cash)", "Dinner", "Shinkansen"]
    );
    let f = call(&s, "task", json!({ "id": ids["Flight"] }));
    assert_eq!(
        (f["due"].as_i64(), f["note"].as_str()),
        (Some(1_804_640_400_000), Some("my note"))
    );
    let t = call(&s, "task", json!({ "id": ids["Train"] }));
    assert_eq!(
        (t["name"].as_str(), t["note"].as_str()),
        (Some("Shinkansen"), Some("Tokyo\n\ncar 7"))
    );

    // Undo puts back the actions and the links.
    call(&s, "undo", json!({}));
    assert!(itin_names(&s, &pid).contains(&"Temple".to_string()));
    let p = call(&s, "itinerary.preview", json!({ "text": v2 }));
    assert_eq!(n("add"), ["Dinner"]);
    assert_eq!(p["add"].as_array().unwrap().len(), 1, "{p}");

    // A second device gets the links through sync and sees the same plan.
    let dav = MemDav::default();
    sync_now(&s, &dav);
    let s2 = store();
    sync_now(&s2, &dav);
    let p2 = call(&s2, "itinerary.preview", json!({ "text": v2 }));
    assert_eq!(p2["project"]["id"], pid);
    assert_eq!(
        (
            p2["add"].as_array().unwrap().len(),
            p2["remove"].as_array().unwrap().len(),
            p2["update"].as_array().unwrap().len()
        ),
        (1, 1, 2),
        "{p2}"
    );
    call(&s2, "itinerary.apply", json!({ "text": v2 }));
    sync_now(&s2, &dav);
    sync_now(&s, &dav);
    assert_eq!(
        itin_names(&s, &pid),
        ["Flight", "Snacks", "Hotel check-in", "Market (bring cash)", "Dinner", "Shinkansen"]
    );
    let p = call(&s, "itinerary.preview", json!({ "text": v2 }));
    assert_eq!(
        (
            p["add"].as_array().unwrap().len(),
            p["remove"].as_array().unwrap().len(),
            p["update"].as_array().unwrap().len()
        ),
        (0, 0, 0),
        "{p}"
    );
}

#[test]
fn itinerary_adopts_an_existing_project_by_its_actions() {
    let s = store();
    let pid = id(&call(&s, "project.create", json!({ "name": "Japan" })));
    let v = itin_ics(&[
        ("a", "Flight", "20270310T090000", "20270310T120000", ""),
        ("b", "Hotel", "20270310T150000", "20270310T153000", ""),
        ("c", "Museum", "20270311T100000", "20270311T120000", ""),
    ]);
    for (n, due, est) in [
        ("Flight", 1_804_636_800_000i64, 180),
        ("Hotel", 1_804_658_400_000, 30),
        ("Museum", 1_804_726_800_000, 60),
    ] {
        call(
            &s,
            "task.create",
            json!({ "name": n, "parent": pid, "due": due, "est": est, "note": "Tokyo" }),
        );
    }
    let p = call(&s, "itinerary.preview", json!({ "text": v }));
    assert_eq!(p["project"]["id"], pid, "{p}");
    assert_eq!(
        (p["unchanged"].as_i64(), p["add"].as_array().unwrap().len()),
        (Some(3), 0)
    );
    // The museum's estimate differs (120 in the file): yours is kept and reported.
    assert_eq!(p["skipped"].as_array().unwrap().len(), 1, "{p}");
    call(&s, "itinerary.apply", json!({ "text": v, "project": pid }));
    assert_eq!(
        call(&s, "itinerary.preview", json!({ "text": v }))["project"]["linked"],
        true
    );
}

#[test]
fn itinerary_follows_a_rename_that_changed_the_uid() {
    let s = store();
    let v1 = itin_ics(&[("old-1", "Book tickets", "20270310T090000", "20270310T093000", ""), ("k", "Keep", "20270311T090000", "20270311T100000", "")]);
    let pid = call(&s, "itinerary.apply", json!({ "text": v1 }))["project"].as_str().unwrap().to_string();
    let ids = rows(&call(&s, "list", json!({ "view": "project", "id": pid })));
    call(&s, "task.update", json!({ "id": ids[0]["id"], "patch": { "note": "mine" } }));
    let v2 = itin_ics(&[("new-1", "Bookings status", "20270310T090000", "20270310T093000", ""), ("k", "Keep", "20270311T090000", "20270311T100000", "")]);
    let p = call(&s, "itinerary.preview", json!({ "text": v2 }));
    assert_eq!((p["add"].as_array().unwrap().len(), p["remove"].as_array().unwrap().len(), p["update"][0]["fields"].clone()), (0, 0, json!(["name"])), "{p}");
    call(&s, "itinerary.apply", json!({ "text": v2 }));
    let t = call(&s, "task", json!({ "id": ids[0]["id"] }));
    assert_eq!((t["name"].as_str(), t["note"].as_str()), (Some("Bookings status"), Some("mine")));
    assert_eq!(call(&s, "itinerary.preview", json!({ "text": v2 }))["unchanged"], 2);
}
