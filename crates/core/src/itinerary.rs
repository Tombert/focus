//! Itineraries: a calendar file as a project of actions that updates itself.
//!
//! Each event becomes an action: due at its start, estimate = its length, note = location +
//! description. The action remembers which event it came from (by UID) and what the file
//! said last time (`itin_link`). Importing a newer version of the same file then:
//!
//! - changes fields that still match what the file said last time, and leaves fields you
//!   edited alone (reported as skipped);
//! - adds new events, and removes actions whose events are gone, unless you edited or
//!   completed them (left in place, reported);
//! - doesn't bring back actions you deleted;
//! - keeps the file's order among its actions, leaving your own actions where they are.
//!
//! The first import into an existing project adopts actions by name. The project remembers
//! its calendar (by name), so the next import of that file finds it. Links sync through
//! `Focus Settings/itinerary.json` (newest change per item wins), so any device can update.

use crate::calsync::open;
use crate::ics;
use crate::ofocus::crypt::DocKey;
use crate::ops::{self, e, s, Effect, R};
use crate::sync::Dav;
use crate::util::{now_ms, RANK_STEP};
use crate::Store;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};

const FILE: &str = "itinerary.json";
const DAY: i64 = 86_400_000;
const WIN_BACK: i64 = 365 * DAY;
const WIN_AHEAD: i64 = 730 * DAY;
const ORPHAN_TTL: i64 = 90 * DAY;
const FIELDS: [&str; 4] = ["name", "due", "est", "note"];

#[derive(Clone, Debug, PartialEq)]
struct Item {
    key: String,
    name: String,
    due: Option<i64>,
    est: Option<i64>,
    note: String,
}

impl Item {
    fn get(&self, f: &str) -> Value {
        match f {
            "name" => json!(self.name),
            "due" => json!(self.due),
            "est" => json!(self.est),
            _ => json!(self.note),
        }
    }
    fn snap(&self) -> Value {
        json!({ "name": self.name, "due": self.due, "est": self.est, "note": self.note })
    }
}

struct Parsed {
    name: String,
    tz: Option<String>,
    items: Vec<Item>,
}

fn setting_hour(conn: &Connection, k: &str, d: u32) -> u32 {
    conn.query_row("SELECT v FROM settings WHERE k=?1", [k], |r| {
        r.get::<_, String>(0)
    })
    .ok()
    .and_then(|v| v.trim_matches('"').parse().ok())
    .filter(|h: &u32| *h < 24)
    .unwrap_or(d)
}

fn parse(conn: &Connection, text: &str, fallback_name: Option<&str>, now: i64) -> R<Parsed> {
    let dh = setting_hour(conn, "due.hour", 17);
    let cal = ics::expand(text, now - WIN_BACK, now + WIN_AHEAD, dh, 0)?;
    let name = cal
        .name
        .clone()
        .or_else(|| {
            fallback_name
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "Calendar".into());
    // Repeating events become one action per occurrence.
    let mut per_uid: HashMap<&str, usize> = HashMap::new();
    for o in &cal.occs {
        *per_uid.entry(o.uid.as_str()).or_default() += 1;
    }
    let mut items: Vec<Item> = cal
        .occs
        .iter()
        .enumerate()
        .map(|(i, o)| {
            let key = if o.uid.is_empty() {
                format!("#{i}:{}", o.title) // no UID: best effort
            } else if per_uid[o.uid.as_str()] > 1 {
                format!("{}@{}", o.uid, o.start)
            } else {
                o.uid.clone()
            };
            let (due, est) = if o.all_day {
                (Some(o.start + dh as i64 * 3_600_000), None)
            } else {
                (
                    Some(o.start),
                    Some((o.end - o.start) / 60_000).filter(|m| *m > 0),
                )
            };
            let note = [o.location.trim(), o.note.trim()]
                .iter()
                .filter(|x| !x.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join("\n\n");
            Item {
                key,
                name: o.title.clone(),
                due,
                est,
                note,
            }
        })
        .collect();
    items.sort_by_key(|x| x.due);
    let mut seen = HashSet::new();
    items.retain(|x| seen.insert(x.key.clone()));
    // The zone most events are written in (or the declared one): the trip's zone.
    let mut zones: HashMap<String, usize> = HashMap::new();
    let tops = ics::parse(text);
    for c in tops.iter().filter(|c| c.name == "VCALENDAR") {
        for ev in c.subs.iter().filter(|x| x.name == "VEVENT") {
            if let Some(z) = ev.get("DTSTART").and_then(|p| p.param("TZID")) {
                *zones.entry(z.trim_matches('"').to_string()).or_default() += 1;
            }
        }
        if zones.is_empty() {
            if let Some(p) = c.get("X-WR-TIMEZONE") {
                zones.insert(p.value.trim().to_string(), 1);
            }
        }
    }
    let tz = zones
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
        .map(|(z, _)| z)
        .filter(|z| z.contains('/') && ics::zone_known(z) != Some(false));
    Ok(Parsed { name, tz, items })
}

struct Cur {
    item: Item,
    done: bool,
}

fn current(conn: &Connection, id: &str) -> R<Option<Cur>> {
    conn.query_row(
        "SELECT name, due, est, note, d_done FROM task WHERE id=?1",
        [id],
        |r| {
            Ok(Cur {
                item: Item {
                    key: String::new(),
                    name: r.get(0)?,
                    due: r.get(1)?,
                    est: r.get(2)?,
                    note: r.get(3)?,
                },
                done: r.get(4)?,
            })
        },
    )
    .optional()
    .map_err(e)
}

fn from_snap(v: &Value) -> Item {
    Item {
        key: String::new(),
        name: v.get("name").and_then(|x| x.as_str()).unwrap_or("").into(),
        due: v.get("due").and_then(|x| x.as_i64()),
        est: v.get("est").and_then(|x| x.as_i64()),
        note: v.get("note").and_then(|x| x.as_str()).unwrap_or("").into(),
    }
}

/// The project a calendar updates: linked before, else one named like it, else the active
/// project holding the most of its event names (at least three).
fn find_project(conn: &Connection, p: &Parsed) -> R<Option<String>> {
    let linked: Option<String> = conn
        .query_row(
            "SELECT l.task FROM itin_link l JOIN task t ON t.id=l.task WHERE l.key='' AND l.cal=?1 AND l.deleted=0 AND t.d_done=0 ORDER BY l.modified DESC LIMIT 1",
            [&p.name],
            |r| r.get(0),
        )
        .optional()
        .map_err(e)?;
    if linked.is_some() {
        return Ok(linked);
    }
    let named: Option<String> = conn
        .query_row("SELECT id FROM task WHERE is_project=1 AND d_done=0 AND name=?1 COLLATE NOCASE LIMIT 1", [&p.name], |r| r.get(0))
        .optional()
        .map_err(e)?;
    if named.is_some() {
        return Ok(named);
    }
    let names: HashSet<&str> = p.items.iter().map(|x| x.name.as_str()).collect();
    let mut st = conn
        .prepare("SELECT t.d_project, t.name FROM task t JOIN task p ON p.id=t.d_project WHERE p.d_done=0 AND t.id<>p.id AND t.is_project=0")
        .map_err(e)?;
    let mut hits: HashMap<String, usize> = HashMap::new();
    let mut q = st.query([]).map_err(e)?;
    while let Some(r) = q.next().map_err(e)? {
        let n: String = r.get(1).map_err(e)?;
        if names.contains(n.as_str()) {
            *hits.entry(r.get(0).map_err(e)?).or_default() += 1;
        }
    }
    Ok(hits
        .into_iter()
        .filter(|(_, n)| *n >= 3)
        .max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)))
        .map(|(p, _)| p))
}

#[derive(Default)]
struct Plan {
    add: Vec<Item>,
    /// (task, new item, fields to set, fields skipped because you changed them)
    update: Vec<(String, Item, Vec<&'static str>, Vec<&'static str>)>,
    /// Linked or adopted with nothing to change (the link is refreshed).
    keep: Vec<(String, Item)>,
    remove: Vec<(String, String)>,
    /// (name, why)
    skipped: Vec<(String, String)>,
    /// Links to drop (event gone from the file).
    unlink: Vec<String>,
}

fn plan(conn: &Connection, p: &Parsed, project: Option<&str>, now: i64) -> R<Plan> {
    let mut out = Plan::default();
    let mut links: HashMap<String, (String, Value)> = HashMap::new(); // key -> (task, snap)
    if let Some(pid) = project {
        let mut st = conn
            .prepare("SELECT task, key, snap FROM itin_link WHERE cal=?1 AND key<>'' AND deleted=0")
            .map_err(e)?;
        let rows = st
            .query_map([&p.name], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(e)?;
        for x in rows {
            let (task, key, snap) = x.map_err(e)?;
            // Only links of this project (an item moved elsewhere stays linked, though).
            let in_proj: bool = conn
                .query_row(
                    "SELECT COALESCE((SELECT d_project FROM task WHERE id=?1)=?2, 1)",
                    params![task, pid],
                    |r| r.get(0),
                )
                .map_err(e)?;
            if in_proj {
                links.insert(
                    key,
                    (task, serde_json::from_str(&snap).unwrap_or(Value::Null)),
                );
            }
        }
    }
    // Unlinked actions of the project, by name (for the first import into an existing project).
    let mut by_name: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(pid) = project {
        let mut st = conn
            .prepare("SELECT id, name FROM task t WHERE d_project=?1 AND id<>?1 AND is_project=0 AND NOT EXISTS(SELECT 1 FROM itin_link l WHERE l.task=t.id AND l.deleted=0)")
            .map_err(e)?;
        let rows = st
            .query_map([pid], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(e)?;
        for x in rows {
            let (id, n) = x.map_err(e)?;
            by_name.entry(n).or_default().push(id);
        }
    }
    let file_keys: HashSet<&str> = p.items.iter().map(|x| x.key.as_str()).collect();
    // An event gone from the file and a new one at exactly the same time and length are the
    // same event, renamed: some calendar tools give a renamed event a new UID. Only
    // unambiguous pairs.
    let mut orphans: HashMap<(i64, Option<i64>), Vec<&String>> = HashMap::new();
    for (key, (_, snap)) in &links {
        let old = from_snap(snap);
        if let (false, Some(d)) = (file_keys.contains(key.as_str()), old.due) {
            orphans.entry((d, old.est)).or_default().push(key);
        }
    }
    let mut new_at: HashMap<(i64, Option<i64>), usize> = HashMap::new();
    for it in p.items.iter().filter(|x| !links.contains_key(&x.key)) {
        if let Some(d) = it.due {
            *new_at.entry((d, it.est)).or_default() += 1;
        }
    }
    let mut paired: HashSet<String> = HashSet::new();
    for it in &p.items {
        let renamed = match (links.contains_key(&it.key), it.due) {
            (false, Some(d)) if new_at.get(&(d, it.est)) == Some(&1) => orphans.get(&(d, it.est)).filter(|v| v.len() == 1).map(|v| v[0].clone()),
            _ => None,
        };
        if let Some(k) = &renamed {
            paired.insert(k.clone());
        }
        if let Some((task, snap)) = links.get(renamed.as_ref().unwrap_or(&it.key)) {
            let old = from_snap(snap);
            let Some(cur) = current(conn, task)? else {
                continue; // you deleted it: don't bring it back
            };
            if cur.done {
                if old
                    != (Item {
                        key: String::new(),
                        ..it.clone()
                    })
                {
                    out.skipped
                        .push((it.name.clone(), "completed, so not changed".into()));
                }
                out.keep.push((task.clone(), it.clone()));
                continue;
            }
            let (mut set, mut skip) = (Vec::new(), Vec::new());
            for f in FIELDS {
                let (c, n, o) = (cur.item.get(f), it.get(f), old.get(f));
                if c == n {
                    continue;
                }
                if c == o {
                    set.push(f);
                } else if n != o {
                    skip.push(f); // both you and the file changed it: yours stays
                }
            }
            if !skip.is_empty() {
                out.skipped
                    .push((it.name.clone(), format!("you changed {}", label(&skip))));
            }
            if set.is_empty() {
                out.keep.push((task.clone(), it.clone()));
            } else {
                out.update.push((task.clone(), it.clone(), set, skip));
            }
            continue;
        }
        match by_name.get_mut(&it.name).and_then(|v| {
            if v.is_empty() {
                None
            } else {
                Some(v.remove(0))
            }
        }) {
            Some(id) => {
                let cur = current(conn, &id)?.ok_or("vanished")?;
                // Without a record of the file's last version, a differing field may be your
                // edit: keep it, and report it.
                let differs: Vec<&'static str> = FIELDS
                    .into_iter()
                    .filter(|f| cur.item.get(f) != it.get(f))
                    .collect();
                if !differs.is_empty() && !cur.done {
                    out.skipped.push((
                        it.name.clone(),
                        format!(
                            "{} {} from the file; kept yours",
                            label(&differs),
                            if differs.len() > 1 {
                                "differ"
                            } else {
                                "differs"
                            }
                        ),
                    ));
                }
                out.keep.push((id, it.clone()));
            }
            None => out.add.push(it.clone()),
        }
    }
    for (key, (task, snap)) in &links {
        if file_keys.contains(key.as_str()) || paired.contains(key) {
            continue;
        }
        let old = from_snap(snap);
        // Outside the window read from the file: can't tell, leave it.
        if old
            .due
            .is_some_and(|d| d < now - WIN_BACK || d > now + WIN_AHEAD)
        {
            continue;
        }
        out.unlink.push(task.clone());
        let Some(cur) = current(conn, task)? else {
            continue;
        };
        if cur.done {
            continue;
        }
        let edited = FIELDS.iter().any(|f| cur.item.get(f) != old.get(f));
        if edited {
            out.skipped.push((
                cur.item.name.clone(),
                "no longer in the file, but you changed it; left in place".into(),
            ));
        } else {
            out.remove.push((task.clone(), cur.item.name.clone()));
        }
    }
    out.remove.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

fn label(fields: &[&str]) -> String {
    let words: Vec<&str> = fields
        .iter()
        .map(|f| match *f {
            "name" => "the name",
            "due" => "the time",
            "est" => "the length",
            _ => "the note",
        })
        .collect();
    words.join(" and ")
}

fn project_info(conn: &Connection, id: &str) -> R<Value> {
    conn.query_row(
        "SELECT t.name, z.tz, EXISTS(SELECT 1 FROM itin_link l WHERE l.task=t.id AND l.key='' AND l.deleted=0) FROM task t LEFT JOIN proj_tz z ON z.project=t.id WHERE t.id=?1",
        [id],
        |r| Ok(json!({ "id": id, "name": r.get::<_, String>(0)?, "tz": r.get::<_, Option<String>>(1)?, "linked": r.get::<_, bool>(2)? })),
    )
    .map_err(e)
}

/// `itinerary.preview {text, name?, project?}`: what an import would do, changing nothing.
pub fn preview(conn: &Connection, a: &Value, now: i64) -> R<Value> {
    let p = parse(conn, s(a, "text").ok_or("missing text")?, s(a, "name"), now)?;
    let project = match s(a, "project").filter(|x| !x.is_empty()) {
        Some(x) => Some(x.to_string()),
        None => find_project(conn, &p)?,
    };
    let pl = plan(conn, &p, project.as_deref(), now)?;
    let row = |it: &Item| json!({ "name": it.name, "due": it.due, "est": it.est });
    Ok(json!({
        "calendar": p.name, "tz": p.tz, "events": p.items.len(),
        "project": project.as_deref().map(|id| project_info(conn, id)).transpose()?,
        "add": pl.add.iter().map(row).collect::<Vec<_>>(),
        "update": pl.update.iter().map(|(id, it, set, _)| json!({ "id": id, "name": it.name, "due": it.due, "fields": set })).collect::<Vec<_>>(),
        "remove": pl.remove.iter().map(|(id, n)| json!({ "id": id, "name": n })).collect::<Vec<_>>(),
        "skipped": pl.skipped.iter().map(|(n, why)| json!({ "name": n, "why": why })).collect::<Vec<_>>(),
        "unchanged": pl.keep.len(),
    }))
}

fn link(conn: &Connection, task: &str, cal: &str, key: &str, snap: &Value, now: i64) -> R<()> {
    let changed = conn
        .query_row("SELECT cal IS NOT ?2 OR key IS NOT ?3 OR snap IS NOT ?4 OR deleted FROM itin_link WHERE task=?1", params![task, cal, key, snap.to_string()], |r| r.get::<_, bool>(0))
        .optional()
        .map_err(e)?
        .unwrap_or(true);
    if changed {
        conn.execute(
            "INSERT INTO itin_link(task, cal, key, snap, modified, dirty, deleted) VALUES(?1, ?2, ?3, ?4, ?5, 1, 0)
             ON CONFLICT(task) DO UPDATE SET cal=excluded.cal, key=excluded.key, snap=excluded.snap, modified=excluded.modified, dirty=1, deleted=0",
            params![task, cal, key, snap.to_string(), now],
        )
        .map_err(e)?;
    }
    Ok(())
}

/// `itinerary.apply {text, name?, project? | newProject?, folder?, tz?, calendar?}` (undoable).
/// Without `project`, it updates the project preview found, or creates one (`newProject` forces that).
/// `tz` sets the project's time zone; `calendar` also imports the file into Calendars.
pub fn apply(conn: &Connection, a: &Value, now: i64) -> R<Effect> {
    let text = s(a, "text").ok_or("missing text")?;
    let p = parse(conn, text, s(a, "name"), now)?;
    let pid = match s(a, "project").filter(|x| !x.is_empty()) {
        Some(x) => {
            let ok: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM task WHERE id=?1 AND is_project=1)",
                    [x],
                    |r| r.get(0),
                )
                .map_err(e)?;
            if !ok {
                return Err("project not found".into());
            }
            x.to_string()
        }
        None => match find_project(conn, &p)?.filter(|_| s(a, "newProject").is_none()) {
            Some(x) => x,
            None => {
                let name = s(a, "newProject")
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .unwrap_or(&p.name);
                let r =
                    ops::project_create(conn, &json!({ "name": name, "folder": a.get("folder") }))?;
                r.result["id"].as_str().unwrap_or_default().to_string()
            }
        },
    };
    let pl = plan(conn, &p, Some(&pid), now)?;
    for (id, _) in &pl.remove {
        ops::task_delete(conn, &json!({ "ids": [id] }))?;
    }
    for t in &pl.unlink {
        conn.execute(
            "UPDATE itin_link SET deleted=1, dirty=1, modified=?2 WHERE task=?1",
            params![t, now],
        )
        .map_err(e)?;
    }
    let mut placed: Vec<(String, Item)> = pl.keep.clone();
    for (id, it, set, _) in &pl.update {
        let mut patch = Map::new();
        for f in set {
            patch.insert((*f).to_string(), it.get(f));
        }
        ops::task_update(conn, &json!({ "id": id, "patch": patch }))?;
        placed.push((id.clone(), it.clone()));
    }
    for it in &pl.add {
        let r = ops::task_create(
            conn,
            &json!({ "name": it.name, "due": it.due, "est": it.est, "note": it.note, "parent": pid }),
        )?;
        let id = r.result["id"].as_str().unwrap_or_default().to_string();
        placed.push((id, it.clone()));
    }
    for (id, it) in &placed {
        link(conn, id, &p.name, &it.key, &it.snap(), now)?;
    }
    link(conn, &pid, &p.name, "", &json!({}), now)?;
    let reordered = reorder(conn, &pid, &p, &placed)?;
    if let Some(tz) = s(a, "tz").filter(|z| !z.is_empty()) {
        conn.execute(
            "INSERT INTO proj_tz(project, tz, modified, dirty) VALUES(?1, ?2, ?3, 1)
             ON CONFLICT(project) DO UPDATE SET tz=excluded.tz, modified=excluded.modified, dirty=1",
            params![pid, tz, now],
        )
        .map_err(e)?;
    }
    let calendar = if a.get("calendar").and_then(|v| v.as_bool()).unwrap_or(false) {
        Some(crate::calendar::import(
            conn,
            &json!({ "text": text, "name": p.name }),
        )?)
    } else {
        None
    };
    Ok(Effect::all(json!({
        "project": pid, "calendar": calendar.map(|c| c["name"].clone()),
        "added": pl.add.len(), "updated": pl.update.len(), "removed": pl.remove.len(),
        "skipped": pl.skipped.iter().map(|(n, why)| json!({ "name": n, "why": why })).collect::<Vec<_>>(),
        "reordered": reordered,
    })))
}

/// Put the file's actions (direct children of the project) in the file's order. Your own
/// actions keep their positions; only out-of-order schedule items move. Returns whether
/// anything moved.
fn reorder(conn: &Connection, pid: &str, p: &Parsed, placed: &[(String, Item)]) -> R<bool> {
    let order: HashMap<&str, usize> = p
        .items
        .iter()
        .enumerate()
        .map(|(i, x)| (x.key.as_str(), i))
        .collect();
    let pos: HashMap<&str, usize> = placed
        .iter()
        .filter_map(|(id, it)| order.get(it.key.as_str()).map(|&i| (id.as_str(), i)))
        .collect();
    let children: Vec<String> = {
        let mut st = conn
            .prepare("SELECT id FROM task WHERE parent=?1 ORDER BY rank, id")
            .map_err(e)?;
        let v = st
            .query_map([pid], |r| r.get(0))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        v
    };
    let mut sched: Vec<&String> = children
        .iter()
        .filter(|c| pos.contains_key(c.as_str()))
        .collect();
    let before: Vec<&String> = sched.clone();
    sched.sort_by_key(|c| pos[c.as_str()]);
    if sched == before {
        return Ok(false);
    }
    let mut it = sched.into_iter();
    let mut out = Vec::with_capacity(children.len());
    for c in &children {
        out.push(if pos.contains_key(c.as_str()) {
            it.next().unwrap()
        } else {
            c
        });
    }
    let mut st = conn
        .prepare_cached("UPDATE task SET rank=?2 WHERE id=?1 AND rank IS NOT ?2")
        .map_err(e)?;
    for (i, id) in out.iter().enumerate() {
        st.execute(params![id, (i as i64 + 1) * RANK_STEP])
            .map_err(e)?;
    }
    Ok(true)
}

/// Sync `Focus Settings/itinerary.json`: `{"version":1,"items":{"<task>":{cal,key,snap,modified}}}`.
pub async fn sync_itinerary<D: Dav>(
    store: &Store,
    dav: &D,
    dir: &str,
    key: Option<&DocKey>,
) -> R<Value> {
    let path = format!("{dir}/{FILE}");
    let listing = dav.list(dir).await?;
    let mut remote: BTreeMap<String, Value> = BTreeMap::new();
    if listing
        .as_ref()
        .is_some_and(|l| l.iter().any(|f| f.name == FILE))
    {
        let raw = open(FILE, dav.get(&path).await?, key)?;
        let v: Value = serde_json::from_slice(&raw).map_err(|err| format!("bad {FILE}: {err}"))?;
        for (id, x) in v
            .get("items")
            .and_then(|x| x.as_object())
            .into_iter()
            .flatten()
        {
            remote.insert(id.clone(), x.clone());
        }
    }
    let m_of = |v: &Value| v.get("modified").and_then(|x| x.as_i64()).unwrap_or(0);
    let locals: Vec<(String, Value, bool)> = {
        let mut st = store
            .conn
            .prepare("SELECT task, cal, key, snap, modified, dirty, deleted FROM itin_link")
            .map_err(e)?;
        let rows = st
            .query_map([], |r| {
                let snap: String = r.get(3)?;
                Ok((
                    r.get::<_, String>(0)?,
                    json!({ "cal": r.get::<_, String>(1)?, "key": r.get::<_, String>(2)?,
                            "snap": serde_json::from_str::<Value>(&snap).unwrap_or(Value::Null),
                            "modified": r.get::<_, i64>(4)?, "deleted": r.get::<_, bool>(6)? }),
                    r.get::<_, bool>(5)?,
                ))
            })
            .map_err(e)?;
        rows.collect::<Result<_, _>>().map_err(e)?
    };
    let (mut changed, mut pulled) = (false, 0);
    let mut clean = Vec::new();
    let ids: HashSet<String> = locals.iter().map(|l| l.0.clone()).collect();
    let store_row = |id: &str, v: &Value| -> R<()> {
        store
            .conn
            .execute(
                "INSERT OR REPLACE INTO itin_link(task, cal, key, snap, modified, dirty, deleted) VALUES(?1, ?2, ?3, ?4, ?5, 0, ?6)",
                params![
                    id,
                    v.get("cal").and_then(|x| x.as_str()).unwrap_or(""),
                    v.get("key").and_then(|x| x.as_str()).unwrap_or(""),
                    v.get("snap").cloned().unwrap_or(Value::Null).to_string(),
                    v.get("modified").and_then(|x| x.as_i64()).unwrap_or(0),
                    v.get("deleted").and_then(|x| x.as_bool()).unwrap_or(false),
                ],
            )
            .map_err(e)?;
        Ok(())
    };
    for (id, v, dirty) in &locals {
        let m = m_of(v);
        match remote.get(id) {
            Some(r) if !(*dirty && m >= m_of(r)) => {
                if r != v {
                    store_row(id, r)?;
                    pulled += 1;
                }
            }
            r => {
                if *dirty {
                    if r != Some(v) {
                        remote.insert(id.clone(), v.clone());
                        changed = true;
                    }
                    clean.push((id.clone(), m));
                }
            }
        }
    }
    for (id, v) in &remote {
        if !ids.contains(id) {
            store_row(id, v)?;
            pulled += 1;
        }
    }
    // Forget links of items gone for a while, and old unlink markers.
    let cutoff = now_ms() - ORPHAN_TTL;
    let gone: Vec<String> = {
        let mut st = store
            .conn
            .prepare("SELECT task FROM itin_link l WHERE modified<?1 AND (deleted=1 OR NOT EXISTS(SELECT 1 FROM task t WHERE t.id=l.task))")
            .map_err(e)?;
        let v = st
            .query_map([cutoff], |r| r.get(0))
            .map_err(e)?
            .collect::<Result<_, _>>()
            .map_err(e)?;
        v
    };
    for id in &gone {
        store
            .conn
            .execute("DELETE FROM itin_link WHERE task=?1", [id])
            .map_err(e)?;
        changed |= remote.remove(id).is_some();
    }
    if changed {
        if listing.is_none() {
            crate::sync::mkcol_all(dav, dir).await?;
        }
        let items: Map<String, Value> = remote.into_iter().collect();
        let body = serde_json::to_vec(&json!({ "version": 1, "items": items })).unwrap();
        let body = match key {
            Some(k) => k.encrypt(FILE, &body, &mut |b| dav.random(b))?,
            None => body,
        };
        dav.put(
            &path,
            body,
            if key.is_some() {
                "application/octet-stream"
            } else {
                "application/json"
            },
        )
        .await?;
    }
    for (id, m) in clean {
        store
            .conn
            .execute(
                "UPDATE itin_link SET dirty=0 WHERE task=?1 AND modified=?2",
                params![id, m],
            )
            .map_err(e)?;
    }
    Ok(json!({ "pulled": pulled, "pushed": changed }))
}
