//! Platform-independent core: storage, derived state, queries, mutations,
//! repeat rules, date parsing and the OmniFocus `.ofocus` sync format.
//! Compiles natively (for tests) and to wasm32 (for the worker).

pub mod alerts;
pub mod archive;
pub mod attach;
pub mod calendar;
pub mod calsync;
pub mod compact;
pub mod csv;
pub mod dates;
pub mod derive;
pub mod filter;
pub mod history;
pub mod insights;
pub mod itinerary;
pub mod ics;
pub mod ofocus;
pub mod ops;
pub mod plan;
pub mod planning;
pub mod query;
pub mod sim;
pub mod quick;
pub mod repeat;
pub mod richtext;
pub mod schema;
pub mod sync;
pub mod taskpaper;
pub mod templates;
pub mod util;

pub use rusqlite;

use derive::Scope;
use ops::{e, Effect, R};
use rusqlite::Connection;
use serde_json::{json, Value};

pub struct Store {
    pub conn: Connection,
    /// Last forecast (sim.rs), keyed by the database's change count and the time.
    sim_cache: std::cell::RefCell<Option<((u64, i64, usize), std::rc::Rc<sim::Sim>)>>,
    /// A forecast being worked out a slice at a time (sim_step), same key.
    sim_job: std::cell::RefCell<Option<((u64, i64, usize), sim::Job)>>,
}

const UNDO_KEEP_GROUPS: i64 = 200;

impl Store {
    pub fn open(conn: Connection) -> R<Self> {
        schema::migrate(&conn).map_err(e)?;
        conn.execute_batch(query::FOCUS_SETUP).map_err(e)?;
        let st = Store { conn, sim_cache: Default::default(), sim_job: Default::default() };
        st.conn.execute_batch("BEGIN").map_err(e)?;
        st.set_ctl("undo", 0)?;
        derive::derive(&st.conn, Scope::All).map_err(e)?;
        calendar::refresh_stale(&st.conn, util::now_ms())?;
        st.set_ctl("undo", 1)?;
        st.conn.execute_batch("COMMIT").map_err(e)?;
        Ok(st)
    }

    pub fn set_ctl(&self, k: &str, v: i64) -> R<()> {
        self.conn.execute("UPDATE ctl SET v=?2 WHERE k=?1", rusqlite::params![k, v]).map_err(e)?;
        Ok(())
    }

    fn ctl(&self, k: &str) -> R<i64> {
        self.conn.query_row("SELECT v FROM ctl WHERE k=?1", [k], |r| r.get(0)).map_err(e)
    }

    /// Run a mutation as one undoable, atomic unit.
    fn mutate(&self, f: impl FnOnce(&Connection) -> R<Effect>) -> R<Value> {
        self.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
        let res = (|| {
            let grp = self.ctl("undo_grp")? + 1;
            self.set_ctl("undo_grp", grp)?;
            self.set_ctl("undo_mode", 0)?;
            // A new action invalidates the redo stack.
            self.conn.execute("DELETE FROM undo_log WHERE redo=1", []).map_err(e)?;
            let eff = f(&self.conn)?;
            derive::derive(&self.conn, eff.scope).map_err(e)?;
            self.conn
                .execute("DELETE FROM undo_log WHERE grp <= ?1", [grp - UNDO_KEEP_GROUPS])
                .map_err(e)?;
            Ok(eff.result)
        })();
        match res {
            Ok(v) => {
                self.conn.execute_batch("COMMIT").map_err(e)?;
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    /// Undo (redo=false) or redo (redo=true) the most recent group.
    fn undo_redo(&self, redo: bool) -> R<Value> {
        self.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
        let res = (|| {
            let sel = if redo { "SELECT MIN(grp) FROM undo_log WHERE redo=1" } else { "SELECT MAX(grp) FROM undo_log WHERE redo=0" };
            let Some(grp) = self.conn.query_row(sel, [], |r| r.get::<_, Option<i64>>(0)).map_err(e)? else {
                return Ok(json!({ "done": false }));
            };
            let stmts: Vec<(i64, String)> = {
                let mut st = self
                    .conn
                    .prepare("SELECT seq, sql FROM undo_log WHERE grp=?1 AND redo=?2 ORDER BY seq DESC")
                    .map_err(e)?;
                let v = st
                    .query_map(rusqlite::params![grp, redo], |r| Ok((r.get(0)?, r.get(1)?)))
                    .map_err(e)?
                    .collect::<Result<_, _>>()
                    .map_err(e)?;
                v
            };
            self.conn.execute("DELETE FROM undo_log WHERE grp=?1 AND redo=?2", rusqlite::params![grp, redo]).map_err(e)?;
            // Undoing logs inverse statements as redo entries, and vice versa.
            self.set_ctl("undo_grp", grp)?;
            self.set_ctl("undo_mode", if redo { 0 } else { 1 })?;
            for (_, sql) in &stmts {
                self.conn.execute_batch(sql).map_err(e)?;
            }
            self.set_ctl("undo_mode", 0)?;
            let top: i64 = self.conn.query_row("SELECT COALESCE(MAX(grp),0) FROM undo_log", [], |r| r.get(0)).map_err(e)?;
            self.set_ctl("undo_grp", top.max(grp))?;
            self.set_ctl("undo", 0)?;
            derive::derive(&self.conn, Scope::All).map_err(e)?;
            self.set_ctl("undo", 1)?;
            Ok(json!({ "done": true }))
        })();
        match res {
            Ok(v) => {
                self.conn.execute_batch("COMMIT").map_err(e)?;
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                let _ = self.set_ctl("undo_mode", 0);
                let _ = self.set_ctl("undo", 1);
                Err(err)
            }
        }
    }

    /// The forecast for all remaining work, recomputed when data changed or every 5 minutes.
    fn sim(&self, now: i64, samples: usize) -> R<std::rc::Rc<sim::Sim>> {
        Ok(self.sim_step(now, samples, i64::MAX)?.expect("no time limit"))
    }

    /// Work on the forecast for about `budget_ms`, carrying on from the last call; Some once
    /// it's complete. A thousand simulated schedules take the worker ~100 ms at once,
    /// and anything the page asks meanwhile (the tap on a project, say) would wait; in slices,
    /// those requests go in between.
    fn sim_step(&self, now: i64, samples: usize, budget_ms: i64) -> R<Option<std::rc::Rc<sim::Sim>>> {
        let key = (self.conn.total_changes(), now / 300_000, samples);
        if let Some((k, s)) = self.sim_cache.borrow().as_ref() {
            if *k == key {
                return Ok(Some(s.clone()));
            }
        }
        let t0 = util::now_ms();
        let mut slot = self.sim_job.borrow_mut();
        if slot.as_ref().is_none_or(|(k, _)| *k != key) {
            *slot = Some((key, sim::Job::start(&self.conn, now, samples)?));
        }
        let job = &mut slot.as_mut().expect("just set").1;
        while !job.is_done() {
            if util::now_ms() - t0 >= budget_ms {
                return Ok(None);
            }
            job.step(if budget_ms == i64::MAX { samples } else { 10 });
        }
        let s = std::rc::Rc::new(slot.take().expect("just set").1.finish());
        *self.sim_cache.borrow_mut() = Some((key, s.clone()));
        Ok(Some(s))
    }

    fn local(&self, f: impl FnOnce(&Connection) -> R<Value>) -> R<Value> {
        self.conn.execute_batch("BEGIN IMMEDIATE").map_err(e)?;
        match f(&self.conn) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT").map_err(e)?;
                Ok(v)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    /// Add a file to a task (bytes travel outside JSON).
    pub fn attach_put(&self, a: &Value, bytes: &[u8]) -> R<Value> {
        self.local(|c| attach::add(c, a, bytes))
    }

    pub fn attach_get(&self, id: &str) -> R<Option<Vec<u8>>> {
        attach::get(&self.conn, id)
    }

    pub fn undo_state(&self) -> R<Value> {
        let (u, r): (bool, bool) = self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM undo_log WHERE redo=0), EXISTS(SELECT 1 FROM undo_log WHERE redo=1)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(e)?;
        Ok(json!({ "undo": u, "redo": r }))
    }

    /// Single entry point used by the worker: `op` + JSON args → JSON result.
    pub fn call(&self, op: &str, a: &Value) -> R<Value> {
        let now = a.get("now").and_then(|v| v.as_i64()).unwrap_or_else(util::now_ms);
        use ops::*;
        match op {
            // reads
            "home" => query::home(&self.conn, a, now),
            "reminders" => query::reminders(&self.conn, a),
            "history" => history::list(&self.conn, a),
            "quick.parse" => quick::parse(&self.conn, a, now),
            "search.parse" => filter::parse(&self.conn, a, now),
            // The worker's idea of local time (the page compares it after a time zone change).
            "clock" => Ok(json!({ "offset": chrono::Local::now().offset().local_minus_utc() / 60, "today": query::day_start(now) })),
            "itinerary.preview" => itinerary::preview(&self.conn, a, now),
            "itinerary.apply" => self.mutate(|c| itinerary::apply(c, a, now)),
            "review.insights" => insights::insights(&self.conn, now),
            "plan.day" => plan::day(&self.conn, a, now),
            "timeline" => {
                let samples = a.get("samples").and_then(|v| v.as_u64()).unwrap_or(1000).clamp(1, 20_000) as usize;
                let sim = self.sim(now, samples)?;
                match s(a, "project") {
                    Some(p) => sim::project(&sim, p),
                    None => Ok(sim::overview(&sim)),
                }
            }
            // With `budget` (ms): one slice of the work, {pending: true} until it's done.
            "timeline.odds" => match a.get("budget").and_then(|v| v.as_i64()) {
                Some(b) => Ok(self.sim_step(now, 1000, b.max(1))?.map_or_else(|| json!({ "pending": true }), |s| sim::odds(&s))),
                None => Ok(sim::odds(&*self.sim(now, 1000)?)),
            },
            "planning" => planning::describe(&self.conn, s(a, "id").ok_or("missing id")?),
            "planning.set" => self.local(|c| {
                let r = planning::set(c, a)?;
                derive::derive(c, Scope::Tasks(vec![s(a, "id").unwrap_or("").to_string()])).map_err(e)?;
                Ok(r)
            }),
            "planning.addTime" => self.local(|c| planning::add_time(c, a)),
            "archive.preview" => archive::preview(&self.conn, a),
            "archive.list" => archive::list(&self.conn, a),
            "archive.run" => self.mutate(|c| archive::run(c, a).map(Effect::all)),
            "archive.restore" => self.mutate(|c| archive::restore(c, a).map(Effect::all)),
            "archive.discard" => self.local(|c| archive::discard(c, a)),
            "history.deleted" => history::deleted(&self.conn),
            "history.restore" => self.mutate(|c| history::restore(c, a).map(Effect::all)),
            "history.undelete" => self.mutate(|c| history::undelete(c, a).map(Effect::all)),
            "list" => query::list(&self.conn, a, now),
            "projects" => query::projects(&self.conn, a, now),
            "tags" => query::tags(&self.conn, now),
            "task" => query::task_detail(&self.conn, s(a, "id").ok_or("missing id")?),
            "destinations" => query::destinations(&self.conn, a),
            "forecastStrip" => query::forecast_strip(&self.conn, now),
            "focus" => query::focus_get(&self.conn),
            "prefs" => calsync::prefs_get(&self.conn),
            // Shared preferences sync through WebDAV but aren't undoable.
            "pref.set" => self.local(|c| calsync::pref_set(c, a)),
            "attachments" => attach::list(&self.conn, a),
            // Attachments sync on their own and aren't undoable (see attach.rs).
            "attachment.rename" => self.local(|c| attach::rename(c, a)),
            "alerts.set" => self.local(|c| alerts::set(c, a)),
            "attachment.delete" => self.local(|c| attach::delete(c, a)),
            "taskpaper.export" => taskpaper::export(&self.conn, a),
            "export.csv" => csv::export(&self.conn, a),
            "taskpaper.import" => self.mutate(|c| taskpaper::import(c, a)),
            "templates" => templates::list(&self.conn),
            "template.info" => templates::info(&self.conn, a),
            "template.save" => self.mutate(|c| templates::save(c, a)),
            "template.use" => self.mutate(|c| templates::instantiate(c, a)),
            // Focus is per device and lives in a TEMP table: outside undo and sync.
            "focus.set" => query::focus_set(&self.conn, a),
            "perspective" => {
                let id = s(a, "id").ok_or("missing id")?;
                self.conn
                    .query_row("SELECT id,name,icon,spec FROM perspective WHERE id=?1", [id], |r| {
                        Ok(json!({ "id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?, "icon": r.get::<_, String>(2)?,
                                   "spec": serde_json::from_str::<Value>(&r.get::<_, String>(3)?).unwrap_or(Value::Null) }))
                    })
                    .map_err(e)
            }
            "parseDate" => {
                let dt = a.get("defaultTime").and_then(|v| v.as_array());
                let h = dt.and_then(|v| v.first()).and_then(|v| v.as_u64()).unwrap_or(17) as u32;
                let m = dt.and_then(|v| v.get(1)).and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                let text = s(a, "text").unwrap_or("");
                match s(a, "tz").filter(|z| !z.is_empty()) {
                    // Interpret the text in the project's zone: shift "now" to that zone's wall
                    // clock, parse as if local, then map the resulting wall time back to UTC.
                    Some(tz) if ics::named_offset(tz, now).is_some() => {
                        let off = ics::named_offset(tz, now).unwrap_or(0) as i64 * 1000;
                        let wall_now = chrono::DateTime::from_timestamp_millis(now + off).ok_or("bad time")?.naive_utc();
                        let parsed = dates::parse(text, repeat::to_ms(wall_now), (h, m));
                        Ok(json!(parsed.and_then(|ms| ics::wall_to_utc(tz, repeat::local(ms)))))
                    }
                    _ => Ok(json!(dates::parse(text, now, (h, m)))),
                }
            }
            "describeRepeat" => Ok(json!(repeat::describe(s(a, "rrule").unwrap_or(""), s(a, "method").unwrap_or("fixed")))),
            "settings" => {
                let mut st = self.conn.prepare_cached("SELECT k, v FROM settings").map_err(e)?;
                let mut m = serde_json::Map::new();
                for row in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(e)? {
                    let (k, v) = row.map_err(e)?;
                    m.insert(k, serde_json::from_str(&v).unwrap_or(Value::Null));
                }
                Ok(Value::Object(m))
            }
            "undoState" => self.undo_state(),
            "calendars" => calendar::list(&self.conn),
            // Calendars are local-only data: transactional but not undoable or synced.
            "calendar.import" => self.local(|c| calendar::import(c, a)),
            "calendar.update" => self.local(|c| calendar::update(c, a)),
            "calendar.delete" => self.local(|c| calendar::delete(c, a)),
            "calendar.importTodos" => self.mutate(|c| calendar::import_todos(c, a)),
            "project.setTimeZone" => self.local(|c| {
                let id = s(a, "id").ok_or("missing id")?;
                let tz = s(a, "tz").map(str::trim).filter(|z| !z.is_empty());
                if let Some(z) = tz {
                    if ics::zone_known(z) == Some(false) {
                        return Err(format!("Unknown time zone '{z}'"));
                    }
                }
                let n = c
                    .execute(
                        "INSERT INTO proj_tz(project, tz, modified, dirty) SELECT id, ?2, ?3, 1 FROM task WHERE id=?1 AND is_project=1
                         ON CONFLICT(project) DO UPDATE SET tz=excluded.tz, modified=excluded.modified, dirty=1",
                        rusqlite::params![id, tz, util::now_ms()],
                    )
                    .map_err(e)?;
                if n == 0 {
                    return Err("not a project".into());
                }
                Ok(json!({ "tz": tz }))
            }),
            "stats" => self
                .conn
                .query_row(
                    "SELECT (SELECT count(*) FROM task),(SELECT count(*) FROM tag),(SELECT count(*) FROM folder),(SELECT count(*) FROM dirty),
                       (SELECT count(*) FROM sync_tx),(SELECT count(*) FROM archive WHERE snap IS NOT NULL)",
                    [],
                    |r| Ok(json!({ "tasks": r.get::<_, i64>(0)?, "tags": r.get::<_, i64>(1)?, "folders": r.get::<_, i64>(2)?, "dirty": r.get::<_, i64>(3)?,
                                   "txFiles": r.get::<_, i64>(4)?, "archived": r.get::<_, i64>(5)? })),
                )
                .map_err(e),
            // writes
            "undo" => self.undo_redo(false),
            "redo" => self.undo_redo(true),
            "task.create" => self.mutate(|c| task_create(c, a)),
            "task.update" => self.mutate(|c| task_update(c, a)),
            "task.setTags" => self.mutate(|c| task_set_tags(c, a)),
            "task.complete" => self.mutate(|c| task_complete(c, a)),
            "task.drop" => self.mutate(|c| task_drop(c, a)),
            "task.delete" => self.mutate(|c| task_delete(c, a)),
            "task.move" => self.mutate(|c| task_move(c, a)),
            "task.indent" => self.mutate(|c| task_indent(c, a)),
            "task.outdent" => self.mutate(|c| task_outdent(c, a)),
            "task.toProject" => self.mutate(|c| task_to_project(c, a)),
            "project.create" => self.mutate(|c| project_create(c, a)),
            "project.reviewed" => self.mutate(|c| project_reviewed(c, a)),
            "project.move" => self.mutate(|c| project_move(c, a)),
            "folder.create" => self.mutate(|c| folder_create(c, a)),
            "folder.update" => self.mutate(|c| folder_update(c, a)),
            "folder.delete" => self.mutate(|c| folder_delete(c, a)),
            "tag.create" => self.mutate(|c| tag_create(c, a)),
            "tag.update" => self.mutate(|c| tag_update(c, a)),
            "tag.delete" => self.mutate(|c| tag_delete(c, a)),
            "perspective.save" => self.mutate(|c| perspective_save(c, a)),
            "perspective.delete" => self.mutate(|c| perspective_delete(c, a)),
            "cleanup" => self.mutate(|c| cleanup(c, a)),
            "settings.set" => {
                // Settings are local-only: not undoable, not synced.
                self.set_ctl("undo", 0)?;
                let r = setting_set(&self.conn, a).map(|x| x.result);
                self.set_ctl("undo", 1)?;
                r
            }
            "batch" => {
                // Several mutations as one undo group, e.g. multi-select edits.
                let list = a.get("ops").and_then(|v| v.as_array()).ok_or("missing ops")?.clone();
                self.mutate(|c| {
                    let mut out = Vec::new();
                    for item in &list {
                        let op = item.get("op").and_then(|v| v.as_str()).ok_or("missing op")?;
                        let args = item.get("args").cloned().unwrap_or(Value::Null);
                        let f: fn(&Connection, &Value) -> R<Effect> = match op {
                            "task.update" => task_update,
                            "task.setTags" => task_set_tags,
                            "task.complete" => task_complete,
                            "task.drop" => task_drop,
                            "task.delete" => task_delete,
                            "task.move" => task_move,
                            "task.indent" => task_indent,
                            "task.outdent" => task_outdent,
                            "task.create" => task_create,
                            other => return Err(format!("op '{other}' not allowed in batch")),
                        };
                        out.push(f(c, &args)?.result);
                    }
                    Ok(Effect::all(Value::Array(out)))
                })
            }
            _ => Err(format!("unknown op '{op}'")),
        }
    }
}

#[cfg(test)]
mod tests;
