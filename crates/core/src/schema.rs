//! SQLite schema. Entity tables mirror OmniFocus's XML entities 1:1 so sync is a
//! direct mapping. Undo and sync dirty-tracking are implemented with generated
//! triggers so every mutation path (including future ones) gets both for free.

use rusqlite::Connection;

/// User-editable ("base") columns per table. Derived columns (prefixed `d_`) are
/// recomputed from these and are deliberately excluded from undo + dirty tracking.
pub const TASK_COLS: &[&str] = &[
    "id", "parent", "folder", "is_project", "inbox", "name", "note", "rank", "added",
    "modified", "defer", "due", "planned", "completed", "dropped", "flagged", "est", "seq",
    "singleton", "cbc", "rrule", "rmethod", "pstatus", "review_every", "last_review",
    "next_review", "extra", "rt",
];
pub const FOLDER_COLS: &[&str] =
    &["id", "parent", "name", "note", "rank", "dropped", "added", "modified", "extra", "rt"];
pub const TAG_COLS: &[&str] = &[
    "id", "parent", "name", "note", "rank", "status", "added", "modified", "extra", "rt",
];
pub const TASK_TAG_COLS: &[&str] = &["link", "task", "tag", "rank_task", "rank_tag"];
pub const PERSPECTIVE_COLS: &[&str] = &["id", "name", "icon", "rank", "spec", "modified"];

const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS ctl(k TEXT PRIMARY KEY, v INTEGER NOT NULL) WITHOUT ROWID;
INSERT OR IGNORE INTO ctl VALUES ('undo', 1), ('track', 1), ('undo_grp', 0), ('undo_mode', 0), ('hist', 1);

CREATE TABLE IF NOT EXISTS folder(
  id TEXT PRIMARY KEY, parent TEXT, name TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
  rank INTEGER NOT NULL DEFAULT 0, dropped INTEGER, added INTEGER NOT NULL, modified INTEGER NOT NULL,
  extra TEXT, rt TEXT
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS tag(
  id TEXT PRIMARY KEY, parent TEXT, name TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
  rank INTEGER NOT NULL DEFAULT 0, status TEXT NOT NULL DEFAULT 'active',
  added INTEGER NOT NULL, modified INTEGER NOT NULL, extra TEXT, rt TEXT
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS task(
  rid INTEGER PRIMARY KEY,
  id TEXT NOT NULL UNIQUE,
  parent TEXT, folder TEXT,
  is_project INTEGER NOT NULL DEFAULT 0, inbox INTEGER NOT NULL DEFAULT 0,
  name TEXT NOT NULL DEFAULT '', note TEXT NOT NULL DEFAULT '',
  rank INTEGER NOT NULL DEFAULT 0, added INTEGER NOT NULL, modified INTEGER NOT NULL,
  defer INTEGER, due INTEGER, planned INTEGER, completed INTEGER, dropped INTEGER,
  flagged INTEGER NOT NULL DEFAULT 0, est INTEGER,
  seq INTEGER NOT NULL DEFAULT 0, singleton INTEGER NOT NULL DEFAULT 0, cbc INTEGER NOT NULL DEFAULT 0,
  rrule TEXT, rmethod TEXT,
  pstatus TEXT, review_every TEXT, last_review INTEGER, next_review INTEGER,
  extra TEXT,
  rt TEXT, -- rich-text note XML (see richtext.rs); NULL when the note is plain
  -- derived (see derive.rs)
  d_project TEXT, d_defer INTEGER, d_due INTEGER, d_flagged INTEGER NOT NULL DEFAULT 0,
  d_blocked INTEGER NOT NULL DEFAULT 0, d_done INTEGER NOT NULL DEFAULT 0,
  d_children INTEGER NOT NULL DEFAULT 0, d_open_children INTEGER NOT NULL DEFAULT 0,
  d_depth INTEGER NOT NULL DEFAULT 0, d_sort TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS task_parent ON task(parent);
CREATE INDEX IF NOT EXISTS task_proj ON task(d_project, d_sort);
CREATE INDEX IF NOT EXISTS task_open ON task(d_done, d_blocked, d_defer);
CREATE INDEX IF NOT EXISTS task_due ON task(d_due) WHERE d_due IS NOT NULL AND d_done = 0;
CREATE INDEX IF NOT EXISTS task_planned ON task(planned) WHERE planned IS NOT NULL;
CREATE INDEX IF NOT EXISTS task_flag ON task(d_flagged) WHERE d_flagged = 1;
CREATE INDEX IF NOT EXISTS task_inbox ON task(inbox) WHERE inbox = 1;
CREATE INDEX IF NOT EXISTS task_completed ON task(completed) WHERE completed IS NOT NULL;
CREATE INDEX IF NOT EXISTS task_projects ON task(is_project) WHERE is_project = 1;

CREATE TABLE IF NOT EXISTS task_tag(
  link TEXT NOT NULL UNIQUE, task TEXT NOT NULL, tag TEXT NOT NULL,
  rank_task INTEGER NOT NULL DEFAULT 0, rank_tag INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY(task, tag)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS task_tag_tag ON task_tag(tag, rank_tag);

CREATE TABLE IF NOT EXISTS perspective(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, icon TEXT NOT NULL DEFAULT '',
  rank INTEGER NOT NULL DEFAULT 0, spec TEXT NOT NULL, modified INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS settings(k TEXT PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID;

-- Imported calendars (local only). Occurrences are pre-expanded for a sliding window.
CREATE TABLE IF NOT EXISTS calendar(id INTEGER PRIMARY KEY, name TEXT NOT NULL, color TEXT NOT NULL,
  visible INTEGER NOT NULL DEFAULT 1, src TEXT NOT NULL, masters INTEGER NOT NULL DEFAULT 0,
  todos INTEGER NOT NULL DEFAULT 0, imported INTEGER NOT NULL, win_from INTEGER NOT NULL DEFAULT 0,
  win_to INTEGER NOT NULL DEFAULT 0, uid TEXT, modified INTEGER NOT NULL DEFAULT 0,
  hash TEXT NOT NULL DEFAULT '', dirty INTEGER NOT NULL DEFAULT 1, synced INTEGER NOT NULL DEFAULT 0);
-- Calendars deleted here, to propagate through the WebDAV calendar manifest.
CREATE TABLE IF NOT EXISTS cal_deleted(uid TEXT PRIMARY KEY, at INTEGER NOT NULL) WITHOUT ROWID;
-- Per-project display time zone (IANA name; NULL = cleared). Not part of the OmniFocus
-- format: synced through "Focus Settings/projects.json" beside the database.
CREATE TABLE IF NOT EXISTS proj_tz(project TEXT PRIMARY KEY, tz TEXT, modified INTEGER NOT NULL,
  dirty INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS cal_event(cal INTEGER NOT NULL, uid TEXT NOT NULL, start INTEGER NOT NULL,
  end INTEGER NOT NULL, all_day INTEGER NOT NULL, title TEXT NOT NULL, location TEXT NOT NULL, note TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS cal_event_start ON cal_event(start);
CREATE INDEX IF NOT EXISTS cal_event_cal ON cal_event(cal);
-- Synced preferences (forecast tag, …): "Focus Settings/prefs.json", newest per key wins.
CREATE TABLE IF NOT EXISTS pref(k TEXT PRIMARY KEY, v TEXT, modified INTEGER NOT NULL,
  dirty INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;
-- File attachments (see attach.rs). Metadata syncs through "Focus Attachments/attachments.json",
-- each file as "Focus Attachments/<id>". Bytes live in their own table so metadata scans stay small.
CREATE TABLE IF NOT EXISTS attachment(id TEXT PRIMARY KEY, task TEXT NOT NULL, name TEXT NOT NULL,
  mime TEXT NOT NULL DEFAULT '', size INTEGER NOT NULL, hash TEXT NOT NULL, added INTEGER NOT NULL,
  modified INTEGER NOT NULL, dirty INTEGER NOT NULL DEFAULT 1, uploaded INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS attachment_task ON attachment(task);
CREATE TABLE IF NOT EXISTS attachment_data(id TEXT PRIMARY KEY, data BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS attachment_deleted(id TEXT PRIMARY KEY, at INTEGER NOT NULL) WITHOUT ROWID;
-- Item history (see history.rs): a snapshot of each version of a task, written by triggers.
CREATE TABLE IF NOT EXISTS task_history(task TEXT NOT NULL, modified INTEGER NOT NULL, deleted INTEGER NOT NULL DEFAULT 0,
  at INTEGER NOT NULL, src TEXT NOT NULL, grp INTEGER NOT NULL DEFAULT 0, snap TEXT NOT NULL, PRIMARY KEY(task, modified, deleted)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS task_history_deleted ON task_history(deleted, at) WHERE deleted = 1;
-- Archived items (see archive.rs), synced through "Focus Archive/archive.json".
CREATE TABLE IF NOT EXISTS archive(id TEXT PRIMARY KEY, snap TEXT, archived INTEGER NOT NULL, modified INTEGER NOT NULL,
  dirty INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;
-- Planning data per item (see planning.rs): estimate range, "waits on" links, time spent.
-- Synced through "Focus Settings/planning.json"; newest change per item wins.
CREATE TABLE IF NOT EXISTS task_plan(task TEXT PRIMARY KEY, spec TEXT NOT NULL, modified INTEGER NOT NULL,
  dirty INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;
-- Custom alerts per item (see alerts.rs), synced through "Focus Settings/alerts.json".
CREATE TABLE IF NOT EXISTS task_alert(task TEXT PRIMARY KEY, spec TEXT NOT NULL, modified INTEGER NOT NULL,
  dirty INTEGER NOT NULL DEFAULT 1) WITHOUT ROWID;
-- Itinerary links (see itinerary.rs): action <- calendar event, with what the file said last.
-- key '' marks the project the calendar updates. Synced through "Focus Settings/itinerary.json".
CREATE TABLE IF NOT EXISTS itin_link(task TEXT PRIMARY KEY, cal TEXT NOT NULL, key TEXT NOT NULL, snap TEXT NOT NULL,
  modified INTEGER NOT NULL, dirty INTEGER NOT NULL DEFAULT 1, deleted INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS itin_link_cal ON itin_link(cal, key);
CREATE TABLE IF NOT EXISTS ics_todo(uid TEXT PRIMARY KEY, task TEXT NOT NULL) WITHOUT ROWID;

-- sync bookkeeping
CREATE TABLE IF NOT EXISTS sync_tx(id TEXT PRIMARY KEY, file TEXT NOT NULL, parents TEXT NOT NULL, ts TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS dirty(kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind, id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS pushing(kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind, id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS known(kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind, id)) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS tombstone(kind TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY(kind, id)) WITHOUT ROWID;

-- undo/redo: each row is an inverse SQL statement; grp groups one user action.
CREATE TABLE IF NOT EXISTS undo_log(seq INTEGER PRIMARY KEY, grp INTEGER NOT NULL, redo INTEGER NOT NULL DEFAULT 0, sql TEXT NOT NULL);

CREATE VIRTUAL TABLE IF NOT EXISTS task_fts USING fts5(name, note, content='task', content_rowid='rid', tokenize='unicode61 remove_diacritics 2', prefix='2 3');
"#;

fn q(s: &str) -> String {
    format!("\"{s}\"")
}

/// `quote(OLD.col)` producing a SQL literal for inverse statements.
fn lit(prefix: &str, c: &str) -> String {
    format!("quote({prefix}.{})", q(c))
}

fn undo_triggers(table: &str, key: &str, cols: &[&str]) -> String {
    let guard = "(SELECT v FROM ctl WHERE k='undo')";
    let grp = "(SELECT v FROM ctl WHERE k='undo_grp'), (SELECT v FROM ctl WHERE k='undo_mode')";
    let col_list = cols.iter().map(|c| q(c)).collect::<Vec<_>>().join(",");
    let old_vals = cols.iter().map(|c| lit("OLD", c)).collect::<Vec<_>>().join("||','||");
    let sets = cols
        .iter()
        .filter(|c| **c != key)
        .map(|c| format!("'{}='||{}", q(c), lit("OLD", c)))
        .collect::<Vec<_>>()
        .join("||','||");
    let upd_of = cols.iter().filter(|c| **c != key).map(|c| q(c)).collect::<Vec<_>>().join(",");
    format!(
        r#"
CREATE TRIGGER IF NOT EXISTS {table}_undo_i AFTER INSERT ON {table} WHEN {guard} BEGIN
  INSERT INTO undo_log(grp, redo, sql) VALUES({grp}, 'DELETE FROM {table} WHERE {k}='||quote(NEW.{k}));
END;
CREATE TRIGGER IF NOT EXISTS {table}_undo_d AFTER DELETE ON {table} WHEN {guard} BEGIN
  INSERT INTO undo_log(grp, redo, sql) VALUES({grp}, 'INSERT INTO {table}({col_list}) VALUES('||{old_vals}||')');
END;
CREATE TRIGGER IF NOT EXISTS {table}_undo_u AFTER UPDATE OF {upd_of} ON {table} WHEN {guard} BEGIN
  INSERT INTO undo_log(grp, redo, sql) VALUES({grp}, 'UPDATE {table} SET '||{sets}||' WHERE {k}='||quote(OLD.{k}));
END;
"#,
        k = q(key)
    )
}

fn dirty_triggers(table: &str, kind: &str, key: &str, cols: &[&str]) -> String {
    let guard = "(SELECT v FROM ctl WHERE k='track')";
    let upd_of = cols.iter().filter(|c| **c != key).map(|c| q(c)).collect::<Vec<_>>().join(",");
    format!(
        r#"
CREATE TRIGGER IF NOT EXISTS {table}_dirty_i AFTER INSERT ON {table} WHEN {guard} BEGIN
  INSERT OR IGNORE INTO dirty VALUES('{kind}', NEW.{key}); DELETE FROM tombstone WHERE kind='{kind}' AND id=NEW.{key};
END;
CREATE TRIGGER IF NOT EXISTS {table}_dirty_u AFTER UPDATE OF {upd_of} ON {table} WHEN {guard} BEGIN
  INSERT OR IGNORE INTO dirty VALUES('{kind}', NEW.{key});
END;
CREATE TRIGGER IF NOT EXISTS {table}_dirty_d AFTER DELETE ON {table} WHEN {guard} BEGIN
  INSERT OR IGNORE INTO dirty VALUES('{kind}', OLD.{key}); INSERT OR IGNORE INTO tombstone VALUES('{kind}', OLD.{key});
END;
"#
    )
}

const FTS_TRIGGERS: &str = r#"
CREATE TRIGGER IF NOT EXISTS task_fts_i AFTER INSERT ON task BEGIN
  INSERT INTO task_fts(rowid, name, note) VALUES (NEW.rid, NEW.name, NEW.note);
END;
CREATE TRIGGER IF NOT EXISTS task_fts_d AFTER DELETE ON task BEGIN
  INSERT INTO task_fts(task_fts, rowid, name, note) VALUES('delete', OLD.rid, OLD.name, OLD.note);
END;
CREATE TRIGGER IF NOT EXISTS task_fts_u AFTER UPDATE OF name, note ON task BEGIN
  INSERT INTO task_fts(task_fts, rowid, name, note) VALUES('delete', OLD.rid, OLD.name, OLD.note);
  INSERT INTO task_fts(rowid, name, note) VALUES (NEW.rid, NEW.name, NEW.note);
END;
"#;

pub const SCHEMA_VERSION: i64 = 10;

pub fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        // One connection lives in one worker: exclusive locking skips per-transaction lock
        // I/O and lets WAL work without shared memory (OPFS has none). With WAL and
        // synchronous=NORMAL a commit appends to the log without waiting for storage to confirm
        // (only checkpoints do), so a write costs a fraction of a millisecond, not several. A
        // crash of the app or browser loses nothing committed; losing power can lose the last
        // moments of edits, never the database.
        "PRAGMA locking_mode = EXCLUSIVE; PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; \
         PRAGMA temp_store = MEMORY; PRAGMA cache_size = -16000;",
    )?;
    let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if v >= SCHEMA_VERSION {
        return Ok(());
    }
    conn.execute_batch("BEGIN;")?;
    let r = (|| {
    conn.execute_batch(DDL)?;
    // v4 → v5: rich-text notes. Older databases gain the column, and the generated triggers
    // (which list columns) are rebuilt so undo and sync cover it.
    for t in ["task", "folder", "tag"] {
        let has: bool = conn.query_row(&format!("SELECT count(*) FROM pragma_table_info('{t}') WHERE name='rt'"), [], |r| r.get(0))?;
        if !has {
            conn.execute_batch(&format!("ALTER TABLE {t} ADD COLUMN rt TEXT"))?;
        }
        for sfx in ["undo_i", "undo_d", "undo_u", "dirty_i", "dirty_u", "dirty_d"] {
            conn.execute_batch(&format!("DROP TRIGGER IF EXISTS {t}_{sfx}"))?;
        }
    }
    // v8: item history; fill it from the server's transactions on the next sync.
    if v > 0 && v < 8 {
        conn.execute_batch("INSERT OR REPLACE INTO ctl VALUES('hist_backfill', 1)")?;
    }
    // v5: notes may have lost formatting on import before; re-read them on the next sync.
    if v > 0 && v < 5 {
        conn.execute_batch("INSERT OR REPLACE INTO ctl VALUES('rt_backfill', 1)")?;
    }
    let mut sql = String::new();
    for (t, kind, key, cols) in [
        ("task", "task", "id", TASK_COLS),
        ("folder", "folder", "id", FOLDER_COLS),
        ("tag", "tag", "id", TAG_COLS),
        ("task_tag", "link", "link", TASK_TAG_COLS),
        ("perspective", "perspective", "id", PERSPECTIVE_COLS),
    ] {
        sql.push_str(&undo_triggers(t, key, cols));
        sql.push_str(&dirty_triggers(t, kind, key, cols));
    }
    // Undo covers itinerary links too (an undone import must not look like deleted actions).
    sql.push_str(&undo_triggers("itin_link", "task", &["task", "cal", "key", "snap", "modified", "dirty", "deleted"]));
    sql.push_str(FTS_TRIGGERS);
    for t in ["task_hist_i", "task_hist_u", "task_hist_d", "task_tag_hist_i", "task_tag_hist_d"] {
        sql.push_str(&format!("DROP TRIGGER IF EXISTS {t};"));
    }
    sql.push_str(&crate::history::triggers());
    conn.execute_batch(&sql)?;
        // v2 → v3: calendars gained sync bookkeeping.
        for (col, decl) in [
            ("uid", "TEXT"),
            ("modified", "INTEGER NOT NULL DEFAULT 0"),
            ("hash", "TEXT NOT NULL DEFAULT ''"),
            ("dirty", "INTEGER NOT NULL DEFAULT 1"),
            ("synced", "INTEGER NOT NULL DEFAULT 0"),
        ] {
            let has: bool = conn.query_row("SELECT count(*) FROM pragma_table_info('calendar') WHERE name=?1", [col], |r| r.get(0))?;
            if !has {
                conn.execute_batch(&format!("ALTER TABLE calendar ADD COLUMN {col} {decl}"))?;
            }
        }
        conn.execute_batch(&format!(
            "UPDATE calendar SET uid=lower(hex(randomblob(8))) WHERE uid IS NULL;
             CREATE UNIQUE INDEX IF NOT EXISTS calendar_uid ON calendar(uid);
             PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"
        ))
    })();
    if r.is_err() {
        let _ = conn.execute_batch("ROLLBACK");
    }
    r
}
